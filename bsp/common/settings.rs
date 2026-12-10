//! The device's settings (`Ferrite.Settings`, `main`'s `BoardSystem`), both
//! boards':
//! the backlight and who draws the frames, kept in [`FILE`] in
//! `storage::DIR` (`xxl/settings.txt`, `key=value` lines) and applied at
//! boot. An app's change takes effect at once (the backlight by CPU0, in
//! [`service`], the PWM being CPU0's) and is saved a second after the last
//! one (a slider sets many). The WiFi's commands go to `net`. The time:
//! from the network or not, the zone, 12 / 24 hours; setting it (`clock`).
//! The DNS servers: the network's, or ones of the user's (`net.dns`).

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, AtomicU64, Ordering};

use crate::display;
use crate::hal::SpinLock;
use crate::out::say;
use crate::procs;
use crate::storage;

pub const FILE: &str = "settings.txt";

/// The backlight until one is set: 6 %, to spare the battery while
/// developing (the HAL's default is much brighter).
const DEFAULT_BRIGHTNESS: u8 = 6;

/// The backlight, in percent.
static BRIGHTNESS: AtomicU8 = AtomicU8::new(DEFAULT_BRIGHTNESS);
/// A backlight to apply (CPU0's `service`), `NONE`: none.
static WANT: AtomicU8 = AtomicU8::new(NONE);
const NONE: u8 = u8::MAX;
/// The time from the network (`time.auto`), the zone in minutes east of
/// UTC (`time.zone`), 24-hour time (`time.24h`).
pub static TIME_AUTO: AtomicBool = AtomicBool::new(true);
static ZONE: AtomicI32 = AtomicI32::new(0);
static HOUR_24: AtomicBool = AtomicBool::new(true);
/// The status bar shows the battery's level as a number
/// (`battery.percent`).
static BATTERY_PERCENT: AtomicBool = AtomicBool::new(true);

/// The apps' processes start in user mode, each in an address space of its own
/// (`process.isolated`; docs/plan.md, "Processes isolated by the MMU"): the
/// runtime, `userland::spawn_vm`. On where the firmware has user mode (the
/// tablet's); off, the VMs run in the kernel as before (the phone's, until
/// step 9).
pub static ISOLATED: AtomicBool = AtomicBool::new(cfg!(feature = "user"));

/// The apps' loops compiled to ARM (`vm.aot`, docs/aot.md): the runtime asks at its start,
/// so it holds for the processes started from then on. On by default where the apps run
/// in user mode (the runtime compiles; the kernel's VM doesn't).
pub static AOT: AtomicBool = AtomicBool::new(cfg!(feature = "user"));

fn isolated_available() -> bool {
    cfg!(feature = "user")
}

/// The WiFi is on (`wifi.enabled`; Android's Wi-Fi switch): off, the
/// network is left and kept, not joined (`net`'s `wifi_task`; the chip
/// stays up). Off also ends the HTTP API until it is on again.
pub static WIFI_ON: AtomicBool = AtomicBool::new(true);

/// The screen's timeout doesn't apply while charging (`screen.stay_awake`).
static STAY_AWAKE: AtomicBool = AtomicBool::new(true);

/// The volume of every sound (`volume`, 0 to 100; `audio`'s codec).
static VOLUME: AtomicU8 = AtomicU8::new(DEFAULT_VOLUME);
const DEFAULT_VOLUME: u8 = 50;
/// A volume to apply (CPU0's `service`), `NONE`: none.
static WANT_VOLUME: AtomicU8 = AtomicU8::new(NONE);

/// How long the screen stays on without a touch or a key (`screen.timeout`,
/// seconds; 0: always on).
static TIMEOUT: AtomicU32 = AtomicU32::new(DEFAULT_TIMEOUT);
const DEFAULT_TIMEOUT: u32 = 300;

/// The DNS servers chosen (`net.dns`: none, the network's).
static DNS: SpinLock<Vec<[u8; 4]>> = SpinLock::new(Vec::new());
/// At most this many.
const DNS_MAX: usize = 3;

/// Changed since saved; when last (`Instant` µs).
static DIRTY: AtomicBool = AtomicBool::new(false);
static CHANGED_US: AtomicU64 = AtomicU64::new(0);
/// How long after the last change the file is written.
const SAVE_AFTER_US: u64 = 1_000_000;

