//! Types at run time (docs/generics.md, "Types at run time"): what `x is
//! Bag<View>`, `o is T` and `(T)o` ask, though a reference type argument's
//! body is shared (`Bag<View>` and `Bag<Button>` are one class).
//!
//! A type is a number of the VM's (`Types`: interned, 0 none): a class, an
//! instantiation of a generic class with the types of its arguments, a
//! primitive, an array, a generic method's arguments (a tuple), or a
//! generic method of a generic class's context (both). An object of a
//! generic class (or of a class derived from one) keeps its type in a
//! hidden field the compiler declares (`<type>`), set by `newt`; any other
//! object's type is its class. Code asks for a type by the loader's
//! description of it (`Desc`): type parameters in it are those of a
//! context, a type the code has at hand (`this`'s as an instance of its
//! generic class: `typeof` then `view`; a static method's or a generic
//! method's hidden argument).
//!
//! Nothing here allocates on the heap or faults: a description a context
//! doesn't fit gives 0, which is no object's type.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use ferrite_format::module::{NONE, param_flags};
use ferrite_format::{Kind, PARAM_METHOD};

use crate::builtin;
use crate::heap::Heap;
use crate::link::Program;

/// The name of the field that keeps a generic object's type.
pub const TYPE_FIELD: &str = "<type>";

/// At most this many types (a program that makes more, by a generic class
/// that names itself with ever longer arguments, gets 0 for the rest).
const MAX_TYPES: usize = 1 << 20;

/// A type as the loader keeps it for the code: classes the program's, a
/// generic class by its number (`Program::generic`), type parameters
/// as the module wrote them (`PARAM_METHOD` for a method's own).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Desc {
    Class(u32),
    Inst(u32, Vec<Desc>),
    Param(u8),
    /// a primitive or a string: its kind
    Prim(u8),
    Array(Box<Desc>),
    /// a generic method's type arguments
    Tuple(Vec<Desc>),
}

/// A type at run time.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum RType {
    /// none (number 0)
    None,
    Class(u32),
    /// a generic class and its arguments
    Inst(u32, Vec<u32>),
    Prim(u8),
    Array(u32),
    Tuple(Vec<u32>),
    /// a generic method of a generic class's context: its class's
    /// instantiation, its arguments (a tuple)
    Ctx(u32, u32),
}

/// The types a VM has met.
pub struct Types {
    list: Vec<RType>,
    ids: BTreeMap<RType, u32>,
    /// (description, context): its type; a description's without one by
    /// its number (0: not yet), as `newt` and a test ask for it
    resolved: BTreeMap<(u32, u32), u32>,
    fixed: Vec<u32>,
    /// (type, generic class): the type as an instance of it
    views: BTreeMap<(u32, u32), u32>,
    /// per class: the slot of its type field + 2 (1: none; 0: not yet
    /// looked for), its type (0: not yet)
    slots: Vec<u32>,
    classes: Vec<u32>,
}

impl Default for Types {
    fn default() -> Types {
        Types::new()
    }
}

impl Types {
    pub fn new() -> Types {
        Types {
            list: alloc::vec![RType::None],
            ids: BTreeMap::new(),
            resolved: BTreeMap::new(),
            fixed: Vec::new(),
            views: BTreeMap::new(),
            slots: Vec::new(),
            classes: Vec::new(),
        }
    }

