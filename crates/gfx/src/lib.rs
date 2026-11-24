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
//! Coordinates are pixels, `i32`, anything outside the surface clipped.
//!
//! The encoding is a stream of `u32` words: an op, then its operands.
//!
//! | op | operands |
//! |---|---|
//! | [`op::CLEAR`] | color |
//! | [`op::FILL_RECT`] | x, y, width, height, color |
//! | [`op::TEXT`] | x, y (the baseline), size (px per em), color, byte length, the UTF-8 bytes packed 4 a word (little-endian) |
//! | [`op::IMAGE`] | index (into the list's [`List::images`]), x, y, width, height |
//!
//! Text is drawn by `ferrite_text` (FreeType, the default font): each
//! glyph's coverage blended over what is there ([`Target::blend`]). An image
//! is scaled to width x height (nearest pixel) and blended by its alpha
//! (an opaque one simply copied); the list holds the images it draws.

#![no_std]

extern crate alloc;

use alloc::sync::Arc;
use alloc::vec::Vec;

/// The ops of a [`List`].
pub mod op {
    pub const CLEAR: u32 = 1;
    pub const FILL_RECT: u32 = 2;
    pub const TEXT: u32 = 3;
    pub const IMAGE: u32 = 4;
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

/// A recorded frame.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct List {
    words: Vec<u32>,
    /// what its IMAGE ops draw, each once
    images: Vec<Arc<Image>>,
}

impl List {
    pub const fn new() -> List {
        List {
            words: Vec::new(),
            images: Vec::new(),
        }
    }

    /// The images it draws (IMAGE's index).
    pub fn images(&self) -> &[Arc<Image>] {
        &self.images
    }

    /// Its encoding (the table in the module's header).
    pub fn words(&self) -> &[u32] {
        &self.words
    }

    pub fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    pub fn clear(&mut self, color: u32) {
        // everything before it is covered
        self.words.clear();
        self.images.clear();
        self.words.extend_from_slice(&[op::CLEAR, color]);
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

    /// Its ops in order; an undecodable one ends it there.
    pub fn ops(&self) -> Ops<'_> {
        Ops { list: self, at: 0 }
    }

    /// Play it into `s` (the software player).
    pub fn play(&self, s: &mut impl Target) {
        for op in self.ops() {
            match op {
                Op::Clear(c) => {
                    // over black
                    let c = blend(0, c, alpha(c)) | 0xff00_0000;
                    fill(s, 0, 0, i32::MAX, i32::MAX, c);
                }
                Op::FillRect { x, y, w, h, color } => fill(s, x, y, w, h, color),
                Op::Text {
                    x,
                    y,
                    px,
                    color,
                    text: t,
                } => text(s, x, y, px, color, t),
                Op::Image {
                    image: img,
                    x,
                    y,
                    w,
                    h,
                } => image(s, img, x, y, w, h),
            }
        }
    }
}

/// A decoded op of a [`List`] (the table in the module's header).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
}

/// [`List::ops`].
pub struct Ops<'a> {
    list: &'a List,
    at: usize,
}

impl<'a> Iterator for Ops<'a> {
    type Item = Op<'a>;

    fn next(&mut self) -> Option<Op<'a>> {
        let w = &self.list.words[..];
        let i = self.at;
        let arg = |k: usize| w.get(i + k).copied();
        let i32_ = |k: usize| arg(k).map(|v| v as i32);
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
                let words = w.get(i + 6..i + 6 + n.div_ceil(4))?;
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
const SPAN: usize = 256;

/// `img` scaled to `w` x `h` at (x, y), clipped: each target pixel takes
/// the source pixel its position falls in (16.16 fixed point, stepped: no
/// division per pixel, which the A9 does in software for 64 bits).
fn image(s: &mut impl Target, img: &Image, x: i32, y: i32, w: i32, h: i32) {
    if w <= 0 || h <= 0 {
        return;
    }
    let (sw, sh) = s.size();
    let clip = |v: i64, size: usize| v.clamp(0, size as i64);
    let (x, y, w, h) = (x as i64, y as i64, w as i64, h as i64);
    let (x0, x1) = (clip(x, sw), clip(x + w, sw));
    let (y0, y1) = (clip(y, sh), clip(y + h, sh));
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
            if img.opaque {
                for p in row.iter_mut() {
                    *p &= 0x00ff_ffff;
                }
            } else {
                let u = &mut under[..n];
                s.read(cx as usize, dy as usize, u);
                for (p, &b) in row.iter_mut().zip(u.iter()) {
                    *p = blend(b, *p & 0x00ff_ffff, (*p >> 24) as u8);
                }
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
        255 => color,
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
fn text(s: &mut impl Target, x: i32, y: i32, px: i32, color: u32, t: &str) {
    let a = alpha(color) as u32;
    if a == 0 {
        return;
    }
    let mut scaled = [0u8; SPAN];
    let (w, h) = s.size();
    ferrite_text::with(|e| {
        e.layout(t, px, |_, g, pen| {
            let gx = x as i64 + pen as i64 + g.left as i64;
            let gy = y as i64 - g.top as i64;
            let gw = g.width as i64;
            // the columns of the glyph on the surface
            let c0 = (-gx).clamp(0, gw);
            let c1 = (w as i64 - gx).clamp(0, gw);
            if c0 >= c1 {
                return;
            }
            for r in 0..g.rows as i64 {
                let row = gy + r;
                if row < 0 || row >= h as i64 {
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

/// A rectangle in `color` (blended by its alpha), clipped to `t`.
fn fill(t: &mut impl Target, x: i32, y: i32, width: i32, height: i32, color: u32) {
    let (w, h) = t.size();
    let clip = |v: i64, size: usize| v.clamp(0, size as i64) as usize;
    let (x0, x1) = (clip(x as i64, w), clip(x as i64 + width as i64, w));
    let (y0, y1) = (clip(y as i64, h), clip(y as i64 + height as i64, h));
    if x0 >= x1 || y0 >= y1 {
        return;
    }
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
            images: Vec::new(),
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
            images: Vec::new(),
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
        assert_eq!(s.get(0, 1), 0xff0000);
        // blue at alpha 128 over white
        assert_eq!(s.get(1, 1), 0x7f7fff);
        assert_eq!((s.get(2, 2), s.get(3, 2)), (0x7f7fff, 0xffffff));
        assert_eq!((s.get(0, 0), s.get(0, 3)), (0xffffff, 0xffffff));
        assert_eq!(
            (s.get(6, 0), s.get(7, 0), s.get(5, 0)),
            (0x00ff00, 0x00ff00, 0xffffff)
        );
        // a bad index ends the list
        let bad = List {
            words: vec![op::IMAGE, 5, 0, 0, 1, 1, op::CLEAR, 1],
            images: Vec::new(),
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
}
