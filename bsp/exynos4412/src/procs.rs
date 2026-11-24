//! Processes (docs/plan.md, phase 4a): what CPU0's scheduler (`main.rs`)
//! runs and what CPU3 (`net.rs`) asks of it, shared behind a spin lock.
//!
//! A process is an app's own VM (program, heap, frames); CPU0 gives each
//! running one a slice of [`SLICE`] instructions in turn (`Vm::resume`), so
//! an endless loop doesn't keep the others from running, and a fault ends
//! only the process that made it. Ids (pids) count from 1 since boot.

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;

use exynos_4412_rs::drivers::power::BootMode;
use exynos_4412_rs::smp::SpinLock;

/// Instructions per turn: ~5 ms at 1400 MHz.
pub const SLICE: u64 = 200_000;
/// Processes running at once, at most.
pub const MAX: usize = 16;
/// Ended processes kept for `/api/status`.
const HISTORY: usize = 16;

pub enum Request {
    /// start package `app` as process `pid`
    Run {
        pid: u32,
        app: String,
    },
    /// end process `pid` (None: every one)
    Kill(Option<u32>),
    Restart(BootMode),
}

#[derive(Clone)]
pub struct Info {
    pub pid: u32,
    pub app: String,
    pub running: bool,
    pub steps: u64,
    /// "" while it runs; then "ok", "killed", a fault or a load error
    pub result: String,
}

struct Shared {
    requests: VecDeque<Request>,
    /// running ones, then the last ended ones
    procs: Vec<Info>,
    last_pid: u32,
}

static SHARED: SpinLock<Shared> = SpinLock::new(Shared {
    requests: VecDeque::new(),
    procs: Vec::new(),
    last_pid: 0,
});

/// Asks for package `app` to run: its pid, or None when [`MAX`] run.
pub fn run(app: &str) -> Option<u32> {
    let mut s = SHARED.lock();
    if s.procs.iter().filter(|p| p.running).count() >= MAX {
        return None;
    }
    s.last_pid += 1;
    let pid = s.last_pid;
    s.procs.push(Info {
        pid,
        app: app.into(),
        running: true,
        steps: 0,
        result: String::new(),
    });
    s.requests.push_back(Request::Run {
        pid,
        app: app.into(),
    });
    Some(pid)
}

pub fn kill(pid: Option<u32>) {
    SHARED.lock().requests.push_back(Request::Kill(pid));
}

pub fn restart(mode: BootMode) {
    SHARED.lock().requests.push_back(Request::Restart(mode));
}

/// CPU0: the requests waiting.
pub fn take() -> Vec<Request> {
    SHARED.lock().requests.drain(..).collect()
}

/// CPU0: process `pid` has run `steps` instructions so far.
pub fn progress(pid: u32, steps: u64) {
    if let Some(p) = SHARED.lock().procs.iter_mut().find(|p| p.pid == pid) {
        p.steps = steps;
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

/// Every process known: running ones and the last ended ones.
pub fn list() -> Vec<Info> {
    SHARED.lock().procs.clone()
}
