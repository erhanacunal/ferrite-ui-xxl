//! Display lists and the software player (docs/plan.md, phase 3).
//!
//! A process records what it draws into a [`List`] (an app through
//! `Ferrite.Screen`, the VM's intrinsics); the display side plays the list
//! into a [`Surface`] (the board's framebuffer, a host image). A list is a
//! whole frame: playing it draws everything, so it needs nothing from the
//! frame before.
//!
//! Colors are ARGB (`0xAARRGGBB`, straight alpha: Android's color ints;
//! 0xFF.. is opaque): a rectangle or text is blended over what is there by
//! its alpha, a clear is its color over black. The surfaces played into are
//! XRGB8888 (`0x00RRGGBB`, the board's framebuffer format): what a list
//! draws is opaque.
//! Coordinates are pixels, anything outside the surface (or the clip)
//! clipped: `i32` for the first ops, `f32` (its bits in a word) for the
//! Canvas ones (Android's `Canvas` core: shapes drawn with the current
//! paint, `clipRect`, `save` / `restore`, the matrix).
//!
//! The matrix ([`Matrix`]: `translate` / `scale` / `rotate`, saved and
//! restored with the clip) moves everything drawn after it but a CLEAR:
//! shapes and paths exactly (a stroke's width with them, a hairline stays
//! a pixel; a gradient moves along), a FILL_RECT as a shape, text at the
//! size the matrix scales it to (turned or sheared: its glyphs resampled
//! into coverage), an image off the pixel grid as a shape filled with it
//! (the nearest pixel), a CLIP_RECT as the box around where its rectangle
//! lands and its sides ([`turned`]).
//!
//! A CLIP_PATH cuts what is drawn after it (until the RESTORE of what was
//! saved before it, else the list's end) to a path's inside: that is
//! played in software into a picture of the path's box (as a layer is),
//! its alpha times the path's exact coverage, and drawn as an image; kept
//! while what is under it is the same. A player that plays them itself
//! (the GPU's) is told which to play before a frame ([`List::clips_to_play`]:
//! a run that only follows the state), plays each ([`List::render_clip`])
//! and gives its picture ([`List::set_clip`]).
//!
//! The encoding is a stream of `u32` words: an op, then its operands.
//!
//! | op | operands |
//! |---|---|
//! | [`op::CLEAR`] | color (the clip, all of it when there is none) |
//! | [`op::FILL_RECT`] | x, y, width, height, color |
//! | [`op::TEXT`] | x, y (the baseline), size (px per em), color, byte length, the UTF-8 bytes packed 4 a word (little-endian) |
//! | [`op::IMAGE`] | index (into the list's [`List::images`]), x, y, width, height |
//! | [`op::SAVE`] | (the clip and the matrix onto a stack) |
//! | [`op::RESTORE`] | (those saved last back; none saved: nothing) |
//! | [`op::CLIP_RECT`] | left, top, right, bottom (f32; the clip is cut to it, edges rounded to pixels) |
//! | [`op::CONCAT`] | six f32 ([`Matrix`]'s values): put before the matrix there is |
//! | [`op::PAINT`] | color, flags ([`Paint::flags`]: style, cap, join), stroke width (f32): the shapes' paint from here on |
//! | [`op::SHADER`] | stop count n; 0: none, else x0, y0, x1, y1 (f32) and n (color, position f32): a linear gradient in place of the paint's color |
//! | [`op::RECT`] | left, top, right, bottom (f32) |
//! | [`op::ROUND_RECT`] | left, top, right, bottom, rx, ry (f32) |
//! | [`op::OVAL`] | left, top, right, bottom (f32) |
//! | [`op::ARC`] | left, top, right, bottom, start, sweep (f32, degrees clockwise from 3 o'clock), use center (0 / 1) |
//! | [`op::LINE`] | x0, y0, x1, y1 (f32; always stroked) |
//! | [`op::PATH`] | flags (1: even-odd, else non-zero), word count n, n words of verbs: [`verb`] then its points (f32) |
//! | [`op::NODE`] | id: the [`Node`] of that id in the frame's table ([`List::set_nodes`]) drawn here |
//! | [`op::SURFACE`] | id, x, y, width, height: the picture the player has under that id, over that box |
//! | [`op::CLIP_PATH`] | as PATH's: what follows is cut to the path's inside |
//!
//! A node is a view's own list and its box in its parent (Android's
//! RenderNode): a NODE moves to the box's corner, cuts to the box if the
//! node clips, and plays the node's list with a paint of its own; after it
//! the clip, the matrix and the paint are as before. A node's own matrix
//! (a view's translation, scale and rotation: where it is drawn, from its
//! box) comes after the move to the corner, and its alpha fades everything
//! in it, each thing drawn on its own (no layer: where two overlap, the
//! one under shows through the one over). Changing either plays the same
//! list: an animation records nothing. A node that is a layer (Android's
//! hardware layer) is drawn as one picture instead: its list (and its
//! nodes) played into an image of its box, transparent where nothing is
//! drawn, kept while none of them changes ([`Scratch`]), and that image
//! drawn under the node's matrix and alpha (a faded group fades as one;
//! an animated view draws one image). A player that plays layers itself
//! (the GPU's) is told which changed before a frame
//! ([`List::layers_to_play`]), plays each ([`List::render_layer`]) and
//! gives its picture ([`List::set_layer`], an [`Image::elsewhere`]); the
//! software player plays those again itself. The lists of a frame
//! name nodes by id and the frame's list carries the table, a snapshot:
//! a view that didn't change keeps its list (the same `Arc`) from frame to
//! frame, one that only moved its list too.
//!
//! A SURFACE draws pixels that aren't the list's: a window's picture, as
//! the compositor's list names it (docs/plan.md, "Windows and the
//! compositor"). The list has only its id; the player has the pixels
//! ([`Picture`]: premultiplied ARGB, or opaque) and draws them over the
//! box, under the matrix, the clip and the alpha as an image (the nearest
//! pixel), each player from its own table: an id it doesn't have draws
//! nothing.
//!
//! Shapes are anti-aliased triangles ([`tess`]) both players draw: the
//! GPU, and the software one ([`raster`]); [`List::render`] works out the
//! state and triangles for both.
//!
//! Text is drawn by `ferrite_text` (FreeType, the default font): each
//! glyph's coverage blended over what is there ([`Target::blend`]). An image
//! is scaled to width x height (nearest pixel) and blended by its alpha
//! (an opaque one simply copied); the list holds the images it draws.

#![no_std]

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use libm::floorf;

pub mod cache;
mod mask;
pub mod matrix;
pub mod paint;
mod raster;
pub mod tess;
mod turned;
pub mod wire;

use turned::Turned;

pub use cache::{Cache, Hash};
pub use matrix::Matrix;
pub use paint::{Baked, Fill, Gradient, Paint, Style};
pub use tess::{Cap, Join, Vtx};

/// The ops of a [`List`].
pub mod op {
    pub const CLEAR: u32 = 1;
    pub const FILL_RECT: u32 = 2;
    pub const TEXT: u32 = 3;
    pub const IMAGE: u32 = 4;
    pub const SAVE: u32 = 5;
    pub const RESTORE: u32 = 6;
    pub const CLIP_RECT: u32 = 7;
    pub const PAINT: u32 = 8;
    pub const SHADER: u32 = 9;
    pub const RECT: u32 = 10;
    pub const ROUND_RECT: u32 = 11;
    pub const OVAL: u32 = 12;
    pub const ARC: u32 = 13;
    pub const LINE: u32 = 14;
    pub const PATH: u32 = 15;
    pub const CONCAT: u32 = 16;
    pub const NODE: u32 = 17;
    pub const SURFACE: u32 = 18;
    pub const CLIP_PATH: u32 = 19;
}

/// A PATH's verbs (each followed by its points' coordinates, f32).
pub mod verb {
    /// x, y: a new contour from there
    pub const MOVE: u32 = 0;
    /// x, y
    pub const LINE: u32 = 1;
    /// control x, y; end x, y
    pub const QUAD: u32 = 2;
    /// two controls, the end (6 floats)
    pub const CUBIC: u32 = 3;
    /// back to the contour's start (no points)
    pub const CLOSE: u32 = 4;

    /// The coordinates `v` takes; None if it isn't a verb.
    pub fn floats(v: u32) -> Option<usize> {
        Some(match v {
            MOVE | LINE => 2,
            QUAD => 4,
            CUBIC => 6,
            CLOSE => 0,
            _ => return None,
        })
    }
}

/// Decoded pixels, `width` a row: `0xAARRGGBB`, straight (not
/// premultiplied) alpha.
#[derive(Clone, PartialEq, Eq)]
pub struct Image {
    width: u32,
    height: u32,
    pixels: Vec<u32>,
    /// every alpha 255
    opaque: bool,
}

impl Image {
    /// Panics unless `pixels` holds width x height.
    pub fn new(width: u32, height: u32, pixels: Vec<u32>) -> Image {
        assert_eq!(pixels.len(), width as usize * height as usize);
        let opaque = pixels.iter().all(|&p| p >> 24 == 255);
        Image {
            width,
            height,
            pixels,
            opaque,
        }
    }

    /// A picture of that size whose pixels a player has elsewhere (a
    /// GPU's layer, [`List::set_layer`]): no pixels here; the software
    /// player draws nothing of it.
    pub fn elsewhere(width: u32, height: u32) -> Image {
        Image {
            width,
            height,
            pixels: Vec::new(),
            opaque: false,
        }
    }

    /// Its pixels are elsewhere ([`Image::elsewhere`]).
    pub fn is_elsewhere(&self) -> bool {
        self.pixels.is_empty() && self.width as usize * self.height as usize > 0
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn pixels(&self) -> &[u32] {
        &self.pixels
    }

    pub fn opaque(&self) -> bool {
        self.opaque
    }
}

impl core::fmt::Debug for Image {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        write!(f, "Image({}x{})", self.width, self.height)
    }
}

/// `0x00RRGGBB` from its parts.
pub const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    argb(255, r, g, b)
}

/// `0xAARRGGBB` from its parts.
pub const fn argb(a: u8, r: u8, g: u8, b: u8) -> u32 {
    (a as u32) << 24 | (r as u32) << 16 | (g as u32) << 8 | b as u32
}

/// An ARGB color's alpha.
pub const fn alpha(color: u32) -> u8 {
    (color >> 24) as u8
}

/// What a NODE op draws: a list, and where (a view's drawing and its box
/// in its parent's coordinates).
#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    pub list: Arc<List>,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    /// nothing of it shows outside its box (as its matrix puts it: turned,
    /// the box around that)
    pub clip: bool,
    /// in the box's own coordinates ((0, 0) its corner): where the box and
    /// what is in it are drawn
    pub matrix: Matrix,
    /// 0 (nothing shows) ..= 255
    pub alpha: u8,
    /// drawn as one picture of its box (a layer: see the module's header)
    pub layer: bool,
}

impl Node {
    /// `list` in a box, as it is.
    pub fn new(list: Arc<List>, x: i32, y: i32, width: i32, height: i32, clip: bool) -> Node {
        Node {
            list,
            x,
            y,
            width,
            height,
            clip,
            matrix: Matrix::IDENTITY,
            alpha: 255,
            layer: false,
        }
    }

    /// The same: its list the same `Arc`, every field equal.
    fn same(&self, o: &Node) -> bool {
        Arc::ptr_eq(&self.list, &o.list)
            && (
                self.x,
                self.y,
                self.width,
                self.height,
                self.clip,
                self.alpha,
                self.layer,
            ) == (o.x, o.y, o.width, o.height, o.clip, o.alpha, o.layer)
            && self.matrix == o.matrix
    }
}

/// The most pixels a side of a layer may have (else the node is drawn as
/// any other).
pub const LAYER_MAX: i32 = 2048;

/// Pictures (layers', CLIP_PATHs') played inside one another at most: a
/// layer deeper is drawn as any other node, what a CLIP_PATH deeper cuts
/// isn't drawn.
pub const PICTURE_DEPTH: usize = 4;

/// The most pixels of pictures a render makes or keeps (one being made
/// counts thrice: it is played over black and over white): past it, as
/// too deep. A list is a process's: what it costs the player is bounded.
pub const PICTURE_PIXELS: usize = 24 << 20;

/// The most work a render does (pixels of coverage worked out, triangles
/// made, ops): past it, nothing more is drawn. The system's apps' frames
/// do at most some 24 thousand (the goldens', the first frame of each).
pub const WORK_MAX: u64 = 1 << 20;

/// A layer's picture as it was made ([`Scratch`]): what it was made of
/// (the node, unplaced, then every node under it, in order) and the frame
/// it was last drawn in.
struct Layer {
    of: Vec<Node>,
    image: Arc<Image>,
    used: u64,
}

/// A CLIP_PATH's picture: what it is of (the nodes and images under it,
/// as they were), where, the frame it was last drawn in.
struct ClipLayer {
    of: Vec<Node>,
    images: Vec<Arc<Image>>,
    image: Arc<Image>,
    rect: IRect,
    used: u64,
}

/// What a SURFACE op draws, as the software player takes it: `height`
/// rows of `stride` words, the first `width` of each shown.
#[derive(Clone, Copy, Debug)]
pub struct Picture<'a> {
    pub pixels: &'a [u32],
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    /// every pixel covers (its alpha byte isn't read: what a list was
    /// played into is XRGB); else premultiplied ARGB
    pub opaque: bool,
}

impl<'a> Picture<'a> {
    /// None when `pixels` is too small or a side is 0.
    pub fn new(
        pixels: &'a [u32],
        width: usize,
        height: usize,
        stride: usize,
        opaque: bool,
    ) -> Option<Self> {
        (width > 0 && height > 0 && stride >= width && pixels.len() >= stride * height).then_some(
            Picture {
                pixels,
                width,
                height,
                stride,
                opaque,
            },
        )
    }

    /// The pixel (x, y) (inside), premultiplied ARGB.
    pub fn get(&self, x: usize, y: usize) -> u32 {
        let p = self.pixels[y * self.stride + x];
        if self.opaque { p | 0xff00_0000 } else { p }
    }
}

/// `color` with its alpha times `a` / 255.
pub const fn fade(color: u32, a: u8) -> u32 {
    if a == 255 {
        return color;
    }
    (((color >> 24) * a as u32 + 127) / 255) << 24 | color & 0x00ff_ffff
}

/// How deep nodes may nest (a node that draws itself stops there).
pub(crate) const NODE_DEPTH: usize = 64;

/// A recorded frame.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct List {
    words: Vec<u32>,
    /// a frame's: the nodes its lists' NODE ops name
    nodes: BTreeMap<u32, Node>,
    /// what its IMAGE ops draw, each once
    images: Vec<Arc<Image>>,
    /// the last PAINT's operands, the last SHADER's words (not recorded
    /// again while they stay)
    paint: Option<[u32; 3]>,
    shader: Option<Vec<u32>>,
    /// whether a clip, a matrix is in force, and at each SAVE not yet
    /// restored
    clipped: bool,
    moved: bool,
    saves: Vec<(bool, bool)>,
    /// a CLIP_PATH is in it ([`List::clips_to_play`] looks only then)
    clip_paths: bool,
}

impl List {
    pub const fn new() -> List {
        List {
            words: Vec::new(),
            nodes: BTreeMap::new(),
            images: Vec::new(),
            paint: None,
            shader: None,
            clipped: false,
            moved: false,
            saves: Vec::new(),
            clip_paths: false,
        }
    }

    /// A list of `words` (ops) drawing `images` (IMAGE's index), as
    /// another side recorded it ([`wire`]): read as any other, an op that
    /// isn't one ending it.
    pub fn of(words: Vec<u32>, images: Vec<Arc<Image>>) -> List {
        let mut l = List {
            words,
            images,
            ..List::new()
        };
        l.clip_paths = l.ops().any(|o| matches!(o, Op::ClipPath { .. }));
        l
    }

    /// The images it draws (IMAGE's index).
    pub fn images(&self) -> &[Arc<Image>] {
        &self.images
    }

    /// The node `id` drawn here.
    pub fn node(&mut self, id: u32) {
        self.words.extend_from_slice(&[op::NODE, id]);
    }

    /// The nodes this frame's NODE ops (its own and its nodes') name.
    pub fn set_nodes(&mut self, nodes: BTreeMap<u32, Node>) {
        self.nodes = nodes;
    }

    pub fn nodes(&self) -> &BTreeMap<u32, Node> {
        &self.nodes
    }

    /// Its encoding (the table in the module's header).
    pub fn words(&self) -> &[u32] {
        &self.words
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    pub fn clear(&mut self, color: u32) {
        if !self.clipped && !self.moved && self.saves.is_empty() {
            // everything before it is covered
            self.words.clear();
            self.images.clear();
            (self.paint, self.shader) = (None, None);
        }
        self.words.extend_from_slice(&[op::CLEAR, color]);
    }

    /// `op` and its float operands, unless one isn't finite.
    fn floats(&mut self, op: u32, v: &[f32]) -> bool {
        if v.iter().any(|v| !v.is_finite()) {
            return false;
        }
        self.words.push(op);
        self.words.extend(v.iter().map(|v| v.to_bits()));
        true
    }

    /// The clip and the matrix onto the stack ([`restore`](Self::restore)
    /// takes them back).
    pub fn save(&mut self) {
        self.saves.push((self.clipped, self.moved));
        self.words.push(op::SAVE);
    }

    pub fn restore(&mut self) {
        if let Some((c, m)) = self.saves.pop() {
            (self.clipped, self.moved) = (c, m);
            self.words.push(op::RESTORE);
        }
    }

    /// `m` before the matrix there is: what is drawn from here on goes
    /// through `m`, then through that.
    pub fn concat(&mut self, m: &Matrix) {
        if !m.is_identity() && self.floats(op::CONCAT, &m.0) {
            self.moved = true;
        }
    }

    /// What is drawn from here on, moved by (dx, dy).
    pub fn translate(&mut self, dx: f32, dy: f32) {
        self.concat(&Matrix::translate(dx, dy));
    }

    /// Scaled by sx, sy from (0, 0).
    pub fn scale(&mut self, sx: f32, sy: f32) {
        self.concat(&Matrix::scale(sx, sy));
    }

    /// Turned by `degrees` clockwise about (0, 0).
    pub fn rotate(&mut self, degrees: f32) {
        if degrees.is_finite() {
            self.concat(&Matrix::rotate(degrees));
        }
    }

    /// Cuts the clip to left..right, top..bottom (rounded to pixels).
    pub fn clip_rect(&mut self, l: f32, t: f32, r: f32, b: f32) {
        if self.floats(op::CLIP_RECT, &[l, t, r, b]) {
            self.clipped = true;
        }
    }

    /// The shapes' paint from here on.
    pub fn set_paint(&mut self, p: &Paint) {
        if !p.width.is_finite() {
            return;
        }
        let w = [p.color, p.flags(), p.width.to_bits()];
        if self.paint != Some(w) {
            self.words.push(op::PAINT);
            self.words.extend_from_slice(&w);
            self.paint = Some(w);
        }
    }

    /// A linear gradient from (x0, y0) to (x1, y1) through `stops`
    /// (color, position; positions 0..=1, rising) in place of the paint's
    /// color, or (None) the color again.
    pub fn set_gradient(&mut self, g: Option<GradientSpec>) {
        let mut w = Vec::new();
        match g {
            Some((x0, y0, x1, y1, stops)) if !stops.is_empty() => {
                let mut fs = [x0, y0, x1, y1].to_vec();
                fs.extend(stops.iter().map(|s| s.1));
                if fs.iter().any(|v| !v.is_finite()) {
                    return;
                }
                w.extend_from_slice(&[op::SHADER, stops.len() as u32]);
                w.extend([x0, y0, x1, y1].iter().map(|v| v.to_bits()));
                let mut last = f32::MIN;
                for &(c, p) in stops {
                    // positions rising, inside 0..=1
                    last = p.clamp(0.0, 1.0).max(last);
                    w.extend_from_slice(&[c, last.to_bits()]);
                }
            }
            _ => w.extend_from_slice(&[op::SHADER, 0]),
        }
        if self.shader.as_ref() != Some(&w) {
            self.words.extend_from_slice(&w);
            self.shader = Some(w);
        }
    }

    pub fn rect(&mut self, l: f32, t: f32, r: f32, b: f32) {
        self.floats(op::RECT, &[l, t, r, b]);
    }

    pub fn round_rect(&mut self, l: f32, t: f32, r: f32, b: f32, rx: f32, ry: f32) {
        self.floats(op::ROUND_RECT, &[l, t, r, b, rx, ry]);
    }

    pub fn oval(&mut self, l: f32, t: f32, r: f32, b: f32) {
        self.floats(op::OVAL, &[l, t, r, b]);
    }

    /// Part of the oval in l, t, r, b: from `start` degrees (clockwise
    /// from 3 o'clock) over `sweep`; with its centre, a pie.
    #[allow(clippy::too_many_arguments)]
    pub fn arc(&mut self, l: f32, t: f32, r: f32, b: f32, start: f32, sweep: f32, center: bool) {
        if self.floats(op::ARC, &[l, t, r, b, start, sweep]) {
            self.words.push(center as u32);
        }
    }

    /// A line from (x0, y0) to (x1, y1), stroked whatever the style.
    pub fn line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32) {
        self.floats(op::LINE, &[x0, y0, x1, y1]);
    }

    /// A path: `verbs` ([`verb`]) taking their points from `pts` in turn,
    /// filled by the even-odd rule or the non-zero one. It ends at a verb
    /// that isn't one, or lacks points, or has one that isn't finite.
    pub fn path(&mut self, even_odd: bool, verbs: &[u32], pts: &[f32]) {
        self.path_op(op::PATH, even_odd, verbs, pts);
    }

    /// What is drawn from here on (till the RESTORE of what was saved
    /// before) is cut to the path's inside (its fill by `even_odd`).
    pub fn clip_path(&mut self, even_odd: bool, verbs: &[u32], pts: &[f32]) {
        self.path_op(op::CLIP_PATH, even_odd, verbs, pts);
    }

    fn path_op(&mut self, code: u32, even_odd: bool, verbs: &[u32], pts: &[f32]) {
        self.clip_paths |= code == op::CLIP_PATH;
        let mut body = Vec::new();
        let mut at = 0;
        for &v in verbs {
            let Some(n) = verb::floats(v) else { break };
            let Some(p) = pts.get(at..at + n) else { break };
            if p.iter().any(|v| !v.is_finite()) {
                break;
            }
            body.push(v);
            body.extend(p.iter().map(|v| v.to_bits()));
            at += n;
        }
        if body.is_empty() {
            // (a clip to nothing: a path of no area)
            if code != op::CLIP_PATH {
                return;
            }
            body.extend_from_slice(&[verb::MOVE, 0, 0]);
        }
        self.words
            .extend_from_slice(&[code, even_odd as u32, body.len() as u32]);
        self.words.extend_from_slice(&body);
    }

    pub fn fill_rect(&mut self, x: i32, y: i32, width: i32, height: i32, color: u32) {
        if width <= 0 || height <= 0 {
            return;
        }
        self.words.extend_from_slice(&[
            op::FILL_RECT,
            x as u32,
            y as u32,
            width as u32,
            height as u32,
            color,
        ]);
    }

    /// `text` in `color` at `px` pixels per em, its baseline starting at
    /// (x, y).
    pub fn text(&mut self, x: i32, y: i32, px: i32, color: u32, text: &str) {
        if text.is_empty() {
            return;
        }
        let b = text.as_bytes();
        self.words.extend_from_slice(&[
            op::TEXT,
            x as u32,
            y as u32,
            px as u32,
            color,
            b.len() as u32,
        ]);
        for c in b.chunks(4) {
            let mut w = [0u8; 4];
            w[..c.len()].copy_from_slice(c);
            self.words.push(u32::from_le_bytes(w));
        }
    }

