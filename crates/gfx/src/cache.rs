//! What shapes render to, kept from frame to frame.
//!
//! A shape's triangles and a path's (a bent stroke's, turned text's)
//! coverage depend only on the op's operands, the matrix, the clip and the
//! paint's stroke: [`key`] numbers those, and [`Cache`] keeps what
//! [`crate::List::render`] made of them, so a shape drawn again the same
//! way (a view that didn't change; an app's frame with the same card under
//! what moves) isn't tessellated or covered again. The paint's color and
//! gradient aren't part of it: a kept shape is filled with the paint of
//! the day.
//!
//! Something is kept the second frame in a row it is drawn (what changes
//! every frame costs its number only), and dropped after a frame that
//! didn't draw it.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use crate::paint::Paint;
use crate::{IRect, Matrix, Op, Vtx, alpha};

/// A number for what is drawn: equal numbers, equal pixels (as far as 64
/// bits tell). Two 32-bit lanes, a multiply each a word: it runs over
/// every operand, and in a player over every vertex, of a frame.
#[derive(Clone, Copy)]
pub struct Hash(u32, u32);

impl Hash {
    pub fn new(seed: u64) -> Hash {
        Hash(seed as u32 ^ 0x243f_6a88, (seed >> 32) as u32 ^ 0x85a3_08d3)
    }

    pub fn word(&mut self, w: u32) {
        self.0 = (self.0 ^ w).wrapping_mul(0x9e37_79b1);
        self.1 = (self.1 ^ self.0.rotate_left(15)).wrapping_mul(0x85eb_ca6b);
    }

    pub fn words(&mut self, v: &[u32]) {
        for &w in v {
            self.word(w);
        }
    }

    pub fn floats(&mut self, v: &[f32]) {
        for f in v {
            self.word(f.to_bits());
        }
    }

    pub fn bytes(&mut self, v: &[u8]) {
        let mut chunks = v.chunks_exact(4);
        for c in &mut chunks {
            self.word(u32::from_le_bytes([c[0], c[1], c[2], c[3]]));
        }
        for &b in chunks.remainder() {
            self.word(b as u32);
        }
        self.word(v.len() as u32);
    }

    pub fn get(mut self) -> u64 {
        self.word(0x9e37_79b9);
        (self.1 as u64) << 32 | self.0 as u64
    }
}

/// What a kept shape is filled with when it is drawn again.
#[derive(Clone, Copy)]
pub(crate) enum Ink {
    /// the paint in force (its color or gradient)
    Paint,
    /// the op's own color
    Solid(u32),
}

/// The number of what `op` renders to under the matrix `m` inside `clip`
/// with `paint`, and what fills it; None for an op that renders to
/// nothing kept (state, text and images on whole pixels, an image).
pub(crate) fn key(op: &Op, m: &Matrix, clip: IRect, paint: &Paint) -> Option<(u64, Ink)> {
    let mut h = Hash::new(0);
    let ink = match *op {
        Op::Rect(r) => {
            h.word(1);
            h.floats(&r);
            Ink::Paint
        }
        Op::RoundRect(r, rx, ry) => {
            h.word(2);
            h.floats(&r);
            h.floats(&[rx, ry]);
            Ink::Paint
        }
        Op::Oval(r) => {
            h.word(3);
            h.floats(&r);
            Ink::Paint
        }
        Op::Arc {
            rect,
            start,
            sweep,
            center,
        } => {
            h.word(4 | (center as u32) << 8);
            h.floats(&rect);
            h.floats(&[start, sweep]);
            Ink::Paint
        }
        Op::Line(p) => {
            h.word(5);
            h.floats(&p);
            Ink::Paint
        }
        Op::Path { even_odd, words } => {
            h.word(6 | (even_odd as u32) << 8);
            h.words(words);
            Ink::Paint
        }
        Op::FillRect {
            x,
            y,
            w,
            h: height,
            color,
        } if !m.is_identity() && alpha(color) != 0 => {
            h.words(&[7, x as u32, y as u32, w as u32, height as u32]);
            Ink::Solid(color)
        }
        Op::Text {
            x,
            y,
            px,
            color,
            text,
        } if !m.is_identity() && alpha(color) != 0 => {
            h.words(&[8, x as u32, y as u32, px as u32]);
            h.bytes(text.as_bytes());
            Ink::Solid(color)
        }
        _ => return None,
    };
    h.floats(&m.0);
    h.words(&[
        clip.x0 as u32,
        clip.y0 as u32,
        clip.x1 as u32,
        clip.y1 as u32,
    ]);
    if let Ink::Paint = ink {
        h.words(&[paint.style as u32, paint.cap as u32, paint.join as u32]);
        h.floats(&[paint.width]);
    }
    Some((h.get(), ink))
}

