//! The image's build script: `bsp/common/build.rs`, then the phone's own
//! step ([`board`]): the GPU's programs (`gpu.rs`'s, compiled by the HAL's
//! `exynos_5410_usc`) into `shaders.rs`, and the SGX's stock programs from
//! the ignored `firmware/sgx/` (`exynos5410.ps1 -Firmware` copies them;
//! Imagination's, never committed) where `gpu.rs` includes them, or empty
//! files if they aren't there (the GPU then stays off: frames in
//! software).

include!("../common/build.rs");

use std::fmt::Write;

/// The cores `user/`'s programs are tuned for (the runtime as fast as the
/// firmware's VM: `examples/bench` 8 % slower tuned for the A9).
const USER_CPU: &str = "cortex-a15";

/// The SGX's blobs (`tools/sgx_blobs.py` of the HAL).
const SGX_FILES: [&str; 18] = [
    "pbuKernelProgram.bin",
    "pbSlaveuKernelProgram.bin",
    "g_pui32PDSUKERNEL_INIT_PRIM1.bin",
    "g_pui32PDSUKERNEL_INIT_SEC.bin",
    "g_pui32PDSUKERNEL_INIT_PRIM2.bin",
    "g_pui32PDSUKERNEL_EVENTS.bin",
    "g_pui32PDSSLAVE_UKERNEL_EVENTS.bin",
    "g_pui32PDSUKERNEL_LB.bin",
    "pbUSEProgramVDMContextStore.bin",
    "g_pui32PDSVDMCONTEXT_STORE.bin",
    "pbUSEProgramTAStateRestore.bin",
    "g_pui32PDSTASTATERESTORE.bin",
    "pbUSEProgramTASARestore.bin",
    "g_pui32PDSTASARESTORE.bin",
    "aui32ClipperBugVDMStream.bin",
    "aui32ClipperBugPDSProgram.bin",
    "pbuClipperBugUSEProgram.bin",
    "g_pui32PDSPixelEvent.bin",
];

/// The vertex programs (`gpu.rs`'s attributes: the position in pixels at
/// pa0, pa1, its depth at pa2, the premultiplied colour at pa4..pa7, the
/// texel coordinates at pa8, pa9; the uniform `scale`, 2 / the frame's
/// size, at sa0, sa1): to clip space with +y up (the frame's first line),
/// the colour, then the texel coordinates, as the tablet's `ui_flat.vert`
/// / `ui_solid.vert`; the depth for the ISP's test (`gpu_hw::depth`).
const FLAT_VERTEX: &str = "
    let s = sa0: vec2;
    let p = pa0: vec2;
    o0 = p.x * s.x - 1.0;
    o1 = 1.0 - p.y * s.y;
    o2 = pa2: float;
    o3 = 1.0;
    o4 = pa4: vec4;
    o8 = pa8: vec2;
";
const SOLID_VERTEX: &str = "
    let s = sa0: vec2;
    let p = pa0: vec2;
    o0 = p.x * s.x - 1.0;
    o1 = 1.0 - p.y * s.y;
    o2 = pa2: float;
    o3 = 1.0;
    o4 = pa4: vec4;
";
/// The pixel programs: the texel (sampler 0, its state at sa0) times the
/// colour (varyings: the colour in pa0..pa3, the coordinates in pa4, pa5);
/// the colour alone.
const FLAT_PIXEL: &str = "
    let t = unpack(sample(pa4: vec2, 0));
    pa0 = pack(t * pa0: vec4);
";
const SOLID_PIXEL: &str = "
    pa0 = pack(pa0: vec4);
";

/// The WiFi chip's files, the network, the ES325's firmware, under
/// `firmware/` (`exynos5410.ps1 -Firmware` copies them; never committed).
const BUILT_IN: [(&str, &str); 4] = [
    ("wifi", "bcmdhd_sta.bin"),
    ("wifi", "nvram_net.txt"),
    ("wifi", "network.txt"),
    ("audio", "es325_fw.bin"),
];

fn board(out: &Path) {
    let folder = PathBuf::from("firmware/sgx");
    println!("cargo:rerun-if-changed=firmware/sgx");
    for name in SGX_FILES {
        let source = folder.join(name);
        println!("cargo:rerun-if-changed={}", source.display());
        let bytes = fs::read(&source).unwrap_or_default();
        fs::write(out.join(name), bytes).expect("write into OUT_DIR");
    }
    // The files a USERDATA not ours yet stands in with, and a format writes
    // into `system/` (`storage.rs`): empty when `-Firmware` didn't copy them.
    for (dir, name) in BUILT_IN {
        let source = PathBuf::from("firmware").join(dir).join(name);
        println!("cargo:rerun-if-changed={}", source.display());
        let bytes = fs::read(&source).unwrap_or_default();
        fs::write(out.join(name), bytes).expect("write into OUT_DIR");
    }
    let usc = "../../vendor/exynos_5410_rs/exynos_5410_usc/src";
    println!("cargo:rerun-if-changed={usc}");
    let mut s = String::from("// Written by build.rs from exynos_5410_usc's output.

");
    for (name, src) in [
        ("FLAT_VERTEX", FLAT_VERTEX),
        ("FLAT_PIXEL", FLAT_PIXEL),
        ("SOLID_VERTEX", SOLID_VERTEX),
        ("SOLID_PIXEL", SOLID_PIXEL),
    ] {
        let builder = exynos_5410_usc::parse(src).unwrap_or_else(|e| fail(format!("{name}: {e}")));
        let p = builder.compile().unwrap_or_else(|e| fail(format!("{name}: {e}")));
        let listing: String = p.to_string().lines().map(|l| format!("///     {l}
")).collect();
        write!(
            s,
            "/// Compiled:
///
{listing}pub const {name}: Code = Code {{ words: &{:#010x?}, temps: {} }};

",
            p.words(),
            p.temps()
        )
        .unwrap();
    }
    fs::write(out.join("shaders.rs"), s).expect("write shaders.rs");
}
