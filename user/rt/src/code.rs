//! Executable memory for the code the VM compiles (`ferrite_vm::aot::CodeMem`, docs/aot.md):
//! pieces one after another from `CODE_START` on, each method's as it is first run. A piece
//! is written with its pages writable (the last one's code can't run meanwhile: nothing
//! compiled runs while the VM compiles, on the looper's thread), then they are made runnable
//! again (the kernel makes the caches agree, `PROTECT`): written or run, never both.

use core::sync::atomic::{AtomicUsize, Ordering};
use ferrite_abi::{CODE_END, CODE_START, PAGE_SIZE, prot};

pub struct Code {
    /// where the next piece goes
    next: AtomicUsize,
    /// the end of the pages mapped
    mapped: AtomicUsize,
}

pub static CODE: Code = Code { next: AtomicUsize::new(CODE_START), mapped: AtomicUsize::new(CODE_START) };

impl ferrite_vm::aot::CodeMem for Code {
    fn place(&self, code: &[u8]) -> Option<*const u8> {
        let at = self.next.load(Ordering::Relaxed);
        let end = at + code.len();
        if code.is_empty() || end > CODE_END {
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
