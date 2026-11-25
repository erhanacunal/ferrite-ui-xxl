//! The panel (CPU0): the windows' surfaces, composed by the FIMD
//! (docs/plan.md, "Windows and the compositor", steps 1 and 2).
//!
//! [`init`] brings the LCD up at boot (FIMD, LVDS, backlight) showing a
//! blank buffer. A window (a process that has shown a frame) has a
//! [`Surface`]: two buffers of its size ([`window_size`]) and what the
//! player keeps of its frames. [`task`] waits for a frame (`procs::FRAME`:
//! a process's `Screen.Show()`, or the windows changed) and plays each
//! shown window's newest list into its surface's buffer that isn't
//! scanned (by the GPU, `gpu.rs`, or else the software player,
//! `ferrite_gfx`). Nothing is copied or blended here: the FIMD scans the
//! surfaces themselves, the app in front as its window 0 and the status
//! bar as window 1 over it, and what a frame changes (a buffer, a window
//! shown or hidden) is written under one hold of both windows' updates,
//! so it appears at one vsync. A buffer is drawn again only once the FIMD
//! scans the other one.
//!
//! The FIMD's frame interrupt ([`on_interrupt`], at each vsync's start)
//! wakes the waits here and is the frame clock: its time and the measured
//! time between two (`procs::VSYNC_US`, `procs::FRAME_US`) are what the
//! processes' `Looper.PostFrame` frames follow.
//!
//! An app behind the one in front isn't drawn: its process's newest list
//! waits in `procs`, and its frames are held (`procs::set_shown`). It
//! keeps its surface while it is one of the [`KEEP_HIDDEN`] shown last, so
//! coming back to it is a switch (nothing new to draw) or the tiles that
//! changed; an older one gives its buffers back ([`Display::free`]) and is
//! played whole when it shows again. The status bar's height is the top
//! inset of the apps (`procs::set_insets`) while it shows.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::alloc::Layout;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer, with_timeout};
use exynos_4412_rs::drivers::display::{
    self, Fimd, Framebuffer, LTN101AL03, LVDS_SETTLE_MS, Overlay, Timing, rgb,
};
use exynos_4412_rs::drivers::gic::Gic;
use exynos_4412_rs::drivers::max77686::Max77686;
use exynos_4412_rs::drivers::timer::Mct;
use exynos_4412_rs::smp::SpinLock;
use exynos_4412_rs::soc;
use ferrite_format::window;
use ferrite_gfx::{List, Target};

use crate::gpu;
use crate::out::say;
use crate::procs;

/// The backlight while developing: 6 % (15 / 255), to spare the battery
/// (the HAL's default is much brighter).
const BRIGHTNESS: u8 = 15;

pub const PANEL: Timing = LTN101AL03;
/// The status bar's height (a multiple of 16: a GPU target's).
pub const BAR_HEIGHT: usize = 32;
/// What shows while no process has drawn.
const BACKGROUND: u32 = rgb(16, 16, 24);
/// Apps behind the one in front that keep their surface (8.2 MB each).
const KEEP_HIDDEN: usize = 2;
/// The FIMD window the status bar is on (the app: window 0).
const BAR_WINDOW: usize = 1;

/// A window's size in pixels by its kind (`ferrite_format::window`): an
/// app's is the screen, whatever lies over it.
pub fn window_size(kind: u16) -> (usize, usize) {
    match kind {
        window::STATUS_BAR => (PANEL.width, BAR_HEIGHT),
        _ => (PANEL.width, PANEL.height),
    }
}

/// A buffer the panel shows: where the CPU reads its pixels (0: none), its
/// size and the screen line of its top.
#[derive(Clone, Copy)]
struct Layer {
    pixels: usize,
    width: usize,
    height: usize,
    y: usize,
}

const NO_LAYER: Layer = Layer {
    pixels: 0,
    width: 0,
    height: 0,
    y: 0,
};

/// What the panel shows, from the bottom (window 0, the status bar): for
/// [`screenshot`].
static SCANNED: SpinLock<[Layer; 2]> = SpinLock::new([NO_LAYER; 2]);

