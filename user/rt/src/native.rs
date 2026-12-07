//! An app's native libraries (docs/plan.md, "Native libraries"; Android's linker and JNI): its
//! packages' `lib/*.so` loaded into pages of this process (`ferrite_abi::dylib`: mapped
//! writable, copied, relocated, then each page its access: code read and run, never written),
//! what each uses and doesn't define found among those loaded before it and the runtime's
//! ([`exported`]: an allocator, C's `malloc`, `memcpy`, ...), their `extern` methods bound to
//! the functions they export by name (`ferrite_abi::native::symbol`), and called as C
//! functions with the [`Env`](abi::Env) the VM gives them: arrays and strings, the app's
//! classes, methods (run by the VM there and then) and fields. A native is this process's own
//! code: it may fault (the kernel ends the process) or never return (the kernel stops it: it
//! doesn't look at its mail).

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::alloc::Layout;
use core::arch::global_asm;

use ferrite_abi::native::{self as abi, DEPTH_MAX, NONE, REFUSED, Ref, THREW};
use ferrite_abi::{LIBRARIES_END, LIBRARIES_START, PAGE_SIZE, dylib, prot};
use ferrite_format::module::Resource;
use ferrite_format::module::class_flags;
use ferrite_format::{Kind, MethodDef, TypeRef};
use ferrite_sys::println;
use ferrite_vm::{Fault, Native, Program, System as _, Vm, builtin, hosted};

use crate::Runtime;

/// Set in a [`Native`]'s id for a bound native (the rest: its index).
pub const BOUND: u32 = 0x4000_0000;
/// Float parameters a native may have at most (s0-s15).
const FLOATS: usize = 16;
/// Arrays a native may be given in place at once (each once).
const PINS: usize = 16;

/// A loaded library.
struct Library {
    name: String,
    /// where it is: start, past its end
    at: (u32, u32),
    /// what it exports (functions and data): name, address
    exports: Vec<(String, u32)>,
}

/// How a parameter is passed: in a core register (or on the stack), or a VFP one; a
/// reference is kept by the VM for the call.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Arg {
    Word,
    Ref,
    Float,
}

/// What a native returns.
#[derive(Clone, Copy)]
enum Ret {
    Void,
    Int,
    Bool,
    Byte,
    Float,
    /// a handle, of an object of any class
    Object,
    String,
    Array,
}

/// An `extern` method bound to a library's function.
struct Bound {
    address: u32,
    params: Vec<Arg>,
    ret: Ret,
}

/// Why a library didn't load this time.
enum Not {
    /// it needs a library or a symbol not loaded yet: maybe after the others
    Yet(String),
    /// never
    Never(String),
}

/// The app's libraries, and the methods bound to them.
#[derive(Default)]
pub struct Natives {
    libraries: Vec<Library>,
    /// where the next library goes
    next: usize,
    bound: Vec<Bound>,
    /// `Ferrite.Exception`: its class, its size, its `message` field's slot (a native's
    /// `throw`)
    exception: Option<(u32, usize, usize)>,
    /// natives running, one inside the other (through the VM's methods)
    depth: u32,
}

impl Natives {
    /// Loads `files` (a module's `libraries`), each after those it needs (what it names, the
    /// symbols it uses): Err says which and why.
    pub fn load(&mut self, files: &[Resource]) -> Result<(), String> {
        let mut pending: Vec<&Resource> = files.iter().collect();
        while !pending.is_empty() {
            let mut why = None;
            let before = pending.len();
            let mut i = 0;
            while i < pending.len() {
                let f = pending[i];
                match self.load_one(f, files) {
                    Ok(()) => {
                        pending.remove(i);
                    }
                    Err(Not::Yet(e)) => {
                        why.get_or_insert_with(|| alloc::format!("native library {}: {e}", f.name));
                        i += 1;
                    }
                    Err(Not::Never(e)) => return Err(alloc::format!("native library {}: {e}", f.name)),
                }
            }
            if pending.len() == before {
                // (none of them could: what the first lacked)
                return Err(why.unwrap_or_default());
            }
        }
        Ok(())
    }

    /// What `name` is: a loaded library's export (in load order), else the runtime's.
    fn resolve(&self, name: &str) -> Option<u32> {
        self.libraries
            .iter()
            .flat_map(|l| l.exports.iter())
            .find(|(n, _)| n == name)
            .map(|e| e.1)
            .or_else(|| exported(name))
    }

