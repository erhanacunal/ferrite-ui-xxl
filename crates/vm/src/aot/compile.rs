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
//! Registers: r4 `Ctx`, r5 the frame's registers, r9 the budget left (a counting build);
//! r6-r8, r10, r11, lr (r9 too where it isn't the budget) and s2-s15 (floats) what the code
//! knows at that point (`POOL`, `Fact`): frame registers' values, and objects' blocks once
//! checked, so an operand used again isn't loaded again and an array's handle isn't checked
//! again; r0-r3, r12, s0, s1 scratch. A value made stays in its register (`State::dirty`)
//! until it is given up, the code leaves for `step` (each exit writes back what is behind
//! there), or it calls out (a helper, a call: `flush`, then nothing is held). Across a
//! branch the target assumes what its furthest-down way holds (`compile`'s rounds), other
//! ways going through a `fixup`; where the code is entered again (a resume) a way in loads
//! what it holds there (`pad`).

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
    /// `threads::SWITCH` while the code runs (`threads::request_switch` writes it here too:
    /// one load where a build that doesn't count reads it, at a loop's head and a method's
    /// start: another thread's turn)
    pub switch: core::sync::atomic::AtomicU32,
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
const SWITCH: i32 = 76;

/// The offsets above are `Ctx`'s where the code runs.
#[cfg(target_pointer_width = "32")]
const _: () = assert!(core::mem::offset_of!(Ctx, switch) == SWITCH as usize);

/// A `Frame`'s words (`#[repr(C)]`): method, pc, base, end, ret_to.
const FRAME_METHOD: i32 = 0;
const FRAME_PC: i32 = 4;
const FRAME_BASE: i32 = 8;
const FRAME_END: i32 = 12;
const FRAME_RET_TO: i32 = 16;
const FRAME_BACK: i32 = 20;
const FRAME_SIZE: i32 = 24;

/// Why the code left (the stub's result): `SLOW`, `BUDGET` at `exit_pc` of the top frame;
/// `DONE`: a return reached `depth` (its value `ret`); `AGAIN`: a return to a caller
/// without code (its frame's pc is right).
pub const SLOW: u32 = 0;
pub const BUDGET: u32 = 1;
pub const DONE: u32 = 2;
pub const AGAIN: u32 = 3;
/// (the compiler's: an exit to `step` before the instruction's budget is taken)
const FAIL: u32 = 4;

/// The CPU and the build the code is for.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// count instructions against a budget (a build that isn't `preempted`)
    pub count: bool,
    /// the CPU has `sdiv` (the A15; the A9 hasn't: a division the helper's, `Compiler::kind`)
    pub sdiv: bool,
}

/// A method's code.
pub struct Code {
    pub bytes: Vec<u8>,
    /// per byte of the bytecode: at an instruction's start, its code's offset; else `NONE`
    pub resume: Vec<u32>,
    /// how many times it was compiled (`ROUNDS` at most): what its branches' targets hold
    /// settled
    pub rounds: usize,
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
        | op::C2S
        | op::IS..=op::CAST
        | op::HASH
        | op::TYPE..=op::CASTT => Kind::Helper,
        _ => Kind::Step,
    }
}

/// Whether `code` is whole instructions (the loader's: always).
/// How many `call.virt` / `call.iface` the code has: each a cache of four words
/// (`compile`'s `caches`).
pub fn sites(code: &[u8]) -> usize {
    let mut pc = 0;
    let mut n = 0;
    while let Some(len) = op::len(code, pc) {
        n += matches!(code[pc], op::CALL_VIRT | op::CALL_IFACE) as usize;
        pc += len;
    }
    n
}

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
/// `method`: its index (a helper's argument); `callee(m)`: whether method `m` has no receiver
/// (a call to another checks it isn't null), its register count and its parameters', its code's
/// address if it has some already (it stays: a call to it goes there).
///
/// The code starts with its way in for a compiled call (`Ctx::entries`): its registers past
/// the arguments zeroed (the caller leaves them), then what its first instruction assumes
/// loaded; a resume enters at its pc's entry (`Code::resume`) instead. `caches`: the address
/// of `sites(code)` sets of four words, each the class last seen at a `call.virt` /
/// `call.iface` (in order), its target, the target's code and register count, the class
/// `u32::MAX` at first; the code reads and writes them.
///
/// At a branch's target the code assumes what the way there from furthest down holds (a
/// loop's back edge, the end of its body where its test is first: the way taken each
/// iteration; two from there, what both hold in the same register: `State::meet`); a way
/// that holds it otherwise goes through a few instructions that make it so (`fixup`).
/// Known only once the code below is compiled: compiled again with what the last round saw
/// until it stays, at most `ROUNDS` times (any round's code is right).
pub fn compile(
    code: &[u8],
    method: usize,
    opts: Options,
    callee: &dyn Fn(usize) -> (bool, u32, u32, u32),
    caches: u32,
) -> Option<Code> {
    // the instruction starts (the loader checked the code: whole, its branch targets starts)
    let mut starts = Vec::new();
    let mut joins = vec![false; code.len()];
    // (a loop's heads: a branch back's targets)
    let mut heads = vec![false; code.len()];
    let mut pc = 0;
    while pc < code.len() {
        starts.push(pc);
        if let Some(i) = branch_at(code[pc]) {
            let t = u16::from_le_bytes([*code.get(pc + i)?, *code.get(pc + i + 1)?]) as usize;
            *joins.get_mut(t)? = true;
            if t <= pc {
                heads[t] = true;
            }
        }
        pc += op::len(code, pc)?;
    }
    let mut entry: Vec<Option<State>> = (0..code.len())
        .map(|t| joins[t].then(State::default))
        .collect();
    for round in 1..=ROUNDS {
        let mut c = Compiler::new(code, method, opts, callee, caches, &entry, &starts);
        c.heads = &heads;
        c.called();
        for &pc in &starts {
            c.start(pc, joins[pc]);
            c.instruction(pc);
        }
        // (a block the code there doesn't use isn't assumed: another way in may not have
        // it, a register it never wrote, and would leave for `step` at every instruction
        // on, each resume checking it again)
        let next: Vec<Option<State>> = (0..code.len())
            .map(|t| {
                joins[t].then(|| {
                    let mut s = c.last[t].clone().map(|(_, s)| s).unwrap_or_default();
                    for f in &mut s.facts {
                        if let Some(b @ Fact::Block(..)) = *f
                            && c.scan(t, b, 1, 3) == FAR
                        {
                            *f = None;
                        }
                    }
                    s
                })
            })
            .collect();
        let same = (0..code.len()).all(|t| match (&entry[t], &next[t]) {
            (Some(a), Some(b)) => a.same(b),
            (a, b) => a.is_none() && b.is_none(),
        });
        if same || round == ROUNDS {
            return c.finish(&starts).map(|code| Code {
                rounds: round,
                ..code
            });
        }
        drop(c);
        entry = next;
    }
    None
}

