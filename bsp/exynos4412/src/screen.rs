//! The tablet's screen (CPU0): the LTN101AL03 panel on the FIMD's LVDS,
//! what `display` (both boards') asks of the board: the panel up at boot,
//! its frame interrupt, the FIMD's windows, standby.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use exynos_4412_rs::drivers::display::{self, Fimd, Framebuffer, LTN101AL03, LVDS_SETTLE_MS, Overlay, Timing};
use exynos_4412_rs::drivers::gic::Gic;
use exynos_4412_rs::drivers::i2c::{Bus, I2c};
use exynos_4412_rs::drivers::max77686::Max77686;
use exynos_4412_rs::drivers::timer::Mct;
use exynos_4412_rs::soc;
use exynos_4412_rs::standby::{self, PowerButton, Press};

use crate::display::{BACKGROUND, Display, buffer, vsync_began};
use crate::{gpu, gpu_hw};
use crate::out::say;

pub const PANEL: Timing = LTN101AL03;
/// The screen's size in pixels.
pub const WIDTH: usize = PANEL.width;
pub const HEIGHT: usize = PANEL.height;
/// The status bar's height (a multiple of 16: a GPU target's).
pub const BAR_HEIGHT: usize = 32;
/// Pixels to the apps' unit (149 ppi: Android's mdpi).
pub const DENSITY: usize = 1;

const COUNTS_PER_US: u64 = soc::MCT_CLOCK_HZ as u64 / 1_000_000;

/// The panel on (FIMD, LVDS, backlight), showing [`BACKGROUND`]; the GPU
/// started, the frame interrupt on.
pub fn init(mct: Mct, pmic: Max77686) -> Result<Display, String> {
    let fimd = Fimd::new();
    fimd.power_on().map_err(|e| format!("{e:?}"))?;
    display::configure_pins();
    let mut blank = buffer(WIDTH, HEIGHT)?;
    blank.fill_rect(0, 0, WIDTH, HEIGHT, BACKGROUND);
    blank.flush();
    fimd.start(&PANEL, &blank).map_err(|e| format!("{e:?}"))?;
    display::set_lvds(true);
    let end = mct.count() + u64::from(LVDS_SETTLE_MS) * 1000 * COUNTS_PER_US;
    while mct.count() < end {
        core::hint::spin_loop();
    }
    display::set_brightness(crate::settings::backlight());
    say!(
        "display: {WIDTH}x{HEIGHT}, {} framebuffers",
        if blank.is_uncached() { "uncached" } else { "cached" }
    );
    let gpu = gpu::start(&blank, (mct, pmic));
    // the frame interrupt, to this core
    fimd.enable_frame_interrupt();
    let gic = Gic::new();
    gic.set_target(soc::FIMD_IRQ, 0);
    let d = Display::new(blank, gpu, true);
    gic.enable(soc::FIMD_IRQ);
    Ok(d)
}

/// The backlight at `level` (0..=255; `settings`).
pub fn set_backlight(level: u8) {
    display::set_brightness(level);
}

/// The PMIC, for the CPU's clock (its voltage).
fn pmic() -> Max77686 {
    Max77686::new(I2c::new(Bus::I2c0))
}

/// The interrupt `id`, if it is the FIMD's (`handle_irq`, CPU0): a vsync
/// began ([`vsync_began`]); off if it storms.
pub fn on_interrupt(id: u16) -> bool {
    if id != soc::FIMD_IRQ {
        return false;
    }
    let t = Mct::new().count() / COUNTS_PER_US;
    if Fimd::new().take_frame_interrupt() && !vsync_began(t) {
        Gic::new().disable(soc::FIMD_IRQ);
    }
    true
}

/// What a FIMD window shows: a buffer (its first `rows` rows), where, how
/// opaque.
pub struct Plane<'a> {
    pub fb: &'a Framebuffer,
    pub x: i32,
    pub y: i32,
    pub alpha: u8,
    pub rows: usize,
}

/// Holds what [`set_plane`] writes for `windows` (bit n: window n) until
/// [`release_updates`]: it applies at one vsync.
pub fn hold_updates(windows: u32) {
    Fimd::new().hold_updates(windows);
}

pub fn release_updates(windows: u32) {
    Fimd::new().release_updates(windows);
}

/// FIMD window `k` shows `plane` (window 0 always one, of the screen's
/// size), or nothing.
pub fn set_plane(k: usize, plane: Option<Plane>) -> Result<(), String> {
    let fimd = Fimd::new();
    let r = match (k, plane) {
        (0, Some(p)) => fimd.show(p.fb),
        (0, None) => return Err(String::from("window 0 without a buffer")),
        (_, p) => {
            let overlay = p.map(|p| Overlay {
                address: p.fb.address(),
                stride: p.fb.stride(),
                width: p.fb.width(),
                height: p.rows.min(p.fb.height()),
                x: p.x,
                y: p.y,
                alpha: p.alpha,
            });
            fimd.set_overlay(k, overlay.as_ref())
        }
    };
    r.map_err(|e| format!("{e:?}"))
}

/// Where the FIMD starts to scan `fb` at (`x`, `y`) on window `k`: its
/// first pixel on the screen (what is left of or above it is cut off).
pub fn scan_start(_k: usize, fb: &Framebuffer, x: i32, y: i32) -> u32 {
    let (skip_x, skip_y) = ((-x).max(0) as usize, (-y).max(0) as usize);
    (fb.address() + skip_y * fb.stride() + skip_x * 4) as u32
}

/// Where window `k` scans from now.
pub fn scanning(k: usize) -> u32 {
    match k {
        0 => Fimd::new().scan_address(),
        _ => Fimd::new().overlay_scan_address(k),
    }
}

/// The board asleep (xl's light standby), the other cores parked already:
/// the GPU off, every interrupt but the power key's off at the GIC, then
/// the HAL's `standby::enter` (the screen off, the CPU at 200 MHz, CPU0 in
/// `wfi` until the power key); after, all back in the reverse order. Held
/// 2 s asleep: off. `gpu` None after if it didn't come back. The FIMD's
/// windows as they were: false.
pub fn standby(gpu: &mut Option<gpu::Player>, _blank: &Framebuffer) -> bool {
    let mct = Mct::new();
    let suspended = gpu.as_mut().is_some_and(gpu_hw::suspend);
    let gic = Gic::new();
    let on: Vec<u16> = (32..160u16).filter(|&id| gic.is_enabled(id)).collect();
    on.iter().for_each(|&id| gic.disable(id));
    let mut button = PowerButton::new();
    let result = standby::enter(mct, Some(pmic()), &mut button);
    on.iter().for_each(|&id| gic.enable(id));
    // (the HAL's wait may have set the timers' comparator)
    exynos_4412_rs::embassy::rearm();
    if suspended && !gpu.as_mut().is_some_and(|g| gpu_hw::resume(g, mct, pmic())) {
        *gpu = None;
    }
    match result {
        Ok(r) => {
            say!(
                "display: standby {} ms ({:?}, {} wakes), asleep {}%, {} -> {} -> {} MHz",
                r.standby_us / 1000,
                r.press,
                r.wakes,
                r.slept_us * 100 / r.standby_us.max(1),
                r.before_hz / 1_000_000,
                r.standby_hz / 1_000_000,
                r.after_hz / 1_000_000
            );
            if r.press == Press::Long {
                // held 2 s asleep: off, as awake
                say!("display: off");
                exynos_4412_rs::console::flush();
                exynos_4412_rs::drivers::power::power_off();
            }
        }
        Err(e) => say!("display: standby ERROR {e:?}"),
    }
    false
}