    fn load_one(&mut self, f: &Resource, all: &[Resource]) -> Result<(), Not> {
        let t0 = ferrite_sys::time_us();
        let lib = dylib::parse(&f.data).map_err(|e| Not::Never(alloc::format!("{e:?}")))?;
        let at = LIBRARIES_START.max(self.next);
        let span = lib.span();
        if at + span > LIBRARIES_END {
            return Err(Not::Never("no room for it".into()));
        }
        ferrite_sys::map(at, span, prot::WRITE).map_err(|e| Not::Never(alloc::format!("map: {e:?}")))?;
        // SAFETY: pages just mapped, writable, this loader's alone until protected below.
        let image = unsafe { core::slice::from_raw_parts_mut(at as *mut u8, span) };
        let not_yet = |why: String| {
            let _ = ferrite_sys::unmap(at, span);
            Not::Yet(why)
        };
        let loaded = match lib.load(image, at as u32, &|n| self.resolve(n)) {
            Ok(l) => l,
            Err(dylib::Error::Undefined(n)) => {
                let name = dylib::name_at(image, n).unwrap_or("?").to_string();
                return Err(not_yet(alloc::format!("it uses `{name}`, which neither it, the libraries before it nor the runtime define")));
            }
            Err(e) => {
                let _ = ferrite_sys::unmap(at, span);
                return Err(Not::Never(alloc::format!("{e:?}")));
            }
        };
        for needed in loaded.needed(image) {
            if !self.libraries.iter().any(|l| l.name == needed) {
                let why = alloc::format!("it needs {needed}");
                if all.iter().any(|r| r.name == needed) {
                    return Err(not_yet(why));
                }
                let _ = ferrite_sys::unmap(at, span);
                return Err(Not::Never(alloc::format!("{why}, which the app hasn't")));
            }
        }
        self.next = at + span + PAGE_SIZE;
        let exports: Vec<(String, u32)> = loaded.exports(image).map(|(n, a)| (n.to_string(), a)).collect();
        let natives = exports.iter().filter(|(n, _)| n.starts_with("fr_")).count();
        let inits: Vec<u32> = loaded.inits(image).collect();
        for (off, len, access) in lib.runs() {
            let (va, r) = (at + off, match access {
                None => ferrite_sys::unmap(at + off, len),
                Some(dylib::Access::Write) => Ok(()),
                Some(dylib::Access::Read) => ferrite_sys::protect(at + off, len, prot::READ),
                // (the instruction caches see what was written: the kernel's)
                Some(dylib::Access::Run) => ferrite_sys::protect(at + off, len, prot::EXEC),
            });
            r.map_err(|e| Not::Never(alloc::format!("pages at {va:#x}: {e:?}")))?;
        }
        self.libraries.push(Library { name: f.name.clone(), at: (at as u32, (at + span) as u32), exports });
        for i in inits {
            // SAFETY: the library's initializer, as its file says (its own code: it may fault,
            // which ends this process, as any of its code may).
            let init: extern "C" fn() = unsafe { core::mem::transmute(i as usize) };
            init();
        }
        println!(
            "{}: at {at:#x}, {} KiB, {natives} natives, in {} us",
            f.name,
            span / 1024,
            ferrite_sys::time_us() - t0
        );
        Ok(())
    }

    /// Where its libraries are: name, start, past the end (the kernel names a fault's place
    /// by them).
    pub fn places(&self) -> Vec<(String, u32, u32)> {
        self.libraries.iter().map(|l| (l.name.clone(), l.at.0, l.at.1)).collect()
    }

    /// The program's `Ferrite.Exception`, for a native's `throw` (after it is linked).
    pub fn set_program(&mut self, prog: &Program) {
        self.exception = prog.class("Ferrite.Exception").and_then(|c| {
            let slot = prog.find_field(c, "message")?;
            Some((c, prog.classes[c as usize].slots as usize, slot as usize))
        });
    }

    /// `class`'s `extern` method `method` (`def`) bound to a library's function, if one
    /// exports its symbol.
    pub fn bind(&mut self, class: &str, method: &str, def: &MethodDef) -> Option<Native> {
        let address = self
            .libraries
            .iter()
            .flat_map(|l| l.exports.iter())
            .find(|(n, _)| abi::is_symbol(n, class, method))?
            .1;
        let params: Vec<Arg> = def
            .params
            .iter()
            .map(|t| match t {
                t if is_ref(t) => Arg::Ref,
                t if t.kind == Kind::Float => Arg::Float,
                _ => Arg::Word,
            })
            .collect();
        if params.iter().filter(|&&a| a == Arg::Float).count() > FLOATS {
            println!("{class}.{method}: more than {FLOATS} float parameters: not bound");
            return None;
        }
        let ret = match (def.ret.kind, def.ret.dims) {
            (Kind::Void, _) => Ret::Void,
            (_, 1..) => Ret::Array,
            (Kind::Int | Kind::Char, _) => Ret::Int,
            (Kind::Bool, _) => Ret::Bool,
            (Kind::Byte, _) => Ret::Byte,
            (Kind::Float, _) => Ret::Float,
            (Kind::Str, _) => Ret::String,
            (Kind::Ref, _) => Ret::Object,
            // (a generic's: never a native)
            (Kind::Param, _) => return None,
        };
        self.bound.push(Bound { address, params, ret });
        Some(Native::open(BOUND | (self.bound.len() - 1) as u32))
    }

    /// Its libraries and how many methods were bound to them, if it has any: for the log.
    pub fn summary(&self) -> Option<String> {
        if self.libraries.is_empty() {
            return None;
        }
        let names: Vec<&str> = self.libraries.iter().map(|l| l.name.as_str()).collect();
        Some(alloc::format!("{} bound to {}", self.bound.len(), names.join(", ")))
    }

    /// A `Ferrite.Exception` with `message`: its handle (0: no such class, or no room).
    fn new_exception(&self, vm: &mut Vm, message: &str) -> Ref {
        let Some((class, slots, slot)) = self.exception else {
            return 0;
        };
        let (Some(e), Some(m)) = (hosted::new_object(&mut vm.heap, class, slots), hosted::new_string(&mut vm.heap, message))
        else {
            return 0;
        };
        vm.heap.set(e, slot, m);
        e
    }
}

/// Whether a value of type `t` is a reference (an object, a string, an array).
fn is_ref(t: &TypeRef) -> bool {
    t.dims > 0 || matches!(t.kind, Kind::Ref | Kind::Str)
}

