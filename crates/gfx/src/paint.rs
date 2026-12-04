//! How shapes are drawn (Android's `Paint`): a color, fill or stroke, the
//! stroke's width, ends and corners; and linear gradients
//! (`LinearGradient`), baked into 256 premultiplied texels that both
//! players sample the same way (the GPU as a texture, bilinear, clamped to
//! its ends).

use alloc::sync::Arc;

use crate::Image;
use crate::matrix::Matrix;
use crate::tess::{Cap, Join};

/// Fill the shape, stroke its outline, or both (Android's `Paint.Style`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Style {
    Fill,
    Stroke,
    FillAndStroke,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Paint {
    /// ARGB; its alpha applies to a gradient too
    pub color: u32,
    pub style: Style,
    /// a stroke's width in pixels; 0 is a hairline (one pixel)
    pub width: f32,
    pub cap: Cap,
    pub join: Join,
}

impl Default for Paint {
    /// Android's: opaque black, filled, a hairline with butt ends and
    /// mitered corners.
    fn default() -> Paint {
        Paint {
            color: 0xff00_0000,
            style: Style::Fill,
            width: 0.0,
            cap: Cap::Butt,
            join: Join::Miter,
        }
    }
}

impl Paint {
    /// Style, cap and join as one word (the PAINT op's): style in bits
    /// 0-1, cap in 2-3, join in 4-5.
    pub fn flags(&self) -> u32 {
        let s = match self.style {
            Style::Fill => 0,
            Style::Stroke => 1,
            Style::FillAndStroke => 2,
        };
        let c = match self.cap {
            Cap::Butt => 0,
            Cap::Round => 1,
            Cap::Square => 2,
        };
        let j = match self.join {
            Join::Miter => 0,
            Join::Round => 1,
            Join::Bevel => 2,
        };
        s | c << 2 | j << 4
    }

    /// From the PAINT op's words; None if the flags are not a paint's.
    pub fn from_words(color: u32, flags: u32, width: f32) -> Option<Paint> {
        let style = match flags & 3 {
            0 => Style::Fill,
            1 => Style::Stroke,
            2 => Style::FillAndStroke,
            _ => return None,
        };
        let cap = match flags >> 2 & 3 {
            0 => Cap::Butt,
            1 => Cap::Round,
            2 => Cap::Square,
            _ => return None,
        };
        let join = match flags >> 4 & 3 {
            0 => Join::Miter,
            1 => Join::Round,
            2 => Join::Bevel,
            _ => return None,
        };
        (flags >> 6 == 0 && width.is_finite()).then_some(Paint {
            color,
            style,
            width: width.max(0.0),
            cap,
            join,
        })
    }
}

/// A linear gradient as recorded: from (x0, y0) to (x1, y1) (in the
/// coordinates of what is drawn with it: the matrix moves it along), its
/// stops as (color, position 0..=1) word pairs, positions rising.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Gradient<'a> {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub stops: &'a [u32],
}

/// Texels a gradient is baked into.
pub const TEXELS: usize = 256;

/// A gradient ready to draw: its texels (premultiplied ARGB, the paint's
/// alpha applied), and where a point falls along it.
#[derive(Clone, Debug)]
pub struct Baked {
    pub texels: [u32; TEXELS],
    /// t at a pixel (x, y) = gx x + gy y + g0
    gx: f32,
    gy: f32,
    g0: f32,
}

/// `c` with its alpha times `k` / 255, premultiplied.
fn premultiply(c: [f32; 4], k: u32) -> u32 {
    let a = c[0] * k as f32 / 255.0;
    let ch = |v: f32| ((v * a / 255.0) + 0.5) as u32;
    ((a + 0.5) as u32) << 24 | ch(c[1]) << 16 | ch(c[2]) << 8 | ch(c[3])
}

fn parts(c: u32) -> [f32; 4] {
    [
        (c >> 24) as f32,
        (c >> 16 & 255) as f32,
        (c >> 8 & 255) as f32,
        (c & 255) as f32,
    ]
}

impl Baked {
    /// `g` at the paint's `alpha` (0..=255), drawn under the matrix whose
    /// inverse is `inv` (pixels back to the gradient's coordinates). Colors
    /// are interpolated straight, then premultiplied (Skia's default).
    pub fn new(g: &Gradient, alpha: u8, inv: &Matrix) -> Baked {
        let stops: alloc::vec::Vec<(u32, f32)> = g
            .stops
            .chunks_exact(2)
            .map(|s| (s[0], f32::from_bits(s[1])))
            .collect();
        let mut texels = [0u32; TEXELS];
        for (i, t) in texels.iter_mut().enumerate() {
            let at = i as f32 / (TEXELS - 1) as f32;
            let c = match stops.iter().position(|s| s.1 > at) {
                _ if stops.is_empty() => [0.0; 4],
                Some(0) => parts(stops[0].0),
                None => parts(stops[stops.len() - 1].0),
                Some(k) => {
                    let (a, b) = (stops[k - 1], stops[k]);
                    let f = ((at - a.1) / (b.1 - a.1)).clamp(0.0, 1.0);
                    let (pa, pb) = (parts(a.0), parts(b.0));
                    core::array::from_fn(|j| pa[j] + (pb[j] - pa[j]) * f)
                }
            };
            *t = premultiply(c, alpha as u32);
        }
        let (dx, dy) = (g.x1 - g.x0, g.y1 - g.y0);
        let l2 = dx * dx + dy * dy;
        let (dx, dy) = if l2 > 0.0 {
            (dx / l2, dy / l2)
        } else {
            (0.0, 0.0)
        };
        // t = (inv p - p0) . d, d the axis over its length squared
        let i = &inv.0;
        Baked {
            texels,
            gx: i[0] * dx + i[3] * dy,
            gy: i[1] * dx + i[4] * dy,
            g0: (i[2] - g.x0) * dx + (i[5] - g.y0) * dy,
        }
    }

