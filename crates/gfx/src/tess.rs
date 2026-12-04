//! Shapes as anti-aliased triangles, for both players: every edge gets a
//! fringe one pixel wide, coverage 1 half a pixel inside it and 0 half a
//! pixel outside, interpolated between (HWUI's "vertex alpha"; xl's
//! `lcd/tess.rs`). The GPU interpolates the coverage itself; the software
//! player rasterizes the same triangles ([`crate::raster`]), so the two
//! draw the same pixels.
//!
//! Coordinates are continuous: pixel `x` spans `x..x + 1`, its centre
//! `x + 0.5` is where it is sampled. The pieces of a shape share edges and
//! don't overlap (a translucent paint blends each pixel once), except
//! where a stroke's sides meet at a sharp corner or a polyline crosses
//! itself.

use alloc::vec::Vec;
use libm::{acosf, atan2f, ceilf, cosf, floorf, sinf, sqrtf};

/// A triangle corner: where, and the coverage there (0..=1).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Vtx {
    pub x: f32,
    pub y: f32,
    pub c: f32,
}

pub type P = (f32, f32);

/// How far a curve's chords may stray from it, pixels (under a matrix:
/// over its stretch, in the shape's own units).
pub const TOLERANCE: f32 = 0.2;
/// Half the width of an edge's fringe, pixels.
pub const FRINGE: f32 = 0.5;
/// The longest a miter may be, in half widths (Android's default miter
/// limit, 4): sharper corners are cut there.
const MITER_LIMIT: f32 = 4.0;

const fn v(p: P, c: f32) -> Vtx {
    Vtx { x: p.0, y: p.1, c }
}

fn add(a: P, b: P, k: f32) -> P {
    (a.0 + b.0 * k, a.1 + b.1 * k)
}

fn len(d: P) -> f32 {
    sqrtf(d.0 * d.0 + d.1 * d.1)
}

/// A large rectangle of whole pixels inside the convex polygon `poly`
/// (left, top, right, bottom), if one is 16 pixels or more each way.
///
/// Across a band of lines `ya..yb` the polygon's left edge is furthest
/// right at one of the band's ends (it is convex), its right edge furthest
/// left likewise: the band's rectangle is between those. Of a few bands,
/// from the whole height to the middle half, the largest (a rectangle's is
/// all of it, a rounded one's the band between its corners' ends, an
/// oval's about the square in it).
pub fn inscribed(poly: &[P]) -> Option<[i32; 4]> {
    let (mut top, mut bottom) = (f32::MAX, f32::MIN);
    for p in poly {
        (top, bottom) = (top.min(p.1), bottom.max(p.1));
    }
    // the polygon's span along line y
    let span = |y: f32| {
        let (mut l, mut r) = (f32::MAX, f32::MIN);
        for (i, &a) in poly.iter().enumerate() {
            let b = poly[(i + 1) % poly.len()];
            let (lo, hi) = if a.1 <= b.1 { (a, b) } else { (b, a) };
            if y < lo.1 || y > hi.1 {
                continue;
            }
            let x = if hi.1 > lo.1 {
                lo.0 + (hi.0 - lo.0) * (y - lo.1) / (hi.1 - lo.1)
            } else {
                lo.0.min(hi.0)
            };
            let x2 = if hi.1 > lo.1 { x } else { lo.0.max(hi.0) };
            (l, r) = (l.min(x), r.max(x2));
        }
        (l, r)
    };
    let h = bottom - top;
    let mut best: Option<[i32; 4]> = None;
    let mut most = 0i64;
    for k in 0..5 {
        let (ya, yb) = (
            ceilf(top + h * k as f32 / 16.0),
            floorf(bottom - h * k as f32 / 16.0),
        );
        if yb - ya < 16.0 {
            break;
        }
        let ((la, ra), (lb, rb)) = (span(ya), span(yb));
        let (l, r) = (ceilf(la.max(lb)), floorf(ra.min(rb)));
        if r - l < 16.0 {
            continue;
        }
        let area = ((r - l) as i64).saturating_mul((yb - ya) as i64);
        if area > most {
            most = area;
            best = Some([l as i32, ya as i32, r as i32, yb as i32]);
        }
    }
    best
}