/// Calls bound native `i` with `args` (as the VM has them: words), with `vm` at hand for it.
/// `rt` is the runtime calling (the native may call the VM's methods, and they its natives:
/// it is used again from inside the call, through this pointer only).
pub fn call(rt: *mut Runtime, i: u32, args: &[u32], vm: &mut Vm) -> Result<u32, Fault> {
    let mut frame = Frame {
        f: 0,
        core: [0; 4],
        floats: [0; FLOATS],
        nstack: 0,
        stack: core::ptr::null(),
        ret: 0,
        retf: 0,
    };
    let mut stack = [0u32; 256];
    // (what the call needs, copied: nothing of the runtime's stays borrowed while it runs)
    let ret = {
        // SAFETY: `rt` is the runtime calling, not otherwise used until this returns.
        let n = unsafe { &mut (*rt).natives };
        let b = n.bound.get(i as usize).ok_or(Fault::BadAccess)?;
        // (a native's recursion through the VM's methods: each level takes the stack)
        if n.depth >= DEPTH_MAX {
            return Err(Fault::StackOverflow);
        }
        // the arguments as AAPCS has them: words in r1-r3 (the Env in r0) then on the stack,
        // floats in s0-s15
        frame.f = b.address;
        let (mut nc, mut nf, mut ns) = (1, 0, 0);
        for (&a, &v) in b.params.iter().zip(args) {
            if a == Arg::Ref {
                vm.keep(v);
            }
            match a {
                Arg::Float => {
                    frame.floats[nf] = v;
                    nf += 1;
                }
                Arg::Word | Arg::Ref if nc < 4 => {
                    frame.core[nc] = v;
                    nc += 1;
                }
                Arg::Word | Arg::Ref => {
                    stack[ns] = v;
                    ns += 1;
                }
            }
        }
        frame.nstack = ns as u32;
        n.depth += 1;
        b.ret
    };
    let mut ctx = Ctx {
        env: ENV,
        vm,
        rt,
        pinned: [0; PINS],
        npinned: 0,
        pending: 0,
        fault: None,
    };
    frame.core[0] = (&raw mut ctx.env) as u32;
    frame.stack = stack.as_ptr();
    // SAFETY: the library's function for this method, called as the ABI it was built for
    // says, with the arguments its symbol's method declares; the `Env` and what it points at
    // live until it returns (`ctx`). What the native does is its own.
    unsafe { ferrite_rt_call_native(&mut frame) };
    // SAFETY: as above; the native has returned.
    unsafe { (*rt).natives.depth -= 1 };
    let vm = ctx.vm;
    if let Some(f) = ctx.fault {
        return Err(f);
    }
    if ctx.pending != 0 {
        return Err(Fault::Thrown(ctx.pending));
    }
    let v = frame.ret;
    let class = |h: u32| vm.heap.class_of(h);
    Ok(match ret {
        Ret::Void => 0,
        Ret::Int => v,
        Ret::Bool => u32::from(v != 0),
        Ret::Byte => v & 0xff,
        Ret::Float => frame.retf,
        _ if v == 0 => 0,
        Ret::Object if vm.heap.is_live(v) => v,
        Ret::String if class(v) == Some(builtin::STRING) => v,
        Ret::Array if matches!(class(v), Some(builtin::ARRAY_PRIM | builtin::ARRAY_REF | builtin::ARRAY_BYTE)) => v,
        // (a handle that isn't one, or not of its kind)
        _ => return Err(Fault::BadAccess),
    })
}

/// A native's call: what the trampoline loads into registers, and what it returned.
#[repr(C)]
struct Frame {
    /// the function
    f: u32,
    /// r0-r3
    core: [u32; 4],
    /// s0-s15
    floats: [u32; FLOATS],
    /// words on the stack
    nstack: u32,
    stack: *const u32,
    /// r0 after it
    ret: u32,
    /// s0 after it
    retf: u32,
}

const _: () = {
    assert!(core::mem::offset_of!(Frame, core) == 4);
    assert!(core::mem::offset_of!(Frame, floats) == 20);
    assert!(core::mem::offset_of!(Frame, nstack) == 84);
    assert!(core::mem::offset_of!(Frame, stack) == 88);
    assert!(core::mem::offset_of!(Frame, ret) == 92);
    assert!(core::mem::offset_of!(Frame, retf) == 96);
};

unsafe extern "C" {
    /// Calls `frame.f` with its registers and stack words; its r0 and s0 into `ret`, `retf`.
    fn ferrite_rt_call_native(frame: *mut Frame);
}

// (ARM code: the stack 8-byte aligned at the call, as AAPCS asks; r4-r6 kept by the callee)
global_asm!(
    ".pushsection .text.ferrite_rt_call_native, \"ax\", %progbits",
    ".arm",
    ".global ferrite_rt_call_native",
    ".type ferrite_rt_call_native, %function",
    "ferrite_rt_call_native:",
    "    push {{r4, r5, r6, lr}}",
    "    mov r4, r0",
    "    mov r6, sp",
    "    ldr r1, [r4, #84]",
    "    ldr r2, [r4, #88]",
    "    lsl r3, r1, #2",
    "    add r3, r3, #7",
    "    bic r3, r3, #7",
    "    sub sp, sp, r3",
    "    mov r3, #0",
    "1:  cmp r3, r1",
    "    bge 2f",
    "    ldr r5, [r2, r3, lsl #2]",
    "    str r5, [sp, r3, lsl #2]",
    "    add r3, r3, #1",
    "    b 1b",
    "2:  add r5, r4, #20",
    "    vldmia r5, {{s0-s15}}",
    "    ldr r12, [r4]",
    "    add r5, r4, #4",
    "    ldm r5, {{r0-r3}}",
    "    blx r12",
    "    mov sp, r6",
    "    str r0, [r4, #92]",
    "    vstr s0, [r4, #96]",
    "    pop {{r4, r5, r6, pc}}",
    ".size ferrite_rt_call_native, . - ferrite_rt_call_native",
    ".popsection",
);

