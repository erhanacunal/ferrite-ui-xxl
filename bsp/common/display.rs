//! The screen (CPU0), both boards': the windows' surfaces, composed by the
//! FIMD (docs/plan.md, "Windows and the compositor", steps 1-3).
//!
//! The board's `screen` brings the panel up at boot showing a blank
//! buffer ([`Display::new`]), takes the frame interrupt ([`vsync_began`]),
//! sets the FIMD's windows (`screen::set_plane`) and sleeps
//! (`screen::standby`); its `gpu` plays frames when it can. A window (a process that has shown a frame) has a
//! [`Surface`]: two buffers of its size ([`window_size`]) and what the
//! player keeps of its frames. The window manager ([`WM`], `ferrite_wm`)
//! orders the windows and says what the screen shows: a scene of layers
//! (a window's place and plane alpha), which changes by itself while a
//! transition runs. [`task`] waits for a frame (`procs::FRAME`: a
//! process's `Screen.Show()`, the windows changed, an app raised), or for
//! the next vsync while a transition runs, and plays each layer's newest
//! list into its surface's buffer that isn't scanned (by the GPU,
//! `gpu.rs`, or else the software player, `ferrite_gfx`). Nothing is
//! copied or blended here: the FIMD scans the surfaces themselves, each
//! layer on one of its windows (`Scene::planes`: at rest the app in front
//! on window 0 and the status bar on 1 over it; while an app slides or
//! fades, the one under it on 0, the moving one on 1, the bar on 2), and
//! what a frame changes (a buffer, a place, an alpha, a window shown or
//! hidden) is written under one hold of all the windows' updates, so it
//! appears at one vsync. A buffer is drawn again only once the FIMD scans
//! the other one.
//!
//! The FIMD's frame interrupt ([`vsync_began`], at each vsync's start)
//! wakes the waits here and is the frame clock: its time and the measured
//! time between two (`procs::VSYNC_US`, `procs::FRAME_US`) are what the
//! processes' `Looper.PostFrame` frames follow.
//!
//! An app behind the one in front isn't drawn: its process's newest list
//! waits in `procs`, and its frames are held (`procs::set_shown`). It
//! keeps its surface while it is one of the [`KEEP_HIDDEN`] shown last, so
//! coming back to it is a switch (nothing new to draw) or the tiles that
//! changed; an older one gives its buffers back ([`Display::free`]) and is
//! played whole when it shows again. A window whose process ended keeps
//! its surface while it is in the scene (sliding or fading away). The
//! status bar's height is the top inset of the apps (`procs::set_insets`)
//! while it shows.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::alloc::Layout;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer, with_timeout};
use ferrite_format::window;
use ferrite_gfx::{List, Target};
use ferrite_wm::{Anim, Manager, PLANES};

use crate::hal::{Framebuffer, Mct, SpinLock, soc};
use crate::out::say;
use crate::screen::{self, BAR_HEIGHT, HEIGHT, WIDTH};
use crate::{gpu, procs};

/// What shows while no process has drawn.
pub const BACKGROUND: u32 = 0x10_1018;
/// Apps behind the one in front that keep their surface (8.2 MB each).
const KEEP_HIDDEN: usize = 2;
/// The surface the GPU composes into (no process's: pids count from 1).
const COMPOSITION: u32 = 0;
/// The FIMD's windows, all of them (bit n: window n).
const ALL_WINDOWS: u32 = (1 << PLANES) - 1;

/// The window manager: [`task`] tells it the windows and shows its scene;
/// the others ask it ([`focus`], [`touch`]) or [`raise`] an app. Never
/// held together with `procs`' lock.
pub static WM: SpinLock<Manager> = SpinLock::new(Manager::new(WIDTH as i32, HEIGHT as i32, BAR_HEIGHT as i32));

/// The screen's pixels to the apps' unit (the board's).
pub const DENSITY: usize = screen::DENSITY;

