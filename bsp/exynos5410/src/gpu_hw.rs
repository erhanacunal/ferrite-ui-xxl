//! The phone's side of the GPU player (`bsp/common/gpu.rs`): the
//! SGX544MP3 by the HAL's `sgx_ui` runtime (the Mali runtime's shape), its
//! stock microkernel and PDS programs (Imagination's, from the ignored
//! `firmware/sgx/`: `build.rs`), its programs (compiled by the HAL's
//! `exynos_5410_usc` in `build.rs`), its memory (a block of the heap of its
//! own, the page tables for all of DRAM), its texel formats.
//!
//! The SGX renders the blocks of 32 pixels its primitives reach (`BLOCK`:
//! the player cuts its draws to the blocks that changed, `sgx_ui`'s
//! `Frame::only`); it has no one-byte texels (`COVERAGE` none: coverages
//! are four bytes a texel). Its targets keep alpha as the Mali's: the PBE writes
//! all four bytes, a render over another loads them (`sgx_ui`).

use alloc::alloc::{Layout, alloc_zeroed};

use exynos_5410_rs::drivers::sgx_mmu::Page;
use exynos_5410_rs::drivers::sgx_ui::{Attribute, Program, Uniform};
use exynos_5410_rs::drivers::sgx_uk::Blobs;

pub use exynos_5410_rs::drivers::sgx_ui::{
    Area, Blend, Draw, Error, Filter, Gpu, MeshBuilder, PARTIAL, PP_COUNT, Shaders, TILE, Target, TexelFormat,
};

use crate::hal::Framebuffer;
use crate::out::say;

/// The caches, as the player calls them.
pub mod mmu {
    pub use exynos_5410_rs::mmu::{clean_dcache_range, invalidate_dcache_range};
}

mod shaders {
    use exynos_5410_rs::drivers::gpu::Code;
    include!(concat!(env!("OUT_DIR"), "/shaders.rs"));
}

/// A frame is one render of the whole surface (more draws than one scene
/// takes: several, each over what the one before left).
pub const FRAME_TILES: usize = 1 << 20;
/// What changed is one box of blocks, rendered alone, however large.
pub const ONE_FRAME_TILES: usize = 1 << 20;
/// The blocks the SGX renders a frame by: the draws are cut to them.
pub const BLOCK: Option<usize> = Some(exynos_5410_rs::drivers::sgx_ui::BLOCK);
/// ARGB texels: a word 0xAARRGGBB, blue in byte 0.
pub const ARGB: TexelFormat = TexelFormat::Bgra8888;
/// No one-byte texels.
pub const COVERAGE: Option<TexelFormat> = None;
/// The GPU's own memory: the microkernel, the parameter buffer (16 MiB),
/// a frame's memory (18), the render targets and outputs. In `.bss`, just
/// after the image: the HAL reaches it through DRAM's uncached view,
/// which covers DRAM's first GiB only (the heap's blocks may be past it).
const MEMORY: usize = 96 << 20;

#[repr(C, align(4096))]
struct Region([u8; MEMORY]);

/// (given to the GPU once, by [`start`]; the CPU never touches it here)
static mut REGION: Region = Region([0; MEMORY]);
/// Pages for the GPU's page directory and tables: all of DRAM mapped
/// takes 512 tables, the heaps the rest.
const PAGES: usize = 640;

/// Nothing more than the framebuffer.
pub type Board = ();

/// The ISP hides what an opaque draw covers (PowerVR's hidden surface
/// removal: no pixel program runs for it) when the draws carry depth: at
/// most this many draws a frame (one render; past it a render starts
/// again from the background's depth).
pub const DEPTH: Option<usize> = Some(exynos_5410_rs::drivers::sgx_ui::MAX_MESHES);

/// `d` tested against the depth the frame's draws left (nearer or equal
/// passes), and writing its own if `write`; `None`: no test.
pub fn depth<'f, 'g>(d: Draw<'f, 'g>, test: Option<bool>) -> Draw<'f, 'g> {
    use exynos_5410_rs::drivers::sgx_ui::{Compare, Depth};
    d.depth(match test {
        None => Depth::OFF,
        Some(write) => Depth { compare: Compare::LessEqual, write },
    })
}

/// A GPU frame done (`us` of the GPU's), the GPU idle: its rate by load
/// (`dvfs`).
pub fn ran(us: u64) {
    crate::dvfs::gpu_ran(us);
}

/// The vertices' depths (0 near to 1 far; the programs' `depth`).
pub fn with_depth<'a>(b: MeshBuilder<'a>, n: usize, z: impl Fn(usize) -> f32) -> MeshBuilder<'a> {
    b.attribute_with("depth", n, |out: &mut [[f32; 1]]| {
        for (i, o) in out.iter_mut().enumerate() {
            *o = [z(i)];
        }
    })
}

/// (measuring) the runtime's counts since the last call: frames, renders, meshes, pixels.
pub fn stats() -> Option<[u32; 4]> {
    use exynos_5410_rs::drivers::sgx_ui::STATS;
    Some(STATS.each_ref().map(|s| s.swap(0, core::sync::atomic::Ordering::Relaxed)))
}

macro_rules! blob {
    ($name:literal) => {
        include_bytes!(concat!(env!("OUT_DIR"), "/", $name, ".bin"))
    };
}

