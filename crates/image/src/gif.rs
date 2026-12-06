//! GIF (87a, 89a): the frames composed one after another on the logical
//! screen, as a browser shows them: each frame's place, its transparent
//! colour, what is left of it before the next (kept, cleared, the one
//! before put back), its delay; the NETSCAPE2.0 loop count. The LZW is
//! `weezl`'s (`no_std`, MIT / Apache-2.0).
//!
//! The file is read through once to find the frames; a frame is decoded
//! when it is asked for, from the last one composed (from the first when
//! going back), so only the screen (and the one before, for a frame that
//! puts it back) is kept, not every frame.
//!
//! As browsers do, a frame cut short (its data, the file) shows what it
//! has; only a broken header or no frame at all is an error.

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use ferrite_gfx::Image;
use weezl::{BitOrder, LzwStatus, decode::Decoder};

use crate::{Error, check};

/// Delays shorter than this many milliseconds are taken as
/// [`DEFAULT_DELAY`] (browsers' rule: such GIFs were made for players that
/// did).
const MIN_DELAY: u32 = 20;
const DEFAULT_DELAY: u32 = 100;

/// What is left of a frame before the next one is drawn.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Dispose {
    Keep,
    /// its box cleared (to transparent, as browsers do)
    Clear,
    /// the screen as it was before it
    Restore,
}

#[derive(Clone, Copy, Debug)]
struct Frame {
    /// where its image descriptor starts
    at: usize,
    delay: u32,
    dispose: Dispose,
    transparent: Option<u8>,
}

/// An opened GIF: its frames, composed as asked for.
pub struct Gif {
    data: Arc<[u8]>,
    width: usize,
    height: usize,
    /// the global colour table's offset and entries
    global: Option<(usize, usize)>,
    frames: Vec<Frame>,
    loops: u32,
    /// the screen with frames `..=at` drawn (none yet: `None`)
    screen: Vec<u32>,
    at: Option<usize>,
    /// the screen before frame `at` was drawn, if it puts it back after
    saved: Vec<u32>,
}

pub(crate) const SIGNATURES: [&[u8]; 2] = [b"GIF87a", b"GIF89a"];

fn u16_at(d: &[u8], i: usize) -> Option<usize> {
    Some(u16::from_le_bytes([*d.get(i)?, *d.get(i + 1)?]) as usize)
}

/// The end of the sub-blocks starting at `i` (past their terminator, or the
/// data's end).
fn skip_blocks(d: &[u8], mut i: usize) -> usize {
    while let Some(&n) = d.get(i) {
        i += 1 + n as usize;
        if n == 0 {
            return i;
        }
    }
    d.len()
}

impl Gif {
    /// `data` read through: its screen and frames; nothing decoded yet.
    pub fn new(data: Arc<[u8]>) -> Result<Gif, Error> {
        let d = &data[..];
        if !SIGNATURES.iter().any(|s| d.starts_with(s)) {
            return Err(Error::Format);
        }
        let (mut width, mut height) = (
            u16_at(d, 6).ok_or(Error::Decode)?,
            u16_at(d, 8).ok_or(Error::Decode)?,
        );
        let flags = *d.get(10).ok_or(Error::Decode)?;
        let mut i = 13;
        let mut global = None;
        if flags & 0x80 != 0 {
            let n = 2usize << (flags & 7);
            global = Some((i, n));
            i += 3 * n;
        }
        let mut frames = Vec::new();
        let mut loops = 0;
        // the graphic control extension for the next frame
        let mut control = (0u32, Dispose::Keep, None);
        // (a screen of no size: as large as the frames reach)
        let (mut right, mut bottom) = (0, 0);
        while let Some(&b) = d.get(i) {
            match b {
                0x21 => {
                    let label = d.get(i + 1).copied();
                    let start = i + 2;
                    if label == Some(0xf9) && d.get(start) == Some(&4) && start + 5 <= d.len() {
                        let p = d[start + 1];
                        let delay = u16_at(d, start + 2).unwrap_or(0) as u32 * 10;
                        let dispose = match (p >> 2) & 7 {
                            2 => Dispose::Clear,
                            3 => Dispose::Restore,
                            _ => Dispose::Keep,
                        };
                        let transparent = (p & 1 != 0).then_some(d[start + 4]);
                        control = (delay, dispose, transparent);
                    } else if label == Some(0xff)
                        && d.get(start) == Some(&11)
                        && d.get(start + 1..start + 12) == Some(b"NETSCAPE2.0")
                        && d.get(start + 12) == Some(&3)
                        && d.get(start + 13) == Some(&1)
                    {
                        loops = u16_at(d, start + 14).unwrap_or(0) as u32;
                    }
                    i = skip_blocks(d, start);
                }
                0x2c => {
                    let (Some(x), Some(y), Some(w), Some(h), Some(&p)) = (
                        u16_at(d, i + 1),
                        u16_at(d, i + 3),
                        u16_at(d, i + 5),
                        u16_at(d, i + 7),
                        d.get(i + 9),
                    ) else {
                        break;
                    };
                    right = right.max(x + w);
                    bottom = bottom.max(y + h);
                    let (delay, dispose, transparent) = control;
                    let delay = if delay < MIN_DELAY {
                        DEFAULT_DELAY
                    } else {
                        delay
                    };
                    frames.push(Frame {
                        at: i,
                        delay,
                        dispose,
                        transparent,
                    });
                    control = (0, Dispose::Keep, None);
                    let mut j = i + 10;
                    if p & 0x80 != 0 {
                        j += 3 * (2usize << (p & 7));
                    }
                    // the LZW code size, then the data
                    i = skip_blocks(d, j + 1);
                }
                // the trailer (or anything that can't be read on: what
                // came before is the picture)
                _ => break,
            }
        }
        if frames.is_empty() {
            return Err(Error::Decode);
        }
        if width == 0 || height == 0 {
            (width, height) = (right, bottom);
        }
        check(width, height)?;
        Ok(Gif {
            data,
            width,
            height,
            global,
            frames,
            loops,
            screen: Vec::new(),
            at: None,
            saved: Vec::new(),
        })
    }

