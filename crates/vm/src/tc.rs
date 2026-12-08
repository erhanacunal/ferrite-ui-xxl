//! Threaded dispatch (`explicit_tail_calls`).
//!
//! Each hot opcode has a handler that ends by tail-calling the next
//! instruction's handler (`become`): no shared dispatch point, so each
//! handler's indirect branch is predicted on its own, and the code pointer,
//! the frame's registers and the budget left travel in argument registers
//! (r1..r3 on ARM) instead of the frame's fields. They are written back only
//! when `run` returns.
//!
//! Anything unusual goes to `Vm::step` instead (`slow`: the pc is saved and
//! `run` returns `Exit::Slow`, `step` runs that one instruction): every
//! opcode without a handler (strings, natives, casts, ...), and every case
//! of a handler's opcode that would fault (null, a zero divisor, an index
//! out of range, too deep a call) or isn't the common one (a native callee,
//! a collection that can't make room). So `step` alone decides faults, and
//! a handler only does what `step` does on its happy path.
//!
//! Code and register reads are unchecked: the loader checked every
//! instruction (`link::check_code`: whole inside the code, register operands
//! below the method's register count, branch targets at instruction starts,
//! the last one a return or a jump), and a frame's registers are reserved
//! before it's entered.

use super::*;
use alloc::boxed::Box;

/// How `run` ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Exit {
    /// the instruction at the top frame's pc is for `step`
    Slow,
    /// the budget is spent (the pc is the next instruction)
    Budget,
    /// a return reached `Vm::depth`
    Done,
    /// a return to a caller of the other kind (compiled code's to one without code, `tc`'s
    /// to one with): `run_to` asks again, `step` runs nothing
    Again,
}

/// Instructions per `run` before it comes back (a scheduler's time slice
/// later; for now how often `steps` is brought up to date).
pub(crate) const BUDGET: u32 = 1 << 20;

/// A handler: the VM, the instruction's opcode, the running frame's
/// registers, the budget left (this instruction already counted).
type Handler = fn(&mut Vm, *const u8, *mut u32, u32);

/// Run from the top frame until an `Exit`.
/// `budget`: instructions at most (at least 1).
pub(crate) fn run(vm: &mut Vm, budget: u32) -> Exit {
    let f = *vm.frames.last().unwrap();
    // SAFETY: a frame's method (checked when it was called)
    vm.code = unsafe { rt(vm, f.method as usize) }.code;
    // SAFETY: the frame's pc is an instruction start in its code, its
    // registers are reserved (`Vm::reserve`).
    let (pc, r) = unsafe {
        (
            vm.code.add(f.pc as usize),
            vm.regs.as_mut_ptr().add(f.base as usize),
        )
    };
    dispatch(vm, pc, r, budget);
    vm.steps += (budget - vm.tc_left) as u64;
    vm.tc_exit
}

/// Start the handler chain (a plain call: `run` isn't a handler).
fn dispatch(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    // SAFETY: `pc` is an instruction start (see `run`).
    TABLE[unsafe { *pc } as usize](vm, pc, r, n - 1)
}

// --- Building blocks ---

/// Method `i`'s `Rt`.
///
/// # Safety
/// `i` is a method index (checked at load, or a vtable's / a frame's).
#[inline(always)]
unsafe fn rt(vm: &Vm, i: usize) -> &Rt {
    unsafe { vm.rt.get_unchecked(i) }
}

/// No budget (feature `preempted`): `$n` stays as it came, nothing counted.
const PREEMPTED: bool = cfg!(feature = "preempted");

/// Run the instruction at `$pc` (`$n`: the budget left).
macro_rules! next {
    ($vm:ident, $pc:expr, $r:expr, $n:ident) => {{
        let pc: *const u8 = $pc;
        if !PREEMPTED && $n == 0 {
            become out_budget($vm, pc, $r, 0)
        }
        // SAFETY: an instruction start (module docs).
        let o = unsafe { *pc };
        become TABLE[o as usize]($vm, pc, $r, if PREEMPTED { $n } else { $n - 1 })
    }};
}

/// Go on at the branch target `$to` of the instruction at `$pc`: a `preempted` build
/// leaves there, as at a budget's end, when it branches back and the host asked for a
/// switch (`threads::SWITCH`: another thread's turn).
macro_rules! branch {
    ($vm:ident, $pc:ident, $to:expr, $r:expr, $n:ident) => {{
        let to: *const u8 = $to;
        if PREEMPTED && to <= $pc && crate::threads::switch_wanted($vm) {
            become out_budget($vm, to, $r, $n)
        }
        next!($vm, to, $r, $n)
    }};
}

