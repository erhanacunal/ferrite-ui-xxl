//! The panel (CPU0): the foreground process's latest frame on the screen.
//!
//! [`init`] brings the LCD up at boot (FIMD, LVDS, backlight) with two
//! framebuffers. [`task`] waits for a frame (`procs::FRAME`: a process's
//! `Screen.Show()`, or the foreground changed), plays the foreground's list
//! into the buffer not being scanned (by the GPU, `gpu.rs`, or else the
//! software player, `ferrite_gfx`), and switches to it at the next vsync, then waits for the switch (polled
//! with timers, so CPU0's other tasks run meanwhile) before that buffer may
//! be drawn again. A frame is a whole picture, so nothing is copied
//! between the two.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::alloc::Layout;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use embassy_time::{Duration, Instant, Timer};
use exynos_4412_rs::drivers::display::{
    self, Fimd, Framebuffer, LTN101AL03, LVDS_SETTLE_MS, Timing, rgb,
};
use exynos_4412_rs::drivers::max77686::Max77686;
use exynos_4412_rs::drivers::timer::Mct;
use exynos_4412_rs::soc;
use ferrite_gfx::{List, Scratch, Target};

use crate::gpu;
use crate::out::say;
use crate::procs;

/// The backlight while developing: 6 % (15 / 255), to spare the battery
/// (the HAL's default is much brighter).
const BRIGHTNESS: u8 = 15;

pub const PANEL: Timing = LTN101AL03;
/// What shows while no process has drawn.
const BACKGROUND: u32 = rgb(16, 16, 24);
/// The pixels the panel scans (0 before [`init`]), as the CPU reads them:
/// for [`screenshot`].
static SCANNED: AtomicUsize = AtomicUsize::new(0);

/// Frames played by the GPU when it is up (else in software); HTTP
/// `POST /api/gpu?on=0|1` switches it, for A/B screenshots and timing.
pub static GPU: AtomicBool = AtomicBool::new(true);
/// Draw the shown frame again (after [`GPU`] changed).
pub static REDRAW: AtomicBool = AtomicBool::new(false);

/// Longest wait for a buffer switch.
const SWITCH_TIMEOUT: Duration = Duration::from_millis(100);
const COUNTS_PER_US: u64 = soc::MCT_CLOCK_HZ as u64 / 1_000_000;

pub struct Display {
    fimd: Fimd,
    buffers: [Framebuffer; 2],
    /// the one not scanned: drawn next
    back: usize,
    gpu: Option<gpu::Player>,
    /// the software player's (what its shapes render to, kept)
    scratch: Scratch,
}

/// The panel on, showing [`BACKGROUND`].
pub fn init(mct: Mct, pmic: Max77686) -> Result<Display, display::Error> {
    let fimd = Fimd::new();
    fimd.power_on()?;
    display::configure_pins();
    let mut buffers = [buffer()?, buffer()?];
    for b in &mut buffers {
        b.fill_rect(0, 0, PANEL.width, PANEL.height, BACKGROUND);
        b.flush();
    }
    fimd.start(&PANEL, &buffers[0])?;
    display::set_lvds(true);
    let end = mct.count() + u64::from(LVDS_SETTLE_MS) * 1000 * COUNTS_PER_US;
    while mct.count() < end {
        core::hint::spin_loop();
    }
    display::set_brightness(BRIGHTNESS);
    SCANNED.store(buffers[0].pixels().as_ptr() as usize, Ordering::Release);
    say!(
        "display: {}x{}, {} framebuffers",
        PANEL.width,
        PANEL.height,
        if buffers[0].is_uncached() {
            "uncached"
        } else {
            "cached"
        }
    );
    let gpu = gpu::start(mct, &buffers[0], pmic);
    Ok(Display {
        fimd,
        buffers,
        back: 1,
        gpu,
        scratch: Scratch::default(),
    })
}

/// A screen's worth of pixels from the heap, on whole pages.
fn buffer() -> Result<Framebuffer, display::Error> {
    let words = PANEL.width * PANEL.height;
    let layout = Layout::from_size_align(words * 4, 4096).map_err(|_| display::Error::BadSize)?;
    // SAFETY: a non-zero size; the block is never freed, so the slice is
    // 'static, and nothing else refers to it.
    let pixels = unsafe {
        let p = alloc::alloc::alloc_zeroed(layout) as *mut u32;
        if p.is_null() {
            return Err(display::Error::BadSize);
        }
        core::slice::from_raw_parts_mut(p, words)
    };
    Framebuffer::new(pixels, PANEL.width, PANEL.height).ok_or(display::Error::BadSize)
}

