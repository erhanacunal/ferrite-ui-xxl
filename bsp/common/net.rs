//! WiFi (the board's Broadcom chip over SDIO: `crate::wifi`, the BCM4334
//! on the tablet, the BCM4335 on the phone), embassy-net with DHCP and an
//! HTTP API, on CPU3; both boards'.
//!
//! CPU0 at boot ([`start`]) reads the settings and the chip's files from
//! `system/` on USERDATA (`wifi.txt`: `ssid=`, `password=`, optional
//! `band=2.4|5`, `hostname=`; `wififw.bin`, `wifinv.txt`: the same files
//! uart_boot and ferrite-ui-xl use), powers the chip (`wifi::power_on`)
//! and starts CPU3, which joins as uart_boot does and serves (a
//! network or none: the chip runs while there are its files). Settings
//! changes the network while it runs ([`scan`], [`connect`], [`forget`]:
//! `wifi.txt` rewritten, the network left and the new one joined, the
//! stack the same: `wifi::port`); a lost one is joined again:
//!
//! | Request | Does |
//! |---|---|
//! | `GET /api/status` | JSON: the firmware's version, the processes (running ones, the last ended ones: pid, app, instructions, the time run in µs, result), the apps' windows (`apps`: pids, the one in front last), the heap (`heap`: used, peak, size, KB) |
//! | `GET /api/screen[?scale=<n>]` | what the panel shows, a BMP (every `n`th pixel each way; no frame played meanwhile) |
//! | `POST /api/gpu?on=0\|1[&damage=0\|1]` | frames by the GPU or in software; `damage=0`: every tile rendered every frame |
//! | `POST /api/sample?us=<n>` | CPU0 sampled every `n` µs from now (`sampler`; 0: stopped) |
//! | `GET /api/samples` | the samples since: (PC, LR) pairs of little-endian words (`tools/samples.py`) |
//! | `POST /api/counters?on=0\|1` | user code may read and program its core's performance counters (`userland::COUNTERS`) |
//! | `POST /api/sleep` | standby, as the power key's (the WiFi off: the power key wakes the board) |
//! | `GET /api/packages` | JSON: installed packages (id, bytes) and the image's |
//! | `PUT /api/packages/<id>[?grant=1]` | installs a module (`.frx`): read, linked with what it requires (as a run would), saved; `grant=1`: the permissions it asks for allowed (else the launcher asks the user) |
//! | `DELETE /api/packages/<id>` | removes an installed one (`apps::uninstall`: its processes stopped; refused while another requires it) |
//! | `POST /api/run?app=<id>` | starts it as a new process (the others keep running); JSON `{"pid": n, "log": position}` |
//! | `POST /api/exec?name=<program>` | runs one of the image's user-mode programs (`userland`, the tablet's) as a new process; JSON `{"pid": n, "log": position}` |
//! | `POST /api/stop[?pid=<n>]` | ends that process (or every one) |
//! | `POST /api/send[?pid=<n>&what=<n>&arg=<n>]` | a message for that process's looper (default: the app in front, a touch the window under it; `what`, `arg` 0), the body its text (none if empty) |
//! | `POST /api/front?pid=<n>[&anim=slide\|fade\|scale\|none]` | puts that app's window in front (the window manager's `raise`; default: it slides in) |
//! | `POST /api/recents` | the recent apps (the apps as cards: a drag scrolls, a tap puts one in front); while they show, back to the app in front |
//! | `POST /api/boot?app=<id>` | the app to run at boot (`xxl/boot.txt`); empty: the image's |
//! | `GET /api/storage` | where the files are (`medium=USERDATA fs=ext4 size_mib=… free_mib=…`), or why there are none |
//! | `POST /api/storage/format?confirm=erase` | the tablet: makes ferrite's ext4 on a USERDATA that holds none (or one not ferrite's: everything on it lost) and copies CACHE's `FERRITE/` and `SYSTEM/` onto it (`storage::format`); the phone's: one not ours where the phone has it, confirmed by volume up on the phone within 30 s (`storage::confirm`), the image's WiFi and ES325 files written into `system/`; 409 with the report if it refused or failed. Seconds |
//! | `GET /api/pstore` | the last report a HAL test left in the pstore (`xxl/pstore.txt`; the phone's) |
//! | `GET /api/log?from=<position>` | the output since then (`out`); headers `X-Next` (the position after it), `X-Running` (the running pids) |
//! | `GET /api/setting?key=<key>`, `POST /api/setting?key=<key>&value=<v>` | a setting (`Ferrite.Settings`: `brightness`, `net.dns`, `time.zone`, ...), changed by a POST; `key=value` |
//! | `POST /api/restart[?fastboot=1]` | restarts the board |
//! | `PUT /api/firmware` | a firmware `.bin` saved as `ferrite/ferrite.bin`, which uart_boot boots (the one there before kept as `ferrite/ferrite.old`); optional `X-CRC32` |
//!
//! The apps' own requests (`Ferrite.Http`: [`http_start`], from any core)
//! go out from here too, [`CLIENTS`] at a time, by `ferrite_net`'s client
//! over embassy-net's TCP and [`resolve`] (HTTPS by rustls, its randomness
//! `random.rs`'s, the certificates' dates the wall clock); each outcome to
//! its process's mailbox (`procs::http_done`).
//!
//! The processes run on CPU1-2 (`procs`: requests, their table and
//! mailboxes); this side only reads and writes storage (its lock) and that
//! shared state.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::ptr::addr_of_mut;
use core::sync::atomic::{
    AtomicBool, AtomicI32, AtomicPtr, AtomicU8, AtomicU32, AtomicU64, Ordering,
};

use embassy_net::tcp::TcpSocket;
use embassy_net::{Config, DhcpConfig, Stack, StackResources};
use embassy_sync::blocking_mutex::raw::CriticalSectionRawMutex;
use embassy_sync::signal::Signal;
use embassy_time::{Duration, with_timeout};

use crate::hal::crypto::{self, Hmac};
use crate::hal::wpa::{self, Supplicant};
use crate::hal::{LOADER, Mct, SpinLock, cpu, embassy, smp, soc};
use crate::out::say;
use crate::wifi::{self, Activity, Chip, Error};
use crate::{apps, out, procs, storage};

pub const CORE: usize = 3;
const WIFI_FILE: &str = "wifi.txt";
const FW_FILE: &str = "wififw.bin";
const NVRAM_FILE: &str = "wifinv.txt";
const DEFAULT_HOSTNAME: &str = "exynos";
const SCAN_TIMEOUT_MS: u64 = 20_000;
const JOIN_TIMEOUT_MS: u64 = 30_000;
/// Chip errors in a row before a join waits [`RETRY_AFTER`], and the pause
/// before the chip is powered again.
const JOIN_TRIES: u32 = 3;
const RETRY_MS: u64 = 1000;
/// A failed join is tried again after this (or at once for a new network).
const RETRY_AFTER: Duration = Duration::from_secs(30);
const COUNTS_PER_MS: u64 = soc::MCT_CLOCK_HZ as u64 / 1000;

const RX_FRAMES: usize = 16;
const TX_FRAMES: usize = 16;
/// HTTP servers, DHCP, the DNS and SNTP clients' sockets and a spare;
/// each app request's TCP and DNS sockets; each process connection's.
const SOCKETS: usize = 7 + 2 * CLIENTS + 2 * CONNS;
const HTTP_PORT: u16 = 80;
const SERVERS: usize = 2;
const SERVER_RX: usize = 32 * 1024;
const SERVER_TX: usize = 8 * 1024;
const HEAD_MAX: usize = 2048;
const TCP_TIMEOUT: Duration = Duration::from_secs(10);
const LINGER: Duration = Duration::from_secs(1);
/// The apps' HTTP requests (`Ferrite.Http`) going at once, each with its
/// buffers; more wait in [`REQUESTS`].
const CLIENTS: usize = 2;
const CLIENT_RX: usize = 32 * 1024;
const CLIENT_TX: usize = 8 * 1024;

static mut WIFI_STATE: wifi::State<RX_FRAMES, TX_FRAMES> = wifi::State::new();
static mut RESOURCES: StackResources<SOCKETS> = StackResources::new();

/// The time server (SNTP, RFC 4330), how often it is asked, and how long
/// an answer is waited for; a failed try is tried again sooner.
const NTP_SERVER: &str = "pool.ntp.org";
const NTP_PORT: u16 = 123;
const NTP_EVERY: Duration = Duration::from_secs(6 * 3600);
const NTP_RETRY: Duration = Duration::from_secs(60);
const NTP_WAIT: Duration = Duration::from_secs(5);
/// How long a DNS server's answer is waited for.
const DNS_WAIT: Duration = Duration::from_secs(3);
/// Another server, by its address (time.google.com's), when the name
/// can't be looked up.
const NTP_FALLBACK: [u8; 4] = [216, 239, 35, 0];
/// Seconds from 1900-01-01 (NTP's era 0) to 2000-01-01.
const NTP_2000: u64 = 3_155_673_600;
/// Asks the SNTP task for the time now (the setting turned on).
static SYNC: Signal<CriticalSectionRawMutex, ()> = Signal::new();
/// The address came (`dhcp_task`, the only waiter on the stack's config: embassy-net keeps one
/// waker for it, and two tasks waiting there wake each other without end).
static CONFIG_UP: Signal<CriticalSectionRawMutex, ()> = Signal::new();

// --- settings (CPU0, boot) --------------------------------------------------------------------

struct Settings {
    ssid: String,
    password: String,
    /// 2 = 2.4 GHz only, 5 = 5 GHz only, 0 = either
    band: u8,
    hostname: String,
    firmware: &'static [u8],
    nvram: &'static [u8],
    /// to power the chip again for another try
    power: Option<wifi::Power>,
}

impl Settings {
    fn band_allows(&self, channel: u8) -> bool {
        match self.band {
            2 => channel <= 14,
            5 => channel > 14,
            _ => true,
        }
    }
}

/// Set once by CPU0 before CPU3 starts (leaked), only read after. Its
/// network is the one at boot: [`NETWORK`] is the one now.
static SETTINGS: AtomicPtr<Settings> = AtomicPtr::new(core::ptr::null_mut());

fn settings() -> &'static Settings {
    let p = SETTINGS.load(Ordering::Acquire);
    assert!(!p.is_null(), "set before CPU3 starts");
    // SAFETY: a leaked Box, never written after it was set.
    unsafe { &*p }
}

fn settings_if_set() -> Option<&'static Settings> {
    let p = SETTINGS.load(Ordering::Acquire);
    // SAFETY: as `settings`.
    (!p.is_null()).then(|| unsafe { &*p })
}

