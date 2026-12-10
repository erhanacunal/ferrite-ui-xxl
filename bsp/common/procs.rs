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
//! (`ferrite_format::window`); the window manager (`display::WM`) orders
//! them. The display task says which are on the screen ([`set_shown`]: the
//! others' frames are held) and what the status bar covers of the apps
//! ([`set_insets`]). A message without a pid goes to the app in front.
//! While the recent apps show, the apps' processes are frozen
//! ([`set_frozen`]): no slices, no messages taken, no timers, no frames
//! (the cards show their last pictures); they go on where they were when
//! the recent apps close (Android's apps behind Overview are paused).

use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use core::task::Waker;

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use embassy_sync::signal::Signal;
use crate::hal::{BootMode, LOADER, SpinLock};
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

/// Start package `app` as process `pid` (or, `program`, the image's
/// user-mode program of that name: `userland`).
pub struct Run {
    pub pid: u32,
    pub app: String,
    pub program: bool,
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

/// A message for a process's looper (`Vm::deliver_at`).
pub struct Msg {
    pub what: i32,
    pub arg: i32,
    pub text: Option<String>,
    /// when it came (µs, embassy's `Instant`: the MCT's): `Input.Time`
    pub at: u64,
    /// an HTTP request's outcome (`Vm::http_done`) instead: its id
    pub http: Option<(u32, ferrite_net::Outcome)>,
    /// a shared region given with it (`userland::Region`; a process in user mode takes it,
    /// a VM in the kernel drops it) and whether the receiver may write it
    pub region: Option<(Arc<dyn core::any::Any + Send + Sync>, bool)>,
    /// Binder's instead (`binder`): never dropped for a full mailbox
    pub binder: Option<ferrite_abi::binder::Event>,
}

impl Msg {
    /// A message coming now.
    pub fn new(what: i32, arg: i32, text: Option<String>) -> Msg {
        let at = embassy_time::Instant::now().as_micros();
        Msg {
            what,
            arg,
            text,
            at,
            http: None,
            region: None,
            binder: None,
        }
    }
}

/// `Ferrite.Input`'s finger moved.
const TOUCH_MOVE: i32 = -3;
/// `Ferrite.Input.Notice`: for the user, the text; arg its kind.
pub const NOTICE: i32 = -7;
/// `Ferrite.Input.NoticeError`: a title and the reason (an error dialog).
pub const NOTICE_ERROR: i32 = 1;
/// `Ferrite.Input.PackagesChanged`: a package installed (arg 0) or removed
/// (arg 1), its id the text; to every process.
pub const PACKAGES_CHANGED: i32 = -8;

/// `Ferrite.Input.VolumeChanged`: the system's volume, arg; to every
/// process.
pub const VOLUME_CHANGED: i32 = -9;
/// `Ferrite.Input.NotificationsChanged`: arg how many there are; to every process.
pub const NOTIFICATIONS_CHANGED: i32 = -10;
/// `Ferrite.Input.NotificationOpened`: arg its id; to its app.
pub const NOTIFICATION_OPENED: i32 = -11;
/// `Ferrite.Input.CollapsePanels`: to the status bar, its panel to close.
pub const COLLAPSE_PANELS: i32 = -12;
/// To the status bar: the power key held, its power menu to show.
pub const POWER_MENU: i32 = -13;

/// Message `what` (`arg`, `text`) to every running process (Android's
/// broadcasts).
pub fn broadcast(what: i32, arg: i32, text: Option<&str>) {
    let pids: Vec<u32> = (list().into_iter())
        .filter(|p| p.running)
        .map(|p| p.pid)
        .collect();
    for pid in pids {
        let _ = send(Some(pid), Msg::new(what, arg, text.map(String::from)));
    }
}

/// Tells every running process that package `id` was installed
/// (`removed`: removed).
pub fn packages_changed(id: &str, removed: bool) {
    crate::apps::forget(id);
    let pids: Vec<u32> = (list().into_iter())
        .filter(|p| p.running)
        .map(|p| p.pid)
        .collect();
    for pid in pids {
        let msg = Msg::new(PACKAGES_CHANGED, removed as i32, Some(String::from(id)));
        let _ = send(Some(pid), msg);
    }
}

/// Messages dropped: a full queue (`/api/status`).
pub static DROPPED: AtomicU32 = AtomicU32::new(0);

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
    /// it doesn't run ([`set_frozen`])
    frozen: bool,
    /// something of its own is done (a connection's op, `net`): its task to look ([`poke`])
    poked: bool,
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
    /// the time it has run, µs
    pub busy_us: u64,
    /// its threads: the kernel's, its VM's (the language's), its isolates (`set_threads`; a
    /// VM in the kernel: one, none)
    pub threads: [u32; 3],
    /// "" while it runs; then "ok", "killed", a fault or a load error
    pub result: String,
    /// its window's kind (an app's until it is loaded)
    pub kind: u16,
    /// asked to end: its task ends after the slice it is in
    kill: bool,
    /// its app's permissions (`ferrite_format::permissions`): what its
    /// calls may ask (`ferrite_vm::sys::permit`)
    permissions: u32,
    /// why, if the system stopped it (else the user or a caller did:
    /// "killed", no notice)
    why: Option<String>,
}

