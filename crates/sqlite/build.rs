//! SQLite (`vendor/sqlite`, the 3.54.1 amalgamation) built with `cc`, for
//! SQLITE_OS_OTHER: our VFS and memory (`c/ferrite_sqlite.c`), databases
//! as memdb images, temporary files and journals in memory, no threads
//! (the Rust side holds a lock), no extensions, no WAL; FTS5 and the math
//! functions in.
//!
//! For the board (target arch `arm`, OS `none`): `arm-none-eabi-gcc` for a
//! Cortex-A9 with NEON, hard float, no C library (`c/ferrite_sqlite_libc.c`;
//! the math functions renamed `ferrite_sqlite_<name>`, Rust's libm in
//! `src/bare.rs`). On a host: its C compiler and library.

use std::path::PathBuf;

/// The math functions SQLite calls (SQLITE_ENABLE_MATH_FUNCTIONS).
const MATH: &[&str] = &[
    "acos", "acosh", "asin", "asinh", "atan", "atan2", "atanh", "ceil", "cos", "cosh", "exp",
    "floor", "fmod", "log", "log10", "log2", "pow", "sin", "sinh", "sqrt", "tan", "tanh", "trunc",
];

fn main() {
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let sqlite = root.join("../../vendor/sqlite");
    let c = root.join("c");
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let bare = arch == "arm" && os == "none";

    let mut b = cc::Build::new();
    b.include(&sqlite).warnings(false).opt_level(2);
    for (name, value) in [
        ("SQLITE_OS_OTHER", Some("1")),
        ("SQLITE_THREADSAFE", Some("0")),
        ("SQLITE_ZERO_MALLOC", None),
        ("SQLITE_TEMP_STORE", Some("3")),
        ("SQLITE_STMTJRNL_SPILL", Some("-1")),
        ("SQLITE_OMIT_LOAD_EXTENSION", None),
        ("SQLITE_OMIT_WAL", None),
        ("SQLITE_OMIT_SHARED_CACHE", None),
        ("SQLITE_OMIT_DEPRECATED", None),
        ("SQLITE_OMIT_AUTOINIT", None),
        ("SQLITE_DEFAULT_MEMSTATUS", Some("0")),
        ("SQLITE_DQS", Some("0")),
        ("SQLITE_MAX_MMAP_SIZE", Some("0")),
        ("SQLITE_LIKE_DOESNT_MATCH_BLOBS", None),
        ("SQLITE_DEFAULT_FOREIGN_KEYS", Some("1")),
        ("SQLITE_ENABLE_FTS5", None),
        ("SQLITE_ENABLE_MATH_FUNCTIONS", None),
        ("HAVE_LOCALTIME_R", Some("1")),
        ("localtime_r", Some("ferrite_localtime_r")),
    ] {
        b.define(name, value);
    }
    b.file(sqlite.join("sqlite3.c")).file(c.join("ferrite_sqlite.c"));
    if bare {
        b.compiler("arm-none-eabi-gcc")
            .archiver("arm-none-eabi-ar")
            .no_default_flags(true)
            .define("FERRITE_BARE", None)
            .file(c.join("ferrite_sqlite_libc.c"));
        for f in MATH {
            b.define(f, Some(format!("ferrite_sqlite_{f}").as_str()));
        }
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
    b.compile("ferrite_sqlite");

    println!("cargo:rerun-if-changed=c");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../../vendor/sqlite");
}
