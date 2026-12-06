//! Executable memory for the code the VM compiles (`ferrite_vm::aot::CodeMem`, docs/aot.md):
//! pages from `CODE_START` on, mapped to be written, the code copied, then made runnable
//! (the kernel makes the caches agree, `PROTECT`). Never written again.

use core::sync::atomic::{AtomicUsize, Ordering};
use ferrite_abi::{CODE_END, CODE_START, PAGE_SIZE, prot};

pub struct Code {
    /// where the next piece goes
    next: AtomicUsize,
}

pub static CODE: Code = Code { next: AtomicUsize::new(CODE_START) };

impl ferrite_vm::aot::CodeMem for Code {
    fn place(&self, code: &[u8]) -> Option<*const u8> {
        let len = code.len().div_ceil(PAGE_SIZE) * PAGE_SIZE;
        let at = self.next.load(Ordering::Relaxed);
        if len == 0 || at + len > CODE_END {
            return None;
        }
        ferrite_sys::map(at, len, prot::WRITE).ok()?;
        // SAFETY: pages just mapped, writable, this one's alone until protected below.
        unsafe { core::ptr::copy_nonoverlapping(code.as_ptr(), at as *mut u8, code.len()) };
        if ferrite_sys::protect(at, len, prot::EXEC).is_err() {
            let _ = ferrite_sys::unmap(at, len);
            return None;
        }
        self.next.store(at + len, Ordering::Relaxed);
        Some(at as *const u8)
    }
}
