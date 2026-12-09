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

mod code;
mod heap;
mod http;
mod isolate;
mod native;
mod offload;
mod shares;
mod ticker;

use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use ferrite_abi::msg::{Boot, Call, Event};
use ferrite_format::{MethodDef, Module};
use ferrite_sys::abi::call;
use ferrite_sys::{println, result, syscall4};
use ferrite_vm::sys::Client;
use ferrite_vm::{Bases, Fault, Heap, Host, Images, Limits, Native, Natives, Program, Slice, System, Vm};

ferrite_sys::entry!(main);

/// No instruction budget (the VM's feature `preempted`): the kernel's tick takes the core from
/// it after its turn, as from any process; `resume` comes back after each of the looper's
/// entries (its frame sent, its mail looked at) or when it would wait.
const CHUNK: u64 = u64::MAX;
/// `Ferrite.Input.Insets`: a window's insets changed.
const INSETS: i32 = -6;

/// A call that answers in bytes: `n` with `a0`, `a1`; its answer, whole (an answer too long
/// for the buffer is kept by the kernel for the thread, `TAKE`: threads ask at once, the
/// VM's and its work's off it, `offload`).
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
pub(crate) fn transport(bytes: &[u8]) -> Vec<u8> {
    // (its HTTP is its own)
    if let Some(answer) = http::intercept(bytes) {
        return answer;
    }
    ask(call::CALL, bytes.as_ptr() as u32, bytes.len() as u32)
}

static CLIENT: Client = Client(transport);

/// The host of the VM's natives: `Ferrite.Debug` (lines through the system, `System::log`;
/// the time by the kernel's), and the app's native libraries' ([`native`]).
#[derive(Default)]
struct Runtime {
    natives: native::Natives,
}

const PRINT: u32 = 1;
const LOG: u32 = 2;
const MICROS: u32 = 3;

impl Natives for Runtime {
    fn resolve(&mut self, class: &str, method: &str) -> Option<Native> {
        match (class, method) {
            ("Ferrite.Debug", "Print") => Some(Native::open(PRINT)),
            ("Ferrite.Debug", "Log") => Some(Native::open(LOG)),
            ("Ferrite.Debug", "Micros") => Some(Native::open(MICROS)),
            _ => None,
        }
    }

    fn resolve_method(&mut self, class: &str, method: &str, def: &MethodDef) -> Option<Native> {
        self.resolve(class, method).or_else(|| self.natives.bind(class, method, def))
    }
}

/// The runtime's `Ferrite.Debug` (its isolates' too, `isolate.rs`).
fn debug(id: u32, args: &[u32], heap: &mut Heap) -> Result<u32, Fault> {
    match id {
        PRINT => CLIENT.log(0, &(args[0] as i32).to_string()),
        LOG if args[0] == 0 => CLIENT.log(0, ""),
        LOG => CLIENT.log(0, &ferrite_vm::read_str(heap, args[0]).ok_or(Fault::BadAccess)?),
        MICROS => return Ok(ferrite_sys::time_us() as u32),
        _ => return Err(Fault::Native(id)),
    }
    Ok(0)
}

impl Host for Runtime {
    fn call(&mut self, id: u32, args: &[u32], heap: &mut Heap) -> Result<u32, Fault> {
        debug(id, args, heap)
    }

