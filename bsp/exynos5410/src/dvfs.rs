//! The A15s' and the GPU's clocks by how busy they are (Android's
//! `interactive` cpufreq governor and the SGX driver's `sec_dvfs`), each at
//! this chip's voltage for its rate, never above SBOOT's (the HAL's
//! `cpufreq`, `g3dfreq`).
//!
//! The CPUs: [`task`] on CPU0 looks every [`CPU_SAMPLE_US`] at the busiest
//! core's share of the time awake (the HAL's `load`: the time in `wfe` /
//! `wfi` is asleep), and asks for the rate that would make it
//! [`CPU_TARGET`] busy; past [`CPU_HISPEED`] the fastest at once. It goes
//! down only once the last [`CPU_HOLD`] samples all asked for less. A touch
//! ([`touched`]) holds the fastest for [`BOOST_US`] (Android's input boost)
//! and wakes it at once. The thermal governor's trips are the ceiling
//! (`thermal::Governor::demand`).
//!
//! The GPU: after each GPU frame (the SGX's frames are waited for: the GPU is
//! idle then), [`gpu_ran`] adds its time; every [`GPU_SAMPLE_US`] its share
//! of the time decides: over [`GPU_UP`] a rate up (over [`GPU_HISPEED`] the
//! fastest), under [`GPU_DOWN`] as the next slower rate would see it, one
//! down. After a pause (no frame for [`GPU_SAMPLE_US`] x 4) the first frame
//! starts it at the slowest, or at the fastest while a touch boosts.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use embassy_futures::select::select;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer};
use exynos_5410_rs::asv::Asv;
use exynos_5410_rs::soc::CPU_COUNT;
use exynos_5410_rs::thermal::{self, Governor};
use exynos_5410_rs::{cpufreq, g3dfreq, load};

use crate::out::say;

/// How often the CPUs' load is looked at, in µs.
const CPU_SAMPLE_US: u64 = 20_000;
/// The share of the time busy the rate is chosen for.
const CPU_TARGET: f32 = 0.75;
/// From this share busy, the fastest rate at once.
const CPU_HISPEED: f32 = 0.9;
/// Samples that must all ask for less before the rate goes down.
const CPU_HOLD: usize = 4;
/// The slowest rate it goes to, in MHz (below it this chip's voltage is
/// the same).
const CPU_FLOOR_MHZ: u32 = 600;
/// How long a touch holds the fastest rates, in µs.
const BOOST_US: u64 = 200_000;

/// How long the GPU's load is summed before it decides, in µs.
const GPU_SAMPLE_US: u64 = 50_000;
/// Over this share busy, a rate up.
const GPU_UP: f32 = 0.5;
/// Over this share busy, the fastest at once.
const GPU_HISPEED: f32 = 0.8;
/// Under this share busy (as the next slower rate would be), a rate down.
const GPU_DOWN: f32 = 0.35;

/// When the touch boost ends, in µs of `Instant`.
static BOOST_UNTIL: AtomicU64 = AtomicU64::new(0);
/// A touch while not boosted: [`task`] looks at once.
static TOUCH: Signal<CriticalSectionRawMutex, ()> = Signal::new();
/// Whether the GPU's rates change ([`init`] set them up).
static GPU_ON: AtomicBool = AtomicBool::new(false);
/// The microseconds spent at each CPU rate (`cpufreq::LEVELS`' order) and
/// each GPU rate (`sgx::RATES`'), since the last [`report`].
static CPU_AT: [AtomicU32; cpufreq::LEVELS.len()] = [const { AtomicU32::new(0) }; cpufreq::LEVELS.len()];
static GPU_AT: [AtomicU32; 6] = [const { AtomicU32::new(0) }; 6];

/// The GPU's voltage for each rate from this chip's fuses (its rate now
/// kept, its voltage lowered to the chip's).
pub fn init(asv: &Asv) {
    match g3dfreq::init(asv) {
        Ok(s) => {
            GPU_ON.store(true, Ordering::Relaxed);
            say!(
                "dvfs: GPU {} MHz at {} mV (SBOOT's {} mV), rates {:?}",
                g3dfreq::mhz(),
                s.now_uv / 1000,
                s.boot_uv / 1000,
                g3dfreq::allowed().collect::<alloc::vec::Vec<_>>()
            );
        }
        Err(e) => say!("dvfs: GPU rate fixed: {e:?}"),
    }
}

/// A touch or a key: the fastest rates for a while.
pub fn touched() {
    let now = Instant::now().as_micros();
    let was = BOOST_UNTIL.swap(now + BOOST_US, Ordering::Relaxed);
    if was <= now {
        TOUCH.signal(());
    }
}

fn boosted() -> bool {
    Instant::now().as_micros() < BOOST_UNTIL.load(Ordering::Relaxed)
}