/// A window's size in pixels by its kind (`ferrite_format::window`): the
/// screen, whatever lies over it (the status bar's too: its top shows,
/// [`expand_bar`]).
pub fn window_size(kind: u16) -> (usize, usize) {
    let _ = kind;
    (WIDTH, HEIGHT)
}

/// The status bar `pid`'s window shown `rows` units down (its panel pulled
/// down; `ferrite_wm::Manager::expand_bar`): whether `pid` is the status
/// bar.
pub fn expand_bar(pid: u32, rows: u32) -> bool {
    let px = rows.min(1 << 16) as i32 * DENSITY as i32;
    let changed = {
        let mut wm = WM.lock();
        if wm.bar() != Some(pid) {
            return false;
        }
        wm.expand_bar(px)
    };
    if changed {
        procs::FRAME.signal(());
    }
    true
}

/// The status bar told to close its panel if it is open (the home key, the
/// recent apps, back: `Input.CollapsePanels`): whether it was open.
pub fn collapse_panels() -> bool {
    let (open, bar) = {
        let wm = WM.lock();
        (wm.bar_open(), wm.bar())
    };
    if open && bar.is_some() {
        let _ = procs::send(bar, procs::Msg::new(procs::COLLAPSE_PANELS, 0, None));
    }
    open
}

/// The power key held: the status bar told to show its power menu
/// (`Input.PowerMenu`). Whether there is one to tell.
pub fn power_menu() -> bool {
    let bar = WM.lock().bar();
    bar.is_some() && procs::send(bar, procs::Msg::new(procs::POWER_MENU, 0, None)).is_ok()
}

/// The app in front (keys and messages without a pid go to it).
pub fn focus() -> Option<u32> {
    WM.lock().focus()
}

/// Puts app `pid` in front, coming by `anim`. False: it has no window.
pub fn raise(pid: u32, anim: Anim) -> bool {
    let raised = WM.lock().raise(pid, anim);
    if raised {
        procs::FRAME.signal(());
    }
    raised
}

/// The launcher in front (`ferrite_wm::Manager::home`), the status bar's
/// panel closed. False: none shows.
pub fn home() -> bool {
    collapse_panels();
    let home = WM.lock().home();
    procs::FRAME.signal(());
    home
}

/// App `pid`, just started, grows in when it shows (a launcher's start).
pub fn expect(pid: u32, anim: Anim) {
    WM.lock().expect(pid, anim);
}

/// Where a touch at (`x`, `y`) on the screen goes: the window under the
/// finger where it went down, until it lifts, and the point in that
/// window (`ferrite_wm::Manager::touch`).
/// The point is in the window's units (its pixels over [`DENSITY`]).
pub fn touch(what: i32, x: i32, y: i32, finger: usize) -> Option<(u32, i32, i32)> {
    let d = DENSITY as i32;
    let to = WM.lock().touch(what, x, y, finger).map(|(pid, x, y)| (pid, x.div_euclid(d), y.div_euclid(d)));
    if to.is_none() {
        // (the recent apps may have taken it: scrolled, or an app picked)
        procs::FRAME.signal(());
    }
    to
}

/// The recent apps shown, or (when they are) the app that was in front
/// again; the status bar's panel closed. False: no app.
pub fn recents() -> bool {
    collapse_panels();
    let shown = {
        let mut wm = WM.lock();
        if wm.recents() {
            let top = wm.focus();
            top.is_some_and(|p| wm.raise(p, Anim::Scale))
        } else {
            wm.show_recents()
        }
    };
    procs::FRAME.signal(());
    shown
}

/// A buffer the panel shows: where the CPU reads its pixels (0: none), its
/// size, its place on the screen and its plane alpha.
#[derive(Clone, Copy)]
struct Layer {
    pixels: usize,
    width: usize,
    height: usize,
    x: i32,
    y: i32,
    alpha: u8,
}

