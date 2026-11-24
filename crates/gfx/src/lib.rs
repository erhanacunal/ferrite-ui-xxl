//! Display lists and the software player (docs/plan.md, phase 3).
//!
//! A process records what it draws into a [`List`] (an app through
//! `Ferrite.Screen`, the VM's intrinsics); the display side plays the list
//! into a [`Surface`] (the board's framebuffer, a host image). A list is a
//! whole frame: playing it draws everything, so it needs nothing from the
//! frame before.
//!
//! Colors are XRGB8888 (`0x00RRGGBB`), the board's framebuffer format.
//! Coordinates are pixels, `i32`, anything outside the surface clipped.
//!
//! The encoding is a stream of `u32` words: an op, then its operands.
//!
//! | op | operands |
//! |---|---|
//! | [`op::CLEAR`] | color |
//! | [`op::FILL_RECT`] | x, y, width, height, color |
//! | [`op::TEXT`] | x, y (the baseline), size (px per em), color, byte length, the UTF-8 bytes packed 4 a word (little-endian) |
//!
//! Text is drawn by `ferrite_text` (FreeType, the default font): each
//! glyph's coverage blended over what is there ([`Target::blend`]).

#![no_std]

extern crate alloc;

use alloc::vec::Vec;

/// The ops of a [`List`].
pub mod op {
    pub const CLEAR: u32 = 1;
    pub const FILL_RECT: u32 = 2;
    pub const TEXT: u32 = 3;
}

/// `0x00RRGGBB` from its parts.
pub const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) << 16 | (g as u32) << 8 | b as u32
}

/// A recorded frame.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct List {
    words: Vec<u32>,
}

impl List {
    pub const fn new() -> List {
        List { words: Vec::new() }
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

    /// Play it into `s`. An undecodable op ends the list there.
    pub fn play(&self, s: &mut impl Target) {
        let w = &self.words;
        let mut i = 0;
        while i < w.len() {
            let arg = |k: usize| w.get(i + k).copied();
            match w[i] {
                op::CLEAR => {
                    let Some(c) = arg(1) else { return };
                    fill(s, 0, 0, i32::MAX, i32::MAX, c);
                    i += 2;
                }
                op::FILL_RECT => {
                    let (Some(x), Some(y), Some(wd), Some(h), Some(c)) =
                        (arg(1), arg(2), arg(3), arg(4), arg(5))
                    else {
                        return;
                    };
                    fill(s, x as i32, y as i32, wd as i32, h as i32, c);
                    i += 6;
                }
                op::TEXT => {
                    let (Some(x), Some(y), Some(px), Some(c), Some(n)) =
                        (arg(1), arg(2), arg(3), arg(4), arg(5))
                    else {
                        return;
                    };
                    let words = (n as usize).div_ceil(4);
                    let Some(packed) = w.get(i + 6..i + 6 + words) else {
                        return;
                    };
                    let bytes: Vec<u8> = packed.iter().flat_map(|w| w.to_le_bytes()).collect();
                    let Ok(t) = core::str::from_utf8(&bytes[..n as usize]) else {
                        return;
                    };
                    text(s, x as i32, y as i32, px as i32, c, t);
                    i += 6 + words;
                }
                _ => return,
            }
        }
    }
}

/// What a list plays into: the primitives, already clipped.
pub trait Target {
    /// (width, height) in pixels
    fn size(&self) -> (usize, usize);
    /// Columns `x0..x1` of rows `y0..y1` (inside) in `color`.
    fn fill_clipped(&mut self, x0: usize, y0: usize, x1: usize, y1: usize, color: u32);
    /// `color` over row `y` from column `x` (all inside), each pixel by its
    /// `coverage` (0 none, 255 all): [`blend`].
    fn blend(&mut self, x: usize, y: usize, coverage: &[u8], color: u32);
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

/// `t` with its baseline from (x, y), clipped.
fn text(s: &mut impl Target, x: i32, y: i32, px: i32, color: u32, t: &str) {
    let (w, h) = s.size();
    ferrite_text::with(|e| {
        e.layout(t, px, |g, pen| {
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
                s.blend((gx + c0) as usize, row as usize, cov, color);
            }
        })
    });
}

/// A rectangle in `color`, clipped to `t`.
fn fill(t: &mut impl Target, x: i32, y: i32, width: i32, height: i32, color: u32) {
    let (w, h) = t.size();
    let clip = |v: i64, size: usize| v.clamp(0, size as i64) as usize;
    let (x0, x1) = (clip(x as i64, w), clip(x as i64 + width as i64, w));
    let (y0, y1) = (clip(y as i64, h), clip(y as i64 + height as i64, h));
    if x0 < x1 && y0 < y1 {
        t.fill_clipped(x0, y0, x1, y1, color);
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
        l.fill_rect(0, 0, 3, 3, 1);
        l.clear(2);
        l.fill_rect(-5, 3, 7, 10, 3);
        l.fill_rect(8, -1, 100, 2, 4);
        l.fill_rect(i32::MAX, i32::MAX, i32::MAX, 1, 5);
        l.fill_rect(i32::MIN, 0, 0, 1, 6);
        l.play(&mut s);
        // the clear dropped what came before it
        assert_eq!(l.words()[..2], [op::CLEAR, 2]);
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
                9,
                77,
                op::CLEAR,
                5,
                op::FILL_RECT,
                0,
            ],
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
        l.text(-3, 30, 24, 0xffffff, "Hığ!");
        l.text(10, 10, 12, 0xff0000, "");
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
        let cut = List { words: cut };
        let mut px2 = vec![0u32; 4];
        cut.play(&mut Surface::new(&mut px2, 2, 2, 2).unwrap());
    }
}
