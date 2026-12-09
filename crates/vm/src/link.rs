//! Loading and linking: modules are added one at a time (libraries first,
//! then the app). Each one's imports are resolved by name against what is
//! already loaded, its classes are laid out after their superclasses, and its
//! code is rewritten to the program's global indices (field operands to
//! slots), so the interpreter never sees a module-local index.
//!
//! The checks make the interpreter memory-safe without trusting the
//! compiler: every instruction decodes, register operands are inside the
//! frame, branch targets are instruction starts, indices are in range, calls
//! pass the callee's parameter count, and code can't run off its end.
//! Handles are checked on every use (`Heap`), so a primitive in a reference
//! register can only fault, not corrupt. Kind checking (a full verifier) is
//! a later step.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use ferrite_format::module::{NONE, class_flags, flags};
use ferrite_format::op::{self, Fmt};
use ferrite_format::{Kind, MethodDef, Module, TypeRef, permissions, window};

use crate::generic::{Arg, Ctx, FSym, Generic, Generics, MSym, Sym, Syms, Template};
use crate::heap::{Layout, Refs};
use crate::table::Table;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadError {
    Read(ferrite_format::ReadError),
    /// a package with this id is already loaded
    DuplicatePackage(String),
    /// a required package isn't loaded
    MissingPackage(String),
    /// a required package is loaded in an older version
    PackageTooOld {
        name: String,
        loaded: u32,
        required: u32,
    },
    /// a class imported from a package the module doesn't require
    NotRequired(String),
    /// unknown permission bits, permissions on a library, or one without
    /// its reason
    BadPermissions,
    /// an unknown window, one on a library, or one that isn't an app's
    /// without the permission `windows`
    BadWindow,
    /// an imported class no loaded module defines
    MissingClass(String),
    /// `Class.method` / `Class.field` not found along the class chain
    MissingMethod(String),
    MissingField(String),
    /// a class already defined by a loaded module
    DuplicateClass(String),
    /// a superclass that isn't imported or an earlier own class
    BadSuper {
        class: u32,
    },
    TooManySlots {
        class: u32,
    },
    BadMethod {
        method: u32,
    },
    /// the host has no implementation of a native method
    MissingNative(String),
    BadCode {
        method: u32,
        pc: u32,
    },
    BadEntry,
    /// more than 65535 classes or methods in the program
    TooBig,
    /// a concrete class without an implementation of `Class.method`
    Unimplemented(String),
    /// an override / interface implementation whose parameter or return
    /// kinds differ: `Class.method`
    SignatureMismatch(String),
    /// a generic class or method used wrongly (without its arguments, with
    /// too many or too few, a primitive where `class` is asked; a class its
    /// own superclass), or an instantiation of nothing: what
    BadGeneric(String),
    /// an interface used as a superclass, a class as an interface, or an
    /// interface with fields
    BadInterface {
        class: u32,
    },
}

/// A class after layout.
#[derive(Clone)]
pub struct Class {
    /// full name
    pub name: String,
    pub super_class: u32,
    /// slots including the superclass's
    pub slots: u16,
    /// bit per slot: holds a reference
    pub ref_slots: Vec<u8>,
    /// own fields: name, slot
    pub fields: Vec<(String, u16)>,
    /// own methods: name, global index
    pub methods: Vec<(String, u32)>,
    pub flags: u8,
    /// index of its package in `Program::packages`
    pub package: u16,
    /// every interface it is an instance of (sorted; an interface includes
    /// itself)
    pub interfaces: Vec<u32>,
    /// virtual methods by slot (most derived)
    pub vtable: Vec<u32>,
    /// (interface method, implementation), sorted
    pub itable: Vec<(u32, u32)>,
}

impl Class {
    pub fn is(&self, flag: u8) -> bool {
        self.flags & flag != 0
    }
}

/// A method after linking: its definition (code rewritten to global
/// indices; `class` global) and what the program knows of it.
#[derive(Clone)]
pub struct Method {
    pub def: MethodDef,
    pub name: String,
    /// the host's implementation of a native one
    pub native: Native,
    /// its vtable slot (NONE when not virtual; `GENERIC_SLOT`: a generic
    /// virtual or interface method's instantiation, reached through the
    /// receiver's itable)
    pub vslot: u32,
    /// rewritten by inlining: where its offsets were in the module
    /// (`Program::origin`); empty for the others
    pub origins: Vec<(u16, u16, bool)>,
}

impl core::ops::Deref for Method {
    type Target = MethodDef;
    fn deref(&self) -> &MethodDef {
        &self.def
    }
}

impl core::ops::DerefMut for Method {
    fn deref_mut(&mut self) -> &mut MethodDef {
        &mut self.def
    }
}

/// Everything loaded: the classes and methods of all modules, linked. On a
/// `Base` (`Program::on`) its tables start with the base's, shared.
#[derive(Default)]
pub struct Program {
    pub classes: Table<Class>,
    pub methods: Table<Method>,
    /// string literals (`sconst` operands), UTF-8
    pub literals: Table<Vec<u8>>,
    /// the app's `Program` class, NONE until an app is loaded
    pub entry: u32,
    /// the loaded modules, in load order
    pub packages: Vec<Package>,
    /// granted permissions: the app's (`permissions` bits)
    pub permissions: u32,
    /// the app's window (`ferrite_format::window`)
    pub window: u16,
    /// classes by name: its own (the base's are in the base)
    by_name: BTreeMap<String, u32>,
    pub(crate) base: Option<Arc<Base>>,
    /// `finish` has run (its inlining reads the base's methods as they are)
    pub(crate) finished: bool,
    /// while a base is made: per method, the methods whose code was
    /// inlined into it after class hierarchy analysis
    pub(crate) inlined: Option<BTreeMap<u32, Vec<u32>>>,
    /// its generics (on a base: after the base's)
    pub(crate) generics: Generics,
}

