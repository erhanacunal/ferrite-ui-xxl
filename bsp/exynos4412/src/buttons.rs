//! The board's three keys, read by CPU0's [`task`] every 10 ms: power
//! (GPX1-3), volume up (GPX3-4), volume down (GPX3-3), all active low
//! (`exynos4412-mehmet.dts:70-87`, as the HAL's `power` has them).
//!
//! - Power, a short press: the screen to sleep, or awake again
//!   (`display::set_asleep`; Android's).
//! - Power held half a second, the screen on: the status bar's power
//!   menu (`display::power_menu`; Android's global actions: Power off,
//!   Restart, asked back by [`ask`]); still held 8 s: off anyway.
//! - Power held 2 s (alone: when there is no status bar): off once
//!   every key is up; with volume up held, a
//!   restart; with volume down, a restart into fastboot (the HAL's
//!   `PowerKeys`, which xl used). What the settings hold is saved first.
//! - Volume up / down: the system's volume a step (of 15) up or down, a
//!   beep at it; at the press, then again every 100 ms while held after
//!   400 ms ([`volume`]).
//!
//! The screen also sleeps after `screen.timeout` seconds (`settings`)
//! without a touch or a key ([`touched`]), unless a charger is plugged in
//! and `screen.stay_awake` is on (Android's "Stay awake" while charging).

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use embassy_time::{Duration, Instant, Timer};
use exynos_4412_rs::console;
use exynos_4412_rs::drivers::gpio::{self, Pin, Pull};
use exynos_4412_rs::drivers::power::{self, BootMode};
use ferrite_audio::Pcm;

use crate::display;
use crate::out::say;
use crate::settings;

const POWER: Pin = gpio::GPX1.pin(3);
const VOLUME_UP: Pin = gpio::GPX3.pin(4);
const VOLUME_DOWN: Pin = gpio::GPX3.pin(3);

const POLL: Duration = Duration::from_millis(10);
/// Shorter: contact bounce, not a press.
const DEBOUNCE_US: u64 = 30_000;
/// The power key held this long: off (or a restart).
const HOLD_US: u64 = 2_000_000;
/// The power key held this long alone, the screen on: the status bar's
/// power menu (Android's global actions) instead.
const MENU_US: u64 = 500_000;
/// Still held this long once the menu showed: off anyway (the menu
/// stuck, say).
const FORCE_US: u64 = 8_000_000;
/// An app's ask ([`ask`]) done this long after it: its note shown.
const ASK_AFTER_US: u64 = 300_000;
/// What an app asked: 0 nothing, 1 off, 2 a restart; when.
static ASK: AtomicU8 = AtomicU8::new(0);
static ASKED_US: AtomicU64 = AtomicU64::new(0);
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

/// The device off (`off`) or restarted, asked by an app (`PowerManager`,
/// the status bar's power menu; any core): CPU0's [`task`] does it a
/// moment later, the settings saved first.
pub fn ask(off: bool) -> bool {
    ASKED_US.store(Instant::now().as_micros(), Ordering::Relaxed);
    ASK.store(if off { 1 } else { 2 }, Ordering::Release);
    true
}

#[derive(Clone, Copy, Debug)]
enum Action {
    PowerOff,
    Restart,
    Fastboot,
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
    for pin in [POWER, VOLUME_UP, VOLUME_DOWN] {
        pin.set_input(Pull::Up);
    }
    touched();
    let (mut up, mut down) = (Key::default(), Key::default());
    let beep = Arc::new(ferrite_audio::tone(1200, 40));
    let mut power_since: Option<u64> = None;
    let mut armed: Option<Action> = None;
    let mut released_since: Option<u64> = None;
    // the power menu shown by this press
    let mut menu = false;
    loop {
        Timer::after(POLL).await;
        let now = Instant::now().as_micros();
        let (power, plus, minus) = (!POWER.read(), !VOLUME_UP.read(), !VOLUME_DOWN.read());
        let asked = ASK.load(Ordering::Acquire);
        if asked != 0 && now.saturating_sub(ASKED_US.load(Ordering::Relaxed)) >= ASK_AFTER_US {
            act(if asked == 1 { Action::PowerOff } else { Action::Restart });
        }
        if let Some(action) = armed {
            if power || plus || minus {
                released_since = None;
            } else if now - *released_since.get_or_insert(now) >= RELEASE_US {
                act(action);
            }
            continue;
        }
        match (power, power_since) {
            (true, None) => {
                power_since = Some(now);
                menu = false;
            }
            (true, Some(since)) if !plus && !minus && !menu && now - since >= MENU_US && !display::asleep() => {
                // (no status bar to show it: off when held on, as before)
                menu = display::power_menu();
                touched();
            }
            (true, Some(since)) if now - since >= if menu { FORCE_US } else { HOLD_US } => {
                let action = match (plus, minus) {
                    (true, false) => Action::Restart,
                    (false, true) => Action::Fastboot,
                    _ => Action::PowerOff,
                };
                say!("buttons: {action:?}: release the keys");
                armed = Some(action);
                continue;
            }
            (false, Some(since)) => {
                power_since = None;
                // (the press that showed the menu doesn't sleep)
                if !core::mem::take(&mut menu) && now - since >= DEBOUNCE_US {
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
    match action {
        Action::PowerOff => power::power_off(),
        Action::Restart => power::restart(BootMode::Normal),
        Action::Fastboot => power::restart(BootMode::Fastboot),
    }
}
