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
//! - field operands index `field_refs` (class + name, resolved to a slot);
//! - classes go on past the imports with `insts` (a generic class and its
//!   type arguments: `List<int>`), methods with `method_insts` (a generic
//!   method and its type arguments): version 12 (docs/generics.md);
//! - `types` operands (`type`, `newt`) index `types`: version 13.
//!
//! Layout (little-endian):
//!
//! ```text
//! magic "FRX\0"  version u16  flags u16 (bits 0-3: an app's window, `window`)
//! name u32 (string: package id)  package version u32  entry u32 (own class or NONE)
//! label u32 (string or NONE)  permissions u32
//! reasons:        (version 15) a string u32 for each permission bit set,
//!                 lowest first: why the app asks for it (for the user)
//! requires:       count u16, each: package id u32, minimum version u32
//! strings:        count u32, each: len u16 + UTF-8 bytes
//! import classes: count u32, each: full name u32
//! import methods: count u32, each: class u32, name u32
//! field refs:     count u32, each: class u32, name u32
//! insts:          (version 12) count u32, each: class u32, args count u8 + types
//! method insts:   (version 12) count u32, each: method u32, args count u8 + types
//! types:          (version 13) count u32, each: tuple u8 (0 / 1), count u8 + types
//! classes:        count u32, each: full name u32, super u32, flags u8,
//!                 interfaces: count u16 + class u32 each,
//!                 fields: count u16, each: name u32, flags u8, type,
//!                 consts (version 11; a version 9 / 10 module has none):
//!                 count u16, each: name u32, flags u8, kind u8, value u32
//!                 (a word: an int, a byte, a char, a bool (0 / 1) or a
//!                 float's bits; a string: its index),
//!                 type params (version 12)
//! methods:        count u32, each: class u32, name u32, flags u16, ret type,
//!                 params: count u8 + types,
//!                 declared params: count u8, each: name u32, default: tag u8
//!                 (0 none, 1 a word, 2 a string, 3 null) + value u32,
//!                 regs u16,
//!                 ref map ((regs + 7) / 8 bytes), code: len u32 + bytes,
//!                 handlers: count u16, each: start u16, end u16, target
//!                 u16, class u32 (NONE: any), reg u8,
//!                 type params (version 12), param regs (version 12):
//!                 count u8, each: reg u8, param u8,
//!                 source (version 14): file u32 (a string; NONE: none),
//!                 lines: len u16 + bytes ([`lines`]: where each line's code
//!                 starts)
//! resources:      count u32, each: name len u16 + UTF-8, data len u32 + bytes
//! libraries:      count u32, each: name len u16 + UTF-8, data len u32 + bytes
//!                 (version 10; a version 9 module has none)
//! type = kind u8 + class u32 (a Ref's class, a Param's index, else NONE) + array dims u8
//! type params = count u8, each: flags u8, bounds count u8 + types
//! ```
//!
//! Names are string indices. `NONE` marks "no class" (no superclass, no entry,
//! a primitive type).
//!
//! A module is written as version 10 unless a class has consts (11) or it
//! has generics (13; 12 had no `types`) or its methods' lines (14) or its
//! permissions' reasons (15): the ones written before them read it as they
//! did.

use alloc::string::String;
use alloc::vec::Vec;

pub const MAGIC: [u8; 4] = *b"FRX\0";
pub const VERSION: u16 = 15;
/// The version written for a module without its permissions' reasons.
pub const VERSION_NO_REASONS: u16 = 14;
/// The version written for a module without its methods' lines.
pub const VERSION_NO_LINES: u16 = 13;
/// The version written for a module without generics.
pub const VERSION_NO_GENERICS: u16 = 11;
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
    /// post notifications (`Ferrite.Notifications`; Android's POST_NOTIFICATIONS): without it
    /// an app's are not shown
    pub const NOTIFICATIONS: u32 = 1 << 9;
    /// turn the device off or restart it (`Ferrite.PowerManager`; Android's REBOOT): the
    /// status bar's power menu
    pub const POWER: u32 = 1 << 10;

    /// Manifest names, by bit.
    pub const NAMES: [(&str, u32); 11] = [
        ("internet", INTERNET),
        ("storage", STORAGE),
        ("location", LOCATION),
        ("audio", AUDIO),
        ("settings", SETTINGS),
        ("packages", PACKAGES),
        ("windows", WINDOWS),
        ("apps", APPS),
        ("all_files", ALL_FILES),
        ("notifications", NOTIFICATIONS),
        ("power", POWER),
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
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
    /// a type parameter (version 12): `TypeRef::class` is its index, with
    /// `PARAM_METHOD` for a method's own (docs/generics.md)
    Param = 8,
}

