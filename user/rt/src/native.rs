//! An app's native libraries (docs/plan.md, "Native libraries"; Android's linker and JNI): its
//! packages' `lib/*.so` loaded into pages of this process (`ferrite_abi::dylib`: mapped
//! writable, copied, relocated, then each page its access: code read and run, never written),
//! their `extern` methods bound to the functions they export by name
//! (`ferrite_abi::native::symbol`), and called as C functions with the [`Env`] the VM gives
//! them. A native is this process's own code: it may fault (the kernel ends the process) or
//! never return (the kernel stops it: it doesn't look at its mail).

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::arch::global_asm;

use ferrite_abi::native::{self as abi, Ref};
use ferrite_abi::{LIBRARIES_END, LIBRARIES_START, PAGE_SIZE, dylib, prot};
use ferrite_format::module::Resource;
use ferrite_format::{Kind, MethodDef};
use ferrite_sys::println;
use ferrite_vm::{Fault, Heap, Native, Program, System as _, builtin, hosted};

/// Set in a [`Native`]'s id for a bound native (the rest: its index).
pub const BOUND: u32 = 0x4000_0000;
/// Float parameters a native may have at most (s0-s15).
const FLOATS: usize = 16;
/// Arrays a native may be given in place during one call (each once).
const PINS: usize = 16;

/// A loaded library.
struct Library {
    name: String,
    /// its exported functions: name, address
    symbols: Vec<(String, u32)>,
}

/// How a parameter is passed: in a core register (or on the stack), or a VFP one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Arg {
    Word,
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
}

impl Natives {
    /// Loads `files` (a module's `libraries`): Err says which and why.
    pub fn load(&mut self, files: &[Resource]) -> Result<(), String> {
        for f in files {
            self.load_one(f).map_err(|e| alloc::format!("native library {}: {e}", f.name))?;
        }
        Ok(())
    }

    fn load_one(&mut self, f: &Resource) -> Result<(), String> {
        let t0 = ferrite_sys::time_us();
        let lib = dylib::parse(&f.data).map_err(|e| alloc::format!("{e:?}"))?;
        let at = LIBRARIES_START.max(self.next);
        let span = lib.span();
        if at + span > LIBRARIES_END {
            return Err("no room for it".into());
        }
        ferrite_sys::map(at, span, prot::WRITE).map_err(|e| alloc::format!("map: {e:?}"))?;
        self.next = at + span + PAGE_SIZE;
        // SAFETY: pages just mapped, writable, this loader's alone until protected below.
        let image = unsafe { core::slice::from_raw_parts_mut(at as *mut u8, span) };
        let loaded = lib.load(image, at as u32).map_err(|e| match e {
            dylib::Error::Undefined(n) => {
                alloc::format!("it uses `{}`, which it doesn't define", dylib::name_at(image, n).unwrap_or("?"))
            }
            e => alloc::format!("{e:?}"),
        })?;
        let symbols: Vec<(String, u32)> =
            loaded.symbols(image).filter(|(n, _)| n.starts_with("fr_")).map(|(n, a)| (n.to_string(), a)).collect();
        let inits: Vec<u32> = loaded.inits(image).collect();
        for (off, len, access) in lib.runs() {
            let (va, r) = (at + off, match access {
                None => ferrite_sys::unmap(at + off, len),
                Some(dylib::Access::Write) => Ok(()),
                Some(dylib::Access::Read) => ferrite_sys::protect(at + off, len, prot::READ),
                // (the instruction caches see what was written: the kernel's)
                Some(dylib::Access::Run) => ferrite_sys::protect(at + off, len, prot::EXEC),
            });
            r.map_err(|e| alloc::format!("pages at {va:#x}: {e:?}"))?;
        }
        for i in inits {
            // SAFETY: the library's initializer, as its file says (its own code: it may fault,
            // which ends this process, as any of its code may).
            let init: extern "C" fn() = unsafe { core::mem::transmute(i as usize) };
            init();
        }
        println!(
            "{}: at {at:#x}, {} KiB, {} natives, in {} us",
            f.name,
            span / 1024,
            symbols.len(),
            ferrite_sys::time_us() - t0
        );
        self.libraries.push(Library { name: f.name.clone(), symbols });
        Ok(())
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
            .flat_map(|l| l.symbols.iter())
            .find(|(n, _)| abi::is_symbol(n, class, method))?
            .1;
        let params: Vec<Arg> = def
            .params
            .iter()
            .map(|t| if t.kind == Kind::Float && t.dims == 0 { Arg::Float } else { Arg::Word })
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

    /// Calls bound native `i` with `args` (as the VM has them: words).
    pub fn call(&mut self, i: u32, args: &[u32], heap: &mut Heap) -> Result<u32, Fault> {
        let b = self.bound.get(i as usize).ok_or(Fault::BadAccess)?;
        let mut ctx = Ctx {
            env: ENV,
            heap,
            pinned: [0; PINS],
            npinned: 0,
            thrown: None,
        };
        let mut frame = Frame {
            f: b.address,
            core: [0; 4],
            floats: [0; FLOATS],
            nstack: 0,
            stack: core::ptr::null(),
            ret: 0,
            retf: 0,
        };
        // the Env first, then the arguments as AAPCS has them: words in r0-r3 then on the
        // stack, floats in s0-s15
        frame.core[0] = (&raw mut ctx.env) as u32;
        let (mut nc, mut nf) = (1, 0);
        let mut stack = [0u32; 256];
        let mut ns = 0;
        for (&a, &v) in b.params.iter().zip(args) {
            match a {
                Arg::Float => {
                    frame.floats[nf] = v;
                    nf += 1;
                }
                Arg::Word if nc < 4 => {
                    frame.core[nc] = v;
                    nc += 1;
                }
                Arg::Word => {
                    stack[ns] = v;
                    ns += 1;
                }
            }
        }
        frame.nstack = ns as u32;
        frame.stack = stack.as_ptr();
        // SAFETY: the library's function for this method, called as the ABI it was built
        // for says, with the arguments its symbol's method declares; the `Env` and what it
        // points at live until it returns (`ctx`, `heap`). What the native does is its own.
        unsafe { ferrite_rt_call_native(&mut frame) };
        let ret = b.ret;
        let heap = ctx.heap;
        if let Some(message) = ctx.thrown.take() {
            return Err(self.throw(heap, &message));
        }
        let v = frame.ret;
        let class = |h: u32| heap.class_of(h);
        Ok(match ret {
            Ret::Void => 0,
            Ret::Int => v,
            Ret::Bool => u32::from(v != 0),
            Ret::Byte => v & 0xff,
            Ret::Float => frame.retf,
            _ if v == 0 => 0,
            Ret::Object if heap.is_live(v) => v,
            Ret::String if class(v) == Some(builtin::STRING) => v,
            Ret::Array
                if matches!(class(v), Some(builtin::ARRAY_PRIM | builtin::ARRAY_REF | builtin::ARRAY_BYTE)) =>
            {
                v
            }
            // (a handle that isn't one, or not of its kind)
            _ => return Err(Fault::BadAccess),
        })
    }

    /// A `Ferrite.Exception` with `message`, thrown.
    fn throw(&self, heap: &mut Heap, message: &str) -> Fault {
        let Some((class, slots, slot)) = self.exception else {
            return Fault::Native(0);
        };
        let (Some(e), Some(m)) = (hosted::new_object(heap, class, slots), hosted::new_string(heap, message)) else {
            return Fault::OutOfMemory;
        };
        heap.set(e, slot, m);
        Fault::Thrown(e)
    }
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
struct Ctx<'h> {
    env: abi::Env,
    heap: &'h mut Heap,
    /// the arrays given in place, so far
    pinned: [Ref; PINS],
    npinned: usize,
    /// the message of the exception to throw
    thrown: Option<String>,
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
};

/// The call's state from the `Env` its native was given.
///
/// # Safety
///
/// `env` is the one [`Natives::call`] gave (the first field of its `Ctx`), during the call.
unsafe fn ctx<'a>(env: *mut abi::Env) -> &'a mut Ctx<'a> {
    // SAFETY: the caller's; `Ctx` is `repr(C)` with the `Env` first.
    unsafe { &mut *env.cast::<Ctx>() }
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

unsafe extern "C" fn env_length(env: *mut abi::Env, r: Ref) -> i32 {
    // SAFETY: called by a native with its Env.
    let c = unsafe { ctx(env) };
    hosted::length(c.heap, r).map_or(-1, |n| n as i32)
}

/// Whether `r` may be given in place (not yet during this call): then counted.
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
    if hosted::words(c.heap, r).is_none() || !pin(c, r) {
        return core::ptr::null_mut();
    }
    hosted::words(c.heap, r).map_or(core::ptr::null_mut(), |w| w.as_mut_ptr())
}