/// Chords for `sweep` radians of a circle of radius `r`, none further
/// than `tol` from it.
pub fn segments(r: f32, sweep: f32, tol: f32) -> usize {
    let sweep = sweep.abs();
    if r <= tol {
        return ((sweep / (core::f32::consts::PI / 2.0)) as usize).clamp(1, 1024);
    }
    let step = 2.0 * acosf(1.0 - tol / r);
    (ceilf(sweep / step) as usize).clamp(1, 1024)
}

/// Points of the ellipse at (cx, cy), radii rx, ry, from angle `a0` over
/// `sweep` (radians; positive is clockwise on the screen), both ends in.
#[allow(clippy::too_many_arguments)]
pub fn arc(out: &mut Vec<P>, cx: f32, cy: f32, rx: f32, ry: f32, a0: f32, sweep: f32, tol: f32) {
    let n = segments(rx.max(ry), sweep, tol);
    let k = chord_scale(sweep / n as f32);
    for i in 0..=n {
        let a = a0 + sweep * i as f32 / n as f32;
        out.push((cx + rx * k * cosf(a), cy + ry * k * sinf(a)));
    }
}

/// A whole ellipse's contour (not closed: the last point isn't the first).
pub fn oval(out: &mut Vec<P>, cx: f32, cy: f32, rx: f32, ry: f32, tol: f32) {
    let tau = core::f32::consts::TAU;
    let n = segments(rx.max(ry), tau, tol).max(8);
    let k = chord_scale(tau / n as f32);
    for i in 0..n {
        let a = tau * i as f32 / n as f32;
        out.push((cx + rx * k * cosf(a), cy + ry * k * sinf(a)));
    }
}

/// How far out a curve's points go for chords of `step` radians to
/// enclose its area (their sector's triangle as big as the sector):
/// sqrt(step / sin(step)).
fn chord_scale(step: f32) -> f32 {
    let step = step.abs();
    if step < 1e-4 {
        1.0
    } else {
        sqrtf(step / sinf(step))
    }
}

/// A rectangle's contour with corners of radii rx, ry (clamped to half
/// its sides, as Android does).
#[allow(clippy::too_many_arguments)]
pub fn round_rect(out: &mut Vec<P>, l: f32, t: f32, r: f32, b: f32, rx: f32, ry: f32, tol: f32) {
    let rx = rx.clamp(0.0, (r - l) / 2.0);
    let ry = ry.clamp(0.0, (b - t) / 2.0);
    if rx <= 0.0 || ry <= 0.0 {
        out.extend_from_slice(&[(l, t), (r, t), (r, b), (l, b)]);
        return;
    }
    use core::f32::consts::{FRAC_PI_2, PI};
    let start = out.len();
    arc(out, r - rx, t + ry, rx, ry, -FRAC_PI_2, FRAC_PI_2, tol);
    arc(out, r - rx, b - ry, rx, ry, 0.0, FRAC_PI_2, tol);
    arc(out, l + rx, b - ry, rx, ry, FRAC_PI_2, FRAC_PI_2, tol);
    arc(out, l + rx, t + ry, rx, ry, PI, FRAC_PI_2, tol);
    dedupe(out, start, true);
}

/// Drops points of `pts[from..]` on their predecessor (and, closed, the
/// last on the first).
fn dedupe(pts: &mut Vec<P>, from: usize, closed: bool) {
    let mut w = from;
    for r in from..pts.len() {
        if w > from && len((pts[r].0 - pts[w - 1].0, pts[r].1 - pts[w - 1].1)) < 1e-3 {
            continue;
        }
        pts[w] = pts[r];
        w += 1;
    }
    pts.truncate(w);
    while closed && pts.len() - from > 1 {
        let (a, b) = (pts[from], pts[pts.len() - 1]);
        if len((a.0 - b.0, a.1 - b.1)) < 1e-3 {
            pts.pop();
        } else {
            break;
        }
    }
}

/// Twice the signed area: positive when the contour runs clockwise on the
/// screen (y down).
fn area2(pts: &[P]) -> f32 {
    let n = pts.len();
    (0..n)
        .map(|i| {
            let (a, b) = (pts[i], pts[(i + 1) % n]);
            a.0 * b.1 - b.0 * a.1
        })
        .sum()
}

/// The unit normal of a → b on its left (the outside of a clockwise
/// contour).
fn normal(a: P, b: P) -> P {
    let d = (b.0 - a.0, b.1 - a.1);
    let l = len(d);
    if l == 0.0 {
        return (0.0, 0.0);
    }
    (d.1 / l, -d.0 / l)
}