/// The `Env` a native gets, and the call's state behind it (its functions find it there).
#[repr(C)]
struct Ctx<'v> {
    env: abi::Env,
    vm: &'v mut Vm,
    /// the runtime, for the VM's methods it calls (their natives)
    rt: *mut Runtime,
    /// the arrays given in place, since the last call or allocation
    pinned: [Ref; PINS],
    npinned: usize,
    /// the exception pending (kept by the VM), 0: none
    pending: Ref,
    /// a fault (not an exception) in a method it called: the call fails when it returns
    fault: Option<Fault>,
}

const ENV: abi::Env = abi::Env {
    version: abi::VERSION,
    length: env_length,
    words: env_words,
    bytes: env_bytes,
    text: env_text,
    new_string: env_new_string,
    new_words: env_new_words,
    new_bytes: env_new_bytes,
    throw: env_throw,
    log: env_log,
    class: env_class,
    class_of: env_class_of,
    instance_of: env_instance_of,
    method: env_method,
    call: env_call,
    field: env_field,
    get_field: env_get_field,
    set_field: env_set_field,
    exception: env_exception,
    clear: env_clear,
    new_object: env_new_object,
    new_refs: env_new_refs,
    element: env_element,
    set_element: env_set_element,
};

/// The call's state from the `Env` its native was given.
///
/// # Safety
///
/// `env` is the one [`call`] gave (the first field of its `Ctx`), during the call.
unsafe fn ctx<'a>(env: *mut abi::Env) -> &'a mut Ctx<'a> {
    // (a native's own thread, with an `Env` it kept: the VM is the first thread's alone)
    if !on_first_thread() {
        crate::end("a native used its Env on another thread than the one it was called on".into(), 0);
    }
    // SAFETY: the caller's; `Ctx` is `repr(C)` with the `Env` first.
    unsafe { &mut *env.cast::<Ctx>() }
}

/// Whether the process's first thread runs this (its stack is the program's: a thread's is in
/// its slot, `ferrite_abi::THREADS_START`).
fn on_first_thread() -> bool {
    let sp: usize;
    // SAFETY: reads the stack pointer.
    unsafe { core::arch::asm!("mov {}, sp", out(reg) sp, options(nomem, nostack, preserves_flags)) };
    (ferrite_abi::STACK_TOP - ferrite_abi::STACK_SIZE..ferrite_abi::STACK_TOP).contains(&sp)
}

/// `len` bytes at `p` (a native's), if any.
///
/// # Safety
///
/// `p` points at `len` bytes of the process's (else the process faults, its own doing).
unsafe fn bytes_at<'a>(p: *const u8, len: i32) -> &'a [u8] {
    match usize::try_from(len) {
        // SAFETY: the caller's.
        Ok(n) if n > 0 && !p.is_null() => unsafe { core::slice::from_raw_parts(p, n) },
        _ => &[],
    }
}

/// `len` bytes of UTF-8 at `p` (a native's): a name.
///
/// # Safety
///
/// As [`bytes_at`]'s.
unsafe fn name_at<'a>(p: *const u8, len: i32) -> Option<&'a str> {
    // SAFETY: the caller's.
    core::str::from_utf8(unsafe { bytes_at(p, len) }).ok()
}

/// `h` kept for the rest of the native's call (a handle it is given), then given.
fn give(c: &mut Ctx, h: Ref) -> Ref {
    c.vm.keep(h);
    h
}

unsafe extern "C" fn env_length(env: *mut abi::Env, r: Ref) -> i32 {
    // SAFETY: called by a native with its Env.
    let c = unsafe { ctx(env) };
    hosted::length(&c.vm.heap, r).map_or(-1, |n| n as i32)
}

/// Whether `r` may be given in place (not yet since the last call or allocation): then
/// counted.
fn pin(c: &mut Ctx, r: Ref) -> bool {
    if c.pinned[..c.npinned].contains(&r) || c.npinned == PINS {
        return false;
    }
    c.pinned[c.npinned] = r;
    c.npinned += 1;
    true
}

unsafe extern "C" fn env_words(env: *mut abi::Env, r: Ref) -> *mut u32 {
    // SAFETY: called by a native with its Env.
    let c = unsafe { ctx(env) };
    if hosted::words(&mut c.vm.heap, r).is_none() || !pin(c, r) {
        return core::ptr::null_mut();
    }
    hosted::words(&mut c.vm.heap, r).map_or(core::ptr::null_mut(), |w| w.as_mut_ptr())
}

unsafe extern "C" fn env_bytes(env: *mut abi::Env, r: Ref) -> *mut u8 {
    // SAFETY: called by a native with its Env.
    let c = unsafe { ctx(env) };
    if hosted::bytes(&mut c.vm.heap, r).is_none() || !pin(c, r) {
        return core::ptr::null_mut();
    }
    hosted::bytes(&mut c.vm.heap, r).map_or(core::ptr::null_mut(), |b| b.as_mut_ptr())
}

