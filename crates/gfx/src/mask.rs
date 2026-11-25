//! A path's fill as exact coverage (the area of each pixel inside it):
//! signed areas accumulated along each row (font-rs's rasterizer), the
//! winding then folded by the fill rule. For any outline (concave,
//! crossing itself, holes); both players draw the same coverage.

use alloc::vec::Vec;
use libm::{ceilf, floorf};

use crate::IRect;
use crate::tess::P;

/// Coverage of the contours (each closed implicitly) over `r` into `out`
/// (`r`'s width a row, 0..=255), by the non-zero rule or (`even_odd`)
/// the even-odd one. `acc` is scratch.
pub fn coverage(
    contours: &[&[P]],
    r: IRect,
    even_odd: bool,
    acc: &mut Vec<f32>,
    out: &mut Vec<u8>,
) {
    let (w, h) = ((r.x1 - r.x0) as usize, (r.y1 - r.y0) as usize);
    acc.clear();
    acc.resize(w * h + 2, 0.0);
    let (ox, oy) = (r.x0 as f32, r.y0 as f32);
    for c in contours {
        let n = c.len();
        for i in 0..n {
            let (a, b) = (c[i], c[(i + 1) % n]);
            line(acc, w, h, (a.0 - ox, a.1 - oy), (b.0 - ox, b.1 - oy));
        }
    }
    out.clear();
    out.resize(w * h, 0);
    // one running sum over all rows: an edge on the right border puts
    // its last area in the next row's first cell, and each row's areas sum
    // to 0, so that carries over right
    let mut sum = 0.0f32;
    let mut last = 0u8;
    for (o, &a) in out.iter_mut().zip(acc.iter()) {
        // no edge here (most pixels): as the one before
        if a != 0.0 {
            sum += a;
            let mut c = sum.abs();
            if even_odd {
                c %= 2.0;
                if c > 1.0 {
                    c = 2.0 - c;
                }
            }
            last = (c.min(1.0) * 255.0 + 0.5) as u8;
        }
        *o = last;
    }
}

/// The signed area right of a → b in each pixel it crosses, into the
/// rows' accumulators (x clamped to 0..=w: what lies left of the area
/// still counts for the pixels right of it).
fn line(acc: &mut [f32], w: usize, h: usize, a: P, b: P) {
    if a.1 == b.1 {
        return;
    }
    let cx = |x: f32| x.clamp(0.0, w as f32);
    let (dir, p0, p1) = if a.1 < b.1 { (1.0, a, b) } else { (-1.0, b, a) };
    let dxdy = (p1.0 - p0.0) / (p1.1 - p0.1);
    let mut x = p0.0;
    if p0.1 < 0.0 {
        x -= p0.1 * dxdy;
    }
    let y0 = p0.1.max(0.0) as usize;
    let y1 = (ceilf(p1.1).max(0.0) as usize).min(h);
    for y in y0..y1 {
        let row = y * w;
        let dy = ((y + 1) as f32).min(p1.1) - (y as f32).max(p0.1);
        let xnext = x + dxdy * dy;
        let d = dy * dir;
        let (x0, x1) = if x < xnext {
            (cx(x), cx(xnext))
        } else {
            (cx(xnext), cx(x))
        };
        let x0f = floorf(x0);
        let x0i = x0f as usize;
        let x1c = ceilf(x1);
        let x1i = x1c as usize;
        if x1i <= x0i + 1 {
            // within one pixel: split by where the middle falls
            let xm = 0.5 * (x0 + x1) - x0f;
            acc[row + x0i] += d - d * xm;
            acc[row + x0i + 1] += d * xm;
        } else {
            let s = 1.0 / (x1 - x0);
            let f0 = x0 - x0f;
            let a0 = 0.5 * s * (1.0 - f0) * (1.0 - f0);
            let f1 = x1 - x1c + 1.0;
            let am = 0.5 * s * f1 * f1;
            acc[row + x0i] += d * a0;
            if x1i == x0i + 2 {
                acc[row + x0i + 1] += d * (1.0 - a0 - am);
            } else {
                let a1 = s * (1.5 - f0);
                acc[row + x0i + 1] += d * (a1 - a0);
                for xi in x0i + 2..x1i - 1 {
                    acc[row + xi] += d * s;
                }
                let a2 = a1 + (x1i - x0i - 3) as f32 * s;
                acc[row + x1i - 1] += d * (1.0 - a2 - am);
            }
            acc[row + x1i] += d * am;
        }
        x = xnext;
    }
}

/// Points along a quadratic Bézier from `p0` (not included) to `p2`.
/// (its chords within `tol` of it).
pub fn quad(out: &mut Vec<P>, p0: P, p1: P, p2: P, tol: f32) {
    let dd = len((p0.0 - 2.0 * p1.0 + p2.0, p0.1 - 2.0 * p1.1 + p2.1));
    let n = (ceilf(libm::sqrtf(dd / (8.0 * tol))) as usize).clamp(1, 256);
    for i in 1..=n {
        let t = i as f32 / n as f32;
        let u = 1.0 - t;
        out.push((
            u * u * p0.0 + 2.0 * u * t * p1.0 + t * t * p2.0,
            u * u * p0.1 + 2.0 * u * t * p1.1 + t * t * p2.1,
        ));
    }
}

