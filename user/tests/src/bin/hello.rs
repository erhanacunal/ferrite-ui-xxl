//! The calls, each tried: printing, time, sleep, the shared clocks, memory mapped, written,
//! unmapped, code written then run (twice: the caches follow), and what must be refused.
//! Exit code: the failures.

#![no_std]
#![no_main]

use ferrite_sys::abi::{Error, call, prot};
use ferrite_sys::{println, syscall};

ferrite_sys::entry!(main);

const HEAP: usize = 0x3000_0000;
const CODE: usize = 0x3100_0000;

fn main() -> i32 {
    println!("hello from user mode");
    let mut failures = 0;
    let mut check = |ok: bool, what: &str| {
        println!("  {} {what}", if ok { "ok  " } else { "FAIL" });
        failures += u32::from(!ok);
    };

    let t0 = ferrite_sys::time_us();
    ferrite_sys::sleep_us(100_000);
    let slept = ferrite_sys::time_us() - t0;
    println!("  slept {slept} us");
    check((100_000..150_000).contains(&slept), "sleep 100 ms");
    let c = ferrite_sys::clocks();
    println!("  shared page: frame {} us, vsync at {} us, wall offset {} s", c.frame_us, c.vsync_us, c.wall_offset_us / 1_000_000);
    check(c.frame_us > 0, "the shared page's clocks");

    const LEN: usize = 64 * 1024;
    check(ferrite_sys::map(HEAP, LEN, prot::WRITE).is_ok(), "map 64 KiB");
    // SAFETY: mapped just now, read and write, nothing else uses it.
    let mem = unsafe { core::slice::from_raw_parts_mut(HEAP as *mut u32, LEN / 4) };
    check(mem.iter().all(|&w| w == 0), "zeroed");
    for (i, w) in mem.iter_mut().enumerate() {
        *w = i as u32 * 3;
    }
    let sum: u64 = mem.iter().map(|&w| u64::from(w)).sum();
    check(sum == (0..LEN as u64 / 4).map(|i| i * 3).sum::<u64>(), "written and read back");
    check(ferrite_sys::map(HEAP, 4096, prot::WRITE) == Err(Error::Exists), "mapped twice: refused");
    check(ferrite_sys::map(0x3200_0000, 4096, prot::WRITE | prot::EXEC) == Err(Error::Invalid), "write and run: refused");
    check(ferrite_sys::map(0x4000_0000, 4096, prot::WRITE) == Err(Error::Invalid), "the kernel's addresses: refused");
    check(ferrite_sys::map(0x2FFF_F000, 8192, prot::WRITE) == Err(Error::Exists), "over a mapped page: refused");
    let (r, _) = syscall(call::LOG, [0x4000_8000, 16, 0]);
    check(r as i32 == Error::Fault as i32, "log of the kernel's memory: refused");
    let (r, _) = syscall(99, [0; 3]);
    check(r as i32 == Error::NoCall as i32, "no such call");
    check(ferrite_sys::unmap(HEAP, LEN).is_ok(), "unmap");
    check(ferrite_sys::unmap(HEAP, 4096) == Err(Error::Invalid), "unmap again: refused");
    check(ferrite_sys::unmap(ferrite_sys::abi::SHARED_VA, 4096) == Err(Error::Invalid), "unmap the shared page: refused");

    // code written, then run: mov r0, #n; bx lr
    check(ferrite_sys::map(CODE, 4096, prot::WRITE).is_ok(), "map a page for code");
    let run = |n: u32| -> u32 {
        // SAFETY: the page is this program's, writable now.
        unsafe { core::ptr::write_volatile(CODE as *mut [u32; 2], [0xE3A0_0000 | n, 0xE12F_FF1E]) };
        if ferrite_sys::protect(CODE, 4096, prot::EXEC).is_err() {
            return 0;
        }
        // SAFETY: the page holds a whole AAPCS function now, executable.
        let f: extern "C" fn() -> u32 = unsafe { core::mem::transmute(CODE) };
        let r = f();
        let _ = ferrite_sys::protect(CODE, 4096, prot::WRITE);
        r
    };
    check(run(42) == 42, "code written and run");
    check(run(43) == 43, "rewritten and run again");

    if failures == 0 {
        println!("hello: all passed");
    } else {
        println!("hello: {failures} failed");
    }
    failures as i32
}
