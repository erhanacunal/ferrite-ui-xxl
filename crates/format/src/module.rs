//! The module container: what one compilation produces and the VM loads.
//!
//! A module is an app (it has an entry class, `Program`) or a library. It
//! defines its own classes and methods and imports others by name from the
//! modules loaded before it; the loader resolves the imports and rewrites the
//! code to the loaded program's global indices (docs/bytecode.md "Linking").
//!
//! Index spaces local to a module:
//! - class `i`: own class `i` if `i < classes.len()`, else imported class
//!   `i - classes.len()` (`import_classes`);
//! - method `i`: own method `i` if `i < methods.len()`, else
//!   `import_methods[i - methods.len()]`;
//! - field operands index `field_refs` (class + name, resolved to a slot).
//!
//! Layout (little-endian):
//!
//! ```text
//! magic "FRX\0"  version u16  flags u16 (bits 0-3: an app's window, `window`)
//! name u32 (string: package id)  package version u32  entry u32 (own class or NONE)
//! label u32 (string or NONE)  permissions u32
//! requires:       count u16, each: package id u32, minimum version u32
//! strings:        count u32, each: len u16 + UTF-8 bytes
//! import classes: count u32, each: full name u32
//! import methods: count u32, each: class u32, name u32
//! field refs:     count u32, each: class u32, name u32
//! classes:        count u32, each: full name u32, super u32, flags u8,
//!                 interfaces: count u16 + class u32 each,
//!                 fields: count u16, each: name u32, flags u8, type,
//!                 consts (version 11; a version 9 / 10 module has none):
//!                 count u16, each: name u32, flags u8, kind u8, value u32
//!                 (a word: an int, a byte, a char, a bool (0 / 1) or a
//!                 float's bits; a string: its index)
//! methods:        count u32, each: class u32, name u32, flags u16, ret type,
//!                 params: count u8 + types,
//!                 declared params: count u8, each: name u32, default: tag u8
//!                 (0 none, 1 a word, 2 a string, 3 null) + value u32,
//!                 regs u16,
//!                 ref map ((regs + 7) / 8 bytes), code: len u32 + bytes,
//!                 handlers: count u16, each: start u16, end u16, target
//!                 u16, class u32 (NONE: any), reg u8
//! resources:      count u32, each: name len u16 + UTF-8, data len u32 + bytes
//! libraries:      count u32, each: name len u16 + UTF-8, data len u32 + bytes
//!                 (version 10; a version 9 module has none)
//! type = kind u8 + class u32 (a Ref's class, else NONE) + array dims u8
//! ```
//!
//! Names are string indices. `NONE` marks "no class" (no superclass, no entry,
//! a primitive type).
//!
//! A module is written as version 10 unless a class has consts: the ones
//! written before them read it as they did.

use alloc::string::String;
use alloc::vec::Vec;

pub const MAGIC: [u8; 4] = *b"FRX\0";
pub const VERSION: u16 = 11;
/// The version written for a module without consts (what a firmware before
/// them reads).
pub const VERSION_NO_CONSTS: u16 = 10;
/// The oldest version read (a module without native libraries).
pub const VERSION_MIN: u16 = 9;
pub const NONE: u32 = u32::MAX;

/// Method flags.
pub mod flags {
    pub const STATIC: u16 = 1 << 0;
    /// implemented by the host (`Namespace.Class` + method name), no code
    pub const NATIVE: u16 = 1 << 1;
    pub const CTOR: u16 = 1 << 2;
    pub const PRIVATE: u16 = 1 << 3;
    /// has a vtable slot: a new one, or the superclass's slot of the same
    /// name (an override)
    pub const VIRTUAL: u16 = 1 << 4;
    /// no code: a subclass (or an interface's implementer) provides it
    pub const ABSTRACT: u16 = 1 << 5;
}