/// In a type parameter's index (a `Param`'s class, a placeholder's
/// operand, a param register's): the method's own, not its class's.
pub const PARAM_METHOD: u8 = 0x80;

/// A type parameter's flags.
pub mod param_flags {
    /// `where T : class`: a reference type argument only
    pub const CLASS: u8 = 1 << 0;
    /// `out T` (an interface's or a delegate's): covariant, a
    /// `IEnumerable<Button>` is a `IEnumerable<View>`
    pub const OUT: u8 = 1 << 1;
    /// `in T`: contravariant, an `Action<View>` is an `Action<Button>`
    pub const IN: u8 = 1 << 2;
}

/// A type parameter of a generic class or method: its constraints (the
/// loader keeps `CLASS`; the bounds are a compiler's).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TypeParam {
    pub flags: u8,
    /// a class, interfaces it must be, extend or implement (local types)
    pub bounds: Vec<TypeRef>,
}

/// A generic class and its type arguments (`List<int>`, `List<T>` inside
/// another generic): a local class index past the imports names one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inst {
    /// the generic class (local: own or imported)
    pub class: u32,
    pub args: Vec<TypeRef>,
}

/// A generic method and its type arguments: a local method index past the
/// imports names one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MethodInst {
    /// the generic method (local: own, or an import naming it by its class
    /// and name)
    pub method: u32,
    pub args: Vec<TypeRef>,
}

/// A type as the code asks for it at run time (`type`, `newt`; version
/// 13, docs/generics.md "Types at run time"): one type, or a generic
/// method's type arguments together (`tuple`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TypeList {
    pub tuple: bool,
    pub items: Vec<TypeRef>,
}

/// What a generic body's code depends on in a type argument
/// (docs/generics.md, "Shapes"): one body per shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum Shape {
    /// a class, interface, delegate or array: a traced handle
    Ref = 0,
    /// a string: traced, `==` by content
    Str = 1,
    Int = 2,
    Bool = 3,
    Char = 4,
    Float = 5,
    /// a `T[]` is packed
    Byte = 6,
}

impl Shape {
    pub const ALL: [Shape; 7] = [
        Shape::Ref,
        Shape::Str,
        Shape::Int,
        Shape::Bool,
        Shape::Char,
        Shape::Float,
        Shape::Byte,
    ];

    pub fn from_u8(b: u8) -> Option<Shape> {
        Shape::ALL.get(b as usize).copied()
    }

    /// The shape of a type that isn't a parameter (None: `void`, a
    /// parameter).
    pub fn of(t: TypeRef) -> Option<Shape> {
        if t.dims > 0 {
            return (t.kind != Kind::Void).then_some(Shape::Ref);
        }
        Some(match t.kind {
            Kind::Ref => Shape::Ref,
            Kind::Str => Shape::Str,
            Kind::Int => Shape::Int,
            Kind::Bool => Shape::Bool,
            Kind::Char => Shape::Char,
            Kind::Float => Shape::Float,
            Kind::Byte => Shape::Byte,
            Kind::Void | Kind::Param => return None,
        })
    }

    /// The kind a value of this shape has.
    pub fn kind(self) -> Kind {
        match self {
            Shape::Ref => Kind::Ref,
            Shape::Str => Kind::Str,
            Shape::Int => Kind::Int,
            Shape::Bool => Kind::Bool,
            Shape::Char => Kind::Char,
            Shape::Float => Kind::Float,
            Shape::Byte => Kind::Byte,
        }
    }

    /// Does a value of this shape hold a handle?
    pub fn is_ref(self) -> bool {
        matches!(self, Shape::Ref | Shape::Str)
    }

    /// Its name in an instantiation's (`List<int>`, `List<ref>`).
    pub fn name(self) -> &'static str {
        match self {
            Shape::Ref => "ref",
            Shape::Str => "string",
            Shape::Int => "int",
            Shape::Bool => "bool",
            Shape::Char => "char",
            Shape::Float => "float",
            Shape::Byte => "byte",
        }
    }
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
            8 => Kind::Param,
            _ => return None,
        })
    }
}