/// Operand byte `$i` of the instruction at `$pc`.
macro_rules! byte {
    ($pc:ident, $i:expr) => {
        // SAFETY: inside the instruction (module docs).
        unsafe { *$pc.add($i) as usize }
    };
}

/// The u16 operand at byte `$i`.
macro_rules! u16_at {
    ($pc:ident, $i:expr) => {
        // SAFETY: inside the instruction (module docs).
        unsafe { u16::from_le_bytes([*$pc.add($i), *$pc.add($i + 1)]) as usize }
    };
}

/// Register `$i` of the frame (a place).
macro_rules! reg {
    ($r:ident, $i:expr) => {
        *slot($r, $i)
    };
}

/// Register `i` of the frame at `r`.
#[inline(always)]
fn slot<'a>(r: *mut u32, i: usize) -> &'a mut u32 {
    // SAFETY: below the method's register count (module docs); no other
    // reference to a register lives across this one's use.
    unsafe { &mut *r.add(i) }
}

/// The register named by operand byte `$i`.
macro_rules! op_reg {
    ($r:ident, $pc:ident, $i:expr) => {
        reg!($r, byte!($pc, $i))
    };
}

/// Leave the instruction at `$pc` to `step`.
macro_rules! slow {
    ($vm:ident, $pc:ident, $r:ident, $n:ident) => {
        become out_slow($vm, $pc, $r, $n)
    };
}

/// `a = b op c` on ints.
macro_rules! bin {
    ($name:ident, $f:expr) => {
        fn $name(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
            let (x, y) = (op_reg!(r, pc, 2) as i32, op_reg!(r, pc, 3) as i32);
            op_reg!(r, pc, 1) = $f(x, y) as u32;
            next!(vm, unsafe { pc.add(4) }, r, n)
        }
    };
}

/// `a = b op c` on floats.
macro_rules! fbin {
    ($name:ident, $f:expr) => {
        fn $name(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
            let x = f32::from_bits(op_reg!(r, pc, 2));
            let y = f32::from_bits(op_reg!(r, pc, 3));
            op_reg!(r, pc, 1) = $f(x, y) as u32;
            next!(vm, unsafe { pc.add(4) }, r, n)
        }
    };
}

/// `a = f(b)`.
macro_rules! unary {
    ($name:ident, $f:expr) => {
        fn $name(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
            op_reg!(r, pc, 1) = $f(op_reg!(r, pc, 2));
            next!(vm, unsafe { pc.add(3) }, r, n)
        }
    };
}

/// The instruction at code offset `t` (a branch target, checked).
#[inline(always)]
fn target(vm: &Vm, t: usize) -> *const u8 {
    // SAFETY: inside the running method's code.
    unsafe { vm.code.add(t) }
}

/// Jump if `a op b` (`$k`: the comparison, `op::compare`).
macro_rules! jcmp {
    ($name:ident, $k:expr) => {
        fn $name(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
            let (x, y) = (op_reg!(r, pc, 1) as i32, op_reg!(r, pc, 2) as i32);
            let to = if op::compare($k, x, y) {
                target(vm, u16_at!(pc, 3))
            } else {
                unsafe { pc.add(5) }
            };
            branch!(vm, pc, to, r, n)
        }
    };
}

/// Jump if `a op imm`.
macro_rules! jcmpi {
    ($name:ident, $k:expr) => {
        fn $name(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
            let x = op_reg!(r, pc, 1) as i32;
            let to = if op::compare($k, x, u16_at!(pc, 2) as i16 as i32) {
                target(vm, u16_at!(pc, 4))
            } else {
                unsafe { pc.add(6) }
            };
            branch!(vm, pc, to, r, n)
        }
    };
}

/// `a = b op imm`.
macro_rules! imm {
    ($name:ident, $f:expr) => {
        fn $name(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
            let (x, k) = (op_reg!(r, pc, 2) as i32, u16_at!(pc, 3) as i16 as i32);
            op_reg!(r, pc, 1) = $f(x, k) as u32;
            next!(vm, unsafe { pc.add(5) }, r, n)
        }
    };
}

// --- Exits ---

