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

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use ferrite_format::module::{NONE, class_flags, flags};
use ferrite_format::op::{self, Fmt};
use ferrite_format::{Kind, MethodDef, Module, TypeRef, permissions, window};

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
    /// unknown permission bits, or permissions on a library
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
    /// its vtable slot (NONE when not virtual)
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

    /// Load one module (its imports must already be loaded). On error the
    /// program is left as it was.
    pub fn load(&mut self, module: Module, natives: &mut impl Natives) -> Result<(), LoadError> {
        let (nc, nm, nl) = (self.classes.len(), self.methods.len(), self.literals.len());
        let (entry, perms, win) = (self.entry, self.permissions, self.window);
        let r = self.link(module, natives);
        if r.is_err() {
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
        if m.permissions & !permissions::ALL != 0 || m.entry == NONE && m.permissions != 0 {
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

        // local class index → global
        let mut class_map: Vec<u32> = (0..own_c as u32).map(|i| base_c + i).collect();
        for &name in &m.import_classes {
            let n = m.str(name);
            let c = self
                .class(n)
                .ok_or_else(|| LoadError::MissingClass(n.to_string()))?;
            if !required.contains(&self.classes[c as usize].package) {
                return Err(LoadError::NotRequired(n.to_string()));
            }
            class_map.push(c);
        }
        let map_class = |c: u32| class_map.get(c as usize).copied();
        let map_type = |t: TypeRef| -> Option<TypeRef> {
            if t.kind == Kind::Ref && t.class != NONE {
                Some(TypeRef {
                    class: map_class(t.class)?,
                    ..t
                })
            } else {
                Some(t)
            }
        };

        // own classes, after their superclasses
        for (i, c) in m.classes.iter().enumerate() {
            let name = m.str(c.name).to_string();
            if self.class(&name).is_some() {
                return Err(LoadError::DuplicateClass(name));
            }
            let super_ok = c.super_class == NONE
                || (c.super_class as usize) < i
                || (c.super_class as usize) >= own_c && map_class(c.super_class).is_some();
            if !super_ok {
                return Err(LoadError::BadSuper { class: i as u32 });
            }
            let super_class = if c.super_class == NONE {
                NONE
            } else {
                class_map[c.super_class as usize]
            };
            let bad_iface = LoadError::BadInterface { class: i as u32 };
            let is_iface = c.is(class_flags::INTERFACE);
            if self
                .classes
                .get(super_class as usize)
                .is_some_and(|s| s.is(class_flags::INTERFACE))
                || is_iface && (super_class != NONE || !c.fields.is_empty())
            {
                return Err(bad_iface);
            }
            let mut interfaces: Vec<u32> = match self.classes.get(super_class as usize) {
                Some(s) => s.interfaces.clone(),
                None => Vec::new(),
            };
            for &li in &c.interfaces {
                let ok = (li as usize) < i || (li as usize) >= own_c;
                let gi = map_class(li).filter(|_| ok).ok_or(bad_iface.clone())?;
                let iface = &self.classes[gi as usize];
                if !iface.is(class_flags::INTERFACE) {
                    return Err(bad_iface);
                }
                interfaces.extend_from_slice(&iface.interfaces);
            }
            if is_iface {
                interfaces.push(base_c + i as u32);
            }
            interfaces.sort_unstable();
            interfaces.dedup();
            let (mut slots, mut refs) = match self.classes.get(super_class as usize) {
                Some(s) => (s.slots as usize, s.ref_slots.clone()),
                None => (0, Vec::new()),
            };
            let mut fields = Vec::new();
            for f in &c.fields {
                if map_type(f.ty).is_none() || f.ty.kind == Kind::Void {
                    return Err(LoadError::BadSuper { class: i as u32 });
                }
                if refs.len() * 8 <= slots {
                    refs.push(0);
                }
                if f.ty.is_ref() {
                    refs[slots / 8] |= 1 << (slots % 8);
                }
                fields.push((m.str(f.name).to_string(), slots as u16));
                slots += 1;
            }
            if slots > u16::MAX as usize {
                return Err(LoadError::TooManySlots { class: i as u32 });
            }
            self.by_name.insert(name.clone(), base_c + i as u32);
            self.classes.push(Class {
                name,
                super_class,
                slots: slots as u16,
                ref_slots: refs,
                fields,
                methods: Vec::new(),
                flags: c.flags,
                package,
                interfaces,
                vtable: Vec::new(),
                itable: Vec::new(),
            });
        }

        // own methods join their classes (so imports and calls can find them)
        for (i, d) in m.methods.iter().enumerate() {
            let bad = LoadError::BadMethod {
                method: base_m + i as u32,
            };
            if d.class as usize >= own_c {
                return Err(bad);
            }
            let name = m.str(d.name).to_string();
            let cls = &mut self.classes[class_map[d.class as usize] as usize];
            if cls.methods.iter().any(|(n, _)| *n == name) {
                return Err(bad);
            }
            cls.methods.push((name, base_m + i as u32));
        }

        // local method index → global
        let mut method_map: Vec<u32> = (0..own_m as u32).map(|i| base_m + i).collect();
        for r in &m.import_methods {
            let n = m.str(r.name);
            let c = map_class(r.class).ok_or(LoadError::BadMethod { method: NONE })?;
            let found = self.find_method(c, n).filter(|&g| g < base_m);
            method_map.push(found.ok_or_else(|| {
                LoadError::MissingMethod(alloc::format!("{}.{n}", self.classes[c as usize].name))
            })?);
        }
        // field ref → slot
        let mut field_map: Vec<u16> = Vec::with_capacity(m.field_refs.len());
        for r in &m.field_refs {
            let n = m.str(r.name);
            let c = map_class(r.class).ok_or(LoadError::BadMethod { method: NONE })?;
            field_map.push(self.find_field(c, n).ok_or_else(|| {
                LoadError::MissingField(alloc::format!("{}.{n}", self.classes[c as usize].name))
            })?);
        }

        // methods: types and code to global indices
        let mut lit_map: Vec<u32> = alloc::vec![NONE; m.strings.len()];
        for (i, d) in m.methods.iter().enumerate() {
            let gi = base_m + i as u32;
            let bad = LoadError::BadMethod { method: gi };
            let params: Option<Vec<TypeRef>> = d.params.iter().map(|&t| map_type(t)).collect();
            let mut def = MethodDef {
                class: class_map[d.class as usize],
                ret: map_type(d.ret).ok_or(bad.clone())?,
                params: params.ok_or(bad.clone())?,
                // the compiler's (module-local strings): not kept
                info: Vec::new(),
                ..d.clone()
            };
            let mut literal = |s: usize| -> Option<u32> {
                let text = m.strings.get(s)?;
                if lit_map[s] == NONE {
                    lit_map[s] = self.literals.len() as u32;
                    self.literals.push(text.as_bytes().to_vec());
                }
                Some(lit_map[s])
            };
            relocate(
                &mut def.code,
                &class_map,
                &method_map,
                &field_map,
                &mut literal,
            )
            .map_err(|pc| LoadError::BadCode { method: gi, pc })?;
            for h in &mut def.handlers {
                if h.class != NONE {
                    h.class = map_class(h.class).ok_or(bad.clone())?;
                }
            }
            self.methods.push(Method {
                def,
                name: m.str(d.name).to_string(),
                native: Native::default(),
                vslot: NONE,
                origins: Vec::new(),
            });
        }
        for c in base_c..base_c + own_c as u32 {
            self.build_tables(c)?;
        }
        for gi in base_m..base_m + own_m as u32 {
            self.check_method(gi, natives)?;
        }
        crate::inline::inline_calls(self, base_m);

        if m.entry != NONE {
            if m.entry as usize >= own_c {
                return Err(LoadError::BadEntry);
            }
            self.entry = class_map[m.entry as usize];
        }
        if m.entry != NONE {
            self.permissions = m.permissions;
            self.window = m.window;
        }
        self.packages.push(Package {
            id: m.str(m.name).to_string(),
            version: m.package_version,
            label: (m.label != NONE).then(|| m.str(m.label).to_string()),
            permissions: m.permissions,
            resources: core::mem::take(&mut m.resources)
                .into_iter()
                .map(|r| (r.name, Arc::from(r.data)))
                .collect(),
        });
        Ok(())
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

    /// Same parameter and return kinds (and array dimensions)?
    fn same_signature(&self, a: u32, b: u32) -> bool {
        let (a, b) = (&self.methods[a as usize], &self.methods[b as usize]);
        let same = |x: &TypeRef, y: &TypeRef| x.kind == y.kind && x.dims == y.dims;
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

/// Rewrite a method's module-local operands to global ones. Err(pc) on an
/// undecodable instruction or an index out of range.
fn relocate(
    code: &mut [u8],
    classes: &[u32],
    methods: &[u32],
    fields: &[u16],
    literal: &mut impl FnMut(usize) -> Option<u32>,
) -> Result<(), u32> {
    let mut pc = 0;
    while pc < code.len() {
        let (fmt, _) = op::info(code[pc]).ok_or(pc as u32)?;
        let size = op::len(code, pc).ok_or(pc as u32)?;
        if pc + size > code.len() {
            return Err(pc as u32);
        }
        let patch = |code: &mut [u8], i: usize, v: Option<u32>| -> Result<(), u32> {
            let v = v.filter(|&v| v <= u16::MAX as u32).ok_or(pc as u32)?;
            code[i..i + 2].copy_from_slice(&(v as u16).to_le_bytes());
            Ok(())
        };
        let local = |code: &[u8], i: usize| u16::from_le_bytes([code[i], code[i + 1]]) as usize;
        match fmt {
            Fmt::RC => {
                let v = classes.get(local(code, pc + 2)).copied();
                patch(code, pc + 2, v)?;
            }
            Fmt::RRC => {
                let v = classes.get(local(code, pc + 3)).copied();
                patch(code, pc + 3, v)?;
            }
            Fmt::Call => {
                let v = methods.get(local(code, pc + 1)).copied();
                patch(code, pc + 1, v)?;
            }
            Fmt::RRF => {
                let v = fields.get(local(code, pc + 3)).map(|&s| s as u32);
                patch(code, pc + 3, v)?;
            }
            Fmt::RS => {
                let v = literal(local(code, pc + 2));
                patch(code, pc + 2, v)?;
            }
            _ => {}
        }
        pc += size;
    }
    Ok(())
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
            Fmt::R | Fmt::RI | Fmt::RL => reg_ok(b[0]),
            Fmt::RR | Fmt::RRF => reg_ok(b[0]) && reg_ok(b[1]),
            // `newarr`'s kinds: words, references, bytes
            Fmt::RRB => reg_ok(b[0]) && reg_ok(b[1]) && b[2] <= 2,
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
            Fmt::Call => {
                let (dst, argc) = (b[2], b[3] as usize);
                let args = &b[4..];
                p.methods.get(u16_at(0)).is_some_and(|c| {
                    let iface = p.classes[c.class as usize].is(class_flags::INTERFACE);
                    let dispatch_ok = match o {
                        op::CALL => !c.is(flags::ABSTRACT) && !iface,
                        op::CALL_VIRT => c.is(flags::VIRTUAL) && !iface,
                        _ => iface, // CALL_IFACE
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