/// Each point's offset for a unit distance to the outside (`side` = 1 for
/// the left of the direction it runs, -1 the right): the two edges'
/// normals' miter, cut at [`MITER_LIMIT`]. An open polyline's ends take
/// their edge's normal.
fn miters(pts: &[P], closed: bool, side: f32, out: &mut Vec<P>) {
    out.clear();
    let n = pts.len();
    for i in 0..n {
        let prev = if i > 0 {
            Some(normal(pts[i - 1], pts[i]))
        } else if closed {
            Some(normal(pts[n - 1], pts[0]))
        } else {
            None
        };
        let next = if i + 1 < n {
            Some(normal(pts[i], pts[i + 1]))
        } else if closed {
            Some(normal(pts[n - 1], pts[0]))
        } else {
            None
        };
        let m = match (prev, next) {
            (Some(a), Some(b)) => {
                let k = 1.0 + a.0 * b.0 + a.1 * b.1;
                let m = if k < 1e-4 {
                    a
                } else {
                    ((a.0 + b.0) / k, (a.1 + b.1) / k)
                };
                let l = len(m);
                if l > MITER_LIMIT {
                    (m.0 * MITER_LIMIT / l, m.1 * MITER_LIMIT / l)
                } else {
                    m
                }
            }
            (Some(a), None) | (None, Some(a)) => a,
            (None, None) => (0.0, 0.0),
        };
        out.push((m.0 * side, m.1 * side));
    }
}

/// Whether a corner's miter is too long (past [`MITER_LIMIT`]) for the
/// edges' normals `a`, `b`: its length is 1 / cos(half the turn).
fn past_limit(a: P, b: P) -> bool {
    2.0 > MITER_LIMIT * MITER_LIMIT * (1.0 + a.0 * b.0 + a.1 * b.1)
}

/// Whether the corner of normals `a`, `b` at distance `r` is too slight
/// a turn for its join to show: the miter's point is within half `tol`
/// of where a bevel would cut it (a round join lies between). So a
/// flattened curve's corners stay single rows.
fn slight(a: P, b: P, r: f32, tol: f32) -> bool {
    // the cosine of half the turn
    let c = sqrtf(((1.0 + a.0 * b.0 + a.1 * b.1) / 2.0).max(0.0));
    c > 0.0 && r * (1.0 / c - c) < tol / 2.0
}

/// Point `k` of `steps` chords from normal `a` to normal `b` around `p`
/// at distance `r` (`side` -1: on the other side): the ends on the
/// normals, the ones between out for the chords' area.
fn fan(p: P, a: P, b: P, side: f32, r: f32, steps: usize, k: usize) -> P {
    if k == 0 {
        return add(p, a, side * r);
    }
    if k == steps {
        return add(p, b, side * r);
    }
    let delta = atan2f(a.0 * b.1 - a.1 * b.0, a.0 * b.0 + a.1 * b.1);
    let ang = atan2f(a.1, a.0) + delta * k as f32 / steps as f32;
    let scale = chord_scale(delta / steps as f32);
    add(p, (cosf(ang), sinf(ang)), side * r * scale)
}

/// The chords of a corner's join from normal `a` to `b` at distance `r`.
fn join_steps(join: Join, a: P, b: P, r: f32, tol: f32) -> usize {
    match join {
        Join::Round => {
            let delta = atan2f(a.0 * b.1 - a.1 * b.0, a.0 * b.0 + a.1 * b.1);
            segments(r, delta, tol)
        }
        _ => 1,
    }
}

/// The most triangles a mesh takes.
pub const TRIS_MAX: usize = 256 * 1024;

/// Triangles in `tris` (three [`Vtx`] each), with scratch room.
#[derive(Debug)]
pub struct Mesh {
    pub tris: Vec<Vtx>,
    /// Half the width of the edges' fringe ([`FRINGE`]); 0: none, the
    /// shape's exact outline (for coverage worked out from the triangles).
    pub fringe: f32,
    /// How far chords may stray from round caps and joins.
    pub tol: f32,
    /// A rectangle (left, top, right, bottom: whole pixels) every pixel of
    /// which the triangles cover whole, at coverage 1 (a fill's inside,
    /// drawn the same wherever it is: for a player's damage); None if
    /// none was worked out. Only of a mesh that is one convex fill.
    pub inside: Option<[i32; 4]>,
    pts: Vec<P>,
    inner: Vec<P>,
    ms: Vec<P>,
    joints: Vec<Option<(P, P, f32)>>,
}

