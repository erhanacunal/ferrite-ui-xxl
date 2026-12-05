//! The tablet's WiFi chip for `net` (both boards'): the BCM4334 on SDHCI
//! channel 3, the HAL's `embassy::wifi` serving it to embassy-net.

use alloc::format;
use alloc::string::String;

use exynos_4412_rs::drivers::bcm4334;
use exynos_4412_rs::drivers::gic::Gic;
use exynos_4412_rs::drivers::max77686::Max77686;
use exynos_4412_rs::drivers::sdhci::Sdhci;
use exynos_4412_rs::drivers::timer::Mct;

pub use exynos_4412_rs::drivers::bcm4334::{
    Activity, Bcm4334 as Chip, Bss, EVENT_DEAUTH_IND, EVENT_DISASSOC_IND, Error, power_off,
};
pub use exynos_4412_rs::embassy::wifi::{Device, Port, Served, State, port};

/// What powers the chip: the PMIC (on I2C0, CPU0's).
pub type Power = Max77686;

/// The chip powered (its supplies, out of reset).
pub fn power_on(pmic: &Power, mct: Mct) -> Result<(), String> {
    bcm4334::power_on(*pmic, mct).map_err(|e| format!("{e:?}"))
}

/// The chip (powered) started, its firmware loaded and running, its host
/// wake line on, glomming off.
pub fn bring_up(firmware: &[u8], nvram: &[u8], mct: Mct) -> Result<Chip, Error> {
    let (mut chip, _rate) = Chip::start(Sdhci::new()?, mct, bcm4334::HIGH_SPEED_MAX_HZ)?;
    chip.attach()?;
    chip.load_firmware(firmware, nvram)?;
    chip.start_firmware()?;
    chip.enable_host_wake()?;
    chip.disable_glomming()?;
    Ok(chip)
}

/// The radio's power saving once joined: none here (PM off, as
/// `prepare_radio` leaves it).
pub fn power_save(_chip: &mut Chip) -> Result<(), Error> {
    Ok(())
}

/// The network's core, first thing: its GIC interface, interrupts on.
pub fn core_init() {
    Gic::new().init_this_cpu();
    exynos_4412_rs::cpu::enable_irq();
}

/// The host wake interrupt to `core` (`port` routes it to CPU0).
pub fn host_wake_here(core: usize) {
    if let Some(eint) = bcm4334::HOST_WAKE.eint() {
        Gic::new().set_target(eint.irq(), core);
    }
}
