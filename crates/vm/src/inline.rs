//! Inlining at load (what dex2oat does at install, for the small ones): a
//! direct `call` to a method whose body is a few moves (an accessor, a
//! constructor that only stores its arguments, an empty one, a constant,
//! `a + b`)
//! is replaced in the caller by that body, its registers the caller's.
//!
//! A body qualifies when it is straight-line: `mov`, `const`, `sconst`,
//! `getf`, `putf`, `new`, arithmetic, comparisons, conversions and calls
//! (a direct call to a body that qualifies is inlined in it, others are
//! kept), then its one `ret` /
//! `ret.void` at the end; no handlers; its parameters never written, every
//! other register written before it is read; at most `MAX_BODY`
//! instructions. Its parameters become the call's argument registers, the
//! result the call's destination (directly when the last instruction
//! writes it, else by a `mov`), the other registers new ones of the
//! caller's, of the same kind (`regs` and `ref_regs` grow; sites share
//! them).
//!
//! A call faults on a null receiver before anything runs: the body starts
//! with a check (`jnei r, 0, +8; throw r`: a `NullReferenceException`,
//! as the call's), dropped when the receiver can't be null there (the
//! instruction before is its `new`, or it was already used) or when the
//! first thing that touches it faults on null anyway with nothing seen
//! before (a `getf` / `putf` on it, a call on it). Every fault inside the
//! site is the call's: the handlers that covered it cover the site, and
//! `Program::origin` gives faults the module's offsets (the call's for
//! anything in a site), as `fr dis` shows them.
//!
//! Only existing instructions come out, and the rewritten method passes
//! `check_code` again (else it stays as it was): the VM's safety doesn't
//! depend on this pass.

use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use ferrite_format::module::flags;
use ferrite_format::op::{self, Fmt};

use crate::link::{Program, check_code};

/// Instructions an inlined body may have (its checks included).
const MAX_BODY: usize = 8;
/// Bodies inlined in bodies, at most this deep.
const MAX_DEPTH: u32 = 3;
/// Registers a method may have (`NO_REG` is none).
const MAX_REGS: usize = op::NO_REG as usize;
/// A null check's length: `jnei r, 0, +8` and `throw r`.
const CHECK_LEN: usize = 8;

/// An instruction of a body.
#[derive(Clone)]
enum Ins {
    /// as it is encoded
    Code(Vec<u8>),
    /// a `NullReferenceException` if the register is null
    Check(u8),
}

/// What a call to a method can be replaced with, in its own registers:
/// the parameters first, then the temporaries.
struct Body {
    ins: Vec<Ins>,
    params: usize,
    /// per temporary (register `params + i`): holds a reference
    temps: Vec<bool>,
    /// the result's register (None: void)
    ret: Option<u8>,
    /// a method of an instance: the call checks its receiver
    instance: bool,
}

#[derive(Clone)]
enum State {
    Unknown,
    /// being worked out (a call back into it isn't inlined)
    Busy,
    No,
    Yes(Rc<Body>),
}

/// Inline the calls of methods `from..` (a module just loaded and checked).
pub(crate) fn inline_calls(p: &mut Program, from: u32) {
    let mut bodies = vec![State::Unknown; p.methods.len()];
    for mi in from..p.methods.len() as u32 {
        rewrite(p, &mut bodies, mi);
    }
}

/// Arithmetic, comparisons and conversions: registers only (`div` / `rem`
/// may fault).
fn alu(o: u8) -> bool {
    matches!(
        o,
        op::ADD..=op::INV | op::EQ..=op::GE | op::FADD..=op::F2I | op::ADDI..=op::USHRI
    )
}

/// Where instruction `c` (one a body may have) names registers: the one it
/// writes, those it reads.
fn operands(c: &[u8]) -> (Option<usize>, core::ops::Range<usize>) {
    match c[0] {
        op::CONST | op::SCONST | op::NEW => (Some(1), 2..2),
        op::PUTF => (None, 1..3),
        op::CALL | op::CALL_VIRT | op::CALL_IFACE => {
            ((c[3] != op::NO_REG).then_some(3), 5..c.len())
        }
        o => match op::info(o).map(|i| i.0) {
            Some(Fmt::RRR) => (Some(1), 2..4),
            Some(Fmt::RR | Fmt::RRF | Fmt::RRK) => (Some(1), 2..3),
            _ => (None, 0..0),
        },
    }
}

