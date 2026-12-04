//! The GPU as the display's player (both boards': the tablet's Mali-400,
//! the phone's SGX544MP3, each by its HAL's `gpu` runtime, the board's
//! `gpu_hw.rs`): a frame's display list (`ferrite_gfx::List`) drawn by the
//! GPU straight into the back framebuffer, as xl's GPU player does.
//!
//! The list as `List::render` gives it (the software player's state and
//! shapes) is triangles of two programs, blended "over": `ui_flat` (texel
//! x a premultiplied vertex colour) for text, gradients, images and masks,
//! `ui_solid` (the colour alone: one instruction a pixel instead of two,
//! and the PPs fill twice as fast) for plain rectangles and shapes. Text
//! samples the glyphs in an atlas (premultiplied white x coverage, filled
//! from `ferrite_text`'s cache as glyphs are first drawn; turned text,
//! `Draw::Glyphs`, each glyph's quad through its matrix, sampled
//! bilinear); a small plain
//! shape after text samples the atlas's white block instead, in the
//! text's draw (`Player::ran`); a shape's anti-aliasing is its vertices'
//! coverage (gfx `tess`) times their colour; a gradient is a 256-texel
//! texture of the frame, sampled bilinear; an image is a premultiplied copy
//! of its pixels (sampled bilinear), made the first time it is drawn and kept while the image
//! lives (under a matrix that turns it: the triangles of its rectangle,
//! each corner's place in it worked out through the matrix). The screen goes in full-width strips of at most [`FRAME_TILES`]
//! tiles, one GPU frame each, the triangles whole (the GPU clips them).
//!
//! Only what changed is rendered ([`Damage`]): every draw is numbered and
//! folded into the tiles it reaches, and a tile whose number is the one
//! the framebuffer already holds (two buffers: the frame before last's)
//! is left as it is: the PPs get the other tiles only, the GP only the
//! triangles that reach them, and a strip without any isn't a GPU frame.
//! A tile wholly under an opaque plain fill (a FILL_RECT, a shape's
//! `inside`) is numbered by that colour alone ([`Damage::cover`]): it shows
//! the same wherever the shape is, so a row that scrolls keeps the tiles
//! inside it.
//! A coverage gfx keeps from frame to frame (`Draw::Mask`'s `id`) keeps
//! its texture here.
//!
//! What doesn't change isn't made again either ([`Shape`]): the vertices
//! and the numbers of a shape gfx keeps (`Draw::Tris`'s `id`) and of a
//! text drawn again are kept as they were made, and a frame's triangles
//! are copied only into the strips that are rendered, those reaching the
//! tiles that are (`Player::gather`): a frame that changes little costs
//! its list's walk and a number a draw. They are kept in their own place
//! and moved to where they are drawn as they are copied (an [`Item`]'s
//! `off`), so what scrolls, and the same shape or text in many places, is
//! made once.
//!
//! One player draws every window, each into its own buffers (docs/plan.md,
//! "Windows and the compositor"): what is kept from frame to frame is a
//! surface's ([`Retained`]: gfx's kept shapes, their vertices and textures
//! here, the buffers' tiles), handed to [`Player::play`] with the list; the
//! GPU, the programs, the glyph atlas and the images' textures are all the
//! windows'. A SURFACE op's picture is a buffer the player is told of
//! ([`Player::set_pictures`]), sampled where it is. A layer (a view's
//! `Layer`) is played by the GPU too, when it changes: into a buffer of
//! its own (premultiplied over transparent, its own `Retained`: only its
//! tiles that changed), whose texture gfx then draws as the layer's
//! picture (`Player::play_layers`, gfx's `List::layers_to_play`). A
//! CLIP_PATH's picture the same (`Player::play_clips`), its frame's last
//! draw the path's coverage, blended "destination in" (`Tex::Cut`). The
//! layers and CLIP_PATHs inside one of those are played before it, into
//! buffers of their own (`Player::play_parts`).
//!
//! [`start`] brings the GPU up (`gpu_hw::start`: the heap mapped, the
//! framebuffers, textures and atlas are heap memory; the clock raised) and
//! runs a self-test; any failure leaves the display on the software
//! player. Where a board's GPU renders whole frames only (`hw::PARTIAL`
//! false: the SGX), every tile is rendered every frame, as with
//! [`WHOLE`]; where it has no one-byte texels (`hw::COVERAGE` none), a
//! coverage is four bytes a texel, as a gradient's.

use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::alloc::Layout;

use ferrite_gfx::{Baked, Draw, Fill, Hash, IRect, Image, List, Of, Scratch, alpha};

use crate::gpu_hw::{self as hw, Area, Blend, FRAME_TILES, Filter, Gpu, ONE_FRAME_TILES, Shaders, Target, TexelFormat, mmu};
use crate::hal::{Framebuffer, Mct};
use crate::out::say;

const TILE: usize = hw::TILE;
/// Side of the glyph atlas, texels (ARGB: 4 MiB). Texel coordinates are
/// exact across 1280 texels (the self-test).
const ATLAS: usize = 1024;
/// The least pixels of plain colour that get a draw of their own after
/// text (see `Player::ran`).
const PLAIN_PIXELS: f32 = 4096.0;
/// The white block at the atlas's top left (rectangles sample its middle).
const WHITE: usize = 2;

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
    Gpu(#[allow(dead_code)] hw::Error),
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

    fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: the block's own bytes.
        unsafe { core::slice::from_raw_parts_mut(self.ptr, self.layout.size()) }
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
    /// small shapes' coverages (gfx's `SMALL`) by a number of them → the
    /// top left
    shapes: BTreeMap<u64, (u16, u16)>,
    /// how many times it was emptied (a place holds another glyph after)
    emptied: u64,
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
            shapes: BTreeMap::new(),
            emptied: 0,
            x: 0,
            y: 0,
            row_h: 0,
        };
        a.empty();
        Some(a)
    }

    fn empty(&mut self) {
        self.slots.clear();
        self.shapes.clear();
        self.emptied += 1;
        // the white block stays; a texel's gap after it, and above the
        // first row (every glyph has empty texels all round)
        (self.x, self.y, self.row_h) = (WHITE + 1, 1, WHITE);
    }

    /// Glyph `g` (`ch` at `px`) in the atlas: its top left. None if full.
    fn slot(&mut self, ch: char, px: i32, g: &ferrite_text::Glyph) -> Option<(u16, u16)> {
        let key = (ch as u32, px);
        if let Some(&at) = self.slots.get(&key) {
            return Some(at);
        }
        let at = self.place(g.width as usize, g.rows as usize, &g.coverage)?;
        self.slots.insert(key, at);
        Some(at)
    }

    /// A small shape's coverage (`w` x `h`, a row after another), drawn as
    /// a glyph is: its top left. The same coverage is one place, however
    /// many shapes have it. None if full.
    fn shape(&mut self, w: usize, h: usize, cov: &[u8]) -> Option<(u16, u16)> {
        let mut hash = Hash::new(0x7368_6170);
        hash.words(&[w as u32, h as u32]);
        hash.bytes(cov);
        let key = hash.get();
        if let Some(&at) = self.shapes.get(&key) {
            return Some(at);
        }
        let at = self.place(w, h, cov)?;
        self.shapes.insert(key, at);
        Some(at)
    }

    /// `cov` (`gw` x `rows`) written into a free place: its top left.
    fn place(&mut self, gw: usize, rows: usize, cov: &[u8]) -> Option<(u16, u16)> {
        // a texel apart (exact coordinates sample none across; it costs
        // nothing)
        let (w, h) = (gw + 1, rows + 1);
        if self.x + w > ATLAS {
            // (a texel's gap on the left too: turned text samples half a
            // texel around a glyph, bilinear)
            (self.x, self.y, self.row_h) = (1, self.y + self.row_h, 0);
        }
        if self.y + h > ATLAS || w + 1 > ATLAS {
            return None;
        }
        let at = (self.x, self.y);
        self.x += w;
        self.row_h = self.row_h.max(h);
        let base = self.texels.addr();
        let words = self.texels.words();
        for row in 0..rows {
            let line = (at.1 + row) * ATLAS + at.0;
            for (t, &c) in words[line..line + gw]
                .iter_mut()
                .zip(&cov[row * gw..(row + 1) * gw])
            {
                *t = c as u32 * 0x0101_0101;
            }
            mmu::clean_dcache_range(base + line * 4, gw * 4);
        }
        Some((at.0 as u16, at.1 as u16))
    }
}

/// What a framebuffer holds: its address, the clear and each tile's number
/// of the frame last played into it.
struct Held {
    address: usize,
    clear: u32,
    tiles: Vec<u64>,
}

/// Which tiles of the screen a frame changes. Every draw has a number
/// ([`Hash`]: its vertices, colours and what it samples), folded in order
/// into each tile its box reaches; a tile whose number is the one the
/// target framebuffer already holds shows the same pixels and isn't
/// rendered again (the PPs get only the others: `Frame::only`), a strip
/// with none isn't a GPU frame at all.
#[derive(Default)]
struct Damage {
    /// tiles across and down the screen
    across: usize,
    down: usize,
    /// this frame's tiles, row after row
    now: Vec<u64>,
    held: Vec<Held>,
    /// this frame's tiles to render (`compare`), and of each row of
    /// tiles how many and from which to which (x0, x1)
    keep: Vec<bool>,
    rows: Vec<(usize, usize, usize)>,
    /// the first tile of the strip being drawn (`strip`), in `keep`
    base: usize,
    /// the tiles (x0, y0, x1, y1) the draw being numbered covers
    /// (`cover` comes after its `add`s): not numbered by those
    skip: Option<[usize; 4]>,
    /// for what can't be told from the last frame's: never the same
    unique: u64,
}

impl Damage {
    fn begin(&mut self, w: usize, h: usize) {
        self.across = w.div_ceil(TILE);
        self.down = h.div_ceil(TILE);
        self.now.clear();
        self.now.resize(self.across * self.down, 0);
    }

    fn fresh(&mut self) -> u64 {
        self.unique = self.unique.wrapping_add(1);
        self.unique | 1 << 63
    }

    /// About how many tiles the box `b` reaches (on a screen without
    /// edges).
    fn tiles(b: [f32; 4]) -> usize {
        let k = 1.0 / TILE as f32;
        let n = |lo: f32, hi: f32| ((hi * k) as usize + 1).saturating_sub((lo * k) as usize);
        n(b[0], b[2]) * n(b[1], b[3])
    }

    /// A draw numbered `key` inside the box `b` (left, top, right, bottom,
    /// pixels).
    fn add(&mut self, key: u64, b: [f32; 4]) {
        if self.across == 0 || !(b[0] < b[2] && b[1] < b[3]) || b[2] <= 0.0 || b[3] <= 0.0 {
            return;
        }
        // (kept: a tile's rows; no division)
        let down = self.down;
        let k = 1.0 / TILE as f32;
        // (a float as usize: below 0 is 0)
        let (x0, y0) = ((b[0] * k) as usize, (b[1] * k) as usize);
        let x1 = ((b[2] * k) as usize + 1).min(self.across);
        let y1 = ((b[3] * k) as usize + 1).min(down);
        let x0 = x0.min(x1);
        let fold = |ts: &mut [u64]| {
            for t in ts {
                *t = (*t ^ key)
                    .wrapping_mul(0x9e37_79b9_7f4a_7c15)
                    .wrapping_add(0x2545_f491);
            }
        };
        for y in y0..y1 {
            let row = &mut self.now[y * self.across..(y + 1) * self.across];
            match self.skip {
                // the cover's tiles take its number after: only the rest
                Some([s0, sy0, s1, sy1]) if y >= sy0 && y < sy1 && s0 < x1 && s1 > x0 => {
                    fold(&mut row[x0..s0.max(x0)]);
                    fold(&mut row[s1.min(x1)..x1]);
                }
                _ => fold(&mut row[x0..x1]),
            }
        }
    }