struct Shared {
    /// running ones, then the last ended ones
    procs: Vec<Info>,
    /// the running ones'
    boxes: Vec<Mailbox>,
    last_pid: u32,
    /// for the user, to the app in front ([`take_notices`])
    notices: Vec<String>,
}

impl Shared {
    fn mailbox(&mut self, pid: u32) -> Option<&mut Mailbox> {
        self.boxes.iter_mut().find(|b| b.pid == pid)
    }

    /// The newest app (one started that hasn't shown a frame yet, before
    /// the window manager knows it).
    fn newest_app(&self) -> Option<u32> {
        let mut apps = self.boxes.iter().rev().filter(|b| b.kind == window::APP);
        apps.next().map(|b| b.pid)
    }

    /// `NEXT_WAKE` of core `at` after a change.
    fn rewake(&self, at: usize) {
        let t = self
            .boxes
            .iter()
            .filter(|b| b.at == at && b.waiting && !b.frozen)
            .map(|b| {
                if b.msgs.is_empty() && !b.changed && !b.poked {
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
    notices: Vec::new(),
});

/// Asks for package `app` to run: its pid, or None when [`MAX`] run or
/// the requests are full.
pub fn run(app: &str) -> Option<u32> {
    start(app, false)
}

/// Asks for the image's user-mode program `name` to run (`userland`), as
/// [`run`].
#[cfg(feature = "user")]
pub fn run_program(name: &str) -> Option<u32> {
    start(name, true)
}

fn start(app: &str, program: bool) -> Option<u32> {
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
            program,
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
        poked: false,
        frame: None,
        kind: window::APP,
        shown: true,
        changed: false,
        frozen: false,
    });
    s.procs.push(Info {
        pid,
        app: app.into(),
        core: CORES[at],
        running: true,
        steps: 0,
        busy_us: 0,
        threads: [1, 1, 0],
        result: String::new(),
        kind: window::APP,
        kill: false,
        permissions: 0,
        why: None,
    });
    Some(pid)
}

/// Process `pid`'s app is loaded: its window is of `kind`.
/// Process `pid`'s app has `permissions` (its manifest's): set when it is
/// loaded, before its first call.
pub fn set_permissions(pid: u32, permissions: u32) {
    if let Some(p) = SHARED.lock().procs.iter_mut().find(|p| p.pid == pid) {
        p.permissions = permissions;
    }
}

/// Process `pid`'s app and its permissions (none: not a process).
pub fn grants(pid: u32) -> Option<(String, u32)> {
    let s = SHARED.lock();
    s.procs.iter().find(|p| p.pid == pid).map(|p| (p.app.clone(), p.permissions))
}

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

/// The display's: the windows on the screen now. A process whose window
/// isn't gets no frames meanwhile.
pub fn set_shown(on: &[u32]) {
    let mut wake = Vec::new();
    {
        let mut s = SHARED.lock();
        let mut cores = 0u32;
        for b in s.boxes.iter_mut() {
            let shown = b.frame.is_none() || on.contains(&b.pid);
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

/// The display's: the apps (the windows of kind `APP`: not the status
/// bar, not the launcher's home) frozen (`on`: the recent apps show) or
/// going on again.
pub fn set_frozen(on: bool) {
    if FROZEN.swap(on, Ordering::AcqRel) == on {
        return;
    }
    let mut wake = Vec::new();
    {
        let mut s = SHARED.lock();
        let mut cores = 0u32;
        for b in s.boxes.iter_mut() {
            let frozen = on && b.frame.is_some() && b.kind == window::APP;
            if frozen != b.frozen {
                b.frozen = frozen;
                cores |= 1 << b.at;
                wake.extend(b.waker.take());
            }
        }
        changed(&s, cores);
    }
    wake.into_iter().for_each(Waker::wake);
}

static FROZEN: AtomicBool = AtomicBool::new(false);

/// Whether process `pid` is frozen ([`set_frozen`]): its task waits.
pub fn frozen(pid: u32) -> bool {
    FROZEN.load(Ordering::Acquire) && SHARED.lock().mailbox(pid).is_some_and(|b| b.frozen)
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
        for b in s.boxes.iter_mut().filter(|b| b.kind != window::STATUS_BAR) {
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
/// Process `pid` stopped by the system for `why` (its frames past the
/// players' budget, ...): it ends with that as its result, and the user is
/// told as of a fault.
pub fn kill_for(pid: u32, why: String) {
    {
        let mut s = SHARED.lock();
        if let Some(p) = s.procs.iter_mut().find(|p| p.pid == pid && p.running && !p.kill) {
            p.why = Some(why);
        }
    }
    kill(Some(pid));
}

/// What the user is told when app `app` stops by `result` (a fault, an
/// exception no handler took, the system's reason): made here, from its
/// package's label, not by the process.
pub fn stopped_notice(app: &str, result: &str) -> String {
    let label = crate::apps::info(app).map(|p| p.label).filter(|l| !l.is_empty()).unwrap_or_else(|| app.into());
    let reason = result.strip_prefix("uncaught ").unwrap_or(result);
    format!("{label} has stopped
{reason}")
}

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

/// A message for process `pid`'s looper: the pid it went to. None: to
/// the app in front (the window manager's focus; before any app has a
/// window, the newest).
pub fn send(pid: Option<u32>, msg: Msg) -> Result<u32, &'static str> {
    // (not under `SHARED`: the two locks are never held together)
    let pid = pid.or_else(crate::display::focus);
    let (pid, waker) = {
        let mut s = SHARED.lock();
        let pid = match pid {
            Some(p) => p,
            None => s.newest_app().ok_or("no process runs")?,
        };
        let b = s.mailbox(pid).ok_or("no such process")?;
        if b.msgs.len() >= INBOX && msg.binder.is_none() {
            // full (the app is busy): a finger's move gives way, and makes
            // way for anything else (a down or an up is never lost to them)
            let moved = b.msgs.iter().position(|m| m.what == TOUCH_MOVE);
            match moved {
                Some(i) if msg.what != TOUCH_MOVE => {
                    b.msgs.remove(i);
                }
                _ => {
                    DROPPED.fetch_add(1, Ordering::Relaxed);
                    return Err("its queue is full");
                }
            }
            DROPPED.fetch_add(1, Ordering::Relaxed);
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

/// Process `pid`'s HTTP request `id` has its outcome (`net`'s clients):
/// to its mailbox, however full (the app waits for it).
pub fn http_done(pid: u32, id: u32, outcome: ferrite_net::Outcome) {
    let waker = {
        let mut s = SHARED.lock();
        let Some(b) = s.mailbox(pid) else { return };
        let mut msg = Msg::new(0, 0, None);
        msg.http = Some((id, outcome));
        b.msgs.push_back(msg);
        SENT.fetch_add(1, Ordering::Release);
        let (at, waker) = (b.at, b.waker.take());
        s.rewake(at);
        waker
    };
    if let Some(w) = waker {
        w.wake();
    }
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
                window::STATUS_BAR => 0,
                _ => INSET_TOP.load(Ordering::Relaxed),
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

/// Whether process `pid` has mail it hasn't taken (a message, its window's state changed), or
/// is killed: its first thread, sleeping while another runs, is to run.
pub fn pending(pid: u32) -> bool {
    let mut s = SHARED.lock();
    let killed = s.procs.iter().any(|p| p.pid == pid && p.kill);
    killed || s.mailbox(pid).is_some_and(|b| !b.frozen && (!b.msgs.is_empty() || b.changed))
}

/// Whether waiting process `pid` is to run: a message or a kill came, or
/// its window's state changed (otherwise `waker` is woken when one does).
pub fn poll_wake(pid: u32, waker: &Waker) -> bool {
    let mut s = SHARED.lock();
    let killed = s.procs.iter().any(|p| p.pid == pid && p.kill);
    match s.mailbox(pid) {
        Some(b) if b.poked && !b.frozen => {
            b.poked = false;
            true
        }
        Some(b) if !killed && (b.frozen || b.msgs.is_empty() && !b.changed) => {
            match &mut b.waker {
                Some(w) => w.clone_from(waker),
                None => b.waker = Some(waker.clone()),
            }
            false
        }
        _ => true,
    }
}

/// Something process `pid` waits for is done (a connection's op, any core): its task woken
/// to look, as by mail.
pub fn poke(pid: u32) {
    let waker = {
        let mut s = SHARED.lock();
        let Some(b) = s.mailbox(pid) else { return };
        b.poked = true;
        let (at, waker) = (b.at, b.waker.take());
        s.rewake(at);
        waker
    };
    if let Some(w) = waker {
        w.wake();
    }
}

/// Whether a process waiting on core `at` (index in [`CORES`]) is due at
/// `now` (µs): the one running there then yields to it.
pub fn woken(at: usize, now: u64) -> bool {
    NEXT_WAKE[at].load(Ordering::Acquire) <= now
}

pub fn restart(mode: BootMode) {
    let v = if mode == LOADER { 2 } else { 1 };
    RESTART.store(v, Ordering::Release);
}

/// CPU0: the restart asked for, if any.
pub fn restart_requested() -> Option<BootMode> {
    match RESTART.load(Ordering::Acquire) {
        0 => None,
        2 => Some(LOADER),
        _ => Some(BootMode::Normal),
    }
}

/// Process `pid`'s threads now ([`Info::threads`]).
pub fn set_threads(pid: u32, threads: [u32; 3]) {
    if let Some(p) = SHARED.lock().procs.iter_mut().find(|p| p.pid == pid) {
        p.threads = threads;
    }
}

/// Process `pid` has run `steps` instructions in `busy_us` so far;
/// whether it is to end.
pub fn progress(pid: u32, steps: u64, busy_us: u64) -> bool {
    let mut s = SHARED.lock();
    match s.procs.iter_mut().find(|p| p.pid == pid) {
        Some(p) => {
            p.steps = steps;
            p.busy_us = busy_us;
            p.kill
        }
        None => true,
    }
}

/// Binder's registry (`ferrite_abi::binder`): every process's services, handles and
/// transactions; what it says is delivered to their mailboxes.
static BINDER: SpinLock<ferrite_abi::binder::Registry> = SpinLock::new(ferrite_abi::binder::Registry::new());

/// Process `pid`'s Binder call (`System::binder`, in user mode or in the kernel).
pub fn binder(pid: u32, call: ferrite_abi::binder::Call) -> ferrite_abi::msg::Answer {
    use ferrite_abi::binder::Call;
    use ferrite_abi::msg::Answer;
    let (answer, out) = {
        let mut r = BINDER.lock();
        match call {
            Call::AddService(name, id) => (Answer::Bool(r.add_service(pid, &name, id)), Vec::new()),
            Call::GetService(name) => (Answer::OptU32(r.get_service(pid, &name)), Vec::new()),
            Call::Transact { target, code, data, refs, oneway } => match r.transact(pid, target, code, data, &refs, oneway) {
                Ok((txn, out)) => (Answer::I64(i64::from(txn)), out),
                Err(e) => (Answer::I64(i64::from(e)), Vec::new()),
            },
            Call::Reply(txn, outcome) => (Answer::Unit, r.reply(pid, txn, outcome)),
            Call::Release(h, n) => (Answer::Unit, r.release(pid, h, n)),
        }
    };
    binder_deliver(out);
    answer
}

/// What the registry says, to the mailboxes (a transaction to a process gone: its caller
/// answered `Dead`).
fn binder_deliver(mut out: ferrite_abi::binder::Out) {
    while !out.is_empty() {
        let mut more = Vec::new();
        for (to, e) in out {
            let txn = match e {
                ferrite_abi::binder::Event::Transaction { txn, oneway: false, .. } => Some(txn),
                _ => None,
            };
            let mut m = Msg::new(0, 0, None);
            m.binder = Some(e);
            if send(Some(to), m).is_err()
                && let Some(t) = txn
            {
                more.extend(BINDER.lock().undeliverable(t));
            }
        }
        out = more;
    }
}

/// CPU0: process `pid` has ended with `result`.
///
/// Killed by the system ([`kill_for`]): its reason is the result, and the
/// user is told.
pub fn ended(pid: u32, steps: u64, result: String) {
    let mut s = SHARED.lock();
    let mut told = None;
    if let Some(p) = s.procs.iter_mut().find(|p| p.pid == pid) {
        p.running = false;
        p.steps = steps;
        p.result = match p.why.take() {
            Some(why) if result == "killed" => {
                told = Some((p.app.clone(), why.clone()));
                why
            }
            _ => result,
        };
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
    drop(s);
    // (those waiting for it answered, its handles let go, its nodes' holders told)
    let out = BINDER.lock().ended(pid);
    binder_deliver(out);
    if let Some((app, why)) = told {
        notice(stopped_notice(&app, &why));
    }
}

/// A notice for the user (an app stopped: a title, a line, the reason):
/// the display gives it to the app in front once the window manager has
/// the windows as they are now (`Input.Notice`, `NoticeError`: a Window
/// shows it as an error dialog).
pub fn notice(text: String) {
    SHARED.lock().notices.push(text);
    FRAME.signal(());
}

/// The notices given since, taken.
pub fn take_notices() -> Vec<String> {
    core::mem::take(&mut SHARED.lock().notices)
}

/// Running apps (asked for or started); not the status bar.
pub fn running() -> usize {
    let s = SHARED.lock();
    s.procs
        .iter()
        .filter(|p| p.running && p.kind == window::APP)
        .count()
}

/// The running process of package `app` (the newest), if one runs.
pub fn running_app(app: &str) -> Option<u32> {
    let s = SHARED.lock();
    let p = s.procs.iter().rev().find(|p| p.running && !p.kill && p.app == app);
    p.map(|p| p.pid)
}

/// Every process known: running ones and the last ended ones.
pub fn list() -> Vec<Info> {
    SHARED.lock().procs.clone()
}