/// How many times a method is compiled at most for what its branches' targets hold.
const ROUNDS: usize = 4;

/// Where a branch the code makes has its target (`JMP`, `J*`).
fn branch_at(o: u8) -> Option<usize> {
    match o {
        op::JMP => Some(1),
        op::JZ | op::JNZ => Some(2),
        op::JEQ..=op::JGE => Some(3),
        op::JEQI..=op::JGEI => Some(4),
        _ => None,
    }
}

/// How far `next_use` looks.
const FAR: u32 = 200;

/// The frame registers an instruction (`Kind::Code`, not a call or a return) reads, the one
/// whose object it uses (a field's, an array's), the one it writes.
fn roles(code: &[u8], pc: usize) -> ([Option<u8>; 3], Option<u8>, Option<u8>) {
    let r = |i: usize| Some(code[pc + i]);
    match code[pc] {
        op::MOV | op::NEG | op::NOT | op::INV | op::FNEG | op::I2F | op::F2I => {
            ([r(2), None, None], None, r(1))
        }
        op::ADDI..=op::USHRI => ([r(2), None, None], None, r(1)),
        op::CONST => ([None; 3], None, r(1)),
        op::ADD..=op::USHR | op::EQ..=op::GE | op::FADD..=op::FDIV | op::FEQ..=op::FGE => {
            ([r(2), r(3), None], None, r(1))
        }
        op::JZ | op::JNZ | op::JEQI..=op::JGEI => ([r(1), None, None], None, None),
        op::JEQ..=op::JGE => ([r(1), r(2), None], None, None),
        op::GETF | op::ALEN => ([None; 3], r(2), r(1)),
        op::PUTF => ([r(1), None, None], r(2), None),
        op::AGET => ([r(3), None, None], r(2), r(1)),
        op::APUT => ([r(1), r(3), None], r(2), None),
        _ => ([None; 3], None, None),
    }
}

/// The registers that hold what the code knows (callee-saved but lr: a helper's call ends
/// what they hold); r9 too where it isn't the budget.
const POOL: [Reg; 7] = [R6, R7, R8, R10, R11, LR, R9];
const COUNTING_POOL: usize = 6;

/// After `POOL`'s, the slots of s2-s15 (caller-saved: the stub keeps none of them, and
/// nothing is held across what calls out): floats made and read as floats.
const FLOATS: usize = 14;
const HELD: usize = POOL.len() + FLOATS;

/// Slot `i`'s VFP register (`i` past `POOL`).
fn sreg(i: usize) -> SReg {
    SReg((2 + i - POOL.len()) as u8)
}

/// What a register of `POOL` holds, as of the instruction being compiled.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Fact {
    /// the frame's register `v` (`State::dirty`: the frame's is behind, written back
    /// before anything reads the frame)
    Value(u8),
    /// the block of the object whose handle is in register `v` (a handle, not freed);
    /// `true`: a word array's (`ARRAY_PRIM` / `ARRAY_REF`). Until `v` is written or the
    /// heap may move: a helper's call, `step`'s, a call.
    Block(u8, bool),
    /// the frame's register `v` as a float, in a VFP register (as `Value`)
    Float(u8),
}

#[derive(Clone, Default, Debug)]
struct State {
    facts: [Option<Fact>; HELD],
    /// (bits) a `Value` or `Float` the frame doesn't have yet (one place at most: the
    /// others a copy)
    dirty: u32,
    /// when each was last used (the one to give up: the oldest)
    used: [u32; HELD],
}

impl State {
    fn is_empty(&self) -> bool {
        self.facts.iter().all(Option::is_none)
    }

    /// What both hold, in the same register (dirty if either is).
    fn meet(&self, other: &State) -> State {
        let mut s = self.clone();
        s.dirty |= other.dirty;
        for (i, (f, g)) in s.facts.iter_mut().zip(&other.facts).enumerate() {
            if f != g {
                *f = None;
                s.dirty &= !(1 << i);
            }
        }
        s
    }

    fn same(&self, other: &State) -> bool {
        self.facts == other.facts && self.dirty == other.dirty
    }

    /// The slots whose values the frame doesn't have yet, and where they go.
    fn behind(&self) -> Vec<(usize, u8)> {
        let mut v = Vec::new();
        for (i, f) in self.facts.iter().enumerate() {
            if self.dirty & 1 << i != 0
                && let Some(Fact::Value(r) | Fact::Float(r)) = *f
            {
                v.push((i, r));
            }
        }
        v
    }
}

/// An exit: the instruction, why, the values it writes back first, its label.
type Exit = (usize, u32, Vec<(usize, u8)>, Label);

struct Compiler<'a> {
    a: Asm,
    code: &'a [u8],
    /// per byte: a loop's head (a branch back's target)
    heads: &'a [bool],
    method: usize,
    opts: Options,
    callee: &'a dyn Fn(usize) -> (bool, u32, u32, u32),
    /// the next `call.virt` / `call.iface`'s cache (`compile`'s `caches`)
    cache: u32,
    /// the method's exits that don't depend on where
    done: Label,
    again: Label,
    /// each instruction start's label
    at: Vec<Option<Label>>,
    /// the exits made: the instruction, why, the values they write back first
    exits: Vec<Exit>,
    /// what `POOL` holds now; the registers of it the instruction uses (bits)
    held: State,
    tick: u32,
    locked: u32,
    /// how many of `POOL` (r9 the budget's when counting)
    pool: usize,
    /// what it holds at each start
    states: Vec<Option<State>>,
    /// the instruction being compiled
    pc: usize,
    /// at a branch's target: what this round assumes there; what the way there from the
    /// furthest down held, and from where
    entry: &'a [Option<State>],
    last: Vec<Option<(usize, State)>>,
    /// the ways in (`pad`), made when first asked for
    pads: Vec<Option<Label>>,
    /// the branches that go through a `fixup`: its label, what the code held, the target
    edges: Vec<(Label, State, usize)>,
    /// the instruction compiled may go on to the next
    falls: bool,
}

