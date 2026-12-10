//! The phone's screen (CPU0): the S6E8FA0 AMOLED panel on FIMD1 and the
//! DSI master, what `display` (both boards') asks of the board: the panel
//! up at boot, its frame interrupt, the FIMD's windows (the HAL's
//! `fimd::set_window`), standby (the HAL's `standby::enter`: the panel,
//! the touch screen and keys off, the CPU slowed, CPU0 in `wfi` until the
//! power key).

use alloc::format;
use alloc::string::String;

use exynos_5410_rs::drivers::dsim::Dsim;
use exynos_5410_rs::drivers::fimd::{self, Overlay, Window};
use exynos_5410_rs::drivers::mct::Mct;
use exynos_5410_rs::drivers::s6e8fa0::{self, aid};
use exynos_5410_rs::drivers::display as panel;
use exynos_5410_rs::irq;
use exynos_5410_rs::smp::SpinLock;
use exynos_5410_rs::standby::{self, Options, PowerButton, Press};

use crate::display::{BACKGROUND, Display, buffer, vsync_began};
use crate::{gpu, gpu_hw};
use crate::hal::Framebuffer;
use crate::out::say;

/// The screen's size in pixels.
pub const WIDTH: usize = panel::WIDTH as usize;
pub const HEIGHT: usize = panel::HEIGHT as usize;
/// Pixels to the apps' unit (441 ppi: Android's xxhdpi): the apps see a
/// screen of 360 x 640.
pub const DENSITY: usize = 3;
/// The status bar's height (a multiple of 16: a GPU target's; 32 units,
/// the tablet's).
pub const BAR_HEIGHT: usize = 32 * DENSITY;
/// The panel's calibration, read at boot: its brightness by level.
static CALIBRATION: SpinLock<Option<aid::Calibration>> = SpinLock::new(None);

/// The panel's brightness at `level` (0..=255, Android's; `settings`).
pub fn set_backlight(level: u8) {
    if let Some(c) = CALIBRATION.lock().as_ref() {
        let _ = panel::set_brightness(c, aid::level_for_brightness(level));
    }
}

/// The FIMD's windows (bit n: window n).
const ALL_WINDOWS: u32 = (1 << fimd::WINDOWS) - 1;

/// The panel brought up again from what SBOOT left (its calibration read
/// first, while SBOOT's picture is on), showing [`BACKGROUND`] on window
/// 0; the frame interrupt on. About 0.4 s.
pub fn init() -> Result<Display, String> {
    let calibration = s6e8fa0::read_calibration(&Dsim::new())
        .inspect_err(|e| say!("display: the panel's calibration: {e:?}"))
        .ok();
    let mut blank = buffer(WIDTH, HEIGHT)?;
    blank.fill_rect(0, 0, WIDTH, HEIGHT, BACKGROUND);
    blank.flush();
    let start = Mct::new().micros();
    let first = fimd::Framebuffer::new(blank.address(), WIDTH as u32, HEIGHT as u32);
    let level = aid::level_for_brightness(crate::settings::backlight());
    panel::init(&first, calibration.as_ref(), level).map_err(|e| format!("{e:?}"))?;
    // (`panel::init` shows it on SBOOT's window 2: ours, the lowest)
    hold_updates(ALL_WINDOWS);
    let moved = set_plane(0, Some(Plane { fb: &blank, x: 0, y: 0, alpha: 255, rows: HEIGHT }));
    let hidden = set_plane(2, None);
    release_updates(ALL_WINDOWS);
    moved.and(hidden)?;
    *CALIBRATION.lock() = calibration;
    say!(
        "display: {WIDTH}x{HEIGHT} in {} ms, {} framebuffers",
        (Mct::new().micros() - start) / 1000,
        if blank.is_uncached() { "uncached" } else { "cached" }
    );
    let gpu = gpu::start(&blank, ());
    let d = Display::new(blank, gpu, true);
    irq::register(fimd::VSYNC_IRQ, on_vsync);
    fimd::enable_vsync_interrupt();
    Ok(d)
}