    /// Which of this frame's tiles aren't what the framebuffer at
    /// `address` cleared to `clear` holds, into `keep` (and `rows`): how
    /// many.
    fn compare(&mut self, address: usize, clear: u32) -> usize {
        let held = self
            .held
            .iter()
            .find(|h| h.address == address && h.clear == clear && h.tiles.len() == self.now.len());
        let across = self.across;
        self.keep.clear();
        self.keep.resize(self.now.len(), true);
        self.rows.clear();
        let Some(held) = held else {
            self.rows.resize(self.down, (across, 0, across));
            return self.now.len();
        };
        let mut all = 0;
        for ((now, old), keep) in self
            .now
            .chunks_exact(across)
            .zip(held.tiles.chunks_exact(across))
            .zip(self.keep.chunks_exact_mut(across))
        {
            let (mut n, mut x0, mut x1) = (0, usize::MAX, 0);
            for (x, ((a, b), k)) in now.iter().zip(old).zip(keep.iter_mut()).enumerate() {
                let changed = a != b;
                *k = changed;
                if changed {
                    n += 1;
                    x0 = x0.min(x);
                    x1 = x + 1;
                }
            }
            self.rows.push((n, x0, x1));
            all += n;
        }
        all
    }

    /// The tiles to render of the strip of tile rows `y0..y1` (`compare`
    /// first): how many, and the box around them in the strip's tiles (x0,
    /// y0, x1, y1). At least a tile for each PP, or none (the box widened,
    /// `keep` with it). `keep` from `base` on is the strip's.
    fn strip(&mut self, y0: usize, y1: usize) -> (usize, [usize; 4]) {
        let across = self.across;
        self.base = y0 * across;
        let rows = y1 - y0;
        let mut n = 0;
        let mut b = [usize::MAX, usize::MAX, 0, 0];
        for (y, &(k, x0, x1)) in self.rows[y0..y1].iter().enumerate() {
            if k > 0 {
                n += k;
                b = [b[0].min(x0), b[1].min(y), b[2].max(x1), y + 1];
            }
        }
        if n > 0 && n < hw::PP_COUNT {
            // the box widened to that many tiles, all of it
            while (b[2] - b[0]) * (b[3] - b[1]) < hw::PP_COUNT {
                if b[2] < across {
                    b[2] += 1;
                } else if b[0] > 0 {
                    b[0] -= 1;
                } else if b[3] < rows {
                    b[3] += 1;
                } else if b[1] > 0 {
                    b[1] -= 1;
                } else {
                    break;
                }
            }
            n = 0;
            for y in b[1]..b[3] {
                for x in b[0]..b[2] {
                    self.keep[self.base + y * across + x] = true;
                    n += 1;
                }
            }
        }
        (n, b)
    }

    /// The whole tiles (x0, y0, x1, y1) inside the box `b`, as `cover`
    /// fills them; None if none.
    fn whole(&self, b: [f32; 4]) -> Option<[usize; 4]> {
        if self.across == 0 || !(b[0] < b[2] && b[1] < b[3]) {
            return None;
        }
        let k = 1.0 / TILE as f32;
        // the tiles from the first whole one to the last (a float as
        // usize: below 0 is 0)
        let up = |v: f32| {
            let i = v as usize;
            i + usize::from((i as f32) < v)
        };
        let (x0, y0) = (up(b[0] * k), up(b[1] * k));
        let x1 = ((b[2] * k) as usize).min(self.across);
        let y1 = ((b[3] * k) as usize).min(self.down);
        (x0 < x1 && y0 < y1).then_some([x0, y0, x1, y1])
    }

    /// An opaque plain colour numbered `key` (its colour alone) over the
    /// box `b`, all of which it covers whole: the tiles inside it show
    /// that colour, whatever was under it and wherever the shape is
    /// (what scrolls past keeps the tiles inside its rows as they were).
    fn cover(&mut self, key: u64, b: [f32; 4]) {
        self.skip = None;
        let Some([x0, y0, x1, y1]) = self.whole(b) else {
            return;
        };
        for y in y0..y1 {
            self.now[y * self.across + x0..y * self.across + x1].fill(key);
        }
    }

    /// The frame is in the framebuffer at `address`.
    fn played(&mut self, address: usize, clear: u32) {
        match self.held.iter_mut().find(|h| h.address == address) {
            Some(h) => {
                h.clear = clear;
                h.tiles.clone_from(&self.now);
            }
            None => self.held.push(Held {
                address,
                clear,
                tiles: self.now.clone(),
            }),
        }
    }

    /// Something else drew into the framebuffer at `address`.
    fn lost(&mut self, address: usize) {
        self.held.retain(|h| h.address != address);
    }
}

/// A GPU frame's memory was too small for its draws (they fit in
/// smaller ones).
fn full(result: &Result<(), Fail>) -> bool {
    matches!(result, Err(Fail::Gpu(hw::Error::OutOfMemory)))
}

/// An image's premultiplied copy, lines padded to 64 bytes.
struct Texture {
    /// keeps the image's memory, so its address (the key) is not reused
    /// while the entry lives; dropped once nothing else holds the image
    image: Weak<Image>,
    /// its own texels (held: the GPU reads them at `at`); None: a
    /// layer's buffer ([`GpuLayer`])
    _texels: Option<Buffer>,
    at: usize,
    stride: usize,
    /// which texture of all there were (an address comes again)
    serial: u64,
}

/// A SURFACE op's picture: pixels the GPU drew (premultiplied ARGB, or
/// opaque), sampled where they are.
#[derive(Clone, Copy)]
pub struct Picture {
    /// the first pixel's address, a multiple of 64, in the mapped heap
    pub address: usize,
    pub width: usize,
    pub height: usize,
    /// bytes from a line to the next
    pub stride: usize,
    /// changes whenever the pixels do (for [`Damage`])
    pub serial: u64,
}

/// What a triangle samples.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tex {
    /// a SURFACE's picture, by its id (`pictures`)
    Surface(u32),
    /// nothing: a plain colour (`ui_solid`)
    None,
    Atlas,
    /// the atlas sampled bilinear: turned text's glyphs
    Glyphs,
    /// an image's texture, by its `Arc`'s address
    Image(usize),
    /// a gradient's texture of this frame, by its index in `gradients`
    Gradient(usize),
    /// a path's coverage of this frame, by its index in `masks`
    Mask(usize),
    /// a coverage kept from frame to frame, by its number (`kept`)
    Kept(u64),
    /// a coverage of this frame (`masks`) what the frame holds is
    /// multiplied by (a CLIP_PATH's picture cut to its path)
    Cut(usize),
}

/// A path's coverage as a texture, `w` x `h`, lines `stride` bytes apart:
/// the coverage itself (`hw::COVERAGE`, `bytes` 1), or a gradient x coverage
/// (premultiplied ARGB, 4).
struct MaskTex {
    texels: Buffer,
    w: usize,
    h: usize,
    stride: usize,
    bytes: usize,
}

/// A vertex as `ui_flat` takes it: pixels from the screen's top left, the
/// texel, a premultiplied color the texel is multiplied by.
#[derive(Clone, Copy)]
struct Vert {
    pos: [f32; 2],
    uv: [f32; 2],
    color: [f32; 4],
}

/// Triangles in a row of one texture: a strip's pieces `from..to`, `verts`
/// vertices in all (one draw).
struct Run {
    tex: Tex,
    from: usize,
    to: usize,
    verts: usize,
}

/// Vertices `from..to` of the frame's item `item`.
struct Piece {
    item: usize,
    from: usize,
    to: usize,
}

/// What a draw came to, kept while it is drawn every frame: its triangles
/// and what it adds to [`Damage`] (numbers and boxes), in its own place
/// (wherever it is drawn).
struct Shape {
    verts: Verts,
    adds: Vec<(u64, [f32; 4])>,
    /// a plain colour's [`Damage::cover`], after the adds
    cover: Option<(u64, [f32; 4])>,
    /// its [`Item`]'s
    small: bool,
    b: [f32; 4],
}

/// Triangles of one texture in the frame, in the list's order: `from..to`
/// of the frame's vertices, or of the kept shape's.
struct Item {
    tex: Tex,
    /// plain and small: may go on in a text's draw (`Player::ran`)
    small: bool,
    /// the box around them on the screen (left, top, right, bottom)
    b: [f32; 4],
    /// where they are drawn, from where their vertices say
    off: [f32; 2],
    from: usize,
    to: usize,
    kept: Option<Arc<Shape>>,
}

/// A number for the place `off`, for what is drawn there ([`Damage`]: the
/// same triangles elsewhere are other pixels). 0 at (0, 0).
fn place(off: [f32; 2]) -> u64 {
    if off == [0.0, 0.0] {
        return 0;
    }
    let mut hash = Hash::new(0x6f66);
    hash.floats(&off);
    hash.get()
}

/// The box `b`, `off` further.
fn moved(b: [f32; 4], off: [f32; 2]) -> [f32; 4] {
    [b[0] + off[0], b[1] + off[1], b[2] + off[0], b[3] + off[1]]
}

/// What one GPU frame draws: the triangles that reach its tiles, in the
/// list's order, where they are (copied once, into the frame's meshes).
#[derive(Default)]
struct Strip {
    pieces: Vec<Piece>,
    runs: Vec<Run>,
    verts: usize,
}

/// Vertices as a mesh takes them: an attribute each.
#[derive(Default)]
struct Verts {
    pos: Vec<[f32; 2]>,
    uv: Vec<[f32; 2]>,
    color: Vec<[f32; 4]>,
}

impl Verts {
    fn len(&self) -> usize {
        self.pos.len()
    }

    fn clear(&mut self) {
        self.pos.clear();
        self.uv.clear();
        self.color.clear();
    }

    fn push(&mut self, v: Vert) {
        self.pos.push(v.pos);
        self.uv.push(v.uv);
        self.color.push(v.color);
    }

    /// Those from `at` on, taken out.
    fn split_off(&mut self, at: usize) -> Verts {
        Verts {
            pos: self.pos.split_off(at),
            uv: self.uv.split_off(at),
            color: self.color.split_off(at),
        }
    }
}

/// The `pieces`' values (`of` gives a piece's) into `out`, in order.
fn fill<'a, const N: usize>(
    out: &mut [[f32; N]],
    pieces: &[Piece],
    of: impl Fn(&Piece) -> &'a [[f32; N]],
) {
    let mut at = 0;
    for p in pieces {
        let v = of(p);
        out[at..at + v.len()].copy_from_slice(v);
        at += v.len();
    }
}

/// GPU time of the frames played, µs summed (for the display's log line).
#[derive(Clone, Copy, Default, Debug)]
pub struct Times {
    pub frames: u32,
    pub gp_us: u64,
    pub pp_us: u64,
    /// MCT counts in `List::render` leading to each kind of draw
    /// ([`KINDS`]), in this player's own part of it, and in the strips
    /// (the GPU's time included)
    pub render: [u64; 5],
    pub draw: [u64; 5],
    pub strips: u64,
    pub verts: u64,
    /// of the strips: the GPU's whole run (resets to the last PP's end)
    /// and writing the frame's memory out of the caches, us
    pub run_us: u64,
    pub clean_us: u64,
    /// tiles rendered (the others were as the frame has them)
    pub tiles: u64,
    /// of the strips, MCT counts: picking a strip's triangles, the tiles'
    /// streams, the meshes and draws
    pub gather: u64,
    pub streams: u64,
    pub meshes: u64,
    /// draws that were kept ones, and that weren't
    pub kept: u64,
    pub made: u64,
    /// layers and CLIP_PATHs' pictures played (into their own buffers)
    pub layers: u64,
    pub clips: u64,
}

/// What [`Times::render`] and [`Times::draw`] are split by.
pub const KINDS: [&str; 5] = ["rect", "text", "image", "mask", "tris"];

/// What the player keeps of one surface from frame to frame: what gfx
/// keeps of its lists (`Scratch`: its numbers for shapes and coverages are
/// its own), what those came to here, and what its buffers hold. A frame
/// drops what it didn't draw, so each surface has its own: two windows'
/// lists through one of these would throw out each other's.
#[derive(Default)]
pub struct Retained {
    scratch: Scratch,
    kept: BTreeMap<u64, (MaskTex, u32)>,
    shapes: BTreeMap<u64, (Arc<Shape>, u32)>,
    last: Vec<u64>,
    seen: Vec<u64>,
    frame: u32,
    damage: Damage,
    layers: BTreeMap<u32, GpuLayer>,
    /// the CLIP_PATHs' pictures' buffers, while gfx keeps the picture;
    /// some that were, for the next of their size
    clips: Vec<(Weak<Image>, GpuLayer)>,
    spare: Vec<GpuLayer>,
}