    /// Where the pixel position (x, y) falls along it: 0 at its start, 1
    /// at its end.
    pub fn t(&self, x: f32, y: f32) -> f32 {
        x * self.gx + y * self.gy + self.g0
    }

    /// The texture coordinate of `t`: the first texel's centre at 0, the
    /// last's at 1.
    pub fn u(t: f32) -> f32 {
        (0.5 + t * (TEXELS - 1) as f32) / TEXELS as f32
    }

    /// The color at `t` (clamped to the ends), premultiplied: the two
    /// nearest texels mixed, as a bilinear texture does.
    pub fn sample(&self, t: f32) -> u32 {
        let u = t.clamp(0.0, 1.0) * (TEXELS - 1) as f32;
        let i = (u as usize).min(TEXELS - 1);
        let j = (i + 1).min(TEXELS - 1);
        let f = ((u - i as f32) * 256.0) as u32;
        let (a, b) = (self.texels[i], self.texels[j]);
        let mix = |s: u32| (((a >> s & 255) * (256 - f) + (b >> s & 255) * f + 128) >> 8) << s;
        mix(24) | mix(16) | mix(8) | mix(0)
    }
}

/// What a shape's triangles are filled with.
#[derive(Clone, Copy, Debug)]
pub enum Fill<'a> {
    /// ARGB, straight alpha
    Solid(u32),
    Gradient(&'a Baked),
    /// an image under a matrix: a pixel position through the matrix gives
    /// the place in the image, its four nearest pixels' mix there
    /// (bilinear, premultiplied; past its edges, the edge's), its alpha
    /// times the last / 255
    Image(&'a Arc<Image>, Matrix, u8),
    /// a SURFACE's picture under a matrix, by its id: a pixel position
    /// through the matrix gives the place in the picture, (0, 0) its top
    /// left and (1, 1) its bottom right (the player has its size); its
    /// alpha times the last / 255. [`Fill::sample`] has no pixels for it:
    /// a player makes it a [`Fill::Picture`] or draws its own.
    Surface(u32, Matrix, u8),
    /// that picture's pixels: as [`Fill::Image`], premultiplied
    Picture(crate::Picture<'a>, Matrix, u8),
}

/// `p` (ARGB, straight alpha) premultiplied.
pub fn premultiplied(p: u32) -> u32 {
    match p >> 24 {
        255 => p,
        0 => 0,
        a => {
            let m = |s: u32| ((((p >> s) & 0xff) * a + 127) / 255) << s;
            a << 24 | m(16) | m(8) | m(0)
        }
    }
}

impl Fill<'_> {
    /// What it gives the pixel whose centre is (x, y): premultiplied ARGB.
    pub fn sample(&self, x: f32, y: f32) -> u32 {
        match self {
            Fill::Solid(c) => premultiplied(*c),
            Fill::Gradient(g) => g.sample(g.t(x, y)),
            Fill::Image(img, m, a) => {
                let (u, v) = m.apply((x, y));
                let (w, h) = (img.width() as usize, img.height() as usize);
                if w == 0 || h == 0 {
                    return 0;
                }
                let px = img.pixels();
                bilinear(u, v, w, h, |i, j| {
                    premultiplied(crate::fade(px[j * w + i], *a))
                })
            }
            Fill::Surface(..) => 0,
            Fill::Picture(pic, m, a) => {
                let (u, v) = m.apply((x, y));
                let p = bilinear(u, v, pic.width, pic.height, |i, j| pic.get(i, j));
                if *a == 255 {
                    return p;
                }
                let k = *a as u32;
                let m = |s: u32| (((p >> s & 255) * k + 127) / 255) << s;
                m(24) | m(16) | m(8) | m(0)
            }
        }
    }
}

/// The mix at (u, v) (pixels: (0.5, 0.5) the first pixel's centre) of
/// the four pixels around it (premultiplied ARGB, `get(column, row)`),
/// each by how near it is; past the edges, the edge's.
fn bilinear(u: f32, v: f32, w: usize, h: usize, get: impl Fn(usize, usize) -> u32) -> u32 {
    let (u, v) = (u - 0.5, v - 0.5);
    let (fu, fv) = (libm::floorf(u), libm::floorf(v));
    // how far past the first pixel, in 256ths
    let (ku, kv) = (((u - fu) * 256.0) as u32, ((v - fv) * 256.0) as u32);
    let at = |f: f32, d: i64, n: usize| (f as i64 + d).clamp(0, n as i64 - 1) as usize;
    let (x0, x1, y0, y1) = (at(fu, 0, w), at(fu, 1, w), at(fv, 0, h), at(fv, 1, h));
    if (ku, kv) == (0, 0) || (x0 == x1 && y0 == y1) {
        return get(x0, y0);
    }
    let (p00, p10, p01, p11) = (get(x0, y0), get(x1, y0), get(x0, y1), get(x1, y1));
    let mix = |s: u32| {
        let c = |p: u32| p >> s & 255;
        let top = c(p00) * (256 - ku) + c(p10) * ku;
        let bottom = c(p01) * (256 - ku) + c(p11) * ku;
        ((top * (256 - kv) + bottom * kv + (1 << 15)) >> 16) << s
    };
    mix(24) | mix(16) | mix(8) | mix(0)
}
