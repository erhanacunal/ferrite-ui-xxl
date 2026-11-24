//! The Mali-400 as the display's player: a frame's display list
//! (`ferrite_gfx::List`) drawn by the GPU straight into the back
//! framebuffer, as xl's GPU player does.
//!
//! Every op is textured quads of one program (`ui_flat`: texel x a
//! premultiplied vertex colour, blended "over"): rectangles sample a white
//! block and text the glyphs, both in one atlas (premultiplied white x
//! coverage, filled from `ferrite_text`'s cache as glyphs are first drawn),
//! so a run of them is one draw; an image is a premultiplied copy of its
//! pixels, made the first time it is drawn and kept while the image lives.
//! The screen goes in full-width strips of at most [`FRAME_TILES`] tiles,
//! one GPU frame each, the quads clipped to the strip by the CPU.
//!
//! [`start`] brings the GPU up (the heap mapped: the framebuffers, textures
//! and atlas are heap memory; the clock raised to 400 MHz) and runs a
//! self-test; any failure leaves the display on the software player.

use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::alloc::Layout;

use exynos_4412_rs::drivers::display::Framebuffer;
use exynos_4412_rs::drivers::mali::{self, Filter, TexelFormat};
use exynos_4412_rs::drivers::max77686::{self, Max77686};
use exynos_4412_rs::drivers::timer::Mct;
use exynos_4412_rs::gpu::{self, Area, Blend, Gpu, Shaders, Target};
use exynos_4412_rs::{heap, mmu};
use ferrite_gfx::{Image, List, Op, alpha, blend};

use crate::out::say;
use crate::shaders::UI_FLAT;

/// The most tiles of one GPU frame: xl's measured best (past
/// `gpu::MAX_TILES` tiles share polygon list blocks).
const FRAME_TILES: usize = 1024;
const TILE: usize = mali::TILE;
/// Side of the glyph atlas, texels (ARGB: 4 MiB). Texel coordinates are
/// exact across 1280 texels (the self-test).
const ATLAS: usize = 1024;
/// The white block at the atlas's top left (rectangles sample its middle).
const WHITE: usize = 2;
/// Linux's top GPU operating point that the 800 MHz MPLL divides to (xl).
const FAST_HZ: u32 = 400_000_000;
const FAST_MICROVOLTS: u32 = 1_025_000;

/// Why a list was not drawn.
#[derive(Debug)]
pub enum Fail {
    /// The atlas filled up: it was emptied, a second try may fit.
    AtlasFull,
    /// An image wider or taller than the GPU's textures (4096).
    TooLarge,
    /// No memory for an image's texture.
    NoMemory,
    /// (read by its Debug, in the log)
    Gpu(#[allow(dead_code)] gpu::Error),
}

/// A 64-byte aligned heap block, zeroed and out of the data cache.
struct Buffer {
    ptr: *mut u8,
    layout: Layout,
}

impl Buffer {
    fn new(bytes: usize) -> Option<Self> {
        let layout = Layout::from_size_align(bytes.max(64), 64).ok()?;
        // SAFETY: a non-zero size.
        let ptr = unsafe { alloc::alloc::alloc_zeroed(layout) };
        if ptr.is_null() {
            return None;
        }
        mmu::clean_dcache_range(ptr as usize, layout.size());
        Some(Self { ptr, layout })
    }

    fn addr(&self) -> usize {
        self.ptr as usize
    }

    fn words(&mut self) -> &mut [u32] {
        // SAFETY: the block's own words (64-byte aligned).
        unsafe { core::slice::from_raw_parts_mut(self.ptr as *mut u32, self.layout.size() / 4) }
    }

    /// After the CPU wrote it: out to DRAM for the GPU.
    fn clean(&self) {
        mmu::clean_dcache_range(self.addr(), self.layout.size());
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        // SAFETY: allocated with this layout.
        unsafe { alloc::alloc::dealloc(self.ptr, self.layout) };
    }
}

/// Glyphs packed in rows, emptied when full (between frames: the frames
/// are synchronous, nothing samples it then).
struct Atlas {
    texels: Buffer,
    /// (char, px) → the glyph's top left
    slots: BTreeMap<(u32, i32), (u16, u16)>,
    /// the current row's top, next free column, height
    x: usize,
    y: usize,
    row_h: usize,
}

impl Atlas {
    fn new() -> Option<Self> {
        let mut texels = Buffer::new(ATLAS * ATLAS * 4)?;
        let words = texels.words();
        for row in 0..WHITE {
            words[row * ATLAS..row * ATLAS + WHITE].fill(0xffff_ffff);
        }
        texels.clean();
        let mut a = Atlas {
            texels,
            slots: BTreeMap::new(),
            x: 0,
            y: 0,
            row_h: 0,
        };
        a.empty();
        Some(a)
    }