const NO_LAYER: Layer = Layer {
    pixels: 0,
    width: 0,
    height: 0,
    x: 0,
    y: 0,
    alpha: 0,
};

/// What the panel shows, its windows from the bottom: for [`screenshot`].
static SCANNED: SpinLock<[Layer; PLANES]> = SpinLock::new([NO_LAYER; PLANES]);
/// A screenshot reads the buffers scanned (`screenshot`): no frame is
/// played till it is done.
static SHOOTING: AtomicBool = AtomicBool::new(false);

/// What a FIMD window shows: whose surface, which of its buffers (its
/// address), where and how opaque.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Shown {
    pid: u32,
    address: usize,
    x: i32,
    y: i32,
    alpha: u8,
    /// its first rows (the status bar's strip, or more of it)
    rows: i32,
}

/// Frames played by the GPU when it is up (else in software); the setting
/// `gpu` (`settings`, kept) and HTTP `POST /api/gpu?on=0|1` (not kept,
/// for A/B screenshots and timing) switch it.
pub static GPU: AtomicBool = AtomicBool::new(true);
/// Whether the GPU passed its self-test (its player runs): `GPU` can be on.
pub static GPU_OK: AtomicBool = AtomicBool::new(false);
/// Draw the shown frames again (after [`GPU`] changed).
pub static REDRAW: AtomicBool = AtomicBool::new(false);

/// The screen asleep (the backlight, the LVDS and the FIMD off, no
/// frames for anyone, the CPU slowed): asked for ([`set_asleep`]: the
/// power key, the screen's timeout), and as the display task has it.
static WANT_ASLEEP: AtomicBool = AtomicBool::new(false);
static ASLEEP: AtomicBool = AtomicBool::new(false);
/// When the screen last woke (`Instant` µs): the touches the controller
/// kept meanwhile are dropped a while ([`just_woke`]).
static WOKE_US: AtomicU64 = AtomicU64::new(0);
const WOKE_DROP_US: u64 = 300_000;

/// Puts the board in standby (any core): the display task does it at its
/// next pass, until the power key wakes it (`false`: no longer asked).
pub fn set_asleep(on: bool) {
    if WANT_ASLEEP.swap(on, Ordering::AcqRel) != on {
        procs::FRAME.signal(());
    }
}

/// Whether the screen is asleep, or going to (touches are dropped).
pub fn asleep() -> bool {
    WANT_ASLEEP.load(Ordering::Acquire)
}

/// The screen woke a moment ago (touches are dropped).
pub fn just_woke() -> bool {
    let at = WOKE_US.load(Ordering::Acquire);
    at != 0 && Instant::now().as_micros() < at + WOKE_DROP_US
}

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
    /// per buffer: a number its pixels change with (a SURFACE's picture)
    serials: [u64; 2],
    /// the player's, of this window's frames
    kept: gpu::Retained,
    /// when it was last put on the screen ([`Display::clock`])
    used: u32,
}

pub struct Display {
    /// what window 0 shows while there is no app
    blank: Framebuffer,
    surfaces: Vec<Surface>,
    /// buffers no surface has
    free: Vec<Framebuffer>,
    /// what each FIMD window shows (window 0's None: `blank`)
    planes: [Option<Shown>; PLANES],
    /// the windows in the scene shown last
    on: Vec<u32>,
    clock: u32,
    /// the last of the pictures' `serials`
    serial: u64,
    /// what the composition's front buffer holds: its layers and their
    /// pictures' serials
    composed: Vec<(ferrite_wm::Layer, u64)>,
    gpu: Option<gpu::Player>,
    /// a failure was said (once)
    told: bool,
}