/// Points along a cubic Bézier from `p0` (not included) to `p3`.
pub fn cubic(out: &mut Vec<P>, p0: P, p1: P, p2: P, p3: P, tol: f32) {
    let d1 = len((p0.0 - 2.0 * p1.0 + p2.0, p0.1 - 2.0 * p1.1 + p2.1));
    let d2 = len((p1.0 - 2.0 * p2.0 + p3.0, p1.1 - 2.0 * p2.1 + p3.1));
    let n = (ceilf(libm::sqrtf(0.75 * d1.max(d2) / tol)) as usize).clamp(1, 256);
    for i in 1..=n {
        let t = i as f32 / n as f32;
        let u = 1.0 - t;
        let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
        out.push((
            a * p0.0 + b * p1.0 + c * p2.0 + d * p3.0,
            a * p0.1 + b * p1.1 + c * p2.1 + d * p3.1,
        ));
    }
}

/// How far a curve's chords may stray from it, pixels (the chords lie
/// inside a convex curve: its area shrinks by about 2/3 of this per pixel
/// of its length).
pub const TOLERANCE: f32 = 0.05;

fn len(d: P) -> f32 {
    libm::sqrtf(d.0 * d.0 + d.1 * d.1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn total(c: &[u8]) -> f32 {
        c.iter().map(|&v| v as f32 / 255.0).sum()
    }

    #[test]
    fn exact_areas_and_rules() {
        let r = IRect {
            x0: 0,
            y0: 0,
            x1: 40,
            y1: 40,
        };
        let (mut acc, mut out) = (Vec::new(), Vec::new());
        // a triangle off the grid: its area
        let tri = [(3.3, 2.7), (30.1, 9.9), (12.6, 35.2)];
        coverage(&[&tri], r, false, &mut acc, &mut out);
        let area = ((30.1 - 3.3) * (35.2 - 2.7) - (12.6 - 3.3) * (9.9 - 2.7)) / 2.0f32;
        assert!((total(&out) - area).abs() < 0.5, "{} {area}", total(&out));
        // a square with a square hole the same way round: non-zero fills
        // it, even-odd leaves the hole; the other way round, both do
        let outer = [(5.0, 5.0), (35.0, 5.0), (35.0, 35.0), (5.0, 35.0)];
        let same = [(15.0, 15.0), (25.0, 15.0), (25.0, 25.0), (15.0, 25.0)];
        let back = [(15.0, 15.0), (15.0, 25.0), (25.0, 25.0), (25.0, 15.0)];
        coverage(&[&outer, &same], r, false, &mut acc, &mut out);
        assert_eq!((total(&out), out[20 * 40 + 20]), (900.0, 255));
        coverage(&[&outer, &same], r, true, &mut acc, &mut out);
        assert_eq!((total(&out), out[20 * 40 + 20]), (800.0, 0));
        coverage(&[&outer, &back], r, false, &mut acc, &mut out);
        assert_eq!(total(&out), 800.0);
        // cut by the area: what lies left of it still winds
        let r2 = IRect {
            x0: 20,
            y0: 0,
            x1: 40,
            y1: 40,
        };
        coverage(&[&outer], r2, false, &mut acc, &mut out);
        assert_eq!(total(&out), 15.0 * 30.0);
        // the area exactly the shape's box: edges on its right border
        let tight = IRect {
            x0: 5,
            y0: 5,
            x1: 35,
            y1: 35,
        };
        coverage(&[&outer, &back], tight, false, &mut acc, &mut out);
        assert_eq!(
            (total(&out), out[0], out[29], out[15 * 30 + 15]),
            (800.0, 255, 255, 0)
        );
        // a circle of cubics: pi r^2
        let k = 0.552_284_8 * 10.0;
        let mut c = alloc::vec![(30.0, 20.0)];
        cubic(
            &mut c,
            (30.0, 20.0),
            (30.0, 20.0 + k),
            (20.0 + k, 30.0),
            (20.0, 30.0),
            TOLERANCE,
        );
        cubic(
            &mut c,
            (20.0, 30.0),
            (20.0 - k, 30.0),
            (10.0, 20.0 + k),
            (10.0, 20.0),
            TOLERANCE,
        );
        cubic(
            &mut c,
            (10.0, 20.0),
            (10.0, 20.0 - k),
            (20.0 - k, 10.0),
            (20.0, 10.0),
            TOLERANCE,
        );
        cubic(
            &mut c,
            (20.0, 10.0),
            (20.0 + k, 10.0),
            (30.0, 20.0 - k),
            (30.0, 20.0),
            TOLERANCE,
        );
        coverage(&[&c], r, false, &mut acc, &mut out);
        let want = core::f32::consts::PI * 100.0;
        assert!((total(&out) - want).abs() / want < 0.01, "{}", total(&out));
    }
}
