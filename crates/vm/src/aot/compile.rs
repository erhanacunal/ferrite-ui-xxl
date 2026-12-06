//! The template compiler: a method's bytecode, as the loader left it (checked, inlined, its
//! indices rewritten), into A32, an instruction at a time (docs/aot.md, "Code shape").
//!
//! The code does what `tc`'s handlers do on their happy path and nothing more: every fault
//! and uncommon case leaves to `Vm::step` at that instruction (an exit: the pc in `Ctx`,
//! `SLOW`), which decides it; the VM enters again where the frame's pc is then, by the
//! resume table. A method is compiled only when every opcode in it is one the code does or
//! leaves for good (`ret`, `frem`, ...): one with calls, strings or allocations stays the
//! threaded interpreter's for now, so nothing runs slower than it did.
//!
//! Registers, the whole method long (all callee-saved: the stub saves them):
//! r4 `Ctx`, r5 the frame's registers, r6 the handle table, r7 the arena, r8 the table's
//! length, r9 the budget left (a counting build); r0-r3, r12, s0, s1 scratch.

use super::asm::*;
use alloc::vec;
use alloc::vec::Vec;
use ferrite_format::op;

/// What compiled code reads and writes of the VM, its address in r4. The heap's places are
/// filled in before each entry (nothing moves the heap while the code runs: it allocates
/// nothing and calls nothing).
#[repr(C)]
#[derive(Debug, Default)]
pub struct Ctx {
    pub table: usize,
    pub table_len: u32,
    pub arena: usize,
    /// where the code left: an instruction's start
    pub exit_pc: u32,
    /// the budget left when it did (a counting build's)
    pub left: u32,
}

const TABLE: i32 = 0;
const TABLE_LEN: i32 = 4;
const ARENA: i32 = 8;
const EXIT_PC: i32 = 12;
const LEFT: i32 = 16;

/// Why the code left (the stub's result).
pub const SLOW: u32 = 0;
pub const BUDGET: u32 = 1;

/// The CPU and the build the code is for.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// count instructions against a budget (a build that isn't `preempted`)
    pub count: bool,
    /// the CPU has `sdiv` (the A15; the A9 hasn't: a division leaves)
    pub sdiv: bool,
}

/// A method's code.
pub struct Code {
    pub bytes: Vec<u8>,
    /// per byte of the bytecode: at an instruction's start, its code's offset; else `NONE`
    pub resume: Vec<u32>,
}

pub const NONE: u32 = u32::MAX;

/// The heap's block header: `[handle, class, slots]`.
const CLASS: i32 = 4;
const SLOTS: i32 = 8;
const HDR: u32 = 12;

/// The registers the stub saves and every exit restores (ten: the stack stays 8-aligned).
const SAVED: [Reg; 10] = [R3, R4, R5, R6, R7, R8, R9, R10, R11, LR];
const SAVED_PC: [Reg; 10] = [R3, R4, R5, R6, R7, R8, R9, R10, R11, PC];

/// The way in, `extern "C" fn(ctx: *mut Ctx, at: *const u8, regs: *mut u32, budget: u32)
/// -> u32` (`SLOW` / `BUDGET`): saves what the code takes, loads the pinned registers,
/// jumps to `at`. Every exit returns from it.
pub fn stub() -> Vec<u8> {
    let mut a = Asm::new();
    a.push(&SAVED);
    a.mov(R4, R0);
    a.mov(R5, R2);
    a.mov(R9, R3);
    a.ldr(R6, R4, TABLE);
    a.ldr(R8, R4, TABLE_LEN);
    a.ldr(R7, R4, ARENA);
    a.bx(R1);
    a.finish().expect("no branches")
}

/// Whether the compiler takes `o`: the code does it (`true`), or the method leaves at it
/// for `step` every time (also `true`); else the method isn't compiled.
fn takes(o: u8) -> bool {
    matches!(
        o,
        op::NOP
            | op::MOV
            | op::CONST
            | op::RET
            | op::RET_VOID
            | op::JMP
            | op::JZ
            | op::JNZ
            | op::ADD..=op::INV
            | op::EQ..=op::JGE
            | op::GETF
            | op::PUTF
            | op::FADD..=op::F2I
            | op::ALEN
            | op::AGET
            | op::APUT
            | op::ADDI..=op::JGEI
    )
}