impl Display {
    /// The screen's state, the panel showing `blank` (window 0, of the
    /// screen's size), `gpu` the player if the GPU is up; the frame
    /// interrupt on if `ticking`.
    pub fn new(blank: Framebuffer, gpu: Option<gpu::Player>, ticking: bool) -> Display {
        SCANNED.lock()[0] = layer(&blank, 0, 0, 255, HEIGHT as i32);
        GPU_OK.store(gpu.is_some(), Ordering::Relaxed);
        TICKING.store(ticking, Ordering::Release);
        Display {
            blank,
            surfaces: Vec::new(),
            free: Vec::new(),
            planes: [None; PLANES],
            on: Vec::new(),
            clock: 0,
            serial: 0,
            composed: Vec::new(),
            gpu,
            told: false,
        }
    }
}

/// A frame interrupt was taken at `t` (MCT µs; the board's handler, CPU0):
/// a vsync began. Its time and the time between two go to `procs` (the
/// frame clock); who waits for a vsync here is woken. False when they come
/// far more often than a panel's 60 a second (the interrupt doesn't
/// clear): the board turns it off, the waits then poll and the frame clock
/// runs free.
pub fn vsync_began(t: u64) -> bool {
    let dt = t.saturating_sub(procs::VSYNC_US.swap(t, Ordering::AcqRel));
    // (a frame's time: not the first one's, nor after a missed vsync)
    if (12_000..22_000).contains(&dt) {
        let p = procs::FRAME_US.load(Ordering::Relaxed);
        procs::FRAME_US.store((p * 7 + dt as u32 + 4) / 8, Ordering::Relaxed);
    }
    #[cfg(feature = "user")]
    crate::userland::publish_clocks();
    VSYNC.signal(());
    let second = (t / 1_000_000) as u32;
    if STORM_FROM.swap(second, Ordering::Relaxed) != second {
        STORM.store(0, Ordering::Relaxed);
    }
    if STORM.fetch_add(1, Ordering::Relaxed) == STORM_LIMIT {
        TICKING.store(false, Ordering::Release);
        procs::VSYNC_US.store(0, Ordering::Release);
        return false;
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

fn layer(fb: &Framebuffer, x: i32, y: i32, alpha: u8, rows: i32) -> Layer {
    Layer {
        pixels: fb.pixels().as_ptr() as usize,
        width: fb.width(),
        height: (rows.max(0) as usize).min(fb.height()),
        x,
        y,
        alpha,
    }
}

impl Display {
    /// Light standby (xl's): no frames for anyone, the other cores
    /// parked (`standby`: CPU3 with the WiFi chip off), then the board's
    /// (`screen::standby`: the GPU off, the screen off, CPU0 asleep until
    /// the power key; held 2 s: off); after, all back in the reverse order.
    async fn standby(&mut self) {
        procs::set_shown(&[]);
        ASLEEP.store(true, Ordering::Release);
        crate::settings::save_now();
        // (the DMA plays the ring on while CPU0 sleeps)
        crate::audio::silence();
        if !crate::standby::park_others().await {
            return;
        }
        if screen::standby(&mut self.gpu, &self.blank) {
            // (the FIMD's windows set up again: every one set anew)
            self.planes = core::array::from_fn(|_| None);
        }
        GPU_OK.store(self.gpu.is_some(), Ordering::Relaxed);
        crate::standby::release();
        WOKE_US.store(Instant::now().as_micros(), Ordering::Release);
    }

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
            serials: [0; 2],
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
        self.serial += 1;
        s.serials[1] = self.serial;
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
        // a list made to cost (past the players' work: nothing more of it
        // drawn): its process stopped, the user told
        if s.kept.scratch().take_over() {
            say!("display: [{}]'s frame passed the players' budget", w.pid);
            procs::kill_for(w.pid, alloc::string::String::from("its frame passed the players' budget"));
        }
        Some((i, true))
    }

    /// `layers` composed ([`ferrite_wm::compose`]) into the
    /// [`COMPOSITION`] surface, from the pictures in `pics` (pid, surface,
    /// which buffer): its index, and whether it was drawn just now into
    /// `buffers[1]` (else `buffers[0]` holds it: nothing moved, no picture
    /// changed). None: no memory for it.
    fn compose(
        &mut self,
        layers: &[ferrite_wm::Layer],
        pics: &[(u32, usize, bool)],
        redraw: bool,
    ) -> Option<(usize, bool)> {
        let pic = |pid: u32| pics.iter().find(|p| p.0 == pid).map(|p| (p.1, usize::from(p.2)));
        let key: Vec<(ferrite_wm::Layer, u64)> = layers
            .iter()
            .filter_map(|l| {
                let (j, b) = pic(l.pid)?;
                Some((*l, self.surfaces[j].serials[b]))
            })
            .collect();
        let Some(i) = self.surface(COMPOSITION, window::APP) else {
            if !self.told {
                say!("display: no memory to compose");
                self.told = true;
            }
            return None;
        };
        if key == self.composed && !redraw {
            return Some((i, false));
        }
        let list = ferrite_wm::compose(layers, BACKGROUND, WIDTH as i32, HEIGHT as i32);
        // the pictures, where they are (the surfaces stay put meanwhile)
        let mut gpu_pictures = BTreeMap::new();
        for &(l, serial) in &key {
            let (j, b) = pic(l.pid)?;
            let fb = &self.surfaces[j].buffers[b];
            let p = gpu::Picture {
                address: fb.address(),
                width: fb.width(),
                height: fb.height(),
                stride: fb.stride(),
                serial,
            };
            gpu_pictures.insert(l.pid, p);
        }
        self.serial += 1;
        let serial = self.serial;
        let (before, rest) = self.surfaces.split_at_mut(i);
        let (s, after) = rest.split_first_mut()?;
        s.serials[1] = serial;
        let fb = &mut s.buffers[1];
        let on_gpu = match self.gpu.as_mut() {
            Some(g) if GPU.load(Ordering::Relaxed) => {
                g.set_pictures(gpu_pictures);
                let played = g.play(&list, fb, &mut s.kept);
                if let Err(e) = &played
                    && !self.told
                {
                    say!("display: GPU composition failed ({e:?}), in software");
                    self.told = true;
                }
                played.is_ok()
            }
            _ => false,
        };
        if !on_gpu {
            let other = |j: usize| match j.cmp(&i) {
                core::cmp::Ordering::Less => before.get(j),
                core::cmp::Ordering::Greater => after.get(j - i - 1),
                core::cmp::Ordering::Equal => None,
            };
            let pictures = |id: u32| {
                let (j, b) = pic(id)?;
                let fb = &other(j)?.buffers[b];
                let (w, h) = (fb.width(), fb.height());
                ferrite_gfx::Picture::new(fb.pixels(), w, h, fb.stride() / 4, true)
            };
            s.kept.lost(fb);
            list.play_over(&mut Fb(fb), s.kept.scratch(), &pictures);
            fb.flush();
        }
        self.composed = key;
        Some((i, true))
    }

    /// The surfaces of windows that are gone (not in `live`), and of those
    /// not on the screen past the [`KEEP_HIDDEN`] shown last, given up:
    /// their buffers free. Not those in the scene (the FIMD scans them, or
    /// a transition is about to).
    fn free(&mut self, live: &[u32]) {
        let on = core::mem::take(&mut self.on);
        let shown = |s: &Surface| on.contains(&s.pid);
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
                if s.pid == COMPOSITION {
                    self.composed.clear();
                }
                self.free.extend(s.buffers);
            }
        }
        self.on = on;
    }
}