/// A layer the GPU plays (gfx's [`ferrite_gfx::PlayLayer`]): its picture's buffer (its
/// box rounded up to 16 pixels each way, premultiplied ARGB over
/// transparent, sampled as an image's texture where the frame draws it),
/// and what is kept of its own frames.
struct GpuLayer {
    texels: Buffer,
    width: usize,
    height: usize,
    stride: usize,
    kept: Retained,
}

/// What a frame is (gfx's `List::render` or `render_layer` into the
/// player's draws), with the surface's `Scratch`.
type Render<'r> = &'r mut dyn FnMut(&mut Scratch, &mut dyn FnMut(Draw<'_>));

impl GpuLayer {
    /// A buffer of `width` x `height` (multiples of 16), clear.
    fn new(width: usize, height: usize) -> Result<GpuLayer, Fail> {
        let stride = width * 4;
        let mut texels = Buffer::new(stride * height).ok_or(Fail::NoMemory)?;
        // (nothing of the CPU's in the caches over it to come out later
        // over the GPU's)
        texels.words().fill(0);
        texels.clean();
        Ok(GpuLayer {
            texels,
            width,
            height,
            stride,
            kept: Retained::default(),
        })
    }
}

/// Where a frame is played.
#[derive(Clone, Copy)]
struct Dest {
    address: usize,
    width: usize,
    height: usize,
    stride: usize,
    /// the CPU reads it cached (a window's buffer: screenshots)
    read: bool,
}

impl Retained {
    /// Something else drew into `fb` (the software player): all of the
    /// next frame played into it is rendered.
    pub fn lost(&mut self, fb: &Framebuffer) {
        self.damage.lost(fb.address());
    }

    /// gfx's part, for the software player (the same lists: what it keeps
    /// serves both).
    pub fn scratch(&mut self) -> &mut Scratch {
        &mut self.scratch
    }
}

/// Every tile rendered every frame (`POST /api/gpu?damage=0`): to tell
/// a fault of [`Damage`]'s numbers from one of the drawing.
pub static WHOLE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

pub struct Player {
    gpu: Gpu,
    flat: Shaders,
    /// `ui_solid`: plain colour, one instruction a pixel
    plain: Shaders,
    /// ARGB texels as the self-test found the GPU reads them
    argb: TexelFormat,
    atlas: Atlas,
    textures: BTreeMap<usize, Texture>,
    /// what SURFACE ops draw, by id
    pictures: BTreeMap<u32, Picture>,
    /// this frame's gradients (kept for the next ones' to reuse)
    gradients: Vec<Buffer>,
    used_gradients: usize,
    /// this frame's path coverages (the blocks kept for the next ones)
    masks: Vec<MaskTex>,
    used_masks: usize,
    /// their numbers for [`Damage`]
    mask_keys: Vec<u64>,
    /// (of the surface being played, [`Retained`]'s while it isn't: this,
    /// `frame`, `damage`, `shapes`, `last`, `seen`, `scratch`)
    /// the coverages gfx keeps (`Draw::Mask`'s `id`) as textures, and the
    /// frame each was last drawn in: made once, gone when not drawn
    kept: BTreeMap<u64, (MaskTex, u32)>,
    frame: u32,
    serials: u64,
    damage: Damage,
    /// the strip being drawn: the triangles that reach the tiles rendered
    mesh: Strip,
    /// a shape's triangles' numbers and boxes (`ran`)
    parts: Vec<(u64, [f32; 4])>,
    /// the frame: its triangles in order, and the vertices of those not
    /// kept
    items: Vec<Item>,
    verts: Verts,
    /// the draw being built: its first item, what it added to `damage`
    /// (in its own place), where it is drawn, whether a clip cut it
    first: usize,
    adds: Vec<(u64, [f32; 4])>,
    cover: Option<(u64, [f32; 4])>,
    off: [f32; 2],
    cut: bool,
    /// what draws came to, by a number of the draw, and the frame each was
    /// last drawn in: gone when not drawn
    shapes: BTreeMap<u64, (Arc<Shape>, u32)>,
    /// the texts not kept of the last frame (sorted) and of this one: one
    /// drawn two frames in a row is kept
    last: Vec<u64>,
    seen: Vec<u64>,
    /// a strip's height
    lines: usize,
    /// what the frame starts as (opaque): black, or the list's last
    /// whole-screen CLEAR. The GPU clears each strip to it; a strip
    /// nothing is drawn in gets a rectangle of it (a GPU frame without
    /// a draw leaves the buffer as it was).
    clear: u32,
    scratch: Scratch,
    /// (the surface's: [`Retained`]'s) its layers' buffers, by node id,
    /// its CLIP_PATHs'
    layers: BTreeMap<u32, GpuLayer>,
    clips: Vec<(Weak<Image>, GpuLayer)>,
    spare: Vec<GpuLayer>,
    /// what the frame being built is cut to last (a CLIP_PATH's picture:
    /// its box at (0, 0), the path's coverage)
    cut_by: Option<(IRect, Vec<u8>)>,
    pub times: Times,
}

/// The coverage `cov` over `r` as a texture of its own (`hw::COVERAGE`,
/// or four bytes a texel: premultiplied white x coverage).
fn coverage(r: IRect, cov: &[u8]) -> Result<MaskTex, Fail> {
    let (w, h) = ((r.x1 - r.x0) as usize, (r.y1 - r.y0) as usize);
    if w > 4096 || h > 4096 {
        return Err(Fail::TooLarge);
    }
    let bytes = if hw::COVERAGE.is_some() { 1 } else { 4 };
    let stride = (w * bytes).div_ceil(64) * 64;
    let mut texels = Buffer::new(stride * h).ok_or(Fail::NoMemory)?;
    if bytes == 1 {
        let out = texels.bytes();
        for (row, line) in cov.chunks_exact(w).enumerate() {
            out[row * stride..row * stride + w].copy_from_slice(line);
        }
    } else {
        let out = texels.words();
        for (row, line) in cov.chunks_exact(w).enumerate() {
            let at = row * stride / 4;
            for (t, &c) in out[at..at + w].iter_mut().zip(line) {
                *t = c as u32 * 0x0101_0101;
            }
        }
    }
    texels.clean();
    Ok(MaskTex {
        texels,
        w,
        h,
        stride,
        bytes,
    })
}

/// The GPU up and tested (`gpu_hw::start`: the board's), drawing into
/// framebuffers like `first`; None (with the reason said) if it can't.
pub fn start(first: &Framebuffer, board: hw::Board) -> Option<Player> {
    let (gpu, flat, plain, what) = hw::start(first, board)?;
    let atlas = Atlas::new()?;
    let mut p = Player {
        gpu,
        flat,
        plain,
        argb: hw::ARGB,
        atlas,
        textures: BTreeMap::new(),
        pictures: BTreeMap::new(),
        gradients: Vec::new(),
        used_gradients: 0,
        masks: Vec::new(),
        used_masks: 0,
        mask_keys: Vec::new(),
        kept: BTreeMap::new(),
        frame: 0,
        serials: 0,
        damage: Damage::default(),
        mesh: Strip::default(),
        parts: Vec::new(),
        items: Vec::new(),
        verts: Verts::default(),
        first: 0,
        adds: Vec::new(),
        cover: None,
        off: [0.0; 2],
        cut: false,
        shapes: BTreeMap::new(),
        last: Vec::new(),
        seen: Vec::new(),
        lines: TILE,
        clear: 0xff00_0000,
        scratch: Scratch::default(),
        layers: BTreeMap::new(),
        clips: Vec::new(),
        spare: Vec::new(),
        cut_by: None,
        times: Times::default(),
    };
    match p.self_test() {
        Ok(()) => {
            say!("gpu: player on ({what}, ARGB {:?})", p.argb);
            Some(p)
        }
        Err(why) => {
            say!("gpu: self-test failed: {why}");
            None
        }
    }
}

/// Six vertices of the rectangle (two triangles).
fn corners<T: Copy>(a: T, b: T, c: T, d: T) -> [T; 6] {
    // top left, top right, bottom left; top right, bottom right, bottom left
    [a, b, c, b, d, c]
}

/// A vertex being cut: its position, colour, texel coordinates.
#[derive(Clone, Copy)]
struct Corner {
    p: [f32; 2],
    c: [f32; 4],
    t: [f32; 2],
    /// the depth (`hw::DEPTH`; one a triangle)
    z: f32,
}

impl Corner {
    /// The point `k` of the way from `self` to `o`, every attribute
    /// linear (as the GPU interpolates them on the screen).
    fn to(&self, o: &Corner, k: f32) -> Corner {
        let l = |a: f32, b: f32| a + (b - a) * k;
        Corner {
            p: [l(self.p[0], o.p[0]), l(self.p[1], o.p[1])],
            c: [
                l(self.c[0], o.c[0]),
                l(self.c[1], o.c[1]),
                l(self.c[2], o.c[2]),
                l(self.c[3], o.c[3]),
            ],
            t: [l(self.t[0], o.t[0]), l(self.t[1], o.t[1])],
            z: l(self.z, o.z),
        }
    }
}

/// The corners' attributes into a mesh (`uv`: the texel coordinates too).
fn from_list<'a>(builder: hw::MeshBuilder<'a>, list: &[Corner], uv: bool) -> hw::MeshBuilder<'a> {
    let n = list.len();
    let builder = builder
        .attribute_with("pos", n, |out| out.iter_mut().zip(list).for_each(|(o, c)| *o = c.p))
        .attribute_with("color", n, |out| out.iter_mut().zip(list).for_each(|(o, c)| *o = c.c));
    let builder = hw::with_depth(builder, n, |i| list[i].z);
    if uv {
        builder.attribute_with("uv", n, |out| out.iter_mut().zip(list).for_each(|(o, c)| *o = c.t))
    } else {
        builder
    }
}

/// The sides of a box (x0, y0, x1, y1): axis, limit's index, the low one.
const SIDES: [(usize, usize, bool); 4] = [(0, 0, true), (1, 1, true), (0, 2, false), (1, 3, false)];

/// Triangle `tri` cut to the box `r` (x0, y0, x1, y1): what is in it, as
/// triangles (a fan) onto `out`.
fn cut(tri: [Corner; 3], r: [f32; 4], out: &mut Vec<Corner>) {
    let inside = |v: &Corner| v.p[0] >= r[0] && v.p[1] >= r[1] && v.p[0] <= r[2] && v.p[1] <= r[3];
    if tri.iter().all(inside) {
        out.extend_from_slice(&tri);
        return;
    }
    let keeps = |v: &Corner, (axis, at, low): (usize, usize, bool)| {
        if low { v.p[axis] >= r[at] } else { v.p[axis] <= r[at] }
    };
    // wholly past one side: nothing
    if SIDES.iter().any(|&side| tri.iter().all(|v| !keeps(v, side))) {
        return;
    }
    // Sutherland and Hodgman, one side after the other (3 + 4 at most)
    let mut poly = [tri[0]; 8];
    let mut n = 3;
    poly[..3].copy_from_slice(&tri);
    for side @ (axis, at, _) in SIDES {
        let mut next = [tri[0]; 8];
        let mut m = 0;
        for i in 0..n {
            let (a, b) = (&poly[i], &poly[(i + 1) % n]);
            if keeps(a, side) {
                next[m] = *a;
                m += 1;
            }
            if keeps(a, side) != keeps(b, side) {
                next[m] = a.to(b, (r[at] - a.p[axis]) / (b.p[axis] - a.p[axis]));
                m += 1;
            }
        }
        poly = next;
        n = m;
        if n < 3 {
            return;
        }
    }
    for i in 1..n - 1 {
        out.extend_from_slice(&[poly[0], poly[i], poly[i + 1]]);
    }
}

