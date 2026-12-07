//! The VM's slow work on a kernel thread of the runtime's (docs/threads.md,
//! Phase 1.5; `ferrite_vm::offload`): an image decoded, an SQLite step, while
//! the VM's other green threads, the looper too, go on. One thread, made at
//! the first job (the zygote has none), the jobs in order, given the core as
//! each comes; each done wakes the looper if it waits (`ferrite_sys::net::poke`).

use alloc::collections::VecDeque;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU32, Ordering};

use ferrite_sys::thread::Lock;
use ferrite_vm::offload::{Job, Offload};

/// The thread's stack (SQLite's calls, a JPEG's decoder).
const STACK: usize = 256 * 1024;

struct Queue {
    jobs: VecDeque<Job>,
    started: bool,
}

struct Guarded(UnsafeCell<Queue>, Lock);

// SAFETY: the queue is touched under the lock only (`with`).
unsafe impl Sync for Guarded {}

static QUEUE: Guarded = Guarded(UnsafeCell::new(Queue { jobs: VecDeque::new(), started: false }), Lock::new());

/// Counts the jobs given: the thread waits on it.
static GIVEN: AtomicU32 = AtomicU32::new(0);

fn with<R>(f: impl FnOnce(&mut Queue) -> R) -> R {
    QUEUE.1.lock();
    // SAFETY: under the lock.
    let r = f(unsafe { &mut *QUEUE.0.get() });
    QUEUE.1.unlock();
    r
}

pub struct Worker;

pub static WORKER: Worker = Worker;

impl Offload for Worker {
    fn start(&self, job: Job) -> Result<(), Job> {
        let first = with(|q| {
            q.jobs.push_back(job);
            !core::mem::replace(&mut q.started, true)
        });
        if first {
            match ferrite_sys::thread::spawn_raw(run, 0, 0, STACK) {
                Ok(tid) => {
                    let _ = ferrite_sys::thread::detach(tid);
                }
                Err(_) => {
                    // (only the VM's thread gives jobs: it is the one just put)
                    let job = with(|q| {
                        q.started = false;
                        q.jobs.pop_back()
                    });
                    return Err(job.expect("offload: the job lost"));
                }
            }
        }
        GIVEN.fetch_add(1, Ordering::Release);
        ferrite_sys::thread::wake(&GIVEN, 1);
        // the core to it now: a short job is done when this thread has it back, and its green
        // thread goes on (`schedule`); a long one has it by turns
        ferrite_sys::yield_now();
        Ok(())
    }
}

extern "C" fn run(_: u32, _: u32) -> ! {
    loop {
        let seen = GIVEN.load(Ordering::Acquire);
        match with(|q| q.jobs.pop_front()) {
            Some(job) => {
                job();
                ferrite_sys::net::poke();
            }
            None => {
                let _ = ferrite_sys::thread::wait(&GIVEN, seen, None);
            }
        }
    }
}
