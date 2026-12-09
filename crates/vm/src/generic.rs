//! Generics at load (docs/generics.md): a generic class or method is kept
//! as its module had it (a template) with that module's names as far as
//! they resolve without the type arguments (`Syms`); a class or method is
//! made of it for each shape of its arguments a module asks for (one body
//! for every reference type, one per primitive), its placeholders written
//! for the shapes and its parameters' registers marked as references where
//! they hold handles. From there on it is a class or method like any
//! other: the interpreter, `tc`, the inliner and the compiled code see no
//! generics.

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use ferrite_format::module::{NONE, class_flags, flags};
use ferrite_format::op::{self, Fmt};
use ferrite_format::{Kind, MethodDef, PARAM_METHOD, Shape, TypeList, TypeRef, param_flags};

use crate::link::{Class, LoadError, Method, Native, Program};
use crate::types::Desc;

/// A type argument as a module wrote it: a shape, or a parameter of the
/// body it is in (`PARAM_METHOD` for the method's own).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Arg {
    Shape(Shape),
    Param(u8),
}

impl Arg {
    /// A type argument (`void` none).
    pub(crate) fn of(t: TypeRef) -> Option<Arg> {
        if t.kind == Kind::Param && t.dims == 0 {
            return u8::try_from(t.class).ok().map(Arg::Param);
        }
        Shape::of(t).map(Arg::Shape)
    }
}

/// A module's class operand.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Sym {
    /// a class of the program
    Class(u32),
    /// the module's own class `i`: its program index once laid out
    /// (`Syms::own_classes`)
    Own(u32),
    /// a generic class itself: only an instantiation's
    Generic(u32),
    /// a generic class and its arguments: their shapes, their types as
    /// the module wrote them (`Desc`s are made of them)
    Inst(u32, Vec<Arg>, Vec<TypeRef>),
}

/// A module's method operand.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MSym {
    Method(u32),
    /// own method `i` (`Syms::own_methods`)
    Own(u32),
    /// a template: only a method instantiation's (a generic method of a
    /// plain class), or nothing (a generic class's member)
    Template(u32),
    /// a method of an instantiated class, by name: its local class
    Member(u32, String),
    /// a generic method (a local method: `Template` or `Member`) and its
    /// arguments
    Inst(u32, Vec<Arg>),
}

/// A module's field operand.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FSym {
    Slot(u16),
    /// a field of an instantiated class, by name: its local class
    Member(u32, String),
}

/// A module's names, as its code resolves them.
#[derive(Clone, Default)]
pub(crate) struct Syms {
    pub strings: Vec<String>,
    pub classes: Vec<Sym>,
    pub methods: Vec<MSym>,
    pub fields: Vec<FSym>,
    /// own classes' program indices (NONE: a generic one, or not laid out
    /// yet)
    pub own_classes: Vec<u32>,
    /// own methods' (NONE: a template)
    pub own_methods: Vec<u32>,
    /// the types its code asks for at run time (`type`, `newt`)
    pub types: Vec<TypeList>,
}

/// A generic class.
#[derive(Clone)]
pub(crate) struct Generic {
    pub name: String,
    pub package: u16,
    pub flags: u8,
    /// its type parameters' flags (`param_flags`)
    pub params: Vec<u8>,
    /// its module's `Syms`
    pub syms: u32,
    /// local class or NONE
    pub sup: u32,
    pub interfaces: Vec<u32>,
    /// its fields: name, type (local)
    pub fields: Vec<(String, TypeRef)>,
    /// its methods' templates
    pub methods: Vec<u32>,
    /// its generic methods' templates, by name
    pub generic_methods: Vec<(String, u32)>,
}

/// A method of a generic class, or a generic method: its definition as
/// its module had it (local operands).
#[derive(Clone)]
pub(crate) struct Template {
    pub syms: u32,
    pub name: String,
    pub def: MethodDef,
    /// a generic method's type parameters' flags
    pub params: Vec<u8>,
    /// a generic method of a plain class: the class's own index in its
    /// module (NONE: of a generic class)
    pub owner: u32,
}

/// A body to make: a method made of a template for these shapes.
#[derive(Clone)]
pub(crate) struct Body {
    pub method: u32,
    pub template: u32,
    pub ctx: Ctx,
}

/// The shapes a body is made for: its class's arguments, its own.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Ctx {
    pub class: Vec<Shape>,
    pub method: Vec<Shape>,
}

