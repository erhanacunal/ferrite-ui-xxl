//! Clips that turn: a CLIP_RECT under a matrix that turns it, a node's box
//! that turns with its view. The clip rectangle of the state is the box
//! around such a rectangle; [`Turned`] has its sides, and cuts every draw
//! under it to them: triangles are cut (a half-pixel ramp of coverage
//! across each side, as a shape's own fringe), a coverage is multiplied by
//! the sides', and what is neither (text, an image, a picture, a plain
//! rectangle) becomes one of them where it crosses a side. A draw inside
//! all of them goes as it is (kept shapes stay kept); one outside any of
//! them isn't drawn.

use alloc::vec::Vec;
use libm::sqrtf;

use crate::tess::{P, Vtx};
use crate::{Draw, Fill, IRect, Matrix};

/// The most sides kept: two turned rectangles (a turned view's box and a
/// turned clip in it); past that the oldest go (the box around them still
/// cuts).
const SIDES: usize = 8;

/// Sides of turned rectangles, in pixels: `a x + b y + c >= 0` inside,
/// (a, b) of length 1, so the value is how far inside a point is.
#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) struct Turned {
    n: usize,
    sides: [[f32; 3]; SIDES],
}

/// Where a box is against the sides.
enum Against {
    Inside,
    Outside,
    Across,
}

impl Turned {
    /// The sides of the quadrilateral `q` (corners in order, convex) too.
    pub(crate) fn add(&mut self, q: [P; 4]) {
        let mid = (
            (q[0].0 + q[1].0 + q[2].0 + q[3].0) / 4.0,
            (q[0].1 + q[1].1 + q[2].1 + q[3].1) / 4.0,
        );
        for i in 0..4 {
            let (p, r) = (q[i], q[(i + 1) % 4]);
            let (ex, ey) = (r.0 - p.0, r.1 - p.1);
            let len = sqrtf(ex * ex + ey * ey);
            if len.is_nan() || len <= 0.0 {
                continue;
            }
            let (mut a, mut b) = (-ey / len, ex / len);
            let mut c = -(a * p.0 + b * p.1);
            if a * mid.0 + b * mid.1 + c < 0.0 {
                (a, b, c) = (-a, -b, -c);
            }
            if self.n == SIDES {
                self.sides.copy_within(1.., 0);
                self.n -= 1;
            }
            self.sides[self.n] = [a, b, c];
            self.n += 1;
        }
    }

    fn sides(&self) -> &[[f32; 3]] {
        &self.sides[..self.n]
    }

    /// The pixel coverage of the inside at (x, y) (a pixel's centre): each
    /// side's ramp, 0 half a pixel outside it to 1 half a pixel inside.
    fn cover(&self, x: f32, y: f32) -> f32 {
        let mut k = 1.0;
        for s in self.sides() {
            k *= (s[0] * x + s[1] * y + s[2] + 0.5).clamp(0.0, 1.0);
        }
        k
    }

    /// Where the box `b` (left, top, right, bottom, pixels) is.
    fn against(&self, b: [f32; 4]) -> Against {
        let mut inside = true;
        for s in self.sides() {
            let d = |x: f32, y: f32| s[0] * x + s[1] * y + s[2];
            let ds = [d(b[0], b[1]), d(b[2], b[1]), d(b[2], b[3]), d(b[0], b[3])];
            if ds.iter().all(|&d| d <= -0.5) {
                return Against::Outside;
            }
            inside &= ds.iter().all(|&d| d >= 0.5);
        }
        if inside {
            Against::Inside
        } else {
            Against::Across
        }
    }

