//! The tablet's side of the GPU player (`bsp/common/gpu.rs`): the
//! Mali-400 by the HAL's `gpu` runtime, brought up (the heap mapped, the
//! frames' memory uncached, the clock raised to 400 MHz as xl's), its
//! programs (`shaders.rs`), its texel formats, standby.

use exynos_4412_rs::drivers::display::Framebuffer;
use exynos_4412_rs::drivers::mali;
use exynos_4412_rs::drivers::max77686::{self, Max77686};
use exynos_4412_rs::drivers::timer::Mct;
use exynos_4412_rs::heap;

pub use exynos_4412_rs::drivers::mali::{Filter, TexelFormat};
pub use exynos_4412_rs::gpu::{Area, Blend, Draw, Error, Gpu, MeshBuilder, Shaders, Target};
pub use exynos_4412_rs::mmu;

use crate::gpu::Player;
use crate::out::say;
use crate::shaders::{UI_FLAT, UI_SOLID};

/// A tile's side, in pixels.
pub const TILE: usize = mali::TILE;
/// The PPs.
pub const PP_COUNT: usize = mali::PP_COUNT;
/// Only the tiles that changed are rendered (`Frame::only`).
pub const PARTIAL: bool = true;
/// (`Frame::only` takes the tiles to render: no blocks to keep the draws to)
pub const BLOCK: Option<usize> = None;
/// The most tiles of one GPU frame: xl's measured best (past
/// `gpu::MAX_TILES` tiles share polygon list blocks).
pub const FRAME_TILES: usize = 1024;
/// Up to this many changed tiles, anywhere on the screen, are one GPU
/// frame.
pub const ONE_FRAME_TILES: usize = 1024;
/// ARGB texels, as the self-test expects the GPU to read them (it swaps
/// them if not).
pub const ARGB: TexelFormat = TexelFormat::BGRA_BYTES;
/// One byte a texel, read as that value in all four channels (lima's
/// `LIMA_TEXEL_FORMAT_I8`): premultiplied white x coverage in a quarter of
/// the bytes to write and clean out of the caches (~140 ns a 32-byte line).
pub const COVERAGE: Option<TexelFormat> = Some(TexelFormat {
    code: 0x0b,
    bytes: 1,
    swap_rb: false,
});
/// Linux's top GPU operating point that the 800 MHz MPLL divides to (xl).
const FAST_HZ: u32 = 400_000_000;
const FAST_MICROVOLTS: u32 = 1_025_000;

/// What the tablet's GPU needs to come up: the clock, the PMIC (its
/// supply).
pub type Board = (Mct, Max77686);

/// No depth for the Mali's draws (the SGX's hidden surface removal).
pub const DEPTH: Option<usize> = None;

/// `d` as it is (no depth here).
pub fn depth<'f, 'g>(d: Draw<'f, 'g>, _test: Option<bool>) -> Draw<'f, 'g> {
    d
}

/// A GPU frame started (its rate is fixed here).
pub fn ran(_us: u64) {}

/// `b` as it is (no depth here).
pub fn with_depth<'a>(b: MeshBuilder<'a>, _n: usize, _z: impl Fn(usize) -> f32) -> MeshBuilder<'a> {
    b
}

/// (measuring) the SGX runtime's counts: none here.
pub fn stats() -> Option<[u32; 4]> {
    None
}

/// `format` with red and blue the other way round.
pub fn swapped(format: TexelFormat) -> TexelFormat {
    format.swapped()
}

/// The CPU's caches of a block the GPU writes next dropped (unwritten).
pub fn discard(address: usize, len: usize) {
    mmu::discard_dcache_range(address, len);
}

/// The GPU on, drawing into framebuffers like `first`, its programs: the
/// textured one, the plain one, and what is said of it. None (said why)
/// if it can't.
pub fn start(first: &Framebuffer, (mct, pmic): Board) -> Option<(Gpu, Shaders, Shaders, &'static str)> {
    if UI_FLAT.vertex.is_empty() {
        say!("gpu: shaders.rs has no compiled shaders");
        return None;
    }
    let target = Target {
        address: first.address(),
        stride: first.width() * 4,
        width: first.width(),
        height: first.height(),
    };
    // SAFETY: the framebuffers are drawn by the GPU only during a frame of
    // `Player::play`, by the CPU only outside one.
    let mut gpu = match unsafe { Gpu::start_offscreen(mct, target) } {
        Ok(g) => g,
        Err(e) => {
            say!("gpu: start failed: {e:?}");
            return None;
        }
    };
    let (start, len) = heap::region();
    // SAFETY: plain memory; the GPU reads in it only the textures named,
    // writes only the targets set.
    if let Err(e) = unsafe { gpu.map(start, len) } {
        say!("gpu: cannot map the heap: {e:?}");
        return None;
    }
    // the frames' memory written past the caches (xl's default): no
    // clean of it before each GPU frame
    gpu.set_frame_uncached(true);
    let hz = raise_clock(mct, pmic);
    let shaders = gpu.shaders(&UI_FLAT).and_then(|f| gpu.shaders(&UI_SOLID).map(|p| (f, p)));
    let (flat, plain) = match shaders {
        Ok(s) => s,
        Err(e) => {
            say!("gpu: shaders: {e:?}");
            return None;
        }
    };
    let what = if hz >= FAST_HZ { "Mali-400 MP4, 400 MHz" } else { "Mali-400 MP4, 160 MHz" };
    Some((gpu, flat, plain, what))
}

/// `vdd_g3d` (BUCK4) up to [`FAST_MICROVOLTS`], then the clock to
/// [`FAST_HZ`] (xl). The clock it runs at.
fn raise_clock(mct: Mct, pmic: Max77686) -> u32 {
    if let Err(e) = pmic.set_dvs_microvolts(4, max77686::selected_dvs(), FAST_MICROVOLTS) {
        say!("gpu: supply not raised ({e:?}), staying at the safe clock");
        return mali::SAFE_HZ;
    }
    // 875 -> 1025 mV ramps in ~11 us; wait 200
    let begin = mct.count();
    while mct.count() - begin < 200 * 24 {
        core::hint::spin_loop();
    }
    exynos_4412_rs::drivers::cmu::Cmu::new().set_g3d_clock(FAST_HZ)
}

/// Standby: the GPU off (its `G3D` power domain; its memory, the kept
/// textures and buffers, stays). Whether it is.
pub fn suspend(p: &mut Player) -> bool {
    p.gpu().power_down().inspect_err(|e| say!("gpu: not off: {e:?}")).is_ok()
}

/// After [`suspend`]: on again, at its clock. Whether it came back (else
/// the frames are drawn in software).
pub fn resume(p: &mut Player, mct: Mct, pmic: Max77686) -> bool {
    match p.gpu().power_up() {
        Ok(_) => {
            raise_clock(mct, pmic);
            true
        }
        Err(e) => {
            say!("gpu: not back from standby: {e:?}");
            false
        }
    }
}