/// The code offset of `pc` in the running method.
fn offset(vm: &Vm, pc: *const u8) -> u32 {
    // SAFETY: both in the running method's code.
    unsafe { pc.offset_from(vm.code) as u32 }
}

#[cold]
fn out_slow(vm: &mut Vm, pc: *const u8, _r: *mut u32, n: u32) {
    vm.frames.last_mut().unwrap().pc = offset(vm, pc);
    // `step` counts it
    vm.tc_left = n + 1;
    vm.tc_exit = Exit::Slow;
}

#[cold]
fn out_budget(vm: &mut Vm, pc: *const u8, _r: *mut u32, n: u32) {
    vm.frames.last_mut().unwrap().pc = offset(vm, pc);
    vm.tc_left = n;
    vm.tc_exit = Exit::Budget;
}

// --- Handlers ---

fn nop(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    next!(vm, unsafe { pc.add(1) }, r, n)
}

fn mov(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    op_reg!(r, pc, 1) = op_reg!(r, pc, 2);
    next!(vm, unsafe { pc.add(3) }, r, n)
}

fn konst(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    // SAFETY: inside the instruction.
    let v = unsafe { u32::from_le_bytes([*pc.add(2), *pc.add(3), *pc.add(4), *pc.add(5)]) };
    op_reg!(r, pc, 1) = v;
    next!(vm, unsafe { pc.add(6) }, r, n)
}

/// Pop the frame, put its result `$v` (None: void) where the call said
/// (`Frame::ret_to`; `ret` when this ends the run), continue in the caller.
macro_rules! leave {
    ($vm:ident, $v:expr, $n:ident) => {{
        let v: Option<u32> = $v;
        // SAFETY: a frame runs.
        let f = unsafe { $vm.frames.pop().unwrap_unchecked() };
        if $vm.frames.len() == $vm.depth {
            $vm.ret = v.unwrap_or(0);
            $vm.tc_left = $n;
            $vm.tc_exit = Exit::Done;
            return;
        }
        if let Some(v) = v
            && f.ret_to != NO_RET
        {
            // SAFETY: a register of the caller's frame (checked `dst`),
            // still reserved.
            unsafe { *$vm.regs.as_mut_ptr().add(f.ret_to as usize) = v };
        }
        // SAFETY: not the `depth`'s frame: one is under it
        let c = unsafe { *$vm.frames.last().unwrap_unchecked() };
        // SAFETY: a frame's method (checked when it was called)
        let cm = unsafe { rt($vm, c.method as usize) };
        if cm.is(COMPILED) {
            // a compiled caller: `run_to` enters its code at its pc (as after `step`'s
            // return), not `tc` going on with it (up to its budget: a callback interpreted
            // made the loop calling it interpreted, ~1M instructions a call)
            $vm.tc_left = $n;
            $vm.tc_exit = Exit::Again;
            return;
        }
        $vm.code = cm.code;
        // SAFETY: the caller's pc is past its call, an instruction start (a
        // call isn't last); its registers are still reserved.
        let (pc, r) = unsafe {
            (
                $vm.code.add(c.pc as usize),
                $vm.regs.as_mut_ptr().add(c.base as usize),
            )
        };
        next!($vm, pc, r, $n)
    }};
}

fn ret(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    leave!(vm, Some(op_reg!(r, pc, 1)), n)
}

fn ret_void(vm: &mut Vm, _pc: *const u8, _r: *mut u32, n: u32) {
    leave!(vm, None, n)
}

fn jmp(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    branch!(vm, pc, target(vm, u16_at!(pc, 1)), r, n)
}

fn jz(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    let to = if op_reg!(r, pc, 1) == 0 {
        target(vm, u16_at!(pc, 2))
    } else {
        unsafe { pc.add(4) }
    };
    branch!(vm, pc, to, r, n)
}

fn jnz(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    let to = if op_reg!(r, pc, 1) != 0 {
        target(vm, u16_at!(pc, 2))
    } else {
        unsafe { pc.add(4) }
    };
    branch!(vm, pc, to, r, n)
}