/// Modules linked once and shared by the programs made on it (the
/// framework, for every process): read only. Class hierarchy analysis ran
/// on its own classes; what it assumed is kept, so a program that adds
/// classes changes (in its own copies) only the methods whose calls those
/// classes give another answer (`Program::finish`).
pub struct Base {
    pub(crate) methods: Arc<[Method]>,
    pub(crate) classes: Arc<[Class]>,
    pub(crate) literals: Arc<[Vec<u8>]>,
    pub(crate) names: BTreeMap<String, u32>,
    pub(crate) packages: Vec<Package>,
    /// per `call.virt` / `call.iface` (op, method) of its code: the one
    /// method it reaches among the base's classes (None: several or none)
    pub(crate) sites: BTreeMap<(u8, u32), Option<u32>>,
    /// per method with such calls (as loaded): theirs
    pub(crate) uses: BTreeMap<u32, Vec<(u8, u32)>>,
    /// per method: the methods inlined into it after the analysis
    pub(crate) inlined: BTreeMap<u32, Vec<u32>>,
    /// as loaded, the methods the analysis (and the inlining after it)
    /// changed
    pub(crate) pristine: BTreeMap<u32, Method>,
    /// its generics: the templates, the instantiations it made
    pub(crate) generics: Generics,
}

impl Base {
    /// `prog` (libraries only: no app, no base under it) as a base:
    /// class hierarchy analysis on its classes, then read only.
    pub fn new(mut prog: Program) -> Arc<Base> {
        assert!(prog.base.is_none() && prog.entry == NONE, "a base is libraries only");
        let loaded: Vec<Method> = prog.methods.iter().cloned().collect();
        let (sites, uses, inlined) = crate::inline::finish_base(&mut prog);
        let pristine = loaded
            .into_iter()
            .enumerate()
            .filter(|(i, m)| {
                let now = &prog.methods[*i];
                now.code != m.code || now.regs != m.regs
            })
            .map(|(i, m)| (i as u32, m))
            .collect();
        Arc::new(Base {
            methods: prog.methods.into_base(),
            classes: prog.classes.into_base(),
            literals: prog.literals.into_base(),
            names: prog.by_name,
            packages: prog.packages,
            sites,
            uses,
            inlined,
            pristine,
            generics: prog.generics,
        })
    }

    /// Its methods and classes.
    pub fn counts(&self) -> (usize, usize) {
        (self.methods.len(), self.classes.len())
    }

    /// Its packages' ids, in load order.
    pub fn package_ids(&self) -> impl Iterator<Item = &str> {
        self.packages.iter().map(|p| p.id.as_str())
    }
}

/// Where a host keeps the image of its base (`Base::write`), so the
/// framework's base is made once (at its install, or the first boot of a
/// firmware) rather than at every boot. One image: a new one replaces it.
pub trait Images {
    /// The VM that reads and writes images here (the firmware's version):
    /// an image another one made is made again. None: no images (a build
    /// without a version).
    fn stamp(&self) -> Option<String>;
    fn read(&mut self) -> Option<Vec<u8>>;
    fn write(&mut self, image: &[u8]);
}

/// The base the programs of a host are made on: their first module's (the
/// framework's), made when first asked for and again when that module
/// changes (a program made before keeps the one it has).
#[derive(Default)]
pub struct Bases {
    /// (the module's key, its base)
    kept: Option<(u64, Arc<Base>)>,
}

impl Bases {
    pub const fn new() -> Bases {
        Bases { kept: None }
    }

    /// What tells module `m` from another (its bytes' hash).
    pub fn key(m: &Module) -> u64 {
        crate::image::fnv(&m.write())
    }

    /// The program of `mods` (dependencies first, the framework the first
    /// of them): on the first one's base, the others its own. Errors
    /// `load <id>: <why>`.
    pub fn link(&mut self, mods: Vec<Module>, natives: &mut impl Natives) -> Result<Program, String> {
        self.link_with(mods, natives, None)
    }

    /// `link`, the base read from `images` if they have it, else made and
    /// written there.
    pub fn link_with(
        &mut self,
        mods: Vec<Module>,
        natives: &mut impl Natives,
        images: Option<&mut dyn Images>,
    ) -> Result<Program, String> {
        let mut mods = mods.into_iter();
        let first = mods.next().ok_or("no modules")?;
        let base = self.base_of(first, natives, images)?;
        let mut prog = Program::on(&base);
        for m in mods {
            let name = m.str(m.name).to_string();
            prog.load(m, natives)
                .map_err(|e| alloc::format!("load {name}: {e:?}"))?;
        }
        Ok(prog)
    }

    /// The base of module `first` (kept from before, read from `images`,
    /// else made, written there, and kept). Errors `load <id>: <why>`.
    pub fn base_of(
        &mut self,
        first: Module,
        natives: &mut impl Natives,
        mut images: Option<&mut dyn Images>,
    ) -> Result<Arc<Base>, String> {
        let key = Bases::key(&first);
        if let Some((k, b)) = &self.kept
            && *k == key
        {
            return Ok(b.clone());
        }
        let stamp = images.as_ref().and_then(|i| i.stamp());
        let read = (images.as_mut().zip(stamp.as_ref()))
            .and_then(|(i, s)| Base::read(&i.read()?, key, s, natives));
        let base = match read {
            Some(b) => b,
            None => {
                let name = first.str(first.name).to_string();
                let mut p = Program::new();
                p.load(first, natives)
                    .map_err(|e| alloc::format!("load {name}: {e:?}"))?;
                let b = Base::new(p);
                if let (Some(i), Some(s)) = (images, &stamp) {
                    i.write(&b.write(key, s));
                }
                b
            }
        };
        self.kept = Some((key, base.clone()));
        Ok(base)
    }

    /// The base kept.
    pub fn base(&self) -> Option<&Arc<Base>> {
        self.kept.as_ref().map(|k| &k.1)
    }
}

/// A loaded module's package.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Package {
    pub id: String,
    pub version: u32,
    pub label: Option<String>,
    /// what it asks for (an app)
    pub permissions: u32,
    /// its files (`res/`), by name; shared with what draws them
    pub resources: Vec<(String, Arc<[u8]>)>,
}

/// A native method as the host implements it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Native {
    /// the host's id (`Host::call`)
    pub id: u32,
    /// `permissions` bits a caller's process needs (else `PermissionDenied`)
    pub permission: u32,
}

impl Native {
    /// Callable by every app.
    pub fn open(id: u32) -> Native {
        Native { id, permission: 0 }
    }
}

/// Resolves native methods (class full name + method name) at load time.
pub trait Natives {
    fn resolve(&mut self, class: &str, method: &str) -> Option<Native>;

    /// The same, knowing the method's signature (its parameters, the receiver first for an
    /// instance method, and its return): a host that calls code of another language needs it
    /// (the runtime's native libraries, docs/plan.md "Native libraries").
    fn resolve_method(&mut self, class: &str, method: &str, def: &MethodDef) -> Option<Native> {
        let _ = def;
        self.resolve(class, method)
    }
}

