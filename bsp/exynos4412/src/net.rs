//! WiFi (BCM4334 over SDIO), embassy-net with DHCP and an HTTP API, on CPU3.
//!
//! CPU0 at boot ([`start`]) reads the settings and the chip's files from
//! `system/` on USERDATA (`wifi.txt`: `ssid=`, `password=`, optional
//! `band=2.4|5`, `hostname=`; `wififw.bin`, `wifinv.txt`: the same files
//! uart_boot and ferrite-ui-xl use), powers the chip (the PMIC is on I2C0,
//! CPU0's) and starts CPU3, which joins as uart_boot does and serves:
//!
//! | Request | Does |
//! |---|---|
//! | `GET /api/status` | JSON: the firmware's version, the processes (running ones, the last ended ones: pid, app, instructions, result), the apps' windows (`apps`: pids, the one in front last) |
//! | `GET /api/screen[?scale=<n>]` | what the panel shows, a BMP (every `n`th pixel each way) |
//! | `GET /api/packages` | JSON: installed packages (id, bytes) and the image's |
//! | `PUT /api/packages/<id>` | installs a module (`.frx`): read, linked with what it requires (as a run would), saved |
//! | `DELETE /api/packages/<id>` | removes an installed one |
//! | `POST /api/run?app=<id>` | starts it as a new process (the others keep running); JSON `{"pid": n, "log": position}` |
//! | `POST /api/stop[?pid=<n>]` | ends that process (or every one) |
//! | `POST /api/send[?pid=<n>&what=<n>&arg=<n>]` | a message for that process's looper (default: the app in front, a touch the window under it; `what`, `arg` 0), the body its text (none if empty) |
//! | `POST /api/front?pid=<n>[&anim=slide\|fade\|scale\|none]` | puts that app's window in front (the window manager's `raise`; default: it slides in) |
//! | `POST /api/recents` | the recent apps (the apps as cards: a drag scrolls, a tap puts one in front); while they show, back to the app in front |
//! | `POST /api/boot?app=<id>` | the app to run at boot (`xxl/boot.txt`); empty: the image's |
//! | `GET /api/log?from=<position>` | the output since then (`out`); headers `X-Next` (the position after it), `X-Running` (the running pids) |
//! | `POST /api/restart[?fastboot=1]` | restarts the board |
//! | `PUT /api/firmware` | a firmware `.bin` saved as `ferrite/ferrite.bin`, which uart_boot boots (the one there before kept as `ferrite/ferrite.old`); optional `X-CRC32` |
//!
//! The processes run on CPU1-2 (`procs`: requests, their table and
//! mailboxes); this side only reads and writes storage (its lock) and that
//! shared state. A lost link isn't joined again.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::ptr::addr_of_mut;
use core::sync::atomic::{AtomicI32, AtomicPtr, AtomicU8, AtomicU32, AtomicU64, Ordering};

use embassy_net::tcp::TcpSocket;
use embassy_net::{Config, DhcpConfig, Stack, StackResources};
use embassy_time::{Duration, with_timeout};
use exynos_4412_rs::crypto::{self, Hmac};
use exynos_4412_rs::drivers::bcm4334::{self, Activity, Bcm4334, Error};
use exynos_4412_rs::drivers::gic::Gic;
use exynos_4412_rs::drivers::max77686::Max77686;
use exynos_4412_rs::drivers::power::BootMode;
use exynos_4412_rs::drivers::sdhci::Sdhci;
use exynos_4412_rs::drivers::timer::Mct;
use exynos_4412_rs::embassy::{self, wifi};
use exynos_4412_rs::smp;
use exynos_4412_rs::wpa::{self, Supplicant};
use exynos_4412_rs::{cpu, soc};

use crate::out::say;
use crate::{apps, out, procs, storage};

const CORE: usize = 3;
const WIFI_FILE: &str = "wifi.txt";
const FW_FILE: &str = "wififw.bin";
const NVRAM_FILE: &str = "wifinv.txt";
const DEFAULT_HOSTNAME: &str = "exynos";
const SCAN_TIMEOUT_MS: u64 = 20_000;
const JOIN_TIMEOUT_MS: u64 = 30_000;
/// Joins tried before WiFi is given up, and the pause between them.
const JOIN_TRIES: u32 = 3;
const RETRY_MS: u64 = 1000;
const COUNTS_PER_MS: u64 = soc::MCT_CLOCK_HZ as u64 / 1000;