unsafe extern "C" fn env_text(env: *mut abi::Env, r: Ref, len: *mut i32) -> *const u8 {
    // SAFETY: called by a native with its Env.
    let c = unsafe { ctx(env) };
    match hosted::text(&c.vm.heap, r) {
        Some(t) => {
            if !len.is_null() {
                // SAFETY: the native's place for it.
                unsafe { *len = t.len() as i32 };
            }
            t.as_ptr()
        }
        None => core::ptr::null(),
    }
}

/// An object made: what was given in place may have moved.
fn made(c: &mut Ctx, h: Option<u32>) -> Ref {
    c.npinned = 0;
    h.map_or(0, |h| give(c, h))
}

unsafe extern "C" fn env_new_string(env: *mut abi::Env, utf8: *const u8, len: i32) -> Ref {
    // SAFETY: called by a native with its Env and its bytes.
    let (c, b) = unsafe { (ctx(env), bytes_at(utf8, len)) };
    let h = core::str::from_utf8(b).ok().and_then(|s| hosted::new_string(&mut c.vm.heap, s));
    made(c, h)
}

unsafe extern "C" fn env_new_words(env: *mut abi::Env, n: i32) -> Ref {
    // SAFETY: called by a native with its Env.
    let c = unsafe { ctx(env) };
    let h = usize::try_from(n).ok().and_then(|n| hosted::new_words(&mut c.vm.heap, n));
    made(c, h)
}

unsafe extern "C" fn env_new_bytes(env: *mut abi::Env, n: i32) -> Ref {
    // SAFETY: called by a native with its Env.
    let c = unsafe { ctx(env) };
    let h = usize::try_from(n).ok().and_then(|n| hosted::new_bytes(&mut c.vm.heap, n));
    made(c, h)
}

unsafe extern "C" fn env_new_refs(env: *mut abi::Env, n: i32) -> Ref {
    // SAFETY: called by a native with its Env.
    let c = unsafe { ctx(env) };
    let h = usize::try_from(n).ok().and_then(|n| hosted::new_refs(&mut c.vm.heap, n));
    made(c, h)
}

unsafe extern "C" fn env_new_object(env: *mut abi::Env, class: u32) -> Ref {
    // SAFETY: called by a native with its Env.
    let c = unsafe { ctx(env) };
    let slots = match c.vm.prog().classes.get(class as usize) {
        Some(k) if !k.is(class_flags::INTERFACE | class_flags::ABSTRACT | class_flags::DELEGATE) => k.slots,
        _ => return 0,
    };
    let h = hosted::new_object(&mut c.vm.heap, class, slots as usize);
    made(c, h)
}

unsafe extern "C" fn env_element(env: *mut abi::Env, array: Ref, i: i32, value: *mut Ref) -> i32 {
    // SAFETY: called by a native with its Env.
    let c = unsafe { ctx(env) };
    let Some(v) = usize::try_from(i).ok().and_then(|i| hosted::element(&c.vm.heap, array, i)) else {
        return REFUSED;
    };
    let v = give(c, v);
    if !value.is_null() {
        // SAFETY: the native's place for it.
        unsafe { *value = v };
    }
    0
}

unsafe extern "C" fn env_set_element(env: *mut abi::Env, array: Ref, i: i32, value: Ref) -> i32 {
    // SAFETY: called by a native with its Env.
    let c = unsafe { ctx(env) };
    match usize::try_from(i) {
        Ok(i) if hosted::set_element(&mut c.vm.heap, array, i, value) => 0,
        _ => REFUSED,
    }
}

unsafe extern "C" fn env_throw(env: *mut abi::Env, utf8: *const u8, len: i32) {
    // SAFETY: called by a native with its Env and its bytes.
    let (c, b) = unsafe { (ctx(env), bytes_at(utf8, len)) };
    let message = String::from_utf8_lossy(b);
    // SAFETY: the runtime's natives, read only here (not borrowed elsewhere during the call).
    let e = unsafe { (*c.rt).natives.new_exception(c.vm, &message) };
    c.npinned = 0;
    if e == 0 {
        c.fault = Some(Fault::OutOfMemory);
        return;
    }
    c.pending = give(c, e);
}

unsafe extern "C" fn env_log(env: *mut abi::Env, utf8: *const u8, len: i32) {
    // SAFETY: called by a native with its Env and its bytes (`ctx`: on its thread).
    let (_, b) = unsafe { (ctx(env), bytes_at(utf8, len)) };
    crate::CLIENT.log(0, &String::from_utf8_lossy(b));
}

unsafe extern "C" fn env_class(env: *mut abi::Env, name: *const u8, len: i32) -> u32 {
    // SAFETY: called by a native with its Env and its bytes.
    let (c, name) = unsafe { (ctx(env), name_at(name, len)) };
    name.and_then(|n| c.vm.prog().class(n)).unwrap_or(NONE)
}

unsafe extern "C" fn env_class_of(env: *mut abi::Env, r: Ref) -> u32 {
    // SAFETY: called by a native with its Env.
    let c = unsafe { ctx(env) };
    c.vm.heap.class_of(r).unwrap_or(NONE)
}

/// Whether an object of class `of` is an instance of `class` (the VM's own classes: the same).
fn instance(prog: &Program, of: u32, class: u32) -> bool {
    of == class || prog.is_instance(of, class)
}

unsafe extern "C" fn env_instance_of(env: *mut abi::Env, r: Ref, class: u32) -> i32 {
    // SAFETY: called by a native with its Env.
    let c = unsafe { ctx(env) };
    c.vm.heap.class_of(r).is_some_and(|k| instance(c.vm.prog(), k, class)) as i32
}