bin!(add, i32::wrapping_add);
bin!(sub, i32::wrapping_sub);
bin!(mul, i32::wrapping_mul);
bin!(and, |x, y| x & y);
bin!(or, |x, y| x | y);
bin!(xor, |x, y| x ^ y);
bin!(shl, |x: i32, y: i32| x.wrapping_shl(y as u32));
bin!(shr, |x: i32, y: i32| x.wrapping_shr(y as u32));
bin!(ushr, |x: i32, y: i32| (x as u32).wrapping_shr(y as u32));
bin!(eq, |x, y| x == y);
bin!(ne, |x, y| x != y);
bin!(lt, |x, y| x < y);
bin!(le, |x, y| x <= y);
bin!(gt, |x, y| x > y);
bin!(ge, |x, y| x >= y);

fn div(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    let (x, y) = (op_reg!(r, pc, 2) as i32, op_reg!(r, pc, 3) as i32);
    if y == 0 {
        slow!(vm, pc, r, n);
    }
    op_reg!(r, pc, 1) = x.wrapping_div(y) as u32;
    next!(vm, unsafe { pc.add(4) }, r, n)
}

fn rem(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    let (x, y) = (op_reg!(r, pc, 2) as i32, op_reg!(r, pc, 3) as i32);
    if y == 0 {
        slow!(vm, pc, r, n);
    }
    op_reg!(r, pc, 1) = x.wrapping_rem(y) as u32;
    next!(vm, unsafe { pc.add(4) }, r, n)
}

jcmp!(jeq, 0);
jcmp!(jne, 1);
jcmp!(jlt, 2);
jcmp!(jle, 3);
jcmp!(jgt, 4);
jcmp!(jge, 5);
jcmpi!(jeqi, 0);
jcmpi!(jnei, 1);
jcmpi!(jlti, 2);
jcmpi!(jlei, 3);
jcmpi!(jgti, 4);
jcmpi!(jgei, 5);
imm!(addi, i32::wrapping_add);
imm!(muli, i32::wrapping_mul);
imm!(andi, |x, k| x & k);
imm!(ori, |x, k| x | k);
imm!(xori, |x, k| x ^ k);
imm!(shli, |x: i32, k: i32| x.wrapping_shl(k as u32));
imm!(shri, |x: i32, k: i32| x.wrapping_shr(k as u32));
imm!(ushri, |x: i32, k: i32| (x as u32).wrapping_shr(k as u32));

fn divi(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    let (x, k) = (op_reg!(r, pc, 2) as i32, u16_at!(pc, 3) as i16 as i32);
    if k == 0 {
        // doesn't load; keeps the division's own check out
        slow!(vm, pc, r, n);
    }
    op_reg!(r, pc, 1) = x.wrapping_div(k) as u32;
    next!(vm, unsafe { pc.add(5) }, r, n)
}

fn remi(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    let (x, k) = (op_reg!(r, pc, 2) as i32, u16_at!(pc, 3) as i16 as i32);
    if k == 0 {
        slow!(vm, pc, r, n);
    }
    op_reg!(r, pc, 1) = x.wrapping_rem(k) as u32;
    next!(vm, unsafe { pc.add(5) }, r, n)
}

unary!(neg, |x: u32| (x as i32).wrapping_neg() as u32);
unary!(not, |x: u32| (x == 0) as u32);
unary!(inv, |x: u32| !x);

fbin!(fadd, |x: f32, y: f32| (x + y).to_bits());
fbin!(fsub, |x: f32, y: f32| (x - y).to_bits());
fbin!(fmul, |x: f32, y: f32| (x * y).to_bits());
fbin!(fdiv, |x: f32, y: f32| (x / y).to_bits());
fbin!(feq, |x, y| x == y);
fbin!(fne, |x, y| x != y);
fbin!(flt, |x, y| x < y);
fbin!(fle, |x, y| x <= y);
fbin!(fgt, |x, y| x > y);
fbin!(fge, |x, y| x >= y);
unary!(fneg, |x: u32| (-f32::from_bits(x)).to_bits());
unary!(i2f, |x: u32| (x as i32 as f32).to_bits());
unary!(f2i, |x: u32| f32::from_bits(x) as i32 as u32);

fn newarr(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    // as `new`: only when it fits; a negative length faults in `step`
    let len = op_reg!(r, pc, 2) as i32;
    let class = match byte!(pc, 3) {
        0 => crate::builtin::ARRAY_PRIM,
        1 => crate::builtin::ARRAY_REF,
        // a byte array: `step`'s
        _ => slow!(vm, pc, r, n),
    };
    match (len >= 0)
        .then(|| vm.heap.alloc(class, len as usize))
        .flatten()
    {
        Some(h) => op_reg!(r, pc, 1) = h,
        None => slow!(vm, pc, r, n),
    }
    next!(vm, unsafe { pc.add(4) }, r, n)
}