/// The box `b` (in pixels) out to whole blocks of `block` pixels, inside
/// `w` x `h`; and the box a primitive must keep to so as to reach only
/// those blocks: the GPU takes it half a pixel up and left (its pixel's
/// corner, the player's centre), so from half a pixel into the first and
/// less than half a pixel into the next (no limit at the surface's edge).
fn blocks(b: [f32; 4], block: usize, w: usize, h: usize) -> ([f32; 4], [f32; 4]) {
    // (the box's sides are whole pixels, none below 0)
    let down = |v: f32| (v as usize / block * block) as f32;
    let up = |v: f32, max: usize| ((v as usize).div_ceil(block) * block).min(max) as f32;
    let a = [down(b[0]), down(b[1]), up(b[2], w), up(b[3], h)];
    // (an eighth of a pixel: past the rasterizer's rounding)
    let end = |v: f32, max: usize| if v >= max as f32 { f32::MAX } else { v + 0.5 - 0.125 };
    let start = |v: f32| if v <= 0.0 { f32::MIN } else { v + 0.5 };
    (a, [start(a[0]), start(a[1]), end(a[2], w), end(a[3], h)])
}

/// `c` (straight ARGB) premultiplied, as floats.
fn premultiplied(c: u32) -> [f32; 4] {
    let a = alpha(c) as f32 / 255.0;
    let ch = |s: u32| ((c >> s) & 0xff) as f32 / 255.0 * a;
    [ch(16), ch(8), ch(0), a]
}

impl Player {
    /// The GPU's share of the last `frames` frames (the display's log
    /// line every 10 s), its times started again.
    pub fn report(&mut self, frames: u32) {
        let t = core::mem::take(&mut self.times);
        say!("display: {} GPU frames: GP {} us, PP {} us", t.frames, t.gp_us, t.pp_us);
        if let Some(s) = hw::stats() {
            say!("display: (sgx) {} frames, {} renders, {} meshes, {} kpixels", s[0], s[1], s[2], s[3] / 1000);
        }
        if t.frames == 0 {
            return;
        }
        const COUNTS_PER_US: u64 = crate::hal::soc::MCT_CLOCK_HZ as u64 / 1_000_000;
        let n = u64::from(frames.max(1));
        let each = |c: u64| c / COUNTS_PER_US / n;
        say!(
            "display: us a frame: render {:?}, draw {:?} ({:?}), strips {} (gather {}, streams {}, meshes {}, GPU run {}, clean {}), {} vertices, {} tiles, {} draws kept, {} made, {} layers and {} clips played",
            t.render.map(each),
            t.draw.map(each),
            KINDS,
            each(t.strips),
            each(t.gather),
            each(t.streams),
            each(t.meshes),
            t.run_us / n,
            t.clean_us / n,
            t.verts / n,
            t.tiles / n,
            t.kept / n,
            t.made / n,
            t.layers,
            t.clips
        );
    }

    /// The GPU (the board's standby: `gpu_hw`).
    pub fn gpu(&mut self) -> &mut Gpu {
        &mut self.gpu
    }

    /// Plays `list` into `fb` (a framebuffer the CPU doesn't touch till
    /// this returns), a buffer of the surface `kept` is of.
    pub fn play(&mut self, list: &List, fb: &Framebuffer, kept: &mut Retained) -> Result<(), Fail> {
        self.swap(kept);
        let of = Of::Frame {
            width: fb.width(),
            height: fb.height(),
        };
        let result = self.play_parts(list, of).and_then(|()| self.play_kept(list, fb));
        self.tidy();
        self.swap(kept);
        result
    }

    /// The pictures `of` (the frame, or a picture of it) draws that the
    /// GPU plays first: its layers and CLIP_PATHs that changed, each into
    /// a buffer of its own, those in each before it (with its own
    /// `Retained`).
    fn play_parts(&mut self, list: &List, of: Of<'_>) -> Result<(), Fail> {
        self.play_layers(list, of)?;
        self.play_clips(list, of)
    }

    /// After a frame (of the `Retained` swapped in): the layers' and the
    /// clips' buffers gfx no longer draws kept as spares (a layer off and
    /// on again plays into the one it had: the SGX's runtime keeps what
    /// it makes for each buffer it renders into, by its address).
    fn tidy(&mut self) {
        let sc = &self.scratch;
        let gone: Vec<u32> = self.layers.keys().copied().filter(|id| !sc.holds_layer(*id)).collect();
        for id in gone {
            if let Some(g) = self.layers.remove(&id) {
                self.spare.push(g);
            }
        }
        let mut k = 0;
        while k < self.clips.len() {
            if self.clips[k].0.strong_count() == 0 {
                let (_, b) = self.clips.swap_remove(k);
                self.spare.push(b);
            } else {
                k += 1;
            }
        }
        // (a few: the sizes in use)
        if self.spare.len() > 4 {
            self.spare.drain(..self.spare.len() - 4);
        }
    }

    /// The CLIP_PATHs of `of` whose pictures gfx hasn't (gfx's
    /// [`List::clips_to_play`]), each played into a buffer
    /// of its own (a spare one of its size, else new), cut to the path's
    /// coverage by the frame's last draw ([`Tex::Cut`]), then given to
    /// gfx as the picture, as a layer's is.
    fn play_clips(&mut self, list: &List, of: Of<'_>) -> Result<(), Fail> {
        for mut c in list.clips_to_play(of, &mut self.scratch) {
            let r = c.rect;
            let (cw, ch) = ((r.x1 - r.x0) as usize, (r.y1 - r.y0) as usize);
            let (bw, bh) = (cw.next_multiple_of(TILE), ch.next_multiple_of(TILE));
            let mut buf = match self.spare.iter().position(|g| (g.width, g.height) == (bw, bh)) {
                Some(k) => self.spare.swap_remove(k),
                None => GpuLayer::new(bw, bh)?,
            };
            let at = buf.texels.addr();
            // all of it: what it holds was cut to another coverage
            buf.kept.damage.lost(at);
            let dest = Dest {
                address: at,
                width: bw,
                height: bh,
                stride: buf.stride,
                read: false,
            };
            let box_ = IRect {
                x0: 0,
                y0: 0,
                x1: cw as i32,
                y1: ch as i32,
            };
            let cov = core::mem::take(&mut c.cov);
            self.swap(&mut buf.kept);
            // (the pictures in it first; its frame's last draw the cut)
            let result = self.play_parts(list, Of::Clip(&c)).and_then(|()| {
                self.cut_by = Some((box_, cov));
                self.play_into(dest, 0, &mut |sc, f| list.render_clip(&c, sc, f))
            });
            self.cut_by = None;
            self.tidy();
            self.swap(&mut buf.kept);
            let stride = buf.stride;
            if let Err(e) = result {
                self.spare.push(buf);
                return Err(e);
            }
            let image = Arc::new(Image::elsewhere(cw as u32, ch as u32));
            self.serials += 1;
            self.textures.insert(
                Arc::as_ptr(&image) as usize,
                Texture {
                    image: Arc::downgrade(&image),
                    _texels: None,
                    at,
                    stride,
                    serial: self.serials,
                },
            );
            self.times.clips += 1;
            self.clips.push((Arc::downgrade(&image), buf));
            list.set_clip(&c, &mut self.scratch, image);
        }
        Ok(())
    }

    /// The layers of `list` that changed (gfx's [`List::layers_to_play`]),
    /// each played into its own buffer, then given to gfx as the picture
    /// the frame draws: a texture of that buffer, of a new number (what it
    /// shows changed).
    fn play_layers(&mut self, list: &List, of: Of<'_>) -> Result<(), Fail> {
        for l in list.layers_to_play(of, &mut self.scratch) {
            let (w, h) = (l.width as usize, l.height as usize);
            let (bw, bh) = (w.next_multiple_of(TILE), h.next_multiple_of(TILE));
            let mut layer = match self.layers.remove(&l.id) {
                Some(g) if (g.width, g.height) == (bw, bh) => g,
                other => {
                    self.spare.extend(other);
                    match self.spare.iter().position(|g| (g.width, g.height) == (bw, bh)) {
                        // (what it held is another picture's: all of it played)
                        Some(k) => {
                            let mut g = self.spare.swap_remove(k);
                            g.kept = Retained::default();
                            g.kept.damage.lost(g.texels.addr());
                            g
                        }
                        None => GpuLayer::new(bw, bh)?,
                    }
                }
            };
            let dest = Dest {
                address: layer.texels.addr(),
                width: bw,
                height: bh,
                stride: layer.stride,
                read: false,
            };
            self.swap(&mut layer.kept);
            // (the pictures in it first)
            let result = self
                .play_parts(list, Of::Layer(&l))
                .and_then(|()| self.play_into(dest, 0, &mut |sc, f| list.render_layer(&l, sc, f)));
            self.tidy();
            self.swap(&mut layer.kept);
            let at = layer.texels.addr();
            let stride = layer.stride;
            self.layers.insert(l.id, layer);
            result?;
            self.times.layers += 1;
            let image = Arc::new(Image::elsewhere(w as u32, h as u32));
            self.serials += 1;
            self.textures.insert(
                Arc::as_ptr(&image) as usize,
                Texture {
                    image: Arc::downgrade(&image),
                    _texels: None,
                    at,
                    stride,
                    serial: self.serials,
                },
            );
            list.set_layer(&l, &mut self.scratch, image);
        }
        Ok(())
    }

    /// The pictures SURFACE ops draw from now on, by id (the compositor's:
    /// the windows' front buffers, by pid).
    pub fn set_pictures(&mut self, pictures: BTreeMap<u32, Picture>) {
        self.pictures = pictures;
    }

    /// `kept` in, what was in out.
    fn swap(&mut self, kept: &mut Retained) {
        use core::mem::swap;
        swap(&mut self.scratch, &mut kept.scratch);
        swap(&mut self.kept, &mut kept.kept);
        swap(&mut self.shapes, &mut kept.shapes);
        swap(&mut self.last, &mut kept.last);
        swap(&mut self.seen, &mut kept.seen);
        swap(&mut self.frame, &mut kept.frame);
        swap(&mut self.damage, &mut kept.damage);
        swap(&mut self.layers, &mut kept.layers);
        swap(&mut self.clips, &mut kept.clips);
        swap(&mut self.spare, &mut kept.spare);
    }

    fn play_kept(&mut self, list: &List, fb: &Framebuffer) -> Result<(), Fail> {
        let dest = Dest {
            address: fb.address(),
            width: fb.width(),
            height: fb.height(),
            stride: fb.width() * 4,
            read: !fb.is_uncached(),
        };
        let (w, h) = (dest.width, dest.height);
        self.play_into(dest, 0xff00_0000, &mut |sc, f| list.render(w, h, sc, f))
    }

