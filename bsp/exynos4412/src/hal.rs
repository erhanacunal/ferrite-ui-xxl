//! What `bsp/common/`'s modules take from the tablet's HAL: the names that
//! differ between the boards' HALs, and the few calls that do.

use alloc::format;
use alloc::string::String;

use exynos_4412_rs::drivers::i2c::{Bus, I2c};
use exynos_4412_rs::drivers::max77686::Rtc;

pub use exynos_4412_ext4::ext4_rs;
pub use exynos_4412_rs::drivers::power::BootMode;
pub use exynos_4412_rs::drivers::display::Framebuffer;
pub use exynos_4412_rs::drivers::gic::Gic;
pub use exynos_4412_rs::drivers::timer::{LocalTimer, Mct};
#[cfg(feature = "user")]
pub use exynos_4412_rs::{mmu, user};
pub use exynos_4412_rs::smp::SpinLock;
pub use exynos_4412_rs::time::DateTime;
pub use exynos_4412_rs::{cpu, cpufreq, crypto, embassy, heap, print, smp, soc, wpa};

/// The MCT local timer's interrupt on this core: user mode's tick (`userland`), a PPI.
#[cfg(feature = "user")]
pub fn tick_irq() -> u16 {
    soc::MCT_LOCAL_IRQ
}

/// Enables [`tick_irq`] at the GIC, on this core (the board's `handle_irq` hands it to
/// `userland::on_interrupt`).
#[cfg(feature = "user")]
pub fn tick_enable() {
    Gic::new().enable(soc::MCT_LOCAL_IRQ);
}

/// The restart into the bootloader's loader (`procs::restart`).
pub const LOADER: BootMode = BootMode::Fastboot;

/// USERDATA's blocks (`files::Fs`).
pub type Blocks = exynos_4412_ext4::PartitionBlocks<'static>;

/// The RTC's time (the MAX77686's, on I2C0), if it holds a valid one.
pub fn rtc_time() -> Result<Option<DateTime>, String> {
    let reading = Rtc::new(I2c::new(Bus::I2c0)).read(Mct::new());
    reading.map(|r| r.time()).map_err(|e| format!("{e:?}"))
}

/// Sets the RTC (16 ms or so: its copy).
pub fn set_rtc(t: DateTime) -> Result<(), String> {
    let rtc = Rtc::new(I2c::new(Bus::I2c0));
    rtc.set(t, Mct::new()).map(|_| ()).map_err(|e| format!("{e:?}"))
}
