//! Compiling a method's bytecode to ARM (docs/aot.md). The compiler is plain Rust and builds
//! everywhere (it writes bytes, tested on the host); only running its code needs ARM:
//! `Vm::compile` and `run`, feature `aot` on `target_arch = "arm"`.
//!
//! Which methods: those `compile::compile` takes whole (no strings or allocations yet) that
//! loop, and what they call directly, transitively: a loop is where the time goes, and a
//! call between two compiled methods stays in compiled code. Crossing between `tc` and
//! compiled code costs `run_to`'s way round (a call from `tc` into compiled code leaves for
//! `step`, `COMPILED`), more than a small method's body wins, so the rest stays `tc`'s; and
//! `tc` goes on in a compiled caller it returns to (right, if slower: its hot path stays as
//! it was). Each is compiled when it first runs (`run`), so a process holds the code of what
//! it runs.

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
    /// the resume tables (`resumes`' addresses are theirs)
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
    /// Picks the methods to compile into `mem` (before the program runs), each compiled
    /// when it first runs: how many. `sdiv`: the CPU divides (the A15).
    pub fn compile(&mut self, mem: &'static dyn CodeMem, sdiv: bool) -> usize {
        use ferrite_format::module::flags;
        let n = self.rt.len();
        let code = |i: usize| {
            // SAFETY: a method index
            &unsafe { self.prog.methods.sealed(i) }.code
        };
        let ok: Vec<bool> = (0..n)
            .map(|i| !self.rt[i].is(flags::NATIVE) && compile::takes_all(code(i)))
            .collect();
        // the loops, then what they call directly
        let mut pick: Vec<bool> = (0..n).map(|i| ok[i] && loops(code(i))).collect();
        let mut work: Vec<usize> = (0..n).filter(|&i| pick[i]).collect();
        while let Some(i) = work.pop() {
            for m in compile::direct_calls(code(i)) {
                if m < n && ok[m] && !pick[m] {
                    pick[m] = true;
                    work.push(m);
                }
            }
        }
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

    /// Method `m` (picked) compiled now; false: it can't be (it stays `tc`'s from now).
    fn compile_now(&mut self, m: usize) -> bool {
        let (Some(mem), Some(opts)) = (self.aot.mem, self.aot.opts) else {
            return false;
        };
        let statics: &[crate::Rt] = &self.rt;
        let is_static = |i: usize| {
            statics
                .get(i)
                .is_some_and(|r| r.is(ferrite_format::module::flags::STATIC))
        };
        // SAFETY: a method index
        let code = &unsafe { self.prog.methods.sealed(m) }.code;
        let placed = compile::compile(code, opts, &is_static)
            .and_then(|c| Some((mem.place(&c.bytes)?, c)));
        let Some((at, c)) = placed else {
            self.rt[m].flags &= !crate::COMPILED;
            return false;
        };
        let s = &mut self.aot;
        s.entries[m] = at as u32;
        let resume = c.resume.into_boxed_slice();
        // (a boxed slice's address stays when it moves into `tables`)
        s.resumes[m] = resume.as_ptr() as u32;
        s.tables.push(resume);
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
    let c = &mut vm.aot.ctx;
    (c.table, c.table_len, c.arena, c.left) = (table, table_len, arena, budget);
    (c.regs, c.regs_len) = (vm.regs.as_mut_ptr() as usize, vm.regs.len() as u32);
    (c.frames, c.nframes) = (vm.frames.as_mut_ptr() as usize, vm.frames.len() as u32);
    (c.max_frames, c.depth) = (vm.limits.max_frames as u32, vm.depth as u32);
    c.entries = vm.aot.entries.as_ptr() as usize;
    c.resumes = vm.aot.resumes.as_ptr() as usize;
    c.method_regs = vm.aot.method_regs.as_ptr() as usize;
    (c.vm, c.dispatch) = (vmp as usize, dispatch as *const () as usize);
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