/// Whether `key` (a line's, before `=`) is one of the network's: the ones
/// a new network replaces in the file.
fn network_key(key: &[u8]) -> bool {
    key.eq_ignore_ascii_case(b"ssid")
        || key.eq_ignore_ascii_case(b"password")
        || key.eq_ignore_ascii_case(b"psk")
}

/// `key=value` lines (uart_boot's `settings.rs` rules): `#` lines are
/// comments, `band` / `hostname` values may end in one. Without an
/// `ssid=`, the first two lines without `=` are the name and the password
/// (the phone's uart_boot's form, the HAL's `wifi::parse_network`).
fn parse(text: &[u8]) -> Settings {
    let mut s = Settings {
        ssid: String::new(),
        password: String::new(),
        band: 0,
        hostname: String::from(DEFAULT_HOSTNAME),
        firmware: &[],
        nvram: &[],
        power: None,
    };
    for line in text.split(|&b| b == b'\n') {
        let line = line.trim_ascii();
        if line.starts_with(b"#") {
            continue;
        }
        let Some(eq) = line.iter().position(|&b| b == b'=') else {
            continue;
        };
        let (key, value) = (line[..eq].trim_ascii(), line[eq + 1..].trim_ascii());
        let short = value
            .split(|&b| b == b'#')
            .next()
            .unwrap_or(b"")
            .trim_ascii();
        let text = |v: &[u8]| String::from_utf8_lossy(v).into_owned();
        if key.eq_ignore_ascii_case(b"ssid") {
            s.ssid = text(value);
        } else if key.eq_ignore_ascii_case(b"password") || key.eq_ignore_ascii_case(b"psk") {
            s.password = text(value);
        } else if key.eq_ignore_ascii_case(b"band") {
            s.band = match short {
                b"2.4" | b"2" => 2,
                b"5" => 5,
                _ => 0,
            };
        } else if key.eq_ignore_ascii_case(b"hostname") && !short.is_empty() {
            s.hostname = text(short);
        }
    }
    if s.ssid.is_empty() {
        let mut bare = text
            .split(|&b| b == b'\n')
            .map(|l| l.trim_ascii())
            .filter(|l| !l.is_empty() && !l.starts_with(b"#") && !l.contains(&b'='));
        if let (Some(ssid), Some(password)) = (bare.next(), bare.next()) {
            s.ssid = String::from_utf8_lossy(ssid).into_owned();
            s.password = String::from_utf8_lossy(password).into_owned();
        }
    }
    s
}

/// `system/wifi.txt` with `network` in it (None: none): its other lines
/// (band, hostname, comments) kept, the network's replaced. The file is
/// uart_boot's and ferrite-ui-xl's too.
fn save_network(network: Option<(&str, &str)>) -> Result<(), String> {
    let old = storage::read(storage::SYSTEM_DIR, WIFI_FILE, 4096).wait().unwrap_or_default();
    let mut text = String::new();
    for line in String::from_utf8_lossy(&old).lines() {
        let key = line.split('=').next().unwrap_or("").trim();
        let comment = line.trim_start().starts_with('#');
        if line.contains('=') && !comment && network_key(key.as_bytes()) {
            continue;
        }
        // (a line without `=`: the old network in the two-line form)
        if !line.contains('=') && !comment {
            continue;
        }
        if !line.trim().is_empty() {
            text.push_str(line);
            text.push('\n');
        }
    }
    if let Some((ssid, password)) = network {
        text.push_str(&format!("ssid={ssid}\npassword={password}\n"));
    }
    storage::write_owned(storage::SYSTEM_DIR, WIFI_FILE, text.into_bytes()).wait()
}

// --- state shared with the other cores ---------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum State {
    /// no network to be on (or no chip)
    Off = 0,
    /// joining, or joined and waiting for an address
    Joining = 1,
    Up = 2,
    /// the last join failed: tried again a while later
    Failed = 3,
}

static STATE: AtomicU8 = AtomicU8::new(State::Off as u8);
/// CPU3 runs the chip: networks can be scanned and joined.
static CHIP: AtomicBool = AtomicBool::new(false);

/// What the join found (CPU3 writes, any core reads; `Device.Info`): the
/// signal (dBm) and channel of the access point (0: not joined), the
/// chip's address (6 bytes, 0: not yet), the address DHCP gave (0: none).
static SIGNAL: AtomicI32 = AtomicI32::new(0);
static CHANNEL: AtomicU8 = AtomicU8::new(0);
static MAC: AtomicU64 = AtomicU64::new(0);
static IP: AtomicU32 = AtomicU32::new(0);

/// The DNS servers DHCP gave.
static DHCP_DNS: SpinLock<Vec<[u8; 4]>> = SpinLock::new(Vec::new());

/// The network to be on (ssid, password; None: none), the file's.
static NETWORK: SpinLock<Option<(String, String)>> = SpinLock::new(None);
/// Why the last join failed ("" when it didn't).
static ERROR: SpinLock<String> = SpinLock::new(String::new());
/// What the last scan found, the strongest first.
static FOUND: SpinLock<Vec<Found>> = SpinLock::new(Vec::new());
/// A scan asked for; one running; scans done.
static SCAN_WANTED: AtomicBool = AtomicBool::new(false);
static SCANNING: AtomicBool = AtomicBool::new(false);
static SCANS: AtomicU32 = AtomicU32::new(0);
/// The network changed: leave the one joined.
static REJOIN: AtomicBool = AtomicBool::new(false);
/// Standby: CPU3 leaves the network, turns the chip off and parks
/// (`standby`); let go, the chip on again, it joins.
static SLEEP: AtomicBool = AtomicBool::new(false);
/// Wakes the WiFi task (CPU3) for one of those.
static WAKE: Signal<CriticalSectionRawMutex, ()> = Signal::new();

/// A network a scan found.
#[derive(Clone)]
struct Found {
    ssid: String,
    rssi: i16,
    channel: u8,
    /// it asks for a key
    secure: bool,
    /// it is one this can join (WPA2-Personal)
    supported: bool,
}

/// What a scan's result says, kept in `found` (one per name, the
/// strongest).
fn note(found: &mut Vec<Found>, bss: &wifi::Bss, rsn: &[u8]) {
    let ssid = String::from_utf8_lossy(&bss.ssid[..usize::from(bss.ssid_length)]).into_owned();
    if ssid.is_empty() || ssid.contains(['\t', '\n']) {
        return;
    }
    let f = Found {
        secure: !rsn.is_empty(),
        supported: wpa::rsn_supported(rsn) && rsn.len() <= wpa::RSN_MAX,
        ssid,
        rssi: bss.rssi,
        channel: bss.channel,
    };
    match found.iter_mut().find(|k| k.ssid == f.ssid) {
        Some(k) if k.rssi < f.rssi => *k = f,
        Some(_) => {}
        None => found.push(f),
    }
}

/// A fact about the WiFi (`Ferrite.Device.Info`'s `wifi...` and
/// `hostname` keys).
pub fn info(key: &str) -> Option<String> {
    let joined = CHANNEL.load(Ordering::Acquire) != 0;
    match key {
        "wifi" => Some(String::from(match STATE.load(Ordering::Acquire) {
            1 => "connecting",
            2 => "connected",
            3 => "failed",
            _ => "off",
        })),
        "wifi.available" => Some(String::from(if CHIP.load(Ordering::Acquire) {
            "yes"
        } else {
            "no"
        })),
        "wifi.ssid" => NETWORK.lock().as_ref().map(|n| n.0.clone()),
        "wifi.error" => Some(ERROR.lock().clone()).filter(|e| !e.is_empty()),
        "wifi.scanning" => Some(String::from(if SCANNING.load(Ordering::Acquire) {
            "yes"
        } else {
            "no"
        })),
        "wifi.scans" => Some(SCANS.load(Ordering::Acquire).to_string()),
        // a line a network: name, dBm, channel, secure (1/0), supported (1/0)
        "wifi.networks" => {
            let found = FOUND.lock().clone();
            let mut out = String::new();
            for f in found {
                out.push_str(&format!(
                    "{}\t{}\t{}\t{}\t{}\n",
                    f.ssid, f.rssi, f.channel, f.secure as u8, f.supported as u8
                ));
            }
            Some(out)
        }
        // the DNS servers asked: the user's, else the network's
        "wifi.dns" => {
            let mut list = crate::settings::dns_servers();
            if list.is_empty() {
                list = DHCP_DNS.lock().clone();
            }
            let all: Vec<String> = list
                .iter()
                .map(|[a, b, c, d]| format!("{a}.{b}.{c}.{d}"))
                .collect();
            Some(all.join(", ")).filter(|l| !l.is_empty())
        }
        "hostname" => {
            Some(settings_if_set().map_or(String::from(DEFAULT_HOSTNAME), |s| s.hostname.clone()))
        }
        "wifi.signal" if joined => Some(SIGNAL.load(Ordering::Relaxed).to_string()),
        "wifi.channel" if joined => Some(CHANNEL.load(Ordering::Relaxed).to_string()),
        "wifi.mac" => match MAC.load(Ordering::Relaxed).to_be_bytes() {
            [0, 0, 0, 0, 0, 0, 0, 0] => None,
            [_, _, a, b, c, d, e, f] => {
                Some(format!("{a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{f:02x}"))
            }
        },
        "wifi.ip" => match IP.load(Ordering::Relaxed) {
            0 => None,
            ip => {
                let [a, b, c, d] = ip.to_be_bytes();
                Some(format!("{a}.{b}.{c}.{d}"))
            }
        },
        _ => None,
    }
}

/// Asks for a scan (any core; `Settings.Set("wifi.scan")`): whether there
/// is a chip to scan with. A joined network's traffic stops while it
/// runs (some seconds).
pub fn scan() -> bool {
    if !CHIP.load(Ordering::Acquire) {
        return false;
    }
    SCAN_WANTED.store(true, Ordering::Release);
    WAKE.signal(());
    true
}

/// Makes `ssid` (WPA2-Personal, `password` 8 to 63 characters) the network
/// to be on, saved in `system/wifi.txt` (any core): whether it took it.
pub fn connect(ssid: &str, password: &str) -> bool {
    let fits = |t: &str| !t.contains(['\n', '\r']) && t.trim() == t;
    if !CHIP.load(Ordering::Acquire)
        || ssid.is_empty()
        || ssid.len() > 32
        || !(8..=63).contains(&password.len())
        || !fits(ssid)
        || !fits(password)
    {
        return false;
    }
    if let Err(e) = save_network(Some((ssid, password))) {
        say!("net: {WIFI_FILE} not saved: {e}");
        return false;
    }
    *NETWORK.lock() = Some((String::from(ssid), String::from(password)));
    ERROR.lock().clear();
    // (a network chosen: the WiFi on)
    crate::settings::set("wifi.enabled", "on");
    REJOIN.store(true, Ordering::Release);
    WAKE.signal(());
    true
}

