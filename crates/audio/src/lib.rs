//! Sounds: a WAV decoded or a tone made ([`Pcm`]: 16-bit stereo frames at
//! the output's [`RATE`]), and the [`Mixer`] that plays several at once,
//! each at its volume, into the frames the output takes (the board's DMA
//! ring; the sim's, for nothing).
//!
//! A frame is packed as I2S0 takes it ([`frame`]): the left channel in the
//! high half.

#![no_std]

extern crate alloc;

use alloc::sync::Arc;
use alloc::vec::Vec;

/// Frames a second, the output's (the board's I2S0 runs at 48 kHz).
pub const RATE: u32 = 48_000;

/// Longer sounds are refused (a minute: 11 MB).
pub const MAX_SECONDS: u32 = 60;

/// One frame: left in the high half, right in the low (the HAL's
/// `i2s::frame`).
pub const fn frame(left: i16, right: i16) -> u32 {
    (left as u16 as u32) << 16 | right as u16 as u32
}

/// A frame's channels, left and right.
pub const fn channels(f: u32) -> (i16, i16) {
    ((f >> 16) as u16 as i16, f as u16 as i16)
}

/// A sound at [`RATE`], ready to play: its frames.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pcm {
    pub frames: Vec<u32>,
}

impl Pcm {
    /// How long it plays, in milliseconds.
    pub fn millis(&self) -> u32 {
        (self.frames.len() as u64 * 1000 / u64::from(RATE)) as u32
    }
}

/// Why a WAV couldn't be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// not a RIFF WAVE
    NotWav,
    /// a format other than PCM 8, 16, 24 or 32 bits, 1 or 2 channels
    Format,
    /// its chunks run past its end
    Truncated,
    /// longer than [`MAX_SECONDS`]
    TooLong,
}

/// A WAV file (PCM, 8 to 32 bits, mono or stereo, any rate) as a sound at
/// [`RATE`] (linear between its samples; mono to both channels).
pub fn decode_wav(data: &[u8]) -> Result<Pcm, Error> {
    if data.len() < 12 || &data[0..4] != b"RIFF" || &data[8..12] != b"WAVE" {
        return Err(Error::NotWav);
    }
    let u16_at = |b: &[u8], i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
    let u32_at = |b: &[u8], i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    let mut at = 12;
    let mut format: Option<(u16, u32, u16)> = None;
    let mut samples: Option<&[u8]> = None;
    while at + 8 <= data.len() {
        let id = &data[at..at + 4];
        let len = u32_at(data, at + 4) as usize;
        let body = at + 8;
        let end = body.checked_add(len).ok_or(Error::Truncated)?;
        match id {
            b"fmt " => {
                if len < 16 || end > data.len() {
                    return Err(Error::Truncated);
                }
                let tag = u16_at(data, body);
                // PCM, or WAVE_FORMAT_EXTENSIBLE (its subformat taken for PCM)
                if tag != 1 && tag != 0xfffe {
                    return Err(Error::Format);
                }
                format = Some((
                    u16_at(data, body + 2),
                    u32_at(data, body + 4),
                    u16_at(data, body + 14),
                ));
            }
            // (a data chunk cut short: what there is)
            b"data" => samples = Some(&data[body.min(data.len())..end.min(data.len())]),
            _ => {}
        }
        // (chunks are padded to even lengths)
        at = end + (len & 1);
    }
    let (ch, rate, bits) = format.ok_or(Error::NotWav)?;
    let samples = samples.ok_or(Error::Truncated)?;
    if !(1..=2).contains(&ch)
        || !matches!(bits, 8 | 16 | 24 | 32)
        || !(1000..=192_000).contains(&rate)
    {
        return Err(Error::Format);
    }
    let width = usize::from(bits / 8);
    let step = width * usize::from(ch);
    let n = samples.len() / step;
    if n as u64 > u64::from(rate) * u64::from(MAX_SECONDS) {
        return Err(Error::TooLong);
    }
    // a sample as 16 bits
    let sample = |i: usize| -> i16 {
        let s = &samples[i..i + width];
        match width {
            1 => (i16::from(s[0]) - 128) << 8,
            2 => i16::from_le_bytes([s[0], s[1]]),
            _ => i16::from_le_bytes([s[width - 2], s[width - 1]]),
        }
    };
    let input = |k: usize| -> (i16, i16) {
        let i = k * step;
        let l = sample(i);
        (l, if ch == 2 { sample(i + width) } else { l })
    };
    Ok(resample(n, rate, input))
}