    /// `d` cut to the sides, to `f`.
    pub(crate) fn draw<F: FnMut(Draw<'_>) + ?Sized>(&self, d: Draw<'_>, f: &mut F) {
        if self.n == 0 {
            return f(d);
        }
        let rect = |r: IRect| [r.x0, r.y0, r.x1, r.y1].map(|v| v as f32);
        let b = match d {
            Draw::Clear { clip, .. } => rect(clip),
            Draw::FillRect { rect: r, .. } => rect(r),
            Draw::Text {
                x,
                y,
                px,
                text,
                clip,
                ..
            } => match text_box(x, y, px, text) {
                Some(r) => rect(r.meet(clip)),
                None => return,
            },
            Draw::Glyphs { .. } => [f32::MIN, f32::MIN, f32::MAX, f32::MAX],
            Draw::Image {
                x, y, w, h, clip, ..
            }
            | Draw::Surface {
                x, y, w, h, clip, ..
            } => rect(
                IRect::of(x as i64, y as i64, x as i64 + w as i64, y as i64 + h as i64).meet(clip),
            ),
            Draw::Tris { tris, dx, dy, .. } => {
                let b = crate::bounds(tris.iter().map(|v| (v.x, v.y)));
                [
                    b[0] + dx as f32,
                    b[1] + dy as f32,
                    b[2] + dx as f32,
                    b[3] + dy as f32,
                ]
            }
            Draw::Mask { rect: r, .. } => rect(r),
        };
        if !(b[0] < b[2] && b[1] < b[3]) {
            return;
        }
        // a shape by its corners: its fringe may reach half a pixel past a
        // side (its own edge along it, as it is)
        if let Draw::Tris { tris, dx, dy, .. } = d {
            let (dx, dy) = (dx as f32, dy as f32);
            let ds = |s: [f32; 3]| {
                tris.iter()
                    .map(move |v| s[0] * (v.x + dx) + s[1] * (v.y + dy) + s[2])
            };
            if self.sides().iter().any(|&s| ds(s).all(|d| d <= -0.5)) {
                return;
            }
            if self.sides().iter().all(|&s| ds(s).all(|d| d >= -0.5)) {
                return f(d);
            }
        }
        if let Draw::Glyphs {
            m,
            size,
            color,
            text,
            clip,
            dx,
            dy,
        } = d
        {
            // its coverage: as it is if the sides leave all of it
            let mut cov = Vec::new();
            let Some(r) = crate::glyph_coverage(&m, size, text, clip.moved(-dx, -dy), &mut cov)
            else {
                return;
            };
            let r = r.moved(dx, dy);
            let cut = self.times(r, &cov);
            if cut == cov {
                return f(d);
            }
            return f(Draw::Mask {
                rect: r,
                cov: &cut,
                fill: Fill::Solid(color),
                id: 0,
                dx: 0,
                dy: 0,
            });
        }
        match self.against(b) {
            Against::Inside => return f(d),
            Against::Outside => return,
            Against::Across => {}
        }
        let mut out = Vec::new();
        match d {
            Draw::Clear { color, clip } => {
                self.cut(&square(clip), 0, 0, &mut out);
                emit(&out, Fill::Solid(color), 0, 0, f);
            }
            Draw::FillRect { rect, color } => {
                self.cut(&square(rect), 0, 0, &mut out);
                emit(&out, Fill::Solid(color), 0, 0, f);
            }
            Draw::Tris {
                tris, fill, dx, dy, ..
            } => {
                self.cut(tris, dx, dy, &mut out);
                emit(&out, fill, dx, dy, f);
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
                let to = to_box(x, y, w, h, image.width() as f32, image.height() as f32);
                let r = IRect::of(x as i64, y as i64, x as i64 + w as i64, y as i64 + h as i64);
                self.cut(&square(r.meet(clip)), 0, 0, &mut out);
                emit(&out, Fill::Image(image, to, alpha), 0, 0, f);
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
                let to = to_box(x, y, w, h, 1.0, 1.0);
                let r = IRect::of(x as i64, y as i64, x as i64 + w as i64, y as i64 + h as i64);
                self.cut(&square(r.meet(clip)), 0, 0, &mut out);
                emit(&out, Fill::Surface(id, to, alpha), 0, 0, f);
            }
            Draw::Mask {
                rect,
                cov,
                fill,
                dx,
                dy,
                ..
            } => {
                let cut = self.times(rect, cov);
                if cut == cov {
                    // (none of its pixels by a side: as it is, kept)
                    return f(d);
                }
                f(Draw::Mask {
                    rect,
                    cov: &cut,
                    fill,
                    id: 0,
                    dx,
                    dy,
                });
            }
            Draw::Glyphs { .. } => {}
            Draw::Text {
                x,
                y,
                px,
                color,
                text,
                clip,
            } => {
                if let Some((r, cov)) = text_coverage(x, y, px, text, clip) {
                    let cov = self.times(r, &cov);
                    f(Draw::Mask {
                        rect: r,
                        cov: &cov,
                        fill: Fill::Solid(color),
                        id: 0,
                        dx: 0,
                        dy: 0,
                    });
                }
            }
        }
    }

