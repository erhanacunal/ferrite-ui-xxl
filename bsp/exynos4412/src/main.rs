//! ferrite on the Exynos 4412 (docs/plan.md, phases 3-4).
//!
//! CPU0 mounts USERDATA (`storage`), starts the network on CPU3 (`net`:
//! WiFi + the HTTP API) and CPU1-2 for apps, which run as processes
//! (`procs`): each its own VM in a task ([`process_task`]) of the embassy
//! executor of the core it was placed on (the one with the fewest), which
//! runs a slice of instructions then yields to that core's others, with
//! `Debug.Print` / `Debug.Log` on the console and in the log ring (`out`;
//! lines tagged `[pid]` while several run). At boot it starts the app
//! `xxl/boot.txt` names, else the image's (build.rs); then whatever
//! `POST /api/run` asks for. A package resolves to the installed module,
//! else the image's (`apps`).
//!
//! CPU0 itself keeps the keys and restarts ([`keys_task`]): the system's side.
//!
//! `FERRITE_MHZ` at build time sets the CPU clock first (U-Boot leaves 1000);
//! the `prof` feature prints the opcode profile. Keys on the console: `r`
//! restarts the board, `f` restarts into fastboot. Without the network the
//! board restarts 15 s after the boot app ends (uart_boot then boots its
//! saved application), as before.

#![no_std]
#![no_main]

extern crate alloc;

mod apps;
mod divide;
mod net;
mod out;
mod procs;
mod storage;

use alloc::format;
use alloc::string::{String, ToString};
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
extern "C" fn handle_irq(_frame: &mut ExceptionFrame) {
    let gic = Gic::new();
    let Some(irq) = gic.acknowledge() else {
        return;
    };
    // the MCT (embassy time: every core's timers), the WiFi host wake, …
    embassy::on_interrupt(irq.id());
    gic.end_of_interrupt(irq);
}

fn main(_args: BootArgs) -> ! {
    // no `say!` before the heap and the MMU: it allocates and takes a lock
    exynos_4412_rs::println!("\nferrite-xxl, image app {}", env!("FERRITE_APP_ID"));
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

    let stored = storage::init();
    Gic::new().init();
    embassy::init();
    cpu::enable_irq();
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
    procs::run(&boot);
    embassy::run(|spawner| spawner.spawn(keys_task().unwrap()))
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

/// Processes whose task runs (for the `[pid]` tags).
static RUNNING: AtomicUsize = AtomicUsize::new(0);

/// The runs for this core (`procs::RUNS`): a process loaded here and its
/// task spawned on this core's executor.
#[embassy_executor::task(pool_size = 2)]
async fn control_task(spawner: Spawner, core: usize) {
    const _: () = assert!(procs::CORES.len() == 2);
    let at = procs::CORES.iter().position(|&c| c == core).unwrap();
    let mct = Mct::new();
    loop {
        let procs::Run { pid, app } = procs::RUNS[at].receive().await;
        let r = spawn(pid, &app, mct)
            .and_then(|p| process_task(p, mct).map_err(|_| String::from("too many processes")));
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
/// puts it at the end of the executor's queue), or asleep till the
/// looper's next message is due; until it is done, faults or is killed.
#[embassy_executor::task(pool_size = 16)]
async fn process_task(mut p: Proc, mct: Mct) {
    const _: () = assert!(procs::MAX == 16);
    let result = loop {
        let tagged = RUNNING.load(Ordering::Relaxed) > 1;
        p.vm.now = Instant::now().as_micros();
        let t = mct.count();
        let r =
            p.vm.resume(&mut Console { pid: p.pid, tagged }, procs::SLICE);
        p.busy += mct.count() - t;
        let wait = match r {
            Ok(Slice::Yield) => None,
            Ok(Slice::Wait(at)) => Some(Instant::from_micros(at)),
            Ok(Slice::Done) => break String::from("ok"),
            Err(f) => break fault_text(&p.vm, f),
        };
        if procs::progress(p.pid, p.vm.steps) {
            break String::from("killed");
        }
        match wait {
            // the looper's next message: asleep till then (a kill is seen
            // within KILL_CHECK)
            Some(at) => Timer::at(at.min(Instant::now() + KILL_CHECK)).await,
            None => yield_now().await,
        }
    };
    RUNNING.fetch_sub(1, Ordering::Relaxed);
    report(&p, &result);
}

/// How long a waiting process takes at most to see a kill.
const KILL_CHECK: Duration = Duration::from_millis(50);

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
    loop {
        keys();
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
    let prog = apps::modules(app, None).and_then(apps::link)?;
    let mut vm = Vm::new(prog, Limits::default());
    vm.clock = Some(cpu::read_cycle_counter);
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
    let p = &vm.prog;
    match p.methods.get(f.method as usize) {
        Some(d) => format!(
            "fault: {:?} in {}.{} at {}",
            f.fault, p.classes[d.class as usize].name, p.method_names[f.method as usize], f.pc
        ),
        None => format!("fault: {:?}", f.fault),
    }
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
}

/// The console's keys: `r` or uartboot's restart byte (0x18, `--reset`)
/// restarts the board, `f` restarts into fastboot.
fn keys() {
    match console::uart().try_read_byte() {
        Some(b'r' | 0x18) => restart(BootMode::Normal),
        Some(b'f') => restart(BootMode::Fastboot),
        _ => {}
    }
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
