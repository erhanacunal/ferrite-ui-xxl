//! The battery (`Ferrite.Battery`, Settings' Battery, the status bar's
//! icon), both boards': the board's `fuel::read` reads its gauge and
//! charger (the tablet's MAX17040 and MAX8903, the phone's MAX17048 and
//! MAX77803).
//!
//! CPU0's `keys_task` calls [`service`]: the gauge is read every
//! [`READ_US`] (a few ms on its I2C bus) into atomics any core
//! reads; every [`SAMPLE_US`] the level goes into the history (the last
//! [`HISTORY`] samples: a day), Settings' graph.

use alloc::collections::VecDeque;
use alloc::string::String;
use core::fmt::Write;
use core::sync::atomic::{AtomicI32, AtomicU64, Ordering};

use crate::hal::SpinLock;

/// How often the gauge and the charger are read.
const READ_US: u64 = 2_000_000;
/// How often the history takes a sample, and how many it keeps (24 h).
const SAMPLE_US: u64 = 5 * 60 * 1_000_000;
pub const SAMPLE_MINUTES: u32 = 5;
const HISTORY: usize = 288;

/// The last reading: mV, %, the charger's state (`Status`'s values;
/// -1: none yet / the gauge doesn't answer).
static MV: AtomicI32 = AtomicI32::new(-1);
static LEVEL: AtomicI32 = AtomicI32::new(-1);
static STATUS: AtomicI32 = AtomicI32::new(-1);
/// When last read, when last sampled (`Instant` µs; 0: never).
static READ_AT: AtomicU64 = AtomicU64::new(0);
static SAMPLED_AT: AtomicU64 = AtomicU64::new(0);
/// The samples, oldest first: the level, +128 while charging.
static SAMPLES: SpinLock<VecDeque<u8>> = SpinLock::new(VecDeque::new());

/// The charger's state, as `fuel::read` gives it.
pub const DISCHARGING: i32 = 0;
pub const CHARGING: i32 = 1;
pub const FULL: i32 = 2;
pub const FAULT: i32 = 3;

/// What the board's `fuel::read` found: mV and % (-1: the gauge didn't
/// answer), the charger's state.
pub struct Reading {
    pub mv: i32,
    pub level: i32,
    pub status: i32,
}

/// CPU0, often: reads the gauge and the charger when it is time, takes a
/// sample when it is time.
pub fn service() {
    let now = embassy_time::Instant::now().as_micros();
    let read = READ_AT.load(Ordering::Relaxed);
    if read != 0 && now.saturating_sub(read) < READ_US {
        return;
    }
    READ_AT.store(now.max(1), Ordering::Relaxed);
    let Reading { mv, level, status } = crate::fuel::read();
    if read == 0 {
        let what = ["discharging", "charging", "full", "fault"];
        let state = what.get(status as usize).unwrap_or(&"unknown");
        crate::out::say!("battery: {mv} mV, {level} %, {state}");
    }
    MV.store(mv, Ordering::Relaxed);
    LEVEL.store(level, Ordering::Relaxed);
    STATUS.store(status, Ordering::Relaxed);
    let sampled = SAMPLED_AT.load(Ordering::Relaxed);
    if level >= 0 && (sampled == 0 || now.saturating_sub(sampled) >= SAMPLE_US) {
        SAMPLED_AT.store(now.max(1), Ordering::Relaxed);
        let mut samples = SAMPLES.lock();
        if samples.len() == HISTORY {
            samples.pop_front();
        }
        samples.push_back(level as u8 | if status == CHARGING { 128 } else { 0 });
    }
}

/// A charger is plugged in (charging, or full).
pub fn plugged() -> bool {
    matches!(STATUS.load(Ordering::Relaxed), CHARGING | FULL)
}

/// `Device` keys `battery.*` (`Ferrite.Battery`).
pub fn info(key: &str) -> Option<String> {
    let known = |v: i32| (v >= 0).then(|| alloc::format!("{v}"));
    match key {
        "battery.level" => known(LEVEL.load(Ordering::Relaxed)),
        "battery.mv" => known(MV.load(Ordering::Relaxed)),
        "battery.status" => Some(String::from(match STATUS.load(Ordering::Relaxed) {
            DISCHARGING => "discharging",
            CHARGING => "charging",
            FULL => "full",
            FAULT => "fault",
            _ => "unknown",
        })),
        "battery.interval" => Some(alloc::format!("{SAMPLE_MINUTES}")),
        // "85,84,83+,...": oldest first, + while charging
        "battery.history" => {
            let mut out = String::new();
            for (i, s) in SAMPLES.lock().iter().enumerate() {
                let sep = if i > 0 { "," } else { "" };
                let plus = if s & 128 != 0 { "+" } else { "" };
                let _ = write!(out, "{sep}{}{plus}", s & 127);
            }
            Some(out)
        }
        _ => None,
    }
}