    /// A frame into `dest`, from `clear`: the draws `render` gives (gfx's,
    /// with the surface's `Scratch`).
    fn play_into(
        &mut self,
        dest: Dest,
        clear: u32,
        render: Render<'_>,
    ) -> Result<(), Fail> {
        let (w, h) = (dest.width, dest.height);
        let lines = ((FRAME_TILES / w.div_ceil(TILE)).max(1) * TILE).min(h);
        self.lines = lines;
        let built = self.build(render, w, h, clear);
        if let Err(Fail::AtlasFull) = built {
            self.atlas.empty();
        }
        built?;
        let address = dest.address;
        // (every tile: asked for, or all this GPU renders)
        if WHOLE.load(core::sync::atomic::Ordering::Relaxed) || !hw::PARTIAL {
            self.damage.lost(address);
        }
        let target = Target {
            address,
            stride: dest.stride,
            width: w,
            height: h,
        };
        // SAFETY: a framebuffer in the mapped heap, ours during the call.
        unsafe { self.gpu.set_target(target) }.map_err(Fail::Gpu)?;
        let began = Mct::new().count();
        let mut result = Ok(());
        let across = w.div_ceil(TILE);
        // few tiles changed: the screen as one GPU frame of those (the
        // tiles share polygon lists then, but a frame costs more than
        // that)
        let down = h.div_ceil(TILE);
        let all = across * down;
        let changed = self.damage.compare(address, self.clear);
        // (the GP goes through every draw in the box around them: a few
        // tiles far apart, as a card's place and where it goes, are
        // strips; a box the frame's memory can't hold too)
        let mut one = false;
        if changed > 0 && changed <= ONE_FRAME_TILES && changed < all {
            let (n, b) = self.damage.strip(0, down);
            if (b[2] - b[0]) * (b[3] - b[1]) <= ONE_FRAME_TILES {
                one = true;
                result = self.strip(w, 0, h, Some(b.map(|t| (t * TILE) as f32)));
                if full(&result) {
                    one = false;
                    result = self.land();
                } else {
                    self.times.tiles += n as u64;
                }
            }
        }
        let strips = if one { 0 } else { h.div_ceil(lines) };
        for k in 0..strips {
            let y = k * lines;
            result = self.rows(w, y, (y + lines).min(h));
            if result.is_err() {
                break;
            }
        }
        // the last strip's PPs (a failed strip's predecessor's too)
        match self.gpu.finish() {
            Ok(t) => {
                self.times.run_us += t.total_us;
                self.times.pp_us += t.pps_us;
            }
            Err(e) => result = result.and(Err(Fail::Gpu(e))),
        }
        self.times.strips += Mct::new().count() - began;
        match result {
            Ok(()) => self.damage.played(address, self.clear),
            // some of it drawn
            Err(_) => self.damage.lost(address),
        }
        // textures of images gone
        self.textures.retain(|_, t| t.image.strong_count() > 0);
        if dest.read {
            // the CPU reads it (screenshots): not stale lines
            mmu::invalidate_dcache_range(address, dest.stride * h);
        }
        result
    }

    /// The list as triangles on a `w` x `h` screen (`List::render`), the
    /// textures it needs made.
    fn build(
        &mut self,
        render: Render<'_>,
        w: usize,
        h: usize,
        clear: u32,
    ) -> Result<(), Fail> {
        self.damage.begin(w, h);
        self.forget();
        self.used_gradients = 0;
        self.used_masks = 0;
        self.frame = self.frame.wrapping_add(1);
        let screen = IRect {
            x0: 0,
            y0: 0,
            x1: w as i32,
            y1: h as i32,
        };
        self.clear = clear;
        let mut sc = core::mem::take(&mut self.scratch);
        let mut result = Ok(());
        let mct = Mct::new();
        let mut last = mct.count();
        render(&mut sc, &mut |d| {
            if result.is_err() {
                return;
            }
            let kind = match d {
                Draw::Clear { .. } | Draw::FillRect { .. } => 0,
                Draw::Text { .. } | Draw::Glyphs { .. } => 1,
                Draw::Image { .. } | Draw::Surface { .. } => 2,
                Draw::Mask { .. } => 3,
                Draw::Tris { .. } => 4,
            };
            let begin = mct.count();
            self.times.render[kind] += begin - last;
            result = self.draw(d, screen);
            last = mct.count();
            self.times.draw[kind] += last - begin;
        });
        self.scratch = sc;
        if let Some((r, cov)) = self.cut_by.take()
            && result.is_ok()
        {
            // all of it times the coverage
            result = self.mask(r, &cov, &Fill::Solid(0xffff_ffff), 0, 0).map(|k| {
                self.first = self.items.len();
                self.adds.clear();
                self.cover = None;
                self.off = [0.0; 2];
                self.cut = false;
                let b = [r.x0, r.y0, r.x1, r.y1].map(|v| v as f32);
                self.quad(b, [0.0, 0.0, 1.0, 1.0], [1.0; 4], Tex::Cut(k), r);
            });
        }
        let frame = self.frame;
        self.kept.retain(|_, k| k.1 == frame);
        self.shapes.retain(|_, s| s.1 == frame);
        core::mem::swap(&mut self.last, &mut self.seen);
        self.last.sort_unstable();
        self.seen.clear();
        result
    }

    /// One thing of the list as triangles.
    fn draw(&mut self, d: Draw<'_>, screen: IRect) -> Result<(), Fail> {
        self.damage.skip = None;
        self.first = self.items.len();
        self.adds.clear();
        self.cover = None;
        self.off = [0.0; 2];
        self.cut = false;
        match d {
            Draw::Clear { color, clip } => {
                if clip == screen {
                    // all that came before is covered: what the frame
                    // starts as
                    self.forget();
                    self.clear = color | 0xff00_0000;
                } else {
                    self.solid(clip, color);
                }
            }
            Draw::FillRect { rect, color } => self.solid(rect, color),
            Draw::Text {
                x,
                y,
                px,
                color,
                text,
                clip,
            } => {
                // as it was drawn before, here or elsewhere: its glyphs'
                // quads (from the baseline's start) as they are, if the
                // clip leaves them whole
                let off = [x as f32, y as f32];
                let mut hash = Hash::new(5 + (self.atlas.emptied << 8));
                hash.words(&[px as u32, color]);
                hash.bytes(text.as_bytes());
                let name = hash.get();
                if self.again(name, Tex::Atlas, off, Some(clip)) {
                    return Ok(());
                }
                let keep = self.last.binary_search(&name).is_ok();
                if !keep {
                    self.seen.push(name);
                }
                let color = premultiplied(color);
                let mut full = false;
                let mut quads = Vec::new();
                let atlas = &mut self.atlas;
                ferrite_text::with(|e| {
                    e.layout(text, px, |ch, g, pen| {
                        if g.width == 0 || g.rows == 0 || full {
                            return;
                        }
                        let Some((ax, ay)) = atlas.slot(ch, px, g) else {
                            full = true;
                            return;
                        };
                        let gx = pen as f32 + g.left as f32;
                        let gy = -(g.top as f32);
                        let t = |v: u16, n: u16| (v + n) as f32 / ATLAS as f32;
                        quads.push((
                            [gx, gy, gx + g.width as f32, gy + g.rows as f32],
                            [t(ax, 0), t(ay, 0), t(ax, g.width), t(ay, g.rows)],
                        ));
                    })
                });
                if full {
                    return Err(Fail::AtlasFull);
                }
                self.off = off;
                let clip = clip.moved(-x, -y);
                for (r, uv) in quads {
                    self.quad(r, uv, color, Tex::Atlas, clip);
                }
                if keep && !self.cut {
                    self.keep(name);
                }
            }
            Draw::Glyphs {
                m,
                size,
                color,
                text,
                clip,
                dx,
                dy,
            } => {
                // as upright text: its glyphs' quads, kept, where it is
                let off = [dx as f32, dy as f32];
                let mut hash = Hash::new(9 + (self.atlas.emptied << 8));
                hash.floats(&m.0);
                hash.words(&[size as u32, color]);
                hash.bytes(text.as_bytes());
                let name = hash.get();
                if self.again(name, Tex::Glyphs, off, Some(clip)) {
                    return Ok(());
                }
                let keep = self.last.binary_search(&name).is_ok();
                if !keep {
                    self.seen.push(name);
                }
                let mut quads = Vec::new();
                let mut full = false;
                let atlas = &mut self.atlas;
                ferrite_text::with(|e| {
                    e.layout(text, size, |ch, g, pen| {
                        if g.width == 0 || g.rows == 0 || full {
                            return;
                        }
                        let Some((ax, ay)) = atlas.slot(ch, size, g) else {
                            full = true;
                            return;
                        };
                        // the bitmap and half a texel around it (what a
                        // pixel's sample there reaches), through the matrix
                        let (l, t) = ((pen + g.left as i32) as f32 - 0.5, -(g.top as f32) - 0.5);
                        let (r, b) = (l + g.width as f32 + 1.0, t + g.rows as f32 + 1.0);
                        let texel = |v: u16, d: f32| (v as f32 + d) / ATLAS as f32;
                        let (u0, v0) = (texel(ax, -0.5), texel(ay, -0.5));
                        let (u1, v1) = (texel(ax, g.width as f32 + 0.5), texel(ay, g.rows as f32 + 0.5));
                        let corner = |x: f32, y: f32, u: f32, v: f32| {
                            let (px, py) = m.apply((x, y));
                            (px, py, u, v)
                        };
                        quads.push([
                            corner(l, t, u0, v0),
                            corner(r, t, u1, v0),
                            corner(r, b, u1, v1),
                            corner(l, b, u0, v1),
                        ]);
                    })
                });
                if full {
                    return Err(Fail::AtlasFull);
                }
                self.off = off;
                let clip = clip.moved(-dx, -dy);
                let color = premultiplied(color);
                let at = self.verts.len();
                for q in quads {
                    self.glyph(q, color, clip);
                }
                self.ran(Tex::Glyphs, at, name, false);
                if keep && !self.cut {
                    self.keep(name);
                }
            }
            Draw::Image {
                image,
                x,
                y,
                w,
                h,
                alpha,
                clip,
            } => {
                self.texture(image)?;
                let (x0, y0) = (x as f32, y as f32);
                self.quad(
                    [x0, y0, x0 + w as f32, y0 + h as f32],
                    [0.0, 0.0, 1.0, 1.0],
                    // (premultiplied: a faded node's image)
                    [alpha as f32 / 255.0; 4],
                    Tex::Image(Arc::as_ptr(image) as usize),
                    clip,
                );
            }
            Draw::Surface {
                id,
                x,
                y,
                w,
                h,
                alpha,
                clip,
            } => {
                // (one the player wasn't told of: nothing)
                if self.pictures.contains_key(&id) {
                    let (x0, y0) = (x as f32, y as f32);
                    self.quad(
                        [x0, y0, x0 + w as f32, y0 + h as f32],
                        [0.0, 0.0, 1.0, 1.0],
                        [alpha as f32 / 255.0; 4],
                        Tex::Surface(id),
                        clip,
                    );
                }
            }
            Draw::Mask {
                rect,
                cov,
                fill,
                id,
                dx,
                dy,
            } => {
                let (w, h) = ((rect.x1 - rect.x0) as usize, (rect.y1 - rect.y0) as usize);
                if let Fill::Solid(c) = fill
                    && w as f32 <= ferrite_gfx::SMALL
                    && h as f32 <= ferrite_gfx::SMALL
                {
                    // a small shape: from the atlas, as a glyph (in the
                    // text's draw); one gfx keeps (`id`), its quad kept
                    // too, as a text's, wherever it is
                    let off = [rect.x0 as f32, rect.y0 as f32];
                    let name = (id != 0).then(|| {
                        let mut hash = Hash::new(11 + (self.atlas.emptied << 8));
                        hash.words(&[id as u32, (id >> 32) as u32, c]);
                        hash.get()
                    });
                    if let Some(name) = name
                        && self.again(name, Tex::Atlas, off, Some(screen))
                    {
                        return Ok(());
                    }
                    let keep = name.is_some_and(|n| self.last.binary_search(&n).is_ok());
                    if let Some(name) = name
                        && !keep
                    {
                        self.seen.push(name);
                    }
                    let (ax, ay) = self.atlas.shape(w, h, cov).ok_or(Fail::AtlasFull)?;
                    let t = |v: u16, n: usize| (v as usize + n) as f32 / ATLAS as f32;
                    let uv = [t(ax, 0), t(ay, 0), t(ax, w), t(ay, h)];
                    self.off = off;
                    let r = [0.0, 0.0, w as f32, h as f32];
                    self.quad(r, uv, premultiplied(c), Tex::Atlas, screen.moved(-rect.x0, -rect.y0));
                    if keep
                        && !self.cut
                        && let Some(name) = name
                    {
                        self.keep(name);
                    }
                    return Ok(());
                }
                let tex = match fill {
                    // kept by gfx: its texture kept too
                    Fill::Solid(_) if id != 0 => {
                        if !self.kept.contains_key(&id) {
                            let m = coverage(rect, cov)?;
                            self.kept.insert(id, (m, self.frame));
                        }
                        if let Some(k) = self.kept.get_mut(&id) {
                            k.1 = self.frame;
                        }
                        Tex::Kept(id)
                    }
                    _ => Tex::Mask(self.mask(rect, cov, &fill, dx, dy)?),
                };
                let color = match fill {
                    Fill::Solid(c) => premultiplied(c),
                    _ => [1.0; 4],
                };
                let r = [
                    rect.x0 as f32,
                    rect.y0 as f32,
                    rect.x1 as f32,
                    rect.y1 as f32,
                ];
                let (w, h) = ((rect.x1 - rect.x0) as f32, (rect.y1 - rect.y0) as f32);
                // the texels' centres on the pixels'
                let m = match tex {
                    Tex::Kept(id) => &self.kept[&id].0,
                    Tex::Mask(k) => &self.masks[k],
                    _ => unreachable!(),
                };
                let uv = [0.0, 0.0, w / m.w as f32, h / m.h as f32];
                self.quad(r, uv, color, tex, screen);
            }
            Draw::Tris {
                tris,
                fill,
                id,
                inside,
                dx,
                dy,
            } => {
                let white = WHITE as f32 / 2.0 / ATLAS as f32;
                // (the vertices and the fill in the triangles' own place)
                let off = [dx as f32, dy as f32];
                self.off = off;
                // triangles gfx keeps, filled as before: the vertices made
                // of them then
                let name = |kind: u32, key: u64| {
                    let mut hash = Hash::new(id);
                    hash.words(&[kind, key as u32, (key >> 32) as u32]);
                    hash.get()
                };
                match fill {
                    Fill::Solid(c) => {
                        let key = c as u64;
                        let name = name(6, key);
                        if id != 0 && self.again(name, Tex::None, off, None) {
                            return Ok(());
                        }
                        let c = premultiplied(c);
                        let at = self.verts.len();
                        for v in tris {
                            self.verts.push(Vert {
                                pos: [v.x, v.y],
                                uv: [white, white],
                                color: [c[0] * v.c, c[1] * v.c, c[2] * v.c, c[3] * v.c],
                            });
                        }
                        let covers = c[3] == 1.0 && !inside.is_empty();
                        let b = [inside.x0, inside.y0, inside.x1, inside.y1].map(|v| v as f32);
                        if covers {
                            // (what `cover` fills isn't numbered first)
                            self.damage.skip = self.damage.whole(moved(b, off));
                        }
                        self.ran(Tex::None, at, key, true);
                        if covers {
                            self.cover(c, b);
                        }
                        if id != 0 {
                            self.keep(name);
                        }
                    }
                    Fill::Gradient(g) => {
                        let (k, key) = self.gradient(g)?;
                        let name = name(7, key);
                        if id != 0 && self.again(name, Tex::Gradient(k), off, None) {
                            return Ok(());
                        }
                        let at = self.verts.len();
                        for v in tris {
                            self.verts.push(Vert {
                                pos: [v.x, v.y],
                                uv: [Baked::u(g.t(v.x, v.y)), 0.5],
                                color: [v.c; 4],
                            });
                        }
                        self.ran(Tex::Gradient(k), at, key, true);
                        if id != 0 {
                            self.keep(name);
                        }
                    }
                    // an image under a matrix: each corner's place in it
                    Fill::Image(image, to_image, alpha) => {
                        self.texture(image)?;
                        let tex = Tex::Image(Arc::as_ptr(image) as usize);
                        let mut hash = Hash::new(self.tex_key(tex));
                        hash.floats(&to_image.0);
                        hash.word(alpha as u32);
                        let key = hash.get();
                        let fade = alpha as f32 / 255.0;
                        let (iw, ih) = (image.width() as f32, image.height() as f32);
                        let at = self.verts.len();
                        for v in tris {
                            let (u, t) = to_image.apply((v.x, v.y));
                            self.verts.push(Vert {
                                pos: [v.x, v.y],
                                uv: [u / iw, t / ih],
                                color: [v.c * fade; 4],
                            });
                        }
                        self.ran(tex, at, key, true);
                    }
                    // a surface's picture under a matrix: each corner's
                    // place in it (the matrix gives it as a unit square)
                    Fill::Surface(sid, to_unit, alpha) => {
                        if !self.pictures.contains_key(&sid) {
                            return Ok(());
                        }
                        let tex = Tex::Surface(sid);
                        let mut hash = Hash::new(self.tex_key(tex));
                        hash.floats(&to_unit.0);
                        hash.word(alpha as u32);
                        let key = hash.get();
                        let fade = alpha as f32 / 255.0;
                        let at = self.verts.len();
                        for v in tris {
                            let (u, t) = to_unit.apply((v.x, v.y));
                            self.verts.push(Vert {
                                pos: [v.x, v.y],
                                uv: [u, t],
                                color: [v.c * fade; 4],
                            });
                        }
                        self.ran(tex, at, key, true);
                    }
                    // (the software player's own)
                    Fill::Picture(..) => {}
                }
            }
        }
        Ok(())
    }