impl Ctx {
    /// The shape of parameter `p`.
    pub(crate) fn param(&self, p: u8) -> Option<Shape> {
        if p & PARAM_METHOD != 0 {
            self.method.get((p & !PARAM_METHOD) as usize).copied()
        } else {
            self.class.get(p as usize).copied()
        }
    }

    fn arg(&self, a: Arg) -> Option<Shape> {
        match a {
            Arg::Shape(s) => Some(s),
            Arg::Param(p) => self.param(p),
        }
    }

    /// Type `t` of a template (local) as its instantiation has it: a
    /// parameter's shape's kind, a reference's class gone (erased).
    fn subst(&self, t: TypeRef) -> Option<TypeRef> {
        let kind = match t.kind {
            Kind::Param => self.param(u8::try_from(t.class).ok()?)?.kind(),
            k => k,
        };
        Some(TypeRef {
            kind,
            class: NONE,
            dims: t.dims,
        })
    }
}

/// The generics of a program (or of its base: the program's go on from
/// its base's indices).
#[derive(Clone, Default)]
pub(crate) struct Generics {
    pub syms: Vec<Syms>,
    pub classes: Vec<Generic>,
    pub templates: Vec<Template>,
    /// generic classes by full name
    pub names: BTreeMap<String, u32>,
    /// (generic class, shapes): the class made
    pub insts: BTreeMap<(u32, Vec<Shape>), u32>,
    /// a class made: of what
    pub inst_of: BTreeMap<u32, (u32, Vec<Shape>)>,
    /// (class, name): a generic method's template
    pub owned: BTreeMap<(u32, String), u32>,
    /// (template, class, shapes): the method made
    pub minsts: BTreeMap<(u32, u32, Vec<Shape>), u32>,
    /// (syms, string): the literal
    pub lits: BTreeMap<(u32, u32), u32>,
    /// bodies still to make (empty between loads)
    pub pending: Vec<Body>,
    /// instantiations being laid out (a class that is its own superclass)
    pub making: Vec<(u32, Vec<Shape>)>,
    /// the types code asks for (`type`'s operand), and their numbers
    pub descs: Vec<Desc>,
    pub desc_ids: BTreeMap<Desc, u32>,
    /// `newt`'s operands: the class, the type's description
    pub newts: Vec<(u32, u32)>,
    /// a plain class whose superclass or interfaces are instantiations:
    /// its direct ones, as types
    pub parents: BTreeMap<u32, Vec<Desc>>,
}

/// How many of each a program has: rolled back to on a failed load.
#[derive(Clone, Copy)]
pub(crate) struct Mark {
    syms: usize,
    classes: usize,
    templates: usize,
    descs: usize,
    newts: usize,
}

impl Generics {
    pub(crate) fn mark(&self) -> Mark {
        Mark {
            syms: self.syms.len(),
            classes: self.classes.len(),
            templates: self.templates.len(),
            descs: self.descs.len(),
            newts: self.newts.len(),
        }
    }

    /// Back to `mark` (and to the program's first `nc` classes, `nm`
    /// methods, `nl` literals).
    pub(crate) fn roll_back(&mut self, mark: Mark, base: (u32, u32, u32), nc: u32, nm: u32, nl: u32) {
        self.syms.truncate(mark.syms);
        self.classes.truncate(mark.classes);
        self.templates.truncate(mark.templates);
        let (gids, tids) = (base.0 + mark.classes as u32, base.1 + mark.templates as u32);
        self.names.retain(|_, &mut g| g < gids);
        self.insts.retain(|_, &mut c| c < nc);
        self.inst_of.retain(|&c, _| c < nc);
        self.owned.retain(|&(c, _), &mut t| c < nc && t < tids);
        self.minsts.retain(|_, &mut m| m < nm);
        self.lits.retain(|_, &mut l| l < nl);
        self.pending.clear();
        self.making.clear();
        self.descs.truncate(mark.descs);
        let descs = self.descs.len() as u32;
        self.desc_ids.retain(|_, &mut d| d < base.2 + descs);
        self.newts.truncate(mark.newts);
        self.parents.retain(|&c, _| c < nc);
    }
}

/// `List<int>`'s name (a generic class's name, `List`1`, without its
/// arity).
fn inst_name(name: &str, shapes: &[Shape]) -> String {
    let name = match name.rfind('`') {
        Some(i) if name[i + 1..].bytes().all(|b| b.is_ascii_digit()) => &name[..i],
        _ => name,
    };
    let mut s = String::from(name);
    s.push('<');
    for (i, sh) in shapes.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(sh.name());
    }
    s.push('>');
    s
}