/// Class flags.
pub mod class_flags {
    /// only abstract methods, no fields; implemented by classes
    pub const INTERFACE: u8 = 1 << 0;
    /// can't be instantiated
    pub const ABSTRACT: u8 = 1 << 1;
    /// a delegate type: an abstract class with one abstract `Invoke`
    pub const DELEGATE: u8 = 1 << 2;
}

/// Permissions an app declares (its manifest); a native method may need one.
/// Granted per process: the app's.
pub mod permissions {
    pub const INTERNET: u32 = 1 << 0;
    pub const STORAGE: u32 = 1 << 1;
    pub const LOCATION: u32 = 1 << 2;
    pub const AUDIO: u32 = 1 << 3;
    /// change device settings (WiFi, time, display)
    pub const SETTINGS: u32 = 1 << 4;
    /// install / remove packages
    pub const PACKAGES: u32 = 1 << 5;
    /// a window that isn't an app's (`window`: the status bar)
    pub const WINDOWS: u32 = 1 << 6;
    /// list the apps, start them, put one in front (`Ferrite.System`: a
    /// launcher, the status bar's buttons)
    pub const APPS: u32 = 1 << 7;
    /// every app's own files (`Ferrite.Storage`'s `/Ferrite/data/<id>/`: a file manager;
    /// Android's MANAGE_EXTERNAL_STORAGE); the shared storage is `STORAGE`'s
    pub const ALL_FILES: u32 = 1 << 8;

    /// Manifest names, by bit.
    pub const NAMES: [(&str, u32); 9] = [
        ("internet", INTERNET),
        ("storage", STORAGE),
        ("location", LOCATION),
        ("audio", AUDIO),
        ("settings", SETTINGS),
        ("packages", PACKAGES),
        ("windows", WINDOWS),
        ("apps", APPS),
        ("all_files", ALL_FILES),
    ];
    pub const ALL: u32 = (1 << NAMES.len()) - 1;

    pub fn by_name(name: &str) -> Option<u32> {
        NAMES.iter().find(|(n, _)| *n == name).map(|&(_, b)| b)
    }
}

/// What an app's window is (its manifest's `window`; the module's flags,
/// bits 0-3): where the window manager puts it and how large it is. Any
/// but [`APP`](window::APP) needs the permission `windows`.
pub mod window {
    /// the screen's size, one in front at a time
    pub const APP: u16 = 0;
    /// a strip along the top, over the app in front
    pub const STATUS_BAR: u16 = 1;
    /// the home screen: an app's size, under the apps (`System.Home()`
    /// brings it in front), not among the recent apps
    pub const LAUNCHER: u16 = 2;

    /// the flags' bits it is in
    pub const MASK: u16 = 0xf;

    /// Manifest names, by value.
    pub const NAMES: [(&str, u16); 3] = [
        ("app", APP),
        ("statusbar", STATUS_BAR),
        ("launcher", LAUNCHER),
    ];

    pub fn by_name(name: &str) -> Option<u16> {
        NAMES.iter().find(|(n, _)| *n == name).map(|&(_, v)| v)
    }

    pub fn name(v: u16) -> Option<&'static str> {
        NAMES.iter().find(|(_, w)| *w == v).map(|&(n, _)| n)
    }
}

/// A package a module needs loaded first, at least at `version`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Require {
    /// package id (string)
    pub name: u32,
    pub version: u32,
}

/// Field flags.
pub mod field_flags {
    pub const PRIVATE: u8 = 1 << 0;
    /// `event`: other classes only `+=` / `-=` it (the compiler's)
    pub const EVENT: u8 = 1 << 1;
}

/// Kind of a value: what a register, field, parameter or return holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Void = 0,
    Int = 1,
    Bool = 2,
    Float = 3,
    /// an object handle (0 = null)
    Ref = 4,
    /// a string handle
    Str = 5,
    /// a Unicode code point (`char`)
    Char = 6,
    /// 0..=255 (`byte`); a `byte[]` packs four to a word
    Byte = 7,
}