/// Method code `code` compiled, or `None` when it has an opcode the compiler doesn't take.
pub fn compile(code: &[u8], opts: Options) -> Option<Code> {
    // the instruction starts (the loader checked the code: whole, its branch targets starts)
    let mut starts = Vec::new();
    let mut pc = 0;
    while pc < code.len() {
        if !takes(code[pc]) {
            return None;
        }
        starts.push(pc);
        pc += op::len(code, pc)?;
    }
    let mut c = Compiler {
        a: Asm::new(),
        code,
        opts,
        at: vec![None; code.len()],
        slow: vec![None; code.len()],
        budget: vec![None; code.len()],
    };
    for &pc in &starts {
        c.at[pc] = Some(c.a.label());
    }
    for &pc in &starts {
        c.instruction(pc);
    }
    c.exits();
    let mut resume = vec![NONE; code.len()];
    for &pc in &starts {
        resume[pc] = c.a.offset(c.at[pc].unwrap()).unwrap();
    }
    Some(Code {
        bytes: c.a.finish().ok()?,
        resume,
    })
}

struct Compiler<'a> {
    a: Asm,
    code: &'a [u8],
    opts: Options,
    /// each instruction start's label
    at: Vec<Option<Label>>,
    /// the exits to `step` at an instruction, made when one is first asked for
    slow: Vec<Option<Label>>,
    budget: Vec<Option<Label>>,
}

