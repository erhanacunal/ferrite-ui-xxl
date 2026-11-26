//! Light standby, as xl's: CPU0 sleeps in the HAL's `standby::enter`
//! (the screen off, the CPU at 200 MHz, `wfi` until the power key) while
//! the other cores are parked here and the GPU and the WiFi chip are off.
//!
//! A parked core waits in `wfe` with its interrupts masked ([`park_here`]),
//! inside a task of its executor: the tasks on it stop where they are (the
//! processes on CPU1-2 with their VMs; on CPU3 the network, whose chip
//! `net` turns off first and on again after) and go on from there when
//! CPU0 lets them go ([`release`]). (xl powered CPU3 off and started it
//! again: its tasks held nothing; here they do.)

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer};
use exynos_4412_rs::cpu;

use crate::procs;

/// The parked cores wait while this holds.
static HOLD: AtomicBool = AtomicBool::new(false);
/// The cores parked now, a bit each.
static PARKED: AtomicU32 = AtomicU32::new(0);
/// To the process cores' [`park_task`]s.
static PARK: [Signal<CriticalSectionRawMutex, ()>; 4] = [const { Signal::new() }; 4];
/// How long the cores have to park (CPU3 may be joining a network).
const PARK_TIMEOUT: Duration = Duration::from_secs(10);

/// Parks the calling core until [`release`] (at once if nothing holds).
pub fn park_here() {
    let me = cpu::id();
    let masked = cpu::mask_irq();
    PARKED.fetch_or(1 << me, Ordering::AcqRel);
    while HOLD.load(Ordering::Acquire) {
        // SAFETY: waits for an event; no memory access of its own. (A
        // masked interrupt doesn't end it, `wfi` it would.)
        unsafe { core::arch::asm!("wfe", options(nomem, nostack, preserves_flags)) };
    }
    PARKED.fetch_and(!(1 << me), Ordering::AcqRel);
    cpu::restore_irq(masked);
}

/// A process core's: parks it when CPU0 asks.
#[embassy_executor::task(pool_size = 2)]
pub async fn park_task(core: usize) {
    loop {
        PARK[core].wait().await;
        park_here();
    }
}

/// CPU0: the process cores parked, and CPU3 when it runs the network
/// (its chip off first). Whether they all are; if not in
/// [`PARK_TIMEOUT`], all go on again.
pub async fn park_others() -> bool {
    HOLD.store(true, Ordering::Release);
    let mut want = 0;
    for &c in &procs::CORES {
        PARK[c].signal(());
        want |= 1 << c;
    }
    if crate::net::sleep() {
        want |= 1 << crate::net::CORE;
    }
    let deadline = Instant::now() + PARK_TIMEOUT;
    while PARKED.load(Ordering::Acquire) & want != want {
        if Instant::now() >= deadline {
            crate::out::say!(
                "standby: cores {:#b} of {want:#b} parked: not asleep",
                PARKED.load(Ordering::Acquire)
            );
            release();
            return false;
        }
        Timer::after(Duration::from_millis(1)).await;
    }
    true
}

/// CPU0: the parked cores go on.
pub fn release() {
    crate::net::unsleep();
    HOLD.store(false, Ordering::Release);
    // SAFETY: a barrier and an event, as the executors' pender.
    unsafe { core::arch::asm!("dsb ish", "sev", options(nostack, preserves_flags)) };
}