impl Default for Mesh {
    fn default() -> Mesh {
        Mesh {
            tris: Vec::new(),
            fringe: FRINGE,
            tol: TOLERANCE,
            inside: None,
            pts: Vec::new(),
            inner: Vec::new(),
            ms: Vec::new(),
            joints: Vec::new(),
        }
    }
}

impl Mesh {
    pub fn new() -> Mesh {
        Mesh::default()
    }

    pub fn clear(&mut self) {
        self.tris.clear();
        self.inside = None;
    }

    /// It has as many triangles as it takes ([`TRIS_MAX`]).
    pub fn full(&self) -> bool {
        self.tris.len() >= 3 * TRIS_MAX
    }

    fn tri(&mut self, a: Vtx, b: Vtx, c: Vtx) {
        // (a shape of more is a list's mistake, or its malice: cut short)
        if self.tris.len() >= 3 * TRIS_MAX {
            return;
        }
        self.tris.extend_from_slice(&[a, b, c]);
    }

    /// The quad a b c d (in order around it) as two triangles.
    fn quad(&mut self, a: Vtx, b: Vtx, c: Vtx, d: Vtx) {
        self.tri(a, b, c);
        self.tri(a, c, d);
    }

    /// The inside of a convex contour (or one every point of which the
    /// first sees, as a pie's centre), anti-aliased.
    pub fn fill_convex(&mut self, contour: &[P]) {
        let mut pts = core::mem::take(&mut self.pts);
        pts.clear();
        pts.extend_from_slice(contour);
        dedupe(&mut pts, 0, true);
        let a = area2(&pts);
        if pts.len() >= 3 && a != 0.0 {
            let mut ms = core::mem::take(&mut self.ms);
            miters(&pts, true, a.signum(), &mut ms);
            // thinner than a pixel: the inside can't move in half a pixel
            // from each side; the coverage is its thickness instead
            let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
            for p in &pts {
                (x0, y0, x1, y1) = (x0.min(p.0), y0.min(p.1), x1.max(p.0), y1.max(p.1));
            }
            // the thickness: the area over the longest side of its box
            let thick = (a.abs() / 2.0 / (x1 - x0).max(y1 - y0))
                .min(x1 - x0)
                .min(y1 - y0);
            let f = self.fringe;
            let inset = (thick / 2.0).min(f);
            let cov = if f > 0.0 {
                (thick / (2.0 * f)).min(1.0)
            } else {
                1.0
            };
            let n = pts.len();
            let first = self.tris.is_empty();
            self.inside = None;
            if first && cov >= 1.0 && x1 - x0 >= 2.0 * f + 16.0 && y1 - y0 >= 2.0 * f + 16.0 {
                let mut inner = core::mem::take(&mut self.inner);
                inner.clear();
                inner.extend((0..n).map(|i| add(pts[i], ms[i], -inset)));
                self.inside = inscribed(&inner);
                self.inner = inner;
            }
            let inner = |i: usize| v(add(pts[i], ms[i], -inset), cov);
            let outer = |i: usize| v(add(pts[i], ms[i], f), 0.0);
            for i in 1..n - 1 {
                self.tri(inner(0), inner(i), inner(i + 1));
            }
            for i in 0..n {
                let j = (i + 1) % n;
                self.quad(inner(i), inner(j), outer(j), outer(i));
            }
            self.ms = ms;
        }
        self.pts = pts;
    }

    /// The contour moved `d` to its outside (a fill-and-stroke's outline),
    /// its corners that stick out joined by `join`.
    pub fn grow(&mut self, contour: &[P], d: f32, join: Join, out: &mut Vec<P>) {
        let mut ms = core::mem::take(&mut self.ms);
        let side = if area2(contour) < 0.0 { -1.0 } else { 1.0 };
        miters(contour, true, side, &mut ms);
        out.clear();
        let n = contour.len();
        for i in 0..n {
            let p = contour[i];
            let (a, b) = (
                normal(contour[(i + n - 1) % n], p),
                normal(p, contour[(i + 1) % n]),
            );
            let (a, b) = ((a.0 * side, a.1 * side), (b.0 * side, b.1 * side));
            // sticking out: the outside normals turn the contour's way
            let out_turn = (a.0 * b.1 - a.1 * b.0) * side > 0.0;
            let one = !out_turn
                || (join == Join::Miter && !past_limit(a, b))
                || slight(a, b, d, self.tol);
            if one {
                out.push(add(p, ms[i], d));
                continue;
            }
            let steps = join_steps(join, a, b, d, self.tol);
            out.extend((0..=steps).map(|k| fan(p, a, b, 1.0, d, steps, k)));
        }
        self.ms = ms;
    }