/// Frames played by the GPU when it is up (else in software); HTTP
/// `POST /api/gpu?on=0|1` switches it, for A/B screenshots and timing.
pub static GPU: AtomicBool = AtomicBool::new(true);
/// Draw the shown frames again (after [`GPU`] changed).
pub static REDRAW: AtomicBool = AtomicBool::new(false);

/// A vsync began ([`on_interrupt`]).
static VSYNC: Signal<CriticalSectionRawMutex, ()> = Signal::new();
/// The frame interrupt comes ([`init`] turned it on, and it behaves).
static TICKING: AtomicBool = AtomicBool::new(false);
/// Frame interrupts taken in the second [`STORM_FROM`]: far more than the
/// panel's 60 means the interrupt doesn't clear, and it is turned off (the
/// waits then poll, the frame clock runs free).
static STORM: AtomicU32 = AtomicU32::new(0);
static STORM_FROM: AtomicU32 = AtomicU32::new(0);
const STORM_LIMIT: u32 = 1000;

/// Longest wait for a buffer switch.
const SWITCH_TIMEOUT: Duration = Duration::from_millis(100);
/// Longest wait for a vsync (three frames).
const VSYNC_TIMEOUT: Duration = Duration::from_millis(50);
/// Between looks at what the FIMD scans, around a vsync.
const POLL: Duration = Duration::from_micros(250);
const COUNTS_PER_US: u64 = soc::MCT_CLOCK_HZ as u64 / 1_000_000;

/// A window's pixels and what goes with them.
struct Surface {
    pid: u32,
    /// [0]: the one shown last (scanned, while this window is on the
    /// screen); [1]: drawn next
    buffers: [Framebuffer; 2],
    /// the list `buffers[0]` holds
    shown: Option<Arc<List>>,
    /// the player's, of this window's frames
    kept: gpu::Retained,
    /// when it was last put on the screen ([`Display::clock`])
    used: u32,
}

pub struct Display {
    fimd: Fimd,
    /// what window 0 shows while there is no app
    blank: Framebuffer,
    surfaces: Vec<Surface>,
    /// buffers no surface has
    free: Vec<Framebuffer>,
    /// the windows on the screen: the app (None: `blank`), the status bar
    on: [Option<u32>; 2],
    clock: u32,
    gpu: Option<gpu::Player>,
    /// a failure was said (once)
    told: bool,
}

/// The panel on, showing [`BACKGROUND`].
pub fn init(mct: Mct, pmic: Max77686) -> Result<Display, display::Error> {
    let fimd = Fimd::new();
    fimd.power_on()?;
    display::configure_pins();
    let mut blank = buffer(PANEL.width, PANEL.height)?;
    blank.fill_rect(0, 0, PANEL.width, PANEL.height, BACKGROUND);
    blank.flush();
    fimd.start(&PANEL, &blank)?;
    display::set_lvds(true);
    let end = mct.count() + u64::from(LVDS_SETTLE_MS) * 1000 * COUNTS_PER_US;
    while mct.count() < end {
        core::hint::spin_loop();
    }
    display::set_brightness(BRIGHTNESS);
    SCANNED.lock()[0] = layer(&blank);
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
    // the frame interrupt, to this core
    fimd.enable_frame_interrupt();
    let gic = Gic::new();
    gic.set_target(soc::FIMD_IRQ, 0);
    TICKING.store(true, Ordering::Release);
    gic.enable(soc::FIMD_IRQ);
    Ok(Display {
        fimd,
        blank,
        surfaces: Vec::new(),
        free: Vec::new(),
        on: [None; 2],
        clock: 0,
        gpu,
        told: false,
    })
}