/// CPU0: the A15s' rate by load and temperature.
#[embassy_executor::task]
pub async fn task() {
    let Some(mut governor) = Governor::new(&thermal::KERNEL_TRIPS) else {
        say!("dvfs: no CPU governor");
        return;
    };
    let mut last_asleep = [0u32; CPU_COUNT];
    for (c, a) in last_asleep.iter_mut().enumerate() {
        *a = load::asleep(c);
    }
    let mut last = Instant::now().as_micros();
    // the rates the last samples asked for (newest last)
    let mut asked = [u32::MAX; CPU_HOLD];
    let mut report_at = last;
    // each core's time awake since the last report, in µs, and its sleeps then
    let mut awake = [0u64; CPU_COUNT];
    let mut sleeps_at: [u32; CPU_COUNT] = core::array::from_fn(load::sleeps);
    loop {
        select(Timer::after(Duration::from_micros(CPU_SAMPLE_US)), TOUCH.wait()).await;
        if let Some(r) = governor.poll()
            && (r.changed && r.trip.is_some() || r.error.is_some())
        {
            say!("thermal: {:?} °C, at most {} MHz{}", r.celsius, governor.limit_mhz(), r.error.map_or(alloc::string::String::new(), |e| alloc::format!(", {e:?}")));
        }
        let now = Instant::now().as_micros();
        let elapsed = (now - last).max(1);
        last = now;
        // the busiest core's share awake
        let mut busy: f32 = 0.0;
        for (c, a) in last_asleep.iter_mut().enumerate() {
            let asleep = load::asleep(c);
            let slept = asleep.wrapping_sub(*a) / load::COUNTS_PER_US;
            *a = asleep;
            awake[c] += elapsed.saturating_sub(u64::from(slept));
            busy = busy.max(1.0 - (slept as f32 / elapsed as f32).min(1.0));
        }
        let cur = governor.mhz();
        if let Some(i) = cpufreq::LEVELS.iter().position(|l| l.mhz == cur) {
            CPU_AT[i].fetch_add(elapsed as u32, Ordering::Relaxed);
        }
        let want = if boosted() || busy >= CPU_HISPEED {
            u32::MAX
        } else {
            let mhz = (cur as f32 * busy / CPU_TARGET) as u32;
            // the slowest rate at or above it
            cpufreq::allowed()
                .filter(|l| l.mhz >= mhz.max(CPU_FLOOR_MHZ))
                .last()
                .map_or(u32::MAX, |l| l.mhz)
        };
        asked.rotate_left(1);
        asked[CPU_HOLD - 1] = want;
        // up at once; down to the fastest the last samples asked for
        let target = if want >= cur { want } else { asked.iter().copied().max().unwrap_or(want) };
        let target = target.min(governor.limit_mhz());
        if target != cur {
            let r = governor.demand(target);
            if let Some(e) = r.error {
                say!("dvfs: CPU {target} MHz: {e:?}");
            }
        }
        if now - report_at >= 10_000_000 {
            let sleeps_now: [u32; CPU_COUNT] = core::array::from_fn(load::sleeps);
            let woke: [u32; CPU_COUNT] = core::array::from_fn(|c| sleeps_now[c].wrapping_sub(sleeps_at[c]));
            report(&awake, &woke, now - report_at);
            report_at = now;
            awake = [0; CPU_COUNT];
            sleeps_at = sleeps_now;
        }
    }
}

/// What the GPU's rate decides from: its time busy since `since`.
struct Gpu {
    since: u64,
    busy_us: u64,
    last_frame: u64,
}

static GPU: exynos_5410_rs::smp::SpinLock<Gpu> =
    exynos_5410_rs::smp::SpinLock::new(Gpu { since: 0, busy_us: 0, last_frame: 0 });

/// A GPU frame done, `us` of the GPU's time; the GPU idle now (CPU0, the
/// player's).
pub fn gpu_ran(us: u64) {
    if !GPU_ON.load(Ordering::Relaxed) {
        return;
    }
    let now = Instant::now().as_micros();
    let mut g = GPU.lock();
    let cur = g3dfreq::mhz();
    let rates: rates::Rates = rates::Rates::new();
    let slowest = rates.slowest();
    let fastest = rates.fastest();
    if now - g.last_frame > 4 * GPU_SAMPLE_US {
        // after a pause: the counts start again, at the slowest (the
        // fastest while a touch boosts)
        let start = if boosted() { fastest } else { slowest };
        count_gpu(cur, now.saturating_sub(g.since).min(now - g.last_frame));
        g.since = now;
        g.busy_us = us;
        g.last_frame = now;
        drop(g);
        set_gpu(cur, start);
        return;
    }
    g.last_frame = now;
    g.busy_us += us;
    let elapsed = now - g.since;
    if elapsed < GPU_SAMPLE_US {
        return;
    }
    let busy = g.busy_us as f32 / elapsed as f32;
    g.since = now;
    g.busy_us = 0;
    drop(g);
    count_gpu(cur, elapsed);
    let target = if busy >= GPU_HISPEED || (boosted() && busy >= GPU_UP) {
        fastest
    } else if busy >= GPU_UP {
        rates.above(cur)
    } else {
        let lower = rates.below(cur);
        if busy * cur as f32 / lower as f32 <= GPU_DOWN { lower } else { cur }
    };
    set_gpu(cur, target);
}