    fn empty(&mut self) {
        self.slots.clear();
        // the white block stays; a texel's gap after it
        (self.x, self.y, self.row_h) = (WHITE + 1, 0, WHITE + 1);
    }

    /// Glyph `g` (`ch` at `px`) in the atlas: its top left. None if full.
    fn slot(&mut self, ch: char, px: i32, g: &ferrite_text::Glyph) -> Option<(u16, u16)> {
        let key = (ch as u32, px);
        if let Some(&at) = self.slots.get(&key) {
            return Some(at);
        }
        // a texel apart (exact coordinates sample none across; it costs
        // nothing)
        let (w, h) = (g.width as usize + 1, g.rows as usize + 1);
        if self.x + w > ATLAS {
            (self.x, self.y, self.row_h) = (0, self.y + self.row_h, 0);
        }
        if self.y + h > ATLAS || w > ATLAS {
            return None;
        }
        let at = (self.x, self.y);
        self.x += w;
        self.row_h = self.row_h.max(h);
        let gw = g.width as usize;
        let base = self.texels.addr();
        let words = self.texels.words();
        for row in 0..g.rows as usize {
            let line = (at.1 + row) * ATLAS + at.0;
            for (t, &c) in words[line..line + gw]
                .iter_mut()
                .zip(&g.coverage[row * gw..(row + 1) * gw])
            {
                *t = c as u32 * 0x0101_0101;
            }
            mmu::clean_dcache_range(base + line * 4, gw * 4);
        }
        let at = (at.0 as u16, at.1 as u16);
        self.slots.insert(key, at);
        Some(at)
    }
}

/// An image's premultiplied copy, lines padded to 64 bytes.
struct Texture {
    /// keeps the image's memory, so its address (the key) is not reused
    /// while the entry lives; dropped once nothing else holds the image
    image: Weak<Image>,
    texels: Buffer,
    stride: usize,
}

/// What a quad samples.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tex {
    Atlas,
    /// an image's texture, by its `Arc`'s address
    Image(usize),
}

/// A textured rectangle on the screen, pixels, clipped to it.
#[derive(Clone, Copy)]
struct Quad {
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    u0: f32,
    v0: f32,
    u1: f32,
    v1: f32,
    /// premultiplied
    color: [f32; 4],
    tex: Tex,
}

/// GPU time of the frames played, µs summed (for the display's log line).
#[derive(Clone, Copy, Default, Debug)]
pub struct Times {
    pub frames: u32,
    pub gp_us: u64,
    pub pp_us: u64,
}

pub struct Player {
    gpu: Gpu,
    flat: Shaders,
    /// ARGB texels as the self-test found the GPU reads them
    argb: TexelFormat,
    atlas: Atlas,
    textures: BTreeMap<usize, Texture>,
    quads: Vec<Quad>,
    pos: Vec<[f32; 2]>,
    uv: Vec<[f32; 2]>,
    color: Vec<[f32; 4]>,
    pub times: Times,
}

/// The GPU up and tested, drawing into framebuffers like `first`; None
/// (with the reason said) if it can't.
pub fn start(mct: Mct, first: &Framebuffer, pmic: Max77686) -> Option<Player> {
    if UI_FLAT.vertex.is_empty() {
        say!("gpu: shaders.rs has no compiled shaders");
        return None;
    }
    let target = Target {
        address: first.address(),
        stride: first.width() * 4,
        width: first.width(),
        height: first.height(),
    };
    // SAFETY: the framebuffers are drawn by the GPU only during a frame of
    // `Player::play`, by the CPU only outside one.
    let mut gpu = match unsafe { Gpu::start_offscreen(mct, target) } {
        Ok(g) => g,
        Err(e) => {
            say!("gpu: start failed: {e:?}");
            return None;
        }
    };
    let (start, len) = heap::region();
    // SAFETY: plain memory; the GPU reads in it only the textures named,
    // writes only the targets set.
    if let Err(e) = unsafe { gpu.map(start, len) } {
        say!("gpu: cannot map the heap: {e:?}");
        return None;
    }
    let hz = raise_clock(mct, pmic);
    let flat = match gpu.shaders(&UI_FLAT) {
        Ok(s) => s,
        Err(e) => {
            say!("gpu: shaders: {e:?}");
            return None;
        }
    };
    let atlas = Atlas::new()?;
    let mut p = Player {
        gpu,
        flat,
        argb: TexelFormat::BGRA_BYTES,
        atlas,
        textures: BTreeMap::new(),
        quads: Vec::new(),
        pos: Vec::new(),
        uv: Vec::new(),
        color: Vec::new(),
        times: Times::default(),
    };
    match p.self_test() {
        Ok(()) => {
            say!(
                "gpu: player on ({} MHz, ARGB swap {})",
                hz / 1_000_000,
                p.argb.swap_rb
            );
            Some(p)
        }
        Err(why) => {
            say!("gpu: self-test failed: {why}");
            None
        }
    }
}

