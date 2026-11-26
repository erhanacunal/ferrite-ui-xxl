//! Sound (`Ferrite.Sound`, `main`'s `BoardSystem`): the WM8758 codec on
//! I2S0, its FIFO fed by `pdma0` from a ring of two halves (85 ms each,
//! the HAL's `DmaPlayback`), as xl's `audio.rs`.
//!
//! The output runs from boot ([`init`]: the codec's rail and its 500 ms
//! VMID charge, the EPLL, I2S0, the DMA playing silence, the outputs on;
//! its pop is at boot, the first sound starts at once). CPU0's [`task`]
//! waits for a half to end and fills it with the next frames of the sounds
//! playing ([`ferrite_audio::Mixer`]). A sound that starts ([`play`], any
//! core) is added at once to what the ring holds ahead of the DMA (from
//! [`LEAD`] frames past where it reads to the end of the next half): it is
//! heard ~3 ms later, not after up to two halves.
//!
//! The volume (`Settings.Volume`, `settings`) is the codec's: 1 to 100 is
//! -48 to 0 dB, 0 mutes. Speakers play while no jack is in (looked at with
//! each half).

use alloc::sync::Arc;
use core::cell::RefCell;
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use exynos_4412_rs::drivers::cmu::Cmu;
use exynos_4412_rs::drivers::i2s::{self, DMA_HALF_FRAMES, DmaPlayback, DmaProgram, DmaRing, I2s};
use exynos_4412_rs::drivers::max77686::Max77686;
use exynos_4412_rs::drivers::pl330::{self, Pl330};
use exynos_4412_rs::drivers::timer::Mct;
use exynos_4412_rs::drivers::wm8758::{self, MclkDiv, Wm8758};
use exynos_4412_rs::mmu;
use ferrite_audio::{Mixer, Pcm};

use crate::out::say;

const _: () = assert!(ferrite_audio::RATE == i2s::SAMPLE_RATE_HZ);
const _: () = assert!(ferrite_audio::frame(1, -2) == i2s::frame(1, -2));

/// Frames ahead of where the DMA reads that a new sound starts at (the
/// FIFO holds 64 of them already).
const LEAD: usize = 128;
const HALF: usize = DMA_HALF_FRAMES;
/// `volume` 1 to 100 as -48 to 0 dB.
const VOL_MIN_DB: i32 = -48;

/// What plays, and where (the ring, the DMA), under one lock: CPU0's task
/// fills a half, any core starts a sound.
struct Out {
    mixer: Mixer,
    playback: Option<DmaPlayback>,
}

static OUT: Mutex<CriticalSectionRawMutex, RefCell<Out>> = Mutex::new(RefCell::new(Out {
    mixer: Mixer::new(),
    playback: None,
}));
/// The codec, once it is up ([`init`]).
static CODEC: Mutex<CriticalSectionRawMutex, RefCell<Option<Wm8758>>> = Mutex::new(RefCell::new(None));
/// The speakers are on (no jack in).
static SPEAKERS: AtomicBool = AtomicBool::new(false);
/// The volume the codec has.
static VOLUME: AtomicU8 = AtomicU8::new(0);

static mut RING: DmaRing = DmaRing::new();
static mut PROGRAM: DmaProgram = DmaProgram::new();

fn volume_db(v: u8) -> i8 {
    (VOL_MIN_DB + (i32::from(v.min(100)) * -VOL_MIN_DB + 50) / 100) as i8
}

/// CPU0 at boot, once (after `Gic::init`): the output up, playing silence,
/// at `volume`. Blocks ~0.5 s. Whether it is (else nothing plays).
pub fn init(pmic: Max77686, volume: u8) -> bool {
    let mct = Mct::new();
    let codec = match wm8758::power_up(pmic, mct) {
        Ok(c) => c,
        Err(e) => {
            say!("audio: codec ERROR {e:?}");
            return false;
        }
    };
    if let Err(e) = i2s::set_clocks(mct) {
        say!("audio: EPLL ERROR {e:?}");
        return false;
    }
    i2s::take_pins();
    let i2s = I2s::new();
    i2s.configure();
    Cmu::new().open_pdma0_gate();
    // SAFETY: the only references to the ring and the program, taken once
    // (`init` runs once, at boot).
    let (ring, program) = unsafe { (&mut *core::ptr::addr_of_mut!(RING), &mut *core::ptr::addr_of_mut!(PROGRAM)) };
    let mut pb = DmaPlayback::new(ring, program);
    pl330::init_interrupt();
    if let Err(e) = pb.start(i2s, mct) {
        say!("audio: DMA ERROR {e:?}");
        return false;
    }
    OUT.lock(|o| o.borrow_mut().playback = Some(pb));
    // (the DMA plays silence through the VMID charge, as the HAL's test)
    if let Err(e) = codec.start_headphones(mct, MclkDiv::Div2, volume_db(volume)) {
        say!("audio: codec start ERROR {e:?}");
        return false;
    }
    let _ = codec.set_mute(volume == 0);
    VOLUME.store(volume, Ordering::Relaxed);
    CODEC.lock(|c| *c.borrow_mut() = Some(codec));
    // the amplifier on now, while silence plays: no pop at the first sound
    speakers(codec);
    say!("audio: WM8758 on I2S0, 48 kHz, volume {volume}, {}", if SPEAKERS.load(Ordering::Relaxed) { "speakers" } else { "headphones" });
    true
}