impl<'a> Compiler<'a> {
    fn new(
        code: &'a [u8],
        method: usize,
        opts: Options,
        callee: &'a dyn Fn(usize) -> (bool, u32, u32, u32),
        cache: u32,
        entry: &'a [Option<State>],
        starts: &[usize],
    ) -> Self {
        let mut a = Asm::new();
        let (done, again) = (a.label(), a.label());
        let mut at = vec![None; code.len()];
        for &pc in starts {
            at[pc] = Some(a.label());
        }
        Compiler {
            a,
            code,
            heads: &[],
            method,
            opts,
            callee,
            cache,
            done,
            again,
            at,
            exits: Vec::new(),
            held: State::default(),
            tick: 0,
            locked: 0,
            pool: if opts.count { COUNTING_POOL } else { POOL.len() },
            states: vec![None; code.len()],
            pc: 0,
            entry,
            last: vec![None; code.len()],
            pads: vec![None; code.len()],
            edges: Vec::new(),
            falls: false,
        }
    }

    /// Before the instruction at `pc`: what it holds there (at a branch's target, what this
    /// round assumes), kept.
    fn start(&mut self, pc: usize, join: bool) {
        if join {
            if self.falls && !self.reach(pc, pc) {
                let held = self.held.clone();
                self.fixup(&held, pc);
            }
            self.held = self.entry[pc].clone().unwrap_or_default();
        }
        self.states[pc] = Some(self.held.clone());
        self.locked = 0;
        self.pc = pc;
        self.falls = true;
    }

    /// The code goes to `t` from `pc` (a fall from the instruction before: `t`): seen;
    /// whether it holds what the code there assumes, where it does.
    fn reach(&mut self, t: usize, pc: usize) -> bool {
        self.last[t] = match self.last[t].take() {
            Some((from, s)) if from == pc => Some((pc, s.meet(&self.held))),
            Some((from, s)) if from > pc => Some((from, s)),
            _ => Some((pc, self.held.clone())),
        };
        let to = self.entry[t].as_ref().expect("a branch's target");
        let held = &self.held;
        (0..HELD).all(|i| {
            let same = to.facts[i] == held.facts[i];
            // what it assumes is there; what is behind, it knows is
            (to.facts[i].is_none() || same) && (held.dirty & 1 << i == 0 || same && to.dirty & 1 << i != 0)
        })
    }

    /// What `from` holds made what the code at `t` assumes: a block held elsewhere moved
    /// (through r1-r3, so none is overwritten before it is read), a value loaded, a block
    /// not held checked (no longer one: `step` does the instruction at `t`).
    fn fixup(&mut self, from: &State, t: usize) {
        let to = self.entry[t].clone().unwrap_or_default();
        // the frame's values first, but those the code there keeps as they are (written
        // back if it leaves for `step` instead)
        let mut back = Vec::new();
        for (i, f) in from.facts.iter().enumerate() {
            if from.dirty & 1 << i != 0
                && let Some(f @ (Fact::Value(v) | Fact::Float(v))) = *f
            {
                if to.facts[i] == Some(f) && to.dirty & 1 << i != 0 {
                    back.push((i, v));
                } else {
                    self.store(i, v);
                }
            }
        }
        let mut kept: Vec<(Fact, Reg)> = Vec::new();
        for (i, f) in to.facts.iter().enumerate() {
            if let Some(f @ Fact::Block(..)) = *f
                && from.facts[i] != Some(f)
                && kept.len() < 3
                && let Some(j) = from.facts.iter().position(|g| *g == Some(f))
            {
                let r = [R1, R2, R3][kept.len()];
                self.a.mov(r, POOL[j]);
                kept.push((f, r));
            }
        }
        for (i, f) in to.facts.iter().enumerate() {
            let Some(f) = *f else { continue };
            if from.facts[i] == Some(f) {
                continue;
            }
            match f {
                Fact::Value(v) | Fact::Float(v) => self.load(i, v),
                Fact::Block(v, words) => match kept.iter().find(|(g, _)| *g == f) {
                    Some(&(_, r)) => self.a.mov(POOL[i], r),
                    None => {
                        let fail = self.fail(t, back.clone());
                        self.a.ldr(R0, R5, 4 * v as i32);
                        self.check(fail, R0, POOL[i], words);
                    }
                },
            }
        }
    }

    /// A branch to operand `i`'s target if `cond`.
    fn branch(&mut self, pc: usize, i: usize, cond: Cond) {
        let t = self.u16(pc, i);
        let l = if self.reach(t, pc) {
            self.at[t].expect("a branch target is an instruction start")
        } else {
            let l = self.a.label();
            self.edges.push((l, self.held.clone(), t));
            l
        };
        self.a.b_if(cond, l);
    }

    /// The code compiled: the ways in, the exits.
    fn finish(mut self, starts: &[usize]) -> Option<Code> {
        for (l, from, t) in core::mem::take(&mut self.edges) {
            self.a.bind(l);
            self.fixup(&from, t);
            let at = self.at[t].unwrap();
            self.a.b(at);
        }
        // the way in at each start: what the code there holds, loaded, then the code
        let mut pads = vec![None; self.code.len()];
        for &pc in starts {
            let state = self.states[pc].take().unwrap_or_default();
            if state.is_empty() {
                continue;
            }
            let pad = *self.pads[pc].get_or_insert_with(|| self.a.label());
            self.a.bind(pad);
            self.pad(pc, &state);
            pads[pc] = Some(pad);
        }
        self.exits();
        let mut resume = vec![NONE; self.code.len()];
        for &pc in starts {
            let l = pads[pc].or(self.at[pc]).unwrap();
            resume[pc] = self.a.offset(l).unwrap();
        }
        Some(Code {
            bytes: self.a.finish().ok()?,
            resume,
            rounds: 0,
        })
    }

    fn byte(&self, pc: usize, i: usize) -> u8 {
        self.code[pc + i]
    }

    fn u16(&self, pc: usize, i: usize) -> usize {
        u16::from_le_bytes([self.code[pc + i], self.code[pc + i + 1]]) as usize
    }

    fn i16(&self, pc: usize, i: usize) -> i32 {
        self.u16(pc, i) as u16 as i16 as i32
    }

    /// The exit to `step` at `pc` from here: it writes back what the frame doesn't have.
    /// (Asked for right where the code branches to it: what is behind is then's.)
    fn slow(&mut self, pc: usize) -> Label {
        let back = self.held.behind();
        self.exit(pc, SLOW, back)
    }

    fn exit(&mut self, pc: usize, why: u32, back: Vec<(usize, u8)>) -> Label {
        if let Some(e) = self.exits.iter().find(|e| e.0 == pc && e.1 == why && e.2 == back) {
            return e.3;
        }
        let l = self.a.label();
        self.exits.push((pc, why, back, l));
        l
    }

    /// Every value the frame doesn't have written to it (before what reads the frame: a
    /// helper, a call).
    fn flush(&mut self) {
        for (i, v) in self.held.behind() {
            self.store(i, v);
        }
        self.held.dirty = 0;
    }

