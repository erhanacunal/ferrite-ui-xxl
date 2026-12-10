//! ferrite on the Exynos 4412 (docs/plan.md, phases 3-4).
//!
//! CPU0 mounts USERDATA (`storage`), starts the network on CPU3 (`net`:
//! WiFi + the HTTP API) and CPU1-2 for apps, which run as processes
//! (`procs`): each its own VM in a task (`process::process_task`) of the embassy
//! executor of the core it was placed on (the one with the fewest), which
//! runs a slice of instructions then yields to that core's others, with
//! `Debug.Print` / `Debug.Log` on the console and in the log ring (`out`;
//! lines tagged `[pid]` while several run), and messages from outside
//! handed to its looper (`procs::send`). At boot it starts the app
//! `xxl/boot.txt` names, else the image's (build.rs); then whatever
//! `POST /api/run` asks for. A package resolves to the installed module,
//! else the image's (`apps`).
//!
//! CPU0 itself keeps the keys and restarts ([`keys_task`]): the system's side.
//!
//! `FERRITE_MHZ` at build time sets the CPU clock first (U-Boot leaves 1000);
//! the `prof` feature prints the opcode profile. Keys on the console go to
//! the newest process (`what` -1); uartboot's restart byte (0x18) restarts
//! the board, and while no process runs `r` restarts it, `f` into
//! fastboot. Without the network the board restarts 15 s after the boot
//! app ends (uart_boot then boots its saved application), as before.

#![no_std]
#![no_main]

extern crate alloc;

#[path = "../../common/apps.rs"]
mod apps;
#[path = "../../common/files.rs"]
mod files;
mod fuel;
mod audio;
#[path = "../../common/clock.rs"]
mod clock;
#[path = "../../common/display.rs"]
mod display;
mod divide;
#[path = "../../common/gpu.rs"]
mod gpu;
mod gpu_hw;
mod screen;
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
#[path = "../../common/settings.rs"]
mod settings;
mod shaders;
#[path = "../../common/standby.rs"]
mod standby;
mod storage;
mod touch;
mod wifi;
#[path = "../../common/version.rs"]
mod version;
#[cfg(feature = "user")]
#[path = "../../common/userland.rs"]
mod userland;
#[path = "../../common/battery.rs"]
mod battery;
mod buttons;
mod hal;

use alloc::format;
use alloc::string::{String, ToString};

use embassy_time::{Duration, Instant, Timer};
use exynos_4412_rs::cpufreq;
use exynos_4412_rs::drivers::gic::Gic;
use exynos_4412_rs::drivers::i2c::{Bus, I2c};
use exynos_4412_rs::drivers::l2c::L2c;
use exynos_4412_rs::drivers::max77686::Max77686;
use exynos_4412_rs::drivers::power::{self, BootMode};
use exynos_4412_rs::drivers::timer::Mct;
use exynos_4412_rs::exceptions::ExceptionFrame;
use exynos_4412_rs::{BootArgs, console, cpu, embassy, heap, mmu, smp, soc};

use out::say;
use process::{CLIPBOARD, LAUNCHER, STATUS_BAR, control_task};


exynos_4412_rs::entry!(main);
exynos_4412_rs::global_heap!();

#[unsafe(no_mangle)]
extern "C" fn handle_irq(frame: &mut ExceptionFrame) {
    let gic = Gic::new();
    let Some(irq) = gic.acknowledge() else {
        return;
    };
    // the display's frame interrupt; CPU0's sampling timer; the MCT
    // (embassy time: every core's timers), the WiFi host wake, …
    #[cfg(feature = "user")]
    let user_tick = userland::on_interrupt(irq.id());
    #[cfg(not(feature = "user"))]
    let user_tick = false;
    if !user_tick
        && !screen::on_interrupt(irq.id())
        && !sampler::on_interrupt(irq.id(), frame)
        && !exynos_4412_rs::drivers::mmc::on_interrupt(irq.id())
    {
        embassy::on_interrupt(irq.id());
    }
    gic.end_of_interrupt(irq);
}

fn main(_args: BootArgs) -> ! {
    // no `say!` before the heap and the MMU: it allocates and takes a lock
    exynos_4412_rs::println!(
        "\nferrite-xxl {}, image app {}",
        version::get(),
        env!("FERRITE_APP_ID")
    );
    let mct = Mct::new();
    mct.start();
    mmu::enable();
    L2c::new().enable();
    match heap::init() {
        Ok(size) => say!("heap: {} MiB", size >> 20),
        Err(e) => stop(&format!("heap::init: {e:?}")),
    }
    let pmic_bus = I2c::new(Bus::I2c0);
    if let Err(e) = pmic_bus.init(400_000, 100) {
        say!("i2c0: {e:?}");
    }
    if let Some(mhz) = option_env!("FERRITE_MHZ") {
        set_clock(pmic_bus, mct, mhz.parse().unwrap_or(1000));
    }
    say!("CPU0 at {} MHz", cpufreq::arm_hz() / 1_000_000);
    cpu::start_cycle_counter();

    clock::init();
    let stored = storage::init();
    if stored {
        settings::load();
        apps::load_grants();
    }
    Gic::new().init();
    sampler::init();
    embassy::init();
    // the console buffered: a line printed is copied into the HAL's ring and the UART's
    // interrupt (CPU0) sends it, instead of the printing core waiting 87 us a byte (a
    // process's `Debug.Log` held its core ~3 ms); the keys still read polled (`keys_task`)
    embassy::uart::buffer_console();
    // the eMMC's transfers awaited on its interrupt (`files::storage_task`)
    exynos_4412_rs::drivers::mmc::init_interrupt();
    cpu::enable_irq();
    // the screen and touch: CPU0's tasks, apps' frames and input
    let panel = screen::init(mct, Max77686::new(pmic_bus))
        .inspect_err(|e| say!("display: {e}"))
        .ok();
    let touch = touch::init(Max77686::new(pmic_bus), mct)
        .inspect_err(|e| say!("touch: {e}"))
        .ok();
    // the sound's output, playing silence (its pop now)
    let sound = audio::init(Max77686::new(pmic_bus), settings::volume());
    // the settings from USERDATA, else CACHE's while it isn't formatted (`storage`)
    net::start(Max77686::new(pmic_bus), mct);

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
    for system in [STATUS_BAR, LAUNCHER] {
        if boot != system {
            procs::run(system);
        }
    }
    procs::run(&boot);
    embassy::run(|spawner| {
        spawner.spawn(files::storage_task().unwrap());
        spawner.spawn(keys_task().unwrap());
        spawner.spawn(buttons::task().unwrap());
        if sound {
            spawner.spawn(audio::task().unwrap());
        }
        if let Some(d) = panel {
            spawner.spawn(display::task(d).unwrap());
        }
        if let Some(t) = touch {
            spawner.spawn(touch::task(t).unwrap());
        }
    })
}