unsafe extern "C" fn env_method(env: *mut abi::Env, class: u32, name: *const u8, len: i32) -> u32 {
    // SAFETY: called by a native with its Env and its bytes.
    let (c, name) = unsafe { (ctx(env), name_at(name, len)) };
    name.and_then(|n| c.vm.prog().find_method(class, n)).unwrap_or(NONE)
}

unsafe extern "C" fn env_field(env: *mut abi::Env, class: u32, name: *const u8, len: i32) -> u32 {
    // SAFETY: called by a native with its Env and its bytes.
    let (c, name) = unsafe { (ctx(env), name_at(name, len)) };
    match name.and_then(|n| c.vm.prog().find_field(class, n)) {
        // (`class` < 65536: a program has at most that many)
        Some(slot) => class << 16 | u32::from(slot),
        None => NONE,
    }
}

/// Field `field` of `obj`: its slot, and whether it holds a reference; None: `obj` isn't an
/// instance of its class, or `field` isn't one.
fn slot_of(c: &Ctx, obj: Ref, field: u32) -> Option<(usize, bool)> {
    let (class, slot) = (field >> 16, (field & 0xffff) as usize);
    let prog = c.vm.prog();
    let k = prog.classes.get(class as usize)?;
    if slot >= k.slots as usize || !prog.is_instance(c.vm.heap.class_of(obj)?, class) {
        return None;
    }
    let is_ref = k.ref_slots.get(slot / 8).is_some_and(|b| b & (1 << (slot % 8)) != 0);
    Some((slot, is_ref))
}

unsafe extern "C" fn env_get_field(env: *mut abi::Env, obj: Ref, field: u32, value: *mut u32) -> i32 {
    // SAFETY: called by a native with its Env.
    let c = unsafe { ctx(env) };
    let Some((slot, is_ref)) = slot_of(c, obj, field) else {
        return REFUSED;
    };
    let Some(v) = c.vm.heap.get(obj, slot) else {
        return REFUSED;
    };
    let v = if is_ref { give(c, v) } else { v };
    if !value.is_null() {
        // SAFETY: the native's place for it.
        unsafe { *value = v };
    }
    0
}

unsafe extern "C" fn env_set_field(env: *mut abi::Env, obj: Ref, field: u32, value: u32) -> i32 {
    // SAFETY: called by a native with its Env.
    let c = unsafe { ctx(env) };
    match slot_of(c, obj, field) {
        Some((_, true)) if value != 0 && !c.vm.heap.is_live(value) => REFUSED,
        Some((slot, _)) if c.vm.heap.set(obj, slot, value) => 0,
        _ => REFUSED,
    }
}

unsafe extern "C" fn env_exception(env: *mut abi::Env) -> Ref {
    // SAFETY: called by a native with its Env.
    unsafe { ctx(env) }.pending
}

unsafe extern "C" fn env_clear(env: *mut abi::Env) {
    // SAFETY: called by a native with its Env.
    unsafe { ctx(env) }.pending = 0;
}

/// Whether `v` may be passed as a value of type `t`: a reference null or a handle of its kind.
fn fits(c: &Ctx, t: &TypeRef, v: u32) -> bool {
    if !is_ref(t) || v == 0 {
        return true;
    }
    match (c.vm.heap.class_of(v), t.dims, t.kind) {
        (None, ..) => false,
        (Some(k), 1.., _) => matches!(k, builtin::ARRAY_PRIM | builtin::ARRAY_REF | builtin::ARRAY_BYTE),
        (Some(k), 0, Kind::Str) => k == builtin::STRING,
        // (an object of another class than declared: the VM checks each use, as without a
        // verifier)
        _ => true,
    }
}

unsafe extern "C" fn env_call(env: *mut abi::Env, method: u32, args: *const u32, n: i32, result: *mut u32) -> i32 {
    // SAFETY: called by a native with its Env and its words.
    let c = unsafe { ctx(env) };
    let args: &[u32] = match usize::try_from(n) {
        Ok(0) => &[],
        // SAFETY: the native's `n` words at `args`.
        Ok(n) if !args.is_null() => unsafe { core::slice::from_raw_parts(args, n) },
        _ => return REFUSED,
    };
    // SAFETY: the runtime's, read here only.
    if unsafe { (*c.rt).natives.depth } >= DEPTH_MAX {
        return REFUSED;
    }
    let prog = c.vm.prog();
    let Some(m) = prog.methods.get(method as usize) else {
        return REFUSED;
    };
    let fine = args.len() == m.params.len() && m.params.iter().zip(args).all(|(t, &v)| fits(c, t, v));
    if !fine {
        return REFUSED;
    }
    // an instance method: on its receiver, of its class, as its class has it
    let target = if m.is(ferrite_format::module::flags::STATIC) {
        method
    } else {
        let recv = c.vm.heap.class_of(args[0]);
        match recv.filter(|&k| prog.is_instance(k, m.class)).and_then(|k| prog.implementation(k, method)) {
            Some(t) if prog.methods[t as usize].params.len() == args.len() => t,
            _ => return REFUSED,
        }
    };
    let returns_ref = is_ref(&prog.methods[target as usize].ret);
    // (made anew: the heap may move, the call's arrays given again)
    c.npinned = 0;
    // SAFETY: the runtime calling this native, not otherwise used while it runs.
    let r = c.vm.invoke(unsafe { &mut *c.rt }, target, args);
    match r {
        Ok(v) => {
            let v = if returns_ref { give(c, v) } else { v };
            if !result.is_null() {
                // SAFETY: the native's place for it.
                unsafe { *result = v };
            }
            0
        }
        Err(f) => match f.fault {
            Fault::Thrown(e) => {
                c.pending = give(c, e);
                THREW
            }
            f => {
                c.fault.get_or_insert(f);
                REFUSED
            }
        },
    }
}

