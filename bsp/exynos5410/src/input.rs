//! The touch screen and the keys (CPU0), by the HAL's `input::Input` (its
//! interrupt handlers flag what came and signal [`task`], which reads it;
//! at the latest every [`BACKSTOP`]).
//!
//! A finger on the Synaptics screen goes as the tablet's do
//! (`bsp/exynos4412/src/touch.rs`): to the window under it where it went
//! down, in that window's coordinates (`display::touch`), as `what` -2 (a
//! finger down), -3 (it moved) or -4 (it lifted), `arg` = x | y << 12 |
//! finger << 24. The keys under the screen are Android's: home brings the
//! launcher in front, menu the recent apps (again: back), back leaves the
//! recent apps for the app that was in front, else is Android's back key
//! to the app in front (`Window.Back`: a dialog canceled, the keyboard
//! hidden, else the launcher). The power and volume keys are `buttons`'
//! (their pins read).
//!
//! The `Input` is kept here ([`with`]): standby turns its sources off and
//! on again.

use core::sync::atomic::{AtomicU32, Ordering};

use embassy_futures::select::select;
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, Instant, Timer};
use exynos_5410_rs::input::{Button, Config, EventKind, Input, Phase, SourceState};

use crate::hal::SpinLock;
use crate::out::say;
use crate::screen::{HEIGHT, WIDTH};
use crate::{display, procs};

/// The longest between looks at what the interrupts flagged, without a
/// signal (none should be missed: a look costs little).
const BACKSTOP: Duration = Duration::from_millis(250);

/// A handler flagged something (the HAL's `input::set_notify`, IRQ mode).
static FLAGGED: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// Touches that went nowhere (no window there, or its queue full).
pub static UNSENT: AtomicU32 = AtomicU32::new(0);

/// The input's sources and queue (CPU0's).
static INPUT: SpinLock<Option<Input>> = SpinLock::new(None);

/// `f` with the input, if it is up (CPU0).
pub fn with<R>(f: impl FnOnce(Option<&mut Input>) -> R) -> R {
    f(INPUT.lock().as_mut())
}

/// The touch screen, the touch keys and the keys up (not the console: the
/// keys task reads it), kept for [`task`]. Between `irq::init` and
/// `irq::enable`.
pub fn init() {
    exynos_5410_rs::input::set_notify(|| {
        FLAGGED.signal(());
        crate::buttons::EDGE.signal(());
    });
    let input = Input::start(Config { console: false, ..Config::default() });
    let s = input.started();
    for (name, state) in [("touch", s.touch), ("touch keys", s.touch_keys), ("keys", s.buttons)] {
        if let SourceState::Failed(step) = state {
            say!("input: {name} failed: {step}");
        }
    }
    if let Some(f) = input.touch_sensor() {
        say!("input: touch {}x{}, {} fingers", u32::from(f.max_x) + 1, u32::from(f.max_y) + 1, f.fingers);
    }
    *INPUT.lock() = Some(input);
}

#[embassy_executor::task]
pub async fn task() {
    // the sensor's range, scaled to the screen's pixels
    let sensor = with(|i| i.and_then(|i| i.touch_sensor()));
    let (max_x, max_y) = sensor.map_or((WIDTH as u32 - 1, HEIGHT as u32 - 1), |f| {
        (u32::from(f.max_x).max(1), u32::from(f.max_y).max(1))
    });
    let scale = |v: u16, max: u32, size: usize| (u32::from(v) * (size as u32 - 1) / max).min(size as u32 - 1);
    loop {
        while let Some(e) = with(|i| i.and_then(|i| i.poll())) {
            match e.kind {
                EventKind::Touch { slot, phase, x, y } => {
                    let what = match phase {
                        Phase::Down => -2,
                        Phase::Move => -3,
                        Phase::Up => -4,
                    };
                    let (x, y) = (scale(x, max_x, WIDTH), scale(y, max_y, HEIGHT));
                    crate::buttons::touched();
                    if phase != Phase::Up {
                        crate::dvfs::touched();
                    }
                    let arg = (x | y << 12 | u32::from(slot) << 24) as i32;
                    if send(what, arg, Instant::now().as_micros()).is_err() {
                        UNSENT.fetch_add(1, Ordering::Relaxed);
                    }
                }
                EventKind::Button { button, pressed: true } => {
                    crate::buttons::touched();
                    crate::dvfs::touched();
                    key(button);
                }
                _ => {}
            }
        }
        // (a flag raised while the loop above read is signalled: no wait then)
        select(FLAGGED.wait(), Timer::after(BACKSTOP)).await;
    }
}

/// A key pressed.
fn key(button: Button) {
    match button {
        Button::Home => {
            display::home();
        }
        Button::Menu => {
            display::recents();
        }
        Button::Back => {
            let recents = display::WM.lock().recents();
            if display::collapse_panels() {
                // (the status bar's panel closed)
            } else if recents {
                display::recents();
            } else {
                let back = ferrite_wm::keys::BACK;
                let _ = procs::send(None, procs::Msg::new(-1, back, None));
            }
        }
        // (`buttons` reads their pins)
        Button::Power | Button::VolumeUp | Button::VolumeDown => {}
    }
}

/// The last touches, for `GET /api/touches`: none kept here.
pub fn trace_text() -> alloc::string::String {
    alloc::string::String::new()
}

/// What the touches came to, JSON (`GET /api/status`).
pub fn stats_json() -> alloc::string::String {
    alloc::format!("{{\"unsent\": {}}}", UNSENT.load(Ordering::Relaxed))
}

/// A touch (`what` -2 down, -3 moved, -4 lifted; `arg` = x | y << 12 |
/// finger << 24, on the screen; `at` when, µs) to the window it is on, in
/// that window's coordinates: the pid it went to.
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
