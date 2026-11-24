//! Loading: checks a module and lays out its classes.
//!
//! The checks make the interpreter memory-safe without trusting the
//! compiler: every instruction decodes, register operands are inside the
//! frame, branch targets are instruction starts, indices are in range, calls
//! pass the callee's parameter count, and code can't run off its end.
//! Handles are checked on every use (`Heap`), so a primitive in a reference
//! register can only fault, not corrupt. Kind checking (a full verifier) is
//! a later step.

use alloc::vec;
use alloc::vec::Vec;
use ferrite_format::module::{NONE, flags};
use ferrite_format::op::{self, Fmt};
use ferrite_format::{Kind, Module};

use crate::heap::Layout;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoadError {
    Read(ferrite_format::ReadError),
    /// a superclass index out of range or not before its subclass
    BadSuper { class: u32 },
    TooManySlots { class: u32 },
    BadMethod { method: u32 },
    /// the host has no implementation of a native method
    MissingNative { method: u32 },
    BadCode { method: u32, pc: u32 },
    BadEntry,
}

/// A class after layout.
pub struct Class {
    /// slots including the superclass's
    pub slots: u16,
    /// bit per slot: holds a reference
    pub ref_slots: Vec<u8>,
}

/// A loaded module.
pub struct Program {
    pub module: Module,
    pub classes: Vec<Class>,
    /// per method: the host's id of a native one
    pub natives: Vec<u32>,
}

/// Resolves native methods (`Class.Method`) at load time.
pub trait Natives {
    fn resolve(&mut self, class: &str, method: &str) -> Option<u32>;
}

impl Layout for Program {
    fn is_ref_slot(&self, class: u32, slot: usize) -> bool {
        self.classes
            .get(class as usize)
            .and_then(|c| c.ref_slots.get(slot / 8))
            .is_some_and(|b| b & (1 << (slot % 8)) != 0)
    }
}

impl Program {
    pub fn load(module: Module, natives: &mut impl Natives) -> Result<Program, LoadError> {
        let mut classes: Vec<Class> = Vec::with_capacity(module.classes.len());
        for (i, c) in module.classes.iter().enumerate() {
            let (mut slots, mut refs) = if c.super_class == NONE {
                (0usize, Vec::new())
            } else if (c.super_class as usize) < i {
                let s = &classes[c.super_class as usize];
                (s.slots as usize, s.ref_slots.clone())
            } else {
                return Err(LoadError::BadSuper { class: i as u32 });
            };
            for f in &c.fields {
                if refs.len() * 8 <= slots {
                    refs.push(0);
                }
                if f.kind == Kind::Ref {
                    refs[slots / 8] |= 1 << (slots % 8);
                }
                slots += 1;
            }
            if slots > u16::MAX as usize {
                return Err(LoadError::TooManySlots { class: i as u32 });
            }
            classes.push(Class { slots: slots as u16, ref_slots: refs });
        }

        let mut native_ids = vec![0; module.methods.len()];
        for (i, m) in module.methods.iter().enumerate() {
            let mi = i as u32;
            let instance = !m.is(flags::STATIC);
            if m.class as usize >= classes.len()
                || m.params.len() > m.regs as usize
                || m.params.contains(&Kind::Void)
                || (instance && m.params.first() != Some(&Kind::Ref))
                || m.ref_regs.len() != (m.regs as usize).div_ceil(8)
            {
                return Err(LoadError::BadMethod { method: mi });
            }
            if m.is(flags::NATIVE) {
                if !m.code.is_empty() {
                    return Err(LoadError::BadMethod { method: mi });
                }
                let class = module.str(module.classes[m.class as usize].name);
                native_ids[i] = natives
                    .resolve(class, module.str(m.name))
                    .ok_or(LoadError::MissingNative { method: mi })?;
            } else {
                check_code(&module, &classes, mi)?;
            }
        }

        if module.entry != NONE && module.entry as usize >= classes.len() {
            return Err(LoadError::BadEntry);
        }
        Ok(Program { module, classes, natives: native_ids })
    }

    /// Method `name` declared in `class` (not inherited).
    pub fn find_method(&self, class: u32, name: &str) -> Option<u32> {
        let m = &self.module;
        m.methods
            .iter()
            .position(|d| d.class == class && m.str(d.name) == name)
            .map(|i| i as u32)
    }
}

fn check_code(module: &Module, classes: &[Class], mi: u32) -> Result<(), LoadError> {
    let m = &module.methods[mi as usize];
    let code = &m.code;
    let bad = |pc: usize| LoadError::BadCode { method: mi, pc: pc as u32 };
    let regs = m.regs as usize;
    let mut starts = vec![false; code.len() + 1];
    let mut targets: Vec<(usize, usize)> = Vec::new();
    let mut pc = 0;
    let mut last = op::NOP;
    while pc < code.len() {
        let o = code[pc];
        let (fmt, _) = op::info(o).ok_or(bad(pc))?;
        let end = pc + fmt.size();
        if end > code.len() {
            return Err(bad(pc));
        }
        starts[pc] = true;
        let b = &code[pc + 1..end];
        let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]) as usize;
        let reg_ok = |r: u8| (r as usize) < regs;
        let ok = match fmt {
            Fmt::None | Fmt::L => true,
            Fmt::R | Fmt::RI | Fmt::RL => reg_ok(b[0]),
            Fmt::RR | Fmt::RRF => reg_ok(b[0]) && reg_ok(b[1]),
            Fmt::RRR => reg_ok(b[0]) && reg_ok(b[1]) && reg_ok(b[2]),
            Fmt::RC => reg_ok(b[0]) && u16_at(1) < classes.len(),
            Fmt::Call => {
                let callee = module.methods.get(u16_at(0));
                let (first, argc) = (b[2] as usize, b[3] as usize);
                callee.is_some_and(|c| c.params.len() == argc) && first + argc <= regs
            }
        };
        if !ok {
            return Err(bad(pc));
        }
        match fmt {
            Fmt::L => targets.push((pc, u16_at(0))),
            Fmt::RL => targets.push((pc, u16_at(1))),
            _ => {}
        }
        if o == op::RET && m.ret == Kind::Void || o == op::RET_VOID && m.ret != Kind::Void {
            return Err(bad(pc));
        }
        last = o;
        pc = end;
    }
    if !matches!(last, op::RET | op::RET_VOID | op::JMP) {
        return Err(bad(code.len()));
    }
    for (at, t) in targets {
        if starts.get(t) != Some(&true) {
            return Err(bad(at));
        }
    }
    Ok(())
}
