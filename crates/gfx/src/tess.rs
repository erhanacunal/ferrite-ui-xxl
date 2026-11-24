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
use libm::{acosf, ceilf, cosf, sinf, sqrtf};

/// A triangle corner: where, and the coverage there (0..=1).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Vtx {
    pub x: f32,
    pub y: f32,
    pub c: f32,
}

pub type P = (f32, f32);

/// How far a curve's chords may stray from it, pixels.
const TOLERANCE: f32 = 0.2;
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

/// Chords for `sweep` radians of a circle of radius `r`.
pub fn segments(r: f32, sweep: f32) -> usize {
    let sweep = sweep.abs();
    if r <= TOLERANCE {
        return ((sweep / (core::f32::consts::PI / 2.0)) as usize).max(1);
    }
    let step = 2.0 * acosf(1.0 - TOLERANCE / r);
    (ceilf(sweep / step) as usize).clamp(1, 1024)
}

/// Points of the ellipse at (cx, cy), radii rx, ry, from angle `a0` over
/// `sweep` (radians; positive is clockwise on the screen), both ends in.
pub fn arc(out: &mut Vec<P>, cx: f32, cy: f32, rx: f32, ry: f32, a0: f32, sweep: f32) {
    let n = segments(rx.max(ry), sweep);
    let k = chord_scale(sweep / n as f32);
    for i in 0..=n {
        let a = a0 + sweep * i as f32 / n as f32;
        out.push((cx + rx * k * cosf(a), cy + ry * k * sinf(a)));
    }
}