/// Leaves the network and takes it out of `system/wifi.txt` (any core):
/// whether there was one.
pub fn forget() -> bool {
    if NETWORK.lock().is_none() {
        return false;
    }
    if let Err(e) = save_network(None) {
        say!("net: {WIFI_FILE} not saved: {e}");
        return false;
    }
    *NETWORK.lock() = None;
    ERROR.lock().clear();
    REJOIN.store(true, Ordering::Release);
    WAKE.signal(());
    true
}

/// The WiFi turned on or off (`settings`' `wifi.enabled`, any core):
/// off, the network left; on, joined again.
pub fn enabled_changed() {
    ERROR.lock().clear();
    REJOIN.store(true, Ordering::Release);
    WAKE.signal(());
}

/// Whether CPU3 serves (or is joining): CPU0 then stays up after a run.
pub fn active() -> bool {
    matches!(STATE.load(Ordering::Acquire), 1 | 2)
}

// --- bring-up -----------------------------------------------------------------------------------

/// CPU0 at boot, after storage, the GIC and `embassy::init`: reads the
/// settings, powers the chip, starts CPU3 (with the chip's files, a
/// network or not: one can be joined later). Not fatal on any error.
pub fn start(power: wifi::Power, mct: Mct) {
    let text = storage::read(storage::SYSTEM_DIR, WIFI_FILE, 4096).wait().unwrap_or_default();
    let mut s = parse(&text);
    let fw = storage::read(storage::SYSTEM_DIR, FW_FILE, 2 << 20).wait();
    let nv = storage::read(storage::SYSTEM_DIR, NVRAM_FILE, 64 << 10).wait();
    let (Some(fw), Some(nv)) = (fw, nv) else {
        say!(
            "net: off (no {0}/{FW_FILE} + {0}/{NVRAM_FILE})",
            storage::SYSTEM_DIR
        );
        return;
    };
    if s.ssid.is_empty() {
        say!("net: no network in {}/{WIFI_FILE}", storage::SYSTEM_DIR);
    } else {
        *NETWORK.lock() = Some((s.ssid.clone(), s.password.clone()));
        STATE.store(State::Joining as u8, Ordering::Release);
    }
    s.firmware = Box::leak(fw.into_boxed_slice());
    s.nvram = Box::leak(nv.into_boxed_slice());
    s.power = Some(power);
    SETTINGS.store(Box::leak(Box::new(s)), Ordering::Release);
    if let Err(e) = wifi::power_on(&power, mct) {
        say!("net: chip power ERROR {e:?}");
        STATE.store(State::Off as u8, Ordering::Release);
        return;
    }
    if let Err(e) = smp::start_cpu(CORE, cpu3) {
        say!("net: CPU{CORE} ERROR {e:?}");
        STATE.store(State::Off as u8, Ordering::Release);
    }
}

fn report(activity: Activity) {
    match activity {
        Activity::Event(event)
            if event.code == wifi::EVENT_DEAUTH_IND
                || event.code == wifi::EVENT_DISASSOC_IND =>
        {
            say!("net: WiFi event {}, reason {}", event.code, event.reason);
        }
        Activity::Ignored(error) => say!("net: handshake frame ignored, {error:?}"),
        _ => {}
    }
}

/// The chip (powered) started, its firmware loaded, its radio ready.
fn bring_up(mct: Mct) -> Result<Chip, Error> {
    let s = settings();
    let mut chip = wifi::bring_up(s.firmware, s.nvram, mct)?;
    let mut address = [0; 32];
    chip.get_variable("cur_etheraddr", &mut address)?;
    let mut mac = [0; 8];
    mac[2..].copy_from_slice(&address[..6]);
    MAC.store(u64::from_be_bytes(mac), Ordering::Relaxed);
    chip.prepare_radio()?;
    Ok(chip)
}

/// The chip's address (after `bring_up`).
fn own() -> [u8; 6] {
    let b = MAC.load(Ordering::Relaxed).to_be_bytes();
    [b[2], b[3], b[4], b[5], b[6], b[7]]
}

/// The chip from reset again ([`restart_chip`]), the one before dropped
/// first (the BCM4335's driver has one frame buffer, for one chip).
fn renew(chip: &mut Option<Chip>, mct: Mct) {
    *chip = None;
    match restart_chip(mct) {
        Ok(c) => *chip = Some(c),
        Err(e) => say!("net: WiFi chip ERROR {e:?}"),
    }
}

/// Power off, a pause, power on, `bring_up` (the chip from reset, as a
/// join some access points refused needs).
fn restart_chip(mct: Mct) -> Result<Chip, Error> {
    wifi::power_off();
    let at = mct.count();
    while mct.count() - at < RETRY_MS * COUNTS_PER_MS {
        core::hint::spin_loop();
    }
    let power = settings().power.expect("set with the settings");
    if let Err(e) = wifi::power_on(&power, mct) {
        say!("net: chip power ERROR {e}");
    }
    bring_up(mct)
}

/// Scans (the chip up, joined or not), into [`FOUND`].
fn scan_now(chip: &mut Chip) {
    SCANNING.store(true, Ordering::Release);
    let mut found = Vec::new();
    let r = chip.scan(SCAN_TIMEOUT_MS, |bss, rsn| note(&mut found, bss, rsn));
    if let Err(e) = r {
        say!("net: scan ERROR {e:?}");
    }
    found.sort_by_key(|f| core::cmp::Reverse(f.rssi));
    *FOUND.lock() = found;
    SCANS.fetch_add(1, Ordering::AcqRel);
    SCANNING.store(false, Ordering::Release);
}

/// Joins `ssid` with `password`, as uart_boot (the scan's results kept
/// too). `Ok(Err(why))`: not joined, for a reason a person can act on.
fn join(
    chip: &mut Chip,
    ssid: &str,
    password: &str,
    mct: Mct,
) -> Result<Result<Supplicant, &'static str>, Error> {
    let s = settings();
    let begin = mct.count();
    let own = own();
    struct Target {
        bssid: [u8; 6],
        rssi: i16,
        channel: u8,
        rsn: [u8; wpa::RSN_MAX],
        rsn_length: usize,
    }
    let mut target: Option<Target> = None;
    let mut found = Vec::new();
    let mut pool = Hmac::new(&own).sign(&[&mct.count().to_le_bytes()[..]]);
    SCANNING.store(true, Ordering::Release);
    let scanned = chip.scan(SCAN_TIMEOUT_MS, |bss, rsn| {
        note(&mut found, bss, rsn);
        pool = Hmac::new(&pool).sign(&[
            &mct.count().to_le_bytes()[..],
            &bss.bssid,
            &bss.rssi.to_le_bytes(),
        ]);
        let named = ssid.as_bytes() == &bss.ssid[..usize::from(bss.ssid_length)];
        if named
            && s.band_allows(bss.channel)
            && wpa::rsn_supported(rsn)
            && rsn.len() <= wpa::RSN_MAX
            && target.as_ref().is_none_or(|known| bss.rssi > known.rssi)
        {
            let mut copy = [0; wpa::RSN_MAX];
            copy[..rsn.len()].copy_from_slice(rsn);
            target = Some(Target {
                bssid: bss.bssid,
                rssi: bss.rssi,
                channel: bss.channel,
                rsn: copy,
                rsn_length: rsn.len(),
            });
        }
    });
    found.sort_by_key(|f| core::cmp::Reverse(f.rssi));
    *FOUND.lock() = found;
    SCANS.fetch_add(1, Ordering::AcqRel);
    SCANNING.store(false, Ordering::Release);
    // the networks' signals and the times they came: TLS's randomness too
    crate::random::stir(u64::from_le_bytes(pool[..8].try_into().unwrap()));
    scanned?;
    let Some(target) = target else {
        say!("net: network {ssid} not found (or not in its band)");
        return Ok(Err("Network not found"));
    };
    let key = crypto::wpa_key(password.as_bytes(), ssid.as_bytes());
    let mut nonce = [0; 32];
    crypto::prf(
        &pool,
        b"Init Counter",
        &mct.count().to_le_bytes(),
        &mut nonce,
    );
    let Some(mut supplicant) = Supplicant::new(
        key,
        own,
        target.bssid,
        &target.rsn[..target.rsn_length],
        nonce,
    ) else {
        say!("net: the access point asks for what this cannot do");
        return Ok(Err("Its security isn't supported (WPA2-Personal only)"));
    };
    match chip.connect(ssid.as_bytes(), &mut supplicant, JOIN_TIMEOUT_MS, report) {
        Ok(()) => {}
        // the handshake never ended: the key is the likely cause
        Err(Error::JoinTimeout) => {
            say!("net: {ssid}: no handshake (the password?)");
            return Ok(Err("Couldn't connect: check the password"));
        }
        Err(e) => return Err(e),
    }
    // (the board's: the phone's radio sleeps between beacons, PM2)
    if let Err(e) = wifi::power_save(chip) {
        say!("net: power saving: {e:?}");
    }
    SIGNAL.store(i32::from(target.rssi), Ordering::Relaxed);
    CHANNEL.store(target.channel, Ordering::Release);
    say!(
        "net: joined {} in {} ms, channel {}, {} dBm",
        ssid,
        (mct.count() - begin) / COUNTS_PER_MS,
        target.channel,
        target.rssi
    );
    Ok(Ok(supplicant))
}

fn cpu3(_core: usize) -> ! {
    wifi::core_init();
    let mct = Mct::new();
    let mut chip = None;
    for tries in 1..=JOIN_TRIES {
        let r = if tries == 1 {
            bring_up(mct)
        } else {
            restart_chip(mct)
        };
        match r {
            Ok(c) => {
                chip = Some(c);
                break;
            }
            Err(e) => say!("net: WiFi chip ERROR {e:?}"),
        }
    }
    let Some(chip) = chip else {
        STATE.store(State::Off as u8, Ordering::Release);
        cpu::halt()
    };
    CHIP.store(true, Ordering::Release);
    let own = own();
    crate::random::seed(&own);
    let pool = Hmac::new(&own).sign(&[&mct.count().to_le_bytes()[..]]);
    let mut seed = [0; 8];
    crypto::prf(&pool, b"Stack seed", &mct.count().to_le_bytes(), &mut seed);
    let mut dhcp = DhcpConfig::default();
    dhcp.hostname = settings().hostname.as_str().try_into().ok();
    // SAFETY: the only references to these, taken once, before any task runs.
    let (state, resources) = unsafe {
        (
            &mut *addr_of_mut!(WIFI_STATE),
            &mut *addr_of_mut!(RESOURCES),
        )
    };
    let (device, port) = wifi::port(state, own);
    // (the host wake line's edges to this core, where the chip is served)
    wifi::host_wake_here(CORE);
    let (stack, net_runner) = embassy_net::new(
        device,
        Config::dhcpv4(dhcp),
        resources,
        u64::from_le_bytes(seed),
    );
    embassy::run(|spawner| {
        spawner.spawn(wifi_task(chip, port).unwrap());
        spawner.spawn(net_task(net_runner).unwrap());
        spawner.spawn(dhcp_task(stack).unwrap());
        for _ in 0..SERVERS {
            spawner.spawn(http_task(stack).unwrap());
        }
        spawner.spawn(sntp_task(stack).unwrap());
        let tls: &'static _ = Box::leak(Box::new(ferrite_net::client::tls_config(unix_seconds)));
        for k in 0..CLIENTS {
            spawner.spawn(client_task(stack, tls, k).unwrap());
        }
        for i in 0..CONNS {
            spawner.spawn(conn_task(stack, i).unwrap());
        }
    })
}