    /// Slot `i`'s value written to frame register `v`.
    fn store(&mut self, i: usize, v: u8) {
        if i < POOL.len() {
            self.a.str(POOL[i], R5, 4 * v as i32);
        } else {
            self.a.vstr(sreg(i), R5, 4 * v as i32);
        }
    }

    /// Frame register `v` into slot `i`.
    fn load(&mut self, i: usize, v: u8) {
        if i < POOL.len() {
            self.a.ldr(POOL[i], R5, 4 * v as i32);
        } else {
            self.a.vldr(sreg(i), R5, 4 * v as i32);
        }
    }

    /// The exit to `step` at `pc` from its way in or a fixup (what it holds can't be had:
    /// `step` does the instruction, as a slow one, if the budget has it), writing `back`.
    fn fail(&mut self, pc: usize, back: Vec<(usize, u8)>) -> Label {
        self.exit(pc, FAIL, back)
    }

    /// Register operand `i` of the instruction at `pc` into `r`, from the frame.
    fn ld(&mut self, r: Reg, pc: usize, i: usize) {
        let v = self.byte(pc, i) as i32;
        self.a.ldr(r, R5, 4 * v);
    }

    // What the pool holds.

    /// Nothing held (the frame has every value: `flush`, or an exit wrote them).
    fn forget_all(&mut self) {
        self.held.facts = [None; HELD];
        self.held.dirty = 0;
    }

    /// Register `v` written: what was known of it is no longer (nor written back).
    fn forget(&mut self, v: u8) {
        for (i, f) in self.held.facts.iter_mut().enumerate() {
            if matches!(*f, Some(Fact::Value(w) | Fact::Block(w, _) | Fact::Float(w)) if w == v) {
                *f = None;
                self.held.dirty &= !(1 << i);
            }
        }
    }

    fn find(&self, want: impl Fn(Fact) -> bool) -> Option<usize> {
        self.held.facts.iter().position(|f| f.is_some_and(&want))
    }

    fn use_(&mut self, i: usize) -> Reg {
        self.lock(i);
        POOL[i]
    }

    fn lock(&mut self, i: usize) {
        self.tick += 1;
        self.held.used[i] = self.tick;
        self.locked |= 1 << i;
    }

    /// A register of the pool for this instruction: a free one (`home` if it is: what two
    /// ways hold is in the same register more often), else the one whose fact the code
    /// needs again the furthest on (none of it: dead), the oldest of those.
    fn take(&mut self, home: usize) -> usize {
        self.take_in(0, self.pool, home)
    }

    /// As `take`, a VFP register's slot.
    fn ftake(&mut self, home: usize) -> usize {
        self.take_in(POOL.len(), FLOATS, home)
    }

    fn take_in(&mut self, first: usize, n: usize, home: usize) -> usize {
        let home = first + home % n;
        let i = (first..first + n)
            .filter(|&i| self.locked & 1 << i == 0)
            .min_by_key(|&i| match self.held.facts[i] {
                None => (false, 0, 0, i != home),
                Some(f) => (true, u32::MAX - self.worth(f), self.held.used[i], false),
            })
            .expect("an instruction uses at most five");
        if self.held.dirty & 1 << i != 0
            && let Some(Fact::Value(v) | Fact::Float(v)) = self.held.facts[i]
        {
            self.store(i, v);
        }
        self.held.facts[i] = None;
        self.held.dirty &= !(1 << i);
        i
    }

    /// How soon `f` is needed again, against what it costs to have again: a block a
    /// check's dozen instructions, a value a load (the larger, the sooner given up).
    fn worth(&self, f: Fact) -> u32 {
        match (f, self.next_use(f)) {
            (_, FAR) => FAR,
            (Fact::Block(..), d) => d / 8,
            (Fact::Value(_) | Fact::Float(_), d) => d,
        }
    }

    /// How many instructions on from the one being compiled the code next needs `f` (as
    /// far as it looks: `FAR`), following a branch to either way a few deep; `FAR`: never
    /// before it is written or forgotten (a call, a helper's, `step`'s, a return).
    fn next_use(&self, f: Fact) -> u32 {
        let pc = self.pc + op::len(self.code, self.pc).unwrap_or(1);
        self.scan(pc, f, 1, 3)
    }

    fn scan(&self, mut pc: usize, f: Fact, mut dist: u32, deep: u32) -> u32 {
        let code = self.code;
        while pc < code.len() && dist < FAR {
            let o = code[pc];
            let Some(len) = op::len(code, pc) else {
                return FAR;
            };
            if self.kind(o) != Kind::Code || matches!(o, op::CALL..=op::CALL_IFACE | op::RET | op::RET_VOID)
            {
                return FAR;
            }
            let (reads, block, write) = roles(code, pc);
            match f {
                Fact::Value(v) | Fact::Float(v) if reads.contains(&Some(v)) => return dist,
                Fact::Block(v, _) if block == Some(v) => return dist,
                Fact::Value(v) | Fact::Block(v, _) | Fact::Float(v) if write == Some(v) => {
                    return FAR;
                }
                _ => {}
            }
            if let Some(i) = branch_at(o) {
                let t = u16::from_le_bytes([code[pc + i], code[pc + i + 1]]) as usize;
                if deep == 0 {
                    return FAR;
                }
                let there = self.scan(t, f, dist + 1, deep - 1);
                if o == op::JMP {
                    return there;
                }
                return there.min(self.scan(pc + len, f, dist + 1, deep - 1));
            }
            pc += len;
            dist += 1;
        }
        FAR
    }

    /// Frame register `v`'s value in a register.
    fn get(&mut self, v: u8) -> Reg {
        if let Some(i) = self.find(|f| f == Fact::Value(v)) {
            return self.use_(i);
        }
        let i = self.take(v as usize);
        match self.find(|f| f == Fact::Float(v)) {
            // (a copy: the frame's, if behind, written back from there)
            Some(j) => self.a.vmov_from(POOL[i], sreg(j)),
            None => self.a.ldr(POOL[i], R5, 4 * v as i32),
        }
        self.held.facts[i] = Some(Fact::Value(v));
        self.use_(i)
    }

    /// Frame register `v`'s value in a VFP register.
    fn fget(&mut self, v: u8) -> SReg {
        if let Some(i) = self.find(|f| f == Fact::Float(v)) {
            self.lock(i);
            return sreg(i);
        }
        let i = self.ftake(v as usize);
        match self.find(|f| f == Fact::Value(v)) {
            Some(j) => self.a.vmov_to(sreg(i), POOL[j]),
            None => self.a.vldr(sreg(i), R5, 4 * v as i32),
        }
        self.held.facts[i] = Some(Fact::Float(v));
        self.lock(i);
        sreg(i)
    }

