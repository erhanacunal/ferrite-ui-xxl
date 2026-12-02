//! Sound: not yet (docs/plan.md, "The second board", step 5: the WM5102
//! behind the ES325 on I2S0). Nothing plays.

use alloc::sync::Arc;

use ferrite_audio::Pcm;

/// `pcm` played for `pid` at `volume`: its id (0: nothing plays).
pub fn play(_pid: u32, _pcm: &Arc<Pcm>, _volume: f32, _looping: bool) -> u32 {
    0
}

/// Process `pid` has ended: its sounds stop.
pub fn stop_owner(_pid: u32) {}

/// The output's volume, 0 to 100 (`settings`).
pub fn set_volume(_v: u8) {}

/// Standby: nothing plays meanwhile.
pub fn silence() {}