/// The network wanted, joined and served; scans and changes of network as
/// they are asked for; a lost or failed one tried again a while later.
#[embassy_executor::task]
async fn wifi_task(chip: Chip, mut port: wifi::Port<'static>) {
    let mct = Mct::new();
    // (None: it didn't come up again; tried a while later)
    let mut chip = Some(chip);
    let mut joined: Option<Supplicant> = None;
    let mut errors = 0;
    loop {
        if SLEEP.load(Ordering::Acquire) {
            if joined.take().is_some()
                && let Some(c) = chip.as_mut()
            {
                let _ = c.disassociate();
                CHANNEL.store(0, Ordering::Release);
            }
            wifi::power_off();
            chip = None;
            STATE.store(State::Joining as u8, Ordering::Release);
            crate::standby::park_here();
            SLEEP.store(false, Ordering::Release);
            // the chip from reset, and the network again
            renew(&mut chip, mct);
            continue;
        }
        let Some(c) = chip.as_mut() else {
            STATE.store(State::Failed as u8, Ordering::Release);
            let _ = with_timeout(RETRY_AFTER, WAKE.wait()).await;
            renew(&mut chip, mct);
            continue;
        };
        if SCAN_WANTED.swap(false, Ordering::AcqRel) {
            scan_now(c);
        }
        if REJOIN.swap(false, Ordering::AcqRel) && joined.take().is_some() {
            let _ = c.disassociate();
            CHANNEL.store(0, Ordering::Release);
            say!("net: left the network");
        }
        if !crate::settings::WIFI_ON.load(Ordering::Acquire) {
            // turned off: no network until it is on again
            STATE.store(State::Off as u8, Ordering::Release);
            WAKE.wait().await;
            continue;
        }
        if let Some(supplicant) = joined.as_mut() {
            if STATE.load(Ordering::Acquire) != State::Up as u8 {
                STATE.store(State::Joining as u8, Ordering::Release);
            }
            match port.serve(c, supplicant, report, WAKE.wait()).await {
                wifi::Served::Stopped => {}
                wifi::Served::Lost(e) => {
                    say!("net: WiFi lost: {e:?}, joining again");
                    joined = None;
                    CHANNEL.store(0, Ordering::Release);
                    STATE.store(State::Joining as u8, Ordering::Release);
                }
            }
            continue;
        }
        let Some((ssid, password)) = NETWORK.lock().clone() else {
            STATE.store(State::Off as u8, Ordering::Release);
            WAKE.wait().await;
            continue;
        };
        STATE.store(State::Joining as u8, Ordering::Release);
        match join(c, &ssid, &password, mct) {
            Ok(Ok(supplicant)) => {
                joined = Some(supplicant);
                errors = 0;
                ERROR.lock().clear();
            }
            Ok(Err(why)) => {
                *ERROR.lock() = String::from(why);
                STATE.store(State::Failed as u8, Ordering::Release);
                // again a while later, or at once for a new network
                let _ = with_timeout(RETRY_AFTER, WAKE.wait()).await;
            }
            // Started by uart_boot's POST /boot, the first join is refused
            // (JoinFailed, status 1): the access point still holds uart_boot's
            // association. The chip from reset again, a little later, joins.
            Err(e) => {
                say!("net: WiFi ERROR {e:?}");
                errors += 1;
                renew(&mut chip, mct);
                if errors >= JOIN_TRIES {
                    *ERROR.lock() = format!("Couldn't connect ({e:?})");
                    STATE.store(State::Failed as u8, Ordering::Release);
                    let _ = with_timeout(RETRY_AFTER, WAKE.wait()).await;
                    errors = 0;
                }
            }
        }
    }
}

/// CPU0, standby: CPU3 to park (its chip off first). Whether it will
/// (it runs the chip).
pub fn sleep() -> bool {
    if !CHIP.load(Ordering::Acquire) {
        return false;
    }
    SLEEP.store(true, Ordering::Release);
    WAKE.signal(());
    true
}

/// CPU0, after standby (or when it didn't happen): CPU3 doesn't park.
pub fn unsleep() {
    SLEEP.store(false, Ordering::Release);
}

/// Asks for the network's time now (any core; `time.auto` turned on).
pub fn sync_time() {
    SYNC.signal(());
}

/// The time from [`NTP_SERVER`] while `time.auto` is on and there is an
/// address: at once, then every [`NTP_EVERY`] (or when asked).
#[embassy_executor::task]
async fn sntp_task(stack: Stack<'static>) {
    loop {
        while IP.load(Ordering::Acquire) == 0 {
            CONFIG_UP.wait().await;
        }
        let next = if crate::settings::TIME_AUTO.load(Ordering::Relaxed) {
            match sntp(stack).await {
                Ok(us) => {
                    let was = crate::clock::now_us();
                    crate::clock::set_us(us, crate::clock::Source::Network);
                    say!("net: time from the network, {} ms off", (us - was) / 1000);
                    NTP_EVERY
                }
                Err(why) => {
                    say!("net: no time from {NTP_SERVER}: {why}");
                    NTP_RETRY
                }
            }
        } else {
            NTP_EVERY
        };
        let _ = with_timeout(next, SYNC.wait()).await;
    }
}

/// The DNS servers asked: the user's (`net.dns`), else the network's
/// (DHCP's).
fn dns_servers(stack: Stack<'static>) -> Vec<embassy_net::Ipv4Address> {
    let chosen = crate::settings::dns_servers();
    if !chosen.is_empty() {
        return chosen
            .iter()
            .map(|[a, b, c, d]| embassy_net::Ipv4Address::new(*a, *b, *c, *d))
            .collect();
    }
    stack
        .config_v4()
        .map(|c| c.dns_servers.iter().copied().collect())
        .unwrap_or_default()
}

/// Names looked up: (name, address, until when: µs, embassy's `Instant`).
static DNS_CACHE: SpinLock<Vec<(String, embassy_net::Ipv4Address, u64)>> = SpinLock::new(Vec::new());
/// Names kept, and how long an answer is kept (its TTL, within these).
const DNS_CACHED: usize = 32;
const DNS_TTL_MIN: u32 = 30;
const DNS_TTL_MAX: u32 = 3600;

/// `name`'s IPv4 address (an A record): the cache's while its TTL lasts,
/// else every one of [`dns_servers`] asked at once, the first answer taken
/// (a server that doesn't answer costs nothing while another does; RFC
/// 1035, our own client, so the servers can be chosen).
async fn resolve(
    stack: Stack<'static>,
    name: &str,
) -> Result<embassy_net::Ipv4Address, &'static str> {
    use embassy_net::udp::{PacketMetadata, UdpSocket};
    let name = name.to_ascii_lowercase();
    let now = embassy_time::Instant::now().as_micros();
    {
        let mut cache = DNS_CACHE.lock();
        cache.retain(|e| e.2 > now);
        if let Some(e) = cache.iter().find(|e| e.0 == name) {
            return Ok(e.1);
        }
    }
    let servers = dns_servers(stack);
    if servers.is_empty() {
        return Err("no DNS servers");
    }
    let mut ask = Vec::with_capacity(name.len() + 18);
    let id = (Mct::new().count() as u16) | 1;
    ask.extend_from_slice(&id.to_be_bytes());
    // a recursive query, one question
    ask.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in name.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err("a wrong name");
        }
        ask.push(label.len() as u8);
        ask.extend_from_slice(label.as_bytes());
    }
    // the root, type A, class IN
    ask.extend_from_slice(&[0, 0, 1, 0, 1]);
    let mut rx_meta = [PacketMetadata::EMPTY; 4];
    let mut tx_meta = [PacketMetadata::EMPTY; 4];
    let mut rx = [0; 1024];
    let mut tx = [0; 600];
    let mut socket = UdpSocket::new(stack, &mut rx_meta, &mut rx, &mut tx_meta, &mut tx);
    socket.bind(0).map_err(|_| "no port")?;
    let mut asked = 0;
    for &server in &servers {
        let to = (embassy_net::IpAddress::Ipv4(server), 53);
        if socket.send_to(&ask, to).await.is_ok() {
            asked += 1;
        }
    }
    if asked == 0 {
        return Err("not sent");
    }
    // the first answer; one that says the name isn't known waits for the
    // others' till the time is up
    let mut why = "no answer";
    let mut answered = 0;
    let end = embassy_time::Instant::now() + DNS_WAIT;
    while answered < asked {
        let left = end.saturating_duration_since(embassy_time::Instant::now());
        let mut answer = [0u8; 512];
        let Ok(Ok((n, from))) = with_timeout(left, socket.recv_from(&mut answer)).await else {
            break;
        };
        match dns_answer(&answer[..n], id) {
            Some(Ok((ip, ttl))) => {
                let until = embassy_time::Instant::now().as_micros()
                    + u64::from(ttl.clamp(DNS_TTL_MIN, DNS_TTL_MAX)) * 1_000_000;
                let mut cache = DNS_CACHE.lock();
                if cache.len() >= DNS_CACHED {
                    cache.remove(0);
                }
                cache.push((name, ip, until));
                return Ok(ip);
            }
            Some(Err(e)) => {
                answered += 1;
                why = e;
                say!("net: DNS {}: {e}", from.endpoint.addr);
            }
            None => {}
        }
    }
    if answered == 0 {
        say!("net: DNS: no server answered for {name}");
    }
    Err(why)
}