    /// Float operand `i` of the instruction at `pc`.
    fn fop(&mut self, pc: usize, i: usize) -> SReg {
        let v = self.byte(pc, i);
        self.fget(v)
    }

    /// As `def`, a float made in a VFP register.
    fn fdef(&mut self, pc: usize, make: impl FnOnce(&mut Self, SReg)) {
        let v = self.byte(pc, 1);
        let i = match self.find(|f| f == Fact::Float(v)) {
            Some(i) => i,
            None => self.ftake(v as usize),
        };
        self.lock(i);
        make(self, sreg(i));
        self.forget(v);
        self.held.facts[i] = Some(Fact::Float(v));
        self.held.dirty |= 1 << i;
    }

    /// Register operand `i` of the instruction at `pc`'s value.
    fn op(&mut self, pc: usize, i: usize) -> Reg {
        let v = self.byte(pc, i);
        self.get(v)
    }

    /// Where a value for frame register `v` is made: the one that holds it (an operand may
    /// be it too: read before it is written), else one taken. `set` then.
    fn dst(&mut self, v: u8) -> usize {
        let i = match self.find(|f| f == Fact::Value(v)) {
            Some(i) => i,
            None => self.take(v as usize),
        };
        self.use_(i);
        i
    }

    /// The value made in `POOL[i]` frame register `v`'s (the frame's written back later).
    fn set(&mut self, v: u8, i: usize) {
        self.forget(v);
        self.held.facts[i] = Some(Fact::Value(v));
        self.held.dirty |= 1 << i;
    }

    /// `dst` and `set` for the instruction's register operand 1 around `make`.
    fn def(&mut self, pc: usize, make: impl FnOnce(&mut Self, Reg)) {
        let v = self.byte(pc, 1);
        let i = self.dst(v);
        make(self, POOL[i]);
        self.set(v, i);
    }

    /// The block of the object in frame register `v` (a word array's, `words`), else (null,
    /// freed, not a handle, not a word array) to `step` at `pc`.
    fn block(&mut self, pc: usize, v: u8, words: bool) -> Reg {
        if let Some(i) = self.find(|f| matches!(f, Fact::Block(w, a) if w == v && (a || !words))) {
            return self.use_(i);
        }
        // the handle: where it is held, else in r0
        let h = match self.find(|f| f == Fact::Value(v)) {
            Some(i) => self.use_(i),
            None => {
                self.a.ldr(R0, R5, 4 * v as i32);
                R0
            }
        };
        let i = self.take(v as usize + POOL.len() / 2);
        let slow = self.slow(pc);
        self.check(slow, h, POOL[i], words);
        self.held.facts[i] = Some(Fact::Block(v, words));
        self.use_(i)
    }

    /// The handle in `h` checked into its block's address in `out` (scratch: r12).
    fn check(&mut self, slow: Label, h: Reg, out: Reg, words: bool) {
        self.a.ldr(R12, R4, TABLE_LEN);
        self.a.cmp(h, R12);
        self.a.b_if(Cond::Hs, slow);
        self.a.ldr(R12, R4, TABLE);
        self.a.ldr_idx(R12, R12, h, 2);
        self.a.cmn(R12, Op2::Imm(1));
        self.a.b_if(Cond::Eq, slow);
        self.a.ldr(out, R4, ARENA);
        self.a.add(out, out, Op2::Shifted(R12, Shift::Lsl, 2));
        if words {
            self.a.ldr(R12, out, CLASS);
            // the two classes are 0xFFFF_FF00 and 0xFFFF_FF01
            self.a.orr(R12, R12, Op2::Imm(1));
            self.a.cmn(R12, Op2::Imm(0xFF));
            self.a.b_if(Cond::Ne, slow);
        }
    }

    /// The way in at `pc` (a resume): `state` loaded, then its code; what can't be (an
    /// object no longer one, after `step`) leaves for `step` at `pc`.
    fn pad(&mut self, pc: usize, state: &State) {
        for (i, f) in state.facts.iter().enumerate() {
            match *f {
                None => {}
                Some(Fact::Value(v) | Fact::Float(v)) => self.load(i, v),
                Some(Fact::Block(v, words)) => {
                    // (the frame has every value: they are loaded from it)
                    let fail = self.fail(pc, Vec::new());
                    self.a.ldr(R0, R5, 4 * v as i32);
                    self.check(fail, R0, POOL[i], words);
                }
            }
        }
        let at = self.at[pc].unwrap();
        self.a.b(at);
    }

    /// `rd = rn - k` however `k` fits (`scratch` taken when it doesn't).
    fn sub_imm(&mut self, rd: Reg, rn: Reg, k: u32, scratch: Reg) {
        if Op2::imm(k).is_some() {
            self.a.sub(rd, rn, Op2::Imm(k));
        } else {
            self.a.mov32(scratch, k);
            self.a.sub(rd, rn, scratch);
        }
    }

    /// `cmp r, #k` however `k` fits (r12 taken).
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

    /// The address of slot `slot` of the block `b` as the returned register + offset, else
    /// (too few slots) to `step` (r3, r12 taken).
    fn field(&mut self, pc: usize, b: Reg, slot: usize) -> (Reg, i32) {
        let slow = self.slow(pc);
        self.a.ldr(R3, b, SLOTS);
        if Op2::imm(slot as u32).is_some() {
            self.a.cmp(R3, Op2::Imm(slot as u32));
        } else {
            self.a.mov32(R12, slot as u32);
            self.a.cmp(R3, R12);
        }
        // slots <= slot
        self.a.b_if(Cond::Ls, slow);
        let off = HDR as usize + 4 * slot;
        if off < 4096 {
            (b, off as i32)
        } else {
            self.a.mov32(R12, off as u32);
            self.a.add(R12, b, R12);
            (R12, 0)
        }
    }

    /// The address of element (register operand) `i` of the word array `b`, as r12 + `HDR`,
    /// else (out of range) to `step`.
    fn element(&mut self, pc: usize, b: Reg, i: usize) {
        let ri = self.op(pc, i);
        let slow = self.slow(pc);
        self.a.ldr(R12, b, SLOTS);
        // unsigned: a negative index is out of range too
        self.a.cmp(ri, R12);
        self.a.b_if(Cond::Hs, slow);
        self.a.add(R12, b, Op2::Shifted(ri, Shift::Lsl, 2));
    }

