//! What shapes render to, kept from frame to frame.
//!
//! A shape's triangles and a path's (a bent stroke's, turned text's)
//! coverage depend only on the op's operands, the matrix and the paint's
//! stroke: [`key`] numbers those, and [`Cache`] keeps what
//! [`crate::List::render`] made of them, so a shape drawn again the same
//! way (a view that didn't change; an app's frame with the same card under
//! what moves) isn't tessellated or covered again. The paint's color and
//! gradient aren't part of it: a kept shape is filled with the paint of
//! the day.
//!
//! Where the shape is isn't part of it either: `render` works a shape out
//! with the whole pixels of the matrix's translation taken off, and adds
//! them to what comes out. So a view that scrolls, and the same shape in
//! forty rows, are one kept shape. Nor the clip: triangles are kept as
//! they are before it cuts them, and as one clip cut them (a view's box,
//! which is the same wherever the view is, cuts the fringe of a shape
//! that fills it); a coverage with the clip it was made under, which it
//! serves while that leaves it whole (or is the same).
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

/// The number of what `op` renders to under the matrix `m` (the whole
/// pixels of its translation taken off) with `paint`, and what fills it;
/// None for an op that renders to nothing kept (state, text and images on
/// whole pixels, an image).
pub(crate) fn key(op: &Op, m: &Matrix, paint: &Paint) -> Option<(u64, Ink)> {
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
    if let Ink::Paint = ink {
        h.words(&[paint.style as u32, paint.cap as u32, paint.join as u32]);
        h.floats(&[paint.width]);
    }
    Some((h.get(), ink))
}

/// A part of what an op rendered to.
pub(crate) enum Piece {
    Tris(Tris),
    /// a rectangle's coverage, and its number for the player
    Mask(IRect, Vec<u8>, u64),
}

/// Kept triangles.
pub(crate) struct Tris {
    /// as they were made (not cut to a clip), the box around them and
    /// their number for the player
    all: Vec<Vtx>,
    b: [f32; 4],
    id: u64,
    /// the pixels they cover whole ([`crate::Draw::Tris`]'s)
    inside: IRect,
    cut: Option<Cut>,
}

/// Triangles as a clip cut them, their number for the player, the frame
/// they were last drawn in.
struct Cut {
    clip: IRect,
    tris: Vec<Vtx>,
    id: u64,
    hit: u32,
}

/// Whether the box `b` is inside `clip`.
pub(crate) fn whole(b: [f32; 4], clip: IRect) -> bool {
    b[0] >= clip.x0 as f32
        && b[1] >= clip.y0 as f32
        && b[2] <= clip.x1 as f32
        && b[3] <= clip.y1 as f32
}

impl Tris {
    /// The triangles inside `clip` and their number (0: cut for this
    /// time only, into `scratch`). The clip that cuts them most keeps
    /// its cut: another takes its place only once it has gone a frame
    /// without being drawn (so a list's rows keep theirs, whatever the
    /// rows at its ends are cut to).
    fn inside<'a>(
        &'a mut self,
        clip: IRect,
        frame: u32,
        ids: &mut u64,
        scratch: &'a mut Vec<Vtx>,
    ) -> (&'a [Vtx], u64) {
        if whole(self.b, clip) {
            return (&self.all, self.id);
        }
        if self.cut.as_ref().is_some_and(|c| c.clip == clip) {
            let c = self.cut.as_mut().unwrap();
            c.hit = frame;
            return (&c.tris, c.id);
        }
        scratch.clear();
        crate::tess::clip(
            &self.all,
            clip.x0 as f32,
            clip.y0 as f32,
            clip.x1 as f32,
            clip.y1 as f32,
            scratch,
        );
        if self
            .cut
            .as_ref()
            .is_some_and(|c| frame.wrapping_sub(c.hit) <= 1)
        {
            return (scratch, 0);
        }
        *ids += 1;
        let cut = self.cut.insert(Cut {
            clip,
            tris: scratch.clone(),
            id: *ids,
            hit: frame.wrapping_sub(2),
        });
        (&cut.tris, cut.id)
    }

    fn bytes(&self) -> usize {
        core::mem::size_of_val(&self.all[..])
            + self
                .cut
                .as_ref()
                .map_or(0, |c| core::mem::size_of_val(&c.tris[..]))
    }
}