fn bad(what: &str) -> LoadError {
    LoadError::BadGeneric(what.to_string())
}

impl Program {
    /// The base's counts: (syms, generic classes, templates).
    fn gen_base(&self) -> (u32, u32, u32) {
        self.base.as_ref().map_or((0, 0, 0), |b| {
            (b.generics.syms.len() as u32, b.generics.classes.len() as u32, b.generics.templates.len() as u32)
        })
    }

    /// The base's generic classes, templates, descriptions.
    pub(crate) fn gen_base_ids(&self) -> (u32, u32, u32) {
        let (_, g, t) = self.gen_base();
        (g, t, self.base_descs().0)
    }

    /// The base's descriptions and `newt`s.
    fn base_descs(&self) -> (u32, u32) {
        self.base
            .as_ref()
            .map_or((0, 0), |b| (b.generics.descs.len() as u32, b.generics.newts.len() as u32))
    }

    /// Description `d` (`type`'s operand).
    pub(crate) fn desc(&self, d: u32) -> Option<&Desc> {
        let n = self.base_descs().0;
        match &self.base {
            Some(b) if d < n => b.generics.descs.get(d as usize),
            _ => self.generics.descs.get((d - n) as usize),
        }
    }

    /// How many descriptions (`type`'s operands) there are.
    pub(crate) fn descs_len(&self) -> u32 {
        self.base_descs().0 + self.generics.descs.len() as u32
    }

    /// `newt` `i`: the class, the description.
    pub(crate) fn newt(&self, i: u32) -> Option<(u32, u32)> {
        let n = self.base_descs().1;
        match &self.base {
            Some(b) if i < n => b.generics.newts.get(i as usize).copied(),
            _ => self.generics.newts.get((i - n) as usize).copied(),
        }
    }

    pub(crate) fn newts_len(&self) -> u32 {
        self.base_descs().1 + self.generics.newts.len() as u32
    }

    /// How many generic classes there are.
    pub(crate) fn generics_len(&self) -> u32 {
        self.next_generic()
    }

    /// Plain class `c`'s direct superclass and interfaces as types, when
    /// one is an instantiation.
    pub(crate) fn class_parents(&self, c: u32) -> Option<&Vec<Desc>> {
        self.generics
            .parents
            .get(&c)
            .or_else(|| self.base.as_ref()?.generics.parents.get(&c))
    }

    /// Generic class `g`'s direct superclass and interfaces as types (its
    /// parameters its own).
    pub(crate) fn generic_parents(&self, g: u32) -> Vec<Desc> {
        let gd = self.generic(g);
        let locals = (gd.sup != NONE).then_some(gd.sup).into_iter().chain(gd.interfaces.iter().copied());
        locals
            .filter_map(|l| self.desc_of(gd.syms, TypeRef::class(l)))
            .collect()
    }

    /// Type `t` of `Syms` `k` as a description (None: not a type; a class
    /// not laid out yet).
    pub(crate) fn desc_of(&self, k: u32, t: TypeRef) -> Option<Desc> {
        if t.dims > 0 {
            let e = self.desc_of(k, TypeRef { dims: t.dims - 1, ..t })?;
            return Some(Desc::Array(alloc::boxed::Box::new(e)));
        }
        Some(match t.kind {
            Kind::Void => return None,
            Kind::Param => Desc::Param(u8::try_from(t.class).ok()?),
            Kind::Ref => match self.syms(k).classes.get(t.class as usize)? {
                Sym::Class(c) => Desc::Class(*c),
                Sym::Own(i) => match *self.syms(k).own_classes.get(*i as usize)? {
                    NONE => return None,
                    c => Desc::Class(c),
                },
                Sym::Inst(g, _, args) => {
                    let args: Option<Vec<Desc>> = args.iter().map(|&a| self.desc_of(k, a)).collect();
                    Desc::Inst(*g, args?)
                }
                Sym::Generic(_) => return None,
            },
            k => Desc::Prim(k as u8),
        })
    }

    /// Type list `t` of `Syms` `k` as a description.
    fn list_desc(&self, k: u32, t: &TypeList) -> Option<Desc> {
        let items: Option<Vec<Desc>> = t.items.iter().map(|&x| self.desc_of(k, x)).collect();
        let mut items = items?;
        match (t.tuple, items.len()) {
            (true, _) => Some(Desc::Tuple(items)),
            (false, 1) => items.pop(),
            _ => None,
        }
    }