/// CPU0 at boot, after `storage::init`, before `display::init`: the saved
/// settings (none: the defaults).
pub fn load() {
    let Some(text) = storage::read(storage::DIR, FILE, 4096).wait() else {
        return;
    };
    for line in String::from_utf8_lossy(&text).lines() {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        match k.trim() {
            "brightness" => {
                if let Some(b) = v.trim().parse::<u8>().ok().filter(|b| *b <= 100) {
                    BRIGHTNESS.store(b, Ordering::Relaxed);
                }
            }
            "gpu" => display::GPU.store(v.trim() != "off", Ordering::Relaxed),
            "process.isolated" => ISOLATED.store(isolated_available() && v.trim() != "off", Ordering::Relaxed),
            "vm.aot" => AOT.store(v.trim() == "on", Ordering::Relaxed),
            "time.auto" => TIME_AUTO.store(v.trim() != "off", Ordering::Relaxed),
            "time.24h" => HOUR_24.store(v.trim() != "off", Ordering::Relaxed),
            "battery.percent" => BATTERY_PERCENT.store(v.trim() != "off", Ordering::Relaxed),
            "volume" => {
                if let Some(b) = v.trim().parse::<u8>().ok().filter(|b| *b <= 100) {
                    VOLUME.store(b, Ordering::Relaxed);
                }
            }
            "screen.stay_awake" => STAY_AWAKE.store(v.trim() != "off", Ordering::Relaxed),
            "wifi.enabled" => WIFI_ON.store(v.trim() != "off", Ordering::Relaxed),
            "screen.timeout" => {
                if let Some(t) = v.trim().parse::<u32>().ok().filter(|t| timeout_ok(*t)) {
                    TIMEOUT.store(t, Ordering::Relaxed);
                }
            }
            "time.zone" => {
                if let Some(z) = v.trim().parse::<i32>().ok().filter(|z| zone_ok(*z)) {
                    ZONE.store(z, Ordering::Relaxed);
                }
            }
            "net.dns" => {
                if let Some(list) = dns_list(v.trim()) {
                    *DNS.lock() = list;
                }
            }
            _ => {}
        }
    }
}

/// The backlight (the panel's brightness) as the board's
/// `screen::set_backlight` takes it: 0..=255.
pub fn backlight() -> u8 {
    percent_to_level(BRIGHTNESS.load(Ordering::Relaxed))
}

fn percent_to_level(p: u8) -> u8 {
    ((u16::from(p.min(100)) * 255 + 50) / 100) as u8
}

/// The screen stays on while charging.
pub fn stay_awake() -> bool {
    STAY_AWAKE.load(Ordering::Relaxed)
}

/// The volume, 0 to 100.
pub fn volume() -> u8 {
    VOLUME.load(Ordering::Relaxed)
}

/// The screen's timeout in seconds, 0 for none.
pub fn screen_timeout() -> u32 {
    TIMEOUT.load(Ordering::Relaxed)
}

/// Never, or 10 s to an hour.
fn timeout_ok(t: u32) -> bool {
    t == 0 || (10..=3600).contains(&t)
}

/// UTC-12:00 to UTC+14:00, in quarter hours.
fn zone_ok(minutes: i32) -> bool {
    (-720..=840).contains(&minutes) && minutes % 15 == 0
}

/// "auto" (or nothing): none; else 1 to [`DNS_MAX`] IPv4 addresses
/// between commas or spaces.
fn dns_list(text: &str) -> Option<Vec<[u8; 4]>> {
    if text.is_empty() || text == "auto" {
        return Some(Vec::new());
    }
    let mut list = Vec::new();
    for part in text.split([',', ' ']).filter(|p| !p.is_empty()) {
        let mut ip = [0u8; 4];
        let mut n = 0;
        for byte in part.split('.') {
            if n == 4 || byte.is_empty() || byte.len() > 3 {
                return None;
            }
            ip[n] = byte.parse().ok()?;
            n += 1;
        }
        if n != 4 || ip == [0; 4] || list.len() == DNS_MAX {
            return None;
        }
        list.push(ip);
    }
    Some(list)
}

fn dns_text(list: &[[u8; 4]]) -> String {
    if list.is_empty() {
        return String::from("auto");
    }
    let all: Vec<String> = list
        .iter()
        .map(|[a, b, c, d]| format!("{a}.{b}.{c}.{d}"))
        .collect();
    all.join(", ")
}