/// `width` x `height` pixels from the heap, on whole pages.
pub fn buffer(width: usize, height: usize) -> Result<Framebuffer, &'static str> {
    let words = width * height;
    let bytes = (words * 4).next_multiple_of(4096);
    let layout = Layout::from_size_align(bytes, 4096).map_err(|_| "a buffer's size")?;
    // SAFETY: a non-zero size; the block is never freed, so the slice is
    // 'static, and nothing else refers to it.
    let pixels = unsafe {
        let p = alloc::alloc::alloc_zeroed(layout) as *mut u32;
        if p.is_null() {
            return Err("no memory for a buffer");
        }
        core::slice::from_raw_parts_mut(p, bytes / 4)
    };
    Framebuffer::new(pixels, width, height).ok_or("a buffer's size")
}

/// What the panel shows, every `scale`th pixel each way, as a 32-bit BMP:
/// the buffers the FIMD scans, put together as it does (each window over
/// those below by its plane alpha; their pixels are opaque). Any core; a
/// frame switched meanwhile may tear it. None without a panel.
pub fn screenshot(scale: usize) -> Option<Vec<u8>> {
    // no frame played meanwhile: a buffer read here would be the next
    // one's back buffer, drawn into while it is read (a torn picture)
    struct Shot;
    impl Drop for Shot {
        fn drop(&mut self) {
            SHOOTING.store(false, Ordering::Release);
        }
    }
    SHOOTING.store(true, Ordering::Release);
    let _shot = Shot;
    let layers = *SCANNED.lock();
    if layers[0].pixels == 0 {
        return None;
    }
    let scale = scale.clamp(1, 16);
    let (w, h) = (WIDTH / scale, HEIGHT / scale);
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
        let sy = (y * scale) as i32;
        for x in 0..w {
            let sx = (x * scale) as i32;
            let mut p = 0u32;
            for l in layers.iter().filter(|l| l.pixels != 0) {
                let (lx, ly) = (sx - l.x, sy - l.y);
                if lx < 0 || ly < 0 || lx as usize >= l.width || ly as usize >= l.height {
                    continue;
                }
                let px = l.pixels as *const u32;
                // SAFETY: inside a scanned buffer (its size), which is
                // never freed; read volatile, the display task may draw it.
                let q = unsafe { px.add(ly as usize * l.width + lx as usize).read_volatile() };
                p = mix(p, q, l.alpha);
            }
            out.extend_from_slice(&(p & 0x00ff_ffff).to_le_bytes());
        }
    }
    Some(out)
}