impl Kind {
    pub fn from_u8(b: u8) -> Option<Kind> {
        Some(match b {
            0 => Kind::Void,
            1 => Kind::Int,
            2 => Kind::Bool,
            3 => Kind::Float,
            4 => Kind::Ref,
            5 => Kind::Str,
            6 => Kind::Char,
            7 => Kind::Byte,
            _ => return None,
        })
    }
}

/// A declared type: its (element) kind, for a reference its class (local
/// index), and its array dimensions (`int[][]`: Int, 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TypeRef {
    pub kind: Kind,
    pub class: u32,
    pub dims: u8,
}

impl TypeRef {
    pub const VOID: TypeRef = TypeRef {
        kind: Kind::Void,
        class: NONE,
        dims: 0,
    };

    pub fn prim(kind: Kind) -> TypeRef {
        TypeRef {
            kind,
            class: NONE,
            dims: 0,
        }
    }

    pub fn class(class: u32) -> TypeRef {
        TypeRef {
            kind: Kind::Ref,
            class,
            dims: 0,
        }
    }

    /// Does a register / slot of this type hold a handle?
    pub fn is_ref(self) -> bool {
        self.dims > 0 || matches!(self.kind, Kind::Ref | Kind::Str)
    }

    /// An object reference (not an array or a string)?
    pub fn is_object(self) -> bool {
        self.dims == 0 && self.kind == Kind::Ref
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FieldDef {
    pub name: u32,
    pub flags: u8,
    pub ty: TypeRef,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClassDef {
    /// full name (`Namespace.Class`)
    pub name: u32,
    /// local class index or NONE
    pub super_class: u32,
    pub flags: u8,
    /// interfaces it implements (an interface: those it extends), local
    pub interfaces: Vec<u32>,
    /// own fields; slots continue after the superclass's
    pub fields: Vec<FieldDef>,
    /// its `const`s: for a compiler using the module, which puts their
    /// values where they are used. The loader drops them.
    pub consts: Vec<ConstDef>,
}

/// A `const`: its name, flags (`field_flags::PRIVATE`), kind (`Int`,
/// `Bool`, `Float`, `Str`, `Char`, `Byte`) and value: the word, or for a
/// `Str` the string's index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConstDef {
    pub name: u32,
    pub flags: u8,
    pub kind: Kind,
    pub value: u32,
}

impl ClassDef {
    pub fn is(&self, flag: u8) -> bool {
        self.flags & flag != 0
    }
}

/// A reference to a method or field of a (local) class, by name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemberRef {
    pub class: u32,
    pub name: u32,
}

/// What a declared parameter (the receiver isn't one) is called, and what
/// it is in a call that leaves it out: for a compiler calling into the
/// module (named and optional arguments). The loader drops them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParamInfo {
    pub name: u32,
    pub default: ParamDefault,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParamDefault {
    /// the argument must be given
    None,
    /// an int, a char, a bool (0 / 1) or a float's bits, by the
    /// parameter's type
    Word(u32),
    /// a string of the module
    Str(u32),
    Null,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MethodDef {
    /// own class (local index)
    pub class: u32,
    pub name: u32,
    pub flags: u16,
    pub ret: TypeRef,
    /// an instance method's first parameter is its receiver
    pub params: Vec<TypeRef>,
    /// the declared parameters' names and defaults: all of them, or none
    /// (a module that doesn't say)
    pub info: Vec<ParamInfo>,
    /// registers the frame needs (the parameters are the first ones)
    pub regs: u16,
    /// bit `r` set = register `r` holds a reference
    pub ref_regs: Vec<u8>,
    pub code: Vec<u8>,
    /// where an exception thrown in the code goes, searched in order
    pub handlers: Vec<Handler>,
}

/// A `catch`: an exception thrown by an instruction in `start..end` (code
/// offsets) that is a `class` (local index; `NONE`: any) goes into
/// register `reg`, and the code goes on at `target`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Handler {
    pub start: u16,
    pub end: u16,
    pub target: u16,
    pub class: u32,
    pub reg: u8,
}

impl MethodDef {
    pub fn is(&self, flag: u16) -> bool {
        self.flags & flag != 0
    }

