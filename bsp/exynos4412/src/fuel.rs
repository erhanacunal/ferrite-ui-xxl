//! The tablet's battery for `battery` (both boards'): the MAX17040 fuel
//! gauge on I2C3 (voltage, charge) and the MAX8903 charger's pins (HAL
//! `drivers::max17040`, `drivers::max8903`). CPU0's.

use exynos_4412_rs::drivers::i2c::{Bus, I2c};
use exynos_4412_rs::drivers::max8903::{Max8903, State};
use exynos_4412_rs::drivers::max17040::{self, Max17040};
use exynos_4412_rs::smp::SpinLock;

use crate::battery::{CHARGING, DISCHARGING, FAULT, FULL, Reading};
use crate::out::say;

/// CPU0's parts (only `read` touches them).
struct Parts {
    /// None until the first call; Some(None) if the bus didn't start.
    gauge: Option<Option<Max17040>>,
    charger: Option<Max8903>,
}

static PARTS: SpinLock<Parts> = SpinLock::new(Parts {
    gauge: None,
    charger: None,
});

/// The gauge and the charger now (two I2C reads at 100 kHz, ~1 ms).
pub fn read() -> Reading {
    let mut parts = PARTS.lock();
    let gauge = *parts.gauge.get_or_insert_with(|| {
        let i2c = I2c::new(Bus::I2c3);
        match i2c.init(max17040::BUS_HZ, max17040::BUS_SDA_DELAY_NS) {
            Ok(_) => Some(Max17040::new(i2c)),
            Err(e) => {
                say!("battery: fuel gauge bus: {e:?}");
                None
            }
        }
    });
    let charger = *parts.charger.get_or_insert_with(Max8903::new);
    drop(parts);
    let (mv, level) = match gauge.map(|g| g.reading()) {
        Some(Ok(r)) => (i32::from(r.millivolts), i32::from(r.percent()).min(100)),
        _ => (-1, -1),
    };
    let s = charger.status();
    let status = if s.fault {
        FAULT
    } else {
        match s.state() {
            State::Charging => CHARGING,
            State::NotCharging => FULL,
            State::Discharging => DISCHARGING,
        }
    };
    Reading { mv, level, status }
}