fn new(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    // only when it fits: a collection (or growing) is `step`'s, so it
    // happens at the same instruction either way
    let class = u16_at!(pc, 2);
    // SAFETY: a checked class index (`link::check_code`: below the
    // classes' count, which `slots` has)
    let slots = unsafe { *vm.slots.get_unchecked(class) } as usize;
    match vm.heap.alloc(class as u32, slots) {
        Some(h) => op_reg!(r, pc, 1) = h,
        None => slow!(vm, pc, r, n),
    }
    next!(vm, unsafe { pc.add(4) }, r, n)
}

fn getf(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    let obj = op_reg!(r, pc, 2);
    match vm.heap.get(obj, u16_at!(pc, 3)) {
        // handle 0 is never live: null goes to `step`
        Some(v) => op_reg!(r, pc, 1) = v,
        None => slow!(vm, pc, r, n),
    }
    next!(vm, unsafe { pc.add(5) }, r, n)
}

fn putf(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    let (obj, v) = (op_reg!(r, pc, 2), op_reg!(r, pc, 1));
    if !vm.heap.set(obj, u16_at!(pc, 3), v) {
        slow!(vm, pc, r, n);
    }
    next!(vm, unsafe { pc.add(5) }, r, n)
}

fn alen(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    match vm.array_len(op_reg!(r, pc, 2)) {
        Ok(len) => op_reg!(r, pc, 1) = len as u32,
        Err(_) => slow!(vm, pc, r, n),
    }
    next!(vm, unsafe { pc.add(3) }, r, n)
}

fn aget(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    let h = op_reg!(r, pc, 2);
    match vm
        .element(h, op_reg!(r, pc, 3))
        .ok()
        .and_then(|i| vm.heap.get(h, i))
    {
        Some(v) => op_reg!(r, pc, 1) = v,
        None => slow!(vm, pc, r, n),
    }
    next!(vm, unsafe { pc.add(4) }, r, n)
}

fn aput(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    let h = op_reg!(r, pc, 2);
    let Ok(i) = vm.element(h, op_reg!(r, pc, 3)) else {
        slow!(vm, pc, r, n)
    };
    vm.heap.set(h, i, op_reg!(r, pc, 1));
    next!(vm, unsafe { pc.add(4) }, r, n)
}

fn bget(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    let h = op_reg!(r, pc, 2);
    match vm
        .byte_at(h, op_reg!(r, pc, 3))
        .ok()
        .and_then(|(w, s)| Some(vm.heap.get(h, w)? >> s & 0xff))
    {
        Some(v) => op_reg!(r, pc, 1) = v,
        None => slow!(vm, pc, r, n),
    }
    next!(vm, unsafe { pc.add(4) }, r, n)
}

fn bput(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    let h = op_reg!(r, pc, 2);
    let Some((w, s, old)) = vm
        .byte_at(h, op_reg!(r, pc, 3))
        .ok()
        .and_then(|(w, s)| Some((w, s, vm.heap.get(h, w)?)))
    else {
        slow!(vm, pc, r, n)
    };
    let v = (old & !(0xff << s)) | (op_reg!(r, pc, 1) & 0xff) << s;
    vm.heap.set(h, w, v);
    next!(vm, unsafe { pc.add(4) }, r, n)
}

fn slen(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    let h = op_reg!(r, pc, 2);
    if vm.heap.class_of(h) != Some(builtin::STRING) {
        slow!(vm, pc, r, n);
    }
    match vm.heap.get(h, 1) {
        Some(len) => op_reg!(r, pc, 1) = len,
        None => slow!(vm, pc, r, n),
    }
    next!(vm, unsafe { pc.add(3) }, r, n)
}

fn sat(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    let h = op_reg!(r, pc, 2);
    if vm.heap.class_of(h) != Some(builtin::STRING) {
        slow!(vm, pc, r, n);
    }
    match vm.char_at(h, op_reg!(r, pc, 3)) {
        Ok(c) => op_reg!(r, pc, 1) = c,
        Err(_) => slow!(vm, pc, r, n),
    }
    next!(vm, unsafe { pc.add(4) }, r, n)
}