/// The runtime's own symbols for libraries ([`abi::EXPORTS`]): `name`'s address.
pub fn exported(name: &str) -> Option<u32> {
    unsafe extern "C" {
        fn memcpy(d: *mut u8, s: *const u8, n: usize) -> *mut u8;
        fn memmove(d: *mut u8, s: *const u8, n: usize) -> *mut u8;
        fn memset(d: *mut u8, c: i32, n: usize) -> *mut u8;
        fn memcmp(a: *const u8, b: *const u8, n: usize) -> i32;
        fn strlen(s: *const u8) -> usize;
    }
    let f: usize = match name {
        "ferrite_alloc" => ferrite_alloc as *const () as usize,
        "ferrite_free" => ferrite_free as *const () as usize,
        "ferrite_realloc" => ferrite_realloc as *const () as usize,
        "malloc" => c_malloc as *const () as usize,
        "calloc" => c_calloc as *const () as usize,
        "realloc" => c_realloc as *const () as usize,
        "free" => c_free as *const () as usize,
        "aligned_alloc" => c_aligned_alloc as *const () as usize,
        "memcpy" => memcpy as *const () as usize,
        "memmove" => memmove as *const () as usize,
        "memset" => memset as *const () as usize,
        "memcmp" => memcmp as *const () as usize,
        "strlen" => strlen as *const () as usize,
        "ferrite_thread_create" => thread_create as *const () as usize,
        "ferrite_thread_join" => thread_join as *const () as usize,
        "ferrite_thread_detach" => thread_detach as *const () as usize,
        "ferrite_thread_id" => thread_id as *const () as usize,
        "ferrite_wait" => futex_wait as *const () as usize,
        "ferrite_wake" => futex_wake as *const () as usize,
        "ferrite_mutex_lock" => mutex_lock as *const () as usize,
        "ferrite_mutex_unlock" => mutex_unlock as *const () as usize,
        "ferrite_sleep_us" => sleep_us as *const () as usize,
        "ferrite_yield" => yield_now as *const () as usize,
        "ferrite_time_us" => time_us as *const () as usize,
        _ => return None,
    };
    Some(f as u32)
}

/// `size` bytes aligned to `align` (a power of two) from the process's heap; null: no room,
/// or not a layout.
extern "C" fn ferrite_alloc(size: usize, align: usize) -> *mut u8 {
    match Layout::from_size_align(size.max(1), align) {
        // SAFETY: a layout of non-zero size.
        Ok(l) => unsafe { alloc::alloc::alloc(l) },
        Err(_) => core::ptr::null_mut(),
    }
}

/// `p` (from `ferrite_alloc` with this `size` and `align`) given back.
///
/// # Safety
///
/// The library's: `p` as said (else the heap is broken: the process's own doing).
unsafe extern "C" fn ferrite_free(p: *mut u8, size: usize, align: usize) {
    if let (false, Ok(l)) = (p.is_null(), Layout::from_size_align(size.max(1), align)) {
        // SAFETY: the caller's.
        unsafe { alloc::alloc::dealloc(p, l) };
    }
}

/// `p` (from `ferrite_alloc` with `size`, `align`) as `new` bytes, its bytes kept; null: no
/// room (`p` as it was).
///
/// # Safety
///
/// As [`ferrite_free`]'s.
unsafe extern "C" fn ferrite_realloc(p: *mut u8, size: usize, align: usize, new: usize) -> *mut u8 {
    match Layout::from_size_align(size.max(1), align) {
        // SAFETY: the caller's.
        Ok(l) if !p.is_null() => unsafe { alloc::alloc::realloc(p, l, new.max(1)) },
        _ => ferrite_alloc(new, align),
    }
}

/// C's blocks: two words before each, the block's offset from where it was allocated (its
/// alignment, at least 8) and the size asked for.
const C_HEADER: usize = 8;

fn c_alloc(size: usize, align: usize) -> *mut u8 {
    let off = align.max(C_HEADER);
    let Some(total) = size.checked_add(off) else {
        return core::ptr::null_mut();
    };
    let block = ferrite_alloc(total, off);
    if block.is_null() {
        return block;
    }
    // SAFETY: `off` >= 8 bytes of the block before what is given; aligned to 4 at least.
    unsafe {
        let p = block.add(off);
        p.cast::<usize>().sub(2).write(off);
        p.cast::<usize>().sub(1).write(size);
        p
    }
}

/// A C block's offset and size.
///
/// # Safety
///
/// `p` is a C block (`c_alloc`'s).
unsafe fn c_header(p: *mut u8) -> (usize, usize) {
    // SAFETY: the caller's.
    unsafe { (p.cast::<usize>().sub(2).read(), p.cast::<usize>().sub(1).read()) }
}

extern "C" fn c_malloc(size: usize) -> *mut u8 {
    c_alloc(size, C_HEADER)
}