    pub fn is_ref_reg(&self, r: usize) -> bool {
        self.ref_regs
            .get(r / 8)
            .is_some_and(|b| b & (1 << (r % 8)) != 0)
    }
}

/// A file of the package (`res/NAME`: images and the like; `lib/NAME`: a native library),
/// carried as is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Resource {
    /// its path under `res/`, `/`-separated (`photo.jpg`, `icons/home.png`)
    pub name: String,
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Module {
    /// package id (`com.example.hello`, `ferrite.framework`)
    pub name: u32,
    pub package_version: u32,
    pub strings: Vec<String>,
    /// full names of classes defined by earlier modules
    pub import_classes: Vec<u32>,
    pub import_methods: Vec<MemberRef>,
    pub field_refs: Vec<MemberRef>,
    pub classes: Vec<ClassDef>,
    pub methods: Vec<MethodDef>,
    /// the `Program` class (own), or NONE for a library
    pub entry: u32,
    /// display name (string) or NONE
    pub label: u32,
    /// `permissions` bits an app asks for (a library: 0)
    pub permissions: u32,
    /// an app's [`window`] (a library: 0)
    pub window: u16,
    /// packages it imports from (or declared it needs), with minimum versions
    pub requires: Vec<Require>,
    /// its files, by name
    pub resources: Vec<Resource>,
    /// its native libraries (`lib/*.so`: ARM ELF shared objects), by file name; bound to its
    /// classes' `extern` methods by the runtime in user mode (docs/plan.md, "Native libraries")
    pub libraries: Vec<Resource>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadError {
    Magic,
    Version,
    Truncated,
    Utf8,
    Kind,
    /// bytes left after the last section
    Trailing,
}

impl Module {
    pub fn str(&self, i: u32) -> &str {
        self.strings.get(i as usize).map_or("?", |s| s.as_str())
    }

    /// Full name of local class `c` (own or imported).
    pub fn class_name(&self, c: u32) -> &str {
        let n = self.classes.len();
        match c as usize {
            i if i < n => self.str(self.classes[i].name),
            i => self.import_classes.get(i - n).map_or("?", |&s| self.str(s)),
        }
    }

    /// Class and name of local method `m` (own or imported).
    pub fn method_ref(&self, m: u32) -> Option<MemberRef> {
        let n = self.methods.len();
        match m as usize {
            i if i < n => Some(MemberRef {
                class: self.methods[i].class,
                name: self.methods[i].name,
            }),
            i => self.import_methods.get(i - n).copied(),
        }
    }

    pub fn write(&self) -> Vec<u8> {
        let mut w = Vec::new();
        w.extend_from_slice(&MAGIC);
        let consts = self.classes.iter().any(|c| !c.consts.is_empty());
        put16(&mut w, if consts { VERSION } else { VERSION_NO_CONSTS });
        put16(&mut w, self.window & window::MASK);
        put32(&mut w, self.name);
        put32(&mut w, self.package_version);
        put32(&mut w, self.entry);
        put32(&mut w, self.label);
        put32(&mut w, self.permissions);
        put16(&mut w, self.requires.len() as u16);
        for r in &self.requires {
            put32(&mut w, r.name);
            put32(&mut w, r.version);
        }
        put32(&mut w, self.strings.len() as u32);
        for s in &self.strings {
            put16(&mut w, s.len() as u16);
            w.extend_from_slice(s.as_bytes());
        }
        put32(&mut w, self.import_classes.len() as u32);
        for &c in &self.import_classes {
            put32(&mut w, c);
        }
        for refs in [&self.import_methods, &self.field_refs] {
            put32(&mut w, refs.len() as u32);
            for r in refs.iter() {
                put32(&mut w, r.class);
                put32(&mut w, r.name);
            }
        }
        put32(&mut w, self.classes.len() as u32);
        for c in &self.classes {
            put32(&mut w, c.name);
            put32(&mut w, c.super_class);
            w.push(c.flags);
            put16(&mut w, c.interfaces.len() as u16);
            for &i in &c.interfaces {
                put32(&mut w, i);
            }
            put16(&mut w, c.fields.len() as u16);
            for f in &c.fields {
                put32(&mut w, f.name);
                w.push(f.flags);
                put_type(&mut w, f.ty);
            }
            if consts {
                put16(&mut w, c.consts.len() as u16);
                for k in &c.consts {
                    put32(&mut w, k.name);
                    w.push(k.flags);
                    w.push(k.kind as u8);
                    put32(&mut w, k.value);
                }
            }
        }
        put32(&mut w, self.methods.len() as u32);
        for m in &self.methods {
            put32(&mut w, m.class);
            put32(&mut w, m.name);
            put16(&mut w, m.flags);
            put_type(&mut w, m.ret);
            w.push(m.params.len() as u8);
            for &p in &m.params {
                put_type(&mut w, p);
            }
            w.push(m.info.len() as u8);
            for i in &m.info {
                put32(&mut w, i.name);
                let (tag, value) = match i.default {
                    ParamDefault::None => (0, 0),
                    ParamDefault::Word(v) => (1, v),
                    ParamDefault::Str(v) => (2, v),
                    ParamDefault::Null => (3, 0),
                };
                w.push(tag);
                put32(&mut w, value);
            }
            put16(&mut w, m.regs);
            w.extend_from_slice(&m.ref_regs);
            put32(&mut w, m.code.len() as u32);
            w.extend_from_slice(&m.code);
            put16(&mut w, m.handlers.len() as u16);
            for h in &m.handlers {
                put16(&mut w, h.start);
                put16(&mut w, h.end);
                put16(&mut w, h.target);
                put32(&mut w, h.class);
                w.push(h.reg);
            }
        }
        for files in [&self.resources, &self.libraries] {
            put32(&mut w, files.len() as u32);
            for r in files {
                put16(&mut w, r.name.len() as u16);
                w.extend_from_slice(r.name.as_bytes());
                put32(&mut w, r.data.len() as u32);
                w.extend_from_slice(&r.data);
            }
        }
        w
    }

    pub fn read(b: &[u8]) -> Result<Module, ReadError> {
        let mut r = Reader { b, at: 0 };
        if r.bytes(4)? != MAGIC {
            return Err(ReadError::Magic);
        }
        let version = r.u16()?;
        if !(VERSION_MIN..=VERSION).contains(&version) {
            return Err(ReadError::Version);
        }
        let flags = r.u16()?;
        if flags & !window::MASK != 0 {
            return Err(ReadError::Version);
        }
        let mut m = Module {
            window: flags,
            name: r.u32()?,
            package_version: r.u32()?,
            entry: r.u32()?,
            label: r.u32()?,
            permissions: r.u32()?,
            ..Module::default()
        };
        for _ in 0..r.u16()? {
            m.requires.push(Require {
                name: r.u32()?,
                version: r.u32()?,
            });
        }
        for _ in 0..r.u32()? {
            let n = r.u16()? as usize;
            let s = core::str::from_utf8(r.bytes(n)?).map_err(|_| ReadError::Utf8)?;
            m.strings.push(String::from(s));
        }
        for _ in 0..r.u32()? {
            m.import_classes.push(r.u32()?);
        }
        for _ in 0..r.u32()? {
            m.import_methods.push(MemberRef {
                class: r.u32()?,
                name: r.u32()?,
            });
        }
        for _ in 0..r.u32()? {
            m.field_refs.push(MemberRef {
                class: r.u32()?,
                name: r.u32()?,
            });
        }
        for _ in 0..r.u32()? {
            let name = r.u32()?;
            let super_class = r.u32()?;
            let flags = r.u8()?;
            let mut interfaces = Vec::new();
            for _ in 0..r.u16()? {
                interfaces.push(r.u32()?);
            }
            let mut fields = Vec::new();
            for _ in 0..r.u16()? {
                fields.push(FieldDef {
                    name: r.u32()?,
                    flags: r.u8()?,
                    ty: r.ty()?,
                });
            }
            let mut consts = Vec::new();
            if version >= 11 {
                for _ in 0..r.u16()? {
                    let name = r.u32()?;
                    let flags = r.u8()?;
                    let kind = Kind::from_u8(r.u8()?)
                        .filter(|k| !matches!(k, Kind::Void | Kind::Ref))
                        .ok_or(ReadError::Kind)?;
                    consts.push(ConstDef {
                        name,
                        flags,
                        kind,
                        value: r.u32()?,
                    });
                }
            }
            m.classes.push(ClassDef {
                name,
                super_class,
                flags,
                interfaces,
                fields,
                consts,
            });
        }
        for _ in 0..r.u32()? {
            let class = r.u32()?;
            let name = r.u32()?;
            let flags = r.u16()?;
            let ret = r.ty()?;
            let mut params = Vec::new();
            for _ in 0..r.u8()? {
                params.push(r.ty()?);
            }
            let mut info = Vec::new();
            for _ in 0..r.u8()? {
                let name = r.u32()?;
                let (tag, value) = (r.u8()?, r.u32()?);
                let default = match tag {
                    0 => ParamDefault::None,
                    1 => ParamDefault::Word(value),
                    2 => ParamDefault::Str(value),
                    3 => ParamDefault::Null,
                    _ => return Err(ReadError::Kind),
                };
                info.push(ParamInfo { name, default });
            }
            let regs = r.u16()?;
            let ref_regs = r.bytes(regs.div_ceil(8) as usize)?.to_vec();
            let n = r.u32()? as usize;
            let code = r.bytes(n)?.to_vec();
            let mut handlers = Vec::new();
            for _ in 0..r.u16()? {
                handlers.push(Handler {
                    start: r.u16()?,
                    end: r.u16()?,
                    target: r.u16()?,
                    class: r.u32()?,
                    reg: r.u8()?,
                });
            }
            m.methods.push(MethodDef {
                class,
                name,
                flags,
                ret,
                params,
                info,
                regs,
                ref_regs,
                code,
                handlers,
            });
        }
        m.resources = r.files()?;
        if version >= 10 {
            m.libraries = r.files()?;
        }
        if r.at != b.len() {
            return Err(ReadError::Trailing);
        }
        Ok(m)
    }
}

fn put16(w: &mut Vec<u8>, v: u16) {
    w.extend_from_slice(&v.to_le_bytes());
}

fn put32(w: &mut Vec<u8>, v: u32) {
    w.extend_from_slice(&v.to_le_bytes());
}

fn put_type(w: &mut Vec<u8>, t: TypeRef) {
    w.push(t.kind as u8);
    put32(w, t.class);
    w.push(t.dims);
}

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn bytes(&mut self, n: usize) -> Result<&'a [u8], ReadError> {
        let end = self.at.checked_add(n).ok_or(ReadError::Truncated)?;
        let s = self.b.get(self.at..end).ok_or(ReadError::Truncated)?;
        self.at += n;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, ReadError> {
        Ok(self.bytes(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, ReadError> {
        let s = self.bytes(2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }
    fn u32(&mut self) -> Result<u32, ReadError> {
        let s = self.bytes(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }
    /// Files: a count, each a name and its bytes.
    fn files(&mut self) -> Result<Vec<Resource>, ReadError> {
        let mut out = Vec::new();
        for _ in 0..self.u32()? {
            let n = self.u16()? as usize;
            let name = core::str::from_utf8(self.bytes(n)?).map_err(|_| ReadError::Utf8)?;
            let n = self.u32()? as usize;
            out.push(Resource {
                name: String::from(name),
                data: self.bytes(n)?.to_vec(),
            });
        }
        Ok(out)
    }
    fn ty(&mut self) -> Result<TypeRef, ReadError> {
        let kind = Kind::from_u8(self.u8()?).ok_or(ReadError::Kind)?;
        Ok(TypeRef {
            kind,
            class: self.u32()?,
            dims: self.u8()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn round_trip() {
        let m = Module {
            name: 3,
            package_version: 7,
            strings: vec![
                "App.Program".into(),
                "Main".into(),
                "x".into(),
                "com.example".into(),
                "Ferrite.Debug".into(),
            ],
            import_classes: vec![4],
            import_methods: vec![MemberRef { class: 1, name: 1 }],
            field_refs: vec![MemberRef { class: 0, name: 2 }],
            classes: vec![ClassDef {
                name: 0,
                super_class: NONE,
                flags: class_flags::ABSTRACT,
                interfaces: vec![1],
                fields: vec![FieldDef {
                    name: 2,
                    flags: field_flags::PRIVATE,
                    ty: TypeRef {
                        kind: Kind::Ref,
                        class: 1,
                        dims: 2,
                    },
                }],
                consts: vec![
                    ConstDef {
                        name: 2,
                        flags: 0,
                        kind: Kind::Float,
                        value: 1.5f32.to_bits(),
                    },
                    ConstDef {
                        name: 1,
                        flags: field_flags::PRIVATE,
                        kind: Kind::Str,
                        value: 3,
                    },
                ],
            }],
            methods: vec![MethodDef {
                class: 0,
                name: 1,
                flags: 0,
                ret: TypeRef::VOID,
                params: vec![TypeRef::class(0)],
                info: vec![ParamInfo {
                    name: 1,
                    default: ParamDefault::Word(7),
                }],
                regs: 9,
                ref_regs: vec![1, 0],
                handlers: vec![Handler {
                    start: 0,
                    end: 1,
                    target: 1,
                    class: NONE,
                    reg: 0,
                }],
                code: vec![crate::op::RET_VOID],
            }],
            entry: 0,
            label: 3,
            permissions: permissions::INTERNET | permissions::AUDIO,
            window: window::STATUS_BAR,
            requires: vec![Require {
                name: 3,
                version: 2,
            }],
            resources: vec![Resource {
                name: "icons/a.png".into(),
                data: vec![1, 2, 3],
            }],
            libraries: vec![Resource {
                name: "libdemo.so".into(),
                data: vec![0x7f, b'E', b'L', b'F'],
            }],
        };
        let bytes = m.write();
        assert_eq!(bytes[4..6], VERSION.to_le_bytes());
        assert_eq!(Module::read(&bytes), Ok(m.clone()));
        // no consts: version 10, as a firmware before them reads it
        let mut plain = m.clone();
        plain.classes[0].consts.clear();
        let bytes = plain.write();
        assert_eq!(bytes[4..6], VERSION_NO_CONSTS.to_le_bytes());
        assert_eq!(Module::read(&bytes), Ok(plain.clone()));
        // a const of a kind that has no value
        let mut bad = m.write();
        let at = bad.windows(4).position(|w| w == 1.5f32.to_bits().to_le_bytes()).unwrap();
        bad[at - 1] = Kind::Ref as u8;
        assert_eq!(Module::read(&bad), Err(ReadError::Kind));
        // a version 9 module (as installed before native libraries): none
        let m = plain;
        let mut old = Module { libraries: vec![], ..m.clone() }.write();
        old.truncate(old.len() - 4);
        old[4..6].copy_from_slice(&9u16.to_le_bytes());
        assert_eq!(Module::read(&old), Ok(Module { libraries: vec![], ..m.clone() }));
        old[4..6].copy_from_slice(&8u16.to_le_bytes());
        assert_eq!(Module::read(&old), Err(ReadError::Version));
        assert_eq!(m.class_name(1), "Ferrite.Debug");
        assert_eq!(m.method_ref(1), Some(MemberRef { class: 1, name: 1 }));
    }
}
