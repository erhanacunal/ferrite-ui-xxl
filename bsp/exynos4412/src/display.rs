//! The panel (CPU0): the windows' surfaces, the foreground's on the screen
//! (docs/plan.md, "Windows and the compositor", step 1).
//!
//! [`init`] brings the LCD up at boot (FIMD, LVDS, backlight) showing a
//! blank buffer. A window (a process that has shown a frame) has a
//! [`Surface`]: two buffers of the screen's size and what the player keeps
//! of its frames. [`task`] waits for a frame (`procs::FRAME`: a process's
//! `Screen.Show()`, or the windows changed), plays the foreground's newest
//! list into its surface's buffer that isn't shown (by the GPU, `gpu.rs`,
//! or else the software player, `ferrite_gfx`), and switches the FIMD's
//! window 0 to it at the next vsync, then waits for the switch (polled
//! with timers, so CPU0's other tasks run meanwhile) before that buffer
//! may be drawn again. A frame is a whole picture, so nothing is copied
//! between the two.
//!
//! A window behind the foreground isn't drawn: its process's newest list
//! waits in `procs`. It keeps its surface while it is one of the
//! [`KEEP_HIDDEN`] shown last, so coming back to it is a switch (nothing
//! new to draw) or the tiles that changed; an older one gives its buffers
//! back ([`Display::free`]) and is played whole when it shows again.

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
use ferrite_gfx::{List, Target};

use crate::gpu;
use crate::out::say;
use crate::procs;

/// The backlight while developing: 6 % (15 / 255), to spare the battery
/// (the HAL's default is much brighter).
const BRIGHTNESS: u8 = 15;

pub const PANEL: Timing = LTN101AL03;
/// What shows while no process has drawn.
const BACKGROUND: u32 = rgb(16, 16, 24);
/// Windows behind the foreground that keep their surface (8.2 MB each).
const KEEP_HIDDEN: usize = 2;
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

/// A window's pixels and what goes with them.
struct Surface {
    pid: u32,
    /// [0]: the one shown last (scanned, while this is the window on the
    /// screen); [1]: drawn next
    buffers: [Framebuffer; 2],
    /// the list `buffers[0]` holds
    shown: Option<Arc<List>>,
    /// the player's, of this window's frames
    kept: gpu::Retained,
    /// when it was last on the screen ([`Display::clock`])
    used: u32,
}

pub struct Display {
    fimd: Fimd,
    /// what shows while there is no window
    blank: Framebuffer,
    surfaces: Vec<Surface>,
    /// buffers no surface has
    free: Vec<Framebuffer>,
    /// the window on the screen (None: `blank`)
    on_screen: Option<u32>,
    clock: u32,
    gpu: Option<gpu::Player>,
}

/// The panel on, showing [`BACKGROUND`].
pub fn init(mct: Mct, pmic: Max77686) -> Result<Display, display::Error> {
    let fimd = Fimd::new();
    fimd.power_on()?;
    display::configure_pins();
    let mut blank = buffer()?;
    blank.fill_rect(0, 0, PANEL.width, PANEL.height, BACKGROUND);
    blank.flush();
    fimd.start(&PANEL, &blank)?;
    display::set_lvds(true);
    let end = mct.count() + u64::from(LVDS_SETTLE_MS) * 1000 * COUNTS_PER_US;
    while mct.count() < end {
        core::hint::spin_loop();
    }
    display::set_brightness(BRIGHTNESS);
    SCANNED.store(blank.pixels().as_ptr() as usize, Ordering::Release);
    say!(
        "display: {}x{}, {} framebuffers",
        PANEL.width,
        PANEL.height,
        if blank.is_uncached() {
            "uncached"
        } else {
            "cached"
        }
    );
    let gpu = gpu::start(mct, &blank, pmic);
    Ok(Display {
        fimd,
        blank,
        surfaces: Vec::new(),
        free: Vec::new(),
        on_screen: None,
        clock: 0,
        gpu,
    })
}

impl Display {
    /// The index of `pid`'s surface, made if it has none (None: no memory
    /// for its buffers).
    fn surface(&mut self, pid: u32) -> Option<usize> {
        if let Some(i) = self.surfaces.iter().position(|s| s.pid == pid) {
            return Some(i);
        }
        let mut take = || self.free.pop().map_or_else(buffer, Ok);
        let (a, b) = (take(), take());
        let (a, b) = match (a, b) {
            (Ok(a), Ok(b)) => (a, b),
            (a, b) => {
                self.free.extend(a.ok().into_iter().chain(b.ok()));
                return None;
            }
        };
        self.surfaces.push(Surface {
            pid,
            buffers: [a, b],
            shown: None,
            kept: gpu::Retained::default(),
            used: 0,
        });
        Some(self.surfaces.len() - 1)
    }