    /// A path's coverage `cov` over `r` as this frame's texture: white x
    /// coverage (the quad's colour then the paint's), or what the fill
    /// gives each pixel's centre (a gradient's texel) x coverage. Its
    /// index.
    fn mask(&mut self, r: IRect, cov: &[u8], fill: &Fill, dx: i32, dy: i32) -> Result<usize, Fail> {
        let (w, h) = ((r.x1 - r.x0) as usize, (r.y1 - r.y0) as usize);
        if w > 4096 || h > 4096 {
            return Err(Fail::TooLarge);
        }
        let bytes = if matches!(fill, Fill::Solid(_)) && hw::COVERAGE.is_some() { 1 } else { 4 };
        let stride = (w * bytes).div_ceil(64) * 64;
        let k = self.used_masks;
        if k == self.masks.len() || self.masks[k].texels.layout.size() < stride * h {
            let texels = Buffer::new(stride * h).ok_or(Fail::NoMemory)?;
            let m = MaskTex {
                texels,
                w,
                h,
                stride,
                bytes,
            };
            if k == self.masks.len() {
                self.masks.push(m);
            } else {
                self.masks[k] = m;
            }
        }
        let m = &mut self.masks[k];
        (m.w, m.h, m.stride, m.bytes) = (w, h, stride, bytes);
        if bytes == 1 {
            let texels = m.texels.bytes();
            for (row, line) in cov.chunks_exact(w).enumerate() {
                texels[row * stride..row * stride + w].copy_from_slice(line);
            }
        }
        let words = m.texels.words();
        for (row, line) in cov.chunks_exact(w).enumerate() {
            let out = &mut words[row * stride / 4..row * stride / 4 + w];
            match fill {
                Fill::Solid(_) if bytes == 1 => break,
                Fill::Solid(_) => {
                    for (t, &c) in out.iter_mut().zip(line) {
                        *t = c as u32 * 0x0101_0101;
                    }
                }
                _ => {
                    // (the fill is (dx, dy) from where it is drawn)
                    let yc = (r.y0 - dy) as f32 + row as f32 + 0.5;
                    for (i, (t, &c)) in out.iter_mut().zip(line).enumerate() {
                        if c == 0 {
                            *t = 0;
                            continue;
                        }
                        let xc = (r.x0 - dx) as f32 + i as f32 + 0.5;
                        let s = fill.sample(xc, yc);
                        let ch = |sh: u32| (((s >> sh & 255) * c as u32 + 127) / 255) << sh;
                        *t = ch(24) | ch(16) | ch(8) | ch(0);
                    }
                }
            }
        }
        mmu::clean_dcache_range(m.texels.addr(), stride * h);
        self.used_masks += 1;
        // made again each frame: never taken for the last one's
        self.mask_keys.resize(self.used_masks, 0);
        self.mask_keys[k] = self.damage.fresh();
        Ok(k)
    }

    /// `r` in `color` (straight ARGB): the atlas's white block times it.
    fn solid(&mut self, r: IRect, color: u32) {
        let white = WHITE as f32 / 2.0 / ATLAS as f32;
        let r = [r.x0 as f32, r.y0 as f32, r.x1 as f32, r.y1 as f32];
        let all = IRect {
            x0: i32::MIN,
            y0: i32::MIN,
            x1: i32::MAX,
            y1: i32::MAX,
        };
        let color = premultiplied(color);
        if color[3] == 1.0 {
            // (what `cover` fills isn't numbered first)
            self.damage.skip = self.damage.whole(moved(r, self.off));
        }
        self.quad(r, [white, white, white, white], color, Tex::None, all);
        if color[3] == 1.0 {
            self.cover(color, r);
        }
    }

    /// The draw is an opaque plain `color` (premultiplied) over all of the
    /// box `b` (where its vertices say): [`Damage::cover`], once its
    /// numbers are in.
    fn cover(&mut self, color: [f32; 4], b: [f32; 4]) {
        let mut hash = Hash::new(0x636f_7665);
        hash.floats(&color);
        let key = hash.get();
        self.damage.cover(key, moved(b, self.off));
        self.cover = Some((key, b));
    }

    /// The rectangle `r` (left, top, right, bottom) textured by `uv` (the
    /// same corners), cut to `clip` (its texels with it).
    fn quad(&mut self, r: [f32; 4], uv: [f32; 4], color: [f32; 4], tex: Tex, clip: IRect) {
        let (x0, y0) = (r[0].max(clip.x0 as f32), r[1].max(clip.y0 as f32));
        let (x1, y1) = (r[2].min(clip.x1 as f32), r[3].min(clip.y1 as f32));
        self.cut |= [x0, y0, x1, y1] != r;
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let lerp = |a: f32, b: f32, t: f32| a + (b - a) * t;
        let (dw, dh) = (r[2] - r[0], r[3] - r[1]);
        let u = |x: f32| lerp(uv[0], uv[2], (x - r[0]) / dw);
        let v = |y: f32| lerp(uv[1], uv[3], (y - r[1]) / dh);
        let vert = |x: f32, y: f32| Vert {
            pos: [x, y],
            uv: [u(x), v(y)],
            color,
        };
        let mut hash = Hash::new(self.tex_key(tex));
        hash.floats(&[x0, y0, x1, y1, u(x0), v(y0), u(x1), v(y1)]);
        hash.floats(&color);
        let at = self.verts.len();
        for v in corners(vert(x0, y0), vert(x1, y0), vert(x0, y1), vert(x1, y1)) {
            self.verts.push(v);
        }
        self.ran(tex, at, hash.get(), false);
    }

    /// A turned glyph's quad (corners in order: place, texel) in `color`,
    /// its triangles into the frame's vertices, cut to `clip` (its texels
    /// with it).
    fn glyph(&mut self, q: [(f32, f32, f32, f32); 4], color: [f32; 4], clip: IRect) {
        let (cx0, cy0) = (clip.x0 as f32, clip.y0 as f32);
        let (cx1, cy1) = (clip.x1 as f32, clip.y1 as f32);
        let inside = q
            .iter()
            .all(|p| p.0 >= cx0 && p.0 <= cx1 && p.1 >= cy0 && p.1 <= cy1);
        let mut poly: Vec<(f32, f32, f32, f32)> = q.to_vec();
        if !inside {
            self.cut = true;
            // Sutherland-Hodgman against each side of the clip
            let sides = [
                (1.0, 0.0, -cx0),
                (-1.0, 0.0, cx1),
                (0.0, 1.0, -cy0),
                (0.0, -1.0, cy1),
            ];
            for (a, b, c) in sides {
                let d = |p: &(f32, f32, f32, f32)| a * p.0 + b * p.1 + c;
                let mut out = Vec::with_capacity(poly.len() + 1);
                for i in 0..poly.len() {
                    let (p, r) = (poly[i], poly[(i + 1) % poly.len()]);
                    let (dp, dr) = (d(&p), d(&r));
                    if dp >= 0.0 {
                        out.push(p);
                    }
                    if (dp >= 0.0) != (dr >= 0.0) {
                        let t = dp / (dp - dr);
                        let lerp = |x: f32, y: f32| x + (y - x) * t;
                        out.push((lerp(p.0, r.0), lerp(p.1, r.1), lerp(p.2, r.2), lerp(p.3, r.3)));
                    }
                }
                poly = out;
                if poly.len() < 3 {
                    return;
                }
            }
        }
        let vert = |p: (f32, f32, f32, f32)| Vert {
            pos: [p.0, p.1],
            uv: [p.2, p.3],
            color,
        };
        for i in 1..poly.len() - 1 {
            for p in [poly[0], poly[i], poly[i + 1]] {
                self.verts.push(vert(p));
            }
        }
    }

