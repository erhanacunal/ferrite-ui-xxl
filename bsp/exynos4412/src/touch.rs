//! The touch screen (CPU0): the Atmel mXT1664S on I2C5, its touches as
//! messages to the window under the finger where it went down, in that
//! window's coordinates (the window manager's hit test, `display::touch`).
//!
//! [`task`] sleeps on the CHG line's interrupt (low while the controller
//! holds messages) and reads each message with an async I2C transfer. A T9
//! touch is scaled from the controller's ranges to the panel (as
//! ferrite-ui-xl does: a capacitive panel needs no calibration) and sent as
//! `what` -2 (a finger down), -3 (it moved) or -4 (it lifted), `arg` =
//! x | y << 12 | finger << 24 (`Ferrite.Input` takes it apart).

use alloc::format;
use alloc::string::String;

use embassy_time::{Duration, Timer};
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
    let mut errors = 0u32;
    loop {
        let touch = match t.mxt.read_message_async().await {
            Ok(Some(Message::Touch(touch))) => touch,
            Ok(Some(_)) => continue,
            Ok(None) => {
                t.chg.wait_low().await;
                continue;
            }
            Err(e) => {
                errors += 1;
                if errors.is_power_of_two() {
                    say!("touch: {e:?} ({errors} errors)");
                }
                Timer::after(Duration::from_millis(10)).await;
                continue;
            }
        };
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
        let _ = send(what, (x | y << 12 | (id as u32) << 24) as i32);
    }
}

/// A touch (`what` -2 down, -3 moved, -4 lifted; `arg` = x | y << 12 |
/// finger << 24, on the screen) to the window it is on, in that window's
/// coordinates: the pid it went to. Also `POST /api/send`'s touches
/// without a pid.
pub fn send(what: i32, arg: i32) -> Result<u32, &'static str> {
    let (x, y, finger) = (arg & 0xfff, arg >> 12 & 0xfff, (arg >> 24) as usize & 0xf);
    let (pid, x, y) = display::touch(what, x, y, finger).ok_or("no window there, or the recent apps took it")?;
    // (a finger off its window's side: at its edge)
    let (x, y) = (x.clamp(0, 0xfff), y.clamp(0, 0xfff));
    let msg = procs::Msg {
        what,
        arg: x | y << 12 | (finger as i32) << 24,
        text: None,
    };
    procs::send(Some(pid), msg)
}
