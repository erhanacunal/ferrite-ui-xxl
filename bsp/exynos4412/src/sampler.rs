//! A sampling profiler of CPU0 (the display, touch, keys): its MCT local
//! timer interrupts every so many µs and `handle_irq` notes where CPU0 was,
//! the interrupted PC and, when it ran in SVC mode (all of the firmware),
//! that mode's LR (the caller of a leaf function, such as `memcpy`).
//! `POST /api/sample?us=N` starts it (the samples before thrown away),
//! `?us=0` stops it, `GET /api/samples` gives them: pairs of little-endian
//! words (PC, LR or 0). `tools/samples.py` names them from the ELF.
//!
//! What runs with interrupts masked (critical sections, the IRQ handlers
//! themselves) is seen at its end, when the interrupt is taken.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

use exynos_4412_rs::drivers::gic::Gic;
use exynos_4412_rs::drivers::timer::LocalTimer;
use exynos_4412_rs::exceptions::ExceptionFrame;
use exynos_4412_rs::soc;

/// The most samples kept (two words each: 1 MiB).
const MAX: usize = 1 << 17;
/// The ring of samples, made the first time (never freed), and how many
/// were taken since `start` (past `MAX`: the first `MAX`).
static BUF: AtomicPtr<u32> = AtomicPtr::new(core::ptr::null_mut());
static TAKEN: AtomicUsize = AtomicUsize::new(0);

const SVC: u32 = 0x13;

/// CPU0 at boot, after `Gic::init`: its timer's interrupt (a PPI, so the
/// core's own) enabled. The timer stays off until `start`.
pub fn init() {
    Gic::new().enable(soc::MCT_LOCAL_IRQ);
}

/// Samples every `us` µs from now (0: stop), the earlier ones dropped.
/// Any core.
pub fn start(us: u32) {
    let timer = LocalTimer::new(0);
    timer.stop();
    if us == 0 {
        return;
    }
    if BUF.load(Ordering::Acquire).is_null() {
        let mut v: Vec<u32> = alloc::vec![0; 2 * MAX];
        let p = v.as_mut_ptr();
        core::mem::forget(v);
        BUF.store(p, Ordering::Release);
    }
    TAKEN.store(0, Ordering::Release);
    let counts = us.clamp(2, 1_000_000) * (soc::MCT_CLOCK_HZ / 1_000_000);
    timer.start_periodic(counts & !1);
}

/// The samples taken so far (PC, LR pairs). Stop first for a steady set.
pub fn samples() -> Vec<u8> {
    let p = BUF.load(Ordering::Acquire);
    if p.is_null() {
        return Vec::new();
    }
    let n = TAKEN.load(Ordering::Acquire).min(MAX);
    // SAFETY: `start` made 2 * MAX words there, never freed; CPU0 writes
    // only past `n` meanwhile (or over these once stopped and started
    // again: a torn sample at worst).
    let words = unsafe { core::slice::from_raw_parts(p, 2 * n) };
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

/// The interrupt `id`, if it is the sampling timer's (`handle_irq`, CPU0):
/// where CPU0 was noted.
pub fn on_interrupt(id: u16, frame: &ExceptionFrame) -> bool {
    if id != soc::MCT_LOCAL_IRQ {
        return false;
    }
    LocalTimer::new(0).clear_interrupt();
    let p = BUF.load(Ordering::Relaxed);
    let i = TAKEN.load(Ordering::Relaxed);
    if !p.is_null() && i < MAX {
        let lr = if frame.spsr & 0x1f == SVC { svc_lr() } else { 0 };
        // SAFETY: inside the 2 * MAX words `start` made; only CPU0 writes.
        unsafe {
            *p.add(2 * i) = frame.return_addr;
            *p.add(2 * i + 1) = lr;
        }
        TAKEN.store(i + 1, Ordering::Release);
    }
    true
}

/// SVC mode's LR, read from IRQ mode (the A9 has no banked-register MRS).
fn svc_lr() -> u32 {
    let lr: u32;
    // SAFETY: into SVC mode and back with interrupts masked (an IRQ
    // handler's), touching no memory and no stack: only a register read.
    unsafe {
        core::arch::asm!(
            "cps #0x13",
            "mov {0}, lr",
            "cps #0x12",
            out(reg) lr,
            options(nomem, nostack, preserves_flags)
        );
    }
    lr
}