    /// The coverage `cov` over `r` times the inside's.
    fn times(&self, r: IRect, cov: &[u8]) -> Vec<u8> {
        let w = (r.x1 - r.x0) as usize;
        let mut out = Vec::with_capacity(cov.len());
        for (j, line) in cov.chunks_exact(w.max(1)).enumerate() {
            let y = (r.y0 + j as i32) as f32 + 0.5;
            for (i, &c) in line.iter().enumerate() {
                let k = if c == 0 {
                    0.0
                } else {
                    self.cover((r.x0 + i as i32) as f32 + 0.5, y)
                };
                out.push((c as f32 * k + 0.5) as u8);
            }
        }
        out
    }

    /// The triangles `tris` (drawn (dx, dy) from their coordinates) cut to
    /// the sides, into `out` (their coordinates): across a side's ramp,
    /// pieces whose corners' coverage is times the ramp's there.
    fn cut(&self, tris: &[Vtx], dx: i32, dy: i32, out: &mut Vec<Vtx>) {
        // the sides in the triangles' coordinates
        let mut sides = [[0.0f32; 3]; SIDES];
        for (o, s) in sides.iter_mut().zip(self.sides()) {
            *o = [s[0], s[1], s[2] + s[0] * dx as f32 + s[1] * dy as f32];
        }
        let sides = &sides[..self.n];
        let mut pieces: Vec<Vec<Vtx>> = Vec::new();
        let mut next: Vec<Vec<Vtx>> = Vec::new();
        for t in tris.chunks_exact(3) {
            let ds = |s: [f32; 3]| t.iter().map(move |v| s[0] * v.x + s[1] * v.y + s[2]);
            if sides.iter().any(|&s| ds(s).all(|d| d <= -0.5)) {
                continue;
            }
            if sides.iter().all(|&s| ds(s).all(|d| d >= 0.5)) {
                out.extend_from_slice(t);
                continue;
            }
            pieces.clear();
            pieces.push(t.to_vec());
            for s in sides {
                let d = |v: &Vtx| s[0] * v.x + s[1] * v.y + s[2];
                next.clear();
                for p in pieces.drain(..) {
                    if p.iter().all(|v| d(v) >= 0.5) {
                        next.push(p);
                        continue;
                    }
                    // what is inside the ramp's outer end, then split at
                    // its inner end: the ramp is linear between
                    let kept = half(&p, |v| d(v) + 0.5);
                    if kept.len() < 3 {
                        continue;
                    }
                    let inner = half(&kept, |v| d(v) - 0.5);
                    let mut band = half(&kept, |v| 0.5 - d(v));
                    for v in &mut band {
                        v.c *= (d(v) + 0.5).clamp(0.0, 1.0);
                    }
                    for q in [inner, band] {
                        if q.len() >= 3 {
                            next.push(q);
                        }
                    }
                }
                core::mem::swap(&mut pieces, &mut next);
            }
            for p in &pieces {
                for i in 1..p.len() - 1 {
                    out.extend_from_slice(&[p[0], p[i], p[i + 1]]);
                }
            }
        }
    }
}

