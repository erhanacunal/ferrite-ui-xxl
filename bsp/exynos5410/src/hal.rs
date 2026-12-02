//! What `bsp/common/`'s modules take from the phone's HAL: the names that
//! differ between the boards' HALs, and the few calls that do.

use alloc::format;
use alloc::string::String;

use exynos_5410_rs::drivers::rtc::Rtc;

pub use exynos_5410_ext4::ext4_rs;
pub use crate::framebuffer::Framebuffer;
pub use exynos_5410_rs::drivers::mct::Mct;
pub use exynos_5410_rs::drivers::pmu::BootMode;
pub use exynos_5410_rs::smp::SpinLock;
pub use exynos_5410_rs::time::DateTime;
pub use exynos_5410_rs::{cpu, cpufreq, crypto, embassy, heap, print, smp, soc, wpa};

/// The restart into the bootloader's loader (`procs::restart`): SBOOT's
/// download mode, where Odin or Heimdall write the partitions.
pub const LOADER: BootMode = BootMode::Download;

/// USERDATA's blocks (`files::Fs`).
pub type Blocks = exynos_5410_ext4::PartitionBlocks<'static>;

/// The RTC's time (the S2MPS11's, on HS-I2C1), if it holds a valid one.
pub fn rtc_time() -> Result<Option<DateTime>, String> {
    let reading = Rtc::new().read(Mct::new());
    reading.map(|r| r.time()).map_err(|e| format!("{e:?}"))
}

/// Sets the RTC.
pub fn set_rtc(t: DateTime) -> Result<(), String> {
    Rtc::new().set(Mct::new(), t).map(|_| ()).map_err(|e| format!("{e:?}"))
}