static BLOBS: Blobs<'static> = Blobs {
    kernel: blob!("pbuKernelProgram"),
    slave: blob!("pbSlaveuKernelProgram"),
    init_prim1: blob!("g_pui32PDSUKERNEL_INIT_PRIM1"),
    init_sec: blob!("g_pui32PDSUKERNEL_INIT_SEC"),
    init_prim2: blob!("g_pui32PDSUKERNEL_INIT_PRIM2"),
    events: blob!("g_pui32PDSUKERNEL_EVENTS"),
    slave_events: blob!("g_pui32PDSSLAVE_UKERNEL_EVENTS"),
    loopback: blob!("g_pui32PDSUKERNEL_LB"),
    vdm_store_use: blob!("pbUSEProgramVDMContextStore"),
    vdm_store_pds: blob!("g_pui32PDSVDMCONTEXT_STORE"),
    ta_restore_use: blob!("pbUSEProgramTAStateRestore"),
    ta_restore_pds: blob!("g_pui32PDSTASTATERESTORE"),
    sa_restore_use: blob!("pbUSEProgramTASARestore"),
    sa_restore_pds: blob!("g_pui32PDSTASARESTORE"),
    clip_vdm: blob!("aui32ClipperBugVDMStream"),
    clip_pds: blob!("aui32ClipperBugPDSProgram"),
    clip_use: blob!("pbuClipperBugUSEProgram"),
};

/// `g_pui32PDSPixelEvent` from `libsrv_um.so`.
static PIXEL_EVENT: &[u8] = blob!("g_pui32PDSPixelEvent");

/// The position in pixels, the premultiplied colour, the texel
/// coordinates, the depth (`build.rs`'s programs read them at pa0, pa4,
/// pa8, pa2).
const FLAT_ATTRIBUTES: [Attribute; 4] = [
    Attribute { name: "pos", size: 2, register: 0 },
    Attribute { name: "color", size: 4, register: 4 },
    Attribute { name: "uv", size: 2, register: 8 },
    Attribute { name: "depth", size: 1, register: 2 },
];
/// 2 / the frame's size, at sa0, sa1.
const SCALE: [Uniform; 1] = [Uniform { name: "scale", at: 0, size: 2 }];

/// The texel (sampler `t`) times the colour: the tablet's `ui_flat`.
static UI_FLAT: Program = Program {
    vertex: shaders::FLAT_VERTEX,
    pixel: shaders::FLAT_PIXEL,
    attributes: &FLAT_ATTRIBUTES,
    varyings: &[4, 2],
    uniforms: &SCALE,
    samplers: &["t"],
};

/// The colour alone: the tablet's `ui_solid`.
static UI_SOLID: Program = Program {
    vertex: shaders::SOLID_VERTEX,
    pixel: shaders::SOLID_PIXEL,
    attributes: &[FLAT_ATTRIBUTES[0], FLAT_ATTRIBUTES[1], FLAT_ATTRIBUTES[3]],
    varyings: &[4],
    uniforms: &SCALE,
    samplers: &[],
};

/// Standby: its clocks stopped (the HAL's `power_down`). Whether they
/// stopped.
pub fn suspend(p: &mut crate::gpu::Player) -> bool {
    p.gpu().power_down().inspect_err(|e| say!("gpu: not off: {e:?}")).is_ok()
}

/// After [`suspend`]: its clocks running again. Whether it came back (else
/// the frames are drawn in software).
pub fn resume(p: &mut crate::gpu::Player) -> bool {
    // (measured: 0 Hz while it slept)
    let hz = exynos_5410_rs::drivers::sgx::core_clock_hz();
    if hz != 0 {
        say!("gpu: its clock ran in standby ({hz} Hz)");
    }
    p.gpu()
        .power_up()
        .inspect_err(|e| say!("gpu: not back from standby: {e:?}"))
        .is_ok()
}

/// `format` with red and blue the other way round.
pub fn swapped(format: TexelFormat) -> TexelFormat {
    match format {
        TexelFormat::Bgra8888 => TexelFormat::Rgba8888,
        TexelFormat::Rgba8888 => TexelFormat::Bgra8888,
        f => f,
    }
}

/// The CPU's caches of a block the GPU writes next dropped.
pub fn discard(address: usize, len: usize) {
    mmu::invalidate_dcache_range(address, len);
}

/// A zeroed heap block of `bytes` at a multiple of `align`, never freed;
/// None without memory.
fn leak(bytes: usize, align: usize) -> Option<usize> {
    let layout = Layout::from_size_align(bytes, align).ok()?;
    // SAFETY: a non-zero size; never freed.
    let p = unsafe { alloc_zeroed(layout) };
    (!p.is_null()).then_some(p as usize)
}

/// The GPU on, its programs: the textured one, the plain one, and what is
/// said of it. None (said why) if it can't.
pub fn start(_first: &Framebuffer, _board: Board) -> Option<(Gpu, Shaders, Shaders, &'static str)> {
    if PIXEL_EVENT.is_empty() || BLOBS.kernel.is_empty() {
        say!("gpu: no SGX firmware in the image (firmware/sgx: exynos5410.ps1 -Firmware)");
        return None;
    }
    // its own memory, in DRAM's first GiB (the HAL reaches it uncached
    // there); the CPU never touches its cached view
    let region = &raw mut REGION as usize;
    let pages = leak(PAGES * size_of::<Page>(), 4096)?;
    // SAFETY: PAGES zeroed pages of our own, never freed, nothing else
    // refers to them.
    let pages = unsafe { core::slice::from_raw_parts_mut(pages as *mut Page, PAGES) };
    let mut gpu = match Gpu::start(&BLOBS, PIXEL_EVENT, region as u32, MEMORY as u32, pages) {
        Ok(g) => g,
        Err(e) => {
            say!("gpu: start failed: {e:?} (memory at {region:#x})");
            return None;
        }
    };
    let shaders = gpu.shaders(&UI_FLAT).and_then(|f| gpu.shaders(&UI_SOLID).map(|p| (f, p)));
    match shaders {
        Ok((flat, plain)) => Some((gpu, flat, plain, "SGX544MP3")),
        Err(e) => {
            say!("gpu: programs: {e:?}");
            None
        }
    }
}