/// The register instruction `c` writes (None: none).
fn def(c: &[u8]) -> Option<u8> {
    operands(c).0.map(|i| c[i])
}

/// The registers instruction `c` reads.
fn uses(c: &[u8]) -> &[u8] {
    &c[operands(c).1]
}

/// `c` with its registers through `map`.
fn remap(c: &[u8], map: &[u8]) -> Vec<u8> {
    let (d, u) = operands(c);
    let mut c = c.to_vec();
    for i in d.into_iter().chain(u) {
        c[i] = map[c[i] as usize];
    }
    c
}

/// The register instruction `c` faults on when it is null (a `getf` /
/// `putf`'s object, a call's receiver).
fn checks(p: &Program, c: &[u8]) -> Option<u8> {
    match c[0] {
        op::GETF | op::PUTF => Some(c[2]),
        op::CALL => {
            let m = &p.methods[u16::from_le_bytes([c[1], c[2]]) as usize];
            (!m.is(flags::STATIC)).then(|| c[5])
        }
        op::CALL_VIRT | op::CALL_IFACE => Some(c[5]),
        _ => None,
    }
}

/// Nothing seen if it runs before a null check that fails (only another
/// `NullReferenceException` of the same site, which is the same).
fn unseen(c: &[u8]) -> bool {
    match c[0] {
        op::MOV | op::CONST | op::SCONST | op::GETF => true,
        op::DIV | op::REM => false,
        o => alu(o),
    }
}

/// Method `mi`'s body, if a call to it can be inlined.
fn body(p: &Program, bodies: &mut [State], mi: u32, depth: u32) -> Option<Rc<Body>> {
    match &bodies[mi as usize] {
        State::Yes(b) => return Some(b.clone()),
        State::No | State::Busy => return None,
        State::Unknown => {}
    }
    bodies[mi as usize] = State::Busy;
    let b = make_body(p, bodies, mi, depth).map(Rc::new);
    // too deep isn't an answer for the method: asked again from higher up
    bodies[mi as usize] = match &b {
        Some(b) => State::Yes(b.clone()),
        None if depth >= MAX_DEPTH => State::Unknown,
        None => State::No,
    };
    b
}

fn make_body(p: &Program, bodies: &mut [State], mi: u32, depth: u32) -> Option<Body> {
    let m = &p.methods[mi as usize];
    if m.is(flags::NATIVE) || m.is(flags::ABSTRACT) || !m.handlers.is_empty() || depth >= MAX_DEPTH
    {
        return None;
    }
    let params = m.params.len();
    let code = &m.code;
    let mut temps: Vec<bool> = (params..m.regs as usize).map(|r| m.is_ref_reg(r)).collect();
    let mut written = vec![false; m.regs as usize];
    written[..params].fill(true);
    let mut ins: Vec<Ins> = Vec::new();
    let mut pc = 0;
    loop {
        if ins.len() > MAX_BODY {
            return None;
        }
        let o = *code.get(pc)?;
        let len = op::len(code, pc)?;
        let c = &code[pc..pc + len];
        let read = |r: u8, written: &[bool]| written.get(r as usize) == Some(&true);
        match o {
            op::RET | op::RET_VOID => {
                if pc + len != code.len() || ins.len() > MAX_BODY {
                    return None;
                }
                let ret = (o == op::RET).then(|| c[1]);
                if ret.is_some_and(|r| !read(r, &written)) {
                    return None;
                }
                let instance = !m.is(flags::STATIC);
                return Some(Body {
                    ins,
                    params,
                    temps,
                    ret,
                    instance,
                });
            }
            // a check (an inlined body's, in a method rewritten before)
            op::JNEI
                if c[2..4] == [0, 0]
                    && u16::from_le_bytes([c[4], c[5]]) as usize == pc + CHECK_LEN
                    && code.get(pc + 6..pc + CHECK_LEN) == Some(&[op::THROW, c[1]][..]) =>
            {
                if !read(c[1], &written) {
                    return None;
                }
                ins.push(Ins::Check(c[1]));
                pc += CHECK_LEN;
                continue;
            }
            op::MOV
            | op::CONST
            | op::SCONST
            | op::GETF
            | op::PUTF
            | op::NEW
            | op::CALL
            | op::CALL_VIRT
            | op::CALL_IFACE => {}
            o if alu(o) => {}
            _ => return None,
        }
        if !uses(c).iter().all(|&r| read(r, &written)) {
            return None;
        }
        let d = def(c);
        if d.is_some_and(|d| (d as usize) < params) {
            return None;
        }
        let inner = match o {
            op::CALL => body(
                p,
                bodies,
                u16::from_le_bytes([c[1], c[2]]) as u32,
                depth + 1,
            ),
            _ => None,
        };
        match inner {
            Some(b) => {
                // the inner body's temporaries become this one's (only its
                // own code reads them)
                let mut fresh = |r: bool| {
                    let n = params + temps.len();
                    (n < MAX_REGS).then(|| {
                        temps.push(r);
                        n as u8
                    })
                };
                instantiate(&b, &c[5..], c[3], &mut fresh, &mut ins)?;
            }
            None => ins.push(Ins::Code(c.to_vec())),
        }
        if let Some(d) = d {
            written[d as usize] = true;
        }
        pc += len;
    }
}

