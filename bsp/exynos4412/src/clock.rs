//! The wall clock: UTC, as seconds since 2000-01-01 00:00 (`Ferrite.Clock`,
//! `System::wall_offset_us`). Kept as an offset from the MCT's count in µs
//! (every core's clock, the one `Vm::now` is), so any core reads the time
//! without a lock: [`OFFSET_US`]. Read from the PMIC's RTC (MAX77686, on
//! CPU0's I2C0, runs from the battery while the board is off) at boot;
//! set by Settings (by hand) or by the network (`net`'s SNTP task, while
//! `time.auto` is on), and then written back to the RTC by CPU0
//! ([`service`]). Without a valid RTC the clock starts at 2000-01-01 at
//! boot, [`source`] "none".

use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, Ordering};

use exynos_4412_rs::drivers::i2c::{Bus, I2c};
use exynos_4412_rs::drivers::max77686::Rtc;
use exynos_4412_rs::drivers::timer::Mct;
use exynos_4412_rs::soc;
use exynos_4412_rs::time::DateTime;

use crate::out::say;

const COUNTS_PER_US: u64 = soc::MCT_CLOCK_HZ as u64 / 1_000_000;

/// Seconds from 1970-01-01 to 2000-01-01.
pub const UNIX_2000: i64 = 946_684_800;

/// Wall µs since 2000 minus the MCT's µs.
static OFFSET_US: AtomicI64 = AtomicI64::new(0);
/// Where the time came from: [`Source`].
static SOURCE: AtomicU8 = AtomicU8::new(Source::None as u8);
/// The network's last time (seconds since 2000; 0: never).
static SYNCED: AtomicI64 = AtomicI64::new(0);
/// The time changed: CPU0 writes it to the RTC.
static WRITE_RTC: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Source {
    None = 0,
    Rtc = 1,
    Manual = 2,
    Network = 3,
}

/// The MCT's count in µs (any core).
fn mct_us() -> i64 {
    (Mct::new().count() / COUNTS_PER_US) as i64
}

/// What to add to `Vm::now` (the MCT's µs) for µs since 2000 UTC.
pub fn offset_us() -> i64 {
    OFFSET_US.load(Ordering::Acquire)
}

/// µs since 2000-01-01 UTC (any core).
pub fn now_us() -> i64 {
    mct_us() + offset_us()
}

/// Sets the clock to `us` (µs since 2000 UTC), from `source` (any core):
/// the RTC follows.
pub fn set_us(us: i64, source: Source) {
    OFFSET_US.store(us - mct_us(), Ordering::Release);
    SOURCE.store(source as u8, Ordering::Release);
    if source == Source::Network {
        SYNCED.store(us / 1_000_000, Ordering::Release);
    }
    WRITE_RTC.store(true, Ordering::Release);
}

/// Where the time came from: "none" (not set: from 2000 at boot), "rtc",
/// "manual", "network".
pub fn source() -> &'static str {
    match SOURCE.load(Ordering::Acquire) {
        1 => "rtc",
        2 => "manual",
        3 => "network",
        _ => "none",
    }
}

/// When the network last gave the time (seconds since 2000), if it did.
pub fn synced() -> Option<i64> {
    Some(SYNCED.load(Ordering::Acquire)).filter(|s| *s != 0)
}

/// CPU0 at boot (the MCT running): the RTC's time, if it holds a valid
/// one from 2020 on (an RTC that lost its supply starts at 2000).
pub fn init(i2c: I2c, mct: Mct) {
    let reading = Rtc::new(i2c).read(mct);
    match reading.as_ref().map(|r| r.time()) {
        Ok(Some(t)) if t.year >= 2020 => {
            OFFSET_US.store(
                (t.to_unix() - UNIX_2000) * 1_000_000 - mct_us(),
                Ordering::Release,
            );
            SOURCE.store(Source::Rtc as u8, Ordering::Release);
            say!("clock: {t} UTC (RTC)");
        }
        Ok(t) => say!("clock: the RTC holds no time ({t:?})"),
        Err(e) => say!("clock: RTC ERROR {e:?}"),
    }
}

/// CPU0, often (`keys_task`): a time set, written to the RTC (16 ms or
/// so: the RTC's copy).
pub fn service() {
    if !WRITE_RTC.swap(false, Ordering::AcqRel) {
        return;
    }
    let (i2c, mct) = (I2c::new(Bus::I2c0), Mct::new());
    let t = DateTime::from_unix(now_us().div_euclid(1_000_000) + UNIX_2000);
    if let Err(e) = Rtc::new(i2c).set(t, mct) {
        say!("clock: RTC not set: {e:?}");
    }
}