    pub fn width(&self) -> u32 {
        self.width as u32
    }

    pub fn height(&self) -> u32 {
        self.height as u32
    }

    /// How many frames (at least one).
    pub fn frames(&self) -> usize {
        self.frames.len()
    }

    /// How long frame `i` shows, in milliseconds (0 past the last).
    pub fn delay(&self, i: usize) -> u32 {
        self.frames.get(i).map_or(0, |f| f.delay)
    }

    /// How many times it plays after the first (0: for ever; a GIF without
    /// a loop count plays once: also 0 here, as browsers loop those too).
    pub fn loops(&self) -> u32 {
        self.loops
    }

    /// Frame `i` as the screen shows it then (`i` past the last: the last).
    pub fn frame(&mut self, i: usize) -> Image {
        let i = i.min(self.frames.len() - 1);
        if self.at.is_some_and(|at| at > i) || self.at.is_none() {
            self.screen = vec![0; self.width * self.height];
            self.at = None;
        }
        while self.at != Some(i) {
            let next = self.at.map_or(0, |a| a + 1);
            self.draw(next);
        }
        Image::new(self.width as u32, self.height as u32, self.screen.clone())
    }

    /// Frame `n` (the one after `self.at`) drawn on the screen.
    fn draw(&mut self, n: usize) {
        // what is left of the one before
        if let Some(at) = self.at {
            match self.frames[at].dispose {
                Dispose::Keep => {}
                Dispose::Clear => {
                    if let Some((x, y, w, h)) = self.rect(at) {
                        for row in y..y + h {
                            self.screen[row * self.width + x..][..w].fill(0);
                        }
                    }
                }
                Dispose::Restore => {
                    if self.saved.len() == self.screen.len() {
                        self.screen.copy_from_slice(&self.saved);
                    }
                }
            }
        }
        self.at = Some(n);
        let f = self.frames[n];
        if f.dispose == Dispose::Restore {
            self.saved.clone_from(&self.screen);
        }
        self.paint(f);
    }

    /// Frame `n`'s box on the screen, cut to it: x, y, width, height.
    fn rect(&self, n: usize) -> Option<(usize, usize, usize, usize)> {
        let d = &self.data[..];
        let at = self.frames[n].at;
        let (x, y) = (u16_at(d, at + 1)?, u16_at(d, at + 3)?);
        let (w, h) = (u16_at(d, at + 5)?, u16_at(d, at + 7)?);
        let w = w.min(self.width.saturating_sub(x));
        let h = h.min(self.height.saturating_sub(y));
        (w > 0 && h > 0).then_some((x, y, w, h))
    }