fn scat(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    let (x, y) = (op_reg!(r, pc, 2), op_reg!(r, pc, 3));
    match vm.concat(x, y, false) {
        Ok(Some(h)) => op_reg!(r, pc, 1) = h,
        _ => slow!(vm, pc, r, n),
    }
    next!(vm, unsafe { pc.add(4) }, r, n)
}

fn seq(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    match vm.str_eq(op_reg!(r, pc, 2), op_reg!(r, pc, 3)) {
        Ok(eq) => op_reg!(r, pc, 1) = eq as u32,
        Err(_) => slow!(vm, pc, r, n),
    }
    next!(vm, unsafe { pc.add(4) }, r, n)
}

fn concat(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    let k = byte!(pc, 2);
    // SAFETY: the parts are inside the instruction (checked at load); the
    // code isn't changed while this runs.
    let parts = unsafe { core::slice::from_raw_parts(pc.add(3), 2 * k) };
    // SAFETY: `r` points into `regs`.
    let base = unsafe { r.offset_from(vm.regs.as_ptr()) as usize };
    match vm.concat_parts(parts, base, false) {
        Ok(Some(h)) => op_reg!(r, pc, 1) = h,
        _ => slow!(vm, pc, r, n),
    }
    next!(vm, unsafe { pc.add(3 + 2 * k) }, r, n)
}

/// `i2s` / `b2s` / `c2s`
fn prim_text(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    // SAFETY: the opcode
    let o = unsafe { *pc };
    match vm.prim_text(o, op_reg!(r, pc, 2), false) {
        Ok(Some(h)) => op_reg!(r, pc, 1) = h,
        _ => slow!(vm, pc, r, n),
    }
    next!(vm, unsafe { pc.add(3) }, r, n)
}

/// Where a `call.virt` / `call.iface` went, by the receiver's class and
/// the method called: Smalltalk-80's method cache, direct-mapped, the
/// process's (the code is shared and read only). A site with several
/// targets keeps one entry per class it sees (a line per site, by its
/// address, measured worse: a site's three classes in two ways missed
/// three times in four). What it holds depends only on the program, fixed
/// from `Vm::new` on: the vtable / itable entry, its parameter count
/// checked once (a call's `argc` is its method's, `link::check_code`).
/// Only found targets go in, and `Vm::step`'s lookup is the same, so a hit
/// never differs from it.
pub(crate) struct Dispatch(Box<[Entry; ENTRIES]>);

const ENTRIES: usize = 256;

#[derive(Clone, Copy)]
pub(crate) struct Entry {
    /// receiver class (`u32::MAX`: empty; a builtin's class is never put in)
    class: u32,
    method: u16,
    target: u16,
}

impl Dispatch {
    pub(crate) fn new() -> Self {
        let empty = Entry {
            class: u32::MAX,
            method: 0,
            target: 0,
        };
        Dispatch(Box::new([empty; ENTRIES]))
    }

    #[inline(always)]
    fn slot(class: u32, method: u32) -> usize {
        ((class ^ (method << 7)).wrapping_mul(0x9E37_79B1) >> 24) as usize & (ENTRIES - 1)
    }

    /// Method indices and targets fit 16 bits (the instruction's operand,
    /// `link`'s at most 65535 methods).
    #[cold]
    fn fill(&mut self, slot: usize, class: u32, method: usize, target: u32) {
        self.0[slot] = Entry {
            class,
            method: method as u16,
            target: target as u16,
        };
    }
}

/// The method a `call.virt` / `call.iface` of `method` with `argc` arguments reaches on a
/// receiver of class `class`, through the cache (`None`: `step`'s, which faults).
#[inline(always)]
pub(crate) fn lookup<const KIND: u8>(vm: &mut Vm, class: u32, method: usize, argc: usize) -> Option<usize> {
    let slot = Dispatch::slot(class, method as u32);
    // SAFETY: `slot` is masked to the table's size
    let e = unsafe { vm.dispatch.0.get_unchecked(slot) };
    if e.class == class && e.method == method as u16 {
        Some(e.target as usize)
    } else {
        // SAFETY: a checked method index (`link::check_code`)
        let vslot = unsafe { vm.prog.methods.sealed(method) }.vslot;
        let target = vm
            .prog
            .classes
            .get(class as usize)
            .and_then(|cls| {
                if KIND == op::CALL_VIRT {
                    cls.vtable.get(vslot as usize).copied()
                } else {
                    cls.itable
                        .binary_search_by_key(&(method as u32), |&(m, _)| m)
                        .ok()
                        .map(|i| cls.itable[i].1)
                }
            })
            // SAFETY: from a vtable / itable (the linker's)
            .filter(|&t| unsafe { vm.prog.methods.sealed(t as usize) }.params.len() == argc);
        let t = target?;
        vm.dispatch.fill(slot, class, method, t);
        Some(t as usize)
    }
}