    /// How many it has met.
    pub fn len(&self) -> usize {
        self.list.len() - 1
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn intern(&mut self, t: RType) -> u32 {
        if let Some(&i) = self.ids.get(&t) {
            return i;
        }
        if self.list.len() >= MAX_TYPES {
            return 0;
        }
        let i = self.list.len() as u32;
        self.list.push(t.clone());
        self.ids.insert(t, i);
        i
    }

    fn get(&self, t: u32) -> &RType {
        self.list.get(t as usize).unwrap_or(&RType::None)
    }

    /// Description `d` with the type parameters of context `ctx`.
    pub(crate) fn resolve(&mut self, d: &Desc, ctx: u32) -> u32 {
        match d {
            Desc::Class(c) => self.intern(RType::Class(*c)),
            Desc::Prim(k) => self.intern(RType::Prim(*k)),
            Desc::Param(p) => self.param(ctx, *p),
            Desc::Array(e) => match self.resolve(e, ctx) {
                0 => 0,
                e => self.intern(RType::Array(e)),
            },
            Desc::Inst(g, args) => match self.resolve_all(args, ctx) {
                Some(a) => self.intern(RType::Inst(*g, a)),
                None => 0,
            },
            Desc::Tuple(args) => match self.resolve_all(args, ctx) {
                Some(a) => self.intern(RType::Tuple(a)),
                None => 0,
            },
        }
    }

    fn resolve_all(&mut self, ds: &[Desc], ctx: u32) -> Option<Vec<u32>> {
        let mut out = Vec::with_capacity(ds.len());
        for d in ds {
            match self.resolve(d, ctx) {
                0 => return None,
                t => out.push(t),
            }
        }
        Some(out)
    }

    /// Description number `d` of the program with context `ctx` (kept).
    pub(crate) fn resolve_at(&mut self, p: &Program, d: u32, ctx: u32) -> u32 {
        if ctx == 0 {
            if let Some(&t) = self.fixed.get(d as usize)
                && t != 0
            {
                return t;
            }
        } else if let Some(&t) = self.resolved.get(&(d, ctx)) {
            return t;
        }
        let Some(desc) = p.desc(d) else { return 0 };
        let t = self.resolve(desc, ctx);
        if t != 0 {
            if ctx == 0 {
                if self.fixed.len() <= d as usize {
                    self.fixed.resize(d as usize + 1, 0);
                }
                self.fixed[d as usize] = t;
            } else {
                self.resolved.insert((d, ctx), t);
            }
        }
        t
    }

    /// The type of plain class `c`.
    fn class_type(&mut self, c: u32) -> u32 {
        if let Some(&t) = self.classes.get(c as usize)
            && t != 0
        {
            return t;
        }
        let t = self.intern(RType::Class(c));
        if t != 0 {
            if self.classes.len() <= c as usize {
                self.classes.resize(c as usize + 1, 0);
            }
            self.classes[c as usize] = t;
        }
        t
    }

    /// Type parameter `p` of context `ctx`.
    fn param(&self, ctx: u32, p: u8) -> u32 {
        let class_args = |t: u32| match self.get(t) {
            RType::Inst(_, a) => Some(a.as_slice()),
            _ => None,
        };
        let method_args = |t: u32| match self.get(t) {
            RType::Tuple(a) => Some(a.as_slice()),
            _ => None,
        };
        let (args, i) = match self.get(ctx) {
            RType::Ctx(_, m) if p & PARAM_METHOD != 0 => (method_args(*m), p & !PARAM_METHOD),
            RType::Ctx(c, _) => (class_args(*c), p),
            _ if p & PARAM_METHOD != 0 => (method_args(ctx), p & !PARAM_METHOD),
            _ => (class_args(ctx), p),
        };
        args.and_then(|a| a.get(i as usize)).copied().unwrap_or(0)
    }

    /// The context of a generic method of a generic class.
    pub(crate) fn ctx(&mut self, class: u32, margs: u32) -> u32 {
        if !matches!(self.get(class), RType::Inst(..)) || !matches!(self.get(margs), RType::Tuple(_)) {
            return 0;
        }
        self.intern(RType::Ctx(class, margs))
    }

    /// The slot of class `c`'s type field, if it has one.
    fn slot(&mut self, p: &Program, c: u32) -> Option<u16> {
        let k = c as usize;
        let s = match self.slots.get(k) {
            Some(&s) if s != 0 => s,
            _ => {
                let s = p.find_field(c, TYPE_FIELD).map_or(1, |s| s as u32 + 2);
                if self.slots.len() <= k {
                    self.slots.resize(k + 1, 0);
                }
                self.slots[k] = s;
                s
            }
        };
        (s > 1).then(|| (s - 2) as u16)
    }

    /// The slot of class `c`'s type field (for `newt`).
    pub(crate) fn type_slot(&mut self, p: &Program, c: u32) -> Option<u16> {
        self.slot(p, c)
    }

    /// The type of object `h` (0: null, or not an object).
    pub(crate) fn type_of(&mut self, p: &Program, heap: &Heap, h: u32) -> u32 {
        let Some(c) = heap.class_of(h) else { return 0 };
        match c {
            builtin::STRING => return self.intern(RType::Prim(Kind::Str as u8)),
            builtin::ARRAY_PRIM | builtin::ARRAY_REF | builtin::ARRAY_BYTE => {
                return self.intern(RType::Array(0));
            }
            _ => {}
        }
        if let Some(s) = self.slot(p, c)
            && let Some(t) = heap.get(h, s as usize)
            && t != 0
            && (t as usize) < self.list.len()
        {
            return t;
        }
        self.class_type(c)
    }

    /// Type `t` as an instance of generic class `g` (through its
    /// superclasses and interfaces, their arguments put in), or 0.
    pub(crate) fn view(&mut self, p: &Program, t: u32, g: u32) -> u32 {
        if let Some(&v) = self.views.get(&(t, g)) {
            return v;
        }
        let v = self.view_uncached(p, t, g, 0);
        self.views.insert((t, g), v);
        v
    }

    /// Type `t`'s direct superclass and interfaces, as types.
    fn parents(&mut self, p: &Program, t: u32) -> Vec<u32> {
        match self.get(t).clone() {
            RType::Inst(g2, _) => {
                let ds = p.generic_parents(g2);
                ds.iter().map(|d| self.resolve(d, t)).collect()
            }
            RType::Class(c) => match p.class_parents(c) {
                Some(ds) => {
                    let ds = ds.clone();
                    ds.iter().map(|d| self.resolve(d, 0)).collect()
                }
                None => {
                    let Some(cls) = p.classes.get(c as usize) else { return Vec::new() };
                    let mut ps: Vec<u32> = cls.interfaces.iter().filter(|&&i| i != c).copied().collect();
                    if cls.super_class != NONE {
                        ps.push(cls.super_class);
                    }
                    ps.into_iter().map(|x| self.intern(RType::Class(x))).collect()
                }
            },
            _ => Vec::new(),
        }
    }

    fn view_uncached(&mut self, p: &Program, t: u32, g: u32, depth: u32) -> u32 {
        // (a class's parents are earlier classes: no cycles; the depth
        // only bounds a damaged program)
        if depth > 64 {
            return 0;
        }
        if matches!(self.get(t), RType::Inst(g2, _) if *g2 == g) {
            return t;
        }
        let parents = self.parents(p, t);
        for pt in parents {
            if pt == 0 || pt == t {
                continue;
            }
            let v = self.view_uncached(p, pt, g, depth + 1);
            if v != 0 {
                return v;
            }
        }
        0
    }

    /// Is object `h` of type `t`? (null is of none)
    pub(crate) fn is(&mut self, p: &Program, heap: &Heap, h: u32, t: u32) -> bool {
        let Some(c) = heap.class_of(h) else { return false };
        match *self.get(t) {
            RType::Class(x) => p.is_instance(c, x),
            RType::Inst(g, _) => {
                let ot = self.type_of(p, heap, h);
                let v = self.view(p, ot, g);
                v == t || v != 0 && self.variant(p, v, t, 0)
            }
            RType::Prim(k) => k == Kind::Str as u8 && c == builtin::STRING,
            // (an array's element type isn't kept: any array)
            RType::Array(_) => matches!(c, builtin::ARRAY_PRIM | builtin::ARRAY_REF | builtin::ARRAY_BYTE),
            _ => false,
        }
    }

    /// Instantiations `from` and `to` of one generic class: is a `from` a
    /// `to` by its parameters' variance (an `out` one's argument a
    /// reference subtype, an `in` one's a supertype; the others the
    /// same)?
    fn variant(&mut self, p: &Program, from: u32, to: u32, depth: u32) -> bool {
        let (RType::Inst(g, a), RType::Inst(g2, b)) = (self.get(from).clone(), self.get(to).clone()) else {
            return false;
        };
        if g != g2 || a.len() != b.len() || depth > 16 {
            return false;
        }
        let flags = p.generic(g).params.clone();
        a.iter().zip(&b).enumerate().all(|(k, (&x, &y))| {
            let f = flags.get(k).copied().unwrap_or(0);
            x == y
                || f & param_flags::OUT != 0 && self.subtype(p, x, y, depth + 1)
                || f & param_flags::IN != 0 && self.subtype(p, y, x, depth + 1)
        })
    }

    /// Is a value of reference type `a` one of reference type `b`
    /// (`variant`'s question of an argument)?
    fn subtype(&mut self, p: &Program, a: u32, b: u32, depth: u32) -> bool {
        if a == b {
            return true;
        }
        if depth > 16 || !self.is_ref(a) || !self.is_ref(b) {
            return false;
        }
        match self.get(b).clone() {
            RType::Inst(g, _) => {
                let v = self.view(p, a, g);
                v != 0 && (v == b || self.variant(p, v, b, depth))
            }
            RType::Class(x) => self.reaches(p, a, x, depth),
            _ => false,
        }
    }

    /// Does type `t` (a class, an instantiation) have class `x` among
    /// its superclasses and interfaces?
    fn reaches(&mut self, p: &Program, t: u32, x: u32, depth: u32) -> bool {
        if depth > 64 {
            return false;
        }
        if let RType::Class(c) = *self.get(t) {
            return p.is_instance(c, x);
        }
        let parents = self.parents(p, t);
        parents.into_iter().any(|pt| pt != 0 && pt != t && self.reaches(p, pt, x, depth + 1))
    }

    /// Is `t` a reference type (null converts to it)?
    pub(crate) fn is_ref(&self, t: u32) -> bool {
        match self.get(t) {
            RType::Class(_) | RType::Inst(..) | RType::Array(_) => true,
            RType::Prim(k) => *k == Kind::Str as u8,
            _ => false,
        }
    }
}