/// An answer's first A record and its TTL in seconds (None: not the
/// answer to `id`).
fn dns_answer(a: &[u8], id: u16) -> Option<Result<(embassy_net::Ipv4Address, u32), &'static str>> {
    let word = |at: usize| a.get(at..at + 2).map(|b| u16::from_be_bytes([b[0], b[1]]));
    if word(0)? != id || a[2] & 0x80 == 0 {
        return None;
    }
    if a[3] & 0x0f != 0 {
        return Some(Err("the name isn't known"));
    }
    let (questions, answers) = (word(4)?, word(6)?);
    // a name: labels to a zero, or ending in a pointer (two bytes)
    let skip = |mut at: usize| -> Option<usize> {
        loop {
            let len = *a.get(at)?;
            if len & 0xc0 == 0xc0 {
                return Some(at + 2);
            }
            if len == 0 {
                return Some(at + 1);
            }
            at += 1 + usize::from(len);
        }
    };
    let mut at = 12;
    for _ in 0..questions {
        at = skip(at)? + 4;
    }
    for _ in 0..answers {
        at = skip(at)?;
        let (kind, length) = (word(at)?, usize::from(word(at + 8)?));
        let ttl = u32::from(word(at + 4)?) << 16 | u32::from(word(at + 6)?);
        let data = a.get(at + 10..at + 10 + length)?;
        if kind == 1 && length == 4 {
            return Some(Ok((
                embassy_net::Ipv4Address::new(data[0], data[1], data[2], data[3]),
                ttl,
            )));
        }
        at += 10 + length;
    }
    Some(Err("no address in the answer"))
}

/// One SNTP exchange: µs since 2000 UTC, the answer's transmit time plus
/// half the round trip.
async fn sntp(stack: Stack<'static>) -> Result<i64, &'static str> {
    use embassy_net::udp::{PacketMetadata, UdpSocket};
    let server = match resolve(stack, NTP_SERVER).await {
        Ok(ip) => ip,
        Err(why) => {
            say!("net: {NTP_SERVER} not looked up: {why}");
            let [a, b, c, d] = NTP_FALLBACK;
            embassy_net::Ipv4Address::new(a, b, c, d)
        }
    };
    let mut rx_meta = [PacketMetadata::EMPTY; 2];
    let mut tx_meta = [PacketMetadata::EMPTY; 2];
    let mut rx = [0; 128];
    let mut tx = [0; 128];
    let mut socket = UdpSocket::new(stack, &mut rx_meta, &mut rx, &mut tx_meta, &mut tx);
    socket.bind(0).map_err(|_| "no port")?;
    // LI 0, version 4, mode 3 (client)
    let mut ask = [0u8; 48];
    ask[0] = 0x23;
    let sent = embassy_time::Instant::now();
    socket
        .send_to(&ask, (embassy_net::IpAddress::Ipv4(server), NTP_PORT))
        .await
        .map_err(|_| "not sent")?;
    let mut answer = [0u8; 48];
    let (n, _) = with_timeout(NTP_WAIT, socket.recv_from(&mut answer))
        .await
        .map_err(|_| "no answer")?
        .map_err(|_| "no answer")?;
    let trip = embassy_time::Instant::now() - sent;
    // mode 4 (server), a stratum, a transmit time
    let seconds = u64::from(u32::from_be_bytes([
        answer[40], answer[41], answer[42], answer[43],
    ]));
    // NTP's era 1 begins in 2036: a small count is past it
    let seconds = if seconds < NTP_2000 {
        seconds + (1 << 32)
    } else {
        seconds
    };
    let fraction = u64::from(u32::from_be_bytes([
        answer[44], answer[45], answer[46], answer[47],
    ]));
    if n < 48 || answer[0] & 7 != 4 || answer[1] == 0 {
        return Err("a wrong answer");
    }
    let us = (seconds - NTP_2000) * 1_000_000 + ((fraction * 1_000_000) >> 32);
    Ok(us as i64 + (trip.as_micros() / 2) as i64)
}

#[embassy_executor::task]
async fn net_task(mut runner: embassy_net::Runner<'static, wifi::Device<'static>>) {
    runner.run().await
}

#[embassy_executor::task]
async fn dhcp_task(stack: Stack<'static>) {
    loop {
        stack.wait_config_up().await;
        if let Some(c) = stack.config_v4() {
            IP.store(
                u32::from_be_bytes(c.address.address().octets()),
                Ordering::Release,
            );
            CONFIG_UP.signal(());
            STATE.store(State::Up as u8, Ordering::Release);
            *DHCP_DNS.lock() = c.dns_servers.iter().map(|d| d.octets()).collect();
            say!(
                "net: http://{}/ ({})",
                c.address.address(),
                settings().hostname
            );
        }
        stack.wait_config_down().await;
        IP.store(0, Ordering::Relaxed);
        DHCP_DNS.lock().clear();
        if STATE.load(Ordering::Acquire) == State::Up as u8 {
            STATE.store(State::Joining as u8, Ordering::Release);
        }
    }
}

// --- the apps' requests --------------------------------------------------------------------------

/// A process's request (`Ferrite.Http`).
struct Job {
    pid: u32,
    id: u32,
    request: ferrite_net::Request,
}

/// The requests not taken yet, oldest first. (Not an embassy `Channel`: it keeps one waker for
/// its receivers, and the client tasks waiting on it woke each other without end, every core
/// awake.)
static REQUESTS: SpinLock<VecDeque<Job>> = SpinLock::new(VecDeque::new());
/// At most this many wait.
const REQUESTS_MAX: usize = 64;
/// A request came: to each client task, its own.
static REQUEST_CAME: [Signal<CriticalSectionRawMutex, ()>; CLIENTS] = [const { Signal::new() }; CLIENTS];
/// Requests their processes no longer wait for: (pid, id), the newest last.
static CANCELLED: SpinLock<Vec<(u32, u32)>> = SpinLock::new(Vec::new());

/// Process `pid`'s request `id` (any core): its outcome comes to its
/// mailbox. False: no WiFi chip, or too many waiting.
pub fn http_start(pid: u32, id: u32, request: ferrite_net::Request) -> bool {
    crate::random::stir(u64::from(pid) << 32 | u64::from(id));
    if !CHIP.load(Ordering::Acquire) {
        return false;
    }
    {
        let mut q = REQUESTS.lock();
        if q.len() >= REQUESTS_MAX {
            return false;
        }
        q.push_back(Job { pid, id, request });
    }
    REQUEST_CAME.iter().for_each(|s| s.signal(()));
    true
}

/// Process `pid` no longer waits for request `id` (any core): not sent if
/// it hasn't gone yet.
pub fn http_cancel(pid: u32, id: u32) {
    let mut c = CANCELLED.lock();
    if c.len() >= 64 {
        c.remove(0);
    }
    c.push((pid, id));
}

fn cancelled(pid: u32, id: u32) -> bool {
    let mut c = CANCELLED.lock();
    let i = c.iter().position(|&x| x == (pid, id));
    i.map(|i| c.remove(i)).is_some()
}

/// The wall clock in Unix seconds, for the certificates' dates.
fn unix_seconds() -> Option<u64> {
    // 2000-01-01 in Unix seconds
    const UNIX_2000: i64 = 946_684_800;
    u64::try_from(crate::clock::now_us() / 1_000_000 + UNIX_2000).ok()
}

/// Takes the apps' requests one at a time, each on a connection of its
/// own, bounded by its time.
#[embassy_executor::task(pool_size = CLIENTS)]
async fn client_task(stack: Stack<'static>, tls: &'static alloc::sync::Arc<ferrite_net::client::ClientConfig>, k: usize) {
    let mut net = BoardNet {
        stack,
        rx: alloc::vec![0u8; CLIENT_RX],
        tx: alloc::vec![0u8; CLIENT_TX],
    };
    loop {
        let Some(job) = REQUESTS.lock().pop_front() else {
            REQUEST_CAME[k].wait().await;
            continue;
        };
        if cancelled(job.pid, job.id) {
            continue;
        }
        let ms = match job.request.timeout_ms {
            0 => ferrite_net::TIMEOUT_MS,
            ms => ms,
        };
        let begin = embassy_time::Instant::now();
        let outcome = if !stack.is_config_up() {
            Err(String::from("Not connected to a network"))
        } else {
            let fetch = ferrite_net::client::fetch(&mut net, Some(tls), &job.request);
            match with_timeout(Duration::from_millis(u64::from(ms)), fetch).await {
                Ok(o) => o,
                Err(_) => Err(String::from("Timed out")),
            }
        };
        crate::random::stir(begin.as_ticks());
        let took = (embassy_time::Instant::now() - begin).as_millis();
        match &outcome {
            Ok(r) => say!("[{}] http {} {} {}: {} bytes, {took} ms", job.pid, job.request.method, r.url, r.status, r.body.len()),
            Err(e) => say!("[{}] http {} {}: {e} ({took} ms)", job.pid, job.request.method, job.request.url),
        }
        if !cancelled(job.pid, job.id) {
            procs::http_done(job.pid, job.id, outcome);
        }
    }
}

/// Connections for `ferrite_net`'s client: [`resolve`], embassy-net's TCP
/// in buffers of the task's.
struct BoardNet {
    stack: Stack<'static>,
    rx: Vec<u8>,
    tx: Vec<u8>,
}

struct BoardIo<'a> {
    socket: TcpSocket<'a>,
}

impl ferrite_net::client::Net for BoardNet {
    type Io<'a> = BoardIo<'a>;

    async fn connect(&mut self, host: &str, port: u16) -> Result<BoardIo<'_>, String> {
        use embassy_net::tcp::ConnectError;
        let ip = match host.parse::<embassy_net::Ipv4Address>() {
            Ok(ip) => ip,
            Err(_) => resolve(self.stack, host)
                .await
                .map_err(|why| format!("Couldn't find host {host} ({why})"))?,
        };
        let mut socket = TcpSocket::new(self.stack, &mut self.rx, &mut self.tx);
        socket.set_timeout(Some(Duration::from_secs(20)));
        socket
            .connect((embassy_net::IpAddress::Ipv4(ip), port))
            .await
            .map_err(|e| match e {
                ConnectError::ConnectionReset => format!("{host} refused the connection"),
                ConnectError::TimedOut => String::from("Timed out"),
                ConnectError::NoRoute => format!("No route to {host}"),
                ConnectError::InvalidState => format!("Couldn't connect to {host}"),
            })?;
        Ok(BoardIo { socket })
    }
}

impl ferrite_net::client::Io for BoardIo<'_> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        self.socket
            .read(buf)
            .await
            .map_err(|_| String::from("The server closed the connection"))
    }

    async fn write(&mut self, data: &[u8]) -> Result<(), String> {
        write_all(&mut self.socket, data)
            .await
            .map_err(|_| String::from("The server closed the connection"))
    }

    async fn close(&mut self) {
        self.socket.close();
        let _ = with_timeout(LINGER, self.socket.flush()).await;
        self.socket.abort();
    }
}

// --- the processes' connections ------------------------------------------------------------------
//
// docs/plan.md, step 11: a process in user mode makes its HTTP and TLS itself, over TCP
// connections these tasks keep for it (`ferrite_abi::call::CONNECT` ...; the calls are
// `userland.rs`'s, any core). A connection is a task with its buffers; an operation given it
// is done here, its result left for the process, whose task is woken (`procs::poke`).