    /// A number for what `tex`'s texels are.
    fn tex_key(&self, tex: Tex) -> u64 {
        match tex {
            Tex::None => 0,
            Tex::Atlas => 1 + (self.atlas.emptied << 8),
            Tex::Glyphs => 6 + (self.atlas.emptied << 8),
            Tex::Image(key) => 2 + (self.textures.get(&key).map_or(0, |t| t.serial) << 8),
            // (only in triangles, numbered there)
            Tex::Gradient(_) => 3,
            Tex::Mask(k) => self.mask_keys[k],
            Tex::Cut(k) => self.mask_keys[k] ^ 7,
            Tex::Kept(id) => 4 + (id << 8),
            Tex::Surface(id) => {
                let mut hash = Hash::new(5);
                let serial = self.pictures.get(&id).map_or(0, |p| p.serial);
                hash.words(&[id, serial as u32, (serial >> 32) as u32]);
                hash.get()
            }
        }
    }

    /// Nothing drawn so far.
    fn forget(&mut self) {
        self.damage.now.fill(0);
        self.items.clear();
        self.verts.clear();
        self.first = 0;
    }

    /// The draw numbered `name`, if it is kept (and, with a `clip`, all of
    /// it is inside that when drawn at `off`): what it came to then goes
    /// into the frame there (sampling `tex`) and its numbers into
    /// [`Damage`].
    fn again(&mut self, name: u64, tex: Tex, off: [f32; 2], clip: Option<IRect>) -> bool {
        let Some((shape, used)) = self.shapes.get_mut(&name) else {
            return false;
        };
        let b = moved(shape.b, off);
        if let Some(c) = clip
            && !(b[0] >= c.x0 as f32
                && b[1] >= c.y0 as f32
                && b[2] <= c.x1 as f32
                && b[3] <= c.y1 as f32)
        {
            return false;
        }
        *used = self.frame;
        self.times.kept += 1;
        let shape = shape.clone();
        let there = place(off);
        // (what `cover` fills isn't numbered first)
        self.damage.skip = shape.cover.and_then(|(_, b)| self.damage.whole(moved(b, off)));
        for &(key, b) in &shape.adds {
            self.damage.add(key ^ there, moved(b, off));
        }
        self.damage.skip = None;
        if let Some((key, b)) = shape.cover {
            self.damage.cover(key, moved(b, off));
        }
        self.items.push(Item {
            tex,
            small: shape.small,
            b,
            off,
            from: 0,
            to: shape.verts.len(),
            kept: Some(shape),
        });
        true
    }

    /// The draw just built is kept as `name`: its triangles (if they are
    /// one item) out of the frame's vertices into a [`Shape`].
    fn keep(&mut self, name: u64) {
        if self.items.len() != self.first + 1 {
            return;
        }
        let item = &mut self.items[self.first];
        if item.kept.is_some() || item.to != self.verts.len() {
            return;
        }
        let verts = self.verts.split_off(item.from);
        (item.from, item.to) = (0, verts.len());
        let back = [-item.off[0], -item.off[1]];
        let shape = Arc::new(Shape {
            verts,
            adds: self.adds.clone(),
            cover: self.cover,
            small: item.small,
            b: moved(item.b, back),
        });
        item.kept = Some(shape.clone());
        self.shapes.insert(name, (shape, self.frame));
    }

