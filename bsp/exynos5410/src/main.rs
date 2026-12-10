//! ferrite on the Galaxy S4 (GT-I9500, Exynos 5410): docs/plan.md, "The
//! second board". Started by SBOOT (or the HAL's uart_boot) as a kernel.
//!
//! CPU0 (the A15 cluster's core 0; the A7s stay off) mounts USERDATA
//! (`storage`) and starts CPU1-2 for apps, which run as processes (`procs`,
//! `process`: each its own VM in a task of the core's embassy executor),
//! as on the tablet; their output goes to the console (UART2) and the log
//! ring. At boot it starts the app `xxl/boot.txt` names, else the image's
//! (build.rs). A package resolves to the installed module, else the
//! image's (`apps`). The screen (`screen`: the panel, FIMD1's windows;
//! `display`: the tablet's window manager and surfaces, frames played in
//! software until the GPU's player comes) shows the status bar over the
//! apps and the launcher under them, as on the tablet; touches and the keys
//! under the screen come through `input`; the network (`net`, CPU3),
//! sound (`audio`), the battery, the power and volume keys and standby
//! (`buttons`, `screen::standby`). The GPU: not yet (the plan's step 6).
//!
//! CPU0 itself keeps the console's keys and restarts ([`keys_task`]):
//! keys go to the app in front; uartboot's restart byte (0x18) restarts
//! the phone, Ctrl+S prints the screen (a BMP, every 8th pixel, in base64
//! between `SCREEN` and `END`: `tools/screen5410.py`), and while no app
//! runs `r` restarts it, `d` into download mode. Without the network and
//! the screen the phone restarts 15 s after the last app ends (SBOOT then
//! boots uart_boot from BOOT).

#![no_std]
#![no_main]
// The shared modules (`bsp/common/`) hold more than the phone uses until
// the rest of the board comes (the plan's steps 5-6).
#![allow(dead_code)]

extern crate alloc;

#[path = "../../common/apps.rs"]
mod apps;
mod audio;
#[path = "../../common/battery.rs"]
mod battery;
mod buttons;
#[path = "../../common/clock.rs"]
mod clock;
#[path = "../../common/display.rs"]
mod display;
mod dvfs;
#[path = "../../common/files.rs"]
mod files;
mod framebuffer;
mod fuel;
#[path = "../../common/gpu.rs"]
mod gpu;
mod gpu_hw;
mod hal;
mod input;
#[path = "../../common/net.rs"]
mod net;
#[path = "../../common/out.rs"]
mod out;
#[path = "../../common/process.rs"]
mod process;
#[path = "../../common/procs.rs"]
mod procs;
#[path = "../../common/random.rs"]
mod random;
mod sampler;
mod screen;
#[path = "../../common/settings.rs"]
mod settings;
#[path = "../../common/standby.rs"]
mod standby;
mod storage;
#[path = "../../common/version.rs"]
mod version;
#[cfg(feature = "user")]
#[path = "../../common/userland.rs"]
mod userland;
mod vibrator;
mod wifi;
// (the shared code's name for the touch screen's module)
use input as touch;

use alloc::format;
use alloc::string::{String, ToString};

use embassy_time::{Duration, Instant, Timer};
use exynos_5410_rs::drivers::gic::Gic;
use exynos_5410_rs::drivers::hsi2c::{self, Hsi2c};
use exynos_5410_rs::drivers::mct::Mct;
use exynos_5410_rs::drivers::pmu::{self, BootMode};
use exynos_5410_rs::asv::Asv;
use exynos_5410_rs::{BootArgs, chipid, console, cpu, cpufreq, embassy, heap, irq, mmu, pstore, smp, soc};

use out::say;
use process::{CLIPBOARD, LAUNCHER, STATUS_BAR, control_task};

/// The A15s' clock (the user's choice, 2026-12-03; SBOOT leaves 800 MHz):
/// set only if this chip runs it on no more than SBOOT's voltage.
const MHZ: u32 = 1100;

exynos_5410_rs::entry!(main);
exynos_5410_rs::global_heap!();

