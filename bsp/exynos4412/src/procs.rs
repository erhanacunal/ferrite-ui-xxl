//! Processes (docs/plan.md, phase 4): what CPU1 and CPU2 run (`main.rs`: a
//! task per process on each core's embassy executor) and what CPU3
//! (`net.rs`) asks: a run goes to the core with the fewest processes,
//! through that core's channel (a send wakes the executors: `SEV`), and the
//! process is created and stays there (its heap isn't shared). The process
//! table is behind a spin lock; a restart is a flag CPU0 reads.
//!
//! A process is an app's own VM (program, heap, frames); its task runs a
//! slice of [`SLICE`] instructions (`Vm::resume`), then yields to the
//! others, so an endless loop doesn't keep them from running, and a fault
//! ends only the process that made it. Ids (pids) count from 1 since boot.
//!
//! Each has a mailbox: messages from outside for its looper ([`send`]:
//! another process's `Process.Send`, `POST /api/send`, the console's keys),
//! which its task hands to the VM. A process waiting (its looper's next
//! message not due, or none) is woken by a message or a kill. A woken one
//! goes first: the one running on its core gives up the rest of its slice
//! ([`woken`], looked at every [`CHUNK`] instructions).

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
use core::task::Waker;

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;
use exynos_4412_rs::drivers::power::BootMode;
use exynos_4412_rs::smp::SpinLock;
use ferrite_gfx::List;

/// Instructions per turn: ~5 ms at 1400 MHz.
pub const SLICE: u64 = 200_000;
/// Instructions between looks at [`woken`] and the mailbox: ~0.5 ms.
pub const CHUNK: u64 = 20_000;
/// Messages a mailbox holds at most.
const INBOX: usize = 64;
/// Processes running at once, at most (the task pool in `main.rs`).
pub const MAX: usize = 16;
/// Ended processes kept for `/api/status`.
const HISTORY: usize = 16;

/// The cores processes run on.
pub const CORES: [usize; 2] = [1, 2];

/// Start package `app` as process `pid`.
pub struct Run {
    pub pid: u32,
    pub app: String,
}

/// Per core of [`CORES`]: the runs its control task receives.
pub static RUNS: [Channel<CriticalSectionRawMutex, Run, 8>; CORES.len()] =
    [const { Channel::new() }; CORES.len()];

/// 0, or 1 + the `BootMode` asked for (CPU0's keys task restarts).
static RESTART: AtomicU8 = AtomicU8::new(0);

/// Per core of [`CORES`]: the earliest time (µs, `Instant`) a waiting
/// process there is due to wake (0: one has a message, MAX: none waits).
static NEXT_WAKE: [AtomicU64; CORES.len()] = [const { AtomicU64::new(u64::MAX) }; CORES.len()];

/// Something to show may have changed (CPU0's display task waits on it): a
/// process showed a frame, or one that had one ended.
pub static FRAME: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// Counts every [`send`]: a process looks at its mailbox only when it moved.
static SENT: AtomicU32 = AtomicU32::new(0);

/// A message for a process's looper (`Vm::deliver`).
pub struct Msg {
    pub what: i32,
    pub arg: i32,
    pub text: Option<String>,
}

struct Mailbox {
    pid: u32,
    /// index in [`CORES`]
    at: usize,
    msgs: VecDeque<Msg>,
    /// its task waits ([`wait`]): until `wake_at` (µs), or a message
    waiting: bool,
    wake_at: u64,
    waker: Option<Waker>,
    /// the last frame it showed (`Screen.Show()`)
    frame: Option<Arc<List>>,
}

#[derive(Clone)]
pub struct Info {
    pub pid: u32,
    pub app: String,
    /// the core it runs on
    pub core: usize,
    pub running: bool,
    pub steps: u64,
    /// "" while it runs; then "ok", "killed", a fault or a load error
    pub result: String,
    /// asked to end: its task ends after the slice it is in
    kill: bool,
}

