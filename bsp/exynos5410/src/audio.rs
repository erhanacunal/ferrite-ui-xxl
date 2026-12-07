//! Sound (`Ferrite.Sound`, `main`'s `BoardSystem`): the WM5102 codec on
//! SPI2 and AIF1, the Audience ES325 in the I2S data lines between it and
//! I2S0 (passthrough), I2S0 a slave fed by its IDMA from a ring in the
//! audio subsystem's RAM (the HAL's `audio_test`).
//!
//! CPU0's [`task`] brings it up after boot (the codec's FLL, the ES325's
//! firmware: `system/es325fw.bin` on USERDATA, Android's `es325_fw.bin`,
//! not in the image; ~4 s of I2C writes, a piece at a time between the
//! other tasks). Then CPU0's MCT local timer interrupts every [`REFILL`]
//! ([`on_tick`]) and the ring is filled to [`AHEAD`] frames ahead of where
//! the IDMA reads from the sounds playing ([`ferrite_audio::Mixer`]): an
//! interrupt, as a frame drawn in software holds CPU0's tasks for longer
//! than the ring lasts. A sound that starts ([`play`], any core) is
//! added at once to what the ring holds from [`LEAD`] frames past where
//! the IDMA reads: heard ~5 ms later.
//!
//! The speaker only (the headphones: the HAL's open question about the
//! headset's ground). The volume (`Settings.Volume`) is the codec's
//! digital one: 1 to 100 is -48 to 0 dB, 0 mutes. The speaker is muted
//! after [`IDLE_FRAMES`] with nothing playing (its hiss), and unmuted when a
//! sound starts. The codec is written only under the lock (`OUT`): the
//! timer's interrupt writes it too.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use core::cell::RefCell;
use core::fmt::Debug;
use core::sync::atomic::{AtomicU8, Ordering};

use embassy_sync::blocking_mutex::Mutex;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_time::{Duration, Instant, Timer};
use exynos_5410_rs::drivers::audss;
use exynos_5410_rs::drivers::mct::LocalTimer;
use exynos_5410_rs::{irq, soc};
use exynos_5410_rs::drivers::es325::{self, Es325};
use exynos_5410_rs::drivers::i2s::{I2S0, IdmaBuffer};
use exynos_5410_rs::drivers::wm5102::{self, DigitalVolume, Output, Wm5102};
use ferrite_audio::{Mixer, Pcm};

use crate::out::say;
use crate::storage;

/// The ES325's firmware, in `system/`.
pub const ES325_FILE: &str = "es325fw.bin";
const ES325_MAX: usize = 512 * 1024;
const RATE: u32 = ferrite_audio::RATE;
/// The ring: 4096 frames (85 ms) at the start of the audio subsystem's RAM.
const RING: IdmaBuffer = IdmaBuffer::new(0, 4096);
const N: u64 = 4096;
/// Where the IDMA's level flag goes (unused: the ring is polled).
const PERIOD_FRAMES: u32 = 1024;
/// How far ahead of where the IDMA reads the ring is filled (43 ms: a
/// sound stopped is still heard that long).
const AHEAD: u64 = 2048;
/// Frames ahead of where the IDMA reads that a new sound starts at (what
/// I2S0's FIFO holds already, and some).
const LEAD: u64 = 256;
/// How often the ring is filled again: 10 ms (480 frames), in MCT counts.
const REFILL: u32 = soc::MCT_CLOCK_HZ / 100;
/// Mixed at a time.
const PIECE: usize = 512;
/// `volume` 1 to 100 as -48 to 0 dB.
const VOL_MIN_DB: i32 = -48;
/// Nothing played for this long (1 s): the speaker muted.
const IDLE_FRAMES: u64 = RATE as u64;
/// The ES325's firmware tried this many times.
const BOOT_TRIES: u32 = 3;

/// What plays, and where the ring is, under one lock: CPU0's task fills
/// it, any core starts a sound.
struct Out {
    mixer: Mixer,
    /// The output is up.
    up: bool,
    /// Frames the IDMA has read, and the ring filled to (counted from its start).
    played: u64,
    written: u64,
    /// Where the IDMA was, last looked at.
    position: u32,
    /// The speaker muted (idle, or volume 0).
    muted: bool,
    /// Where the ring went silent (nothing mixed since).
    idle_from: Option<u64>,
}