/// CALL / CALL_VIRT / CALL_IFACE of a bytecode method: push its frame and
/// continue in it. Natives, null receivers, failed lookups and overflow go
/// to `step`.
#[inline(always)]
fn call<const KIND: u8>(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    let method = u16_at!(pc, 1);
    let (dst, argc) = (byte!(pc, 3), byte!(pc, 4));
    // the receiver (an instance method's first argument)
    let recv = if argc > 0 { op_reg!(r, pc, 5) } else { 0 };
    let callee = if KIND == op::CALL {
        // SAFETY: a checked method index (`link::check_code`)
        if !unsafe { rt(vm, method) }.is(flags::STATIC) && recv == 0 {
            slow!(vm, pc, r, n);
        }
        method
    } else {
        let Some(class) = vm.heap.class_of(recv) else {
            slow!(vm, pc, r, n);
        };
        match lookup::<KIND>(vm, class, method, argc) {
            Some(t) => t,
            None => slow!(vm, pc, r, n),
        }
    };
    // SAFETY: checked, or from a vtable / itable (the linker's)
    let cm = *unsafe { rt(vm, callee) };
    // (a compiled callee: `step` calls it, then `run_to` runs it compiled)
    if cm.is(flags::NATIVE | COMPILED) {
        slow!(vm, pc, r, n);
    }
    let callee_regs = cm.regs as usize;
    let code = cm.code;
    let depth = vm.frames.len();
    if depth >= vm.limits.max_frames {
        slow!(vm, pc, r, n);
    }
    // SAFETY: a frame runs.
    let callee_base = unsafe { vm.frames.last().unwrap_unchecked() }.end as usize;
    let need = callee_base + callee_regs;
    // (`regs` never grows past `max_regs`: one comparison while it fits)
    let r = if need > vm.regs.len() {
        if need > vm.limits.max_regs {
            slow!(vm, pc, r, n);
        }
        grow_regs(vm, need, r)
    } else {
        r
    };
    let next_pc = offset(vm, pc) + 5 + argc as u32;
    // SAFETY: `r` points into `regs` (a frame's registers).
    let base = unsafe { r.offset_from(vm.regs.as_ptr()) } as u32;
    let ret_to = if dst == op::NO_REG as usize {
        NO_RET
    } else {
        base + dst as u32
    };
    // SAFETY: a frame runs; `frames` holds `max_frames` (`Vm::new`), more
    // than `depth`.
    unsafe {
        let frames = vm.frames.as_mut_ptr();
        (*frames.add(depth - 1)).pc = next_pc;
        frames.add(depth).write(Frame {
            method: callee as u32,
            pc: 0,
            base: callee_base as u32,
            end: need as u32,
            ret_to,
            back: 0,
        });
        vm.frames.set_len(depth + 1);
    }
    vm.code = code;
    // arguments in from the caller's registers (`r`), the rest zeroed
    // (references null); plain loops, as a frame is a few registers
    // (volatile: not turned into memmove / memset calls)
    // SAFETY: both inside `regs` (grown above), apart (the callee's frame
    // starts past the caller's).
    let to = unsafe { vm.regs.as_mut_ptr().add(callee_base) };
    for i in 0..argc {
        let a = byte!(pc, 5 + i);
        unsafe { to.add(i).write_volatile(*r.add(a)) };
    }
    for i in argc..callee_regs {
        unsafe { to.add(i).write_volatile(0) };
    }
    // (a `preempted` build: another thread's turn, if the host asked, from the callee's
    // start; recursion has no loop to branch back in)
    if PREEMPTED && crate::threads::switch_wanted(vm) {
        become out_budget(vm, code, to, n)
    }
    next!(vm, code, to, n)
}

/// `regs` grown to `len` (at most `max_regs`); `r`, a frame's registers
/// in it, where they are after.
#[cold]
fn grow_regs(vm: &mut Vm, len: usize, r: *mut u32) -> *mut u32 {
    // SAFETY: `r` points into `regs`.
    let base = unsafe { r.offset_from(vm.regs.as_ptr()) } as usize;
    vm.regs.resize(len, 0);
    // SAFETY: below the old length, so inside
    unsafe { vm.regs.as_mut_ptr().add(base) }
}