    /// The surfaces of windows that are gone (not in `live`), and of those
    /// behind the foreground past the [`KEEP_HIDDEN`] shown last, given up:
    /// their buffers free. Not the one on the screen (the FIMD scans it).
    fn free(&mut self, live: &[u32]) {
        let on = self.on_screen;
        // when the hidden ones were last on the screen, the newest first:
        // those from `least` on stay
        let mut hidden: Vec<u32> = self
            .surfaces
            .iter()
            .filter(|s| Some(s.pid) != on && live.contains(&s.pid))
            .map(|s| s.used)
            .collect();
        hidden.sort_unstable_by(|a, b| b.cmp(a));
        let least = match KEEP_HIDDEN {
            0 => u32::MAX,
            n => hidden.get(n - 1).copied().unwrap_or(0),
        };
        let mut i = 0;
        while i < self.surfaces.len() {
            let s = &self.surfaces[i];
            if Some(s.pid) == on || (live.contains(&s.pid) && s.used >= least) {
                i += 1;
            } else {
                let s = self.surfaces.swap_remove(i);
                self.free.extend(s.buffers);
            }
        }
    }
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

/// Window 0 switched to `fb` at the next vsync, waited for.
async fn switch(fimd: &Fimd, fb: &Framebuffer) -> bool {
    let address = fb.address() as u32;
    if let Err(e) = fimd.show(fb) {
        say!("display: {e:?}");
        return false;
    }
    let deadline = Instant::now() + SWITCH_TIMEOUT;
    while fimd.scan_address() != address && Instant::now() < deadline {
        Timer::after(Duration::from_micros(500)).await;
    }
    SCANNED.store(fb.pixels().as_ptr() as usize, Ordering::Release);
    true
}

/// The windows' frames into their surfaces, the foreground's on the screen.
#[embassy_executor::task]
pub async fn task(mut d: Display) {
    let mct = Mct::new();
    let (mut frames, mut busy, mut since) = (0u32, 0u64, Instant::now());
    let mut told = false;
    let mut live = Vec::new();
    loop {
        procs::FRAME.wait().await;
        let windows = procs::windows();
        live.clear();
        live.extend(windows.iter().map(|w| w.0));
        let redraw = REDRAW.swap(false, Ordering::Relaxed);
        let Some((pid, list)) = windows.last() else {
            // no window: the blank buffer
            if d.on_screen.is_some() && switch(&d.fimd, &d.blank).await {
                d.on_screen = None;
            }
            d.free(&live);
            continue;
        };
        let pid = *pid;
        let Some(i) = d.surface(pid) else {
            if !told {
                say!("display: no memory for a surface");
                told = true;
            }
            continue;
        };
        let Display {
            fimd,
            surfaces,
            gpu,
            on_screen,
            clock,
            ..
        } = &mut d;
        let s = &mut surfaces[i];
        let held = s.shown.as_ref().is_some_and(|a| Arc::ptr_eq(a, list)) && !redraw;
        if held {
            // nothing new; back in front, its picture is there
            if *on_screen != Some(pid) && switch(fimd, &s.buffers[0]).await {
                *clock += 1;
                s.used = *clock;
                *on_screen = Some(pid);
            }
            d.free(&live);
            continue;
        }
        let t = mct.count();
        let fb = &mut s.buffers[1];
        let on_gpu = match gpu.as_mut() {
            Some(g) if GPU.load(Ordering::Relaxed) => {
                // a full atlas is emptied: once more
                let played = match g.play(list, fb, &mut s.kept) {
                    Err(gpu::Fail::AtlasFull) => g.play(list, fb, &mut s.kept),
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
            s.kept.lost(fb);
            list.play_with(&mut Fb(fb), s.kept.scratch());
            fb.flush();
        }
        busy += mct.count() - t;
        if !switch(fimd, fb).await {
            continue;
        }
        s.buffers.swap(0, 1);
        s.shown = Some(list.clone());
        *clock += 1;
        s.used = *clock;
        *on_screen = Some(pid);
        d.free(&live);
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