/// The processes' connections at once (all processes').
const CONNS: usize = 6;
const CONN_RX: usize = 32 * 1024;
const CONN_TX: usize = 8 * 1024;

/// What a process asks of its connection.
pub enum Op {
    /// to host (a name or an IPv4 address), port, in ms
    Connect(String, u16, u32),
    /// these bytes, all, in ms
    Send(Vec<u8>, u32),
    /// at most this many bytes, in ms
    Recv(usize, u32),
}

/// What became of it.
pub enum Done {
    Connected,
    Sent(usize),
    /// (empty: the other side has ended it)
    Got(Vec<u8>),
    Failed(ferrite_abi::Error),
}

struct Conn {
    /// whose (None: free)
    pid: Option<u32>,
    op: Option<Op>,
    done: Option<Done>,
    /// its process has let it go: the task ends it (then it is free)
    closing: bool,
}

static CONN_TABLE: SpinLock<[Conn; CONNS]> =
    SpinLock::new([const { Conn { pid: None, op: None, done: None, closing: false } }; CONNS]);
/// A connection's task has something to do (an op, a close).
static CONN_GO: [Signal<CriticalSectionRawMutex, ()>; CONNS] = [const { Signal::new() }; CONNS];

/// A connection for process `pid` (any core): its number; `TooMany` when all are taken or it
/// has [`ferrite_abi::CONNECTIONS`], `NoNetwork` without the chip.
pub fn conn_open(pid: u32) -> Result<usize, ferrite_abi::Error> {
    use ferrite_abi::Error as E;
    if !CHIP.load(Ordering::Acquire) {
        return Err(E::NoNetwork);
    }
    let mut t = CONN_TABLE.lock();
    if t.iter().filter(|c| c.pid == Some(pid) && !c.closing).count() >= ferrite_abi::CONNECTIONS {
        return Err(E::TooMany);
    }
    let i = t.iter().position(|c| c.pid.is_none()).ok_or(E::TooMany)?;
    t[i] = Conn { pid: Some(pid), op: None, done: None, closing: false };
    Ok(i)
}

/// `op` on connection `i`, `pid`'s (any core): false if it isn't its, or is busy.
pub fn conn_start(i: usize, pid: u32, op: Op) -> bool {
    {
        let mut t = CONN_TABLE.lock();
        match t.get_mut(i) {
            Some(c) if c.pid == Some(pid) && !c.closing && c.op.is_none() && c.done.is_none() => c.op = Some(op),
            _ => return false,
        }
    }
    CONN_GO[i].signal(());
    true
}

/// What became of the op on connection `i`, `pid`'s, if it is done (any core).
pub fn conn_take(i: usize, pid: u32) -> Option<Done> {
    let mut t = CONN_TABLE.lock();
    t.get_mut(i).filter(|c| c.pid == Some(pid)).and_then(|c| c.done.take())
}

/// Connection `i`, `pid`'s, let go (any core): false if it isn't its.
pub fn conn_close(i: usize, pid: u32) -> bool {
    {
        let mut t = CONN_TABLE.lock();
        match t.get_mut(i) {
            Some(c) if c.pid == Some(pid) && !c.closing => c.closing = true,
            _ => return false,
        }
    }
    CONN_GO[i].signal(());
    true
}

/// Process `pid` has ended: its connections let go (any core).
pub fn conns_ended(pid: u32) {
    for i in 0..CONNS {
        conn_close(i, pid);
    }
}

/// Connection `i`'s next op, or None: its process let it go.
async fn conn_next(i: usize) -> Option<(u32, Op)> {
    loop {
        {
            let mut t = CONN_TABLE.lock();
            let c = &mut t[i];
            if c.closing {
                return None;
            }
            if let (Some(pid), Some(op)) = (c.pid, c.op.take()) {
                return Some((pid, op));
            }
        }
        CONN_GO[i].wait().await;
    }
}

/// Op `of` process `pid` on connection `i` done: `done` for it, its task woken.
fn conn_done(i: usize, pid: u32, done: Done) {
    CONN_TABLE.lock()[i].done = Some(done);
    procs::poke(pid);
}

/// `fut` in `ms` (0: the default), or None: the time passed, or the process let the
/// connection go.
async fn conn_bounded<T>(i: usize, ms: u32, fut: impl core::future::Future<Output = T>) -> Option<T> {
    use embassy_futures::select::{Either, select};
    let ms = if ms == 0 { ferrite_abi::NET_TIMEOUT_MS } else { ms };
    let closed = async {
        loop {
            if CONN_TABLE.lock()[i].closing {
                return;
            }
            CONN_GO[i].wait().await;
        }
    };
    match select(with_timeout(Duration::from_millis(u64::from(ms)), fut), closed).await {
        Either::First(Ok(v)) => Some(v),
        _ => None,
    }
}

/// Connection `i`: a process's TCP connection at a time, its ops done as they come.
#[embassy_executor::task(pool_size = CONNS)]
async fn conn_task(stack: Stack<'static>, i: usize) {
    use embassy_net::tcp::ConnectError;
    use ferrite_abi::Error as E;
    let mut rx = alloc::vec![0u8; CONN_RX];
    let mut tx = alloc::vec![0u8; CONN_TX];
    loop {
        // (an op before a connection: only CONNECT is one)
        if let Some((pid, op)) = conn_next(i).await {
            let Op::Connect(host, port, ms) = op else {
                conn_done(i, pid, Done::Failed(E::Invalid));
                continue;
            };
            if !stack.is_config_up() {
                conn_done(i, pid, Done::Failed(E::NoNetwork));
                continue;
            }
            let ip = match host.parse::<embassy_net::Ipv4Address>() {
                Ok(ip) => Some(Ok(ip)),
                Err(_) => conn_bounded(i, ms, resolve(stack, &host)).await,
            };
            let ip = match ip {
                Some(Ok(ip)) => ip,
                Some(Err(_)) => {
                    conn_done(i, pid, Done::Failed(E::NoHost));
                    continue;
                }
                None => {
                    conn_done(i, pid, Done::Failed(E::TimedOut));
                    continue;
                }
            };
            crate::random::stir(u64::from(pid) << 32 | u64::from(port));
            let mut socket = TcpSocket::new(stack, &mut rx, &mut tx);
            socket.set_timeout(Some(Duration::from_secs(60)));
            let r = conn_bounded(i, ms, socket.connect((embassy_net::IpAddress::Ipv4(ip), port))).await;
            let failed = match r {
                Some(Ok(())) => None,
                Some(Err(ConnectError::ConnectionReset)) => Some(E::Refused),
                Some(Err(ConnectError::TimedOut)) | None => Some(E::TimedOut),
                Some(Err(ConnectError::NoRoute)) => Some(E::Unreachable),
                Some(Err(ConnectError::InvalidState)) => Some(E::Invalid),
            };
            if let Some(e) = failed {
                socket.abort();
                conn_done(i, pid, Done::Failed(e));
            } else {
                conn_done(i, pid, Done::Connected);
                // its ops until it lets it go
                while let Some((pid, op)) = conn_next(i).await {
                    let done = match op {
                        Op::Connect(..) => Done::Failed(E::Invalid),
                        Op::Send(data, ms) => match conn_bounded(i, ms, write_all(&mut socket, &data)).await {
                            Some(Ok(())) => Done::Sent(data.len()),
                            Some(Err(_)) => Done::Failed(E::Closed),
                            None => Done::Failed(E::TimedOut),
                        },
                        Op::Recv(max, ms) => {
                            let mut buf = alloc::vec![0u8; max];
                            match conn_bounded(i, ms, socket.read(&mut buf)).await {
                                Some(Ok(n)) => {
                                    buf.truncate(n);
                                    Done::Got(buf)
                                }
                                Some(Err(_)) => Done::Failed(E::Closed),
                                None => Done::Failed(E::TimedOut),
                            }
                        }
                    };
                    conn_done(i, pid, done);
                }
                socket.close();
                let _ = with_timeout(LINGER, socket.flush()).await;
                socket.abort();
            }
            drop(socket);
        }
        // let go: free
        let mut t = CONN_TABLE.lock();
        if t[i].closing {
            t[i] = Conn { pid: None, op: None, done: None, closing: false };
        }
    }
}

// --- HTTP -----------------------------------------------------------------------------------------

#[embassy_executor::task(pool_size = SERVERS)]
async fn http_task(stack: Stack<'static>) {
    let mut rx = alloc::vec![0u8; SERVER_RX];
    let mut tx = alloc::vec![0u8; SERVER_TX];
    loop {
        let mut socket = TcpSocket::new(stack, &mut rx, &mut tx);
        socket.set_timeout(Some(TCP_TIMEOUT));
        if socket.accept(HTTP_PORT).await.is_err() {
            continue;
        }
        if let Err(e) = serve(&mut socket).await {
            say!("net: HTTP {e:?}");
        }
        socket.close();
        let _ = with_timeout(LINGER, socket.flush()).await;
        socket.abort();
    }
}

type TcpResult<T> = Result<T, embassy_net::tcp::Error>;

async fn write_all(socket: &mut TcpSocket<'_>, mut data: &[u8]) -> TcpResult<()> {
    while !data.is_empty() {
        let n = socket.write(data).await?;
        data = &data[n..];
    }
    Ok(())
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn header<'a>(head: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    head.split(|&b| b == b'\n').skip(1).find_map(|line| {
        let colon = line.iter().position(|&b| b == b':')?;
        line[..colon]
            .eq_ignore_ascii_case(name)
            .then(|| line[colon + 1..].trim_ascii())
    })
}

fn query<'a>(q: &'a str, key: &str) -> Option<&'a str> {
    q.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        (k == key).then_some(v)
    })
}

fn json_str(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

async fn answer(
    socket: &mut TcpSocket<'_>,
    status: &str,
    kind: &str,
    extra: &str,
    body: &[u8],
) -> TcpResult<()> {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n",
        body.len()
    );
    write_all(socket, head.as_bytes()).await?;
    write_all(socket, body).await?;
    socket.flush().await
}

async fn text(socket: &mut TcpSocket<'_>, status: &str, body: &str) -> TcpResult<()> {
    answer(
        socket,
        status,
        "text/plain; charset=utf-8",
        "",
        body.as_bytes(),
    )
    .await
}

async fn json(socket: &mut TcpSocket<'_>, body: &str) -> TcpResult<()> {
    answer(socket, "200 OK", "application/json", "", body.as_bytes()).await
}

/// `POST /api/send`'s text, at most.
const SEND_MAX: usize = 4096;

