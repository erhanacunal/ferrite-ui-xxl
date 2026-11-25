//! Puts `memory.x` on the linker's search path, and compiles the framework
//! (`lib/`) and the app (`FERRITE_APP`, a package directory; default
//! `examples/hello`) into `bundle.bin`, which the firmware runs. Libraries
//! the app requires besides the framework are `<id>.frx` files in the
//! `FERRITE_LIBS` directories (`;`-separated). The status bar
//! (`examples/statusbar`) goes in too: the firmware runs it at boot.
//!
//! bundle.bin: count u32, then each module (dependencies first, the status
//! bar, the app last): length u32 + its `.frx` bytes.

use std::path::{Path, PathBuf};
use std::{env, fs};

use ferrite_cc::package::{Libraries, build_package, requires_ids};

fn main() {
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("cargo sets OUT_DIR"));
    fs::copy("memory.x", out.join("memory.x")).expect("copy memory.x into OUT_DIR");
    println!("cargo:rustc-link-search={}", out.display());
    println!("cargo:rerun-if-changed=memory.x");
    println!("cargo:rerun-if-changed=build.rs");

    let root = Path::new(&env::var("CARGO_MANIFEST_DIR").unwrap()).join("../..");
    let lib = root.join("lib");
    let app = env::var_os("FERRITE_APP").map_or_else(|| root.join("examples/hello"), PathBuf::from);
    let dirs: Vec<PathBuf> = env::var("FERRITE_LIBS")
        .map(|v| {
            v.split(';')
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default();
    println!("cargo:rerun-if-env-changed=FERRITE_APP");
    println!("cargo:rerun-if-env-changed=FERRITE_LIBS");
    println!("cargo:rerun-if-env-changed=FERRITE_MHZ");
    let bar = root.join("examples/statusbar");
    for d in [&lib, &app, &bar].into_iter().chain(&dirs) {
        println!("cargo:rerun-if-changed={}", d.display());
    }

    let framework = build_package(&lib, None).unwrap_or_else(|e| fail(e)).0;
    let libs = Libraries {
        framework,
        dirs: &dirs,
    };
    let (app_mod, man) = build_package(&app, Some(&libs)).unwrap_or_else(|e| fail(e));
    if man.library {
        fail(format!(
            "{}: `{}` is a library, not an app",
            app.display(),
            man.id
        ));
    }
    let mut modules = libs
        .closure(&requires_ids(&app_mod))
        .unwrap_or_else(|e| fail(e));
    let (bar_mod, bar_man) = build_package(&bar, Some(&libs)).unwrap_or_else(|e| fail(e));
    if bar_man.id != man.id {
        modules.push(bar_mod);
    }
    modules.push(app_mod);

    let mut bundle = (modules.len() as u32).to_le_bytes().to_vec();
    for m in &modules {
        let b = m.write();
        bundle.extend_from_slice(&(b.len() as u32).to_le_bytes());
        bundle.extend_from_slice(&b);
    }
    fs::write(out.join("bundle.bin"), bundle).expect("write bundle.bin");
    let label = man.label.unwrap_or_else(|| man.id.clone());
    println!(
        "cargo:rustc-env=FERRITE_APP_ID={} v{} ({label})",
        man.id, man.version
    );
}

fn fail(e: String) -> ! {
    panic!("\n{e}\n")
}
