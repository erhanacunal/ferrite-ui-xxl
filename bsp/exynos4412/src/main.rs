//! ferrite on the Exynos 4412 (docs/plan.md, phase 3).
//!
//! CPU0 mounts USERDATA (`storage`), starts the network on CPU3 (`net`:
//! WiFi + the HTTP API) and runs apps on the VM, one at a time, with
//! `Debug.Print` / `Debug.Log` on the console and in the log ring (`out`).
//! At boot it runs the app `xxl/boot.txt` names, else the image's (build.rs);
//! then whatever `POST /api/run` asks for. A package resolves to the
//! installed module, else the image's (`apps`).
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
mod storage;

use alloc::format;
use alloc::string::{String, ToString};

use exynos_4412_rs::cpufreq;
use exynos_4412_rs::drivers::gic::Gic;
use exynos_4412_rs::drivers::i2c::{Bus, I2c};
use exynos_4412_rs::drivers::l2c::L2c;
use exynos_4412_rs::drivers::max77686::Max77686;
use exynos_4412_rs::drivers::power::{self, BootMode};
use exynos_4412_rs::drivers::timer::Mct;
use exynos_4412_rs::exceptions::ExceptionFrame;
use exynos_4412_rs::{BootArgs, console, cpu, embassy, heap, mmu, soc};
use ferrite_vm::{Fault, Heap, Host, Limits, Vm};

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
    let mut next = Some(boot);
    loop {
        if let Some(id) = next.take() {
            run_app(&id, mct);
        }
        if !net::active() {
            finish(mct);
        }
        match net::take_request() {
            Some(net::Request::Run(id)) => next = Some(id),
            Some(net::Request::Restart(mode)) => restart(mode),
            None => {}
        }
        keys();
        // until the next interrupt: CPU3's tick (`net`) brings one every
        // 50 ms at least, the MCT's being routed here
        if next.is_none() {
            wfi();
        }
    }
}

fn wfi() {
    // SAFETY: suspends the core until an interrupt; no memory access.
    unsafe { core::arch::asm!("wfi", options(nomem, nostack, preserves_flags)) };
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

/// `Vm::stop`: also reads the keys, so a restart works while a program runs.
fn stop_or_keys() -> bool {
    keys();
    net::stop_requested()
}

/// Loads package `id` with what it requires and runs its `Main()`.
fn run_app(id: &str, mct: Mct) {
    let us = |from: u64| (mct.count() - from) / COUNTS_PER_US;
    {
        let mut r = net::RUNS.lock();
        r.app = id.to_string();
        r.running = true;
        r.started += 1;
    }
    say!("run {id}");
    let t = mct.count();
    let result = match apps::modules(id, None).and_then(apps::link) {
        Err(e) => {
            say!("{e}");
            e
        }
        Ok(prog) => {
            say!("loaded in {} us", us(t));
            let mut vm = Vm::new(prog, Limits::default());
            vm.clock = Some(cpu::read_cycle_counter);
            vm.stop = Some(stop_or_keys);
            #[cfg(feature = "prof")]
            {
                vm.prof.clock = Some(cpu::read_cycle_counter);
            }
            let t = mct.count();
            let r = vm.run_main(&mut Console);
            let run_us = us(t).max(1);
            let st = vm.heap.stats();
            say!(
                "[{} steps in {} us = {} steps/us; {} objects live, {} collections]",
                vm.steps,
                run_us,
                vm.steps / run_us,
                st.live_objects,
                st.collections
            );
            say!(
                "[collections: {} Mcycles, {} cycles each; arena {} words]",
                vm.gc_ticks / 1_000_000,
                vm.gc_ticks / (st.collections.max(1) as u64),
                st.arena_words
            );
            #[cfg(feature = "prof")]
            print_profile(&vm);
            match r {
                Ok(()) => String::from("ok"),
                Err(f) => {
                    let p = &vm.prog;
                    let text = match p.methods.get(f.method as usize) {
                        Some(d) => format!(
                            "fault: {:?} in {}.{} at {}",
                            f.fault,
                            p.classes[d.class as usize].name,
                            p.method_names[f.method as usize],
                            f.pc
                        ),
                        None => format!("fault: {:?}", f.fault),
                    };
                    say!("{text}");
                    text
                }
            }
        }
    };
    let mut r = net::RUNS.lock();
    r.running = false;
    r.done += 1;
    r.result = result;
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
fn finish(mct: Mct) -> ! {
    say!("r: restart, f: fastboot (restart in 15 s)");
    let end = mct.count() + 15_000_000 * COUNTS_PER_US;
    let uart = console::uart();
    let mode = loop {
        match uart.try_read_byte() {
            Some(b'r' | 0x18) => break BootMode::Normal,
            Some(b'f') => break BootMode::Fastboot,
            _ if mct.count() >= end => break BootMode::Normal,
            _ => core::hint::spin_loop(),
        }
    };
    restart(mode)
}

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
/// them).
struct Console;

impl ferrite_vm::Natives for Console {
    fn resolve(&mut self, class: &str, method: &str) -> Option<ferrite_vm::Native> {
        apps::Board.resolve(class, method)
    }
}

impl Host for Console {
    fn call(&mut self, id: u32, args: &[u32], heap: &mut Heap) -> Result<u32, Fault> {
        match id {
            apps::PRINT => say!("{}", args[0] as i32),
            apps::LOG if args[0] == 0 => say!(""),
            apps::LOG => say!(
                "{}",
                ferrite_vm::read_str(heap, args[0]).ok_or(Fault::BadAccess)?
            ),
            apps::MICROS => return Ok((Mct::new().count() / COUNTS_PER_US) as u32),
            _ => return Err(Fault::Native(id)),
        }
        Ok(0)
    }
}
