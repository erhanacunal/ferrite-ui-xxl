//! The touch screen (CPU0): the Atmel mXT1664S on I2C5, its touches as
//! messages to the window under the finger where it went down, in that
//! window's coordinates (the window manager's hit test, `display::touch`).
//!
//! [`task`] sleeps on the CHG line's interrupt (low while the controller
//! holds messages) and reads each message with an async I2C transfer; it
//! looks every [`BACKSTOP_MS`] even without one (as ferrite-ui-xl's: a
//! missed interrupt would leave the messages waiting, a lift lost with
//! them). Each touch carries the time it was read (`Input.Time`). A T9
//! touch is scaled from the controller's ranges to the panel (as
//! ferrite-ui-xl does: a capacitive panel needs no calibration) and sent as
//! `what` -2 (a finger down), -3 (it moved) or -4 (it lifted), `arg` =
//! x | y << 12 | finger << 24 (`Ferrite.Input` takes it apart).

use alloc::format;
use alloc::string::String;
use core::sync::atomic::{AtomicU32, Ordering};

use embassy_futures::select::{Either, select};
use embassy_time::{Duration, Instant, Timer};
use exynos_4412_rs::drivers::gpio::Pull;
use exynos_4412_rs::drivers::i2c::{Bus, I2c};
use exynos_4412_rs::drivers::max77686::Max77686;
use exynos_4412_rs::drivers::mxt::{self, Message, Mxt};
use exynos_4412_rs::drivers::timer::Mct;
use exynos_4412_rs::embassy::eint::EintInput;

use crate::display::{self, PANEL};
use crate::out::say;
use crate::procs;

/// T9's touch ids (the low 4 bits of a report id).
const FINGERS: usize = 16;

/// The controller is looked at this often even without a CHG interrupt:
/// a missed one costs at most this much.
const BACKSTOP_MS: u64 = 20;

/// For `/api/status`: messages read, I2C errors, waits ended by the
/// interrupt / by the backstop, backstop looks that found messages (the
/// interrupt missed them), touches no window took.
static MESSAGES: AtomicU32 = AtomicU32::new(0);
static ERRORS: AtomicU32 = AtomicU32::new(0);
static WAKES_IRQ: AtomicU32 = AtomicU32::new(0);
static WAKES_TIMER: AtomicU32 = AtomicU32::new(0);
static TIMER_FOUND: AtomicU32 = AtomicU32::new(0);
static UNSENT: AtomicU32 = AtomicU32::new(0);

/// The counters above as JSON.
pub fn stats_json() -> String {
    let n = |a: &AtomicU32| a.load(Ordering::Relaxed);
    format!(
        "{{\"messages\": {}, \"errors\": {}, \"irq\": {}, \"backstop\": {}, \"backstop_found\": {}, \"unsent\": {}}}",
        n(&MESSAGES),
        n(&ERRORS),
        n(&WAKES_IRQ),
        n(&WAKES_TIMER),
        n(&TIMER_FOUND),
        n(&UNSENT)
    )
}

pub struct Touch {
    mxt: Mxt,
    chg: EintInput,
    x_range: u16,
    y_range: u16,
}

/// The controller powered, awake, its ranges read; CHG's interrupt on
/// this core (CPU0).
pub fn init(pmic: Max77686, mct: Mct) -> Result<Touch, String> {
    let e = |e: mxt::Error| format!("{e:?}");
    mxt::power_up(pmic, mct).map_err(e)?;
    let mxt = Mxt::open(I2c::new(Bus::I2c5)).map_err(e)?;
    mxt.wake().map_err(e)?;
    let cfg = mxt.touch_config().map_err(e)?;
    let chg = EintInput::new(mxt::CHG, Pull::None).ok_or("CHG: not a GPX pin")?;
    say!("touch: mXT, ranges {} x {}", cfg.x_range, cfg.y_range);
    Ok(Touch {
        mxt,
        chg,
        x_range: cfg.x_range,
        y_range: cfg.y_range,
    })
}

fn scale(v: u16, range: u16, size: usize) -> u32 {
    ((v as u32 * (size as u32 - 1)) / range.max(1) as u32).min(size as u32 - 1)
}

#[embassy_executor::task]
pub async fn task(t: Touch) {
    let mut down = [false; FINGERS];
    // the last wait ended on the backstop (nothing found since)
    let mut by_timer = false;
    loop {
        let read = t.mxt.read_message_async().await;
        if by_timer && matches!(read, Ok(Some(_))) {
            TIMER_FOUND.fetch_add(1, Ordering::Relaxed);
        }
        by_timer = false;
        let touch = match read {
            Ok(Some(Message::Touch(touch))) => {
                MESSAGES.fetch_add(1, Ordering::Relaxed);
                touch
            }
            Ok(Some(_)) => {
                MESSAGES.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            Ok(None) => {
                let backstop = Timer::after(Duration::from_millis(BACKSTOP_MS));
                match select(t.chg.wait_low(), backstop).await {
                    Either::First(()) => WAKES_IRQ.fetch_add(1, Ordering::Relaxed),
                    Either::Second(()) => {
                        by_timer = true;
                        WAKES_TIMER.fetch_add(1, Ordering::Relaxed)
                    }
                };
                continue;
            }
            Err(e) => {
                let errors = ERRORS.fetch_add(1, Ordering::Relaxed) + 1;
                if errors.is_power_of_two() {
                    say!("touch: {e:?} ({errors} errors)");
                }
                Timer::after(Duration::from_millis(10)).await;
                continue;
            }
        };
        let at = Instant::now().as_micros();
        let id = usize::from(touch.id);
        if id >= FINGERS {
            continue;
        }
        let what = match (touch.down(), down[id]) {
            (true, true) => -3,
            (true, false) => -2,
            (false, true) => -4,
            (false, false) => continue,
        };
        down[id] = touch.down();
        let x = scale(touch.x, t.x_range, PANEL.width);
        let y = scale(touch.y, t.y_range, PANEL.height);
        // no window there, or its queue full: the touch is lost
        if send(what, (x | y << 12 | (id as u32) << 24) as i32, at).is_err() {
            UNSENT.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// A touch (`what` -2 down, -3 moved, -4 lifted; `arg` = x | y << 12 |
/// finger << 24, on the screen; `at` when, µs) to the window it is on, in
/// that window's coordinates: the pid it went to. Also `POST /api/send`'s
/// touches without a pid.
pub fn send(what: i32, arg: i32, at: u64) -> Result<u32, &'static str> {
    let (x, y, finger) = (arg & 0xfff, arg >> 12 & 0xfff, (arg >> 24) as usize & 0xf);
    let (pid, x, y) = display::touch(what, x, y, finger).ok_or("no window there, or the recent apps took it")?;
    // (a finger off its window's side: at its edge)
    let (x, y) = (x.clamp(0, 0xfff), y.clamp(0, 0xfff));
    let msg = procs::Msg {
        what,
        arg: x | y << 12 | (finger as i32) << 24,
        text: None,
        at,
    };
    procs::send(Some(pid), msg)
}