    /// A line `width` wide along `contour`, closed or open (then ended by
    /// `cap`), its corners joined by `join`; a width under a pixel is a
    /// pixel wide at that coverage.
    pub fn stroke(&mut self, contour: &[P], width: f32, closed: bool, cap: Cap, join: Join) {
        self.inside = None;
        let (f, tol) = (self.fringe, self.tol);
        let mut pts = core::mem::take(&mut self.pts);
        pts.clear();
        pts.extend_from_slice(contour);
        dedupe(&mut pts, 0, closed);
        let hw = width.max(0.0) / 2.0;
        // two points closed: the segment there and back
        let closed = closed && pts.len() > 2;
        if pts.len() == 1 {
            // a dot: its cap all round
            let p = pts[0];
            let h = hw.max(f);
            match cap {
                Cap::Butt => {}
                Cap::Round => self.disk(p, h),
                Cap::Square => {
                    let sq = [
                        (p.0 - h, p.1 - h),
                        (p.0 + h, p.1 - h),
                        (p.0 + h, p.1 + h),
                        (p.0 - h, p.1 + h),
                    ];
                    self.fill_convex(&sq);
                }
            }
            self.pts = pts;
            return;
        }
        if pts.len() < 2 {
            self.pts = pts;
            return;
        }
        let n = pts.len();
        let dir = |a: P, b: P| {
            let d = (b.0 - a.0, b.1 - a.1);
            let l = len(d);
            (d.0 / l, d.1 / l)
        };
        let (t0, t1) = (dir(pts[1], pts[0]), dir(pts[n - 2], pts[n - 1]));
        if !closed {
            match cap {
                Cap::Square => {
                    // out by half the width, less what the end's fringe
                    // straddles it by
                    pts[0] = add(pts[0], t0, hw - f);
                    pts[n - 1] = add(pts[n - 1], t1, hw - f);
                }
                Cap::Butt => {
                    // the end's fringe straddles it
                    let total: f32 = pts
                        .windows(2)
                        .map(|w| len((w[1].0 - w[0].0, w[1].1 - w[0].1)))
                        .sum();
                    let k = (total / 4.0).min(f);
                    pts[0] = add(pts[0], t0, -k);
                    pts[n - 1] = add(pts[n - 1], t1, -k);
                }
                Cap::Round => {}
            }
        }
        let mut ms = core::mem::take(&mut self.ms);
        miters(&pts, closed, 1.0, &mut ms);
        let thin = hw < f;
        // a corner that isn't one mitered row: the normals of the edges
        // into and out of it, and the side it sticks out on (1: the
        // normals', -1 the other)
        let joint = |i: usize| -> Option<(P, P, f32)> {
            if thin || (!closed && (i == 0 || i == n - 1)) {
                return None;
            }
            let (a, b) = (
                normal(pts[(i + n - 1) % n], pts[i]),
                normal(pts[i], pts[(i + 1) % n]),
            );
            if join == Join::Miter && !past_limit(a, b) {
                return None;
            }
            if slight(a, b, hw, tol) {
                return None;
            }
            let cross = a.0 * b.1 - a.1 * b.0;
            Some((a, b, if cross > 0.0 { 1.0 } else { -1.0 }))
        };
        let mut joints = core::mem::take(&mut self.joints);
        joints.clear();
        joints.extend((0..n).map(joint));
        let joint = |i: usize| joints[i];
        // the row across the line at a point, from one side's outer edge
        // to the other's: where the edge before it ends, or the one after
        // it starts (the same but at a joint's outside)
        let row = |i: usize, after: bool, out: &mut [Vtx; 4]| -> usize {
            let (p, m) = (pts[i], ms[i]);
            if thin {
                out[0] = v(add(p, m, 2.0 * f), 0.0);
                out[1] = v(p, hw / f);
                out[2] = v(add(p, m, -2.0 * f), 0.0);
                return 3;
            }
            let (mut plus, mut minus) = (m, m);
            if let Some((a, b, o)) = joint(i) {
                let e = if after { b } else { a };
                if o > 0.0 {
                    plus = e;
                } else {
                    minus = e;
                }
            }
            out[0] = v(add(p, plus, hw + f), 0.0);
            out[1] = v(add(p, plus, hw - f), 1.0);
            out[2] = v(add(p, minus, f - hw), 1.0);
            out[3] = v(add(p, minus, -f - hw), 0.0);
            4
        };
        let (mut a, mut b) = ([v((0.0, 0.0), 0.0); 4], [v((0.0, 0.0), 0.0); 4]);
        let segs = if closed { n } else { n - 1 };
        for i in 0..segs {
            let k = row(i, true, &mut a);
            row((i + 1) % n, false, &mut b);
            for r in 0..k - 1 {
                self.quad(a[r], b[r], b[r + 1], a[r + 1]);
            }
        }
        // the joints' outsides: a fan from the inside corner
        for i in 0..n {
            if self.full() {
                break;
            }
            let Some((na, nb, o)) = joint(i) else {
                continue;
            };
            let p = pts[i];
            let c = v(add(p, ms[i], -o * (hw - f)), 1.0);
            let steps = join_steps(join, na, nb, hw + f, tol);
            let at = |k: usize, r: f32, c: f32| v(fan(p, na, nb, o, r, steps, k), c);
            for k in 0..steps {
                let (i0, i1) = (at(k, hw - f, 1.0), at(k + 1, hw - f, 1.0));
                let (o0, o1) = (at(k, hw + f, 0.0), at(k + 1, hw + f, 0.0));
                self.tri(c, i0, i1);
                self.quad(i0, i1, o1, o0);
            }
        }
        if !closed {
            for (i, t) in [(0, t0), (n - 1, t1)] {
                let k = row(i, i == 0, &mut a);
                match cap {
                    Cap::Round => self.half_disk(pts[i], ms[i], t, hw),
                    _ => {
                        for r in 0..k - 1 {
                            let (p, q) = (a[r], a[r + 1]);
                            let p2 = v(add((p.x, p.y), t, 2.0 * f), 0.0);
                            let q2 = v(add((q.x, q.y), t, 2.0 * f), 0.0);
                            self.quad(p, q, q2, p2);
                        }
                    }
                }
            }
        }
        self.ms = ms;
        self.pts = pts;
        self.joints = joints;
    }