/// `vdd_g3d` (BUCK4) up to [`FAST_MICROVOLTS`], then the clock to
/// [`FAST_HZ`] (xl). The clock it runs at.
fn raise_clock(mct: Mct, pmic: Max77686) -> u32 {
    if let Err(e) = pmic.set_dvs_microvolts(4, max77686::selected_dvs(), FAST_MICROVOLTS) {
        say!("gpu: supply not raised ({e:?}), staying at the safe clock");
        return mali::SAFE_HZ;
    }
    // 875 -> 1025 mV ramps in ~11 us; wait 200
    let begin = mct.count();
    while mct.count() - begin < 200 * 24 {
        core::hint::spin_loop();
    }
    exynos_4412_rs::drivers::cmu::Cmu::new().set_g3d_clock(FAST_HZ)
}

/// Six vertices of the rectangle (two triangles).
fn corners<T: Copy>(a: T, b: T, c: T, d: T) -> [T; 6] {
    // top left, top right, bottom left; top right, bottom right, bottom left
    [a, b, c, b, d, c]
}

/// `c` (straight ARGB) premultiplied, as floats.
fn premultiplied(c: u32) -> [f32; 4] {
    let a = alpha(c) as f32 / 255.0;
    let ch = |s: u32| ((c >> s) & 0xff) as f32 / 255.0 * a;
    [ch(16), ch(8), ch(0), a]
}

impl Player {
    /// Plays `list` into `fb` (a framebuffer the CPU doesn't touch till
    /// this returns).
    pub fn play(&mut self, list: &List, fb: &Framebuffer) -> Result<(), Fail> {
        let (w, h) = (fb.width(), fb.height());
        let built = self.build(list, w as f32, h as f32);
        if let Err(Fail::AtlasFull) = built {
            self.atlas.empty();
        }
        built?;
        let target = Target {
            address: fb.address(),
            stride: w * 4,
            width: w,
            height: h,
        };
        // SAFETY: a framebuffer in the mapped heap, ours during the call.
        unsafe { self.gpu.set_target(target) }.map_err(Fail::Gpu)?;
        let lines = ((FRAME_TILES / w.div_ceil(TILE)).max(1) * TILE).min(h);
        let mut y = 0;
        let result = loop {
            if y >= h {
                break Ok(());
            }
            let bottom = (y + lines).min(h);
            if let Err(e) = self.strip(w, y, bottom) {
                break Err(e);
            }
            y = bottom;
        };
        // textures of images gone
        self.textures.retain(|_, t| t.image.strong_count() > 0);
        if !fb.is_uncached() {
            // the CPU reads it (screenshots): not stale lines
            mmu::invalidate_dcache_range(fb.address(), w * h * 4);
        }
        result
    }