extern "C" fn c_calloc(n: usize, size: usize) -> *mut u8 {
    let Some(total) = n.checked_mul(size) else {
        return core::ptr::null_mut();
    };
    let p = c_alloc(total, C_HEADER);
    if !p.is_null() {
        // SAFETY: `total` bytes just allocated.
        unsafe { p.write_bytes(0, total) };
    }
    p
}

/// # Safety
///
/// `p` null or a C block (else the heap is broken: the process's own doing).
unsafe extern "C" fn c_free(p: *mut u8) {
    if p.is_null() {
        return;
    }
    // SAFETY: the caller's.
    unsafe {
        let (off, size) = c_header(p);
        ferrite_free(p.sub(off), size + off, off);
    }
}

/// # Safety
///
/// As [`c_free`]'s.
unsafe extern "C" fn c_realloc(p: *mut u8, size: usize) -> *mut u8 {
    if p.is_null() {
        return c_malloc(size);
    }
    // SAFETY: the caller's.
    let (_, old) = unsafe { c_header(p) };
    let q = c_alloc(size, C_HEADER);
    if !q.is_null() {
        // SAFETY: two blocks, each of its size; then the old one given back.
        unsafe {
            core::ptr::copy_nonoverlapping(p, q, old.min(size));
            c_free(p);
        }
    }
    q
}

extern "C" fn c_aligned_alloc(align: usize, size: usize) -> *mut u8 {
    if !align.is_power_of_two() {
        return core::ptr::null_mut();
    }
    c_alloc(size, align)
}

// Threads for natives (docs/plan.md, step 11): the kernel's calls (`ferrite_sys::thread`) for
// C. A thread starts at `thread_start`, which runs the native's function and ends with its
// result. None of them may use an `Env` (the VM is the first thread's).

/// A thread's first function: `f(arg)`, then its end with what it returned.
extern "C" fn thread_start(f: u32, arg: u32) -> ! {
    // SAFETY: the function `thread_create` was given, as its declaration says.
    let f: extern "C" fn(*mut u8) -> i32 = unsafe { core::mem::transmute(f as usize) };
    ferrite_sys::thread::exit(f(arg as *mut u8))
}

/// A new thread running `f(arg)` on a stack of `stack` bytes (0: 64 KiB; whole pages): its
/// id, or an error (below 0).
extern "C" fn thread_create(f: extern "C" fn(*mut u8) -> i32, arg: *mut u8, stack: usize) -> i32 {
    let stack = if stack == 0 { ferrite_sys::thread::STACK } else { stack.next_multiple_of(PAGE_SIZE) };
    match ferrite_sys::thread::spawn_raw(thread_start, f as usize as u32, arg as u32, stack) {
        Ok(t) => t as i32,
        Err(e) => e as i32,
    }
}

/// Waits for thread `tid` to end: its result at `code` (unless null); 0, or an error.
///
/// # Safety
///
/// `code` null or the native's place for it.
unsafe extern "C" fn thread_join(tid: u32, code: *mut i32) -> i32 {
    match ferrite_sys::thread::join(tid) {
        Ok(c) => {
            if !code.is_null() {
                // SAFETY: the caller's.
                unsafe { *code = c };
            }
            0
        }
        Err(e) => e as i32,
    }
}

extern "C" fn thread_detach(tid: u32) -> i32 {
    ferrite_sys::thread::detach(tid).map_or_else(|e| e as i32, |()| 0)
}

extern "C" fn thread_id() -> u32 {
    ferrite_sys::thread::id()
}

/// Waits while the word at `addr` is `expected`, until woken or `us` µs (`u32::MAX`: no
/// time): 0, or an error (`Again`, `TimedOut`).
///
/// # Safety
///
/// `addr` a word of the native's, aligned.
unsafe extern "C" fn futex_wait(addr: *const u32, expected: u32, us: u32) -> i32 {
    // SAFETY: the caller's; a word read by the kernel, changed by threads as atomics.
    let word = unsafe { core::sync::atomic::AtomicU32::from_ptr(addr.cast_mut()) };
    let us = (us != u32::MAX).then_some(us);
    ferrite_sys::thread::wait(word, expected, us).map_or_else(|e| e as i32, |()| 0)
}

/// Wakes at most `n` threads waiting at `addr`: how many.
///
/// # Safety
///
/// As [`futex_wait`]'s.
unsafe extern "C" fn futex_wake(addr: *const u32, n: u32) -> i32 {
    // SAFETY: as `futex_wait`'s.
    let word = unsafe { core::sync::atomic::AtomicU32::from_ptr(addr.cast_mut()) };
    ferrite_sys::thread::wake(word, n) as i32
}

/// A lock at the word `m` (0 when free): taken.
///
/// # Safety
///
/// As [`futex_wait`]'s; the word only ever a lock's.
unsafe extern "C" fn mutex_lock(m: *mut u32) {
    // SAFETY: the caller's: `Lock` is its word.
    unsafe { (*m.cast::<ferrite_sys::thread::Lock>()).lock() }
}

/// # Safety
///
/// As [`mutex_lock`]'s, held by the caller.
unsafe extern "C" fn mutex_unlock(m: *mut u32) {
    // SAFETY: as `mutex_lock`'s.
    unsafe { (*m.cast::<ferrite_sys::thread::Lock>()).unlock() }
}

extern "C" fn sleep_us(us: u32) {
    ferrite_sys::sleep_us(u64::from(us));
}

extern "C" fn yield_now() {
    ferrite_sys::yield_now();
}

extern "C" fn time_us() -> u64 {
    ferrite_sys::time_us()
}
