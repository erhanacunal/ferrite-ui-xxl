//! Randomness for TLS (rustls' keys and nonces, through getrandom's custom
//! backend: `--cfg getrandom_backend="custom"` in `.cargo/config.toml`).
//! Neither SoC has a true random source we drive, so a pool is hashed
//! (SHA-256) from what an observer can't know or replay: the seed kept on
//! USERDATA from the last boot (`xxl/random.seed`, replaced at once), the
//! chip's MAC, the WiFi scan (each network's signal and channel), the MCT
//! at boot and the jitter of a loop timed by it, and, stirred in as they
//! happen, the times of touches, messages and requests ([`stir`]). Output
//! is SHA-256 of the pool, a counter and the time, the pool hashed forward
//! after each draw (an output doesn't give the pool back).

use core::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};

use crate::hal::{Mct, SpinLock};
use crate::storage;

const SEED_FILE: &str = "random.seed";

struct Pool {
    state: [u8; 32],
    draws: u64,
    seeded: bool,
}

static POOL: SpinLock<Pool> = SpinLock::new(Pool {
    state: [0; 32],
    draws: 0,
    seeded: false,
});

/// Events' times, folded in at the next draw.
static STIRRED: AtomicU64 = AtomicU64::new(0);

/// An event at an unknowable time (any core, cheap): folded into the pool.
pub fn stir(x: u64) {
    let t = Mct::new().count();
    let v = STIRRED.load(Ordering::Relaxed);
    STIRRED.store(v.rotate_left(13) ^ t ^ x.wrapping_mul(0x9e37_79b9_7f4a_7c15), Ordering::Relaxed);
}

/// The pool seeded (CPU3, at the network's start: storage readable,
/// `extra` the MAC and the scan); the seed file replaced.
pub fn seed(extra: &[u8]) {
    let mct = Mct::new();
    let mut h = Sha256::new();
    h.update(b"ferrite random v1");
    let old = storage::read(storage::DIR, SEED_FILE, 64).wait().unwrap_or_default();
    h.update(&old);
    h.update(extra);
    h.update(mct.count().to_le_bytes());
    // the jitter of a loop over memory timed by the MCT (24 MHz)
    let mut scratch = alloc::vec![0u32; 4096];
    for round in 0..512u32 {
        let t0 = mct.count();
        let mut x = round;
        for i in 0..64 {
            let k = (x as usize).wrapping_mul(2_654_435_761) % scratch.len();
            scratch[k] = scratch[k].wrapping_add(x);
            x = x.rotate_left(5) ^ scratch[(k + i) % scratch.len()];
        }
        h.update((mct.count().wrapping_sub(t0) as u32 ^ x).to_le_bytes());
    }
    let state: [u8; 32] = h.finalize().into();
    {
        let mut p = POOL.lock();
        p.state = state;
        p.seeded = true;
    }
    // the next boot's seed: never this boot's pool itself
    let mut next = [0u8; 32];
    if fill(&mut next) {
        let _ = storage::write(storage::DIR, SEED_FILE, &next).wait();
    }
}

/// `out` filled with random bytes; false before [`seed`].
pub fn fill(out: &mut [u8]) -> bool {
    let now = Mct::new().count();
    let stirred = STIRRED.load(Ordering::Relaxed);
    let mut p = POOL.lock();
    if !p.seeded {
        return false;
    }
    p.draws += 1;
    let key: [u8; 32] = {
        let mut h = Sha256::new();
        h.update(p.state);
        h.update(b"draw");
        h.update(p.draws.to_le_bytes());
        h.update(now.to_le_bytes());
        h.update(stirred.to_le_bytes());
        h.finalize().into()
    };
    // forward: the pool after this draw can't give its output back
    p.state = {
        let mut h = Sha256::new();
        h.update(p.state);
        h.update(b"next");
        h.update(key);
        h.finalize().into()
    };
    drop(p);
    for (i, chunk) in out.chunks_mut(32).enumerate() {
        let mut h = Sha256::new();
        h.update(key);
        h.update((i as u64).to_le_bytes());
        let block: [u8; 32] = h.finalize().into();
        chunk.copy_from_slice(&block[..chunk.len()]);
    }
    true
}

/// getrandom's custom backend (rustls-rustcrypto's keys and nonces).
///
/// # Safety
/// `dest` is valid for `len` bytes' writes (getrandom's contract; they may
/// be uninitialized: written through the pointer, never read).
#[unsafe(no_mangle)]
unsafe extern "Rust" fn __getrandom_v03_custom(dest: *mut u8, len: usize) -> Result<(), getrandom::Error> {
    let mut at = 0;
    while at < len {
        let mut block = [0u8; 256];
        let n = (len - at).min(block.len());
        if !fill(&mut block[..n]) {
            return Err(getrandom::Error::new_custom(1));
        }
        // SAFETY: `at + n <= len`, inside getrandom's buffer
        unsafe { core::ptr::copy_nonoverlapping(block.as_ptr(), dest.add(at), n) };
        at += n;
    }
    Ok(())
}