fn call_static(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    become call::<{ op::CALL }>(vm, pc, r, n)
}

fn call_virt(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    become call::<{ op::CALL_VIRT }>(vm, pc, r, n)
}

fn call_iface(vm: &mut Vm, pc: *const u8, r: *mut u32, n: u32) {
    become call::<{ op::CALL_IFACE }>(vm, pc, r, n)
}

static TABLE: [Handler; 256] = table();

const fn table() -> [Handler; 256] {
    let mut t: [Handler; 256] = [out_slow as Handler; 256];
    t[op::NOP as usize] = nop;
    t[op::MOV as usize] = mov;
    t[op::CONST as usize] = konst;
    t[op::RET as usize] = ret;
    t[op::RET_VOID as usize] = ret_void;
    t[op::JMP as usize] = jmp;
    t[op::JZ as usize] = jz;
    t[op::JNZ as usize] = jnz;
    t[op::ADD as usize] = add;
    t[op::SUB as usize] = sub;
    t[op::MUL as usize] = mul;
    t[op::DIV as usize] = div;
    t[op::REM as usize] = rem;
    t[op::AND as usize] = and;
    t[op::OR as usize] = or;
    t[op::XOR as usize] = xor;
    t[op::SHL as usize] = shl;
    t[op::SHR as usize] = shr;
    t[op::USHR as usize] = ushr;
    t[op::NEG as usize] = neg;
    t[op::NOT as usize] = not;
    t[op::INV as usize] = inv;
    t[op::EQ as usize] = eq;
    t[op::NE as usize] = ne;
    t[op::LT as usize] = lt;
    t[op::LE as usize] = le;
    t[op::GT as usize] = gt;
    t[op::GE as usize] = ge;
    t[op::NEW as usize] = new;
    t[op::NEWARR as usize] = newarr;
    t[op::GETF as usize] = getf;
    t[op::PUTF as usize] = putf;
    t[op::CALL as usize] = call_static;
    t[op::CALL_VIRT as usize] = call_virt;
    t[op::CALL_IFACE as usize] = call_iface;
    t[op::FADD as usize] = fadd;
    t[op::FSUB as usize] = fsub;
    t[op::FMUL as usize] = fmul;
    t[op::FDIV as usize] = fdiv;
    t[op::FNEG as usize] = fneg;
    t[op::FEQ as usize] = feq;
    t[op::FNE as usize] = fne;
    t[op::FLT as usize] = flt;
    t[op::FLE as usize] = fle;
    t[op::FGT as usize] = fgt;
    t[op::FGE as usize] = fge;
    t[op::I2F as usize] = i2f;
    t[op::F2I as usize] = f2i;
    t[op::ALEN as usize] = alen;
    t[op::AGET as usize] = aget;
    t[op::APUT as usize] = aput;
    t[op::BGET as usize] = bget;
    t[op::BPUT as usize] = bput;
    t[op::SLEN as usize] = slen;
    t[op::SCAT as usize] = scat;
    t[op::SEQ as usize] = seq;
    t[op::CONCAT as usize] = concat;
    t[op::I2S as usize] = prim_text;
    t[op::B2S as usize] = prim_text;
    t[op::C2S as usize] = prim_text;
    t[op::JEQ as usize] = jeq;
    t[op::JNE as usize] = jne;
    t[op::JLT as usize] = jlt;
    t[op::JLE as usize] = jle;
    t[op::JGT as usize] = jgt;
    t[op::JGE as usize] = jge;
    t[op::JEQI as usize] = jeqi;
    t[op::JNEI as usize] = jnei;
    t[op::JLTI as usize] = jlti;
    t[op::JLEI as usize] = jlei;
    t[op::JGTI as usize] = jgti;
    t[op::JGEI as usize] = jgei;
    t[op::ADDI as usize] = addi;
    t[op::MULI as usize] = muli;
    t[op::DIVI as usize] = divi;
    t[op::REMI as usize] = remi;
    t[op::ANDI as usize] = andi;
    t[op::ORI as usize] = ori;
    t[op::XORI as usize] = xori;
    t[op::SHLI as usize] = shli;
    t[op::SHRI as usize] = shri;
    t[op::USHRI as usize] = ushri;
    t[op::SAT as usize] = sat;
    t
}
