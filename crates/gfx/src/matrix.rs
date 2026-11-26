//! The Canvas's matrix (Android's `Matrix`, its affine part): where what
//! is drawn lands. `Translate` / `Scale` / `Rotate` put theirs before the
//! one there is (`preConcat`), so they act on what is drawn after them, in
//! its own coordinates.

use libm::{cosf, sinf, sqrtf};

use crate::tess::P;

/// x' = m0 x + m1 y + m2, y' = m3 x + m4 y + m5 (the order of Android's
/// `Matrix` values).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Matrix(pub [f32; 6]);

impl Default for Matrix {
    fn default() -> Matrix {
        Matrix::IDENTITY
    }
}

impl Matrix {
    pub const IDENTITY: Matrix = Matrix([1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);

    pub fn translate(dx: f32, dy: f32) -> Matrix {
        Matrix([1.0, 0.0, dx, 0.0, 1.0, dy])
    }

    pub fn scale(sx: f32, sy: f32) -> Matrix {
        Matrix([sx, 0.0, 0.0, 0.0, sy, 0.0])
    }

    /// By `degrees` clockwise on the screen, about (0, 0). Quarter turns
    /// are exact (rectangles stay on the pixels).
    pub fn rotate(degrees: f32) -> Matrix {
        let a = degrees * (core::f32::consts::PI / 180.0);
        let snap = |v: f32| {
            if v.abs() < 1e-6 {
                0.0
            } else if (v.abs() - 1.0).abs() < 1e-6 {
                v.signum()
            } else {
                v
            }
        };
        let (s, c) = (snap(sinf(a)), snap(cosf(a)));
        Matrix([c, -s, 0.0, s, c, 0.0])
    }

    /// This after `first`: a point goes through `first`, then this.
    pub fn concat(&self, first: &Matrix) -> Matrix {
        let (s, o) = (&self.0, &first.0);
        Matrix([
            s[0] * o[0] + s[1] * o[3],
            s[0] * o[1] + s[1] * o[4],
            s[0] * o[2] + s[1] * o[5] + s[2],
            s[3] * o[0] + s[4] * o[3],
            s[3] * o[1] + s[4] * o[4],
            s[3] * o[2] + s[4] * o[5] + s[5],
        ])
    }

    pub fn apply(&self, p: P) -> P {
        let m = &self.0;
        (
            m[0] * p.0 + m[1] * p.1 + m[2],
            m[3] * p.0 + m[4] * p.1 + m[5],
        )
    }

    /// The whole pixels of its translation (none of one too far to
    /// count).
    pub fn whole(&self) -> (i32, i32) {
        let n = |v: f32| {
            let f = libm::floorf(v);
            if f.abs() < 1_048_576.0 { f as i32 } else { 0 }
        };
        (n(self.0[2]), n(self.0[5]))
    }

    pub fn is_identity(&self) -> bool {
        *self == Matrix::IDENTITY
    }

    pub fn is_finite(&self) -> bool {
        self.0.iter().all(|v| v.is_finite())
    }

    fn det(&self) -> f32 {
        self.0[0] * self.0[4] - self.0[1] * self.0[3]
    }

    /// The way back; None when it flattens everything onto a line.
    pub fn invert(&self) -> Option<Matrix> {
        let m = &self.0;
        let det = self.det();
        if !det.is_finite() || det.abs() < 1e-12 {
            return None;
        }
        let (a, b, c, d) = (m[4] / det, -m[1] / det, -m[3] / det, m[0] / det);
        let inv = Matrix([a, b, -(a * m[2] + b * m[5]), c, d, -(c * m[2] + d * m[5])]);
        inv.is_finite().then_some(inv)
    }

    /// The most it stretches a length (an upper bound: the longer of its
    /// axes' images): what curves are flattened for.
    pub fn stretch(&self) -> f32 {
        let m = &self.0;
        sqrtf((m[0] * m[0] + m[3] * m[3]).max(m[1] * m[1] + m[4] * m[4]))
    }

    /// How much it scales areas, as a length (the square root).
    pub fn mean_scale(&self) -> f32 {
        sqrtf(self.det().abs())
    }

    /// Its scale when it keeps shapes (a rotation, a mirror, one scale for
    /// both axes): a stroke under it is a stroke that much wider.
    pub fn uniform(&self) -> Option<f32> {
        let m = &self.0;
        let s = sqrtf(m[0] * m[0] + m[3] * m[3]);
        let e = 1e-5 * s.max(1e-6);
        let turned = (m[0] - m[4]).abs() <= e && (m[1] + m[3]).abs() <= e;
        let mirrored = (m[0] + m[4]).abs() <= e && (m[1] - m[3]).abs() <= e;
        (turned || mirrored).then_some(s)
    }

    /// Whether rectangles stay upright (scales and a translation only).
    pub fn upright(&self) -> bool {
        self.0[1] == 0.0 && self.0[3] == 0.0
    }

    /// Whether a rectangle stays one with its sides along the axes
    /// (upright, or a quarter turn): the box around it is all of it.
    pub fn square(&self) -> bool {
        self.upright() || (self.0[0] == 0.0 && self.0[4] == 0.0)
    }
}
