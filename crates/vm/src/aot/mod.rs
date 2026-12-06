//! Compiling a method's bytecode to ARM (docs/aot.md). The compiler is plain Rust and builds
//! everywhere (it writes bytes, tested on the host); only running its code needs ARM:
//! `Vm::compile` and `run`, feature `aot` on `target_arch = "arm"`.
//!
//! Which methods: those `compile::compile` takes (no calls, strings or allocations yet) with
//! a loop (a branch backwards). A method without one runs a few instructions a call, and a
//! call into compiled code goes through `step` (`tc`'s `call` leaves for it), slower than
//! `tc`'s; a loop is where the time goes.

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
    /// per method, its code if it has some
    methods: Vec<Option<Compiled>>,
    ctx: compile::Ctx,
}

#[cfg(all(feature = "aot", target_arch = "arm"))]
struct Compiled {
    entry: usize,
    resume: Box<[u32]>,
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
    /// Compiles the methods worth it into `mem`, all in one piece with the stub (once,
    /// before the program runs): how many, and the code's bytes. `sdiv`: the CPU divides
    /// (the A15).
    pub fn compile(&mut self, mem: &dyn CodeMem, sdiv: bool) -> (usize, usize) {
        let opts = compile::Options {
            count: !cfg!(feature = "preempted"),
            sdiv,
        };
        // the stub first, then each method's code (all A32: offsets stay multiples of 4)
        let mut all = compile::stub();
        let mut found = Vec::new();
        for i in 0..self.rt.len() {
            if self.rt[i].is(ferrite_format::module::flags::NATIVE) {
                continue;
            }
            // SAFETY: a method index
            let m = unsafe { self.prog.methods.sealed(i) };
            if !loops(&m.code) {
                continue;
            }
            if let Some(c) = compile::compile(&m.code, opts) {
                found.push((i, all.len(), c.resume.into_boxed_slice()));
                all.extend_from_slice(&c.bytes);
            }
        }
        if found.is_empty() {
            return (0, 0);
        }
        let Some(base) = mem.place(&all) else {
            return (0, 0);
        };
        let base = base as usize;
        self.aot.stub = base;
        self.aot.methods = (0..self.rt.len()).map(|_| None).collect();
        let count = found.len();
        for (i, off, resume) in found {
            self.rt[i].flags |= crate::COMPILED;
            self.aot.methods[i] = Some(Compiled {
                entry: base + off,
                resume,
            });
        }
        (count, all.len())
    }
}

/// Runs the top frame's method compiled, if it is: `None` when it isn't (`tc` runs it).
/// `budget`: as `tc::run`'s.
#[cfg(all(feature = "aot", target_arch = "arm"))]
pub(crate) fn run(vm: &mut crate::Vm, budget: u32) -> Option<crate::tc::Exit> {
    use crate::tc::Exit;
    let f = *vm.frames.last()?;
    let m = vm.aot.methods.get(f.method as usize)?.as_ref()?;
    let at = m.entry + m.resume[f.pc as usize] as usize;
    let (table, table_len, arena) = vm.heap.raw();
    let ctx = &mut vm.aot.ctx;
    (ctx.table, ctx.table_len, ctx.arena, ctx.left) = (table, table_len, arena, budget);
    type Stub = extern "C" fn(*mut compile::Ctx, usize, *mut u32, u32) -> u32;
    // SAFETY: the stub `compile::stub` made, placed runnable; `at` an instruction's start in
    // the method's code (the frame's pc: one; its resume entry); the frame's registers
    // reserved; the code reads and writes only those, the heap's table and arena (checked
    // as `tc`'s handlers check them), and `ctx`.
    let why = unsafe {
        let stub: Stub = core::mem::transmute(vm.aot.stub);
        stub(ctx, at, vm.regs.as_mut_ptr().add(f.base as usize), budget)
    };
    let (pc, left) = (vm.aot.ctx.exit_pc, vm.aot.ctx.left);
    vm.frames.last_mut().unwrap().pc = pc;
    vm.steps += (budget - left) as u64;
    Some(if why == compile::BUDGET {
        Exit::Budget
    } else {
        Exit::Slow
    })
}

#[cfg(test)]
mod tests;
