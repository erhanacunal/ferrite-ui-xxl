//! The phone's power and volume keys, read by CPU0's [`task`]: power
//! (GPX2-2), volume up (GPX0-2), volume down (GPX0-3), all active low (the
//! HAL's `gpio::keys`; the input's interrupts set their pins up, their
//! levels are read here), every 10 ms while one is down, else when an
//! edge's interrupt signals [`EDGE`] (`input`), at the latest every
//! [`IDLE`] (the screen's timeout). As the tablet's:
//!
//! - Power, a short press: the screen to sleep, or awake again
//!   (`display::set_asleep`; Android's).
//! - Power held 2 s: off once every key is up; with volume up held, a
//!   restart; with volume down, a restart into download mode. What the
//!   settings hold is saved first. (Power with volume down held some 7 s
//!   more is the PMIC's own reset.)
//! - Volume up / down: the system's volume a step (of 15) up or down, a
//!   beep at it; at the press, then again every 100 ms while held after
//!   400 ms ([`volume`]). Volume up while a USERDATA format waits for the
//!   user's key (`storage::confirm`) confirms it instead.
//!
//! The screen also sleeps after `screen.timeout` seconds (`settings`)
//! without a touch or a key ([`touched`]), unless a charger is plugged in
//! and `screen.stay_awake` is on (Android's "Stay awake" while charging).

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering};

use embassy_futures::select::select;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer};
use exynos_5410_rs::console;
use exynos_5410_rs::drivers::gpio::{Pin, keys};
use exynos_5410_rs::drivers::pmu::{self, BootMode};
use ferrite_audio::Pcm;

use crate::display;
use crate::out::say;
use crate::settings;

const POWER: Pin = keys::POWER;
const VOLUME_UP: Pin = keys::VOLUME_UP;
const VOLUME_DOWN: Pin = keys::VOLUME_DOWN;

const POLL: Duration = Duration::from_millis(10);
/// Every key up: looked at again after this without an edge.
const IDLE: Duration = Duration::from_millis(500);

/// The input's interrupts flagged something, a key's edge perhaps (IRQ
/// mode, `input`'s notify): [`task`] looks at once.
pub static EDGE: Signal<CriticalSectionRawMutex, ()> = Signal::new();
/// Shorter: contact bounce, not a press.
const DEBOUNCE_US: u64 = 30_000;
/// The power key held this long: off (or a restart).
const HOLD_US: u64 = 2_000_000;
/// Every key up this long before that is done (U-Boot could take a key
/// still down for a request of its own; the power key could turn the
/// board on again).
const RELEASE_US: u64 = 100_000;
/// A volume key held: steps again after this, then this often.
const REPEAT_AFTER_US: u64 = 400_000;
const REPEAT_US: u64 = 100_000;

/// The last touch or key (`Instant` µs): the screen's timeout counts from it.
static LAST_INPUT_US: AtomicU64 = AtomicU64::new(0);

/// A touch or a key now (any core): the screen stays on a while longer.
pub fn touched() {
    LAST_INPUT_US.store(Instant::now().as_micros(), Ordering::Relaxed);
}

#[derive(Clone, Copy, Debug)]
enum Action {
    PowerOff,
    Restart,
    Download,
}

/// A key's press: since when it is down, when it last acted.
#[derive(Default)]
struct Key {
    down_since: Option<u64>,
    acted: u64,
}

impl Key {
    /// Whether the key, down now or not, makes a step at `now` (a volume
    /// key's repeat).
    fn repeats(&mut self, down: bool, now: u64) -> bool {
        if !down {
            self.down_since = None;
            return false;
        }
        let since = *self.down_since.get_or_insert(now);
        let held = now - since;
        let due = match self.acted < since {
            // (the first step once it isn't a bounce)
            true => held >= DEBOUNCE_US / 3,
            false => held >= REPEAT_AFTER_US && now - self.acted >= REPEAT_US,
        };
        if due {
            self.acted = now;
        }
        due
    }
}