/// A declared type: its (element) kind, for a reference its class (local
/// index), and its array dimensions (`int[][]`: Int, 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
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
    /// a generic class's (none: not generic)
    pub type_params: Vec<TypeParam>,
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
    /// a generic method's own (none: not generic)
    pub type_params: Vec<TypeParam>,
    /// (register, type parameter): the registers whose kind is a type
    /// parameter's (`PARAM_METHOD` for the method's own); the loader marks
    /// them as references in the instantiations of reference shapes
    pub param_regs: Vec<(u8, u8)>,
    /// the source file its code came from (a string; `NONE`: not said)
    pub source: u32,
    /// where each line's code starts ([`lines`]; empty: not said)
    pub lines: Vec<u8>,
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
    /// The source line of the instruction at `pc` (the module's offset), if the module says.
    pub fn line_at(&self, pc: u32) -> Option<u32> {
        lines::at(&self.lines, pc)
    }

    pub fn is(&self, flag: u16) -> bool {
        self.flags & flag != 0
    }

    pub fn is_ref_reg(&self, r: usize) -> bool {
        self.ref_regs
            .get(r / 8)
            .is_some_and(|b| b & (1 << (r % 8)) != 0)
    }
}

/// A method's lines: where the code of each source line starts, as pairs
/// (code offset, line) in the order of their offsets, each one the
/// difference from the one before (the first's from (0, 0)): the offset's
/// unsigned, the line's signed (zigzag), both LEB128.
pub mod lines {
    use alloc::vec::Vec;

    /// `pairs` (offset, line), offsets in order, written.
    pub fn encode(pairs: &[(u32, u32)]) -> Vec<u8> {
        let mut w = Vec::new();
        let (mut pc, mut line) = (0u32, 0u32);
        for &(p, l) in pairs {
            put(&mut w, p.wrapping_sub(pc));
            let d = l.wrapping_sub(line) as i32;
            put(&mut w, ((d << 1) ^ (d >> 31)) as u32);
            (pc, line) = (p, l);
        }
        w
    }

    /// The pairs back (None: malformed).
    pub fn decode(b: &[u8]) -> Option<Vec<(u32, u32)>> {
        let mut out = Vec::new();
        let (mut at, mut pc, mut line) = (0, 0u32, 0u32);
        while at < b.len() {
            pc = pc.checked_add(get(b, &mut at)?)?;
            let z = get(b, &mut at)?;
            let d = ((z >> 1) as i32) ^ -((z & 1) as i32);
            line = line.wrapping_add(d as u32);
            out.push((pc, line));
        }
        Some(out)
    }

    /// The line of the code at `pc`: the last pair's at or before it.
    pub fn at(b: &[u8], pc: u32) -> Option<u32> {
        let mut found = None;
        let (mut at, mut p, mut line) = (0, 0u32, 0u32);
        while at < b.len() {
            p = p.checked_add(get(b, &mut at)?)?;
            let z = get(b, &mut at)?;
            line = line.wrapping_add((((z >> 1) as i32) ^ -((z & 1) as i32)) as u32);
            if p > pc {
                break;
            }
            found = Some(line);
        }
        found
    }

    fn put(w: &mut Vec<u8>, mut v: u32) {
        while v >= 0x80 {
            w.push(v as u8 | 0x80);
            v >>= 7;
        }
        w.push(v as u8);
    }

