//! Compiling a method's bytecode to ARM (docs/aot.md). The compiler is plain Rust and builds
//! everywhere (it writes bytes, tested on the host); only running its code needs ARM:
//! `Vm::compile` and `run`, feature `aot` on `target_arch = "arm"`.
//!
//! Which methods: those compiled code calls, compiled when it first calls them (`compile`,
//! the code's helper), and the loops, compiled when they first run: a loop is where the time
//! goes, and from one on its callees run compiled too. `tc` hands over only at a loop
//! (`COMPILED`: a call from `tc` into one leaves for `step`, which `run_to` follows into its
//! code); a method compiled because compiled code called it stays `tc`'s when `tc` calls it,
//! and `tc` goes on in a compiled caller it returns to: crossing between the two costs
//! `run_to`'s way round, more than a small method's body wins, and `tc`'s hot path stays as
//! it was. So a process holds the code of what it runs from its loops on.

pub mod asm;
pub mod compile;

#[cfg(all(feature = "aot", target_arch = "arm"))]
use alloc::boxed::Box;
#[cfg(all(feature = "aot", target_arch = "arm"))]
use alloc::vec::Vec;

/// Executable memory, the host's: `place` copies code there and makes it runnable (written,
/// then never written again; the caches made coherent).
pub trait CodeMem {
    /// Where `code` is now, runnable; `None`: no room.
    fn place(&self, code: &[u8]) -> Option<*const u8>;
}

/// A process's compiled code.
#[cfg(all(feature = "aot", target_arch = "arm"))]
#[derive(Default)]
pub(crate) struct State {
    /// the stub's address (0: nothing compiled)
    stub: usize,
    mem: Option<&'static dyn CodeMem>,
    opts: Option<compile::Options>,
    /// per method: its code's address (0: none yet), its resume table's, its register count
    /// (`Ctx::entries` / `resumes` / `method_regs` point at these)
    entries: Vec<u32>,
    resumes: Vec<u32>,
    method_regs: Vec<u32>,
    /// per method: compiling it failed (no room): not tried again at every call
    failed: Vec<bool>,
    /// the resume tables (`resumes`' addresses are theirs), the calls' caches
    tables: Vec<Box<[u32]>>,
    /// methods compiled, their code's bytes
    pub(crate) compiled: (usize, usize),
    ctx: compile::Ctx,
}

/// Whether the method has a loop: a branch to an earlier instruction.
pub fn loops(code: &[u8]) -> bool {
    use ferrite_format::op;
    let mut pc = 0;
    while pc < code.len() {
        let o = code[pc];
        let at = match o {
            op::JMP => Some(1),
            op::JZ | op::JNZ => Some(2),
            op::JEQ..=op::JGE => Some(3),
            op::JEQI..=op::JGEI => Some(4),
            _ => None,
        };
        if let Some(i) = at
            && let (Some(&a), Some(&b)) = (code.get(pc + i), code.get(pc + i + 1))
            && (u16::from_le_bytes([a, b]) as usize) <= pc
        {
            return true;
        }
        match op::len(code, pc) {
            Some(n) => pc += n,
            None => return false,
        }
    }
    false
}

#[cfg(all(feature = "aot", target_arch = "arm"))]
impl crate::Vm {
    /// Compiles into `mem` from now on (before the program runs): the loops as they first
    /// run, what compiled code calls as it first calls it. How many loops. `sdiv`: the CPU
    /// divides (the A15).
    /// The code compiled from now on doesn't count instructions, as a `preempted` build's
    /// (no budget: `steps` only `step`'s): the lang tests run that way too.
    pub fn uncounted(&mut self) {
        if let Some(o) = &mut self.aot.opts {
            o.count = false;
        }
    }

    pub fn compile(&mut self, mem: &'static dyn CodeMem, sdiv: bool) -> usize {
        use ferrite_format::module::flags;
        let n = self.rt.len();
        let pick: Vec<bool> = (0..n)
            .map(|i| {
                // SAFETY: a method index
                let code = &unsafe { self.prog.methods.sealed(i) }.code;
                !self.rt[i].is(flags::NATIVE) && compile::takes_all(code) && loops(code)
            })
            .collect();
        let count = pick.iter().filter(|&&p| p).count();
        if count == 0 {
            return 0;
        }
        let Some(stub) = mem.place(&compile::stub()) else {
            return 0;
        };
        let s = &mut self.aot;
        s.stub = stub as usize;
        s.mem = Some(mem);
        s.opts = Some(compile::Options {
            count: !cfg!(feature = "preempted"),
            sdiv,
        });
        s.entries = alloc::vec![0; n];
        s.resumes = alloc::vec![0; n];
        s.method_regs = self.rt.iter().map(|r| r.regs as u32).collect();
        s.failed = alloc::vec![false; n];
        for (i, p) in pick.into_iter().enumerate() {
            if p {
                self.rt[i].flags |= crate::COMPILED;
            }
        }
        count
    }