struct Shared {
    /// running ones, then the last ended ones
    procs: Vec<Info>,
    /// the running ones'
    boxes: Vec<Mailbox>,
    last_pid: u32,
}

impl Shared {
    fn mailbox(&mut self, pid: u32) -> Option<&mut Mailbox> {
        self.boxes.iter_mut().find(|b| b.pid == pid)
    }

    /// The foreground process: the newest one that has shown a frame, else
    /// the newest one.
    fn foreground(&self) -> Option<&Mailbox> {
        let drawn = self.boxes.iter().rev().find(|b| b.frame.is_some());
        drawn.or(self.boxes.last())
    }

    /// `NEXT_WAKE` of core `at` after a change.
    fn rewake(&self, at: usize) {
        let t = self
            .boxes
            .iter()
            .filter(|b| b.at == at && b.waiting)
            .map(|b| if b.msgs.is_empty() { b.wake_at } else { 0 })
            .min()
            .unwrap_or(u64::MAX);
        NEXT_WAKE[at].store(t, Ordering::Release);
    }
}

static SHARED: SpinLock<Shared> = SpinLock::new(Shared {
    procs: Vec::new(),
    boxes: Vec::new(),
    last_pid: 0,
});

/// Asks for package `app` to run: its pid, or None when [`MAX`] run or
/// the requests are full.
pub fn run(app: &str) -> Option<u32> {
    let mut s = SHARED.lock();
    if s.procs.iter().filter(|p| p.running).count() >= MAX {
        return None;
    }
    let load = |c: usize| s.procs.iter().filter(|p| p.running && p.core == c).count();
    let at = (0..CORES.len()).min_by_key(|&i| load(CORES[i])).unwrap();
    let pid = s.last_pid + 1;
    RUNS[at]
        .try_send(Run {
            pid,
            app: app.into(),
        })
        .ok()?;
    s.last_pid = pid;
    s.boxes.push(Mailbox {
        pid,
        at,
        msgs: VecDeque::new(),
        waiting: false,
        wake_at: u64::MAX,
        waker: None,
        frame: None,
    });
    s.procs.push(Info {
        pid,
        app: app.into(),
        core: CORES[at],
        running: true,
        steps: 0,
        result: String::new(),
        kill: false,
    });
    Some(pid)
}

/// Ends process `pid` (None: every one) after its current slice, or at
/// once if it waits.
pub fn kill(pid: Option<u32>) {
    let mut wake = Vec::new();
    {
        let mut s = SHARED.lock();
        let Shared { procs, boxes, .. } = &mut *s;
        for p in procs.iter_mut() {
            if p.running && pid.is_none_or(|w| w == p.pid) {
                p.kill = true;
                let b = boxes.iter_mut().find(|b| b.pid == p.pid);
                wake.extend(b.and_then(|b| b.waker.take()));
            }
        }
    }
    wake.into_iter().for_each(Waker::wake);
}

/// A message for process `pid`'s looper (None: the foreground, the newest
/// that has shown a frame, else the newest): the pid it went to.
pub fn send(pid: Option<u32>, msg: Msg) -> Result<u32, &'static str> {
    let (pid, waker) = {
        let mut s = SHARED.lock();
        let pid = match pid {
            Some(p) => p,
            None => s.foreground().ok_or("no process runs")?.pid,
        };
        let b = s.mailbox(pid).ok_or("no such process")?;
        if b.msgs.len() >= INBOX {
            return Err("its queue is full");
        }
        b.msgs.push_back(msg);
        SENT.fetch_add(1, Ordering::Release);
        let (at, waker) = (b.at, b.waker.take());
        s.rewake(at);
        (pid, waker)
    };
    if let Some(w) = waker {
        w.wake();
    }
    Ok(pid)
}

/// Process `pid` showed `frame`.
pub fn show(pid: u32, frame: List) {
    if let Some(b) = SHARED.lock().mailbox(pid) {
        b.frame = Some(Arc::new(frame));
    }
    FRAME.signal(());
}