    fn instruction(&mut self, pc: usize) {
        let at = self.at[pc].unwrap();
        self.a.bind(at);
        if self.opts.count {
            // as `tc::next!`: none left, out before it
            let back = self.held.behind();
            let out = self.exit(pc, BUDGET, back);
            self.a.cmp(R9, Op2::Imm(0));
            self.a.b_if(Cond::Eq, out);
            self.a.sub(R9, R9, Op2::Imm(1));
        } else if self.heads[pc] || pc == 0 {
            // (no budget: the host's word says when another thread's turn is, read at a
            // loop's head and a method's start, as `tc` reads it at a branch back and a
            // call)
            let back = self.held.behind();
            let out = self.exit(pc, BUDGET, back);
            self.a.ldr(R12, R4, SWITCH);
            self.a.cmp(R12, Op2::Imm(0));
            self.a.b_if(Cond::Ne, out);
        }
        let o = self.code[pc];
        match self.kind(o) {
            Kind::Code => {}
            Kind::Helper => {
                self.flush();
                self.helper(pc);
                // lr taken; the heap may have moved, registers been written
                self.forget_all();
                return;
            }
            Kind::Step => {
                let slow = self.slow(pc);
                self.a.b(slow);
                self.forget_all();
                self.falls = false;
                return;
            }
        }
        match o {
            op::NOP => {}
            op::MOV => {
                let b = self.op(pc, 2);
                self.def(pc, |c, d| {
                    if d != b {
                        c.a.mov(d, b)
                    }
                });
            }
            op::CONST => {
                let v = u32::from_le_bytes([
                    self.byte(pc, 2),
                    self.byte(pc, 3),
                    self.byte(pc, 4),
                    self.byte(pc, 5),
                ]);
                self.def(pc, |c, d| c.a.mov32(d, v));
            }
            op::JMP => {
                self.branch(pc, 1, Cond::Al);
                self.falls = false;
            }
            op::JZ | op::JNZ => {
                let r = self.op(pc, 1);
                self.a.cmp(r, Op2::Imm(0));
                self.branch(pc, 2, if o == op::JZ { Cond::Eq } else { Cond::Ne });
            }
            op::ADD..=op::USHR | op::EQ..=op::GE => self.binary(pc, o),
            op::NEG | op::NOT | op::INV => {
                let b = self.op(pc, 2);
                self.def(pc, |c, d| match o {
                    op::NEG => c.a.rsb(d, b, Op2::Imm(0)),
                    op::NOT => {
                        c.a.cmp(b, Op2::Imm(0));
                        c.a.mov(d, Op2::Imm(0));
                        c.a.mov_if(Cond::Eq, d, Op2::Imm(1));
                    }
                    _ => c.a.mvn(d, b),
                });
            }
            op::JEQ..=op::JGE => {
                let a = self.op(pc, 1);
                let b = self.op(pc, 2);
                self.a.cmp(a, b);
                self.branch(pc, 3, int_cond(o - op::JEQ));
            }
            op::ADDI..=op::USHRI => self.immediate(pc, o),
            op::JEQI..=op::JGEI => {
                let k = self.i16(pc, 2);
                let r = self.op(pc, 1);
                self.cmp_imm(r, k);
                self.branch(pc, 4, int_cond(o - op::JEQI));
            }
            op::FADD | op::FSUB | op::FMUL | op::FDIV => {
                let (b, c) = (self.fop(pc, 2), self.fop(pc, 3));
                self.fdef(pc, |s, d| match o {
                    op::FADD => s.a.vadd(d, b, c),
                    op::FSUB => s.a.vsub(d, b, c),
                    op::FMUL => s.a.vmul(d, b, c),
                    _ => s.a.vdiv(d, b, c),
                });
            }
            op::FEQ..=op::FGE => {
                let (b, c) = (self.fop(pc, 2), self.fop(pc, 3));
                self.a.vcmp(b, c);
                self.a.vmrs();
                // after `vmrs`: unordered (a NaN) is N=0 Z=0 C=1 V=1, so each of these is
                // false with a NaN but `ne`, as Rust's comparisons
                let cond = match o {
                    op::FEQ => Cond::Eq,
                    op::FNE => Cond::Ne,
                    op::FLT => Cond::Mi,
                    op::FLE => Cond::Ls,
                    op::FGT => Cond::Gt,
                    _ => Cond::Ge,
                };
                self.def(pc, |c, d| {
                    c.a.mov(d, Op2::Imm(0));
                    c.a.mov_if(cond, d, Op2::Imm(1));
                });
            }
            op::FNEG => {
                // the sign bit, as Rust's `-x` (`vneg` touches nothing else, a NaN's either)
                let b = self.fop(pc, 2);
                self.fdef(pc, |c, d| c.a.vneg(d, b));
            }
            op::I2F => {
                let b = self.op(pc, 2);
                self.fdef(pc, |c, d| {
                    c.a.vmov_to(d, b);
                    c.a.vcvt_f32_s32(d, d);
                });
            }
            op::F2I => {
                // toward zero, saturating, NaN 0: Rust's `as`
                let b = self.fop(pc, 2);
                self.a.vcvt_s32_f32(S0, b);
                self.def(pc, |c, d| c.a.vmov_from(d, S0));
            }
            op::GETF | op::PUTF => {
                let slot = self.u16(pc, 3);
                let v = self.byte(pc, 2);
                let b = self.block(pc, v, false);
                if o == op::GETF {
                    let (at, off) = self.field(pc, b, slot);
                    self.def(pc, |c, d| c.a.ldr(d, at, off));
                } else {
                    let r = self.op(pc, 1);
                    let (at, off) = self.field(pc, b, slot);
                    self.a.str(r, at, off);
                }
            }
            op::ALEN => {
                // a byte array's length is `step`'s
                let v = self.byte(pc, 2);
                let b = self.block(pc, v, true);
                self.def(pc, |c, d| c.a.ldr(d, b, SLOTS));
            }
            op::AGET | op::APUT => {
                let v = self.byte(pc, 2);
                let b = self.block(pc, v, true);
                if o == op::AGET {
                    self.element(pc, b, 3);
                    self.def(pc, |c, d| c.a.ldr(d, R12, HDR as i32));
                } else {
                    let r = self.op(pc, 1);
                    self.element(pc, b, 3);
                    self.a.str(r, R12, HDR as i32);
                }
            }
            op::RET | op::RET_VOID => {
                self.ret(pc, o == op::RET);
                self.falls = false;
            }
            op::CALL..=op::CALL_IFACE => {
                self.flush();
                self.call(pc, o);
                // a compiled return comes back here, the value in r0, nothing held, r5 the
                // callee's registers (they start where this frame's end); another enters what
                // follows by its way in (the value in the frame)
                self.forget_all();
                let own = (self.callee)(self.method).1;
                self.sub_imm(R5, R5, 4 * own, R12);
                let dst = self.byte(pc, 3);
                if dst != op::NO_REG {
                    let i = self.dst(dst);
                    self.a.mov(POOL[i], R0);
                    self.set(dst, i);
                }
            }
            _ => unreachable!("not Kind::Code: {o:#x}"),
        }
    }