/// The DNS servers chosen (none: the network's).
pub fn dns_servers() -> Vec<[u8; 4]> {
    DNS.lock().clone()
}

fn on_off(b: bool) -> String {
    String::from(if b { "on" } else { "off" })
}

/// A switch's value ("on" / "off").
fn switch(value: &str) -> Option<bool> {
    match value {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    }
}

fn gpu_available() -> bool {
    display::GPU_OK.load(Ordering::Relaxed)
}

/// Setting `key`'s value.
pub fn get(key: &str) -> Option<String> {
    Some(match key {
        "brightness" => BRIGHTNESS.load(Ordering::Relaxed).to_string(),
        "gpu" => on_off(gpu_available() && display::GPU.load(Ordering::Relaxed)),
        "gpu.available" => String::from(if gpu_available() { "yes" } else { "no" }),
        "process.isolated" => on_off(ISOLATED.load(Ordering::Relaxed)),
        "process.isolated.available" => String::from(if isolated_available() { "yes" } else { "no" }),
        "vm.aot" => on_off(AOT.load(Ordering::Relaxed)),
        "time.auto" => on_off(TIME_AUTO.load(Ordering::Relaxed)),
        "time.24h" => on_off(HOUR_24.load(Ordering::Relaxed)),
        "battery.percent" => on_off(BATTERY_PERCENT.load(Ordering::Relaxed)),
        "time.zone" => ZONE.load(Ordering::Relaxed).to_string(),
        "screen.timeout" => TIMEOUT.load(Ordering::Relaxed).to_string(),
        "volume" => VOLUME.load(Ordering::Relaxed).to_string(),
        "screen.stay_awake" => on_off(STAY_AWAKE.load(Ordering::Relaxed)),
        "wifi.enabled" => on_off(WIFI_ON.load(Ordering::Relaxed)),
        "net.dns" => dns_text(&DNS.lock()),
        _ => return None,
    })
}

/// Changes setting `key` (any core): whether it took `value`.
pub fn set(key: &str, value: &str) -> bool {
    match key {
        "brightness" => {
            let Some(b) = value.parse::<u8>().ok().filter(|b| *b <= 100) else {
                return false;
            };
            if BRIGHTNESS.swap(b, Ordering::Relaxed) != b {
                WANT.store(b, Ordering::Relaxed);
                changed();
            }
            true
        }
        "process.isolated" => {
            // (the processes started from now on)
            let on = match value {
                "on" if isolated_available() => true,
                "off" => false,
                _ => return false,
            };
            if ISOLATED.swap(on, Ordering::Relaxed) != on {
                changed();
            }
            true
        }
        "vm.aot" => {
            let Some(on) = switch(value) else {
                return false;
            };
            if AOT.swap(on, Ordering::Relaxed) != on {
                changed();
            }
            true
        }
        "gpu" => {
            let on = match value {
                "on" if gpu_available() => true,
                "off" => false,
                _ => return false,
            };
            if display::GPU.swap(on, Ordering::Relaxed) != on {
                display::REDRAW.store(true, Ordering::Relaxed);
                procs::FRAME.signal(());
                changed();
            }
            true
        }
        "time.auto" => {
            let Some(on) = switch(value) else {
                return false;
            };
            if TIME_AUTO.swap(on, Ordering::Relaxed) != on {
                if on {
                    crate::net::sync_time();
                }
                changed();
            }
            true
        }
        "time.24h" => {
            let Some(on) = switch(value) else {
                return false;
            };
            if HOUR_24.swap(on, Ordering::Relaxed) != on {
                changed();
            }
            true
        }
        "battery.percent" => {
            let Some(on) = switch(value) else {
                return false;
            };
            if BATTERY_PERCENT.swap(on, Ordering::Relaxed) != on {
                changed();
            }
            true
        }
        "screen.stay_awake" => {
            let Some(on) = switch(value) else {
                return false;
            };
            if STAY_AWAKE.swap(on, Ordering::Relaxed) != on {
                changed();
            }
            true
        }
        "wifi.enabled" => {
            let Some(on) = switch(value) else {
                return false;
            };
            if WIFI_ON.swap(on, Ordering::Release) != on {
                crate::net::enabled_changed();
                changed();
            }
            true
        }
        "volume" => {
            let Some(b) = value.parse::<u8>().ok().filter(|b| *b <= 100) else {
                return false;
            };
            if VOLUME.swap(b, Ordering::Relaxed) != b {
                WANT_VOLUME.store(b, Ordering::Relaxed);
                changed();
            }
            true
        }
        "screen.timeout" => {
            let Some(t) = value.parse::<u32>().ok().filter(|t| timeout_ok(*t)) else {
                return false;
            };
            if TIMEOUT.swap(t, Ordering::Relaxed) != t {
                changed();
            }
            true
        }
        "time.zone" => {
            let Some(z) = value.parse::<i32>().ok().filter(|z| zone_ok(*z)) else {
                return false;
            };
            if ZONE.swap(z, Ordering::Relaxed) != z {
                changed();
            }
            true
        }
        // "auto", or the servers' addresses
        "net.dns" => match dns_list(value.trim()) {
            Some(list) => {
                let changed_now = *DNS.lock() != list;
                if changed_now {
                    *DNS.lock() = list;
                    changed();
                }
                true
            }
            None => false,
        },
        // the time (UTC seconds since 2000, 2020 to 2099: the RTC's)
        "time" => match value.parse::<i64>() {
            Ok(t) if (631_152_000..3_155_760_000).contains(&t) => {
                crate::clock::set_us(t * 1_000_000, crate::clock::Source::Manual);
                true
            }
            _ => false,
        },
        // the WiFi's commands (`Ferrite.Wifi`): a scan; the network to be
        // on, the name and the password on two lines; none
        "wifi.scan" => crate::net::scan(),
        "wifi.connect" => match value.split_once('\n') {
            Some((ssid, password)) => crate::net::connect(ssid, password),
            None => false,
        },
        "wifi.forget" => crate::net::forget(),
        _ => false,
    }
}

