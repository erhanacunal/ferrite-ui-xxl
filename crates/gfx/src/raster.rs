//! The software player's triangles ([`crate::tess`]'s): each pixel whose
//! centre a triangle holds gets the coverage interpolated there, as a GPU
//! samples it. A centre on an edge belongs to the triangle on its right /
//! below (half-open spans and rows), and a shared edge is worked out the
//! same way from both sides, so the triangles of a shape cover each pixel
//! once.

use crate::paint::Fill;
use crate::tess::Vtx;
use crate::{SPAN, Target, alpha};
use libm::ceilf;

/// x of the edge a → b (a above b) at height y.
fn edge_x(a: &Vtx, b: &Vtx, y: f32) -> f32 {
    a.x + (y - a.y) * (b.x - a.x) / (b.y - a.y)
}

/// Fills `tris` (three vertices each), (dx, dy) from where they say and
/// inside the target there, with `fill` (in their coordinates).
pub fn tris(s: &mut impl Target, tris: &[Vtx], fill: &Fill, dx: i32, dy: i32) {
    let (dx, dy) = (dx as f32, dy as f32);
    let (w, h) = s.size();
    let mut cov = [0u8; SPAN];
    let mut px = [0u32; SPAN];
    for t in tris.chunks_exact(3) {
        let mut v = [t[0], t[1], t[2]];
        for p in &mut v {
            (p.x, p.y) = (p.x + dx, p.y + dy);
        }
        // top to bottom (ties left to right): an edge's ends in one order
        // whichever triangle it is in
        v.sort_by(|a, b| a.y.total_cmp(&b.y).then(a.x.total_cmp(&b.x)));
        let [v0, v1, v2] = v;
        let det = (v1.x - v0.x) * (v2.y - v0.y) - (v2.x - v0.x) * (v1.y - v0.y);
        if det.abs() < 1e-9 {
            continue;
        }
        // the coverage's plane: c = v0.c + cx (x - v0.x) + cy (y - v0.y)
        let cx = ((v1.c - v0.c) * (v2.y - v0.y) - (v2.c - v0.c) * (v1.y - v0.y)) / det;
        let cy = ((v2.c - v0.c) * (v1.x - v0.x) - (v1.c - v0.c) * (v2.x - v0.x)) / det;
        let r0 = (ceilf(v0.y - 0.5) as i64).max(0);
        let r1 = (ceilf(v2.y - 0.5) as i64).min(h as i64);
        for row in r0..r1 {
            let yc = row as f32 + 0.5;
            let long = edge_x(&v0, &v2, yc);
            let short = if yc < v1.y {
                edge_x(&v0, &v1, yc)
            } else {
                edge_x(&v1, &v2, yc)
            };
            let (a, b) = if long < short {
                (long, short)
            } else {
                (short, long)
            };
            let c0 = (ceilf(a - 0.5) as i64).max(0);
            let c1 = (ceilf(b - 0.5) as i64).min(w as i64);
            let mut x = c0;
            while x < c1 {
                let n = ((c1 - x) as usize).min(SPAN);
                let at = |i: usize| {
                    let xc = (x as usize + i) as f32 + 0.5;
                    (v0.c + cx * (xc - v0.x) + cy * (yc - v0.y)).clamp(0.0, 1.0)
                };
                match fill {
                    Fill::Solid(color) => {
                        let k = alpha(*color) as f32;
                        for (i, c) in cov[..n].iter_mut().enumerate() {
                            *c = (at(i) * k + 0.5) as u8;
                        }
                        s.blend(x as usize, row as usize, &cov[..n], *color);
                    }
                    _ => {
                        let out = &mut px[..n];
                        s.read(x as usize, row as usize, out);
                        for (i, p) in out.iter_mut().enumerate() {
                            let xc = (x as usize + i) as f32 + 0.5;
                            *p = over(*p, fill.sample(xc - dx, yc - dy), at(i));
                        }
                        s.write(x as usize, row as usize, out);
                    }
                }
                x += n as i64;
            }
        }
    }
}

/// `r`'s pixels (inside the target) covered by `cov` (`r`'s width a row),
/// filled with `fill` (dx, dy) from where it is.
pub fn mask(s: &mut impl Target, r: crate::IRect, cov: &[u8], fill: &Fill, dx: i32, dy: i32) {
    let (dx, dy) = (dx as f32, dy as f32);
    let w = (r.x1 - r.x0) as usize;
    let mut scaled = [0u8; SPAN];
    let mut px = [0u32; SPAN];
    for (row, line) in cov.chunks_exact(w).enumerate() {
        let y = r.y0 as usize + row;
        for (i, part) in line.chunks(SPAN).enumerate() {
            let x = r.x0 as usize + i * SPAN;
            match fill {
                Fill::Solid(color) => {
                    let k = alpha(*color) as u32;
                    let out = &mut scaled[..part.len()];
                    for (o, &c) in out.iter_mut().zip(part) {
                        *o = ((c as u32 * k + 127) / 255) as u8;
                    }
                    s.blend(x, y, out, *color);
                }
                _ => {
                    let out = &mut px[..part.len()];
                    s.read(x, y, out);
                    let yc = y as f32 + 0.5;
                    for (k, (p, &c)) in out.iter_mut().zip(part).enumerate() {
                        let xc = (x + k) as f32 + 0.5;
                        *p = over(*p, fill.sample(xc - dx, yc - dy), c as f32 / 255.0);
                    }
                    s.write(x, y, out);
                }
            }
        }
    }
}

/// `src` (premultiplied ARGB) at coverage `c` over the opaque `dst`.
pub(crate) fn over(dst: u32, src: u32, c: f32) -> u32 {
    let k = (c * 256.0) as u32;
    let a = ((src >> 24) * k) >> 8;
    let mix = |s: u32| {
        let f = ((src >> s & 255) * k) >> 8;
        let d = dst >> s & 255;
        ((f + (d * (255 - a) + 127) / 255).min(255)) << s
    };
    mix(16) | mix(8) | mix(0)
}
