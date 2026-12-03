//! A VM's process in user mode (docs/plan.md, "Processes isolated by the MMU", step 5;
//! Android's `app_process`): the kernel starts this program for an app, and it asks what to
//! run ([`call::BOOT`]: the modules, the framework's linked base, its window), links them, and
//! runs the app's looper: slices of instructions, its frames ([`call::SHOW`]: the words of
//! `ferrite_gfx::wire`), its mail ([`call::MAIL`]), waits ([`call::SLEEP`]), and everything
//! `ferrite_vm::System` and `Files` ask ([`call::CALL`]: `ferrite_abi::msg`'s bytes). The kernel
//! trusts none of it; the VM, the framework and the app are this process's alone.

#![no_std]
#![no_main]

extern crate alloc;

mod heap;

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use ferrite_abi::msg::{Boot, Call, Event};
use ferrite_format::Module;
use ferrite_sys::abi::call;
use ferrite_sys::{println, result, syscall4};
use ferrite_vm::sys::Client;
use ferrite_vm::{Bases, Fault, Heap, Host, Images, Limits, Native, Natives, Program, Slice, System, Vm};

ferrite_sys::entry!(main);

/// Instructions a slice, between looks at the mail (the kernel's tick takes the core from it
/// after its turn, as from any process).
const CHUNK: u64 = 20_000;
/// `Ferrite.Input.Insets`: a window's insets changed.
const INSETS: i32 = -6;

/// A call that answers in bytes: `n` with `a0`, `a1`; its answer, whole.
fn ask(n: u32, a0: u32, a1: u32) -> Vec<u8> {
    let mut buf = vec![0u8; 256];
    let len = match result(syscall4(n, [a0, a1, buf.as_mut_ptr() as u32, buf.len() as u32]).0) {
        Ok(len) => len as usize,
        Err(e) => panic!("call {n}: {e:?}"),
    };
    if len > buf.len() {
        // kept by the kernel: taken whole
        buf = vec![0u8; len];
        if let Err(e) = result(syscall4(call::TAKE, [buf.as_mut_ptr() as u32, len as u32, 0, 0]).0) {
            panic!("take: {e:?}");
        }
    }
    buf.truncate(len);
    buf
}

/// What the VM asks of the system, as `msg` bytes through [`call::CALL`].
fn transport(bytes: &[u8]) -> Vec<u8> {
    ask(call::CALL, bytes.as_ptr() as u32, bytes.len() as u32)
}

static CLIENT: Client = Client(transport);

/// `Ferrite.Debug`: lines through the system (`System::log`), the time by the kernel's.
struct Console;

const PRINT: u32 = 1;
const LOG: u32 = 2;
const MICROS: u32 = 3;

impl Natives for Console {
    fn resolve(&mut self, class: &str, method: &str) -> Option<Native> {
        match (class, method) {
            ("Ferrite.Debug", "Print") => Some(Native::open(PRINT)),
            ("Ferrite.Debug", "Log") => Some(Native::open(LOG)),
            ("Ferrite.Debug", "Micros") => Some(Native::open(MICROS)),
            _ => None,
        }
    }
}

impl Host for Console {
    fn call(&mut self, id: u32, args: &[u32], heap: &mut Heap) -> Result<u32, Fault> {
        match id {
            PRINT => CLIENT.log(0, &(args[0] as i32).to_string()),
            LOG if args[0] == 0 => CLIENT.log(0, ""),
            LOG => CLIENT.log(0, &ferrite_vm::read_str(heap, args[0]).ok_or(Fault::BadAccess)?),
            MICROS => return Ok(ferrite_sys::time_us() as u32),
            _ => return Err(Fault::Native(id)),
        }
        Ok(0)
    }
}

/// The framework's base as the kernel gave it (none: linked here).
struct Image {
    stamp: String,
    image: Option<Vec<u8>>,
}

impl Images for Image {
    fn stamp(&self) -> Option<String> {
        Some(self.stamp.clone())
    }
    fn read(&mut self) -> Option<Vec<u8>> {
        self.image.take()
    }
    fn write(&mut self, _: &[u8]) {}
}

/// Tells the kernel how it ended, then ends.
fn end(result: String, steps: u64) -> ! {
    let _ = transport(&Call::Ended(result, steps).encode());
    ferrite_sys::exit(0)
}

/// Its `BOOT`, decoded.
fn boot() -> Boot {
    match Boot::decode(&ask(call::BOOT, 0, 0)) {
        Some(b) => b,
        None => end("its boot didn't decode".into(), 0),
    }
}

/// `bytes` as modules.
fn modules(bytes: &[Vec<u8>]) -> Vec<Module> {
    let mut mods = Vec::new();
    for b in bytes {
        match Module::read(b) {
            Ok(m) => mods.push(m),
            Err(e) => end(alloc::format!("a module didn't read: {e:?}"), 0),
        }
    }
    mods
}

