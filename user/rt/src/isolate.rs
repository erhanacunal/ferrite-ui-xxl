//! Isolates on kernel threads of the runtime's (docs/threads.md, step 13;
//! `ferrite_vm::isolate`): each its own thread, which the kernel runs on the
//! process's other core while this one's looper has its own (step 11). The
//! thread waits on its link's word (a futex) while its isolate has nothing to
//! run; what it sends wakes the looper (`ferrite_sys::net::poke`). Its loops
//! compiled as the main VM's are (`vm.aot`), into a slice of the code region of
//! its own (`code::take`); without the app's native libraries (their calls are
//! the main VM's thread's): `Ferrite.Debug` only.

use alloc::boxed::Box;
use core::sync::atomic::{AtomicBool, Ordering};

use ferrite_format::MethodDef;
use ferrite_vm::isolate::{Job, Runner};
use ferrite_vm::{Fault, Heap, Host, Native, Natives, Vm};

/// An isolate's thread's stack (the interpreter's calls into natives, SQLite's).
const STACK: usize = 256 * 1024;

/// The main VM compiles its loops (`vm.aot`): its isolates do too.
pub static COMPILED: AtomicBool = AtomicBool::new(false);

pub struct Threads;

pub static RUNNER: Threads = Threads;

impl Runner for Threads {
    fn run(&self, job: Job) -> Result<(), Job> {
        let job = Box::into_raw(Box::new(job));
        match ferrite_sys::thread::spawn_raw(run, job as u32, 0, STACK) {
            Ok(tid) => {
                let _ = ferrite_sys::thread::detach(tid);
                Ok(())
            }
            // SAFETY: not given to a thread: still this one's
            Err(_) => Err(*unsafe { Box::from_raw(job) }),
        }
    }

    fn wake(&self, word: &core::sync::atomic::AtomicU32) {
        ferrite_sys::thread::wake(word, 1);
    }
}

extern "C" fn run(job: u32, _: u32) -> ! {
    // SAFETY: `Threads::run`'s box, given to this thread alone
    let mut job = *unsafe { Box::from_raw(job as *mut Job) };
    let code = if COMPILED.load(Ordering::Relaxed) { crate::code::take() } else { None };
    if let Some(c) = code {
        job.vm().compile(c, cfg!(target_feature = "virtualization"));
    }
    job.run(&mut Plain, |word, seen, until| {
        let us = match until {
            u64::MAX => None,
            t => Some(t.saturating_sub(ferrite_sys::time_us()).min(u64::from(u32::MAX)) as u32),
        };
        if us != Some(0) {
            let _ = ferrite_sys::thread::wait(word, seen, us);
        }
    });
    // (its VM gone, and its code with it)
    if let Some(c) = code {
        crate::code::give_back(c);
    }
    ferrite_sys::thread::exit(0)
}

/// An isolate's host: the runtime's `Ferrite.Debug`; a native library's method refused.
struct Plain;

impl Natives for Plain {
    // (resolved when the program was linked, by the runtime's own host)
    fn resolve(&mut self, _: &str, _: &str) -> Option<Native> {
        None
    }

    fn resolve_method(&mut self, _: &str, _: &str, _: &MethodDef) -> Option<Native> {
        None
    }
}

impl Host for Plain {
    fn call(&mut self, id: u32, args: &[u32], heap: &mut Heap) -> Result<u32, Fault> {
        crate::debug(id, args, heap)
    }

    fn call_vm(&mut self, id: u32, args: &[u32], vm: &mut Vm) -> Result<u32, Fault> {
        if id & crate::native::BOUND != 0 {
            return Err(Fault::InIsolate);
        }
        self.call(id, args, &mut vm.heap)
    }
}
