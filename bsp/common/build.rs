// The image's build script, both boards' (each BSP's `build.rs`
// includes it). Puts `memory.x` on the linker's search path, and compiles the framework
// (`lib/`) and the app (`FERRITE_APP`, a package directory; default
// `examples/hello`) into `bundle.bin`, which the firmware runs. Libraries
// the app requires besides the framework are `<id>.frx` files in the
// `FERRITE_LIBS` directories (`;`-separated). The status bar
// (`examples/statusbar`) and the launcher (`examples/launcher`) go in too:
// the firmware runs them at boot; Settings (`examples/settings`) and two
// apps for the launcher to start (`SYSTEM`).
//
// bundle.bin: count u32, then each module (dependencies first, the
// system's, the app last): length u32 + its `.frx` bytes.
//
// Then the board's own step (`board`, defined by the BSP's `build.rs`
// before it includes this): the phone's GPU programs and blobs.

use std::path::{Path, PathBuf};
use std::{env, fs};

use ferrite_cc::package::{Libraries, build_package, requires_ids};

/// The packages in every image besides the app (requiring only the
/// framework).
const SYSTEM: [&str; 5] = [
    "examples/statusbar",
    "examples/launcher",
    "examples/settings",
    "examples/animation",
    "examples/views",
];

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
    let system: Vec<PathBuf> = SYSTEM.iter().map(|d| root.join(d)).collect();
    for d in [&lib, &app].into_iter().chain(&system).chain(&dirs) {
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
    for d in &system {
        let (m, sm) = build_package(d, Some(&libs)).unwrap_or_else(|e| fail(e));
        if sm.id != man.id {
            modules.push(m);
        }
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
    board(&out);
}

fn fail(e: String) -> ! {
    panic!("\n{e}\n")
}
