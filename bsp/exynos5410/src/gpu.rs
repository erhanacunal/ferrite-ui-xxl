//! The GPU's player: not yet (docs/plan.md, "The second board", step 6:
//! the SGX544MP3 behind the tablet's player). What the shared `display`
//! asks of it; frames are played in software meanwhile.

use alloc::collections::BTreeMap;

use ferrite_gfx::{List, Scratch};

use crate::hal::Framebuffer;

/// Every tile rendered every frame (`POST /api/gpu?damage=0`): no GPU
/// player yet.
pub static WHOLE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Why a frame wasn't played.
#[derive(Debug)]
pub enum Fail {
    AtlasFull,
}

/// A surface's pixels a composition draws (a SURFACE op's picture).
pub struct Picture {
    pub address: usize,
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub serial: u64,
}

/// What a surface keeps from frame to frame: gfx's part, for the
/// software player.
#[derive(Default)]
pub struct Retained {
    scratch: Scratch,
}

impl Retained {
    /// Something else drew into `fb`.
    pub fn lost(&mut self, _fb: &Framebuffer) {}

    pub fn scratch(&mut self) -> &mut Scratch {
        &mut self.scratch
    }
}

/// None yet: there is no player to have.
pub enum Player {}

impl Player {
    pub fn play(&mut self, _list: &List, _fb: &Framebuffer, _kept: &mut Retained) -> Result<(), Fail> {
        match *self {}
    }

    pub fn set_pictures(&mut self, _pictures: BTreeMap<u32, Picture>) {
        match *self {}
    }

    pub fn report(&mut self, _frames: u32) {
        match *self {}
    }
}
