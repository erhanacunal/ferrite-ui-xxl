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
//!
//! The windows (docs/plan.md, "Windows and the compositor"): a process
//! that has shown a frame is one, of its app's kind
//! (`ferrite_format::window`). The display task says which are on the
//! screen ([`set_shown`]: the others' frames are held) and what the status
//! bar covers of the apps ([`set_insets`]); a touch goes to the window
//! under the finger where it went down, until it lifts ([`send`]).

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
use ferrite_format::window;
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

/// Counts every [`send`] and change of a window's state: a process looks
/// at its mailbox only when it moved.
static SENT: AtomicU32 = AtomicU32::new(0);

/// The frame clock (the display's frame interrupt): when the last vsync
/// began (µs, `Instant`; 0: none known) and the time from one to the next.
pub static VSYNC_US: AtomicU64 = AtomicU64::new(0);
pub static FRAME_US: AtomicU32 = AtomicU32::new(16_667);

/// What the status bar covers of an app's top, in pixels ([`set_insets`]).
static INSET_TOP: AtomicU32 = AtomicU32::new(0);

/// Fingers a touch screen tells apart (`arg`'s bits 24-27).
const FINGERS: usize = 16;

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
    /// its window's kind (`ferrite_format::window`)
    kind: u16,
    /// frames come: it has no window yet, or its window is on the screen
    shown: bool,
    /// `shown` or its insets changed: its task hasn't taken it ([`take`])
    changed: bool,
}

/// A window: a process that has shown a frame, its newest one.
pub struct Window {
    pub pid: u32,
    pub kind: u16,
    pub frame: Arc<List>,
}

/// What a process's task takes ([`take`]).
#[derive(Default)]
pub struct Mail {
    pub msgs: VecDeque<Msg>,
    /// its window's state, if it changed: whether frames come, and its
    /// top inset
    pub state: Option<(bool, u32)>,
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
    /// its window's kind (an app's until it is loaded)
    pub kind: u16,
    /// asked to end: its task ends after the slice it is in
    kill: bool,
}

struct Shared {
    /// running ones, then the last ended ones
    procs: Vec<Info>,
    /// the running ones'
    boxes: Vec<Mailbox>,
    last_pid: u32,
    /// the windows on the screen: the app, the status bar
    on: [Option<u32>; 2],
    /// per finger down: the process its touch goes to (0: none)
    fingers: [u32; FINGERS],
}

impl Shared {
    fn mailbox(&mut self, pid: u32) -> Option<&mut Mailbox> {
        self.boxes.iter_mut().find(|b| b.pid == pid)
    }

    /// The foreground process: the newest app that has shown a frame, else
    /// the newest app.
    fn foreground(&self) -> Option<&Mailbox> {
        let mut apps = self.boxes.iter().rev().filter(|b| b.kind == window::APP);
        let drawn = apps.clone().find(|b| b.frame.is_some());
        drawn.or(apps.next())
    }

    /// Who a touch (`what` -2 down, -3 moved, -4 lifted; `arg`'s y in bits
    /// 12-23, finger in 24-27) goes to: the window under the finger where
    /// it went down (the status bar over its lines, else the app in
    /// front), until it lifts. Both windows start at the screen's corner:
    /// the point is the window's as it is.
    fn touched(&mut self, what: i32, arg: i32) -> Option<u32> {
        let finger = (arg >> 24) as usize & (FINGERS - 1);
        let y = (arg >> 12) as u32 & 0xfff;
        if what == -2 {
            let bar = self.on[1].filter(|_| y < INSET_TOP.load(Ordering::Relaxed));
            let to = bar.or(self.on[0]).or(self.foreground().map(|b| b.pid));
            self.fingers[finger] = to.unwrap_or(0);
        }
        let to = self.fingers[finger];
        if what == -4 {
            self.fingers[finger] = 0;
        }
        (to != 0).then_some(to)
    }

    /// `NEXT_WAKE` of core `at` after a change.
    fn rewake(&self, at: usize) {
        let t = self
            .boxes
            .iter()
            .filter(|b| b.at == at && b.waiting)
            .map(|b| {
                if b.msgs.is_empty() && !b.changed {
                    b.wake_at
                } else {
                    0
                }
            })
            .min()
            .unwrap_or(u64::MAX);
        NEXT_WAKE[at].store(t, Ordering::Release);
    }
}

static SHARED: SpinLock<Shared> = SpinLock::new(Shared {
    procs: Vec::new(),
    boxes: Vec::new(),
    last_pid: 0,
    on: [None; 2],
    fingers: [0; FINGERS],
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
        kind: window::APP,
        shown: true,
        changed: false,
    });
    s.procs.push(Info {
        pid,
        app: app.into(),
        core: CORES[at],
        running: true,
        steps: 0,
        result: String::new(),
        kind: window::APP,
        kill: false,
    });
    Some(pid)
}

/// Process `pid`'s app is loaded: its window is of `kind`.
pub fn set_kind(pid: u32, kind: u16) {
    let mut s = SHARED.lock();
    if let Some(p) = s.procs.iter_mut().find(|p| p.pid == pid) {
        p.kind = kind;
    }
    if let Some(b) = s.mailbox(pid) {
        b.kind = kind;
        // its insets, at its first look
        b.changed = true;
        SENT.fetch_add(1, Ordering::Release);
    }
}