    /// `image` scaled to `width` x `height` at (x, y).
    pub fn image(&mut self, image: &Arc<Image>, x: i32, y: i32, width: i32, height: i32) {
        if width <= 0 || height <= 0 {
            return;
        }
        let k = match self.images.iter().position(|i| Arc::ptr_eq(i, image)) {
            Some(k) => k,
            None => {
                self.images.push(image.clone());
                self.images.len() - 1
            }
        };
        self.words.extend_from_slice(&[
            op::IMAGE,
            k as u32,
            x as u32,
            y as u32,
            width as u32,
            height as u32,
        ]);
    }

    /// The picture the player has under `id`, over `width` x `height`
    /// at (x, y).
    pub fn surface(&mut self, id: u32, x: i32, y: i32, width: i32, height: i32) {
        if width <= 0 || height <= 0 {
            return;
        }
        self.words.extend_from_slice(&[
            op::SURFACE,
            id,
            x as u32,
            y as u32,
            width as u32,
            height as u32,
        ]);
    }

    /// Its ops in order; an undecodable one ends it there.
    pub fn ops(&self) -> Ops<'_> {
        Ops {
            list: self,
            at: 0,
            end: self.words.len(),
        }
    }

    /// Play it into `s` (the software player).
    pub fn play(&self, s: &mut impl Target) {
        self.play_with(s, &mut Scratch::default());
    }

    /// As [`play`](Self::play), working in `sc`: kept from frame to frame,
    /// it keeps what the shapes render to ([`cache`]).
    pub fn play_with(&self, s: &mut impl Target, sc: &mut Scratch) {
        self.play_over(s, sc, &|_| None);
    }

    /// As [`play_with`](Self::play_with), with the pictures its SURFACE
    /// ops draw: `pictures` gives the one of an id (None: nothing drawn).
    pub fn play_over<'p>(
        &self,
        s: &mut impl Target,
        sc: &mut Scratch,
        pictures: &dyn Fn(u32) -> Option<Picture<'p>>,
    ) {
        // (its layers its own: a GPU's pictures aren't here)
        sc.elsewhere = false;
        let (w, h) = s.size();
        self.render(w, h, sc, |d| draw_soft(s, d, pictures));
    }

    /// What the list draws on a `w` x `h` screen, in order, the state
    /// (clip, matrix, paint) worked out and shapes as triangles: for a
    /// player.
    pub fn render(&self, w: usize, h: usize, sc: &mut Scratch, mut f: impl FnMut(Draw<'_>)) {
        let screen = IRect {
            x0: 0,
            y0: 0,
            x1: w.min(i32::MAX as usize) as i32,
            y1: h.min(i32::MAX as usize) as i32,
        };
        sc.stack.clear();
        // (one baked for a list that is gone could pass for this one's)
        sc.baked = None;
        sc.cache.begin();
        sc.frame += 1;
        (sc.pictures, sc.picture_px, sc.work) = (0, 0, 0);
        let st = State {
            clip: screen,
            turned: Turned::default(),
            paint: Paint::default(),
            shader: None,
            m: Matrix::IDENTITY,
            inv: Some(Matrix::IDENTITY),
            alpha: 255,
        };
        self.run(self, st, 0, sc, &mut f);
        sc.cache.store();
        // the layers not drawn this frame
        let frame = sc.frame;
        sc.layers.retain(|_, l| l.used == frame);
        sc.clips.retain(|_, l| l.used == frame);
    }

    /// The layers a player that plays them itself (a GPU's) has to play
    /// before it renders `of` (the frame, or a picture it plays): those
    /// it reaches, not in another layer's or a CLIP_PATH's picture (they
    /// are in that one's `of`), whose picture `sc` (`of`'s own) keeps
    /// isn't the player's for what they are now. From now on `sc` draws
    /// the pictures the player gives ([`set_layer`](Self::set_layer))
    /// while their layers stay the same; one not given is played in
    /// software as before.
    pub fn layers_to_play(&self, of: Of<'_>, sc: &mut Scratch) -> Vec<PlayLayer> {
        sc.elsewhere = true;
        let Some((list, _, depth, ..)) = self.start(of) else {
            return Vec::new();
        };
        let mut all = Vec::new();
        layers_under(self, list, depth, &mut all);
        all.dedup_by_key(|l| l.id);
        all.retain(|l| {
            let Some(n) = self.nodes.get(&l.id) else {
                return false;
            };
            match sc.layers.get(&l.id) {
                Some(kept) if kept.image.is_elsewhere() => {
                    let of = layer_of(self, n, l.depth);
                    kept.of.len() != of.len() || !kept.of.iter().zip(&of).all(|(a, b)| a.same(b))
                }
                _ => true,
            }
        });
        all
    }

    /// The CLIP_PATHs a player that plays them itself (a GPU's) has to
    /// play before it renders `of` (the frame, or a picture it plays):
    /// those not in another's picture (or a layer's: they are in that
    /// one's `of`) whose picture `sc` (`of`'s own) keeps isn't the
    /// player's for what is under them now (found by a run that only
    /// follows the state). From now on `sc` draws the pictures the player
    /// gives ([`set_clip`](Self::set_clip)); one not given is played in
    /// software.
    pub fn clips_to_play(&self, of: Of<'_>, sc: &mut Scratch) -> Vec<PlayClip> {
        sc.elsewhere = true;
        if !self.clip_paths && !self.nodes.values().any(|n| n.list.clip_paths) {
            return Vec::new();
        }
        let Some((list, st, depth, ..)) = self.start(of) else {
            return Vec::new();
        };
        sc.stack.clear();
        sc.dry = true;
        list.run(self, st, depth, sc, &mut |_: Draw<'_>| {});
        sc.dry = false;
        sc.stack.clear();
        core::mem::take(&mut sc.to_play)
    }

    /// What `of` plays: its list, the state it starts in, its depth, and
    /// how far its draws are moved (a CLIP_PATH's box to (0, 0)). None: a
    /// layer no longer in the frame.
    #[allow(clippy::type_complexity)]
    fn start<'c>(&'c self, of: Of<'c>) -> Option<(&'c List, State<'c>, usize, i32, i32)> {
        let whole = |x1: i32, y1: i32| State {
            clip: IRect {
                x0: 0,
                y0: 0,
                x1,
                y1,
            },
            turned: Turned::default(),
            paint: Paint::default(),
            shader: None,
            m: Matrix::IDENTITY,
            inv: Some(Matrix::IDENTITY),
            alpha: 255,
        };
        match of {
            Of::Frame { width, height } => {
                let side = |v: usize| v.min(i32::MAX as usize) as i32;
                Some((self, whole(side(width), side(height)), 0, 0, 0))
            }
            Of::Layer(l) => {
                let n = self.nodes.get(&l.id)?;
                Some((&n.list, whole(n.width, n.height), l.depth + 1, 0, 0))
            }
            Of::Clip(c) => {
                let st = State {
                    clip: c.rect,
                    turned: Turned::default(),
                    paint: c.paint,
                    shader: c.shader.as_ref().map(|([x0, y0, x1, y1], stops)| Gradient {
                        x0: *x0,
                        y0: *y0,
                        x1: *x1,
                        y1: *y1,
                        stops,
                    }),
                    m: c.m,
                    inv: if c.m.is_finite() { c.m.invert() } else { None },
                    alpha: c.alpha,
                };
                Some((&c.ops, st, c.depth + 1, -c.rect.x0, -c.rect.y0))
            }
        }
    }

    /// A picture `of` plays (a layer's, a CLIP_PATH's) as a frame of its
    /// own, its box at (0, 0), into `f`; `sc` its own (what it keeps of
    /// shapes and of the pictures in it; not the frame's).
    fn render_of(&self, of: Of<'_>, sc: &mut Scratch, f: &mut dyn FnMut(Draw<'_>)) {
        let Some((list, st, depth, dx, dy)) = self.start(of) else {
            return;
        };
        sc.stack.clear();
        sc.baked = None;
        sc.cache.begin();
        sc.frame += 1;
        (sc.pictures, sc.picture_px, sc.work) = (0, 0, 0);
        let mut g = |d: Draw<'_>| f(d.moved(dx, dy));
        list.run(self, st, depth, sc, &mut g);
        sc.cache.store();
        let frame = sc.frame;
        sc.layers.retain(|_, l| l.used == frame);
        sc.clips.retain(|_, l| l.used == frame);
    }

    /// What is under CLIP_PATH `c` as a frame of its own, `c.rect`'s
    /// corner at (0, 0) (for the player to draw into a picture of its
    /// size, from clear, then times `c.cov`), into `f`; `sc` its own.
    pub fn render_clip(&self, c: &PlayClip, sc: &mut Scratch, mut f: impl FnMut(Draw<'_>)) {
        self.render_of(Of::Clip(c), sc, &mut f);
    }

    /// The player's picture of CLIP_PATH `c` (its pixels its own: an
    /// [`Image::elsewhere`] of `c.rect`'s size, its alpha times `c.cov`),
    /// drawn by the next frames while what is under it stays the same.
    pub fn set_clip(&self, c: &PlayClip, sc: &mut Scratch, image: Arc<Image>) {
        let used = sc.frame;
        sc.clips.insert(
            c.key,
            ClipLayer {
                of: c.of.clone(),
                images: c.images.clone(),
                image,
                rect: c.rect,
                used,
            },
        );
    }

    /// Layer `l`'s list as a frame of its own, its box at (0, 0) the
    /// screen (its picture, for the player to draw into one of that
    /// size, from clear), into `f`; `sc` the layer's own (what it keeps
    /// of shapes; not the frame's).
    pub fn render_layer(&self, l: &PlayLayer, sc: &mut Scratch, mut f: impl FnMut(Draw<'_>)) {
        self.render_of(Of::Layer(l), sc, &mut f);
    }

    /// The player's picture of layer `l` as it is now (its pixels its own:
    /// [`Image::elsewhere`] of the layer's size), drawn by the next frames
    /// while the layer stays the same.
    pub fn set_layer(&self, l: &PlayLayer, sc: &mut Scratch, image: Arc<Image>) {
        let Some(n) = self.nodes.get(&l.id) else {
            return;
        };
        let of = layer_of(self, n, l.depth);
        let used = sc.frame;
        sc.layers.insert(l.id, Layer { of, image, used });
    }

    /// This list's ops from state `st` (its own copy: the caller's stays),
    /// its NODE ops looked up in `root`'s table.
    fn run<'a, F: FnMut(Draw<'_>) + ?Sized>(
        &'a self,
        root: &'a List,
        st: State<'a>,
        depth: usize,
        sc: &mut Scratch,
        f: &mut F,
    ) {
        self.run_range(root, st, depth, sc, f, 0, self.words.len());
    }

    /// Where what a CLIP_PATH cuts ends: the word of the RESTORE (from
    /// `from`, before `to`) that takes back what was saved before it, if
    /// the list `saved` something before it; else `to`.
    fn clip_end(&self, from: usize, to: usize, saved: bool) -> usize {
        let mut ops = Ops {
            list: self,
            at: from,
            end: to,
        };
        let mut depth = 0usize;
        loop {
            let at = ops.at;
            match ops.next() {
                None => return to,
                Some(Op::Save) => depth += 1,
                Some(Op::Restore) if depth > 0 => depth -= 1,
                Some(Op::Restore) if saved => return at,
                _ => {}
            }
        }
    }

    /// As [`run`](Self::run), the ops in words `from..to` only.
    #[allow(clippy::too_many_arguments)]
    fn run_range<'a, F: FnMut(Draw<'_>) + ?Sized>(
        &'a self,
        root: &'a List,
        mut st: State<'a>,
        depth: usize,
        sc: &mut Scratch,
        f: &mut F,
        from: usize,
        to: usize,
    ) {
        // what was saved before this list isn't its to restore
        let base = sc.stack.len();
        let mut ops = Ops {
            list: self,
            at: from,
            end: to,
        };
        while let Some(op) = ops.next() {
            // what the op before made is kept; this one's, if it was made
            // before, is drawn as it was
            sc.cache.store();
            // (only the state, and the CLIP_PATHs)
            if sc.dry
                && !matches!(
                    op,
                    Op::Save
                        | Op::Restore
                        | Op::Node(_)
                        | Op::ClipRect(_)
                        | Op::Concat(_)
                        | Op::Paint(_)
                        | Op::Shader(_)
                        | Op::ClipPath { .. }
                )
            {
                continue;
            }
            // (past its work, only the state: nothing more is drawn)
            sc.work += 1;
            sc.over |= sc.work > WORK_MAX;
            if sc.work > WORK_MAX
                && !matches!(
                    op,
                    Op::Save
                        | Op::Restore
                        | Op::ClipRect(_)
                        | Op::Concat(_)
                        | Op::Paint(_)
                        | Op::Shader(_)
                )
            {
                continue;
            }
            // what the op draws is worked out in its own place, `rs`: the
            // matrix without the whole pixels of its translation, which
            // are added to what comes out (`g`). So what a shape renders
            // to doesn't depend on where it is: a view that moves, or
            // the same shape in another place, is the kept one.
            let (rs, ox, oy) = st.placed();
            let turned = st.turned;
            let mut g = |d: Draw<'_>| turned.draw(d.moved(ox, oy), &mut *f);
            if rs.inv.is_some()
                && !rs.clip.is_empty()
                && let Some((key, ink)) = cache::key(&op, &rs.m, &rs.paint)
            {
                let Scratch { cache, baked, .. } = &mut *sc;
                let fill = match ink {
                    cache::Ink::Solid(c) => Some(Fill::Solid(fade(c, rs.alpha))),
                    cache::Ink::Paint => fill_of(&rs, baked),
                };
                // (no fill: nothing shows)
                let Some(fill) = fill else {
                    continue;
                };
                let kept = cache.replay(key, rs.clip, |piece| match piece {
                    cache::Kept::Tris(tris, id, inside) => g(Draw::Tris {
                        tris,
                        fill,
                        id,
                        inside,
                        dx: 0,
                        dy: 0,
                    }),
                    cache::Kept::Mask(rect, cov, id) => g(Draw::Mask {
                        rect,
                        cov,
                        fill,
                        id,
                        dx: 0,
                        dy: 0,
                    }),
                });
                if kept {
                    continue;
                }
                cache.miss(key, rs.clip);
            }
            // a shape's outline: into sc.contour (its own coordinates),
            // closed or not, and its half thickness (a wider stroke
            // closes its hole)
            let mut shape: Option<(bool, f32)> = None;
            let mut line = false;
            sc.contour.clear();
            let tol = tess::TOLERANCE / bend(&st.m);
            match op {
                Op::Clear(c) => {
                    // over black
                    let color = blend(0, c, alpha(c)) | 0xff00_0000;
                    if st.clip.is_empty() {
                        continue;
                    }
                    if st.alpha == 255 {
                        st.turned.draw(
                            Draw::Clear {
                                color,
                                clip: st.clip,
                            },
                            &mut *f,
                        );
                    } else {
                        // in a node that fades
                        st.turned.draw(
                            Draw::FillRect {
                                rect: st.clip,
                                color: fade(color, st.alpha),
                            },
                            &mut *f,
                        );
                    }
                    continue;
                }
                Op::FillRect {
                    x,
                    y,
                    w: rw,
                    h: rh,
                    color,
                } => {
                    if alpha(color) == 0 {
                        continue;
                    }
                    if rs.m.is_identity() {
                        let r = IRect::of(
                            x as i64,
                            y as i64,
                            x as i64 + rw as i64,
                            y as i64 + rh as i64,
                        )
                        .meet(rs.clip);
                        if !r.is_empty() {
                            g(Draw::FillRect {
                                rect: r,
                                color: fade(color, rs.alpha),
                            });
                        }
                    } else if rs.inv.is_some() {
                        // under a matrix: a shape of that color
                        let (l, t) = (x as f32, y as f32);
                        let (r, b) = (l + rw as f32, t + rh as f32);
                        sc.contour
                            .extend_from_slice(&[(l, t), (r, t), (r, b), (l, b)]);
                        let flat = State {
                            paint: Paint {
                                color,
                                ..Paint::default()
                            },
                            shader: None,
                            ..rs
                        };
                        sc.mesh.clear();
                        fill_shape(sc, &rs.m, false);
                        emit_mesh(sc, &flat, &mut g);
                    }
                }
                Op::Text {
                    x,
                    y,
                    px,
                    color,
                    text,
                } => {
                    let color = fade(color, st.alpha);
                    if st.clip.is_empty() || alpha(color) == 0 {
                        continue;
                    }
                    if rs.m.is_identity() {
                        g(Draw::Text {
                            x,
                            y,
                            px,
                            color,
                            text,
                            clip: rs.clip,
                        });
                    } else if rs.inv.is_some() {
                        text_under(sc, &rs, x, y, px, color, text, &mut g);
                    }
                }
                Op::Image { image, x, y, w, h } => {
                    if st.clip.is_empty() || w <= 0 || h <= 0 {
                        continue;
                    }
                    if rs.m.is_identity() {
                        g(Draw::Image {
                            image,
                            x,
                            y,
                            w,
                            h,
                            alpha: rs.alpha,
                            clip: rs.clip,
                        });
                    } else if let Some(inv) = &rs.inv {
                        image_under(sc, &rs, inv, Pixels::Image(image), [x, y, w, h], &mut g);
                    }
                }
                Op::Surface { id, x, y, w, h } => {
                    if st.clip.is_empty() || w <= 0 || h <= 0 {
                        continue;
                    }
                    if rs.m.is_identity() {
                        g(Draw::Surface {
                            id,
                            x,
                            y,
                            w,
                            h,
                            alpha: rs.alpha,
                            clip: rs.clip,
                        });
                    } else if let Some(inv) = &rs.inv {
                        image_under(sc, &rs, inv, Pixels::Surface(id), [x, y, w, h], &mut g);
                    }
                }
                Op::Save => sc.stack.push((st.clip, st.turned, st.m)),
                Op::Restore => {
                    if sc.stack.len() > base
                        && let Some((c, t, m)) = sc.stack.pop()
                    {
                        (st.clip, st.turned, st.m) = (c, t, m);
                        st.inv = m.invert();
                    }
                }
                Op::Node(id) => {
                    let Some(n) = root.nodes.get(&id) else {
                        continue;
                    };
                    if depth >= NODE_DEPTH || st.inv.is_none() || n.alpha == 0 {
                        continue;
                    }
                    // (the node's ops keep their own)
                    let mut m = st.m.concat(&Matrix::translate(n.x as f32, n.y as f32));
                    if !n.matrix.is_identity() {
                        m = m.concat(&n.matrix);
                    }
                    let (mut clip, mut turned) = (st.clip, st.turned);
                    if n.clip {
                        let (r, b) = (n.width as f32, n.height as f32);
                        let round =
                            |v: f32| floorf(v + 0.5).clamp(i32::MIN as f32, i32::MAX as f32) as i64;
                        let q = [(0.0, 0.0), (r, 0.0), (r, b), (0.0, b)].map(|p| m.apply(p));
                        let [l, t, r, b] = bounds(q.iter().copied());
                        clip = clip.meet(IRect::of(round(l), round(t), round(r), round(b)));
                        if !m.square() {
                            turned.add(q);
                        }
                    }
                    let inner = State {
                        clip,
                        turned,
                        paint: Paint::default(),
                        shader: None,
                        m,
                        inv: if m.is_finite() { m.invert() } else { None },
                        alpha: ((st.alpha as u32 * n.alpha as u32 + 127) / 255) as u8,
                    };
                    if n.layer
                        && (1..=LAYER_MAX).contains(&n.width)
                        && (1..=LAYER_MAX).contains(&n.height)
                    {
                        if sc.dry {
                            // (its own: `render_layer`)
                            continue;
                        }
                        if !clip.is_empty() && inner.inv.is_some() && inner.alpha != 0 {
                            if let Some(image) = layer(root, id, n, depth, sc) {
                                draw_layer(sc, &inner, &image, n.width, n.height, &mut *f);
                                continue;
                            }
                            // (too many pictures: drawn as any other node)
                        } else {
                            if let Some(l) = sc.layers.get_mut(&id) {
                                // (not shown this frame, kept: still drawn)
                                l.used = sc.frame;
                            }
                            continue;
                        }
                    }
                    if !clip.is_empty() && inner.inv.is_some() && inner.alpha != 0 {
                        let saved = sc.stack.len();
                        n.list.run(root, inner, depth + 1, sc, &mut *f);
                        sc.cache.store();
                        // what it saved and didn't restore
                        sc.stack.truncate(saved);
                    }
                    continue;
                }
                Op::ClipRect(r) => {
                    let round =
                        |v: f32| floorf(v + 0.5).clamp(i32::MIN as f32, i32::MAX as f32) as i64;
                    // where the rectangle lands; turned, the box around it
                    // and its sides (`Turned`)
                    let q = [(r[0], r[1]), (r[2], r[1]), (r[2], r[3]), (r[0], r[3])]
                        .map(|p| st.m.apply(p));
                    let [l, t, r, b] = bounds(q.iter().copied());
                    st.clip = st
                        .clip
                        .meet(IRect::of(round(l), round(t), round(r), round(b)));
                    if !st.m.square() {
                        st.turned.add(q);
                    }
                }
                Op::Concat(c) => {
                    st.m = st.m.concat(&c);
                    st.inv = if st.m.is_finite() {
                        st.m.invert()
                    } else {
                        None
                    };
                }
                Op::Paint(p) => st.paint = p,
                Op::Shader(g) => st.shader = g,
                Op::Rect(r) => {
                    let [l, t, r, b] = sorted(r);
                    sc.contour
                        .extend_from_slice(&[(l, t), (r, t), (r, b), (l, b)]);
                    shape = Some((true, (r - l).min(b - t) / 2.0));
                }
                Op::RoundRect(r, rx, ry) => {
                    let [l, t, r, b] = sorted(r);
                    tess::round_rect(&mut sc.contour, l, t, r, b, rx, ry, tol);
                    shape = Some((true, (r - l).min(b - t) / 2.0));
                }
                Op::Oval(r) => {
                    let [l, t, r, b] = sorted(r);
                    let (rx, ry) = ((r - l) / 2.0, (b - t) / 2.0);
                    tess::oval(&mut sc.contour, l + rx, t + ry, rx, ry, tol);
                    shape = Some((true, rx.min(ry)));
                }
                Op::Arc {
                    rect,
                    start,
                    sweep,
                    center,
                } => {
                    let [l, t, r, b] = sorted(rect);
                    let (rx, ry) = ((r - l) / 2.0, (b - t) / 2.0);
                    let (cx, cy) = (l + rx, t + ry);
                    let rad = core::f32::consts::PI / 180.0;
                    if sweep.abs() >= 360.0 {
                        tess::oval(&mut sc.contour, cx, cy, rx, ry, tol);
                        shape = Some((true, rx.min(ry)));
                    } else if sweep != 0.0 {
                        if center {
                            sc.contour.push((cx, cy));
                        }
                        let (a0, sw) = (start * rad, sweep * rad);
                        tess::arc(&mut sc.contour, cx, cy, rx, ry, a0, sw, tol);
                        // without its centre, filled as a chord, stroked open
                        shape = Some((center, 0.0));
                    }
                }
                Op::Line(p) => {
                    sc.contour.extend_from_slice(&[(p[0], p[1]), (p[2], p[3])]);
                    line = true;
                }
                Op::Path { even_odd, words } => {
                    if !st.clip.is_empty() && st.inv.is_some() {
                        draw_path(sc, &rs, even_odd, words, &mut g);
                    }
                }
                Op::ClipPath { even_odd, words } => {
                    // what is under it: up to the RESTORE of what was
                    // saved before it (one saved by this list), else the
                    // range's end; played as one picture, then on after
                    let start = ops.at;
                    let end = self.clip_end(start, to, sc.stack.len() > base);
                    if depth < NODE_DEPTH
                        && let Some((image, r)) =
                            clip_layer(self, root, &st, even_odd, words, (start, end), depth, sc)
                    {
                        // (through `g`: a turned clip cuts it there)
                        let r = r.moved(-ox, -oy);
                        g(Draw::Image {
                            image: &image,
                            x: r.x0,
                            y: r.y0,
                            w: r.x1 - r.x0,
                            h: r.y1 - r.y0,
                            alpha: 255,
                            clip: r,
                        });
                    }
                    ops.at = end;
                }
            }
            if (shape.is_none() && !line) || rs.inv.is_none() || rs.clip.is_empty() {
                continue;
            }
            sc.mesh.clear();
            let paint = st.paint;
            // half the stroke's width in the shape's units (a hairline:
            // a pixel's)
            let hw = if paint.width > 0.0 {
                paint.width / 2.0
            } else {
                0.5 / st.m.mean_scale().max(1e-6)
            };
            match shape {
                None => stroke_shape(sc, &rs, false, &mut g),
                Some((closed, thick)) => match paint.style {
                    Style::Fill => {
                        if !fill_small(sc, &rs, false, &mut g) {
                            fill_shape(sc, &rs.m, false);
                        }
                    }
                    // a stroke that leaves no hole, a fill with its
                    // stroke: the outline moved out, filled (each pixel
                    // once)
                    Style::Stroke | Style::FillAndStroke
                        if closed && (paint.style == Style::FillAndStroke || hw >= thick) =>
                    {
                        sc.mesh.tol = tol;
                        sc.mesh.grow(&sc.contour, hw, paint.join, &mut sc.grown);
                        sc.mesh.tol = tess::TOLERANCE;
                        if !fill_small(sc, &rs, true, &mut g) {
                            fill_shape(sc, &rs.m, true);
                        }
                    }
                    Style::Stroke => stroke_shape(sc, &rs, closed, &mut g),
                    Style::FillAndStroke => {
                        fill_shape(sc, &rs.m, false);
                        stroke_shape(sc, &rs, false, &mut g);
                    }
                },
            }
            emit_mesh(sc, &rs, &mut g);
        }
    }
}