    /// The list as quads on a `w` x `h` screen, the textures it needs made.
    fn build(&mut self, list: &List, w: f32, h: f32) -> Result<(), Fail> {
        let mut quads = core::mem::take(&mut self.quads);
        quads.clear();
        let white = WHITE as f32 / 2.0 / ATLAS as f32;
        let solid = |x0: f32, y0: f32, x1: f32, y1: f32, c: u32| Quad {
            x0,
            y0,
            x1,
            y1,
            u0: white,
            v0: white,
            u1: white,
            v1: white,
            color: premultiplied(c),
            tex: Tex::Atlas,
        };
        // the frames' black: a frame with nothing in it would leave the
        // buffer as it was
        quads.push(solid(0.0, 0.0, w, h, 0xff00_0000));
        let mut result = Ok(());
        for op in list.ops() {
            match op {
                Op::Clear(c) => {
                    let over_black = blend(0, c, alpha(c)) | 0xff00_0000;
                    quads.truncate(1);
                    quads[0] = solid(0.0, 0.0, w, h, over_black);
                }
                Op::FillRect {
                    x,
                    y,
                    w: rw,
                    h: rh,
                    color,
                } => {
                    if alpha(color) != 0 && rw > 0 && rh > 0 {
                        let (x0, y0) = (x as f32, y as f32);
                        let (x1, y1) = (x0 + rw as f32, y0 + rh as f32);
                        push_clipped(&mut quads, solid(x0, y0, x1, y1, color), w, h);
                    }
                }
                Op::Text {
                    x,
                    y,
                    px,
                    color,
                    text,
                } => {
                    if alpha(color) == 0 {
                        continue;
                    }
                    let color = premultiplied(color);
                    let atlas = &mut self.atlas;
                    let mut full = false;
                    ferrite_text::with(|e| {
                        e.layout(text, px, |ch, g, pen| {
                            if g.width == 0 || g.rows == 0 || full {
                                return;
                            }
                            let Some((ax, ay)) = atlas.slot(ch, px, g) else {
                                full = true;
                                return;
                            };
                            let gx = x as f32 + pen as f32 + g.left as f32;
                            let gy = y as f32 - g.top as f32;
                            let t = |v: u16, n: u16| (v + n) as f32 / ATLAS as f32;
                            let q = Quad {
                                x0: gx,
                                y0: gy,
                                x1: gx + g.width as f32,
                                y1: gy + g.rows as f32,
                                u0: t(ax, 0),
                                v0: t(ay, 0),
                                u1: t(ax, g.width),
                                v1: t(ay, g.rows),
                                color,
                                tex: Tex::Atlas,
                            };
                            push_clipped(&mut quads, q, w, h);
                        })
                    });
                    if full {
                        result = Err(Fail::AtlasFull);
                        break;
                    }
                }
                Op::Image {
                    image,
                    x,
                    y,
                    w: iw,
                    h: ih,
                } => {
                    if iw <= 0 || ih <= 0 {
                        continue;
                    }
                    if let Err(e) = self.texture(image) {
                        result = Err(e);
                        break;
                    }
                    let (x0, y0) = (x as f32, y as f32);
                    let q = Quad {
                        x0,
                        y0,
                        x1: x0 + iw as f32,
                        y1: y0 + ih as f32,
                        u0: 0.0,
                        v0: 0.0,
                        u1: 1.0,
                        v1: 1.0,
                        color: [1.0; 4],
                        tex: Tex::Image(Arc::as_ptr(image) as usize),
                    };
                    push_clipped(&mut quads, q, w, h);
                }
            }
        }
        self.quads = quads;
        result
    }

    /// `image`'s texture, made if it has none.
    fn texture(&mut self, image: &Arc<Image>) -> Result<(), Fail> {
        let key = Arc::as_ptr(image) as usize;
        if self.textures.contains_key(&key) {
            return Ok(());
        }
        let (w, h) = (image.width() as usize, image.height() as usize);
        if w > 4096 || h > 4096 {
            return Err(Fail::TooLarge);
        }
        let stride = (w * 4).div_ceil(64) * 64;
        let mut texels = Buffer::new(stride * h).ok_or(Fail::NoMemory)?;
        let words = texels.words();
        let opaque = image.opaque();
        for (row, src) in image.pixels().chunks_exact(w).enumerate() {
            let dst = &mut words[row * stride / 4..row * stride / 4 + w];
            if opaque {
                dst.copy_from_slice(src);
                continue;
            }
            for (d, &p) in dst.iter_mut().zip(src) {
                let a = p >> 24;
                let m = |s: u32| (((p >> s) & 0xff) * a + 127) / 255 << s;
                *d = a << 24 | m(16) | m(8) | m(0);
            }
        }
        texels.clean();
        self.textures.insert(
            key,
            Texture {
                image: Arc::downgrade(image),
                texels,
                stride,
            },
        );
        Ok(())
    }

