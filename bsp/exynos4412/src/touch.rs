//! The touch screen (CPU0): the Atmel mXT1664S on I2C5, its touches as
//! messages to the window under the finger where it went down, in that
//! window's coordinates (the window manager's hit test, `display::touch`).
//!
//! [`task`] sleeps on the CHG line's interrupt (low while the controller
//! holds messages) and reads each message with an async I2C transfer; it
//! looks every [`BACKSTOP_MS`] even without one (as ferrite-ui-xl's: a
//! missed interrupt would leave the messages waiting, a lift lost with
//! them). Each touch carries the time it was read (`Input.Time`). A lift
//! is held [`LIFT_HOLD_US`] (the controller drops a light finger for a
//! moment mid-stroke: a press then goes on as a move). A T9
//! touch is scaled from the controller's ranges to the panel (as
//! ferrite-ui-xl does: a capacitive panel needs no calibration) and sent as
//! `what` -2 (a finger down), -3 (it moved) or -4 (it lifted), `arg` =
//! x | y << 12 | finger << 24 (`Ferrite.Input` takes it apart).

use alloc::collections::VecDeque;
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
use exynos_4412_rs::smp::SpinLock;

use crate::display;
use crate::screen::PANEL;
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

/// The last touch messages as they came: (µs, id, status, x, y,
/// amplitude), for `GET /api/touches`.
static TRACE: SpinLock<VecDeque<(u64, u8, u8, u16, u16, u8)>> = SpinLock::new(VecDeque::new());
const TRACE_MAX: usize = 1024;

/// The trace, a line a message: ms (from the first), what it was for the
/// finger (down / move / up / a repeat), id, the T9 status bits, x, y in
/// the panel's pixels, amplitude.
pub fn trace_text() -> String {
    let t = TRACE.lock();
    let first = t.front().map_or(0, |e| e.0);
    let mut out = String::from("ms what id status x y amp
");
    let mut down = [false; FINGERS];
    for &(us, id, status, x, y, amp) in t.iter() {
        let d = status & mxt::STATUS_DETECT != 0;
        let i = usize::from(id) % FINGERS;
        let what = match (d, down[i]) {
            (true, true) => "move",
            (true, false) => "down",
            (false, true) => "up",
            (false, false) => "-",
        };
        down[i] = d;
        out += &format!(
            "{:.1} {what} {id} {status:08b} {x} {y} {amp}
",
            (us - first) as f32 / 1000.0
        );
    }
    out
}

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
    let power = mxt.power_config().map_err(e)?;
    say!(
        "touch: mXT, ranges {} x {}, a measurement every {} ms touched ({} idle)",
        cfg.x_range,
        cfg.y_range,
        power.active_ms,
        power.idle_ms
    );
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

/// A lift is held this long: the controller loses a light finger for a
/// moment (a release, then a press again 1-25 ms later, in the middle of a
/// stroke); a press of that finger meanwhile goes on as a move.
const LIFT_HOLD_US: u64 = 30_000;

/// Sends a touch of finger `id` at (`x`, `y`) on the panel, came at `at`.
fn report(what: i32, id: usize, (x, y): (u32, u32), at: u64) {
    // (asleep: only a lift goes, for a finger that was down)
    if (crate::display::asleep() || crate::display::just_woke()) && what != -4 {
        return;
    }
    crate::buttons::touched();
    // no window there, or its queue full: the touch is lost
    if send(what, (x | y << 12 | (id as u32) << 24) as i32, at).is_err() {
        UNSENT.fetch_add(1, Ordering::Relaxed);
    }
}

#[embassy_executor::task]
pub async fn task(t: Touch) {
    // what the apps were told: the finger is down
    let mut down = [false; FINGERS];
    // a lift held back: when it came, where
    let mut lifted: [Option<(u64, (u32, u32))>; FINGERS] = [None; FINGERS];
    // the last wait ended on the backstop (nothing found since)
    let mut by_timer = false;
    loop {
        // lifts held long enough: real ones
        let now = Instant::now().as_micros();
        for id in 0..FINGERS {
            if let Some((at, p)) = lifted[id]
                && now >= at + LIFT_HOLD_US
            {
                lifted[id] = None;
                down[id] = false;
                report(-4, id, p, at);
            }
        }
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
                // till CHG, the backstop, or a held lift's end
                let held = lifted.iter().flatten().map(|l| l.0 + LIFT_HOLD_US).min();
                let mut wait = BACKSTOP_MS * 1000;
                if let Some(end) = held {
                    wait = wait.min(end.saturating_sub(Instant::now().as_micros()).max(1));
                }
                let timer = Timer::after(Duration::from_micros(wait));
                match select(t.chg.wait_low(), timer).await {
                    Either::First(()) => WAKES_IRQ.fetch_add(1, Ordering::Relaxed),
                    Either::Second(()) => {
                        by_timer = held.is_none();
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
        let p = (
            scale(touch.x, t.x_range, PANEL.width),
            scale(touch.y, t.y_range, PANEL.height),
        );
        {
            let mut tr = TRACE.lock();
            if tr.len() >= TRACE_MAX {
                tr.pop_front();
            }
            tr.push_back((at, touch.id, touch.status, p.0 as u16, p.1 as u16, touch.amplitude));
        }
        match (touch.down(), down[id]) {
            // pressed again while its lift is held: it goes on
            (true, true) => {
                lifted[id] = None;
                report(-3, id, p, at);
            }
            (true, false) => {
                down[id] = true;
                report(-2, id, p, at);
            }
            // lifted: held a moment
            (false, true) => {
                if lifted[id].is_none() {
                    lifted[id] = Some((at, p));
                }
            }
            (false, false) => {}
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
        http: None,
        region: None,
        binder: None,
    };
    procs::send(Some(pid), msg)
}