/// What [`List::render`] keeps track of.
#[derive(Clone, Copy)]
struct State<'a> {
    clip: IRect,
    /// the sides of the turned rectangles among the clips (`clip` is the
    /// box around them)
    turned: Turned,
    paint: Paint,
    shader: Option<Gradient<'a>>,
    m: Matrix,
    /// from pixels back; None: the matrix flattens everything onto a
    /// line, nothing shows
    inv: Option<Matrix>,
    /// of the nodes it is in: times every color's
    alpha: u8,
}

impl<'a> State<'a> {
    /// The state without the whole pixels of the matrix's translation,
    /// and those pixels: what is drawn in it is moved by them after.
    fn placed(&self) -> (State<'a>, i32, i32) {
        let (ox, oy) = self.m.whole();
        if (ox, oy) == (0, 0) {
            return (*self, 0, 0);
        }
        let m = &self.m.0;
        let st = State {
            clip: self.clip.moved(-ox, -oy),
            m: Matrix([m[0], m[1], m[2] - ox as f32, m[3], m[4], m[5] - oy as f32]),
            inv: self
                .inv
                .map(|i| i.concat(&Matrix::translate(ox as f32, oy as f32))),
            ..*self
        };
        (st, ox, oy)
    }
}

/// A gradient baked: its stops' address, the paint's alpha and the matrix
/// (inverted) it was baked for.
type BakedFor = (usize, u8, Matrix, Baked);

/// left, top, right, bottom around `pts`.
fn bounds(pts: impl Iterator<Item = tess::P>) -> [f32; 4] {
    let mut b = [f32::MAX, f32::MAX, f32::MIN, f32::MIN];
    for p in pts {
        b = [b[0].min(p.0), b[1].min(p.1), b[2].max(p.0), b[3].max(p.1)];
    }
    b
}

/// The pixels a box (left, top, right, bottom) touches.
fn pixels(b: [f32; 4]) -> IRect {
    let c = |v: f32| v.clamp(i32::MIN as f32, i32::MAX as f32) as i64;
    IRect::of(
        c(floorf(b[0])),
        c(floorf(b[1])),
        c(libm::ceilf(b[2])),
        c(libm::ceilf(b[3])),
    )
}

/// What the paint fills with: its color, or its gradient (baked into
/// `baked` unless it is already); None if that draws nothing.
fn fill_of<'s>(st: &State, baked: &'s mut Option<BakedFor>) -> Option<Fill<'s>> {
    match &st.shader {
        Some(g) => {
            let inv = st.inv?;
            let key = (
                g.stops.as_ptr() as usize,
                alpha(fade(st.paint.color, st.alpha)),
            );
            if key.1 == 0 {
                return None;
            }
            if baked
                .as_ref()
                .is_none_or(|b| (b.0, b.1) != key || b.2 != inv)
            {
                *baked = Some((key.0, key.1, inv, Baked::new(g, key.1, &inv)));
            }
            baked.as_ref().map(|b| Fill::Gradient(&b.3))
        }
        None if alpha(fade(st.paint.color, st.alpha)) == 0 => None,
        None => Some(Fill::Solid(fade(st.paint.color, st.alpha))),
    }
}

/// The nodes `list` draws (in `root`'s table), each followed by those
/// under it, into `out`.
fn nodes_under(root: &List, list: &List, depth: usize, out: &mut Vec<Node>) {
    if depth >= NODE_DEPTH {
        return;
    }
    for op in list.ops() {
        if let Op::Node(id) = op
            && let Some(n) = root.nodes.get(&id)
        {
            out.push(n.clone());
            nodes_under(root, &n.list, depth + 1, out);
        }
    }
}

/// What a layer (node `n`, reached at `depth`) is made of: the node
/// itself (wherever it is and however it is drawn) and the nodes under it.
fn layer_of(root: &List, n: &Node, depth: usize) -> Vec<Node> {
    let mut own = Node::new(n.list.clone(), 0, 0, n.width, n.height, false);
    own.layer = true;
    let mut of = alloc::vec![own];
    nodes_under(root, &n.list, depth + 1, &mut of);
    of
}

/// The layer nodes `list` (at `depth`) reaches, not under another layer,
/// as [`List::run`] would take them, into `out`.
fn layers_under(root: &List, list: &List, depth: usize, out: &mut Vec<PlayLayer>) {
    if depth >= NODE_DEPTH {
        return;
    }
    let mut ops = list.ops();
    // (saved by this list, not restored)
    let mut saves = 0usize;
    while let Some(op) = ops.next() {
        match op {
            Op::Save => saves += 1,
            Op::Restore => saves = saves.saturating_sub(1),
            // (what it cuts is in its picture)
            Op::ClipPath { .. } => ops.at = list.clip_end(ops.at, list.words.len(), saves > 0),
            _ => {}
        }
        if let Op::Node(id) = op
            && let Some(n) = root.nodes.get(&id)
        {
            if n.layer {
                if (1..=LAYER_MAX).contains(&n.width) && (1..=LAYER_MAX).contains(&n.height) {
                    out.push(PlayLayer {
                        id,
                        width: n.width,
                        height: n.height,
                        depth,
                    });
                }
            } else {
                layers_under(root, &n.list, depth + 1, out);
            }
        }
    }
}

/// Layer `id`'s picture (node `n`): the kept one while nothing it is made
/// of changed, else its list played into an image of its box. Played
/// over black and over white (the software player blends over opaque
/// pixels): where they differ, what was drawn lets the background through,
/// which gives each pixel's alpha.
fn layer(root: &List, id: u32, n: &Node, depth: usize, sc: &mut Scratch) -> Option<Arc<Image>> {
    let of = layer_of(root, n, depth);
    let frame = sc.frame;
    let elsewhere = sc.elsewhere;
    let (w, h) = (n.width as usize, n.height as usize);
    if let Some(l) = sc.layers.get_mut(&id)
        && l.of.len() == of.len()
        && l.of.iter().zip(&of).all(|(a, b)| a.same(b))
        && (elsewhere || !l.image.is_elsewhere())
    {
        l.used = frame;
        let image = l.image.clone();
        sc.picture_px = sc.picture_px.saturating_add(w * h);
        return Some(image);
    }
    if !sc.picture(w * h) {
        return None;
    }
    let mut black = alloc::vec![0u32; w * h];
    let mut white = alloc::vec![0x00ff_ffffu32; w * h];
    {
        let mut sb = Surface::new(&mut black, w, h, w).unwrap();
        let mut sw = Surface::new(&mut white, w, h, w).unwrap();
        let st = State {
            clip: IRect {
                x0: 0,
                y0: 0,
                x1: n.width,
                y1: n.height,
            },
            turned: Turned::default(),
            paint: Paint::default(),
            shader: None,
            m: Matrix::IDENTITY,
            inv: Some(Matrix::IDENTITY),
            alpha: 255,
        };
        let none = |_| None;
        let mut both = |d: Draw<'_>| {
            draw_soft(&mut sb, d, &none);
            draw_soft(&mut sw, d, &none);
        };
        let saved = sc.stack.len();
        let baked = sc.baked.take();
        sc.pictures += 1;
        n.list.run(
            root,
            st,
            depth + 1,
            sc,
            &mut both as &mut dyn FnMut(Draw<'_>),
        );
        sc.pictures -= 1;
        sc.cache.store();
        sc.stack.truncate(saved);
        sc.baked = baked;
    }
    let pixels = unblend(&black, &white, None);
    let image = Arc::new(Image::new(n.width as u32, n.height as u32, pixels));
    sc.layers.insert(
        id,
        Layer {
            of,
            image: image.clone(),
            used: frame,
        },
    );
    Some(image)
}

/// Pixels played over black and over white (opaque) as straight ARGB:
/// where they differ, what was drawn lets the background through, which
/// gives each pixel's alpha; times `cov`'s (0..=255) if given.
fn unblend(black: &[u32], white: &[u32], cov: Option<&[u8]>) -> Vec<u32> {
    // x / 255 rounded, x <= 255 * 255 (the A9 has no division)
    let by255 = |x: u32| (x + 128 + ((x + 128) >> 8)) >> 8;
    black
        .iter()
        .zip(white)
        .enumerate()
        .map(|(i, (&b, &wh))| {
            let k = cov.map_or(255, |c| c[i] as u32);
            if k == 0 {
                return 0;
            }
            let ch = |p: u32, k: u32| (p >> k) & 255;
            // the background through: white less black, of green
            let a = 255 - (ch(wh, 8) as i32 - ch(b, 8) as i32).clamp(0, 255) as u32;
            if a == 0 {
                return 0;
            }
            // over black: each channel times alpha; back to straight
            let rgb = if a == 255 {
                b & 0x00ff_ffff
            } else {
                let un = |k: u32| ((ch(b, k) * 255 + a / 2) / a).min(255);
                un(16) << 16 | un(8) << 8 | un(0)
            };
            let a = if k == 255 { a } else { by255(a * k) };
            if a == 0 {
                return 0;
            }
            a << 24 | rgb
        })
        .collect()
}

/// A CLIP_PATH's picture (`st` the state at it): the ops in words
/// `range` of `list` played in software into the box of the path's
/// inside (in the clip), its alpha times the path's coverage there (a
/// turned clip cuts the picture where it is drawn); the kept one while they, the state and what they draw
/// are the same. None: nothing shows.
#[allow(clippy::too_many_arguments)]
fn clip_layer<'a>(
    list: &'a List,
    root: &'a List,
    st: &State<'a>,
    even_odd: bool,
    words: &[u32],
    range: (usize, usize),
    depth: usize,
    sc: &mut Scratch,
) -> Option<(Arc<Image>, IRect)> {
    if st.clip.is_empty() || st.inv.is_none() || range.0 >= range.1 {
        return None;
    }
    // what it is of: its ops, the path, the state, the nodes and images
    let mut hash = Hash::new(0x636c_6970);
    hash.words(&list.words[range.0..range.1]);
    hash.word(even_odd as u32);
    hash.words(words);
    hash.floats(&st.m.0);
    hash.words(&[
        st.clip.x0 as u32,
        st.clip.y0 as u32,
        st.clip.x1 as u32,
        st.clip.y1 as u32,
    ]);
    hash.word(st.alpha as u32);
    hash.words(&[st.paint.color, st.paint.flags()]);
    hash.floats(&[st.paint.width]);
    if let Some(g) = &st.shader {
        hash.floats(&[g.x0, g.y0, g.x1, g.y1]);
        hash.words(g.stops);
    }
    let mut of = Vec::new();
    let mut images = Vec::new();
    let ops = Ops {
        list,
        at: range.0,
        end: range.1,
    };
    for op in ops {
        match op {
            Op::Node(id) => {
                if let Some(n) = root.nodes.get(&id) {
                    of.push(n.clone());
                    nodes_under(root, &n.list, depth + 1, &mut of);
                }
            }
            Op::Image { image, .. } => images.push(image.clone()),
            _ => {}
        }
    }
    let key = hash.get();
    let frame = sc.frame;
    let elsewhere = sc.elsewhere;
    if let Some(l) = sc.clips.get_mut(&key)
        && l.of.len() == of.len()
        && l.of.iter().zip(&of).all(|(a, b)| a.same(b))
        && l.images.len() == images.len()
        && l.images.iter().zip(&images).all(|(a, b)| Arc::ptr_eq(a, b))
        && (elsewhere || !l.image.is_elsewhere())
    {
        l.used = frame;
        let (image, rect) = (l.image.clone(), l.rect);
        sc.picture_px = sc.picture_px.saturating_add(image.pixels().len());
        return Some((image, rect));
    }
    // the path's coverage in the clip
    flatten(words, &st.m, mask::TOLERANCE, &mut sc.dev, &mut sc.ranges);
    let fills: Vec<&[tess::P]> = sc
        .ranges
        .iter()
        .map(|&(a, b, _)| &sc.dev[a..b])
        .filter(|c| c.len() >= 3)
        .collect();
    let rect = cover(
        &fills,
        st.clip,
        even_odd,
        &mut sc.acc,
        &mut sc.mask,
        &mut sc.work,
    )?;
    if !sc.picture((rect.x1 - rect.x0) as usize * (rect.y1 - rect.y0) as usize) {
        return None;
    }
    if sc.dry {
        // for the player to play
        let mut ops = List::new();
        ops.words = list.words[range.0..range.1].to_vec();
        ops.images = list.images.clone();
        ops.clip_paths = list.clip_paths;
        sc.to_play.push(PlayClip {
            key,
            rect,
            cov: sc.mask.clone(),
            ops,
            m: st.m,
            paint: st.paint,
            shader: st
                .shader
                .as_ref()
                .map(|g| ([g.x0, g.y0, g.x1, g.y1], g.stops.to_vec())),
            alpha: st.alpha,
            depth,
            of,
            images,
        });
        return None;
    }
    let cov = core::mem::take(&mut sc.mask);
    let (w, h) = ((rect.x1 - rect.x0) as usize, (rect.y1 - rect.y0) as usize);
    let mut black = alloc::vec![0u32; w * h];
    let mut white = alloc::vec![0x00ff_ffffu32; w * h];
    {
        let mut sb = Surface::new(&mut black, w, h, w).unwrap();
        let mut sw = Surface::new(&mut white, w, h, w).unwrap();
        let none = |_| None;
        let mut both = |d: Draw<'_>| {
            let d = d.moved(-rect.x0, -rect.y0);
            draw_soft(&mut sb, d, &none);
            draw_soft(&mut sw, d, &none);
        };
        let inner = State {
            clip: rect,
            turned: Turned::default(),
            ..*st
        };
        let saved = sc.stack.len();
        let baked = sc.baked.take();
        sc.pictures += 1;
        list.run_range(
            root,
            inner,
            depth + 1,
            sc,
            &mut both as &mut dyn FnMut(Draw<'_>),
            range.0,
            range.1,
        );
        sc.pictures -= 1;
        sc.cache.store();
        sc.stack.truncate(saved);
        sc.baked = baked;
    }
    let image = Arc::new(Image::new(
        w as u32,
        h as u32,
        unblend(&black, &white, Some(&cov)),
    ));
    sc.mask = cov;
    sc.clips.insert(
        key,
        ClipLayer {
            of,
            images,
            image: image.clone(),
            rect,
            used: frame,
        },
    );
    Some((image, rect))
}

/// A layer's picture over its box, under the node's state `st` (as an
/// IMAGE op at (0, 0) draws it).
fn draw_layer<F: FnMut(Draw<'_>) + ?Sized>(
    sc: &mut Scratch,
    st: &State,
    image: &Arc<Image>,
    w: i32,
    h: i32,
    f: &mut F,
) {
    let (rs, ox, oy) = st.placed();
    let mut g = |d: Draw<'_>| st.turned.draw(d.moved(ox, oy), &mut *f);
    if rs.m.is_identity() {
        g(Draw::Image {
            image,
            x: 0,
            y: 0,
            w,
            h,
            alpha: rs.alpha,
            clip: rs.clip,
        });
    } else if let Some(inv) = &rs.inv {
        image_under(sc, &rs, inv, Pixels::Image(image), [0, 0, w, h], &mut g);
    }
}

/// `sc.mesh`'s triangles (pixels) cut to the clip into `sc.clipped`:
/// whether any are left.
fn clip_mesh(sc: &mut Scratch, clip: IRect) -> bool {
    sc.clipped.clear();
    if clip.is_empty() {
        return false;
    }
    tess::clip(
        &sc.mesh.tris,
        clip.x0 as f32,
        clip.y0 as f32,
        clip.x1 as f32,
        clip.y1 as f32,
        &mut sc.clipped,
    );
    !sc.clipped.is_empty()
}