static OUT: Mutex<CriticalSectionRawMutex, RefCell<Out>> = Mutex::new(RefCell::new(Out {
    mixer: Mixer::new(),
    up: false,
    played: 0,
    written: 0,
    position: 0,
    muted: true,
    idle_from: None,
}));
/// The volume asked for (the codec's once it is up).
static VOLUME: AtomicU8 = AtomicU8::new(0);

fn volume(v: u8) -> DigitalVolume {
    let db = VOL_MIN_DB + (i32::from(v.min(100)) * -VOL_MIN_DB + 50) / 100;
    DigitalVolume::from_half_db((db * 2) as i16)
}

impl Out {
    /// Where the IDMA reads now, counted from the start (a wrap missed
    /// while CPU0 slept is lost: the ring is silent then).
    fn advance(&mut self) -> u64 {
        let position = I2S0.idma_position() % N as u32;
        self.played += (u64::from(position) + N - u64::from(self.position)) % N;
        self.position = position;
        // (behind: what was written has been played already)
        self.written = self.written.max(self.played);
        self.played
    }

    /// The ring filled to [`AHEAD`] past where the IDMA reads.
    fn fill(&mut self) {
        let played = self.advance();
        let mut buf = [0u32; PIECE];
        while self.written < played + AHEAD {
            let n = ((played + AHEAD - self.written) as usize).min(PIECE);
            if self.mixer.is_empty() {
                self.idle_from.get_or_insert(self.written);
            }
            self.mixer.mix(&mut buf[..n]);
            for (i, &f) in buf[..n].iter().enumerate() {
                RING.write(((self.written + i as u64) % N) as u32, f);
            }
            self.written += n as u64;
        }
        match self.idle_from {
            Some(from) if played >= from + IDLE_FRAMES => self.mute(true),
            _ => {}
        }
    }

    /// The speaker muted or not (`on` false: only if the volume isn't 0).
    fn mute(&mut self, on: bool) {
        let on = on || VOLUME.load(Ordering::Relaxed) == 0;
        if self.up && self.muted != on {
            let _ = Wm5102::new().set_mute(Output::Speaker, on);
            self.muted = on;
        }
    }

    /// A sound plays: the speaker on.
    fn busy(&mut self) {
        self.idle_from = None;
        self.mute(false);
    }
}

/// `r`'s error said, as `None`.
fn step<T, E: Debug>(what: &str, r: Result<T, E>) -> Option<T> {
    r.inspect_err(|e| say!("audio: {what} ERROR {e:?}")).ok()
}

/// CPU0: the output brought up at `v`, then the ring kept filled.
#[embassy_executor::task]
pub async fn task(v: u8) {
    VOLUME.store(v, Ordering::Relaxed);
    let begin = Instant::now();
    let Some(how) = bring_up().await else {
        return;
    };
    say!("audio: WM5102 and ES325 on I2S0, 48 kHz, volume {v}, the speaker, up in {} ms ({how})", begin.elapsed().as_millis());
    let timer = LocalTimer::new(0);
    irq::register(timer.irq(), on_tick);
    timer.start_periodic(REFILL);
}

/// CPU0's MCT local timer, every [`REFILL`]: the ring filled again.
fn on_tick(_id: u16) {
    LocalTimer::new(0).clear_interrupt();
    OUT.lock(|o| o.borrow_mut().fill());
}

