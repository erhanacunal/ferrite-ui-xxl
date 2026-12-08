//! A process's threads (docs/plan.md, step 11; `ferrite_abi::call::THREAD` and the calls
//! after it): on both process cores, two at a time (docs/threads.md, step 11). A [`Lock`] on
//! the kernel's `WAIT` / `WAKE` (a futex's: no call while nobody waits).

use core::sync::atomic::{AtomicU32, Ordering};

use crate::abi::{Error, call};
use crate::{result, syscall, syscall4};

/// A stack's size when nothing says: 64 KiB.
pub const STACK: usize = 64 * 1024;

/// A new thread running `entry(a0, a1)` on a stack of `stack` bytes (whole pages); `entry`
/// must end it by [`exit`] (it has nowhere to return to). Its id.
pub fn spawn_raw(entry: extern "C" fn(u32, u32) -> !, a0: u32, a1: u32, stack: usize) -> Result<u32, Error> {
    result(syscall4(call::THREAD, [entry as usize as u32, a0, a1, stack as u32]).0)
}

/// Ends the calling thread with `code` (its first: the process).
pub fn exit(code: i32) -> ! {
    syscall(call::THREAD_EXIT, [code as u32, 0, 0]);
    unreachable!("the kernel came back from THREAD_EXIT")
}

/// Waits for thread `tid` to end: its code.
pub fn join(tid: u32) -> Result<i32, Error> {
    let r = syscall(call::JOIN, [tid, 0, 0]).0;
    // (an exit code may look like an error: only Invalid is one here)
    match r as i32 == Error::Invalid as i32 {
        true => Err(Error::Invalid),
        false => Ok(r as i32),
    }
}

/// Thread `tid` forgotten when it ends.
pub fn detach(tid: u32) -> Result<(), Error> {
    result(syscall(call::DETACH, [tid, 0, 0]).0).map(drop)
}

/// The calling thread's id (its process's first: 0).
pub fn id() -> u32 {
    syscall(call::THREAD_ID, [0; 3]).0
}

/// Waits while `word` is `expected`, until [`wake`] or `us` µs (None: no time).
pub fn wait(word: &AtomicU32, expected: u32, us: Option<u32>) -> Result<(), Error> {
    let t = us.map_or(u32::MAX, |u| u.min(u32::MAX - 1));
    result(syscall(call::WAIT, [word.as_ptr() as u32, expected, t]).0).map(drop)
}

/// Wakes at most `n` threads waiting at `word`: how many.
pub fn wake(word: &AtomicU32, n: u32) -> u32 {
    syscall(call::WAKE, [word.as_ptr() as u32, n, 0]).0
}

#[repr(transparent)]
/// A lock: 0 free, 1 held, 2 held and waited for (Drepper's "Futexes Are Tricky", mutex 2).
pub struct Lock(AtomicU32);

impl Lock {
    pub const fn new() -> Lock {
        Lock(AtomicU32::new(0))
    }

    pub fn lock(&self) {
        if self.0.compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed).is_ok() {
            return;
        }
        while self.0.swap(2, Ordering::Acquire) != 0 {
            let _ = wait(&self.0, 2, None);
        }
    }

    pub fn unlock(&self) {
        if self.0.swap(0, Ordering::Release) == 2 {
            wake(&self.0, 1);
        }
    }
}

impl Default for Lock {
    fn default() -> Lock {
        Lock::new()
    }
}