impl Layout for Program {
    fn refs(&self, class: u32) -> Refs<'_> {
        if class == crate::builtin::ARRAY_REF {
            return Refs::All;
        }
        match self.classes.get(class as usize) {
            Some(c) if !c.ref_slots.is_empty() => Refs::Bits(&c.ref_slots),
            _ => Refs::None,
        }
    }
}

/// `Method::vslot` of a generic virtual or interface method's
/// instantiation: no vtable slot, the receiver's itable has it.
pub(crate) const GENERIC_SLOT: u32 = NONE - 1;

impl Program {
    pub fn new() -> Program {
        Program {
            entry: NONE,
            ..Program::default()
        }
    }

    /// A program starting with `base`'s modules (shared, not copied).
    pub fn on(base: &Arc<Base>) -> Program {
        Program {
            classes: Table::on(&base.classes),
            methods: Table::on(&base.methods),
            literals: Table::on(&base.literals),
            packages: base.packages.clone(),
            base: Some(base.clone()),
            ..Program::new()
        }
    }

    /// The base it is on.
    pub fn base(&self) -> Option<&Arc<Base>> {
        self.base.as_ref()
    }

    /// Method `mi` as an inlined body takes it: before `finish`, a base
    /// method as it was loaded (what a program of its own would have
    /// inlined then).
    pub(crate) fn body_source(&self, mi: u32) -> &Method {
        if !self.finished
            && let Some(m) = self.base.as_ref().and_then(|b| b.pristine.get(&mi))
        {
            return m;
        }
        &self.methods[mi as usize]
    }

    /// The app's permissions only as far as `granted` (`permissions`
    /// bits: what the user allowed; the host's to know): what its process
    /// may do.
    pub fn grant(&mut self, granted: u32) {
        self.permissions &= granted;
    }

    /// Load one module (its imports must already be loaded). On error the
    /// program is left as it was.
    pub fn load(&mut self, module: Module, natives: &mut impl Natives) -> Result<(), LoadError> {
        let (nc, nm, nl) = (self.classes.len(), self.methods.len(), self.literals.len());
        let (entry, perms, win) = (self.entry, self.permissions, self.window);
        let mark = self.generics.mark();
        let r = self.link(module, natives);
        if r.is_err() {
            let base = self.gen_base_ids();
            self.generics.roll_back(mark, base, nc as u32, nm as u32, nl as u32);
            for c in nc..self.classes.len() {
                let name = self.classes[c].name.clone();
                self.by_name.remove(&name);
            }
            self.classes.truncate(nc);
            self.methods.truncate(nm);
            self.literals.truncate(nl);
            // (methods join only the module's own classes)
            for c in self.classes.own_mut() {
                c.methods.retain(|&(_, m)| (m as usize) < nm);
            }
            // (generic methods' implementations join any class's itable)
            for c in 0..self.classes.len() {
                if self.classes[c].itable.iter().any(|&(a, b)| a as usize >= nm || b as usize >= nm) {
                    self.classes[c].itable.retain(|&(a, b)| (a as usize) < nm && (b as usize) < nm);
                }
            }
            self.entry = entry;
            self.permissions = perms;
            self.window = win;
        }
        r
    }

    /// Resource `name`: the app's, else a library's (the latest loaded
    /// first).
    pub fn resource(&self, name: &str) -> Option<&Arc<[u8]>> {
        self.packages
            .iter()
            .rev()
            .find_map(|p| p.resources.iter().find(|(n, _)| n == name))
            .map(|(_, d)| d)
    }

    /// Class by full name.
    pub fn class(&self, name: &str) -> Option<u32> {
        self.by_name
            .get(name)
            .or_else(|| self.base.as_ref()?.names.get(name))
            .copied()
    }

    /// Method `name` of `class` or its superclasses.
    pub fn find_method(&self, mut class: u32, name: &str) -> Option<u32> {
        loop {
            let c = self.classes.get(class as usize)?;
            if let Some(&(_, m)) = c.methods.iter().find(|(n, _)| n == name) {
                return Some(m);
            }
            class = c.super_class;
        }
    }

    /// The method a call of `method` on an object of class `class` runs (as `call.virt` /
    /// `call.iface` find it): its override, an interface method's implementation, else
    /// `method` itself. None: no such method, or a class without one.
    pub fn implementation(&self, class: u32, method: u32) -> Option<u32> {
        let m = self.methods.get(method as usize)?;
        let c = self.classes.get(class as usize)?;
        if self.classes.get(m.class as usize)?.is(class_flags::INTERFACE) {
            let i = c.itable.binary_search_by_key(&method, |&(m, _)| m).ok()?;
            return Some(c.itable[i].1);
        }
        if m.vslot == GENERIC_SLOT {
            let i = c.itable.binary_search_by_key(&method, |&(m, _)| m).ok()?;
            return Some(c.itable[i].1);
        }
        if m.vslot == NONE {
            return Some(method);
        }
        c.vtable.get(m.vslot as usize).copied()
    }

    /// Is an object of class `class` an instance of `target` (the class
    /// itself, a superclass, or an interface it implements)?
    pub fn is_instance(&self, mut class: u32, target: u32) -> bool {
        let Some(t) = self.classes.get(target as usize) else {
            return false;
        };
        if t.is(class_flags::INTERFACE) {
            return self
                .classes
                .get(class as usize)
                .is_some_and(|c| c.interfaces.binary_search(&target).is_ok());
        }
        while let Some(c) = self.classes.get(class as usize) {
            if class == target {
                return true;
            }
            class = c.super_class;
        }
        false
    }

    /// Slot of field `name` of `class` or its superclasses.
    pub fn find_field(&self, mut class: u32, name: &str) -> Option<u16> {
        loop {
            let c = self.classes.get(class as usize)?;
            if let Some(&(_, s)) = c.fields.iter().find(|(n, _)| n == name) {
                return Some(s);
            }
            class = c.super_class;
        }
    }