const USAGE: &str = "GET /api/status | /api/packages | /api/log?from=N | /api/screen[?scale=N] | /api/pstore\n\
PUT /api/packages/<id>[?grant=1] (a .frx) | DELETE /api/packages/<id>\n\
POST /api/run?app=<id> | /api/stop[?pid=N] | /api/boot?app=<id> | /api/restart[?fastboot=1]\n\
POST /api/exec?name=<program> (a user-mode program of the image)\n\
POST /api/send[?pid=N&what=N&arg=N] (the body: the text)\n\
POST /api/front?pid=N[&anim=slide|fade|scale|none] (an app's window in front)\n\
POST /api/recents (the recent apps; again: back)\n\
PUT /api/firmware (a .bin: saved for uart_boot)\n\
GET /api/storage | POST /api/storage/format?confirm=erase (ferrite's file system on USERDATA: everything on it lost)\n\
POST /api/gpu?on=0|1[&damage=0|1] (frames by the GPU or in software; damage=0: every tile rendered every frame)\n\
POST /api/sleep (standby, as the power key's: the WiFi off, the power key wakes the board)\n\
POST /api/sample?us=N (CPU0 sampled every N us; 0: off) | GET /api/samples (PC, LR pairs)\n\
POST /api/counters?on=0|1 (user code may read and program its core's performance counters)\n";

/// The first line says what runs: `ferrite-xxl <version>`.
fn usage() -> String {
    format!("ferrite-xxl {}\n{USAGE}", crate::version::get())
}