/// A kept piece as it is drawn.
pub(crate) enum Kept<'a> {
    /// triangles (inside the clip), their number for the player and the
    /// pixels they cover whole
    Tris(&'a [Vtx], u64, IRect),
    Mask(IRect, &'a [u8], u64),
}

struct Entry {
    pieces: Vec<Piece>,
    /// the clip it was made under, and whether that cut (or may have) a
    /// coverage of it
    clip: IRect,
    cut: bool,
    /// the frame it was last drawn in
    used: u32,
    bytes: usize,
}

/// The most it keeps, bytes of triangles and coverage.
const LIMIT: usize = 8 << 20;

impl Entry {
    /// Whether `clip` leaves its coverages whole.
    fn whole_in(&self, clip: IRect) -> bool {
        self.pieces.iter().all(|p| match p {
            Piece::Tris(_) => true,
            Piece::Mask(r, ..) => clip.holds(*r),
        })
    }
}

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
    /// triangles cut for one draw
    clipped: Vec<Vtx>,
    /// what the op being rendered makes, to keep: its number, the clip,
    /// whether a coverage was cut
    capture: Option<(u64, Vec<Piece>, IRect, bool)>,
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

    /// What is kept for `key` and serves inside `clip`, each piece to
    /// `f`: whether there was.
    pub(crate) fn replay(&mut self, key: u64, clip: IRect, mut f: impl FnMut(Kept<'_>)) -> bool {
        let frame = self.frame;
        match self.entries.get_mut(&key) {
            Some(e) if e.clip == clip || !e.cut && e.whole_in(clip) => {
                e.used = frame;
                let mut grown = 0;
                for p in &mut e.pieces {
                    match p {
                        Piece::Tris(t) => {
                            let before = t.bytes();
                            let inside = t.inside.meet(clip);
                            let (tris, id) =
                                t.inside(clip, frame, &mut self.ids, &mut self.clipped);
                            if !tris.is_empty() {
                                f(Kept::Tris(tris, id, inside));
                            }
                            // (a cut kept, or another in its place)
                            grown += t.bytes() as isize - before as isize;
                        }
                        Piece::Mask(r, cov, id) => f(Kept::Mask(*r, cov, *id)),
                    }
                }
                e.bytes = e.bytes.saturating_add_signed(grown);
                self.bytes = self.bytes.saturating_add_signed(grown);
                true
            }
            _ => false,
        }
    }

    /// `key` is about to be rendered inside `clip`: kept, if the last
    /// frame drew it too.
    pub(crate) fn miss(&mut self, key: u64, clip: IRect) {
        if self.last.binary_search(&key).is_ok() && self.bytes < LIMIT {
            self.capture = Some((key, Vec::new(), clip, false));
        } else {
            self.seen.push(key);
        }
    }

    /// The op being rendered made these triangles (before the clip cuts
    /// them), inside the box `b`, covering `inside` whole: their number
    /// for the player (0: not kept).
    pub(crate) fn tris(&mut self, tris: &[Vtx], b: [f32; 4], inside: IRect) -> u64 {
        match &mut self.capture {
            Some((_, pieces, ..)) => {
                self.ids += 1;
                pieces.push(Piece::Tris(Tris {
                    all: tris.to_vec(),
                    b,
                    id: self.ids,
                    inside,
                    cut: None,
                }));
                self.ids
            }
            None => 0,
        }
    }

    /// The op being rendered made this coverage: its number for the
    /// player (0: not kept).
    pub(crate) fn mask(&mut self, rect: IRect, cov: &[u8]) -> u64 {
        match &mut self.capture {
            Some((_, pieces, clip, cut)) => {
                // (up to the clip's edge: it may go on past it)
                *cut |= rect.x0 <= clip.x0
                    || rect.y0 <= clip.y0
                    || rect.x1 >= clip.x1
                    || rect.y1 >= clip.y1;
                self.ids += 1;
                pieces.push(Piece::Mask(rect, cov.to_vec(), self.ids));
                self.ids
            }
            None => 0,
        }
    }

    /// The op being rendered made a coverage the clip left nothing of
    /// (it is out of sight): what is kept serves that clip only, not one
    /// it would show in.
    pub(crate) fn cut_away(&mut self) {
        if let Some((.., cut)) = &mut self.capture {
            *cut = true;
        }
    }

    /// The op being rendered made something that isn't kept.
    pub(crate) fn spoil(&mut self) {
        self.capture = None;
    }

    /// The op is rendered: what it made is kept.
    pub(crate) fn store(&mut self) {
        if let Some((key, pieces, clip, cut)) = self.capture.take() {
            let bytes = pieces
                .iter()
                .map(|p| match p {
                    Piece::Tris(t) => t.bytes(),
                    Piece::Mask(_, c, _) => c.len(),
                })
                .sum::<usize>()
                + 64;
            self.bytes += bytes;
            let entry = Entry {
                pieces,
                clip,
                cut,
                used: self.frame,
                bytes,
            };
            // (one for another clip goes)
            if let Some(old) = self.entries.insert(key, entry) {
                self.bytes -= old.bytes.min(self.bytes);
            }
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