/// The windows: each process that has shown a frame with its last one,
/// oldest first. The last is the foreground, what the screen shows.
pub fn windows() -> Vec<(u32, Arc<List>)> {
    let s = SHARED.lock();
    s.boxes
        .iter()
        .filter_map(|b| Some((b.pid, b.frame.clone()?)))
        .collect()
}

/// The messages for process `pid`, taken, if any was sent since `seen`
/// (updated).
pub fn take(pid: u32, seen: &mut u32) -> VecDeque<Msg> {
    let sent = SENT.load(Ordering::Acquire);
    if sent == *seen {
        return VecDeque::new();
    }
    *seen = sent;
    let mut s = SHARED.lock();
    match s.mailbox(pid) {
        Some(b) if !b.msgs.is_empty() => {
            let (at, msgs) = (b.at, core::mem::take(&mut b.msgs));
            s.rewake(at);
            msgs
        }
        _ => VecDeque::new(),
    }
}

/// Process `pid` waits until `t` (µs; MAX: only for a message), or runs
/// again (`None`).
pub fn wait(pid: u32, t: Option<u64>) {
    let mut s = SHARED.lock();
    if let Some(b) = s.mailbox(pid) {
        b.waiting = t.is_some();
        b.wake_at = t.unwrap_or(u64::MAX);
        let at = b.at;
        s.rewake(at);
    }
}

/// Whether waiting process `pid` is to run: a message or a kill came
/// (otherwise `waker` is woken when one does).
pub fn poll_wake(pid: u32, waker: &Waker) -> bool {
    let mut s = SHARED.lock();
    let killed = s.procs.iter().any(|p| p.pid == pid && p.kill);
    match s.mailbox(pid) {
        Some(b) if !killed && b.msgs.is_empty() => {
            match &mut b.waker {
                Some(w) => w.clone_from(waker),
                None => b.waker = Some(waker.clone()),
            }
            false
        }
        _ => true,
    }
}

/// Whether a process waiting on core `at` (index in [`CORES`]) is due at
/// `now` (µs): the one running there then yields to it.
pub fn woken(at: usize, now: u64) -> bool {
    NEXT_WAKE[at].load(Ordering::Acquire) <= now
}

pub fn restart(mode: BootMode) {
    let v = match mode {
        BootMode::Fastboot => 2,
        _ => 1,
    };
    RESTART.store(v, Ordering::Release);
}

/// CPU0: the restart asked for, if any.
pub fn restart_requested() -> Option<BootMode> {
    match RESTART.load(Ordering::Acquire) {
        0 => None,
        2 => Some(BootMode::Fastboot),
        _ => Some(BootMode::Normal),
    }
}

/// CPU0: process `pid` has run `steps` instructions so far; whether it is
/// to end.
pub fn progress(pid: u32, steps: u64) -> bool {
    let mut s = SHARED.lock();
    match s.procs.iter_mut().find(|p| p.pid == pid) {
        Some(p) => {
            p.steps = steps;
            p.kill
        }
        None => true,
    }
}

/// CPU0: process `pid` has ended with `result`.
pub fn ended(pid: u32, steps: u64, result: String) {
    let mut s = SHARED.lock();
    if let Some(p) = s.procs.iter_mut().find(|p| p.pid == pid) {
        p.running = false;
        p.steps = steps;
        p.result = result;
    }
    if let Some(i) = s.boxes.iter().position(|b| b.pid == pid) {
        let b = s.boxes.remove(i);
        s.rewake(b.at);
        if b.frame.is_some() {
            FRAME.signal(());
        }
    }
    while s.procs.iter().filter(|p| !p.running).count() > HISTORY {
        let i = s.procs.iter().position(|p| !p.running).unwrap();
        s.procs.remove(i);
    }
}

/// Running processes (asked for or started).
pub fn running() -> usize {
    SHARED.lock().procs.iter().filter(|p| p.running).count()
}

/// Every process known: running ones and the last ended ones.
pub fn list() -> Vec<Info> {
    SHARED.lock().procs.clone()
}