/// The zygote (its `BOOT` names no app): the framework linked, the text engine's face loaded,
/// then copied by the kernel for each app; in a copy, the app's program on that base and its
/// `BOOT`.
fn zygote(boot: Boot) -> (Program, Boot, u64) {
    let t0 = ferrite_sys::time_us();
    let first = modules(&boot.modules).into_iter().next().unwrap_or_else(|| end("no framework".into(), 0));
    let mut image = Image { stamp: boot.stamp.clone(), image: boot.image };
    let base = match Bases::new().base_of(first, &mut Console, Some(&mut image)) {
        Ok(b) => b,
        Err(e) => end(e, 0),
    };
    // (the default font's face and its usual sizes' metrics: every app draws text)
    ferrite_text::with(|e| {
        for px in [12, 14, 16, 20, 24] {
            e.width("Ferrite 0123456789", px * boot.density as i32);
        }
    });
    println!(
        "zygote: the framework linked in {} us (heap {} KiB)",
        ferrite_sys::time_us() - t0,
        heap::mapped() / 1024
    );
    // (returns in each copy)
    ferrite_sys::syscall(call::ZYGOTE, [0; 3]);
    let t0 = ferrite_sys::time_us();
    let boot = boot_app();
    let mut prog = Program::on(&base);
    for m in modules(&boot.modules) {
        let name = m.str(m.name).to_string();
        if let Err(e) = prog.load(m, &mut Console) {
            end(alloc::format!("load {name}: {e:?}"), 0);
        }
    }
    (prog, boot, t0)
}

/// A copy's own `BOOT` (an app's).
fn boot_app() -> Boot {
    let b = boot();
    if b.app.is_empty() {
        end("a copy without an app".into(), 0);
    }
    b
}

fn main() -> i32 {
    let t0 = ferrite_sys::time_us();
    let boot = boot();
    let (prog, boot, t0, how) = if boot.app.is_empty() {
        let (prog, boot, t0) = zygote(boot);
        (prog, boot, t0, "a copy of the zygote")
    } else {
        let mods = modules(&boot.modules);
        let had_image = boot.image.is_some();
        let mut image = Image { stamp: boot.stamp.clone(), image: boot.image.clone() };
        let prog = match Bases::new().link_with(mods, &mut Console, Some(&mut image)) {
            Ok(p) => p,
            Err(e) => end(e, 0),
        };
        (prog, boot, t0, if had_image { "the base read from its image" } else { "the base linked here" })
    };
    let mut vm = Vm::new(prog, Limits::default());
    vm.pid = boot.pid;
    vm.system = Some(&CLIENT);
    vm.files = Some(&CLIENT);
    (vm.screen, vm.density) = (boot.screen, boot.density);
    vm.now = ferrite_sys::time_us();
    if let Err(f) = vm.start() {
        let text = vm.fault_text(f);
        end(text, vm.steps);
    }
    println!(
        "{} loaded in user mode in {} us ({how}; heap {} KiB)",
        boot.app,
        ferrite_sys::time_us() - t0,
        heap::mapped() / 1024
    );
    let mut encoder = ferrite_gfx::wire::Encoder::default();
    let result = loop {
        let c = ferrite_sys::clocks();
        vm.now = ferrite_sys::time_us();
        (vm.vsync, vm.frame_us) = (c.vsync_us, u64::from(c.frame_us));
        // (its instructions so far, for the system's list of processes)
        let mail = ask(call::MAIL, vm.steps as u32, (vm.steps >> 32) as u32);
        if !mail.is_empty() {
            for e in Event::decode_all(&mail).unwrap_or_default() {
                match e {
                    Event::Window(shown, top) => {
                        vm.hold_frames(!shown);
                        if vm.insets[1] != top {
                            vm.insets[1] = top;
                            vm.deliver(INSETS, top as i32, None);
                        }
                    }
                    Event::Http(id, outcome) => {
                        vm.http_done(id, outcome);
                    }
                    Event::Message(what, arg, text, at) => {
                        vm.deliver_at(what, arg, text.as_deref(), at);
                    }
                }
            }
        }
        let r = vm.resume(&mut Console, CHUNK);
        if let Some(frame) = vm.take_frame() {
            let words = encoder.encode(&frame);
            // (a frame it refuses: the kernel ends the process)
            ferrite_sys::syscall(call::SHOW, [words.as_ptr() as u32, words.len() as u32, 0]);
        }
        match r {
            Ok(Slice::Yield) => {}
            // (MAX: until mail comes)
            Ok(Slice::Wait(t)) => ferrite_sys::sleep_until(t),
            Ok(Slice::Done) => break String::from("ok"),
            Err(f) => break vm.fault_text(f),
        }
    };
    let st = vm.heap.stats();
    println!(
        "{} ended: {result} [{} steps; {} objects live, {} collections; heap {} KiB]",
        boot.app,
        vm.steps,
        st.live_objects,
        st.collections,
        heap::mapped() / 1024
    );
    end(result, vm.steps)
}