    /// One GPU frame: the quads over lines `y0..y1`, full width.
    fn strip(&mut self, w: usize, y0: usize, y1: usize) -> Result<(), Fail> {
        let (top, bottom) = (y0 as f32, y1 as f32);
        let scale = [2.0 / w as f32, 2.0 / (y1 - y0) as f32];
        let mut frame = self.gpu.frame(Area::new(0, y0, w, y1 - y0), 0xff00_0000);
        let quads = core::mem::take(&mut self.quads);
        let mut at = 0;
        let mut result = Ok(());
        while at < quads.len() {
            // a run of quads of one texture: one draw
            let tex = quads[at].tex;
            self.pos.clear();
            self.uv.clear();
            self.color.clear();
            while at < quads.len() && quads[at].tex == tex {
                let q = quads[at];
                at += 1;
                if q.y1 <= top || q.y0 >= bottom {
                    continue;
                }
                // clipped to the strip, its texels with it
                let (a, b) = (q.y0.max(top), q.y1.min(bottom));
                let v = |y: f32| q.v0 + (y - q.y0) / (q.y1 - q.y0) * (q.v1 - q.v0);
                let (ya, yb) = (a - top, b - top);
                self.pos
                    .extend(corners([q.x0, ya], [q.x1, ya], [q.x0, yb], [q.x1, yb]));
                self.uv.extend(corners(
                    [q.u0, v(a)],
                    [q.u1, v(a)],
                    [q.u0, v(b)],
                    [q.u1, v(b)],
                ));
                self.color.extend([q.color; 6]);
            }
            if self.pos.is_empty() {
                continue;
            }
            let (addr, tw, th, stride) = match tex {
                Tex::Atlas => (self.atlas.texels.addr(), ATLAS, ATLAS, ATLAS * 4),
                Tex::Image(key) => {
                    let t = &self.textures[&key];
                    let Some(img) = t.image.upgrade() else {
                        continue;
                    };
                    (
                        t.texels.addr(),
                        img.width() as usize,
                        img.height() as usize,
                        t.stride,
                    )
                }
            };
            // SAFETY: heap blocks the GPU maps, cleaned when written, kept
            // and unchanged until the frame is shown (the atlas changes
            // only in `build`, textures go only after the frames).
            let drawn =
                unsafe { frame.texture_at(addr, tw, th, stride, self.argb, Filter::Nearest) }
                    .and_then(|texture| {
                        frame
                            .mesh(&self.flat)
                            .attribute("pos", &self.pos)
                            .attribute("uv", &self.uv)
                            .attribute("color", &self.color)
                            .build()
                            .map(|mesh| {
                                frame
                                    .draw(&mesh)
                                    .uniform("scale", &scale)
                                    .texture("t", &texture)
                                    .blend(Blend::Premultiplied);
                            })
                    });
            if let Err(e) = drawn {
                result = Err(Fail::Gpu(e));
                break;
            }
        }
        self.quads = quads;
        result?;
        let t = frame.show().map_err(Fail::Gpu)?;
        self.times.frames += 1;
        self.times.gp_us += t.gp_us;
        self.times.pp_us += t.pps_us;
        Ok(())
    }

