//! Work a host runs off the VM's thread (docs/threads.md, Phase 1.5): an
//! intrinsic's slow part (an image decoded, an SQLite step) on a thread of
//! the host's while only the green thread that asked waits (`Block::Job`),
//! the others (the looper too) going on. Only with another thread to run
//! and where the thread can wait; else, and without a host's [`Offload`],
//! it runs here as before. The work touches nothing of the VM's: what it
//! needs moved in, what it makes handed back.

use alloc::boxed::Box;
use alloc::sync::Arc;
use core::any::Any;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::threads::Block;
use crate::{Fault, Vm};

/// The bytes from which an image's decoding goes to the host's thread: a
/// smaller one decodes in less than the trip costs.
pub(crate) const WORTH: usize = 16 * 1024;

/// Work for a host's thread.
pub type Job = Box<dyn FnOnce() + Send>;

/// A host's threads for the VM's work (`Vm::offload`).
pub trait Offload: Sync {
    /// Run `job` on a thread of the host's, and once it has run wake the
    /// VM's looper if it waits (its `Slice::Wait`). Err: it can't now (the
    /// job back, run here).
    fn start(&self, job: Job) -> Result<(), Job>;
}

/// A job's outcome, from its thread to the VM's.
pub(crate) struct Pending {
    done: AtomicBool,
    out: UnsafeCell<Option<Box<dyn Any + Send>>>,
}

// SAFETY: `out` is written once by the job before `done` (Release) and read
// by the VM only after (Acquire).
unsafe impl Sync for Pending {}

impl Pending {
    pub(crate) fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    fn put(&self, v: Box<dyn Any + Send>) {
        // SAFETY: as `Sync` says: the job's only write, before `done`
        unsafe { *self.out.get() = Some(v) };
        self.done.store(true, Ordering::Release);
    }

    fn take(&self) -> Option<Box<dyn Any + Send>> {
        if !self.is_done() {
            return None;
        }
        // SAFETY: done: the job wrote it and is gone; the VM's alone now
        unsafe { (*self.out.get()).take() }
    }
}

/// The host's `Files`, for a job (`Vm::offload`'s contract: callable from
/// its threads).
struct HostFiles(&'static dyn crate::Files);

// SAFETY: a host that gives `Vm::offload` lets its `files` be called from
// the threads it runs jobs on (`user/rt`: its calls to the kernel one
// thread's at a time); without one the job runs here.
unsafe impl Send for HostFiles {}

impl Vm {
    /// `work` on the host's files, on its thread as [`run_off`](Self::run_off)
    /// runs it (a file call waits for the storage: the other threads go on
    /// meanwhile); None without files. The intrinsic runs again when it is
    /// done, and this gives its outcome then.
    pub(crate) fn files_off<T: Send + 'static>(
        &mut self,
        work: impl FnOnce(&dyn crate::Files) -> T + Send + 'static,
    ) -> Result<Option<T>, Fault> {
        if let Some(r) = self.job_result::<T>() {
            return r.map(Some);
        }
        let Some(f) = self.files else { return Ok(None) };
        let f = HostFiles(f);
        self.run_off(true, move || {
            let f = f;
            work(f.0)
        })
        .map(Some)
    }

    /// The running thread's job's outcome, if it has one: the intrinsic run
    /// again, its job done (still running: it waits again).
    pub(crate) fn job_result<T: 'static>(&mut self) -> Option<Result<T, Fault>> {
        let cur = self.threads.cur;
        let p = self.threads.list[cur].job.take()?;
        Some(match p.take() {
            Some(v) => {
                self.threads.list[cur].block = Block::None;
                v.downcast::<T>().map(|v| *v).map_err(|_| Fault::BadAccess)
            }
            None => {
                self.threads.list[cur].job = Some(p);
                Err(Fault::Blocked)
            }
        })
    }

    /// Run `work` on the host's thread if it is `worth` it and this thread
    /// can wait for it (`Err(Fault::Blocked)`: started; the intrinsic runs
    /// again when it is done, [`job_result`](Self::job_result) its outcome),
    /// else here.
    pub(crate) fn run_off<T: Send + 'static>(
        &mut self,
        worth: bool,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, Fault> {
        let p = Arc::new(Pending { done: AtomicBool::new(false), out: UnsafeCell::new(None) });
        let q = p.clone();
        let job: Job = Box::new(move || q.put(Box::new(work())));
        let job = match self.offload {
            Some(o) if worth && self.can_block && self.threads.list.len() > 1 => match o.start(job) {
                Ok(()) => {
                    self.threads.list[self.threads.cur].job = Some(p);
                    return Err(self.wait_for(Block::Job).err().unwrap_or(Fault::Blocked));
                }
                Err(job) => job,
            },
            _ => job,
        };
        job();
        let v = p.take().ok_or(Fault::BadAccess)?;
        v.downcast::<T>().map(|v| *v).map_err(|_| Fault::BadAccess)
    }
}