fn main(_args: BootArgs) -> ! {
    // no `say!` before the heap and the MMU: it allocates and takes a lock
    exynos_5410_rs::println!(
        "\nferrite-xxl {} on the Exynos 5410, image app {}",
        version::get(),
        env!("FERRITE_APP_ID")
    );
    let mct = Mct::new();
    mct.start();
    mmu::enable();
    match heap::init() {
        Ok(size) => say!("heap: {} MiB", size >> 20),
        Err(e) => stop(&format!("heap::init: {e:?}")),
    }
    // what the previous program left (a HAL test's report: `user_test`)
    // read, not taken: cleared once saved below, so a boot that stops before keeps it
    let previous = pstore::read().map(<[u8]>::to_vec);
    if let Some(text) = &previous {
        say!("pstore: the previous program's report:");
        for line in String::from_utf8_lossy(text).lines() {
            say!("| {line}");
        }
    }
    // the PMIC's bus (S2MPS11: the RTC, the supplies)
    Hsi2c::new(soc::PMIC_I2C).init(hsi2c::DEFAULT_SPEED_HZ);
    let ceiling = cpufreq::init();
    say!(
        "Exynos 5410 rev {:#x}, CPU0 at {} MHz (ceiling {ceiling:?})",
        chipid::revision(),
        cpufreq::arm_hz() / 1_000_000
    );
    cpu::start_cycle_counter();
    // each rate at this chip's voltage (the ASV table's, at most SBOOT's)
    let asv = Asv::read();
    match cpufreq::enable_voltage_scaling(&asv) {
        Ok(s) => say!("cpufreq: voltage scaling, {} -> {} mV", s.boot_uv / 1000, s.now_uv / 1000),
        Err(e) => say!("cpufreq: no voltage scaling: {e:?}"),
    }
    // past SBOOT's rate where this chip needs no more than SBOOT's voltage
    // (the ceiling of `dvfs`' governor, which starts here)
    match cpufreq::raise_ceiling(MHZ).and_then(|_| cpufreq::set_mhz(MHZ)) {
        Ok(()) => say!(
            "cpufreq: {} MHz at {} mV",
            cpufreq::arm_hz() / 1_000_000,
            cpufreq::arm_microvolts() / 1000
        ),
        Err(e) => say!("cpufreq: {MHZ} MHz not set: {e:?}"),
    }
    // the GPU's voltage for its rate, the rates by load (`dvfs`)
    dvfs::init(&asv);

    clock::init();
    storage::init();
    // the report kept on USERDATA too (`GET /api/pstore`): a boot whose log is lost loses it not
    if let Some(text) = &previous {
        match storage::write(storage::DIR, storage::PSTORE_FILE, text).wait() {
            Ok(()) => pstore::clear(),
            Err(e) => say!("pstore: not saved: {e}"),
        }
    }
    settings::load();
    apps::load_grants();
    irq::init();
    embassy::init();
    // the eMMC's transfers awaited on its interrupt (`files::storage_task`)
    irq::register(exynos_5410_rs::drivers::mmc::IRQ, exynos_5410_rs::drivers::mmc::on_interrupt);
    // the console buffered: a line printed is copied into the HAL's ring and the UART's
    // interrupt (CPU0) sends it, instead of the printing core waiting 87 us a byte (a
    // process's `Debug.Log` held its core ~3 ms); the keys still read polled (`keys_task`)
    exynos_5410_rs::console::buffer_console();
    let panel = screen::init().inspect_err(|e| say!("display: {e}")).ok();
    if panel.is_some() {
        input::init();
    }
    irq::enable();
    // WiFi and the HTTP API on CPU3
    net::start(wifi::Power, mct);

    let boot = storage::read(storage::DIR, storage::BOOT_FILE, 256).wait()
        .map(|b| String::from_utf8_lossy(&b).trim().to_string())
        .filter(|id| apps::valid_id(id))
        .unwrap_or_else(apps::default_app);
    for core in procs::CORES {
        if let Err(e) = smp::start_cpu(core, process_core) {
            stop(&format!("CPU{core}: {e:?}"));
        }
    }
    // the status bar and the launcher (installed, or the image's), then
    // the app
    if panel.is_some() {
        for system in [STATUS_BAR, LAUNCHER] {
            if boot != system {
                procs::run(system);
            }
        }
    }
    procs::run(&boot);
    let screen = panel.is_some();
    embassy::run(|spawner| {
        spawner.spawn(files::storage_task().unwrap());
        spawner.spawn(keys_task(screen).unwrap());
        spawner.spawn(dvfs::task().unwrap());
        spawner.spawn(audio::task(settings::volume()).unwrap());
        spawner.spawn(vibrator::task().unwrap());
        if let Some(d) = panel {
            spawner.spawn(display::task(d).unwrap());
        }
        if screen {
            spawner.spawn(input::task().unwrap());
            spawner.spawn(buttons::task().unwrap());
        }
    })
}

