//! Images: PNG, JPEG and GIF decoded in software into a
//! [`ferrite_gfx::Image`] (`0xAARRGGBB` pixels, straight alpha), by
//! `zune-png` / `zune-jpeg` (`no_std`, MIT / Apache-2.0 / Zlib; their SIMD
//! paths are x86 / aarch64 only, so the board's Cortex-A9 runs the scalar
//! code) and our own GIF reader ([`Gif`]: an animated one's frames as they
//! are asked for; the LZW `weezl`'s).
//!
//! The format is recognized by its signature, not a file name.

#![no_std]

extern crate alloc;

mod gif;

pub use gif::Gif;

use alloc::vec;
use alloc::vec::Vec;

use ferrite_gfx::Image;
use zune_core::bytestream::ZCursor;
use zune_core::colorspace::ColorSpace;
use zune_core::options::DecoderOptions;

/// Larger images are refused (each side; a picture's pixels take 4 bytes).
pub const MAX_SIDE: usize = 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// neither PNG, JPEG nor GIF
    Format,
    /// broken or unsupported data
    Decode,
    /// wider or higher than [`MAX_SIDE`]
    TooLarge,
}

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n";

/// Whether `data` is a GIF (by its signature): [`Gif::new`] opens it with
/// its frames.
pub fn is_gif(data: &[u8]) -> bool {
    gif::SIGNATURES.iter().any(|s| data.starts_with(s))
}

/// `data` decoded: a PNG, a JPEG or a GIF (its first frame).
pub fn decode(data: &[u8]) -> Result<Image, Error> {
    if data.starts_with(PNG) {
        png(data)
    } else if data.starts_with(&[0xff, 0xd8, 0xff]) {
        jpeg(data)
    } else if is_gif(data) {
        Ok(Gif::new(data.into())?.frame(0))
    } else {
        Err(Error::Format)
    }
}

fn options() -> DecoderOptions {
    DecoderOptions::default()
        .set_max_width(MAX_SIDE)
        .set_max_height(MAX_SIDE)
        .png_set_strip_to_8bit(true)
}

fn png(data: &[u8]) -> Result<Image, Error> {
    let mut d = zune_png::PngDecoder::new_with_options(ZCursor::new(data), options());
    d.decode_headers().map_err(|_| Error::Decode)?;
    let (w, h) = d.dimensions().ok_or(Error::Decode)?;
    check(w, h)?;
    let cs = d.colorspace().ok_or(Error::Decode)?;
    let size = d.output_buffer_size().ok_or(Error::Decode)?;
    let mut raw = vec![0u8; size];
    d.decode_into(&mut raw).map_err(|_| Error::Decode)?;
    pixels(w, h, cs, &raw)
}

fn jpeg(data: &[u8]) -> Result<Image, Error> {
    let o = options().jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut d = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(data), o);
    d.decode_headers().map_err(|_| Error::Decode)?;
    let info = d.info().ok_or(Error::Decode)?;
    let (w, h) = (info.width as usize, info.height as usize);
    check(w, h)?;
    let size = d.output_buffer_size().ok_or(Error::Decode)?;
    let mut raw = vec![0u8; size];
    d.decode_into(&mut raw).map_err(|_| Error::Decode)?;
    pixels(w, h, ColorSpace::RGB, &raw)
}

fn check(w: usize, h: usize) -> Result<(), Error> {
    match (w, h) {
        (0, _) | (_, 0) => Err(Error::Decode),
        _ if w > MAX_SIDE || h > MAX_SIDE => Err(Error::TooLarge),
        _ => Ok(()),
    }
}

/// 8-bit samples in `cs` as `0xAARRGGBB`.
fn pixels(w: usize, h: usize, cs: ColorSpace, raw: &[u8]) -> Result<Image, Error> {
    if !matches!(
        cs,
        ColorSpace::Luma | ColorSpace::LumaA | ColorSpace::RGB | ColorSpace::RGBA
    ) {
        return Err(Error::Decode);
    }
    let n = cs.num_components();
    if raw.len() < w * h * n {
        return Err(Error::Decode);
    }
    let argb = |a: u8, r: u8, g: u8, b: u8| u32::from_be_bytes([a, r, g, b]);
    let px: Vec<u32> = raw[..w * h * n]
        .chunks_exact(n)
        .map(|p| match cs {
            ColorSpace::Luma => argb(255, p[0], p[0], p[0]),
            ColorSpace::LumaA => argb(p[1], p[0], p[0], p[0]),
            ColorSpace::RGB => argb(255, p[0], p[1], p[2]),
            _ => argb(p[3], p[0], p[1], p[2]),
        })
        .collect();
    Ok(Image::new(w as u32, h as u32, px))
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2x2 RGBA: red, green / blue, transparent white
    const PNG_2X2: &[u8] = include_bytes!("../testdata/2x2.png");
    // 16x8: left half black, right half white
    const JPEG_16X8: &[u8] = include_bytes!("../testdata/16x8.jpg");

    #[test]
    fn png_rgba() {
        let i = decode(PNG_2X2).unwrap();
        assert_eq!((i.width(), i.height()), (2, 2));
        assert_eq!(
            i.pixels(),
            &[0xffff0000, 0xff00ff00, 0xff0000ff, 0x00ffffff]
        );
        assert!(!i.opaque());
    }

    #[test]
    fn jpeg_rgb() {
        let i = decode(JPEG_16X8).unwrap();
        assert_eq!((i.width(), i.height()), (16, 8));
        assert!(i.opaque());
        let p = i.pixels();
        let lum = |c: u32| (c & 0xff) as i32;
        assert!(lum(p[1]) < 20 && lum(p[14]) > 235, "{:x} {:x}", p[1], p[14]);
    }

    #[test]
    fn refuses() {
        assert_eq!(decode(b"BM").unwrap_err(), Error::Format);
        assert_eq!(decode(b"GIF89a").unwrap_err(), Error::Decode);
        assert_eq!(decode(&PNG_2X2[..40]).unwrap_err(), Error::Decode);
        assert_eq!(decode(&JPEG_16X8[..30]).unwrap_err(), Error::Decode);
    }
}