    /// Description `d`'s number (one each).
    fn intern_desc(&mut self, d: Desc) -> u32 {
        if let Some(&i) = self
            .generics
            .desc_ids
            .get(&d)
            .or_else(|| self.base.as_ref()?.generics.desc_ids.get(&d))
        {
            return i;
        }
        let i = self.descs_len();
        self.generics.descs.push(d.clone());
        self.generics.desc_ids.insert(d, i);
        i
    }

    pub(crate) fn syms(&self, k: u32) -> &Syms {
        let n = self.gen_base().0;
        match &self.base {
            Some(b) if k < n => &b.generics.syms[k as usize],
            _ => &self.generics.syms[(k - n) as usize],
        }
    }

    pub(crate) fn syms_mut(&mut self, k: u32) -> &mut Syms {
        let n = self.gen_base().0;
        &mut self.generics.syms[(k - n) as usize]
    }

    /// The index the next module's `Syms` gets.
    pub(crate) fn next_syms(&self) -> u32 {
        self.gen_base().0 + self.generics.syms.len() as u32
    }

    pub(crate) fn next_generic(&self) -> u32 {
        self.gen_base().1 + self.generics.classes.len() as u32
    }

    pub(crate) fn next_template(&self) -> u32 {
        self.gen_base().2 + self.generics.templates.len() as u32
    }

    pub(crate) fn generic(&self, g: u32) -> &Generic {
        let n = self.gen_base().1;
        match &self.base {
            Some(b) if g < n => &b.generics.classes[g as usize],
            _ => &self.generics.classes[(g - n) as usize],
        }
    }

    pub(crate) fn generic_mut(&mut self, g: u32) -> &mut Generic {
        let n = self.gen_base().1;
        &mut self.generics.classes[(g - n) as usize]
    }

    pub(crate) fn template(&self, t: u32) -> &Template {
        let n = self.gen_base().2;
        match &self.base {
            Some(b) if t < n => &b.generics.templates[t as usize],
            _ => &self.generics.templates[(t - n) as usize],
        }
    }

    /// Generic class `name`.
    pub fn generic_named(&self, name: &str) -> Option<u32> {
        self.generics
            .names
            .get(name)
            .or_else(|| self.base.as_ref()?.generics.names.get(name))
            .copied()
    }

    /// The class made of generic class `g` for `shapes`, if it is.
    fn inst(&self, g: u32, shapes: &[Shape]) -> Option<u32> {
        let key = (g, shapes.to_vec());
        self.generics
            .insts
            .get(&key)
            .or_else(|| self.base.as_ref()?.generics.insts.get(&key))
            .copied()
    }

    /// What class `c` was made of: its generic class and shapes.
    pub fn inst_of(&self, c: u32) -> Option<(u32, &[Shape])> {
        self.generics
            .inst_of
            .get(&c)
            .or_else(|| self.base.as_ref()?.generics.inst_of.get(&c))
            .map(|(g, s)| (*g, s.as_slice()))
    }

    /// Generic method `name` of class `c`: its template.
    pub(crate) fn owned(&self, c: u32, name: &str) -> Option<u32> {
        let key = (c, name.to_string());
        self.generics
            .owned
            .get(&key)
            .or_else(|| self.base.as_ref()?.generics.owned.get(&key))
            .copied()
    }

    fn minst(&self, t: u32, c: u32, shapes: &[Shape]) -> Option<u32> {
        let key = (t, c, shapes.to_vec());
        self.generics
            .minsts
            .get(&key)
            .or_else(|| self.base.as_ref()?.generics.minsts.get(&key))
            .copied()
    }

    /// A method's source file, string `s` of `Syms` `k` (`NONE`: none), as a literal.
    pub(crate) fn source_of(&mut self, k: u32, s: u32) -> Option<u32> {
        if s == NONE { Some(NONE) } else { self.literal_of(k, s) }
    }

    /// String `s` of `Syms` `k` as a literal.
    fn literal_of(&mut self, k: u32, s: u32) -> Option<u32> {
        let key = (k, s);
        if let Some(&l) = self.generics.lits.get(&key).or_else(|| self.base.as_ref()?.generics.lits.get(&key)) {
            return Some(l);
        }
        let text = self.syms(k).strings.get(s as usize)?.as_bytes().to_vec();
        let l = self.literals.len() as u32;
        self.literals.push(text);
        self.generics.lits.insert(key, l);
        Some(l)
    }

