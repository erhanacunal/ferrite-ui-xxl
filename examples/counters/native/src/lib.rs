//! `Counters.Pmu`'s natives: the core's performance monitors (ARMv7's PMU, the A15's six
//! event counters), programmed and read from user mode. The firmware allows it only when
//! asked (`POST /api/counters?on=1`: `PMUSERENR.EN`); else these say so and touch nothing.
//! The counts are the core's: whatever else ran on it meanwhile (other processes) is in
//! them too; the kernel's isn't (events at PL1 aren't counted).

#![no_std]

use core::arch::asm;

use ferrite_ndk::{Env, Ref};

/// PMXEVTYPER's filter (0: every level).
static FILTER: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

fn granted() -> bool {
    let v: u32;
    // SAFETY: PMUSERENR, readable at PL0
    unsafe { asm!("mrc p15, 0, {}, c9, c14, 0", out(reg) v) };
    v & 1 != 0
}

/// How many event counters the core has (`PMCR.N`). Only when `granted`.
fn counters() -> usize {
    let v: u32;
    // SAFETY: PMCR, PL0 may read it (`granted`)
    unsafe { asm!("mrc p15, 0, {}, c9, c12, 0", out(reg) v) };
    (v >> 11 & 0x1F) as usize
}

/// `static extern int Setup(int[] events)`: counter `i` counts event `events[i]` (the
/// ARMv7 / A15 numbers), in user mode, from 0; how many were set (the core's counters at
/// most), -1 when the firmware doesn't let user code.
#[unsafe(no_mangle)]
pub extern "C" fn fr_Counters_Pmu_Setup(env: &mut Env, events: Ref) -> i32 {
    if !granted() {
        return -1;
    }
    let Some(events) = env.ints(events) else {
        return -1;
    };
    let n = events.len().min(counters());
    // SAFETY: the PMU's registers, PL0 may write them (`granted`)
    unsafe {
        // off while they are set
        asm!("mcr p15, 0, {}, c9, c12, 2", in(reg) u32::MAX);
        for (i, &e) in events[..n].iter().enumerate() {
            asm!("mcr p15, 0, {}, c9, c12, 5", in(reg) i as u32);
            asm!("mcr p15, 0, {}, c9, c13, 1", in(reg) (e as u32 & 0xFF) | FILTER.load(core::sync::atomic::Ordering::Relaxed));
        }
        // enabled, the event counters reset (PMCR.E, .P)
        asm!("mcr p15, 0, {}, c9, c12, 0", in(reg) 0b11u32);
        asm!("mcr p15, 0, {}, c9, c12, 1", in(reg) (1u32 << n) - 1 | 1 << 31);
    }
    n as i32
}

/// `static extern int Read(int[] counts)`: the counters now into `counts` (as many as
/// both have); how many, -1 when the firmware doesn't let user code.
#[unsafe(no_mangle)]
pub extern "C" fn fr_Counters_Pmu_Read(env: &mut Env, counts: Ref) -> i32 {
    if !granted() {
        return -1;
    }
    let Some(counts) = env.ints(counts) else {
        return -1;
    };
    let n = counts.len().min(counters());
    for (i, c) in counts[..n].iter_mut().enumerate() {
        let v: u32;
        // SAFETY: the PMU's registers, PL0 may reach them (`granted`)
        unsafe {
            asm!("mcr p15, 0, {}, c9, c12, 5", in(reg) i as u32);
            asm!("mrc p15, 0, {}, c9, c13, 2", out(reg) v);
        }
        *c = v as i32;
    }
    // then the cycle counter, if there is room
    if let Some(c) = counts.get_mut(n) {
        let v: u32;
        // SAFETY: PMCCNTR, PL0 may read it (`granted`)
        unsafe { asm!("mrc p15, 0, {}, c9, c13, 0", out(reg) v) };
        *c = v as i32;
    }
    n as i32
}

/// `static extern int Control()`: PMCR (-1 when the firmware doesn't let user code).
#[unsafe(no_mangle)]
pub extern "C" fn fr_Counters_Pmu_Control(_env: &mut Env) -> i32 {
    if !granted() {
        return -1;
    }
    let v: u32;
    // SAFETY: PMCR, PL0 may read it (`granted`)
    unsafe { asm!("mrc p15, 0, {}, c9, c12, 0", out(reg) v) };
    v as i32
}

/// `static extern void Filter(int bits)`: PMXEVTYPER's filter bits for the next `Setup`
/// (bit 31 not at PL1, 30 not in user mode, 29-27 the non-secure ones).
#[unsafe(no_mangle)]
pub extern "C" fn fr_Counters_Pmu_Filter(_env: &mut Env, bits: i32) {
    FILTER.store(bits as u32 & 0xF800_0000, core::sync::atomic::Ordering::Relaxed);
}