/// The interrupt `id`, if it is the FIMD's (`handle_irq`, CPU0): a vsync
/// began. Its time and the time between two go to `procs` (the frame
/// clock); who waits for a vsync here is woken.
pub fn on_interrupt(id: u16) -> bool {
    if id != soc::FIMD_IRQ {
        return false;
    }
    let t = Mct::new().count() / COUNTS_PER_US;
    if Fimd::new().take_frame_interrupt() {
        let dt = t.saturating_sub(procs::VSYNC_US.swap(t, Ordering::AcqRel));
        // (a frame's time: not the first one's, nor after a missed vsync)
        if (12_000..22_000).contains(&dt) {
            let p = procs::FRAME_US.load(Ordering::Relaxed);
            procs::FRAME_US.store((p * 7 + dt as u32 + 4) / 8, Ordering::Relaxed);
        }
        VSYNC.signal(());
    }
    let second = (t / 1_000_000) as u32;
    if STORM_FROM.swap(second, Ordering::Relaxed) != second {
        STORM.store(0, Ordering::Relaxed);
    }
    if STORM.fetch_add(1, Ordering::Relaxed) == STORM_LIMIT {
        Gic::new().disable(soc::FIMD_IRQ);
        TICKING.store(false, Ordering::Release);
        procs::VSYNC_US.store(0, Ordering::Release);
    }
    true
}

/// The next vsync's start; without the interrupt, a short while.
async fn vsync() {
    if TICKING.load(Ordering::Acquire) {
        VSYNC.reset();
        let _ = with_timeout(VSYNC_TIMEOUT, VSYNC.wait()).await;
    } else {
        Timer::after(POLL).await;
    }
}

fn layer(fb: &Framebuffer) -> Layer {
    Layer {
        pixels: fb.pixels().as_ptr() as usize,
        width: fb.width(),
        height: fb.height(),
        y: 0,
    }
}

impl Display {
    /// The index of `pid`'s surface (a window of `kind`), made if it has
    /// none (None: no memory for its buffers).
    fn surface(&mut self, pid: u32, kind: u16) -> Option<usize> {
        if let Some(i) = self.surfaces.iter().position(|s| s.pid == pid) {
            return Some(i);
        }
        let (w, h) = window_size(kind);
        let free = &mut self.free;
        let mut take = || match free.iter().position(|b| (b.width(), b.height()) == (w, h)) {
            Some(i) => Ok(free.swap_remove(i)),
            None => buffer(w, h),
        };
        let (a, b) = match (take(), take()) {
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

    /// Window `w`'s picture: its surface's index, and whether its newest
    /// list was played just now, into `buffers[1]` (else `buffers[0]`
    /// holds it already). None: no memory for a surface.
    fn draw(&mut self, w: &procs::Window, redraw: bool) -> Option<(usize, bool)> {
        let Some(i) = self.surface(w.pid, w.kind) else {
            if !self.told {
                say!("display: no memory for a surface");
                self.told = true;
            }
            return None;
        };
        let s = &mut self.surfaces[i];
        if s.shown.as_ref().is_some_and(|a| Arc::ptr_eq(a, &w.frame)) && !redraw {
            return Some((i, false));
        }
        let fb = &mut s.buffers[1];
        let on_gpu = match self.gpu.as_mut() {
            Some(g) if GPU.load(Ordering::Relaxed) => {
                // a full atlas is emptied: once more
                let played = match g.play(&w.frame, fb, &mut s.kept) {
                    Err(gpu::Fail::AtlasFull) => g.play(&w.frame, fb, &mut s.kept),
                    r => r,
                };
                if let Err(e) = &played
                    && !self.told
                {
                    say!("display: GPU frame failed ({e:?}), in software");
                    self.told = true;
                }
                played.is_ok()
            }
            _ => false,
        };
        if !on_gpu {
            s.kept.lost(fb);
            w.frame.play_with(&mut Fb(fb), s.kept.scratch());
            fb.flush();
        }
        Some((i, true))
    }

    /// The surfaces of windows that are gone (not in `live`), and of those
    /// not on the screen past the [`KEEP_HIDDEN`] shown last, given up:
    /// their buffers free. Not those on the screen (the FIMD scans them).
    fn free(&mut self, live: &[u32]) {
        let on = self.on;
        let shown = |s: &Surface| on.contains(&Some(s.pid));
        // when the hidden ones were last on the screen, the newest first:
        // those from `least` on stay
        let mut hidden: Vec<u32> = self
            .surfaces
            .iter()
            .filter(|s| !shown(s) && live.contains(&s.pid))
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
            if shown(s) || (live.contains(&s.pid) && s.used >= least) {
                i += 1;
            } else {
                let s = self.surfaces.swap_remove(i);
                self.free.extend(s.buffers);
            }
        }
    }
}

/// `width` x `height` pixels from the heap, on whole pages.
fn buffer(width: usize, height: usize) -> Result<Framebuffer, display::Error> {
    let words = width * height;
    let bytes = (words * 4).next_multiple_of(4096);
    let layout = Layout::from_size_align(bytes, 4096).map_err(|_| display::Error::BadSize)?;
    // SAFETY: a non-zero size; the block is never freed, so the slice is
    // 'static, and nothing else refers to it.
    let pixels = unsafe {
        let p = alloc::alloc::alloc_zeroed(layout) as *mut u32;
        if p.is_null() {
            return Err(display::Error::BadSize);
        }
        core::slice::from_raw_parts_mut(p, bytes / 4)
    };
    Framebuffer::new(pixels, width, height).ok_or(display::Error::BadSize)
}

/// What the panel shows, every `scale`th pixel each way, as a 32-bit BMP:
/// the buffers the FIMD scans, put together as it does (the status bar is
/// opaque: its lines are its own). Any core; a frame switched meanwhile
/// may tear it. None without a panel.
pub fn screenshot(scale: usize) -> Option<Vec<u8>> {
    let layers = *SCANNED.lock();
    if layers[0].pixels == 0 {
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
    for y in 0..h {
        let sy = y * scale;
        // the topmost layer with this line
        let l = layers
            .iter()
            .rev()
            .find(|l| l.pixels != 0 && sy >= l.y && sy - l.y < l.height)
            .unwrap_or(&layers[0]);
        let px = l.pixels as *const u32;
        for x in 0..w {
            let sx = x * scale;
            let p = if sx < l.width && sy >= l.y && sy - l.y < l.height {
                // SAFETY: inside a scanned buffer (its size), which is
                // never freed; read volatile, the display task may draw it.
                unsafe { px.add((sy - l.y) * l.width + sx).read_volatile() }
            } else {
                0
            };
            out.extend_from_slice(&(p & 0x00ff_ffff).to_le_bytes());
        }
    }
    Some(out)
}

/// A framebuffer as what a list plays into. The pixels are written
/// opaque (alpha 255): the FIMD blends a window over those below by it.
struct Fb<'a>(&'a mut Framebuffer);

const OPAQUE: u32 = 0xff00_0000;

impl Target for Fb<'_> {
    fn size(&self) -> (usize, usize) {
        (self.0.width(), self.0.height())
    }