/// The part of the convex polygon `p` where `d` >= 0 (Sutherland-Hodgman),
/// its corners' coverage interpolated.
fn half(p: &[Vtx], d: impl Fn(&Vtx) -> f32) -> Vec<Vtx> {
    let mut out = Vec::with_capacity(p.len() + 1);
    for i in 0..p.len() {
        let (a, b) = (p[i], p[(i + 1) % p.len()]);
        let (da, db) = (d(&a), d(&b));
        if da >= 0.0 {
            out.push(a);
        }
        if (da >= 0.0) != (db >= 0.0) {
            let t = da / (da - db);
            out.push(Vtx {
                x: a.x + (b.x - a.x) * t,
                y: a.y + (b.y - a.y) * t,
                c: a.c + (b.c - a.c) * t,
            });
        }
    }
    out
}

/// A rectangle of pixels as two triangles of coverage 1.
fn square(r: IRect) -> [Vtx; 6] {
    let (x0, y0, x1, y1) = (r.x0 as f32, r.y0 as f32, r.x1 as f32, r.y1 as f32);
    let v = |x, y| Vtx { x, y, c: 1.0 };
    [
        v(x0, y0),
        v(x1, y0),
        v(x1, y1),
        v(x0, y0),
        v(x1, y1),
        v(x0, y1),
    ]
}

/// From pixels to a `w` x `h` box at (x, y) as `sw` x `sh`.
fn to_box(x: i32, y: i32, w: i32, h: i32, sw: f32, sh: f32) -> Matrix {
    Matrix::scale(sw / w as f32, sh / h as f32).concat(&Matrix::translate(-x as f32, -y as f32))
}

fn emit<F: FnMut(Draw<'_>) + ?Sized>(tris: &[Vtx], fill: Fill<'_>, dx: i32, dy: i32, f: &mut F) {
    if !tris.is_empty() {
        f(Draw::Tris {
            tris,
            fill,
            id: 0,
            inside: IRect::default(),
            dx,
            dy,
        });
    }
}

/// The pixels upright text at (x, y) (its baseline's start) reaches.
fn text_box(x: i32, y: i32, px: i32, text: &str) -> Option<IRect> {
    let mut all: Option<IRect> = None;
    ferrite_text::with(|e| {
        e.layout(text, px, |_, g, pen| {
            if g.width > 0 && g.rows > 0 {
                let (gx, gy) = (
                    x as i64 + pen as i64 + g.left as i64,
                    y as i64 - g.top as i64,
                );
                let r = IRect::of(gx, gy, gx + g.width as i64, gy + g.rows as i64);
                all = Some(all.map_or(r, |a| a.join(r)));
            }
        })
    });
    all
}

/// Upright text's coverage inside `clip`: its box there, and a byte a
/// pixel.
fn text_coverage(x: i32, y: i32, px: i32, text: &str, clip: IRect) -> Option<(IRect, Vec<u8>)> {
    let r = text_box(x, y, px, text)?.meet(clip);
    if r.is_empty() {
        return None;
    }
    let w = (r.x1 - r.x0) as i64;
    let mut cov = alloc::vec![0u8; w as usize * (r.y1 - r.y0) as usize];
    ferrite_text::with(|e| {
        e.layout(text, px, |_, g, pen| {
            let (gx, gy) = (
                x as i64 + pen as i64 + g.left as i64,
                y as i64 - g.top as i64,
            );
            let gw = g.width as i64;
            for row in 0..g.rows as i64 {
                let py = gy + row;
                if py < r.y0 as i64 || py >= r.y1 as i64 {
                    continue;
                }
                for col in 0..gw {
                    let px = gx + col;
                    if px < r.x0 as i64 || px >= r.x1 as i64 {
                        continue;
                    }
                    let at = ((py - r.y0 as i64) * w + px - r.x0 as i64) as usize;
                    let c = g.coverage[(row * gw + col) as usize];
                    // (glyphs that overlap: the most of them)
                    cov[at] = cov[at].max(c);
                }
            }
        })
    });
    Some((r, cov))
}