/// CPU1 and CPU2: an executor for processes, the first task the one
/// receiving this core's runs.
fn process_core(core: usize) -> ! {
    Gic::new().init_this_cpu();
    cpu::enable_irq();
    cpu::start_cycle_counter();
    embassy::run(|spawner| spawner.spawn(control_task(spawner, core).unwrap()))
}

/// `Ferrite.System` on the board: the packages, the processes, the window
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
            // the device (Settings' About)
            k if k.starts_with("battery.") => battery::info(k),
            "device.model" => Some(String::from("Exynos 4412 tablet")),
            "device.cpu" => Some(String::from("Samsung Exynos 4412, 4 × Cortex-A9")),
            "device.mhz" => Some((cpufreq::arm_hz() / 1_000_000).to_string()),
            "device.gpu" => Some(String::from("ARM Mali-400 MP4")),
            "device.firmware" => Some(String::from(version::get())),
            // the status bar's strip, in units
            "statusbar.height" => Some((screen::BAR_HEIGHT / display::DENSITY).to_string()),
            "device.uptime" => Some(Instant::now().as_secs().to_string()),
            // KiB: the RAM, the system's heap (the apps' VMs live in it)
            // and what is used of it
            "memory.total" => Some((soc::DRAM_SIZE / 1024).to_string()),
            "memory.heap" => Some((heap::stats().size / 1024).to_string()),
            "memory.used" => Some((heap::stats().used / 1024).to_string()),
            // KiB: USERDATA's size, free, the system's files (WiFi's,
            // the saved firmware)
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

    fn wall_offset_us(&self) -> i64 {
        clock::offset_us()
    }

    fn setting(&self, key: &str) -> Option<String> {
        settings::get(key)
    }

    fn set_setting(&self, key: &str, value: &str) -> bool {
        settings::set(key, value)
    }
}

static SYSTEM: BoardSystem = BoardSystem;

/// CPU0: the console's keys and a restart asked for (`procs`) every 50 ms;
/// without the network, a restart 15 s after the last process has ended
/// (uart_boot then boots its saved application).
#[embassy_executor::task]
async fn keys_task() {
    let mut idle_since: Option<Instant> = None;
    let mut decoder = ferrite_wm::keys::Decoder::new();
    loop {
        keys(&mut decoder);
        settings::service();
        clock::service();
        battery::service();
        if let Some(mode) = procs::restart_requested() {
            restart(mode);
        }
        if !net::active() && procs::running() == 0 {
            let since = *idle_since.get_or_insert_with(|| {
                say!("r: restart, f: fastboot (restart in 15 s)");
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

/// The console's keys: to the newest process (what -1, arg the byte);
/// uartboot's restart byte (0x18, `--reset`) restarts the board, and so do
/// `r` (`f`: into fastboot) while no process runs.
/// The console's keys (a terminal's bytes: `ferrite_wm::keys::Decoder`)
/// to the newest process; Ctrl+X restarts, and with no app running `r`
/// restarts, `f` into fastboot.
fn keys(decoder: &mut ferrite_wm::keys::Decoder) {
    let send = |k: i32| {
        let _ = procs::send(None, procs::Msg::new(-1, k, None));
    };
    while let Some(b) = console::uart().try_read_byte() {
        let idle = procs::running() == 0;
        match b {
            0x18 => restart(BootMode::Normal),
            b'r' if idle => restart(BootMode::Normal),
            b'f' if idle => restart(BootMode::Fastboot),
            _ => decoder.feed(b, send),
        }
    }
    decoder.flush(send);
}

fn set_clock(i2c: I2c, mct: Mct, mhz: u32) {
    match cpufreq::set_arm_mhz(Max77686::new(i2c), mct, mhz) {
        Ok(c) => say!(
            "CPU clock {} -> {} MHz, vdd_arm {} -> {} mV",
            c.from_hz / 1_000_000,
            c.to_hz / 1_000_000,
            c.from_microvolts / 1000,
            c.to_microvolts / 1000
        ),
        Err(e) => say!("CPU clock {mhz} MHz: {e:?}"),
    }
}

/// No network: `r` restarts, `f` restarts into fastboot, and after 15 s it
/// restarts anyway, so the board goes back to its saved application.
fn restart(mode: BootMode) -> ! {
    settings::save_now();
    say!("restarting");
    console::flush();
    power::restart(mode)
}

fn stop(msg: &str) -> ! {
    say!("{msg}");
    console::flush();
    cpu::halt()
}