async fn serve(socket: &mut TcpSocket<'_>) -> TcpResult<()> {
    let mut buf = [0u8; HEAD_MAX];
    let mut filled = 0;
    let head_end = loop {
        if filled == buf.len() {
            return text(
                socket,
                "431 Request Header Fields Too Large",
                "head too long\n",
            )
            .await;
        }
        let n = socket.read(&mut buf[filled..]).await?;
        if n == 0 {
            return Ok(());
        }
        filled += n;
        if let Some(at) = find(&buf[..filled], b"\r\n\r\n") {
            break at + 4;
        }
    };
    let head = &buf[..head_end];
    let line_end = find(head, b"\r\n").unwrap_or(head.len());
    let line = String::from_utf8_lossy(&head[..line_end]).into_owned();
    let mut words = line.split(' ');
    let method = words.next().unwrap_or("");
    let target = words.next().unwrap_or("");
    let (path, q) = target.split_once('?').unwrap_or((target, ""));
    const PKG: &str = "/api/packages/";

    match (method, path) {
        ("GET", "/") => text(socket, "200 OK", &usage()).await,
        ("GET", "/api/status") => json(socket, &status_json()).await,
        ("GET", "/api/packages") => json(socket, &packages_json().await).await,
        ("GET", "/api/screen") => {
            let scale = query(q, "scale").and_then(|v| v.parse().ok()).unwrap_or(1);
            match crate::display::screenshot(scale) {
                Some(bmp) => answer(socket, "200 OK", "image/bmp", "", &bmp).await,
                None => text(socket, "404 Not Found", "no display\n").await,
            }
        }
        ("GET", "/api/pstore") => match storage::read(storage::DIR, storage::PSTORE_FILE, 1 << 20).await {
            Some(t) => answer(socket, "200 OK", "text/plain; charset=utf-8", "", &t).await,
            None => text(socket, "404 Not Found", "no report\n").await,
        },
        ("GET", "/api/touches") => text(socket, "200 OK", &crate::touch::trace_text()).await,
        ("GET", "/api/log") => {
            let from = query(q, "from").and_then(|v| v.parse().ok()).unwrap_or(0);
            let (t, next) = out::since(from);
            let running: Vec<String> = procs::list()
                .iter()
                .filter(|p| p.running)
                .map(|p| p.pid.to_string())
                .collect();
            let extra = format!("X-Next: {next}\r\nX-Running: {}\r\n", running.join(","));
            answer(
                socket,
                "200 OK",
                "text/plain; charset=utf-8",
                &extra,
                t.as_bytes(),
            )
            .await
        }
        ("PUT" | "POST", _) if path.starts_with(PKG) => {
            let id = path[PKG.len()..].to_string();
            let early = buf[head_end..filled].to_vec();
            let length = header(head, b"content-length")
                .and_then(|v| core::str::from_utf8(v).ok()?.parse::<usize>().ok());
            let expect =
                header(head, b"expect").is_some_and(|v| v.eq_ignore_ascii_case(b"100-continue"));
            install(socket, &id, length, expect, &early, query(q, "grant") == Some("1")).await
        }
        ("DELETE", _) if path.starts_with(PKG) => {
            let id = &path[PKG.len()..];
            match apps::uninstall(id) {
                Ok(()) => text(socket, "200 OK", "removed\n").await,
                Err(e) => text(socket, "409 Conflict", &format!("{e}\n")).await,
            }
        }
        // a setting, as `Ferrite.Settings` (POST: `value` changes it)
        ("GET" | "POST", "/api/setting") => {
            let key = query(q, "key").unwrap_or("");
            if method == "POST" {
                let value = query(q, "value").unwrap_or("");
                if !crate::settings::set(key, value) {
                    return text(socket, "400 Bad Request", "not taken\n").await;
                }
            }
            match crate::settings::get(key) {
                Some(v) => text(socket, "200 OK", &format!("{key}={v}\n")).await,
                None => text(socket, "404 Not Found", "no such setting\n").await,
            }
        }
        ("POST", "/api/counters") => {
            let on = query(q, "on") != Some("0");
            crate::userland::COUNTERS.store(on, core::sync::atomic::Ordering::Relaxed);
            // whether the chip lets them count at all (the debug authentication signals,
            // DBGAUTHSTATUS: non-invasive debug, secure and not)
            let auth: u32;
            // SAFETY: DBGAUTHSTATUS, read only at PL1
            unsafe { core::arch::asm!("mrc p14, 0, {}, c7, c14, 6", out(reg) auth) };
            let says = format!("counters {}, DBGAUTHSTATUS {auth:#x}\n", if on { "on" } else { "off" });
            text(socket, "200 OK", &says).await
        }
        ("POST", "/api/gpu") => {
            let on = query(q, "on") != Some("0");
            crate::display::GPU.store(on, core::sync::atomic::Ordering::Relaxed);
            if let Some(d) = query(q, "damage") {
                crate::gpu::WHOLE.store(d == "0", core::sync::atomic::Ordering::Relaxed);
            }
            crate::display::REDRAW.store(true, core::sync::atomic::Ordering::Relaxed);
            procs::FRAME.signal(());
            text(socket, "200 OK", if on { "gpu on\n" } else { "gpu off\n" }).await
        }
        ("POST", "/api/sample") => {
            let us = query(q, "us").and_then(|v| v.parse().ok()).unwrap_or(0);
            crate::sampler::start(us);
            text(socket, "200 OK", if us == 0 { "sampling off
" } else { "sampling
" }).await
        }
        ("GET", "/api/samples") => {
            let bytes = crate::sampler::samples();
            answer(socket, "200 OK", "application/octet-stream", "", &bytes).await
        }
        ("POST", "/api/sleep") => {
            crate::display::set_asleep(true);
            text(socket, "200 OK", "standby\n").await
        }
        ("POST", "/api/run") => {
            // (the screen on, to see it)
            wake();
            let id = query(q, "app").unwrap_or("").to_string();
            if !apps::valid_id(&id) {
                return text(
                    socket,
                    "400 Bad Request",
                    "POST /api/run?app=<package id>\n",
                )
                .await;
            }
            let log = out::position();
            match procs::run(&id) {
                Some(pid) => json(socket, &format!("{{\"pid\": {pid}, \"log\": {log}}}")).await,
                None => text(socket, "503 Service Unavailable", "too many processes\n").await,
            }
        }
        #[cfg(feature = "user")]
        ("POST", "/api/exec") => {
            let name = query(q, "name").unwrap_or("");
            if !crate::userland::exists(name) {
                let names: alloc::vec::Vec<&str> = crate::userland::names().collect();
                let usage = format!("POST /api/exec?name=<program>: {}\n", names.join(", "));
                return text(socket, "400 Bad Request", &usage).await;
            }
            let log = out::position();
            match procs::run_program(name) {
                Some(pid) => json(socket, &format!("{{\"pid\": {pid}, \"log\": {log}}}")).await,
                None => text(socket, "503 Service Unavailable", "too many processes\n").await,
            }
        }
        ("POST", "/api/send") => {
            let num = |k| query(q, k).and_then(|v| v.parse::<i32>().ok());
            let length = header(head, b"content-length")
                .and_then(|v| core::str::from_utf8(v).ok()?.parse::<usize>().ok())
                .unwrap_or(0);
            if length > SEND_MAX {
                return text(socket, "413 Content Too Large", "at most 4 KiB\n").await;
            }
            let mut body = buf[head_end..filled].to_vec();
            body.truncate(length);
            while body.len() < length {
                let mut chunk = [0u8; 512];
                let n = socket
                    .read(&mut chunk[..(length - body.len()).min(512)])
                    .await?;
                if n == 0 {
                    return Ok(());
                }
                body.extend_from_slice(&chunk[..n]);
            }
            let msg = procs::Msg::new(
                num("what").unwrap_or(0),
                num("arg").unwrap_or(0),
                (!body.is_empty()).then(|| String::from_utf8_lossy(&body).into_owned()),
            );
            let pid = num("pid").map(|p| p as u32);
            let sent = match pid {
                // a touch: to the window under it
                None if (-4..=-2).contains(&msg.what) => {
                    crate::touch::send(msg.what, msg.arg, msg.at)
                }
                _ => procs::send(pid, msg),
            };
            match sent {
                Ok(pid) => text(socket, "200 OK", &format!("sent to {pid}\n")).await,
                Err(e) => text(socket, "404 Not Found", &format!("{e}\n")).await,
            }
        }
        ("POST", "/api/front") => {
            // (the screen on, to see it)
            wake();
            let pid = query(q, "pid").and_then(|v| v.parse::<u32>().ok());
            let anim = match query(q, "anim") {
                None => Some(ferrite_wm::Anim::Slide),
                Some(a) => ferrite_wm::Anim::by_name(a),
            };
            let (Some(pid), Some(anim)) = (pid, anim) else {
                return text(
                    socket,
                    "400 Bad Request",
                    "POST /api/front?pid=N[&anim=slide|fade|scale|none]\n",
                )
                .await;
            };
            if crate::display::raise(pid, anim) {
                text(socket, "200 OK", &format!("{pid} in front\n")).await
            } else {
                text(socket, "404 Not Found", "no such app window\n").await
            }
        }
        ("POST", "/api/recents") => {
            if crate::display::recents() {
                text(socket, "200 OK", "recent apps\n").await
            } else {
                text(socket, "404 Not Found", "no app\n").await
            }
        }
        ("POST", "/api/stop") => {
            procs::kill(query(q, "pid").and_then(|v| v.parse().ok()));
            text(socket, "200 OK", "stopping\n").await
        }
        ("POST", "/api/boot") => {
            let id = query(q, "app").unwrap_or("");
            let r = if id.is_empty() {
                storage::remove(storage::DIR, storage::BOOT_FILE).await.map(|_| ())
            } else if apps::valid_id(id) {
                storage::write(storage::DIR, storage::BOOT_FILE, id.as_bytes()).await
            } else {
                return text(socket, "400 Bad Request", "bad package id\n").await;
            };
            match r {
                Ok(()) => text(socket, "200 OK", "saved\n").await,
                Err(e) => text(socket, "500 Internal Server Error", &format!("{e}\n")).await,
            }
        }
        ("GET", "/api/storage") => text(socket, "200 OK", &storage::report()).await,
        ("POST", "/api/storage/format") => {
            if query(q, "confirm") != Some("erase") {
                return text(
                    socket,
                    "400 Bad Request",
                    "everything on USERDATA is lost: ask with ?confirm=erase\n",
                )
                .await;
            }
            // the phone: volume up on it first (the HAL's rule)
            if !storage::confirm().await {
                return text(
                    socket,
                    "409 Conflict",
                    "not confirmed on the phone (volume up): USERDATA left as it was
",
                )
                .await;
            }
            match storage::format().await {
                Ok(report) => text(socket, "200 OK", &report).await,
                Err(report) => text(socket, "409 Conflict", &report).await,
            }
        }
        ("POST", "/api/restart") => {
            let mode = if query(q, "fastboot").is_some_and(|v| v == "1") {
                LOADER
            } else {
                crate::hal::BootMode::Normal
            };
            text(socket, "200 OK", "restarting\n").await?;
            procs::restart(mode);
            Ok(())
        }
        ("PUT" | "POST", "/api/firmware") => {
            let early = buf[head_end..filled].to_vec();
            let length = header(head, b"content-length")
                .and_then(|v| core::str::from_utf8(v).ok()?.parse::<usize>().ok());
            let want = header(head, b"x-crc32")
                .and_then(|v| u32::from_str_radix(core::str::from_utf8(v).ok()?, 16).ok());
            let expect =
                header(head, b"expect").is_some_and(|v| v.eq_ignore_ascii_case(b"100-continue"));
            firmware(socket, length, want, expect, &early).await
        }
        ("GET", _) => text(socket, "404 Not Found", &usage()).await,
        _ => text(socket, "405 Method Not Allowed", &usage()).await,
    }
}

/// `PUT /api/packages/<id>[?grant=1]`: the body read, checked (a module of
/// package `id` that links with what it requires), saved; with `grant=1`
/// the permissions it asks for allowed (`fr run --host` showed them and
/// their reasons; else the launcher asks the user at its first start).
async fn install(
    socket: &mut TcpSocket<'_>,
    id: &str,
    length: Option<usize>,
    expect: bool,
    early: &[u8],
    grant: bool,
) -> TcpResult<()> {
    if !apps::valid_id(id) {
        return text(socket, "400 Bad Request", "bad package id ([a-z0-9._-])\n").await;
    }
    let Some(length) = length else {
        return text(socket, "411 Length Required", "send a Content-Length\n").await;
    };
    if !(1..=apps::MODULE_MAX).contains(&length) {
        return text(socket, "413 Content Too Large", "at most 8 MiB\n").await;
    }
    if expect {
        write_all(socket, b"HTTP/1.1 100 Continue\r\n\r\n").await?;
    }
    let mut body = alloc::vec![0u8; length];
    let mut done = early.len().min(length);
    body[..done].copy_from_slice(&early[..done]);
    while done < length {
        let n = socket.read(&mut body[done..]).await?;
        if n == 0 {
            return Ok(());
        }
        done += n;
    }
    let checked = (|| {
        let m = ferrite_format::Module::read(&body).map_err(|e| format!("not a module ({e:?})"))?;
        if m.str(m.name) != id {
            return Err(format!("the module is package {}, not {id}", m.str(m.name)));
        }
        let mods = apps::modules(id, Some((id, &body)))?;
        apps::link(mods).map(|_| m)
    })();
    let m = match checked {
        Ok(m) => m,
        Err(e) => return text(socket, "400 Bad Request", &format!("{e}\n")).await,
    };
    match storage::write(storage::PACKAGES, &apps::file_name(id), &body).await {
        Ok(()) => {
            say!("net: installed {id} ({length} bytes)");
            if grant {
                apps::grant_all(id, &m);
            }
            if let Err(e) = apps::prepare_base() {
                say!("net: the framework's base: {e}");
            }
            procs::packages_changed(id, false);
            text(socket, "200 OK", "installed\n").await
        }
        Err(e) => text(socket, "500 Internal Server Error", &format!("{e}\n")).await,
    }
}

/// uart_boot's saved application: `ferrite/ferrite.bin`, a 16-byte header
/// (`EXYNBOOT`, length, CRC-32) then the image (uart_boot `cache.rs`, keep
/// in sync); a `.bin` has the zImage magic at 0x24.
const FIRMWARE_DIR: &str = "ferrite";
const FIRMWARE_FILE: &str = "ferrite.bin";
const FIRMWARE_OLD: &str = "ferrite.old";
const FIRMWARE_MAX: usize = 64 << 20;
const ZIMAGE_MAGIC_AT: usize = 0x24;
const ZIMAGE_MAGIC: u32 = 0x016f_2818;

/// CRC-32 as zlib computes it.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// `PUT /api/firmware`: the body checked (length, CRC if sent, zImage
/// magic) and saved for uart_boot, the old one kept.
async fn firmware(
    socket: &mut TcpSocket<'_>,
    length: Option<usize>,
    want: Option<u32>,
    expect: bool,
    early: &[u8],
) -> TcpResult<()> {
    let Some(length) = length.filter(|&n| n > ZIMAGE_MAGIC_AT + 4 && n <= FIRMWARE_MAX) else {
        return text(
            socket,
            "400 Bad Request",
            "a .bin with a Content-Length, at most 64 MiB\n",
        )
        .await;
    };
    if expect {
        write_all(socket, b"HTTP/1.1 100 Continue\r\n\r\n").await?;
    }
    let mut file = alloc::vec![0u8; 16 + length];
    let image = &mut file[16..];
    let mut done = early.len().min(length);
    image[..done].copy_from_slice(&early[..done]);
    while done < length {
        let n = socket.read(&mut image[done..]).await?;
        if n == 0 {
            return Ok(());
        }
        done += n;
    }
    let crc = crc32(image);
    if want.is_some_and(|w| w != crc) {
        return text(socket, "400 Bad Request", "CRC mismatch\n").await;
    }
    let magic = u32::from_le_bytes(
        image[ZIMAGE_MAGIC_AT..ZIMAGE_MAGIC_AT + 4]
            .try_into()
            .unwrap(),
    );
    if magic != ZIMAGE_MAGIC {
        return text(
            socket,
            "400 Bad Request",
            "no zImage magic at 0x24: send a .bin\n",
        )
        .await;
    }
    file[..8].copy_from_slice(b"EXYNBOOT");
    file[8..12].copy_from_slice(&(length as u32).to_le_bytes());
    file[12..16].copy_from_slice(&crc.to_le_bytes());
    if let Some(old) = storage::read(FIRMWARE_DIR, FIRMWARE_FILE, FIRMWARE_MAX + 16).await
        && let Err(e) = storage::write_owned(FIRMWARE_DIR, FIRMWARE_OLD, old).await
    {
        return text(
            socket,
            "500 Internal Server Error",
            &format!("backup: {e}\n"),
        )
        .await;
    }
    match storage::write_owned(FIRMWARE_DIR, FIRMWARE_FILE, file).await {
        Ok(()) => {
            say!(
                "net: firmware saved ({length} bytes, CRC {crc:08x}); the old one is {FIRMWARE_DIR}/{FIRMWARE_OLD}"
            );
            let msg =
                format!("saved {FIRMWARE_DIR}/{FIRMWARE_FILE}, {length} bytes, CRC {crc:08x}\n");
            text(socket, "200 OK", &msg).await
        }
        Err(e) => text(socket, "500 Internal Server Error", &format!("{e}\n")).await,
    }
}

fn status_json() -> String {
    let list: Vec<String> = procs::list()
        .iter()
        .map(|p| {
            format!(
                "{{\"pid\": {}, \"app\": {}, \"core\": {}, \"running\": {}, \"steps\": {}, \"busy_us\": {}, \"threads\": {}, \"vm_threads\": {}, \"isolates\": {}, \"result\": {}}}",
                p.pid,
                json_str(&p.app),
                p.core,
                p.running,
                p.steps,
                p.busy_us,
                p.threads[0],
                p.threads[1],
                p.threads[2],
                json_str(&p.result)
            )
        })
        .collect();
    let apps: Vec<String> = crate::display::WM
        .lock()
        .apps()
        .iter()
        .map(|p| p.to_string())
        .collect();
    let heap = crate::hal::heap::stats();
    format!(
        "{{\"version\": \"{}\", \"processes\": [{}], \"apps\": [{}], \"touch\": {}, \"dropped\": {}, \"log\": {}, \"heap\": {{\"used_kb\": {}, \"peak_kb\": {}, \"size_kb\": {}}}}}",
        crate::version::get(),
        list.join(", "),
        apps.join(", "),
        crate::touch::stats_json(),
        procs::DROPPED.load(core::sync::atomic::Ordering::Relaxed),
        out::position(),
        heap.used / 1024,
        heap.peak / 1024,
        heap.size / 1024,
    )
}

async fn packages_json() -> String {
    let installed = storage::list(storage::PACKAGES).await.unwrap_or_default();
    let mut s = String::from("{\"installed\": [");
    let mut first = true;
    for (name, size) in installed {
        let Some(id) = name.strip_suffix(".frx") else {
            continue;
        };
        if !first {
            s.push_str(", ");
        }
        first = false;
        s.push_str(&format!("{{\"id\": {}, \"bytes\": {size}}}", json_str(id)));
    }
    s.push_str("], \"image\": [");
    let ids: Vec<String> = apps::bundled()
        .into_iter()
        .map(|(id, _)| json_str(&id))
        .collect();
    s.push_str(&ids.join(", "));
    let boot = storage::read(storage::DIR, storage::BOOT_FILE, 256)
        .await
        .map(|b| String::from_utf8_lossy(&b).trim().to_string())
        .unwrap_or_default();
    s.push_str(&format!("], \"boot\": {}}}", json_str(&boot)));
    s
}

/// The screen awake (an app run or brought in front over HTTP), and kept
/// on a while.
fn wake() {
    crate::buttons::touched();
    crate::display::set_asleep(false);
}
