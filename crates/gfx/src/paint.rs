//! How shapes are drawn (Android's `Paint`): a color, fill or stroke, the
//! stroke's width and ends; and linear gradients (`LinearGradient`),
//! baked into 256 premultiplied texels that both players sample the same
//! way (the GPU as a texture, bilinear, clamped to its ends).

use crate::tess::Cap;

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
}

impl Default for Paint {
    /// Android's: opaque black, filled, a hairline with butt ends.
    fn default() -> Paint {
        Paint {
            color: 0xff00_0000,
            style: Style::Fill,
            width: 0.0,
            cap: Cap::Butt,
        }
    }
}

impl Paint {
    /// Style and cap as one word (the PAINT op's): style in bits 0-1, cap
    /// in 2-3.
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
        s | c << 2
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
        (flags >> 4 == 0 && width.is_finite()).then_some(Paint {
            color,
            style,
            width: width.max(0.0),
            cap,
        })
    }
}

/// A linear gradient as recorded: from (x0, y0) to (x1, y1), its stops as
/// (color, position 0..=1) word pairs, positions rising.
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
    x0: f32,
    y0: f32,
    /// the axis over its length squared: t = (p - p0) . d
    dx: f32,
    dy: f32,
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
    /// `g` at the paint's `alpha` (0..=255). Colors are interpolated
    /// straight, then premultiplied (Skia's default).
    pub fn new(g: &Gradient, alpha: u8) -> Baked {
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
        Baked {
            texels,
            x0: g.x0,
            y0: g.y0,
            dx,
            dy,
        }
    }

    /// Where (x, y) falls along it: 0 at its start, 1 at its end.
    pub fn t(&self, x: f32, y: f32) -> f32 {
        (x - self.x0) * self.dx + (y - self.y0) * self.dy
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
}