/// `b` as a call with `args` and `dst` (`NO_REG`: none) runs it, onto
/// `out`; `fresh(is_ref)` gives a register for a temporary.
fn instantiate(
    b: &Body,
    args: &[u8],
    dst: u8,
    fresh: &mut impl FnMut(bool) -> Option<u8>,
    out: &mut Vec<Ins>,
) -> Option<()> {
    // the result straight into `dst` when only the last instruction
    // writes it (nothing after reads an argument `dst` may be)
    let direct = match (b.ret, b.ins.last()) {
        (Some(t), Some(Ins::Code(last))) if dst != op::NO_REG && t as usize >= b.params => {
            def(last) == Some(t)
                && b.ins.iter().enumerate().all(|(i, x)| match x {
                    Ins::Code(c) => {
                        !uses(c).contains(&t) && (def(c) != Some(t) || i + 1 == b.ins.len())
                    }
                    Ins::Check(r) => *r != t,
                })
        }
        _ => false,
    };
    let mut map: Vec<u8> = args.to_vec();
    for (i, &kind) in b.temps.iter().enumerate() {
        let r = b.params + i;
        map.push(if direct && b.ret == Some(r as u8) {
            dst
        } else {
            fresh(kind)?
        });
    }
    if b.instance {
        out.push(Ins::Check(args[0]));
    }
    for x in &b.ins {
        out.push(match x {
            Ins::Code(c) => Ins::Code(remap(c, &map)),
            Ins::Check(r) => Ins::Check(map[*r as usize]),
        });
    }
    if let Some(r) = b.ret
        && dst != op::NO_REG
        && !direct
    {
        out.push(Ins::Code(vec![op::MOV, dst, map[r as usize]]));
    }
    Some(())
}

/// Drop the checks that can't fail or that what follows makes anyway;
/// `known`: registers not null at the start, `after`: what runs next
/// (straight on, nothing reached from elsewhere).
fn drop_checks(p: &Program, ins: &mut Vec<Ins>, mut known: Vec<u8>, after: &[Ins]) {
    let mut i = 0;
    while i < ins.len() {
        match &ins[i] {
            Ins::Check(r) => {
                let r = *r;
                if known.contains(&r) || faults_next(p, ins[i + 1..].iter().chain(after), r) {
                    ins.remove(i);
                    continue;
                }
                known.push(r);
            }
            Ins::Code(c) => {
                if let Some(x) = checks(p, c) {
                    known.push(x);
                }
                if let Some(d) = def(c) {
                    known.retain(|&k| k != d);
                    if c[0] == op::NEW {
                        known.push(d);
                    }
                }
            }
        }
        i += 1;
    }
}