/// The display's: the windows on the screen now (the app, the status
/// bar). A process whose window isn't gets no frames meanwhile.
pub fn set_shown(on: &[Option<u32>; 2]) {
    let mut wake = Vec::new();
    {
        let mut s = SHARED.lock();
        s.on = *on;
        let mut cores = 0u32;
        for b in s.boxes.iter_mut() {
            let shown = b.frame.is_none() || on.contains(&Some(b.pid));
            if shown != b.shown {
                b.shown = shown;
                b.changed = true;
                cores |= 1 << b.at;
                wake.extend(b.waker.take());
            }
        }
        changed(&s, cores);
    }
    wake.into_iter().for_each(Waker::wake);
}

/// The display's: the status bar covers `top` pixels of the apps' top.
pub fn set_insets(top: u32) {
    if INSET_TOP.swap(top, Ordering::AcqRel) == top {
        return;
    }
    let mut wake = Vec::new();
    {
        let mut s = SHARED.lock();
        let mut cores = 0u32;
        for b in s.boxes.iter_mut().filter(|b| b.kind == window::APP) {
            b.changed = true;
            cores |= 1 << b.at;
            wake.extend(b.waker.take());
        }
        changed(&s, cores);
    }
    wake.into_iter().for_each(Waker::wake);
}

/// Mailboxes on `cores` (bits: indices in [`CORES`]) changed.
fn changed(s: &Shared, cores: u32) {
    if cores != 0 {
        SENT.fetch_add(1, Ordering::Release);
    }
    for at in (0..CORES.len()).filter(|at| cores & 1 << at != 0) {
        s.rewake(at);
    }
}

/// Ends process `pid` (None: every app; what isn't one, the status bar,
/// only by its pid) after its current slice, or at once if it waits.
pub fn kill(pid: Option<u32>) {
    let mut wake = Vec::new();
    {
        let mut s = SHARED.lock();
        let Shared { procs, boxes, .. } = &mut *s;
        for p in procs.iter_mut() {
            let meant = match pid {
                Some(w) => w == p.pid,
                None => p.kind == window::APP,
            };
            if p.running && meant {
                p.kill = true;
                let b = boxes.iter_mut().find(|b| b.pid == p.pid);
                wake.extend(b.and_then(|b| b.waker.take()));
            }
        }
    }
    wake.into_iter().for_each(Waker::wake);
}

/// A message for process `pid`'s looper: the pid it went to. None: a
/// touch to the window it is on (`Shared::touched`), anything else to the
/// foreground (the newest app that has shown a frame, else the newest).
pub fn send(pid: Option<u32>, msg: Msg) -> Result<u32, &'static str> {
    let (pid, waker) = {
        let mut s = SHARED.lock();
        let pid = match pid {
            Some(p) => p,
            None if (-4..=-2).contains(&msg.what) => {
                s.touched(msg.what, msg.arg).ok_or("no window there")?
            }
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
/// oldest first. The last of a kind is the one the screen shows.
pub fn windows() -> Vec<Window> {
    let s = SHARED.lock();
    s.boxes
        .iter()
        .filter_map(|b| {
            Some(Window {
                pid: b.pid,
                kind: b.kind,
                frame: b.frame.clone()?,
            })
        })
        .collect()
}

/// The messages for process `pid` and its window's state if it changed,
/// taken, if anything was sent since `seen` (updated).
pub fn take(pid: u32, seen: &mut u32) -> Mail {
    let sent = SENT.load(Ordering::Acquire);
    if sent == *seen {
        return Mail::default();
    }
    *seen = sent;
    let mut s = SHARED.lock();
    match s.mailbox(pid) {
        Some(b) if !b.msgs.is_empty() || b.changed => {
            let top = match b.kind {
                window::APP => INSET_TOP.load(Ordering::Relaxed),
                _ => 0,
            };
            let state = core::mem::take(&mut b.changed).then_some((b.shown, top));
            let (at, msgs) = (b.at, core::mem::take(&mut b.msgs));
            s.rewake(at);
            Mail { msgs, state }
        }
        _ => Mail::default(),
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

/// Whether waiting process `pid` is to run: a message or a kill came, or
/// its window's state changed (otherwise `waker` is woken when one does).
pub fn poll_wake(pid: u32, waker: &Waker) -> bool {
    let mut s = SHARED.lock();
    let killed = s.procs.iter().any(|p| p.pid == pid && p.kill);
    match s.mailbox(pid) {
        Some(b) if !killed && b.msgs.is_empty() && !b.changed => {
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

/// Running apps (asked for or started); not the status bar.
pub fn running() -> usize {
    let s = SHARED.lock();
    s.procs
        .iter()
        .filter(|p| p.running && p.kind == window::APP)
        .count()
}

/// Every process known: running ones and the last ended ones.
pub fn list() -> Vec<Info> {
    SHARED.lock().procs.clone()
}
