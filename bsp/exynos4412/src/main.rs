//! ferrite on the Exynos 4412: the first step of phase 3 (docs/plan.md).
//!
//! Runs the app compiled into the image (build.rs) on the VM, with its
//! `Debug.Print` / `Debug.Log` on the console (UART2, 115200n8), and reports
//! the time it took. Then `r` restarts the board (uart_boot boots the saved
//! application), `f` restarts into fastboot; after 15 s it restarts by
//! itself.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;

use exynos_4412_rs::drivers::l2c::L2c;
use exynos_4412_rs::drivers::power::{self, BootMode};
use exynos_4412_rs::drivers::timer::Mct;
use exynos_4412_rs::{BootArgs, console, cpu, heap, mmu, println, soc};
use ferrite_format::Module;
use ferrite_vm::{Fault, Heap, Host, Limits, Native, Natives, Program, Vm};

exynos_4412_rs::entry!(main);
exynos_4412_rs::global_heap!();

/// The modules to load, dependencies first, the app last (build.rs).
static BUNDLE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/bundle.bin"));

const COUNTS_PER_US: u64 = soc::MCT_CLOCK_HZ as u64 / 1_000_000;

fn main(_args: BootArgs) -> ! {
    println!("\nferrite-xxl: {}", env!("FERRITE_APP_ID"));
    let mct = Mct::new();
    mct.start();
    mmu::enable();
    L2c::new().enable();
    match heap::init() {
        Ok(size) => println!("heap: {} MiB", size >> 20),
        Err(e) => stop(&format!("heap::init: {e:?}")),
    }
    let us = |from: u64| (mct.count() - from) / COUNTS_PER_US;

    let t = mct.count();
    let mut prog = Program::new();
    let mut host = Console;
    let count = word(BUNDLE, 0);
    let mut at = 4;
    for _ in 0..count {
        let len = word(BUNDLE, at) as usize;
        let bytes = &BUNDLE[at + 4..at + 4 + len];
        at += 4 + len;
        let m = Module::read(bytes).unwrap_or_else(|e| stop(&format!("module: {e:?}")));
        let id = String::from(m.str(m.name));
        if let Err(e) = prog.load(m, &mut host) {
            stop(&format!("load {id}: {e:?}"));
        }
    }
    println!(
        "loaded {count} modules ({} bytes) in {} us",
        BUNDLE.len(),
        us(t)
    );

    let mut vm = Vm::new(prog, Limits::default());
    let t = mct.count();
    let r = vm.run_main(&mut host);
    let run_us = us(t).max(1);
    let st = vm.heap.stats();
    println!(
        "[{} steps in {} us = {} steps/us; {} objects live, {} collections]",
        vm.steps,
        run_us,
        vm.steps / run_us,
        st.live_objects,
        st.collections
    );
    if let Err(f) = r {
        let p = &vm.prog;
        match p.methods.get(f.method as usize) {
            Some(d) => println!(
                "fault: {:?} in {}.{} at {}",
                f.fault,
                p.classes[d.class as usize].name,
                p.method_names[f.method as usize],
                f.pc
            ),
            None => println!("fault: {:?}", f.fault),
        }
    }
    finish(mct)
}

/// `r`: restart, `f`: fastboot; a restart after 15 s anyway, so the board
/// goes back to its saved application.
fn finish(mct: Mct) -> ! {
    println!("r: restart, f: fastboot (restart in 15 s)");
    let end = mct.count() + 15_000_000 * COUNTS_PER_US;
    let uart = console::uart();
    let mode = loop {
        match uart.try_read_byte() {
            Some(b'r') => break BootMode::Normal,
            Some(b'f') => break BootMode::Fastboot,
            _ if mct.count() >= end => break BootMode::Normal,
            _ => core::hint::spin_loop(),
        }
    };
    console::flush();
    power::restart(mode)
}

fn stop(msg: &str) -> ! {
    println!("{msg}");
    console::flush();
    cpu::halt()
}

fn word(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

/// `Ferrite.Debug` on the console.
struct Console;

const PRINT: u32 = 1;
const LOG: u32 = 2;

impl Natives for Console {
    fn resolve(&mut self, class: &str, method: &str) -> Option<Native> {
        match (class, method) {
            ("Ferrite.Debug", "Print") => Some(Native::open(PRINT)),
            ("Ferrite.Debug", "Log") => Some(Native::open(LOG)),
            _ => None,
        }
    }
}

impl Host for Console {
    fn call(&mut self, id: u32, args: &[u32], heap: &mut Heap) -> Result<u32, Fault> {
        match id {
            PRINT => println!("{}", args[0] as i32),
            LOG if args[0] == 0 => println!(),
            LOG => println!(
                "{}",
                ferrite_vm::read_str(heap, args[0]).ok_or(Fault::BadAccess)?
            ),
            _ => return Err(Fault::Native(id)),
        }
        Ok(0)
    }
}
