//! The phone's WiFi chip for `net` (both boards'): the BCM4335 on DW MMC
//! channel 1, the HAL's `embassy::wifi` serving it to embassy-net (the
//! host wake line's edges latched by its pending bit, their interrupt, SPI 32, waking it).

use alloc::string::String;

use exynos_5410_rs::drivers::bcm4335::{self, event_code};
use exynos_5410_rs::drivers::gic::Gic;
use exynos_5410_rs::drivers::mct::Mct;
use exynos_5410_rs::irq;

pub use exynos_5410_rs::drivers::bcm4335::{Activity, Bcm4335 as Chip, Bss, Error, power_off};
pub use exynos_5410_rs::embassy::wifi::{Device, Port, Served, State, port};

pub const EVENT_DEAUTH_IND: u32 = event_code::DEAUTH_IND;
pub const EVENT_DISASSOC_IND: u32 = event_code::DISASSOC_IND;

/// What powers the chip: its enable pin, nothing to hold.
#[derive(Clone, Copy)]
pub struct Power;

/// The chip powered and out of reset (`bcm4335::power_on`).
pub fn power_on(_power: &Power, _mct: Mct) -> Result<(), String> {
    bcm4335::power_on();
    Ok(())
}

/// The chip started at the fastest SDIO clock that loads its firmware
/// (`wifi::start_chip`: powered again for each), the firmware running, its
/// host wake line on.
pub fn bring_up(firmware: &[u8], nvram: &[u8], _mct: Mct) -> Result<Chip, Error> {
    let (mut chip, _hz) = exynos_5410_rs::wifi::start_chip(firmware, nvram)?;
    chip.enable_host_wake()?;
    Ok(chip)
}

/// The radio's power saving once joined: PM2 (`Bcm4335::set_power_save`).
pub fn power_save(chip: &mut Chip) -> Result<(), Error> {
    chip.set_power_save(true)
}

/// The network's core, first thing: its GIC interface, interrupts on.
pub fn core_init() {
    Gic::new().init_this_cpu();
    irq::enable();
}

/// Nothing: the line's interrupt stays where SPI 32 is routed, with the keys' (CPU0), and wakes
/// the network's core by `sev`.
pub fn host_wake_here(_core: usize) {}