const RX_FRAMES: usize = 16;
const TX_FRAMES: usize = 16;
const SOCKETS: usize = 6;
const HTTP_PORT: u16 = 80;
const SERVERS: usize = 2;
const SERVER_RX: usize = 32 * 1024;
const SERVER_TX: usize = 8 * 1024;
const HEAD_MAX: usize = 2048;
const TCP_TIMEOUT: Duration = Duration::from_secs(10);
const LINGER: Duration = Duration::from_secs(1);

static mut WIFI_STATE: wifi::State<RX_FRAMES, TX_FRAMES> = wifi::State::new();
static mut RESOURCES: StackResources<SOCKETS> = StackResources::new();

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
    pmic: Option<Max77686>,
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

/// Set once by CPU0 before CPU3 starts (leaked), only read after.
static SETTINGS: AtomicPtr<Settings> = AtomicPtr::new(core::ptr::null_mut());

fn settings() -> &'static Settings {
    let p = SETTINGS.load(Ordering::Acquire);
    assert!(!p.is_null(), "set before CPU3 starts");
    // SAFETY: a leaked Box, never written after it was set.
    unsafe { &*p }
}

/// `key=value` lines (uart_boot's `settings.rs` rules): `#` lines are
/// comments, `band` / `hostname` values may end in one.
fn parse(text: &[u8]) -> Settings {
    let mut s = Settings {
        ssid: String::new(),
        password: String::new(),
        band: 0,
        hostname: String::from(DEFAULT_HOSTNAME),
        firmware: &[],
        nvram: &[],
        pmic: None,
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
    s
}

// --- state shared with CPU0 -------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum State {
    Off = 0,
    Joining = 1,
    Up = 2,
    Failed = 3,
}

static STATE: AtomicU8 = AtomicU8::new(State::Off as u8);

/// What the join found (CPU3 writes, any core reads; `Device.Info`): the
/// signal (dBm) and channel of the access point, the chip's address (6
/// bytes, 0: not yet), the address DHCP gave (0: none).
static SIGNAL: AtomicI32 = AtomicI32::new(0);
static CHANNEL: AtomicU8 = AtomicU8::new(0);
static MAC: AtomicU64 = AtomicU64::new(0);
static IP: AtomicU32 = AtomicU32::new(0);

