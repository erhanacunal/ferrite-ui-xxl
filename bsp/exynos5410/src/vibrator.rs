//! The vibration motor (`Ferrite.Vibrator`, a long press's buzz): the
//! MAX77803's haptic driver on PWM timer 0 (the HAL's `drivers::vibrator`),
//! at Android's strength. CPU0's [`task`] runs it; [`vibrate`] (any core)
//! asks for a buzz, which replaces one going on.

use core::sync::atomic::{AtomicBool, Ordering};

use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, with_timeout};
use exynos_5410_rs::drivers::vibrator::Vibrator;

use crate::out::say;

/// The buzz asked for, ms (0: stop).
static ASK: Signal<CriticalSectionRawMutex, u32> = Signal::new();
/// The motor came up.
static PRESENT: AtomicBool = AtomicBool::new(false);

/// Whether there is a motor (once [`task`] has set it up).
pub fn present() -> bool {
    PRESENT.load(Ordering::Acquire)
}

/// The motor on for `ms` milliseconds (any core; 0 stops it).
pub fn vibrate(ms: u32) {
    if present() {
        ASK.signal(ms);
    }
}

#[embassy_executor::task]
pub async fn task() {
    let mut motor = Vibrator::new();
    if let Err(e) = motor.init() {
        say!("vibrator: ERROR {e:?}");
        return;
    }
    PRESENT.store(true, Ordering::Release);
    let mut next: Option<u32> = None;
    loop {
        let ms = match next.take() {
            Some(ms) => ms,
            None => ASK.wait().await,
        };
        if ms == 0 {
            let _ = motor.off();
            continue;
        }
        if !motor.is_running()
            && let Err(e) = motor.on()
        {
            say!("vibrator: ERROR {e:?}");
            continue;
        }
        // until it is time, or another buzz (or a stop) is asked for
        match with_timeout(Duration::from_millis(u64::from(ms)), ASK.wait()).await {
            Ok(again) => next = Some(again),
            Err(_) => {
                let _ = motor.off();
            }
        }
    }
}