/// `n` frames at `rate` (`input`: frame `k`'s channels) as frames at
/// [`RATE`], linear between them.
fn resample(n: usize, rate: u32, input: impl Fn(usize) -> (i16, i16)) -> Pcm {
    if n == 0 {
        return Pcm::default();
    }
    if rate == RATE {
        return Pcm {
            frames: (0..n)
                .map(|k| {
                    let (l, r) = input(k);
                    frame(l, r)
                })
                .collect(),
        };
    }
    let out = (n as u64 * u64::from(RATE) / u64::from(rate)) as usize;
    let mut frames = Vec::with_capacity(out);
    for j in 0..out {
        // where frame `j` falls among the input's, 16.16
        let at = ((j as u64 * u64::from(rate)) << 16) / u64::from(RATE);
        let (k, f) = ((at >> 16) as usize, (at & 0xffff) as i32);
        let a = input(k);
        let b = if k + 1 < n { input(k + 1) } else { a };
        let mix =
            |x: i16, y: i16| (i32::from(x) + (((i32::from(y) - i32::from(x)) * f) >> 16)) as i16;
        frames.push(frame(mix(a.0, b.0), mix(a.1, b.1)));
    }
    Pcm { frames }
}

/// A sine of `hz` for `ms` milliseconds at half the full scale, faded in
/// and out over 5 ms (no click at its ends).
pub fn tone(hz: u32, ms: u32) -> Pcm {
    let ms = ms.min(MAX_SECONDS * 1000);
    let n = (u64::from(RATE) * u64::from(ms) / 1000) as usize;
    let fade = (RATE / 200) as usize;
    let w = 2.0 * core::f32::consts::PI * hz.min(RATE / 2) as f32 / RATE as f32;
    let frames = (0..n)
        .map(|k| {
            let edge = k.min(n - 1 - k).min(fade) as f32 / fade as f32;
            let v = (libm::sinf(w * k as f32) * 16384.0 * edge) as i16;
            frame(v, v)
        })
        .collect();
    Pcm { frames }
}

/// One sound playing.
#[derive(Clone, Debug)]
struct Voice {
    id: u32,
    owner: u32,
    pcm: Arc<Pcm>,
    /// the next frame
    at: usize,
    /// its volume, 0..=256
    gain: i32,
    looping: bool,
}

/// The sounds playing, mixed into the output's frames.
#[derive(Debug, Default)]
pub struct Mixer {
    voices: Vec<Voice>,
    next_id: u32,
}

/// At most this many play at once: the oldest gives way.
pub const VOICES: usize = 16;

impl Mixer {
    pub const fn new() -> Mixer {
        Mixer {
            voices: Vec::new(),
            next_id: 0,
        }
    }

    /// Starts `pcm` for `owner` (a process) at `volume` (0 to 1), again and
    /// again when `looping`: its id (never 0).
    pub fn play(&mut self, owner: u32, pcm: Arc<Pcm>, volume: f32, looping: bool) -> u32 {
        if self.voices.len() >= VOICES {
            self.voices.remove(0);
        }
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let gain = if volume.is_finite() {
            (volume.clamp(0.0, 1.0) * 256.0) as i32
        } else {
            256
        };
        self.voices.push(Voice {
            id: self.next_id,
            owner,
            pcm,
            at: 0,
            gain,
            looping,
        });
        self.next_id
    }

    /// Stops sound `id` (one of `owner`'s); whether it played.
    pub fn stop(&mut self, owner: u32, id: u32) -> bool {
        let n = self.voices.len();
        self.voices.retain(|v| !(v.id == id && v.owner == owner));
        self.voices.len() != n
    }

    /// Stops every sound of `owner` (a process that ended).
    pub fn stop_owner(&mut self, owner: u32) {
        self.voices.retain(|v| v.owner != owner);
    }

    /// Stops every sound.
    pub fn stop_all(&mut self) {
        self.voices.clear();
    }

    /// Whether sound `id` still plays.
    pub fn playing(&self, id: u32) -> bool {
        self.voices.iter().any(|v| v.id == id)
    }

    /// Sounds playing.
    pub fn len(&self) -> usize {
        self.voices.len()
    }

    pub fn is_empty(&self) -> bool {
        self.voices.is_empty()
    }

    /// The next `out.len()` frames of every sound, written over `out`.
    pub fn mix(&mut self, out: &mut [u32]) {
        out.fill(0);
        self.mix_voices(out, |_| true);
    }

    /// The next frames of sound `id` only (just started), added to what
    /// `out` holds already (the others' frames, mixed before).
    pub fn add(&mut self, id: u32, out: &mut [u32]) {
        self.mix_voices(out, |v| v.id == id);
    }

    /// The sounds go on `frames` frames, unheard (the sim's output).
    pub fn advance(&mut self, frames: usize) {
        for v in &mut self.voices {
            let n = v.pcm.frames.len();
            v.at += frames;
            if v.looping && n > 0 {
                v.at %= n;
            }
        }
        self.voices.retain(|v| v.at < v.pcm.frames.len());
    }