    /// A class: laid out after `super_class`, an instance of `ifaces` (and
    /// what they extend), its fields (name, holds a reference) after the
    /// superclass's. `iface_err`: a class that isn't an interface where
    /// one is, an interface with a superclass or fields.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn add_class(
        &mut self,
        name: String,
        super_class: u32,
        ifaces: &[u32],
        fields: &[(String, bool)],
        flags: u8,
        package: u16,
        iface_err: LoadError,
        too_many: LoadError,
    ) -> Result<u32, LoadError> {
        let id = self.classes.len() as u32;
        let is_iface = flags & class_flags::INTERFACE != 0;
        if self
            .classes
            .get(super_class as usize)
            .is_some_and(|s| s.is(class_flags::INTERFACE))
            || is_iface && (super_class != NONE || !fields.is_empty())
        {
            return Err(iface_err);
        }
        let mut interfaces: Vec<u32> = match self.classes.get(super_class as usize) {
            Some(s) => s.interfaces.clone(),
            None => Vec::new(),
        };
        for &gi in ifaces {
            let iface = &self.classes[gi as usize];
            if !iface.is(class_flags::INTERFACE) {
                return Err(iface_err);
            }
            interfaces.extend_from_slice(&iface.interfaces);
        }
        if is_iface {
            interfaces.push(id);
        }
        interfaces.sort_unstable();
        interfaces.dedup();
        let (mut slots, mut refs) = match self.classes.get(super_class as usize) {
            Some(s) => (s.slots as usize, s.ref_slots.clone()),
            None => (0, Vec::new()),
        };
        let mut own = Vec::new();
        for (fname, is_ref) in fields {
            if refs.len() * 8 <= slots {
                refs.push(0);
            }
            if *is_ref {
                refs[slots / 8] |= 1 << (slots % 8);
            }
            own.push((fname.clone(), slots as u16));
            slots += 1;
        }
        if slots > u16::MAX as usize {
            return Err(too_many);
        }
        self.classes.push(Class {
            name,
            super_class,
            slots: slots as u16,
            ref_slots: refs,
            fields: own,
            methods: Vec::new(),
            flags,
            package,
            interfaces,
            vtable: Vec::new(),
            itable: Vec::new(),
        });
        Ok(id)
    }

    /// Local class `local` of `Syms` `k`, for a body made for `ctx`: its
    /// class (an instantiation made if it isn't).
    pub(crate) fn resolve_class(&mut self, k: u32, local: u32, ctx: &Ctx) -> Result<u32, LoadError> {
        let sym = self.syms(k).classes.get(local as usize).cloned();
        match sym {
            Some(Sym::Class(c)) => Ok(c),
            Some(Sym::Own(i)) => match self.syms(k).own_classes.get(i as usize) {
                Some(&c) if c != NONE => Ok(c),
                _ => Err(bad("an own class not laid out yet")),
            },
            Some(Sym::Inst(g, args, _)) => {
                let shapes: Option<Vec<Shape>> = args.iter().map(|&a| ctx.arg(a)).collect();
                let shapes = shapes.ok_or_else(|| bad("a type argument out of range"))?;
                self.instantiate(g, shapes)
            }
            Some(Sym::Generic(g)) => Err(bad(&alloc::format!(
                "{} without its type arguments",
                self.generic(g).name
            ))),
            None => Err(bad("a class out of range")),
        }
    }

    /// Generic class `g` for `shapes`: the class made of it (once).
    pub(crate) fn instantiate(&mut self, g: u32, shapes: Vec<Shape>) -> Result<u32, LoadError> {
        if let Some(c) = self.inst(g, &shapes) {
            return Ok(c);
        }
        let gd = self.generic(g).clone();
        let name = inst_name(&gd.name, &shapes);
        let fits = |(f, s): (&u8, &Shape)| f & param_flags::CLASS == 0 || s.is_ref();
        if gd.params.len() != shapes.len() || !gd.params.iter().zip(&shapes).all(fits) {
            return Err(bad(&name));
        }
        let key = (g, shapes.clone());
        if self.generics.making.contains(&key) {
            return Err(bad(&name));
        }
        self.generics.making.push(key.clone());
        let made = self.lay_out(&gd, &name, &shapes);
        self.generics.making.retain(|x| *x != key);
        let c = made?;
        self.generics.insts.insert(key.clone(), c);
        self.generics.inst_of.insert(c, (g, shapes.clone()));
        for (n, t) in &gd.generic_methods {
            self.generics.owned.insert((c, n.clone()), *t);
        }
        // its methods: signatures now, bodies once the module's names are
        // all known (`make_bodies`)
        let ctx = Ctx {
            class: shapes,
            method: Vec::new(),
        };
        for &t in &gd.methods {
            let m = self.signature(t, c, &ctx, None)?;
            let name = self.methods[m as usize].name.clone();
            self.classes[c as usize].methods.push((name, m));
        }
        Ok(c)
    }

    /// Generic class `gd`'s class for `shapes`: its superclass,
    /// interfaces and fields.
    fn lay_out(&mut self, gd: &Generic, name: &str, shapes: &[Shape]) -> Result<u32, LoadError> {
        let ctx = Ctx {
            class: shapes.to_vec(),
            method: Vec::new(),
        };
        let sup = if gd.sup == NONE {
            NONE
        } else {
            self.resolve_class(gd.syms, gd.sup, &ctx)?
        };
        let mut ifaces = Vec::new();
        for &i in &gd.interfaces {
            ifaces.push(self.resolve_class(gd.syms, i, &ctx)?);
        }
        let mut fields = Vec::new();
        for (n, t) in &gd.fields {
            let t = ctx.subst(*t).filter(|t| t.kind != Kind::Void).ok_or_else(|| bad(name))?;
            fields.push((n.clone(), t.is_ref()));
        }
        self.add_class(
            name.to_string(),
            sup,
            &ifaces,
            &fields,
            gd.flags,
            gd.package,
            bad(name),
            bad(name),
        )
    }

    /// A method of class `c` made of template `t` for `ctx`: its signature
    /// (its body to make, unless it has none). `name`: a generic method's
    /// (`Max<int>`), else the template's.
    fn signature(&mut self, t: u32, c: u32, ctx: &Ctx, name: Option<String>) -> Result<u32, LoadError> {
        let tm = self.template(t);
        let d = &tm.def;
        let name = name.unwrap_or_else(|| tm.name.clone());
        let ret = ctx.subst(d.ret);
        let params: Option<Vec<TypeRef>> = d.params.iter().map(|&p| ctx.subst(p)).collect();
        let (Some(ret), Some(params)) = (ret, params) else {
            return Err(bad(&name));
        };
        let def = MethodDef {
            class: c,
            ret,
            params,
            info: Vec::new(),
            code: Vec::new(),
            handlers: Vec::new(),
            type_params: Vec::new(),
            param_regs: Vec::new(),
            ..d.clone()
        };
        let abstract_ = d.is(flags::ABSTRACT);
        let m = self.methods.len() as u32;
        self.methods.push(Method {
            def,
            name,
            native: Native::default(),
            vslot: NONE,
            origins: Vec::new(),
        });
        if !abstract_ {
            self.generics.pending.push(Body {
                method: m,
                template: t,
                ctx: ctx.clone(),
            });
        }
        Ok(m)
    }

    /// Local method `local` of `Syms` `k` for a body made for `ctx`.
    pub(crate) fn resolve_method(&mut self, k: u32, local: u32, ctx: &Ctx) -> Result<u32, LoadError> {
        let sym = self.syms(k).methods.get(local as usize).cloned();
        match sym {
            Some(MSym::Method(m)) => Ok(m),
            Some(MSym::Own(i)) => match self.syms(k).own_methods.get(i as usize) {
                Some(&m) if m != NONE => Ok(m),
                _ => Err(LoadError::BadMethod { method: NONE }),
            },
            Some(MSym::Member(cl, name)) => {
                let c = self.resolve_class(k, cl, ctx)?;
                self.find_method(c, &name).ok_or_else(|| {
                    LoadError::MissingMethod(alloc::format!("{}.{name}", self.classes[c as usize].name))
                })
            }
            Some(MSym::Inst(ml, args)) => {
                let shapes: Option<Vec<Shape>> = args.iter().map(|&a| ctx.arg(a)).collect();
                let shapes = shapes.ok_or_else(|| bad("a type argument out of range"))?;
                let (t, c) = match self.syms(k).methods.get(ml as usize).cloned() {
                    Some(MSym::Template(t)) if self.template(t).owner != NONE => {
                        let tm = self.template(t);
                        let c = self.syms(tm.syms).own_classes[tm.owner as usize];
                        (t, c)
                    }
                    Some(MSym::Member(cl, name)) => {
                        let c = self.resolve_class(k, cl, ctx)?;
                        let t = self.owned(c, &name).ok_or_else(|| {
                            LoadError::MissingMethod(alloc::format!("{}.{name}", self.classes[c as usize].name))
                        })?;
                        (t, c)
                    }
                    _ => return Err(bad("a method instantiation of no generic method")),
                };
                self.instantiate_method(t, c, shapes)
            }
            Some(MSym::Template(t)) => Err(bad(&alloc::format!(
                "{} without its type arguments",
                self.template(t).name
            ))),
            None => Err(LoadError::BadMethod { method: NONE }),
        }
    }

    /// Generic method template `t` of class `c` for `shapes`: the method
    /// made of it (once).
    pub(crate) fn instantiate_method(&mut self, t: u32, c: u32, shapes: Vec<Shape>) -> Result<u32, LoadError> {
        if let Some(m) = self.minst(t, c, &shapes) {
            return Ok(m);
        }
        let tm = self.template(t);
        let name = inst_name(&tm.name, &shapes);
        let fits = |(f, s): (&u8, &Shape)| f & param_flags::CLASS == 0 || s.is_ref();
        if tm.params.len() != shapes.len() || !tm.params.iter().zip(&shapes).all(fits) {
            return Err(bad(&name));
        }
        let ctx = Ctx {
            class: self.inst_of(c).map(|(_, s)| s.to_vec()).unwrap_or_default(),
            method: shapes.clone(),
        };
        let m = self.signature(t, c, &ctx, Some(name))?;
        if self.methods[m as usize].is(flags::VIRTUAL) || self.classes[c as usize].is(class_flags::INTERFACE) {
            // dispatched through the receiver's itable (`dispatch_generic`)
            self.methods[m as usize].vslot = crate::link::GENERIC_SLOT;
        }
        self.generics.minsts.insert((t, c, shapes), m);
        Ok(m)
    }

    /// Local field `local` of `Syms` `k` for `ctx`: its slot.
    fn resolve_field(&mut self, k: u32, local: u32, ctx: &Ctx) -> Result<u16, LoadError> {
        match self.syms(k).fields.get(local as usize).cloned() {
            Some(FSym::Slot(s)) => Ok(s),
            Some(FSym::Member(cl, name)) => {
                let c = self.resolve_class(k, cl, ctx)?;
                self.find_field(c, &name).ok_or_else(|| {
                    LoadError::MissingField(alloc::format!("{}.{name}", self.classes[c as usize].name))
                })
            }
            None => Err(LoadError::BadMethod { method: NONE }),
        }
    }

    /// Method `mi`'s code (`Syms` `k`'s operands) to the program's: classes,
    /// methods, slots, literals, for `ctx`; the placeholders by the shapes of
    /// `params` (per register, its parameter's; none outside a generic
    /// body). A bad operand: `BadCode` at its pc; a name not found, its
    /// error.
    pub(crate) fn relocate(
        &mut self,
        mi: u32,
        k: u32,
        code: &mut [u8],
        ctx: &Ctx,
        params: &[Option<Shape>],
    ) -> Result<(), LoadError> {
        let mut pc = 0;
        while pc < code.len() {
            let bad_code = LoadError::BadCode {
                method: mi,
                pc: pc as u32,
            };
            let o = code[pc];
            let (fmt, _) = op::info(o).ok_or(bad_code.clone())?;
            let size = op::len(code, pc).ok_or(bad_code.clone())?;
            if pc + size > code.len() {
                return Err(bad_code);
            }
            let local = |code: &[u8], i: usize| u16::from_le_bytes([code[i], code[i + 1]]) as u32;
            let patch = |code: &mut [u8], i: usize, v: u32| -> Result<(), LoadError> {
                let v = u16::try_from(v).map_err(|_| bad_code.clone())?;
                code[i..i + 2].copy_from_slice(&v.to_le_bytes());
                Ok(())
            };
            let shape_of_reg = |r: u8| params.get(r as usize).copied().flatten();
            match fmt {
                _ if op::is_placeholder(o) => {
                    let (c, imm) = match o {
                        op::NEWARR_P | op::HASH_P => (None, Some(ctx.param(code[pc + 3]))),
                        op::EQ_P => (Some(shape_of_reg(code[pc + 2])), None),
                        _ => (Some(shape_of_reg(code[pc + 1])), None),
                    };
                    let s = c.or(imm).flatten().ok_or(bad_code.clone())?;
                    let (to, k) = match o {
                        op::NEWARR_P => (
                            op::NEWARR,
                            Some(match s {
                                Shape::Ref | Shape::Str => 1,
                                Shape::Byte => 2,
                                _ => 0,
                            }),
                        ),
                        op::HASH_P => (
                            op::HASH,
                            Some(match s {
                                Shape::Float => op::hash::FLOAT,
                                Shape::Str => op::hash::STR,
                                Shape::Ref => op::hash::HANDLE,
                                _ => op::hash::WORD,
                            }),
                        ),
                        op::AGET_P => (if s == Shape::Byte { op::BGET } else { op::AGET }, None),
                        op::APUT_P => (if s == Shape::Byte { op::BPUT } else { op::APUT }, None),
                        _ => (
                            match s {
                                Shape::Str => op::SEQ,
                                Shape::Float => op::FEQ,
                                _ => op::EQ,
                            },
                            None,
                        ),
                    };
                    code[pc] = to;
                    if let Some(k) = k {
                        code[pc + 3] = k;
                    }
                }
                Fmt::RC | Fmt::RRC => {
                    let at = pc + if fmt == Fmt::RC { 2 } else { 3 };
                    let c = self.resolve_class(k, local(code, at), ctx)?;
                    patch(code, at, c)?;
                }
                Fmt::Call => {
                    let m = self.resolve_method(k, local(code, pc + 1), ctx)?;
                    patch(code, pc + 1, m)?;
                    // a generic virtual method's: through the itable
                    if o == op::CALL_VIRT && self.methods[m as usize].vslot == crate::link::GENERIC_SLOT {
                        code[pc] = op::CALL_IFACE;
                    }
                }
                Fmt::RRF => {
                    let s = self.resolve_field(k, local(code, pc + 3), ctx)?;
                    patch(code, pc + 3, s as u32)?;
                }
                Fmt::RS => {
                    let l = self.literal_of(k, local(code, pc + 2)).ok_or(bad_code.clone())?;
                    patch(code, pc + 2, l)?;
                }
                Fmt::RRT => {
                    let l = local(code, pc + 3);
                    let v = match o {
                        op::VIEW => match self.syms(k).classes.get(l as usize) {
                            Some(Sym::Generic(g)) => *g,
                            _ => return Err(bad_code),
                        },
                        _ => {
                            let t = self.syms(k).types.get(l as usize).cloned().ok_or(bad_code.clone())?;
                            let d = self.list_desc(k, &t).ok_or(bad_code.clone())?;
                            let d = self.intern_desc(d);
                            if o == op::NEWT {
                                // an object's class: a plain one or an instantiation's
                                let c = match (t.tuple, t.items.as_slice()) {
                                    (false, [x]) if x.kind == Kind::Ref && x.dims == 0 => {
                                        self.resolve_class(k, x.class, ctx)?
                                    }
                                    _ => return Err(bad_code),
                                };
                                let i = self.newts_len();
                                self.generics.newts.push((c, d));
                                i
                            } else {
                                d
                            }
                        }
                    };
                    patch(code, pc + 3, v)?;
                }
                _ => {}
            }
            pc += size;
        }
        Ok(())
    }

    /// The bodies of the methods made of templates in this load.
    pub(crate) fn make_bodies(&mut self) -> Result<(), LoadError> {
        while let Some(b) = self.generics.pending.pop() {
            let tm = self.template(b.template).clone();
            let d = &tm.def;
            let bad_m = LoadError::BadMethod { method: b.method };
            let regs = d.regs as usize;
            if d.ref_regs.len() != regs.div_ceil(8) {
                return Err(bad_m);
            }
            let mut params = alloc::vec![None; regs];
            let mut ref_regs = d.ref_regs.clone();
            for &(r, p) in &d.param_regs {
                let s = b.ctx.param(p).filter(|_| (r as usize) < regs).ok_or(bad_m.clone())?;
                params[r as usize] = Some(s);
                if s.is_ref() {
                    ref_regs[r as usize / 8] |= 1 << (r % 8);
                }
            }
            let mut code = d.code.clone();
            self.relocate(b.method, tm.syms, &mut code, &b.ctx, &params)?;
            let mut handlers = d.handlers.clone();
            for h in &mut handlers {
                if h.class != NONE {
                    h.class = self.resolve_class(tm.syms, h.class, &b.ctx)?;
                }
            }
            let source = self.source_of(tm.syms, d.source).ok_or(bad_m)?;
            let m = &mut self.methods[b.method as usize];
            m.def.code = code;
            m.def.ref_regs = ref_regs;
            m.def.handlers = handlers;
            m.def.source = source;
        }
        Ok(())
    }
}
