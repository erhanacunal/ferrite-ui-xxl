//! The language's threads' clock (docs/threads.md, step 7): a `preempted` VM counts no
//! instructions, so a kernel thread of the runtime's sets `ferrite_vm::threads::SWITCH`
//! (`request_switch`)
//! every `SLICE_US` while the program has several threads; `tc` and compiled code read it
//! where they branch back or call, and the VM gives the core to its next thread. With one
//! thread it waits on a futex, costing nothing. Made when the program first starts a thread
//! (a process with threads can't be the zygote: the app's copy makes it).

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use ferrite_sys::{println, thread};

/// A thread's slice of the core while there are several (the kernel's turn is 5 ms).
const SLICE_US: u64 = 10_000;
/// Its stack: it only sleeps and stores a word.
const STACK: usize = 16 * 1024;

/// 1 while the program has several threads.
static ARMED: AtomicU32 = AtomicU32::new(0);
static STARTED: AtomicBool = AtomicBool::new(false);

/// `Vm::on_threads`: the program has `n` threads now.
pub fn threads(n: usize) {
    let armed = u32::from(n > 1);
    if ARMED.swap(armed, Ordering::Relaxed) == armed {
        return;
    }
    if armed == 0 {
        return;
    }
    if !STARTED.swap(true, Ordering::Relaxed) {
        match thread::spawn_raw(tick, 0, 0, STACK) {
            Ok(tid) => {
                let _ = thread::detach(tid);
            }
            // (no thread: switched only where they wait)
            Err(e) => println!("no ticker for the threads: {e:?}"),
        }
    } else {
        thread::wake(&ARMED, 1);
    }
}

extern "C" fn tick(_: u32, _: u32) -> ! {
    loop {
        if ARMED.load(Ordering::Relaxed) == 0 {
            let _ = thread::wait(&ARMED, 0, None);
            continue;
        }
        ferrite_sys::sleep_us(SLICE_US);
        if ARMED.load(Ordering::Relaxed) != 0 {
            ferrite_vm::threads::request_switch();
        }
    }
}
