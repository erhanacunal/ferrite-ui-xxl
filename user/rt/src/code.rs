//! Executable memory for the code the VM compiles (`ferrite_vm::aot::CodeMem`, docs/aot.md):
//! pieces one after another from `CODE_START` on, each method's as it is first run. A piece
//! is written with its pages writable (the last one's code can't run meanwhile: nothing
//! compiled runs while the VM compiles, on the looper's thread), then they are made runnable
//! again (the kernel makes the caches agree, `PROTECT`): written or run, never both.
//! So each VM has pages of its own: the main one's [`CODE`], the first half of the region;
//! an isolate's a slice of the other half ([`take`], given back when it ends): a page made
//! writable for one VM's piece is never one another VM's code runs on.

use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use ferrite_abi::{CODE_END, CODE_START, PAGE_SIZE, prot};

pub struct Code {
    start: usize,
    end: usize,
    /// where the next piece goes
    next: AtomicUsize,
    /// the end of the pages mapped
    mapped: AtomicUsize,
}

impl Code {
    const fn new(start: usize, end: usize) -> Code {
        Code { start, end, next: AtomicUsize::new(start), mapped: AtomicUsize::new(start) }
    }
}

const HALF: usize = CODE_START + (CODE_END - CODE_START) / 2;
/// An isolate's slice.
const SLICE: usize = (CODE_END - HALF) / SLOTS.len();

/// The main VM's.
pub static CODE: Code = Code::new(CODE_START, HALF);

static SLOTS: [Code; 8] = {
    let mut s = [const { Code::new(0, 0) }; 8];
    let mut i = 0;
    while i < s.len() {
        s[i] = Code::new(HALF + i * SLICE, HALF + (i + 1) * SLICE);
        i += 1;
    }
    s
};

/// The slots taken, a bit each.
static TAKEN: AtomicU32 = AtomicU32::new(0);

/// A slice for an isolate's VM (none: all taken; it stays interpreted): its pieces from its
/// start again (the code there was a VM's that has ended).
pub fn take() -> Option<&'static Code> {
    let mut taken = TAKEN.load(Ordering::Acquire);
    loop {
        let i = (!taken).trailing_zeros() as usize;
        if i >= SLOTS.len() {
            return None;
        }
        match TAKEN.compare_exchange_weak(taken, taken | 1 << i, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => {
                SLOTS[i].next.store(SLOTS[i].start, Ordering::Relaxed);
                return Some(&SLOTS[i]);
            }
            Err(t) => taken = t,
        }
    }
}

/// `take`'s slice back, its VM gone.
pub fn give_back(code: &'static Code) {
    if let Some(i) = SLOTS.iter().position(|s| core::ptr::eq(s, code)) {
        TAKEN.fetch_and(!(1 << i), Ordering::Release);
    }
}

impl ferrite_vm::aot::CodeMem for Code {
    fn place(&self, code: &[u8]) -> Option<*const u8> {
        let at = self.next.load(Ordering::Relaxed);
        let end = at + code.len();
        if code.is_empty() || end > self.end {
            return None;
        }
        let first = at & !(PAGE_SIZE - 1);
        let mapped = self.mapped.load(Ordering::Relaxed);
        let last = end.div_ceil(PAGE_SIZE) * PAGE_SIZE;
        // the last page mapped, if the piece starts in it, back to writable; new ones mapped
        if first < mapped {
            ferrite_sys::protect(first, mapped - first, prot::WRITE).ok()?;
        }
        if last > mapped {
            ferrite_sys::map(mapped, last - mapped, prot::WRITE).ok()?;
            self.mapped.store(last, Ordering::Relaxed);
        }
        // SAFETY: pages mapped writable above, this one's alone until protected below.
        unsafe { core::ptr::copy_nonoverlapping(code.as_ptr(), at as *mut u8, code.len()) };
        ferrite_sys::protect(first, last - first, prot::EXEC).ok()?;
        self.next.store(end, Ordering::Relaxed);
        Some(at as *const u8)
    }
}