    /// `Ctx::op` does the instruction (or 0: `step` does).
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
    }

    /// How this CPU's code does opcode `o`: [`kind`]'s, but a division without `sdiv` (the
    /// A9) the helper's (an exit to `step` each time, and back in by the way in, cost more
    /// than `tc` interpreting it).
    fn kind(&self, o: u8) -> Kind {
        match o {
            op::DIV | op::REM | op::DIVI | op::REMI if !self.opts.sdiv => Kind::Helper,
            _ => kind(o),
        }
    }

    /// `a = b op c` on ints.
    fn binary(&mut self, pc: usize, o: u8) {
        let b = self.op(pc, 2);
        let c = self.op(pc, 3);
        if matches!(o, op::DIV | op::REM) {
            // (no `sdiv`: the helper's, `kind`)
            let slow = self.slow(pc);
            self.a.cmp(c, Op2::Imm(0));
            self.a.b_if(Cond::Eq, slow);
        }
        self.def(pc, |s, d| match o {
            op::ADD => s.a.add(d, b, c),
            op::SUB => s.a.sub(d, b, c),
            op::MUL => s.a.mul(d, b, c),
            op::AND => s.a.and(d, b, c),
            op::OR => s.a.orr(d, b, c),
            op::XOR => s.a.eor(d, b, c),
            op::SHL | op::SHR | op::USHR => {
                // Rust's `wrapping_sh*`: the count's low five bits (ARM's takes eight)
                s.a.and(R12, c, Op2::Imm(31));
                let sh = match o {
                    op::SHL => Shift::Lsl,
                    op::SHR => Shift::Asr,
                    _ => Shift::Lsr,
                };
                s.a.mov(d, Op2::ShiftedBy(b, sh, R12));
            }
            op::DIV | op::REM => s.divide(d, b, c, o == op::REM),
            _ => {
                s.a.cmp(b, c);
                s.a.mov(d, Op2::Imm(0));
                s.a.mov_if(int_cond(o - op::EQ), d, Op2::Imm(1));
            }
        });
    }

    /// d = b / c (or b % c), c not 0: `sdiv` gives `i32::MIN / -1` as `i32::MIN`,
    /// `wrapping_div`'s, and the remainder from it 0, `wrapping_rem`'s.
    fn divide(&mut self, d: Reg, b: Reg, c: Reg, rem: bool) {
        if rem {
            self.a.sdiv(R12, b, c);
            self.a.mls(d, R12, c, b);
        } else {
            self.a.sdiv(d, b, c);
        }
    }

    /// `a = b op imm`.
    fn immediate(&mut self, pc: usize, o: u8) {
        let k = self.i16(pc, 3);
        if matches!(o, op::DIVI | op::REMI) && k == 0 {
            // (by 0 doesn't load; kept out as `tc`'s)
            let slow = self.slow(pc);
            self.a.b(slow);
            let v = self.byte(pc, 1);
            self.forget(v);
            return;
        }
        let b = self.op(pc, 2);
        let fits = Op2::imm(k as u32).is_some();
        let negated = Op2::imm(k.wrapping_neg() as u32).is_some();
        self.def(pc, |s, d| match o {
            op::ADDI if fits => s.a.add(d, b, Op2::Imm(k as u32)),
            op::ADDI if negated => s.a.sub(d, b, Op2::Imm(k.wrapping_neg() as u32)),
            op::ANDI if fits => s.a.and(d, b, Op2::Imm(k as u32)),
            op::ORI if fits => s.a.orr(d, b, Op2::Imm(k as u32)),
            op::XORI if fits => s.a.eor(d, b, Op2::Imm(k as u32)),
            op::SHLI | op::SHRI | op::USHRI => {
                let n = (k & 31) as u8;
                if n == 0 {
                    if d != b {
                        s.a.mov(d, b);
                    }
                } else {
                    let sh = match o {
                        op::SHLI => Shift::Lsl,
                        op::SHRI => Shift::Asr,
                        _ => Shift::Lsr,
                    };
                    s.a.mov(d, Op2::Shifted(b, sh, n));
                }
            }
            op::DIVI | op::REMI => {
                s.a.mov32(R1, k as u32);
                s.divide(d, b, R1, o == op::REMI);
            }
            _ => {
                s.a.mov32(R12, k as u32);
                match o {
                    op::ADDI => s.a.add(d, b, R12),
                    op::MULI => s.a.mul(d, b, R12),
                    op::ANDI => s.a.and(d, b, R12),
                    op::ORI => s.a.orr(d, b, R12),
                    _ => s.a.eor(d, b, R12),
                }
            }
        });
    }

    /// r1 = the address of frame r2 (r3, r12 taken).
    fn frame_at(&mut self) {
        self.a.ldr(R3, R4, FRAMES);
        // r2 * 24
        self.a.add(R1, R2, Op2::Shifted(R2, Shift::Lsl, 1));
        self.a.add(R1, R3, Op2::Shifted(R1, Shift::Lsl, 3));
    }

    /// A call (as `tc::call`): the callee's method into r11, checked, then its frame pushed
    /// and its code entered; whatever it can't do (null receiver, no code, too deep, `regs`
    /// too short) leaves before anything is written, for `step`.
    fn call(&mut self, pc: usize, o: u8) {
        let slow = self.slow(pc);
        let method = self.u16(pc, 1);
        let (dst, argc) = (self.byte(pc, 3), self.byte(pc, 4) as usize);
        let next_pc = pc + 5 + argc;
        // the callee's register count, when the call names the callee (else in r10, or
        // `METHOD_REGS`')
        let mut regs = None;
        let mut in_r10 = false;
        if o == op::CALL {
            let (is_static, n, _, code) = (self.callee)(method);
            if !is_static && argc > 0 {
                self.ld(R0, pc, 5);
                self.a.cmp(R0, Op2::Imm(0));
                self.a.b_if(Cond::Eq, slow);
            }
            self.a.mov32(R11, method as u32);
            if n as usize >= argc {
                regs = Some(n as usize);
            }
            if code != 0 {
                self.a.mov32(R12, code);
            } else {
                self.entry(slow);
            }
        } else {
            let cache = self.cache;
            self.cache += 16;
            if argc == 0 {
                self.a.b(slow);
                return;
            }
            // the receiver's class (r6) as the one last seen here: its target, its code,
            // its register count; else `tc::lookup`'s (none: u32::MAX), kept (r6, r7: kept
            // across the calls)
            self.ld(R0, pc, 5);
            self.check(slow, R0, R1, false);
            self.a.ldr(R6, R1, CLASS);
            self.a.mov32(R7, cache);
            self.a.ldr(R3, R7, 0);
            self.a.cmp(R3, R6);
            let found = self.a.label();
            self.a.ldr(R11, R7, 4);
            self.a.ldr(R12, R7, 8);
            self.a.ldr(R10, R7, 12);
            self.a.b_if(Cond::Eq, found);
            self.a.mov(R1, R0);
            self.a.ldr(R0, R4, VM);
            self.a.mov32(R2, method as u32);
            let kind = if o == op::CALL_VIRT { 0 } else { 1 };
            self.a.mov32(R3, argc as u32 | kind << 8);
            self.a.ldr(R12, R4, DISPATCH);
            self.a.blx(R12);
            self.a.cmn(R0, Op2::Imm(1));
            self.a.b_if(Cond::Eq, slow);
            self.a.mov(R11, R0);
            self.entry(slow);
            self.a.ldr(R10, R4, METHOD_REGS);
            self.a.ldr_idx(R10, R10, R11, 2);
            self.a.str(R6, R7, 0);
            self.a.str(R11, R7, 4);
            self.a.str(R12, R7, 8);
            self.a.str(R10, R7, 12);
            self.a.bind(found);
            in_r10 = true;
        }
        // room for a frame
        self.a.ldr(R2, R4, NFRAMES);
        self.a.ldr(R3, R4, MAX_FRAMES);
        self.a.cmp(R2, R3);
        self.a.b_if(Cond::Hs, slow);
        self.frame_at();
        // r0: its registers' start, the caller's end; r10: their end
        self.a.ldr(R0, R1, FRAME_END - FRAME_SIZE);
        match regs {
            Some(n) => self.a.mov32(R10, n as u32),
            None if in_r10 => {}
            None => {
                self.a.ldr(R10, R4, METHOD_REGS);
                self.a.ldr_idx(R10, R10, R11, 2);
            }
        }
        self.a.add(R10, R0, R10);
        self.a.ldr(R3, R4, REGS_LEN);
        self.a.cmp(R10, R3);
        self.a.b_if(Cond::Hi, slow);
        // from here on it is done: the caller's pc past the call, the callee's frame (its
        // method, pc, base, end, `ret_to` in one: r6, r7, r8, r10, r11)
        self.a.mov32(R3, next_pc as u32);
        self.a.str(R3, R1, FRAME_PC - FRAME_SIZE);
        self.a.mov(R6, R11);
        self.a.mov(R7, Op2::Imm(0));
        self.a.mov(R8, R0);
        if dst == op::NO_REG {
            self.a.mvn(R11, Op2::Imm(0));
        } else {
            // the caller's base + dst: its end (the callee's base) less its registers
            let own = (self.callee)(self.method).1 as usize;
            self.sub_imm(R11, R0, (own - dst as usize) as u32, R3);
        }
        self.a.stm(R1, &[R6, R7, R8, R10, R11]);
        self.a.add(R2, R2, Op2::Imm(1));
        self.a.str(R2, R4, NFRAMES);
        // its registers (they start where this frame's end): the arguments (the rest its
        // code zeroes: `called`)
        let own = (self.callee)(self.method).1;
        if Op2::imm(4 * own).is_some() {
            self.a.add(R3, R5, Op2::Imm(4 * own));
        } else {
            self.a.ldr(R3, R4, REGS);
            self.a.add(R3, R3, Op2::Shifted(R0, Shift::Lsl, 2));
        }
        for i in 0..argc {
            self.ld(R2, pc, 5 + i);
            self.a.str(R2, R3, 4 * i as i32);
        }
        self.a.mov(R5, R3);
        // a compiled return comes back right after the jump, its value in r0 (`ret`): the
        // pc reads 8 ahead, so past `str` and `bx`
        self.a.add(R3, PC, Op2::Imm(4));
        self.a.str(R3, R1, FRAME_BACK);
        self.a.bx(R12);
    }

    /// The way in for a compiled call (the code's start): the registers past the arguments
    /// zeroed (references null), as `Vm::enter` does; then the first instruction's code, what
    /// it assumes loaded (pc 0 a loop's head: `start`'s fixup from nothing held).
    fn called(&mut self) {
        let (_, regs, params, _) = (self.callee)(self.method);
        let (regs, params) = (regs as usize, params as usize);
        if regs > params {
            self.a.mov(R0, Op2::Imm(0));
            if regs - params <= 32 {
                for i in params..regs {
                    self.a.str(R0, R5, 4 * i as i32);
                }
            } else {
                let (zero, zeroed) = (self.a.label(), self.a.label());
                self.a.add(R1, R5, Op2::Imm(4 * params as u32));
                self.a.add(R2, R5, Op2::Imm(4 * regs as u32));
                self.a.bind(zero);
                self.a.cmp(R1, R2);
                self.a.b_if(Cond::Hs, zeroed);
                self.a.str(R0, R1, 0);
                self.a.add(R1, R1, Op2::Imm(4));
                self.a.b(zero);
                self.a.bind(zeroed);
            }
        }
        self.falls = true;
    }

    /// Method r11's code into r12; none yet: compiled now (none at all, a native: `slow`).
    fn entry(&mut self, slow: Label) {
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
    }

    /// A return (as `tc`'s `leave!`): the frame popped, the value where the call said, on
    /// in the caller's code at its pc (none: `AGAIN`); at `depth`, `DONE`.
    fn ret(&mut self, pc: usize, value: bool) {
        // (the frame's values are left behind: it is popped)
        if value {
            let r = self.op(pc, 1);
            self.a.mov(R0, r);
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
        // called by compiled code: back to it, the value in r0 (its `call` keeps it, and
        // finds its registers from these: its frame ends where this one starts)
        let back = self.a.label();
        self.a.ldr(R12, R1, FRAME_BACK);
        self.a.cmp(R12, Op2::Imm(0));
        self.a.b_if(Cond::Eq, back);
        self.a.bx(R12);
        self.a.bind(back);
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
        // (a fail asks for a budget exit: made as they are emitted)
        loop {
            let exits = core::mem::take(&mut self.exits);
            if exits.is_empty() {
                break;
            }
            for (pc, why, back, l) in exits {
                self.a.bind(l);
                if why == FAIL && self.opts.count {
                    let b = self.exit(pc, BUDGET, back.clone());
                    self.a.cmp(R9, Op2::Imm(0));
                    self.a.b_if(Cond::Eq, b);
                }
                for (i, v) in back {
                    self.store(i, v);
                }
                if why == SLOW && self.opts.count {
                    // `step` counts it (as `tc::out_slow`)
                    self.a.add(R9, R9, Op2::Imm(1));
                }
                self.leave(pc, if why == FAIL { SLOW } else { why });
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