#[embassy_executor::task]
pub async fn task() {
    touched();
    let (mut up, mut down) = (Key::default(), Key::default());
    let beep = Arc::new(ferrite_audio::tone(1200, 40));
    let mut power_since: Option<u64> = None;
    let mut armed: Option<Action> = None;
    let mut released_since: Option<u64> = None;
    loop {
        let held = armed.is_some() || power_since.is_some() || up.down_since.is_some() || down.down_since.is_some();
        if held {
            Timer::after(POLL).await;
        } else {
            select(EDGE.wait(), Timer::after(IDLE)).await;
        }
        let now = Instant::now().as_micros();
        let (power, plus, minus) = (!POWER.read(), !VOLUME_UP.read(), !VOLUME_DOWN.read());
        if let Some(action) = armed {
            if power || plus || minus {
                released_since = None;
            } else if now - *released_since.get_or_insert(now) >= RELEASE_US {
                act(action);
            }
            continue;
        }
        match (power, power_since) {
            (true, None) => power_since = Some(now),
            (true, Some(since)) if now - since >= HOLD_US => {
                let action = match (plus, minus) {
                    (true, false) => Action::Restart,
                    (false, true) => Action::Download,
                    _ => Action::PowerOff,
                };
                say!("buttons: {action:?}: release the keys");
                armed = Some(action);
                continue;
            }
            (false, Some(since)) => {
                power_since = None;
                if now - since >= DEBOUNCE_US {
                    let sleep = !display::asleep();
                    if !sleep {
                        touched();
                    }
                    display::set_asleep(sleep);
                }
            }
            _ => {}
        }
        // (the volume keys with the power key make a restart instead)
        if power_since.is_none() && !display::asleep() {
            for (key, held, step) in [(&mut up, plus, 1), (&mut down, minus, -1)] {
                if key.repeats(held, now) {
                    touched();
                    // volume up while a format waits for it: the user's yes
                    if step == 1 && crate::storage::confirm_key() {
                        continue;
                    }
                    volume(step, &beep);
                }
            }
        }
        let timeout = u64::from(settings::screen_timeout()) * 1_000_000;
        if timeout != 0
            && !display::asleep()
            && !(settings::stay_awake() && crate::battery::plugged())
            && now.saturating_sub(LAST_INPUT_US.load(Ordering::Relaxed)) >= timeout
        {
            say!("buttons: no touch for {} s: the screen sleeps", timeout / 1_000_000);
            display::set_asleep(true);
        }
    }
}

/// The volume's steps (Android's media volume has 15).
const VOLUME_STEPS: i32 = 15;

/// A volume key's step (+1 up, -1 down): the system's volume one step
/// up or down, a short beep at it (`beep`) (the setting applied and told to every
/// process by `settings::service`).
fn volume(step: i32, beep: &Arc<Pcm>) {
    let now = i32::from(settings::volume());
    let at = ((now * VOLUME_STEPS + 50) / 100 + step).clamp(0, VOLUME_STEPS);
    let v = ((at * 100 + VOLUME_STEPS / 2) / VOLUME_STEPS) as u8;
    if settings::set("volume", &alloc::format!("{v}")) {
        // (at once: the beep at it)
        crate::audio::set_volume(v);
    }
    crate::audio::play(0, beep, 0.5, false);
}

fn act(action: Action) -> ! {
    settings::save_now();
    say!("buttons: {action:?}");
    console::flush();
    let _ = exynos_5410_rs::cpufreq::disable_voltage_scaling();
    match action {
        Action::PowerOff => pmu::power_off(),
        Action::Restart => pmu::restart(BootMode::Normal),
        Action::Download => pmu::restart(BootMode::Download),
    }
}

/// Off now (the power key held in standby), the settings saved first.
pub fn power_off() -> ! {
    act(Action::PowerOff)
}