/// A fact about the WiFi (`Ferrite.Device.Info`'s `wifi...` and
/// `hostname` keys).
pub fn info(key: &str) -> Option<String> {
    let p = SETTINGS.load(Ordering::Acquire);
    // SAFETY: as `settings`: a leaked Box, never written after it was set.
    let s = (!p.is_null()).then(|| unsafe { &*p });
    let joined = CHANNEL.load(Ordering::Acquire) != 0;
    match key {
        "wifi" => Some(String::from(match STATE.load(Ordering::Acquire) {
            1 => "connecting",
            2 => "connected",
            3 => "failed",
            _ => "off",
        })),
        "wifi.ssid" => s.map(|s| s.ssid.clone()),
        "hostname" => Some(s.map_or(String::from(DEFAULT_HOSTNAME), |s| s.hostname.clone())),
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

/// Whether CPU3 serves (or is joining): CPU0 then stays up after a run.
pub fn active() -> bool {
    matches!(STATE.load(Ordering::Acquire), 1 | 2)
}

// --- bring-up -----------------------------------------------------------------------------------

/// CPU0 at boot, after storage, the GIC and `embassy::init`: reads the
/// settings, powers the chip, starts CPU3. Not fatal on any error.
pub fn start(pmic: Max77686, mct: Mct) {
    let Some(text) = storage::read(storage::SYSTEM_DIR, WIFI_FILE, 4096) else {
        say!("net: off (no {}/{WIFI_FILE})", storage::SYSTEM_DIR);
        return;
    };
    let mut s = parse(&text);
    if s.ssid.is_empty() {
        say!(
            "net: off ({}/{WIFI_FILE} names no network)",
            storage::SYSTEM_DIR
        );
        return;
    }
    let fw = storage::read(storage::SYSTEM_DIR, FW_FILE, 2 << 20);
    let nv = storage::read(storage::SYSTEM_DIR, NVRAM_FILE, 64 << 10);
    let (Some(fw), Some(nv)) = (fw, nv) else {
        say!(
            "net: off (no {0}/{FW_FILE} + {0}/{NVRAM_FILE})",
            storage::SYSTEM_DIR
        );
        return;
    };
    s.firmware = Box::leak(fw.into_boxed_slice());
    s.nvram = Box::leak(nv.into_boxed_slice());
    s.pmic = Some(pmic);
    SETTINGS.store(Box::leak(Box::new(s)), Ordering::Release);
    if let Err(e) = bcm4334::power_on(pmic, mct) {
        say!("net: chip power ERROR {e:?}");
        return;
    }
    STATE.store(State::Joining as u8, Ordering::Release);
    if let Err(e) = smp::start_cpu(CORE, cpu3) {
        say!("net: CPU{CORE} ERROR {e:?}");
        STATE.store(State::Failed as u8, Ordering::Release);
    }
}

fn report(activity: Activity) {
    match activity {
        Activity::Event(event)
            if event.code == bcm4334::EVENT_DEAUTH_IND
                || event.code == bcm4334::EVENT_DISASSOC_IND =>
        {
            say!("net: WiFi event {}, reason {}", event.code, event.reason);
        }
        Activity::Ignored(error) => say!("net: handshake frame ignored, {error:?}"),
        _ => {}
    }
}

struct Joined {
    chip: Bcm4334,
    supplicant: Supplicant,
    seed: u64,
}

/// The chip (powered) started, the named network joined, as uart_boot.
fn join(mct: Mct) -> Result<Option<Joined>, Error> {
    let s = settings();
    let begin = mct.count();
    let (mut chip, _rate) = Bcm4334::start(Sdhci::new()?, mct, bcm4334::HIGH_SPEED_MAX_HZ)?;
    chip.attach()?;
    chip.load_firmware(s.firmware, s.nvram)?;
    chip.start_firmware()?;
    chip.enable_host_wake()?;
    chip.disable_glomming()?;
    let mut address = [0; 32];
    chip.get_variable("cur_etheraddr", &mut address)?;
    let mut own = [0; 6];
    own.copy_from_slice(&address[..6]);
    let mut mac = [0; 8];
    mac[2..].copy_from_slice(&own);
    MAC.store(u64::from_be_bytes(mac), Ordering::Relaxed);
    chip.prepare_radio()?;

    struct Target {
        bssid: [u8; 6],
        rssi: i16,
        channel: u8,
        rsn: [u8; wpa::RSN_MAX],
        rsn_length: usize,
    }
    let mut target: Option<Target> = None;
    let mut pool = Hmac::new(&own).sign(&[&mct.count().to_le_bytes()[..]]);
    chip.scan(SCAN_TIMEOUT_MS, |bss, rsn| {
        pool = Hmac::new(&pool).sign(&[
            &mct.count().to_le_bytes()[..],
            &bss.bssid,
            &bss.rssi.to_le_bytes(),
        ]);
        let named = s.ssid.as_bytes() == &bss.ssid[..usize::from(bss.ssid_length)];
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
    })?;
    let Some(target) = target else {
        say!("net: network {} not found (or not in its band)", s.ssid);
        return Ok(None);
    };
    let key = crypto::wpa_key(s.password.as_bytes(), s.ssid.as_bytes());
    let mut nonce = [0; 32];
    crypto::prf(
        &pool,
        b"Init Counter",
        &mct.count().to_le_bytes(),
        &mut nonce,
    );
    let mut seed = [0; 8];
    crypto::prf(&pool, b"Stack seed", &mct.count().to_le_bytes(), &mut seed);
    let Some(mut supplicant) = Supplicant::new(
        key,
        own,
        target.bssid,
        &target.rsn[..target.rsn_length],
        nonce,
    ) else {
        say!("net: the access point asks for what this cannot do");
        return Ok(None);
    };
    chip.connect(s.ssid.as_bytes(), &mut supplicant, JOIN_TIMEOUT_MS, report)?;
    SIGNAL.store(i32::from(target.rssi), Ordering::Relaxed);
    CHANNEL.store(target.channel, Ordering::Release);
    say!(
        "net: joined {} in {} ms, channel {}, {} dBm",
        s.ssid,
        (mct.count() - begin) / COUNTS_PER_MS,
        target.channel,
        target.rssi
    );
    Ok(Some(Joined {
        chip,
        supplicant,
        seed: u64::from_le_bytes(seed),
    }))
}

fn cpu3(_core: usize) -> ! {
    Gic::new().init_this_cpu();
    cpu::enable_irq();
    let mct = Mct::new();
    let mut tries = 1;
    let joined = loop {
        match join(mct) {
            Ok(Some(j)) => break j,
            Ok(None) => {
                STATE.store(State::Failed as u8, Ordering::Release);
                cpu::halt()
            }
            // Started by uart_boot's POST /boot, the first join is refused
            // (JoinFailed, status 1): the access point still holds uart_boot's
            // association. The chip from reset again, a little later, joins.
            Err(e) if tries < JOIN_TRIES => {
                say!("net: WiFi ERROR {e:?}, trying again");
                tries += 1;
                bcm4334::power_off();
                let at = mct.count();
                while mct.count() - at < RETRY_MS * COUNTS_PER_MS {
                    core::hint::spin_loop();
                }
                let pmic = settings().pmic.expect("set with the settings");
                if let Err(e) = bcm4334::power_on(pmic, mct) {
                    say!("net: chip power ERROR {e:?}");
                    STATE.store(State::Failed as u8, Ordering::Release);
                    cpu::halt()
                }
            }
            Err(e) => {
                say!("net: WiFi ERROR {e:?}");
                STATE.store(State::Failed as u8, Ordering::Release);
                cpu::halt()
            }
        }
    };
    let mut dhcp = DhcpConfig::default();
    dhcp.hostname = settings().hostname.as_str().try_into().ok();
    // SAFETY: the only references to these, taken once, before any task runs.
    let (state, resources) = unsafe {
        (
            &mut *addr_of_mut!(WIFI_STATE),
            &mut *addr_of_mut!(RESOURCES),
        )
    };
    let (device, runner) = wifi::new(state, joined.chip, joined.supplicant, report);
    // `wifi::new` routes the host wake interrupt to CPU0: its task runs here.
    if let Some(eint) = bcm4334::HOST_WAKE.eint() {
        Gic::new().set_target(eint.irq(), CORE);
    }
    let (stack, net_runner) =
        embassy_net::new(device, Config::dhcpv4(dhcp), resources, joined.seed);
    embassy::run(|spawner| {
        spawner.spawn(wifi_task(runner).unwrap());
        spawner.spawn(net_task(net_runner).unwrap());
        spawner.spawn(dhcp_task(stack).unwrap());
        for _ in 0..SERVERS {
            spawner.spawn(http_task(stack).unwrap());
        }
    })
}

#[embassy_executor::task]
async fn wifi_task(runner: wifi::Runner<'static>) {
    let error = runner.run().await;
    STATE.store(State::Failed as u8, Ordering::Release);
    say!("net: WiFi stopped: {error:?}");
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
            IP.store(u32::from_be_bytes(c.address.address().octets()), Ordering::Relaxed);
            STATE.store(State::Up as u8, Ordering::Release);
            say!(
                "net: http://{}/ ({})",
                c.address.address(),
                settings().hostname
            );
        }
        stack.wait_config_down().await;
        IP.store(0, Ordering::Relaxed);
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

const USAGE: &str = "GET /api/status | /api/packages | /api/log?from=N | /api/screen[?scale=N]\n\
PUT /api/packages/<id> (a .frx) | DELETE /api/packages/<id>\n\
POST /api/run?app=<id> | /api/stop[?pid=N] | /api/boot?app=<id> | /api/restart[?fastboot=1]\n\
POST /api/send[?pid=N&what=N&arg=N] (the body: the text)\n\
POST /api/front?pid=N[&anim=slide|fade|scale|none] (an app's window in front)\n\
POST /api/recents (the recent apps; again: back)\n\
PUT /api/firmware (a .bin: saved for uart_boot)\n\
POST /api/gpu?on=0|1 (frames by the GPU or in software)\n";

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
        ("GET", "/api/packages") => json(socket, &packages_json()).await,
        ("GET", "/api/screen") => {
            let scale = query(q, "scale").and_then(|v| v.parse().ok()).unwrap_or(1);
            match crate::display::screenshot(scale) {
                Some(bmp) => answer(socket, "200 OK", "image/bmp", "", &bmp).await,
                None => text(socket, "404 Not Found", "no display\n").await,
            }
        }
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
            install(socket, &id, length, expect, &early).await
        }
        ("DELETE", _) if path.starts_with(PKG) => {
            let id = &path[PKG.len()..];
            match storage::remove(storage::PACKAGES, &apps::file_name(id)) {
                Ok(true) => text(socket, "200 OK", "removed\n").await,
                Ok(false) => text(socket, "404 Not Found", "not installed\n").await,
                Err(e) => text(socket, "500 Internal Server Error", &format!("{e}\n")).await,
            }
        }
        ("POST", "/api/gpu") => {
            let on = query(q, "on") != Some("0");
            crate::display::GPU.store(on, core::sync::atomic::Ordering::Relaxed);
            crate::display::REDRAW.store(true, core::sync::atomic::Ordering::Relaxed);
            procs::FRAME.signal(());
            text(socket, "200 OK", if on { "gpu on\n" } else { "gpu off\n" }).await
        }
        ("POST", "/api/run") => {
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
                None if (-4..=-2).contains(&msg.what) => crate::touch::send(msg.what, msg.arg, msg.at),
                _ => procs::send(pid, msg),
            };
            match sent {
                Ok(pid) => text(socket, "200 OK", &format!("sent to {pid}\n")).await,
                Err(e) => text(socket, "404 Not Found", &format!("{e}\n")).await,
            }
        }
        ("POST", "/api/front") => {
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
                storage::remove(storage::DIR, storage::BOOT_FILE).map(|_| ())
            } else if apps::valid_id(id) {
                storage::write(storage::DIR, storage::BOOT_FILE, id.as_bytes())
            } else {
                return text(socket, "400 Bad Request", "bad package id\n").await;
            };
            match r {
                Ok(()) => text(socket, "200 OK", "saved\n").await,
                Err(e) => text(socket, "500 Internal Server Error", &format!("{e}\n")).await,
            }
        }
        ("POST", "/api/restart") => {
            let mode = if query(q, "fastboot").is_some_and(|v| v == "1") {
                BootMode::Fastboot
            } else {
                BootMode::Normal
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

/// `PUT /api/packages/<id>`: the body read, checked (a module of package
/// `id` that links with what it requires), saved.
async fn install(
    socket: &mut TcpSocket<'_>,
    id: &str,
    length: Option<usize>,
    expect: bool,
    early: &[u8],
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
        apps::link(mods).map(|_| ())
    })();
    if let Err(e) = checked {
        return text(socket, "400 Bad Request", &format!("{e}\n")).await;
    }
    match storage::write(storage::PACKAGES, &apps::file_name(id), &body) {
        Ok(()) => {
            say!("net: installed {id} ({length} bytes)");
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
    if let Some(old) = storage::read(FIRMWARE_DIR, FIRMWARE_FILE, FIRMWARE_MAX + 16)
        && let Err(e) = storage::write(FIRMWARE_DIR, FIRMWARE_OLD, &old)
    {
        return text(
            socket,
            "500 Internal Server Error",
            &format!("backup: {e}\n"),
        )
        .await;
    }
    match storage::write(FIRMWARE_DIR, FIRMWARE_FILE, &file) {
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
                "{{\"pid\": {}, \"app\": {}, \"core\": {}, \"running\": {}, \"steps\": {}, \"result\": {}}}",
                p.pid,
                json_str(&p.app),
                p.core,
                p.running,
                p.steps,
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
    format!(
        "{{\"version\": \"{}\", \"processes\": [{}], \"apps\": [{}], \"touch\": {}, \"dropped\": {}, \"log\": {}}}",
        crate::version::get(),
        list.join(", "),
        apps.join(", "),
        crate::touch::stats_json(),
        procs::DROPPED.load(core::sync::atomic::Ordering::Relaxed),
        out::position()
    )
}

fn packages_json() -> String {
    let installed = storage::list(storage::PACKAGES).unwrap_or_default();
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
        .map(|b| String::from_utf8_lossy(&b).trim().to_string())
        .unwrap_or_default();
    s.push_str(&format!("], \"boot\": {}}}", json_str(&boot)));
    s
}
