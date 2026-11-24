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

#![no_std]

extern crate alloc;

use alloc::vec::Vec;

/// The ops of a [`List`].
pub mod op {
    pub const CLEAR: u32 = 1;
    pub const FILL_RECT: u32 = 2;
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
}
