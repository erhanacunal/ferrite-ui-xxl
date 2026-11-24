//! The firmware's output: every line goes to the console (UART2) and into a
//! ring that `GET /api/log` reads (`net`), so `fr run --host` shows what a
//! program printed. Positions count every byte ever written; the ring keeps
//! the last [`SIZE`].

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use exynos_4412_rs::smp::SpinLock;
use exynos_4412_rs::{cpu, print};

const SIZE: usize = 64 * 1024;

struct Ring {
    buf: Vec<u8>,
    /// bytes written since boot
    total: u64,
}

static RING: SpinLock<Ring> = SpinLock::new(Ring {
    buf: Vec::new(),
    total: 0,
});

/// Prints a line (`say!`).
macro_rules! say {
    ($($t:tt)*) => {
        $crate::out::line(format_args!($($t)*))
    };
}
pub(crate) use say;

pub fn line(args: fmt::Arguments<'_>) {
    let mut s = alloc::format!("{args}");
    s.push('\n');
    text(&s);
}

/// Writes `s` as it is.
pub fn text(s: &str) {
    print!("{s}");
    // the lock needs the MMU (exclusive access): early lines go to the
    // console only
    if cpu::read_sctlr() & 1 == 0 {
        return;
    }
    let mut r = RING.lock();
    if r.buf.len() < SIZE {
        r.buf.resize(SIZE, 0);
    }
    for &b in s.as_bytes() {
        let at = (r.total % SIZE as u64) as usize;
        r.buf[at] = b;
        r.total += 1;
    }
}

/// The position the next byte gets.
pub fn position() -> u64 {
    RING.lock().total
}

/// What was written from position `from` on (from the oldest kept byte if
/// it is gone), and the position after it.
pub fn since(from: u64) -> (String, u64) {
    let r = RING.lock();
    let start = r.total.saturating_sub(SIZE as u64).max(from.min(r.total));
    let mut bytes = Vec::with_capacity((r.total - start) as usize);
    for p in start..r.total {
        bytes.push(r.buf[(p % SIZE as u64) as usize]);
    }
    (String::from_utf8_lossy(&bytes).into_owned(), r.total)
}