    fn link(&mut self, module: Module, natives: &mut impl Natives) -> Result<(), LoadError> {
        let mut m = module;
        let (own_c, own_m) = (m.classes.len(), m.methods.len());
        let (base_c, base_m) = (self.classes.len() as u32, self.methods.len() as u32);
        if base_c as usize + own_c > u16::MAX as usize
            || base_m as usize + own_m > u16::MAX as usize
        {
            return Err(LoadError::TooBig);
        }

        // the package: new, its requirements loaded, sane permissions
        let id = m.str(m.name);
        if self.packages.iter().any(|p| p.id == id) {
            return Err(LoadError::DuplicatePackage(id.to_string()));
        }
        // (each with why it asks: a string, not empty; the user is shown it)
        let reasons_ok = m.reasons.len() == m.permissions.count_ones() as usize
            && (m.reasons.iter()).all(|&r| m.strings.get(r as usize).is_some_and(|s| !s.trim().is_empty()));
        if m.permissions & !permissions::ALL != 0 || m.entry == NONE && m.permissions != 0 || !reasons_ok {
            return Err(LoadError::BadPermissions);
        }
        if window::name(m.window).is_none()
            || m.window != window::APP
                && (m.entry == NONE || m.permissions & permissions::WINDOWS == 0)
        {
            return Err(LoadError::BadWindow);
        }
        let mut required = Vec::with_capacity(m.requires.len());
        for r in &m.requires {
            let n = m.str(r.name);
            let Some(k) = self.packages.iter().position(|p| p.id == n) else {
                return Err(LoadError::MissingPackage(n.to_string()));
            };
            if self.packages[k].version < r.version {
                return Err(LoadError::PackageTooOld {
                    name: n.to_string(),
                    loaded: self.packages[k].version,
                    required: r.version,
                });
            }
            required.push(k as u16);
        }
        let package = self.packages.len() as u16;

        // local classes: own (a generic one a generic class), imported, instantiations
        let k = self.next_syms();
        let mut classes: Vec<Sym> = Vec::with_capacity(own_c + m.import_classes.len() + m.insts.len());
        let mut next_g = self.next_generic();
        for (i, c) in m.classes.iter().enumerate() {
            if c.type_params.is_empty() {
                classes.push(Sym::Own(i as u32));
            } else {
                classes.push(Sym::Generic(next_g));
                next_g += 1;
            }
        }
        for &name in &m.import_classes {
            let n = m.str(name);
            let (sym, pkg) = match (self.class(n), self.generic_named(n)) {
                (Some(c), _) => (Sym::Class(c), self.classes[c as usize].package),
                (None, Some(g)) => (Sym::Generic(g), self.generic(g).package),
                _ => return Err(LoadError::MissingClass(n.to_string())),
            };
            if !required.contains(&pkg) {
                return Err(LoadError::NotRequired(n.to_string()));
            }
            classes.push(sym);
        }
        let n_named = classes.len();
        for t in &m.insts {
            let what = || LoadError::BadGeneric(m.class_name(t.class).to_string());
            let g = match classes.get(t.class as usize) {
                Some(Sym::Generic(g)) if (t.class as usize) < n_named => *g,
                _ => return Err(what()),
            };
            let params = match g.checked_sub(self.next_generic()) {
                // own: not registered yet
                Some(_) => m.classes[t.class as usize].type_params.len(),
                None => self.generic(g).params.len(),
            };
            let args: Option<Vec<Arg>> = t.args.iter().map(|&a| Arg::of(a)).collect();
            match args {
                Some(args) if args.len() == params => classes.push(Sym::Inst(g, args, t.args.clone())),
                _ => return Err(what()),
            }
        }
        let n_classes = classes.len() as u32;
        // a type's class (a reference's) is one of them; a parameter only in a generic's
        let type_ok = |t: TypeRef, generic: bool| match t.kind {
            Kind::Ref => t.class == NONE || t.class < n_classes,
            Kind::Param => generic,
            _ => true,
        };
        self.generics.syms.push(Syms {
            strings: core::mem::take(&mut m.strings),
            classes,
            methods: Vec::new(),
            fields: Vec::new(),
            own_classes: alloc::vec![NONE; own_c],
            own_methods: alloc::vec![NONE; own_m],
            types: core::mem::take(&mut m.types),
        });
        let name_of = |p: &Program, s: u32| p.syms(k).strings.get(s as usize).map_or("?", |s| s.as_str()).to_string();

        // own generic classes
        for (i, c) in m.classes.iter().enumerate() {
            if c.type_params.is_empty() {
                continue;
            }
            let name = name_of(self, c.name);
            if self.class(&name).is_some() || self.generic_named(&name).is_some() {
                return Err(LoadError::DuplicateClass(name));
            }
            let fields: Option<Vec<(String, TypeRef)>> = (c.fields.iter())
                .map(|f| type_ok(f.ty, true).then(|| (name_of(self, f.name), f.ty)))
                .collect();
            let in_range = |l: &u32| *l < n_classes;
            let ok = (c.super_class == NONE || in_range(&c.super_class)) && c.interfaces.iter().all(in_range);
            let (Some(fields), true) = (fields, ok) else {
                return Err(LoadError::BadGeneric(name));
            };
            let g = self.next_generic();
            self.generics.names.insert(name.clone(), g);
            self.generics.classes.push(Generic {
                name,
                package,
                flags: c.flags,
                params: c.type_params.iter().map(|p| p.flags).collect(),
                syms: k,
                sup: c.super_class,
                interfaces: c.interfaces.clone(),
                fields,
                methods: Vec::new(),
                generic_methods: Vec::new(),
            });
            debug_assert!(matches!(self.syms(k).classes[i], Sym::Generic(x) if x == g));
        }

        // own methods of generic classes, generic methods: templates
        let mut tmpl_of = alloc::vec![NONE; own_m];
        let mut member_names: BTreeSet<(u32, String)> = BTreeSet::new();
        for (i, d) in m.methods.iter().enumerate() {
            let bad = LoadError::BadMethod {
                method: base_m + i as u32,
            };
            if d.class as usize >= own_c {
                return Err(bad);
            }
            let owner = self.syms(k).classes[d.class as usize].clone();
            let of_generic = matches!(owner, Sym::Generic(_));
            if !of_generic && d.type_params.is_empty() {
                if !d.param_regs.is_empty() {
                    return Err(bad);
                }
                continue;
            }
            let generic_method = !d.type_params.is_empty();
            let types_ok = type_ok(d.ret, true) && d.params.iter().all(|&p| type_ok(p, true));
            if d.is(flags::NATIVE) || !types_ok {
                return Err(bad);
            }
            let name = name_of(self, d.name);
            let t = self.next_template();
            self.generics.templates.push(Template {
                syms: k,
                name: name.clone(),
                def: MethodDef {
                    info: Vec::new(),
                    ..d.clone()
                },
                params: d.type_params.iter().map(|p| p.flags).collect(),
                owner: if of_generic { NONE } else { d.class },
            });
            tmpl_of[i] = t;
            if let Sym::Generic(g) = owner {
                // (names unique in the class)
                if !member_names.insert((g, name.clone())) {
                    return Err(bad);
                }
                let gd = self.generic_mut(g);
                if generic_method {
                    gd.generic_methods.push((name, t));
                } else {
                    gd.methods.push(t);
                }
            }
        }

        // own classes, after their superclasses (an instantiation laid out as it is met)
        let none = Ctx::default();
        for (i, c) in m.classes.iter().enumerate() {
            if !c.type_params.is_empty() {
                continue;
            }
            let name = name_of(self, c.name);
            if self.class(&name).is_some() || self.generic_named(&name).is_some() {
                return Err(LoadError::DuplicateClass(name));
            }
            let bad_super = LoadError::BadSuper { class: i as u32 };
            let bad_iface = LoadError::BadInterface { class: i as u32 };
            // an own class before it, an imported one, an instantiation
            let earlier = |p: &Program, l: u32| match p.syms(k).classes.get(l as usize) {
                Some(Sym::Own(j)) => (*j as usize) < i,
                Some(Sym::Class(_) | Sym::Inst(..)) => true,
                _ => false,
            };
            let super_class = if c.super_class == NONE {
                NONE
            } else if earlier(self, c.super_class) {
                self.resolve_class(k, c.super_class, &none)?
            } else {
                return Err(bad_super);
            };
            let mut ifaces = Vec::new();
            for &li in &c.interfaces {
                if !earlier(self, li) {
                    return Err(bad_iface);
                }
                ifaces.push(self.resolve_class(k, li, &none)?);
            }
            let mut fields = Vec::new();
            for f in &c.fields {
                if !type_ok(f.ty, false) || f.ty.kind == Kind::Void {
                    return Err(bad_super);
                }
                fields.push((name_of(self, f.name), f.ty.is_ref()));
            }
            let id = self.add_class(
                name.clone(),
                super_class,
                &ifaces,
                &fields,
                c.flags,
                package,
                bad_iface,
                LoadError::TooManySlots { class: i as u32 },
            )?;
            self.by_name.insert(name, id);
            self.syms_mut(k).own_classes[i] = id;
        }
        // a superclass or interface an instantiation: the class's parents
        // as types (`types::Types::view`; its arguments may name own
        // classes laid out after it)
        for (i, c) in m.classes.iter().enumerate() {
            if !c.type_params.is_empty() {
                continue;
            }
            let id = self.syms(k).own_classes[i];
            let parents: Vec<u32> = (c.super_class != NONE)
                .then_some(c.super_class)
                .into_iter()
                .chain(c.interfaces.iter().copied())
                .collect();
            if parents
                .iter()
                .any(|&l| matches!(self.syms(k).classes.get(l as usize), Some(Sym::Inst(..))))
            {
                let descs: Option<Vec<_>> = parents
                    .iter()
                    .map(|&l| self.desc_of(k, TypeRef::class(l)))
                    .collect();
                let descs = descs.ok_or(LoadError::BadSuper { class: i as u32 })?;
                self.generics.parents.insert(id, descs);
            }
        }
        // a type's class to the program's (a generic's: none, erased)
        let map_type = |p: &Program, t: TypeRef| -> Option<TypeRef> {
            match t.kind {
                Kind::Ref if t.class != NONE => {
                    let class = match p.syms(k).classes.get(t.class as usize)? {
                        Sym::Class(c) => *c,
                        Sym::Own(i) => p.syms(k).own_classes[*i as usize],
                        _ => NONE,
                    };
                    Some(TypeRef { class, ..t })
                }
                Kind::Param => None,
                _ => Some(t),
            }
        };

        // own methods join their classes (so imports and calls can find them)
        for (i, d) in m.methods.iter().enumerate() {
            let owner = self.syms(k).own_classes[d.class as usize];
            let gi = self.methods.len() as u32;
            let bad = LoadError::BadMethod { method: gi };
            if owner == NONE || !d.type_params.is_empty() {
                if owner != NONE {
                    // a generic method of a plain class
                    let t = tmpl_of[i];
                    let name = name_of(self, d.name);
                    if self.owned(owner, &name).is_some() || self.find_method(owner, &name).is_some() {
                        return Err(bad);
                    }
                    self.generics.owned.insert((owner, name), t);
                }
                continue;
            }
            let name = name_of(self, d.name);
            let cls = &self.classes[owner as usize];
            if cls.methods.iter().any(|(n, _)| *n == name) || self.owned(owner, &name).is_some() {
                return Err(bad);
            }
            let params: Option<Vec<TypeRef>> = d.params.iter().map(|&t| map_type(self, t)).collect();
            let def = MethodDef {
                class: owner,
                ret: map_type(self, d.ret).ok_or(bad.clone())?,
                params: params.ok_or(bad.clone())?,
                // the compiler's (module-local strings): not kept
                info: Vec::new(),
                code: Vec::new(),
                ..d.clone()
            };
            self.classes[owner as usize].methods.push((name.clone(), gi));
            self.methods.push(Method {
                def,
                name,
                native: Native::default(),
                vslot: NONE,
                origins: Vec::new(),
            });
            self.syms_mut(k).own_methods[i] = gi;
        }

        // local methods: own, imported (a method of a class, or of an
        // instantiation by name), instantiations; field refs
        let mut methods: Vec<MSym> = Vec::with_capacity(own_m + m.import_methods.len() + m.method_insts.len());
        for (i, &t) in tmpl_of.iter().enumerate() {
            methods.push(if t == NONE { MSym::Own(i as u32) } else { MSym::Template(t) });
        }
        for r in &m.import_methods {
            let n = name_of(self, r.name);
            let sym = match self.syms(k).classes.get(r.class as usize) {
                Some(&Sym::Class(c)) => match self.find_method(c, &n).filter(|&g| g < base_m) {
                    Some(g) => MSym::Method(g),
                    None if self.owned(c, &n).is_some() => MSym::Member(r.class, n),
                    None => {
                        return Err(LoadError::MissingMethod(alloc::format!(
                            "{}.{n}",
                            self.classes[c as usize].name
                        )));
                    }
                },
                Some(Sym::Inst(..) | Sym::Generic(_)) => MSym::Member(r.class, n),
                Some(&Sym::Own(j)) => {
                    let c = self.syms(k).own_classes[j as usize];
                    return Err(LoadError::MissingMethod(alloc::format!(
                        "{}.{n}",
                        self.classes[c as usize].name
                    )));
                }
                None => return Err(LoadError::BadMethod { method: NONE }),
            };
            methods.push(sym);
        }
        let n_named = methods.len() as u32;
        for t in &m.method_insts {
            let args: Option<Vec<Arg>> = t.args.iter().map(|&a| Arg::of(a)).collect();
            match args {
                Some(args) if t.method < n_named => methods.push(MSym::Inst(t.method, args)),
                _ => return Err(LoadError::BadGeneric(alloc::format!("method instantiation {}", methods.len()))),
            }
        }
        let mut fields: Vec<FSym> = Vec::with_capacity(m.field_refs.len());
        for r in &m.field_refs {
            let n = name_of(self, r.name);
            let c = match self.syms(k).classes.get(r.class as usize) {
                Some(&Sym::Class(c)) => c,
                Some(&Sym::Own(j)) => self.syms(k).own_classes[j as usize],
                Some(Sym::Inst(..) | Sym::Generic(_)) => {
                    fields.push(FSym::Member(r.class, n));
                    continue;
                }
                None => return Err(LoadError::BadMethod { method: NONE }),
            };
            fields.push(FSym::Slot(self.find_field(c, &n).ok_or_else(|| {
                LoadError::MissingField(alloc::format!("{}.{n}", self.classes[c as usize].name))
            })?));
        }
        let syms = self.syms_mut(k);
        syms.methods = methods;
        syms.fields = fields;

        // own methods' code to the program's
        for (i, d) in m.methods.iter().enumerate() {
            let gi = self.syms(k).own_methods[i];
            if gi == NONE {
                continue;
            }
            let mut code = d.code.clone();
            self.relocate(gi, k, &mut code, &none, &[])?;
            let mut handlers = d.handlers.clone();
            for h in &mut handlers {
                if h.class != NONE {
                    h.class = self
                        .resolve_class(k, h.class, &none)
                        .map_err(|_| LoadError::BadMethod { method: gi })?;
                }
            }
            let source = self.source_of(k, d.source).ok_or(LoadError::BadMethod { method: gi })?;
            let def = &mut self.methods[gi as usize].def;
            def.code = code;
            def.handlers = handlers;
            def.source = source;
        }
        // and those made of templates (which may make more), the classes'
        // tables, each class's implementation of the generic virtual and
        // interface methods made (which may make more)
        let mut built = base_c;
        loop {
            self.make_bodies()?;
            if self.classes.len() > u16::MAX as usize + 1 || self.methods.len() > u16::MAX as usize + 1 {
                return Err(LoadError::TooBig);
            }
            for c in built..self.classes.len() as u32 {
                self.build_tables(c)?;
            }
            built = self.classes.len() as u32;
            if !self.dispatch_generic(base_c, base_m)? {
                break;
            }
        }
        for gi in base_m..self.methods.len() as u32 {
            self.check_method(gi, natives)?;
        }
        crate::inline::inline_calls(self, base_m);

        if m.entry != NONE {
            let e = self.syms(k).own_classes.get(m.entry as usize).copied();
            match e {
                Some(c) if c != NONE => self.entry = c,
                _ => return Err(LoadError::BadEntry),
            }
        }
        if m.entry != NONE {
            self.permissions = m.permissions;
            self.window = m.window;
        }
        let package_id = name_of(self, m.name);
        let label = (m.label != NONE).then(|| name_of(self, m.label));
        // a module with no templates: no instantiation will read its names
        if tmpl_of.iter().all(|&t| t == NONE) {
            *self.syms_mut(k) = Syms::default();
            self.generics.lits.retain(|&(s, _), _| s != k);
        }
        self.packages.push(Package {
            id: package_id,
            version: m.package_version,
            label,
            permissions: m.permissions,
            resources: core::mem::take(&mut m.resources)
                .into_iter()
                .map(|r| (r.name, Arc::from(r.data)))
                .collect(),
        });
        Ok(())
    }