fn set_gpu(cur: u32, target: u32) {
    if target != cur
        && let Err(e) = g3dfreq::set_mhz(target)
    {
        say!("dvfs: GPU {target} MHz: {e:?}");
        GPU_ON.store(false, Ordering::Relaxed);
    }
}

fn count_gpu(mhz: u32, us: u64) {
    if let Some(i) = exynos_5410_rs::drivers::sgx::RATES.iter().position(|r| r.0 == mhz) {
        GPU_AT[i].fetch_add(us as u32, Ordering::Relaxed);
    }
}

/// The GPU's allowed rates.
mod rates {
    use exynos_5410_rs::g3dfreq;

    pub struct Rates {
        mhz: [u32; 6],
        n: usize,
    }

    impl Rates {
        /// The allowed ones, fastest first.
        pub fn new() -> Self {
            let mut r = Self { mhz: [0; 6], n: 0 };
            for m in g3dfreq::allowed() {
                if r.n < r.mhz.len() {
                    r.mhz[r.n] = m;
                    r.n += 1;
                }
            }
            r
        }

        pub fn fastest(&self) -> u32 {
            self.mhz[0]
        }

        /// The slowest of them we use (not the 89 MHz one).
        pub fn slowest(&self) -> u32 {
            self.mhz[..self.n].iter().copied().filter(|&m| m >= 177).min().unwrap_or(self.mhz[0])
        }

        /// The next faster than `mhz` (or the fastest).
        pub fn above(&self, mhz: u32) -> u32 {
            self.mhz[..self.n].iter().copied().filter(|&m| m > mhz).min().unwrap_or(self.mhz[0])
        }

        /// The next slower than `mhz`, down to [`slowest`](Self::slowest).
        pub fn below(&self, mhz: u32) -> u32 {
            let slowest = self.slowest();
            self.mhz[..self.n].iter().copied().filter(|&m| m < mhz && m >= slowest).max().unwrap_or(mhz)
        }
    }
}

/// The share of the time at each rate since the last report, and each
/// core's share awake (`awake` µs of `span`) and its wake-ups a second, said.
fn report(awake: &[u64; CPU_COUNT], woke: &[u32; CPU_COUNT], span: u64) {
    let share = |at: &[AtomicU32], mhz: &dyn Fn(usize) -> u32| {
        let us: alloc::vec::Vec<u32> = at.iter().map(|a| a.swap(0, Ordering::Relaxed)).collect();
        let total: u64 = us.iter().map(|&u| u64::from(u)).sum::<u64>().max(1);
        us.iter()
            .enumerate()
            .filter(|&(_, &u)| u > 0)
            .map(|(i, &u)| alloc::format!("{} {}%", mhz(i), u64::from(u) * 100 / total))
            .collect::<alloc::vec::Vec<_>>()
            .join(", ")
    };
    let floor = cpufreq::LEVELS.iter().position(|l| l.mhz == CPU_FLOOR_MHZ);
    let above_floor = CPU_AT.iter().enumerate().any(|(i, a)| Some(i) != floor && a.load(Ordering::Relaxed) > 0);
    if GPU_AT.iter().all(|a| a.load(Ordering::Relaxed) == 0) && !above_floor {
        // (nothing drawn, the CPUs at their slowest: nothing to tell)
        CPU_AT.iter().for_each(|a| a.store(0, Ordering::Relaxed));
        return;
    }
    let cpu = share(&CPU_AT, &|i| cpufreq::LEVELS[i].mhz);
    let gpu = share(&GPU_AT, &|i| exynos_5410_rs::drivers::sgx::RATES[i].0);
    let cores = awake.iter().map(|&a| alloc::format!("{}%", a * 100 / span.max(1))).collect::<alloc::vec::Vec<_>>().join(" ");
    let rate = woke.iter().map(|&w| alloc::format!("{}", u64::from(w) * 1_000_000 / span.max(1))).collect::<alloc::vec::Vec<_>>().join(" ");
    say!("dvfs: CPU {cpu}; GPU {gpu}; awake {cores}; wakes/s {rate}");
}
