//! Shared regions (docs/plan.md, step 11; `call::SHARE_NEW` ...): one mapped twice is the same
//! pages (a write through one seen through the other, never copied); a size refused; never
//! made runnable; a closed handle gone while its mappings stay; 64 handles at most.

#![no_std]
#![no_main]

use ferrite_sys::abi::{Error, PAGE_SIZE, SHARES_START, call, prot};
use ferrite_sys::{println, protect, result, syscall, unmap};

ferrite_sys::entry!(main);

fn check(what: &str, ok: bool) -> bool {
    println!("share: {what}: {}", if ok { "ok" } else { "FAILED" });
    ok
}

fn new(len: usize) -> Result<u32, Error> {
    result(syscall(call::SHARE_NEW, [len as u32, 0, 0]).0)
}

fn map(h: u32, at: usize, p: u32) -> Result<u32, Error> {
    result(syscall(call::SHARE_MAP, [h, at as u32, p]).0)
}

fn main() -> i32 {
    let len = 4 * PAGE_SIZE;
    let (a, b) = (SHARES_START, SHARES_START + 0x10_0000);
    let mut ok = check("a size refused", new(100) == Err(Error::Invalid) && new(0) == Err(Error::Invalid));
    let Ok(h) = new(len) else {
        println!("share: no region");
        return 1;
    };
    ok &= check("mapped twice", map(h, a, prot::WRITE).is_ok() && map(h, b, prot::READ).is_ok());
    let (wa, rb) = (a as *mut u32, b as *const u32);
    // SAFETY: both mapped above, `len` bytes each, the same pages.
    unsafe {
        core::ptr::write_volatile(wa.add(1000), 0xC0FFEE);
        core::ptr::write_volatile(wa.add(3 * 1024), 7);
    }
    let seen = unsafe { (core::ptr::read_volatile(rb.add(1000)), core::ptr::read_volatile(rb.add(3 * 1024))) };
    ok &= check("one page, two places", seen == (0xC0FFEE, 7));
    ok &= check("never run", protect(a, len, prot::EXEC) == Err(Error::NotPermitted));
    ok &= check("on a mapping", map(h, a, prot::READ) == Err(Error::Exists));
    ok &= check("closed", syscall(call::SHARE_CLOSE, [h, 0, 0]).0 == 0 && map(h, b + len, prot::READ) == Err(Error::Invalid));
    // SAFETY: still mapped (closing the handle leaves them).
    ok &= check("its mappings stay", unsafe { core::ptr::read_volatile(rb.add(1000)) } == 0xC0FFEE);
    ok &= check("unmapped", unmap(a, len).is_ok() && unmap(b, len).is_ok());
    let handles: [Result<u32, Error>; 65] = core::array::from_fn(|_| new(PAGE_SIZE));
    let made = handles.iter().filter(|h| h.is_ok()).count();
    ok &= check("64 handles at most", made == 64 && handles[64] == Err(Error::TooMany));
    println!("share: {}", if ok { "all ok" } else { "something FAILED" });
    if ok { 0 } else { 1 }
}