/// `top` over `below` by `alpha` (both opaque).
fn mix(below: u32, top: u32, alpha: u8) -> u32 {
    if alpha == 255 {
        return top;
    }
    let a = u32::from(alpha);
    [0, 8, 16].iter().fold(0, |out, s| {
        let (b, t) = (below >> s & 0xff, top >> s & 0xff);
        out | ((t * a + b * (255 - a) + 127) / 255) << s
    })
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

/// A window's picture: its pid, its surface, whether it was drawn just
/// now (into `buffers[1]`).
type Pic = (u32, usize, bool);

/// The windows' frames into their surfaces, and those on the screen.
#[embassy_executor::task]
pub async fn task(mut d: Display) {
    let mct = Mct::new();
    let (mut frames, mut busy, mut since) = (0u32, 0u64, Instant::now());
    // waiting for the FIMD to scan a frame: MCT counts, and vsyncs
    let (mut switching, mut vsyncs) = (0u64, 0u32);
    let mut live = Vec::new();
    let mut animating = false;
    // a transition running: when it began, the frames it has shown, the
    // pictures drawn meanwhile
    let mut moving: Option<(Instant, u32, u32)> = None;
    loop {
        if animating {
            // the next frame of a transition now (the switch below waits
            // for the vsync); a frame shown meanwhile is in what is read
            procs::FRAME.reset();
        } else {
            procs::FRAME.wait().await;
        }
        while SHOOTING.load(Ordering::Acquire) {
            Timer::after(Duration::from_millis(1)).await;
        }
        if WANT_ASLEEP.load(Ordering::Acquire) {
            // (back when the power key is pressed again)
            d.standby().await;
            ASLEEP.store(false, Ordering::Release);
            WANT_ASLEEP.store(false, Ordering::Release);
            crate::buttons::touched();
            // (this pass gives the apps seen their frames again)
        }
        let windows = procs::windows();
        live.clear();
        live.extend(windows.iter().map(|w| (w.pid, w.kind)));
        let (scene, inset, closed, recents) = {
            let mut wm = WM.lock();
            // (the software player composes a frame in ~250 ms)
            wm.can_scale = d.gpu.is_some() && GPU.load(Ordering::Relaxed);
            wm.sync(&live);
            let scene = wm.scene(Instant::now().as_micros());
            (scene, wm.inset_top(), wm.take_closed(), wm.recents())
        };
        // the apps frozen while the recent apps show
        procs::set_frozen(recents);
        // apps closed in the recent apps: their processes end
        for pid in closed {
            procs::kill(Some(pid));
        }
        // the notices to the app in front (a process that stopped has left
        // the window manager before its notice was given)
        let notices = procs::take_notices();
        if !notices.is_empty()
            && let Some(front) = focus()
        {
            for text in notices {
                let _ = procs::send(Some(front), procs::Msg::new(procs::NOTICE, procs::NOTICE_ERROR, Some(text)));
            }
        }
        animating = scene.animating;
        let redraw = REDRAW.swap(false, Ordering::Relaxed);
        // what the FIMD shows itself, and what it can't (a scaled layer and
        // those under it): by the GPU into the composition's buffer, on
        // window 0. Only these are seen (not a layer off the screen, or
        // under one that covers it)
        let split = scene.split(WIDTH as i32, HEIGHT as i32);
        let seen: Vec<u32> = (split.composed.iter().map(|l| l.pid))
            .chain(split.planes.iter().flatten().map(|p| p.pid))
            .collect();
        // each one's picture: its newest list played into its surface (a
        // window gone, going away, has its last one): pid, surface, new
        let t = mct.count();
        let mut pics: Vec<(u32, usize, bool)> = Vec::new();
        for &pid in &seen {
            let pic = match windows.iter().find(|w| w.pid == pid) {
                Some(w) => d.draw(w, redraw),
                None => {
                    let s = d.surfaces.iter().position(|s| s.pid == pid && s.shown.is_some());
                    s.map(|i| (i, false))
                }
            };
            pics.extend(pic.map(|(i, new)| (pid, i, new)));
        }
        let composed = match split.composed.is_empty() {
            true => None,
            false => d.compose(&split.composed, &pics, redraw),
        };
        pics.extend(composed.map(|(i, new)| (COMPOSITION, i, new)));
        if pics.iter().any(|p| p.2) {
            busy += mct.count() - t;
            frames += 1;
        }
        // what each FIMD window is to show; those that change
        let mut planes = split.planes;
        if composed.is_some() {
            planes[0] = Some(ferrite_wm::Plane {
                pid: COMPOSITION,
                x: 0,
                y: 0,
                alpha: 255,
                rows: HEIGHT as i32,
            });
        }
        let pic = |pid: u32| pics.iter().find(|p| p.0 == pid).copied();
        let buffer = |p: (u32, usize, bool)| &d.surfaces[p.1].buffers[usize::from(p.2)];
        let want: [Option<(Shown, Pic)>; PLANES] = planes.map(|p| {
            let p = p?;
            let at = pic(p.pid)?;
            let shown = Shown {
                pid: p.pid,
                address: buffer(at).address(),
                x: p.x,
                y: p.y,
                alpha: p.alpha,
                rows: p.rows,
            };
            Some((shown, at))
        });
        let changes: [bool; PLANES] =
            core::array::from_fn(|k| want[k].map(|w| w.0) != d.planes[k]);
        let any = changes.iter().any(|&c| c);
        let mut ok = true;
        if any {
            // all the windows' registers at one vsync
            screen::hold_updates(ALL_WINDOWS);
            // (window 0 without a layer shows the blank buffer)
            let plane = |k: usize| match (k, want[k]) {
                (0, None) => Some(screen::Plane { fb: &d.blank, x: 0, y: 0, alpha: 255, rows: HEIGHT }),
                (_, w) => w.map(|(s, at)| screen::Plane {
                    fb: buffer(at),
                    x: s.x,
                    y: s.y,
                    alpha: s.alpha,
                    rows: s.rows.max(0) as usize,
                }),
            };
            for k in (0..PLANES).filter(|&k| changes[k]) {
                let r = screen::set_plane(k, plane(k));
                ok &= r.inspect_err(|e| say!("display: {e}")).is_ok();
            }
            screen::release_updates(ALL_WINDOWS);
            // until the FIMD scans them (a window hidden: a vsync)
            let scans: [Option<u32>; PLANES] = core::array::from_fn(|k| {
                let p = plane(k).filter(|_| changes[k])?;
                Some(screen::scan_start(k, p.fb, p.x, p.y))
            });
            let there = || (scans.iter().enumerate()).all(|(k, a)| a.is_none_or(|a| screen::scanning(k) == a));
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
        } else if animating {
            // nothing moved this frame (the curve's slow end): the next one
            vsync().await;
        }
        if ok {
            // the new pictures are shown (or were drawn for a layer off
            // the screen): their buffers are the front ones now
            for &(pid, i, new) in &pics {
                let s = &mut d.surfaces[i];
                if new {
                    s.buffers.swap(0, 1);
                    s.serials.swap(0, 1);
                    s.shown = windows.iter().find(|w| w.pid == pid).map(|w| w.frame.clone());
                }
                if !d.on.contains(&pid) {
                    d.clock += 1;
                    s.used = d.clock;
                }
            }
            if any {
                let mut scanned = [NO_LAYER; PLANES];
                scanned[0] = layer(&d.blank, 0, 0, 255, HEIGHT as i32);
                for (k, w) in want.iter().enumerate() {
                    if let Some((s, (_, i, _))) = *w {
                        scanned[k] = layer(&d.surfaces[i].buffers[0], s.x, s.y, s.alpha, s.rows);
                    }
                }
                *SCANNED.lock() = scanned;
                d.planes = want.map(|w| w.map(|w| w.0));
            }
            d.on.clear();
            d.on.extend(scene.pids());
            d.on.extend(composed.map(|_| COMPOSITION));
        } else {
            // (not shown: what its front buffer holds is the one before)
            d.composed.clear();
        }
        if animating || moving.is_some() {
            let m = moving.get_or_insert((Instant::now(), 0, 0));
            m.1 += u32::from(any && ok);
            m.2 += pics.iter().filter(|p| p.2).count() as u32;
            if !animating {
                say!(
                    "display: a transition in {} ms, {} frames shown, {} pictures drawn",
                    m.0.elapsed().as_millis(),
                    m.1,
                    m.2
                );
                moving = None;
            }
        }
        let pids: Vec<u32> = live.iter().map(|w| w.0).collect();
        d.free(&pids);
        // who is seen gets frames (one in the scene off the screen, or
        // covered, waits); the bar is over the apps' top
        let on: Vec<u32> = seen.iter().copied().filter(|p| pids.contains(p)).collect();
        procs::set_shown(&on);
        // (in the apps' units)
        procs::set_insets(inset as u32 / DENSITY as u32);
        if frames > 0 && since.elapsed() >= Duration::from_secs(10) {
            say!(
                "display: {frames} frames in 10 s, {} us each to draw, {} us till shown ({vsyncs} vsyncs, one every {} us)",
                busy / COUNTS_PER_US / u64::from(frames),
                switching / COUNTS_PER_US / u64::from(frames),
                procs::FRAME_US.load(Ordering::Relaxed)
            );
            if let Some(g) = d.gpu.as_mut() {
                g.report(frames);
            }
            (frames, busy, since) = (0, 0, Instant::now());
            (switching, vsyncs) = (0, 0);
        }
    }
}
