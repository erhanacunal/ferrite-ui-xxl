//! What a user-mode program needs of its own (docs/plan.md, "Processes isolated by the MMU"):
//! its start (`_start`: the kernel gives it a stack, [`entry!`] names its `main`), the calls
//! ([`ferrite_abi::call`]) as functions, `print!` / `println!` to the log, and a panic handler
//! (the message, then the exit code 101).

#![no_std]

// 32-bit division as the firmware's (build-std's compiler_builtins has only a slow one)
#[path = "../../../bsp/exynos4412/src/divide.rs"]
mod divide;

pub mod net;
pub mod thread;

pub use ferrite_abi as abi;

use abi::{Clocks, Error, Shared, call};
use core::arch::{asm, global_asm};
use core::fmt::{self, Write};

// The first instruction: the stack pointer is the kernel's `STACK_TOP`, everything else 0.
global_asm!(
    ".pushsection .text.start, \"ax\", %progbits",
    ".global _start",
    ".type _start, %function",
    "_start:",
    "    bl {start}",
    "    b .",
    ".popsection",
    start = sym start,
);

unsafe extern "Rust" {
    /// The program's `main`, named by [`entry!`].
    fn __ferrite_main() -> i32;
}

extern "C" fn start() -> ! {
    // SAFETY: `entry!` defines it with this signature.
    let code = unsafe { __ferrite_main() };
    exit(code)
}

/// Names the program's `main` (`fn() -> i32`, the exit code).
#[macro_export]
macro_rules! entry {
    ($main:path) => {
        #[unsafe(no_mangle)]
        fn __ferrite_main() -> i32 {
            let main: fn() -> i32 = $main;
            main()
        }
    };
}

/// A call: number `n`, arguments `a` (r0-r2); r0 and r1 after it.
#[inline(always)]
pub fn syscall(n: u32, a: [u32; 3]) -> (u32, u32) {
    syscall4(n, [a[0], a[1], a[2], 0])
}

/// A call with four arguments (r0-r3).
#[inline(always)]
pub fn syscall4(n: u32, a: [u32; 4]) -> (u32, u32) {
    let (r0, r1);
    // SAFETY: `svc` goes to the kernel, which changes r0 and r1 only (its convention) and no
    // memory of this process but what the call says.
    unsafe {
        asm!(
            "svc #0",
            inlateout("r0") a[0] => r0,
            inlateout("r1") a[1] => r1,
            in("r2") a[2],
            in("r3") a[3],
            in("r7") n,
            options(nostack),
        );
    }
    (r0, r1)
}

/// A call's result: an error, or its value.
pub fn result(r0: u32) -> Result<u32, Error> {
    match Error::of(r0 as i32) {
        Some(e) => Err(e),
        None => Ok(r0),
    }
}

/// Ends the process with exit code `code`.
pub fn exit(code: i32) -> ! {
    syscall(call::EXIT, [code as u32, 0, 0]);
    unreachable!("the kernel came back from EXIT")
}

/// `bytes` to the log.
pub fn log(bytes: &[u8]) -> Result<(), Error> {
    result(syscall(call::LOG, [bytes.as_ptr() as u32, bytes.len() as u32, 0]).0).map(drop)
}

/// The time since boot (µs).
pub fn time_us() -> u64 {
    let (lo, hi) = syscall(call::TIME, [0; 3]);
    u64::from(lo) | u64::from(hi) << 32
}

/// Waits until `t` (µs since boot).
pub fn sleep_until(t: u64) {
    syscall(call::SLEEP, [t as u32, (t >> 32) as u32, 0]);
}

/// Waits `us` µs.
pub fn sleep_us(us: u64) {
    sleep_until(time_us() + us);
}

/// Lets the others on its core run first.
pub fn yield_now() {
    syscall(call::YIELD, [0; 3]);
}

/// Maps `len` bytes (whole pages) of fresh zeroed memory at `address`, with `prot`
/// ([`abi::prot`]).
pub fn map(address: usize, len: usize, prot: u32) -> Result<(), Error> {
    result(syscall(call::MAP, [address as u32, len as u32, prot]).0).map(drop)
}

/// Unmaps `len` bytes at `address`.
pub fn unmap(address: usize, len: usize) -> Result<(), Error> {
    result(syscall(call::UNMAP, [address as u32, len as u32, 0]).0).map(drop)
}

/// What it may do with `len` bytes at `address` from now: `prot`.
pub fn protect(address: usize, len: usize, prot: u32) -> Result<(), Error> {
    result(syscall(call::PROTECT, [address as u32, len as u32, prot]).0).map(drop)
}

/// The clocks the kernel shares: no call.
pub fn clocks() -> Clocks {
    // SAFETY: the kernel maps the shared page into every process for its whole life.
    unsafe { Shared::read(abi::SHARED_VA as *const Shared) }
}

/// Collects what is printed and sends it to the log a line (or 256 bytes) at a time.
pub struct Log {
    buf: [u8; 256],
    len: usize,
}

impl Log {
    /// An empty one.
    pub const fn new() -> Self {
        Self { buf: [0; 256], len: 0 }
    }

    /// Sends what it has.
    pub fn flush(&mut self) {
        if self.len > 0 {
            let _ = log(&self.buf[..self.len]);
            self.len = 0;
        }
    }
}

impl Default for Log {
    fn default() -> Self {
        Self::new()
    }
}

impl Write for Log {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for &b in s.as_bytes() {
            if b == b'\n' {
                self.flush();
                continue;
            }
            if self.len == self.buf.len() {
                self.flush();
            }
            self.buf[self.len] = b;
            self.len += 1;
        }
        Ok(())
    }
}

/// Prints to the log (a line each `\n`).
#[macro_export]
macro_rules! print {
    ($($t:tt)*) => {{
        use core::fmt::Write as _;
        let mut log = $crate::Log::new();
        let _ = write!(log, $($t)*);
        log.flush();
    }};
}

/// Prints a line to the log.
#[macro_export]
macro_rules! println {
    ($($t:tt)*) => {{
        use core::fmt::Write as _;
        let mut log = $crate::Log::new();
        let _ = writeln!(log, $($t)*);
        log.flush();
    }};
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    let mut log = Log::new();
    let _ = write!(log, "panic: {}", info);
    log.flush();
    exit(101)
}