    fn get(b: &[u8], at: &mut usize) -> Option<u32> {
        let mut v = 0u32;
        for shift in (0..35).step_by(7) {
            let byte = *b.get(*at)?;
            *at += 1;
            v |= ((byte & 0x7f) as u32).checked_shl(shift)?;
            if byte & 0x80 == 0 {
                return Some(v);
            }
        }
        None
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
    /// instantiated generic classes: local classes past the imports
    pub insts: Vec<Inst>,
    /// instantiated generic methods: local methods past the imports
    pub method_insts: Vec<MethodInst>,
    /// the types its code asks for at run time
    pub types: Vec<TypeList>,
    pub classes: Vec<ClassDef>,
    pub methods: Vec<MethodDef>,
    /// the `Program` class (own), or NONE for a library
    pub entry: u32,
    /// display name (string) or NONE
    pub label: u32,
    /// `permissions` bits an app asks for (a library: 0)
    pub permissions: u32,
    /// why it asks for each (a string), one per bit set, lowest first
    /// (version 15; an older module: none, and the loader refuses its
    /// permissions)
    pub reasons: Vec<u32>,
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

    /// Full name of local class `c` (own or imported; an instantiation's:
    /// its generic class's).
    pub fn class_name(&self, c: u32) -> &str {
        let n = self.classes.len();
        let k = n + self.import_classes.len();
        match c as usize {
            i if i < n => self.str(self.classes[i].name),
            i if i < k => self.str(self.import_classes[i - n]),
            i => match self.insts.get(i - k) {
                Some(t) if (t.class as usize) < k => self.class_name(t.class),
                _ => "?",
            },
        }
    }

    /// Class and name of local method `m` (own or imported; an
    /// instantiation's: its generic method's).
    pub fn method_ref(&self, m: u32) -> Option<MemberRef> {
        let n = self.methods.len();
        let k = n + self.import_methods.len();
        match m as usize {
            i if i < n => Some(MemberRef {
                class: self.methods[i].class,
                name: self.methods[i].name,
            }),
            i if i < k => self.import_methods.get(i - n).copied(),
            i => match self.method_insts.get(i - k) {
                Some(t) if (t.method as usize) < k => self.method_ref(t.method),
                _ => None,
            },
        }
    }

    /// Has it generics (type parameters, instantiations): version 12?
    pub fn has_generics(&self) -> bool {
        !self.insts.is_empty()
            || !self.method_insts.is_empty()
            || !self.types.is_empty()
            || self.classes.iter().any(|c| !c.type_params.is_empty())
            || self
                .methods
                .iter()
                .any(|m| !m.type_params.is_empty() || !m.param_regs.is_empty())
    }

    pub fn write(&self) -> Vec<u8> {
        let mut w = Vec::new();
        w.extend_from_slice(&MAGIC);
        let reasons = !self.reasons.is_empty();
        let lines = reasons || self.methods.iter().any(|m| m.source != NONE || !m.lines.is_empty());
        let generics = lines || self.has_generics();
        let consts = generics || self.classes.iter().any(|c| !c.consts.is_empty());
        put16(
            &mut w,
            match (reasons, lines, generics, consts) {
                (true, ..) => VERSION,
                (false, true, ..) => VERSION_NO_REASONS,
                (false, false, true, _) => VERSION_NO_LINES,
                (false, false, false, true) => VERSION_NO_GENERICS,
                _ => VERSION_NO_CONSTS,
            },
        );
        put16(&mut w, self.window & window::MASK);
        put32(&mut w, self.name);
        put32(&mut w, self.package_version);
        put32(&mut w, self.entry);
        put32(&mut w, self.label);
        put32(&mut w, self.permissions);
        if reasons {
            // (one a bit: the loader checks their count)
            for &r in &self.reasons {
                put32(&mut w, r);
            }
        }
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
        if generics {
            put32(&mut w, self.insts.len() as u32);
            for t in &self.insts {
                put32(&mut w, t.class);
                put_types(&mut w, &t.args);
            }
            put32(&mut w, self.method_insts.len() as u32);
            for t in &self.method_insts {
                put32(&mut w, t.method);
                put_types(&mut w, &t.args);
            }
            put32(&mut w, self.types.len() as u32);
            for t in &self.types {
                w.push(t.tuple as u8);
                put_types(&mut w, &t.items);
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
            if generics {
                put_params(&mut w, &c.type_params);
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
            if generics {
                put_params(&mut w, &m.type_params);
                w.push(m.param_regs.len() as u8);
                for &(r, p) in &m.param_regs {
                    w.push(r);
                    w.push(p);
                }
            }
            if lines {
                put32(&mut w, m.source);
                put16(&mut w, m.lines.len() as u16);
                w.extend_from_slice(&m.lines);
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
        if version > VERSION_NO_REASONS {
            for _ in 0..m.permissions.count_ones() {
                m.reasons.push(r.u32()?);
            }
        }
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
        if version >= 12 {
            for _ in 0..r.u32()? {
                let class = r.u32()?;
                m.insts.push(Inst {
                    class,
                    args: r.types()?,
                });
            }
            for _ in 0..r.u32()? {
                let method = r.u32()?;
                m.method_insts.push(MethodInst {
                    method,
                    args: r.types()?,
                });
            }
        }
        if version >= 13 {
            for _ in 0..r.u32()? {
                let tuple = match r.u8()? {
                    0 => false,
                    1 => true,
                    _ => return Err(ReadError::Kind),
                };
                m.types.push(TypeList {
                    tuple,
                    items: r.types()?,
                });
            }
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
            let type_params = if version >= 12 { r.params()? } else { Vec::new() };
            m.classes.push(ClassDef {
                name,
                super_class,
                flags,
                interfaces,
                fields,
                consts,
                type_params,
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
            let (mut type_params, mut param_regs) = (Vec::new(), Vec::new());
            if version >= 12 {
                type_params = r.params()?;
                for _ in 0..r.u8()? {
                    param_regs.push((r.u8()?, r.u8()?));
                }
            }
            let (mut source, mut lines) = (NONE, Vec::new());
            if version >= 14 {
                source = r.u32()?;
                let n = r.u16()? as usize;
                lines = r.bytes(n)?.to_vec();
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
                type_params,
                param_regs,
                source,
                lines,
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

fn put_types(w: &mut Vec<u8>, ts: &[TypeRef]) {
    w.push(ts.len() as u8);
    for &t in ts {
        put_type(w, t);
    }
}

fn put_params(w: &mut Vec<u8>, ps: &[TypeParam]) {
    w.push(ps.len() as u8);
    for p in ps {
        w.push(p.flags);
        put_types(w, &p.bounds);
    }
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
    fn types(&mut self) -> Result<Vec<TypeRef>, ReadError> {
        let n = self.u8()?;
        (0..n).map(|_| self.ty()).collect()
    }
    fn params(&mut self) -> Result<Vec<TypeParam>, ReadError> {
        let n = self.u8()?;
        (0..n)
            .map(|_| {
                Ok(TypeParam {
                    flags: self.u8()?,
                    bounds: self.types()?,
                })
            })
            .collect()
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
                type_params: vec![],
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
                type_params: vec![],
                param_regs: vec![],
                source: NONE,
                lines: vec![],
            }],
            insts: vec![],
            method_insts: vec![],
            types: vec![],
            entry: 0,
            label: 3,
            permissions: permissions::INTERNET | permissions::AUDIO,
            reasons: vec![],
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
        assert_eq!(bytes[4..6], VERSION_NO_GENERICS.to_le_bytes());
        assert_eq!(Module::read(&bytes), Ok(m.clone()));
        // generics: version 12
        let mut g = m.clone();
        g.classes[0].type_params = vec![
            TypeParam::default(),
            TypeParam {
                flags: param_flags::CLASS,
                bounds: vec![TypeRef::class(1)],
            },
        ];
        g.classes[0].fields[0].ty = TypeRef {
            kind: Kind::Param,
            class: 1,
            dims: 1,
        };
        g.insts = vec![Inst {
            class: 0,
            args: vec![TypeRef::prim(Kind::Int), TypeRef::class(1)],
        }];
        g.method_insts = vec![MethodInst {
            method: 1,
            args: vec![TypeRef {
                kind: Kind::Param,
                class: PARAM_METHOD as u32,
                dims: 0,
            }],
        }];
        g.methods[0].type_params = vec![TypeParam::default()];
        g.methods[0].param_regs = vec![(3, 0), (4, PARAM_METHOD)];
        let bytes = g.write();
        assert_eq!(bytes[4..6], VERSION_NO_LINES.to_le_bytes());
        assert_eq!(Module::read(&bytes), Ok(g.clone()));
        // lines: version 14
        let mut l = g.clone();
        l.methods[0].source = 2;
        let pairs = [(0, 3), (6, 4), (6, 2), (300, 1_000), (301, 7)];
        l.methods[0].lines = lines::encode(&pairs);
        assert_eq!(lines::decode(&l.methods[0].lines).as_deref(), Some(&pairs[..]));
        assert_eq!(l.methods[0].line_at(5), Some(3));
        assert_eq!(l.methods[0].line_at(6), Some(2));
        assert_eq!(l.methods[0].line_at(299), Some(2));
        assert_eq!(l.methods[0].line_at(5_000), Some(7));
        assert_eq!(lines::at(&[0x80], 0), None);
        let bytes = l.write();
        assert_eq!(bytes[4..6], VERSION_NO_REASONS.to_le_bytes());
        assert_eq!(Module::read(&bytes), Ok(l.clone()));
        // the permissions' reasons: version 15
        let mut why = l.clone();
        why.reasons = vec![0, 2];
        let bytes = why.write();
        assert_eq!(bytes[4..6], VERSION.to_le_bytes());
        assert_eq!(Module::read(&bytes), Ok(why.clone()));
        assert_eq!(g.class_name(2), "App.Program");
        assert_eq!(g.method_ref(2), Some(MemberRef { class: 1, name: 1 }));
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