/// CPU1 and CPU2: an executor for processes, the first task the one
/// receiving this core's runs.
fn process_core(core: usize) -> ! {
    Gic::new().init_this_cpu();
    irq::enable();
    cpu::start_cycle_counter();
    embassy::run(|spawner| spawner.spawn(control_task(spawner, core).unwrap()))
}

/// `Ferrite.System` on the phone: the packages, the processes, the window
/// manager.
struct BoardSystem;

impl ferrite_vm::System for BoardSystem {
    fn start(&self, id: &str) -> Option<u32> {
        if let Some(pid) = procs::running_app(id) {
            display::raise(pid, ferrite_wm::Anim::Scale);
            return Some(pid);
        }
        if !apps::apps().iter().any(|a| a.0 == id) {
            return None;
        }
        let pid = procs::run(id)?;
        display::expect(pid, ferrite_wm::Anim::Scale);
        Some(pid)
    }

    fn front(&self, pid: u32) -> bool {
        display::raise(pid, ferrite_wm::Anim::Scale)
    }

    fn home(&self) {
        display::home();
    }

    fn recents(&self) {
        display::recents();
    }

    fn to_back(&self, pid: u32) -> bool {
        display::focus() == Some(pid) && display::home()
    }

    fn info(&self, key: &str) -> Option<String> {
        match key {
            "time.source" => Some(String::from(clock::source())),
            "time.synced" => clock::synced().map(|s| s.to_string()),
            k if k.starts_with("battery.") => battery::info(k),
            "device.model" => Some(String::from("Samsung Galaxy S4 (GT-I9500)")),
            "device.cpu" => Some(String::from("Samsung Exynos 5410, 4 × Cortex-A15")),
            "device.mhz" => Some((cpufreq::arm_hz() / 1_000_000).to_string()),
            "device.gpu" => Some(String::from("PowerVR SGX544MP3")),
            "device.firmware" => Some(String::from(version::get())),
            // the status bar's strip, in units
            "statusbar.height" => Some((screen::BAR_HEIGHT / display::DENSITY).to_string()),
            "device.uptime" => Some(Instant::now().as_secs().to_string()),
            // KiB: the RAM, the system's heap (the apps' VMs live in it)
            // and what is used of it
            "memory.total" => Some((soc::DRAM_SIZE / 1024).to_string()),
            "memory.heap" => Some((heap::stats().size / 1024).to_string()),
            "memory.used" => Some((heap::stats().used / 1024).to_string()),
            // KiB: USERDATA's size, free, the system's files
            k if k.starts_with("storage.") => storage::info(k),
            _ => net::info(key),
        }
    }

    fn packages(&self) -> alloc::vec::Vec<String> {
        apps::ids()
    }

    fn package(&self, id: &str) -> Option<ferrite_vm::PackageInfo> {
        apps::info(id)
    }

    fn uninstall(&self, id: &str) -> Result<(), String> {
        apps::uninstall(id)
    }

    fn stop(&self, id: &str) -> u32 {
        apps::stop(id)
    }

    fn set_permission(&self, id: &str, bit: u32, allowed: bool) -> bool {
        apps::set_permission(id, bit, allowed)
    }

    fn notify(&self, pid: u32, id: i32, title: &str, text: &str) -> bool {
        process::notify(pid, id, title, text)
    }

    fn cancel_notification(&self, pid: u32, id: Option<i32>) {
        process::cancel_notification(pid, id);
    }

    fn notifications(&self) -> alloc::vec::Vec<ferrite_vm::Notification> {
        process::notifications()
    }

    fn open_notification(&self, app: &str, id: i32) -> bool {
        process::take_notification(app, id, true)
    }

    fn dismiss_notification(&self, app: &str, id: i32) {
        process::take_notification(app, id, false);
    }

    fn expand_bar(&self, pid: u32, rows: u32) -> bool {
        display::expand_bar(pid, rows)
    }

    fn power(&self, _pid: u32, off: bool) -> bool {
        buttons::ask(off)
    }

    fn clipboard(&self) -> Option<String> {
        let c = CLIPBOARD.lock();
        (!c.is_empty()).then(|| c.clone())
    }

    fn set_clipboard(&self, text: &str) -> bool {
        *CLIPBOARD.lock() = String::from(text);
        true
    }

    fn sound_load(&self, pid: u32, pcm: ferrite_audio::Pcm) -> u32 {
        process::sound_load(pid, pcm)
    }

    fn sound_unload(&self, pid: u32, sound: u32) {
        process::sound_unload(pid, sound);
    }