    /// Every class's implementation of each generic virtual or interface
    /// method made (`GENERIC_SLOT`): an instantiation, for the same
    /// shapes, of the generic method of that name nearest up its
    /// superclasses, in its itable under the method (as an interface
    /// method's; `call.virt` of one is `call.iface`, `relocate`). What
    /// earlier loads did is kept: only new methods with every class, the
    /// classes from `base_c` with every method. True if it made methods
    /// (their bodies to make, perhaps more to do).
    fn dispatch_generic(&mut self, base_c: u32, base_m: u32) -> Result<bool, LoadError> {
        let mut made: Vec<(u32, u32, Vec<ferrite_format::Shape>)> = Vec::new();
        let own = self.generics.minsts.iter();
        let based = self.base.as_ref().map(|b| b.generics.minsts.clone()).unwrap_or_default();
        for (&(t, _, ref shapes), &m) in own.chain(based.iter()) {
            if self.methods.get(m as usize).is_some_and(|x| x.vslot == GENERIC_SLOT) {
                made.push((m, t, shapes.clone()));
            }
        }
        made.sort_unstable_by_key(|x| x.0);
        let n_methods = self.methods.len();
        for (m, t, shapes) in made {
            let name = self.template(t).name.clone();
            let root = self.methods[m as usize].class;
            let from = if m >= base_m { 0 } else { base_c };
            for c in from..self.classes.len() as u32 {
                let cls = &self.classes[c as usize];
                if cls.is(class_flags::INTERFACE)
                    || !self.is_instance(c, root)
                    || cls.itable.binary_search_by_key(&m, |&(x, _)| x).is_ok()
                {
                    continue;
                }
                let concrete = !cls.is(class_flags::ABSTRACT);
                let mut x = c;
                let found = loop {
                    if let Some(tx) = self.owned(x, &name) {
                        break Some((tx, x));
                    }
                    x = match self.classes.get(x as usize) {
                        Some(k) if k.super_class != NONE => k.super_class,
                        _ => break None,
                    };
                };
                let what = alloc::format!("{}.{}", self.classes[c as usize].name, self.methods[m as usize].name);
                let unimplemented = || LoadError::Unimplemented(what.clone());
                let Some((tx, x)) = found else {
                    if concrete {
                        return Err(unimplemented());
                    }
                    continue;
                };
                let im = self.instantiate_method(tx, x, shapes.clone())?;
                let d = &self.methods[im as usize];
                if d.is(flags::STATIC) || !self.same_signature(im, m) {
                    return Err(LoadError::SignatureMismatch(self.method_path(im)));
                }
                if concrete && d.is(flags::ABSTRACT) {
                    return Err(unimplemented());
                }
                let it = &mut self.classes[c as usize].itable;
                let at = it.partition_point(|&(x, _)| x < m);
                it.insert(at, (m, im));
            }
        }
        Ok(self.methods.len() > n_methods)
    }

