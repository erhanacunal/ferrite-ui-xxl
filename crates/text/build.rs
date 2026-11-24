//! FreeType (`vendor/freetype`, 2.13.3) built with `cc`: only TrueType,
//! sfnt, the auto-hinter and the smooth rasterizer (`c/ferrite_ftmodule.h`),
//! options trimmed (`c/ferrite_ftoption.h`: no compression, PNG, PostScript
//! names, variations), our `ftsystem.c` (memory from Rust, no files) and
//! `ferrite_ft.c` (the calls src/ffi.rs makes).
//!
//! For the board (target arch `arm`, OS `none`): `arm-none-eabi-gcc` for a
//! Cortex-A9 with NEON, hard float, no C library (`FERRITE_BARE`:
//! `c/ferrite_ftstdlib.h`, `c/ferrite_libc.c`). On a host: its C compiler
//! and library.

use std::path::PathBuf;

fn main() {
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let ft = root.join("../../vendor/freetype");
    let c = root.join("c");
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let bare = arch == "arm" && os == "none";

    if !ft.join("src/base/ftbase.c").exists() {
        panic!(
            "{}: missing; run `git submodule update --init`",
            ft.display()
        );
    }

    let mut b = cc::Build::new();
    b.include(&c)
        .include(ft.join("include"))
        .define("FT2_BUILD_LIBRARY", None)
        .define("FT_CONFIG_OPTIONS_H", Some("<ferrite_ftoption.h>"))
        .define("FT_CONFIG_MODULES_H", Some("<ferrite_ftmodule.h>"))
        .define("FT_CONFIG_STANDARD_LIBRARY_H", Some("<ferrite_ftstdlib.h>"))
        .warnings(false)
        .opt_level(2);
    for f in [
        "src/base/ftbase.c",
        "src/base/ftinit.c",
        "src/base/ftdebug.c",
        "src/base/ftbitmap.c",
        "src/sfnt/sfnt.c",
        "src/truetype/truetype.c",
        "src/smooth/smooth.c",
        "src/autofit/autofit.c",
    ] {
        b.file(ft.join(f));
    }
    b.file(c.join("ftsystem.c")).file(c.join("ferrite_ft.c"));
    if bare {
        b.compiler("arm-none-eabi-gcc")
            .archiver("arm-none-eabi-ar")
            .no_default_flags(true)
            .define("FERRITE_BARE", None)
            .file(c.join("ferrite_libc.c"));
        for f in [
            "-O2",
            "-mcpu=cortex-a9",
            "-mfpu=neon",
            "-mfloat-abi=hard",
            "-marm",
            "-mno-unaligned-access",
            "-ffunction-sections",
            "-fdata-sections",
            "-fno-common",
        ] {
            b.flag(f);
        }
    }
    b.compile("ferrite_ft");

    println!("cargo:rerun-if-changed=c");
    println!("cargo:rerun-if-changed=build.rs");
}
