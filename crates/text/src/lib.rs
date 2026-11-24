//! Text (docs/plan.md, phase 3): glyphs rasterized by FreeType
//! (`vendor/freetype`, built by build.rs), cached, and measured.
//!
//! One engine for the whole system, behind a spin lock ([`with`]): any core
//! may measure (an app laying out text) or draw (the display). It opens the
//! default font, Roboto Regular (Android's; `fonts/`, SIL OFL 1.1), from
//! memory on first use. Glyphs are 8-bit coverage, hinted lightly (the
//! auto-hinter's vertical-only mode: shapes keep their widths, so text
//! measures the same at any position).
//!
//! Sizes are pixels per em; positions on the baseline, as Android's
//! `Canvas.drawText`.

#![no_std]

extern crate alloc;

mod ffi;

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, Ordering};

/// The default font.
static ROBOTO: &[u8] = include_bytes!("../fonts/Roboto-Regular.ttf");

/// Sizes outside this are clamped.
pub const MIN_PX: u16 = 4;
pub const MAX_PX: u16 = 256;
/// Glyphs cached at most; the cache is emptied when it would grow past.
const CACHE: usize = 4096;

/// A rendered glyph.
pub struct Glyph {
    pub width: u16,
    pub rows: u16,
    /// the bitmap's left edge from the pen, its top above the baseline
    pub left: i16,
    pub top: i16,
    /// the pen's advance, 1/64 pixel
    pub advance: i32,
    /// `rows` lines of `width` coverage bytes (0 transparent, 255 solid)
    pub coverage: Vec<u8>,
}

/// A size's vertical metrics, in pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Metrics {
    /// above the baseline
    pub ascent: i32,
    /// below it (positive)
    pub descent: i32,
    /// baseline to baseline
    pub line_height: i32,
}

pub struct Engine {
    face: Option<ffi::Face>,
    /// the size set on the face
    px: u16,
    glyphs: BTreeMap<(char, u16), Glyph>,
}

struct Shared {
    busy: AtomicBool,
    engine: UnsafeCell<Engine>,
}

// SAFETY: `engine` is reached only through `with`, holding `busy`.
unsafe impl Sync for Shared {}

static SHARED: Shared = Shared {
    busy: AtomicBool::new(false),
    engine: UnsafeCell::new(Engine {
        face: None,
        px: 0,
        glyphs: BTreeMap::new(),
    }),
};

/// Run `f` with the engine (spinning while another core has it).
pub fn with<R>(f: impl FnOnce(&mut Engine) -> R) -> R {
    while SHARED
        .busy
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    // SAFETY: `busy` taken: the only reference until it is released.
    let r = f(unsafe { &mut *SHARED.engine.get() });
    SHARED.busy.store(false, Ordering::Release);
    r
}

fn clamp(px: i32) -> u16 {
    px.clamp(MIN_PX as i32, MAX_PX as i32) as u16
}

impl Engine {
    /// The face at size `px`; None if FreeType can't open the font.
    fn face(&mut self, px: u16) -> Option<&ffi::Face> {
        if self.face.is_none() {
            self.face = ffi::Face::open(ROBOTO);
            self.px = 0;
        }
        let face = self.face.as_ref()?;
        if self.px != px {
            face.set_size(px).ok()?;
            self.px = px;
        }
        Some(face)
    }

    /// `ch` at `px` pixels per em (a missing one: the font's `.notdef`).
    pub fn glyph(&mut self, ch: char, px: i32) -> Option<&Glyph> {
        let px = clamp(px);
        if !self.glyphs.contains_key(&(ch, px)) {
            let g = self.face(px)?.render(ch)?;
            if self.glyphs.len() >= CACHE {
                self.glyphs.clear();
            }
            self.glyphs.insert((ch, px), g);
        }
        self.glyphs.get(&(ch, px))
    }

    pub fn metrics(&mut self, px: i32) -> Metrics {
        let px = clamp(px);
        match self.face(px) {
            Some(f) => f.metrics(),
            None => Metrics {
                ascent: 0,
                descent: 0,
                line_height: 0,
            },
        }
    }

    /// `text`'s width at `px`, in pixels (its advances, rounded).
    pub fn width(&mut self, text: &str, px: i32) -> i32 {
        let mut pen = 0i64;
        for ch in text.chars() {
            if let Some(g) = self.glyph(ch, px) {
                pen += g.advance as i64;
            }
        }
        ((pen + 32) >> 6) as i32
    }

    /// Each char of `text` and its glyph at `px`, with where its pen is
    /// (pixels from the start, rounded).
    pub fn layout(&mut self, text: &str, px: i32, mut f: impl FnMut(char, &Glyph, i32)) {
        let mut pen = 0i64;
        for ch in text.chars() {
            if let Some(g) = self.glyph(ch, px) {
                f(ch, g, ((pen + 32) >> 6) as i32);
                pen += g.advance as i64;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_and_measures() {
        with(|e| {
            let m = e.metrics(20);
            assert!(
                m.ascent > 15
                    && m.ascent < 25
                    && m.descent > 2
                    && m.line_height + 1 >= m.ascent + m.descent,
                "{m:?}"
            );
            let g = e.glyph('H', 20).unwrap();
            assert!(
                g.width > 5 && g.rows >= 13 && g.top >= 13,
                "{} {} {}",
                g.width,
                g.rows,
                g.top
            );
            // a solid stem somewhere
            assert!(g.coverage.contains(&255));
            let w = e.width("Hello, ğüşöçİ", 20);
            assert!(w > 100 && w < 160, "{w}");
            assert_eq!(e.width("", 20), 0);
            // twice the size, about twice the width
            let w2 = e.width("Hello", 40);
            let w1 = e.width("Hello", 20);
            assert!((w2 - 2 * w1).abs() <= 3, "{w1} {w2}");
            let mut pens = Vec::new();
            e.layout("ab", 20, |_, _, x| pens.push(x));
            assert_eq!(pens[0], 0);
            assert!(pens[1] > 8);
            // a space has an advance and no pixels
            let s = e.glyph(' ', 20).unwrap();
            assert!(s.advance > 0 && s.coverage.is_empty());
        });
    }
}