    /// `Class.method` for errors.
    fn method_path(&self, m: u32) -> String {
        let c = self.methods[m as usize].class;
        alloc::format!(
            "{}.{}",
            self.classes[c as usize].name,
            self.methods[m as usize].name
        )
    }

    /// Same parameter and return kinds (and array dimensions)? An array is
    /// a reference like any other: a type argument that is one
    /// (`IF<T, T[]>`) reaches the base's signature as a reference, its
    /// shape's, while an override says `T[]` (arrays are erased; their
    /// instructions check the object at use).
    fn same_signature(&self, a: u32, b: u32) -> bool {
        let (a, b) = (&self.methods[a as usize], &self.methods[b as usize]);
        let erased = |t: &TypeRef| if t.dims > 0 { (Kind::Ref, 0) } else { (t.kind, 0) };
        let same = |x: &TypeRef, y: &TypeRef| {
            (x.kind == y.kind && x.dims == y.dims)
                || (x.dims != y.dims && erased(x) == erased(y))
        };
        same(&a.ret, &b.ret)
            && a.params.len() == b.params.len()
            && a.params.iter().zip(&b.params).all(|(x, y)| same(x, y))
    }

    /// The vtable (the superclass's, an override replacing the slot of the
    /// same name, new virtual methods appended) and the itable of class `c`;
    /// a concrete class must implement everything.
    fn build_tables(&mut self, c: u32) -> Result<(), LoadError> {
        let cls = &self.classes[c as usize];
        if cls.is(class_flags::INTERFACE) {
            return Ok(());
        }
        let mut vt = match self.classes.get(cls.super_class as usize) {
            Some(s) => s.vtable.clone(),
            None => Vec::new(),
        };
        let own: Vec<u32> = cls.methods.iter().map(|&(_, m)| m).collect();
        for m in own {
            if !self.methods[m as usize].is(flags::VIRTUAL) {
                continue;
            }
            let name = &self.methods[m as usize].name;
            match vt
                .iter()
                .position(|&x| self.methods[x as usize].name == *name)
            {
                Some(slot) => {
                    if !self.same_signature(m, vt[slot]) {
                        return Err(LoadError::SignatureMismatch(self.method_path(m)));
                    }
                    vt[slot] = m;
                    self.methods[m as usize].vslot = slot as u32;
                }
                None => {
                    self.methods[m as usize].vslot = vt.len() as u32;
                    vt.push(m);
                }
            }
        }
        let concrete = !self.classes[c as usize].is(class_flags::ABSTRACT);
        if concrete
            && let Some(&m) = vt
                .iter()
                .find(|&&m| self.methods[m as usize].is(flags::ABSTRACT))
        {
            let name = alloc::format!(
                "{}.{}",
                self.classes[c as usize].name,
                self.methods[m as usize].name
            );
            return Err(LoadError::Unimplemented(name));
        }
        let mut itable: Vec<(u32, u32)> = Vec::new();
        for &i in &self.classes[c as usize].interfaces {
            for (name, im) in &self.classes[i as usize].methods {
                let by_slot = vt
                    .iter()
                    .copied()
                    .find(|&x| self.methods[x as usize].name == *name);
                let found = by_slot.or_else(|| self.find_method(c, name));
                let usable = |x: u32| {
                    let d = &self.methods[x as usize];
                    !d.is(flags::STATIC) && !d.is(flags::ABSTRACT)
                };
                match found {
                    Some(x) if usable(x) => {
                        if !self.same_signature(x, *im) {
                            return Err(LoadError::SignatureMismatch(self.method_path(x)));
                        }
                        itable.push((*im, x));
                    }
                    _ if concrete => {
                        let name = alloc::format!("{}.{name}", self.classes[c as usize].name);
                        return Err(LoadError::Unimplemented(name));
                    }
                    _ => {}
                }
            }
        }
        itable.sort_unstable();
        let cls = &mut self.classes[c as usize];
        cls.vtable = vt;
        cls.itable = itable;
        Ok(())
    }