unsafe extern "C" fn env_bytes(env: *mut abi::Env, r: Ref) -> *mut u8 {
    // SAFETY: called by a native with its Env.
    let c = unsafe { ctx(env) };
    if hosted::bytes(c.heap, r).is_none() || !pin(c, r) {
        return core::ptr::null_mut();
    }
    hosted::bytes(c.heap, r).map_or(core::ptr::null_mut(), |b| b.as_mut_ptr())
}

unsafe extern "C" fn env_text(env: *mut abi::Env, r: Ref, len: *mut i32) -> *const u8 {
    // SAFETY: called by a native with its Env.
    let c = unsafe { ctx(env) };
    match hosted::text(c.heap, r) {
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

unsafe extern "C" fn env_new_string(env: *mut abi::Env, utf8: *const u8, len: i32) -> Ref {
    // SAFETY: called by a native with its Env and its bytes.
    let (c, b) = unsafe { (ctx(env), bytes_at(utf8, len)) };
    core::str::from_utf8(b).ok().and_then(|s| hosted::new_string(c.heap, s)).unwrap_or(0)
}

unsafe extern "C" fn env_new_words(env: *mut abi::Env, n: i32) -> Ref {
    // SAFETY: called by a native with its Env.
    let c = unsafe { ctx(env) };
    usize::try_from(n).ok().and_then(|n| hosted::new_words(c.heap, n)).unwrap_or(0)
}

unsafe extern "C" fn env_new_bytes(env: *mut abi::Env, n: i32) -> Ref {
    // SAFETY: called by a native with its Env.
    let c = unsafe { ctx(env) };
    usize::try_from(n).ok().and_then(|n| hosted::new_bytes(c.heap, n)).unwrap_or(0)
}

unsafe extern "C" fn env_throw(env: *mut abi::Env, utf8: *const u8, len: i32) {
    // SAFETY: called by a native with its Env and its bytes.
    let (c, b) = unsafe { (ctx(env), bytes_at(utf8, len)) };
    c.thrown = Some(String::from_utf8_lossy(b).into_owned());
}

unsafe extern "C" fn env_log(_env: *mut abi::Env, utf8: *const u8, len: i32) {
    // SAFETY: called by a native with its bytes.
    let b = unsafe { bytes_at(utf8, len) };
    crate::CLIENT.log(0, &String::from_utf8_lossy(b));
}