impl Compiler<'_> {
    fn byte(&self, pc: usize, i: usize) -> u8 {
        self.code[pc + i]
    }

    fn u16(&self, pc: usize, i: usize) -> usize {
        u16::from_le_bytes([self.code[pc + i], self.code[pc + i + 1]]) as usize
    }

    fn i16(&self, pc: usize, i: usize) -> i32 {
        self.u16(pc, i) as u16 as i16 as i32
    }

    fn target(&self, pc: usize, i: usize) -> Label {
        self.at[self.u16(pc, i)].expect("a branch target is an instruction start")
    }

    fn slow(&mut self, pc: usize) -> Label {
        match self.slow[pc] {
            Some(l) => l,
            None => {
                let l = self.a.label();
                self.slow[pc] = Some(l);
                l
            }
        }
    }

    /// Register operand `i` of the instruction at `pc` into `r`.
    fn ld(&mut self, r: Reg, pc: usize, i: usize) {
        let v = self.byte(pc, i) as i32;
        self.a.ldr(r, R5, 4 * v);
    }

    fn st(&mut self, r: Reg, pc: usize, i: usize) {
        let v = self.byte(pc, i) as i32;
        self.a.str(r, R5, 4 * v);
    }

    fn vld(&mut self, s: SReg, pc: usize, i: usize) {
        let v = self.byte(pc, i) as i32;
        self.a.vldr(s, R5, 4 * v);
    }

    fn vst(&mut self, s: SReg, pc: usize, i: usize) {
        let v = self.byte(pc, i) as i32;
        self.a.vstr(s, R5, 4 * v);
    }

    /// `cmp r, #k` however `k` fits.
    fn cmp_imm(&mut self, r: Reg, k: i32) {
        if Op2::imm(k as u32).is_some() {
            self.a.cmp(r, Op2::Imm(k as u32));
        } else if Op2::imm(k.wrapping_neg() as u32).is_some() {
            self.a.cmn(r, Op2::Imm(k.wrapping_neg() as u32));
        } else {
            self.a.mov32(R12, k as u32);
            self.a.cmp(r, R12);
        }
    }

    /// The object whose handle is in r0: its block's address into r1, else (null, freed,
    /// not a handle) to `step`.
    fn object(&mut self, pc: usize) {
        let slow = self.slow(pc);
        self.a.cmp(R0, R8);
        self.a.b_if(Cond::Hs, slow);
        self.a.ldr_idx(R1, R6, R0, 2);
        self.a.cmn(R1, Op2::Imm(1));
        self.a.b_if(Cond::Eq, slow);
        self.a.add(R1, R7, Op2::Shifted(R1, Shift::Lsl, 2));
    }

    /// The block in r1 a word array (`ARRAY_PRIM` / `ARRAY_REF`), else to `step`.
    fn word_array(&mut self, pc: usize) {
        let slow = self.slow(pc);
        self.a.ldr(R2, R1, CLASS);
        // the two classes are 0xFFFF_FF00 and 0xFFFF_FF01
        self.a.orr(R2, R2, Op2::Imm(1));
        self.a.cmn(R2, Op2::Imm(0xFF));
        self.a.b_if(Cond::Ne, slow);
    }

    /// The address of slot `slot` of the block in r1 into r1 + the returned offset.
    fn field(&mut self, pc: usize, slot: usize) -> i32 {
        let slow = self.slow(pc);
        self.a.ldr(R2, R1, SLOTS);
        self.cmp_imm(R2, slot as i32);
        // slots <= slot
        self.a.b_if(Cond::Ls, slow);
        let off = HDR as usize + 4 * slot;
        if off < 4096 {
            off as i32
        } else {
            self.a.mov32(R12, off as u32);
            self.a.add(R1, R1, R12);
            0
        }
    }

    fn instruction(&mut self, pc: usize) {
        let at = self.at[pc].unwrap();
        self.a.bind(at);
        if self.opts.count {
            // as `tc::next!`: none left, out before it
            let out = self.a.label();
            self.budget[pc] = Some(out);
            self.a.cmp(R9, Op2::Imm(0));
            self.a.b_if(Cond::Eq, out);
            self.a.sub(R9, R9, Op2::Imm(1));
        }
        let o = self.code[pc];
        match o {
            op::NOP => {}
            op::MOV => {
                self.ld(R0, pc, 2);
                self.st(R0, pc, 1);
            }
            op::CONST => {
                let v = u32::from_le_bytes([
                    self.byte(pc, 2),
                    self.byte(pc, 3),
                    self.byte(pc, 4),
                    self.byte(pc, 5),
                ]);
                self.a.mov32(R0, v);
                self.st(R0, pc, 1);
            }
            op::JMP => {
                let t = self.target(pc, 1);
                self.a.b(t);
            }
            op::JZ | op::JNZ => {
                let t = self.target(pc, 2);
                self.ld(R0, pc, 1);
                self.a.cmp(R0, Op2::Imm(0));
                self.a.b_if(if o == op::JZ { Cond::Eq } else { Cond::Ne }, t);
            }
            op::ADD..=op::USHR | op::EQ..=op::GE => self.binary(pc, o),
            op::NEG | op::NOT | op::INV => {
                self.ld(R0, pc, 2);
                match o {
                    op::NEG => self.a.rsb(R0, R0, Op2::Imm(0)),
                    op::NOT => {
                        self.a.cmp(R0, Op2::Imm(0));
                        self.a.mov(R0, Op2::Imm(0));
                        self.a.mov_if(Cond::Eq, R0, Op2::Imm(1));
                    }
                    _ => self.a.mvn(R0, R0),
                }
                self.st(R0, pc, 1);
            }
            op::JEQ..=op::JGE => {
                let t = self.target(pc, 3);
                self.ld(R0, pc, 1);
                self.ld(R1, pc, 2);
                self.a.cmp(R0, R1);
                self.a.b_if(int_cond(o - op::JEQ), t);
            }
            op::ADDI..=op::USHRI => self.immediate(pc, o),
            op::JEQI..=op::JGEI => {
                let t = self.target(pc, 4);
                let k = self.i16(pc, 2);
                self.ld(R0, pc, 1);
                self.cmp_imm(R0, k);
                self.a.b_if(int_cond(o - op::JEQI), t);
            }
            op::FADD | op::FSUB | op::FMUL | op::FDIV => {
                self.vld(S0, pc, 2);
                self.vld(S1, pc, 3);
                match o {
                    op::FADD => self.a.vadd(S0, S0, S1),
                    op::FSUB => self.a.vsub(S0, S0, S1),
                    op::FMUL => self.a.vmul(S0, S0, S1),
                    _ => self.a.vdiv(S0, S0, S1),
                }
                self.vst(S0, pc, 1);
            }
            op::FEQ..=op::FGE => {
                self.vld(S0, pc, 2);
                self.vld(S1, pc, 3);
                self.a.vcmp(S0, S1);
                self.a.vmrs();
                // after `vmrs`: unordered (a NaN) is N=0 Z=0 C=1 V=1, so each of these is
                // false with a NaN but `ne`, as Rust's comparisons
                let c = match o {
                    op::FEQ => Cond::Eq,
                    op::FNE => Cond::Ne,
                    op::FLT => Cond::Mi,
                    op::FLE => Cond::Ls,
                    op::FGT => Cond::Gt,
                    _ => Cond::Ge,
                };
                self.a.mov(R0, Op2::Imm(0));
                self.a.mov_if(c, R0, Op2::Imm(1));
                self.st(R0, pc, 1);
            }
            op::FNEG => {
                // the sign bit, as Rust's `-x`
                self.ld(R0, pc, 2);
                self.a.eor(R0, R0, Op2::Imm(0x8000_0000));
                self.st(R0, pc, 1);
            }
            op::I2F | op::F2I => {
                self.vld(S0, pc, 2);
                if o == op::I2F {
                    self.a.vcvt_f32_s32(S0, S0);
                } else {
                    // toward zero, saturating, NaN 0: Rust's `as`
                    self.a.vcvt_s32_f32(S0, S0);
                }
                self.vst(S0, pc, 1);
            }
            op::GETF | op::PUTF => {
                let slot = self.u16(pc, 3);
                self.ld(R0, pc, 2);
                self.object(pc);
                let off = self.field(pc, slot);
                if o == op::GETF {
                    self.a.ldr(R0, R1, off);
                    self.st(R0, pc, 1);
                } else {
                    self.ld(R0, pc, 1);
                    self.a.str(R0, R1, off);
                }
            }
            op::ALEN => {
                // a byte array's length is `step`'s
                self.ld(R0, pc, 2);
                self.object(pc);
                self.word_array(pc);
                self.a.ldr(R0, R1, SLOTS);
                self.st(R0, pc, 1);
            }
            op::AGET | op::APUT => {
                let slow = self.slow(pc);
                self.ld(R0, pc, 2);
                self.object(pc);
                self.word_array(pc);
                self.a.ldr(R2, R1, SLOTS);
                self.ld(R3, pc, 3);
                // unsigned: a negative index is out of range too
                self.a.cmp(R3, R2);
                self.a.b_if(Cond::Hs, slow);
                self.a.add(R1, R1, Op2::Imm(HDR));
                if o == op::AGET {
                    self.a.ldr_idx(R0, R1, R3, 2);
                    self.st(R0, pc, 1);
                } else {
                    self.ld(R0, pc, 1);
                    self.a.str_idx(R0, R1, R3, 2);
                }
            }
            // `ret`, `ret.void` (a frame popped), `frem`: `step`'s every time
            _ => {
                let slow = self.slow(pc);
                self.a.b(slow);
            }
        }
    }

    /// `a = b op c` on ints.
    fn binary(&mut self, pc: usize, o: u8) {
        self.ld(R0, pc, 2);
        self.ld(R1, pc, 3);
        match o {
            op::ADD => self.a.add(R0, R0, R1),
            op::SUB => self.a.sub(R0, R0, R1),
            op::MUL => self.a.mul(R0, R0, R1),
            op::AND => self.a.and(R0, R0, R1),
            op::OR => self.a.orr(R0, R0, R1),
            op::XOR => self.a.eor(R0, R0, R1),
            op::SHL | op::SHR | op::USHR => {
                // Rust's `wrapping_sh*`: the count's low five bits (ARM's takes eight)
                self.a.and(R1, R1, Op2::Imm(31));
                let s = match o {
                    op::SHL => Shift::Lsl,
                    op::SHR => Shift::Asr,
                    _ => Shift::Lsr,
                };
                self.a.mov(R0, Op2::ShiftedBy(R0, s, R1));
            }
            op::DIV | op::REM => {
                let slow = self.slow(pc);
                if !self.opts.sdiv {
                    self.a.b(slow);
                    return;
                }
                self.a.cmp(R1, Op2::Imm(0));
                self.a.b_if(Cond::Eq, slow);
                self.divide(o == op::REM);
            }
            _ => {
                self.a.cmp(R0, R1);
                self.a.mov(R0, Op2::Imm(0));
                self.a.mov_if(int_cond(o - op::EQ), R0, Op2::Imm(1));
            }
        }
        self.st(R0, pc, 1);
    }

    /// r0 = r0 / r1 (or r0 % r1), r1 not 0: `sdiv` gives `i32::MIN / -1` as `i32::MIN`,
    /// `wrapping_div`'s, and the remainder from it 0, `wrapping_rem`'s.
    fn divide(&mut self, rem: bool) {
        if rem {
            self.a.sdiv(R2, R0, R1);
            self.a.mls(R0, R2, R1, R0);
        } else {
            self.a.sdiv(R0, R0, R1);
        }
    }

    /// `a = b op imm`.
    fn immediate(&mut self, pc: usize, o: u8) {
        let k = self.i16(pc, 3);
        self.ld(R0, pc, 2);
        let fits = Op2::imm(k as u32).is_some();
        match o {
            op::ADDI if fits => self.a.add(R0, R0, Op2::Imm(k as u32)),
            op::ADDI if Op2::imm(k.wrapping_neg() as u32).is_some() => {
                self.a.sub(R0, R0, Op2::Imm(k.wrapping_neg() as u32))
            }
            op::ANDI if fits => self.a.and(R0, R0, Op2::Imm(k as u32)),
            op::ORI if fits => self.a.orr(R0, R0, Op2::Imm(k as u32)),
            op::XORI if fits => self.a.eor(R0, R0, Op2::Imm(k as u32)),
            op::SHLI | op::SHRI | op::USHRI => {
                let n = (k & 31) as u8;
                if n != 0 {
                    let s = match o {
                        op::SHLI => Shift::Lsl,
                        op::SHRI => Shift::Asr,
                        _ => Shift::Lsr,
                    };
                    self.a.mov(R0, Op2::Shifted(R0, s, n));
                }
            }
            op::DIVI | op::REMI => {
                if k == 0 || !self.opts.sdiv {
                    // (by 0 doesn't load; kept out as `tc`'s)
                    let slow = self.slow(pc);
                    self.a.b(slow);
                    return;
                }
                self.a.mov32(R1, k as u32);
                self.divide(o == op::REMI);
            }
            _ => {
                self.a.mov32(R1, k as u32);
                match o {
                    op::ADDI => self.a.add(R0, R0, R1),
                    op::MULI => self.a.mul(R0, R0, R1),
                    op::ANDI => self.a.and(R0, R0, R1),
                    op::ORI => self.a.orr(R0, R0, R1),
                    _ => self.a.eor(R0, R0, R1),
                }
            }
        }
        self.st(R0, pc, 1);
    }

    /// The exits asked for, after the method's code: each writes where it left, the
    /// budget, and returns from the stub.
    fn exits(&mut self) {
        for pc in 0..self.code.len() {
            if let Some(l) = self.slow[pc] {
                self.a.bind(l);
                if self.opts.count {
                    // `step` counts it (as `tc::out_slow`)
                    self.a.add(R9, R9, Op2::Imm(1));
                }
                self.leave(pc, SLOW);
            }
            if let Some(l) = self.budget[pc] {
                self.a.bind(l);
                self.leave(pc, BUDGET);
            }
        }
    }

    fn leave(&mut self, pc: usize, why: u32) {
        if self.opts.count {
            self.a.str(R9, R4, LEFT);
        }
        self.a.mov32(R0, pc as u32);
        self.a.str(R0, R4, EXIT_PC);
        self.a.mov(R0, Op2::Imm(why));
        self.a.pop(&SAVED_PC);
    }
}

/// `op::compare`'s `k` as a condition.
fn int_cond(k: u8) -> Cond {
    [Cond::Eq, Cond::Ne, Cond::Lt, Cond::Le, Cond::Gt, Cond::Ge][k as usize]
}