/// The speakers on while no jack is in.
fn speakers(codec: Wm8758) {
    let on = !wm8758::jack_in();
    if SPEAKERS.swap(on, Ordering::Relaxed) != on || on {
        let _ = codec.set_speakers(on, volume_db(VOLUME.load(Ordering::Relaxed)));
    }
}

/// CPU0: each half that has played filled again with what plays next.
#[embassy_executor::task]
pub async fn task() {
    if OUT.lock(|o| o.borrow().playback.is_none()) {
        return;
    }
    let events = i2s::DMA_EVENTS.iter().fold(0, |m, &e| m | 1 << e);
    loop {
        Pl330::pdma0().wait_events(events).await;
        OUT.lock(|o| {
            let o = &mut *o.borrow_mut();
            if let Some(pb) = o.playback.as_mut() {
                let mixer = &mut o.mixer;
                pb.service(|half| mixer.mix(half));
            }
        });
        // a jack put in or taken out
        let on = !wm8758::jack_in();
        if on != SPEAKERS.load(Ordering::Relaxed)
            && let Some(codec) = CODEC.lock(|c| *c.borrow())
        {
            speakers(codec);
        }
    }
}

/// Starts `pcm` for process `pid` (any core): its id, 0 if there is no
/// output.
pub fn play(pid: u32, pcm: &Arc<Pcm>, volume: f32, looping: bool) -> u32 {
    OUT.lock(|o| {
        let o = &mut *o.borrow_mut();
        let Some(pb) = o.playback.as_mut() else {
            return 0;
        };
        let id = o.mixer.play(pid, pcm.clone(), volume, looping);
        // into what the ring holds ahead of the DMA, now
        if let Some(pos) = pb.position() {
            let start = pos + LEAD;
            let end = (pos / HALF + 2) * HALF;
            let ring = pb.ring();
            let flat: &mut [u32] = ring.0.as_flattened_mut();
            let n = flat.len();
            if start < end {
                let (a, b) = (start % n, end - start);
                let first = b.min(n - a);
                o.mixer.add(id, &mut flat[a..a + first]);
                o.mixer.add(id, &mut flat[..b - first]);
                mmu::clean_dcache_range(flat.as_ptr() as usize, n * 4);
            }
        }
        id
    })
}

/// Stops sound `id` of process `pid` (any core).
pub fn stop(pid: u32, id: u32) {
    OUT.lock(|o| o.borrow_mut().mixer.stop(pid, id));
}

/// Whether sound `id` still plays.
pub fn playing(id: u32) -> bool {
    OUT.lock(|o| o.borrow().mixer.playing(id))
}

/// Process `pid` has ended: its sounds stop.
pub fn stop_owner(pid: u32) {
    OUT.lock(|o| o.borrow_mut().mixer.stop_owner(pid));
}

/// Before standby: every sound stopped, the ring silent (the DMA goes on
/// playing it while CPU0 sleeps).
pub fn silence() {
    OUT.lock(|o| {
        let o = &mut *o.borrow_mut();
        o.mixer.stop_all();
        if let Some(pb) = o.playback.as_mut() {
            let ring = pb.ring();
            ring.0.as_flattened_mut().fill(0);
            mmu::clean_dcache_range(ring.0.as_ptr() as usize, size_of::<DmaRing>());
        }
    });
}

/// CPU0 (`settings::service`): the codec at volume `v` (0 to 100).
pub fn set_volume(v: u8) {
    let v = v.min(100);
    VOLUME.store(v, Ordering::Relaxed);
    let Some(codec) = CODEC.lock(|c| *c.borrow()) else {
        return;
    };
    let db = volume_db(v);
    let _ = codec.set_mute(v == 0);
    let _ = codec.set_headphone_db(db);
    if SPEAKERS.load(Ordering::Relaxed) {
        let _ = codec.set_speaker_db(db);
    }
}