    /// Methods compiled so far, their code's bytes.
    pub fn compiled(&self) -> (usize, usize) {
        self.aot.compiled
    }

    /// The methods compiled so far: their indices and their code's addresses.
    pub fn compiled_methods(&self) -> impl Iterator<Item = (usize, u32)> + '_ {
        self.aot.entries.iter().enumerate().filter(|e| *e.1 != 0).map(|(i, &a)| (i, a))
    }

    /// Method `m` compiled now; false: it can't be (a native; no room: it stays `tc`'s).
    fn compile_now(&mut self, m: usize) -> bool {
        let (Some(mem), Some(opts)) = (self.aot.mem, self.aot.opts) else {
            return false;
        };
        if self.aot.failed[m] {
            return false;
        }
        // SAFETY: a method index
        let code = &unsafe { self.prog.methods.sealed(m) }.code;
        if self.rt[m].is(ferrite_format::module::flags::NATIVE) || !compile::takes_all(code) {
            return false;
        }
        let (statics, prog, entries) = (&self.rt[..], &self.prog, &self.aot.entries);
        let callee = |i: usize| match statics.get(i) {
            Some(r) => {
                // SAFETY: a method index (`rt`'s are the methods')
                let params = unsafe { prog.methods.sealed(i) }.params.len() as u32;
                let code = entries.get(i).copied().unwrap_or(0);
                (r.is(ferrite_format::module::flags::STATIC), r.regs as u32, params, code)
            }
            None => (false, 0, 0, 0),
        };
        // SAFETY: a method index
        let code = &unsafe { self.prog.methods.sealed(m) }.code;
        // its calls' caches, as long as the code (a boxed slice's address stays)
        let caches: Box<[u32]> = (0..4 * compile::sites(code))
            .map(|i| if i % 4 == 0 { u32::MAX } else { 0 })
            .collect();
        let placed = compile::compile(code, m, opts, &callee, caches.as_ptr() as u32)
            .and_then(|c| Some((mem.place(&c.bytes)?, c)));
        let Some((at, c)) = placed else {
            self.rt[m].flags &= !crate::COMPILED;
            self.aot.failed[m] = true;
            return false;
        };
        let s = &mut self.aot;
        s.entries[m] = at as u32;
        let resume = c.resume.into_boxed_slice();
        // (a boxed slice's address stays when it moves into `tables`)
        s.resumes[m] = resume.as_ptr() as u32;
        s.tables.push(resume);
        s.tables.push(caches);
        s.compiled = (s.compiled.0 + 1, s.compiled.1 + c.bytes.len());
        true
    }
}

/// `call.virt` / `call.iface`'s target for compiled code (`Ctx::dispatch`): `tc::lookup`'s,
/// u32::MAX for none (a null receiver, a failed lookup: `step`'s).
#[cfg(all(feature = "aot", target_arch = "arm"))]
extern "C" fn dispatch(vm: *mut crate::Vm, receiver: u32, method: u32, how: u32) -> u32 {
    use ferrite_format::op;
    // SAFETY: `run`'s VM, whose code called this; it touches no `Ctx` and moves nothing
    let vm = unsafe { &mut *vm };
    let Some(class) = vm.heap.class_of(receiver) else {
        return u32::MAX;
    };
    let (m, argc) = (method as usize, (how & 0xFF) as usize);
    let t = if how >> 8 == 0 {
        crate::tc::lookup::<{ op::CALL_VIRT }>(vm, class, m, argc)
    } else {
        crate::tc::lookup::<{ op::CALL_IFACE }>(vm, class, m, argc)
    };
    t.map_or(u32::MAX, |t| t as u32)
}

/// A callee for compiled code (`Ctx::compile`): its code's address, compiled now if it has
/// none yet; 0 for none (a native: `step` calls it). The code's pages are written meanwhile
/// (`CodeMem`): no compiled code runs until this returns.
#[cfg(all(feature = "aot", target_arch = "arm"))]
extern "C" fn compile_for(vm: *mut crate::Vm, method: u32) -> u32 {
    // SAFETY: `run`'s VM, whose code called this; `entries` keeps its place (`Ctx::entries`)
    let vm = unsafe { &mut *vm };
    let m = method as usize;
    if vm.aot.entries[m] == 0 && !vm.compile_now(m) {
        return 0;
    }
    vm.aot.entries[m]
}