    fn check_method(&mut self, gi: u32, natives: &mut impl Natives) -> Result<(), LoadError> {
        let m = &self.methods[gi as usize];
        let instance = !m.is(flags::STATIC);
        let in_iface = self.classes[m.class as usize].is(class_flags::INTERFACE);
        if (m.is(flags::VIRTUAL) || m.is(flags::ABSTRACT)) && !instance
            || in_iface && !(m.is(flags::ABSTRACT) && instance)
        {
            return Err(LoadError::BadMethod { method: gi });
        }
        if m.is(flags::ABSTRACT) {
            if !m.code.is_empty() || m.is(flags::NATIVE) || !m.is(flags::VIRTUAL) && !in_iface {
                return Err(LoadError::BadMethod { method: gi });
            }
            return Ok(());
        }
        let kinds_ok = !m.params.iter().any(|p| p.kind == Kind::Void);
        if m.params.len() > m.regs as usize
            || !kinds_ok
            || (instance && !m.params.first().is_some_and(|p| p.is_object()))
            || m.ref_regs.len() != (m.regs as usize).div_ceil(8)
        {
            return Err(LoadError::BadMethod { method: gi });
        }
        if m.is(flags::NATIVE) {
            if !m.code.is_empty() {
                return Err(LoadError::BadMethod { method: gi });
            }
            self.methods[gi as usize].native = self.resolve_native(gi, natives)?;
            Ok(())
        } else {
            check_code(self, gi)
        }
    }