    /// The triangles in `verts` from `at` on (of one texture), drawn at
    /// `self.off` from there, are an item of the frame (the draw's last,
    /// if they go on from it). For
    /// [`Damage`], `key` is their number (all in one box), or (`each`)
    /// their fill's: each triangle then has its own number and box, so a
    /// shape that changes in one place changes only the tiles there.
    fn ran(&mut self, tex: Tex, at: usize, key: u64, each: bool) {
        let to = self.verts.len();
        if at >= to {
            return;
        }
        let around = |vs: &[[f32; 2]]| {
            let mut b = [f32::MAX, f32::MAX, f32::MIN, f32::MIN];
            for &[x, y] in vs {
                b = [b[0].min(x), b[1].min(y), b[2].max(x), b[3].max(y)];
            }
            b
        };
        let off = self.off;
        let there = place(off);
        let all;
        if !each {
            all = around(&self.verts.pos[at..]);
            self.damage.add(key ^ there, moved(all, off));
            self.adds.push((key, all));
        } else {
            // each triangle's number and box, once
            let mut parts = core::mem::take(&mut self.parts);
            parts.clear();
            let mut b = [f32::MAX, f32::MAX, f32::MIN, f32::MIN];
            let mut apart = 0;
            let (pos, color) = (&self.verts.pos[at..], &self.verts.color[at..]);
            for (t, c) in pos.chunks_exact(3).zip(color.chunks_exact(3)) {
                let mut hash = Hash::new(key);
                for (p, c) in t.iter().zip(c) {
                    // (the colour's alpha has the coverage; the texel is
                    // the place's)
                    hash.floats(&[p[0], p[1], c[3]]);
                }
                let tb = around(t);
                b = [
                    b[0].min(tb[0]),
                    b[1].min(tb[1]),
                    b[2].max(tb[2]),
                    b[3].max(tb[3]),
                ];
                apart += Damage::tiles(moved(tb, off));
                parts.push((hash.get(), tb));
            }
            all = b;
            // each in its own box, unless the boxes together are much
            // more than the shape's (a large shape's fan: every triangle
            // across all of it): then one number in the shape's
            if apart <= 2 * Damage::tiles(moved(all, off)) {
                for &(k, b) in &parts {
                    self.damage.add(k ^ there, moved(b, off));
                }
                self.adds.extend_from_slice(&parts);
            } else {
                let mut hash = Hash::new(key);
                for &(k, _) in &parts {
                    hash.word(k as u32);
                    hash.word((k >> 32) as u32);
                }
                let k = hash.get();
                self.damage.add(k ^ there, moved(all, off));
                self.adds.push((k, all));
            }
            self.parts = parts;
        }
        // a small plain shape after text goes on in the text's draw, as
        // the atlas's white: a draw of its own costs more than its texels
        let small = tex == Tex::None && {
            let twice: f32 = self.verts.pos[at..]
                .chunks_exact(3)
                .map(|t| {
                    let (a, b, c) = (t[0], t[1], t[2]);
                    ((b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])).abs()
                })
                .sum();
            twice < 2.0 * PLAIN_PIXELS
        };
        self.times.made += 1;
        let goes_on = self.items.len() > self.first;
        let all = moved(all, off);
        match self.items.last_mut() {
            Some(i)
                if goes_on
                    && i.kept.is_none()
                    && i.tex == tex
                    && i.small == small
                    && i.to == at
                    && i.off == off =>
            {
                i.to = to;
                i.b = [
                    i.b[0].min(all[0]),
                    i.b[1].min(all[1]),
                    i.b[2].max(all[2]),
                    i.b[3].max(all[3]),
                ];
            }
            _ => self.items.push(Item {
                tex,
                small,
                b: all,
                off,
                from: at,
                to,
                kept: None,
            }),
        }
    }

    /// The frame's triangles that reach the box `b` of the screen (left,
    /// top, right, bottom), into `mesh`: joined to the last run if it is
    /// of their texture, else a new one.
    fn gather(&self, mesh: &mut Strip, b: [f32; 4]) {
        mesh.pieces.clear();
        mesh.runs.clear();
        mesh.verts = 0;
        for (k, item) in self.items.iter().enumerate() {
            let ib = item.b;
            if ib[2] <= b[0] || ib[0] >= b[2] || ib[3] <= b[1] || ib[1] >= b[3] {
                continue;
            }
            let first = mesh.pieces.len();
            if ib[0] >= b[0] && ib[1] >= b[1] && ib[2] <= b[2] && ib[3] <= b[3] {
                // all of it
                mesh.pieces.push(Piece {
                    item: k,
                    from: item.from,
                    to: item.to,
                });
            } else {
                // the triangles that do, a row of them a piece
                let b = moved(b, [-item.off[0], -item.off[1]]);
                let pos = match &item.kept {
                    Some(shape) => &shape.verts.pos,
                    None => &self.verts.pos,
                };
                let mut row = item.from;
                for i in (item.from..item.to).step_by(3) {
                    let t = &pos[i..i + 3];
                    let lo = |c: usize| t[0][c].min(t[1][c]).min(t[2][c]);
                    let hi = |c: usize| t[0][c].max(t[1][c]).max(t[2][c]);
                    if hi(0) <= b[0] || lo(0) >= b[2] || hi(1) <= b[1] || lo(1) >= b[3] {
                        if row < i {
                            mesh.pieces.push(Piece {
                                item: k,
                                from: row,
                                to: i,
                            });
                        }
                        row = i + 3;
                    }
                }
                if row < item.to {
                    mesh.pieces.push(Piece {
                        item: k,
                        from: row,
                        to: item.to,
                    });
                }
            }
            let to = mesh.pieces.len();
            let verts: usize = mesh.pieces[first..].iter().map(|p| p.to - p.from).sum();
            if verts == 0 {
                continue;
            }
            mesh.verts += verts;
            match mesh.runs.last_mut() {
                Some(r) if r.tex == item.tex || (item.small && r.tex == Tex::Atlas) => {
                    r.to = to;
                    r.verts += verts;
                }
                _ => mesh.runs.push(Run {
                    tex: item.tex,
                    from: first,
                    to,
                    verts,
                }),
            }
        }
    }

    /// A texture of `g`'s texels for this frame: its index, and a number
    /// for the gradient (its texels and how it runs) for [`Damage`].
    fn gradient(&mut self, g: &Baked) -> Result<(usize, u64), Fail> {
        let k = self.used_gradients;
        // (two of the same texels may still run differently)
        let mut hash = Hash::new(3);
        for &t in &g.texels {
            hash.word(t);
        }
        hash.floats(&[g.t(0.0, 0.0), g.t(1.0, 0.0), g.t(0.0, 1.0)]);
        let key = hash.get();
        if k > 0 && self.gradients[k - 1].words()[..g.texels.len()] == g.texels {
            return Ok((k - 1, key));
        }
        if k == self.gradients.len() {
            self.gradients
                .push(Buffer::new(g.texels.len() * 4).ok_or(Fail::NoMemory)?);
        }
        let b = &mut self.gradients[k];
        b.words()[..g.texels.len()].copy_from_slice(&g.texels);
        b.clean();
        self.used_gradients += 1;
        Ok((k, key))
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
                let m = |s: u32| ((((p >> s) & 0xff) * a + 127) / 255) << s;
                *d = a << 24 | m(16) | m(8) | m(0);
            }
        }
        texels.clean();
        self.serials += 1;
        self.textures.insert(
            key,
            Texture {
                image: Arc::downgrade(image),
                at: texels.addr(),
                _texels: Some(texels),
                stride,
                serial: self.serials,
            },
        );
        Ok(())
    }

    /// One GPU frame: the triangles that reach lines `y0..y1`, full width
    /// (whole: the GPU clips them to the frame). `part`: only the tiles of
    /// `damage.keep` are rendered, all in this box of the strip (pixels),
    /// and only the triangles that reach it are sent.
    /// The lines `y0..y1` (whole tiles, or to the bottom) as one GPU
    /// frame of the tiles that aren't what the buffer holds; if the
    /// frame's memory can't hold their draws, as two (halves, and so on).
    fn rows(&mut self, w: usize, y0: usize, y1: usize) -> Result<(), Fail> {
        let count = w.div_ceil(TILE) * (y1 - y0).div_ceil(TILE);
        let (n, b) = self.damage.strip(y0 / TILE, y1.div_ceil(TILE));
        if n == 0 {
            return Ok(());
        }
        let part = (n < count).then(|| b.map(|t| (t * TILE) as f32));
        let result = self.strip(w, y0, y1, part);
        if full(&result) && y1 - y0 > TILE {
            self.land()?;
            let mid = y0 + ((y1 - y0) / TILE / 2).max(1) * TILE;
            self.rows(w, y0, mid)?;
            return self.rows(w, mid, y1);
        }
        self.times.tiles += n as u64;
        result
    }

    /// The PPs' frame, if they run one, ended: its memory can be used
    /// again (a frame that failed took the other's).
    fn land(&mut self) -> Result<(), Fail> {
        let t = self.gpu.finish().map_err(Fail::Gpu)?;
        self.times.run_us += t.total_us;
        self.times.pp_us += t.pps_us;
        Ok(())
    }

    fn strip(
        &mut self,
        w: usize,
        y0: usize,
        y1: usize,
        part: Option<[f32; 4]>,
    ) -> Result<(), Fail> {
        let scale = [2.0 / w as f32, 2.0 / (y1 - y0) as f32];
        let top = y0 as f32;
        // a GPU that renders the blocks its primitives reach: the box out
        // to whole blocks (all of them redrawn: what reaches them
        // gathered), the draws cut to it, one rectangle of the clear over
        // it (each block reached)
        let (part, cut_to) = match (part, hw::BLOCK) {
            (Some(b), Some(block)) => {
                let (a, r) = blocks(b, block, w, y1 - y0);
                (Some(a), Some(r))
            }
            _ => (part, None),
        };
        let reach = match part {
            Some(b) => [b[0], b[1] + top, b[2], b[3] + top],
            None => [f32::MIN, top, f32::MAX, y1 as f32],
        };
        let mct = Mct::new();
        let t0 = mct.count();
        let mut mesh = core::mem::take(&mut self.mesh);
        self.gather(&mut mesh, reach);
        self.times.verts += mesh.verts as u64;
        let t1 = mct.count();
        let mut frame = self.gpu.frame(Area::new(0, y0, w, y1 - y0), self.clear);
        if part.is_some() {
            let (keep, base) = (&self.damage.keep, self.damage.base);
            frame.only(|i| keep[base + i]);
        }
        let t2 = mct.count();
        self.times.gather += t1 - t0;
        self.times.streams += t2 - t1;
        let mut result = Ok(());
        let s = &mesh;
        // where a piece's vertices are
        let (items, verts) = (&self.items, &self.verts);
        let of = |p: &Piece| match &items[p.item].kept {
            Some(shape) => &shape.verts,
            None => verts,
        };
        // nothing here: a rectangle of the clear (a GPU frame without a
        // draw leaves the buffer as it was)
        let (r, b) = (w as f32, (y1 - y0) as f32);
        let (l, t, r, b) = match cut_to {
            Some(c) => (c[0].max(0.0), c[1].max(0.0), c[2].min(r), c[3].min(b)),
            None => (0.0, 0.0, r, b),
        };
        let blank = (
            corners([l, t], [r, t], [l, b], [r, b]),
            [premultiplied(self.clear); 6],
        );
        // The SGX hides what opaque draws cover (`hw::DEPTH`): each item a
        // depth by its place in the list (later nearer), the opaque plain
        // triangles (and the clear's rectangle) drawn first writing it,
        // the rest in the list's order tested against it. One render only
        // (a second starts from the background's depth): else as before.
        let depth = hw::DEPTH.is_some_and(|most| s.runs.len() + 2 <= most && s.verts + 6 < 65535);
        let n_items = items.len() as f32;
        let z_of = |k: usize| 1.0 - (k as f32 + 2.0) / (n_items + 3.0);
        let mut opaque: Vec<Corner> = Vec::new();
        // each run's vertices cut to the blocks, or those not opaque (else
        // streamed as they are)
        let mut lists: Vec<Vec<Corner>> = Vec::new();
        if cut_to.is_some() || (depth && s.runs.is_empty()) {
            let z = 1.0 - 1.0 / (n_items + 3.0);
            opaque.extend(blank.0.iter().zip(&blank.1).map(|(&p, &c)| Corner {
                p,
                c,
                t: [0.0; 2],
                z,
            }));
        }
        if depth || cut_to.is_some() {
            let mut tri: Vec<Corner> = Vec::new();
            for run in &s.runs {
                let plain = run.tex == Tex::None;
                let mut list = Vec::new();
                for p in &s.pieces[run.from..run.to] {
                    let v = of(p);
                    let [ox, oy] = items[p.item].off;
                    let oy = oy - top;
                    let z = if depth { z_of(p.item) } else { 0.0 };
                    let corner = |i: usize| Corner {
                        p: [v.pos[i][0] + ox, v.pos[i][1] + oy],
                        c: v.color[i],
                        t: if plain { [0.0; 2] } else { v.uv[i] },
                        z,
                    };
                    for i in (p.from..p.to).step_by(3) {
                        let t = [corner(i), corner(i + 1), corner(i + 2)];
                        tri.clear();
                        match cut_to {
                            Some(rect) => cut(t, rect, &mut tri),
                            None => tri.extend_from_slice(&t),
                        }
                        for t in tri.chunks_exact(3) {
                            if depth && plain && t.iter().all(|c| c.c[3] >= 1.0) {
                                opaque.extend_from_slice(t);
                            } else {
                                list.extend_from_slice(t);
                            }
                        }
                    }
                }
                lists.push(list);
            }
        }
        if !opaque.is_empty() {
            // (opaque: Blend::Off is the premultiplied blend of alpha 1; the
            // clear exactly, as the background object leaves it)
            let drawn = from_list(frame.mesh(&self.plain), &opaque, false).build().map(|mesh| {
                let d = frame.draw(&mesh).uniform("scale", &scale).blend(Blend::Off);
                hw::depth(d, depth.then_some(true));
            });
            if let Err(e) = drawn {
                result = Err(Fail::Gpu(e));
            }
        }
        // what the others test their depth with
        let test = depth.then_some(false);
        for i in 0..s.runs.len().max(1) {
            let run = s.runs.get(i);
            let tex = run.map_or(Tex::None, |r| r.tex);
            let plain = tex == Tex::None;
            // the vertices straight into the frame's memory
            let builder = frame.mesh(if plain { &self.plain } else { &self.flat });
            let builder = match (run, lists.get(i)) {
                (Some(_), Some(list)) => {
                    if list.is_empty() {
                        continue;
                    }
                    from_list(builder, list, !plain)
                }
                (Some(run), None) => {
                    let pieces = &s.pieces[run.from..run.to];
                    let builder = builder
                        .attribute_with("pos", run.verts, |out| {
                            let mut at = 0;
                            for p in pieces {
                                let src = &of(p).pos[p.from..p.to];
                                let [ox, oy] = items[p.item].off;
                                let oy = oy - top;
                                let to = &mut out[at..at + src.len()];
                                if ox == 0.0 && oy == 0.0 {
                                    to.copy_from_slice(src);
                                } else {
                                    for (t, v) in to.iter_mut().zip(src) {
                                        *t = [v[0] + ox, v[1] + oy];
                                    }
                                }
                                at += src.len();
                            }
                        })
                        .attribute_with("color", run.verts, |out| {
                            fill(out, pieces, |p| &of(p).color[p.from..p.to])
                        });
                    let builder = hw::with_depth(builder, run.verts, |_| 0.0);
                    if plain {
                        builder
                    } else {
                        builder.attribute_with("uv", run.verts, |out| {
                            fill(out, pieces, |p| &of(p).uv[p.from..p.to])
                        })
                    }
                }
                // nothing at all: the clear (drawn above as the opaque)
                (None, _) if !opaque.is_empty() => continue,
                (None, _) => {
                    let b = builder.attribute("pos", &blank.0).attribute("color", &blank.1);
                    hw::with_depth(b, 6, |_| 0.0)
                }
            };
            let built = builder.build();
            if plain {
                let drawn = built.map(|mesh| {
                    let d = frame
                        .draw(&mesh)
                        .uniform("scale", &scale)
                        .blend(Blend::Premultiplied);
                    hw::depth(d, test);
                });
                if let Err(e) = drawn {
                    result = Err(Fail::Gpu(e));
                    break;
                }
                continue;
            }
            let mut format = self.argb;
            let (addr, tw, th, stride, filter) = match tex {
                Tex::None | Tex::Atlas => (
                    self.atlas.texels.addr(),
                    ATLAS,
                    ATLAS,
                    ATLAS * 4,
                    Filter::Nearest,
                ),
                Tex::Glyphs => (
                    self.atlas.texels.addr(),
                    ATLAS,
                    ATLAS,
                    ATLAS * 4,
                    Filter::Bilinear,
                ),
                Tex::Image(key) => {
                    let t = &self.textures[&key];
                    let Some(img) = t.image.upgrade() else {
                        continue;
                    };
                    (
                        t.at,
                        img.width() as usize,
                        img.height() as usize,
                        t.stride,
                        // (as it is, each pixel its texel's; scaled or
                        // turned, smooth: as the software player's)
                        Filter::Bilinear,
                    )
                }
                Tex::Mask(k) | Tex::Cut(k) => {
                    let m = &self.masks[k];
                    if m.bytes == 1 {
                        format = hw::COVERAGE.expect("one-byte coverage only with such texels");
                    }
                    (m.texels.addr(), m.w, m.h, m.stride, Filter::Nearest)
                }
                Tex::Kept(id) => {
                    let m = &self.kept[&id].0;
                    if m.bytes == 1 {
                        format = hw::COVERAGE.expect("one-byte coverage only with such texels");
                    }
                    (m.texels.addr(), m.w, m.h, m.stride, Filter::Nearest)
                }
                Tex::Surface(id) => {
                    let Some(p) = self.pictures.get(&id) else {
                        continue;
                    };
                    // (scaled: smooth; as it is, each pixel its texel's)
                    (p.address, p.width, p.height, p.stride, Filter::Bilinear)
                }
                Tex::Gradient(k) => (
                    self.gradients[k].addr(),
                    ferrite_gfx::paint::TEXELS,
                    1,
                    ferrite_gfx::paint::TEXELS * 4,
                    Filter::Bilinear,
                ),
            };
            // SAFETY: heap blocks the GPU maps, cleaned when written, kept
            // and unchanged until the frame is shown (the atlas and the
            // gradients change only in `build`, textures go only after the
            // frames).
            let drawn = built.and_then(|mesh| {
                unsafe { frame.texture_at(addr, tw, th, stride, format, filter) }.map(|texture| {
                    let d = frame
                        .draw(&mesh)
                        .uniform("scale", &scale)
                        .texture("t", &texture)
                        .blend(if matches!(tex, Tex::Cut(_)) {
                            Blend::DestinationIn
                        } else {
                            Blend::Premultiplied
                        });
                    hw::depth(d, test);
                })
            });
            if let Err(e) = drawn {
                result = Err(Fail::Gpu(e));
                break;
            }
        }
        self.times.meshes += mct.count() - t2;
        let started = result.and_then(|()| frame.start().map_err(Fail::Gpu));
        self.mesh = mesh;
        // the PPs draw it while the next strip is put together and goes
        // through the GP (`play` waits for the last)
        let t = started?;
        self.times.frames += 1;
        self.times.run_us += t.total_us;
        self.times.clean_us += t.clean_us;
        self.times.gp_us += t.gp_us;
        self.times.pp_us += t.pps_us;
        // (the SGX's: the GPU's time, the GPU idle now)
        hw::ran(t.total_us);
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
        hw::discard(target.addr(), SIDE * SIDE * 4);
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
        type Row = (usize, usize, (f32, f32), f32, [f32; 4], Blend);
        let rows: [Row; 4] = [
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
                .attribute("color", &[color; 6]);
            let mesh = hw::with_depth(mesh, 6, |_| 0.0).build().map_err(|_| "mesh")?;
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
            0x00_00ff => self.argb = hw::swapped(self.argb),
            _ => return Err("texel colour"),
        }
        for x in 0..SIDE {
            let p = px(x, 4);
            let got = if self.argb == hw::ARGB {
                p & 0xffff
            } else {
                ((p >> 16) & 0xff) | (p & 0xff00)
            };
            if got != (LINE - SIDE + x) as u32 {
                let row: Vec<u32> = (0..SIDE).map(|x| px(x, 4)).collect();
                say!("gpu: self-test row 4: {row:x?} ({:?}); rows 0, 6: {:x} {:x}", self.argb, px(0, 0), px(4, 6));
                return Err("texel coordinates not exact across a 1280-texel line");
            }
        }
        Ok(())
    }
}