/// What changed and isn't saved yet, saved now (CPU0: before a restart
/// or a power off).
pub fn save_now() {
    if DIRTY.load(Ordering::Acquire) {
        CHANGED_US.store(0, Ordering::Relaxed);
        service();
    }
}

fn changed() {
    CHANGED_US.store(embassy_time::Instant::now().as_micros(), Ordering::Relaxed);
    DIRTY.store(true, Ordering::Release);
}

/// CPU0, often (`keys_task`): a backlight asked for, applied; the file
/// written a while after the last change.
pub fn service() {
    // (asleep: the backlight stays off; the screen wakes to the newest)
    let p = match display::asleep() {
        true => NONE,
        false => WANT.swap(NONE, Ordering::Relaxed),
    };
    if p != NONE {
        crate::screen::set_backlight(percent_to_level(p));
    }
    // the volume, and every process told (the status bar shows it)
    let v = WANT_VOLUME.swap(NONE, Ordering::Relaxed);
    if v != NONE {
        crate::audio::set_volume(v);
        procs::broadcast(procs::VOLUME_CHANGED, i32::from(v), None);
    }
    let now = embassy_time::Instant::now().as_micros();
    if DIRTY.load(Ordering::Acquire)
        && now.saturating_sub(CHANGED_US.load(Ordering::Relaxed)) >= SAVE_AFTER_US
    {
        DIRTY.store(false, Ordering::Release);
        let text = format!(
            "brightness={}\ngpu={}\ntime.auto={}\ntime.zone={}\ntime.24h={}\nnet.dns={}\nbattery.percent={}\nscreen.timeout={}\nvolume={}\nscreen.stay_awake={}\nprocess.isolated={}\nvm.aot={}\nwifi.enabled={}\n",
            BRIGHTNESS.load(Ordering::Relaxed),
            on_off(display::GPU.load(Ordering::Relaxed)),
            on_off(TIME_AUTO.load(Ordering::Relaxed)),
            ZONE.load(Ordering::Relaxed),
            on_off(HOUR_24.load(Ordering::Relaxed)),
            dns_text(&DNS.lock()),
            on_off(BATTERY_PERCENT.load(Ordering::Relaxed)),
            TIMEOUT.load(Ordering::Relaxed),
            VOLUME.load(Ordering::Relaxed),
            on_off(STAY_AWAKE.load(Ordering::Relaxed)),
            on_off(ISOLATED.load(Ordering::Relaxed)),
            on_off(AOT.load(Ordering::Relaxed)),
            on_off(WIFI_ON.load(Ordering::Relaxed)),
        );
        if let Err(e) = storage::write(storage::DIR, FILE, text.as_bytes()).wait() {
            say!("settings: not saved: {e}");
        }
    }
}
