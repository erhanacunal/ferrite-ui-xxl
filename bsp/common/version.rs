//! The firmware's version: `yyyy.mm.dd.n`, the day it was built and the
//! how-manieth build of that day (a build whose image differs from the one
//! before).
//!
//! Not compiled in: the board's script (`exynos4412.ps1`, `exynos5410.ps1`)
//! writes it into `ferrite.bin` after the build, over [`VERSION`]'s spaces
//! after the marker (so a new version doesn't make cargo build again), and
//! keeps the count in the BSP's ignored `version.txt`. An image it didn't
//! write says `dev`.

/// The marker, then the version padded with spaces.
#[used]
#[unsafe(no_mangle)]
static VERSION: [u8; 40] = *b"FERRITE-VERSION:                        ";

const MARKER: usize = 16;

/// The version written into the image, or `dev`.
pub fn get() -> &'static str {
    // read through a pointer the compiler can't see into: the bytes are
    // changed after it ran
    let bytes: &'static [u8; 40] = core::hint::black_box(&VERSION);
    let v = core::str::from_utf8(&bytes[MARKER..]).unwrap_or("").trim();
    if v.is_empty() { "dev" } else { v }
}