    /// Draws a pattern into a 16 x 16 buffer and reads it back: whether
    /// ARGB texels reach the target unswapped (row 0, an opaque red texel),
    /// the premultiplied blend (row 6, half red over blue), and exact texel
    /// coordinates across a 1280-texel line (row 4).
    fn self_test(&mut self) -> Result<(), &'static str> {
        const SIDE: usize = 16;
        const LINE: usize = 1280;
        let target = Buffer::new(SIDE * SIDE * 4).ok_or("no memory")?;
        let mut red = Buffer::new(64).ok_or("no memory")?;
        let mut white = Buffer::new(64).ok_or("no memory")?;
        let mut line = Buffer::new(LINE * 4).ok_or("no memory")?;
        red.words()[0] = 0xffff_0000;
        white.words().fill(0xffff_ffff);
        for (i, t) in line.words().iter_mut().enumerate() {
            // the index in blue and green
            *t = 0xff00_0000 | i as u32;
        }
        for b in [&red, &white, &line] {
            b.clean();
        }
        mmu::discard_dcache_range(target.addr(), SIDE * SIDE * 4);
        let t = Target {
            address: target.addr(),
            stride: SIDE * 4,
            width: SIDE,
            height: SIDE,
        };
        // SAFETY: our block in the mapped heap.
        unsafe { self.gpu.set_target(t) }.map_err(|_| "target")?;
        let scale = [2.0 / SIDE as f32, 2.0 / SIDE as f32];
        let quad =
            |y0: f32, y1: f32| corners([0.0, y0], [SIDE as f32, y0], [0.0, y1], [SIDE as f32, y1]);
        let uvs = |u0: f32, u1: f32| corners([u0, 0.0], [u1, 0.0], [u0, 1.0], [u1, 1.0]);
        let mut frame = self.gpu.frame(Area::new(0, 0, SIDE, SIDE), 0xff00_0000);
        // (texels, width, uv's u, y, color, blend)
        let rows: [(usize, usize, (f32, f32), f32, [f32; 4], Blend); 4] = [
            (
                red.addr(),
                16,
                (0.0, 1.0 / 16.0),
                0.0,
                [1.0; 4],
                Blend::Premultiplied,
            ),
            (
                line.addr(),
                LINE,
                ((LINE - SIDE) as f32 / LINE as f32, 1.0),
                4.0,
                [1.0; 4],
                Blend::Premultiplied,
            ),
            (
                white.addr(),
                16,
                (0.0, 1.0),
                6.0,
                [0.0, 0.0, 1.0, 1.0],
                Blend::Off,
            ),
            (
                white.addr(),
                16,
                (0.0, 1.0),
                6.0,
                [0.5, 0.0, 0.0, 0.5],
                Blend::Premultiplied,
            ),
        ];
        for (addr, w, (u0, u1), y, color, blend) in rows {
            // SAFETY: our blocks, mapped, cleaned, unchanged till `show`.
            let texture =
                unsafe { frame.texture_at(addr, w, 1, w * 4, self.argb, Filter::Nearest) }
                    .map_err(|_| "texture")?;
            let mesh = frame
                .mesh(&self.flat)
                .attribute("pos", &quad(y, y + 2.0))
                .attribute("uv", &uvs(u0, u1))
                .attribute("color", &[color; 6])
                .build()
                .map_err(|_| "mesh")?;
            frame
                .draw(&mesh)
                .uniform("scale", &scale)
                .texture("t", &texture)
                .blend(blend);
        }
        frame.show().map_err(|_| "frame")?;
        mmu::invalidate_dcache_range(target.addr(), SIDE * SIDE * 4);
        // SAFETY: the block's pixels, written by the GPU, read after.
        let px = |x: usize, y: usize| unsafe {
            core::ptr::read_volatile((target.addr() as *const u32).add(y * SIDE + x)) & 0xff_ffff
        };
        let mixed = px(4, 6);
        let (r, g, b) = (mixed >> 16, (mixed >> 8) & 0xff, mixed & 0xff);
        if !(120..=136).contains(&r) || g > 4 || !(120..=136).contains(&b) {
            return Err("blend result");
        }
        match px(0, 0) {
            0xff_0000 => {}
            0x00_00ff => self.argb = self.argb.swapped(),
            _ => return Err("texel colour"),
        }
        for x in 0..SIDE {
            let p = px(x, 4);
            let got = if self.argb.swap_rb == TexelFormat::BGRA_BYTES.swap_rb {
                p & 0xffff
            } else {
                ((p >> 16) & 0xff) | (p & 0xff00)
            };
            if got != (LINE - SIDE + x) as u32 {
                return Err("texel coordinates not exact across a 1280-texel line");
            }
        }
        Ok(())
    }
}

/// `q` clipped to the `w` x `h` screen (its texels with it), if any of it
/// is on it.
fn push_clipped(quads: &mut Vec<Quad>, mut q: Quad, w: f32, h: f32) {
    if q.x1 <= 0.0 || q.y1 <= 0.0 || q.x0 >= w || q.y0 >= h || q.x0 >= q.x1 || q.y0 >= q.y1 {
        return;
    }
    let (x0, x1) = (q.x0.max(0.0), q.x1.min(w));
    let (y0, y1) = (q.y0.max(0.0), q.y1.min(h));
    let lerp = |a: f32, b: f32, t: f32| a + (b - a) * t;
    let (du, dv) = (q.x1 - q.x0, q.y1 - q.y0);
    (q.u0, q.u1) = (
        lerp(q.u0, q.u1, (x0 - q.x0) / du),
        lerp(q.u0, q.u1, (x1 - q.x0) / du),
    );
    (q.v0, q.v1) = (
        lerp(q.v0, q.v1, (y0 - q.y0) / dv),
        lerp(q.v0, q.v1, (y1 - q.y0) / dv),
    );
    (q.x0, q.x1, q.y0, q.y1) = (x0, x1, y0, y1);
    quads.push(q);
}
