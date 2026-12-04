//! Threads in a native library (docs/plan.md, step 11): the process's threads take turns on
//! its core (one runs at a time: a thread to do work beside the app's looper, not to do it
//! faster). None may use an [`Env`](crate::Env): the VM is the thread's the native was called
//! on. [`spawn`] (feature `alloc`), [`Mutex`], [`sleep_us`], the kernel's `WAIT` / `WAKE`.

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicU32, Ordering};

use ferrite_abi::{Error, call};

use crate::sys::{syscall, syscall4};

/// A stack's size when nothing says: 64 KiB.
pub const STACK: usize = 64 * 1024;

fn result(r0: u32) -> Result<u32, Error> {
    match Error::of(r0 as i32) {
        Some(e) => Err(e),
        None => Ok(r0),
    }
}

/// The calling thread's id (the process's first: 0).
pub fn id() -> u32 {
    syscall(call::THREAD_ID, [0; 3]).0
}

/// Waits `us` µs (the others run meanwhile).
pub fn sleep_us(us: u64) {
    let t = crate::sys::time_us() + us;
    syscall(call::SLEEP, [t as u32, (t >> 32) as u32, 0]);
}

/// Lets the others run first.
pub fn yield_now() {
    syscall(call::YIELD, [0; 3]);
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

/// A new thread running `entry(a0, a1)` on `stack` bytes (whole pages); `entry` ends it by
/// [`exit`]. Its id.
pub fn spawn_raw(entry: extern "C" fn(u32, u32) -> !, a0: u32, a1: u32, stack: usize) -> Result<u32, Error> {
    result(syscall4(call::THREAD, [entry as usize as u32, a0, a1, stack as u32]).0)
}

/// Ends the calling thread with `code`.
pub fn exit(code: i32) -> ! {
    syscall(call::THREAD_EXIT, [code as u32, 0, 0]);
    loop {
        core::hint::spin_loop();
    }
}

/// Waits for thread `tid`'s end: its code.
pub fn join_raw(tid: u32) -> Result<i32, Error> {
    let r = syscall(call::JOIN, [tid, 0, 0]).0;
    match r as i32 == Error::Invalid as i32 {
        true => Err(Error::Invalid),
        false => Ok(r as i32),
    }
}

/// Thread `tid` forgotten when it ends.
pub fn detach(tid: u32) -> Result<(), Error> {
    result(syscall(call::DETACH, [tid, 0, 0]).0).map(drop)
}

/// A value behind a lock (the kernel's futex: no call while nobody waits).
pub struct Mutex<T> {
    /// 0 free, 1 held, 2 held and waited for
    state: AtomicU32,
    value: UnsafeCell<T>,
}

// SAFETY: the value is reached under the lock only.
unsafe impl<T: Send> Sync for Mutex<T> {}
// SAFETY: as a `T`.
unsafe impl<T: Send> Send for Mutex<T> {}

impl<T> Mutex<T> {
    pub const fn new(value: T) -> Mutex<T> {
        Mutex { state: AtomicU32::new(0), value: UnsafeCell::new(value) }
    }

    /// The value, once no other thread has it.
    pub fn lock(&self) -> MutexGuard<'_, T> {
        if self.state.compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed).is_err() {
            while self.state.swap(2, Ordering::Acquire) != 0 {
                let _ = wait(&self.state, 2, None);
            }
        }
        MutexGuard(self)
    }

    pub fn into_inner(self) -> T {
        self.value.into_inner()
    }
}

/// A [`Mutex`]'s value, held: let go when dropped.
pub struct MutexGuard<'a, T>(&'a Mutex<T>);

impl<T> Deref for MutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: the lock is held.
        unsafe { &*self.0.value.get() }
    }
}

impl<T> DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the lock is held, by this guard alone.
        unsafe { &mut *self.0.value.get() }
    }
}

impl<T> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        if self.0.state.swap(0, Ordering::Release) == 2 {
            wake(&self.0.state, 1);
        }
    }
}

#[cfg(feature = "alloc")]
pub use spawning::*;

#[cfg(feature = "alloc")]
mod spawning {
    use alloc::boxed::Box;
    use alloc::sync::Arc;
    use core::cell::UnsafeCell;

    use ferrite_abi::Error;

    use super::{STACK, detach, exit, join_raw, spawn_raw};

    /// A thread's result, for its [`JoinHandle`].
    struct Packet<T>(UnsafeCell<Option<T>>);

    // SAFETY: written by the thread before it ends, read by the joiner after it has.
    unsafe impl<T: Send> Sync for Packet<T> {}

    type Main = Box<dyn FnOnce() + Send>;

    extern "C" fn start(main: u32, _: u32) -> ! {
        // SAFETY: the box `spawn_with_stack` leaked for this thread.
        let main = unsafe { Box::from_raw(main as *mut Main) };
        main();
        exit(0)
    }

    /// A thread that runs `f`, on a stack of [`STACK`] bytes.
    pub fn spawn<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<JoinHandle<T>, Error> {
        spawn_with_stack(STACK, f)
    }

    /// A thread that runs `f`, on a stack of `stack` bytes (rounded up to whole pages).
    pub fn spawn_with_stack<T: Send + 'static>(
        stack: usize,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> Result<JoinHandle<T>, Error> {
        let packet = Arc::new(Packet(UnsafeCell::new(None)));
        let theirs = packet.clone();
        let main: Main = Box::new(move || {
            let v = f();
            // SAFETY: only this thread writes it, before it ends.
            unsafe { *theirs.0.get() = Some(v) };
        });
        let main = Box::into_raw(Box::new(main));
        match spawn_raw(start, main as u32, 0, stack.next_multiple_of(4096)) {
            Ok(tid) => Ok(JoinHandle { tid, packet, joined: false }),
            Err(e) => {
                // SAFETY: the thread never started: the box is still ours.
                drop(unsafe { Box::from_raw(main) });
                Err(e)
            }
        }
    }

    /// A thread [`spawn`]ed: its result when it ends ([`JoinHandle::join`]); detached if
    /// dropped first.
    pub struct JoinHandle<T> {
        tid: u32,
        packet: Arc<Packet<T>>,
        joined: bool,
    }

    impl<T> JoinHandle<T> {
        /// Its id.
        pub fn id(&self) -> u32 {
            self.tid
        }

        /// Waits for it to end: what `f` returned.
        pub fn join(mut self) -> Result<T, Error> {
            join_raw(self.tid)?;
            self.joined = true;
            // SAFETY: the thread has ended: nobody writes it any more.
            unsafe { (*self.packet.0.get()).take() }.ok_or(Error::Invalid)
        }
    }

    impl<T> Drop for JoinHandle<T> {
        fn drop(&mut self) {
            if !self.joined {
                let _ = detach(self.tid);
            }
        }
    }
}
