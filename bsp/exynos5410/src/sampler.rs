//! CPU0's PC sampled (the tablet's `sampler`): not on the phone yet.

use alloc::vec::Vec;

/// Sampling every `us` µs: not here.
pub fn start(_us: u32) {}

/// The samples: none.
pub fn samples() -> Vec<u8> {
    Vec::new()
}