    /// Native method `gi`'s implementation: the VM's own (string methods,
    /// parsers) first, else the host's.
    pub(crate) fn resolve_native(&self, gi: u32, natives: &mut impl Natives) -> Result<Native, LoadError> {
        let m = &self.methods[gi as usize];
        let class = &self.classes[m.class as usize].name;
        let name = &m.name;
        Ok(match crate::intrinsics::resolve(class, name, m) {
            Some(Ok(id)) if m.is(flags::STATIC) => Native {
                id,
                permission: crate::intrinsics::permission(id),
            },
            Some(_) => return Err(LoadError::BadMethod { method: gi }),
            None => natives
                .resolve_method(class, name, m)
                .ok_or_else(|| LoadError::MissingNative(alloc::format!("{class}.{name}")))?,
        })
    }
}

pub(crate) fn check_code(p: &Program, mi: u32) -> Result<(), LoadError> {
    let m = &p.methods[mi as usize];
    let code = &m.code;
    let bad = |pc: usize| LoadError::BadCode {
        method: mi,
        pc: pc as u32,
    };
    let regs = m.regs as usize;
    let mut starts = vec![false; code.len() + 1];
    let mut targets: Vec<(usize, usize)> = Vec::new();
    let mut pc = 0;
    let mut last = op::NOP;
    while pc < code.len() {
        let o = code[pc];
        let (fmt, _) = op::info(o).ok_or(bad(pc))?;
        let end = pc + op::len(code, pc).ok_or(bad(pc))?;
        if end > code.len() {
            return Err(bad(pc));
        }
        starts[pc] = true;
        let b = &code[pc + 1..end];
        let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]) as usize;
        let reg_ok = |r: u8| (r as usize) < regs;
        let ok = match fmt {
            Fmt::None | Fmt::L => true,
            // (a continuation is a reference)
            Fmt::RL if o == op::SUSPEND => reg_ok(b[0]) && m.is_ref_reg(b[0] as usize),
            Fmt::R | Fmt::RI | Fmt::RL => reg_ok(b[0]),
            Fmt::RR | Fmt::RRF => reg_ok(b[0]) && reg_ok(b[1]),
            // never past the loader
            _ if op::is_placeholder(o) => false,
            // `newarr`'s kinds: words, references, bytes; `hash`'s
            Fmt::RRB => reg_ok(b[0]) && reg_ok(b[1]) && b[2] <= if o == op::HASH { op::hash::HANDLE } else { 2 },
            Fmt::RS => reg_ok(b[0]) && u16_at(1) < p.literals.len(),
            Fmt::RRR => reg_ok(b[0]) && reg_ok(b[1]) && reg_ok(b[2]),
            Fmt::RRK => {
                reg_ok(b[0])
                    && reg_ok(b[1])
                    && !(matches!(o, op::DIVI | op::REMI) && u16_at(2) == 0)
            }
            Fmt::RRL => reg_ok(b[0]) && reg_ok(b[1]),
            Fmt::RKL => reg_ok(b[0]),
            Fmt::Cat => {
                reg_ok(b[0])
                    && b[1] > 0
                    && b[2..]
                        .chunks(2)
                        .all(|p| p[0] <= op::cat::FLOAT && reg_ok(p[1]))
            }
            // only concrete classes are instantiated
            Fmt::RC => {
                reg_ok(b[0])
                    && p.classes.get(u16_at(1)).is_some_and(|c| {
                        !c.is(class_flags::ABSTRACT) && !c.is(class_flags::INTERFACE)
                    })
            }
            Fmt::RRC => reg_ok(b[0]) && reg_ok(b[1]) && u16_at(2) < p.classes.len(),
            // a context's register or none; the index the loader's
            Fmt::RRT => {
                let i = u16_at(2) as u32;
                reg_ok(b[0])
                    && (b[1] == op::NO_REG || reg_ok(b[1]))
                    && match o {
                        op::TYPE => i < p.descs_len(),
                        op::VIEW => i < p.generics_len() && b[1] != op::NO_REG,
                        // only concrete classes are instantiated
                        _ => p.newt(i).is_some_and(|(c, _)| {
                            p.classes.get(c as usize).is_some_and(|c| {
                                !c.is(class_flags::ABSTRACT) && !c.is(class_flags::INTERFACE)
                            })
                        }),
                    }
            }
            Fmt::Call => {
                let (dst, argc) = (b[2], b[3] as usize);
                let args = &b[4..];
                p.methods.get(u16_at(0)).is_some_and(|c| {
                    let iface = p.classes[c.class as usize].is(class_flags::INTERFACE);
                    let generic = c.vslot == GENERIC_SLOT;
                    let dispatch_ok = match o {
                        op::CALL => !c.is(flags::ABSTRACT) && !iface,
                        op::CALL_VIRT => c.is(flags::VIRTUAL) && !iface && !generic,
                        _ => iface || generic, // CALL_IFACE
                    };
                    dispatch_ok && c.params.len() == argc
                }) && args.iter().all(|&r| reg_ok(r))
                    && (dst == op::NO_REG || reg_ok(dst))
            }
        };
        if !ok {
            return Err(bad(pc));
        }
        match fmt {
            Fmt::L => targets.push((pc, u16_at(0))),
            Fmt::RL => targets.push((pc, u16_at(1))),
            Fmt::RRL => targets.push((pc, u16_at(2))),
            Fmt::RKL => targets.push((pc, u16_at(3))),
            _ => {}
        }
        let void = m.ret.kind == Kind::Void;
        if o == op::RET && void || o == op::RET_VOID && !void {
            return Err(bad(pc));
        }
        last = o;
        pc = end;
    }
    if !matches!(last, op::RET | op::RET_VOID | op::JMP | op::THROW) {
        return Err(bad(code.len()));
    }
    for (at, t) in targets {
        if starts.get(t) != Some(&true) {
            return Err(bad(at));
        }
    }
    // handlers: whole instructions, a reference register, a class
    starts[code.len()] = true;
    for h in &m.handlers {
        let (s, e, t) = (h.start as usize, h.end as usize, h.target as usize);
        let ok = s < e
            && starts.get(s) == Some(&true)
            && starts.get(e) == Some(&true)
            && t < code.len()
            && starts[t]
            && (h.reg as usize) < regs
            && m.is_ref_reg(h.reg as usize)
            && (h.class == NONE || (h.class as usize) < p.classes.len());
        if !ok {
            return Err(bad(t.min(code.len())));
        }
    }
    Ok(())
}
