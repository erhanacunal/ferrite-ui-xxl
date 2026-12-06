//! The template compiler: a method's bytecode, as the loader left it (checked, inlined, its
//! indices rewritten), into A32, an instruction at a time (docs/aot.md, "Code shape").
//!
//! The code does what `tc`'s handlers do on their happy path and nothing more: every fault
//! and uncommon case leaves to `Vm::step` at that instruction (an exit: the pc in `Ctx`,
//! `SLOW`), which decides it; the VM enters again where the frame's pc is then, by the
//! resume table. Each opcode is the code's own (`Kind::Code`), or a helper's that does what
//! `tc`'s handler does by the same functions of the VM (`Kind::Helper`: allocations,
//! strings, byte arrays; `aot::op`), or `step`'s every time as it is `tc`'s
//! (`Kind::Step`: casts, `throw`, ...).
//!
//! Calls and returns are the code's, as `tc`'s: a call pushes the callee's `Frame` into
//! `Vm::frames` in place and jumps to its code when it has some (else leaves for `step`);
//! a return pops it and continues in the caller's code, or leaves (`AGAIN`) when the caller
//! has none, or (`DONE`) at `Vm::depth`. So the frames stay the truth for everything else.
//!
//! Registers (all callee-saved: the stub saves them; a helper called keeps them):
//! r4 `Ctx`, r5 the frame's registers, r6 the handle table, r7 the arena, r8 the table's
//! length, r9 the budget left (a counting build); r0-r3, r10-r12, lr, s0, s1 scratch.

use super::asm::*;
use alloc::vec;
use alloc::vec::Vec;
use ferrite_format::op;

/// What compiled code reads and writes of the VM, its address in r4 (32-bit words: on ARM,
/// where it runs). Filled in before each entry; nothing moves while the code runs (it
/// allocates nothing, never grows `regs`, `frames` has room for `max_frames`).
#[repr(C)]
#[derive(Debug, Default)]
pub struct Ctx {
    pub table: usize,
    pub table_len: u32,
    pub arena: usize,
    /// where the code left: an instruction's start of the top frame's method
    pub exit_pc: u32,
    /// the budget left when it did (a counting build's)
    pub left: u32,
    /// `Vm::regs`: its address, its length
    pub regs: usize,
    pub regs_len: u32,
    /// `Vm::frames`: its address, how many (the code pushes and pops), at most
    pub frames: usize,
    pub nframes: u32,
    pub max_frames: u32,
    /// `Vm::depth`: a return to it leaves (`DONE`)
    pub depth: u32,
    /// per method: its code's address (0: none), its resume table's, its register count
    pub entries: usize,
    pub resumes: usize,
    pub method_regs: usize,
    /// the VM and `dispatch(vm, receiver, method, argc | kind << 8) -> method or u32::MAX`
    pub vm: usize,
    pub dispatch: usize,
    /// the value a `DONE` return gave
    pub ret: u32,
    /// `op(vm, method, pc, regs) -> 1 done, 0 for step`: a `Kind::Helper` instruction
    pub op: usize,
    /// `compile(vm, method) -> its code's address, 0 for none` (a native's, ...): a callee
    /// compiled when compiled code first calls it
    pub compile: usize,
}

const TABLE: i32 = 0;
const TABLE_LEN: i32 = 4;
const ARENA: i32 = 8;
const EXIT_PC: i32 = 12;
const LEFT: i32 = 16;
const REGS: i32 = 20;
const REGS_LEN: i32 = 24;
const FRAMES: i32 = 28;
const NFRAMES: i32 = 32;
const MAX_FRAMES: i32 = 36;
const DEPTH: i32 = 40;
const ENTRIES: i32 = 44;
const RESUMES: i32 = 48;
const METHOD_REGS: i32 = 52;
const VM: i32 = 56;
const DISPATCH: i32 = 60;
const RET: i32 = 64;
const OP: i32 = 68;
const COMPILE: i32 = 72;

/// The offsets above are `Ctx`'s where the code runs.
#[cfg(target_pointer_width = "32")]
const _: () = assert!(core::mem::offset_of!(Ctx, compile) == COMPILE as usize);