    fn call_vm(&mut self, id: u32, args: &[u32], vm: &mut Vm) -> Result<u32, Fault> {
        if id & native::BOUND != 0 {
            // (the native may call the VM's methods, and they this runtime's natives: through
            // this pointer, while this call is suspended)
            return native::call(self, id & !native::BOUND, args, vm);
        }
        self.call(id, args, &mut vm.heap)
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
fn zygote(boot: Boot, rt: &mut Runtime) -> (Program, Boot, u64) {
    let t0 = ferrite_sys::time_us();
    let first = modules(&boot.modules).into_iter().next().unwrap_or_else(|| end("no framework".into(), 0));
    let mut image = Image { stamp: boot.stamp.clone(), image: boot.image };
    let base = match Bases::new().base_of(first, rt, Some(&mut image)) {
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
    for mut m in modules(&boot.modules) {
        let name = m.str(m.name).to_string();
        load_libraries(rt, &mut m);
        if let Err(e) = prog.load(m, rt) {
            end(load_error(&name, e), 0);
        }
    }
    (prog, boot, t0)
}

/// `m`'s native libraries loaded (taken out of it: the module needn't keep them).
fn load_libraries(rt: &mut Runtime, m: &mut Module) {
    let files = core::mem::take(&mut m.libraries);
    if let Err(e) = rt.natives.load(&files) {
        end(e, 0);
    }
}

/// Why module `name` didn't load, as the user is told.
fn load_error(name: &str, e: ferrite_vm::LoadError) -> String {
    match e {
        ferrite_vm::LoadError::MissingNative(m) => {
            let (class, method) = m.rsplit_once('.').unwrap_or(("", &m));
            let symbol: Vec<u8> = ferrite_abi::native::symbol(class, method).collect();
            alloc::format!(
                "{name}: no native {m} (neither the system's nor `{}` in its libraries)",
                String::from_utf8_lossy(&symbol)
            )
        }
        e => alloc::format!("load {name}: {e:?}"),
    }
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
    let mut rt = Runtime::default();
    let (mut prog, boot, t0, how) = if boot.app.is_empty() {
        let (prog, boot, t0) = zygote(boot, &mut rt);
        (prog, boot, t0, "a copy of the zygote")
    } else {
        let mut mods = modules(&boot.modules);
        for m in &mut mods {
            load_libraries(&mut rt, m);
        }
        let had_image = boot.image.is_some();
        let mut image = Image { stamp: boot.stamp.clone(), image: boot.image.clone() };
        let prog = match Bases::new().link_with(mods, &mut rt, Some(&mut image)) {
            Ok(p) => p,
            Err(e) => end(e, 0),
        };
        (prog, boot, t0, if had_image { "the base read from its image" } else { "the base linked here" })
    };
    // (what the user allowed its app: the kernel checks its calls by the same)
    prog.grant(boot.granted);
    rt.natives.set_program(&prog);
    if let Some(s) = rt.natives.summary() {
        println!("{}: natives {s}", boot.app);
        // (the kernel names a fault's place in them)
        let _ = transport(&Call::Libraries(rt.natives.places()).encode());
    }
    let mut vm = Vm::new(prog, Limits::default());
    vm.pid = boot.pid;
    vm.system = Some(&CLIENT);
    vm.files = Some(&CLIENT);
    vm.offload = Some(&offload::WORKER);
    vm.shares = Some(&shares::KERNEL);
    (vm.screen, vm.density) = (boot.screen, boot.density);
    vm.now = ferrite_sys::time_us();
    vm.time_us = Some(ferrite_sys::time_us);
    vm.on_threads = Some(ticker::threads);
    // its isolates on threads of their own, what they send waking the looper
    vm.runner = Some(&isolate::RUNNER);
    vm.wake = Some(ferrite_sys::net::poke);
    // its loops compiled (`vm.aot`, docs/aot.md): `sdiv` on the A15 (whose virtualization
    // extensions bring it), not on the A9
    if CLIENT.setting("vm.aot").as_deref() == Some("on") {
        let n = vm.compile(&code::CODE, cfg!(target_feature = "virtualization"));
        isolate::COMPILED.store(true, core::sync::atomic::Ordering::Relaxed);
        println!("{}: {n} methods to compile as they run", boot.app);
    }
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
    // its threads and isolates as the kernel was last told (`fr ps`)
    let mut told = (1, 0);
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
                    // (none come: its HTTP is its own, `http`)
                    Event::Http(id, outcome) => {
                        vm.http_done(id, outcome);
                    }
                    Event::Message(what, arg, text, at) => {
                        vm.deliver_at(what, arg, text.as_deref(), at);
                    }
                    // (a region it can't map: the message without it)
                    Event::Shared(what, arg, text, at, handle, len, writable) => {
                        let region = shares::received(handle, len, writable);
                        vm.deliver_with(what, arg, text.as_deref(), at, region);
                    }
                    Event::Binder(e) => vm.binder_event(e),
                }
            }
        }
        for (id, outcome) in http::take() {
            vm.http_done(id, outcome);
        }
        let r = vm.resume(&mut rt, CHUNK);
        let threads = (vm.threads() as u32, vm.isolates() as u32);
        if threads != told {
            told = threads;
            let _ = transport(&Call::Threads(threads.0, threads.1).encode());
        }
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
            Err(f) => {
                // (an uncaught exception's stack trace)
                for line in vm.fault_trace(f).lines() {
                    println!("{line}");
                }
                break vm.fault_text(f);
            }
        }
    };
    let st = vm.heap.stats();
    let (n, bytes) = vm.compiled();
    if n > 0 {
        println!("{}: {n} methods compiled, {bytes} bytes", boot.app);
        for (i, at) in vm.compiled_methods() {
            println!("  {at:#010x} {}", vm.prog().methods[i].name);
        }
    }
    println!(
        // (no steps: without a budget only what `step` runs is counted)
        "{} ended: {result} [{} objects live, {} collections; heap {} KiB]",
        boot.app,
        st.live_objects,
        st.collections,
        heap::mapped() / 1024
    );
    end(result, vm.steps)
}

/// getrandom's custom backend (rustls' keys and nonces): the kernel's pool.
///
/// # Safety
///
/// `dest` is valid for `len` bytes' writes (getrandom's contract).
#[unsafe(no_mangle)]
unsafe extern "Rust" fn __getrandom_v03_custom(dest: *mut u8, len: usize) -> Result<(), getrandom::Error> {
    // SAFETY: the caller's; written, never read.
    let buf = unsafe { core::slice::from_raw_parts_mut(dest, len) };
    buf.fill(0);
    ferrite_sys::net::random(buf).map_err(|_| getrandom::Error::new_custom(1))
}