/// The FIMD's frame interrupt (CPU0): a vsync began ([`vsync_began`]); off
/// if it storms.
fn on_vsync(_id: u16) {
    let t = Mct::new().micros();
    if fimd::acknowledge_vsync() && !vsync_began(t) {
        fimd::disable_vsync_interrupt();
    }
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
    fimd::hold_updates(windows);
}

pub fn release_updates(windows: u32) {
    fimd::release_updates(windows);
}

/// FIMD window `k` shows `plane`, or nothing.
pub fn set_plane(k: usize, plane: Option<Plane>) -> Result<(), String> {
    let overlay = plane.map(|p| Overlay {
        address: p.fb.address(),
        stride: p.fb.stride(),
        width: p.fb.width(),
        height: p.rows.min(p.fb.height()),
        x: p.x,
        y: p.y,
        alpha: p.alpha,
    });
    fimd::set_window(Window::new(k), overlay.as_ref()).map_err(|e| format!("window {k}: {e:?}"))
}

/// Where the FIMD starts to scan `fb` at (`x`, `y`): its first pixel on the
/// screen (what is left of or above it is cut off).
pub fn scan_start(_k: usize, fb: &Framebuffer, x: i32, y: i32) -> u32 {
    let (skip_x, skip_y) = ((-x).max(0) as usize, (-y).max(0) as usize);
    (fb.address() + skip_y * fb.stride() + skip_x * 4) as u32
}

/// Where window `k` scans from now.
pub fn scanning(k: usize) -> u32 {
    Window::new(k).scanning()
}

/// Light standby, CPU0's (the other cores parked, the WiFi chip off by
/// `display`'s caller): the GPU's clocks stopped, the touch screen and keys
/// and the panel off, the CPU at 200 MHz, `wfi` until the power key; then the panel up again
/// showing `blank` on window 0, the others hidden (true: the windows are
/// to be set anew). Held 2 s asleep: off.
pub fn standby(gpu: &mut Option<gpu::Player>, blank: &Framebuffer) -> bool {
    let mct = Mct::new();
    let suspended = gpu.as_mut().is_some_and(gpu_hw::suspend);
    let calibration = *CALIBRATION.lock();
    let fb = fimd::Framebuffer::new(blank.address(), WIDTH as u32, HEIGHT as u32);
    let level = aid::level_for_brightness(crate::settings::backlight());
    let mut button = PowerButton::new();
    let result = crate::input::with(|input| {
        let options = Options {
            screen: Some(standby::Screen { fb: &fb, calibration: calibration.as_ref(), level }),
            input,
            wifi_off: false,
            park_cores: false,
        };
        standby::enter(mct, &mut button, options)
    });
    // (the HAL's wait may have set the timers' comparator)
    exynos_5410_rs::embassy::rearm();
    if suspended && !gpu.as_mut().is_some_and(gpu_hw::resume) {
        *gpu = None;
    }
    // (`display::power_on` shows `blank` on window 2, as at boot)
    hold_updates(ALL_WINDOWS);
    let _ = set_plane(0, Some(Plane { fb: blank, x: 0, y: 0, alpha: 255, rows: HEIGHT }));
    for k in 1..fimd::WINDOWS {
        let _ = set_plane(k, None);
    }
    release_updates(ALL_WINDOWS);
    fimd::enable_vsync_interrupt();
    match result {
        Ok(r) => {
            say!(
                "display: standby {} ms ({:?}, {} wakes), asleep {}%, {} -> {} -> {} MHz, panel on in {} ms",
                r.standby_us / 1000,
                r.press,
                r.wakes,
                r.slept_us * 100 / r.standby_us.max(1),
                r.before_hz / 1_000_000,
                r.standby_hz / 1_000_000,
                r.after_hz / 1_000_000,
                r.display_on_us / 1000
            );
            if r.press == Press::Long {
                // held 2 s asleep: off, as awake
                crate::buttons::power_off();
            }
        }
        Err(e) => say!("display: standby ERROR {e:?}"),
    }
    true
}