/// A `Frame`'s words (`#[repr(C)]`): method, pc, base, end, ret_to.
const FRAME_METHOD: i32 = 0;
const FRAME_PC: i32 = 4;
const FRAME_BASE: i32 = 8;
const FRAME_END: i32 = 12;
const FRAME_RET_TO: i32 = 16;
const FRAME_SIZE: i32 = 20;

/// Why the code left (the stub's result): `SLOW`, `BUDGET` at `exit_pc` of the top frame;
/// `DONE`: a return reached `depth` (its value `ret`); `AGAIN`: a return to a caller
/// without code (its frame's pc is right).
pub const SLOW: u32 = 0;
pub const BUDGET: u32 = 1;
pub const DONE: u32 = 2;
pub const AGAIN: u32 = 3;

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

/// How compiled code does an opcode.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// its own instructions
    Code,
    /// a call to `Ctx::op` (as `tc`'s handler)
    Helper,
    /// an exit to `step`, every time (`tc` has no handler for it either)
    Step,
}

pub fn kind(o: u8) -> Kind {
    match o {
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
        | op::FADD..=op::FDIV
        | op::FNEG..=op::F2I
        | op::ALEN
        | op::AGET
        | op::APUT
        | op::ADDI..=op::JGEI
        | op::CALL..=op::CALL_IFACE => Kind::Code,
        op::NEW
        | op::NEWARR
        | op::BGET
        | op::BPUT
        | op::SLEN
        | op::SAT
        | op::SCAT
        | op::SEQ
        | op::CONCAT
        | op::I2S
        | op::B2S
        | op::C2S => Kind::Helper,
        _ => Kind::Step,
    }
}

/// Whether `code` is whole instructions (the loader's: always).
pub fn takes_all(code: &[u8]) -> bool {
    let mut pc = 0;
    while pc < code.len() {
        match op::len(code, pc) {
            Some(n) => pc += n,
            None => return false,
        }
    }
    true
}