/// What the panel shows, every `scale`th pixel each way, as a 32-bit BMP
/// (any core: a frame switched meanwhile may tear it). None without a
/// panel.
pub fn screenshot(scale: usize) -> Option<Vec<u8>> {
    let at = SCANNED.load(Ordering::Acquire);
    if at == 0 {
        return None;
    }
    let scale = scale.clamp(1, 16);
    let (w, h) = (PANEL.width / scale, PANEL.height / scale);
    let data = w * h * 4;
    let mut out = Vec::with_capacity(54 + data);
    out.extend_from_slice(b"BM");
    for v in [54 + data as u32, 0, 54, 40, w as u32] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&(-(h as i32)).to_le_bytes());
    out.extend_from_slice(&[1, 0, 32, 0]);
    for v in [0, data as u32, 2835, 2835, 0, 0] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    let px = at as *const u32;
    for y in 0..h {
        for x in 0..w {
            // SAFETY: inside the scanned buffer (PANEL's size), which is
            // never freed; read volatile, the display task may draw it.
            let p = unsafe { px.add(y * scale * PANEL.width + x * scale).read_volatile() };
            out.extend_from_slice(&p.to_le_bytes());
        }
    }
    Some(out)
}

/// A framebuffer as what a list plays into.
struct Fb<'a>(&'a mut Framebuffer);

impl Target for Fb<'_> {
    fn size(&self) -> (usize, usize) {
        (self.0.width(), self.0.height())
    }

    fn fill_clipped(&mut self, x0: usize, y0: usize, x1: usize, y1: usize, color: u32) {
        self.0.fill_rect(x0, y0, x1 - x0, y1 - y0, color);
    }

    // (blend: the trait's, a row read back, mixed, written as one span)
    fn read(&self, x: usize, y: usize, out: &mut [u32]) {
        let at = y * self.0.width() + x;
        out.copy_from_slice(&self.0.pixels()[at..at + out.len()]);
    }

    fn write(&mut self, x: usize, y: usize, pixels: &[u32]) {
        self.0.write_span(x, y, pixels);
    }
}

/// The foreground's frames on the screen.
#[embassy_executor::task]
pub async fn task(mut d: Display) {
    let mct = Mct::new();
    let mut shown: Option<Arc<List>> = None;
    let (mut frames, mut busy, mut since) = (0u32, 0u64, Instant::now());
    let mut told = false;
    loop {
        procs::FRAME.wait().await;
        let frame = procs::foreground_frame();
        let same = match (&frame, &shown) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        } && !REDRAW.swap(false, Ordering::Relaxed);
        if same {
            continue;
        }
        let t = mct.count();
        let fb = &mut d.buffers[d.back];
        let on_gpu = match (&frame, d.gpu.as_mut()) {
            (Some(list), Some(g)) if GPU.load(Ordering::Relaxed) => {
                // a full atlas is emptied: once more
                let played = match g.play(list, fb) {
                    Err(gpu::Fail::AtlasFull) => g.play(list, fb),
                    r => r,
                };
                played
                    .inspect_err(|e| {
                        if !told {
                            say!("display: GPU frame failed ({e:?}), in software");
                            told = true;
                        }
                    })
                    .is_ok()
            }
            _ => false,
        };
        if !on_gpu {
            if let Some(g) = d.gpu.as_mut() {
                g.lost(fb);
            }
            match &frame {
                Some(list) => list.play_with(&mut Fb(fb), &mut d.scratch),
                None => fb.fill_rect(0, 0, PANEL.width, PANEL.height, BACKGROUND),
            }
            fb.flush();
        }
        busy += mct.count() - t;
        let address = fb.address() as u32;
        if let Err(e) = d.fimd.show(fb) {
            say!("display: {e:?}");
            continue;
        }
        let deadline = Instant::now() + SWITCH_TIMEOUT;
        while d.fimd.scan_address() != address && Instant::now() < deadline {
            Timer::after(Duration::from_micros(500)).await;
        }
        SCANNED.store(fb.pixels().as_ptr() as usize, Ordering::Release);
        d.back ^= 1;
        shown = frame;
        frames += 1;
        if since.elapsed() >= Duration::from_secs(10) {
            let t = d
                .gpu
                .as_mut()
                .map(|g| core::mem::take(&mut g.times))
                .unwrap_or_default();
            say!(
                "display: {frames} frames in 10 s, {} us each to draw ({} GPU frames: GP {} us, PP {} us)",
                busy / COUNTS_PER_US / u64::from(frames),
                t.frames,
                t.gp_us,
                t.pp_us
            );
            if t.frames > 0 {
                let each = |c: u64| c / COUNTS_PER_US / u64::from(frames);
                say!(
                    "display: us a frame: render {:?}, draw {:?} ({:?}), strips {} (gather {}, streams {}, meshes {}, GPU run {}, clean {}), {} vertices, {} tiles, {} draws kept, {} made",
                    t.render.map(each),
                    t.draw.map(each),
                    gpu::KINDS,
                    each(t.strips),
                    each(t.gather),
                    each(t.streams),
                    each(t.meshes),
                    t.run_us / u64::from(frames),
                    t.clean_us / u64::from(frames),
                    t.verts / u64::from(frames),
                    t.tiles / u64::from(frames),
                    t.kept / u64::from(frames),
                    t.made / u64::from(frames)
                );
            }
            (frames, busy, since) = (0, 0, Instant::now());
        }
    }
}