    /// A frame's pixels decoded onto the screen (as many as its data has).
    fn paint(&mut self, f: Frame) {
        let d = &self.data[..];
        let at = f.at;
        let (Some(x), Some(y), Some(fw), Some(fh), Some(&p)) = (
            u16_at(d, at + 1),
            u16_at(d, at + 3),
            u16_at(d, at + 5),
            u16_at(d, at + 7),
            d.get(at + 9),
        ) else {
            return;
        };
        let mut i = at + 10;
        let table = if p & 0x80 != 0 {
            let n = 2usize << (p & 7);
            i += 3 * n;
            Some((at + 10, n))
        } else {
            self.global
        };
        // the colours (a table cut short, or none: black)
        let mut palette = [0xff00_0000u32; 256];
        if let Some((t, n)) = table {
            for (k, c) in palette.iter_mut().enumerate().take(n) {
                if let Some(rgb) = d.get(t + 3 * k..t + 3 * k + 3) {
                    *c = u32::from_be_bytes([0xff, rgb[0], rgb[1], rgb[2]]);
                }
            }
        }
        let Some(&size) = d.get(i) else { return };
        if !(1..=11).contains(&size) || fw == 0 || fh == 0 {
            return;
        }
        let mut lzw = Vec::new();
        let mut j = i + 1;
        while let Some(&n) = d.get(j) {
            if n == 0 {
                break;
            }
            let end = (j + 1 + n as usize).min(d.len());
            lzw.extend_from_slice(&d[j + 1..end]);
            j = end;
        }
        // a row at a time (a frame's box may be far larger than the
        // screen: its rows aren't all kept), in the order they came
        // (interlaced: four passes); rows past the screen's bottom (not
        // interlaced: the rest) not decoded
        let interlaced = p & 0x40 != 0;
        let passes: &[(usize, usize)] = if interlaced {
            &[(0, 8), (4, 8), (2, 4), (1, 2)]
        } else {
            &[(0, 1)]
        };
        let mut line = vec![0u8; fw];
        let mut dec = Decoder::new(BitOrder::Lsb, size);
        let mut inp = &lzw[..];
        let mut ended = false;
        for row in passes.iter().flat_map(|&(s, step)| (s..fh).step_by(step)) {
            let sy = y + row;
            if ended || (!interlaced && sy >= self.height) {
                break;
            }
            let mut done = 0;
            while done < fw {
                let r = dec.decode_bytes(inp, &mut line[done..]);
                inp = &inp[r.consumed_in..];
                done += r.consumed_out;
                let moved = r.consumed_in + r.consumed_out > 0;
                if !matches!(r.status, Ok(LzwStatus::Ok)) || !moved {
                    ended = true;
                    break;
                }
            }
            if sy >= self.height {
                continue;
            }
            let w = done.min(self.width.saturating_sub(x));
            let out = &mut self.screen[sy * self.width..][..self.width];
            for (o, &ix) in out[x.min(self.width)..][..w].iter_mut().zip(&line[..w]) {
                if f.transparent != Some(ix) {
                    *o = palette[ix as usize];
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode;
    use weezl::encode::Encoder;

    const R: u32 = 0xffff0000;
    const G: u32 = 0xff00ff00;
    const B: u32 = 0xff0000ff;

    /// A GIF of `w` x `h` with a global table red, green, blue, white, and
    /// `frames`: (x, y, w, h, indices, dispose, transparent, interlaced).
    #[allow(clippy::type_complexity)]
    fn gif(
        w: u16,
        h: u16,
        frames: &[(u16, u16, u16, u16, &[u8], u8, Option<u8>, bool)],
    ) -> Vec<u8> {
        let mut d = b"GIF89a".to_vec();
        d.extend(w.to_le_bytes());
        d.extend(h.to_le_bytes());
        d.extend([0x81, 0, 0]);
        d.extend([255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255]);
        d.extend(b"\x21\xff\x0bNETSCAPE2.0\x03\x01\x02\x00\x00");
        for &(x, y, fw, fh, ix, dispose, t, il) in frames {
            d.extend([
                0x21,
                0xf9,
                4,
                dispose << 2 | t.is_some() as u8,
                5,
                0,
                t.unwrap_or(0),
                0,
            ]);
            d.push(0x2c);
            for v in [x, y, fw, fh] {
                d.extend(v.to_le_bytes());
            }
            d.push(if il { 0x40 } else { 0 });
            d.push(2);
            let lzw = Encoder::new(BitOrder::Lsb, 2).encode(ix).unwrap();
            for c in lzw.chunks(255) {
                d.push(c.len() as u8);
                d.extend(c);
            }
            d.push(0);
        }
        d.push(0x3b);
        d
    }

    #[test]
    fn still_with_transparency() {
        let d = gif(2, 2, &[(0, 0, 2, 2, &[0, 1, 2, 3], 0, Some(3), false)]);
        let i = decode(&d).unwrap();
        assert_eq!(i.pixels(), &[R, G, B, 0]);
        let g = Gif::new(d.into()).unwrap();
        assert_eq!((g.frames(), g.loops(), g.delay(0)), (1, 2, 50));
    }

    #[test]
    fn frames_composed() {
        // red; a green dot at (1, 0) cleared after; a blue one at (0, 1)
        // put back after; a white one at (1, 1)
        let d = gif(
            2,
            2,
            &[
                (0, 0, 2, 2, &[0, 0, 0, 0], 1, None, false),
                (1, 0, 1, 1, &[1], 2, None, false),
                (0, 1, 1, 1, &[2], 3, None, false),
                (1, 1, 1, 1, &[3], 1, None, false),
            ],
        );
        let mut g = Gif::new(d.into()).unwrap();
        assert_eq!(g.frames(), 4);
        let w = 0xffffffff;
        assert_eq!(g.frame(0).pixels(), &[R, R, R, R]);
        assert_eq!(g.frame(1).pixels(), &[R, G, R, R]);
        assert_eq!(g.frame(2).pixels(), &[R, 0, B, R]);
        assert_eq!(g.frame(3).pixels(), &[R, 0, R, w]);
        // back to the start, and on past the end
        assert_eq!(g.frame(1).pixels(), &[R, G, R, R]);
        assert_eq!(g.frame(9).pixels(), &[R, 0, R, w]);
    }

    #[test]
    fn interlaced() {
        // a column of 10 rows: row r's colour r % 3
        let ix: Vec<u8> = [0usize, 8, 4, 2, 6, 1, 3, 5, 7, 9]
            .iter()
            .map(|&r| (r % 3) as u8)
            .collect();
        let d = gif(1, 10, &[(0, 0, 1, 10, &ix, 0, None, true)]);
        let i = decode(&d).unwrap();
        let want: Vec<u32> = (0..10).map(|r| [R, G, B][r % 3]).collect();
        assert_eq!(i.pixels(), &want[..]);
    }

    #[test]
    fn cut_short() {
        let d = gif(2, 2, &[(0, 0, 2, 2, &[1, 1, 1, 1], 0, None, false)]);
        // the trailer gone, then the data's end: what there is shows
        let i = decode(&d[..d.len() - 1]).unwrap();
        assert_eq!(i.pixels(), &[G, G, G, G]);
        let i = decode(&d[..d.len() - 4]).unwrap();
        assert_eq!((i.width(), i.height()), (2, 2));
        // no frame
        assert_eq!(decode(&d[..30]).unwrap_err(), Error::Decode);
        // too large
        let mut big = d.clone();
        big[6..8].copy_from_slice(&9000u16.to_le_bytes());
        assert_eq!(decode(&big).unwrap_err(), Error::TooLarge);
        // a frame's box far past a small screen: only what shows is
        // decoded, nothing as large as the box kept
        let mut huge = d.clone();
        let at = huge.iter().position(|&b| b == 0x2c).unwrap();
        huge[at + 5..at + 9].copy_from_slice(&[0xff; 4]);
        assert_eq!(decode(&huge).unwrap().pixels(), &[G, G, 0, 0]);
    }

    #[test]
    fn made_by_pillow() {
        // 4x2: red; green but the last column; blue. 50, 100, 200 ms, looping
        let mut g = Gif::new(Arc::from(&include_bytes!("../testdata/4x2.gif")[..])).unwrap();
        assert_eq!((g.frames(), g.loops()), (3, 0));
        assert_eq!([g.delay(0), g.delay(1), g.delay(2)], [50, 100, 200]);
        assert_eq!(g.frame(1).pixels(), &[G, G, G, R, G, G, G, R]);
        assert_eq!(g.frame(2).pixels(), &[B; 8]);
    }

    #[test]
    fn broken_never_panics() {
        let d = gif(
            3,
            3,
            &[
                (0, 0, 3, 3, &[0, 1, 2, 3, 0, 1, 2, 3, 0], 3, Some(2), true),
                (1, 1, 5, 5, &[1; 25], 2, None, false),
            ],
        );
        let mut seed = 0x1234_5678u32;
        for _ in 0..3000 {
            let mut b = d.clone();
            for _ in 0..3 {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                let k = seed as usize % b.len();
                b[k] = (seed >> 24) as u8;
            }
            b.truncate(6 + (seed >> 8) as usize % b.len());
            if let Ok(mut g) = Gif::new(b.into()) {
                for i in 0..g.frames() {
                    let _ = g.frame(i);
                }
            }
        }
    }
}
