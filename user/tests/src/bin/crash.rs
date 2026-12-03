//! Reads the kernel's memory: the kernel stops it, nothing else.

#![no_std]
#![no_main]

ferrite_sys::entry!(main);

fn main() -> i32 {
    ferrite_sys::println!("crash: reading 0x40008000");
    // SAFETY: none: the point is that the kernel stops this.
    let w = unsafe { core::ptr::read_volatile(0x4000_8000 as *const u32) };
    ferrite_sys::println!("crash: read {w:#x}: should not be here");
    0
}