/// Method code `code` compiled, or `None` when it has an opcode the compiler doesn't take.
/// `method`: its index (a helper's argument); `is_static(m)`: method `m` has no receiver (a
/// call to another checks it isn't null).
pub fn compile(
    code: &[u8],
    method: usize,
    opts: Options,
    is_static: &dyn Fn(usize) -> bool,
) -> Option<Code> {
    // the instruction starts (the loader checked the code: whole, its branch targets starts)
    let mut starts = Vec::new();
    let mut pc = 0;
    while pc < code.len() {
        starts.push(pc);
        pc += op::len(code, pc)?;
    }
    let mut a = Asm::new();
    let (done, again) = (a.label(), a.label());
    let mut c = Compiler {
        a,
        code,
        method,
        opts,
        is_static,
        done,
        again,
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
    method: usize,
    opts: Options,
    is_static: &'a dyn Fn(usize) -> bool,
    /// the method's exits that don't depend on where
    done: Label,
    again: Label,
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
        match kind(o) {
            Kind::Code => {}
            Kind::Helper => return self.helper(pc),
            Kind::Step => {
                let slow = self.slow(pc);
                self.a.b(slow);
                return;
            }
        }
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
            op::RET | op::RET_VOID => self.ret(pc, o == op::RET),
            op::CALL..=op::CALL_IFACE => self.call(pc, o),
            _ => unreachable!("not Kind::Code: {o:#x}"),
        }
    }

    /// `Ctx::op` does the instruction (or 0: `step` does); the heap may have moved or grown
    /// (an allocation): its places again.
    fn helper(&mut self, pc: usize) {
        let slow = self.slow(pc);
        self.a.ldr(R0, R4, VM);
        self.a.mov32(R1, self.method as u32);
        self.a.mov32(R2, pc as u32);
        self.a.mov(R3, R5);
        self.a.ldr(R12, R4, OP);
        self.a.blx(R12);
        self.a.cmp(R0, Op2::Imm(0));
        self.a.b_if(Cond::Eq, slow);
        self.a.ldr(R6, R4, TABLE);
        self.a.ldr(R8, R4, TABLE_LEN);
        self.a.ldr(R7, R4, ARENA);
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

    /// r1 = the address of frame r2 (r3, r12 taken).
    fn frame_at(&mut self) {
        self.a.ldr(R3, R4, FRAMES);
        // r2 * 20
        self.a.add(R1, R2, Op2::Shifted(R2, Shift::Lsl, 2));
        self.a.add(R1, R3, Op2::Shifted(R1, Shift::Lsl, 2));
    }

    /// A call (as `tc::call`): the callee's method into r11, checked, then its frame pushed
    /// and its code entered; whatever it can't do (null receiver, no code, too deep, `regs`
    /// too short) leaves before anything is written, for `step`.
    fn call(&mut self, pc: usize, o: u8) {
        let slow = self.slow(pc);
        let method = self.u16(pc, 1);
        let (dst, argc) = (self.byte(pc, 3), self.byte(pc, 4) as usize);
        let next_pc = pc + 5 + argc;
        if o == op::CALL {
            if !(self.is_static)(method) && argc > 0 {
                self.ld(R0, pc, 5);
                self.a.cmp(R0, Op2::Imm(0));
                self.a.b_if(Cond::Eq, slow);
            }
            self.a.mov32(R11, method as u32);
        } else {
            // the target, `tc::lookup`'s (a null receiver, none: u32::MAX)
            if argc == 0 {
                self.a.b(slow);
                return;
            }
            self.a.ldr(R0, R4, VM);
            self.ld(R1, pc, 5);
            self.a.mov32(R2, method as u32);
            let kind = if o == op::CALL_VIRT { 0 } else { 1 };
            self.a.mov32(R3, argc as u32 | kind << 8);
            self.a.ldr(R12, R4, DISPATCH);
            self.a.blx(R12);
            self.a.cmn(R0, Op2::Imm(1));
            self.a.b_if(Cond::Eq, slow);
            self.a.mov(R11, R0);
        }
        // its code; none yet: compiled now (none at all: a native)
        let have = self.a.label();
        self.a.ldr(R12, R4, ENTRIES);
        self.a.ldr_idx(R12, R12, R11, 2);
        self.a.cmp(R12, Op2::Imm(0));
        self.a.b_if(Cond::Ne, have);
        self.a.ldr(R0, R4, VM);
        self.a.mov(R1, R11);
        self.a.ldr(R12, R4, COMPILE);
        self.a.blx(R12);
        self.a.movs(R12, R0);
        self.a.b_if(Cond::Eq, slow);
        self.a.bind(have);
        // room for a frame
        self.a.ldr(R2, R4, NFRAMES);
        self.a.ldr(R3, R4, MAX_FRAMES);
        self.a.cmp(R2, R3);
        self.a.b_if(Cond::Hs, slow);
        self.frame_at();
        // r0: its registers' start, the caller's end; r10: their end
        self.a.ldr(R0, R1, FRAME_END - FRAME_SIZE);
        self.a.ldr(R10, R4, METHOD_REGS);
        self.a.ldr_idx(R10, R10, R11, 2);
        self.a.add(R10, R0, R10);
        self.a.ldr(R3, R4, REGS_LEN);
        self.a.cmp(R10, R3);
        self.a.b_if(Cond::Hi, slow);
        // from here on it is done: the caller's pc past the call, the callee's frame
        self.a.mov32(R3, next_pc as u32);
        self.a.str(R3, R1, FRAME_PC - FRAME_SIZE);
        self.a.str(R11, R1, FRAME_METHOD);
        self.a.mov(R3, Op2::Imm(0));
        self.a.str(R3, R1, FRAME_PC);
        self.a.str(R0, R1, FRAME_BASE);
        self.a.str(R10, R1, FRAME_END);
        if dst == op::NO_REG {
            self.a.mvn(R3, Op2::Imm(0));
        } else {
            self.a.ldr(R3, R1, FRAME_BASE - FRAME_SIZE);
            self.a.add(R3, R3, Op2::Imm(dst as u32));
        }
        self.a.str(R3, R1, FRAME_RET_TO);
        self.a.add(R2, R2, Op2::Imm(1));
        self.a.str(R2, R4, NFRAMES);
        // its registers: the arguments, the rest zeroed (references null)
        self.a.ldr(R3, R4, REGS);
        self.a.add(R3, R3, Op2::Shifted(R0, Shift::Lsl, 2));
        for i in 0..argc {
            self.ld(R1, pc, 5 + i);
            self.a.str(R1, R3, 4 * i as i32);
        }
        self.a.ldr(R1, R4, REGS);
        self.a.add(R1, R1, Op2::Shifted(R10, Shift::Lsl, 2));
        self.a.add(R2, R3, Op2::Imm(4 * argc as u32));
        self.a.mov(R0, Op2::Imm(0));
        let (zero, zeroed) = (self.a.label(), self.a.label());
        self.a.bind(zero);
        self.a.cmp(R2, R1);
        self.a.b_if(Cond::Hs, zeroed);
        self.a.str(R0, R2, 0);
        self.a.add(R2, R2, Op2::Imm(4));
        self.a.b(zero);
        self.a.bind(zeroed);
        self.a.mov(R5, R3);
        self.a.bx(R12);
    }

    /// A return (as `tc`'s `leave!`): the frame popped, the value where the call said, on
    /// in the caller's code at its pc (none: `AGAIN`); at `depth`, `DONE`.
    fn ret(&mut self, pc: usize, value: bool) {
        if value {
            self.ld(R0, pc, 1);
        } else {
            self.a.mov(R0, Op2::Imm(0));
        }
        self.a.ldr(R2, R4, NFRAMES);
        self.a.sub(R2, R2, Op2::Imm(1));
        self.a.str(R2, R4, NFRAMES);
        self.a.ldr(R10, R4, DEPTH);
        self.a.cmp(R2, R10);
        let done = self.done;
        self.a.b_if(Cond::Eq, done);
        self.frame_at();
        if value {
            let kept = self.a.label();
            self.a.ldr(R10, R1, FRAME_RET_TO);
            self.a.cmn(R10, Op2::Imm(1));
            self.a.b_if(Cond::Eq, kept);
            self.a.ldr(R11, R4, REGS);
            self.a.str_idx(R0, R11, R10, 2);
            self.a.bind(kept);
        }
        // the caller: its registers, its code at its pc
        self.a.ldr(R10, R1, FRAME_BASE - FRAME_SIZE);
        self.a.ldr(R11, R4, REGS);
        self.a.add(R5, R11, Op2::Shifted(R10, Shift::Lsl, 2));
        self.a.ldr(R0, R1, FRAME_METHOD - FRAME_SIZE);
        self.a.ldr(R12, R4, ENTRIES);
        self.a.ldr_idx(R12, R12, R0, 2);
        self.a.cmp(R12, Op2::Imm(0));
        let again = self.again;
        self.a.b_if(Cond::Eq, again);
        self.a.ldr(R11, R4, RESUMES);
        self.a.ldr_idx(R11, R11, R0, 2);
        self.a.ldr(R10, R1, FRAME_PC - FRAME_SIZE);
        self.a.ldr_idx(R10, R11, R10, 2);
        self.a.add(R12, R12, R10);
        self.a.bx(R12);
    }

    /// The exits asked for, after the method's code: each writes where it left, the
    /// budget, and returns from the stub.
    fn exits(&mut self) {
        let (done, again) = (self.done, self.again);
        self.a.bind(done);
        self.a.str(R0, R4, RET);
        self.out(DONE);
        self.a.bind(again);
        self.out(AGAIN);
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
        self.a.mov32(R0, pc as u32);
        self.a.str(R0, R4, EXIT_PC);
        self.out(why);
    }

    fn out(&mut self, why: u32) {
        if self.opts.count {
            self.a.str(R9, R4, LEFT);
        }
        self.a.mov(R0, Op2::Imm(why));
        self.a.pop(&SAVED_PC);
    }
}

/// `op::compare`'s `k` as a condition.
fn int_cond(k: u8) -> Cond {
    [Cond::Eq, Cond::Ne, Cond::Lt, Cond::Le, Cond::Gt, Cond::Ge][k as usize]
}
