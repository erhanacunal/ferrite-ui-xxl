//! Processes (docs/plan.md, phase 4): what CPU0 runs (`main.rs`: a task
//! per process on its embassy executor) and what CPU3 (`net.rs`) asks of
//! it: requests through a channel (a send wakes CPU0's executor: `SEV`),
//! the process table behind a spin lock.
//!
//! A process is an app's own VM (program, heap, frames); its task runs a
//! slice of [`SLICE`] instructions (`Vm::resume`), then yields to the
//! others, so an endless loop doesn't keep them from running, and a fault
//! ends only the process that made it. Ids (pids) count from 1 since boot.

use alloc::string::String;
use alloc::vec::Vec;

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::channel::Channel;
use exynos_4412_rs::drivers::power::BootMode;
use exynos_4412_rs::smp::SpinLock;

/// Instructions per turn: ~5 ms at 1400 MHz.
pub const SLICE: u64 = 200_000;
/// Processes running at once, at most (the task pool in `main.rs`).
pub const MAX: usize = 16;
/// Ended processes kept for `/api/status`.
const HISTORY: usize = 16;

pub enum Request {
    /// start package `app` as process `pid`
    Run {
        pid: u32,
        app: String,
    },
    Restart(BootMode),
}

/// CPU3 sends, CPU0's control task receives.
pub static REQUESTS: Channel<CriticalSectionRawMutex, Request, 8> = Channel::new();

#[derive(Clone)]
pub struct Info {
    pub pid: u32,
    pub app: String,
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
    last_pid: u32,
}

static SHARED: SpinLock<Shared> = SpinLock::new(Shared {
    procs: Vec::new(),
    last_pid: 0,
});

/// Asks for package `app` to run: its pid, or None when [`MAX`] run or
/// the requests are full.
pub fn run(app: &str) -> Option<u32> {
    let mut s = SHARED.lock();
    if s.procs.iter().filter(|p| p.running).count() >= MAX {
        return None;
    }
    let pid = s.last_pid + 1;
    REQUESTS
        .try_send(Request::Run {
            pid,
            app: app.into(),
        })
        .ok()?;
    s.last_pid = pid;
    s.procs.push(Info {
        pid,
        app: app.into(),
        running: true,
        steps: 0,
        result: String::new(),
        kill: false,
    });
    Some(pid)
}

/// Ends process `pid` (None: every one) after its current slice.
pub fn kill(pid: Option<u32>) {
    for p in SHARED.lock().procs.iter_mut() {
        if p.running && pid.is_none_or(|w| w == p.pid) {
            p.kill = true;
        }
    }
}

pub fn restart(mode: BootMode) {
    // full: a restart is already among them, or runs are; either way the
    // request isn't lost for long, and a restart can be asked again
    let _ = REQUESTS.try_send(Request::Restart(mode));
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