    /// A disk of radius `r` at `c`.
    fn disk(&mut self, c: P, r: f32) {
        let mut pts = Vec::new();
        oval(&mut pts, c.0, c.1, r, r, self.tol);
        self.fill_convex(&pts);
    }

    /// The half disk of radius `hw` at an open line's end `c`, its flat
    /// side on the line's end row (normal `m`), bulging along `t`.
    fn half_disk(&mut self, c: P, m: P, t: P, hw: f32) {
        let f = self.fringe;
        let ml = len(m).max(1e-6);
        let n = (m.0 / ml, m.1 / ml);
        let segs = segments(hw + f, core::f32::consts::PI, self.tol).max(2);
        let thin = hw < f;
        let (core_r, core_c, outer_r) = if thin {
            (0.0, hw / f, 2.0 * f)
        } else {
            (hw - f, 1.0, hw + f)
        };
        // the inner points out for the chords' area (the ends stay on
        // the line's sides)
        let scale = chord_scale(core::f32::consts::PI / segs as f32);
        let at = |k: usize, r: f32| {
            let a = core::f32::consts::PI * k as f32 / segs as f32;
            let d = (n.0 * cosf(a) + t.0 * sinf(a), n.1 * cosf(a) + t.1 * sinf(a));
            add(c, d, if k == 0 || k == segs { r } else { r * scale })
        };
        for k in 0..segs {
            let (i0, i1) = (v(at(k, core_r), core_c), v(at(k + 1, core_r), core_c));
            let (o0, o1) = (v(at(k, outer_r), 0.0), v(at(k + 1, outer_r), 0.0));
            if !thin {
                self.tri(v(c, 1.0), i0, i1);
            }
            self.quad(i0, i1, o1, o0);
        }
    }
}

/// How a stroke's corners look (Android's `Paint.Join`): the sides
/// carried on to a point (a corner sharper than the miter limit, 4, is
/// cut as a bevel), rounded, or cut straight across.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Join {
    Miter,
    Round,
    Bevel,
}