/// Does `rest` fault on `r` being null before anything is seen? (Another
/// `NullReferenceException` before it is the same: one site, one call.)
fn faults_next<'a>(p: &Program, rest: impl Iterator<Item = &'a Ins>, r: u8) -> bool {
    for x in rest {
        match x {
            Ins::Check(x) if *x == r => return true,
            Ins::Check(_) => {}
            Ins::Code(c) => {
                if checks(p, c) == Some(r) {
                    return true;
                }
                if !unseen(c) || uses(c).contains(&r) || def(c) == Some(r) {
                    return false;
                }
            }
        }
    }
    false
}

/// An instruction of a method being rewritten.
enum Item {
    /// the one at this offset, as it is
    Keep(usize),
    /// a call at this offset, inlined
    Site(usize, Vec<Ins>),
}

/// Instructions looked at after a site for what checks its receiver.
const LOOKAHEAD: usize = 8;

/// Inline method `mi`'s calls.
fn rewrite(p: &mut Program, bodies: &mut [State], mi: u32) {
    let m = &p.methods[mi as usize];
    if m.code.is_empty() {
        return;
    }
    let code = &m.code;
    // a call there may be reached from elsewhere than the instruction before
    let mut target = vec![false; code.len() + 1];
    for h in &m.handlers {
        target[h.target as usize] = true;
    }
    let mut pc = 0;
    while pc < code.len() {
        if let Some(t) = branch(code, pc) {
            target[u16::from_le_bytes([code[pc + t], code[pc + t + 1]]) as usize] = true;
        }
        pc += op::len(code, pc).unwrap_or(1);
    }
    let at = |pc: usize| &code[pc..pc + op::len(code, pc).unwrap_or(1)];

    // the new registers' kinds (register `regs + i`)
    let mut extra: Vec<bool> = Vec::new();
    let regs = m.regs as usize;
    let mut items: Vec<Item> = Vec::new();
    let mut pc = 0;
    while pc < code.len() {
        let c = at(pc);
        let mut item = Item::Keep(pc);
        if c[0] == op::CALL
            && let Some(b) = body(p, bodies, u16::from_le_bytes([c[1], c[2]]) as u32, 0)
        {
            let saved = extra.len();
            let mut used = [0usize; 2];
            // the k-th temporary of a kind: the k-th new register of it
            let mut fresh = |r: bool| {
                let k = used[r as usize];
                used[r as usize] += 1;
                match extra.iter().enumerate().filter(|(_, x)| **x == r).nth(k) {
                    Some((i, _)) => Some((regs + i) as u8),
                    None if regs + extra.len() < MAX_REGS => {
                        extra.push(r);
                        Some((regs + extra.len() - 1) as u8)
                    }
                    None => None,
                }
            };
            let mut site = Vec::new();
            match instantiate(&b, &c[5..], c[3], &mut fresh, &mut site) {
                Some(()) => item = Item::Site(pc, site),
                None => extra.truncate(saved),
            }
        }
        items.push(item);
        pc += c.len();
    }
    if !items.iter().any(|x| matches!(x, Item::Site(..))) {
        return;
    }

    // the checks each site doesn't need
    for i in 0..items.len() {
        let Item::Site(pc, _) = items[i] else {
            continue;
        };
        let known: Vec<u8> = match i.checked_sub(1).map(|k| &items[k]) {
            Some(&Item::Keep(q)) if code[q] == op::NEW && !target[pc] => vec![code[q + 1]],
            _ => Vec::new(),
        };
        let mut after: Vec<Ins> = Vec::new();
        for x in &items[i + 1..] {
            let (Item::Keep(q) | Item::Site(q, _)) = *x;
            if target[q] || after.len() >= LOOKAHEAD {
                break;
            }
            match x {
                Item::Keep(q) => after.push(Ins::Code(at(*q).to_vec())),
                Item::Site(_, s) => after.extend(s.iter().cloned()),
            }
        }
        if let Item::Site(_, site) = &mut items[i] {
            drop_checks(p, site, known, &after);
        }
    }

    let mut out: Vec<u8> = Vec::with_capacity(code.len());
    // (old offset, new offset) of every instruction, then of the ends
    let mut starts: Vec<(u32, u32)> = Vec::with_capacity(items.len() + 1);
    // where fault are reported: (new offset, old offset, a site's: all of
    // it at the call's; else each instruction from there on at its old
    // offset)
    let mut origins: Vec<(u16, u16, bool)> = Vec::new();
    // where a branch target is in `out` (old values)
    let mut fixups: Vec<usize> = Vec::new();
    for x in &items {
        let (Item::Keep(pc) | Item::Site(pc, _)) = *x;
        let (old, new) = (pc as u32, out.len() as u32);
        starts.push((old, new));
        let site = matches!(x, Item::Site(..));
        let shifted = origins
            .last()
            .is_none_or(|&(n, o, s)| s || new - n as u32 != old - o as u32);
        if site || shifted {
            origins.push((new as u16, old as u16, site));
        }
        match x {
            Item::Keep(pc) => {
                if let Some(t) = branch(code, *pc) {
                    fixups.push(out.len() + t);
                }
                out.extend_from_slice(at(*pc));
            }
            Item::Site(_, site) => emit(site, &mut out),
        }
    }
    if out.len() > u16::MAX as usize {
        return;
    }
    starts.push((code.len() as u32, out.len() as u32));
    let new_pc = |old: u16| -> u16 {
        let i = starts
            .binary_search_by_key(&(old as u32), |s| s.0)
            .unwrap_or(0);
        starts[i].1 as u16
    };
    for f in fixups {
        let old = u16::from_le_bytes([out[f], out[f + 1]]);
        out[f..f + 2].copy_from_slice(&new_pc(old).to_le_bytes());
    }
    let mut def = m.clone();
    for h in &mut def.handlers {
        h.start = new_pc(h.start);
        h.end = new_pc(h.end);
        h.target = new_pc(h.target);
    }
    def.regs += extra.len() as u16;
    def.ref_regs.resize((def.regs as usize).div_ceil(8), 0);
    for (i, &r) in extra.iter().enumerate() {
        let reg = regs + i;
        if r {
            def.ref_regs[reg / 8] |= 1 << (reg % 8);
        }
    }
    def.code = out;

    let old = core::mem::replace(&mut p.methods[mi as usize], def);
    if check_code(p, mi).is_err() {
        // never: what comes out is checked like what came in
        debug_assert!(false, "inlining broke method {mi}");
        p.methods[mi as usize] = old;
        return;
    }
    p.origins[mi as usize] = origins;
}

