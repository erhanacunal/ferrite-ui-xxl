//! ferrite on the Exynos 4412 (docs/plan.md, phases 3-4).
//!
//! CPU0 mounts USERDATA (`storage`), starts the network on CPU3 (`net`:
//! WiFi + the HTTP API) and CPU1-2 for apps, which run as processes
//! (`procs`): each its own VM in a task ([`process_task`]) of the embassy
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

mod apps;
mod audio;
mod clock;
mod display;
mod divide;
mod gpu;
mod net;
mod out;
mod procs;
mod sampler;
mod settings;
mod shaders;
mod standby;
mod storage;
mod touch;
mod version;
mod battery;
mod buttons;

use alloc::format;
use alloc::string::{String, ToString};
use core::pin::Pin;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::task::Poll;

use embassy_executor::Spawner;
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
use ferrite_vm::{Fault, FaultAt, Heap, Host, Limits, Slice, Vm};

use out::say;

exynos_4412_rs::entry!(main);
exynos_4412_rs::global_heap!();

const COUNTS_PER_US: u64 = soc::MCT_CLOCK_HZ as u64 / 1_000_000;

#[unsafe(no_mangle)]
extern "C" fn handle_irq(frame: &mut ExceptionFrame) {
    let gic = Gic::new();
    let Some(irq) = gic.acknowledge() else {
        return;
    };
    // the display's frame interrupt; CPU0's sampling timer; the MCT
    // (embassy time: every core's timers), the WiFi host wake, …
    if !display::on_interrupt(irq.id()) && !sampler::on_interrupt(irq.id(), frame) {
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

    clock::init(pmic_bus, mct);
    let stored = storage::init();
    if stored {
        settings::load();
    }
    Gic::new().init();
    sampler::init();
    embassy::init();
    cpu::enable_irq();
    // the screen and touch: CPU0's tasks, apps' frames and input
    let panel = display::init(mct, Max77686::new(pmic_bus))
        .inspect_err(|e| say!("display: {e:?}"))
        .ok();
    let touch = touch::init(Max77686::new(pmic_bus), mct)
        .inspect_err(|e| say!("touch: {e}"))
        .ok();
    // the sound's output, playing silence (its pop now)
    let sound = audio::init(Max77686::new(pmic_bus), settings::volume());
    if stored {
        net::start(Max77686::new(pmic_bus), mct);
    }

    let boot = storage::read(storage::DIR, storage::BOOT_FILE, 256)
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

/// A running app: its own VM (program, heap, frames).
struct Proc {
    pid: u32,
    app: String,
    vm: Vm,
    /// MCT counts spent in its slices
    busy: u64,
}

/// The clipboard (`Ferrite.Clipboard`): every app's, any core's.
static CLIPBOARD: smp::SpinLock<String> = smp::SpinLock::new(String::new());

/// The packages run at boot besides the app: the status bar, the launcher.
const STATUS_BAR: &str = "ferrite.statusbar";
const LAUNCHER: &str = "ferrite.launcher";

/// Processes whose task runs (for the `[pid]` tags).
static RUNNING: AtomicUsize = AtomicUsize::new(0);

/// The runs for this core (`procs::RUNS`): a process loaded here and its
/// task spawned on this core's executor.
#[embassy_executor::task(pool_size = 2)]
async fn control_task(spawner: Spawner, core: usize) {
    const _: () = assert!(procs::CORES.len() == 2);
    let at = procs::CORES.iter().position(|&c| c == core).unwrap();
    spawner.spawn(standby::park_task(core).unwrap());
    let mct = Mct::new();
    loop {
        let procs::Run { pid, app } = procs::RUNS[at].receive().await;
        let r = spawn(pid, &app, mct)
            .and_then(|p| process_task(p, mct, at).map_err(|_| String::from("too many processes")));
        match r {
            Ok(token) => {
                RUNNING.fetch_add(1, Ordering::Relaxed);
                spawner.spawn(token);
            }
            Err(e) => {
                say!("[{pid}] {e}");
                procs::ended(pid, 0, e);
            }
        }
    }
}

/// A process: a slice of instructions, then the others' turn (`yield_now`
/// puts it in the executor's next batch), or asleep till the looper's next
/// message is due or one comes from outside; until it is done, faults or is
/// killed. It runs its slice in chunks: between them it takes its mail and
/// gives up the rest of the slice if a process of this core has woken.
#[embassy_executor::task(pool_size = 16)]
async fn process_task(mut p: Proc, mct: Mct, at: usize) {
    const _: () = assert!(procs::MAX == 16);
    let (mut used, mut seen, mut decoded) = (0, u32::MAX, 0);
    let (mut idle, mut gc_ticks) = (0, 0);
    // the MCT's count (embassy's `Instant` is it in µs)
    let mut t = mct.count();
    let result = loop {
        let tagged = RUNNING.load(Ordering::Relaxed) > 1;
        p.vm.now = t / COUNTS_PER_US;
        // frozen while the recent apps show: until it goes on (or is killed)
        if procs::frozen(p.pid) {
            if procs::progress(p.pid, p.vm.steps) {
                break String::from("killed");
            }
            procs::wait(p.pid, Some(u64::MAX));
            wake(p.pid, u64::MAX).await;
            procs::wait(p.pid, None);
            used = 0;
            t = mct.count();
            continue;
        }
        let mail = procs::take(p.pid, &mut seen);
        if let Some((shown, top)) = mail.state {
            // its window on the screen or not, and what covers its top
            p.vm.hold_frames(!shown);
            if p.vm.insets[1] != top {
                p.vm.insets[1] = top;
                p.vm.deliver(INSETS, top as i32, None);
            }
        }
        for m in mail.msgs {
            p.vm.deliver_at(m.what, m.arg, m.text.as_deref(), m.at);
        }
        // the frame clock: the display's
        p.vm.vsync = procs::VSYNC_US.load(Ordering::Acquire);
        p.vm.frame_us = u64::from(procs::FRAME_US.load(Ordering::Relaxed));
        let r =
            p.vm.resume(&mut Console { pid: p.pid, tagged }, procs::CHUNK);
        let end = mct.count();
        p.busy += end - t;
        t = end;
        if let Some(frame) = p.vm.take_frame() {
            procs::show(p.pid, frame);
        }
        if p.vm.idle_collections != idle {
            idle = p.vm.idle_collections;
            let mhz = (cpufreq::arm_hz() / 1_000_000).max(1) as u64;
            let st = p.vm.heap.stats();
            say!(
                "[{}] collected while idle in {} us ({} objects live, arena {} words)",
                p.pid,
                (p.vm.gc_ticks - gc_ticks) / mhz,
                st.live_objects,
                st.arena_words
            );
        }
        gc_ticks = p.vm.gc_ticks;
        if p.vm.decoded != decoded {
            decoded = p.vm.decoded;
            let mhz = (cpufreq::arm_hz() / 1_000_000).max(1) as u64;
            let (w, h, ticks) = p.vm.last_decode;
            say!(
                "[{}] image {w}x{h} decoded in {} us ({decoded} images, {} us in all)",
                p.pid,
                ticks / mhz,
                p.vm.decode_ticks / mhz
            );
        }
        let wait = match r {
            Ok(Slice::Yield) => None,
            Ok(Slice::Wait(t)) => Some(t),
            Ok(Slice::Done) => break String::from("ok"),
            Err(f) => break fault_text(&p.vm, f),
        };
        if wait.is_none() {
            used += procs::CHUNK;
            if used < procs::SLICE && !procs::woken(at, t / COUNTS_PER_US) {
                continue;
            }
        }
        used = 0;
        if procs::progress(p.pid, p.vm.steps) {
            break String::from("killed");
        }
        match wait {
            Some(t) => {
                procs::wait(p.pid, Some(t));
                wake(p.pid, t).await;
                procs::wait(p.pid, None);
            }
            None => {
                yield_now().await;
                // a woken one may be in the same batch, after this one (a
                // batch runs newest first): let it run before going on
                for _ in 0..4 {
                    if !procs::woken(at, Instant::now().as_micros()) {
                        break;
                    }
                    yield_now().await;
                }
            }
        }
        t = mct.count();
    };
    RUNNING.fetch_sub(1, Ordering::Relaxed);
    audio::stop_owner(p.pid);
    report(&p, &result);
}

/// `Ferrite.Input.Insets`: a window's insets changed.
const INSETS: i32 = -6;

/// Until `t` (µs; MAX: no time), a message for process `pid` or its kill.
async fn wake(pid: u32, t: u64) {
    let mut timer = (t != u64::MAX).then(|| Timer::at(Instant::from_micros(t)));
    core::future::poll_fn(|cx| {
        if procs::poll_wake(pid, cx.waker()) {
            return Poll::Ready(());
        }
        match timer.as_mut() {
            Some(tm) => Pin::new(tm).poll(cx),
            None => Poll::Pending,
        }
    })
    .await
}

/// `Process.Send` to another process (`Vm::send`).
fn send_message(pid: u32, what: i32, arg: i32, text: Option<&str>) -> bool {
    let text = text.map(String::from);
    procs::send(Some(pid), procs::Msg::new(what, arg, text)).is_ok()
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
            "device.uptime" => Some(Instant::now().as_secs().to_string()),
            // KiB: the RAM, the system's heap (the apps' VMs live in it)
            // and what is used of it
            "memory.total" => Some((soc::DRAM_SIZE / 1024).to_string()),
            "memory.heap" => Some((heap::stats().size / 1024).to_string()),
            "memory.used" => Some((heap::stats().used / 1024).to_string()),
            // KiB: USERDATA's size, free, the system's files (WiFi's,
            // the saved firmware)
            "storage.total" => storage::usage().map(|u| (u.0 / 1024).to_string()),
            "storage.free" => storage::usage().map(|u| (u.1 / 1024).to_string()),
            "storage.system" => {
                let bytes = storage::tree_size(storage::SYSTEM_DIR) + storage::tree_size("ferrite");
                Some((bytes / 1024).to_string())
            }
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

    fn clipboard(&self) -> Option<String> {
        let c = CLIPBOARD.lock();
        (!c.is_empty()).then(|| c.clone())
    }

    fn set_clipboard(&self, text: &str) -> bool {
        *CLIPBOARD.lock() = String::from(text);
        true
    }

    fn sound_play(&self, pid: u32, pcm: &alloc::sync::Arc<ferrite_audio::Pcm>, volume: f32, looping: bool) -> u32 {
        audio::play(pid, pcm, volume, looping)
    }

    fn sound_stop(&self, pid: u32, id: u32) {
        audio::stop(pid, id);
    }

    fn sound_playing(&self, id: u32) -> bool {
        audio::playing(id)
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

/// `Ferrite.Files` on the board: `storage::DATA/<app id>/` on USERDATA
/// (none without it). A call holds the file system's lock on the app's
/// core for its length (a write commits: some ms).
struct BoardFiles;

impl BoardFiles {
    fn dir(app: &str) -> String {
        alloc::format!("{}/{app}", storage::DATA)
    }
}

impl ferrite_vm::Files for BoardFiles {
    fn read(&self, app: &str, name: &str) -> Option<alloc::vec::Vec<u8>> {
        storage::read(&Self::dir(app), name, ferrite_vm::FILE_MAX)
    }

    fn write(&self, app: &str, name: &str, data: &[u8]) -> bool {
        storage::write(&Self::dir(app), name, data).is_ok()
    }

    fn delete(&self, app: &str, name: &str) -> bool {
        storage::remove(&Self::dir(app), name).unwrap_or(false)
    }

    fn size(&self, app: &str, name: &str) -> Option<u64> {
        let files = storage::list(&Self::dir(app)).unwrap_or_default();
        files.into_iter().find(|f| f.0 == name).map(|f| f.1)
    }

    fn list(&self, app: &str) -> alloc::vec::Vec<String> {
        let files = storage::list(&Self::dir(app)).unwrap_or_default();
        // (a write cut short leaves `NAME.new`)
        files
            .into_iter()
            .map(|f| f.0)
            .filter(|n| !n.ends_with(".new"))
            .collect()
    }
}

static FILES: BoardFiles = BoardFiles;

/// Wakes itself once: the task goes to the end of the run queue.
async fn yield_now() {
    let mut yielded = false;
    core::future::poll_fn(|cx| {
        if yielded {
            Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await
}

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

/// Process `pid` of package `app`: loaded with what it requires, started.
fn spawn(pid: u32, app: &str, mct: Mct) -> Result<Proc, String> {
    let t = mct.count();
    let prog = apps::program(app)?;
    let mut vm = Vm::new(prog, Limits::default());
    vm.clock = Some(cpu::read_cycle_counter);
    vm.clock_per_us = cpufreq::arm_hz() / 1_000_000;
    vm.pid = pid;
    vm.send = Some(send_message);
    vm.system = Some(&SYSTEM);
    vm.files = Some(&FILES);
    // its window: of its kind's size
    let kind = vm.prog().window;
    let (w, h) = display::window_size(kind);
    vm.screen = (w as u32, h as u32);
    procs::set_kind(pid, kind);
    #[cfg(feature = "prof")]
    {
        vm.prof.clock = Some(cpu::read_cycle_counter);
    }
    vm.start().map_err(|f| fault_text(&vm, f))?;
    say!(
        "[{pid}] {app} loaded on CPU{} in {} us",
        cpu::id(),
        (mct.count() - t) / COUNTS_PER_US
    );
    Ok(Proc {
        pid,
        app: app.into(),
        vm,
        busy: 0,
    })
}

fn fault_text(vm: &Vm, f: FaultAt) -> String {
    vm.fault_text(f)
}

/// Process `p` has ended with `result`: its numbers printed, the table told.
fn report(p: &Proc, result: &str) {
    let (vm, pid) = (&p.vm, p.pid);
    let us = (p.busy / COUNTS_PER_US).max(1);
    let st = vm.heap.stats();
    say!(
        "[{pid}] {} ended: {result} [{} steps in {} us = {} steps/us; {} objects live, {} collections]",
        p.app,
        vm.steps,
        us,
        vm.steps / us,
        st.live_objects,
        st.collections
    );
    say!(
        "[{pid}] [collections: {} Mcycles, {} cycles each; arena {} words]",
        vm.gc_ticks / 1_000_000,
        vm.gc_ticks / (st.collections.max(1) as u64),
        st.arena_words
    );
    #[cfg(feature = "prof")]
    print_profile(vm);
    procs::ended(pid, vm.steps, result.into());
    // stopped by a fault or an exception: the user is told (after its
    // window has gone: the app in front then gets it)
    if result != "ok" && result != "killed" {
        procs::notice(vm.stopped_notice(&p.app, result));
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

/// The opcodes by time: count, share, cycles each.
#[cfg(feature = "prof")]
fn print_profile(vm: &Vm) {
    let top = vm.prof.top();
    let (n, t) = top
        .iter()
        .fold((0u64, 0u64), |(n, t), x| (n + x.1, t + x.2));
    say!("opcode          count      %    Mcycles      %  cycles each");
    for (o, c, cy) in top.into_iter().take(24) {
        let name = ferrite_format::op::info(o).map_or("?", |(_, n)| n);
        say!(
            "{name:<10} {c:>10} {:>5}% {:>10} {:>5}% {:>8}",
            c * 100 / n.max(1),
            cy / 1_000_000,
            cy * 100 / t.max(1),
            cy / c.max(1)
        );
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

/// `Ferrite.Debug` on the console and the log ring (`apps::Board` resolves
/// them), for process `pid` (its lines tagged when `tagged`).
struct Console {
    pid: u32,
    tagged: bool,
}

impl Console {
    fn line(&self, text: core::fmt::Arguments<'_>) {
        if self.tagged {
            say!("[{}] {text}", self.pid);
        } else {
            say!("{text}");
        }
    }
}

impl ferrite_vm::Natives for Console {
    fn resolve(&mut self, class: &str, method: &str) -> Option<ferrite_vm::Native> {
        apps::Board.resolve(class, method)
    }
}

impl Host for Console {
    fn call(&mut self, id: u32, args: &[u32], heap: &mut Heap) -> Result<u32, Fault> {
        match id {
            apps::PRINT => self.line(format_args!("{}", args[0] as i32)),
            apps::LOG if args[0] == 0 => self.line(format_args!("")),
            apps::LOG => {
                let s = ferrite_vm::read_str(heap, args[0]).ok_or(Fault::BadAccess)?;
                self.line(format_args!("{s}"))
            }
            apps::MICROS => return Ok((Mct::new().count() / COUNTS_PER_US) as u32),
            _ => return Err(Fault::Native(id)),
        }
        Ok(0)
    }
}