/// A part of what an op rendered to.
pub(crate) enum Piece {
    /// triangles, and their number for the player
    Tris(Vec<Vtx>, u64),
    /// a rectangle's coverage, and its number for the player
    Mask(IRect, Vec<u8>, u64),
}

struct Entry {
    pieces: Vec<Piece>,
    /// the frame it was last drawn in
    used: u32,
    bytes: usize,
}

/// The most it keeps, bytes of triangles and coverage.
const LIMIT: usize = 8 << 20;

#[derive(Default)]
pub struct Cache {
    entries: BTreeMap<u64, Entry>,
    /// what wasn't kept of the last frame (sorted) and of this one
    last: Vec<u64>,
    seen: Vec<u64>,
    frame: u32,
    bytes: usize,
    /// pieces numbered so far
    ids: u64,
    /// what the op being rendered makes, to keep
    capture: Option<(u64, Vec<Piece>)>,
}

impl Cache {
    /// A frame begins: what the last one didn't draw goes.
    pub(crate) fn begin(&mut self) {
        self.capture = None;
        let frame = self.frame;
        let mut bytes = 0;
        self.entries.retain(|_, e| {
            if e.used == frame {
                bytes += e.bytes;
            }
            e.used == frame
        });
        self.bytes = bytes;
        self.frame = frame.wrapping_add(1);
        core::mem::swap(&mut self.last, &mut self.seen);
        self.last.sort_unstable();
        self.seen.clear();
    }

    /// What is kept for `key`, each piece to `f`: whether there was.
    pub(crate) fn replay(&mut self, key: u64, mut f: impl FnMut(&Piece)) -> bool {
        match self.entries.get_mut(&key) {
            Some(e) => {
                e.used = self.frame;
                e.pieces.iter().for_each(&mut f);
                true
            }
            None => false,
        }
    }

    /// `key` is about to be rendered: kept, if the last frame drew it too.
    pub(crate) fn miss(&mut self, key: u64) {
        if self.last.binary_search(&key).is_ok() && self.bytes < LIMIT {
            self.capture = Some((key, Vec::new()));
        } else {
            self.seen.push(key);
        }
    }

    /// The op being rendered made these triangles: their number for the
    /// player (0: not kept).
    pub(crate) fn tris(&mut self, tris: &[Vtx]) -> u64 {
        match &mut self.capture {
            Some((_, pieces)) => {
                self.ids += 1;
                pieces.push(Piece::Tris(tris.to_vec(), self.ids));
                self.ids
            }
            None => 0,
        }
    }

    /// The op being rendered made this coverage: its number for the
    /// player (0: not kept).
    pub(crate) fn mask(&mut self, rect: IRect, cov: &[u8]) -> u64 {
        match &mut self.capture {
            Some((_, pieces)) => {
                self.ids += 1;
                pieces.push(Piece::Mask(rect, cov.to_vec(), self.ids));
                self.ids
            }
            None => 0,
        }
    }

    /// The op being rendered made something that isn't kept.
    pub(crate) fn spoil(&mut self) {
        self.capture = None;
    }

    /// The op is rendered: what it made is kept.
    pub(crate) fn store(&mut self) {
        if let Some((key, pieces)) = self.capture.take() {
            let bytes = pieces
                .iter()
                .map(|p| match p {
                    Piece::Tris(t, _) => core::mem::size_of_val(&t[..]),
                    Piece::Mask(_, c, _) => c.len(),
                })
                .sum::<usize>()
                + 64;
            self.bytes += bytes;
            self.entries.insert(
                key,
                Entry {
                    pieces,
                    used: self.frame,
                    bytes,
                },
            );
        }
    }

    /// How many shapes are kept (for tests).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}