/// Where the branch target of the instruction at `pc` is, from `pc`.
fn branch(code: &[u8], pc: usize) -> Option<usize> {
    match op::info(code[pc])?.0 {
        Fmt::L => Some(1),
        Fmt::RL => Some(2),
        Fmt::RRL => Some(3),
        Fmt::RKL => Some(4),
        _ => None,
    }
}

/// The site's instructions as code (a check: `jnei r, 0, +8; throw r`).
fn emit(site: &[Ins], out: &mut Vec<u8>) {
    for x in site {
        match x {
            Ins::Code(c) => out.extend_from_slice(c),
            Ins::Check(r) => {
                let to = (out.len() + CHECK_LEN) as u16;
                let [lo, hi] = to.to_le_bytes();
                out.extend_from_slice(&[op::JNEI, *r, 0, 0, lo, hi, op::THROW, *r]);
            }
        }
    }
}

impl Program {
    /// The module's offset of what is at `pc` in method `mi` (its code as
    /// inlining rewrote it): an instruction of an inlined body is its
    /// call's.
    pub fn origin(&self, mi: u32, pc: u32) -> u32 {
        let Some(o) = self.origins.get(mi as usize).filter(|o| !o.is_empty()) else {
            return pc;
        };
        let i = o.partition_point(|&(n, _, _)| n as u32 <= pc);
        match i.checked_sub(1).map(|i| o[i]) {
            Some((_, old, true)) => old as u32,
            Some((new, old, false)) => old as u32 + (pc - new as u32),
            None => pc,
        }
    }
}