/// How an open line ends (Android's `Paint.Cap`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cap {
    Butt,
    Round,
    Square,
}

/// `tris` cut to the rectangle x0..x1, y0..y1 (each triangle clipped, its
/// coverage interpolated), into `out`.
pub fn clip(tris: &[Vtx], x0: f32, y0: f32, x1: f32, y1: f32, out: &mut Vec<Vtx>) {
    let mut a: Vec<Vtx> = Vec::with_capacity(9);
    let mut b: Vec<Vtx> = Vec::with_capacity(9);
    for t in tris.chunks_exact(3) {
        let (mut lx, mut ly, mut hx, mut hy) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for p in t {
            (lx, ly, hx, hy) = (lx.min(p.x), ly.min(p.y), hx.max(p.x), hy.max(p.y));
        }
        if hx <= x0 || lx >= x1 || hy <= y0 || ly >= y1 {
            continue;
        }
        if lx >= x0 && hx <= x1 && ly >= y0 && hy <= y1 {
            out.extend_from_slice(t);
            continue;
        }
        a.clear();
        a.extend_from_slice(t);
        // (axis x?, the limit, keep the side above it?)
        for (on_x, lim, above) in [
            (true, x0, true),
            (true, x1, false),
            (false, y0, true),
            (false, y1, false),
        ] {
            b.clear();
            let d = |p: &Vtx| {
                let s = if on_x { p.x - lim } else { p.y - lim };
                if above { s } else { -s }
            };
            for i in 0..a.len() {
                let (p, q) = (a[i], a[(i + 1) % a.len()]);
                let (dp, dq) = (d(&p), d(&q));
                if dp >= 0.0 {
                    b.push(p);
                }
                if (dp >= 0.0) != (dq >= 0.0) {
                    let k = dp / (dp - dq);
                    let mut c = Vtx {
                        x: p.x + (q.x - p.x) * k,
                        y: p.y + (q.y - p.y) * k,
                        c: p.c + (q.c - p.c) * k,
                    };
                    // exactly on the limit
                    if on_x {
                        c.x = lim;
                    } else {
                        c.y = lim;
                    }
                    b.push(c);
                }
            }
            core::mem::swap(&mut a, &mut b);
            if a.len() < 3 {
                break;
            }
        }
        for i in 1..a.len().saturating_sub(1) {
            out.extend_from_slice(&[a[0], a[i], a[i + 1]]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The area under the coverage: what the triangles cover in all.
    fn ink(tris: &[Vtx]) -> f32 {
        tris.chunks_exact(3)
            .map(|t| {
                let a = ((t[1].x - t[0].x) * (t[2].y - t[0].y)
                    - (t[2].x - t[0].x) * (t[1].y - t[0].y))
                    .abs()
                    / 2.0;
                a * (t[0].c + t[1].c + t[2].c) / 3.0
            })
            .sum()
    }

    #[test]
    fn areas() {
        let mut m = Mesh::new();
        m.fill_convex(&[(10.0, 10.0), (30.0, 10.0), (30.0, 20.0), (10.0, 20.0)]);
        // (a fringe corner adds 1/12)
        assert!((ink(&m.tris) - 200.0).abs() < 0.4, "{}", ink(&m.tris));
        // the other way round, the same
        m.clear();
        m.fill_convex(&[(10.0, 20.0), (30.0, 20.0), (30.0, 10.0), (10.0, 10.0)]);
        assert!((ink(&m.tris) - 200.0).abs() < 0.4);
        // a circle of radius 20: pi r^2
        m.clear();
        let mut c = Vec::new();
        oval(&mut c, 50.0, 50.0, 20.0, 20.0, TOLERANCE);
        m.fill_convex(&c);
        let want = core::f32::consts::PI * 400.0;
        assert!(
            (ink(&m.tris) - want).abs() / want < 0.01,
            "{}",
            ink(&m.tris)
        );
        // a ring 4 wide around it: 2 pi r w
        m.clear();
        m.stroke(&c, 4.0, true, Cap::Butt, Join::Miter);
        let want = core::f32::consts::TAU * 20.0 * 4.0;
        assert!(
            (ink(&m.tris) - want).abs() / want < 0.02,
            "{}",
            ink(&m.tris)
        );
        // a hairline 0.5 wide, 10 long: 5; butt ends exact
        m.clear();
        m.stroke(
            &[(0.0, 0.0), (10.0, 0.0)],
            0.5,
            false,
            Cap::Butt,
            Join::Miter,
        );
        assert!((ink(&m.tris) - 5.0).abs() < 0.3, "{}", ink(&m.tris));
        // 3 wide, 10 long, butt / square / round
        for (cap, want) in [
            (Cap::Butt, 30.0),
            (Cap::Square, 39.0),
            (Cap::Round, 30.0 + core::f32::consts::PI * 2.25),
        ] {
            m.clear();
            m.stroke(&[(0.0, 0.0), (10.0, 0.0)], 3.0, false, cap, Join::Miter);
            assert!(
                (ink(&m.tris) - want).abs() < 0.4,
                "{cap:?} {}",
                ink(&m.tris)
            );
        }
        // a 0.3-thin rectangle: its area
        m.clear();
        m.fill_convex(&[(0.0, 0.0), (10.0, 0.0), (10.0, 0.3), (0.0, 0.3)]);
        assert!((ink(&m.tris) - 3.0).abs() < 1.0, "{}", ink(&m.tris));
    }

    #[test]
    fn joins() {
        // a corner: 20 along, 20 down, 4 wide
        let l = [(0.0, 0.0), (20.0, 0.0), (20.0, 20.0)];
        let pi = core::f32::consts::PI;
        // the miter's square corner, cut across, a quarter disk
        let wants = [
            (Join::Miter, 160.0),
            (Join::Bevel, 158.0),
            (Join::Round, 156.0 + pi),
        ];
        for fringe in [FRINGE, 0.0] {
            for (join, want) in wants {
                let mut m = Mesh::new();
                m.fringe = fringe;
                m.stroke(&l, 4.0, false, Cap::Butt, join);
                assert!(
                    (ink(&m.tris) - want).abs() < 0.4,
                    "{join:?} {fringe} {}",
                    ink(&m.tris)
                );
            }
        }
        // the other way round the corner, and closed (three corners of a
        // triangle with legs 30: the bevels take 3 x 2 off where they are
        // right angles... the sharp ones are past the miter limit at 45
        // degrees? no: 1 / sin(22.5) = 2.6, kept)
        let mut m = Mesh::new();
        m.stroke(
            &[(20.0, 20.0), (20.0, 0.0), (0.0, 0.0)],
            4.0,
            false,
            Cap::Butt,
            Join::Bevel,
        );
        assert!((ink(&m.tris) - 158.0).abs() < 0.4, "{}", ink(&m.tris));
        // a spike sharper than the limit (4): a bevel instead of a miter
        // (which would add over 16 half widths of point)
        let spike = [(0.0, 0.0), (40.0, 2.0), (0.0, 4.0)];
        m.clear();
        m.stroke(&spike, 4.0, false, Cap::Butt, Join::Miter);
        let far = m.tris.iter().map(|p| p.x).fold(0.0, f32::max);
        assert!(far < 44.0, "{far}");
        // a square grown by 5 with round corners: its area, the sides'
        // strips, a disk
        let sq = [(10.0, 10.0), (30.0, 10.0), (30.0, 30.0), (10.0, 30.0)];
        let mut out = Vec::new();
        m.grow(&sq, 5.0, Join::Round, &mut out);
        m.clear();
        m.fill_convex(&out);
        let want = 400.0 + 4.0 * 100.0 + pi * 25.0;
        assert!(
            (ink(&m.tris) - want).abs() / want < 0.01,
            "{}",
            ink(&m.tris)
        );
        m.grow(&sq, 5.0, Join::Bevel, &mut out);
        assert_eq!(out.len(), 8);
        m.grow(&sq, 5.0, Join::Miter, &mut out);
        assert_eq!(out, [(5.0, 5.0), (35.0, 5.0), (35.0, 35.0), (5.0, 35.0)]);
    }

    #[test]
    fn clipped() {
        let mut m = Mesh::new();
        m.fill_convex(&[(0.0, 0.0), (20.0, 0.0), (20.0, 20.0), (0.0, 20.0)]);
        let mut out = Vec::new();
        clip(&m.tris, 10.0, 5.0, 100.0, 15.0, &mut out);
        assert!((ink(&out) - 100.0).abs() < 0.01, "{}", ink(&out));
        assert!(out.iter().all(|p| p.x >= 10.0 && p.y >= 5.0 && p.y <= 15.0));
    }
}