/// A whole ellipse's contour (not closed: the last point isn't the first).
pub fn oval(out: &mut Vec<P>, cx: f32, cy: f32, rx: f32, ry: f32) {
    let tau = core::f32::consts::TAU;
    let n = segments(rx.max(ry), tau).max(8);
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
pub fn round_rect(out: &mut Vec<P>, l: f32, t: f32, r: f32, b: f32, rx: f32, ry: f32) {
    let rx = rx.clamp(0.0, (r - l) / 2.0);
    let ry = ry.clamp(0.0, (b - t) / 2.0);
    if rx <= 0.0 || ry <= 0.0 {
        out.extend_from_slice(&[(l, t), (r, t), (r, b), (l, b)]);
        return;
    }
    use core::f32::consts::{FRAC_PI_2, PI};
    let start = out.len();
    arc(out, r - rx, t + ry, rx, ry, -FRAC_PI_2, FRAC_PI_2);
    arc(out, r - rx, b - ry, rx, ry, 0.0, FRAC_PI_2);
    arc(out, l + rx, b - ry, rx, ry, FRAC_PI_2, FRAC_PI_2);
    arc(out, l + rx, t + ry, rx, ry, PI, FRAC_PI_2);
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

/// Triangles in `tris` (three [`Vtx`] each), with scratch room.
#[derive(Default, Debug)]
pub struct Mesh {
    pub tris: Vec<Vtx>,
    pts: Vec<P>,
    ms: Vec<P>,
}

impl Mesh {
    pub fn new() -> Mesh {
        Mesh::default()
    }

    pub fn clear(&mut self) {
        self.tris.clear();
    }

    fn tri(&mut self, a: Vtx, b: Vtx, c: Vtx) {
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
            let inset = (thick / 2.0).min(0.5);
            let cov = thick.min(1.0);
            let n = pts.len();
            let inner = |i: usize| v(add(pts[i], ms[i], -inset), cov);
            let outer = |i: usize| v(add(pts[i], ms[i], 0.5), 0.0);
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

    /// The contour moved `d` to its outside (a fill-and-stroke's outline).
    pub fn grow(&mut self, contour: &[P], d: f32, out: &mut Vec<P>) {
        let mut ms = core::mem::take(&mut self.ms);
        let a = area2(contour);
        miters(contour, true, if a < 0.0 { -1.0 } else { 1.0 }, &mut ms);
        out.clear();
        out.extend(contour.iter().zip(&ms).map(|(&p, &m)| add(p, m, d)));
        self.ms = ms;
    }

    /// A line `width` wide along `contour`, closed or open (then ended by
    /// `cap`); a width under a pixel is a pixel wide at that coverage.
    pub fn stroke(&mut self, contour: &[P], width: f32, closed: bool, cap: Cap) {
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
            match cap {
                Cap::Butt => {}
                Cap::Round => self.disk(p, hw.max(0.5)),
                Cap::Square => {
                    let h = hw.max(0.5);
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
                    // out by half the width, less the half pixel the
                    // end's fringe straddles it by
                    pts[0] = add(pts[0], t0, hw - 0.5);
                    pts[n - 1] = add(pts[n - 1], t1, hw - 0.5);
                }
                Cap::Butt => {
                    // the end's fringe straddles it
                    let total: f32 = pts
                        .windows(2)
                        .map(|w| len((w[1].0 - w[0].0, w[1].1 - w[0].1)))
                        .sum();
                    let k = (total / 4.0).min(0.5);
                    pts[0] = add(pts[0], t0, -k);
                    pts[n - 1] = add(pts[n - 1], t1, -k);
                }
                Cap::Round => {}
            }
        }
        let mut ms = core::mem::take(&mut self.ms);
        let side = if closed && area2(&pts) < 0.0 {
            -1.0
        } else {
            1.0
        };
        miters(&pts, closed, side, &mut ms);
        // the rows across the line at each point, from one side's outer
        // edge to the other's
        let thin = hw < 0.5;
        let across = |i: usize, out: &mut [Vtx; 4]| -> usize {
            let (p, m) = (pts[i], ms[i]);
            if thin {
                out[0] = v(add(p, m, 1.0), 0.0);
                out[1] = v(p, 2.0 * hw);
                out[2] = v(add(p, m, -1.0), 0.0);
                3
            } else {
                out[0] = v(add(p, m, hw + 0.5), 0.0);
                out[1] = v(add(p, m, hw - 0.5), 1.0);
                out[2] = v(add(p, m, 0.5 - hw), 1.0);
                out[3] = v(add(p, m, -0.5 - hw), 0.0);
                4
            }
        };
        let (mut a, mut b) = ([v((0.0, 0.0), 0.0); 4], [v((0.0, 0.0), 0.0); 4]);
        let segs = if closed { n } else { n - 1 };
        for i in 0..segs {
            let k = across(i, &mut a);
            across((i + 1) % n, &mut b);
            for r in 0..k - 1 {
                self.quad(a[r], b[r], b[r + 1], a[r + 1]);
            }
        }
        if !closed {
            for (i, t) in [(0, t0), (n - 1, t1)] {
                let k = across(i, &mut a);
                match cap {
                    Cap::Round => self.half_disk(pts[i], ms[i], t, hw),
                    _ => {
                        for r in 0..k - 1 {
                            let (p, q) = (a[r], a[r + 1]);
                            let p2 = v(add((p.x, p.y), t, 1.0), 0.0);
                            let q2 = v(add((q.x, q.y), t, 1.0), 0.0);
                            self.quad(p, q, q2, p2);
                        }
                    }
                }
            }
        }
        self.ms = ms;
        self.pts = pts;
    }

    /// A disk of radius `r` at `c`.
    fn disk(&mut self, c: P, r: f32) {
        let mut pts = Vec::new();
        oval(&mut pts, c.0, c.1, r, r);
        self.fill_convex(&pts);
    }

    /// The half disk of radius `hw` at an open line's end `c`, its flat
    /// side on the line's end row (normal `m`), bulging along `t`.
    fn half_disk(&mut self, c: P, m: P, t: P, hw: f32) {
        let ml = len(m).max(1e-6);
        let n = (m.0 / ml, m.1 / ml);
        let segs = segments(hw + 0.5, core::f32::consts::PI).max(2);
        let thin = hw < 0.5;
        let (core_r, core_c, outer_r) = if thin {
            (0.0, 2.0 * hw, 1.0)
        } else {
            (hw - 0.5, 1.0, hw + 0.5)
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
        oval(&mut c, 50.0, 50.0, 20.0, 20.0);
        m.fill_convex(&c);
        let want = core::f32::consts::PI * 400.0;
        assert!(
            (ink(&m.tris) - want).abs() / want < 0.01,
            "{}",
            ink(&m.tris)
        );
        // a ring 4 wide around it: 2 pi r w
        m.clear();
        m.stroke(&c, 4.0, true, Cap::Butt);
        let want = core::f32::consts::TAU * 20.0 * 4.0;
        assert!(
            (ink(&m.tris) - want).abs() / want < 0.02,
            "{}",
            ink(&m.tris)
        );
        // a hairline 0.5 wide, 10 long: 5; butt ends exact
        m.clear();
        m.stroke(&[(0.0, 0.0), (10.0, 0.0)], 0.5, false, Cap::Butt);
        assert!((ink(&m.tris) - 5.0).abs() < 0.3, "{}", ink(&m.tris));
        // 3 wide, 10 long, butt / square / round
        for (cap, want) in [
            (Cap::Butt, 30.0),
            (Cap::Square, 39.0),
            (Cap::Round, 30.0 + core::f32::consts::PI * 2.25),
        ] {
            m.clear();
            m.stroke(&[(0.0, 0.0), (10.0, 0.0)], 3.0, false, cap);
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
    fn clipped() {
        let mut m = Mesh::new();
        m.fill_convex(&[(0.0, 0.0), (20.0, 0.0), (20.0, 20.0), (0.0, 20.0)]);
        let mut out = Vec::new();
        clip(&m.tris, 10.0, 5.0, 100.0, 15.0, &mut out);
        assert!((ink(&out) - 100.0).abs() < 0.01, "{}", ink(&out));
        assert!(out.iter().all(|p| p.x >= 10.0 && p.y >= 5.0 && p.y <= 15.0));
    }
}
