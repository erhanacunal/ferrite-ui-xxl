//! `Ferrite.SharedMemory` in user mode (docs/plan.md, step 11): a region is the kernel's
//! (`call::SHARE_NEW`), mapped here between the program and the heap
//! (`ferrite_abi::SHARES_START..SHARES_END`); given to another process with a message
//! (`msg::Call::SendShared`), which maps the handle it gets (`msg::Event::Shared`) the same.
//! Unmapped and let go when the VM no longer has it.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::sync::atomic::AtomicU8;

use ferrite_abi::msg::{Answer, Call};
use ferrite_sys::abi::{SHARES_END, SHARES_START, call, prot};
use ferrite_sys::thread::Lock;
use ferrite_sys::{result, syscall};
use ferrite_vm::memory::{Memory, Region, Shares};

/// The free spans of the regions' addresses (start, length), under a lock.
struct Spans(UnsafeCell<Vec<(usize, usize)>>, Lock);

// SAFETY: touched under the lock only.
unsafe impl Sync for Spans {}

static FREE: Spans = Spans(UnsafeCell::new(Vec::new()), Lock::new());

fn spans<R>(f: impl FnOnce(&mut Vec<(usize, usize)>) -> R) -> R {
    FREE.1.lock();
    // SAFETY: under the lock.
    let v = unsafe { &mut *FREE.0.get() };
    if v.is_empty() && v.capacity() == 0 {
        v.push((SHARES_START, SHARES_END - SHARES_START));
    }
    let r = f(v);
    FREE.1.unlock();
    r
}

/// `len` bytes of the regions' addresses (first fit).
fn take(len: usize) -> Option<usize> {
    spans(|v| {
        let i = v.iter().position(|s| s.1 >= len)?;
        let at = v[i].0;
        v[i] = (at + len, v[i].1 - len);
        if v[i].1 == 0 {
            v.remove(i);
        }
        Some(at)
    })
}

/// `at..at + len` free again (joined to its neighbours).
fn give(at: usize, len: usize) {
    spans(|v| {
        let i = v.partition_point(|s| s.0 < at);
        v.insert(i, (at, len));
        if i + 1 < v.len() && v[i].0 + v[i].1 == v[i + 1].0 {
            v[i].1 += v[i + 1].1;
            v.remove(i + 1);
        }
        if i > 0 && v[i - 1].0 + v[i - 1].1 == v[i].0 {
            v[i - 1].1 += v[i].1;
            v.remove(i);
        }
    })
}

/// A region mapped here.
pub struct Mapped {
    at: usize,
    len: usize,
    handle: u32,
}

impl Mapped {
    /// Handle `handle` (`len` bytes) mapped, to write or only to read.
    fn map(handle: u32, len: usize, writable: bool) -> Option<Mapped> {
        let at = take(len);
        let mapped = at.and_then(|at| {
            let p = if writable { prot::WRITE } else { prot::READ };
            result(syscall(call::SHARE_MAP, [handle, at as u32, p]).0).ok()?;
            Some(Mapped { at, len, handle })
        });
        if mapped.is_none() {
            if let Some(at) = at {
                give(at, len);
            }
            syscall(call::SHARE_CLOSE, [handle, 0, 0]);
        }
        mapped
    }
}

impl Memory for Mapped {
    fn bytes(&self) -> &[AtomicU8] {
        // SAFETY: the region's pages, mapped at `at` while this lives (page-aligned).
        unsafe { core::slice::from_raw_parts(self.at as *const AtomicU8, self.len) }
    }

    fn id(&self) -> u32 {
        self.handle
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        let _ = ferrite_sys::unmap(self.at, self.len);
        syscall(call::SHARE_CLOSE, [self.handle, 0, 0]);
        give(self.at, self.len);
    }
}

/// The region a message brought (`msg::Event::Shared`), mapped.
pub fn received(handle: u32, len: u32, writable: bool) -> Option<Region> {
    let m = Mapped::map(handle, len as usize, writable)?;
    Some(Region { memory: Arc::new(m), writable })
}

/// The VM's [`Shares`] here: the kernel's regions.
pub struct Kernel;

pub static KERNEL: Kernel = Kernel;

impl Shares for Kernel {
    fn create(&self, len: usize) -> Option<Arc<dyn Memory>> {
        let handle = result(syscall(call::SHARE_NEW, [len as u32, 0, 0]).0).ok()?;
        Some(Arc::new(Mapped::map(handle, len, true)?))
    }

    fn send(&self, to: u32, what: i32, arg: i32, text: Option<&str>, memory: &Arc<dyn Memory>, writable: bool) -> bool {
        let call = Call::SendShared(to, what, arg, text.map(alloc::string::String::from), memory.id(), writable);
        matches!(Answer::decode(&crate::transport(&call.encode())), Some(Answer::Bool(true)))
    }
}