/// A `Kind::Helper` instruction for compiled code (`Ctx::op`): what `tc`'s handler does, by
/// the same functions of the VM, so the two can't differ; 0: what `tc` leaves for `step`
/// (a fault, a collection to make room, a byte array's `newarr`). The heap's places in
/// `Ctx` after (an allocation may have grown it).
#[cfg(all(feature = "aot", target_arch = "arm"))]
extern "C" fn op(vm: *mut crate::Vm, method: u32, pc: u32, r: *mut u32) -> u32 {
    // SAFETY: `run`'s VM, whose code called this; it moves no frame and no register
    let vm = unsafe { &mut *vm };
    // SAFETY: a compiled method's instruction start (the code was compiled from it)
    let code = unsafe { vm.prog.methods.sealed(method as usize) }.code.as_ptr();
    // SAFETY: as above; `r` the running frame's registers
    let done = unsafe { helper(vm, code.add(pc as usize), r) };
    let (table, table_len, arena) = vm.heap.raw();
    let c = &mut vm.aot.ctx;
    (c.table, c.table_len, c.arena) = (table, table_len, arena);
    done as u32
}

/// # Safety
/// `pc` an instruction start of a loaded method's code, `r` its frame's registers.
#[cfg(all(feature = "aot", target_arch = "arm"))]
unsafe fn helper(vm: &mut crate::Vm, pc: *const u8, r: *mut u32) -> bool {
    use crate::builtin;
    use ferrite_format::op;
    // (the loader checked the operands: registers below the frame's count, classes)
    let b = |i: usize| unsafe { *pc.add(i) } as usize;
    let reg = |i: usize| unsafe { r.add(b(i)) };
    let get = |i: usize| unsafe { *reg(i) };
    let set = |i: usize, v: u32| unsafe { *reg(i) = v };
    match unsafe { *pc } {
        // (a CPU without `sdiv`'s: `Compiler::kind`; by 0 `step`'s)
        o @ (op::DIV | op::REM | op::DIVI | op::REMI) => {
            let x = get(2) as i32;
            let y = match o {
                op::DIV | op::REM => get(3) as i32,
                _ => i16::from_le_bytes([b(3) as u8, b(4) as u8]) as i32,
            };
            if y == 0 {
                return false;
            }
            let v = if matches!(o, op::REM | op::REMI) { x.wrapping_rem(y) } else { x.wrapping_div(y) };
            set(1, v as u32);
        }
        op::NEW => {
            let class = u16::from_le_bytes([b(2) as u8, b(3) as u8]) as usize;
            let slots = vm.slots[class] as usize;
            match vm.heap.alloc(class as u32, slots) {
                Some(h) => set(1, h),
                None => return false,
            }
        }
        op::NEWARR => {
            let len = get(2) as i32;
            let class = match b(3) {
                0 => builtin::ARRAY_PRIM,
                1 => builtin::ARRAY_REF,
                _ => return false,
            };
            match (len >= 0).then(|| vm.heap.alloc(class, len as usize)).flatten() {
                Some(h) => set(1, h),
                None => return false,
            }
        }
        op::BGET => {
            let h = get(2);
            match vm
                .byte_at(h, get(3))
                .ok()
                .and_then(|(w, s)| Some(vm.heap.get(h, w)? >> s & 0xff))
            {
                Some(v) => set(1, v),
                None => return false,
            }
        }
        op::BPUT => {
            let h = get(2);
            let Some((w, s, old)) = vm
                .byte_at(h, get(3))
                .ok()
                .and_then(|(w, s)| Some((w, s, vm.heap.get(h, w)?)))
            else {
                return false;
            };
            vm.heap.set(h, w, (old & !(0xff << s)) | (get(1) & 0xff) << s);
        }
        op::SLEN => {
            let h = get(2);
            if vm.heap.class_of(h) != Some(builtin::STRING) {
                return false;
            }
            match vm.heap.get(h, 1) {
                Some(len) => set(1, len),
                None => return false,
            }
        }
        op::SAT => {
            let h = get(2);
            if vm.heap.class_of(h) != Some(builtin::STRING) {
                return false;
            }
            match vm.char_at(h, get(3)) {
                Ok(c) => set(1, c),
                Err(_) => return false,
            }
        }
        op::SCAT => match vm.concat(get(2), get(3), false) {
            Ok(Some(h)) => set(1, h),
            _ => return false,
        },
        op::SEQ => match vm.str_eq(get(2), get(3)) {
            Ok(eq) => set(1, eq as u32),
            Err(_) => return false,
        },
        op::CONCAT => {
            let k = b(2);
            // SAFETY: the parts are inside the instruction (checked at load)
            let parts = unsafe { core::slice::from_raw_parts(pc.add(3), 2 * k) };
            // SAFETY: `r` points into `regs`
            let base = unsafe { r.offset_from(vm.regs.as_ptr()) } as usize;
            match vm.concat_parts(parts, base, false) {
                Ok(Some(h)) => set(1, h),
                _ => return false,
            }
        }
        o @ (op::I2S | op::B2S | op::C2S) => match vm.prim_text(o, get(2), false) {
            Ok(Some(h)) => set(1, h),
            _ => return false,
        },
        o @ (op::IS | op::AS | op::CAST) => {
            let class = u16::from_le_bytes([b(3) as u8, b(4) as u8]) as u32;
            match vm.class_test(o, get(2), class) {
                Ok(v) => set(1, v),
                Err(_) => return false,
            }
        }
        op::HASH => match vm.hash_of(b(3) as u8, get(2)) {
            Ok(v) => set(1, v),
            Err(_) => return false,
        },
        o @ (op::TYPE | op::NEWT | op::VIEW) => {
            let i = u16::from_le_bytes([b(3) as u8, b(4) as u8]) as u32;
            let ctx = if b(2) == op::NO_REG as usize { 0 } else { get(2) };
            match vm.type_op(o, i, ctx, false) {
                Ok(v) => set(1, v),
                Err(_) => return false,
            }
        }
        op::TYPEOF => {
            let t = vm.types.type_of(&vm.prog, &vm.heap, get(2));
            set(1, t);
        }
        op::CTX => {
            let t = vm.types.ctx(get(2), get(3));
            set(1, t);
        }
        o @ (op::IST | op::AST | op::CASTT) => match vm.type_test(o, get(2), get(3)) {
            Ok(v) => set(1, v),
            Err(_) => return false,
        },
        _ => return false,
    }
    true
}