/// The codec, the ES325, I2S0 and its IDMA, the speaker on: what took
/// how long, or `None` (and why said).
async fn bring_up() -> Option<String> {
    let Some(firmware) = storage::read(storage::SYSTEM_DIR, ES325_FILE, ES325_MAX).wait() else {
        say!("audio: no {}/{ES325_FILE} on USERDATA (Android's es325_fw.bin): no sound", storage::SYSTEM_DIR);
        return None;
    };
    let codec = Wm5102::new();
    step("codec power", codec.power_up())?;
    step("codec boot", codec.boot())?;
    wm5102::enable_mclk(true);
    step("codec SYSCLK", codec.start_sysclk(RATE))?;
    step("codec AIF1", codec.set_aif1(RATE, 16))?;
    step("codec clocks", codec.force_aif1_clocks(true))?;
    // the ES325's firmware, a piece at a time (each ~22 ms of I2C)
    let es = Es325::new();
    step("ES325 supply", es.init())?;
    let t = Instant::now();
    let mut booted = false;
    for attempt in 1..=BOOT_TRIES {
        if step("ES325 boot", es.begin_boot()).is_none() {
            continue;
        }
        let mut ok = true;
        for chunk in firmware.chunks(es325::FIRMWARE_CHUNK) {
            if step("ES325 firmware", es.load(chunk)).is_none() {
                ok = false;
                break;
            }
            Timer::after(Duration::from_millis(1)).await;
        }
        if ok && step("ES325 sync", es.finish_boot()).is_some() {
            booted = true;
            break;
        }
        say!("audio: ES325 attempt {attempt} failed");
    }
    if !booted {
        return None;
    }
    let es_ms = t.elapsed().as_millis();
    step("ES325 passthrough", es.set_passthrough())?;
    drop(firmware);
    // the audio subsystem, I2S0 a slave, the IDMA on a silent ring
    if !audss::power().is_on() {
        step("audio power", audss::set_power(true))?;
    }
    audss::set_clocks();
    audss::release_pads();
    I2S0.init_slave_tx();
    for n in 0..RING.frames() {
        RING.write(n, 0);
    }
    I2S0.start_idma(&RING, PERIOD_FRAMES);
    // the speaker on (the headphones off): AIF1's two channels at -6 dB each
    let v = VOLUME.load(Ordering::Relaxed);
    step("headphones off", codec.set_output(Output::Headphones, false, volume(v)))?;
    step("speaker route", codec.route_aif1(Output::Speaker, -6))?;
    step("speaker on", codec.set_output(Output::Speaker, true, volume(v)))?;
    // (muted until a sound plays)
    let _ = codec.set_mute(Output::Speaker, true);
    OUT.lock(|o| {
        let o = &mut *o.borrow_mut();
        o.position = I2S0.idma_position() % N as u32;
        (o.played, o.written) = (0, 0);
        o.up = true;
        o.fill();
    });
    Some(alloc::format!("the ES325's firmware {es_ms} ms"))
}

/// Starts `pcm` for process `pid` (any core): its id, 0 if there is no
/// output.
pub fn play(pid: u32, pcm: &Arc<Pcm>, volume: f32, looping: bool) -> u32 {
    OUT.lock(|o| {
        let o = &mut *o.borrow_mut();
        if !o.up {
            return 0;
        }
        let id = o.mixer.play(pid, pcm.clone(), volume, looping);
        // into what the ring holds ahead of the IDMA, now
        let start = o.advance() + LEAD;
        if start < o.written {
            let mut frames = vec![0u32; (o.written - start) as usize];
            for (i, f) in frames.iter_mut().enumerate() {
                *f = RING.read(((start + i as u64) % N) as u32);
            }
            o.mixer.add(id, &mut frames);
            for (i, &f) in frames.iter().enumerate() {
                RING.write(((start + i as u64) % N) as u32, f);
            }
        }
        o.busy();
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

/// Before standby: every sound stopped, the ring silent (the IDMA goes on
/// playing it while CPU0 sleeps).
pub fn silence() {
    OUT.lock(|o| {
        let o = &mut *o.borrow_mut();
        o.mixer.stop_all();
        if o.up {
            for n in 0..RING.frames() {
                RING.write(n, 0);
            }
        }
        o.mute(true);
    });
}

/// CPU0 (`settings::service`): the speaker at volume `v` (0 to 100).
pub fn set_volume(v: u8) {
    let v = v.min(100);
    VOLUME.store(v, Ordering::Relaxed);
    OUT.lock(|o| {
        let o = &mut *o.borrow_mut();
        if !o.up {
            return;
        }
        let _ = Wm5102::new().set_volume(Output::Speaker, volume(v));
        let idle = o.mixer.is_empty();
        o.mute(idle);
    });
}