    fn fill_clipped(&mut self, x0: usize, y0: usize, x1: usize, y1: usize, color: u32) {
        self.0.fill_rect(x0, y0, x1 - x0, y1 - y0, color | OPAQUE);
    }

    // (blend: the trait's, a row read back, mixed, written as one span)
    fn read(&self, x: usize, y: usize, out: &mut [u32]) {
        let at = y * self.0.width() + x;
        out.copy_from_slice(&self.0.pixels()[at..at + out.len()]);
    }

    fn write(&mut self, x: usize, y: usize, pixels: &[u32]) {
        let mut row = [0u32; 256];
        for (i, part) in pixels.chunks(row.len()).enumerate() {
            let out = &mut row[..part.len()];
            for (o, p) in out.iter_mut().zip(part) {
                *o = p | OPAQUE;
            }
            self.0.write_span(x + i * 256, y, out);
        }
    }
}

/// The windows' frames into their surfaces, and those on the screen.
#[embassy_executor::task]
pub async fn task(mut d: Display) {
    let mct = Mct::new();
    let (mut frames, mut busy, mut since) = (0u32, 0u64, Instant::now());
    // waiting for the FIMD to scan a frame: MCT counts, and vsyncs
    let (mut switching, mut vsyncs) = (0u64, 0u32);
    let mut live = Vec::new();
    loop {
        procs::FRAME.wait().await;
        let windows = procs::windows();
        live.clear();
        live.extend(windows.iter().map(|w| w.pid));
        let redraw = REDRAW.swap(false, Ordering::Relaxed);
        // the newest of each kind shows
        let newest = |kind: u16| windows.iter().rev().find(|w| w.kind == kind);
        let shown = [newest(window::APP), newest(window::STATUS_BAR)];
        let t = mct.count();
        let drawn = shown.map(|w| w.and_then(|w| d.draw(w, redraw)));
        if drawn.iter().flatten().any(|d| d.1) {
            busy += mct.count() - t;
            frames += 1;
        }
        // what changes on the screen: a new picture, or another window
        let now = drawn.map(|x| x.map(|(i, _)| d.surfaces[i].pid));
        let changes = [0, 1].map(|k| drawn[k].is_some_and(|x| x.1) || now[k] != d.on[k]);
        if changes[0] || changes[1] {
            let buffer_of =
                |k: usize| drawn[k].map(|(i, new)| &d.surfaces[i].buffers[usize::from(new)]);
            // both windows' registers at one vsync
            let both = 1 | 1 << BAR_WINDOW;
            d.fimd.hold_updates(both);
            let mut ok = true;
            if changes[0] {
                ok &= d
                    .fimd
                    .show(buffer_of(0).unwrap_or(&d.blank))
                    .inspect_err(|e| say!("display: {e:?}"))
                    .is_ok();
            }
            if changes[1] {
                let overlay = buffer_of(1).map(|fb| Overlay {
                    address: fb.address(),
                    stride: fb.stride(),
                    width: fb.width(),
                    height: fb.height(),
                    x: 0,
                    y: 0,
                    alpha: 255,
                });
                ok &= d
                    .fimd
                    .set_overlay(BAR_WINDOW, overlay.as_ref())
                    .inspect_err(|e| say!("display: {e:?}"))
                    .is_ok();
            }
            d.fimd.release_updates(both);
            // until the FIMD scans them (a window hidden: a vsync)
            let want = [0, 1].map(|k| match (changes[k], buffer_of(k)) {
                (true, Some(fb)) => Some(fb.address() as u32),
                (true, None) if k == 0 => Some(d.blank.address() as u32),
                _ => None,
            });
            let there = || {
                want[0].is_none_or(|a| d.fimd.scan_address() == a)
                    && want[1].is_none_or(|a| d.fimd.overlay_scan_address(BAR_WINDOW) == a)
            };
            let deadline = Instant::now() + SWITCH_TIMEOUT;
            let t = mct.count();
            'switch: loop {
                vsync().await;
                vsyncs += 1;
                // (the registers may follow the interrupt by a little)
                for _ in 0..8 {
                    if there() || Instant::now() >= deadline {
                        break 'switch;
                    }
                    Timer::after(POLL).await;
                }
            }
            switching += mct.count() - t;
            if ok {
                let mut scanned = [layer(&d.blank), NO_LAYER];
                for k in 0..2 {
                    let Some((i, new)) = drawn[k] else {
                        continue;
                    };
                    let s = &mut d.surfaces[i];
                    if new {
                        s.buffers.swap(0, 1);
                        s.shown = shown[k].map(|w| w.frame.clone());
                    }
                    if now[k] != d.on[k] {
                        d.clock += 1;
                        s.used = d.clock;
                    }
                    scanned[k] = layer(&s.buffers[0]);
                }
                *SCANNED.lock() = scanned;
                d.on = now;
            }
        }
        d.free(&live);
        // who is on the screen gets frames; the bar is over the apps' top
        procs::set_shown(&d.on);
        procs::set_insets(if d.on[1].is_some() {
            BAR_HEIGHT as u32
        } else {
            0
        });
        if frames > 0 && since.elapsed() >= Duration::from_secs(10) {
            let t = d
                .gpu
                .as_mut()
                .map(|g| core::mem::take(&mut g.times))
                .unwrap_or_default();
            say!(
                "display: {frames} frames in 10 s, {} us each to draw ({} GPU frames: GP {} us, PP {} us), {} us till shown ({vsyncs} vsyncs, one every {} us)",
                busy / COUNTS_PER_US / u64::from(frames),
                t.frames,
                t.gp_us,
                t.pp_us,
                switching / COUNTS_PER_US / u64::from(frames),
                procs::FRAME_US.load(Ordering::Relaxed)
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
            (switching, vsyncs) = (0, 0);
        }
    }
}