/// Runs the top frame's method compiled, if it is: `None` when it isn't (`tc` runs it).
/// `budget`: as `tc::run`'s.
#[cfg(all(feature = "aot", target_arch = "arm"))]
pub(crate) fn run(vm: &mut crate::Vm, budget: u32) -> Option<crate::tc::Exit> {
    use crate::tc::Exit;
    let f = *vm.frames.last()?;
    let m = f.method as usize;
    if !vm.rt.get(m)?.is(crate::COMPILED) || vm.aot.entries[m] == 0 && !vm.compile_now(m) {
        return None;
    }
    let entry = vm.aot.entries[m] as usize;
    // SAFETY: a compiled method's resume table, as long as its code
    let off = unsafe { *(vm.aot.resumes[f.method as usize] as *const u32).add(f.pc as usize) };
    let at = entry + off as usize;
    let (table, table_len, arena) = vm.heap.raw();
    let vmp: *mut crate::Vm = vm;
    // SAFETY: `threads::SWITCH`, or the isolate's link's the VM holds (`Vm::switch`)
    let switch = unsafe { &*vm.switch };
    let c = &mut vm.aot.ctx;
    (c.table, c.table_len, c.arena, c.left) = (table, table_len, arena, budget);
    (c.regs, c.regs_len) = (vm.regs.as_mut_ptr() as usize, vm.regs.len() as u32);
    (c.frames, c.nframes) = (vm.frames.as_mut_ptr() as usize, vm.frames.len() as u32);
    (c.max_frames, c.depth) = (vm.limits.max_frames as u32, vm.depth as u32);
    c.entries = vm.aot.entries.as_ptr() as usize;
    c.resumes = vm.aot.resumes.as_ptr() as usize;
    c.method_regs = vm.aot.method_regs.as_ptr() as usize;
    (c.vm, c.dispatch) = (vmp as usize, dispatch as *const () as usize);
    c.op = op as *const () as usize;
    c.compile = compile_for as *const () as usize;
    crate::threads::code_reads(&c.switch, switch);
    let ctx: *mut compile::Ctx = c;
    let regs = c.regs as *mut u32;
    type Stub = extern "C" fn(*mut compile::Ctx, usize, *mut u32, u32) -> u32;
    // SAFETY: the stub `compile::stub` made, placed runnable; `at` an instruction's start in
    // the method's code (the frame's pc: one; its resume entry); the frame's registers
    // reserved. The code reads and writes the frames' registers, the heap's table and arena
    // (checked as `tc`'s handlers check them), `frames` up to `max_frames` (its capacity),
    // and `ctx`; `dispatch` the cache.
    let why = unsafe {
        let stub: Stub = core::mem::transmute(vm.aot.stub);
        stub(ctx, at, regs.add(f.base as usize), budget)
    };
    let c = &vm.aot.ctx;
    let (n, pc, left, ret) = (c.nframes, c.exit_pc, c.left, c.ret);
    // SAFETY: the code wrote every frame up to `n` (within the capacity, `max_frames`)
    unsafe { vm.frames.set_len(n as usize) };
    vm.steps += (budget - left) as u64;
    Some(match why {
        compile::DONE => {
            vm.ret = ret;
            Exit::Done
        }
        compile::AGAIN => Exit::Again,
        _ => {
            vm.frames.last_mut().unwrap().pc = pc;
            if why == compile::BUDGET {
                Exit::Budget
            } else {
                Exit::Slow
            }
        }
    })
}

#[cfg(test)]
mod tests;