    fn mix_voices(&mut self, out: &mut [u32], which: impl Fn(&Voice) -> bool) {
        for v in self.voices.iter_mut().filter(|v| which(v)) {
            let src = &v.pcm.frames;
            let mut k = 0;
            while k < out.len() && v.at < src.len() {
                let take = (out.len() - k).min(src.len() - v.at);
                for (o, &s) in out[k..k + take].iter_mut().zip(&src[v.at..v.at + take]) {
                    let (a, b) = channels(*o);
                    let (l, r) = channels(s);
                    let mix = |x: i16, y: i16| {
                        (i32::from(x) + ((i32::from(y) * v.gain) >> 8)).clamp(-32768, 32767) as i16
                    };
                    *o = frame(mix(a, l), mix(b, r));
                }
                k += take;
                v.at += take;
                if v.looping && v.at == src.len() {
                    v.at = 0;
                }
            }
        }
        self.voices.retain(|v| v.at < v.pcm.frames.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn wav(ch: u16, rate: u32, bits: u16, body: &[u8]) -> Vec<u8> {
        let mut w = Vec::new();
        w.extend_from_slice(b"RIFF");
        w.extend_from_slice(&(36 + body.len() as u32).to_le_bytes());
        w.extend_from_slice(b"WAVEfmt ");
        w.extend_from_slice(&16u32.to_le_bytes());
        w.extend_from_slice(&1u16.to_le_bytes());
        w.extend_from_slice(&ch.to_le_bytes());
        w.extend_from_slice(&rate.to_le_bytes());
        let align = ch * bits / 8;
        w.extend_from_slice(&(rate * u32::from(align)).to_le_bytes());
        w.extend_from_slice(&align.to_le_bytes());
        w.extend_from_slice(&bits.to_le_bytes());
        w.extend_from_slice(b"data");
        w.extend_from_slice(&(body.len() as u32).to_le_bytes());
        w.extend_from_slice(body);
        w
    }

    #[test]
    fn wavs_are_read_at_the_outputs_rate() {
        // stereo 16-bit at 48 kHz: as it is
        let body: Vec<u8> = [100i16, -100, 200, -200]
            .iter()
            .flat_map(|s| s.to_le_bytes())
            .collect();
        let p = decode_wav(&wav(2, 48_000, 16, &body)).unwrap();
        assert_eq!(p.frames, vec![frame(100, -100), frame(200, -200)]);
        // mono 8-bit at 24 kHz: both channels, twice the frames, between
        let p = decode_wav(&wav(1, 24_000, 8, &[128, 192])).unwrap();
        assert_eq!(p.frames.len(), 4);
        assert_eq!(channels(p.frames[0]), (0, 0));
        assert_eq!(channels(p.frames[1]), (8192, 8192));
        assert_eq!(channels(p.frames[2]), (16384, 16384));
        assert_eq!(p.millis(), 0);
        assert_eq!(decode_wav(b"RIFF....WAVX"), Err(Error::NotWav));
        assert_eq!(
            decode_wav(&wav(3, 48_000, 16, &[0; 12])),
            Err(Error::Format)
        );
    }

    #[test]
    fn the_mixer_adds_sounds_at_their_volumes_and_ends_them() {
        let a = Arc::new(Pcm {
            frames: vec![frame(1000, 1000); 3],
        });
        let b = Arc::new(Pcm {
            frames: vec![frame(32600, -30000); 5],
        });
        let mut m = Mixer::new();
        let ia = m.play(1, a.clone(), 0.5, false);
        let ib = m.play(2, b, 1.0, false);
        let mut out = [0u32; 4];
        m.mix(&mut out);
        // (clipped at the top)
        assert_eq!(channels(out[0]), (32767, -29500));
        assert_eq!(channels(out[3]), (32600, -30000));
        assert!(!m.playing(ia) && m.playing(ib));
        m.mix(&mut out);
        assert_eq!(channels(out[0]), (32600, -30000));
        assert_eq!(out[1], 0);
        assert!(m.is_empty());
        // looping, added to what is there, stopped by its owner only
        let l = m.play(1, a, 1.0, true);
        let mut out = [frame(1, 1); 7];
        m.add(l, &mut out);
        assert!(out.iter().all(|&f| channels(f) == (1001, 1001)));
        assert!(!m.stop(2, l) && m.playing(l));
        m.advance(1000);
        assert!(m.playing(l));
        m.stop_owner(1);
        assert!(m.is_empty());
    }

    #[test]
    fn tones_fade_in_and_out() {
        let t = tone(1000, 100);
        assert_eq!(t.frames.len(), 4800);
        assert_eq!(t.millis(), 100);
        assert_eq!(channels(t.frames[0]), (0, 0));
        let peak = t
            .frames
            .iter()
            .map(|&f| channels(f).0.unsigned_abs())
            .max()
            .unwrap();
        assert!((16000..=16384).contains(&peak), "{peak}");
        assert!(channels(t.frames[4799]).0.unsigned_abs() < 100);
    }
}