/// `sc.mesh`'s triangles drawn with the paint inside the clip (kept as
/// they are, before the clip cuts them).
fn emit_mesh(sc: &mut Scratch, st: &State, f: &mut impl FnMut(Draw<'_>)) {
    if sc.mesh.tris.is_empty() || st.clip.is_empty() {
        return;
    }
    sc.work += sc.mesh.tris.len() as u64 / 3;
    let b = bounds(sc.mesh.tris.iter().map(|v| (v.x, v.y)));
    let inside = sc
        .mesh
        .inside
        .map_or(IRect::default(), |[x0, y0, x1, y1]| IRect {
            x0,
            y0,
            x1,
            y1,
        });
    let id = sc.cache.tris(&sc.mesh.tris, b, inside);
    if let Some(fill) = fill_of(st, &mut sc.baked) {
        emit_tris(
            &sc.mesh.tris,
            b,
            id,
            inside,
            st.clip,
            &mut sc.clipped,
            fill,
            f,
        );
    }
}

/// `tris` (inside the box `b`; kept as `id`, or 0; covering `inside`
/// whole) filled with `fill` inside `clip`: as they are when the clip
/// leaves them whole, else cut to it into `clipped` (and no longer the
/// kept ones).
#[allow(clippy::too_many_arguments)]
fn emit_tris(
    tris: &[Vtx],
    b: [f32; 4],
    id: u64,
    inside: IRect,
    clip: IRect,
    clipped: &mut Vec<Vtx>,
    fill: Fill<'_>,
    f: &mut impl FnMut(Draw<'_>),
) {
    let (x0, y0) = (clip.x0 as f32, clip.y0 as f32);
    let (x1, y1) = (clip.x1 as f32, clip.y1 as f32);
    if cache::whole(b, clip) {
        f(Draw::Tris {
            tris,
            fill,
            id,
            inside,
            dx: 0,
            dy: 0,
        });
        return;
    }
    clipped.clear();
    tess::clip(tris, x0, y0, x1, y1, clipped);
    if !clipped.is_empty() {
        f(Draw::Tris {
            tris: clipped,
            fill,
            id: 0,
            inside: inside.meet(clip),
            dx: 0,
            dy: 0,
        });
    }
}

/// The inside of `sc.contour` (or `sc.grown`), convex, moved to pixels by
/// `m`: more triangles in `sc.mesh`.
fn fill_shape(sc: &mut Scratch, m: &Matrix, grown: bool) {
    let src = if grown { &sc.grown } else { &sc.contour };
    sc.dev.clear();
    sc.dev.extend(src.iter().map(|p| m.apply(*p)));
    sc.mesh.fill_convex(&sc.dev);
}

/// The most pixels a side of a shape filled as coverage may have
/// ([`fill_small`]).
pub const SMALL: f32 = 64.0;

/// A small shape (`sc.contour`, or `sc.grown`, moved to pixels: no more
/// than [`SMALL`] pixels a side) in a plain colour, filled as its exact
/// coverage, a [`Draw::Mask`], instead of triangles: a player draws it
/// as one rectangle of texels (a glyph's way), where its triangles would
/// be dozens (a round shape's fringe). Whether it was.
fn fill_small(sc: &mut Scratch, st: &State, grown: bool, f: &mut impl FnMut(Draw<'_>)) -> bool {
    if st.shader.is_some() {
        return false;
    }
    let src = if grown { &sc.grown } else { &sc.contour };
    if src.len() < 3 {
        return false;
    }
    sc.dev.clear();
    sc.dev.extend(src.iter().map(|p| st.m.apply(*p)));
    let [l, t, r, b] = bounds(sc.dev.iter().copied());
    if !(r - l <= SMALL && b - t <= SMALL) {
        return false;
    }
    let contour: [&[tess::P]; 1] = [&sc.dev];
    if let Some(rect) = cover(
        &contour,
        st.clip,
        false,
        &mut sc.acc,
        &mut sc.mask,
        &mut sc.work,
    ) {
        let id = sc.cache.mask(rect, &sc.mask);
        if let Some(fill) = fill_of(st, &mut sc.baked) {
            f(Draw::Mask {
                rect,
                cov: &sc.mask,
                fill,
                id,
                dx: 0,
                dy: 0,
            });
        }
    } else {
        sc.cache.cut_away();
    }
    true
}

/// The width in pixels of the paint's stroke when it can be worked out
/// on the pixels: a hairline (a pixel whatever the matrix), or under a
/// matrix that keeps shapes. None: one that bends them (the stroke is
/// wider one way than the other).
fn stroke_width(st: &State) -> Option<f32> {
    if st.paint.width <= 0.0 {
        return Some(1.0);
    }
    st.m.uniform().map(|s| st.paint.width * s)
}

/// The stroke along `sc.dev`'s `sc.ranges` (pixels), `width` wide: more
/// triangles in `sc.mesh`.
fn stroke_device(sc: &mut Scratch, st: &State, width: f32) {
    for &(a, b, closed) in &sc.ranges {
        sc.mesh
            .stroke(&sc.dev[a..b], width, closed, st.paint.cap, st.paint.join);
    }
}

/// The stroke along `sc.contour`'s `sc.ranges` (the shape's coordinates)
/// under a matrix that bends shapes: its exact outline there, moved to
/// pixels, drawn as coverage ([`mask`]).
/// How much a bent stroke is magnified, for its tolerance in its own
/// coordinates: at most 1024 (past that its joins would be finer than
/// anyone sees, and cost without bound).
fn bend(m: &Matrix) -> f32 {
    m.stretch().clamp(1e-6, 1024.0)
}

fn stroke_bent(sc: &mut Scratch, st: &State, f: &mut impl FnMut(Draw<'_>)) {
    let p = &st.paint;
    sc.mesh.clear();
    sc.mesh.fringe = 0.0;
    sc.mesh.tol = tess::TOLERANCE / bend(&st.m);
    for &(a, b, closed) in &sc.ranges {
        sc.mesh
            .stroke(&sc.contour[a..b], p.width, closed, p.cap, p.join);
    }
    (sc.mesh.fringe, sc.mesh.tol) = (tess::FRINGE, tess::TOLERANCE);
    cover_mesh(sc, st, &st.m, f);
}

/// `sc.mesh`'s triangles (no fringe) moved to pixels by `m`, filled as
/// coverage: a [`Draw::Mask`].
fn cover_mesh(sc: &mut Scratch, st: &State, m: &Matrix, f: &mut impl FnMut(Draw<'_>)) {
    // each triangle the same way round: where they overlap, the non-zero
    // rule still gives one layer
    sc.dev.clear();
    for t in sc.mesh.tris.chunks_exact(3) {
        let [a, b, c] = [t[0], t[1], t[2]].map(|v| m.apply((v.x, v.y)));
        let area = (b.0 - a.0) * (c.1 - a.1) - (c.0 - a.0) * (b.1 - a.1);
        if area > 0.0 {
            sc.dev.extend_from_slice(&[a, b, c]);
        } else if area < 0.0 {
            sc.dev.extend_from_slice(&[a, c, b]);
        }
    }
    sc.mesh.clear();
    let tris: Vec<&[tess::P]> = sc.dev.chunks_exact(3).collect();
    if let Some(rect) = cover(
        &tris,
        st.clip,
        false,
        &mut sc.acc,
        &mut sc.mask,
        &mut sc.work,
    ) {
        let id = sc.cache.mask(rect, &sc.mask);
        if let Some(fill) = fill_of(st, &mut sc.baked) {
            f(Draw::Mask {
                rect,
                cov: &sc.mask,
                fill,
                id,
                dx: 0,
                dy: 0,
            });
        }
    } else {
        sc.cache.cut_away();
    }
}

/// The paint's stroke along `sc.contour` (one outline, closed or not).
fn stroke_shape(sc: &mut Scratch, st: &State, closed: bool, f: &mut impl FnMut(Draw<'_>)) {
    sc.ranges.clear();
    sc.ranges.push((0, sc.contour.len(), closed));
    match stroke_width(st) {
        Some(width) => {
            sc.dev.clear();
            sc.dev.extend(sc.contour.iter().map(|p| st.m.apply(*p)));
            let [l, t, r, b] = bounds(sc.dev.iter().copied());
            if st.shader.is_none() && r - l + width <= SMALL && b - t + width <= SMALL {
                // small (a box's outline, a ring): its coverage, as
                // `fill_small`'s (what there is so far, a fill, first)
                emit_mesh(sc, st, f);
                sc.mesh.clear();
                sc.mesh.fringe = 0.0;
                stroke_device(sc, st, width);
                sc.mesh.fringe = tess::FRINGE;
                cover_mesh(sc, st, &Matrix::IDENTITY, f);
                return;
            }
            stroke_device(sc, st, width);
        }
        None => {
            // what there is so far (a fill) first
            emit_mesh(sc, st, f);
            stroke_bent(sc, st, f);
        }
    }
}

/// The contours' coverage over their box in `clip` into `out` (the box:
/// None if nothing of it is in the clip).
fn cover(
    contours: &[&[tess::P]],
    clip: IRect,
    even_odd: bool,
    acc: &mut Vec<f32>,
    out: &mut Vec<u8>,
    work: &mut u64,
) -> Option<IRect> {
    if contours.is_empty() {
        return None;
    }
    let r = pixels(bounds(contours.iter().flat_map(|c| c.iter().copied()))).meet(clip);
    if r.is_empty() {
        return None;
    }
    let points: usize = contours.iter().map(|c| c.len()).sum();
    // (each edge is worked out on the rows it crosses: at most all of them)
    let rows = (r.y1 - r.y0) as u64;
    *work += (r.x1 - r.x0) as u64 * rows + points as u64 * rows.min(64);
    mask::coverage(contours, r, even_odd, acc, out);
    Some(r)
}

/// Text under a matrix: upright and scaled one way, text of the size it
/// comes to; else its glyphs (of that size) resampled through the matrix
/// into coverage.
#[allow(clippy::too_many_arguments)]
fn text_under(
    sc: &mut Scratch,
    st: &State,
    x: i32,
    y: i32,
    px: i32,
    color: u32,
    text: &str,
    f: &mut impl FnMut(Draw<'_>),
) {
    let m = &st.m.0;
    let size = floorf(px as f32 * st.m.mean_scale() + 0.5);
    if px <= 0 || !(1.0..=4096.0).contains(&size) {
        return;
    }
    let at = st.m.apply((x as f32, y as f32));
    let whole = |v: f32| floorf(v + 0.5).clamp(i32::MIN as f32, i32::MAX as f32) as i32;
    if st.m.upright() && m[0] > 0.0 && (m[0] - m[4]).abs() <= 1e-5 * m[0] {
        // (glyphs: the player's)
        sc.cache.spoil();
        f(Draw::Text {
            x: whole(at.0),
            y: whole(at.1),
            px: size as i32,
            color,
            text,
            clip: st.clip,
        });
        return;
    }
    // a glyph's place (from the baseline's start, at `size`) to pixels
    let k = px as f32 / size;
    let g = Matrix([m[0] * k, m[1] * k, at.0, m[3] * k, m[4] * k, at.1]);
    if g.invert().is_none() {
        return;
    }
    // (glyphs: the player's)
    sc.cache.spoil();
    f(Draw::Glyphs {
        m: g,
        size: size as i32,
        color,
        text,
        clip: st.clip,
        dx: 0,
        dy: 0,
    });
}

/// The coverage of text drawn by the glyphs' matrix `g` (a glyph's place
/// at `size`, from the baseline's start, to pixels), each pixel what the
/// bitmaps give its centre (bilinear), into `cov` over the pixels it
/// returns (inside `clip`).
pub(crate) fn glyph_coverage(
    g: &Matrix,
    size: i32,
    text: &str,
    clip: IRect,
    cov: &mut Vec<u8>,
) -> Option<IRect> {
    let back = g.invert()?;
    // a glyph's bitmap and half a texel around it (what its samples reach)
    let frame = |gl: &ferrite_text::Glyph, pen: i32| {
        let (l, t) = ((pen + gl.left as i32) as f32, -(gl.top as f32));
        let (r, b) = (l + gl.width as f32, t + gl.rows as f32);
        let b = [l - 0.5, t - 0.5, r + 0.5, b + 0.5];
        pixels(bounds(
            [(b[0], b[1]), (b[2], b[1]), (b[2], b[3]), (b[0], b[3])]
                .iter()
                .map(|p| g.apply(*p)),
        ))
    };
    ferrite_text::with(|e| {
        let mut all: Option<IRect> = None;
        e.layout(text, size, |_, gl, pen| {
            if gl.width > 0 && gl.rows > 0 {
                let r = frame(gl, pen);
                all = Some(all.map_or(r, |a| a.join(r)));
            }
        });
        let all = all?.meet(clip);
        if all.is_empty() {
            return None;
        }
        let w = (all.x1 - all.x0) as usize;
        cov.clear();
        cov.resize(w * (all.y1 - all.y0) as usize, 0);
        e.layout(text, size, |_, gl, pen| {
            if gl.width == 0 || gl.rows == 0 {
                return;
            }
            let r = frame(gl, pen).meet(all);
            let (gw, gh) = (gl.width as i32, gl.rows as i32);
            // texel (i, j)'s centre at (i, j) here
            let (ox, oy) = ((pen + gl.left as i32) as f32 + 0.5, 0.5 - gl.top as f32);
            let texel = |i: i32, j: i32| -> u32 {
                if i < 0 || j < 0 || i >= gw || j >= gh {
                    0
                } else {
                    gl.coverage[(j * gw + i) as usize] as u32
                }
            };
            // a pixel to the right: this much further in the bitmap
            let (du, dv) = (back.0[0], back.0[3]);
            let fixed = |v: f32| floorf(v * 65536.0 + 0.5) as i32;
            let (duf, dvf) = (fixed(du), fixed(dv));
            for py in r.y0..r.y1 {
                let (u0, v0) = back.apply((r.x0 as f32 + 0.5, py as f32 + 0.5));
                let (u0, v0) = (u0 - ox, v0 - oy);
                // the row's pixels whose samples reach the bitmap:
                // -1 < u < its width, -1 < v < its height
                let (mut a, mut b) = (0.0f32, (r.x1 - r.x0 - 1) as f32);
                for (s0, ds, hi) in [(u0, du, gw as f32), (v0, dv, gh as f32)] {
                    if ds.abs() < 1e-9 {
                        if s0 <= -1.0 || s0 >= hi {
                            b = -1.0;
                        }
                    } else {
                        let (t0, t1) = ((-1.0 - s0) / ds, (hi - s0) / ds);
                        a = a.max(t0.min(t1));
                        b = b.min(t0.max(t1));
                    }
                }
                let (i0, i1) = (libm::ceilf(a) as i32, floorf(b) as i32);
                if i0 > i1 {
                    continue;
                }
                // 16.16 from the first of them on (inside the bitmap:
                // within an i32)
                let (mut uf, mut vf) = (fixed(u0 + du * i0 as f32), fixed(v0 + dv * i0 as f32));
                let row = (py - all.y0) as usize * w + (r.x0 - all.x0) as usize;
                for at in &mut cov[row + i0 as usize..=row + i1 as usize] {
                    let (i, j) = (uf >> 16, vf >> 16);
                    let (fu, fv) = ((uf >> 8 & 255) as u32, (vf >> 8 & 255) as u32);
                    let [t00, t10, t01, t11] = if i >= 0 && j >= 0 && i + 1 < gw && j + 1 < gh {
                        let k = (j * gw + i) as usize;
                        let c = &gl.coverage;
                        [c[k], c[k + 1], c[k + gw as usize], c[k + gw as usize + 1]].map(u32::from)
                    } else {
                        [
                            texel(i, j),
                            texel(i + 1, j),
                            texel(i, j + 1),
                            texel(i + 1, j + 1),
                        ]
                    };
                    let top = t00 * (256 - fu) + t10 * fu;
                    let bottom = t01 * (256 - fu) + t11 * fu;
                    let c = ((top * (256 - fv) + bottom * fv + 32768) >> 16) as u8;
                    *at = (*at).max(c);
                    uf = uf.wrapping_add(duf);
                    vf = vf.wrapping_add(dvf);
                }
            }
        });
        Some(all)
    })
}

/// What an IMAGE or a SURFACE op draws over its box.
#[derive(Clone, Copy)]
enum Pixels<'a> {
    Image(&'a Arc<Image>),
    Surface(u32),
}

/// An image (a surface's picture) under a matrix: still on whole pixels
/// and upright, an image there; else its rectangle as a shape filled with
/// it.
fn image_under(
    sc: &mut Scratch,
    st: &State,
    inv: &Matrix,
    image: Pixels<'_>,
    [x, y, w, h]: [i32; 4],
    f: &mut impl FnMut(Draw<'_>),
) {
    let m = &st.m.0;
    let (l, t) = (x as f32, y as f32);
    let (r, b) = (l + w as f32, t + h as f32);
    let (p0, p1) = (st.m.apply((l, t)), st.m.apply((r, b)));
    let whole = |v: f32| (v - floorf(v + 0.5)).abs() < 1e-3 && v.abs() < 1e9;
    if st.m.upright()
        && m[0] > 0.0
        && m[4] > 0.0
        && [p0.0, p0.1, p1.0, p1.1].iter().all(|v| whole(*v))
    {
        let n = |v: f32| floorf(v + 0.5) as i32;
        let (w, h) = (n(p1.0) - n(p0.0), n(p1.1) - n(p0.1));
        if w > 0 && h > 0 {
            let (x, y, alpha, clip) = (n(p0.0), n(p0.1), st.alpha, st.clip);
            f(match image {
                Pixels::Image(image) => Draw::Image {
                    image,
                    x,
                    y,
                    w,
                    h,
                    alpha,
                    clip,
                },
                Pixels::Surface(id) => Draw::Surface {
                    id,
                    x,
                    y,
                    w,
                    h,
                    alpha,
                    clip,
                },
            });
        }
        return;
    }
    sc.contour.clear();
    sc.contour
        .extend_from_slice(&[(l, t), (r, t), (r, b), (l, b)]);
    sc.mesh.clear();
    fill_shape(sc, &st.m, false);
    // a pixel back to the rectangle, then to the image's pixels (a
    // surface's: to the rectangle as a unit square, the player knows its
    // picture's size)
    let (iw, ih) = match image {
        Pixels::Image(image) => (image.width() as f32, image.height() as f32),
        Pixels::Surface(_) => (1.0, 1.0),
    };
    let to_image = Matrix::scale(iw / w as f32, ih / h as f32)
        .concat(&Matrix::translate(-l, -t))
        .concat(inv);
    if clip_mesh(sc, st.clip) {
        f(Draw::Tris {
            tris: &sc.clipped,
            fill: match image {
                Pixels::Image(image) => Fill::Image(image, to_image, st.alpha),
                Pixels::Surface(id) => Fill::Surface(id, to_image, st.alpha),
            },
            id: 0,
            inside: IRect::default(),
            dx: 0,
            dy: 0,
        });
    }
}

/// A PATH's contours through `m` into `pts`, each `ranges` entry one
/// (start, end, closed), curves as chords within `tol` of them. Lines
/// before any move start at the last point (at first (0, 0)); after a
/// close, at the closed contour's start.
fn flatten(
    words: &[u32],
    m: &Matrix,
    tol: f32,
    pts: &mut Vec<tess::P>,
    ranges: &mut Vec<(usize, usize, bool)>,
) {
    pts.clear();
    ranges.clear();
    let origin = m.apply((0.0, 0.0));
    let (mut start, mut cur, mut first) = (None::<usize>, origin, origin);
    let mut i = 0;
    while i < words.len() {
        let v = words[i];
        let Some(n) = verb::floats(v) else { break };
        let Some(c) = words.get(i + 1..i + 1 + n) else {
            break;
        };
        let p = |k: usize| m.apply((f32::from_bits(c[2 * k]), f32::from_bits(c[2 * k + 1])));
        i += 1 + n;
        if v == verb::MOVE {
            if let Some(s) = start.take() {
                ranges.push((s, pts.len(), false));
            }
            start = Some(pts.len());
            cur = p(0);
            first = cur;
            pts.push(cur);
            continue;
        }
        if v == verb::CLOSE {
            if let Some(s) = start.take() {
                ranges.push((s, pts.len(), true));
            }
            cur = first;
            continue;
        }
        if start.is_none() {
            start = Some(pts.len());
            first = cur;
            pts.push(cur);
        }
        match v {
            verb::LINE => pts.push(p(0)),
            verb::QUAD => mask::quad(pts, cur, p(0), p(1), tol),
            _ => mask::cubic(pts, cur, p(0), p(1), p(2), tol),
        }
        cur = *pts.last().unwrap_or(&cur);
    }
    if let Some(s) = start {
        ranges.push((s, pts.len(), false));
    }
}

/// Whether `c` (closed) is convex and goes round once: its turns all one
/// way, its x direction changing at most twice.
fn convex(c: &[tess::P]) -> bool {
    let n = c.len();
    if n < 3 {
        return false;
    }
    let (mut sign, mut flips, mut last_dx) = (0.0f32, 0, 0.0f32);
    for i in 0..n {
        let (a, b, d) = (c[i], c[(i + 1) % n], c[(i + 2) % n]);
        let cross = (b.0 - a.0) * (d.1 - b.1) - (b.1 - a.1) * (d.0 - b.0);
        if cross.abs() > 1e-6 {
            if sign != 0.0 && cross.signum() != sign {
                return false;
            }
            sign = cross.signum();
        }
        let dx = b.0 - a.0;
        if dx != 0.0 {
            if last_dx != 0.0 && dx.signum() != last_dx.signum() {
                flips += 1;
            }
            last_dx = dx;
        }
    }
    // the last edge's direction against the first's
    let dx0 = c
        .iter()
        .zip(c.iter().skip(1))
        .map(|(a, b)| b.0 - a.0)
        .find(|d| *d != 0.0);
    if let Some(d0) = dx0
        && last_dx != 0.0
        && d0.signum() != last_dx.signum()
    {
        flips += 1;
    }
    sign != 0.0 && flips <= 2
}

/// A PATH filled and / or stroked as the paint says: a convex contour's
/// fill as triangles, any other as coverage ([`mask`]); strokes as
/// triangles along each contour (as coverage under a matrix that bends
/// shapes). The matrix moves its points; curves are flattened on the
/// pixels.
fn draw_path(
    sc: &mut Scratch,
    st: &State,
    even_odd: bool,
    words: &[u32],
    f: &mut impl FnMut(Draw<'_>),
) {
    let paint = &st.paint;
    flatten(words, &st.m, mask::TOLERANCE, &mut sc.dev, &mut sc.ranges);
    if matches!(paint.style, Style::Fill | Style::FillAndStroke) {
        let fills: Vec<&[tess::P]> = sc
            .ranges
            .iter()
            .map(|&(a, b, _)| &sc.dev[a..b])
            .filter(|c| c.len() >= 3)
            .collect();
        let [l, t, r, b] = bounds(fills.iter().flat_map(|c| c.iter().copied()));
        let small = st.shader.is_none() && r - l <= SMALL && b - t <= SMALL;
        if fills.len() == 1 && convex(fills[0]) && !small {
            sc.mesh.clear();
            sc.mesh.fill_convex(fills[0]);
            emit_mesh(sc, st, f);
        } else if let Some(rect) = cover(
            &fills,
            st.clip,
            even_odd,
            &mut sc.acc,
            &mut sc.mask,
            &mut sc.work,
        ) {
            let id = sc.cache.mask(rect, &sc.mask);
            if let Some(fill) = fill_of(st, &mut sc.baked) {
                f(Draw::Mask {
                    rect,
                    cov: &sc.mask,
                    fill,
                    id,
                    dx: 0,
                    dy: 0,
                });
            }
        } else {
            sc.cache.cut_away();
        }
    }
    if matches!(paint.style, Style::Stroke | Style::FillAndStroke) {
        match stroke_width(st) {
            Some(width) => {
                sc.mesh.clear();
                stroke_device(sc, st, width);
                emit_mesh(sc, st, f);
            }
            None => {
                let tol = mask::TOLERANCE / bend(&st.m);
                flatten(
                    words,
                    &Matrix::IDENTITY,
                    tol,
                    &mut sc.contour,
                    &mut sc.ranges,
                );
                stroke_bent(sc, st, f);
            }
        }
    }
}

/// A linear gradient for [`List::set_gradient`]: x0, y0, x1, y1, and its
/// stops (color, position).
pub type GradientSpec<'a> = (f32, f32, f32, f32, &'a [(u32, f32)]);

/// A rectangle's corners in order (left <= right, top <= bottom).
fn sorted(r: [f32; 4]) -> [f32; 4] {
    [
        r[0].min(r[2]),
        r[1].min(r[3]),
        r[0].max(r[2]),
        r[1].max(r[3]),
    ]
}

/// Pixels x0..x1, y0..y1.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct IRect {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
}

impl IRect {
    fn of(x0: i64, y0: i64, x1: i64, y1: i64) -> IRect {
        let c = |v: i64| v.clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        IRect {
            x0: c(x0),
            y0: c(y0),
            x1: c(x1),
            y1: c(y1),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.x0 >= self.x1 || self.y0 >= self.y1
    }

    /// The same (dx, dy) further.
    pub fn moved(&self, dx: i32, dy: i32) -> IRect {
        IRect {
            x0: self.x0.saturating_add(dx),
            y0: self.y0.saturating_add(dy),
            x1: self.x1.saturating_add(dx),
            y1: self.y1.saturating_add(dy),
        }
    }

    /// Whether all of `o` is inside.
    pub fn holds(&self, o: IRect) -> bool {
        o.x0 >= self.x0 && o.y0 >= self.y0 && o.x1 <= self.x1 && o.y1 <= self.y1
    }

    pub fn meet(&self, o: IRect) -> IRect {
        IRect {
            x0: self.x0.max(o.x0),
            y0: self.y0.max(o.y0),
            x1: self.x1.min(o.x1),
            y1: self.y1.min(o.y1),
        }
    }

    /// The box around both.
    fn join(&self, o: IRect) -> IRect {
        IRect {
            x0: self.x0.min(o.x0),
            y0: self.y0.min(o.y0),
            x1: self.x1.max(o.x1),
            y1: self.y1.max(o.y1),
        }
    }
}

/// One thing to draw ([`List::render`]), clipped (or with its clip).
#[derive(Clone, Copy, Debug)]
pub enum Draw<'a> {
    /// `color` (opaque) over all of `clip`
    Clear { color: u32, clip: IRect },
    /// `color` (ARGB) over `rect`
    FillRect { rect: IRect, color: u32 },
    Text {
        x: i32,
        y: i32,
        px: i32,
        color: u32,
        text: &'a str,
        clip: IRect,
    },
    /// text under a matrix that isn't a translation and one size (turned,
    /// stretched): `m` takes a glyph's place at `size` pixels (from the
    /// baseline's start) to pixels, and the text is drawn (dx, dy) from
    /// there; each pixel what the glyphs' bitmaps give its centre
    /// (bilinear: [`glyph_coverage`]), inside `clip`
    Glyphs {
        m: Matrix,
        size: i32,
        color: u32,
        text: &'a str,
        clip: IRect,
        dx: i32,
        dy: i32,
    },
    Image {
        image: &'a Arc<Image>,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        /// times the image's own
        alpha: u8,
        clip: IRect,
    },
    /// the picture the player has under `id` (a SURFACE op), over `w` x
    /// `h` at (x, y)
    Surface {
        id: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        /// times the picture's own
        alpha: u8,
        clip: IRect,
    },
    /// a shape: triangles (three [`Vtx`] each, inside the clip)
    ///
    /// `id`: 0, or a number that stays with these triangles from frame to
    /// frame while the shape is drawn (a player may keep what it made of
    /// them).
    ///
    /// They are drawn (dx, dy) from where their coordinates say (whole
    /// pixels: where the shape is; the kept ones of a shape that moves,
    /// or is drawn in several places, are the same). The fill is in
    /// their coordinates: what it gives a vertex doesn't move with them.
    ///
    /// `inside`: pixels (in their coordinates) the triangles cover whole,
    /// at coverage 1, or none (empty): there the fill alone shows, all
    /// that was under it hidden if it is opaque (a player's damage may
    /// take a plain one there for its colour alone, wherever it is).
    Tris {
        tris: &'a [Vtx],
        fill: Fill<'a>,
        id: u64,
        inside: IRect,
        dx: i32,
        dy: i32,
    },
    /// a path's fill (a stroke, text under a matrix that bends them):
    /// `rect`'s pixels covered by `cov` (its width a row, 0..=255; inside
    /// the clip)
    ///
    /// `id`: 0, or a number that stays with this coverage from frame to
    /// frame while the shape is drawn (a player may keep what it made of
    /// it), wherever `rect` is.
    ///
    /// (dx, dy): as a [`Draw::Tris`]'s for the fill, which gives the pixel
    /// (x, y) what it has at (x - dx, y - dy).
    Mask {
        rect: IRect,
        cov: &'a [u8],
        fill: Fill<'a>,
        id: u64,
        dx: i32,
        dy: i32,
    },
}

impl<'a> Draw<'a> {
    /// The same (dx, dy) further.
    fn moved(self, dx: i32, dy: i32) -> Draw<'a> {
        if (dx, dy) == (0, 0) {
            return self;
        }
        match self {
            Draw::Clear { color, clip } => Draw::Clear {
                color,
                clip: clip.moved(dx, dy),
            },
            Draw::FillRect { rect, color } => Draw::FillRect {
                rect: rect.moved(dx, dy),
                color,
            },
            Draw::Text {
                x,
                y,
                px,
                color,
                text,
                clip,
            } => Draw::Text {
                x: x.saturating_add(dx),
                y: y.saturating_add(dy),
                px,
                color,
                text,
                clip: clip.moved(dx, dy),
            },
            Draw::Glyphs {
                m,
                size,
                color,
                text,
                clip,
                dx: x,
                dy: y,
            } => Draw::Glyphs {
                m,
                size,
                color,
                text,
                clip: clip.moved(dx, dy),
                dx: x + dx,
                dy: y + dy,
            },
            Draw::Image {
                image,
                x,
                y,
                w,
                h,
                alpha,
                clip,
            } => Draw::Image {
                image,
                x: x.saturating_add(dx),
                y: y.saturating_add(dy),
                w,
                h,
                alpha,
                clip: clip.moved(dx, dy),
            },
            Draw::Surface {
                id,
                x,
                y,
                w,
                h,
                alpha,
                clip,
            } => Draw::Surface {
                id,
                x: x.saturating_add(dx),
                y: y.saturating_add(dy),
                w,
                h,
                alpha,
                clip: clip.moved(dx, dy),
            },
            Draw::Tris {
                tris,
                fill,
                id,
                inside,
                dx: x,
                dy: y,
            } => Draw::Tris {
                tris,
                fill,
                id,
                inside,
                dx: x + dx,
                dy: y + dy,
            },
            Draw::Mask {
                rect,
                cov,
                fill,
                id,
                dx: x,
                dy: y,
            } => Draw::Mask {
                rect: rect.moved(dx, dy),
                cov,
                fill,
                id,
                dx: x + dx,
                dy: y + dy,
            },
        }
    }
}

/// What [`List::render`] works in, kept between frames.
#[derive(Default)]
pub struct Scratch {
    mesh: tess::Mesh,
    clipped: Vec<Vtx>,
    /// an outline in its own coordinates, moved out by a stroke, on the
    /// pixels
    contour: Vec<tess::P>,
    grown: Vec<tess::P>,
    dev: Vec<tess::P>,
    /// the last gradient baked
    baked: Option<BakedFor>,
    stack: Vec<(IRect, Turned, Matrix)>,
    ranges: Vec<(usize, usize, bool)>,
    acc: Vec<f32>,
    mask: Vec<u8>,
    /// what shapes rendered to, from frame to frame
    cache: Cache,
    /// the layers' pictures, by node id; the frames rendered
    layers: BTreeMap<u32, Layer>,
    /// the CLIP_PATHs' pictures, by a number of what they are of
    clips: BTreeMap<u64, ClipLayer>,
    /// the player plays the layers itself ([`List::layers_to_play`]):
    /// pictures it made ([`Image::elsewhere`]) are drawn as they are kept
    elsewhere: bool,
    /// a run that only follows the state, for the CLIP_PATHs whose
    /// pictures the player is to play ([`List::clips_to_play`]), into
    /// `to_play`
    dry: bool,
    to_play: Vec<PlayClip>,
    frame: u64,
    /// pictures being made now, inside one another; their pixels this
    /// render ([`PICTURE_DEPTH`], [`PICTURE_PIXELS`])
    pictures: usize,
    picture_px: usize,
    /// the work done this render ([`WORK_MAX`])
    work: u64,
    /// a render has passed its work since [`Scratch::take_over`] (kept
    /// across renders: a layer's, a clip's, the frame's)
    over: bool,
}

impl Scratch {
    /// Whether a picture of `px` pixels may be made now (counted if so).
    fn picture(&mut self, px: usize) -> bool {
        let n = self.picture_px.saturating_add(px.saturating_mul(3));
        let ok = self.pictures < PICTURE_DEPTH && n <= PICTURE_PIXELS;
        if ok {
            self.picture_px = n;
        }
        ok
    }

    /// The work the last render did ([`WORK_MAX`]).
    pub fn work(&self) -> u64 {
        self.work
    }

    /// Whether a render passed [`WORK_MAX`] (and drew no more) since the
    /// last time this was asked: a list made to cost, whose process the
    /// host may stop.
    pub fn take_over(&mut self) -> bool {
        core::mem::take(&mut self.over)
    }

    pub fn cache(&self) -> &Cache {
        &self.cache
    }

    /// Whether layer `id`'s picture is kept (drawn in the last frame).
    pub fn holds_layer(&self, id: u32) -> bool {
        self.layers.contains_key(&id)
    }
}

/// A CLIP_PATH's picture for the player to play ([`List::clips_to_play`]):
/// what is under it, the state at it, where the picture goes (`rect`) and
/// the path's coverage there (`cov`, 0..=255, `rect`'s width a row), which
/// its alpha is to be multiplied by.
#[derive(Clone, Debug)]
pub struct PlayClip {
    key: u64,
    pub rect: IRect,
    pub cov: Vec<u8>,
    /// its ops (the list's images with them), its nodes in the frame's
    ops: List,
    m: Matrix,
    paint: Paint,
    shader: Option<([f32; 4], Vec<u32>)>,
    alpha: u8,
    depth: usize,
    of: Vec<Node>,
    images: Vec<Arc<Image>>,
}

/// What a player that plays layers and CLIP_PATHs itself looks in for
/// those to play ([`List::layers_to_play`], [`List::clips_to_play`]): the
/// frame, or one of those pictures (the ones in it, for its own frame).
#[derive(Clone, Copy, Debug)]
pub enum Of<'c> {
    Frame { width: usize, height: usize },
    Layer(&'c PlayLayer),
    Clip(&'c PlayClip),
}

/// A layer for the player to play ([`List::layers_to_play`]): node `id`,
/// its box's size.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlayLayer {
    pub id: u32,
    pub width: i32,
    pub height: i32,
    /// (of its node, as the list's run reaches it)
    depth: usize,
}

/// A decoded op of a [`List`] (the table in the module's header).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Op<'a> {
    Clear(u32),
    FillRect {
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        color: u32,
    },
    Text {
        x: i32,
        y: i32,
        px: i32,
        color: u32,
        text: &'a str,
    },
    Image {
        image: &'a Arc<Image>,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    },
    Save,
    Restore,
    /// left, top, right, bottom
    ClipRect([f32; 4]),
    Concat(Matrix),
    Paint(Paint),
    Shader(Option<Gradient<'a>>),
    Rect([f32; 4]),
    RoundRect([f32; 4], f32, f32),
    Oval([f32; 4]),
    Arc {
        rect: [f32; 4],
        start: f32,
        sweep: f32,
        center: bool,
    },
    /// x0, y0, x1, y1
    Line([f32; 4]),
    /// its verbs and points ([`verb`])
    Path {
        even_odd: bool,
        words: &'a [u32],
    },
    /// what follows cut to the path's inside (verbs and points as PATH's)
    ClipPath {
        even_odd: bool,
        words: &'a [u32],
    },
    /// the node of this id ([`List::set_nodes`])
    Node(u32),
    /// the player's picture of this id over a box
    Surface {
        id: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    },
}

/// [`List::ops`].
pub struct Ops<'a> {
    list: &'a List,
    at: usize,
    /// (the word it stops at)
    end: usize,
}

impl<'a> Iterator for Ops<'a> {
    type Item = Op<'a>;

    fn next(&mut self) -> Option<Op<'a>> {
        let w = &self.list.words[..self.end.min(self.list.words.len())];
        let i = self.at;
        let arg = |k: usize| w.get(i + k).copied();
        let i32_ = |k: usize| arg(k).map(|v| v as i32);
        let f32_ = |k: usize| arg(k).map(f32::from_bits).filter(|v| v.is_finite());
        let fs = |k: usize| -> Option<[f32; 4]> {
            Some([f32_(k)?, f32_(k + 1)?, f32_(k + 2)?, f32_(k + 3)?])
        };
        let (op, len) = match *w.get(i)? {
            op::CLEAR => (Op::Clear(arg(1)?), 2),
            op::FILL_RECT => (
                Op::FillRect {
                    x: i32_(1)?,
                    y: i32_(2)?,
                    w: i32_(3)?,
                    h: i32_(4)?,
                    color: arg(5)?,
                },
                6,
            ),
            op::TEXT => {
                let n = arg(5)? as usize;
                let words = w.get(i + 6..n.div_ceil(4).checked_add(i + 6)?)?;
                // SAFETY: the words' own memory as bytes (little-endian:
                // the packing's order), within them (n <= 4 x words).
                let bytes = unsafe { core::slice::from_raw_parts(words.as_ptr() as *const u8, n) };
                (
                    Op::Text {
                        x: i32_(1)?,
                        y: i32_(2)?,
                        px: i32_(3)?,
                        color: arg(4)?,
                        text: core::str::from_utf8(bytes).ok()?,
                    },
                    6 + words.len(),
                )
            }
            op::IMAGE => (
                Op::Image {
                    image: self.list.images.get(arg(1)? as usize)?,
                    x: i32_(2)?,
                    y: i32_(3)?,
                    w: i32_(4)?,
                    h: i32_(5)?,
                },
                6,
            ),
            op::NODE => (Op::Node(arg(1)?), 2),
            op::SURFACE => (
                Op::Surface {
                    id: arg(1)?,
                    x: i32_(2)?,
                    y: i32_(3)?,
                    w: i32_(4)?,
                    h: i32_(5)?,
                },
                6,
            ),
            op::SAVE => (Op::Save, 1),
            op::RESTORE => (Op::Restore, 1),
            op::CLIP_RECT => (Op::ClipRect(fs(1)?), 5),
            op::CONCAT => {
                let ([a, b, c, d], e, f) = (fs(1)?, f32_(5)?, f32_(6)?);
                (Op::Concat(Matrix([a, b, c, d, e, f])), 7)
            }
            op::PAINT => (Op::Paint(Paint::from_words(arg(1)?, arg(2)?, f32_(3)?)?), 4),
            op::SHADER => match arg(1)? as usize {
                0 => (Op::Shader(None), 2),
                n => {
                    let [x0, y0, x1, y1] = fs(2)?;
                    // (checked: a count is anything, `usize` 32 bits on a board)
                    let stops = w.get(i + 6..n.checked_mul(2)?.checked_add(i + 6)?)?;
                    if stops
                        .chunks_exact(2)
                        .any(|s| !f32::from_bits(s[1]).is_finite())
                    {
                        return None;
                    }
                    (
                        Op::Shader(Some(Gradient {
                            x0,
                            y0,
                            x1,
                            y1,
                            stops,
                        })),
                        6 + 2 * n,
                    )
                }
            },
            op::RECT => (Op::Rect(fs(1)?), 5),
            op::ROUND_RECT => (Op::RoundRect(fs(1)?, f32_(5)?, f32_(6)?), 7),
            op::OVAL => (Op::Oval(fs(1)?), 5),
            op::ARC => (
                Op::Arc {
                    rect: fs(1)?,
                    start: f32_(5)?,
                    sweep: f32_(6)?,
                    center: arg(7)? != 0,
                },
                8,
            ),
            op::LINE => (Op::Line(fs(1)?), 5),
            op::PATH | op::CLIP_PATH => {
                let n = arg(2)? as usize;
                let words = w.get(i + 3..n.checked_add(i + 3)?)?;
                let even_odd = arg(1)? & 1 != 0;
                let op = match w[i] {
                    op::PATH => Op::Path { even_odd, words },
                    _ => Op::ClipPath { even_odd, words },
                };
                (op, 3 + n)
            }
            _ => return None,
        };
        self.at += len;
        Some(op)
    }
}

#[cfg(not(target_endian = "little"))]
compile_error!("TEXT's bytes are read in place: little-endian only");

/// What a list plays into: the primitives, already clipped.
pub trait Target {
    /// (width, height) in pixels
    fn size(&self) -> (usize, usize);
    /// Columns `x0..x1` of rows `y0..y1` (inside) in `color`.
    fn fill_clipped(&mut self, x0: usize, y0: usize, x1: usize, y1: usize, color: u32);
    /// Row `y`'s pixels from column `x` into `out` (all inside).
    fn read(&self, x: usize, y: usize, out: &mut [u32]);
    /// `pixels` into row `y` from column `x` (all inside).
    fn write(&mut self, x: usize, y: usize, pixels: &[u32]);
    /// `color` over row `y` from column `x` (all inside), each pixel by its
    /// `coverage` (0 none, 255 all): [`blend`].
    fn blend(&mut self, x: usize, y: usize, coverage: &[u8], color: u32) {
        let mut buf = [0u32; SPAN];
        for (i, part) in coverage.chunks(SPAN).enumerate() {
            let x = x + i * SPAN;
            let row = &mut buf[..part.len()];
            self.read(x, y, row);
            for (p, &a) in row.iter_mut().zip(part) {
                *p = blend(*p, color, a);
            }
            self.write(x, y, row);
        }
    }
}

/// Pixels a row is drawn in at a time (a stack buffer).
pub(crate) const SPAN: usize = 256;

/// One of [`List::render`]'s draws into `s` (the software player), with
/// the pictures SURFACE ops draw.
fn draw_soft<'p>(s: &mut impl Target, d: Draw<'_>, pictures: &dyn Fn(u32) -> Option<Picture<'p>>) {
    // (a picture a GPU has: never this player's, `Scratch::elsewhere`)
    match d {
        Draw::Image { image, .. }
        | Draw::Tris {
            fill: Fill::Image(image, ..),
            ..
        }
        | Draw::Mask {
            fill: Fill::Image(image, ..),
            ..
        } if image.is_elsewhere() => return,
        _ => {}
    }
    match d {
        Draw::Clear { color, clip } => fill(s, clip, color),
        Draw::FillRect { rect, color } => fill(s, rect, color),
        Draw::Text {
            x,
            y,
            px,
            color,
            text: t,
            clip,
        } => text(s, clip, x, y, px, color, t),
        Draw::Glyphs {
            m,
            size,
            color,
            text,
            clip,
            dx,
            dy,
        } => {
            // (worked out in its own place, then moved)
            let mut cov = Vec::new();
            let clip = clip.meet(screen(s)).moved(-dx, -dy);
            if let Some(r) = glyph_coverage(&m, size, text, clip, &mut cov) {
                raster::mask(s, r.moved(dx, dy), &cov, &Fill::Solid(color), 0, 0);
            }
        }
        Draw::Image {
            image: img,
            x,
            y,
            w,
            h,
            alpha,
            clip,
        } => {
            if (w as u32, h as u32) == (img.width, img.height) {
                image(s, clip, img, x, y, w, h, alpha);
            } else {
                // scaled: filtered as the GPU does (bilinear), its
                // rectangle's triangles with the image under a matrix
                let r = IRect::of(x as i64, y as i64, x as i64 + w as i64, y as i64 + h as i64)
                    .meet(clip)
                    .meet(screen(s));
                if r.is_empty() || alpha == 0 {
                    return;
                }
                let to = Matrix::scale(img.width as f32 / w as f32, img.height as f32 / h as f32)
                    .concat(&Matrix::translate(-x as f32, -y as f32));
                let (x0, y0, x1, y1) = (r.x0 as f32, r.y0 as f32, r.x1 as f32, r.y1 as f32);
                let v = |x, y| Vtx { x, y, c: 1.0 };
                let tris = [
                    v(x0, y0),
                    v(x1, y0),
                    v(x1, y1),
                    v(x0, y0),
                    v(x1, y1),
                    v(x0, y1),
                ];
                raster::tris(s, &tris, &Fill::Image(img, to, alpha), 0, 0);
            }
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
            if let Some(p) = pictures(id) {
                picture(s, clip, &p, x, y, w, h, alpha);
            }
        }
        Draw::Tris {
            tris,
            fill: Fill::Surface(id, m, a),
            dx,
            dy,
            ..
        } => {
            // the box's unit square to the picture's pixels
            if let Some(p) = pictures(id) {
                let m = Matrix::scale(p.width as f32, p.height as f32).concat(&m);
                raster::tris(s, tris, &Fill::Picture(p, m, a), dx, dy);
            }
        }
        Draw::Tris {
            tris, fill, dx, dy, ..
        } => raster::tris(s, tris, &fill, dx, dy),
        Draw::Mask {
            rect,
            cov,
            fill,
            dx,
            dy,
            ..
        } => raster::mask(s, rect, cov, &fill, dx, dy),
    }
}

/// `img` scaled to `w` x `h` at (x, y), clipped: each target pixel takes
/// the source pixel its position falls in (16.16 fixed point, stepped: no
/// division per pixel, which the A9 does in software for 64 bits). (Drawn
/// at its own size: a scaled one is filtered, `draw_soft`.)
#[allow(clippy::too_many_arguments)]
fn image(s: &mut impl Target, c: IRect, img: &Image, x: i32, y: i32, w: i32, h: i32, fade: u8) {
    if w <= 0 || h <= 0 || fade == 0 {
        return;
    }
    let c = c.meet(screen(s));
    let (x, y, w, h) = (x as i64, y as i64, w as i64, h as i64);
    let (x0, x1) = (
        (x).clamp(c.x0 as i64, c.x1 as i64),
        (x + w).clamp(c.x0 as i64, c.x1 as i64),
    );
    let (y0, y1) = (
        (y).clamp(c.y0 as i64, c.y1 as i64),
        (y + h).clamp(c.y0 as i64, c.y1 as i64),
    );
    let (iw, ih) = (img.width as i64, img.height as i64);
    // source columns per target column; (w - 1) steps stay below iw << 16
    // (iw <= 8192: 2^29). Each pixel takes the source pixel under its
    // centre, as the GPU's nearest sampling does.
    let step = ((iw << 16) / w) as u32;
    let mut buf = [0u32; SPAN];
    let mut under = [0u32; SPAN];
    for dy in y0..y1 {
        let sy = ((2 * (dy - y) + 1) * ih / (2 * h)) as usize;
        let src = &img.pixels[sy * iw as usize..][..iw as usize];
        let mut cx = x0;
        while cx < x1 {
            let n = ((x1 - cx) as usize).min(SPAN);
            let row = &mut buf[..n];
            let mut pos = ((cx - x) as u64 * step as u64 + step as u64 / 2) as u32;
            for p in row.iter_mut() {
                *p = src[(pos >> 16) as usize];
                pos = pos.wrapping_add(step);
            }
            if img.opaque && fade == 255 {
                for p in row.iter_mut() {
                    *p &= 0x00ff_ffff;
                }
            } else {
                let u = &mut under[..n];
                s.read(cx as usize, dy as usize, u);
                for (p, &b) in row.iter_mut().zip(u.iter()) {
                    let a = alpha(crate::fade(*p, fade));
                    *p = blend(b, *p & 0x00ff_ffff, a);
                }
            }
            s.write(cx as usize, dy as usize, row);
            cx += n as i64;
        }
    }
}

/// `pic` scaled to `w` x `h` at (x, y), clipped, over what is there: as
/// [`image`] (the pixel under each centre), its pixels premultiplied.
#[allow(clippy::too_many_arguments)]
fn picture(s: &mut impl Target, c: IRect, pic: &Picture, x: i32, y: i32, w: i32, h: i32, fade: u8) {
    if w <= 0 || h <= 0 || fade == 0 {
        return;
    }
    let c = c.meet(screen(s));
    let (x, y, w, h) = (x as i64, y as i64, w as i64, h as i64);
    let (x0, x1) = (
        (x).clamp(c.x0 as i64, c.x1 as i64),
        (x + w).clamp(c.x0 as i64, c.x1 as i64),
    );
    let (y0, y1) = (
        (y).clamp(c.y0 as i64, c.y1 as i64),
        (y + h).clamp(c.y0 as i64, c.y1 as i64),
    );
    let (iw, ih) = (pic.width as i64, pic.height as i64);
    let k = fade as f32 / 255.0;
    let plain = pic.opaque && fade == 255;
    let mut buf = [0u32; SPAN];
    for dy in y0..y1 {
        let sy = ((2 * (dy - y) + 1) * ih / (2 * h)) as usize;
        let src = &pic.pixels[sy * pic.stride..][..pic.width];
        let mut cx = x0;
        while cx < x1 {
            let n = ((x1 - cx) as usize).min(SPAN);
            let row = &mut buf[..n];
            if !plain {
                s.read(cx as usize, dy as usize, row);
            }
            for (i, p) in row.iter_mut().enumerate() {
                let sx = ((2 * (cx + i as i64 - x) + 1) * iw / (2 * w)) as usize;
                let v = src[sx];
                *p = if plain {
                    v & 0x00ff_ffff
                } else if pic.opaque {
                    raster::over(*p, v | 0xff00_0000, k)
                } else {
                    raster::over(*p, v, k)
                };
            }
            s.write(cx as usize, dy as usize, row);
            cx += n as i64;
        }
    }
}

/// `color` over `under` by coverage `a` (0..=255).
pub fn blend(under: u32, color: u32, a: u8) -> u32 {
    match a {
        0 => under,
        255 => color & 0x00ff_ffff,
        a => {
            let a = a as u32;
            let mix = |shift: u32| {
                let (f, b) = ((color >> shift) & 255, (under >> shift) & 255);
                ((f * a + b * (255 - a) + 127) / 255) << shift
            };
            mix(16) | mix(8) | mix(0)
        }
    }
}

/// `t` with its baseline from (x, y), clipped; its coverage times the
/// color's alpha.
fn text(s: &mut impl Target, clip: IRect, x: i32, y: i32, px: i32, color: u32, t: &str) {
    let a = alpha(color) as u32;
    if a == 0 {
        return;
    }
    let mut scaled = [0u8; SPAN];
    let c = clip.meet(screen(s));
    ferrite_text::with(|e| {
        e.layout(t, px, |_, g, pen| {
            let gx = x as i64 + pen as i64 + g.left as i64;
            let gy = y as i64 - g.top as i64;
            let gw = g.width as i64;
            // the columns of the glyph in the clip
            let c0 = (c.x0 as i64 - gx).clamp(0, gw);
            let c1 = (c.x1 as i64 - gx).clamp(0, gw);
            if c0 >= c1 {
                return;
            }
            for r in 0..g.rows as i64 {
                let row = gy + r;
                if row < c.y0 as i64 || row >= c.y1 as i64 {
                    continue;
                }
                let at = (r * gw) as usize;
                let cov = &g.coverage[at + c0 as usize..at + c1 as usize];
                if a == 255 {
                    s.blend((gx + c0) as usize, row as usize, cov, color);
                    continue;
                }
                for (i, part) in cov.chunks(SPAN).enumerate() {
                    let out = &mut scaled[..part.len()];
                    for (o, &c) in out.iter_mut().zip(part) {
                        *o = ((c as u32 * a + 127) / 255) as u8;
                    }
                    s.blend((gx + c0) as usize + i * SPAN, row as usize, out, color);
                }
            }
        })
    });
}

/// The target's own rectangle.
fn screen(t: &impl Target) -> IRect {
    let (w, h) = t.size();
    IRect::of(0, 0, w as i64, h as i64)
}

/// `r` in `color` (blended by its alpha), clipped to `t`.
fn fill(t: &mut impl Target, r: IRect, color: u32) {
    let r = r.meet(screen(t));
    if r.is_empty() {
        return;
    }
    let (x0, y0, x1, y1) = (r.x0 as usize, r.y0 as usize, r.x1 as usize, r.y1 as usize);
    match alpha(color) {
        0 => {}
        255 => t.fill_clipped(x0, y0, x1, y1, color & 0x00ff_ffff),
        a => {
            let cov = [a; SPAN];
            for row in y0..y1 {
                let mut x = x0;
                while x < x1 {
                    let n = (x1 - x).min(SPAN);
                    t.blend(x, row, &cov[..n], color);
                    x += n;
                }
            }
        }
    }
}

/// Pixels in memory to play a list into: `height` rows of `stride` words,
/// the first `width` of each shown.
pub struct Surface<'a> {
    pub pixels: &'a mut [u32],
    pub width: usize,
    pub height: usize,
    pub stride: usize,
}

impl<'a> Surface<'a> {
    /// None when `pixels` is too small.
    pub fn new(pixels: &'a mut [u32], width: usize, height: usize, stride: usize) -> Option<Self> {
        (stride >= width && pixels.len() >= stride * height).then_some(Surface {
            pixels,
            width,
            height,
            stride,
        })
    }

    pub fn get(&self, x: usize, y: usize) -> u32 {
        self.pixels[y * self.stride + x]
    }
}

impl Target for Surface<'_> {
    fn size(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    fn fill_clipped(&mut self, x0: usize, y0: usize, x1: usize, y1: usize, color: u32) {
        for row in y0..y1 {
            let at = row * self.stride;
            self.pixels[at + x0..at + x1].fill(color);
        }
    }

    fn read(&self, x: usize, y: usize, out: &mut [u32]) {
        let at = y * self.stride + x;
        out.copy_from_slice(&self.pixels[at..at + out.len()]);
    }

    fn write(&mut self, x: usize, y: usize, pixels: &[u32]) {
        let at = y * self.stride + x;
        self.pixels[at..at + pixels.len()].copy_from_slice(pixels);
    }

    fn blend(&mut self, x: usize, y: usize, coverage: &[u8], color: u32) {
        let at = y * self.stride + x;
        for (p, &a) in self.pixels[at..at + coverage.len()]
            .iter_mut()
            .zip(coverage)
        {
            *p = blend(*p, color, a);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn plays_clipped() {
        let mut px = vec![7u32; 12 * 5];
        let mut s = Surface::new(&mut px, 10, 5, 12).unwrap();
        let mut l = List::new();
        let o = |c: u32| 0xff00_0000 | c;
        l.fill_rect(0, 0, 3, 3, o(1));
        l.clear(o(2));
        l.fill_rect(-5, 3, 7, 10, o(3));
        l.fill_rect(8, -1, 100, 2, o(4));
        l.fill_rect(i32::MAX, i32::MAX, i32::MAX, 1, o(5));
        l.fill_rect(i32::MIN, 0, 0, 1, o(6));
        l.play(&mut s);
        // the clear dropped what came before it
        assert_eq!(l.words()[..2], [op::CLEAR, o(2)]);
        assert_eq!(s.get(0, 0), 2);
        assert_eq!((s.get(1, 3), s.get(1, 4), s.get(2, 4)), (3, 3, 2));
        assert_eq!(
            (s.get(8, 0), s.get(9, 0), s.get(9, 1), s.get(7, 0)),
            (4, 4, 2, 2)
        );
        // the stride's padding untouched
        assert_eq!(px[10], 7);
    }

    #[test]
    fn stops_at_a_bad_op() {
        let mut px = vec![0u32; 4];
        let mut s = Surface::new(&mut px, 2, 2, 2).unwrap();
        let l = List {
            words: vec![
                op::FILL_RECT,
                0,
                0,
                1,
                1,
                0xff00_0009,
                77,
                op::CLEAR,
                5,
                op::FILL_RECT,
                0,
            ],
            ..List::new()
        };
        l.play(&mut s);
        assert_eq!(px, [9, 0, 0, 0]);
        assert!(Surface::new(&mut [0; 3], 2, 2, 2).is_none());
    }

    #[test]
    fn text_on_the_baseline() {
        let (w, h) = (200usize, 40usize);
        let mut px = vec![0u32; w * h];
        let mut s = Surface::new(&mut px, w, h, w).unwrap();
        let mut l = List::new();
        l.text(-3, 30, 24, 0xffffffff, "Hığ!");
        l.text(10, 10, 12, 0xffff0000, "");
        // cut short: ignored
        l.play(&mut s);
        let lit = |r: core::ops::Range<usize>| {
            r.flat_map(|y| (0..w).map(move |x| (x, y)))
                .filter(|&(x, y)| px[y * w + x] != 0)
                .count()
        };
        // ink above the baseline, a descender (ğ) below it, nothing far below
        assert!(lit(10..30) > 100);
        assert!(lit(30..36) > 5);
        assert_eq!(lit(38..40), 0);
        // anti-aliased: grays between black and white
        assert!(px.iter().any(|&p| p != 0 && p != 0xffffff));
        assert_eq!(blend(0x000000, 0xffffff, 128), 0x808080);
        assert_eq!(blend(0x102030, 0xffffff, 0), 0x102030);
        let mut bad = List::new();
        bad.text(0, 0, 10, 1, "abc");
        let mut cut = bad.words().to_vec();
        cut.pop();
        let cut = List {
            words: cut,
            ..List::new()
        };
        let mut px2 = vec![0u32; 4];
        cut.play(&mut Surface::new(&mut px2, 2, 2, 2).unwrap());
    }

    #[test]
    fn images_scaled_and_blended() {
        // 2x1: opaque red, half-transparent blue
        let img = Arc::new(Image::new(2, 1, vec![0xffff0000, 0x800000ff]));
        assert!(!img.opaque());
        let solid = Arc::new(Image::new(1, 1, vec![0xff00ff00]));
        let mut px = vec![0u32; 8 * 4];
        let mut s = Surface::new(&mut px, 8, 4, 8).unwrap();
        let mut l = List::new();
        l.clear(0xffffffff);
        // twice the size: 4x2 at (-1, 1), its left column clipped
        l.image(&img, -1, 1, 4, 2);
        l.image(&solid, 6, 0, 5, 1);
        l.image(&img, 0, 3, 0, 1);
        l.play(&mut s);
        // one entry per image
        assert_eq!(l.images().len(), 2);
        // filtered (bilinear, as the GPU): column 0 is the image's 0.75,
        // mostly red; 1 is 1.25, mostly the blue; 2 is past the last
        // pixel's centre: blue at alpha 128 over white
        // (0.75 red + 0.25 half blue over white; 0.25 + 0.75: within 1)
        let near = |p: u32, q: u32| {
            (0..3).all(|k| ((p >> (8 * k) & 255) as i32 - (q >> (8 * k) & 255) as i32).abs() <= 1)
        };
        assert!(near(s.get(0, 1), 0xdf2040), "{:06x}", s.get(0, 1));
        assert!(near(s.get(1, 1), 0x9f60bf), "{:06x}", s.get(1, 1));
        assert_eq!(s.get(1, 1), s.get(1, 2));
        assert_eq!((s.get(2, 2), s.get(3, 2)), (0x7f7fff, 0xffffff));
        assert_eq!((s.get(0, 0), s.get(0, 3)), (0xffffff, 0xffffff));
        assert_eq!(
            (s.get(6, 0), s.get(7, 0), s.get(5, 0)),
            (0x00ff00, 0x00ff00, 0xffffff)
        );
        // a bad index ends the list
        let bad = List {
            words: vec![op::IMAGE, 5, 0, 0, 1, 1, op::CLEAR, 1],
            ..List::new()
        };
        bad.play(&mut s);
        assert_eq!(s.get(4, 3), 0xffffff);
    }

    #[test]
    fn alpha_colors() {
        let mut px = vec![0u32; 4 * 2];
        let mut s = Surface::new(&mut px, 4, 2, 4).unwrap();
        let mut l = List::new();
        // a clear is over black
        l.clear(0x80ff_ffff);
        l.fill_rect(0, 1, 1, 1, 0xff00_00ff);
        // half black over the clear's gray, invisible, half red
        l.fill_rect(1, 0, 1, 2, 0x8000_0000);
        l.fill_rect(2, 0, 1, 2, 0x00ff_0000);
        l.fill_rect(3, 0, 1, 1, 0x80ff_0000);
        l.play(&mut s);
        assert_eq!(s.get(0, 0), 0x808080);
        assert_eq!(s.get(0, 1), 0x0000ff);
        assert_eq!(s.get(1, 0), 0x404040);
        assert_eq!(s.get(2, 0), 0x808080);
        assert_eq!(s.get(3, 0), 0xc04040);
        assert_eq!(
            (rgb(1, 2, 3), argb(4, 1, 2, 3), alpha(0x7f00_0000)),
            (0xff01_0203, 0x0401_0203, 0x7f)
        );
        // text at alpha 0 draws nothing; at half, at most half
        let mut px = vec![0u32; 40 * 20];
        let mut s = Surface::new(&mut px, 40, 20, 40).unwrap();
        let mut l = List::new();
        l.text(2, 16, 16, 0x00ff_ffff, "H");
        l.play(&mut s);
        assert!(px.iter().all(|&p| p == 0));
        let mut s = Surface::new(&mut px, 40, 20, 40).unwrap();
        let mut l = List::new();
        l.text(2, 16, 16, 0x80ff_ffff, "H");
        l.play(&mut s);
        let max = px.iter().map(|&p| p & 0xff).max().unwrap();
        assert!((120..=129).contains(&max), "{max}");
    }

    /// (pixels lit, red summed / 255) of a w x h play of `l`.
    fn play_list(l: &List, w: usize, h: usize) -> Vec<u32> {
        let mut px = vec![0u32; w * h];
        l.play(&mut Surface::new(&mut px, w, h, w).unwrap());
        px
    }

    fn red(px: &[u32]) -> f32 {
        px.iter().map(|p| (p >> 16 & 255) as f32 / 255.0).sum()
    }

    /// A circle of radius `r` about (cx, cy) as a path's verbs and points.
    fn circle_path(cx: f32, cy: f32, r: f32) -> (Vec<u32>, Vec<f32>) {
        let (mut verbs, mut pts) = (vec![verb::MOVE], vec![cx + r, cy]);
        for k in 1..64 {
            let a = k as f32 * core::f32::consts::TAU / 64.0;
            verbs.push(verb::LINE);
            pts.extend_from_slice(&[cx + r * libm::cosf(a), cy + r * libm::sinf(a)]);
        }
        verbs.push(verb::CLOSE);
        (verbs, pts)
    }

    #[test]
    fn clip_paths_cut_what_follows() {
        let (w, h) = (100, 100);
        let (verbs, pts) = circle_path(50.0, 50.0, 30.0);
        let area = core::f32::consts::PI * 900.0;
        let mut l = List::new();
        l.clear(0xff00_0000);
        l.save();
        l.clip_path(false, &verbs, &pts);
        l.fill_rect(0, 0, 100, 100, 0xffff_0000);
        l.text(20, 60, 40, 0xffff_0000, "MMM");
        l.restore();
        // after the restore: not cut
        l.fill_rect(0, 0, 4, 4, 0xffff_0000);
        let px = play_list(&l, w, h);
        let lit = red(&px) - 16.0;
        assert!((lit - area).abs() < 0.01 * area, "{lit} of {area}");
        assert_eq!(px[0] >> 16 & 255, 255);
        assert_eq!(px[50 * w + 50] >> 16 & 255, 255);
        assert_eq!(px[50 * w + 15] >> 16 & 255, 0);
        // the edge anti-aliased
        assert!(px.iter().any(|p| (1..255).contains(&(p >> 16 & 255))));
        // nested: two circles meet; a clip with nothing saved before it
        // lasts to the list's end
        let (v2, p2) = circle_path(80.0, 50.0, 30.0);
        let mut l = List::new();
        l.clear(0xff00_0000);
        l.clip_path(false, &verbs, &pts);
        l.save();
        l.clip_path(false, &v2, &p2);
        l.fill_rect(0, 0, 100, 100, 0xffff_0000);
        l.restore();
        l.fill_rect(0, 0, 4, 4, 0xffff_0000);
        let px = play_list(&l, w, h);
        // the lens of two circles 30 apart, radius 30
        let lens = 2.0 * 900.0 * libm::acosf(0.5) - 15.0 * libm::sqrtf(3600.0 - 900.0);
        let lit = red(&px);
        assert!((lit - lens).abs() < 0.02 * lens, "{lit} of {lens}");
        assert_eq!(px[0] >> 16 & 255, 0);
        // kept from frame to frame: one picture, the same
        let mut sc = Scratch::default();
        let mut pictures = Vec::new();
        for _ in 0..3 {
            let mut px = vec![0u32; w * h];
            l.play_with(&mut Surface::new(&mut px, w, h, w).unwrap(), &mut sc);
            assert!(px == play_list(&l, w, h));
            l.render(w, h, &mut sc, |d| {
                if let Draw::Image { image, .. } = d {
                    pictures.push(image.clone());
                }
            });
        }
        assert_eq!(sc.clips.len(), 1);
        assert!(pictures.windows(2).all(|p| Arc::ptr_eq(&p[0], &p[1])));
        // a GPU player gets an image: upright, its own size
        assert_eq!(pictures[0].width(), 60);

        // a player that plays them itself: told which, with the box and
        // the coverage; given the picture, it draws that
        let mut l = List::new();
        l.clear(0xff00_0000);
        l.save();
        l.translate(10.0, 0.0);
        l.clip_path(false, &verbs, &pts);
        l.fill_rect(0, 0, 100, 100, 0xffff_0000);
        l.restore();
        let mut sc = Scratch::default();
        let mut own = Scratch::default();
        for k in 0..2 {
            let to_play = l.clips_to_play(
                Of::Frame {
                    width: w,
                    height: h,
                },
                &mut sc,
            );
            assert_eq!(to_play.len(), 1 - k, "frame {k}");
            for c in &to_play {
                assert_eq!(
                    (c.rect.x0, c.rect.x1, c.rect.y0, c.rect.y1),
                    (30, 90, 20, 80)
                );
                assert_eq!(c.cov.len(), 60 * 60);
                assert_eq!(c.cov[30 * 60 + 30], 255);
                assert_eq!(c.cov[0], 0);
                let mut rects = Vec::new();
                l.render_clip(c, &mut own, |d| {
                    if let Draw::FillRect { rect, .. } = d {
                        rects.push(rect);
                    }
                });
                // its own box from (0, 0)
                assert_eq!(rects.len(), 1);
                assert_eq!(
                    (rects[0].x0, rects[0].y0, rects[0].x1, rects[0].y1),
                    (0, 0, 60, 60)
                );
                l.set_clip(c, &mut sc, Arc::new(Image::elsewhere(60, 60)));
            }
            let mut drawn = Vec::new();
            l.render(w, h, &mut sc, |d| {
                if let Draw::Image { image, x, y, .. } = d {
                    drawn.push((image.is_elsewhere(), x, y));
                }
            });
            assert_eq!(drawn, [(true, 30, 20)]);
        }
        // the software player plays it itself
        let mut px = vec![0u32; w * h];
        l.play_with(&mut Surface::new(&mut px, w, h, w).unwrap(), &mut sc);
        assert!(px == play_list(&l, w, h));
        // (its picture, pixels here, does for a player too)
        assert_eq!(
            l.clips_to_play(
                Of::Frame {
                    width: w,
                    height: h
                },
                &mut sc
            )
            .len(),
            0
        );
    }

    /// A picture played in software the way a player of its own would:
    /// `render`'s draws over black and over white, its alpha times `cov`.
    fn soft_picture(
        w: usize,
        h: usize,
        render: impl FnOnce(&mut dyn FnMut(Draw<'_>)),
        cov: Option<&[u8]>,
    ) -> Image {
        let mut black = vec![0u32; w * h];
        let mut white = vec![0x00ff_ffffu32; w * h];
        {
            let mut sb = Surface::new(&mut black, w, h, w).unwrap();
            let mut sw = Surface::new(&mut white, w, h, w).unwrap();
            let none = |_| None;
            render(&mut |d: Draw<'_>| {
                draw_soft(&mut sb, d, &none);
                draw_soft(&mut sw, d, &none);
            });
        }
        Image::new(w as u32, h as u32, unblend(&black, &white, cov))
    }

    /// A player that plays the layers and CLIP_PATHs of `of` itself, those
    /// in each first (its own `Scratch`), as the GPU's does; what it was
    /// asked for into `log` (depth, what, id or box).
    fn stand_in(
        f: &List,
        of: Of<'_>,
        sc: &mut Scratch,
        log: &mut Vec<(usize, &'static str, i32)>,
        d: usize,
    ) {
        for l in f.layers_to_play(of, sc) {
            log.push((d, "layer", l.id as i32));
            let mut own = Scratch::default();
            stand_in(f, Of::Layer(&l), &mut own, log, d + 1);
            let (w, h) = (l.width as usize, l.height as usize);
            let image = soft_picture(w, h, |g| f.render_layer(&l, &mut own, g), None);
            f.set_layer(&l, sc, Arc::new(image));
        }
        for c in f.clips_to_play(of, sc) {
            log.push((d, "clip", c.rect.x0));
            let mut own = Scratch::default();
            stand_in(f, Of::Clip(&c), &mut own, log, d + 1);
            let (w, h) = (
                (c.rect.x1 - c.rect.x0) as usize,
                (c.rect.y1 - c.rect.y0) as usize,
            );
            let image = soft_picture(w, h, |g| f.render_clip(&c, &mut own, g), Some(&c.cov));
            f.set_clip(&c, sc, Arc::new(image));
        }
    }

    #[test]
    fn pictures_in_pictures_are_the_players_too() {
        let (w, h) = (100, 60);
        let (big, bigp) = circle_path(70.0, 30.0, 25.0);
        let (small, smallp) = circle_path(80.0, 30.0, 10.0);
        let (inner, innerp) = circle_path(20.0, 20.0, 12.0);
        let mut f = List::new();
        f.clear(0xff10_2030);
        f.node(1);
        f.save();
        f.clip_path(false, &big, &bigp);
        f.fill_rect(0, 0, 100, 60, 0xffff_0000);
        f.save();
        f.clip_path(false, &small, &smallp);
        f.fill_rect(0, 0, 100, 60, 0xff00_ff00);
        f.restore();
        f.node(3);
        f.restore();
        // a layer: a layer in it, a CLIP_PATH in it
        let mut one = List::new();
        one.fill_rect(0, 0, 30, 30, 0xff00_00ff);
        one.node(2);
        one.save();
        one.clip_path(false, &inner, &innerp);
        one.fill_rect(0, 0, 40, 40, 0x80ff_ff00);
        one.restore();
        let mut two = List::new();
        two.fill_rect(0, 0, 16, 16, 0x80ff_00ff);
        let mut three = List::new();
        three.fill_rect(0, 0, 10, 10, 0xff00_ffff);
        let layer = |l: List, x, y, s| {
            let mut n = Node::new(Arc::new(l), x, y, s, s, true);
            n.layer = true;
            n
        };
        f.set_nodes(BTreeMap::from([
            (1, layer(one, 5, 5, 40)),
            (2, layer(two, 4, 4, 16)),
            (3, layer(three, 60, 40, 10)),
        ]));
        let mut sc = Scratch::default();
        let mut log = Vec::new();
        stand_in(
            &f,
            Of::Frame {
                width: w,
                height: h,
            },
            &mut sc,
            &mut log,
            0,
        );
        // each part where it is: the frame's (not those in a picture), and
        // in each picture its own
        assert_eq!(
            log,
            [
                (0, "layer", 1),
                (1, "layer", 2),
                (1, "clip", 8),
                (0, "clip", 45),
                (1, "layer", 3),
                (1, "clip", 70),
            ]
        );
        let mut px = vec![0u32; w * h];
        f.play_with(&mut Surface::new(&mut px, w, h, w).unwrap(), &mut sc);
        assert!(px == play_list(&f, w, h));
        // the green in the small circle, the layer in the big one
        assert_eq!(px[30 * w + 80], 0x00ff00);
        assert_eq!(px[45 * w + 65], 0x00ffff);
    }

    #[test]
    fn clips_turn_with_their_matrix() {
        // what each draws (in red) in a box that turns
        type Content = (&'static str, fn(&mut List));
        let contents: [Content; 5] = [
            ("fill rect", |l| {
                l.fill_rect(-50, -50, 200, 200, 0xffff_0000)
            }),
            ("shape", |l| {
                l.set_paint(&Paint {
                    color: 0xffff_0000,
                    ..Paint::default()
                });
                l.oval(-60.0, -60.0, 100.0, 100.0)
            }),
            ("image", |l| {
                let image = Arc::new(Image::new(4, 4, vec![0xffff_0000; 16]));
                l.image(&image, -30, -30, 100, 100)
            }),
            ("text", |l| l.text(-20, 30, 60, 0xffff_0000, "MMMMMM")),
            ("clear", |l| l.clear(0xffff_0000)),
        ];
        let (w, h) = (100, 100);
        for (name, content) in contents {
            let mut inner = List::new();
            content(&mut inner);
            // a 40 x 40 box turned 30 degrees about its centre, at (30, 30)
            let mut node = Node::new(Arc::new(inner), 30, 30, 40, 40, true);
            node.matrix = Matrix::translate(20.0, 20.0)
                .concat(&Matrix::rotate(30.0))
                .concat(&Matrix::translate(-20.0, -20.0));
            let mut frame = List::new();
            frame.clear(0xff00_0000);
            frame.node(1);
            frame.set_nodes(BTreeMap::from([(1, node)]));
            let px = play_list(&frame, w, h);
            let lit = red(&px);
            // the square's corners stick out of it (at 30 degrees, about
            // (37, 23) and (63, 77) of the screen): nothing there
            let at = |x: usize, y: usize| px[y * w + x] >> 16 & 255;
            if name != "text" {
                assert!((1560.0..=1640.0).contains(&lit), "{name}: {lit}");
                assert_eq!(at(50, 50), 255, "{name}");
            } else {
                assert!(lit > 100.0 && lit < 1640.0, "{name}: {lit}");
            }
            for (x, y) in [(28, 28), (72, 72), (72, 28), (28, 72)] {
                assert_eq!(at(x, y), 0, "{name} ({x}, {y})");
            }
        }
        // a CLIP_RECT under a matrix that turns it: the same square
        let mut l = List::new();
        l.clear(0xff00_0000);
        l.save();
        l.concat(
            &Matrix::translate(50.0, 50.0)
                .concat(&Matrix::rotate(30.0))
                .concat(&Matrix::translate(-20.0, -20.0)),
        );
        l.clip_rect(0.0, 0.0, 40.0, 40.0);
        l.fill_rect(-50, -50, 200, 200, 0xffff_0000);
        l.restore();
        // and after the restore no clip
        l.fill_rect(0, 0, 4, 4, 0xffff_0000);
        let px = play_list(&l, w, h);
        let lit = red(&px);
        assert!((1576.0..=1656.0).contains(&lit), "clip rect: {lit}");
        assert_eq!(px[0] >> 16 & 255, 255);
        // the turned square's edge is anti-aliased: some pixels between
        assert!(px.iter().any(|p| (1..255).contains(&(p >> 16 & 255))));
    }

    #[test]
    fn fills_say_what_they_cover_whole() {
        type Shape = (&'static str, fn(&mut List), f32);
        // each shape (twice its size: past `SMALL`, triangles), and the
        // least of its box its `inside` is
        let shapes: [Shape; 6] = [
            ("rect", |l| l.rect(10.25, 12.5, 70.0, 50.75), 0.9),
            (
                "round rect",
                |l| l.round_rect(10.5, 12.25, 90.0, 50.0, 12.0, 12.0),
                0.65,
            ),
            ("circle", |l| l.oval(20.0, 20.0, 80.0, 80.0), 0.4),
            (
                "turned",
                |l| {
                    l.concat(
                        &Matrix::translate(50.0, 50.0)
                            .concat(&Matrix::rotate(45.0))
                            .concat(&Matrix::translate(-50.0, -50.0)),
                    );
                    l.rect(20.0, 20.0, 80.0, 80.0)
                },
                0.2,
            ),
            (
                "clipped",
                |l| {
                    l.clip_rect(0.0, 0.0, 60.0, 100.0);
                    l.round_rect(10.0, 10.0, 90.0, 70.0, 8.0, 8.0)
                },
                0.5,
            ),
            (
                "moved",
                |l| {
                    l.concat(&Matrix::translate(33.0, 7.0));
                    l.round_rect(10.0, 10.0, 50.0, 60.0, 8.0, 8.0)
                },
                0.6,
            ),
        ];
        let (w, h) = (220, 220);
        for (name, draw, least) in shapes {
            let mut l = List::new();
            l.clear(0xffff_0000);
            l.set_paint(&Paint {
                color: 0xff00_8040,
                ..Paint::default()
            });
            l.scale(2.0, 2.0);
            draw(&mut l);
            let mut found = Vec::new();
            l.render(w, h, &mut Scratch::default(), |d| {
                if let Draw::Tris {
                    tris,
                    inside,
                    dx,
                    dy,
                    ..
                } = d
                {
                    found.push((tris.to_vec(), inside.moved(dx, dy), dx, dy));
                }
            });
            assert_eq!(found.len(), 1, "{name}");
            let (tris, inside, dx, dy) = &found[0];
            assert!(!inside.is_empty(), "{name}: none");
            let b = bounds(tris.iter().map(|v| (v.x, v.y)));
            let area = (b[2] - b[0]) * (b[3] - b[1]);
            let got = ((inside.x1 - inside.x0) * (inside.y1 - inside.y0)) as f32;
            assert!(got >= least * area, "{name}: {inside:?} of {b:?}");
            // every pixel there the fill's, and the triangles over its
            // centre at coverage 1
            let px = play_list(&l, w, h);
            for y in inside.y0..inside.y1 {
                for x in inside.x0..inside.x1 {
                    assert_eq!(
                        px[y as usize * w + x as usize],
                        0x008040,
                        "{name} ({x}, {y})"
                    );
                    let (cx, cy) = ((x - dx) as f32 + 0.5, (y - dy) as f32 + 0.5);
                    for t in tris.chunks_exact(3) {
                        let s =
                            |a: &Vtx, b: &Vtx| (b.x - a.x) * (cy - a.y) - (b.y - a.y) * (cx - a.x);
                        let (u, v, q) = (s(&t[0], &t[1]), s(&t[1], &t[2]), s(&t[2], &t[0]));
                        let over = (u >= 0.0 && v >= 0.0 && q >= 0.0)
                            || (u <= 0.0 && v <= 0.0 && q <= 0.0);
                        if over && (u, v, q) != (0.0, 0.0, 0.0) {
                            assert!(t.iter().all(|v| v.c == 1.0), "{name} ({x}, {y}): {t:?}");
                        }
                    }
                }
            }
        }
        // a stroke, a translucent paint's shape: still said (the player
        // looks at the fill); a stroke covers nothing whole
        let mut l = List::new();
        l.set_paint(&Paint {
            color: 0xff00_8040,
            style: Style::Stroke,
            width: 30.0,
            ..Paint::default()
        });
        l.rect(10.0, 10.0, 90.0, 90.0);
        l.render(w, h, &mut Scratch::default(), |d| {
            if let Draw::Tris { inside, .. } = d {
                assert!(inside.is_empty(), "stroke: {inside:?}");
            }
        });
    }

    #[test]
    fn shapes_cover_their_area_once() {
        let half = 0x80ff_0000;
        type Shape = (&'static str, fn(&mut List));
        let shapes: [Shape; 6] = [
            ("circle", |l| l.oval(20.0, 20.0, 60.0, 60.0)),
            ("round rect", |l| {
                l.round_rect(10.5, 12.25, 70.0, 50.0, 8.0, 5.0)
            }),
            ("pie", |l| l.arc(10.0, 10.0, 70.0, 70.0, -30.0, 250.0, true)),
            ("chord", |l| {
                l.arc(10.0, 10.0, 70.0, 70.0, 20.0, 100.0, false)
            }),
            ("ring", |l| {
                l.set_paint(&Paint {
                    color: 0x80ff_0000,
                    style: Style::Stroke,
                    width: 6.0,
                    ..Paint::default()
                });
                l.oval(10.0, 10.0, 70.0, 70.0)
            }),
            ("line", |l| {
                l.set_paint(&Paint {
                    color: 0x80ff_0000,
                    style: Style::Stroke,
                    width: 5.0,
                    cap: Cap::Round,
                    ..Paint::default()
                });
                l.line(10.0, 15.0, 65.0, 60.0)
            }),
        ];
        for (name, draw) in shapes {
            let mut l = List::new();
            l.set_paint(&Paint {
                color: half,
                ..Paint::default()
            });
            draw(&mut l);
            let px = play_list(&l, 80, 80);
            // half red at most: no pixel blended twice
            let max = px.iter().map(|p| p >> 16 & 255).max().unwrap();
            assert!((120..=129).contains(&max), "{name}: {max}");
        }
        // a filled circle of radius 20: pi r^2 at full red
        let mut l = List::new();
        l.set_paint(&Paint {
            color: 0xffff_0000,
            ..Paint::default()
        });
        l.oval(20.0, 20.0, 60.0, 60.0);
        let ink = red(&play_list(&l, 80, 80));
        let want = core::f32::consts::PI * 400.0;
        assert!((ink - want).abs() / want < 0.01, "{ink}");
        // a hairline (width 0): one pixel wide
        let mut l = List::new();
        l.set_paint(&Paint {
            color: 0xffff_0000,
            style: Style::Stroke,
            ..Paint::default()
        });
        l.line(10.0, 20.5, 50.0, 20.5);
        let px = play_list(&l, 80, 80);
        assert!((red(&px) - 40.0).abs() < 1.0, "{}", red(&px));
        assert_eq!(px[20 * 80 + 30], 0xff0000);
    }

    #[test]
    fn clip_and_restore() {
        let mut l = List::new();
        l.set_paint(&Paint {
            color: 0xffff_0000,
            ..Paint::default()
        });
        l.save();
        l.clip_rect(10.0, 10.0, 20.0, 20.0);
        l.rect(0.0, 0.0, 40.0, 40.0);
        l.fill_rect(0, 0, 40, 40, 0xff00_ff00);
        // a clipped clear stays a clear of the clip, nothing dropped
        l.clear(0xff00_00ff);
        l.text(0, 30, 30, 0xffff_ffff, "H");
        l.restore();
        l.rect(30.0, 30.0, 32.0, 32.0);
        let px = play_list(&l, 40, 40);
        assert_eq!(px[15 * 40 + 15] & 0xffff, px[15 * 40 + 15] & 0xffff);
        let outside = |x: usize, y: usize| px[y * 40 + x];
        assert_eq!((outside(5, 5), outside(25, 15), outside(15, 25)), (0, 0, 0));
        assert_eq!(outside(31, 31), 0xff0000);
        assert_ne!(px[15 * 40 + 15], 0);
        // the white H inside the clip only
        assert!(
            px.iter().enumerate().all(|(i, &p)| p != 0xffffff
                || (10..20).contains(&(i % 40)) && (10..20).contains(&(i / 40)))
        );
        assert_eq!(l.words()[0], op::PAINT);
    }

    fn red_paint() -> Paint {
        Paint {
            color: 0xffff_0000,
            ..Paint::default()
        }
    }

    #[test]
    fn matrix_moves_shapes() {
        // moved by whole pixels: the same pixels, crisp
        let mut l = List::new();
        l.set_paint(&red_paint());
        l.save();
        l.translate(5.0, 7.0);
        l.rect(0.0, 0.0, 10.0, 10.0);
        l.restore();
        // the matrix back: at its own place
        l.rect(30.0, 30.0, 32.0, 32.0);
        let px = play_list(&l, 40, 40);
        let at = |x: usize, y: usize| px[y * 40 + x];
        assert_eq!(
            (at(5, 7), at(14, 16), at(4, 7), at(15, 16)),
            (0xff0000, 0xff0000, 0, 0)
        );
        assert_eq!((at(31, 31), at(36, 38)), (0xff0000, 0));
        assert_eq!(red(&px), 104.0);
        // twice the size from (0, 0): a circle of radius 20, round
        let mut l = List::new();
        l.set_paint(&red_paint());
        l.scale(2.0, 2.0);
        l.oval(10.0, 10.0, 30.0, 30.0);
        let want = core::f32::consts::PI * 400.0;
        let ink = red(&play_list(&l, 80, 80));
        assert!((ink - want).abs() / want < 0.01, "{ink}");
        // a quarter turn about (20, 20): 20 x 10 becomes 10 x 20, on the
        // pixels
        let mut l = List::new();
        l.set_paint(&red_paint());
        l.translate(20.0, 20.0);
        l.rotate(90.0);
        l.translate(-20.0, -20.0);
        l.rect(10.0, 15.0, 30.0, 25.0);
        l.fill_rect(10, 15, 20, 10, 0xff00_00ff);
        let px = play_list(&l, 40, 40);
        let at = |x: usize, y: usize| px[y * 40 + x];
        // the FILL_RECT went the same way, over it
        assert_eq!(
            (at(15, 10), at(24, 29), at(14, 20), at(20, 9)),
            (0xff, 0xff, 0, 0)
        );
        assert_eq!(px.iter().filter(|p| **p == 0xff).count(), 200);
        // turned by 30 degrees: the same area
        let mut l = List::new();
        l.set_paint(&red_paint());
        l.translate(40.0, 40.0);
        l.rotate(30.0);
        l.rect(-20.0, -10.0, 20.0, 10.0);
        let ink = red(&play_list(&l, 80, 80));
        assert!((ink - 800.0).abs() < 4.0, "{ink}");
        // a matrix that flattens everything: nothing, and no fault
        let mut l = List::new();
        l.set_paint(&red_paint());
        l.scale(0.0, 1.0);
        l.rect(0.0, 0.0, 10.0, 10.0);
        l.text(0, 10, 10, 0xffff_ffff, "a");
        l.fill_rect(0, 0, 5, 5, 0xffff_ffff);
        l.translate(f32::NAN, 0.0);
        assert!(play_list(&l, 20, 20).iter().all(|p| *p == 0));
        assert_eq!(l.words().iter().filter(|w| **w == op::CONCAT).count(), 1);
        // a clear under a matrix covers the screen all the same, and
        // keeps what came before it (the matrix)
        let mut l = List::new();
        l.translate(10.0, 0.0);
        l.clear(0xff00_ff00);
        l.fill_rect(0, 0, 1, 1, 0xffff_0000);
        let px = play_list(&l, 20, 2);
        assert_eq!((px[0], px[10], px[11]), (0x00ff00, 0xff0000, 0x00ff00));
    }

    #[test]
    fn matrix_strokes_and_clips() {
        let stroke = |width: f32| Paint {
            style: Style::Stroke,
            width,
            ..red_paint()
        };
        // twice the size: a stroke twice as wide
        let mut l = List::new();
        l.set_paint(&stroke(2.0));
        l.scale(2.0, 2.0);
        l.line(5.0, 10.0, 25.0, 10.0);
        let ink = red(&play_list(&l, 80, 40));
        assert!((ink - 160.0).abs() < 1.0, "{ink}");
        // a hairline stays a pixel
        let mut l = List::new();
        l.set_paint(&stroke(0.0));
        l.scale(4.0, 4.0);
        l.line(2.0, 2.625, 12.0, 2.625);
        let px = play_list(&l, 80, 40);
        assert!((red(&px) - 40.0).abs() < 1.0, "{}", red(&px));
        assert_eq!(px[10 * 80 + 20], 0xff0000);
        // three times as tall only: a line across is 6 thick, one down
        // still 2 (its ends where the matrix puts them)
        let mut l = List::new();
        l.set_paint(&stroke(2.0));
        l.scale(1.0, 3.0);
        l.line(10.0, 5.0, 30.0, 5.0);
        l.line(50.0, 2.0, 50.0, 12.0);
        let px = play_list(&l, 80, 40);
        let at = |x: usize, y: usize| px[y * 80 + x];
        assert_eq!(
            (at(20, 12), at(20, 17), at(20, 11), at(20, 18)),
            (0xff0000, 0xff0000, 0, 0)
        );
        assert_eq!(
            (at(49, 20), at(50, 20), at(48, 20), at(51, 20)),
            (0xff0000, 0xff0000, 0, 0)
        );
        assert!((red(&px) - (120.0 + 60.0)).abs() < 1.0, "{}", red(&px));
        // round joins and caps under it: an ellipse's worth, no holes
        let mut l = List::new();
        l.set_paint(&Paint {
            cap: Cap::Round,
            join: Join::Round,
            color: 0x80ff_0000,
            ..stroke(4.0)
        });
        l.scale(1.0, 2.0);
        l.path(
            false,
            &[verb::MOVE, verb::LINE, verb::LINE],
            &[10.0, 5.0, 40.0, 5.0, 40.0, 15.0],
        );
        let px = play_list(&l, 60, 40);
        let max = px.iter().map(|p| p >> 16 & 255).max().unwrap();
        assert!((120..=129).contains(&max), "{max}");
        // 40 of line 4 wide (156: the corner counted once), half a disk
        // of radius 2 at each end, a quarter at the corner's outside,
        // all twice as tall
        let want = (156.0 + core::f32::consts::PI * 5.0) * 2.0 * 128.0 / 255.0;
        assert!((red(&px) - want).abs() < 3.0, "{} {want}", red(&px));
        // a clip moves with the matrix; turned, the box around it
        let mut l = List::new();
        l.set_paint(&red_paint());
        l.translate(10.0, 10.0);
        l.clip_rect(0.0, 0.0, 5.0, 5.0);
        l.rect(-100.0, -100.0, 100.0, 100.0);
        let px = play_list(&l, 40, 40);
        assert_eq!(red(&px), 25.0);
        assert_eq!(px[12 * 40 + 12], 0xff0000);
        // a gradient moves along with what it fills
        let stops = [(0xffff_0000, 0.0), (0xff00_00ff, 1.0)];
        let mut l = List::new();
        l.set_paint(&Paint::default());
        l.set_gradient(Some((0.0, 0.0, 10.0, 0.0, &stops)));
        l.rect(0.0, 0.0, 10.0, 4.0);
        l.translate(20.0, 0.0);
        l.rect(0.0, 0.0, 10.0, 4.0);
        // turned a quarter: it runs down
        l.translate(20.0, 0.0);
        l.rotate(90.0);
        l.rect(0.0, -4.0, 10.0, 0.0);
        let px = play_list(&l, 60, 10);
        for x in 0..10 {
            assert_eq!(px[60 + x], px[60 + 20 + x]);
        }
        assert_ne!(px[60 + 1], px[60 + 8]);
        let down = |y: usize| px[y * 60 + 41];
        assert!(
            down(0) >> 16 & 255 > 200 && down(9) & 255 > 200,
            "{:x} {:x}",
            down(0),
            down(9)
        );
        assert_eq!(px[60 + 40], px[60 + 43]);
    }

    #[test]
    fn matrix_moves_text_and_images() {
        let lit = |px: &[u32]| px.iter().map(|p| (p & 255) as f32 / 255.0).sum::<f32>();
        // moved: the same pixels as drawn there
        let mut a = List::new();
        a.text(13, 34, 20, 0xffff_ffff, "Hg");
        let mut b = List::new();
        b.translate(10.0, 4.0);
        b.text(3, 30, 20, 0xffff_ffff, "Hg");
        let (pa, pb) = (play_list(&a, 60, 60), play_list(&b, 60, 60));
        assert_eq!(pa, pb);
        // twice the size: as text of twice the size
        let mut a = List::new();
        a.text(6, 60, 40, 0xffff_ffff, "Hg");
        let mut b = List::new();
        b.scale(2.0, 2.0);
        b.text(3, 30, 20, 0xffff_ffff, "Hg");
        assert_eq!(play_list(&a, 80, 80), play_list(&b, 80, 80));
        // a quarter turn about its start: as much ink, now going down
        // from there
        let mut b = List::new();
        b.translate(30.0, 5.0);
        b.rotate(90.0);
        b.text(0, 0, 20, 0xffff_ffff, "Hg");
        let pb = play_list(&b, 60, 60);
        let (ia, ib) = (lit(&pa), lit(&pb));
        assert!((ia - ib).abs() / ia < 0.03, "{ia} {ib}");
        let ink_in = |x: core::ops::Range<usize>, y: core::ops::Range<usize>| {
            y.flat_map(|y| x.clone().map(move |x| (x, y)))
                .filter(|&(x, y)| pb[y * 60 + x] != 0)
                .count()
        };
        // the H's stems run across now, above the baseline: to its right
        assert!(ink_in(30..50, 5..40) > 100);
        assert_eq!(ink_in(0..22, 0..60) + ink_in(52..60, 0..60), 0);
        // turned a little: about as much ink, clipped where the clip is
        let mut b = List::new();
        b.clip_rect(0.0, 0.0, 60.0, 30.0);
        b.translate(13.0, 34.0);
        b.rotate(-20.0);
        b.text(0, 0, 20, 0xffff_ffff, "Hg");
        let pb = play_list(&b, 60, 60);
        assert!(pb[30 * 60..].iter().all(|p| *p == 0));
        assert!(lit(&pb) > ia * 0.7, "{}", lit(&pb));

        // an image: red | blue, 2 x 1, drawn 8 x 4
        let img = Arc::new(Image::new(2, 1, vec![0xffff0000, 0xff0000ff]));
        // moved by whole pixels: an image still
        let mut l = List::new();
        l.translate(4.0, 2.0);
        l.image(&img, 0, 0, 8, 4);
        let mut images = 0;
        l.render(20, 20, &mut Scratch::default(), |d| {
            images += matches!(
                d,
                Draw::Image {
                    x: 4,
                    y: 2,
                    w: 8,
                    h: 4,
                    ..
                }
            ) as u32;
        });
        assert_eq!(images, 1);
        // a quarter turn: red above blue, 4 x 8
        let mut l = List::new();
        l.translate(10.0, 2.0);
        l.rotate(90.0);
        l.image(&img, 0, 0, 8, 4);
        let px = play_list(&l, 20, 20);
        let at = |x: usize, y: usize| px[y * 20 + x];
        // (its ends as they are, the middle mixed: bilinear)
        assert_eq!((at(6, 2), at(9, 9)), (0xff0000, 0xff));
        assert!(at(9, 5) >> 16 > at(9, 5) & 255, "{:x}", at(9, 5));
        assert!(at(6, 6) >> 16 < at(6, 6) & 255, "{:x}", at(6, 6));
        assert_eq!((at(5, 4), at(10, 4), at(7, 1), at(7, 10)), (0, 0, 0, 0));
        // half a pixel over: its edges at half coverage
        let mut l = List::new();
        l.translate(4.5, 0.0);
        l.image(&img, 0, 0, 8, 4);
        let px = play_list(&l, 20, 4);
        assert_eq!(px[20 + 6], 0xff0000);
        assert!((px[20 + 4] >> 16).abs_diff(128) < 3, "{:x}", px[20 + 4]);
        assert!((px[20 + 12] & 255).abs_diff(128) < 3, "{:x}", px[20 + 12]);
    }

    #[test]
    fn nodes_draw_their_lists_in_their_boxes() {
        const RED: u32 = 0xffff_0000;
        const BLUE: u32 = 0xff00_00ff;
        // a child that fills more than its box, restores what it didn't
        // save and leaves a clip behind
        let mut child = List::new();
        child.restore();
        child.fill_rect(-5, -5, 100, 100, RED);
        child.save();
        child.clip_rect(0.0, 0.0, 1.0, 1.0);
        // its own child, by id
        let mut inner = List::new();
        inner.fill_rect(0, 0, 2, 2, BLUE);
        let mut parent = List::new();
        parent.node(7);
        parent.fill_rect(0, 0, 1, 1, BLUE);
        let mut frame = List::new();
        frame.clear(0xff00_0000);
        frame.save();
        frame.translate(2.0, 0.0);
        frame.node(1);
        // not in the table: nothing
        frame.node(99);
        frame.restore();
        frame.fill_rect(30, 0, 1, 1, BLUE);
        let node = |list: List, x, y, width, height, clip| {
            Node::new(Arc::new(list), x, y, width, height, clip)
        };
        let mut nodes = BTreeMap::new();
        nodes.insert(1, node(parent, 4, 4, 20, 20, false));
        nodes.insert(7, node(child, 3, 3, 4, 4, true));
        nodes.insert(8, node(inner, 0, 0, 2, 2, true));
        frame.set_nodes(nodes);
        let px = play_list(&frame, 32, 16);
        let at = |x: usize, y: usize| px[y * 32 + x];
        // the child's box: frame +2, parent +4, child +3 = (9, 7), 4 x 4
        assert_eq!(at(9, 7), RED & 0xff_ffff);
        assert_eq!(at(12, 10), RED & 0xff_ffff);
        assert_eq!(at(8, 7), 0);
        assert_eq!(at(13, 10), 0);
        assert_eq!(at(9, 6), 0);
        // the parent goes on after it, in its own place; the frame after
        // the parent, its translation restored and no clip left
        assert_eq!(at(6, 4), BLUE & 0xff_ffff);
        assert_eq!(at(30, 0), BLUE & 0xff_ffff);
        // a node that draws itself ends
        let mut again = List::new();
        again.fill_rect(0, 0, 1, 1, RED);
        again.node(1);
        let mut frame = List::new();
        frame.clear(0xff00_0000);
        frame.node(1);
        let mut nodes = BTreeMap::new();
        nodes.insert(1, node(again, 1, 0, 8, 8, false));
        frame.set_nodes(nodes);
        let px = play_list(&frame, 80, 1);
        assert_eq!(px[1], RED & 0xff_ffff);
        assert_eq!(px[NODE_DEPTH], RED & 0xff_ffff);
        assert_eq!(px[NODE_DEPTH + 2], 0);
    }

    #[test]
    fn small_shapes_are_coverage() {
        // (what each op renders to: masks, triangles)
        let kinds = |l: &List| {
            let (mut masks, mut tris) = (0, 0);
            l.render(200, 200, &mut Scratch::default(), |d| match d {
                Draw::Mask { .. } => masks += 1,
                Draw::Tris { .. } => tris += 1,
                _ => {}
            });
            (masks, tris)
        };
        let paint = |style| Paint {
            color: 0xff00_8040,
            style,
            width: 2.0,
            ..Paint::default()
        };
        // a dot, a ring, a small round box filled and outlined, a small
        // convex path: one coverage each
        let mut l = List::new();
        l.set_paint(&paint(Style::Fill));
        l.oval(10.0, 10.0, 30.0, 30.0);
        l.round_rect(40.0, 10.0, 90.0, 40.0, 6.0, 6.0);
        l.set_paint(&paint(Style::Stroke));
        l.oval(10.0, 50.0, 30.0, 70.0);
        l.round_rect(40.0, 50.0, 90.0, 80.0, 6.0, 6.0);
        l.set_paint(&paint(Style::Fill));
        let (verbs, pts) = circle_path(150.0, 30.0, 12.0);
        l.path(false, &verbs, &pts);
        assert_eq!(kinds(&l), (5, 0));
        // larger: triangles; a gradient's: triangles
        let mut l = List::new();
        l.set_paint(&paint(Style::Fill));
        l.oval(10.0, 10.0, 110.0, 110.0);
        l.set_gradient(Some((
            0.0,
            0.0,
            20.0,
            0.0,
            &[(0xff00_0000, 0.0), (0xffff_ffff, 1.0)],
        )));
        l.oval(120.0, 10.0, 140.0, 30.0);
        assert_eq!(kinds(&l), (0, 2));
        // a dot kept while out of sight (a view sliding in from off the
        // screen) is drawn once it comes in
        let mut sc = Scratch::default();
        let frame = |dy: f32| {
            let mut l = List::new();
            l.translate(0.0, dy);
            l.set_paint(&paint(Style::Fill));
            l.oval(10.0, 10.0, 30.0, 30.0);
            l
        };
        for _ in 0..3 {
            let mut px = vec![0u32; 40 * 40];
            frame(300.0).play_with(&mut Surface::new(&mut px, 40, 40, 40).unwrap(), &mut sc);
            assert!(px.iter().all(|&p| p == 0));
        }
        let mut px = vec![0u32; 40 * 40];
        frame(0.0).play_with(&mut Surface::new(&mut px, 40, 40, 40).unwrap(), &mut sc);
        assert_eq!(px[20 * 40 + 20] & 0xff_ffff, 0x008040);
        // the dot's coverage is the circle's area, to a hundredth
        let mut l = List::new();
        l.set_paint(&Paint {
            color: 0xffff_0000,
            ..Paint::default()
        });
        l.oval(10.0, 10.0, 30.0, 30.0);
        let area = red(&play_list(&l, 40, 40));
        let want = core::f32::consts::PI * 100.0;
        assert!((area - want).abs() < want / 100.0, "{area} of {want}");
    }

    #[test]
    fn nodes_outside_the_clip_are_not_played() {
        // a column of 1000 nodes (a view's box clips what is in it), 8
        // pixels apart: only the two in a 16-pixel-high target are played,
        // the rest not walked into (no draws, their lists' ops not read)
        let mut row = List::new();
        row.fill_rect(0, 0, 4, 8, 0xffff_0000);
        row.round_rect(0.0, 0.0, 4.0, 8.0, 2.0, 2.0);
        let row = Arc::new(row);
        let mut column = List::new();
        let mut nodes = BTreeMap::new();
        for i in 0..1000 {
            column.node(i);
            nodes.insert(i, Node::new(row.clone(), 0, i as i32 * 8, 4, 8, true));
        }
        let mut frame = column.clone();
        frame.set_nodes(nodes.clone());
        let mut draws = 0;
        frame.render(4, 16, &mut Scratch::default(), |_| draws += 1);
        // (each row: its rectangle and its round one)
        assert_eq!(draws, 4);
        // the column turned a quarter back, a row of them: the same (the
        // box around a turned box cut)
        let mut turned = List::new();
        turned.rotate(-90.0);
        turned.translate(-4.0, 0.0);
        turned.node(5000);
        nodes.insert(5000, Node::new(Arc::new(column), 0, 0, 4, 8000, true));
        turned.set_nodes(nodes);
        let mut draws = 0;
        turned.render(16, 4, &mut Scratch::default(), |_| draws += 1);
        assert_eq!(draws, 4);
    }

    #[test]
    fn surfaces_draw_the_players_pictures() {
        const WHITE: u32 = 0xffff_ffff;
        // 1: 2 x 2, opaque (its alpha bytes aren't read), a row of 3 words;
        // 2: 2 x 1, premultiplied: half red, nothing
        let one = [0x00ff_0000, 0x0000_ff00, 9, 0x0000_00ff, 0x00ff_ff00, 9];
        let two = [0x8080_0000, 0];
        let pictures = |id: u32| match id {
            1 => Picture::new(&one, 2, 2, 3, true),
            2 => Picture::new(&two, 2, 1, 2, false),
            _ => None,
        };
        let play = |l: &List, w: usize, h: usize| {
            let mut px = vec![0u32; w * h];
            let mut s = Surface::new(&mut px, w, h, w).unwrap();
            l.play_over(&mut s, &mut Scratch::default(), &pictures);
            px
        };
        let mut l = List::new();
        l.clear(WHITE);
        // as it is; twice the size, its right half past the clip; over
        // white; one the player doesn't have
        l.surface(1, 1, 1, 2, 2);
        l.save();
        l.clip_rect(0.0, 0.0, 6.0, 8.0);
        l.surface(1, 4, 0, 4, 4);
        l.restore();
        l.surface(2, 0, 4, 2, 1);
        l.surface(3, 0, 0, 8, 8);
        let px = play(&l, 8, 6);
        let at = |x: usize, y: usize| px[y * 8 + x];
        assert_eq!((at(1, 1), at(2, 1)), (0xff0000, 0x00ff00));
        assert_eq!((at(1, 2), at(2, 2)), (0x0000ff, 0xffff00));
        assert_eq!(
            (at(0, 1), at(3, 1), at(1, 3)),
            (0xffffff, 0xffffff, 0xffffff)
        );
        assert_eq!(
            (at(4, 0), at(5, 1), at(4, 2), at(5, 3)),
            (0xff0000, 0xff0000, 0x0000ff, 0x0000ff)
        );
        assert_eq!((at(6, 0), at(7, 3)), (0xffffff, 0xffffff));
        // half red over white, nothing over white
        assert_eq!((at(0, 4), at(1, 4)), (0xff7f7f, 0xffffff));
        // plays without the pictures: only the clear
        assert!(play_list(&l, 8, 6).iter().all(|&p| p == 0xffffff));
        // in a node that fades: half of it over black
        let mut inner = List::new();
        inner.surface(1, 0, 0, 2, 2);
        let mut frame = List::new();
        frame.clear(0xff00_0000);
        frame.node(1);
        let mut node = Node::new(Arc::new(inner), 3, 1, 2, 2, true);
        node.alpha = 128;
        frame.set_nodes(BTreeMap::from([(1, node.clone())]));
        let px = play(&frame, 8, 4);
        assert_eq!((px[8 + 3], px[8 + 4], px[8 + 2]), (0x7f0000, 0x007f00, 0));
        // under a matrix off the grid: a shape filled with it, each pixel
        // the picture's under its centre
        node.alpha = 255;
        node.matrix = Matrix::scale(2.25, 2.25);
        node.clip = false;
        frame.set_nodes(BTreeMap::from([(1, node)]));
        let mut fills = 0;
        frame.render(16, 8, &mut Scratch::default(), |d| {
            if let Draw::Tris {
                fill: Fill::Surface(1, ..),
                ..
            } = d
            {
                fills += 1;
            }
        });
        assert_eq!(fills, 1);
        let px = play(&frame, 16, 8);
        let at = |x: usize, y: usize| px[y * 16 + x];
        // the box is 4.5 x 4.5 from (3, 1): its quarters, the most of each
        // (bilinear: mixed towards the middle)
        let most = |p: u32| {
            let (r, g, b) = (p >> 16 & 255, p >> 8 & 255, p & 255);
            if r > 0x80 && g > 0x80 {
                'y'
            } else if r > g && r > b {
                'r'
            } else if g > b {
                'g'
            } else {
                'b'
            }
        };
        assert_eq!(
            [at(4, 2), at(6, 2), at(4, 4), at(6, 4)].map(most),
            ['r', 'g', 'b', 'y']
        );
        assert_eq!((at(2, 2), at(9, 2), at(4, 7)), (0, 0, 0));
        // a list that ends in the op's middle draws what came before
        let cut = List {
            words: vec![op::CLEAR, WHITE, op::SURFACE, 1, 0, 0],
            ..List::new()
        };
        assert!(play(&cut, 2, 2).iter().all(|&p| p == 0xffffff));
    }

    #[test]
    fn nodes_move_scale_and_fade() {
        const RED: u32 = 0xffff_0000;
        let img = Arc::new(Image::new(1, 1, vec![0xffff_ffff]));
        // a 4 x 4 box of red at (10, 10), a white image in its corner
        let frame = |matrix: Matrix, alpha: u8, outer: u8| {
            let mut child = List::new();
            child.fill_rect(0, 0, 4, 4, RED);
            child.image(&img, 0, 0, 1, 1);
            let mut parent = List::new();
            parent.node(2);
            let mut frame = List::new();
            frame.clear(0xff00_0000);
            frame.node(1);
            let mut nodes = BTreeMap::new();
            let mut p = Node::new(Arc::new(parent), 0, 0, 32, 32, true);
            p.alpha = outer;
            let mut c = Node::new(Arc::new(child), 10, 10, 4, 4, true);
            (c.matrix, c.alpha) = (matrix, alpha);
            nodes.insert(1, p);
            nodes.insert(2, c);
            frame.set_nodes(nodes);
            frame
        };
        let red = |px: &[u32], x: usize, y: usize| px[y * 32 + x] >> 16;
        // as it is
        let px = play_list(&frame(Matrix::IDENTITY, 255, 255), 32, 32);
        assert_eq!((px[10 * 32 + 10], px[10 * 32 + 11]), (0xffffff, 0xff0000));
        assert_eq!((red(&px, 13, 13), red(&px, 14, 13)), (255, 0));
        // moved by whole pixels: the same rectangle and image, there
        let moved = frame(Matrix::translate(3.0, -2.0), 255, 255);
        let (mut rects, mut images) = (0, 0);
        moved.render(32, 32, &mut Scratch::default(), |d| match d {
            Draw::FillRect { rect, .. } => {
                rects += (rect == IRect::of(13, 8, 17, 12)) as u32;
            }
            Draw::Image { x: 13, y: 8, .. } => images += 1,
            _ => {}
        });
        assert_eq!((rects, images), (1, 1));
        // twice as large about its middle: (8, 8) .. (16, 16), box and all
        let m = Matrix::translate(2.0, 2.0)
            .concat(&Matrix::scale(2.0, 2.0))
            .concat(&Matrix::translate(-2.0, -2.0));
        let px = play_list(&frame(m, 255, 255), 32, 32);
        assert_eq!((red(&px, 8, 12), red(&px, 15, 15)), (255, 255));
        assert_eq!((red(&px, 7, 12), red(&px, 16, 15)), (0, 0));
        assert_eq!(px[9 * 32 + 9], 0xffffff);
        // half there: the rectangle and the image over black; in a node
        // half there itself, a quarter
        let px = play_list(&frame(Matrix::IDENTITY, 128, 255), 32, 32);
        assert!(
            red(&px, 12, 12).abs_diff(128) <= 1,
            "{:x}",
            px[12 * 32 + 12]
        );
        let w = px[10 * 32 + 10];
        assert!((w & 255).abs_diff(128) <= 2 && (w >> 16) > 190, "{w:x}");
        let px = play_list(&frame(m, 128, 128), 32, 32);
        assert!(red(&px, 14, 14).abs_diff(64) <= 1, "{:x}", px[14 * 32 + 14]);
        // not at all
        let px = play_list(&frame(m, 0, 255), 32, 32);
        assert!(px.iter().all(|p| *p == 0));
    }

    #[test]
    fn shapes_are_kept_between_frames() {
        // a frame: a card that stays, and something that turns
        let frame = |turn: f32, color: u32| {
            let mut l = List::new();
            l.clear(rgb(0, 0, 0));
            l.save();
            l.translate(30.0, 30.0);
            l.rotate(20.0);
            l.set_paint(&Paint {
                color,
                ..Paint::default()
            });
            l.round_rect(-20.0, -12.0, 20.0, 12.0, 4.0, 4.0);
            // a bent stroke: coverage
            l.scale(2.0, 0.5);
            l.set_paint(&Paint {
                color: rgb(0, 255, 0),
                style: Style::Stroke,
                width: 3.0,
                ..Paint::default()
            });
            l.oval(-8.0, -8.0, 8.0, 8.0);
            l.fill_rect(-2, -2, 4, 4, rgb(0, 0, 255));
            l.text(-6, 30, 12, rgb(255, 255, 255), "ab");
            l.restore();
            l.save();
            l.translate(70.0, 30.0);
            l.rotate(turn);
            l.set_paint(&Paint {
                color: rgb(255, 255, 0),
                ..Paint::default()
            });
            l.rect(-10.0, -10.0, 10.0, 10.0);
            l.restore();
            l
        };
        let fresh = |l: &List| play_list(l, 100, 60);
        let mut sc = Scratch::default();
        let mut kept = |l: &List| {
            let mut px = vec![0u32; 100 * 60];
            l.play_with(&mut Surface::new(&mut px, 100, 60, 100).unwrap(), &mut sc);
            px
        };
        let red = rgb(255, 0, 0);
        for (i, (turn, color)) in [
            (0.0, red),
            (5.0, red),
            (10.0, red),
            (15.0, rgb(0, 255, 255)),
            (15.0, red),
        ]
        .into_iter()
        .enumerate()
        {
            let l = frame(turn, color);
            assert!(kept(&l) == fresh(&l), "frame {i}");
        }
        // the card, the stroke and the rectangle under the matrix, and the
        // square that stayed for the last two frames (text under it is the
        // player's: `Draw::Glyphs`)
        assert_eq!(sc.cache().len(), 4);
        // gone after a frame that didn't draw them
        let mut empty = List::new();
        empty.clear(0);
        for _ in 0..2 {
            empty.play_with(
                &mut Surface::new(&mut [0u32; 16], 4, 4, 4).unwrap(),
                &mut sc,
            );
        }
        assert!(sc.cache().is_empty());
    }

    /// A shape that moves by whole pixels, or is drawn in several places,
    /// is the kept one: the same pixels as made anew, cut by its clip or
    /// not.
    #[test]
    fn kept_shapes_move() {
        let stops = [(0xffff_0000, 0.0), (0xff00_00ff, 1.0)];
        let frame = |at: f32| {
            let mut l = List::new();
            l.clear(rgb(0, 0, 40));
            l.clip_rect(4.0, 6.0, 96.0, 54.0);
            for (i, x) in [8.0, 52.0].into_iter().enumerate() {
                l.save();
                l.translate(x, at + 9.0 * i as f32);
                // (a view's box: it cuts the card's fringe)
                l.clip_rect(0.0, 0.0, 36.0, 20.0);
                l.set_paint(&Paint {
                    color: rgb(200, 60 * i as u8, 0),
                    ..Paint::default()
                });
                l.round_rect(0.0, 0.0, 36.0, 20.0, 5.0, 5.0);
                l.set_paint(&Paint::default());
                l.set_gradient(Some((2.0, 0.0, 30.0, 0.0, &stops)));
                l.path(
                    false,
                    &[verb::MOVE, verb::LINE, verb::LINE, verb::LINE],
                    &[4.0, 3.0, 30.0, 6.0, 12.0, 17.0, 20.0, 2.0],
                );
                l.set_gradient(None);
                l.set_paint(&Paint {
                    color: rgb(255, 255, 255),
                    style: Style::Stroke,
                    width: 2.0,
                    ..Paint::default()
                });
                l.oval(22.0, 8.0, 34.0, 18.0);
                l.restore();
            }
            l
        };
        let mut sc = Scratch::default();
        for (i, at) in [
            10.0, 10.0, 10.0, 13.0, 21.0, -3.0, -4.0, 40.0, 41.0, 12.5, 12.5, 10.0, 11.0, 9.0,
        ]
        .into_iter()
        .enumerate()
        {
            let l = frame(at);
            let mut px = vec![0u32; 100 * 60];
            l.play_with(&mut Surface::new(&mut px, 100, 60, 100).unwrap(), &mut sc);
            assert!(px == play_list(&l, 100, 60), "frame {i}");
            // the card, the path and the oval, once for the two places
            // (and again while half a pixel off)
            if i >= 2 {
                assert_eq!(sc.cache().len(), 3, "frame {i}");
            }
        }
        // the kept ones come with their numbers, wherever they are
        let mut ids = [Vec::new(), Vec::new()];
        for (n, at) in [17.0, 25.0].into_iter().enumerate() {
            frame(at).render(100, 60, &mut sc, |d| match d {
                Draw::Tris { id, dx, dy, .. } | Draw::Mask { id, dx, dy, .. } => {
                    ids[n].push(id);
                    assert_eq!((dx - 8) % 44, 0);
                    assert!(dy == at as i32 || dy == at as i32 + 9);
                }
                _ => {}
            });
        }
        assert_eq!(ids[0].len(), 6);
        assert!(ids[0].iter().all(|&id| id != 0));
        assert_eq!(ids[0], ids[1]);
        assert_eq!(ids[0][..3], ids[0][3..]);
    }

    #[test]
    fn gradients() {
        let mut l = List::new();
        l.set_paint(&Paint::default());
        let stops = [(0xffff_0000, 0.0), (0xff00_00ff, 1.0)];
        l.set_gradient(Some((10.0, 0.0, 90.0, 0.0, &stops)));
        l.rect(0.0, 0.0, 100.0, 10.0);
        // again: not recorded twice
        let n = l.words().len();
        l.set_gradient(Some((10.0, 0.0, 90.0, 0.0, &stops)));
        assert_eq!(l.words().len(), n);
        l.set_gradient(None);
        l.rect(0.0, 10.0, 100.0, 20.0);
        let px = play_list(&l, 100, 20);
        let at = |x: usize| px[5 * 100 + x];
        // clamped before and after, the middle between
        assert_eq!((at(2), at(97)), (0xff0000, 0x0000ff));
        let mid = at(50);
        assert!(
            (mid >> 16 & 255).abs_diff(128) < 4 && (mid & 255).abs_diff(128) < 4,
            "{mid:06x}"
        );
        // the paint's color again below (opaque black)
        assert_eq!(px[15 * 100 + 50], 0);
        // the paint's alpha applies to the gradient
        let mut l = List::new();
        l.clear(0xff00_0000);
        l.set_paint(&Paint {
            color: 0x8000_0000,
            ..Paint::default()
        });
        l.set_gradient(Some((0.0, 0.0, 1.0, 0.0, &[(0xffff_ffff, 0.0)])));
        l.rect(0.0, 0.0, 4.0, 4.0);
        assert_eq!(play_list(&l, 4, 4)[5], 0x808080);
    }

    /// A layer: drawn as one picture of its box, the same pixels as the
    /// node drawn as any other (half-transparent ones too); faded, its
    /// overlaps fade as one; kept while its lists stay, made again when
    /// one under it changes.
    #[test]
    fn layers_draw_one_picture() {
        let mut child = List::new();
        child.fill_rect(0, 0, 4, 4, 0xffff_0000);
        let mut inner = List::new();
        inner.fill_rect(0, 0, 6, 6, 0xff00_00ff);
        inner.fill_rect(5, 5, 3, 3, 0x8000_ff00);
        inner.node(2);
        let mut frame = List::new();
        frame.clear(0xffff_ffff);
        frame.node(1);
        let inner = Arc::new(inner);
        let tree = |layer: bool, alpha: u8, child: &Arc<List>| {
            let mut n = Node::new(inner.clone(), 2, 1, 8, 8, true);
            n.layer = layer;
            n.alpha = alpha;
            let c = Node::new(child.clone(), 4, 0, 4, 4, true);
            BTreeMap::from([(1, n), (2, c)])
        };
        let child = Arc::new(child);
        let mut f = frame.clone();
        f.set_nodes(tree(false, 255, &child));
        let plain = play_list(&f, 12, 10);
        f.set_nodes(tree(true, 255, &child));
        assert_eq!(play_list(&f, 12, 10), plain);
        // faded: the red over the blue isn't seen through
        f.set_nodes(tree(true, 128, &child));
        let px = play_list(&f, 12, 10);
        let at = |x: usize, y: usize| px[y * 12 + x];
        assert_eq!(at(7, 2), 0xff7f7f, "red, half");
        assert_eq!(at(3, 2), 0x7f7fff, "blue, half");
        f.set_nodes(tree(false, 128, &child));
        let px = play_list(&f, 12, 10);
        assert_ne!(
            px[2 * 12 + 7],
            0xff7f7f,
            "without a layer, the blue shows under"
        );
        // kept from frame to frame; made again for a new list under it
        let mut sc = Scratch::default();
        let mut images = Vec::new();
        for c in [child.clone(), child.clone(), Arc::new(List::new())] {
            let mut f = frame.clone();
            f.set_nodes(tree(true, 255, &c));
            f.render(12, 10, &mut sc, |d| {
                if let Draw::Image { image, .. } = d {
                    images.push(image.clone());
                }
            });
        }
        assert!(Arc::ptr_eq(&images[0], &images[1]));
        assert!(!Arc::ptr_eq(&images[1], &images[2]));
        assert_eq!(sc.layers.len(), 1);
        // a frame without it: dropped
        frame.render(12, 10, &mut sc, |_| {});
        assert!(sc.layers.is_empty());

        // a player that plays layers itself: told which, given its
        // picture, it draws that while the layer stays
        let mut sc = Scratch::default();
        let mut own = Scratch::default();
        let mut lists = Vec::new();
        for (k, c) in [child.clone(), child.clone(), Arc::new(List::new())]
            .into_iter()
            .enumerate()
        {
            let mut f = frame.clone();
            f.set_nodes(tree(true, 255, &c));
            let to_play = f.layers_to_play(
                Of::Frame {
                    width: 12,
                    height: 10,
                },
                &mut sc,
            );
            assert_eq!(to_play.len(), if k == 1 { 0 } else { 1 }, "frame {k}");
            for l in &to_play {
                assert_eq!((l.id, l.width, l.height), (1, 8, 8));
                let mut draws = 0;
                f.render_layer(l, &mut own, |d| {
                    // (in its own box: nothing past it)
                    if let Draw::FillRect { rect: r, .. } = d {
                        assert!(r.x0 >= 0 && r.y0 >= 0 && r.x1 <= 8 && r.y1 <= 8, "{r:?}");
                    }
                    draws += 1;
                });
                assert!(draws >= 2);
                f.set_layer(l, &mut sc, Arc::new(Image::elsewhere(8, 8)));
            }
            let mut drawn = None;
            f.render(12, 10, &mut sc, |d| {
                if let Draw::Image { image, x, y, .. } = d {
                    drawn = Some((image.clone(), x, y));
                }
            });
            let (image, x, y) = drawn.unwrap();
            assert!(image.is_elsewhere());
            assert_eq!((x, y), (2, 1));
            lists.push(image);
            if k == 2 {
                // the software player plays it itself, the same as ever
                let mut px = vec![0u32; 12 * 10];
                f.play_with(&mut Surface::new(&mut px, 12, 10, 12).unwrap(), &mut sc);
                assert_eq!(px, play_list(&f, 12, 10));
            }
        }
        assert!(Arc::ptr_eq(&lists[0], &lists[1]));
        // the software play's picture isn't the player's: played again
        let mut f = frame.clone();
        f.set_nodes(tree(true, 255, &child));
        assert_eq!(
            f.layers_to_play(
                Of::Frame {
                    width: 12,
                    height: 10
                },
                &mut sc
            )
            .len(),
            1
        );
    }

    #[test]
    fn a_render_past_its_work_is_told_once() {
        let mut sc = Scratch::default();
        let mut l = List::new();
        l.fill_rect(0, 0, 4, 4, 0xffff_0000);
        l.render(8, 8, &mut sc, |_| {});
        assert!(!sc.take_over());
        let mut l = List::new();
        for _ in 0..=WORK_MAX {
            l.fill_rect(0, 0, 1, 1, 0xffff_0000);
        }
        l.render(8, 8, &mut sc, |_| {});
        assert!(sc.work() > WORK_MAX);
        assert!(sc.take_over());
        // (asked: gone)
        assert!(!sc.take_over());
    }
}
