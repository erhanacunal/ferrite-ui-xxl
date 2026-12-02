//! The phone's battery for `battery` (both boards'): the MAX17048 fuel
//! gauge (voltage, charge) and the MAX77803's charger, each on a
//! bit-banged I2C bus (HAL `drivers::max17048`, `drivers::max77803`; read
//! only, nothing written). CPU0's.

use core::sync::atomic::{AtomicBool, Ordering};

use exynos_5410_rs::drivers::max17048::Max17048;
use exynos_5410_rs::drivers::max77803::{ChargeState, Max77803};

use crate::battery::{CHARGING, DISCHARGING, FAULT, FULL, Reading};

/// The buses' pins set up (once, at the first read).
static READY: AtomicBool = AtomicBool::new(false);

/// The gauge and the charger now.
pub fn read() -> Reading {
    let (gauge, chip) = (Max17048::new(), Max77803::new());
    if !READY.swap(true, Ordering::Relaxed) {
        gauge.init();
        chip.init();
    }
    let (mv, level) = match gauge.read() {
        Ok(r) => (r.millivolts() as i32, (r.soc_centipercent() / 100).min(100) as i32),
        Err(_) => (-1, -1),
    };
    let status = match chip.charger_status() {
        Ok(s) => match s.state() {
            ChargeState::Charging(_) => CHARGING,
            ChargeState::Full(_) => FULL,
            // (a timer or a temperature stopped it, with power in)
            ChargeState::NotCharging(_) if s.cable() || s.wireless() => FAULT,
            _ if s.cable() || s.wireless() => FULL,
            _ => DISCHARGING,
        },
        Err(_) => -1,
    };
    Reading { mv, level, status }
}