    fn sound_play(&self, pid: u32, sound: u32, volume: f32, looping: bool) -> u32 {
        process::sound(pid, sound).map_or(0, |pcm| audio::play(pid, &pcm, volume, looping))
    }

    fn send(&self, to: u32, what: i32, arg: i32, text: Option<&str>) -> bool {
        process::send_message(to, what, arg, text)
    }

    fn log(&self, pid: u32, text: &str) {
        process::log(pid, text);
    }

    fn binder(&self, pid: u32, call: ferrite_abi::binder::Call) -> ferrite_abi::msg::Answer {
        procs::binder(pid, call)
    }

    fn sound_stop(&self, pid: u32, id: u32) {
        audio::stop(pid, id);
    }

    fn sound_playing(&self, id: u32) -> bool {
        audio::playing(id)
    }

    fn http_start(&self, pid: u32, id: u32, request: ferrite_net::Request) -> bool {
        net::http_start(pid, id, request)
    }

    fn http_cancel(&self, pid: u32, id: u32) {
        net::http_cancel(pid, id);
    }

    fn has_vibrator(&self) -> bool {
        vibrator::present()
    }

    fn vibrate(&self, _pid: u32, ms: u32) {
        vibrator::vibrate(ms);
    }

    fn setting(&self, key: &str) -> Option<String> {
        settings::get(key)
    }

    fn set_setting(&self, key: &str, value: &str) -> bool {
        settings::set(key, value)
    }

    fn wall_offset_us(&self) -> i64 {
        clock::offset_us()
    }
}

static SYSTEM: BoardSystem = BoardSystem;

/// CPU0: the console's keys and a restart asked for (`procs`) every 50 ms;
/// without the network or a `screen`, a restart 15 s after the last app
/// has ended (SBOOT then boots uart_boot).
#[embassy_executor::task]
async fn keys_task(screen: bool) {
    let mut idle_since: Option<Instant> = None;
    let mut decoder = ferrite_wm::keys::Decoder::new();
    loop {
        keys(&mut decoder);
        clock::service();
        settings::service();
        battery::service();
        if let Some(mode) = procs::restart_requested() {
            restart(mode);
        }
        if !net::active() && !screen && procs::running() == 0 {
            let since = *idle_since.get_or_insert_with(|| {
                say!("r: restart, d: download mode (restart in 15 s)");
                Instant::now()
            });
            if since.elapsed() >= Duration::from_secs(15) {
                restart(BootMode::Normal);
            }
        } else {
            idle_since = None;
        }
        Timer::after(Duration::from_millis(50)).await;
    }
}

/// The console's keys (a terminal's bytes: `ferrite_wm::keys::Decoder`)
/// to the newest process; Ctrl+X restarts, and with no app running `r`
/// restarts, `d` into download mode.
fn keys(decoder: &mut ferrite_wm::keys::Decoder) {
    let send = |k: i32| {
        let _ = procs::send(None, procs::Msg::new(-1, k, None));
    };
    while let Some(b) = console::uart().try_read_byte() {
        let idle = procs::running() == 0;
        match b {
            0x18 => restart(BootMode::Normal),
            0x13 => print_screen(8),
            b'r' if idle => restart(BootMode::Normal),
            b'd' if idle => restart(BootMode::Download),
            _ => decoder.feed(b, send),
        }
    }
    decoder.flush(send);
}

/// The screen as a BMP (`display::screenshot`, every `scale`th pixel) to
/// the console in base64, 76 characters a line, between `SCREEN <bytes>`
/// and `END`.
fn print_screen(scale: usize) {
    let Some(bmp) = display::screenshot(scale) else {
        say!("no screen");
        return;
    };
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    exynos_5410_rs::println!("SCREEN {}", bmp.len());
    for line in bmp.chunks(57) {
        let mut out = String::with_capacity(76);
        for c in line.chunks(3) {
            let n = c.iter().enumerate().fold(0u32, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
            for i in 0..4 {
                let ch = if i <= c.len() { ABC[(n >> (18 - 6 * i) & 63) as usize] } else { b'=' };
                out.push(ch as char);
            }
        }
        exynos_5410_rs::println!("{out}");
    }
    exynos_5410_rs::println!("END");
}

fn restart(mode: BootMode) -> ! {
    say!("restarting");
    console::flush();
    // (SBOOT's voltage back: the PMIC keeps it through a restart)
    let _ = cpufreq::disable_voltage_scaling();
    pmu::restart(mode)
}

fn stop(msg: &str) -> ! {
    say!("{msg}");
    console::flush();
    cpu::halt()
}
