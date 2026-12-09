//! Type checking and code generation: AST → `ferrite_format::Module`.
//!
//! Registers: parameters first, then locals and temporaries. Each register
//! has one kind (primitive / reference) for the whole method; freed ones are
//! reused only by the same kind, so the method's GC map is one bitmap.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use ferrite_format::module::{
    Handler, NONE, ParamDefault, ParamInfo, class_flags, field_flags, flags,
};
use ferrite_format::op;
use ferrite_format::PARAM_METHOD;
use ferrite_format::{
    ClassDef, ConstDef, FieldDef, Inst, Kind, MemberRef, MethodDef, Module, Require, TypeList,
    TypeParam, TypeRef, param_flags,
};

/// The hidden field of a generic class's objects that keeps their type
/// (the VM's `types::TYPE_FIELD`; docs/generics.md "Types at run time").
const TYPE_FIELD: &str = "<type>";
/// With `PARAM_METHOD`: a type argument of a generic method's call not
/// inferred yet (`Gen::open_m`), never in code.
const PARAM_OPEN: u8 = 0x40;

use crate::ast::*;
use crate::{Diag, Pos};

type R<T> = Result<T, Diag>;

/// Registers per method: 0..=254 (255 is `op::NO_REG`, a call's "no
/// result").
const MAX_REGS: usize = 255;

/// A checked type.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Ty {
    Void,
    Int,
    Bool,
    Float,
    Str,
    /// a Unicode code point; widens to `int` / `float`
    Char,
    /// 0..=255; widens to `int` / `float`, `byte[]` packed
    Byte,
    /// the type of `null`
    Null,
    Class(usize),
    /// an array type: index into `Gen::arrays` (its element type)
    Array(usize),
    /// a type parameter of the class (or, `PARAM_METHOD` set, the method)
    /// being compiled, and whether it is a reference (`where T : class`,
    /// or a class / interface it must be)
    Param(u8, bool),
    /// a generic class with its arguments: index into `Gen::insts`
    Inst(usize),
}

/// What a register holds for its whole method: the GC map's kinds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rk {
    Prim,
    Ref,
    /// a type parameter's value: a reference or not by its argument's
    /// shape (the module's `param_regs`)
    Param(u8),
}

impl From<bool> for Rk {
    fn from(is_ref: bool) -> Rk {
        if is_ref { Rk::Ref } else { Rk::Prim }
    }
}

impl Ty {
    fn is_ref(self) -> bool {
        matches!(
            self,
            Ty::Null | Ty::Class(_) | Ty::Str | Ty::Array(_) | Ty::Inst(_) | Ty::Param(_, true)
        )
    }
    /// The kind of a register holding one.
    fn rk(self) -> Rk {
        match self {
            Ty::Param(p, _) => Rk::Param(p),
            t => t.is_ref().into(),
        }
    }
    /// Can a register of kind `k` take one (a move)? A reference type
    /// parameter's value is a reference whatever its argument; `null`
    /// goes into one.
    fn fits(self, k: Rk) -> bool {
        self.rk() == k
            || (self.is_ref() && k == Rk::Ref)
            || (self == Ty::Null && matches!(k, Rk::Param(_)))
    }
    fn is_num(self) -> bool {
        matches!(self, Ty::Int | Ty::Float)
    }
}

struct FieldInfo {
    name: String,
    ty: Ty,
    /// the class declaring it
    owner: usize,
    private: bool,
    /// `event`: outside its class only `+=` / `-=`
    event: bool,
}

/// A constant's value: a parameter's default, a `const`'s (an `int` and a
/// `byte` are `Int`s).
#[derive(Clone, Debug, PartialEq)]
enum Lit {
    Int(i32),
    Float(f32),
    Char(u32),
    Bool(bool),
    Str(String),
    Null,
}

impl Lit {
    /// As an argument written at `pos`.
    fn expr(&self, pos: Pos) -> Expr {
        let kind = match self {
            Lit::Int(v) => ExprKind::Int(*v as i64),
            Lit::Float(v) => ExprKind::Float(*v),
            Lit::Char(c) => ExprKind::Char(*c),
            Lit::Bool(b) => ExprKind::Bool(*b),
            Lit::Str(s) => ExprKind::Str(s.clone()),
            Lit::Null => ExprKind::Null,
        };
        Expr { kind, pos }
    }
}

/// The arguments [`Gen::arrange`] put in order, as expressions.
fn given<'a>(slots: &'a [Result<&'a Expr, Expr>]) -> Vec<&'a Expr> {
    slots
        .iter()
        .map(|s| match s {
            Ok(e) => *e,
            Err(d) => d,
        })
        .collect()
}

/// A `const`: a value the compiler puts where it is used.
struct ConstInfo {
    ty: Ty,
    /// None while an own one isn't worked out yet (`const_value`)
    value: Option<Lit>,
    private: bool,
    /// own: its declaration (decl index, index in its fields)
    src: Option<(usize, usize)>,
    /// being worked out: met again, it depends on itself
    busy: bool,
    pos: Pos,
}

#[derive(Clone)]
struct MethodInfo {
    class: usize,
    name: String,
    params: Vec<Ty>,
    /// the parameters' names (none: a method that has none to call by)
    /// and defaults
    names: Vec<String>,
    defaults: Vec<Option<Lit>>,
    ret: Ty,
    is_static: bool,
    is_extern: bool,
    is_ctor: bool,
    private: bool,
    /// has a vtable slot (`virtual`, `override`, `abstract`)
    is_virtual: bool,
    /// no body (`abstract`, interface methods)
    is_abstract: bool,
    pos: Pos,
    /// own method: its index in the module (None = from a library)
    own: Option<u32>,
    /// a generic class's method as one of its instantiations sees it
    /// (`Gen::through`): the instantiation (`Gen::insts`), its types put in
    via: Option<usize>,
    /// a generic method's type parameters
    tparams: Vec<TParam>,
    /// a generic method with its type arguments (`Gen::instantiate`): the
    /// method (as `via` sees it) and the arguments, its types put in
    margs: Option<(usize, Vec<Ty>)>,
}

/// A type parameter of a class or a method.
#[derive(Clone)]
struct TParam {
    name: String,
    /// `where T : class`
    class: bool,
    /// a class and interfaces it must be (in its class's parameters)
    bounds: Vec<Ty>,
    /// a reference whatever its argument (`class` or bounds)
    is_ref: bool,
    /// `out` / `in` (`param_flags::OUT` / `IN`; 0: invariant): an
    /// interface's or a delegate's
    variance: u8,
}

struct ClassInfo {
    /// full name (`Namespace.Class`)
    name: String,
    base: Option<usize>,
    /// all fields, inherited first
    fields: Vec<FieldInfo>,
    /// own methods by name
    methods: HashMap<String, usize>,
    ctor: Option<usize>,
    /// own class: its index in the module (None = from a library)
    own: Option<u32>,
    /// own class: index in `decls`
    decl: Option<usize>,
    is_interface: bool,
    is_abstract: bool,
    /// interfaces it declares (an interface: those it extends)
    interfaces: Vec<usize>,
    /// a delegate type (its `Invoke` is the signature)
    is_delegate: bool,
    /// defined by library `libs[i]`
    lib: Option<usize>,
    /// its own `const`s by name
    consts: HashMap<String, ConstInfo>,
    /// a generic class's type parameters
    tparams: Vec<TParam>,
    /// its base class and interfaces with their arguments (in its own
    /// parameters), when one of them is generic
    base_ty: Option<Ty>,
    iface_tys: Vec<Ty>,
}

/// The names a file sees: its namespace and `using`s.
struct Scope {
    namespace: String,
    usings: Vec<String>,
}

/// Compile options.
pub struct Options<'a> {
    /// package id written into the module (`com.example.hello`)
    pub package: &'a str,
    pub version: u32,
    /// an app: a `Program` class must exist
    pub require_entry: bool,
    /// display name
    pub label: Option<&'a str>,
    /// `permissions` bits (an app's)
    pub permissions: u32,
    /// why the app asks for each permission (for the user): one a bit set,
    /// lowest first
    pub reasons: &'a [String],
    /// an app's window (`ferrite_format::window`)
    pub window: u16,
    /// libraries the manifest names, with minimum versions; each must be
    /// among the libraries compiled against. A library the code imports
    /// from is required anyway, at the version compiled against.
    pub requires: &'a [(String, u32)],
}

impl<'a> Options<'a> {
    /// An app (`require_entry`) or a library without manifest extras.
    pub fn new(package: &'a str, version: u32, require_entry: bool) -> Options<'a> {
        Options {
            package,
            version,
            require_entry,
            label: None,
            permissions: 0,
            reasons: &[],
            window: 0,
            requires: &[],
        }
    }
}

/// Namespace every file sees without a `using` (like `java.lang`).
pub const CORE_NAMESPACE: &str = "Ferrite";
/// The base of every delegate type (`lib/Delegate.fr`).
const DELEGATE: &str = "Ferrite.Delegate";

pub struct Gen<'a> {
    /// the source files' names, by `Pos::file` (a method's `source`)
    files: Vec<String>,
    /// the errors it went on after (`error`), what it warns of
    errors: Vec<Diag>,
    warnings: Vec<Diag>,
    /// own class declarations and the scope (file) of each
    decls: Vec<(&'a ClassDecl, usize)>,
    scopes: Vec<Scope>,
    classes: Vec<ClassInfo>,
    by_name: HashMap<String, usize>,
    methods: Vec<MethodInfo>,
    /// own method → (decl index, Some(index in decl.methods) / None = constructor)
    sources: HashMap<usize, (usize, Option<usize>)>,
    /// own classes / methods in module order
    own_classes: Vec<usize>,
    own_methods: Vec<usize>,
    strings: Vec<String>,
    string_ids: HashMap<String, u32>,
    import_classes: Vec<u32>,
    class_imports: HashMap<usize, u32>,
    import_methods: Vec<MemberRef>,
    method_imports: HashMap<usize, u32>,
    field_refs: Vec<MemberRef>,
    field_ref_ids: HashMap<(u32, String), u32>,
    /// scope of the code being generated
    scope: usize,
    /// array types by index (`Ty::Array`): their element types
    arrays: RefCell<Vec<Ty>>,
    /// declarations (by position) of locals / parameters a lambda captures
    captured: HashSet<Pos>,
    /// code of methods generated early (lambda bodies), by method
    pending: HashMap<usize, MethodDef>,
    /// synthetic classes made so far (for unique names)
    synth: usize,
    /// a delegate type's multicast class in this module (`+=`), by type
    multis: HashMap<(Ty, Option<usize>), usize>,
    /// a method group's class, by (delegate type, method): one per pair, so
    /// `-= obj.M` finds what `+= obj.M` added
    groups: HashMap<(Ty, usize, Option<usize>), usize>,
    /// the target of a `+=` / `-=` being compiled: an event of another
    /// class may be named there
    event_ok: Option<Pos>,
    /// a library: its public `const`s get getters too (`get_X`), for
    /// modules compiled when they were static properties
    library: bool,
    /// generic classes with their arguments (`Ty::Inst`)
    insts: RefCell<Vec<(usize, Vec<Ty>)>>,
    /// the module's instantiations, and theirs by `Ty::Inst`
    mod_insts: Vec<Inst>,
    inst_ids: HashMap<usize, u32>,
    /// (method, instantiation) → the method as it sees it (`through`)
    throughs: HashMap<(usize, usize), usize>,
    /// the class whose type parameters are in scope
    cur: Option<usize>,
    /// the type parameters of the method being declared or compiled
    mparams: Vec<TParam>,
    /// the types the module's code asks for at run time, and theirs
    mod_types: Vec<TypeList>,
    type_ids: HashMap<TypeList, u16>,
    /// the module's method instantiations, and theirs by method
    mod_minsts: Vec<ferrite_format::MethodInst>,
    minst_ids: HashMap<usize, u32>,
    /// (generic method, its arguments) → the method they make
    minsts: HashMap<(usize, Vec<Ty>), usize>,
    /// instantiations named before the classes were all declared: their
    /// constraints are checked after (instantiation, class in scope, where)
    checks: Vec<(usize, Option<usize>, Pos)>,
    declared: bool,
    /// the method whose code is being made (a lambda's own)
    in_method: Option<usize>,
}

/// The module of `units` (`files` their names), or every error found
/// (`MAX_ERRORS` at most); and what it warns of.
pub fn generate(
    units: &[Unit],
    files: &[&str],
    libs: &[Module],
    opts: &Options,
) -> (Result<Module, Vec<Diag>>, Vec<Diag>) {
    let (mut errors, mut warnings) = (vec![], vec![]);
    let r = generate_in(units, files, libs, opts, &mut errors, &mut warnings);
    let r = match r {
        Ok(m) if errors.is_empty() => Ok(m),
        Ok(_) => Err(errors),
        Err(d) => {
            errors.push(d);
            Err(errors)
        }
    };
    (r, warnings)
}

fn generate_in(
    units: &[Unit],
    files: &[&str],
    libs: &[Module],
    opts: &Options,
    errors: &mut Vec<Diag>,
    warnings: &mut Vec<Diag>,
) -> R<Module> {
    let mut g = Gen {
        files: files.iter().map(|f| String::from(*f)).collect(),
        errors: vec![],
        warnings: vec![],
        decls: vec![],
        scopes: vec![],
        classes: vec![],
        by_name: HashMap::new(),
        methods: vec![],
        sources: HashMap::new(),
        own_classes: vec![],
        own_methods: vec![],
        strings: vec![],
        string_ids: HashMap::new(),
        import_classes: vec![],
        class_imports: HashMap::new(),
        import_methods: vec![],
        method_imports: HashMap::new(),
        field_refs: vec![],
        field_ref_ids: HashMap::new(),
        scope: 0,
        arrays: RefCell::new(vec![]),
        captured: HashSet::new(),
        pending: HashMap::new(),
        synth: 0,
        multis: HashMap::new(),
        groups: HashMap::new(),
        event_ok: None,
        library: !opts.require_entry,
        insts: RefCell::new(vec![]),
        mod_insts: vec![],
        inst_ids: HashMap::new(),
        throughs: HashMap::new(),
        cur: None,
        mparams: vec![],
        mod_types: vec![],
        type_ids: HashMap::new(),
        mod_minsts: vec![],
        minst_ids: HashMap::new(),
        minsts: HashMap::new(),
        checks: vec![],
        declared: false,
        in_method: None,
    };
    for u in units {
        let s = g.scopes.len();
        g.scopes.push(Scope {
            namespace: u.namespace.clone(),
            usings: u.usings.clone(),
        });
        g.decls.extend(u.classes.iter().map(|c| (c, s)));
    }
    let at = Pos::default();
    for (li, lib) in libs.iter().enumerate() {
        let id = lib.str(lib.name);
        if id == opts.package || libs[..li].iter().any(|l| l.str(l.name) == id) {
            return Err(Diag::new(at, format!("package `{id}` is given twice")));
        }
        g.declare_library(li, lib)?;
    }
    for (id, v) in opts.requires {
        match libs.iter().find(|l| l.str(l.name) == id) {
            None => {
                return Err(Diag::new(
                    at,
                    format!("required library `{id}` isn't available"),
                ));
            }
            Some(l) if l.package_version < *v => {
                return Err(Diag::new(
                    at,
                    format!(
                        "`{id}` version {v} is required, version {} is available",
                        l.package_version
                    ),
                ));
            }
            _ => {}
        }
    }
    g.declare()?;
    let programs: Vec<usize> = g
        .own_classes
        .iter()
        .copied()
        .filter(|&c| g.classes[c].name.rsplit('.').next() == Some("Program"))
        .collect();
    let entry = match programs.as_slice() {
        [c] => {
            g.check_entry(*c)?;
            g.classes[*c].own.unwrap()
        }
        [] if opts.require_entry => {
            return Err(Diag::new(
                Pos::default(),
                "no `class Program` (the program's entry)",
            ));
        }
        [] => NONE,
        [_, c, ..] => {
            let pos = g.decls[g.classes[*c].decl.unwrap()].0.pos;
            return Err(Diag::new(pos, "more than one `Program` class"));
        }
    };
    let mut methods = Vec::with_capacity(g.own_methods.len());
    // lambdas add methods (and classes) while methods are generated
    let mut k = 0;
    while k < g.own_methods.len() {
        let mi = g.own_methods[k];
        k += 1;
        let info = &g.methods[mi];
        let def = match g.pending.remove(&mi) {
            Some(d) => d,
            // a lambda in a statement that failed
            None if !g.errors.is_empty()
                && !g.sources.contains_key(&mi)
                && !info.is_extern
                && !info.is_abstract =>
            {
                continue;
            }
            None => match g.method(mi) {
                Ok(d) => d,
                Err(d) => {
                    g.error(d)?;
                    continue;
                }
            },
        };
        methods.push(def);
    }
    *warnings = core::mem::take(&mut g.warnings);
    if !g.errors.is_empty() {
        *errors = core::mem::take(&mut g.errors);
        return Err(errors.pop().unwrap());
    }
    let mut classes = Vec::with_capacity(g.own_classes.len());
    for k in 0..g.own_classes.len() {
        let c = g.own_classes[k];
        classes.push(g.class_def(c));
    }
    // what the module needs: the manifest's libraries, and every one it
    // imports from (at the version compiled against)
    let mut need: Vec<(String, u32)> = opts.requires.to_vec();
    let mut used: Vec<usize> = g
        .class_imports
        .keys()
        .filter_map(|&c| g.classes[c].lib)
        .collect();
    used.sort();
    used.dedup();
    for li in used {
        let l = &libs[li];
        let id = l.str(l.name);
        if !need.iter().any(|(n, _)| n == id) {
            need.push((id.to_string(), l.package_version));
        }
    }
    let requires = need
        .iter()
        .map(|(n, v)| Require {
            name: g.intern(n),
            version: *v,
        })
        .collect();
    let label = opts.label.map_or(NONE, |l| g.intern(l));
    let name = g.intern(opts.package);
    if opts.reasons.len() != opts.permissions.count_ones() as usize
        || opts.reasons.iter().any(|r| r.trim().is_empty())
    {
        return Err(Diag::new(
            Pos::default(),
            "every permission needs its reason: why the app asks for it",
        ));
    }
    let reasons = opts.reasons.iter().map(|r| g.intern(r)).collect();
    let mut m = Module {
        name,
        package_version: opts.version,
        strings: g.strings,
        import_classes: g.import_classes,
        import_methods: g.import_methods,
        field_refs: g.field_refs,
        insts: g.mod_insts,
        method_insts: g.mod_minsts,
        types: g.mod_types,
        classes,
        methods,
        entry,
        label,
        permissions: opts.permissions,
        reasons,
        window: opts.window,
        requires,
        resources: Vec::new(),
        libraries: Vec::new(),
    };
    relocate_imports(&mut m)?;
    Ok(m)
}

/// While compiling, import `k` has the local index `TEMP_IMPORT - k` (own
/// classes and methods are still being added); afterwards it is `own + k`.
const TEMP_IMPORT: u32 = u16::MAX as u32;
/// So has instantiation `k` `TEMP_INST - k`; afterwards `own + imports + k`.
const TEMP_INST: u32 = 0xC000;

fn relocate_imports(m: &mut Module) -> R<()> {
    let (own_c, own_m) = (m.classes.len() as u32, m.methods.len() as u32);
    let (imp_c, imp_m) = (m.import_classes.len() as u32, m.import_methods.len() as u32);
    let inst_c = m.insts.len() as u32;
    let minst_m = m.method_insts.len() as u32;
    if imp_c > TEMP_IMPORT - TEMP_INST
        || own_c + inst_c > TEMP_INST
        || own_c + imp_c + inst_c > TEMP_IMPORT
        || imp_m > TEMP_IMPORT - TEMP_INST
        || own_m + minst_m > TEMP_INST
        || own_m + imp_m + minst_m > TEMP_IMPORT
    {
        return Err(Diag::new(Pos::default(), "too many classes or methods"));
    }
    let class = |v: u32| {
        if v == NONE {
            v
        } else if v + imp_c > TEMP_IMPORT {
            own_c + (TEMP_IMPORT - v)
        } else if v <= TEMP_INST && v + inst_c > TEMP_INST {
            own_c + imp_c + (TEMP_INST - v)
        } else {
            v
        }
    };
    let method = |v: u32| {
        if v + imp_m > TEMP_IMPORT {
            own_m + (TEMP_IMPORT - v)
        } else if v <= TEMP_INST && v + minst_m > TEMP_INST {
            own_m + imp_m + (TEMP_INST - v)
        } else {
            v
        }
    };
    let ty = |t: &mut TypeRef| {
        if t.kind == Kind::Ref {
            t.class = class(t.class);
        }
    };
    for r in m.import_methods.iter_mut().chain(m.field_refs.iter_mut()) {
        r.class = class(r.class);
    }
    for i in &mut m.insts {
        i.class = class(i.class);
        i.args.iter_mut().for_each(ty);
    }
    for i in &mut m.method_insts {
        i.method = method(i.method);
        i.args.iter_mut().for_each(ty);
    }
    for t in &mut m.types {
        t.items.iter_mut().for_each(ty);
    }
    for c in &mut m.classes {
        for p in &mut c.type_params {
            p.bounds.iter_mut().for_each(ty);
        }
        c.super_class = class(c.super_class);
        for i in &mut c.interfaces {
            *i = class(*i);
        }
        for f in &mut c.fields {
            ty(&mut f.ty);
        }
    }
    for d in &mut m.methods {
        ty(&mut d.ret);
        d.params.iter_mut().for_each(ty);
        for p in &mut d.type_params {
            p.bounds.iter_mut().for_each(ty);
        }
        for h in &mut d.handlers {
            h.class = class(h.class);
        }
        let code = &mut d.code;
        let mut pc = 0;
        while pc < code.len() {
            let (Some((fmt, _)), Some(size)) = (op::info(code[pc]), op::len(code, pc)) else {
                break;
            };
            let at = match fmt {
                op::Fmt::RC => Some((pc + 2, false)),
                op::Fmt::RRC => Some((pc + 3, false)),
                op::Fmt::RRT if code[pc] == op::VIEW => Some((pc + 3, false)),
                op::Fmt::Call => Some((pc + 1, true)),
                _ => None,
            };
            if let Some((i, is_method)) = at {
                let v = u16::from_le_bytes([code[i], code[i + 1]]) as u32;
                let nv = if is_method { method(v) } else { class(v) };
                code[i..i + 2].copy_from_slice(&(nv as u16).to_le_bytes());
            }
            pc += size;
        }
    }
    Ok(())
}

impl<'a> Gen<'a> {
    fn intern(&mut self, s: &str) -> u32 {
        if let Some(&i) = self.string_ids.get(s) {
            return i;
        }
        let i = self.strings.len() as u32;
        self.strings.push(s.to_string());
        self.string_ids.insert(s.to_string(), i);
        i
    }

    // --- module-local indices (imports are added as they are used) ---

    fn class_local(&mut self, c: usize) -> u32 {
        if let Some(o) = self.classes[c].own {
            return o;
        }
        if let Some(&i) = self.class_imports.get(&c) {
            return i;
        }
        let name = self.classes[c].name.clone();
        let s = self.intern(&name);
        // imports count down from TEMP_IMPORT while own classes may still be
        // added (lambdas); `relocate_imports` moves them after the own ones
        let i = TEMP_IMPORT - self.import_classes.len() as u32;
        self.import_classes.push(s);
        self.class_imports.insert(c, i);
        i
    }

    fn class_operand(&mut self, c: usize, pos: Pos) -> R<u16> {
        let i = self.class_local(c);
        u16::try_from(i).map_err(|_| Diag::new(pos, "too many classes"))
    }

    /// Instantiation `i` (`Ty::Inst`): its module-local class index.
    fn inst_local(&mut self, i: usize) -> u32 {
        if let Some(&k) = self.inst_ids.get(&i) {
            return k;
        }
        let (g, args) = self.insts.borrow()[i].clone();
        let class = self.class_local(g);
        let args = args.into_iter().map(|t| self.type_ref(t)).collect();
        let k = TEMP_INST - self.mod_insts.len() as u32;
        self.mod_insts.push(Inst { class, args });
        self.inst_ids.insert(i, k);
        k
    }

    /// A class type (a class or an instantiation): its local index.
    fn class_ref(&mut self, t: Ty) -> u32 {
        match t {
            Ty::Class(c) => self.class_local(c),
            Ty::Inst(i) => self.inst_local(i),
            t => unreachable!("not a class: {t:?}"),
        }
    }

    fn class_ref_operand(&mut self, t: Ty, pos: Pos) -> R<u16> {
        let i = self.class_ref(t);
        u16::try_from(i).map_err(|_| Diag::new(pos, "too many classes"))
    }

    fn method_local(&mut self, mi: usize) -> R<u16> {
        if self.methods[mi].via.is_none() && !self.classes[self.methods[mi].class].tparams.is_empty() {
            unreachable!("`{}` of a generic class not through an instantiation", self.methods[mi].name);
        }
        if let Some((of, args)) = self.methods[mi].margs.clone() {
            if let Some(&k) = self.minst_ids.get(&mi) {
                return Ok(k as u16);
            }
            let method = self.method_local(of)? as u32;
            let args = args.into_iter().map(|t| self.type_ref(t)).collect();
            let k = TEMP_INST - self.mod_minsts.len() as u32;
            self.mod_minsts.push(ferrite_format::MethodInst { method, args });
            self.minst_ids.insert(mi, k);
            return Ok(k as u16);
        }
        let i = match self.methods[mi].own {
            Some(o) => o,
            None => match self.method_imports.get(&mi) {
                Some(&i) => i,
                None => {
                    let class = match self.methods[mi].via {
                        Some(v) => self.inst_local(v),
                        None => self.class_local(self.methods[mi].class),
                    };
                    let name = self.methods[mi].name.clone();
                    let name = self.intern(&name);
                    let i = TEMP_IMPORT - self.import_methods.len() as u32;
                    self.import_methods.push(MemberRef { class, name });
                    self.method_imports.insert(mi, i);
                    i
                }
            },
        };
        u16::try_from(i).map_err(|_| Diag::new(Pos::default(), "too many methods"))
    }

    /// Field ref of field `name` declared by class `owner`.
    fn field_ref(&mut self, owner: usize, name: &str) -> R<u16> {
        let class = self.class_local(owner);
        self.field_ref_in(class, name)
    }

    /// Field ref of field `name` of local class `class`.
    fn field_ref_in(&mut self, class: u32, name: &str) -> R<u16> {
        let key = (class, name.to_string());
        let i = match self.field_ref_ids.get(&key) {
            Some(&i) => i,
            None => {
                let n = self.intern(name);
                let i = self.field_refs.len() as u32;
                self.field_refs.push(MemberRef { class, name: n });
                self.field_ref_ids.insert(key, i);
                i
            }
        };
        u16::try_from(i).map_err(|_| Diag::new(Pos::default(), "too many fields referenced"))
    }

    fn type_ref(&mut self, t: Ty) -> TypeRef {
        let mut dims = 0u8;
        let mut t = t;
        while let Ty::Array(i) = t {
            dims += 1;
            t = self.arrays.borrow()[i];
        }
        let (kind, class) = match t {
            Ty::Void => (Kind::Void, NONE),
            Ty::Int => (Kind::Int, NONE),
            Ty::Bool => (Kind::Bool, NONE),
            Ty::Float => (Kind::Float, NONE),
            Ty::Str => (Kind::Str, NONE),
            Ty::Char => (Kind::Char, NONE),
            Ty::Byte => (Kind::Byte, NONE),
            Ty::Class(c) => (Kind::Ref, self.class_local(c)),
            Ty::Inst(i) => (Kind::Ref, self.inst_local(i)),
            Ty::Param(p, _) => (Kind::Param, p as u32),
            Ty::Null | Ty::Array(_) => unreachable!("no declared type"),
        };
        TypeRef { kind, class, dims }
    }

    /// The array type of `elem`s.
    fn array_of(&self, elem: Ty) -> Ty {
        let mut a = self.arrays.borrow_mut();
        match a.iter().position(|&e| e == elem) {
            Some(i) => Ty::Array(i),
            None => {
                a.push(elem);
                Ty::Array(a.len() - 1)
            }
        }
    }

    fn elem_of(&self, t: Ty) -> Option<Ty> {
        match t {
            Ty::Array(i) => Some(self.arrays.borrow()[i]),
            _ => None,
        }
    }

    // --- generics ---

    /// Generic class `g` with arguments `args` (interned).
    fn inst_of(&self, g: usize, args: Vec<Ty>) -> Ty {
        let mut a = self.insts.borrow_mut();
        match a.iter().position(|(c, x)| *c == g && *x == args) {
            Some(i) => Ty::Inst(i),
            None => {
                a.push((g, args));
                Ty::Inst(a.len() - 1)
            }
        }
    }

    /// Class `c` with arguments `args` (none: a plain class).
    fn class_ty(&self, c: usize, args: Vec<Ty>) -> Ty {
        if args.is_empty() {
            Ty::Class(c)
        } else {
            self.inst_of(c, args)
        }
    }

    /// A class type's class and its arguments.
    fn class_args(&self, t: Ty) -> Option<(usize, Vec<Ty>)> {
        match t {
            Ty::Class(c) => Some((c, vec![])),
            Ty::Inst(i) => Some(self.insts.borrow()[i].clone()),
            _ => None,
        }
    }

    /// Type parameter `k` of class `c`, as its own code sees it.
    fn param_of(&self, c: usize, k: usize) -> Ty {
        Ty::Param(k as u8, self.classes[c].tparams[k].is_ref)
    }

    /// The type of `this` in class `c`'s code: a generic class with its
    /// own parameters.
    fn this_ty(&self, c: usize) -> Ty {
        let args = (0..self.classes[c].tparams.len())
            .map(|k| self.param_of(c, k))
            .collect();
        self.class_ty(c, args)
    }

    /// `t` with the class parameters put in from `args`.
    fn subst(&self, t: Ty, args: &[Ty]) -> Ty {
        if args.is_empty() {
            return t;
        }
        match t {
            Ty::Param(p, _) if p & PARAM_METHOD == 0 => args[p as usize],
            Ty::Inst(i) => {
                let (g, a) = self.insts.borrow()[i].clone();
                let a = a.iter().map(|&x| self.subst(x, args)).collect();
                self.inst_of(g, a)
            }
            Ty::Array(_) => {
                let e = self.elem_of(t).unwrap();
                self.array_of(self.subst(e, args))
            }
            t => t,
        }
    }

    /// The bounds of type parameter `p` in scope.
    fn bounds_of(&self, p: u8) -> Vec<Ty> {
        if p & PARAM_METHOD != 0 {
            return self
                .mparams
                .get((p & !PARAM_METHOD) as usize)
                .map_or(vec![], |t| t.bounds.clone());
        }
        match self.cur {
            Some(c) if p & PARAM_METHOD == 0 => self.classes[c]
                .tparams
                .get(p as usize)
                .map_or(vec![], |t| t.bounds.clone()),
            _ => vec![],
        }
    }

    /// The base class and interfaces of class `c`, with their arguments.
    fn supers(&self, c: usize) -> Vec<Ty> {
        let info = &self.classes[c];
        let base = info.base_ty.or(info.base.map(Ty::Class));
        let ifaces: Vec<Ty> = if info.iface_tys.len() == info.interfaces.len() {
            info.iface_tys.clone()
        } else {
            info.interfaces.iter().map(|&i| Ty::Class(i)).collect()
        };
        base.into_iter().chain(ifaces).collect()
    }

    /// A `t` as class `target` (itself, a base class, an interface it
    /// implements): `target`'s arguments then; None if it isn't one.
    fn as_class(&self, t: Ty, target: usize) -> Option<Vec<Ty>> {
        if let Ty::Param(p, _) = t {
            return self
                .bounds_of(p)
                .into_iter()
                .find_map(|b| self.as_class(b, target));
        }
        let (c, args) = self.class_args(t)?;
        if c == target {
            return Some(args);
        }
        self.supers(c)
            .into_iter()
            .find_map(|s| self.as_class(self.subst(s, &args), target))
    }

    /// The classes whose members a `t` has: its class; a type parameter's
    /// bounds.
    fn classes_of(&self, t: Ty) -> Vec<usize> {
        match t {
            Ty::Class(c) => vec![c],
            Ty::Inst(i) => vec![self.insts.borrow()[i].0],
            Ty::Param(p, _) => self
                .bounds_of(p)
                .into_iter()
                .filter_map(|b| self.class_args(b).map(|x| x.0))
                .collect(),
            _ => vec![],
        }
    }

    /// Method `mi` as a `recv` sees it: a generic class's with the
    /// receiver's arguments put in (a method of its own, referred to
    /// through the instantiation); others as they are.
    fn through(&mut self, mi: usize, recv: Ty) -> usize {
        let owner = self.methods[mi].class;
        if self.classes[owner].tparams.is_empty() || self.methods[mi].via.is_some() {
            return mi;
        }
        let args = self
            .as_class(recv, owner)
            .expect("a member of the receiver's class");
        let Ty::Inst(i) = self.inst_of(owner, args.clone()) else {
            unreachable!()
        };
        if let Some(&m) = self.throughs.get(&(mi, i)) {
            return m;
        }
        let mut m = self.methods[mi].clone();
        m.params = m.params.iter().map(|&t| self.subst(t, &args)).collect();
        m.ret = self.subst(m.ret, &args);
        for p in &mut m.tparams {
            p.bounds = p.bounds.iter().map(|&t| self.subst(t, &args)).collect();
        }
        m.own = None;
        m.via = Some(i);
        let id = self.methods.len();
        self.methods.push(m);
        self.throughs.insert((mi, i), id);
        id
    }

    /// `t` with the method parameters put in from `args` (None: left).
    fn subst_m(&self, t: Ty, args: &[Option<Ty>]) -> Ty {
        match t {
            Ty::Param(p, _) if p & PARAM_METHOD != 0 => {
                args.get((p & !PARAM_METHOD) as usize).copied().flatten().unwrap_or(t)
            }
            Ty::Inst(i) => {
                let (g, a) = self.insts.borrow()[i].clone();
                let a = a.iter().map(|&x| self.subst_m(x, args)).collect();
                self.inst_of(g, a)
            }
            Ty::Array(_) => {
                let e = self.elem_of(t).unwrap();
                self.array_of(self.subst_m(e, args))
            }
            t => t,
        }
    }

    /// Does `t` name a type argument of a generic method's call still to
    /// be inferred (`PARAM_OPEN`)?
    fn mentions_open(&self, t: Ty) -> bool {
        match t {
            Ty::Param(p, _) => p & PARAM_METHOD != 0 && p & PARAM_OPEN != 0,
            Ty::Inst(i) => self.insts.borrow()[i].1.iter().any(|&a| self.mentions_open(a)),
            Ty::Array(_) => self.mentions_open(self.elem_of(t).unwrap()),
            _ => false,
        }
    }

    /// Generic method `mi`'s parameter type `t` with what `bind` knows
    /// of its type arguments put in, the others open (`PARAM_OPEN`: not
    /// the method in scope's own, which may be among those put in).
    fn open_m(&self, mi: usize, t: Ty, bind: &[Option<Ty>]) -> Ty {
        let args: Vec<Option<Ty>> = bind
            .iter()
            .enumerate()
            .map(|(j, b)| {
                b.or(Some(Ty::Param(
                    PARAM_METHOD | PARAM_OPEN | j as u8,
                    self.methods[mi].tparams[j].is_ref,
                )))
            })
            .collect();
        self.subst_m(t, &args)
    }

    // --- the type parameters in scope, for synthetic classes ---
    //
    // A lambda, a method group, a multicast delegate or a lambda's
    // environment made in generic code is a generic class whose type
    // parameters are those in scope: the class's, then the method's. Its
    // own code sees them all as the class's (`lift`), its context its
    // object's type (`Fx::ctx_obj`).

    /// The type parameters in scope: the class's, then the method's (as
    /// a synthetic class's, `lift`ed).
    fn scope_tparams(&self) -> Vec<TParam> {
        let mut out = self.cur.map_or(vec![], |c| self.classes[c].tparams.clone());
        for p in &self.mparams {
            let mut p = p.clone();
            p.bounds = p.bounds.iter().map(|&b| self.lift(b)).collect();
            out.push(p);
        }
        out
    }

    /// The type parameters in scope as types, in the code's own terms.
    fn scope_args(&self) -> Vec<Ty> {
        let class = self
            .cur
            .map_or(vec![], |c| (0..self.classes[c].tparams.len()).map(|k| self.param_of(c, k)).collect());
        let method = self
            .mparams
            .iter()
            .enumerate()
            .map(|(j, p)| Ty::Param(PARAM_METHOD | j as u8, p.is_ref));
        class.into_iter().chain(method).collect()
    }

    /// The number of the class's type parameters in scope.
    fn scope_class_params(&self) -> usize {
        self.cur.map_or(0, |c| self.classes[c].tparams.len())
    }

    /// `t` (the code's own terms) as a synthetic class made here sees it:
    /// the method's type parameters after the class's.
    fn lift(&self, t: Ty) -> Ty {
        if self.mparams.is_empty() {
            return t;
        }
        let n = self.scope_class_params();
        let args: Vec<Option<Ty>> = self
            .mparams
            .iter()
            .enumerate()
            .map(|(j, p)| Some(Ty::Param((n + j) as u8, p.is_ref)))
            .collect();
        self.subst_m(t, &args)
    }

    /// `lift`'s inverse: `t` as a synthetic class made here saw it, in the
    /// code's own terms.
    fn unlift(&self, t: Ty) -> Ty {
        let n = self.scope_class_params();
        match t {
            Ty::Param(p, r) if p & PARAM_METHOD == 0 && p as usize >= n => {
                Ty::Param(PARAM_METHOD | (p - n as u8), r)
            }
            Ty::Inst(i) => {
                let (g, a) = self.insts.borrow()[i].clone();
                let a = a.iter().map(|&x| self.unlift(x)).collect();
                self.inst_of(g, a)
            }
            Ty::Array(_) => {
                let e = self.elem_of(t).unwrap();
                self.array_of(self.unlift(e))
            }
            t => t,
        }
    }

    /// Synthetic class `c` made in this scope, as a type in the code's
    /// own terms.
    fn synth_ty(&self, c: usize) -> Ty {
        if self.classes[c].tparams.is_empty() {
            Ty::Class(c)
        } else {
            self.inst_of(c, self.scope_args())
        }
    }

    /// Field `name` of synthetic class `c` made in this scope (through
    /// its instantiation when it is generic).
    fn synth_field(&mut self, c: usize, name: &str) -> R<u16> {
        if self.classes[c].tparams.is_empty() {
            return self.field_ref(c, name);
        }
        let t = self.synth_ty(c);
        let cls = self.class_ref(t);
        self.field_ref_in(cls, name)
    }

    /// Into synthetic class `c`'s code: its type parameters in scope.
    fn enter_synth(&mut self, c: usize) -> (Option<usize>, Vec<TParam>) {
        let saved = (self.cur, std::mem::take(&mut self.mparams));
        self.cur = Some(c);
        saved
    }

    fn leave_synth(&mut self, saved: (Option<usize>, Vec<TParam>)) {
        (self.cur, self.mparams) = saved;
    }

    /// What a synthetic class made here is shared by (`groups`,
    /// `multis`): in generic code, its method.
    fn synth_key(&self) -> Option<usize> {
        if self.scope_tparams().is_empty() { None } else { self.in_method }
    }

    /// What a parameter of type `p` (in a generic method's own
    /// parameters) given an `a` says of them, into `bind`.
    fn unify(&self, p: Ty, a: Ty, bind: &mut [Option<Ty>], name: &str, pos: Pos) -> R<()> {
        match p {
            Ty::Param(q, _) if q & PARAM_METHOD != 0 => {
                if matches!(a, Ty::Null | Ty::Void) {
                    return Ok(());
                }
                let k = (q & !PARAM_METHOD) as usize;
                match bind[k] {
                    None => bind[k] = Some(a),
                    Some(b) if b == a => {}
                    Some(b) => {
                        return Err(Diag::new(
                            pos,
                            format!(
                                "`{name}`'s type argument is both `{}` and `{}` here: write the type arguments",
                                self.ty_name(b),
                                self.ty_name(a)
                            ),
                        ));
                    }
                }
            }
            Ty::Inst(i) => {
                let (g, ps) = self.insts.borrow()[i].clone();
                if let Some(args) = self.as_class(a, g) {
                    for (&x, y) in ps.iter().zip(args) {
                        self.unify(x, y, bind, name, pos)?;
                    }
                }
            }
            Ty::Array(_) => {
                if let (Some(pe), Some(ae)) = (self.elem_of(p), self.elem_of(a)) {
                    self.unify(pe, ae, bind, name, pos)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Generic method `mi` with type arguments `args` (written at `pos`):
    /// a method of its own whose types have them put in, referred to by a
    /// method instantiation.
    fn instantiate(&mut self, mi: usize, args: Vec<Ty>, pos: Pos) -> R<usize> {
        let m = &self.methods[mi];
        if m.tparams.len() != args.len() {
            return Err(Diag::new(
                pos,
                format!(
                    "`{}` takes {} type argument(s), given {}",
                    m.name,
                    m.tparams.len(),
                    args.len()
                ),
            ));
        }
        let some: Vec<Option<Ty>> = args.iter().map(|&a| Some(a)).collect();
        for (p, &a) in m.tparams.iter().zip(&args) {
            if a == Ty::Void || a == Ty::Null {
                return Err(Diag::new(pos, format!("`{}` isn't a type argument", self.ty_name(a))));
            }
            let what = || {
                format!(
                    "`{}` isn't a type argument of `{}`: its `{}` is",
                    self.ty_name(a),
                    m.name,
                    p.name
                )
            };
            if p.is_ref && !a.is_ref() {
                return Err(Diag::new(pos, format!("{} a reference type", what())));
            }
            for &b in &p.bounds {
                let b = self.subst_m(b, &some);
                if !self.assignable(a, b) {
                    return Err(Diag::new(pos, format!("{} a `{}`", what(), self.ty_name(b))));
                }
            }
        }
        let key = (mi, args.clone());
        if let Some(&m) = self.minsts.get(&key) {
            return Ok(m);
        }
        let mut m = self.methods[mi].clone();
        m.params = m.params.iter().map(|&t| self.subst_m(t, &some)).collect();
        m.ret = self.subst_m(m.ret, &some);
        m.tparams = vec![];
        m.own = None;
        m.margs = Some((mi, args));
        let id = self.methods.len();
        self.methods.push(m);
        self.minsts.insert(key, id);
        Ok(id)
    }

    /// Method `name` of a `recv` (through its instantiation).
    fn method_in(&mut self, recv: Ty, name: &str) -> Option<usize> {
        let mi = self
            .classes_of(recv)
            .into_iter()
            .find_map(|c| self.lookup_method(c, name))?;
        Some(self.through(mi, recv))
    }

    /// Property `name` of a `recv`: getter, setter, type (through its
    /// instantiation).
    /// The indexer of a `recv` (through its instantiation): its accessors,
    /// its index's type and its value's.
    fn indexer_in(&mut self, recv: Ty) -> Option<(Option<usize>, Option<usize>, Ty, Ty)> {
        let get = self.method_in(recv, "get_Item").filter(|&m| self.methods[m].params.len() == 1);
        let set = self.method_in(recv, "set_Item").filter(|&m| self.methods[m].params.len() == 2);
        let (it, ty) = match (get, set) {
            (Some(g), _) => (self.methods[g].params[0], self.methods[g].ret),
            (None, Some(s)) => (self.methods[s].params[0], self.methods[s].params[1]),
            (None, None) => return None,
        };
        Some((get, set, it, ty))
    }

    /// `o[i]` on an object with an indexer, as a place (`next`: what is
    /// evaluated after, which may write locals).
    fn indexer_place(
        &mut self,
        fx: &mut Fx,
        o: Val,
        i: &Expr,
        next: Option<&Expr>,
        pos: Pos,
    ) -> R<Place> {
        let Some((get, set, it, ty)) = self.indexer_in(o.ty) else {
            return Err(Diag::new(pos, format!("`{}` can't be indexed", self.ty_name(o.ty))));
        };
        let o = fx.stabilize(o, i, pos)?;
        let o = match next {
            Some(n) => fx.stabilize(o, n, pos)?,
            None => o,
        };
        let x = self.expr_as(fx, i, it)?;
        let x = self.coerce(fx, x, it, i.pos)?;
        let x = self.in_kind(fx, x, it, i.pos)?;
        let x = match next {
            Some(n) => fx.stabilize(x, n, pos)?,
            None => x,
        };
        Ok(Place::Prop {
            recv: Some(o),
            idx: Some(x),
            get,
            set,
            ty,
            direct: false,
        })
    }

    fn prop_in(&mut self, recv: Ty, name: &str) -> Option<(Option<usize>, Option<usize>, Ty)> {
        let (get, set, _) = self
            .classes_of(recv)
            .into_iter()
            .find_map(|c| self.property(c, name))?;
        let get = get.map(|m| self.through(m, recv));
        let set = set.map(|m| self.through(m, recv));
        let ty = match (get, set) {
            (Some(g), _) => self.methods[g].ret,
            (None, Some(s)) => self.methods[s].params[0],
            (None, None) => unreachable!(),
        };
        Some((get, set, ty))
    }

    /// Field `name` of a `recv`: its type (the receiver's arguments put in)
    /// and its declaring class's local index (an instantiation's).
    fn field_in(&mut self, recv: Ty, name: &str) -> Option<(Ty, u32, usize)> {
        let c = self
            .classes_of(recv)
            .into_iter()
            .find(|&c| self.has_field(c, name))?;
        let f = self.classes[c].fields.iter().find(|f| f.name == name)?;
        let (ty, owner) = (f.ty, f.owner);
        if self.classes[owner].tparams.is_empty() {
            return Some((ty, self.class_local(owner), owner));
        }
        let args = self.as_class(recv, owner)?;
        let ty = self.subst(ty, &args);
        let it = self.inst_of(owner, args);
        Some((ty, self.class_ref(it), owner))
    }

    /// Check generic class `g`'s constraints on `args` (written at `pos`).
    fn check_args(&self, g: usize, args: &[Ty], pos: Pos) -> R<()> {
        let info = &self.classes[g];
        for (k, (p, &a)) in info.tparams.iter().zip(args).enumerate() {
            let what = || {
                format!(
                    "`{}` isn't a type argument of `{}`: its `{}` is",
                    self.ty_name(a),
                    info.name,
                    info.tparams[k].name
                )
            };
            if p.is_ref && !a.is_ref() {
                return Err(Diag::new(pos, format!("{} a reference type", what())));
            }
            for &b in &p.bounds {
                let b = self.subst(b, args);
                if !self.assignable(a, b) {
                    return Err(Diag::new(pos, format!("{} a `{}`", what(), self.ty_name(b))));
                }
            }
        }
        Ok(())
    }

    /// The constraints of the instantiations named while declaring.
    fn check_pending(&mut self) -> R<()> {
        self.declared = true;
        let cur = self.cur;
        for (i, c, pos) in std::mem::take(&mut self.checks) {
            self.cur = c;
            let (g, args) = self.insts.borrow()[i].clone();
            self.check_args(g, &args, pos)?;
        }
        self.cur = cur;
        Ok(())
    }

    // --- names ---

    /// A class name as written, seen from the current scope: the namespace
    /// and its parents, then the `using`s (and `Ferrite`), then the global
    /// namespace. A dotted name is tried as a full name first.
    fn lookup_class(&self, name: &str) -> Result<Option<usize>, String> {
        self.lookup_class_of(name, None)
    }

    /// `lookup_class`, of the classes that are generic (`Some(true)`: as a
    /// name with type arguments finds them, C#'s arity in the name) or not
    /// (`Some(false)`) only.
    fn lookup_class_of(&self, name: &str, arity: Option<usize>) -> Result<Option<usize>, String> {
        // a generic class's name carries its arity (C#'s `List`1`)
        let get = |n: &str| match arity {
            Some(0) => self.by_name.get(n).copied(),
            Some(k) => self.by_name.get(&format!("{n}`{k}")).copied(),
            None => self
                .by_name
                .get(n)
                .copied()
                .or_else(|| (1..=8).find_map(|k| self.by_name.get(&format!("{n}`{k}")).copied())),
        };
        if let Some(c) = prim_class_name(name) {
            return Ok(get(c));
        }
        if name.contains('.')
            && let Some(c) = get(name)
        {
            return Ok(Some(c));
        }
        let scope = &self.scopes[self.scope];
        let mut ns = scope.namespace.as_str();
        while !ns.is_empty() {
            if let Some(c) = get(&format!("{ns}.{name}")) {
                return Ok(Some(c));
            }
            ns = ns.rfind('.').map_or("", |i| &ns[..i]);
        }
        let mut found: Option<usize> = None;
        let usings = scope
            .usings
            .iter()
            .map(String::as_str)
            .chain([CORE_NAMESPACE]);
        for u in usings {
            if let Some(c) = get(&format!("{u}.{name}")) {
                if let Some(f) = found
                    && f != c
                {
                    return Err(format!(
                        "`{name}` is ambiguous: `{}` or `{}`",
                        self.classes[f].name, self.classes[c].name
                    ));
                }
                found = Some(c);
            }
        }
        if found.is_some() {
            return Ok(found);
        }
        Ok(get(name))
    }

    /// The class a name with (`generic`) or without type arguments names:
    /// one of its kind first, else any (for the error).
    fn resolve_class_of(&self, name: &str, arity: usize, pos: Pos) -> R<usize> {
        match self.lookup_class_of(name, Some(arity)) {
            Ok(Some(c)) => Ok(c),
            Ok(None) => self.resolve_class(name, pos),
            Err(m) => Err(Diag::new(pos, m)),
        }
    }

    fn resolve_class(&self, name: &str, pos: Pos) -> R<usize> {
        match self.lookup_class(name) {
            Ok(Some(c)) => Ok(c),
            Ok(None) => Err(Diag::new(pos, format!("unknown type `{name}`"))),
            Err(m) => Err(Diag::new(pos, m)),
        }
    }

    fn resolve(&mut self, t: &Type, pos: Pos) -> R<Ty> {
        Ok(match t {
            Type::Void => Ty::Void,
            Type::Int => Ty::Int,
            Type::Bool => Ty::Bool,
            Type::Char => Ty::Char,
            Type::Byte => Ty::Byte,
            Type::Float => Ty::Float,
            Type::Str => Ty::Str,
            Type::Class(n) => {
                if let Some(k) = self.mparams.iter().position(|p| p.name == *n) {
                    return Ok(Ty::Param(PARAM_METHOD | k as u8, self.mparams[k].is_ref));
                }
                if let Some(c) = self.cur
                    && let Some(k) = self.classes[c].tparams.iter().position(|p| p.name == *n)
                {
                    return Ok(self.param_of(c, k));
                }
                let c = self.resolve_class_of(n, 0, pos)?;
                let want = self.classes[c].tparams.len();
                if want > 0 {
                    return Err(Diag::new(
                        pos,
                        format!("`{n}` takes {want} type argument(s): `{n}<...>`"),
                    ));
                }
                Ty::Class(c)
            }
            Type::Inst(n, args) => {
                let c = self.resolve_class_of(n, args.len(), pos)?;
                let want = self.classes[c].tparams.len();
                if want == 0 {
                    return Err(Diag::new(pos, format!("`{n}` isn't generic")));
                }
                if args.len() != want {
                    return Err(Diag::new(
                        pos,
                        format!("`{n}` takes {want} type argument(s), given {}", args.len()),
                    ));
                }
                let mut tys = Vec::with_capacity(args.len());
                for a in args {
                    let t = self.resolve(a, pos)?;
                    if matches!(t, Ty::Void) {
                        return Err(Diag::new(pos, "`void` isn't a type argument"));
                    }
                    tys.push(t);
                }
                let t = self.inst_of(c, tys.clone());
                let Ty::Inst(i) = t else { unreachable!() };
                if self.declared {
                    self.check_args(c, &tys, pos)?;
                } else {
                    self.checks.push((i, self.cur, pos));
                }
                t
            }
            Type::Array(e) => {
                let e = self.resolve(e, pos)?;
                if e == Ty::Void {
                    return Err(Diag::new(pos, "no arrays of `void`"));
                }
                self.array_of(e)
            }
        })
    }

    /// `A.B.C` written as a name / field chain whose first name is not a
    /// local or a field: the class it names, if any.
    fn static_class(&self, fx: &Fx, e: &Expr) -> R<Option<usize>> {
        fn path(e: &Expr) -> Option<String> {
            match &e.kind {
                ExprKind::Name(n) => Some(n.clone()),
                ExprKind::Field(o, n) => Some(format!("{}.{n}", path(o)?)),
                _ => None,
            }
        }
        fn leftmost(e: &Expr) -> Option<&str> {
            match &e.kind {
                ExprKind::Name(n) => Some(n),
                ExprKind::Field(o, _) => leftmost(o),
                _ => None,
            }
        }
        let Some(left) = leftmost(e) else {
            return Ok(None);
        };
        if fx.find(left).is_some()
            || self.has_field(fx.class, left)
            || self.property(fx.class, left).is_some()
            || self.const_owner(fx.class, left).is_some()
        {
            return Ok(None);
        }
        let Some(p) = path(e) else { return Ok(None) };
        self.lookup_class(&p).map_err(|m| Diag::new(e.pos, m))
    }

    /// The class `e` names for a static member (`C.M()`, `Bag<int>.M()`),
    /// as a type; None when it isn't a class.
    fn static_ty(&mut self, fx: &Fx, e: &Expr) -> R<Option<Ty>> {
        if let ExprKind::TypeArgs(inner, targs) = &e.kind
            && let Some(p) = dotted(inner)
            && fx.find(&p).is_none()
        {
            let t = self.resolve(&Type::Inst(p, targs.clone()), e.pos)?;
            return Ok(Some(t));
        }
        match self.static_class(fx, e)? {
            Some(c) => {
                self.no_args(c, e.pos)?;
                Ok(Some(Ty::Class(c)))
            }
            None => Ok(None),
        }
    }

    /// Method `mi`'s hidden parameters: its class's type arguments (a
    /// static method of a generic class), its own (a generic method).
    fn hidden(&self, mi: usize) -> (bool, bool) {
        let m = &self.methods[mi];
        let class = m.is_static && !self.classes[m.class].tparams.is_empty();
        (class, !m.tparams.is_empty() || m.margs.is_some())
    }

    /// Does `t` name a type parameter?
    fn has_param(&self, t: Ty) -> bool {
        match t {
            Ty::Param(..) => true,
            Ty::Inst(i) => self.insts.borrow()[i].1.iter().any(|&a| self.has_param(a)),
            Ty::Array(_) => self.has_param(self.elem_of(t).unwrap()),
            _ => false,
        }
    }

    /// Do class `c`'s objects keep their type (a generic class's, one
    /// derived from it)?
    fn has_type_field(&self, mut c: usize) -> bool {
        loop {
            if self.classes[c].fields.iter().any(|f| f.name == TYPE_FIELD) {
                return true;
            }
            match self.classes[c].base {
                Some(b) => c = b,
                None => return false,
            }
        }
    }

    /// `tys` as the module's run-time type (a tuple: a generic method's
    /// arguments): its index.
    fn type_index(&mut self, tys: &[Ty], tuple: bool, pos: Pos) -> R<u16> {
        let items = tys.iter().map(|&t| self.type_ref(t)).collect();
        let t = TypeList { tuple, items };
        if let Some(&i) = self.type_ids.get(&t) {
            return Ok(i);
        }
        let i = u16::try_from(self.mod_types.len()).map_err(|_| Diag::new(pos, "too many types"))?;
        self.mod_types.push(t.clone());
        self.type_ids.insert(t, i);
        Ok(i)
    }

    /// The code's type context (its class's type arguments, its method's)
    /// in a register; None outside generic code.
    fn ctx_val(&mut self, fx: &mut Fx, pos: Pos) -> R<Option<Val>> {
        if let Some((o, c)) = fx.ctx_obj {
            if self.classes[c].tparams.is_empty() {
                return Ok(None);
            }
            // the object's type as an instance of its synthetic class
            let r = fx.temp(false, pos)?;
            fx.emit(&[op::TYPEOF, r, o]);
            let g = self.class_operand(c, pos)?;
            fx.emit_rrf(op::VIEW, r, r, g);
            return Ok(Some(Val::temp(Ty::Int, r)));
        }
        let cls = if self.classes[fx.class].tparams.is_empty() {
            None
        } else if fx.is_static {
            Some(Val::fixed(Ty::Int, fx.class_ctx.expect("a static method of a generic class's context")))
        } else {
            // `this`'s type as an instance of this class
            let r = fx.temp(false, pos)?;
            fx.emit(&[op::TYPEOF, r, fx.this_reg]);
            let g = self.class_operand(fx.class, pos)?;
            fx.emit_rrf(op::VIEW, r, r, g);
            Some(Val::temp(Ty::Int, r))
        };
        let m = fx.margs.map(|r| Val::fixed(Ty::Int, r));
        Ok(match (cls, m) {
            (Some(c), Some(m)) => {
                fx.release(c);
                let r = fx.temp(false, pos)?;
                fx.emit(&[op::CTX, r, c.reg, m.reg]);
                Some(Val::temp(Ty::Int, r))
            }
            (c, m) => c.or(m),
        })
    }

    /// `tys` (a tuple: a generic method's arguments) as a type at run
    /// time, in a register.
    fn type_val(&mut self, fx: &mut Fx, tys: &[Ty], tuple: bool, pos: Pos) -> R<Val> {
        let i = self.type_index(tys, tuple, pos)?;
        let ctx = if tys.iter().any(|&t| self.has_param(t)) {
            self.ctx_val(fx, pos)?
        } else {
            None
        };
        if let Some(c) = ctx {
            fx.release(c);
        }
        let r = fx.temp(false, pos)?;
        fx.emit_rrf(op::TYPE, r, ctx.map_or(op::NO_REG, |c| c.reg), i);
        Ok(Val::temp(Ty::Int, r))
    }

    /// `r = new` object of type `ty` (a class, an instantiation): `newt`
    /// when its objects keep their type.
    fn emit_new(&mut self, fx: &mut Fx, r: u8, ty: Ty, pos: Pos) -> R<()> {
        let (c, _) = self.class_args(ty).expect("a class");
        if !self.has_type_field(c) {
            let cop = self.class_ref_operand(ty, pos)?;
            fx.emit_rc(op::NEW, r, cop);
            return Ok(());
        }
        let i = self.type_index(&[ty], false, pos)?;
        let ctx = if self.has_param(ty) {
            self.ctx_val(fx, pos)?
        } else {
            None
        };
        if let Some(c) = ctx {
            fx.release(c);
        }
        fx.emit_rrf(op::NEWT, r, ctx.map_or(op::NO_REG, |c| c.reg), i);
        Ok(())
    }

    /// `x is t` / `x as t` / `(t)x` at run time for a type a class
    /// operand can't name (an instantiation, a type parameter): `ist` /
    /// `ast` / `castt`.
    fn type_test(&mut self, fx: &mut Fx, o: u8, v: Val, target: Ty, pos: Pos) -> R<Val> {
        let t = self.type_val(fx, &[target], false, pos)?;
        fx.release(t);
        fx.release(v);
        let (ty, r) = match o {
            op::IST => (Ty::Bool, fx.temp(false, pos)?),
            op::AST => (target, fx.temp(true, pos)?),
            _ => (target, fx.temp(target.rk(), pos)?),
        };
        fx.emit(&[o, r, v.reg, t.reg]);
        Ok(Val::temp(ty, r))
    }

    fn ty_name(&self, t: Ty) -> String {
        match t {
            Ty::Void => "void".into(),
            Ty::Int => "int".into(),
            Ty::Float => "float".into(),
            Ty::Str => "string".into(),
            Ty::Array(i) => format!("{}[]", self.ty_name(self.arrays.borrow()[i])),
            Ty::Bool => "bool".into(),
            Ty::Char => "char".into(),
            Ty::Byte => "byte".into(),
            Ty::Null => "null".into(),
            Ty::Class(c) => shown(&self.classes[c].name).to_string(),
            Ty::Param(p, _) => match self.cur {
                Some(c) if p & PARAM_METHOD == 0 => self.classes[c]
                    .tparams
                    .get(p as usize)
                    .map_or(format!("T{p}"), |t| t.name.clone()),
                _ => self
                    .mparams
                    .get((p & !PARAM_METHOD) as usize)
                    .map_or(format!("M{}", p & !PARAM_METHOD), |t| t.name.clone()),
            },
            Ty::Inst(i) => {
                let (g, args) = self.insts.borrow()[i].clone();
                let args: Vec<String> = args.iter().map(|&a| self.ty_name(a)).collect();
                format!("{}<{}>", shown(&self.classes[g].name), args.join(", "))
            }
        }
    }

    /// Is every `c` an `of`: the class itself, a base class, or an
    /// interface it (or a base class, or an interface it extends) implements?
    fn is_subclass(&self, c: usize, of: usize) -> bool {
        let mut stack = vec![c];
        while let Some(x) = stack.pop() {
            if x == of {
                return true;
            }
            let info = &self.classes[x];
            stack.extend(&info.interfaces);
            stack.extend(info.base);
        }
        false
    }

    /// Can a value of type `from` be stored where `to` is expected?
    fn assignable(&self, from: Ty, to: Ty) -> bool {
        match (from, to) {
            (Ty::Null, t) => t.is_ref(),
            (Ty::Class(_) | Ty::Inst(_) | Ty::Param(..), Ty::Class(_) | Ty::Inst(_)) => {
                let (b, args) = self.class_args(to).unwrap();
                self.as_class(from, b).is_some_and(|a| self.args_fit(b, &a, &args))
            }
            _ => from == to && from != Ty::Void,
        }
    }

    /// Generic class `g`'s arguments `from` where `to` are expected: the
    /// same, but for a variant parameter's (an interface's or a
    /// delegate's): `out`, a reference type assignable to it; `in`, one it
    /// is assignable to.
    fn args_fit(&self, g: usize, from: &[Ty], to: &[Ty]) -> bool {
        from.len() == to.len()
            && from.iter().zip(to).enumerate().all(|(k, (&a, &t))| {
                let refs = a.is_ref() && t.is_ref() && a != Ty::Null && t != Ty::Null;
                a == t
                    || match self.classes[g].tparams.get(k).map_or(0, |p| p.variance) {
                        param_flags::OUT => refs && self.assignable(a, t),
                        param_flags::IN => refs && self.assignable(t, a),
                        _ => false,
                    }
            })
    }

    /// The type parameter of class `c` that is out of place in `t` at an
    /// output position (`output`: a result) or an input one (a
    /// parameter): an `out` one in an input, an `in` one in an output,
    /// either where an invariant parameter takes it.
    fn misplaced(&self, c: usize, t: Ty, output: bool) -> Option<u8> {
        match t {
            Ty::Param(p, _) if p & PARAM_METHOD == 0 => {
                let v = self.classes[c].tparams.get(p as usize).map_or(0, |x| x.variance);
                ((v == param_flags::OUT && !output) || (v == param_flags::IN && output)).then_some(p)
            }
            Ty::Inst(i) => {
                let (g, args) = self.insts.borrow()[i].clone();
                args.iter().enumerate().find_map(|(k, &a)| {
                    match self.classes[g].tparams.get(k).map_or(0, |x| x.variance) {
                        param_flags::OUT => self.misplaced(c, a, output),
                        param_flags::IN => self.misplaced(c, a, !output),
                        _ => self.misplaced(c, a, output).or_else(|| self.misplaced(c, a, !output)),
                    }
                })
            }
            Ty::Array(_) => {
                let e = self.elem_of(t).unwrap();
                self.misplaced(c, e, output).or_else(|| self.misplaced(c, e, !output))
            }
            _ => None,
        }
    }

    /// An interface or delegate with `in` / `out` parameters uses each
    /// only where it may: an `out` one in results, an `in` one in
    /// parameters (C#'s rule), its base interfaces as results.
    fn check_variance(&mut self, c: usize) -> R<()> {
        if self.classes[c].tparams.iter().all(|p| p.variance == 0) {
            return Ok(());
        }
        let pos = self.decls[self.classes[c].decl.unwrap()].0.pos;
        let what = |g: &Self, p: u8, at: &str| {
            let tp = &g.classes[c].tparams[p as usize];
            let v = if tp.variance == param_flags::OUT { "out" } else { "in" };
            format!("`{v} {}` can't be used in {at}", tp.name)
        };
        for t in self.supers(c) {
            if let Some(p) = self.misplaced(c, t, true) {
                return Err(Diag::new(pos, what(self, p, "a base interface's arguments that way")));
            }
        }
        let mut methods: Vec<usize> = self.classes[c].methods.values().copied().collect();
        methods.sort_unstable();
        for mi in methods {
            let m = &self.methods[mi];
            let (ret, params, mpos, name) = (m.ret, m.params.clone(), m.pos, m.name.clone());
            if let Some(p) = self.misplaced(c, ret, true) {
                return Err(Diag::new(mpos, what(self, p, &format!("`{name}`'s result"))));
            }
            for t in params {
                if let Some(p) = self.misplaced(c, t, false) {
                    return Err(Diag::new(mpos, what(self, p, &format!("`{name}`'s parameters"))));
                }
            }
        }
        Ok(())
    }

    /// `v` as a `want`: an int widens to a float, anything else must be
    /// assignable.
    fn coerce(&self, fx: &mut Fx, v: Val, want: Ty, pos: Pos) -> R<Val> {
        if matches!(v.ty, Ty::Char | Ty::Byte) && want == Ty::Int {
            return Ok(Val { ty: Ty::Int, ..v });
        }
        if matches!(v.ty, Ty::Int | Ty::Char | Ty::Byte) && want == Ty::Float {
            fx.release(v);
            let r = fx.temp(false, pos)?;
            fx.emit(&[op::I2F, r, v.reg]);
            return Ok(Val::temp(Ty::Float, r));
        }
        if v.ty == Ty::Void {
            return Err(Diag::new(pos, "this has no value (`void`)"));
        }
        self.expect_ty(v.ty, want, pos)?;
        Ok(v)
    }

    /// `v` (a `want` already) in a register of `want`'s kind: a `null`
    /// for a type parameter moves into one (the placeholders read their
    /// parameter from the register).
    fn in_kind(&self, fx: &mut Fx, v: Val, want: Ty, pos: Pos) -> R<Val> {
        let k = want.rk();
        if !matches!(k, Rk::Param(_)) || fx.kinds[v.reg as usize] == k {
            return Ok(v);
        }
        fx.release(v);
        let r = fx.temp(k, pos)?;
        fx.mov(r, v.reg);
        Ok(Val::temp(want, r))
    }

    /// The value of type `got` just stored in `reg` as a `want` (in place).
    fn coerce_in(&self, fx: &mut Fx, reg: u8, got: Ty, want: Ty, pos: Pos) -> R<()> {
        if matches!(got, Ty::Char | Ty::Byte) && want == Ty::Int {
            return Ok(());
        }
        if matches!(got, Ty::Int | Ty::Char | Ty::Byte) && want == Ty::Float {
            fx.emit(&[op::I2F, reg, reg]);
            return Ok(());
        }
        self.expect_ty(got, want, pos)
    }

    fn expect_ty(&self, got: Ty, want: Ty, pos: Pos) -> R<()> {
        if self.assignable(got, want) {
            Ok(())
        } else {
            Err(Diag::new(
                pos,
                format!(
                    "expected `{}`, found `{}`",
                    self.ty_name(want),
                    self.ty_name(got)
                ),
            ))
        }
    }

    // --- declarations ---

    /// The classes and methods a library module defines, as seen by the code
    /// being compiled.
    fn declare_library(&mut self, li: usize, lib: &Module) -> R<()> {
        let at = Pos::default();
        let pkg = lib.str(lib.name).to_string();
        let mut ids = Vec::with_capacity(lib.classes.len());
        for c in &lib.classes {
            let name = lib.str(c.name).to_string();
            if self.by_name.contains_key(&name) {
                return Err(Diag::new(
                    at,
                    format!("class `{name}` is defined twice (library `{pkg}`)"),
                ));
            }
            let id = self.classes.len();
            self.by_name.insert(name.clone(), id);
            self.classes.push(ClassInfo {
                name,
                base: None,
                fields: vec![],
                methods: HashMap::new(),
                ctor: None,
                own: None,
                decl: None,
                is_interface: c.is(class_flags::INTERFACE),
                is_abstract: c.is(class_flags::ABSTRACT),
                interfaces: vec![],
                is_delegate: c.is(class_flags::DELEGATE),
                lib: Some(li),
                consts: HashMap::new(),
                tparams: c
                    .type_params
                    .iter()
                    .enumerate()
                    .map(|(k, p)| TParam {
                        name: format!("T{k}"),
                        class: p.flags & param_flags::CLASS != 0,
                        bounds: vec![],
                        is_ref: p.flags & param_flags::CLASS != 0 || !p.bounds.is_empty(),
                        variance: p.flags & (param_flags::OUT | param_flags::IN),
                    })
                    .collect(),
                base_ty: None,
                iface_tys: vec![],
            });
            ids.push(id);
        }
        let damaged = |what: &str| Diag::new(at, format!("library `{pkg}`: {what} is damaged"));
        // a lib-local class index → ours (a plain class)
        let class_of = |g: &Gen, c: u32| -> R<usize> {
            let name = lib.class_name(c);
            g.by_name.get(name).copied().ok_or_else(|| {
                Diag::new(
                    at,
                    format!("library `{pkg}` needs class `{name}`, which isn't loaded"),
                )
            })
        };
        // a lib-local class index (or instantiation) as a type, seen from
        // class `ctx`'s code (its parameters)
        fn class_ty(
            g: &Gen,
            lib: &Module,
            c: u32,
            ctx: usize,
            mp: &[TParam],
            class_of: &dyn Fn(&Gen, u32) -> R<usize>,
            damaged: &dyn Fn(&str) -> Diag,
        ) -> R<Ty> {
            let n = lib.classes.len() + lib.import_classes.len();
            if (c as usize) < n {
                return Ok(Ty::Class(class_of(g, c)?));
            }
            let inst = lib.insts.get(c as usize - n).ok_or_else(|| damaged("a class index"))?;
            if inst.class as usize >= n {
                return Err(damaged("an instantiation"));
            }
            let gc = class_of(g, inst.class)?;
            if g.classes[gc].tparams.len() != inst.args.len() {
                return Err(damaged("an instantiation"));
            }
            let args = inst
                .args
                .iter()
                .map(|&t| type_of(g, lib, t, ctx, mp, class_of, damaged))
                .collect::<R<Vec<_>>>()?;
            Ok(g.inst_of(gc, args))
        }
        fn type_of(
            g: &Gen,
            lib: &Module,
            t: TypeRef,
            ctx: usize,
            mp: &[TParam],
            class_of: &dyn Fn(&Gen, u32) -> R<usize>,
            damaged: &dyn Fn(&str) -> Diag,
        ) -> R<Ty> {
            let mut ty = match t.kind {
                Kind::Void => Ty::Void,
                Kind::Int => Ty::Int,
                Kind::Bool => Ty::Bool,
                Kind::Float => Ty::Float,
                Kind::Str => Ty::Str,
                Kind::Char => Ty::Char,
                Kind::Byte => Ty::Byte,
                Kind::Ref => class_ty(g, lib, t.class, ctx, mp, class_of, damaged)?,
                Kind::Param => {
                    let k = t.class as u8;
                    let p = if k & PARAM_METHOD != 0 {
                        mp.get((k & !PARAM_METHOD) as usize)
                    } else {
                        g.classes[ctx].tparams.get(k as usize)
                    };
                    let p = p.ok_or_else(|| damaged("a type parameter"))?;
                    if t.class > 0xFF {
                        return Err(damaged("a type parameter"));
                    }
                    Ty::Param(k, p.is_ref)
                }
            };
            for _ in 0..t.dims {
                ty = g.array_of(ty);
            }
            Ok(ty)
        }
        // classes are in base-first order (the loader checks it)
        for (i, c) in lib.classes.iter().enumerate() {
            let id = ids[i];
            let ty_of = |g: &Gen, t: TypeRef| type_of(g, lib, t, id, &[], &class_of, &damaged);
            let mut base_ty = None;
            let base = if c.super_class == NONE {
                None
            } else {
                let t = class_ty(self, lib, c.super_class, id, &[], &class_of, &damaged)?;
                if matches!(t, Ty::Inst(_)) {
                    base_ty = Some(t);
                }
                self.class_args(t).map(|x| x.0)
            };
            for (k, p) in c.type_params.iter().enumerate() {
                let bounds = p.bounds.iter().map(|&b| ty_of(self, b)).collect::<R<Vec<_>>>()?;
                self.classes[id].tparams[k].bounds = bounds;
            }
            let mut fields: Vec<FieldInfo> = match base {
                Some(b) => self.classes[b]
                    .fields
                    .iter()
                    .map(|f| FieldInfo {
                        name: f.name.clone(),
                        ..*f
                    })
                    .collect(),
                None => vec![],
            };
            for f in &c.fields {
                fields.push(FieldInfo {
                    name: lib.str(f.name).to_string(),
                    ty: ty_of(self, f.ty)?,
                    owner: id,
                    private: f.flags & field_flags::PRIVATE != 0,
                    event: f.flags & field_flags::EVENT != 0,
                });
            }
            let iface_tys = c
                .interfaces
                .iter()
                .map(|&i| class_ty(self, lib, i, id, &[], &class_of, &damaged))
                .collect::<R<Vec<_>>>()?;
            let interfaces = iface_tys.iter().map(|&t| self.class_args(t).unwrap().0).collect();
            let mut consts = HashMap::new();
            for k in &c.consts {
                let damaged = || {
                    Diag::new(
                        at,
                        format!("library `{pkg}`: const `{}` is damaged", lib.str(k.name)),
                    )
                };
                let (ty, value) = match k.kind {
                    Kind::Int => (Ty::Int, Lit::Int(k.value as i32)),
                    Kind::Byte if k.value <= 255 => (Ty::Byte, Lit::Int(k.value as i32)),
                    Kind::Bool if k.value <= 1 => (Ty::Bool, Lit::Bool(k.value != 0)),
                    Kind::Float => (Ty::Float, Lit::Float(f32::from_bits(k.value))),
                    Kind::Char => (Ty::Char, Lit::Char(k.value)),
                    Kind::Str => {
                        let s = lib.strings.get(k.value as usize).ok_or_else(damaged)?;
                        (Ty::Str, Lit::Str(s.clone()))
                    }
                    _ => return Err(damaged()),
                };
                consts.insert(
                    lib.str(k.name).to_string(),
                    ConstInfo {
                        ty,
                        value: Some(value),
                        private: k.flags & field_flags::PRIVATE != 0,
                        src: None,
                        busy: false,
                        pos: at,
                    },
                );
            }
            self.classes[id].base = base;
            self.classes[id].base_ty = base_ty;
            self.classes[id].fields = fields;
            self.classes[id].interfaces = interfaces;
            self.classes[id].iface_tys = iface_tys;
            self.classes[id].consts = consts;
        }
        for m in &lib.methods {
            let class = *ids.get(m.class as usize).ok_or_else(|| damaged("a method's class"))?;
            let mut mp: Vec<TParam> = m
                .type_params
                .iter()
                .enumerate()
                .map(|(k, p)| TParam {
                    name: format!("M{k}"),
                    class: p.flags & param_flags::CLASS != 0,
                    bounds: vec![],
                    is_ref: p.flags & param_flags::CLASS != 0 || !p.bounds.is_empty(),
                    variance: 0,
                })
                .collect();
            for (k, p) in m.type_params.iter().enumerate() {
                let bounds = p
                    .bounds
                    .iter()
                    .map(|&b| type_of(self, lib, b, class, &mp, &class_of, &damaged))
                    .collect::<R<Vec<_>>>()?;
                mp[k].bounds = bounds;
            }
            let ty_of = |g: &Gen, t: TypeRef| type_of(g, lib, t, class, &mp, &class_of, &damaged);
            let is_static = m.is(flags::STATIC);
            let skip = !is_static as usize;
            // (the hidden parameters last: docs/generics.md "Types at run time")
            let hidden = (is_static && !self.classes[class].tparams.is_empty()) as usize + (!mp.is_empty()) as usize;
            let shown = m.params.len().checked_sub(skip + hidden).ok_or_else(|| damaged("a method"))?;
            let params = m
                .params
                .iter()
                .skip(skip)
                .take(shown)
                .map(|&t| ty_of(self, t))
                .collect::<R<Vec<_>>>()?;
            let names = m.info.iter().map(|i| lib.str(i.name).to_string()).collect();
            let defaults = m
                .info
                .iter()
                .zip(&params)
                .map(|(i, &t)| match (i.default, t) {
                    (ParamDefault::Null, _) => Some(Lit::Null),
                    (ParamDefault::Str(s), _) => Some(Lit::Str(lib.str(s).to_string())),
                    (ParamDefault::Word(w), Ty::Int) => Some(Lit::Int(w as i32)),
                    (ParamDefault::Word(w), Ty::Float) => Some(Lit::Float(f32::from_bits(w))),
                    (ParamDefault::Word(w), Ty::Char) => Some(Lit::Char(w)),
                    (ParamDefault::Word(w), Ty::Byte) => Some(Lit::Int(w as i32)),
                    (ParamDefault::Word(w), Ty::Bool) => Some(Lit::Bool(w != 0)),
                    _ => None,
                })
                .collect();
            let mi = self.methods.len();
            let name = lib.str(m.name).to_string();
            // a const's getter (for modules compiled before it was one):
            // the const is what this module sees
            let getter = is_static
                && params.is_empty()
                && name
                    .strip_prefix("get_")
                    .is_some_and(|n| self.classes[class].consts.contains_key(n));
            if m.is(flags::CTOR) {
                self.classes[class].ctor = Some(mi);
            } else if !getter {
                self.classes[class].methods.insert(name.clone(), mi);
            }
            self.methods.push(MethodInfo {
                class,
                name,
                params,
                names,
                defaults,
                ret: ty_of(self, m.ret)?,
                is_static,
                is_extern: m.is(flags::NATIVE),
                is_ctor: m.is(flags::CTOR),
                private: m.is(flags::PRIVATE),
                is_virtual: m.is(flags::VIRTUAL),
                is_abstract: m.is(flags::ABSTRACT),
                pos: at,
                own: None,
                via: None,
                tparams: mp,
                margs: None,
            });
        }
        Ok(())
    }

    /// Register the own classes, order them base first, then lay out fields
    /// and collect method signatures.
    fn declare(&mut self) -> R<()> {
        let first = self.classes.len();
        for d in 0..self.decls.len() {
            let (decl, scope) = self.decls[d];
            let ns = &self.scopes[scope].namespace;
            let mut name = if ns.is_empty() {
                decl.name.clone()
            } else {
                format!("{ns}.{}", decl.name)
            };
            if !decl.type_params.is_empty() {
                name = format!("{name}`{}", decl.type_params.len());
            }
            if self.by_name.contains_key(&name) {
                return Err(Diag::new(
                    decl.pos,
                    format!("class `{name}` is declared twice"),
                ));
            }
            if let Some(p) = decl.type_params.iter().find(|p| p.variance != 0)
                && !decl.is_interface
                && !decl.is_delegate
            {
                return Err(Diag::new(
                    p.pos,
                    format!("`{}`: only an interface's or a delegate's type parameters are `in` / `out`", p.name),
                ));
            }
            self.by_name.insert(name.clone(), self.classes.len());
            self.classes.push(ClassInfo {
                name,
                base: None,
                fields: vec![],
                methods: HashMap::new(),
                ctor: None,
                own: None,
                decl: Some(d),
                is_interface: decl.is_interface,
                is_abstract: decl.is_abstract || decl.is_interface,
                interfaces: vec![],
                is_delegate: decl.is_delegate,
                lib: None,
                consts: HashMap::new(),
                tparams: decl
                    .type_params
                    .iter()
                    .map(|p| TParam {
                        name: p.name.clone(),
                        class: p.class,
                        bounds: vec![],
                        is_ref: p.class || !p.bounds.is_empty(),
                        variance: p.variance,
                    })
                    .collect(),
                base_ty: None,
                iface_tys: vec![],
            });
            if decl.type_params.len() > PARAM_METHOD as usize {
                return Err(Diag::new(decl.pos, "too many type parameters"));
            }
        }
        // type parameters' bounds, then bases, resolved in each class's
        // scope: a class's base class comes first, the rest are interfaces
        for d in 0..self.decls.len() {
            let (decl, scope) = self.decls[d];
            self.scope = scope;
            self.cur = Some(first + d);
            for (k, p) in decl.type_params.iter().enumerate() {
                if self.lookup_class(&p.name).ok().flatten().is_some() {
                    return Err(Diag::new(
                        p.pos,
                        format!("type parameter `{}` has a class's name", p.name),
                    ));
                }
                for (j, b) in p.bounds.iter().enumerate() {
                    let t = self.resolve(b, p.pos)?;
                    let Some((bc, _)) = self.class_args(t) else {
                        return Err(Diag::new(
                            p.pos,
                            format!("`{}` is a class or an interface `{}` must be: not `{}`", p.name, p.name, self.ty_name(t)),
                        ));
                    };
                    if j > 0 && !self.classes[bc].is_interface {
                        return Err(Diag::new(
                            p.pos,
                            format!("`where {}`: a class first, then interfaces", p.name),
                        ));
                    }
                    self.classes[first + d].tparams[k].bounds.push(t);
                }
            }
        }
        for d in 0..self.decls.len() {
            let (decl, scope) = self.decls[d];
            self.scope = scope;
            self.cur = Some(first + d);
            for (k, bt) in decl.bases.iter().enumerate() {
                let t = self.resolve(bt, decl.pos)?;
                let b = self.ty_name(t);
                let Some((bc, _)) = self.class_args(t) else {
                    return Err(Diag::new(decl.pos, format!("`{b}` can't be a base")));
                };
                if !self.classes[bc].is_interface {
                    if decl.is_interface {
                        return Err(Diag::new(
                            decl.pos,
                            format!("an interface extends interfaces only: `{b}` is a class"),
                        ));
                    }
                    if k > 0 {
                        return Err(Diag::new(
                            decl.pos,
                            format!("the base class `{b}` must come first (one base class)"),
                        ));
                    }
                    self.classes[first + d].base = Some(bc);
                    if matches!(t, Ty::Inst(_)) {
                        self.classes[first + d].base_ty = Some(t);
                    }
                } else if self.classes[first + d].interfaces.contains(&bc) {
                    return Err(Diag::new(decl.pos, format!("`{}` is listed twice", self.classes[bc].name)));
                } else {
                    self.classes[first + d].interfaces.push(bc);
                    self.classes[first + d].iface_tys.push(t);
                }
            }
            // every delegate type derives from `Ferrite.Delegate` (its
            // invocation list), when there is one
            if decl.is_delegate {
                self.classes[first + d].base = self.by_name.get(DELEGATE).copied();
            }
        }
        // base-first order of the own classes (library bases are done)
        let mut state = vec![0u8; self.decls.len()]; // 0 new, 1 visiting, 2 done
        let mut order: Vec<usize> = Vec::new();
        for d in 0..self.decls.len() {
            let mut stack = vec![d];
            while let Some(&top) = stack.last() {
                match state[top] {
                    2 => {
                        stack.pop();
                        continue;
                    }
                    1 => {
                        state[top] = 2;
                        order.push(top);
                        stack.pop();
                        continue;
                    }
                    _ => {}
                }
                state[top] = 1;
                let c = &self.classes[first + top];
                let deps: Vec<usize> = c
                    .base
                    .iter()
                    .chain(&c.interfaces)
                    .copied()
                    .filter(|&b| b >= first)
                    .collect();
                for b in deps {
                    match state[b - first] {
                        0 => stack.push(b - first),
                        1 => {
                            let decl = self.decls[top].0;
                            return Err(Diag::new(
                                decl.pos,
                                format!("class `{}` inherits from itself", decl.name),
                            ));
                        }
                        _ => {}
                    }
                }
            }
        }
        self.check_pending()?;
        for (k, &d) in order.iter().enumerate() {
            self.classes[first + d].own = Some(k as u32);
            self.own_classes.push(first + d);
        }
        for &d in &order {
            let (decl, scope) = self.decls[d];
            self.scope = scope;
            let c = first + d;
            self.cur = Some(c);
            let base = self.classes[c].base;
            let mut fields: Vec<FieldInfo> = match base {
                Some(b) => self.classes[b]
                    .fields
                    .iter()
                    .map(|f| FieldInfo {
                        name: f.name.clone(),
                        ..*f
                    })
                    .collect(),
                None => vec![],
            };
            if decl.is_interface && (!decl.fields.is_empty() || !decl.ctors.is_empty()) {
                return Err(Diag::new(
                    decl.pos,
                    "an interface has methods only (no fields or constructors)",
                ));
            }
            // a generic class's objects keep their type (`newt` sets it)
            if !decl.type_params.is_empty()
                && !decl.is_interface
                && !fields.iter().any(|f| f.name == TYPE_FIELD)
            {
                fields.push(FieldInfo {
                    name: TYPE_FIELD.to_string(),
                    ty: Ty::Int,
                    owner: c,
                    private: true,
                    event: false,
                });
            }
            for (k, f) in decl.fields.iter().enumerate() {
                if f.mods.is_const {
                    self.declare_const(d, c, k, &fields)?;
                    continue;
                }
                if f.mods.is_static {
                    return Err(Diag::new(
                        f.pos,
                        "static fields are not allowed (no global state): keep it in an object, or make it a `const`",
                    ));
                }
                if fields.iter().any(|x| x.name == f.name) {
                    return Err(Diag::new(
                        f.pos,
                        format!("field `{}` is already declared", f.name),
                    ));
                }
                if self.const_owner(c, &f.name).is_some() {
                    return Err(Diag::new(
                        f.pos,
                        format!("`{}` is already declared (a const)", f.name),
                    ));
                }
                let ty = self.resolve(&f.ty, f.pos)?;
                if ty == Ty::Void {
                    return Err(Diag::new(f.pos, "a field can't be `void`"));
                }
                if f.mods.is_event && self.delegate_of(ty).is_none() {
                    return Err(Diag::new(f.pos, "an event's type is a delegate"));
                }
                if f.mods.is_async {
                    return Err(Diag::new(f.pos, "`async` is a method's"));
                }
                fields.push(FieldInfo {
                    name: f.name.clone(),
                    ty,
                    owner: c,
                    private: f.mods.is_private,
                    event: f.mods.is_event,
                });
            }
            self.classes[c].fields = fields;
        }
        // the consts' values (in the order written, so the errors are)
        for &d in &order {
            let c = first + d;
            for f in &self.decls[d].0.fields {
                if f.mods.is_const {
                    self.const_value(c, &f.name, f.pos)?;
                }
            }
        }
        for &d in &order {
            let (decl, scope) = self.decls[d];
            self.scope = scope;
            let c = first + d;
            self.cur = Some(c);
            if !decl.is_interface {
                self.declare_ctor(d, c)?;
            }
            for (k, m) in decl.methods.iter().enumerate() {
                self.declare_method(d, c, k, m)?;
            }
        }
        for &c in &self.own_classes.clone() {
            self.cur = Some(c);
            self.check_implemented(c)?;
            self.check_const_names(c)?;
            self.check_variance(c)?;
        }
        self.cur = None;
        if self.library {
            for &d in &order {
                for f in &self.decls[d].0.fields {
                    if f.mods.is_const && !f.mods.is_private {
                        self.const_getter(first + d, &f.name, f.pos)?;
                    }
                }
            }
        }
        if self.own_methods.len() > u16::MAX as usize || self.own_classes.len() > u16::MAX as usize
        {
            return Err(Diag::new(Pos::default(), "too many classes or methods"));
        }
        Ok(())
    }

    /// The constructor of class `c` (implicit when absent).
    fn declare_ctor(&mut self, d: usize, c: usize) -> R<()> {
        let decl = self.decls[d].0;
        {
            if decl.ctors.len() > 1 {
                return Err(Diag::new(
                    decl.ctors[1].pos,
                    "only one constructor per class (no overloading yet)",
                ));
            }
            let (params, pos, private) = match decl.ctors.first() {
                Some(k) if k.mods.is_async => {
                    return Err(Diag::new(k.pos, "a constructor can't be `async`"));
                }
                Some(k) => (self.params(&k.params)?, k.pos, k.mods.is_private),
                None => (vec![], decl.pos, false),
            };
            let (names, defaults) = match decl.ctors.first() {
                Some(k) => self.param_info(c, &k.params, &params)?,
                None => (vec![], vec![]),
            };
            let ctor = MethodInfo {
                class: c,
                name: ".ctor".into(),
                params,
                names,
                defaults,
                ret: Ty::Void,
                is_static: false,
                is_extern: false,
                is_ctor: true,
                private,
                is_virtual: false,
                is_abstract: false,
                pos,
                own: None,
                via: None,
                tparams: vec![],
                margs: None,
            };
            let mi = self.add_own_method(d, None, ctor);
            self.classes[c].ctor = Some(mi);
        }
        Ok(())
    }

    /// Method `k` of class `c`: its signature and the override rules.
    fn declare_method(&mut self, d: usize, c: usize, k: usize, m: &MethodDecl) -> R<()> {
        let decl = self.decls[d].0;
        let err = |msg: String| Err(Diag::new(m.pos, msg));
        let n = &m.name;
        let md = m.mods;
        let in_iface = decl.is_interface;
        if in_iface
            && (md.is_static || md.is_extern || md.is_virtual || md.is_override || md.is_private)
        {
            return err(format!("interface method `{n}` takes no modifiers"));
        }
        if md.is_static && (md.is_virtual || md.is_override || md.is_abstract) {
            return err(format!(
                "a static method can't be virtual, override or abstract: `{n}`"
            ));
        }
        if md.is_private && (md.is_virtual || md.is_override || md.is_abstract) {
            return err(format!(
                "a private method can't be virtual, override or abstract: `{n}`"
            ));
        }
        if md.is_extern && !self.classes[c].tparams.is_empty() {
            return err(format!(
                "`{n}`: a generic class has no extern methods (a native has one signature)"
            ));
        }
        if md.is_extern && md.is_abstract {
            return err(format!("`{n}` can't be both extern and abstract"));
        }
        if md.is_async && (md.is_extern || md.is_abstract || in_iface) {
            return err(format!("`{n}`: an `async` method has a body (`async` isn't part of a signature)"));
        }
        if md.is_abstract && !decl.is_abstract {
            return err(format!(
                "abstract method `{n}` in a class that isn't abstract"
            ));
        }
        if md.is_virtual as u8 + md.is_override as u8 + md.is_abstract as u8 > 1
            && !(md.is_abstract && md.is_override)
        {
            return err(format!("`{n}`: one of virtual / override / abstract"));
        }
        if self.classes[c].methods.contains_key(n) {
            return err(format!(
                "method `{n}` is already declared (no overloading yet)"
            ));
        }
        if !m.type_params.is_empty() {
            if md.is_extern {
                return err(format!("generic method `{n}`: not extern (a native has one signature)"));
            }
            if m.type_params.len() > PARAM_OPEN as usize {
                return err(format!("`{n}`: too many type parameters"));
            }
        }
        self.mparams = self.declare_tparams(&m.type_params)?;
        // an override takes its base's constraints (C#'s rule)
        if md.is_override
            && !m.type_params.is_empty()
            && let Some(b) = self.classes[c].base.and_then(|b| self.lookup_method(b, n))
        {
            if m.type_params.iter().any(|p| p.class || !p.bounds.is_empty()) {
                self.mparams = vec![];
                return err(format!(
                    "`{n}`: an override's type parameters have its base's constraints (leave out `where`)"
                ));
            }
            let this = self.this_ty(c);
            let b = self.through(b, this);
            if self.methods[b].tparams.len() == m.type_params.len() {
                let theirs = self.methods[b].tparams.clone();
                for (mine, t) in self.mparams.iter_mut().zip(theirs) {
                    *mine = TParam { name: mine.name.clone(), ..t };
                }
            }
        }
        let r = self.declare_method_typed(d, c, k, m);
        self.mparams = vec![];
        r
    }

    /// A method's (or class's) type parameters: their names, then their
    /// bounds (the parameters in scope, `self.mparams` for a method's).
    fn declare_tparams(&mut self, ps: &[TypeParamDecl]) -> R<Vec<TParam>> {
        let mut out: Vec<TParam> = ps
            .iter()
            .map(|p| TParam {
                name: p.name.clone(),
                class: p.class,
                bounds: vec![],
                is_ref: p.class || !p.bounds.is_empty(),
                variance: 0,
            })
            .collect();
        if let Some(p) = ps.iter().find(|p| p.variance != 0) {
            return Err(Diag::new(
                p.pos,
                format!("`{}`: only an interface's or a delegate's type parameters are `in` / `out`", p.name),
            ));
        }
        let class_names: Vec<String> = self
            .cur
            .map(|c| self.classes[c].tparams.iter().map(|t| t.name.clone()).collect())
            .unwrap_or_default();
        for p in ps {
            if class_names.contains(&p.name) || self.lookup_class(&p.name).ok().flatten().is_some() {
                return Err(Diag::new(
                    p.pos,
                    format!("type parameter `{}` has the name of a type in scope", p.name),
                ));
            }
        }
        self.mparams = out.clone();
        for (k, p) in ps.iter().enumerate() {
            for (j, b) in p.bounds.iter().enumerate() {
                let t = self.resolve(b, p.pos)?;
                let Some((bc, _)) = self.class_args(t) else {
                    return Err(Diag::new(
                        p.pos,
                        format!("`{}` must be a class or an interface, not `{}`", p.name, self.ty_name(t)),
                    ));
                };
                if j > 0 && !self.classes[bc].is_interface {
                    return Err(Diag::new(
                        p.pos,
                        format!("`where {}`: a class first, then interfaces", p.name),
                    ));
                }
                out[k].bounds.push(t);
            }
        }
        Ok(out)
    }

    /// `declare_method` with the method's type parameters in scope.
    fn declare_method_typed(&mut self, d: usize, c: usize, k: usize, m: &MethodDecl) -> R<()> {
        let decl = self.decls[d].0;
        let err = |msg: String| Err(Diag::new(m.pos, msg));
        let n = &m.name;
        let md = m.mods;
        let in_iface = decl.is_interface;
        let is_abstract = md.is_abstract || in_iface;
        let params = self.params(&m.params)?;
        let (names, defaults) = self.param_info(c, &m.params, &params)?;
        let info = MethodInfo {
            class: c,
            name: n.clone(),
            params,
            names,
            defaults,
            ret: self.resolve(&m.ret, m.pos)?,
            is_static: md.is_static,
            is_extern: md.is_extern,
            is_ctor: false,
            private: md.is_private,
            is_virtual: (md.is_virtual || md.is_override || md.is_abstract) && !in_iface,
            is_abstract,
            pos: m.pos,
            own: None,
            via: None,
            tparams: self.mparams.clone(),
            margs: None,
        };
        let inherited = self.classes[c].base.and_then(|b| self.lookup_method(b, n));
        match (inherited, md.is_override) {
            (Some(b), true) => {
                let this = self.this_ty(c);
                let b = self.through(b, this);
                let bm = &self.methods[b];
                if !bm.is_virtual {
                    return err(format!(
                        "`{n}` overrides a method that isn't virtual, abstract or override"
                    ));
                }
                if bm.params != info.params || bm.ret != info.ret || bm.tparams.len() != info.tparams.len() {
                    return err(format!("`{n}` overrides with a different signature"));
                }
            }
            (None, true) => return err(format!("`{n}`: no inherited method to override")),
            (Some(_), false) => {
                return err(format!(
                    "`{n}` hides an inherited method: override a virtual one with `override` (no hiding)"
                ));
            }
            (None, false) => {}
        }
        let mi = self.add_own_method(d, Some(k), info);
        self.classes[c].methods.insert(n.clone(), mi);
        Ok(())
    }

    /// Every interface method a class (or interface) sees, by name.
    fn interface_methods(&self, c: usize) -> Vec<usize> {
        let mut out: Vec<usize> = vec![];
        let mut seen: Vec<usize> = vec![];
        let mut stack: Vec<usize> = vec![];
        let mut k = Some(c);
        while let Some(x) = k {
            stack.extend(&self.classes[x].interfaces);
            k = self.classes[x].base;
        }
        while let Some(i) = stack.pop() {
            if seen.contains(&i) {
                continue;
            }
            seen.push(i);
            out.extend(self.classes[i].methods.values());
            stack.extend(&self.classes[i].interfaces);
        }
        out
    }

    /// A concrete class implements every abstract and interface method; an
    /// implementation of an interface method is a public instance method with
    /// its signature.
    fn check_implemented(&mut self, c: usize) -> R<()> {
        if self.classes[c].is_interface {
            return Ok(());
        }
        let this = self.this_ty(c);
        for im in self.interface_methods(c) {
            let im = self.through(im, this);
            let found = self
                .lookup_method(c, &self.methods[im].name)
                .map(|m| self.through(m, this));
            let info = &self.classes[c];
            let pos = self.decls[info.decl.unwrap()].0.pos;
            let want = &self.methods[im];
            let iname = &self.classes[want.class].name;
            let same_tparams = |m: &MethodInfo| {
                m.tparams.len() == want.tparams.len()
                    && m.tparams.iter().zip(&want.tparams).all(|(a, b)| a.class == b.class && a.bounds == b.bounds)
            };
            match found.map(|m| &self.methods[m]) {
                Some(m)
                    if !m.is_static
                        && !m.private
                        && m.params == want.params
                        && m.ret == want.ret
                        && same_tparams(m) =>
                {
                    if m.is_abstract && !info.is_abstract {
                        return Err(Diag::new(
                            pos,
                            format!("`{}` doesn't implement `{iname}.{}`", info.name, want.name),
                        ));
                    }
                }
                Some(_) => {
                    return Err(Diag::new(
                        pos,
                        format!(
                            "`{}.{}` doesn't match `{iname}.{}` (a public instance method with the same signature)",
                            info.name, want.name, want.name
                        ),
                    ));
                }
                None if info.is_abstract => {}
                None => {
                    return Err(Diag::new(
                        pos,
                        format!("`{}` doesn't implement `{iname}.{}`", info.name, want.name),
                    ));
                }
            }
        }
        let info = &self.classes[c];
        let pos = self.decls[info.decl.unwrap()].0.pos;
        if !info.is_abstract {
            let mut k = Some(c);
            while let Some(x) = k {
                for &m in self.classes[x].methods.values() {
                    let name = &self.methods[m].name;
                    if self.methods[m].is_abstract
                        && self
                            .lookup_method(c, name)
                            .is_some_and(|d| self.methods[d].is_abstract)
                    {
                        return Err(Diag::new(
                            pos,
                            format!(
                                "`{}` doesn't override abstract `{}.{name}`",
                                info.name, self.classes[x].name
                            ),
                        ));
                    }
                }
                k = self.classes[x].base;
            }
        }
        Ok(())
    }

    fn add_own_method(&mut self, decl: usize, k: Option<usize>, mut m: MethodInfo) -> usize {
        let mi = self.methods.len();
        m.own = Some(self.own_methods.len() as u32);
        self.own_methods.push(mi);
        self.sources.insert(mi, (decl, k));
        self.methods.push(m);
        mi
    }

    /// The parameters' names and defaults (`tys`: their types) of a method
    /// of class `c`.
    fn param_info(
        &mut self,
        c: usize,
        ps: &[Param],
        tys: &[Ty],
    ) -> R<(Vec<String>, Vec<Option<Lit>>)> {
        let mut defaults: Vec<Option<Lit>> = vec![];
        for (p, &t) in ps.iter().zip(tys) {
            let d = match &p.default {
                None if defaults.iter().any(Option::is_some) => {
                    return Err(Diag::new(
                        p.pos,
                        format!(
                            "parameter `{}` needs a default too: it follows one that has",
                            p.name
                        ),
                    ));
                }
                None => None,
                Some(e) if matches!(e.kind, ExprKind::Null) && t.is_ref() => Some(Lit::Null),
                Some(e) => {
                    let (got, v) = self.const_expr(c, e)?;
                    match self.const_as(got, v, t) {
                        Some(v) => Some(v),
                        None => {
                            return Err(Diag::new(
                                e.pos,
                                format!("the default of `{}` isn't a constant of its type", p.name),
                            ));
                        }
                    }
                }
            };
            defaults.push(d);
        }
        Ok((ps.iter().map(|p| p.name.clone()).collect(), defaults))
    }

    // --- consts ---

    /// Field `k` of declaration `d` (class `c`), a `const`: its type, and
    /// that its name is new (`fields`: the class's so far).
    fn declare_const(&mut self, d: usize, c: usize, k: usize, fields: &[FieldInfo]) -> R<()> {
        let f = &self.decls[d].0.fields[k];
        let m = f.mods;
        if m.is_static || m.is_event || m.is_extern || m.is_virtual || m.is_override || m.is_abstract
        {
            return Err(Diag::new(
                f.pos,
                "a `const` takes no modifier but `private` (it is the class's, as a static's)",
            ));
        }
        if fields.iter().any(|x| x.name == f.name) || self.const_owner(c, &f.name).is_some() {
            return Err(Diag::new(
                f.pos,
                format!("`{}` is already declared", f.name),
            ));
        }
        let ty = self.resolve(&f.ty, f.pos)?;
        if !matches!(
            ty,
            Ty::Int | Ty::Float | Ty::Bool | Ty::Char | Ty::Byte | Ty::Str
        ) {
            return Err(Diag::new(
                f.pos,
                "a `const` is an int, a float, a bool, a char, a byte or a string",
            ));
        }
        if f.init.is_none() {
            return Err(Diag::new(
                f.pos,
                format!("const `{}` needs a value: `= ...`", f.name),
            ));
        }
        let info = ConstInfo {
            ty,
            value: None,
            private: m.is_private,
            src: Some((d, k)),
            busy: false,
            pos: f.pos,
        };
        self.classes[c].consts.insert(f.name.clone(), info);
        Ok(())
    }

    /// The class (`c` or a base class) whose const `name` is.
    fn const_owner(&self, c: usize, name: &str) -> Option<usize> {
        let mut k = Some(c);
        while let Some(x) = k {
            if self.classes[x].consts.contains_key(name) {
                return Some(x);
            }
            k = self.classes[x].base;
        }
        None
    }

    /// May code of class `from` use const `name` of class `owner`?
    fn const_access(&self, from: usize, owner: usize, name: &str, pos: Pos) -> R<()> {
        if self.classes[owner].consts[name].private && from != owner {
            return Err(Diag::new(pos, format!("const `{name}` is private")));
        }
        Ok(())
    }

    /// The type and value of const `name` of class `owner`, worked out
    /// the first time it is asked for (`pos`: where).
    fn const_value(&mut self, owner: usize, name: &str, pos: Pos) -> R<(Ty, Lit)> {
        let k = &self.classes[owner].consts[name];
        let ty = k.ty;
        if let Some(v) = &k.value {
            return Ok((ty, v.clone()));
        }
        if k.busy {
            return Err(Diag::new(
                pos,
                format!("const `{name}` depends on itself"),
            ));
        }
        let (d, i) = k.src.expect("an own const");
        self.classes[owner].consts.get_mut(name).unwrap().busy = true;
        let (decl, scope) = self.decls[d];
        let init = decl.fields[i].init.as_ref().expect("checked: it has a value");
        let outer = self.scope;
        self.scope = scope;
        let got = self.const_expr(owner, init);
        self.scope = outer;
        let (got, v) = got?;
        let Some(v) = self.const_as(got, v, ty) else {
            return Err(Diag::new(
                init.pos,
                format!(
                    "const `{name}`: expected `{}`, found `{}`",
                    self.ty_name(ty),
                    self.ty_name(got)
                ),
            ));
        };
        let k = self.classes[owner].consts.get_mut(name).unwrap();
        k.value = Some(v.clone());
        k.busy = false;
        Ok((ty, v))
    }

    /// A constant `v` of type `got` as a `want`, as a value is converted
    /// where it is stored (a char or a byte is an int, an int a float; an
    /// int that fits a byte, as C#'s constants), or None.
    fn const_as(&self, got: Ty, v: Lit, want: Ty) -> Option<Lit> {
        Some(match (got, want, v) {
            (g, w, v) if g == w => v,
            (Ty::Char, Ty::Int, Lit::Char(c)) => Lit::Int(c as i32),
            (Ty::Byte, Ty::Int, v) => v,
            (Ty::Int | Ty::Byte, Ty::Float, Lit::Int(i)) => Lit::Float(i as f32),
            (Ty::Char, Ty::Float, Lit::Char(c)) => Lit::Float(c as i32 as f32),
            (Ty::Int, Ty::Byte, Lit::Int(i)) if (0..=255).contains(&i) => Lit::Int(i),
            _ => return None,
        })
    }

    /// The value of a constant expression in class `class` (its names
    /// are its consts): literals, consts and operators on them, worked
    /// out as the VM would at run time.
    fn const_expr(&mut self, class: usize, e: &Expr) -> R<(Ty, Lit)> {
        let pos = e.pos;
        let not_const = || {
            Diag::new(
                pos,
                "not a constant: a `const` or a parameter's default is made of literals, consts and operators",
            )
        };
        Ok(match &e.kind {
            ExprKind::Int(v) => {
                if *v < i32::MIN as i64 || *v > u32::MAX as i64 {
                    return Err(Diag::new(pos, "number out of range for `int`"));
                }
                (Ty::Int, Lit::Int(*v as i32))
            }
            ExprKind::Float(v) => (Ty::Float, Lit::Float(*v)),
            ExprKind::Char(c) => (Ty::Char, Lit::Char(*c)),
            ExprKind::Bool(b) => (Ty::Bool, Lit::Bool(*b)),
            ExprKind::Str(t) => (Ty::Str, Lit::Str(t.clone())),
            ExprKind::Interp(parts) => {
                let mut text = String::new();
                for p in parts {
                    let (t, v) = self.const_expr(class, p)?;
                    text.push_str(&self.const_text(t, &v, p.pos)?);
                }
                (Ty::Str, Lit::Str(text))
            }
            ExprKind::Name(n) => {
                let Some(o) = self.const_owner(class, n) else {
                    return Err(not_const());
                };
                self.const_access(class, o, n, pos)?;
                self.const_value(o, n, pos)?
            }
            ExprKind::Field(obj, n) => {
                let Some(path) = dotted(obj) else {
                    return Err(not_const());
                };
                let c = match self.lookup_class(&path) {
                    Ok(Some(c)) => c,
                    Ok(None) => return Err(not_const()),
                    Err(m) => return Err(Diag::new(obj.pos, m)),
                };
                let Some(o) = self.const_owner(c, n) else {
                    return Err(Diag::new(
                        pos,
                        format!("`{}.{n}` isn't a const", self.classes[c].name),
                    ));
                };
                self.const_access(class, o, n, pos)?;
                self.const_value(o, n, pos)?
            }
            ExprKind::Unary(u, a) => {
                let (t, v) = self.const_expr(class, a)?;
                let i = int_of(t, &v);
                match (u, t, v) {
                    (UnOp::Neg, Ty::Float, Lit::Float(f)) => (Ty::Float, Lit::Float(-f)),
                    (UnOp::Neg, _, _) if i.is_some() => {
                        (Ty::Int, Lit::Int(i.unwrap().wrapping_neg()))
                    }
                    (UnOp::Inv, _, _) if i.is_some() => (Ty::Int, Lit::Int(!i.unwrap())),
                    (UnOp::Not, Ty::Bool, Lit::Bool(b)) => (Ty::Bool, Lit::Bool(!b)),
                    _ => {
                        let want = if *u == UnOp::Not { Ty::Bool } else { Ty::Int };
                        return Err(Diag::new(
                            a.pos,
                            format!(
                                "expected `{}`, found `{}`",
                                self.ty_name(want),
                                self.ty_name(t)
                            ),
                        ));
                    }
                }
            }
            ExprKind::Binary(o, a, b) => {
                let x = self.const_expr(class, a)?;
                let y = self.const_expr(class, b)?;
                self.const_binary(*o, x, y, pos)?
            }
            ExprKind::Cond(c, a, b) => {
                let (tc, vc) = self.const_expr(class, c)?;
                let Lit::Bool(yes) = vc else {
                    return Err(Diag::new(
                        c.pos,
                        format!("expected `bool`, found `{}`", self.ty_name(tc)),
                    ));
                };
                let (ta, va) = self.const_expr(class, a)?;
                let (tb, vb) = self.const_expr(class, b)?;
                if ta != tb {
                    return Err(Diag::new(
                        pos,
                        format!(
                            "the two sides of `?:` differ: `{}` and `{}`",
                            self.ty_name(ta),
                            self.ty_name(tb)
                        ),
                    ));
                }
                if yes { (ta, va) } else { (tb, vb) }
            }
            ExprKind::Cast(t, a) => {
                let want = self.resolve(t, pos)?;
                let (got, v) = self.const_expr(class, a)?;
                let i = int_of(got, &v);
                match (got, want, v) {
                    (g, w, v) if g == w => (w, v),
                    // the VM's: a float's int (saturating), the low 8 bits
                    (Ty::Float, Ty::Byte, Lit::Float(f)) => (Ty::Byte, Lit::Int(f as i32 & 255)),
                    (Ty::Int | Ty::Char, Ty::Byte, _) => (Ty::Byte, Lit::Int(i.unwrap() & 255)),
                    (Ty::Float, Ty::Int, Lit::Float(f)) => (Ty::Int, Lit::Int(f as i32)),
                    (Ty::Float, Ty::Char, Lit::Float(f)) => (Ty::Char, Lit::Char(f as i32 as u32)),
                    (Ty::Int | Ty::Char | Ty::Byte, Ty::Float, _) => {
                        (Ty::Float, Lit::Float(i.unwrap() as f32))
                    }
                    (Ty::Int | Ty::Byte, Ty::Char, _) => (Ty::Char, Lit::Char(i.unwrap() as u32)),
                    (Ty::Char | Ty::Byte, Ty::Int, _) => (Ty::Int, Lit::Int(i.unwrap())),
                    _ => {
                        return Err(Diag::new(
                            pos,
                            format!(
                                "can't convert `{}` to `{}` in a constant",
                                self.ty_name(got),
                                self.ty_name(want)
                            ),
                        ));
                    }
                }
            }
            _ => return Err(not_const()),
        })
    }

    /// `x o y` for constants, as `operate` does at run time.
    fn const_binary(&self, o: BinOp, x: (Ty, Lit), y: (Ty, Lit), pos: Pos) -> R<(Ty, Lit)> {
        let ((ta, va), (tb, vb)) = (x, y);
        let mismatch = || {
            Diag::new(
                pos,
                format!(
                    "can't apply `{}` to `{}` and `{}`",
                    op_text(o),
                    self.ty_name(ta),
                    self.ty_name(tb)
                ),
            )
        };
        if matches!(o, BinOp::AndAnd | BinOp::OrOr) {
            let (Lit::Bool(a), Lit::Bool(b)) = (&va, &vb) else {
                return Err(mismatch());
            };
            let v = if o == BinOp::AndAnd { *a && *b } else { *a || *b };
            return Ok((Ty::Bool, Lit::Bool(v)));
        }
        let strs = ta == Ty::Str || tb == Ty::Str;
        if o == BinOp::Add && strs {
            let text = self.const_text(ta, &va, pos)? + &self.const_text(tb, &vb, pos)?;
            return Ok((Ty::Str, Lit::Str(text)));
        }
        let eq = matches!(o, BinOp::Eq | BinOp::Ne);
        let truth = |same: bool| Ok((Ty::Bool, Lit::Bool(same == (o == BinOp::Eq))));
        if eq && strs {
            let (Lit::Str(a), Lit::Str(b)) = (&va, &vb) else {
                return Err(mismatch());
            };
            return truth(a == b);
        }
        let (ia, ib) = (int_of(ta, &va), int_of(tb, &vb));
        let float = |t: Ty, v: &Lit, i: Option<i32>| match v {
            Lit::Float(f) if t == Ty::Float => Some(*f),
            _ => i.map(|i| i as f32),
        };
        if ta == Ty::Float || tb == Ty::Float {
            let (Some(a), Some(b)) = (float(ta, &va, ia), float(tb, &vb, ib)) else {
                return Err(mismatch());
            };
            let n = |f: f32| Ok((Ty::Float, Lit::Float(f)));
            let t = |v: bool| Ok((Ty::Bool, Lit::Bool(v)));
            return match o {
                BinOp::Add => n(a + b),
                BinOp::Sub => n(a - b),
                BinOp::Mul => n(a * b),
                BinOp::Div => n(a / b),
                BinOp::Rem => n(a % b),
                BinOp::Eq => t(a == b),
                BinOp::Ne => t(a != b),
                BinOp::Lt => t(a < b),
                BinOp::Le => t(a <= b),
                BinOp::Gt => t(a > b),
                BinOp::Ge => t(a >= b),
                _ => Err(mismatch()),
            };
        }
        if eq && let (Lit::Bool(a), Lit::Bool(b)) = (&va, &vb) {
            return truth(a == b);
        }
        let (Some(a), Some(b)) = (ia, ib) else {
            return Err(mismatch());
        };
        let n = |v: i32| Ok((Ty::Int, Lit::Int(v)));
        let t = |v: bool| Ok((Ty::Bool, Lit::Bool(v)));
        match o {
            BinOp::Add => n(a.wrapping_add(b)),
            BinOp::Sub => n(a.wrapping_sub(b)),
            BinOp::Mul => n(a.wrapping_mul(b)),
            BinOp::Div | BinOp::Rem if b == 0 => {
                Err(Diag::new(pos, "division by zero in a constant"))
            }
            BinOp::Div => n(a.wrapping_div(b)),
            BinOp::Rem => n(a.wrapping_rem(b)),
            BinOp::And => n(a & b),
            BinOp::Or => n(a | b),
            BinOp::Xor => n(a ^ b),
            BinOp::Shl => n(a.wrapping_shl(b as u32)),
            BinOp::Shr => n(a.wrapping_shr(b as u32)),
            BinOp::Ushr => n((a as u32).wrapping_shr(b as u32) as i32),
            BinOp::Eq => t(a == b),
            BinOp::Ne => t(a != b),
            BinOp::Lt => t(a < b),
            BinOp::Le => t(a <= b),
            BinOp::Gt => t(a > b),
            BinOp::Ge => t(a >= b),
            BinOp::AndAnd | BinOp::OrOr => unreachable!(),
        }
    }

    /// A constant's text in a string, as the VM's `concat` writes it; a
    /// float's isn't a constant (it is the VM's formatting).
    fn const_text(&self, t: Ty, v: &Lit, pos: Pos) -> R<String> {
        Ok(match v {
            Lit::Str(s) => s.clone(),
            Lit::Char(c) => char::from_u32(*c).unwrap_or('\u{FFFD}').to_string(),
            Lit::Int(i) => i.to_string(),
            Lit::Bool(b) => b.to_string(),
            Lit::Float(_) | Lit::Null => {
                return Err(Diag::new(
                    pos,
                    format!(
                        "a `{}` joined to a string isn't a constant (its text is made at run time)",
                        self.ty_name(t)
                    ),
                ));
            }
        })
    }

    /// No method or property of class `c` (or its bases) has a const's
    /// name.
    fn check_const_names(&self, c: usize) -> R<()> {
        let mut k = Some(c);
        while let Some(x) = k {
            for (name, info) in &self.classes[x].consts {
                for m in [name.clone(), format!("get_{name}"), format!("set_{name}")] {
                    let Some(mi) = self.lookup_method(c, &m) else {
                        continue;
                    };
                    let own = self.methods[mi].own.is_some();
                    if own || info.src.is_some() {
                        let pos = if own { self.methods[mi].pos } else { info.pos };
                        return Err(Diag::new(
                            pos,
                            format!("`{name}` is already declared (a const)"),
                        ));
                    }
                }
            }
            k = self.classes[x].base;
        }
        Ok(())
    }

    /// A library's public const `name` of class `c` as a static property
    /// too (`get_X`): what a module compiled when it was one calls. Not in
    /// the class's methods: this module sees the const.
    fn const_getter(&mut self, c: usize, name: &str, pos: Pos) -> R<()> {
        let k = &self.classes[c].consts[name];
        let (ty, v) = (k.ty, k.value.clone().expect("worked out"));
        let mi = self.methods.len();
        self.methods.push(MethodInfo {
            class: c,
            name: format!("get_{name}"),
            params: vec![],
            names: vec![],
            defaults: vec![],
            ret: ty,
            is_static: true,
            is_extern: false,
            is_ctor: false,
            private: false,
            is_virtual: false,
            is_abstract: false,
            pos,
            own: Some(self.own_methods.len() as u32),
            via: None,
            tparams: vec![],
            margs: None,
        });
        self.own_methods.push(mi);
        let def_base = self.method_header(mi);
        let mut fx = Fx::new(c, true, ty);
        let r = self.const_load(&mut fx, ty, &v, pos)?;
        fx.emit(&[op::RET, r.reg]);
        let def = self.finish(fx, def_base)?;
        self.pending.insert(mi, def);
        Ok(())
    }

    /// A constant of type `ty` into a new temporary.
    fn const_load(&mut self, fx: &mut Fx, ty: Ty, v: &Lit, pos: Pos) -> R<Val> {
        let word = match v {
            Lit::Str(s) => {
                let i = self.intern(s);
                let i = u16::try_from(i)
                    .map_err(|_| Diag::new(pos, "too many strings in the module"))?;
                let r = fx.temp(true, pos)?;
                fx.emit_rc(op::SCONST, r, i);
                return Ok(Val::temp(Ty::Str, r));
            }
            Lit::Int(i) => *i as u32,
            Lit::Float(f) => f.to_bits(),
            Lit::Char(c) => *c,
            Lit::Bool(b) => *b as u32,
            Lit::Null => 0,
        };
        let r = fx.temp(ty.rk(), pos)?;
        fx.emit_ri(op::CONST, r, word as i32);
        Ok(Val::temp(ty, r))
    }

    /// The const `e` names in a method (`X`, `Class.X`): its class and
    /// name; None when it names something else.
    fn const_ref(&self, fx: &Fx, e: &Expr) -> R<Option<(usize, String)>> {
        Ok(match &e.kind {
            ExprKind::Name(n) if fx.find(n).is_none() => {
                self.const_owner(fx.class, n).map(|o| (o, n.clone()))
            }
            ExprKind::Field(obj, n) if !matches!(obj.kind, ExprKind::Base) => self
                .static_class(fx, obj)?
                .and_then(|c| self.const_owner(c, n))
                .map(|o| (o, n.clone())),
            _ => None,
        })
    }

    /// Const `name` of class `owner` read in a method: its value.
    fn const_read(&mut self, fx: &mut Fx, owner: usize, name: &str, pos: Pos) -> R<Val> {
        self.const_access(fx.class, owner, name, pos)?;
        let (ty, v) = self.const_value(owner, name, pos)?;
        self.const_load(fx, ty, &v, pos)
    }

    fn params(&mut self, ps: &[Param]) -> R<Vec<Ty>> {
        let mut out = vec![];
        for (i, p) in ps.iter().enumerate() {
            if ps[..i].iter().any(|q| q.name == p.name) {
                return Err(Diag::new(
                    p.pos,
                    format!("parameter `{}` is declared twice", p.name),
                ));
            }
            let t = self.resolve(&p.ty, p.pos)?;
            if t == Ty::Void {
                return Err(Diag::new(p.pos, "a parameter can't be `void`"));
            }
            out.push(t);
        }
        Ok(out)
    }

    fn check_entry(&self, c: usize) -> R<()> {
        let pos = self.decls[self.classes[c].decl.unwrap()].0.pos;
        let main = self.classes[c]
            .methods
            .get("Main")
            .map(|&m| &self.methods[m]);
        match main {
            Some(m) if !m.is_static && m.params.is_empty() && m.ret == Ty::Void => {}
            _ => {
                return Err(Diag::new(
                    pos,
                    "`Program` needs an instance method `void Main()`",
                ));
            }
        }
        if self.classes[c]
            .ctor
            .is_some_and(|k| !self.methods[k].params.is_empty())
        {
            return Err(Diag::new(
                pos,
                "`Program`'s constructor can't take parameters",
            ));
        }
        if self.classes[c].is_abstract {
            return Err(Diag::new(pos, "`Program` can't be abstract"));
        }
        Ok(())
    }

    /// Method `name` of class `c`: its own or its base classes' (the most
    /// derived); for an interface, its own or the interfaces it extends.
    fn lookup_method(&self, mut c: usize, name: &str) -> Option<usize> {
        if self.classes[c].is_interface {
            let mut stack = vec![c];
            while let Some(i) = stack.pop() {
                if let Some(&m) = self.classes[i].methods.get(name) {
                    return Some(m);
                }
                stack.extend(&self.classes[i].interfaces);
            }
            return None;
        }
        loop {
            if let Some(&m) = self.classes[c].methods.get(name) {
                return Some(m);
            }
            c = self.classes[c].base?;
        }
    }

    fn class_def(&mut self, c: usize) -> ClassDef {
        let name = self.classes[c].name.clone();
        let name = self.intern(&name);
        self.cur = Some(c);
        let super_class = match (self.classes[c].base_ty, self.classes[c].base) {
            (Some(t), _) => self.class_ref(t),
            (None, Some(b)) => self.class_local(b),
            (None, None) => NONE,
        };
        let own: Vec<(String, Ty, u8)> = self.classes[c]
            .fields
            .iter()
            .filter(|f| f.owner == c)
            .map(|f| {
                let flags = if f.private { field_flags::PRIVATE } else { 0 }
                    | if f.event { field_flags::EVENT } else { 0 };
                (f.name.clone(), f.ty, flags)
            })
            .collect();
        let fields = own
            .into_iter()
            .map(|(n, ty, flags)| FieldDef {
                name: self.intern(&n),
                flags,
                ty: self.type_ref(ty),
            })
            .collect();
        let mut own_consts: Vec<(String, Ty, Lit, bool)> = self.classes[c]
            .consts
            .iter()
            .map(|(n, k)| (n.clone(), k.ty, k.value.clone().unwrap(), k.private))
            .collect();
        own_consts.sort_by(|a, b| a.0.cmp(&b.0));
        let consts = own_consts
            .into_iter()
            .map(|(n, ty, v, private)| {
                let (kind, value) = match (ty, v) {
                    (Ty::Int, Lit::Int(v)) => (Kind::Int, v as u32),
                    (Ty::Byte, Lit::Int(v)) => (Kind::Byte, v as u32),
                    (Ty::Bool, Lit::Bool(b)) => (Kind::Bool, b as u32),
                    (Ty::Float, Lit::Float(f)) => (Kind::Float, f.to_bits()),
                    (Ty::Char, Lit::Char(c)) => (Kind::Char, c),
                    (Ty::Str, Lit::Str(s)) => (Kind::Str, self.intern(&s)),
                    (t, v) => unreachable!("const of {t:?}: {v:?}"),
                };
                ConstDef {
                    name: self.intern(&n),
                    flags: if private { field_flags::PRIVATE } else { 0 },
                    kind,
                    value,
                }
            })
            .collect();
        let ifaces = self.supers(c);
        let skip = self.classes[c].base.is_some() as usize;
        let interfaces = ifaces[skip..].iter().map(|&t| self.class_ref(t)).collect();
        let tparams: Vec<(bool, u8, Vec<Ty>)> = self.classes[c]
            .tparams
            .iter()
            .map(|p| (p.class, p.variance, p.bounds.clone()))
            .collect();
        let type_params = tparams
            .into_iter()
            .map(|(class, variance, bounds)| TypeParam {
                flags: if class { param_flags::CLASS } else { 0 } | variance,
                bounds: bounds.into_iter().map(|b| self.type_ref(b)).collect(),
            })
            .collect();
        self.cur = None;
        let info = &self.classes[c];
        let flags = if info.is_interface {
            class_flags::INTERFACE
        } else {
            0
        } | if info.is_abstract && !info.is_interface {
            class_flags::ABSTRACT
        } else {
            0
        } | if info.is_delegate {
            class_flags::DELEGATE
        } else {
            0
        };
        ClassDef {
            name,
            super_class,
            flags,
            interfaces,
            fields,
            consts,
            type_params,
        }
    }

    // --- methods ---

    fn method(&mut self, mi: usize) -> R<MethodDef> {
        let info = &self.methods[mi];
        let (class, is_static, ret) = (info.class, info.is_static, info.ret);
        let _ = (class, is_static, ret);
        let def_base = self.method_header(mi);
        self.method_body(mi, def_base)
    }

    /// A method's declaration in the module (no code yet).
    fn method_header(&mut self, mi: usize) -> MethodDef {
        let info = &self.methods[mi];
        let (class, is_static, ret) = (info.class, info.is_static, info.ret);
        let mut f = flags::STATIC * is_static as u16;
        if info.is_extern {
            f |= flags::NATIVE;
        }
        if info.is_ctor {
            f |= flags::CTOR;
        }
        if info.private {
            f |= flags::PRIVATE;
        }
        if info.is_virtual {
            f |= flags::VIRTUAL;
        }
        if info.is_abstract {
            f |= flags::ABSTRACT;
        }
        let name = info.name.clone();
        let param_tys = info.params.clone();
        let (names, defaults) = (info.names.clone(), info.defaults.clone());
        let info: Vec<ParamInfo> = names
            .iter()
            .zip(&defaults)
            .map(|(n, d)| ParamInfo {
                name: self.intern(n),
                default: match d {
                    None => ParamDefault::None,
                    Some(Lit::Int(v)) => ParamDefault::Word(*v as u32),
                    Some(Lit::Float(v)) => ParamDefault::Word(v.to_bits()),
                    Some(Lit::Char(c)) => ParamDefault::Word(*c),
                    Some(Lit::Bool(b)) => ParamDefault::Word(*b as u32),
                    Some(Lit::Str(s)) => ParamDefault::Str(self.intern(s)),
                    Some(Lit::Null) => ParamDefault::Null,
                },
            })
            .collect();
        let tparams = self.methods[mi].tparams.clone();
        let type_params = tparams
            .into_iter()
            .map(|p| TypeParam {
                flags: if p.class { param_flags::CLASS } else { 0 },
                bounds: p.bounds.into_iter().map(|b| self.type_ref(b)).collect(),
            })
            .collect();
        let mut params: Vec<TypeRef> = vec![];
        if !is_static {
            let this = self.this_ty(class);
            params.push(self.type_ref(this));
        }
        for t in param_tys {
            let r = self.type_ref(t);
            params.push(r);
        }
        let (hc, hm) = self.hidden(mi);
        for _ in 0..hc as usize + hm as usize {
            params.push(TypeRef::prim(Kind::Int));
        }
        MethodDef {
            class: self.classes[class].own.unwrap(),
            name: self.intern(&name),
            flags: f,
            ret: self.type_ref(ret),
            params,
            info,
            regs: 0,
            ref_regs: vec![],
            code: vec![],
            handlers: vec![],
            type_params,
            param_regs: vec![],
            source: NONE,
            lines: vec![],
        }
    }

    fn method_body(&mut self, mi: usize, def_base: MethodDef) -> R<MethodDef> {
        let class = self.methods[mi].class;
        if self.methods[mi].is_extern || self.methods[mi].is_abstract {
            let n = def_base.params.len();
            let mut refs = vec![0u8; n.div_ceil(8)];
            let mut param_regs = vec![];
            for (i, t) in def_base.params.iter().enumerate() {
                if t.kind == Kind::Param {
                    param_regs.push((i as u8, t.class as u8));
                } else if t.is_ref() {
                    refs[i / 8] |= 1 << (i % 8);
                }
            }
            return Ok(MethodDef {
                regs: n as u16,
                ref_regs: refs,
                param_regs,
                ..def_base
            });
        }
        let (d, k) = self.sources[&mi];
        let (decl, scope) = self.decls[d];
        self.scope = scope;
        self.cur = Some(class);
        self.mparams = self.methods[mi].tparams.clone();
        self.in_method = Some(mi);
        let r = self.method_code(mi, def_base, decl, k);
        self.mparams = vec![];
        self.in_method = None;
        r
    }

    /// `method_body`'s code, the method's type parameters in scope.
    fn method_code(
        &mut self,
        mi: usize,
        def_base: MethodDef,
        decl: &'a ClassDecl,
        k: Option<usize>,
    ) -> R<MethodDef> {
        let info = &self.methods[mi];
        let (class, is_static, ret) = (info.class, info.is_static, info.ret);
        let mut fx = Fx::new(class, is_static, ret);
        fx.mark(info.pos);
        if !is_static {
            fx.alloc(true, Pos::default())?; // this = r0
        }
        let (body, param_decls): (&Block, &[Param]) = match k {
            Some(k) => (
                decl.methods[k].body.as_ref().unwrap(),
                &decl.methods[k].params,
            ),
            None => match decl.ctors.first() {
                Some(c) => (c.body.as_ref().unwrap(), &c.params),
                None => (&EMPTY, &[]),
            },
        };
        // which locals lambdas capture
        let mut cap = Capture::default();
        cap.scopes.push(vec![]);
        for p in param_decls {
            cap.declare(&p.name, p.pos);
        }
        if self.methods[mi].is_ctor {
            for f in decl.fields.iter().filter(|f| !f.mods.is_const) {
                if let Some(e) = &f.init {
                    cap.expr(e);
                }
            }
            for e in decl
                .ctors
                .first()
                .and_then(|c| c.base_args.as_ref())
                .into_iter()
                .flatten()
            {
                cap.expr(e);
            }
        }
        cap.block(body);
        self.captured.extend(cap.out);

        let regs: Vec<u8> = param_decls
            .iter()
            .zip(&self.methods[mi].params)
            .map(|(p, t)| fx.alloc(t.rk(), p.pos))
            .collect::<R<_>>()?;
        // the hidden ones after them: the class's type arguments, the
        // method's
        let (hc, hm) = self.hidden(mi);
        let at = self.methods[mi].pos;
        if hc {
            fx.class_ctx = Some(fx.alloc(false, at)?);
        }
        if hm {
            fx.margs = Some(fx.alloc(false, at)?);
        }
        fx.push_scope();
        for ((p, &t), r) in param_decls
            .iter()
            .zip(&self.methods[mi].params.clone())
            .zip(regs)
        {
            self.bind_local(&mut fx, &p.name, t, r, p.pos)?;
        }
        if self.methods[mi].is_ctor {
            self.ctor_prologue(&mut fx, class)?;
        }
        let pos = self.methods[mi].pos;
        if k.is_some_and(|k| decl.methods[k].mods.is_async) {
            self.async_begin(&mut fx, ret, pos)?;
            self.block(&mut fx, body)?;
            self.async_end(&mut fx, !always_returns(body), pos)?;
        } else {
            self.block(&mut fx, body)?;
            self.body_tail(&mut fx, body, ret, pos)?;
        }
        self.finish(fx, def_base)
    }

    /// What an `async` method returning `ret` gives back: a task (its value: a
    /// `Task<T>`'s `T`, a `Task`'s `Void`), or nothing (`async void`).
    fn async_kind(&self, ret: Ty, pos: Pos) -> R<(bool, Ty)> {
        if ret == Ty::Void {
            return Ok((false, Ty::Void));
        }
        let plain = self.by_name.get("Ferrite.Task").copied();
        let generic = self.by_name.get("Ferrite.Task`1").copied();
        match self.class_args(ret) {
            Some((c, _)) if Some(c) == plain => Ok((true, Ty::Void)),
            Some((c, args)) if Some(c) == generic => Ok((true, args[0])),
            _ => Err(Diag::new(
                pos,
                format!(
                    "an `async` method returns `void`, `Task` or `Task<T>`, not `{}`",
                    self.ty_name(ret)
                ),
            )),
        }
    }

    /// An `async` method's (or lambda's) start: the task it returns made (`new Task<T>()`),
    /// in a register of its own for the whole method.
    fn async_begin(&mut self, fx: &mut Fx, ret: Ty, pos: Pos) -> R<()> {
        let (has_task, value) = self.async_kind(ret, pos)?;
        let task = if has_task {
            // (never released: the method's)
            let v = self.new_of(fx, ret, &[], pos)?;
            fx.ctor = None;
            Some((v.reg, ret))
        } else {
            None
        };
        fx.async_ = Some(Async {
            task,
            value,
            start: fx.code.len(),
        });
        Ok(())
    }

    /// An `async` method's end (`falls_off`: its code may run off its body): `async void`
    /// returns; a task is completed (a `Task`'s by running off the end, a `Task<T>`'s must
    /// return), and an exception no `catch` takes is the task's (a catch-all around the
    /// body: `SetException`, the task returned).
    fn async_end(&mut self, fx: &mut Fx, falls_off: bool, pos: Pos) -> R<()> {
        let a = fx.async_.expect("an async method");
        if fx.awaits == 0 {
            fx.warnings.push(Diag::new(pos, "an `async` method without `await`: it runs to its end at once"));
        }
        let Some((t, tty)) = a.task else {
            fx.emit(&[op::RET_VOID]);
            return Ok(());
        };
        if a.value == Ty::Void {
            if falls_off || fx.needs_tail() {
                self.task_call(fx, t, tty, "Complete", &[], pos)?;
                fx.emit(&[op::RET, t]);
            }
        } else if falls_off {
            return Err(Diag::new(pos, "not all code paths return a value"));
        } else if fx.needs_tail() {
            // only reachable by the verifier's eyes
            fx.emit(&[op::RET, t]);
        }
        let end = fx.code.len();
        let x = fx.alloc(true, pos)?;
        self.task_call(fx, t, tty, "SetException", &[x], pos)?;
        fx.emit(&[op::RET, t]);
        if a.start < end {
            fx.handlers.push(Handler {
                start: a.start as u16,
                end: end as u16,
                target: end as u16,
                class: NONE,
                reg: x,
            });
        }
        Ok(())
    }

    /// A call of the framework `Task`'s method `name` on the task (or awaited value) in
    /// register `recv`, of type `ty`, with the values in `args`.
    fn task_call(&mut self, fx: &mut Fx, recv: u8, ty: Ty, name: &str, args: &[u8], pos: Pos) -> R<Val> {
        let Some(mi) = self.method_in(ty, name) else {
            return Err(Diag::new(
                pos,
                format!("`{}` has no `{name}`: `async` needs the framework's `Task`", self.ty_name(ty)),
            ));
        };
        self.invoke(fx, mi, Some(recv), args, false, pos)
    }

    /// `await e`: the task's value once it completes. Not completed yet, the method's frame
    /// is saved (`suspend`: Dart's way, the registers copied into a continuation), the
    /// continuation given to the task (`OnCompleted`) and the method's own task returned;
    /// the continuation goes on from after it, as a microtask, once the task completes.
    fn await_expr(&mut self, fx: &mut Fx, e: &Expr, pos: Pos) -> R<Val> {
        let Some(a) = fx.async_ else {
            return Err(Diag::new(pos, "`await` is only in an `async` method or lambda"));
        };
        fx.awaits += 1;
        let v = self.expr(fx, e)?;
        let plain = self.by_name.get("Ferrite.Task").copied();
        let generic = self.by_name.get("Ferrite.Task`1").copied();
        let value = match generic.and_then(|g| self.as_class(v.ty, g)) {
            Some(args) => Some(args[0]),
            None if plain.is_some_and(|p| self.as_class(v.ty, p).is_some()) => None,
            None => {
                return Err(Diag::new(
                    pos,
                    format!("`await` takes a `Task` or a `Task<T>`, not `{}`", self.ty_name(v.ty)),
                ));
            }
        };
        let done = fx.label();
        let c = self.task_call(fx, v.reg, v.ty, "get_IsCompleted", &[], pos)?;
        fx.jump(op::JNZ, Some(c.reg), done);
        fx.release(c);
        let k = fx.temp(true, pos)?;
        fx.jump(op::SUSPEND, Some(k), done);
        self.task_call(fx, v.reg, v.ty, "OnCompleted", &[k], pos)?;
        fx.free(k);
        match a.task {
            Some((t, _)) => fx.emit(&[op::RET, t]),
            None => fx.emit(&[op::RET_VOID]),
        }
        fx.bind(done);
        let r = match value {
            Some(_) => self.task_call(fx, v.reg, v.ty, "get_Result", &[], pos)?,
            None => self.task_call(fx, v.reg, v.ty, "GetResult", &[], pos)?,
        };
        fx.release(v);
        Ok(r)
    }

    /// After a method's (or lambda's) block: the implicit `return;`, or the
    /// check that a value is returned on every path.
    fn body_tail(&mut self, fx: &mut Fx, body: &Block, ret: Ty, pos: Pos) -> R<()> {
        if ret == Ty::Void {
            fx.emit(&[op::RET_VOID]);
        } else if !always_returns(body) {
            return Err(Diag::new(pos, "not all code paths return a value"));
        } else if fx.needs_tail() {
            // only reachable by the verifier's eyes: keep code from running off the end
            let r = fx.temp(ret.rk(), Pos::default())?;
            fx.emit_ri(op::CONST, r, 0);
            fx.emit(&[op::RET, r]);
        }
        Ok(())
    }

    /// Resolve labels, build the register map.
    fn finish(&mut self, mut fx: Fx, def_base: MethodDef) -> R<MethodDef> {
        for w in core::mem::take(&mut fx.warnings) {
            if !self.warnings.contains(&w) {
                self.warnings.push(w);
            }
        }
        // (a method with an error: its labels may be unbound, no module is written)
        if !fx.failed {
            fx.patch()?;
        }
        let regs = fx.kinds.len();
        let mut ref_regs = vec![0u8; regs.div_ceil(8)];
        let mut param_regs = vec![];
        for (r, &k) in fx.kinds.iter().enumerate() {
            match k {
                Rk::Ref => ref_regs[r / 8] |= 1 << (r % 8),
                Rk::Param(p) => param_regs.push((r as u8, p)),
                Rk::Prim => {}
            }
        }
        // (in order of their offsets, those past the end gone: `drop_last`)
        let mut lines: Vec<(u32, u32)> = Vec::with_capacity(fx.lines.len());
        let mut marks = fx.lines;
        marks.sort_by_key(|&(pc, _)| pc);
        for (pc, line) in marks {
            if pc as usize >= fx.code.len() {
                break;
            }
            match lines.last_mut() {
                Some(last) if last.0 == pc => last.1 = line,
                Some(&mut (_, l)) if l == line => {}
                _ => lines.push((pc, line)),
            }
        }
        let source = match fx.file.and_then(|f| self.files.get(f as usize)).cloned() {
            Some(f) if !lines.is_empty() => self.intern(&f),
            _ => NONE,
        };
        Ok(MethodDef {
            regs: regs as u16,
            ref_regs,
            param_regs,
            code: fx.code,
            handlers: fx.handlers,
            source,
            lines: if source == NONE { vec![] } else { ferrite_format::module::lines::encode(&lines) },
            ..def_base
        })
    }

    /// As C#: this class's field initializers, then the base class's
    /// constructor (with the `: base(args)` arguments), then the body.
    fn ctor_prologue(&mut self, fx: &mut Fx, class: usize) -> R<()> {
        let pos = self.methods[self.classes[class].ctor.unwrap()].pos;
        let decl = self.decls[self.classes[class].decl.unwrap()].0;
        self.field_initializers(fx, class, decl)?;
        let base_args = decl.ctors.first().and_then(|k| k.base_args.as_ref());
        let Some(b) = self.classes[class].base else {
            if base_args.is_some() {
                return Err(Diag::new(pos, "`: base(...)` without a base class"));
            }
            return Ok(());
        };
        let Some(bc) = self.classes[b].ctor else {
            return Err(Diag::new(
                pos,
                format!("base class `{}` has no constructor", self.classes[b].name),
            ));
        };
        let this_ty = self.this_ty(fx.class);
        let bc = self.through(bc, this_ty);
        if self.methods[bc].private {
            return Err(Diag::new(
                pos,
                format!("`{}`'s constructor is private", self.classes[b].name),
            ));
        }
        let args: &[Expr] = base_args.map_or(&[], |a| a.as_slice());
        if base_args.is_none() && !self.methods[bc].params.is_empty() {
            return Err(Diag::new(
                pos,
                format!(
                    "base class `{}` needs constructor arguments: `: base(...)`",
                    self.classes[b].name
                ),
            ));
        }
        let slots = self.arrange(bc, 0, args, pos)?;
        let args = &given(&slots);
        let params = self.methods[bc].params.clone();
        let this = Val {
            ty: this_ty,
            reg: 0,
            temp: false,
        };
        let vals = self.arg_vals(fx, Some(this), args, &params)?;
        self.call_with(fx, op::CALL, bc, &vals, pos)?;
        Ok(())
    }

    fn field_initializers(&mut self, fx: &mut Fx, class: usize, decl: &ClassDecl) -> R<()> {
        for fd in decl.fields.iter().filter(|f| !f.mods.is_const) {
            if let Some(init) = &fd.init {
                let f = self.classes[class]
                    .fields
                    .iter()
                    .position(|f| f.name == fd.name)
                    .unwrap();
                let _ = f;
                let this = self.this_ty(class);
                let (fty, cls, _) = self.field_in(this, &fd.name).unwrap();
                let fr = self.field_ref_in(cls, &fd.name)?;
                fx.mark(init.pos);
                let v = self.expr_as(fx, init, fty)?;
                fx.emit_rrf(op::PUTF, v.reg, 0, fr);
                fx.release(v);
            }
        }
        Ok(())
    }

    // --- statements ---

    /// The framework's `Exception` class.
    fn exception_class(&self, pos: Pos) -> R<usize> {
        self.by_name
            .get("Ferrite.Exception")
            .copied()
            .ok_or_else(|| Diag::new(pos, "exceptions need the framework (`Ferrite.Exception`)"))
    }

    /// `try { body } catch (T e) { } ... finally { }`. The body's code is
    /// covered by a handler per `catch` (in order) and, with a `finally`,
    /// it and the catches' code by one that runs the `finally` and throws
    /// the exception again; the `finally` is copied after the body and
    /// each `catch` (and before a `return` / `break` / `continue` out).
    /// A `catch`'s filter (`when (cond)`) is its code's first: false, the
    /// exception is thrown again from a `throw` the later `catch`es (and
    /// the `finally`'s) cover too; an exception in the filter is taken as
    /// false (C#'s rule).
    fn try_stmt(
        &mut self,
        fx: &mut Fx,
        body: &Block,
        catches: &[Catch],
        finally: Option<&Block>,
        pos: Pos,
    ) -> R<()> {
        let exc = self.exception_class(pos)?;
        let after = fx.label();
        let fin = finally.cloned();
        fx.trys.push(Try::new(fx.code.len(), fin.clone()));
        self.block(fx, body)?;
        let mut t = fx.trys.pop().unwrap();
        t.close(fx.code.len());
        let body_ranges = t.ranges;
        if !always_returns(body) {
            if let Some(f) = &fin {
                self.finally_block(fx, f)?;
            }
            fx.jump(op::JMP, None, after);
        }
        let mut covered = body_ranges.clone();
        let mut entries = vec![];
        // the filters' `throw`s, when they say no: the later `catch`es' too
        let mut rethrows: Vec<(usize, usize)> = vec![];
        // the classes the catches before take whatever they are (no
        // filter; None: any)
        let mut taken: Vec<Option<usize>> = vec![];
        for c in catches {
            let class = match &c.ty {
                None => None,
                Some(t) => match self.resolve(t, c.pos)? {
                    Ty::Class(k) if self.is_subclass(k, exc) => Some(k),
                    t => {
                        return Err(Diag::new(
                            c.pos,
                            format!("a `catch` takes an `Exception`, not `{}`", self.ty_name(t)),
                        ));
                    }
                },
            };
            let reached = taken.iter().all(|t| match (t, class) {
                (None, _) => false,
                (Some(t), Some(k)) => !self.is_subclass(k, *t),
                (Some(_), None) => true,
            });
            if !reached {
                fx.warnings.push(Diag::new(
                    c.pos,
                    "this `catch` is never reached: one before it takes its exceptions",
                ));
            }
            if c.filter.is_none() {
                taken.push(class);
            }
            let target = fx.code.len();
            fx.push_scope();
            let r = fx.alloc(true, c.pos)?;
            let class_op = match class {
                Some(k) => self.class_local(k),
                None => NONE,
            };
            for &(s, e) in body_ranges.iter().chain(&rethrows) {
                entries.push(Handler {
                    start: s as u16,
                    end: e as u16,
                    target: target as u16,
                    class: class_op,
                    reg: r,
                });
            }
            if let (Some(n), Some(k)) = (&c.name, class) {
                self.bind_local(fx, n, Ty::Class(k), r, c.pos)?;
                fx.watch(n, c.pos, false, self.captured.contains(&c.pos));
            }
            // (the filter's code, where it goes when it says no)
            let filter = match &c.filter {
                Some(f) => {
                    let (no, start) = (fx.label(), fx.code.len());
                    fx.mark(f.pos);
                    self.cond_jump(fx, f, no)?;
                    Some((start, fx.code.len(), no))
                }
                None => None,
            };
            if fin.is_some() {
                fx.trys.push(Try::new(fx.code.len(), fin.clone()));
            }
            fx.catch_regs.push(r);
            self.block(fx, &c.body)?;
            fx.catch_regs.pop();
            if fin.is_some() {
                let mut t = fx.trys.pop().unwrap();
                t.close(fx.code.len());
                covered.extend(t.ranges);
            }
            if !always_returns(&c.body) {
                if let Some(f) = &fin {
                    self.finally_block(fx, f)?;
                }
                fx.jump(op::JMP, None, after);
            }
            if let Some((start, end, no)) = filter {
                // no: the exception on to the later `catch`es; one thrown in
                // the filter (into `x`) is a no as well
                fx.bind(no);
                let at = fx.code.len();
                fx.emit(&[op::THROW, r]);
                let x = fx.alloc(true, c.pos)?;
                if start < end {
                    entries.push(Handler {
                        start: start as u16,
                        end: end as u16,
                        target: at as u16,
                        class: NONE,
                        reg: x,
                    });
                }
                rethrows.push((at, fx.code.len()));
                covered.push((at, fx.code.len()));
            }
            fx.pop_scope();
        }
        fx.handlers.extend(entries);
        if let Some(f) = &fin {
            // anything else thrown: the `finally`, then on
            let target = fx.code.len();
            let r = fx.alloc(true, pos)?;
            for (s, e) in covered {
                fx.handlers.push(Handler {
                    start: s as u16,
                    end: e as u16,
                    target: target as u16,
                    class: NONE,
                    reg: r,
                });
            }
            self.finally_block(fx, f)?;
            fx.emit(&[op::THROW, r]);
        }
        fx.bind(after);
        Ok(())
    }

    /// `using (T x = init) body` (C#'s): `{ T x = init; try { body }
    /// finally { if (x != null) x.Dispose(); } }`, `x` an `IDisposable`.
    fn using(&mut self, fx: &mut Fx, name: &str, ty: Option<&Type>, init: &Expr, body: &Block, pos: Pos) -> R<()> {
        let Some(&disposable) = self.by_name.get("Ferrite.IDisposable") else {
            return Err(Diag::new(pos, "`using` needs the framework (`Ferrite.IDisposable`)"));
        };
        fx.push_scope();
        let local = Stmt::Local { name: name.into(), ty: ty.cloned(), init: Some(init.clone()), pos };
        self.stmt(fx, &local)?;
        let t = fx.find(name).expect("declared").ty;
        if !self.assignable(t, Ty::Class(disposable)) {
            return Err(Diag::new(
                init.pos,
                format!("`using` takes an `IDisposable`, not `{}`", self.ty_name(t)),
            ));
        }
        let e = |kind| Expr { kind, pos };
        let x = || e(ExprKind::Name(name.into()));
        let not_null = e(ExprKind::Binary(BinOp::Ne, Box::new(x()), Box::new(e(ExprKind::Null))));
        let dispose = e(ExprKind::Call(Box::new(e(ExprKind::Field(Box::new(x()), "Dispose".into()))), vec![]));
        let fin = vec![Stmt::If { cond: not_null, then: vec![Stmt::Expr(dispose)], els: None }];
        self.try_stmt(fx, body, &[], Some(&fin), pos)?;
        fx.pop_scope();
        Ok(())
    }

    /// A copy of a `finally`'s code (no `return`, `break` or `continue`
    /// out of it, no `throw;`).
    fn finally_block(&mut self, fx: &mut Fx, f: &Block) -> R<()> {
        fx.finally_loops.push(fx.loops.len());
        let catches = core::mem::take(&mut fx.catch_regs);
        let r = self.block(fx, f);
        fx.catch_regs = catches;
        fx.finally_loops.pop();
        r
    }

    /// Leave the innermost `n` `try`s (a `return`, `break` or `continue`
    /// out of them): each one's code stops here and its `finally` runs,
    /// inside the `try`s around it. They come back after the jump
    /// (`Fx::reenter`).
    fn leave(&mut self, fx: &mut Fx, n: usize) -> R<Vec<Try>> {
        let mut left = Vec::with_capacity(n);
        for _ in 0..n {
            let mut t = fx.trys.pop().unwrap();
            t.close(fx.code.len());
            if let Some(f) = t.finally.clone() {
                self.finally_block(fx, &f)?;
            }
            left.push(t);
        }
        Ok(left)
    }

    /// `T name = init;`, `var name = init;`, `T name;`.
    fn local_stmt(&mut self, fx: &mut Fx, name: &str, ty: Option<&Type>, init: Option<&Expr>, pos: Pos) -> R<()> {
        if fx.find(name).is_some() {
            return Err(Diag::new(
                pos,
                format!("`{name}` is already declared here"),
            ));
        }
        let declared = match ty {
            Some(t) => Some(self.resolve(t, pos)?),
            None => None,
        };
        let ty = match (declared, init) {
            (Some(Ty::Void), _) => {
                return Err(Diag::new(pos, "a variable can't be `void`"));
            }
            (Some(t), Some(e)) => {
                let r = fx.alloc(t.rk(), pos)?;
                self.value_to(fx, e, r, t)?;
                return self.bind_local(fx, name, t, r, pos);
            }
            (Some(t), None) => t,
            (None, Some(e)) => {
                let v = self.expr(fx, e)?;
                if matches!(v.ty, Ty::Void | Ty::Null) {
                    return Err(Diag::new(pos, "can't infer a type for `var` from this"));
                }
                let r = fx.alloc(v.ty.rk(), pos)?;
                fx.mov(r, v.reg);
                fx.release(v);
                return self.bind_local(fx, name, v.ty, r, pos);
            }
            (None, None) => return Err(Diag::new(pos, "`var` needs an initializer")),
        };
        // declared without initializer: zero / null
        let r = fx.alloc(ty.rk(), pos)?;
        fx.emit_ri(op::CONST, r, 0);
        self.bind_local(fx, name, ty, r, pos)?;
        Ok(())
    }

    /// A block's statements; after an error in one, the next (the error
    /// noted: `error`), the state as it was before it.
    fn block(&mut self, fx: &mut Fx, b: &Block) -> R<()> {
        fx.push_scope();
        // (a statement after one that never ends there: told once a block)
        let (mut ended, mut told) = (false, false);
        for s in b {
            if ended && !told {
                if let Some(p) = stmt_pos(s) {
                    fx.warnings.push(Diag::new(p, "unreachable code"));
                }
                told = true;
            }
            let at = fx.checkpoint();
            if let Err(d) = self.stmt(fx, s) {
                fx.back_to(at);
                self.stmt_failed(fx, s, d)?;
            }
            ended |= !completes(core::slice::from_ref(s));
        }
        fx.pop_scope();
        Ok(())
    }

    /// Error `d` in statement `s` noted, unless it names a local whose
    /// declaration failed before; a local it declares with a type given is
    /// declared anyway, one by `var` poisoned (`Fx::poisoned`).
    fn stmt_failed(&mut self, fx: &mut Fx, s: &Stmt, d: Diag) -> R<()> {
        fx.failed = true;
        let names = format!("{s:?}");
        let follows = fx.poisoned.iter().any(|n| names.contains(&format!("Name({n:?})")));
        if let Stmt::Local { name, ty, pos, .. } = s
            && fx.find(name).is_none()
        {
            match ty.as_ref().map(|t| self.resolve(t, *pos)) {
                Some(Ok(t)) if t != Ty::Void => {
                    if let Ok(r) = fx.alloc(t.rk(), *pos) {
                        let _ = self.bind_local(fx, name, t, r, *pos);
                    }
                }
                _ => fx.poisoned.push(name.clone()),
            }
        }
        if follows { Ok(()) } else { self.error(d) }
    }

    /// Error `d` noted, to go on after it (the same one again, from a
    /// `finally`'s copy, once); past `MAX_ERRORS`, the end.
    fn error(&mut self, d: Diag) -> R<()> {
        if self.errors.contains(&d) {
            return Ok(());
        }
        if self.errors.len() + 1 >= crate::MAX_ERRORS {
            return Err(d);
        }
        self.errors.push(d);
        Ok(())
    }

    /// Declare local `name`, whose value is in register `reg` (given to the
    /// local). A captured one moves into its scope's environment object (made
    /// on the scope's first captured declaration, so each pass through a loop
    /// body gets a new one).
    fn bind_local(&mut self, fx: &mut Fx, name: &str, ty: Ty, reg: u8, pos: Pos) -> R<()> {
        if !self.captured.contains(&pos) {
            fx.scopes.last_mut().unwrap().locals.push((
                name.to_string(),
                Local {
                    reg,
                    ty,
                    field: None,
                },
            ));
            return Ok(());
        }
        let (env, class) = match fx.scopes.last().unwrap().env {
            Some(e) => e,
            None => {
                let c = self.synthetic_class("env", fx.class, None);
                let r = fx.alloc(true, pos)?;
                let t = self.synth_ty(c);
                self.emit_new(fx, r, t, pos)?;
                fx.scopes.last_mut().unwrap().env = Some((r, c));
                (r, c)
            }
        };
        let lifted = self.lift(ty);
        self.add_field(class, name, lifted);
        let slot = self.synth_field(class, name)?;
        fx.emit_rrf(op::PUTF, reg, env, slot);
        fx.free(reg);
        fx.scopes.last_mut().unwrap().locals.push((
            name.to_string(),
            Local {
                reg: env,
                ty,
                field: Some(slot),
            },
        ));
        Ok(())
    }

    /// A compiler-made class (`Outer<kind N>`): an environment, a lambda, a
    /// method group.
    fn synthetic_class(&mut self, kind: &str, outer: usize, base: Option<usize>) -> usize {
        let name = format!("{}<{kind}{}>", self.classes[outer].name, self.synth);
        self.synth += 1;
        let id = self.classes.len();
        self.by_name.insert(name.clone(), id);
        self.classes.push(ClassInfo {
            name,
            base,
            fields: vec![],
            methods: HashMap::new(),
            ctor: None,
            own: Some(self.own_classes.len() as u32),
            decl: None,
            is_interface: false,
            is_abstract: false,
            interfaces: vec![],
            is_delegate: false,
            lib: None,
            consts: HashMap::new(),
            tparams: self.scope_tparams(),
            base_ty: None,
            iface_tys: vec![],
        });
        self.own_classes.push(id);
        // generic (made in generic code): its objects keep their type,
        // which its code's context is
        if !self.classes[id].tparams.is_empty() && !self.has_type_field(id) {
            self.classes[id].fields.push(FieldInfo {
                name: TYPE_FIELD.to_string(),
                ty: Ty::Int,
                owner: id,
                private: true,
                event: false,
            });
        }
        id
    }

    fn add_field(&mut self, c: usize, name: &str, ty: Ty) {
        self.classes[c].fields.push(FieldInfo {
            name: name.to_string(),
            ty,
            owner: c,
            private: false,
            event: false,
        });
    }

    fn stmt(&mut self, fx: &mut Fx, s: &Stmt) -> R<()> {
        if let Some(p) = stmt_pos(s) {
            fx.mark(p);
        }
        match s {
            Stmt::Local {
                name,
                ty,
                init,
                pos,
            } => {
                self.local_stmt(fx, name, ty.as_ref(), init.as_ref(), *pos)?;
                fx.watch(name, *pos, init.is_some(), self.captured.contains(pos));
            }
            // `a?.M();`, `a?.b = v;`: whatever it gives is dropped
            Stmt::Expr(Expr {
                kind: ExprKind::NullCond(chain),
                ..
            }) if matches!(
                chain.kind,
                ExprKind::Call(..) | ExprKind::Assign(..) | ExprKind::CoalesceAssign(..)
            ) =>
            {
                let (v, null) = self.null_chain(fx, chain)?;
                fx.release(v);
                fx.bind(null);
            }
            Stmt::Expr(e) => {
                if !matches!(
                    e.kind,
                    ExprKind::Assign(..)
                        | ExprKind::CoalesceAssign(..)
                        | ExprKind::Call(..)
                        | ExprKind::IncDec(..)
                        | ExprKind::New(..)
                        | ExprKind::Await(..)
                ) {
                    return Err(Diag::new(
                        e.pos,
                        "only assignments, calls, `++`/`--`, `new` and `await` can be statements",
                    ));
                }
                let v = self.discarded(fx, e)?;
                fx.release(v);
            }
            Stmt::If { cond, then, els } => {
                let else_l = fx.label();
                self.cond_jump(fx, cond, else_l)?;
                self.block(fx, then)?;
                match els {
                    Some(els) => {
                        let end = fx.label();
                        if !always_returns(then) {
                            fx.jump(op::JMP, None, end);
                        }
                        fx.bind(else_l);
                        self.block(fx, els)?;
                        fx.bind(end);
                    }
                    None => fx.bind(else_l),
                }
            }
            // the test after the body (entered by a jump to it): one branch
            // per pass instead of a test and a jump back
            Stmt::While { cond, body } => {
                let (top, test, end) = (fx.label(), fx.label(), fx.label());
                let always = matches!(cond.kind, ExprKind::Bool(true));
                if !always {
                    fx.jump(op::JMP, None, test);
                }
                fx.bind(top);
                fx.loops.push(Loop {
                    brk: end,
                    cont: Some(test),
                    trys: fx.trys.len(),
                });
                self.block(fx, body)?;
                fx.loops.pop();
                fx.bind(test);
                if always {
                    fx.jump(op::JMP, None, top);
                } else {
                    fx.mark(cond.pos);
                    self.cond_jump_true(fx, cond, top)?;
                }
                fx.bind(end);
            }
            Stmt::For {
                init,
                cond,
                step,
                body,
            } => {
                fx.push_scope();
                if let Some(i) = init {
                    self.stmt(fx, i)?;
                }
                // as `while`: the test after the step
                let (top, cont, test, end) = (fx.label(), fx.label(), fx.label(), fx.label());
                let cond = cond
                    .as_ref()
                    .filter(|c| !matches!(c.kind, ExprKind::Bool(true)));
                if cond.is_some() {
                    fx.jump(op::JMP, None, test);
                }
                fx.bind(top);
                fx.loops.push(Loop {
                    brk: end,
                    cont: Some(cont),
                    trys: fx.trys.len(),
                });
                self.block(fx, body)?;
                fx.loops.pop();
                fx.bind(cont);
                if let Some(s) = step {
                    fx.mark(s.pos);
                    let v = self.discarded(fx, s)?;
                    fx.release(v);
                }
                fx.bind(test);
                match cond {
                    Some(c) => {
                        fx.mark(c.pos);
                        self.cond_jump_true(fx, c, top)?
                    }
                    None => fx.jump(op::JMP, None, top),
                }
                fx.bind(end);
                fx.pop_scope();
            }
            Stmt::Return { value, pos } if fx.async_.is_some() => {
                if !fx.finally_loops.is_empty() {
                    return Err(Diag::new(*pos, "a `finally` can't `return`"));
                }
                let a = fx.async_.unwrap();
                let n = fx.trys.len();
                match (value, a.value, a.task) {
                    (None, Ty::Void, None) => {
                        let left = self.leave(fx, n)?;
                        fx.emit(&[op::RET_VOID]);
                        fx.reenter(left);
                    }
                    (None, Ty::Void, Some((t, tty))) => {
                        let left = self.leave(fx, n)?;
                        self.task_call(fx, t, tty, "Complete", &[], *pos)?;
                        fx.emit(&[op::RET, t]);
                        fx.reenter(left);
                    }
                    (None, ..) => return Err(Diag::new(*pos, "this method must return a value")),
                    (Some(e), Ty::Void, task) => {
                        let what = if task.is_some() { "an `async Task`" } else { "a `void`" };
                        return Err(Diag::new(e.pos, format!("{what} method returns no value")));
                    }
                    (Some(e), want, task) => {
                        let (t, tty) = task.expect("a Task<T>");
                        let mut v = self.expr_as(fx, e, want)?;
                        if fx.trys.iter().any(|t| t.finally.is_some()) {
                            v = fx.copy_to_temp(v, *pos)?;
                        }
                        let left = self.leave(fx, n)?;
                        self.task_call(fx, t, tty, "SetResult", &[v.reg], *pos)?;
                        fx.emit(&[op::RET, t]);
                        fx.reenter(left);
                        fx.release(v);
                    }
                }
            }
            Stmt::Return { value, pos } => {
                if !fx.finally_loops.is_empty() {
                    return Err(Diag::new(*pos, "a `finally` can't `return`"));
                }
                let n = fx.trys.len();
                match (value, fx.ret) {
                    (None, Ty::Void) => {
                        let left = self.leave(fx, n)?;
                        fx.emit(&[op::RET_VOID]);
                        fx.reenter(left);
                    }
                    (None, _) => return Err(Diag::new(*pos, "this method must return a value")),
                    (Some(e), Ty::Void) => {
                        return Err(Diag::new(e.pos, "a `void` method returns no value"));
                    }
                    (Some(e), want) => {
                        let mut v = self.expr_as(fx, e, want)?;
                        if fx.trys.iter().any(|t| t.finally.is_some()) {
                            // what it returns is what it was before the `finally`s
                            v = fx.copy_to_temp(v, *pos)?;
                        }
                        let left = self.leave(fx, n)?;
                        fx.emit(&[op::RET, v.reg]);
                        fx.reenter(left);
                        fx.release(v);
                    }
                }
            }
            Stmt::Break(pos) | Stmt::Continue(pos) => {
                let brk = matches!(s, Stmt::Break(_));
                // a `break` the innermost loop's or `switch`'s, a `continue`
                // the innermost loop's
                let Some(i) = fx.loops.iter().rposition(|l| brk || l.cont.is_some()) else {
                    return Err(Diag::new(
                        *pos,
                        if brk {
                            "`break` outside a loop or a `switch`"
                        } else {
                            "`continue` outside a loop"
                        },
                    ));
                };
                if fx.finally_loops.last().is_some_and(|&n| i < n) {
                    return Err(Diag::new(*pos, "a `finally` can't be left by `break` / `continue`"));
                }
                let l = &fx.loops[i];
                let target = if brk { l.brk } else { l.cont.unwrap() };
                let n = fx.trys.len() - l.trys;
                let left = self.leave(fx, n)?;
                fx.jump(op::JMP, None, target);
                fx.reenter(left);
            }
            Stmt::Throw { value, pos } => match value {
                Some(e) => {
                    let exc = self.exception_class(*pos)?;
                    let v = self.expr(fx, e)?;
                    if !matches!(v.ty, Ty::Class(c) if self.is_subclass(c, exc)) && v.ty != Ty::Null {
                        return Err(Diag::new(
                            e.pos,
                            format!("`throw` takes an `Exception`, not `{}`", self.ty_name(v.ty)),
                        ));
                    }
                    fx.emit(&[op::THROW, v.reg]);
                    fx.release(v);
                }
                None => {
                    let Some(&r) = fx.catch_regs.last() else {
                        return Err(Diag::new(*pos, "`throw;` (again) is only for a `catch`"));
                    };
                    fx.emit(&[op::THROW, r]);
                }
            },
            Stmt::Try {
                body,
                catches,
                finally,
                pos,
            } => self.try_stmt(fx, body, catches, finally.as_ref(), *pos)?,
            Stmt::Block(b) => self.block(fx, b)?,
            Stmt::Using { name, ty, init, body, pos } => self.using(fx, name, ty.as_ref(), init, body, *pos)?,
            Stmt::Foreach {
                ty,
                name,
                iter,
                body,
                pos,
            } => self.foreach(fx, ty.as_ref(), name, iter, body, *pos)?,
            Stmt::Switch {
                value, sections, ..
            } => self.switch_stmt(fx, value, sections)?,
        }
        Ok(())
    }

    /// `switch (value) { case K: ... }`: `value` once, compared with each
    /// label's constant in turn (a jump to its section when equal), then a
    /// jump to `default`'s section or past the `switch`. A section can't
    /// run on into the next; a `break` in it leaves the `switch`.
    fn switch_stmt(&mut self, fx: &mut Fx, value: &Expr, sections: &[Section]) -> R<()> {
        let v = self.expr(fx, value)?;
        self.switch_type(v.ty, value.pos)?;
        let end = fx.label();
        let starts: Vec<usize> = sections.iter().map(|_| fx.label()).collect();
        let labels: Vec<(&Label, usize)> = sections
            .iter()
            .zip(&starts)
            .flat_map(|(s, &l)| s.labels.iter().map(move |k| (k, l)))
            .collect();
        let default = self.switch_tests(fx, v, &labels)?;
        fx.jump(op::JMP, None, default.unwrap_or(end));
        for (s, &start) in sections.iter().zip(&starts) {
            fx.bind(start);
            fx.loops.push(Loop {
                brk: end,
                cont: None,
                trys: fx.trys.len(),
            });
            self.block(fx, &s.body)?;
            fx.loops.pop();
            if completes(&s.body) {
                return Err(Diag::new(
                    s.labels[0].pos,
                    "a `switch` section can't run on into the next: end it with `break`, `return`, `throw` or `continue`",
                ));
            }
        }
        fx.bind(end);
        Ok(())
    }

    /// `value switch { K => a, ... }`: as a `switch` statement whose
    /// sections give a value; one arm must be `_` (unless the value is a
    /// `bool` and both are there).
    fn switch_expr(&mut self, fx: &mut Fx, value: &Expr, arms: &[Arm], pos: Pos) -> R<Val> {
        let v = self.expr(fx, value)?;
        let vt = self.switch_type(v.ty, value.pos)?;
        let end = fx.label();
        let starts: Vec<usize> = arms.iter().map(|_| fx.label()).collect();
        if let Some(i) = arms.iter().position(|a| a.labels.iter().any(|k| k.value.is_none()))
            && i + 1 < arms.len()
        {
            return Err(Diag::new(
                arms[i + 1].labels[0].pos,
                "this arm is never reached: the `_` before it takes every value",
            ));
        }
        let labels: Vec<(&Label, usize)> = arms
            .iter()
            .zip(&starts)
            .flat_map(|(a, &l)| a.labels.iter().map(move |k| (k, l)))
            .collect();
        let both = |b: bool| {
            labels
                .iter()
                .any(|(k, _)| matches!(&k.value, Some(e) if matches!(e.kind, ExprKind::Bool(x) if x == b)))
        };
        let default = self.switch_tests(fx, v, &labels)?;
        match default {
            Some(d) => fx.jump(op::JMP, None, d),
            // a bool's two values: the last test is never false
            None if vt == Ty::Bool && both(true) && both(false) => {
                fx.jump(op::JMP, None, starts[0])
            }
            None => {
                return Err(Diag::new(
                    pos,
                    "a switch expression needs a `_` arm: a value for anything the others leave out",
                ));
            }
        }
        let mut out: Option<(Ty, u8)> = None;
        for (i, (a, &start)) in arms.iter().zip(&starts).enumerate() {
            fx.bind(start);
            let va = self.expr(fx, &a.value)?;
            if va.ty == Ty::Void {
                return Err(Diag::new(a.value.pos, "this has no value (`void`)"));
            }
            let (ty, r) = match out {
                None => (va.ty, fx.temp(va.ty.rk(), pos)?),
                Some((t, r)) if self.assignable(va.ty, t) => (t, r),
                Some((t, r)) if self.assignable(t, va.ty) => (va.ty, r),
                Some((t, _)) => {
                    return Err(Diag::new(
                        a.value.pos,
                        format!(
                            "the arms of a switch expression differ: `{}` and `{}`",
                            self.ty_name(t),
                            self.ty_name(va.ty)
                        ),
                    ));
                }
            };
            out = Some((ty, r));
            fx.mov(r, va.reg);
            fx.release(va);
            if i + 1 < arms.len() {
                fx.jump(op::JMP, None, end);
            }
        }
        fx.bind(end);
        let (ty, r) = out.expect("an arm");
        Ok(Val::temp(ty, r))
    }

    /// The type a `switch` is over: `t`, if it is one it can be.
    fn switch_type(&self, t: Ty, pos: Pos) -> R<Ty> {
        match t {
            Ty::Int | Ty::Char | Ty::Byte | Ty::Bool | Ty::Str => Ok(t),
            _ => Err(Diag::new(
                pos,
                format!(
                    "a `switch` is over an `int`, a `char`, a `byte`, a `bool` or a `string`, not `{}`",
                    self.ty_name(t)
                ),
            )),
        }
    }

    /// Compare `v` with each label's constant (to its target when equal),
    /// in order; then `v` is released. The `default` / `_` label's target,
    /// if there is one.
    fn switch_tests(&mut self, fx: &mut Fx, v: Val, labels: &[(&Label, usize)]) -> R<Option<usize>> {
        let mut default = None;
        let mut seen: Vec<Lit> = vec![];
        for &(k, target) in labels {
            let Some(e) = &k.value else {
                if default.is_some() {
                    return Err(Diag::new(k.pos, "a second `default`"));
                }
                default = Some(target);
                continue;
            };
            let lit = self.label_value(fx, e, v.ty)?;
            if seen.contains(&lit) {
                return Err(Diag::new(e.pos, "this value has a label already"));
            }
            match &lit {
                Lit::Int(_) | Lit::Char(_) => {
                    let c = match lit {
                        Lit::Char(c) => c as i32,
                        Lit::Int(c) => c,
                        _ => unreachable!(),
                    };
                    match i16::try_from(c) {
                        Ok(c) => fx.jump_rk(op::JEQI, v.reg, c, target),
                        Err(_) => {
                            let t = fx.temp(false, e.pos)?;
                            fx.emit_ri(op::CONST, t, c);
                            fx.jump_rr(op::JEQ, v.reg, t, target);
                            fx.free(t);
                        }
                    }
                }
                Lit::Bool(b) => fx.jump(if *b { op::JNZ } else { op::JZ }, Some(v.reg), target),
                Lit::Null => {
                    let t = fx.temp(true, e.pos)?;
                    fx.emit_ri(op::CONST, t, 0);
                    fx.jump_rr(op::JEQ, v.reg, t, target);
                    fx.free(t);
                }
                Lit::Str(_) => {
                    let t = self.const_load(fx, Ty::Str, &lit, e.pos)?;
                    let r = fx.temp(false, e.pos)?;
                    fx.emit(&[op::SEQ, r, v.reg, t.reg]);
                    fx.jump(op::JNZ, Some(r), target);
                    fx.free(r);
                    fx.release(t);
                }
                Lit::Float(_) => unreachable!("no float switch"),
            }
            seen.push(lit);
        }
        fx.release(v);
        Ok(default)
    }

    /// A label's constant as a value of the switch's type `want`.
    fn label_value(&mut self, fx: &Fx, e: &Expr, want: Ty) -> R<Lit> {
        if matches!(e.kind, ExprKind::Null) {
            if want == Ty::Str {
                return Ok(Lit::Null);
            }
            return Err(Diag::new(e.pos, format!("a `{}` is never null", self.ty_name(want))));
        }
        if names_local(fx, e) {
            return Err(Diag::new(
                e.pos,
                "a label is a constant: literals, consts and operators, not a variable",
            ));
        }
        let (got, v) = self.const_expr(fx.class, e)?;
        self.const_as(got, v, want).ok_or_else(|| {
            Diag::new(
                e.pos,
                format!(
                    "expected `{}`, found `{}`",
                    self.ty_name(want),
                    self.ty_name(got)
                ),
            )
        })
    }

    /// `foreach (T x in e) body`: `e` once, then its elements by index.
    fn foreach(
        &mut self,
        fx: &mut Fx,
        ty: Option<&Type>,
        name: &str,
        iter: &Expr,
        body: &Block,
        pos: Pos,
    ) -> R<()> {
        if fx.find(name).is_some() {
            return Err(Diag::new(pos, format!("`{name}` is already declared here")));
        }
        let v = self.expr(fx, iter)?;
        if !self.classes_of(v.ty).is_empty() {
            return self.foreach_enumerator(fx, ty, name, v, iter, body, pos);
        }
        let (elem, len_op, get_op) = match v.ty {
            Ty::Array(_) => {
                let elem = self.elem_of(v.ty).unwrap();
                (elem, op::ALEN, get_op(elem))
            }
            Ty::Str => (Ty::Char, op::SLEN, op::SAT),
            t => {
                return Err(Diag::new(
                    iter.pos,
                    format!(
                        "`foreach` goes over an array, a string or an object with `GetEnumerator()`, not `{}`",
                        self.ty_name(t)
                    ),
                ));
            }
        };
        let var_ty = match ty {
            Some(t) => self.resolve(t, pos)?,
            None => elem,
        };
        // hidden: the sequence (copied: the body may assign the variable), its
        // length, the index
        let seq = fx.alloc(true, pos)?;
        fx.mov(seq, v.reg);
        fx.release(v);
        let len = fx.alloc(false, pos)?;
        fx.emit(&[len_op, len, seq]);
        let i = fx.alloc(false, pos)?;
        fx.emit_ri(op::CONST, i, 0);
        let (top, cont, test, end) = (fx.label(), fx.label(), fx.label(), fx.label());
        fx.jump(op::JMP, None, test);
        fx.bind(top);
        let x = fx.alloc(var_ty.rk(), pos)?;
        if !elem.fits(var_ty.rk()) {
            return Err(Diag::new(
                pos,
                format!(
                    "expected `{}`, found `{}`",
                    self.ty_name(var_ty),
                    self.ty_name(elem)
                ),
            ));
        }
        fx.emit(&[get_op, x, seq, i]);
        self.coerce_in(fx, x, elem, var_ty, pos)?;
        fx.push_scope();
        self.bind_local(fx, name, var_ty, x, pos)?;
        fx.loops.push(Loop {
            brk: end,
            cont: Some(cont),
            trys: fx.trys.len(),
        });
        self.block(fx, body)?;
        fx.loops.pop();
        fx.pop_scope();
        fx.bind(cont);
        fx.emit_rrk(op::ADDI, i, i, 1);
        fx.bind(test);
        fx.jump_rr(op::JLT, i, len, top);
        fx.bind(end);
        for r in [seq, len, i] {
            fx.free(r);
        }
        Ok(())
    }

    /// `foreach` over an object (C#'s pattern): its `GetEnumerator()`, then
    /// that one's `MoveNext()` and `Current` until it says no more.
    #[allow(clippy::too_many_arguments)]
    fn foreach_enumerator(
        &mut self,
        fx: &mut Fx,
        ty: Option<&Type>,
        name: &str,
        v: Val,
        iter: &Expr,
        body: &Block,
        pos: Pos,
    ) -> R<()> {
        let no = |g: &Self, what: &str, t: Ty| {
            Err(Diag::new(
                iter.pos,
                format!("`foreach` over a `{}`: it needs {what}", g.ty_name(t)),
            ))
        };
        let Some(ge) = self
            .method_in(v.ty, "GetEnumerator")
            .filter(|&m| self.methods[m].params.is_empty() && !self.methods[m].is_static)
        else {
            return no(self, "a `GetEnumerator()`", v.ty);
        };
        let e = self.invoke(fx, ge, Some(v.reg), &[], false, iter.pos)?;
        fx.release(v);
        let et = e.ty;
        let Some(mn) = self.method_in(et, "MoveNext").filter(|&m| {
            self.methods[m].params.is_empty()
                && !self.methods[m].is_static
                && self.methods[m].ret == Ty::Bool
        }) else {
            return no(self, "an enumerator with `bool MoveNext()`", v.ty);
        };
        let Some((Some(cur), _, elem)) = self.prop_in(et, "Current") else {
            return no(self, "an enumerator with a `Current`", v.ty);
        };
        let var_ty = match ty {
            Some(t) => self.resolve(t, pos)?,
            None => elem,
        };
        if !elem.fits(var_ty.rk()) {
            return Err(Diag::new(
                pos,
                format!(
                    "expected `{}`, found `{}`",
                    self.ty_name(var_ty),
                    self.ty_name(elem)
                ),
            ));
        }
        // hidden: the enumerator
        let en = fx.alloc(true, pos)?;
        fx.mov(en, e.reg);
        fx.release(e);
        let (top, test, end) = (fx.label(), fx.label(), fx.label());
        fx.jump(op::JMP, None, test);
        fx.bind(top);
        let x = fx.alloc(var_ty.rk(), pos)?;
        let c = self.invoke(fx, cur, Some(en), &[], false, pos)?;
        fx.mov(x, c.reg);
        fx.release(c);
        self.coerce_in(fx, x, elem, var_ty, pos)?;
        fx.push_scope();
        self.bind_local(fx, name, var_ty, x, pos)?;
        fx.loops.push(Loop {
            brk: end,
            cont: Some(test),
            trys: fx.trys.len(),
        });
        self.block(fx, body)?;
        fx.loops.pop();
        fx.pop_scope();
        fx.bind(test);
        let more = self.invoke(fx, mn, Some(en), &[], false, pos)?;
        fx.jump(op::JNZ, Some(more.reg), top);
        fx.release(more);
        fx.bind(end);
        fx.free(en);
        Ok(())
    }

    /// An expression whose value is dropped: `x++` needs no copy of the old
    /// value there.
    fn discarded(&mut self, fx: &mut Fx, e: &Expr) -> R<Val> {
        match &e.kind {
            ExprKind::IncDec(t, d, false) => self.inc_dec(fx, t, *d, true, e.pos),
            _ => self.expr(fx, e),
        }
    }

    /// Jump to `target` when `e` is false.
    fn cond_jump(&mut self, fx: &mut Fx, e: &Expr, target: usize) -> R<()> {
        match &e.kind {
            ExprKind::Binary(BinOp::AndAnd, a, b) => {
                self.cond_jump(fx, a, target)?;
                self.cond_jump(fx, b, target)
            }
            ExprKind::Unary(UnOp::Not, a) => self.cond_jump_true(fx, a, target),
            _ if self.compare_jump(fx, e, target, false)? => Ok(()),
            _ => {
                let v = self.expr(fx, e)?;
                self.expect_ty(v.ty, Ty::Bool, e.pos)?;
                fx.jump(op::JZ, Some(v.reg), target);
                fx.release(v);
                Ok(())
            }
        }
    }

    /// Jump to `target` when `e` is true.
    fn cond_jump_true(&mut self, fx: &mut Fx, e: &Expr, target: usize) -> R<()> {
        match &e.kind {
            ExprKind::Binary(BinOp::OrOr, a, b) => {
                self.cond_jump_true(fx, a, target)?;
                self.cond_jump_true(fx, b, target)
            }
            ExprKind::Unary(UnOp::Not, a) => self.cond_jump(fx, a, target),
            _ if self.compare_jump(fx, e, target, true)? => Ok(()),
            _ => {
                let v = self.expr(fx, e)?;
                self.expect_ty(v.ty, Ty::Bool, e.pos)?;
                fx.jump(op::JNZ, Some(v.reg), target);
                fx.release(v);
                Ok(())
            }
        }
    }

    /// A comparison `e` as one compare-and-branch: jump to `target` when it
    /// is `when`. Ints and chars, and a reference against null; other
    /// operands compare as a value and `jz` / `jnz`. False if `e` isn't a
    /// comparison (nothing emitted).
    fn compare_jump(&mut self, fx: &mut Fx, e: &Expr, target: usize, when: bool) -> R<bool> {
        let ExprKind::Binary(o, a, b) = &e.kind else {
            return Ok(false);
        };
        let k = match o {
            BinOp::Eq => 0,
            BinOp::Ne => 1,
            BinOp::Lt => 2,
            BinOp::Le => 3,
            BinOp::Gt => 4,
            BinOp::Ge => 5,
            _ => return Ok(false),
        };
        let va = self.expr(fx, a)?;
        let va = fx.stabilize(va, b, e.pos)?;
        let vb = self.expr(fx, b)?;
        let int = |t: Ty| matches!(t, Ty::Int | Ty::Char | Ty::Byte);
        let null_test = k <= 1 && va.ty.is_ref() && vb.ty == Ty::Null;
        if !(int(va.ty) && int(vb.ty) || null_test) {
            let v = self.operate(fx, *o, va, vb, (a.pos, b.pos), e.pos)?;
            self.expect_ty(v.ty, Ty::Bool, e.pos)?;
            fx.jump(if when { op::JNZ } else { op::JZ }, Some(v.reg), target);
            fx.release(v);
            return Ok(true);
        }
        let k = if when { k } else { negate(k) };
        let imm = if vb.temp {
            fx.last_const(vb.reg).and_then(|c| i16::try_from(c).ok())
        } else {
            None
        };
        if imm.is_some() {
            fx.drop_last();
        }
        fx.release(vb);
        fx.release(va);
        match imm {
            Some(c) => fx.jump_rk(op::JEQI + k, va.reg, c, target),
            None => fx.jump_rr(op::JEQ + k, va.reg, vb.reg, target),
        }
        Ok(true)
    }

    // --- expressions ---

    /// Evaluate `e` into register `dst`; returns its type.
    fn expr_to(&mut self, fx: &mut Fx, e: &Expr, dst: u8) -> R<Ty> {
        let v = self.expr(fx, e)?;
        self.val_to(fx, v, e, dst)
    }

    /// Evaluate `e` into register `dst` as a `want` (an int widens to a
    /// float).
    fn value_to(&mut self, fx: &mut Fx, e: &Expr, dst: u8, want: Ty) -> R<()> {
        let v = self.expr_as(fx, e, want)?;
        if v.ty != Ty::Void && !v.ty.fits(fx.kinds[dst as usize]) {
            self.expect_ty(v.ty, want, e.pos)?;
        }
        let got = self.val_to(fx, v, e, dst)?;
        self.coerce_in(fx, dst, got, want, e.pos)
    }

    /// Move evaluated `v` (of expression `e`) into `dst`.
    fn val_to(&mut self, fx: &mut Fx, v: Val, e: &Expr, dst: u8) -> R<Ty> {
        if v.ty == Ty::Void {
            return Err(Diag::new(e.pos, "this has no value (`void`)"));
        }
        if !v.ty.fits(fx.kinds[dst as usize]) {
            return Err(Diag::new(
                e.pos,
                format!("unexpected `{}` here", self.ty_name(v.ty)),
            ));
        }
        if !(v.temp && fx.retarget(v.reg, dst)) {
            fx.mov(dst, v.reg);
        }
        fx.release(v);
        Ok(v.ty)
    }

    fn expr(&mut self, fx: &mut Fx, e: &Expr) -> R<Val> {
        let pos = e.pos;
        match &e.kind {
            ExprKind::Int(v) => {
                if *v < i32::MIN as i64 || *v > u32::MAX as i64 {
                    return Err(Diag::new(pos, "number out of range for `int`"));
                }
                let r = fx.temp(false, pos)?;
                fx.emit_ri(op::CONST, r, *v as i32);
                Ok(Val::temp(Ty::Int, r))
            }
            ExprKind::Float(v) => {
                let r = fx.temp(false, pos)?;
                fx.emit_ri(op::CONST, r, v.to_bits() as i32);
                Ok(Val::temp(Ty::Float, r))
            }
            ExprKind::Char(c) => {
                let r = fx.temp(false, pos)?;
                fx.emit_ri(op::CONST, r, *c as i32);
                Ok(Val::temp(Ty::Char, r))
            }
            ExprKind::Interp(parts) => self.interp(fx, parts, pos),
            ExprKind::Str(text) => {
                let i = self.intern(text);
                let i = u16::try_from(i)
                    .map_err(|_| Diag::new(pos, "too many strings in the module"))?;
                let r = fx.temp(true, pos)?;
                fx.emit_rc(op::SCONST, r, i);
                Ok(Val::temp(Ty::Str, r))
            }
            ExprKind::Index(a, i) => {
                let v = self.expr(fx, a)?;
                if !self.classes_of(v.ty).is_empty() {
                    let p = self.indexer_place(fx, v, i, None, pos)?;
                    return self.read(fx, p, pos);
                }
                let v = fx.stabilize(v, i, pos)?;
                let (code, ty) = match v.ty {
                    Ty::Str => (op::SAT, Ty::Char),
                    Ty::Array(_) => {
                        let elem = self.elem_of(v.ty).unwrap();
                        (get_op(elem), elem)
                    }
                    t => {
                        return Err(Diag::new(
                            pos,
                            format!("`{}` can't be indexed", self.ty_name(t)),
                        ));
                    }
                };
                let x = self.expr(fx, i)?;
                self.expect_ty(x.ty, Ty::Int, i.pos)?;
                fx.release(x);
                fx.release(v);
                let r = fx.temp(ty.rk(), pos)?;
                fx.emit(&[code, r, v.reg, x.reg]);
                Ok(Val::temp(ty, r))
            }
            ExprKind::NewArray { elem, len, init } => {
                let elem = self.resolve(elem, pos)?;
                if elem == Ty::Void {
                    return Err(Diag::new(pos, "no arrays of `void`"));
                }
                let ty = self.array_of(elem);
                let n = match (len, init) {
                    (Some(_), Some(_)) => {
                        return Err(Diag::new(pos, "give a length or the elements, not both"));
                    }
                    (Some(l), None) => {
                        let n = self.expr(fx, l)?;
                        self.expect_ty(n.ty, Ty::Int, l.pos)?;
                        n
                    }
                    (None, Some(items)) => {
                        let r = fx.temp(false, pos)?;
                        fx.emit_ri(op::CONST, r, items.len() as i32);
                        Val::temp(Ty::Int, r)
                    }
                    (None, None) => unreachable!(),
                };
                fx.release(n);
                let arr = fx.temp(true, pos)?;
                match elem {
                    // its kind by the argument's shape
                    Ty::Param(p, _) => fx.emit(&[op::NEWARR_P, arr, n.reg, p]),
                    Ty::Byte => fx.emit(&[op::NEWARR, arr, n.reg, 2]),
                    e => fx.emit(&[op::NEWARR, arr, n.reg, e.is_ref() as u8]),
                }
                if let Some(items) = init {
                    let idx = fx.temp(false, pos)?;
                    for (k, item) in items.iter().enumerate() {
                        let v = self.expr_as(fx, item, elem)?;
                        let v = self.in_kind(fx, v, elem, item.pos)?;
                        fx.emit_ri(op::CONST, idx, k as i32);
                        fx.emit(&[put_op(elem), v.reg, arr, idx]);
                        fx.release(v);
                    }
                    fx.free(idx);
                }
                Ok(Val::temp(ty, arr))
            }
            ExprKind::Bool(b) => {
                let r = fx.temp(false, pos)?;
                fx.emit_ri(op::CONST, r, *b as i32);
                Ok(Val::temp(Ty::Bool, r))
            }
            ExprKind::Null => {
                let r = fx.temp(true, pos)?;
                fx.emit_ri(op::CONST, r, 0);
                Ok(Val::temp(Ty::Null, r))
            }
            ExprKind::This => {
                if fx.is_static {
                    return Err(Diag::new(pos, "no `this` in a static method"));
                }
                Ok(Val::fixed(self.this_ty(fx.class), fx.this_reg))
            }
            ExprKind::Name(n) => {
                fx.note_use(n);
                if let Some(l) = fx.find(n)
                    && l.field.is_none()
                {
                    return Ok(Val::fixed(l.ty, l.reg));
                }
                if let Some((o, n)) = self.const_ref(fx, e)? {
                    return self.const_read(fx, o, &n, pos);
                }
                let p = self.place(fx, e, None)?;
                self.read(fx, p, pos)
            }
            ExprKind::Field(obj, name) => {
                if let Some((o, n)) = self.const_ref(fx, e)? {
                    return self.const_read(fx, o, &n, pos);
                }
                if matches!(obj.kind, ExprKind::Base) || self.static_ty(fx, obj)?.is_some() {
                    let p = self.place(fx, e, None)?;
                    return self.read(fx, p, pos);
                }
                let o = self.expr(fx, obj)?;
                self.field_read(fx, o, name, pos)
            }
            ExprKind::Call(callee, args) => self.call(fx, callee, args, pos),
            ExprKind::Default(t) => {
                let ty = self.resolve(t, pos)?;
                if ty == Ty::Void {
                    return Err(Diag::new(pos, "`void` has no value"));
                }
                // the zero word: 0, false, 0.0, null in every shape
                let r = fx.temp(ty.rk(), pos)?;
                fx.emit_ri(op::CONST, r, 0);
                Ok(Val::temp(ty, r))
            }
            ExprKind::New(t, args) => {
                let ty = self.resolve(t, pos)?;
                self.new_of(fx, ty, args, pos)
            }
            ExprKind::Await(a) => self.await_expr(fx, a, pos),
            ExprKind::Binary(op_, a, b) => self.binary(fx, *op_, a, b, pos),
            ExprKind::Unary(u, a) => {
                let v = self.expr(fx, a)?;
                let v = if matches!(v.ty, Ty::Char | Ty::Byte) {
                    Val { ty: Ty::Int, ..v }
                } else {
                    v
                };
                let (want, code) = match u {
                    UnOp::Neg if v.ty == Ty::Float => (Ty::Float, op::FNEG),
                    UnOp::Neg => (Ty::Int, op::NEG),
                    UnOp::Inv => (Ty::Int, op::INV),
                    UnOp::Not => (Ty::Bool, op::NOT),
                };
                self.expect_ty(v.ty, want, a.pos)?;
                fx.release(v);
                let r = fx.temp(false, pos)?;
                fx.emit(&[code, r, v.reg]);
                Ok(Val::temp(want, r))
            }
            ExprKind::Switch(v, arms) => self.switch_expr(fx, v, arms, pos),
            ExprKind::Cond(c, a, b) => {
                let else_l = fx.label();
                let end = fx.label();
                self.cond_jump(fx, c, else_l)?;
                let va = self.expr(fx, a)?;
                if va.ty == Ty::Void {
                    return Err(Diag::new(a.pos, "this has no value (`void`)"));
                }
                let r = fx.temp(va.ty.rk(), pos)?;
                fx.mov(r, va.reg);
                fx.release(va);
                fx.jump(op::JMP, None, end);
                fx.bind(else_l);
                let vb = self.expr(fx, b)?;
                let ty = if self.assignable(vb.ty, va.ty) {
                    va.ty
                } else if self.assignable(va.ty, vb.ty) {
                    vb.ty
                } else {
                    return Err(Diag::new(
                        pos,
                        format!(
                            "`?:` branches differ: `{}` and `{}`",
                            self.ty_name(va.ty),
                            self.ty_name(vb.ty)
                        ),
                    ));
                };
                fx.mov(r, vb.reg);
                fx.release(vb);
                fx.bind(end);
                Ok(Val::temp(ty, r))
            }
            ExprKind::Assign(target, op_, value) => self.assign(fx, target, *op_, value, pos),
            ExprKind::NullCond(chain) => {
                let (v, null) = self.null_chain(fx, chain)?;
                if v.ty == Ty::Void {
                    fx.bind(null);
                    return Ok(v);
                }
                if !v.ty.is_ref() {
                    return Err(Diag::new(
                        pos,
                        format!(
                            "a `?.` gives null when an object in it is null: a `{}` can't be (`?? value` gives one)",
                            self.ty_name(v.ty)
                        ),
                    ));
                }
                let v = fx.copy_to_temp(v, pos)?;
                let end = fx.label();
                fx.jump(op::JMP, None, end);
                fx.bind(null);
                fx.emit_ri(op::CONST, v.reg, 0);
                fx.bind(end);
                Ok(v)
            }
            ExprKind::NullCheck(o) => {
                let Some(&null) = fx.null_exits.last() else {
                    return Err(Diag::new(pos, "`?.` outside its chain"));
                };
                let v = self.expr(fx, o)?;
                if !v.ty.is_ref() || v.ty == Ty::Null {
                    return Err(Diag::new(
                        pos,
                        format!("`?.` on a `{}`: it is never null", self.ty_name(v.ty)),
                    ));
                }
                fx.jump_rk(op::JEQI, v.reg, 0, null);
                Ok(v)
            }
            ExprKind::Coalesce(a, b) => self.coalesce(fx, a, b, pos),
            ExprKind::CoalesceAssign(target, value) => {
                let p = self.place(fx, target, Some(value))?;
                let ty = p.ty();
                if !ty.is_ref() {
                    return Err(Diag::new(
                        pos,
                        format!(
                            "`??=` assigns what can be null, not a `{}`",
                            self.ty_name(ty)
                        ),
                    ));
                }
                let cur = self.load(fx, &p, pos)?;
                let r = fx.temp(true, pos)?;
                fx.mov(r, cur.reg);
                fx.release(cur);
                let end = fx.label();
                fx.jump_rk(op::JNEI, r, 0, end);
                let v = self.expr_as(fx, value, ty)?;
                fx.mov(r, v.reg);
                fx.release(v);
                self.store(fx, p, r, pos)?;
                fx.bind(end);
                Ok(Val::temp(ty, r))
            }
            ExprKind::IncDec(target, d, prefix) => self.inc_dec(fx, target, *d, *prefix, pos),
            ExprKind::Base => Err(Diag::new(pos, "`base` is used only as `base.Method(...)`")),
            ExprKind::TypeArgs(..) => Err(Diag::new(
                pos,
                "type arguments here: a generic method is called (`M<int>(...)`), a generic class's static member named (`C<int>.M()`)",
            )),
            ExprKind::Lambda(_) => Err(Diag::new(
                pos,
                "a lambda needs a delegate type here (`var` can't hold one)",
            )),
            ExprKind::Named(n, _) => Err(Diag::new(
                pos,
                format!("`{n}:` names an argument of a method or constructor call"),
            )),
            ExprKind::Is(a, t) | ExprKind::As(a, t) => {
                let is = matches!(e.kind, ExprKind::Is(..));
                let target = self.resolve(t, pos)?;
                let tested = matches!(target, Ty::Param(..) | Ty::Inst(_));
                if !matches!(target, Ty::Class(_)) && !tested {
                    return Err(Diag::new(
                        pos,
                        "`is` / `as` test for a class, an interface or a type parameter",
                    ));
                }
                if !is && !target.is_ref() {
                    return Err(Diag::new(
                        pos,
                        format!(
                            "`as` gives null when it isn't one: `{}` must be a reference type (`where {0} : class`)",
                            self.ty_name(target)
                        ),
                    ));
                }
                let v = self.expr(fx, a)?;
                if !v.ty.is_ref() {
                    return Err(Diag::new(
                        a.pos,
                        format!("`{}` is not an object", self.ty_name(v.ty)),
                    ));
                }
                if tested {
                    let o = if is { op::IST } else { op::AST };
                    return self.type_test(fx, o, v, target, pos);
                }
                let Ty::Class(tc) = target else { unreachable!() };
                self.check_convertible(v.ty, target, pos)?;
                let class_op = self.class_operand(tc, pos)?;
                fx.release(v);
                let r = fx.temp(!is, pos)?;
                fx.emit_rrc(if is { op::IS } else { op::AS }, r, v.reg, class_op);
                Ok(Val::temp(if is { Ty::Bool } else { target }, r))
            }
            ExprKind::Cast(t, a) => {
                let target = self.resolve(t, pos)?;
                let v = self.expr(fx, a)?;
                if target == Ty::Byte && matches!(v.ty, Ty::Int | Ty::Char | Ty::Float) {
                    // its low 8 bits (a float's int's)
                    fx.release(v);
                    let r = fx.temp(false, pos)?;
                    let src = if v.ty == Ty::Float {
                        fx.emit(&[op::F2I, r, v.reg]);
                        r
                    } else {
                        v.reg
                    };
                    fx.emit_rrk(op::ANDI, r, src, 255);
                    return Ok(Val::temp(Ty::Byte, r));
                }
                let numeric = match (v.ty, target) {
                    (Ty::Float, Ty::Int | Ty::Char) => Some(op::F2I),
                    (Ty::Int | Ty::Char | Ty::Byte, Ty::Float) => Some(op::I2F),
                    // the same word: only the static type changes
                    (Ty::Int, Ty::Char) | (Ty::Char | Ty::Byte, Ty::Int) | (Ty::Byte, Ty::Char) => {
                        return Ok(Val { ty: target, ..v });
                    }
                    _ => None,
                };
                if let Some(code) = numeric {
                    fx.release(v);
                    let r = fx.temp(false, pos)?;
                    fx.emit(&[code, r, v.reg]);
                    return Ok(Val::temp(target, r));
                }
                if self.assignable(v.ty, target) {
                    // an upcast or no conversion: only the static type changes
                    return Ok(Val { ty: target, ..v });
                }
                if matches!(target, Ty::Param(..) | Ty::Inst(_)) && v.ty.is_ref() {
                    return self.type_test(fx, op::CASTT, v, target, pos);
                }
                let Ty::Class(tc) = target else {
                    return Err(Diag::new(
                        pos,
                        format!(
                            "can't convert `{}` to `{}`",
                            self.ty_name(v.ty),
                            self.ty_name(target)
                        ),
                    ));
                };
                self.check_convertible(v.ty, target, pos)?;
                let class_op = self.class_operand(tc, pos)?;
                fx.release(v);
                let r = fx.temp(true, pos)?;
                fx.emit_rrc(op::CAST, r, v.reg, class_op);
                Ok(Val::temp(target, r))
            }
        }
    }

    /// Could a `from` be a `to` at run time? Classes must be related (one a
    /// base of the other); an interface may be implemented by a subclass.
    /// `new T(args)` of class type `ty`.
    fn new_of(&mut self, fx: &mut Fx, ty: Ty, args: &[Expr], pos: Pos) -> R<Val> {
        let Some((c, _)) = self.class_args(ty) else {
            return Err(Diag::new(
                pos,
                format!("`new {}(...)`: not a class", self.ty_name(ty)),
            ));
        };
        let cn = self.ty_name(ty);
        if self.classes[c].is_abstract {
            let what = if self.classes[c].is_interface {
                "an interface"
            } else {
                "an abstract class"
            };
            return Err(Diag::new(
                pos,
                format!("`{cn}` is {what}: it can't be created"),
            ));
        }
        let Some(ctor) = self.classes[c].ctor else {
            return Err(Diag::new(pos, format!("`{cn}` has no constructor")));
        };
        let ctor = self.through(ctor, ty);
        if self.methods[ctor].private && fx.class != c {
            return Err(Diag::new(pos, format!("`{cn}`'s constructor is private")));
        }
        // the arguments, then the instance (as C#'s `newobj`)
        let slots = self.arrange(ctor, 0, args, pos)?;
        let args = &given(&slots);
        let params = self.methods[ctor].params.clone();
        let vals = self.arg_vals(fx, None, args, &params)?;
        let ctor_op = self.method_local(ctor)?;
        let r = fx.temp(true, pos)?;
        self.emit_new(fx, r, ty, pos)?;
        let new_at = fx.last;
        let regs: Vec<u8> = core::iter::once(r)
            .chain(vals.iter().map(|v| v.reg))
            .collect();
        fx.emit_call(op::CALL, ctor_op, &regs);
        fx.ctor = Some((fx.last, new_at));
        for &v in vals.iter().rev() {
            fx.release(v);
        }
        Ok(Val::temp(ty, r))
    }

    fn check_convertible(&self, from: Ty, to: Ty, pos: Pos) -> R<()> {
        let related = |a: usize, b: usize| {
            self.classes[a].is_interface
                || self.classes[b].is_interface
                || self.is_subclass(a, b)
                || self.is_subclass(b, a)
        };
        let ok = match (from, to) {
            (Ty::Null, Ty::Class(_)) => true,
            (_, Ty::Class(b)) => self.classes_of(from).into_iter().any(|a| related(a, b)),
            _ => false,
        };
        if ok {
            Ok(())
        } else {
            Err(Diag::new(
                pos,
                format!(
                    "a `{}` is never a `{}`",
                    self.ty_name(from),
                    self.ty_name(to)
                ),
            ))
        }
    }

    fn has_field(&self, c: usize, name: &str) -> bool {
        self.classes[c].fields.iter().any(|f| f.name == name)
    }

    /// Field `name` of class `c` as seen from the current method: its type
    /// and field-ref operand.
    fn field_of(&mut self, fx: &Fx, recv: Ty, name: &str, pos: Pos) -> R<(Ty, u16)> {
        let Some((ty, class, owner)) = self.field_in(recv, name) else {
            return Err(Diag::new(
                pos,
                format!("`{}` has no field `{name}`", self.ty_name(recv)),
            ));
        };
        let f = self.classes[owner].fields.iter().find(|f| f.name == name).unwrap();
        if f.private && f.owner != fx.class {
            return Err(Diag::new(pos, format!("field `{name}` is private")));
        }
        if f.event && f.owner != fx.class && self.event_ok != Some(pos) {
            return Err(Diag::new(
                pos,
                format!(
                    "`{name}` is an event of `{}`: only `+=` / `-=` here",
                    self.classes[f.owner].name
                ),
            ));
        }
        Ok((ty, self.field_ref_in(class, name)?))
    }

    /// A bare name that isn't a local: a field of `this`.
    fn this_field(&mut self, fx: &Fx, n: &str, pos: Pos) -> R<(Ty, u16)> {
        if !self.has_field(fx.class, n) {
            return Err(Diag::new(pos, format!("unknown name `{n}`")));
        }
        if fx.is_static {
            return Err(Diag::new(
                pos,
                format!("field `{n}` used in a static method"),
            ));
        }
        let this = self.this_ty(fx.class);
        self.field_of(fx, this, n, pos)
    }

    /// Evaluate arguments into a fresh block of registers (the receiver slot
    /// first for instance methods; `receiver_slot` reserves it unfilled).
    /// `args` must be as many as `mi`'s parameters.
    /// A call's arguments in the order of `mi`'s parameters (but its
    /// first `skip`, given otherwise: a primitive's receiver): those
    /// written `name: value` at their parameter's place, a parameter left
    /// out as its default (`Err`: an expression made for it).
    fn arrange<'e>(
        &self,
        mi: usize,
        skip: usize,
        args: &'e [Expr],
        pos: Pos,
    ) -> R<Vec<Result<&'e Expr, Expr>>> {
        let m = &self.methods[mi];
        let n = m.params.len() - skip;
        let count = || {
            Diag::new(
                pos,
                format!("`{}` takes {} argument(s), given {}", m.name, n, args.len()),
            )
        };
        let plain = !args.iter().any(|a| matches!(a.kind, ExprKind::Named(..)));
        if plain && args.len() != n && !m.defaults.iter().any(Option::is_some) {
            return Err(count());
        }
        let mut slots: Vec<Option<&'e Expr>> = vec![None; n];
        let mut named = false;
        for (i, a) in args.iter().enumerate() {
            if let ExprKind::Named(name, value) = &a.kind {
                named = true;
                let k = m
                    .names
                    .iter()
                    .skip(skip)
                    .position(|p| p == name)
                    .ok_or_else(|| {
                        Diag::new(a.pos, format!("`{}` has no parameter `{name}`", m.name))
                    })?;
                if slots[k].is_some() {
                    return Err(Diag::new(
                        a.pos,
                        format!("argument `{name}` is given twice"),
                    ));
                }
                slots[k] = Some(value);
            } else if named {
                return Err(Diag::new(
                    a.pos,
                    "an argument without a name after a named one",
                ));
            } else if i >= n {
                return Err(count());
            } else {
                slots[i] = Some(a);
            }
        }
        slots
            .into_iter()
            .enumerate()
            .map(|(k, s)| match s {
                Some(e) => Ok(Ok(e)),
                None => match m.defaults.get(skip + k).and_then(|d| d.as_ref()) {
                    Some(d) => Ok(Err(d.expr(pos))),
                    None => Err(match m.names.get(skip + k) {
                        Some(p) => Diag::new(pos, format!("`{}` needs argument `{p}`", m.name)),
                        None => count(),
                    }),
                },
            })
            .collect()
    }

    fn call(&mut self, fx: &mut Fx, callee: &Expr, args: &[Expr], pos: Pos) -> R<Val> {
        // Resolve: (method, receiver expression or None = this / static)
        enum Recv<'e> {
            This,
            /// `base.M()`: `this`, the base class's method, no dispatch
            Base,
            Static,
            Expr(&'e Expr),
            /// a delegate value: call its `Invoke`
            Delegate(Val),
        }
        // `M<int>(...)`: the method's type arguments, written
        let (callee, targs) = match &callee.kind {
            ExprKind::TypeArgs(inner, t) => {
                let mut tys = Vec::with_capacity(t.len());
                for x in t {
                    tys.push(self.resolve(x, pos)?);
                }
                (&**inner, Some(tys))
            }
            _ => (callee, None),
        };
        let (mi, recv) = match &callee.kind {
            ExprKind::Field(obj, n) if matches!(obj.kind, ExprKind::Base) => {
                let base = self.classes[fx.class].base.filter(|_| !fx.is_static);
                let Some(b) = base else {
                    return Err(Diag::new(
                        pos,
                        "`base.` needs an instance method of a class with a base class",
                    ));
                };
                let Some(mi) = self
                    .lookup_method(b, n)
                    .filter(|&m| !self.methods[m].is_static)
                else {
                    return Err(Diag::new(
                        pos,
                        format!(
                            "base class `{}` has no instance method `{n}`",
                            self.classes[b].name
                        ),
                    ));
                };
                if self.methods[mi].is_abstract {
                    return Err(Diag::new(pos, format!("`base.{n}` is abstract")));
                }
                let this = self.this_ty(fx.class);
                (self.through(mi, this), Recv::Base)
            }
            ExprKind::Name(n)
                if fx.find(n).is_none() && self.lookup_method(fx.class, n).is_some() =>
            {
                let this = self.this_ty(fx.class);
                let Some(mi) = self.method_in(this, n) else {
                    return Err(Diag::new(pos, format!("unknown method `{n}`")));
                };
                let recv = if self.methods[mi].is_static {
                    Recv::Static
                } else {
                    Recv::This
                };
                (mi, recv)
            }
            ExprKind::Field(obj, n) => {
                if let Some(st) = self.static_ty(fx, obj)? {
                    let Some(mi) = self.method_in(st, n) else {
                        return Err(Diag::new(
                            pos,
                            format!("`{}` has no method `{n}`", self.ty_name(st)),
                        ));
                    };
                    if !self.methods[mi].is_static {
                        return Err(Diag::new(
                            pos,
                            format!("`{n}` is an instance method: call it on an object"),
                        ));
                    }
                    (mi, Recv::Static)
                } else {
                    (usize::MAX, Recv::Expr(obj))
                }
            }
            ExprKind::Name(n)
                if fx.find(n).is_none()
                    && !self.has_field(fx.class, n)
                    && self.property(fx.class, n).is_none() =>
            {
                return Err(Diag::new(pos, format!("unknown method `{n}`")));
            }
            // a local, field or property holding a delegate, or any expression
            _ => {
                let f = self.expr(fx, callee)?;
                (usize::MAX, Recv::Delegate(f))
            }
        };
        let (mi, recv_val) = match recv {
            Recv::Expr(obj) => {
                let ExprKind::Field(_, n) = &callee.kind else {
                    unreachable!()
                };
                let o = self.expr(fx, obj)?;
                if n == "GetHashCode"
                    && args.is_empty()
                    && (self.prim_name(o.ty).is_some() || matches!(o.ty, Ty::Array(_) | Ty::Param(..)))
                {
                    return self.hash_code(fx, o, pos);
                }
                if let Some(name) = self.prim_name(o.ty) {
                    return self.prim_call(fx, o, name, n, args, pos);
                }
                if n == "GetHashCode" && args.is_empty() && self.method_in(o.ty, n).is_none() {
                    return self.hash_code(fx, o, pos);
                }
                let Some(mi) = self.method_in(o.ty, n) else {
                    // a field / property holding a delegate
                    let Some(&c) = self.classes_of(o.ty).first() else {
                        return Err(Diag::new(
                            pos,
                            format!("`{}` has no methods", self.ty_name(o.ty)),
                        ));
                    };
                    if self.field_in(o.ty, n).is_none() && self.prop_in(o.ty, n).is_none() {
                        return Err(Diag::new(
                            pos,
                            format!("`{}` has no method `{n}`", self.classes[c].name),
                        ));
                    }
                    let f = self.field_read(fx, o, n, pos)?;
                    let inv = self.delegate_target(&f, pos)?;
                    if targs.is_some() {
                        return Err(Diag::new(pos, format!("`{n}` isn't a generic method")));
                    }
                    return self.finish_call(fx, inv, Some(f), args, false, pos);
                };
                if self.methods[mi].is_static {
                    return Err(Diag::new(
                        pos,
                        format!(
                            "`{n}` is static: call it as `{}.{n}`",
                            self.classes[self.methods[mi].class].name
                        ),
                    ));
                }
                (mi, Some(o))
            }
            Recv::This => {
                if fx.is_static {
                    return Err(Diag::new(
                        pos,
                        format!(
                            "instance method `{}` called from a static method",
                            self.methods[mi].name
                        ),
                    ));
                }
                (mi, Some(Val::fixed(self.this_ty(fx.class), fx.this_reg)))
            }
            Recv::Base => (mi, Some(Val::fixed(self.this_ty(fx.class), fx.this_reg))),
            Recv::Static => (mi, None),
            Recv::Delegate(f) => (self.delegate_target(&f, pos)?, Some(f)),
        };
        if self.methods[mi].private && self.methods[mi].class != fx.class {
            return Err(Diag::new(
                pos,
                format!("method `{}` is private", self.methods[mi].name),
            ));
        }
        if self.methods[mi].is_ctor {
            return Err(Diag::new(pos, "constructors are called with `new`"));
        }
        let mi = match targs {
            Some(_) if self.methods[mi].tparams.is_empty() => {
                return Err(Diag::new(
                    pos,
                    format!("`{}` isn't a generic method", self.methods[mi].name),
                ));
            }
            Some(t) => self.instantiate(mi, t, pos)?,
            None => mi,
        };
        self.finish_call(fx, mi, recv_val, args, matches!(recv, Recv::Base), pos)
    }

    /// `x.GetHashCode()` where `x`'s class has none: by its type (a type
    /// parameter's by its argument's shape).
    fn hash_code(&mut self, fx: &mut Fx, o: Val, pos: Pos) -> R<Val> {
        let (code, k) = match o.ty {
            Ty::Param(p, _) => (op::HASH_P, p),
            Ty::Int | Ty::Bool | Ty::Char | Ty::Byte => (op::HASH, op::hash::WORD),
            Ty::Float => (op::HASH, op::hash::FLOAT),
            Ty::Str => (op::HASH, op::hash::STR),
            Ty::Class(_) | Ty::Inst(_) | Ty::Array(_) => (op::HASH, op::hash::HANDLE),
            t => {
                return Err(Diag::new(
                    pos,
                    format!("a `{}` has no hash code", self.ty_name(t)),
                ));
            }
        };
        fx.release(o);
        let r = fx.temp(false, pos)?;
        fx.emit(&[code, r, o.reg, k]);
        Ok(Val::temp(Ty::Int, r))
    }

    /// Class `c` named alone (`C.M()`): not a generic one.
    fn no_args(&self, c: usize, pos: Pos) -> R<()> {
        let n = self.classes[c].tparams.len();
        if n > 0 {
            return Err(Diag::new(
                pos,
                format!(
                    "`{}` takes {n} type argument(s) (a static member of a generic class is reached from its own code only, for now)",
                    self.classes[c].name
                ),
            ));
        }
        Ok(())
    }

    /// The framework class holding a primitive type's methods.
    fn prim_name(&self, t: Ty) -> Option<&'static str> {
        prim_class_name(match t {
            Ty::Int => "int",
            Ty::Float => "float",
            Ty::Bool => "bool",
            Ty::Char => "char",
            Ty::Byte => "byte",
            Ty::Str => "string",
            _ => return None,
        })
    }

    /// `x.M(args)` on a primitive `x`: the static `M(x, args)` of its
    /// framework class (`s.Substring(1, 2)` = `String.Substring(s, 1, 2)`).
    fn prim_call(
        &mut self,
        fx: &mut Fx,
        o: Val,
        class: &str,
        n: &str,
        args: &[Expr],
        pos: Pos,
    ) -> R<Val> {
        let ty = o.ty;
        let mi = self
            .by_name
            .get(class)
            .and_then(|&c| self.lookup_method(c, n))
            .filter(|&m| self.methods[m].is_static && self.methods[m].params.first() == Some(&ty))
            .ok_or_else(|| Diag::new(pos, format!("`{}` has no method `{n}`", self.ty_name(ty))))?;
        let params = self.methods[mi].params.clone();
        let slots = self.arrange(mi, 1, args, pos)?;
        let vals = self.arg_vals(fx, Some(o), &given(&slots), &params[1..])?;
        self.call_with(fx, op::CALL, mi, &vals, pos)
    }

    /// Evaluate call arguments `args` as `params`, after the receiver
    /// `recv`, each where it lands (a local stays in its register), in order:
    /// a local read earlier is copied when a later argument may assign
    /// locals (`F(x, x++)`).
    fn arg_vals(
        &mut self,
        fx: &mut Fx,
        recv: Option<Val>,
        args: &[&Expr],
        params: &[Ty],
    ) -> R<Vec<Val>> {
        let mut vals: Vec<Val> = recv.into_iter().collect();
        for (a, &t) in args.iter().zip(params) {
            if writes_locals(a) {
                for v in vals.iter_mut() {
                    *v = fx.copy_to_temp(*v, a.pos)?;
                }
            }
            let v = self.expr_as(fx, a, t)?;
            vals.push(self.coerce(fx, v, t, a.pos)?);
        }
        Ok(vals)
    }

    /// Call `mi` (`dispatch`: `call` / `call.virt` / `call.iface`) with the
    /// argument values `vals` (released here); its result in a new temp.
    fn call_with(
        &mut self,
        fx: &mut Fx,
        dispatch: u8,
        mi: usize,
        vals: &[Val],
        pos: Pos,
    ) -> R<Val> {
        // the hidden arguments: the class's type arguments (a static
        // method of a generic class), the method's (a generic method)
        let (hc, hm) = self.hidden(mi);
        let mut extra = vec![];
        if hc {
            let m = &self.methods[mi];
            let t = match m.via {
                Some(i) => Ty::Inst(i),
                None => self.this_ty(m.class),
            };
            extra.push(self.type_val(fx, &[t], false, pos)?);
        }
        if hm {
            let Some((_, args)) = self.methods[mi].margs.clone() else {
                unreachable!("generic method `{}` called without its type arguments", self.methods[mi].name);
            };
            extra.push(self.type_val(fx, &args, true, pos)?);
        }
        let regs: Vec<u8> = vals.iter().chain(&extra).map(|v| v.reg).collect();
        for &v in extra.iter().rev().chain(vals.iter().rev()) {
            fx.release(v);
        }
        let mop = self.method_local(mi)?;
        fx.emit_call(dispatch, mop, &regs);
        let ret = self.methods[mi].ret;
        if ret == Ty::Void {
            return Ok(Val {
                ty: Ty::Void,
                reg: 0,
                temp: false,
            });
        }
        let r = fx.temp(ret.rk(), pos)?;
        fx.call_dst(r);
        Ok(Val::temp(ret, r))
    }

    /// `Invoke` of a delegate value.
    fn delegate_target(&mut self, f: &Val, pos: Pos) -> R<usize> {
        match f.ty {
            t if self.delegate_of(t).is_some() => {
                let inv = self.invoke_of(self.delegate_of(t).unwrap());
                Ok(self.through(inv, t))
            }
            t => Err(Diag::new(
                pos,
                format!("a `{}` can't be called", self.ty_name(t)),
            )),
        }
    }

    /// Evaluate the arguments and call `mi` (`direct`: no dispatch).
    fn finish_call(
        &mut self,
        fx: &mut Fx,
        mi: usize,
        recv_val: Option<Val>,
        args: &[Expr],
        direct: bool,
        pos: Pos,
    ) -> R<Val> {
        if !self.methods[mi].tparams.is_empty() {
            return self.inferred_call(fx, mi, recv_val, args, direct, pos);
        }
        let dispatch = if direct {
            op::CALL
        } else {
            self.dispatch_op(mi)
        };
        let slots = self.arrange(mi, 0, args, pos)?;
        let params = self.methods[mi].params.clone();
        let vals = self.arg_vals(fx, recv_val, &given(&slots), &params)?;
        self.call_with(fx, dispatch, mi, &vals, pos)
    }

    /// A call of generic method `mi` with no type arguments written: they
    /// are inferred from the arguments, in order, the lambdas last (their
    /// parameters' types from what the others fixed; an expression
    /// lambda's result its body's).
    fn inferred_call(
        &mut self,
        fx: &mut Fx,
        mi: usize,
        recv_val: Option<Val>,
        args: &[Expr],
        direct: bool,
        pos: Pos,
    ) -> R<Val> {
        let slots = self.arrange(mi, 0, args, pos)?;
        let given = given(&slots);
        let params = self.methods[mi].params.clone();
        let name = self.methods[mi].name.clone();
        let mut bind: Vec<Option<Ty>> = vec![None; self.methods[mi].tparams.len()];
        let mut vals: Vec<Option<Val>> = recv_val.into_iter().map(Some).collect();
        let off = vals.len();
        let mut later = vec![];
        for (k, a) in given.iter().enumerate() {
            if writes_locals(a) {
                for v in vals.iter_mut().flatten() {
                    *v = fx.copy_to_temp(*v, a.pos)?;
                }
            }
            let open = self.open_m(mi, params[k], &bind);
            if matches!(a.kind, ExprKind::Lambda(_)) && self.mentions_open(open) {
                vals.push(None);
                later.push(k);
                continue;
            }
            let v = if self.mentions_open(open) {
                self.expr(fx, a)?
            } else {
                let v = self.expr_as(fx, a, open)?;
                self.coerce(fx, v, open, a.pos)?
            };
            self.unify(params[k], v.ty, &mut bind, &name, a.pos)?;
            vals.push(Some(v));
        }
        for k in later {
            let ExprKind::Lambda(l) = &given[k].kind else {
                unreachable!()
            };
            let open = self.open_m(mi, params[k], &bind);
            let Some(d) = self.delegate_of(open) else {
                return Err(Diag::new(
                    given[k].pos,
                    format!("a lambda for a `{}`", self.ty_name(open)),
                ));
            };
            let v = self.lambda(fx, l, open, d, given[k].pos)?;
            self.unify(params[k], v.ty, &mut bind, &name, given[k].pos)?;
            vals[off + k] = Some(v);
        }
        let mut targs = Vec::with_capacity(bind.len());
        for (j, b) in bind.iter().enumerate() {
            match b {
                Some(t) => targs.push(*t),
                None => {
                    return Err(Diag::new(
                        pos,
                        format!(
                            "`{name}`'s `{}` can't be told from the arguments: write it (`{name}<...>(...)`)",
                            self.methods[mi].tparams[j].name
                        ),
                    ));
                }
            }
        }
        let m2 = self.instantiate(mi, targs, pos)?;
        let ptys = self.methods[m2].params.clone();
        let mut out = Vec::with_capacity(vals.len());
        for (i, v) in vals.into_iter().enumerate() {
            let v = v.unwrap();
            out.push(if i < off {
                v
            } else {
                let want = ptys[i - off];
                let p = given[i - off].pos;
                let v = self.coerce(fx, v, want, p)?;
                self.in_kind(fx, v, want, p)?
            });
        }
        let dispatch = if direct {
            op::CALL
        } else {
            self.dispatch_op(m2)
        };
        self.call_with(fx, dispatch, m2, &out, pos)
    }

    fn binary(&mut self, fx: &mut Fx, o: BinOp, a: &Expr, b: &Expr, pos: Pos) -> R<Val> {
        if matches!(o, BinOp::AndAnd | BinOp::OrOr) {
            let r = fx.temp(false, pos)?;
            let end = fx.label();
            let ta = self.expr_to(fx, a, r)?;
            self.expect_ty(ta, Ty::Bool, a.pos)?;
            fx.jump(
                if o == BinOp::AndAnd { op::JZ } else { op::JNZ },
                Some(r),
                end,
            );
            let tb = self.expr_to(fx, b, r)?;
            self.expect_ty(tb, Ty::Bool, b.pos)?;
            fx.bind(end);
            return Ok(Val::temp(Ty::Bool, r));
        }
        if o == BinOp::Add && matches!(a.kind, ExprKind::Binary(BinOp::Add, ..)) {
            // `x + y + z ...` (left-nested): one `concat` for its string part
            let mut ops = vec![b];
            let mut left = a;
            while let ExprKind::Binary(BinOp::Add, l, r) = &left.kind {
                ops.push(r);
                left = l;
            }
            ops.push(left);
            ops.reverse();
            return self.add_chain(fx, &ops, pos);
        }
        let va = self.expr(fx, a)?;
        let va = fx.stabilize(va, b, pos)?;
        let vb = self.expr(fx, b)?;
        self.operate(fx, o, va, vb, (a.pos, b.pos), pos)
    }

    /// `ops[0] + ops[1] + ...` left to right, as C# groups it: numbers add
    /// until a string comes in (`1 + 2 + "x"` is "3x"), from there every
    /// operand is a part of one `concat` (`"x" + 1 + 2` is "x12").
    fn add_chain(&mut self, fx: &mut Fx, ops: &[&Expr], pos: Pos) -> R<Val> {
        let mut acc = (self.expr(fx, ops[0])?, ops[0].pos);
        let mut parts: Option<Vec<(Val, Pos)>> = None;
        for e in &ops[1..] {
            // values read so far stay as they were (`s + (s = "y")`)
            match &mut parts {
                Some(ps) => {
                    for (v, _) in ps.iter_mut() {
                        *v = fx.stabilize(*v, e, pos)?;
                    }
                }
                None => acc.0 = fx.stabilize(acc.0, e, pos)?,
            }
            let v = self.expr(fx, e)?;
            match &mut parts {
                // a long chain joins every 32 parts (its registers held
                // until then)
                Some(ps) if ps.len() == 32 => {
                    let head = self.concat(fx, ps, pos)?;
                    *ps = vec![(head, pos), (v, e.pos)];
                }
                Some(ps) => ps.push((v, e.pos)),
                None if acc.0.ty == Ty::Str || v.ty == Ty::Str => {
                    parts = Some(vec![acc, (v, e.pos)]);
                }
                None => acc.0 = self.operate(fx, BinOp::Add, acc.0, v, (acc.1, e.pos), pos)?,
            }
        }
        match parts {
            Some(ps) => self.concat(fx, &ps, pos),
            None => Ok(acc.0),
        }
    }

    /// `$"..."`: the texts of its parts in one `concat` (32 parts at a
    /// time), an object's its `ToString()` (null: "").
    fn interp(&mut self, fx: &mut Fx, parts: &[Expr], pos: Pos) -> R<Val> {
        match parts {
            [] => {
                let e = Expr {
                    kind: ExprKind::Str(String::new()),
                    pos,
                };
                return self.expr(fx, &e);
            }
            [e] if matches!(e.kind, ExprKind::Str(_)) => return self.expr(fx, e),
            _ => {}
        }
        let mut ps: Vec<(Val, Pos)> = Vec::with_capacity(parts.len());
        for e in parts {
            // values read so far stay as they were (`$"{i}{i++}"`)
            for (v, _) in ps.iter_mut() {
                *v = fx.stabilize(*v, e, pos)?;
            }
            let v = self.expr(fx, e)?;
            let v = self.text_of(fx, v, e.pos)?;
            if ps.len() == 32 {
                let head = self.concat(fx, &ps, pos)?;
                ps = vec![(head, pos)];
            }
            ps.push((v, e.pos));
        }
        self.concat(fx, &ps, pos)
    }

    /// An object's text for a hole: its `ToString()`, "" for null; other
    /// values as they are (`concat` takes them).
    fn text_of(&mut self, fx: &mut Fx, v: Val, pos: Pos) -> R<Val> {
        let Ty::Class(c) = v.ty else {
            return Ok(v);
        };
        if self.classes[c].is_delegate {
            return Ok(v);
        }
        let Some(mi) = self.lookup_method(c, "ToString").filter(|&m| {
            let m = &self.methods[m];
            !m.is_static && m.params.is_empty() && m.ret == Ty::Str
        }) else {
            return Err(Diag::new(
                pos,
                format!(
                    "`{}` has no `string ToString()` to put in a string",
                    self.ty_name(v.ty)
                ),
            ));
        };
        let i = self.intern("");
        let i = u16::try_from(i).map_err(|_| Diag::new(pos, "too many strings in the module"))?;
        let r = fx.temp(true, pos)?;
        fx.emit_rc(op::SCONST, r, i);
        let end = fx.label();
        fx.jump(op::JZ, Some(v.reg), end);
        let t = self.invoke(fx, mi, Some(v.reg), &[], false, pos)?;
        fx.mov(r, t.reg);
        fx.release(t);
        fx.bind(end);
        fx.release(v);
        Ok(Val::temp(Ty::Str, r))
    }

    /// The texts of `parts` (strings, null as "", numbers, chars, bools)
    /// joined in one new string (at most 255).
    fn concat(&mut self, fx: &mut Fx, parts: &[(Val, Pos)], pos: Pos) -> R<Val> {
        let mut list: Vec<(u8, Val)> = Vec::with_capacity(parts.len());
        for &(v, p) in parts {
            let k = match v.ty {
                Ty::Str | Ty::Null => op::cat::STR,
                Ty::Int | Ty::Byte => op::cat::INT,
                Ty::Char => op::cat::CHAR,
                Ty::Bool => op::cat::BOOL,
                Ty::Float => op::cat::FLOAT,
                Ty::Void => return Err(Diag::new(p, "this has no value (`void`)")),
                t => {
                    return Err(Diag::new(
                        p,
                        format!("can't add a `{}` to a string", self.ty_name(t)),
                    ));
                }
            };
            list.push((k, v));
        }
        // `add_chain` passes at most 33 parts (an instruction takes 255)
        let mut code = vec![op::CONCAT, 0, list.len() as u8];
        for &(k, v) in &list {
            code.extend_from_slice(&[k, v.reg]);
        }
        for &(_, v) in list.iter().rev() {
            fx.release(v);
        }
        let r = fx.temp(true, pos)?;
        code[1] = r;
        fx.emit(&code);
        Ok(Val::temp(Ty::Str, r))
    }

    /// `va o vb` for the operators that evaluate both operands: string
    /// concatenation and equality, float arithmetic (an int operand widens),
    /// int arithmetic, identity comparison of objects.
    fn operate(
        &mut self,
        fx: &mut Fx,
        o: BinOp,
        va: Val,
        vb: Val,
        at: (Pos, Pos),
        pos: Pos,
    ) -> R<Val> {
        for (v, p) in [(va, at.0), (vb, at.1)] {
            if v.ty == Ty::Void {
                return Err(Diag::new(p, "this has no value (`void`)"));
            }
        }
        let mismatch = |g: &Gen| {
            Diag::new(
                pos,
                format!(
                    "can't apply `{}` to `{}` and `{}`",
                    op_text(o),
                    g.ty_name(va.ty),
                    g.ty_name(vb.ty)
                ),
            )
        };
        let strs = va.ty == Ty::Str || vb.ty == Ty::Str;
        if o == BinOp::Add && strs {
            return self.concat(fx, &[(va, at.0), (vb, at.1)], pos);
        }
        // chars compute and compare as ints
        let as_int = |v: Val| {
            if matches!(v.ty, Ty::Char | Ty::Byte) {
                Val { ty: Ty::Int, ..v }
            } else {
                v
            }
        };
        let (va, vb) = (as_int(va), as_int(vb));
        let eq = matches!(o, BinOp::Eq | BinOp::Ne);
        if eq && strs {
            if !matches!((va.ty, vb.ty), (Ty::Str | Ty::Null, Ty::Str | Ty::Null)) {
                return Err(mismatch(self));
            }
            fx.release(vb);
            fx.release(va);
            let r = fx.temp(false, pos)?;
            fx.emit(&[op::SEQ, r, va.reg, vb.reg]);
            if o == BinOp::Ne {
                fx.emit(&[op::NOT, r, r]);
            }
            return Ok(Val::temp(Ty::Bool, r));
        }
        if va.ty == Ty::Float || vb.ty == Ty::Float {
            if !(va.ty.is_num() && vb.ty.is_num()) {
                return Err(mismatch(self));
            }
            let (code, ty) = match o {
                BinOp::Add => (op::FADD, Ty::Float),
                BinOp::Sub => (op::FSUB, Ty::Float),
                BinOp::Mul => (op::FMUL, Ty::Float),
                BinOp::Div => (op::FDIV, Ty::Float),
                BinOp::Rem => (op::FREM, Ty::Float),
                BinOp::Eq => (op::FEQ, Ty::Bool),
                BinOp::Ne => (op::FNE, Ty::Bool),
                BinOp::Lt => (op::FLT, Ty::Bool),
                BinOp::Le => (op::FLE, Ty::Bool),
                BinOp::Gt => (op::FGT, Ty::Bool),
                BinOp::Ge => (op::FGE, Ty::Bool),
                _ => return Err(mismatch(self)),
            };
            let fa = self.coerce(fx, va, Ty::Float, at.0)?;
            let fb = self.coerce(fx, vb, Ty::Float, at.1)?;
            fx.release(fb);
            fx.release(fa);
            let r = fx.temp(false, pos)?;
            fx.emit(&[code, r, fa.reg, fb.reg]);
            return Ok(Val::temp(ty, r));
        }
        if eq
            && let (Ty::Param(p, _), Ty::Param(q, _)) = (va.ty, vb.ty)
        {
            if p != q {
                return Err(mismatch(self));
            }
            // as `==` is for the argument's type: the loader's choice by
            // its shape (from `b`'s register)
            fx.release(vb);
            fx.release(va);
            let r = fx.temp(false, pos)?;
            fx.emit(&[op::EQ_P, r, va.reg, vb.reg]);
            if o == BinOp::Ne {
                fx.emit(&[op::NOT, r, r]);
            }
            return Ok(Val::temp(Ty::Bool, r));
        }
        let (code, ty) = if eq {
            let ok = (va.ty == vb.ty && !matches!(va.ty, Ty::Void | Ty::Param(..)))
                || (va.ty.is_ref()
                    && vb.ty.is_ref()
                    && (self.assignable(va.ty, vb.ty) || self.assignable(vb.ty, va.ty)));
            if !ok {
                return Err(mismatch(self));
            }
            (if o == BinOp::Eq { op::EQ } else { op::NE }, Ty::Bool)
        } else {
            if va.ty != Ty::Int || vb.ty != Ty::Int {
                return Err(mismatch(self));
            }
            arith(o)
        };
        // `b` a constant just loaded: the immediate form instead
        let fused = if vb.temp {
            fx.last_const(vb.reg).and_then(|k| imm_form(code, k))
        } else {
            None
        };
        if fused.is_some() {
            fx.drop_last();
        }
        fx.release(vb);
        fx.release(va);
        let r = fx.temp(false, pos)?;
        match fused {
            Some((io, k)) => fx.emit_rrk(io, r, va.reg, k),
            None => fx.emit(&[code, r, va.reg, vb.reg]),
        }
        Ok(Val::temp(ty, r))
    }

    /// Where an assignment / `++` writes. `next` is evaluated after the
    /// target's parts (the assigned value).
    fn place(&mut self, fx: &mut Fx, target: &Expr, next: Option<&Expr>) -> R<Place> {
        match &target.kind {
            ExprKind::Name(n) if fx.find(n).is_some() => {
                if !fx.assigning {
                    fx.note_use(n);
                }
                let l = fx.find(n).unwrap();
                Ok(match l.field {
                    // captured: a field of its environment
                    Some(slot) => Place::Field {
                        obj: Val::fixed(Ty::Null, l.reg),
                        ty: l.ty,
                        slot,
                    },
                    None => Place::Local(l),
                })
            }
            ExprKind::Name(n) => {
                if self.const_owner(fx.class, n).is_some() {
                    return Err(Diag::new(
                        target.pos,
                        format!("`{n}` is a const: it can't be assigned"),
                    ));
                }
                if self.has_field(fx.class, n) {
                    let (ty, slot) = self.this_field(fx, n, target.pos)?;
                    let obj = Val::fixed(self.this_ty(fx.class), fx.this_reg);
                    return Ok(Place::Field { obj, ty, slot });
                }
                let this = self.this_ty(fx.class);
                let Some((get, set, ty)) = self.prop_in(this, n) else {
                    return Err(Diag::new(target.pos, format!("unknown name `{n}`")));
                };
                let is_static = self.methods[get.or(set).unwrap()].is_static;
                if !is_static && fx.is_static {
                    return Err(Diag::new(
                        target.pos,
                        format!("property `{n}` used in a static method"),
                    ));
                }
                let recv = (!is_static).then_some(Val::fixed(self.this_ty(fx.class), fx.this_reg));
                Ok(Place::Prop {
                    recv,
                    idx: None,
                    get,
                    set,
                    ty,
                    direct: false,
                })
            }
            ExprKind::Field(obj, n) if matches!(obj.kind, ExprKind::Base) => {
                let base = self.classes[fx.class].base.filter(|_| !fx.is_static);
                let this = self.this_ty(fx.class);
                let prop = base.and_then(|b| self.property(b, n)).map(|(g, s, _)| {
                    let g = g.map(|m| self.through(m, this));
                    let s = s.map(|m| self.through(m, this));
                    let t = match (g, s) {
                        (Some(g), _) => self.methods[g].ret,
                        (None, s) => self.methods[s.unwrap()].params[0],
                    };
                    (g, s, t)
                });
                let Some((get, set, ty)) =
                    prop.filter(|p| !self.methods[p.0.or(p.1).unwrap()].is_static)
                else {
                    return Err(Diag::new(
                        target.pos,
                        format!("no base class instance property `{n}`"),
                    ));
                };
                if [get, set]
                    .iter()
                    .flatten()
                    .any(|&m| self.methods[m].is_abstract)
                {
                    return Err(Diag::new(target.pos, format!("`base.{n}` is abstract")));
                }
                let recv = Some(Val::fixed(self.this_ty(fx.class), fx.this_reg));
                Ok(Place::Prop {
                    recv,
                    idx: None,
                    get,
                    set,
                    ty,
                    direct: true,
                })
            }
            ExprKind::Field(obj, n) => {
                if let Some(st) = self.static_ty(fx, obj)? {
                    let c = self.class_args(st).unwrap().0;
                    if self.const_owner(c, n).is_some() {
                        return Err(Diag::new(
                            target.pos,
                            format!("`{n}` is a const: it can't be assigned"),
                        ));
                    }
                    let prop = self
                        .prop_in(st, n)
                        .filter(|p| self.methods[p.0.or(p.1).unwrap()].is_static);
                    let Some((get, set, ty)) = prop else {
                        return Err(Diag::new(
                            target.pos,
                            format!(
                                "`{}.{n}`: classes have no static fields",
                                self.classes[c].name
                            ),
                        ));
                    };
                    return Ok(Place::Prop {
                        recv: None,
                        get,
                        set,
                        ty,
                        direct: false,
                        idx: None,
                    });
                }
                let o = self.expr(fx, obj)?;
                let o = match next {
                    Some(nx) => fx.stabilize(o, nx, target.pos)?,
                    None => o,
                };
                self.member_of(fx, o, n, target.pos)
            }
            ExprKind::Index(a, i) => {
                let arr = self.expr(fx, a)?;
                if !self.classes_of(arr.ty).is_empty() {
                    return self.indexer_place(fx, arr, i, next, target.pos);
                }
                let Some(ty) = self.elem_of(arr.ty) else {
                    let what = if arr.ty == Ty::Str {
                        "strings are immutable".to_string()
                    } else {
                        format!("`{}` can't be indexed", self.ty_name(arr.ty))
                    };
                    return Err(Diag::new(target.pos, what));
                };
                let arr = fx.stabilize(arr, i, target.pos)?;
                let arr = match next {
                    Some(n) => fx.stabilize(arr, n, target.pos)?,
                    None => arr,
                };
                let idx = self.expr(fx, i)?;
                self.expect_ty(idx.ty, Ty::Int, i.pos)?;
                let idx = match next {
                    Some(n) => fx.stabilize(idx, n, target.pos)?,
                    None => idx,
                };
                Ok(Place::Index { arr, idx, ty })
            }
            _ => Err(Diag::new(target.pos, "can't assign to this")),
        }
    }

    /// `o.name` for an evaluated `o`: `Length`, a field, a property.
    fn field_read(&mut self, fx: &mut Fx, o: Val, name: &str, pos: Pos) -> R<Val> {
        if name == "Length" && matches!(o.ty, Ty::Array(_) | Ty::Str) {
            fx.release(o);
            let r = fx.temp(false, pos)?;
            let code = if o.ty == Ty::Str { op::SLEN } else { op::ALEN };
            fx.emit(&[code, r, o.reg]);
            return Ok(Val::temp(Ty::Int, r));
        }
        let p = self.member_of(fx, o, name, pos)?;
        self.read(fx, p, pos)
    }

    /// `e` as a value of type `want`: a lambda or a method group becomes a
    /// delegate object, an int widens to a float.
    fn expr_as(&mut self, fx: &mut Fx, e: &Expr, want: Ty) -> R<Val> {
        if let Some(d) = self.delegate_of(want) {
            match &e.kind {
                ExprKind::Lambda(l) => return self.lambda(fx, l, want, d, e.pos),
                ExprKind::Name(n)
                    if fx.find(n).is_none()
                        && !self.has_field(fx.class, n)
                        && self.property(fx.class, n).is_none() =>
                {
                    if let Some(m) = self.lookup_method(fx.class, n) {
                        let target = if self.methods[m].is_static {
                            None
                        } else if fx.is_static {
                            return Err(Diag::new(
                                e.pos,
                                format!("instance method `{n}` used in a static method"),
                            ));
                        } else {
                            Some(Val::fixed(self.this_ty(fx.class), fx.this_reg))
                        };
                        let recv = self.this_ty(fx.class);
                        return self.method_group(fx, want, m, Some(recv), target, e.pos);
                    }
                }
                ExprKind::Field(obj, n) if !matches!(obj.kind, ExprKind::Base) => {
                    if let Some(c) = self.static_class(fx, obj)? {
                        if let Some(m) = self
                            .lookup_method(c, n)
                            .filter(|&m| self.methods[m].is_static)
                        {
                            self.no_args(c, e.pos)?;
                            return self.method_group(fx, want, m, None, None, e.pos);
                        }
                    } else {
                        let o = self.expr(fx, obj)?;
                        let oc = match o.ty {
                            Ty::Class(_) | Ty::Inst(_) | Ty::Param(..) => self.classes_of(o.ty).first().copied(),
                            _ => None,
                        };
                        if let Some(c) = oc
                            && !self.has_field(c, n)
                            && self.property(c, n).is_none()
                            && let Some(m) = self.lookup_method(c, n)
                        {
                            if self.methods[m].is_static {
                                return Err(Diag::new(
                                    e.pos,
                                    format!("`{n}` is static: use `{}.{n}`", self.classes[c].name),
                                ));
                            }
                            return self.method_group(fx, want, m, Some(o.ty), Some(o), e.pos);
                        }
                        let v = self.field_read(fx, o, n, e.pos)?;
                        return self.coerce(fx, v, want, e.pos);
                    }
                }
                _ => {}
            }
        }
        // as C#, an int constant that fits is a byte
        if want == Ty::Byte
            && let ExprKind::Int(k) = e.kind
            && (0..=255).contains(&k)
        {
            let r = fx.temp(false, e.pos)?;
            fx.emit_ri(op::CONST, r, k as i32);
            return Ok(Val::temp(Ty::Byte, r));
        }
        // so is an int const that does
        if want == Ty::Byte
            && let Some((o, n)) = self.const_ref(fx, e)?
            && let (Ty::Int, Lit::Int(k)) = self.const_value(o, &n, e.pos)?
            && (0..=255).contains(&k)
        {
            self.const_access(fx.class, o, &n, e.pos)?;
            return self.const_load(fx, Ty::Byte, &Lit::Int(k), e.pos);
        }
        let v = self.expr(fx, e)?;
        self.coerce(fx, v, want, e.pos)
    }

    /// `Invoke` of delegate class `d`.
    fn invoke_of(&self, d: usize) -> usize {
        self.lookup_method(d, "Invoke")
            .expect("a delegate has Invoke")
    }

    /// A lambda as a delegate `d`: a class deriving from `d` whose `Invoke`
    /// is the body, holding `this` and the environments in scope.
    fn lambda(&mut self, fx: &mut Fx, lam: &Lambda, dt: Ty, d: usize, pos: Pos) -> R<Val> {
        let inv = self.invoke_of(d);
        let inv = self.through(inv, dt);
        let (pt, rt) = (self.methods[inv].params.clone(), self.methods[inv].ret);
        if pt.iter().any(|&t| self.mentions_open(t)) {
            return Err(Diag::new(
                pos,
                "the lambda's parameters' types can't be told here: write the type arguments",
            ));
        }
        // a generic method's call infers it from an expression body
        let infer = self.mentions_open(rt);
        if infer && lam.is_async {
            return Err(Diag::new(
                pos,
                "an `async` lambda's result type can't be told here: write the type arguments",
            ));
        }
        if infer && !matches!(lam.body, LambdaBody::Expr(_)) {
            return Err(Diag::new(
                pos,
                "the lambda's result type can't be told from a block: write the type arguments",
            ));
        }
        if lam.params.len() != pt.len() {
            return Err(Diag::new(
                pos,
                format!(
                    "`{}` takes {} parameter(s), the lambda {}",
                    self.ty_name(dt),
                    pt.len(),
                    lam.params.len()
                ),
            ));
        }
        for (p, &t) in lam.params.iter().zip(&pt) {
            if let Some(ty) = &p.ty
                && self.resolve(ty, p.pos)? != t
            {
                return Err(Diag::new(
                    p.pos,
                    format!("parameter `{}` is a `{}` here", p.name, self.ty_name(t)),
                ));
            }
        }
        let lc = self.synthetic_class("lambda", fx.class, Some(d));
        if !fx.is_static {
            let this = self.this_ty(fx.class);
            self.add_field(lc, "this", this);
        }
        let envs: Vec<(u8, usize)> = fx.scopes.iter().filter_map(|s| s.env).collect();
        for (k, &(_, ec)) in envs.iter().enumerate() {
            let t = self.lift(self.synth_ty(ec));
            self.add_field(lc, &format!("env{k}"), t);
        }
        let (lpt, lrt): (Vec<Ty>, Ty) = (pt.iter().map(|&t| self.lift(t)).collect(), self.lift(rt));
        let mi = self.synthetic_invoke(lc, &lpt, lrt, pos);
        let def = self.lambda_method(fx, lc, mi, lam, infer, pos)?;
        self.pending.insert(mi, def);
        // the delegate type, its result now known
        let dt = if infer {
            let got = self.unlift(self.methods[mi].ret);
            let mut bind = vec![None; PARAM_METHOD as usize];
            self.unify(rt, got, &mut bind, "the lambda", pos)?;
            let t = self.subst_m(dt, &bind);
            if self.mentions_open(t) {
                return Err(Diag::new(pos, "the lambda's result type can't be told: write the type arguments"));
            }
            t
        } else {
            dt
        };
        let base = self.lift(dt);
        self.set_base(lc, base);
        // the object
        let r = fx.temp(true, pos)?;
        let t = self.synth_ty(lc);
        self.emit_new(fx, r, t, pos)?;
        if !fx.is_static {
            let f = self.synth_field(lc, "this")?;
            fx.emit_rrf(op::PUTF, fx.this_reg, r, f);
        }
        for (k, &(reg, _)) in envs.iter().enumerate() {
            let f = self.synth_field(lc, &format!("env{k}"))?;
            fx.emit_rrf(op::PUTF, reg, r, f);
        }
        Ok(Val::temp(dt, r))
    }

    /// A delegate type's class.
    fn delegate_of(&self, t: Ty) -> Option<usize> {
        let (c, _) = self.class_args(t)?;
        self.classes[c].is_delegate.then_some(c)
    }

    /// Synthetic class `lc` derives from delegate type `dt` (an
    /// instantiation: its arguments too).
    fn set_base(&mut self, lc: usize, dt: Ty) {
        if matches!(dt, Ty::Inst(_)) {
            self.classes[lc].base_ty = Some(dt);
        }
    }

    /// The `Invoke` override of a synthetic delegate class.
    fn synthetic_invoke(&mut self, lc: usize, pt: &[Ty], rt: Ty, pos: Pos) -> usize {
        self.synthetic_method(lc, "Invoke", pt, rt, pos)
    }

    /// A virtual instance method of a synthetic class (an override).
    fn synthetic_method(&mut self, lc: usize, name: &str, pt: &[Ty], rt: Ty, pos: Pos) -> usize {
        let mi = self.methods.len();
        self.methods.push(MethodInfo {
            class: lc,
            name: name.into(),
            params: pt.to_vec(),
            names: vec![],
            defaults: vec![],
            ret: rt,
            is_static: false,
            is_extern: false,
            is_ctor: false,
            private: false,
            is_virtual: true,
            is_abstract: false,
            pos,
            own: Some(self.own_methods.len() as u32),
            via: None,
            tparams: vec![],
            margs: None,
        });
        self.own_methods.push(mi);
        self.classes[lc].methods.insert(name.into(), mi);
        mi
    }

    /// The code of a lambda: its `this` and the captured environments come
    /// from the lambda object's fields, its parameters from `Invoke`'s.
    fn lambda_method(
        &mut self,
        outer: &Fx,
        lc: usize,
        mi: usize,
        lam: &Lambda,
        infer: bool,
        pos: Pos,
    ) -> R<MethodDef> {
        // the outer code's types as the lambda's class sees them
        let lifted: Vec<Vec<(String, Ty)>> = outer
            .scopes
            .iter()
            .filter(|f| f.env.is_some())
            .map(|f| {
                f.locals
                    .iter()
                    .filter(|(_, l)| l.field.is_some())
                    .map(|(n, l)| (n.clone(), self.lift(l.ty)))
                    .collect()
            })
            .collect();
        let saved = self.enter_synth(lc);
        let in_method = self.in_method.replace(mi);
        let r = self.lambda_code(outer, lc, mi, lam, infer, lifted, pos);
        self.in_method = in_method;
        self.leave_synth(saved);
        r
    }

    /// `lambda_method`'s code, the lambda class's type parameters in
    /// scope.
    #[allow(clippy::too_many_arguments)]
    fn lambda_code(
        &mut self,
        outer: &Fx,
        lc: usize,
        mi: usize,
        lam: &Lambda,
        infer: bool,
        lifted: Vec<Vec<(String, Ty)>>,
        pos: Pos,
    ) -> R<MethodDef> {
        let (pt, rt) = (self.methods[mi].params.clone(), self.methods[mi].ret);
        let mut fx = Fx::new(outer.class, outer.is_static, rt);
        fx.mark(pos);
        fx.alloc(true, pos)?; // r0: the lambda object
        fx.ctx_obj = Some((0, lc));
        let regs: Vec<u8> = pt
            .iter()
            .map(|t| fx.alloc(t.rk(), pos))
            .collect::<R<_>>()?;
        if !outer.is_static {
            let r = fx.alloc(true, pos)?;
            let f = self.synth_field(lc, "this")?;
            fx.emit_rrf(op::GETF, r, 0, f);
            fx.this_reg = r;
        }
        let mut k = 0;
        for frame in &outer.scopes {
            let Some((_, ec)) = frame.env else { continue };
            let r = fx.alloc(true, pos)?;
            let f = self.synth_field(lc, &format!("env{k}"))?;
            fx.emit_rrf(op::GETF, r, 0, f);
            let mut locals = vec![];
            for (n, ty) in &lifted[k] {
                let slot = self.synth_field(ec, n)?;
                locals.push((
                    n.clone(),
                    Local {
                        reg: r,
                        ty: *ty,
                        field: Some(slot),
                    },
                ));
            }
            k += 1;
            fx.scopes.push(ScopeFrame {
                locals,
                env: Some((r, ec)),
                watched: vec![],
            });
        }
        // own parameters (a new frame: an inner lambda may capture them)
        fx.push_scope();
        for (p, (&t, r)) in lam.params.iter().zip(pt.iter().zip(regs)) {
            if fx.find(&p.name).is_some() || outer.find(&p.name).is_some() {
                return Err(Diag::new(
                    p.pos,
                    format!("`{}` is already declared here", p.name),
                ));
            }
            self.bind_local(&mut fx, &p.name, t, r, p.pos)?;
        }
        if lam.is_async {
            self.async_begin(&mut fx, rt, pos)?;
            let falls_off = match &lam.body {
                LambdaBody::Expr(e) => match fx.async_.unwrap() {
                    Async { value: Ty::Void, .. } => {
                        let v = self.discarded(&mut fx, e)?;
                        fx.release(v);
                        true
                    }
                    Async { value, task, .. } => {
                        let (t, tty) = task.expect("a Task<T>");
                        let v = self.expr_as(&mut fx, e, value)?;
                        self.task_call(&mut fx, t, tty, "SetResult", &[v.reg], pos)?;
                        fx.emit(&[op::RET, t]);
                        fx.release(v);
                        false
                    }
                },
                LambdaBody::Block(b) => {
                    self.block(&mut fx, b)?;
                    !always_returns(b)
                }
            };
            self.async_end(&mut fx, falls_off, pos)?;
            let def_base = self.method_header(mi);
            return self.finish(fx, def_base);
        }
        match &lam.body {
            LambdaBody::Expr(e) if infer => {
                let v = self.expr(&mut fx, e)?;
                if matches!(v.ty, Ty::Void | Ty::Null) {
                    return Err(Diag::new(
                        e.pos,
                        "the lambda's result type can't be told: write the type arguments",
                    ));
                }
                self.methods[mi].ret = v.ty;
                fx.ret = v.ty;
                fx.emit(&[op::RET, v.reg]);
            }
            LambdaBody::Expr(e) if rt == Ty::Void => {
                let v = self.discarded(&mut fx, e)?;
                fx.release(v);
                fx.emit(&[op::RET_VOID]);
            }
            LambdaBody::Expr(e) => {
                let v = self.expr_as(&mut fx, e, rt)?;
                fx.emit(&[op::RET, v.reg]);
            }
            LambdaBody::Block(b) => {
                self.block(&mut fx, b)?;
                self.body_tail(&mut fx, b, rt, pos)?;
            }
        }
        let def_base = self.method_header(mi);
        self.finish(fx, def_base)
    }

    /// Method `raw` (as declared; `recv`: the type it is a member of, for
    /// a generic class's) as a delegate `dt` (`obj.M`, `M`, `Class.M`): a
    /// class deriving from it whose `Invoke` calls the method on the
    /// stored target. A generic method's type arguments are the
    /// delegate's.
    fn method_group(
        &mut self,
        fx: &mut Fx,
        dt: Ty,
        raw: usize,
        recv: Option<Ty>,
        target: Option<Val>,
        pos: Pos,
    ) -> R<Val> {
        let d = self.delegate_of(dt).unwrap();
        let inv = self.invoke_of(d);
        let inv = self.through(inv, dt);
        let (pt, rt) = (self.methods[inv].params.clone(), self.methods[inv].ret);
        let mut m = recv.map_or(raw, |t| self.through(raw, t));
        let mut targs = None;
        if !self.methods[m].tparams.is_empty() {
            let name = self.methods[m].name.clone();
            let mut bind = vec![None; self.methods[m].tparams.len()];
            if self.methods[m].params.len() == pt.len() {
                for (&p, &a) in self.methods[m].params.clone().iter().zip(&pt) {
                    self.unify(p, a, &mut bind, &name, pos)?;
                }
                let r = self.methods[m].ret;
                self.unify(r, rt, &mut bind, &name, pos)?;
            }
            let Some(args) = bind.into_iter().collect::<Option<Vec<Ty>>>() else {
                return Err(Diag::new(
                    pos,
                    format!("`{name}`'s type arguments can't be told from the delegate `{}`", self.ty_name(dt)),
                ));
            };
            m = self.instantiate(m, args.clone(), pos)?;
            targs = Some(args);
        }
        if self.methods[m].params != pt || self.methods[m].ret != rt {
            return Err(Diag::new(
                pos,
                format!(
                    "`{}` doesn't match the delegate `{}`",
                    self.methods[m].name, self.ty_name(dt)
                ),
            ));
        }
        let key = (dt, m, self.synth_key());
        let lc = match self.groups.get(&key) {
            Some(&lc) => lc,
            None => {
                let lc = self.group_class(fx, dt, raw, recv, targs, pos)?;
                self.groups.insert(key, lc);
                lc
            }
        };
        let r = fx.temp(true, pos)?;
        let t = self.synth_ty(lc);
        self.emit_new(fx, r, t, pos)?;
        if let Some(t) = target {
            let f = self.synth_field(lc, "target")?;
            fx.emit_rrf(op::PUTF, t.reg, r, f);
            fx.release(t);
        }
        Ok(Val::temp(dt, r))
    }

    /// The class of method group `raw` (`method_group`) as a delegate
    /// `dt`: its `Invoke` calls the method on the stored target (an
    /// instance method's), its `Matches` is true for another of the same
    /// class (and type) and target.
    fn group_class(
        &mut self,
        fx: &Fx,
        dt: Ty,
        raw: usize,
        recv: Option<Ty>,
        targs: Option<Vec<Ty>>,
        pos: Pos,
    ) -> R<usize> {
        let d = self.delegate_of(dt).unwrap();
        let lc = self.synthetic_class("method", fx.class, Some(d));
        // the delegate, the method and its target as the class sees them
        let base = self.lift(dt);
        let recv = recv.map(|t| self.lift(t));
        let targs: Option<Vec<Ty>> = targs.map(|a| a.iter().map(|&t| self.lift(t)).collect());
        let has_target = !self.methods[raw].is_static;
        let saved = self.enter_synth(lc);
        let r = self.group_code(fx, lc, base, raw, recv, targs, has_target, pos);
        self.leave_synth(saved);
        r?;
        Ok(lc)
    }

    /// `group_class`'s methods, its type parameters in scope.
    #[allow(clippy::too_many_arguments)]
    fn group_code(
        &mut self,
        fx: &Fx,
        lc: usize,
        dt: Ty,
        raw: usize,
        recv: Option<Ty>,
        targs: Option<Vec<Ty>>,
        has_target: bool,
        pos: Pos,
    ) -> R<()> {
        self.set_base(lc, dt);
        let d = self.delegate_of(dt).unwrap();
        let inv = self.invoke_of(d);
        let inv = self.through(inv, dt);
        let (pt, rt) = (self.methods[inv].params.clone(), self.methods[inv].ret);
        let mut m = recv.map_or(raw, |t| self.through(raw, t));
        if let Some(a) = targs {
            m = self.instantiate(m, a, pos)?;
        }
        if has_target {
            let t = recv.unwrap_or(Ty::Class(self.methods[raw].class));
            self.add_field(lc, "target", t);
        }
        let generic = !self.classes[lc].tparams.is_empty();
        let mi = self.synthetic_invoke(lc, &pt, rt, pos);
        let def_base = self.method_header(mi);
        let mut ix = Fx::new(fx.class, true, rt);
        ix.alloc(true, pos)?;
        ix.ctx_obj = Some((0, lc));
        let regs: Vec<u8> = pt
            .iter()
            .map(|t| ix.alloc(t.rk(), pos))
            .collect::<R<_>>()?;
        let recv = if has_target {
            let r = ix.alloc(true, pos)?;
            let f = self.synth_field(lc, "target")?;
            ix.emit_rrf(op::GETF, r, 0, f);
            Some(r)
        } else {
            None
        };
        let v = self.invoke(&mut ix, m, recv, &regs, false, pos)?;
        if rt == Ty::Void {
            ix.emit(&[op::RET_VOID]);
        } else {
            ix.emit(&[op::RET, v.reg]);
        }
        let def = self.finish(ix, def_base)?;
        self.pending.insert(mi, def);
        // Matches(other): `other is lc && other.target == target` (a
        // generic one: of the same type, instantiation and all)
        if let Some(&base) = self.by_name.get(DELEGATE) {
            let mi = self.synthetic_method(lc, "Matches", &[Ty::Class(base)], Ty::Bool, pos);
            let def_base = self.method_header(mi);
            let mut ix = Fx::new(fx.class, true, Ty::Bool);
            ix.alloc(true, pos)?; // r0: this
            let other = ix.alloc(true, pos)?;
            let r = ix.alloc(false, pos)?;
            if generic {
                let t = ix.alloc(false, pos)?;
                ix.emit(&[op::TYPEOF, r, 0]);
                ix.emit(&[op::TYPEOF, t, other]);
                ix.emit(&[op::EQ, r, r, t]);
            } else {
                let cop = self.class_operand(lc, pos)?;
                ix.emit_rrc(op::IS, r, other, cop);
            }
            if has_target {
                let no = ix.label();
                ix.jump(op::JZ, Some(r), no);
                let (a, b) = (ix.alloc(true, pos)?, ix.alloc(true, pos)?);
                let f = self.synth_field(lc, "target")?;
                ix.emit_rrf(op::GETF, a, 0, f);
                ix.emit_rrf(op::GETF, b, other, f);
                ix.emit(&[op::EQ, r, a, b]);
                ix.bind(no);
            }
            ix.emit(&[op::RET, r]);
            let def = self.finish(ix, def_base)?;
            self.pending.insert(mi, def);
        }
        Ok(())
    }

    /// This module's multicast class of delegate type `d`: its `Invoke`
    /// calls each of the invocation list (`Ferrite.Delegate`'s `list`) in
    /// order, the last one's result its own.
    fn multi_class(&mut self, fx: &Fx, dt: Ty, pos: Pos) -> R<usize> {
        let key = (dt, self.synth_key());
        if let Some(&mc) = self.multis.get(&key) {
            return Ok(mc);
        }
        let d = self.delegate_of(dt).unwrap();
        let Some(&base) = self.by_name.get(DELEGATE) else {
            return Err(Diag::new(
                pos,
                format!("`+=` / `-=` on a delegate need `{DELEGATE}`"),
            ));
        };
        let mc = self.synthetic_class("multi", fx.class, Some(d));
        self.multis.insert(key, mc);
        let lifted = self.lift(dt);
        let saved = self.enter_synth(mc);
        let r = self.multi_code(fx, mc, lifted, base, pos);
        self.leave_synth(saved);
        r?;
        Ok(mc)
    }

    /// `multi_class`'s `Invoke`, its type parameters in scope.
    fn multi_code(&mut self, fx: &Fx, mc: usize, dt: Ty, base: usize, pos: Pos) -> R<()> {
        let d = self.delegate_of(dt).unwrap();
        self.set_base(mc, dt);
        let inv = self.invoke_of(d);
        let inv = self.through(inv, dt);
        let (pt, rt) = (self.methods[inv].params.clone(), self.methods[inv].ret);
        let mi = self.synthetic_invoke(mc, &pt, rt, pos);
        let def_base = self.method_header(mi);
        let mut ix = Fx::new(fx.class, true, rt);
        ix.alloc(true, pos)?; // r0: this
        ix.ctx_obj = Some((0, mc));
        let regs: Vec<u8> = pt
            .iter()
            .map(|t| ix.alloc(t.rk(), pos))
            .collect::<R<_>>()?;
        let list = ix.alloc(true, pos)?;
        let f = self.field_ref(base, "list")?;
        ix.emit_rrf(op::GETF, list, 0, f);
        let last = ix.alloc(false, pos)?;
        ix.emit(&[op::ALEN, last, list]);
        ix.emit_rrk(op::ADDI, last, last, -1);
        let i = ix.alloc(false, pos)?;
        ix.emit_ri(op::CONST, i, 0);
        let each = ix.alloc(true, pos)?;
        let (top, test) = (ix.label(), ix.label());
        ix.jump(op::JMP, None, test);
        ix.bind(top);
        ix.emit(&[op::AGET, each, list, i]);
        let v = self.invoke(&mut ix, inv, Some(each), &regs, false, pos)?;
        ix.release(v);
        ix.emit_rrk(op::ADDI, i, i, 1);
        ix.bind(test);
        ix.jump_rr(op::JLT, i, last, top);
        ix.emit(&[op::AGET, each, list, last]);
        let v = self.invoke(&mut ix, inv, Some(each), &regs, false, pos)?;
        if rt == Ty::Void {
            ix.emit(&[op::RET_VOID]);
        } else {
            ix.emit(&[op::RET, v.reg]);
        }
        let def = self.finish(ix, def_base)?;
        self.pending.insert(mi, def);
        Ok(())
    }

    /// `cur += v` (`add`) / `cur -= v` on delegates of type `d`:
    /// `Delegate.Combine` / `Remove` into a new multicast object.
    fn combine(&mut self, fx: &mut Fx, dt: Ty, add: bool, cur: Val, v: Val, pos: Pos) -> R<Val> {
        let mc = self.multi_class(fx, dt, pos)?;
        let base = self.by_name[DELEGATE];
        let name = if add { "Combine" } else { "Remove" };
        let m = self
            .lookup_method(base, name)
            .ok_or_else(|| Diag::new(pos, format!("`{DELEGATE}` has no `{name}`")))?;
        let multi = fx.temp(true, pos)?;
        let t = self.synth_ty(mc);
        self.emit_new(fx, multi, t, pos)?;
        let vals = [cur, v, Val::temp(Ty::Class(base), multi)];
        let r = self.call_with(fx, op::CALL, m, &vals, pos)?;
        Ok(Val { ty: dt, ..r })
    }

    /// Member `name` of evaluated object `o`: a field or an instance property.
    fn member_of(&mut self, fx: &mut Fx, o: Val, name: &str, pos: Pos) -> R<Place> {
        let Some(&c) = self.classes_of(o.ty).first() else {
            let what = if matches!(o.ty, Ty::Array(_) | Ty::Str) && name == "Length" {
                "`Length` is read-only".to_string()
            } else {
                format!("`{}` has no fields", self.ty_name(o.ty))
            };
            return Err(Diag::new(pos, what));
        };
        if self.field_in(o.ty, name).is_some() {
            let (ty, slot) = self.field_of(fx, o.ty, name, pos)?;
            return Ok(Place::Field { obj: o, ty, slot });
        }
        match self.prop_in(o.ty, name) {
            Some((get, set, ty)) if !self.methods[get.or(set).unwrap()].is_static => {
                Ok(Place::Prop {
                    recv: Some(o),
                    get,
                    set,
                    ty,
                    direct: false,
                    idx: None,
                })
            }
            Some(_) => Err(Diag::new(
                pos,
                format!("`{name}` is static: use `{}.{name}`", self.classes[c].name),
            )),
            None => Err(Diag::new(
                pos,
                format!("`{}` has no field `{name}`", self.classes[c].name),
            )),
        }
    }

    /// Property `name` of class `c`: getter, setter (methods `get_X` /
    /// `set_X`), type.
    fn property(&self, c: usize, name: &str) -> Option<(Option<usize>, Option<usize>, Ty)> {
        let get = self
            .lookup_method(c, &format!("get_{name}"))
            .filter(|&m| self.methods[m].params.is_empty());
        let set = self
            .lookup_method(c, &format!("set_{name}"))
            .filter(|&m| self.methods[m].params.len() == 1);
        let ty = match (get, set) {
            (Some(g), _) => self.methods[g].ret,
            (None, Some(s)) => *self.methods[s].params.first()?,
            (None, None) => return None,
        };
        Some((get, set, ty))
    }

    /// Load `p` and free its parts.
    fn read(&mut self, fx: &mut Fx, p: Place, pos: Pos) -> R<Val> {
        let v = self.load(fx, &p, pos)?;
        self.release_place(fx, p);
        Ok(v)
    }

    fn release_place(&mut self, fx: &mut Fx, p: Place) {
        match p {
            Place::Local(_) => {}
            Place::Field { obj, .. } => fx.release(obj),
            Place::Index { arr, idx, .. } => {
                fx.release(idx);
                fx.release(arr);
            }
            Place::Prop { recv, idx, .. } => {
                if let Some(i) = idx {
                    fx.release(i);
                }
                if let Some(r) = recv {
                    fx.release(r);
                }
            }
        }
    }

    /// The call opcode for method `mi`: static / direct, virtual, interface.
    fn dispatch_op(&self, mi: usize) -> u8 {
        let m = &self.methods[mi];
        if m.is_static {
            op::CALL
        } else if self.classes[m.class].is_interface {
            op::CALL_IFACE
        } else if m.is_virtual {
            op::CALL_VIRT
        } else {
            op::CALL
        }
    }

    /// Call method `mi` with values already in registers.
    fn invoke(
        &mut self,
        fx: &mut Fx,
        mi: usize,
        recv: Option<u8>,
        args: &[u8],
        direct: bool,
        pos: Pos,
    ) -> R<Val> {
        let m = &self.methods[mi];
        if m.private && m.class != fx.class {
            let what = m
                .name
                .strip_prefix("get_")
                .or(m.name.strip_prefix("set_"))
                .unwrap_or(&m.name);
            return Err(Diag::new(pos, format!("`{what}` is private here")));
        }
        let dispatch = if direct {
            op::CALL
        } else {
            self.dispatch_op(mi)
        };
        // registers the caller still owns: nothing to release
        let vals: Vec<Val> = recv
            .iter()
            .chain(args)
            .map(|&r| Val::fixed(Ty::Void, r))
            .collect();
        self.call_with(fx, dispatch, mi, &vals, pos)
    }

    /// The value of a `?.` chain and the label its null objects jump to
    /// (not bound yet).
    fn null_chain(&mut self, fx: &mut Fx, chain: &Expr) -> R<(Val, usize)> {
        let null = fx.label();
        fx.null_exits.push(null);
        let v = self.expr(fx, chain);
        fx.null_exits.pop();
        Ok((v?, null))
    }

    /// `a ?? b`: `a` when it isn't null, else `b`. `a` may be a `?.` chain
    /// of a primitive type (`s?.Length ?? 0`): `b` when it gave out.
    fn coalesce(&mut self, fx: &mut Fx, a: &Expr, b: &Expr, pos: Pos) -> R<Val> {
        let (va, null) = match &a.kind {
            ExprKind::NullCond(chain) => {
                let (v, null) = self.null_chain(fx, chain)?;
                (v, Some(null))
            }
            _ => (self.expr(fx, a)?, None),
        };
        if va.ty == Ty::Void {
            return Err(Diag::new(a.pos, "this has no value (`void`)"));
        }
        if !va.ty.is_ref() && null.is_none() {
            return Err(Diag::new(
                pos,
                format!(
                    "`??` takes something that can be null on its left, not a `{}`",
                    self.ty_name(va.ty)
                ),
            ));
        }
        let r = fx.temp(va.ty.rk(), pos)?;
        fx.mov(r, va.reg);
        fx.release(va);
        let end = fx.label();
        if va.ty.is_ref() {
            fx.jump_rk(op::JNEI, r, 0, end);
        } else {
            fx.jump(op::JMP, None, end);
        }
        if let Some(null) = null {
            fx.bind(null);
        }
        let (vb, ty) = if va.ty == Ty::Null {
            let vb = self.expr(fx, b)?;
            (vb, vb.ty)
        } else {
            (self.expr_as(fx, b, va.ty)?, va.ty)
        };
        if vb.ty == Ty::Void {
            return Err(Diag::new(b.pos, "this has no value (`void`)"));
        }
        if !vb.ty.is_ref() && ty == Ty::Null {
            return Err(Diag::new(b.pos, "`null ?? ` a value that can't be null"));
        }
        fx.mov(r, vb.reg);
        fx.release(vb);
        fx.bind(end);
        Ok(Val::temp(ty, r))
    }

    /// The current value at `p`.
    fn load(&mut self, fx: &mut Fx, p: &Place, pos: Pos) -> R<Val> {
        Ok(match *p {
            Place::Local(l) => Val::fixed(l.ty, l.reg),
            Place::Field { obj, ty, slot } => {
                let r = fx.temp(ty.rk(), pos)?;
                fx.emit_rrf(op::GETF, r, obj.reg, slot);
                Val::temp(ty, r)
            }
            Place::Index { arr, idx, ty } => {
                let r = fx.temp(ty.rk(), pos)?;
                fx.emit(&[get_op(ty), r, arr.reg, idx.reg]);
                Val::temp(ty, r)
            }
            Place::Prop {
                recv,
                idx,
                get,
                set,
                direct,
                ..
            } => {
                let Some(g) = get else {
                    let n = &self.methods[set.unwrap()].name[4..];
                    let what = if idx.is_some() { "an indexer" } else { "property" };
                    return Err(Diag::new(pos, format!("{what} `{n}` has no getter")));
                };
                let args: Vec<u8> = idx.iter().map(|i| i.reg).collect();
                self.invoke(fx, g, recv.map(|r| r.reg), &args, direct, pos)?
            }
        })
    }

    /// Write register `reg` to `p` and free its parts.
    fn store(&mut self, fx: &mut Fx, p: Place, reg: u8, pos: Pos) -> R<()> {
        match p {
            Place::Prop {
                recv,
                idx,
                get,
                set,
                direct,
                ty,
            } => {
                let Some(st) = set else {
                    let n = &self.methods[get.unwrap()].name[4..];
                    let what = if idx.is_some() { "the indexer" } else { "property" };
                    return Err(Diag::new(pos, format!("{what} `{n}` is read-only")));
                };
                let v = self.in_kind(fx, Val::fixed(ty, reg), self.methods[st].params.last().copied().unwrap_or(ty), pos)?;
                let args: Vec<u8> = idx.iter().map(|i| i.reg).chain([v.reg]).collect();
                self.invoke(fx, st, recv.map(|r| r.reg), &args, direct, pos)?;
                fx.release(v);
                if let Some(i) = idx {
                    fx.release(i);
                }
                if let Some(r) = recv {
                    fx.release(r);
                }
            }
            Place::Local(l) => fx.mov(l.reg, reg),
            Place::Field { obj, slot, .. } => {
                fx.emit_rrf(op::PUTF, reg, obj.reg, slot);
                fx.release(obj);
            }
            Place::Index { arr, idx, ty } => {
                let v = self.in_kind(fx, Val::fixed(ty, reg), ty, pos)?;
                fx.emit(&[put_op(ty), v.reg, arr.reg, idx.reg]);
                fx.release(v);
                fx.release(idx);
                fx.release(arr);
            }
        }
        Ok(())
    }

    fn assign(
        &mut self,
        fx: &mut Fx,
        target: &Expr,
        o: Option<BinOp>,
        value: &Expr,
        pos: Pos,
    ) -> R<Val> {
        if matches!(o, Some(BinOp::Add | BinOp::Sub)) {
            self.event_ok = Some(target.pos);
        }
        if o.is_none() && same_place(target, value) {
            fx.warnings.push(Diag::new(pos, "an assignment of a thing to itself"));
        }
        // (`x = v` doesn't use `x`)
        fx.assigning = o.is_none() && matches!(target.kind, ExprKind::Name(_));
        let p = self.place(fx, target, Some(value));
        fx.assigning = false;
        self.event_ok = None;
        let p = p?;
        let ty = p.ty();
        if let (Place::Local(l), None) = (p, o) {
            self.value_to(fx, value, l.reg, l.ty)?;
            return Ok(Val::fixed(l.ty, l.reg));
        }
        let v = match o {
            None => self.expr_as(fx, value, ty)?,
            // `d += f` / `d -= f`: a multicast delegate
            Some(o @ (BinOp::Add | BinOp::Sub))
                if self.delegate_of(ty).is_some() =>
            {
                let cur = self.load(fx, &p, pos)?;
                let cur = fx.stabilize(cur, value, pos)?;
                let v = self.expr_as(fx, value, ty)?;
                self.combine(fx, ty, o == BinOp::Add, cur, v, pos)?
            }
            Some(o) => {
                let cur = self.load(fx, &p, pos)?;
                let cur = fx.stabilize(cur, value, pos)?;
                let v = self.expr(fx, value)?;
                let r = self.operate(fx, o, cur, v, (target.pos, value.pos), pos)?;
                // as C#, `c += 1` on a char narrows back; on a byte, to its
                // low 8 bits
                let r = if ty == Ty::Char && r.ty == Ty::Int {
                    Val { ty, ..r }
                } else if ty == Ty::Byte && r.ty == Ty::Int {
                    let d = if r.temp { r.reg } else { fx.temp(false, pos)? };
                    fx.emit_rrk(op::ANDI, d, r.reg, 255);
                    Val::temp(ty, d)
                } else {
                    r
                };
                self.coerce(fx, r, ty, pos)?
            }
        };
        if let Place::Local(l) = p {
            if !(v.temp && fx.retarget(v.reg, l.reg)) {
                fx.mov(l.reg, v.reg);
            }
            fx.release(v);
            return Ok(Val::fixed(l.ty, l.reg));
        }
        self.store(fx, p, v.reg, pos)?;
        Ok(Val { ty, ..v })
    }

    fn inc_dec(&mut self, fx: &mut Fx, target: &Expr, d: i32, prefix: bool, pos: Pos) -> R<Val> {
        if !matches!(
            target.kind,
            ExprKind::Name(_) | ExprKind::Field(..) | ExprKind::Index(..)
        ) {
            return Err(Diag::new(
                target.pos,
                "`++` / `--` need a variable, a field or an element",
            ));
        }
        let p = self.place(fx, target, None)?;
        let ty = p.ty();
        // ints and chars: `addi`; floats: `fadd` of a constant
        let one = match ty {
            Ty::Float => {
                let one = fx.temp(false, pos)?;
                fx.emit_ri(op::CONST, one, (d as f32).to_bits() as i32);
                Some(one)
            }
            Ty::Char | Ty::Byte => None,
            _ => {
                self.expect_ty(ty, Ty::Int, target.pos)?;
                None
            }
        };
        let byte = ty == Ty::Byte;
        let step = |fx: &mut Fx, dst: u8, src: u8| match one {
            Some(one) => fx.emit(&[op::FADD, dst, src, one]),
            None => {
                fx.emit_rrk(op::ADDI, dst, src, d as i16);
                // a byte wraps (255 + 1 is 0)
                if byte {
                    fx.emit_rrk(op::ANDI, dst, dst, 255);
                }
            }
        };
        let result = match p {
            Place::Local(l) => {
                if prefix {
                    step(fx, l.reg, l.reg);
                    Val::fixed(ty, l.reg)
                } else {
                    let old = fx.temp(false, pos)?;
                    fx.mov(old, l.reg);
                    step(fx, l.reg, l.reg);
                    Val::temp(ty, old)
                }
            }
            _ => {
                let cur = self.load(fx, &p, pos)?;
                let newv = fx.temp(false, pos)?;
                step(fx, newv, cur.reg);
                self.store(fx, p, newv, pos)?;
                if prefix {
                    fx.release(cur);
                    Val::temp(ty, newv)
                } else {
                    fx.free(newv);
                    cur
                }
            }
        };
        if let Some(one) = one {
            fx.free(one);
        }
        Ok(result)
    }
}

/// Where an assignment writes.
#[derive(Clone, Copy)]
enum Place {
    Local(Local),
    Field {
        obj: Val,
        ty: Ty,
        slot: u16,
    },
    Index {
        arr: Val,
        idx: Val,
        ty: Ty,
    },
    /// a property: its receiver (None = static), accessors
    /// (`direct`: `base.X`, no dispatch); an indexer's: its index
    Prop {
        recv: Option<Val>,
        idx: Option<Val>,
        get: Option<usize>,
        set: Option<usize>,
        ty: Ty,
        direct: bool,
    },
}

impl Place {
    fn ty(&self) -> Ty {
        match *self {
            Place::Local(l) => l.ty,
            Place::Field { ty, .. } | Place::Index { ty, .. } | Place::Prop { ty, .. } => ty,
        }
    }
}

/// A class's name as written: a generic one's without its arity
/// (`List`1` is `List`).
fn shown(name: &str) -> &str {
    match name.rfind('`') {
        Some(i) if name[i + 1..].bytes().all(|b| b.is_ascii_digit()) => &name[..i],
        _ => name,
    }
}

/// `A.B.C` written as a name / field chain: its text.
fn dotted(e: &Expr) -> Option<String> {
    match &e.kind {
        ExprKind::Name(n) => Some(n.clone()),
        ExprKind::Field(o, n) => Some(format!("{}.{n}", dotted(o)?)),
        _ => None,
    }
}

/// A constant char, byte or int as an int (as they compute).
fn int_of(t: Ty, v: &Lit) -> Option<i32> {
    match (t, v) {
        (Ty::Int | Ty::Byte, Lit::Int(i)) => Some(*i),
        (Ty::Char, Lit::Char(c)) => Some(*c as i32),
        _ => None,
    }
}

fn op_text(o: BinOp) -> &'static str {
    match o {
        BinOp::Add => "+",
        BinOp::Sub => "-",
        BinOp::Mul => "*",
        BinOp::Div => "/",
        BinOp::Rem => "%",
        BinOp::And => "&",
        BinOp::Or => "|",
        BinOp::Xor => "^",
        BinOp::Shl => "<<",
        BinOp::Shr => ">>",
        BinOp::Ushr => ">>>",
        BinOp::Eq => "==",
        BinOp::Ne => "!=",
        BinOp::Lt => "<",
        BinOp::Le => "<=",
        BinOp::Gt => ">",
        BinOp::Ge => ">=",
        BinOp::AndAnd => "&&",
        BinOp::OrOr => "||",
    }
}

static EMPTY: Block = Vec::new();

/// The immediate form of int op `code` with right operand `k`: `sub` is
/// `addi -k`; none for a comparison, a division by 0 (it must fault at run
/// time) or a `k` past 16 bits.
fn imm_form(code: u8, k: i32) -> Option<(u8, i16)> {
    let (io, k) = match code {
        op::ADD => (op::ADDI, k),
        op::SUB => (op::ADDI, k.checked_neg()?),
        op::MUL => (op::MULI, k),
        op::DIV | op::REM if k == 0 => return None,
        op::DIV => (op::DIVI, k),
        op::REM => (op::REMI, k),
        op::AND => (op::ANDI, k),
        op::OR => (op::ORI, k),
        op::XOR => (op::XORI, k),
        op::SHL => (op::SHLI, k),
        op::SHR => (op::SHRI, k),
        op::USHR => (op::USHRI, k),
        _ => return None,
    };
    Some((io, i16::try_from(k).ok()?))
}

/// The comparison that is true when `k` (`op::compare`'s order) is false.
fn negate(k: u8) -> u8 {
    [1, 0, 5, 4, 3, 2][k as usize]
}

fn arith(o: BinOp) -> (u8, Ty) {
    match o {
        BinOp::Add => (op::ADD, Ty::Int),
        BinOp::Sub => (op::SUB, Ty::Int),
        BinOp::Mul => (op::MUL, Ty::Int),
        BinOp::Div => (op::DIV, Ty::Int),
        BinOp::Rem => (op::REM, Ty::Int),
        BinOp::And => (op::AND, Ty::Int),
        BinOp::Or => (op::OR, Ty::Int),
        BinOp::Xor => (op::XOR, Ty::Int),
        BinOp::Shl => (op::SHL, Ty::Int),
        BinOp::Shr => (op::SHR, Ty::Int),
        BinOp::Ushr => (op::USHR, Ty::Int),
        BinOp::Lt => (op::LT, Ty::Bool),
        BinOp::Le => (op::LE, Ty::Bool),
        BinOp::Gt => (op::GT, Ty::Bool),
        BinOp::Ge => (op::GE, Ty::Bool),
        BinOp::Eq | BinOp::Ne | BinOp::AndAnd | BinOp::OrOr => unreachable!(),
    }
}

/// Do `a` and `b` name the same variable, field or property (`x`, `this.f`, `a.b.c`)?
fn same_place(a: &Expr, b: &Expr) -> bool {
    match (&a.kind, &b.kind) {
        (ExprKind::Name(x), ExprKind::Name(y)) => x == y,
        (ExprKind::This, ExprKind::This) => true,
        (ExprKind::Field(p, f), ExprKind::Field(q, g)) => f == g && same_place(p, q),
        _ => false,
    }
}

/// Where statement `s` is, for its code's line (`Fx::mark`).
fn stmt_pos(s: &Stmt) -> Option<Pos> {
    match s {
        Stmt::Local { pos, .. }
        | Stmt::Return { pos, .. }
        | Stmt::Foreach { pos, .. }
        | Stmt::Throw { pos, .. }
        | Stmt::Try { pos, .. }
        | Stmt::Switch { pos, .. }
        | Stmt::Using { pos, .. }
        | Stmt::Break(pos)
        | Stmt::Continue(pos) => Some(*pos),
        Stmt::Expr(e) | Stmt::If { cond: e, .. } | Stmt::While { cond: e, .. } => Some(e.pos),
        Stmt::For { init, cond, .. } => init.as_deref().and_then(stmt_pos).or(cond.as_ref().map(|c| c.pos)),
        Stmt::Block(_) => None,
    }
}

/// Does every path through `b` end in `return`?
fn always_returns(b: &Block) -> bool {
    b.iter().any(|s| match s {
        Stmt::Return { .. } | Stmt::Throw { .. } => true,
        Stmt::Block(b) => always_returns(b),
        Stmt::Try { body, catches, .. } => {
            always_returns(body) && catches.iter().all(|c| always_returns(&c.body))
        }
        Stmt::Using { body, .. } => always_returns(body),
        Stmt::If {
            then,
            els: Some(els),
            ..
        } => always_returns(then) && always_returns(els),
        Stmt::While { cond, body } => is_true(cond) && !breaks(body),
        Stmt::For {
            cond: None, body, ..
        } => !breaks(body),
        Stmt::Switch { sections, .. } => {
            has_default(sections)
                && sections
                    .iter()
                    .all(|s| always_returns(&s.body) && !breaks(&s.body))
        }
        _ => false,
    })
}

fn has_default(sections: &[Section]) -> bool {
    sections.iter().any(|s| s.labels.iter().any(|k| k.value.is_none()))
}

/// Can the code run off the end of `b`? (Not when a statement in it
/// always leaves: `return`, `throw`, `break`, `continue`, ...)
fn completes(b: &[Stmt]) -> bool {
    !b.iter().any(|s| match s {
        Stmt::Return { .. } | Stmt::Throw { .. } | Stmt::Break(_) | Stmt::Continue(_) => true,
        Stmt::Block(b) => !completes(b),
        Stmt::If {
            then,
            els: Some(els),
            ..
        } => !completes(then) && !completes(els),
        Stmt::Try { body, catches, .. } => {
            !completes(body) && catches.iter().all(|c| !completes(&c.body))
        }
        Stmt::Using { body, .. } => !completes(body),
        Stmt::While { cond, body } => is_true(cond) && !breaks(body),
        Stmt::For {
            cond: None, body, ..
        } => !breaks(body),
        Stmt::Switch { sections, .. } => {
            has_default(sections)
                && sections.iter().all(|s| !completes(&s.body) && !breaks(&s.body))
        }
        _ => false,
    })
}

/// Does constant-looking `e` name a local or a parameter?
fn names_local(fx: &Fx, e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Name(n) => fx.find(n).is_some(),
        ExprKind::Field(a, _) => matches!(&a.kind, ExprKind::Name(n) if fx.find(n).is_some()),
        ExprKind::Unary(_, a) | ExprKind::Cast(_, a) => names_local(fx, a),
        ExprKind::Binary(_, a, b) => names_local(fx, a) || names_local(fx, b),
        ExprKind::Cond(a, b, c) => names_local(fx, a) || names_local(fx, b) || names_local(fx, c),
        ExprKind::Interp(parts) => parts.iter().any(|p| names_local(fx, p)),
        _ => false,
    }
}

fn is_true(e: &Expr) -> bool {
    matches!(e.kind, ExprKind::Bool(true))
}

/// Does `b` contain a `break` of the loop it is the body of?
fn breaks(b: &Block) -> bool {
    b.iter().any(|s| match s {
        Stmt::Break(_) => true,
        Stmt::Block(b) => breaks(b),
        Stmt::If { then, els, .. } => breaks(then) || els.as_ref().is_some_and(breaks),
        Stmt::Try { body, catches, .. } => {
            breaks(body) || catches.iter().any(|c| breaks(&c.body))
        }
        Stmt::Using { body, .. } => breaks(body),
        _ => false, // nested loops own their breaks
    })
}

#[derive(Clone, Copy)]
struct Local {
    /// its register, or (captured) its environment object's
    reg: u8,
    ty: Ty,
    /// captured: its field in the environment
    field: Option<u16>,
}

/// A block's locals; `env` holds the captured ones (register, class).
#[derive(Default)]
struct ScopeFrame {
    locals: Vec<(String, Local)>,
    env: Option<(u8, usize)>,
    /// the locals told of if never used (`Fx::watch`): name, where,
    /// given a value, used
    watched: Vec<(String, Pos, bool, bool)>,
}

/// An evaluated expression: its register and whether we own it.
#[derive(Clone, Copy)]
struct Val {
    ty: Ty,
    reg: u8,
    temp: bool,
}

impl Val {
    fn temp(ty: Ty, reg: u8) -> Val {
        Val {
            ty,
            reg,
            temp: true,
        }
    }
    fn fixed(ty: Ty, reg: u8) -> Val {
        Val {
            ty,
            reg,
            temp: false,
        }
    }
}

/// A loop or a `switch` the code is in: where a `break` goes, and a
/// `continue` (None for a `switch`: its loop's).
struct Loop {
    brk: usize,
    cont: Option<usize>,
    /// the `try`s around it (`Fx::trys`' length)
    trys: usize,
}

/// A `try` the code is in: the code it covers so far (its `catch`es and
/// its `finally` take what is thrown there; a `finally` copied in for a
/// `return` or a `break` is left out) and its `finally`.
struct Try {
    ranges: Vec<(usize, usize)>,
    open: Option<usize>,
    finally: Option<Block>,
}

impl Try {
    fn new(at: usize, finally: Option<Block>) -> Try {
        Try {
            ranges: vec![],
            open: Some(at),
            finally,
        }
    }

    /// Its code stops at `pc` (for now).
    fn close(&mut self, pc: usize) {
        if let Some(s) = self.open.take()
            && pc > s
        {
            self.ranges.push((s, pc));
        }
    }
}

/// Per-method code generation state.
struct Fx {
    class: usize,
    is_static: bool,
    ret: Ty,
    code: Vec<u8>,
    /// per register: its kind
    kinds: Vec<Rk>,
    /// freed registers, by kind
    free: Vec<(Rk, u8)>,
    scopes: Vec<ScopeFrame>,
    loops: Vec<Loop>,
    /// the `try`s around the code, innermost last
    trys: Vec<Try>,
    /// the method's handlers, inner `try`s' first
    handlers: Vec<Handler>,
    /// the registers of the exceptions of the `catch`es around (`throw;`)
    catch_regs: Vec<u8>,
    /// per `finally` being compiled: the loops around it (none of the
    /// code leaves it)
    finally_loops: Vec<usize>,
    labels: Vec<Option<usize>>,
    patches: Vec<(usize, usize)>,
    /// start of the last instruction
    last: usize,
    /// (constructor call, its `new`) of the last `new C(...)`: `retarget`
    /// moves both to the destination
    ctor: Option<(usize, usize)>,
    /// a static method of a generic class: the register of its hidden
    /// parameter, its class's type arguments; a generic method: its own's
    class_ctx: Option<u8>,
    margs: Option<u8>,
    /// a synthetic class's code (a lambda's, a method group's): its
    /// context is its object's type (register, class), every type
    /// parameter in scope one of its class's
    ctx_obj: Option<(u8, usize)>,
    /// the register holding `this`
    this_reg: u8,
    /// where the `?.` chains being compiled go when an object is null,
    /// innermost last
    null_exits: Vec<usize>,
    /// what it warns of (`Gen::finish` takes them)
    warnings: Vec<Diag>,
    /// locals whose declaration failed (`var x = <error>`): an error in a
    /// statement that names one isn't told (it follows from the first)
    poisoned: Vec<String>,
    /// the target of an assignment is being found: not a use (`note_use`)
    assigning: bool,
    /// `await`s compiled (an `async` method without one is warned of)
    awaits: u32,
    /// an error was noted in it (`stmt_failed`): its code is never written
    failed: bool,
    /// where each line's code starts (`mark`), of source file `file`
    lines: Vec<(u32, u32)>,
    file: Option<u16>,
    /// an `async` method's (or lambda's): what it returns (`async_begin`)
    async_: Option<Async>,
}

/// An `async` method's or lambda's code (docs/language.md, "async and await").
#[derive(Clone, Copy)]
struct Async {
    /// the register of the task it returns, made as it starts, and the task's type (None:
    /// `async void`)
    task: Option<(u8, Ty)>,
    /// what its `return` gives: a `Task<T>`'s `T`, else `Void`
    value: Ty,
    /// where the code its catch-all covers starts (an exception into the task)
    start: usize,
}

impl Fx {
    fn new(class: usize, is_static: bool, ret: Ty) -> Fx {
        Fx {
            class,
            is_static,
            ret,
            code: vec![],
            kinds: vec![],
            free: vec![],
            scopes: vec![],
            loops: vec![],
            trys: vec![],
            handlers: vec![],
            catch_regs: vec![],
            finally_loops: vec![],
            labels: vec![],
            patches: vec![],
            last: usize::MAX,
            ctor: None,
            this_reg: 0,
            null_exits: vec![],
            class_ctx: None,
            margs: None,
            ctx_obj: None,
            async_: None,
            lines: vec![],
            file: None,
            warnings: vec![],
            poisoned: vec![],
            assigning: false,
            awaits: 0,
            failed: false,
        }
    }

    /// Local `name` (just declared, at `pos`) is told of if never used,
    /// unless captured (a lambda's use isn't seen here), hidden (`lock#1`)
    /// or named `_...`.
    fn watch(&mut self, name: &str, pos: Pos, init: bool, captured: bool) {
        if captured || name.contains('#') || name.starts_with('_') {
            return;
        }
        if let Some(s) = self.scopes.last_mut() {
            s.watched.push((name.into(), pos, init, false));
        }
    }

    /// Local `name` is used (read; not only assigned).
    fn note_use(&mut self, name: &str) {
        if let Some(s) = self.scopes.iter_mut().rev().find(|s| s.locals.iter().any(|(n, _)| n == name))
            && let Some(w) = s.watched.iter_mut().find(|w| w.0 == name)
        {
            w.3 = true;
        }
    }

    /// The state a statement starts in, to go back to after an error in it.
    fn checkpoint(&self) -> [usize; 6] {
        [
            self.scopes.len(),
            self.loops.len(),
            self.trys.len(),
            self.catch_regs.len(),
            self.finally_loops.len(),
            self.null_exits.len(),
        ]
    }

    /// Back to `checkpoint` `c` (an error in the statement after it).
    fn back_to(&mut self, c: [usize; 6]) {
        self.scopes.truncate(c[0]);
        self.loops.truncate(c[1]);
        self.trys.truncate(c[2]);
        self.catch_regs.truncate(c[3]);
        self.finally_loops.truncate(c[4]);
        self.null_exits.truncate(c[5]);
        self.assigning = false;
    }

    /// The code from here on is line `pos.line`'s (a method's lines, its
    /// `MethodDef::lines`): a pair when the line changes.
    fn mark(&mut self, pos: Pos) {
        if pos.line == 0 || self.file.is_some_and(|f| f != pos.file) {
            return;
        }
        self.file = Some(pos.file);
        let pc = self.code.len() as u32;
        match self.lines.last_mut() {
            Some(&mut (_, l)) if l == pos.line => {}
            Some(last) if last.0 == pc => last.1 = pos.line,
            _ => self.lines.push((pc, pos.line)),
        }
    }

    /// The `try`s `leave` left, back (their code goes on from here).
    fn reenter(&mut self, mut left: Vec<Try>) {
        while let Some(mut t) = left.pop() {
            t.open = Some(self.code.len());
            self.trys.push(t);
        }
    }

    fn find(&self, name: &str) -> Option<Local> {
        self.scopes
            .iter()
            .rev()
            .flat_map(|s| s.locals.iter().rev())
            .find(|(n, _)| n == name)
            .map(|(_, l)| *l)
    }

    fn push_scope(&mut self) {
        self.scopes.push(ScopeFrame::default());
    }

    /// Leave a scope: its registers (and its environment's) are free again.
    fn pop_scope(&mut self) {
        let f = self.scopes.pop().unwrap();
        for (name, pos, init, used) in &f.watched {
            if !used {
                let what = if *init { "is assigned but its value is never used" } else { "is declared but never used" };
                self.warnings.push(Diag::new(*pos, format!("`{name}` {what}")));
            }
        }
        for (_, l) in f.locals {
            if l.field.is_none() {
                self.free(l.reg);
            }
        }
        if let Some((r, _)) = f.env {
            self.free(r);
        }
    }

    fn new_reg(&mut self, k: Rk, pos: Pos) -> R<u8> {
        if self.kinds.len() >= MAX_REGS {
            return Err(Diag::new(pos, "method too large (over 256 registers)"));
        }
        self.kinds.push(k);
        Ok((self.kinds.len() - 1) as u8)
    }

    /// A register of the given kind (a freed one if any).
    fn alloc(&mut self, k: impl Into<Rk>, pos: Pos) -> R<u8> {
        let k = k.into();
        match self.free.iter().rposition(|&(fk, _)| fk == k) {
            Some(i) => Ok(self.free.remove(i).1),
            None => self.new_reg(k, pos),
        }
    }

    fn temp(&mut self, k: impl Into<Rk>, pos: Pos) -> R<u8> {
        self.alloc(k, pos)
    }

    fn free(&mut self, r: u8) {
        self.free.push((self.kinds[r as usize], r));
    }

    fn release(&mut self, v: Val) {
        if v.temp && v.ty != Ty::Void {
            self.free(v.reg);
        }
    }

    /// Copy a fixed value (a local) into a temp when evaluating `next` could
    /// change it (`x + (x = 1)`).
    fn stabilize(&mut self, v: Val, next: &Expr, pos: Pos) -> R<Val> {
        if v.temp || !writes_locals(next) {
            return Ok(v);
        }
        self.copy_to_temp(v, pos)
    }

    fn copy_to_temp(&mut self, v: Val, pos: Pos) -> R<Val> {
        if v.temp {
            return Ok(v);
        }
        let r = self.temp(v.ty.rk(), pos)?;
        self.mov(r, v.reg);
        Ok(Val::temp(v.ty, r))
    }

    fn emit(&mut self, b: &[u8]) {
        self.last = self.code.len();
        self.code.extend_from_slice(b);
    }

    /// Make the last instruction write `dst` instead of `src` (saves a MOV).
    /// Only when it is the instruction that just produced `src` and no jump
    /// lands after it.
    fn retarget(&mut self, src: u8, dst: u8) -> bool {
        let end = self.code.len();
        if self.last >= end || self.labels.contains(&Some(end)) {
            return false;
        }
        let o = self.code[self.last];
        // `new` + its constructor call: the instance is `new`'s `a` and the
        // call's first argument; not when another argument reads `dst`
        if let Some((call, new_at)) = self.ctor
            && call == self.last
        {
            let argc = self.code[call + 4] as usize;
            let args = &self.code[call + 5..call + 5 + argc];
            if self.code[new_at + 1] != src || args[0] != src || args[1..].contains(&dst) {
                return false;
            }
            self.code[new_at + 1] = dst;
            self.code[call + 5] = dst;
            return true;
        }
        let writes_a = matches!(
            o,
            op::MOV
                | op::CONST
                | op::NEW
                | op::GETF
                | op::NEG
                | op::NOT
                | op::INV
                | op::IS
                | op::AS
                | op::CAST
                | op::NEWARR
                | op::ALEN
                | op::AGET
                | op::BGET
        ) || (op::ADD..=op::USHR).contains(&o)
            || (op::ADDI..=op::USHRI).contains(&o)
            || (op::EQ..=op::GE).contains(&o)
            || (op::FADD..=op::F2I).contains(&o)
            || (op::SCONST..=op::CONCAT).contains(&o);
        // a call writes its `dst` when it returns
        let at = if (op::CALL..=op::CALL_IFACE).contains(&o) {
            self.last + 3
        } else if writes_a {
            self.last + 1
        } else {
            return false;
        };
        if self.code[at] != src {
            return false;
        }
        self.code[at] = dst;
        true
    }

    /// The value of the last instruction if it is `const reg, k` and no
    /// jump lands after it (`drop_last` can then take it out).
    fn last_const(&self, reg: u8) -> Option<i32> {
        let (at, end) = (self.last, self.code.len());
        if at >= end
            || self.code[at] != op::CONST
            || self.code[at + 1] != reg
            || self.labels.contains(&Some(end))
        {
            return None;
        }
        Some(i32::from_le_bytes(
            self.code[at + 2..at + 6].try_into().unwrap(),
        ))
    }

    /// Remove the last instruction (after `last_const`). A label bound at
    /// its start now lands on what replaces it.
    fn drop_last(&mut self) {
        self.code.truncate(self.last);
        self.last = usize::MAX;
    }

    /// `a = b op k` (`addi`...`ushri`).
    fn emit_rrk(&mut self, o: u8, a: u8, b: u8, k: i16) {
        self.last = self.code.len();
        self.code.extend_from_slice(&[o, a, b]);
        self.code.extend_from_slice(&k.to_le_bytes());
    }

    /// Jump to `l` if `a op b` (`jeq`...`jge`).
    fn jump_rr(&mut self, o: u8, a: u8, b: u8, l: usize) {
        self.last = self.code.len();
        self.code.extend_from_slice(&[o, a, b]);
        self.patches.push((self.code.len(), l));
        self.code.extend_from_slice(&[0, 0]);
    }

    /// Jump to `l` if `a op k` (`jeqi`...`jgei`).
    fn jump_rk(&mut self, o: u8, a: u8, k: i16, l: usize) {
        self.last = self.code.len();
        self.code.extend_from_slice(&[o, a]);
        self.code.extend_from_slice(&k.to_le_bytes());
        self.patches.push((self.code.len(), l));
        self.code.extend_from_slice(&[0, 0]);
    }

    fn emit_ri(&mut self, o: u8, a: u8, imm: i32) {
        self.last = self.code.len();
        self.code.extend_from_slice(&[o, a]);
        self.code.extend_from_slice(&imm.to_le_bytes());
    }

    fn emit_rc(&mut self, o: u8, a: u8, class: u16) {
        self.last = self.code.len();
        self.code.extend_from_slice(&[o, a]);
        self.code.extend_from_slice(&class.to_le_bytes());
    }

    fn emit_rrc(&mut self, o: u8, a: u8, b: u8, class: u16) {
        self.emit_rrf(o, a, b, class);
    }

    fn emit_rrf(&mut self, o: u8, a: u8, b: u8, slot: u16) {
        self.last = self.code.len();
        self.code.extend_from_slice(&[o, a, b]);
        self.code.extend_from_slice(&slot.to_le_bytes());
    }

    /// A call with arguments in `args`, its result nowhere (`call_dst`
    /// sets it).
    fn emit_call(&mut self, o: u8, method: u16, args: &[u8]) {
        self.last = self.code.len();
        self.code.push(o);
        self.code.extend_from_slice(&method.to_le_bytes());
        self.code.extend_from_slice(&[op::NO_REG, args.len() as u8]);
        self.code.extend_from_slice(args);
    }

    /// The just-emitted call's result goes to `r`.
    fn call_dst(&mut self, r: u8) {
        debug_assert!((op::CALL..=op::CALL_IFACE).contains(&self.code[self.last]));
        self.code[self.last + 3] = r;
    }

    fn mov(&mut self, dst: u8, src: u8) {
        if dst != src {
            self.emit(&[op::MOV, dst, src]);
        }
    }

    fn label(&mut self) -> usize {
        self.labels.push(None);
        self.labels.len() - 1
    }

    fn bind(&mut self, l: usize) {
        self.labels[l] = Some(self.code.len());
    }

    fn jump(&mut self, o: u8, reg: Option<u8>, l: usize) {
        self.last = self.code.len();
        self.code.push(o);
        if let Some(r) = reg {
            self.code.push(r);
        }
        self.patches.push((self.code.len(), l));
        self.code.extend_from_slice(&[0, 0]);
    }

    /// Code would run off the end, or a jump lands on it.
    fn needs_tail(&self) -> bool {
        let end = self.code.len();
        self.labels.contains(&Some(end)) || !self.ends_terminal()
    }

    fn ends_terminal(&self) -> bool {
        // walk the code to find the last instruction
        let (mut pc, mut last) = (0, op::NOP);
        while pc < self.code.len() {
            last = self.code[pc];
            pc += op::len(&self.code, pc).unwrap_or(1);
        }
        matches!(last, op::RET | op::RET_VOID | op::JMP | op::THROW)
    }

    fn patch(&mut self) -> R<()> {
        if self.code.len() > u16::MAX as usize {
            return Err(Diag::new(
                Pos::default(),
                "method too large (over 64 KiB of code)",
            ));
        }
        for &(at, l) in &self.patches {
            let t = self.labels[l].expect("label bound") as u16;
            self.code[at..at + 2].copy_from_slice(&t.to_le_bytes());
        }
        Ok(())
    }
}

/// Could evaluating `e` assign a local? (`=`, `op=`, `++`, `--` anywhere)
fn writes_locals(e: &Expr) -> bool {
    match &e.kind {
        ExprKind::Assign(..) | ExprKind::IncDec(..) | ExprKind::CoalesceAssign(..) => true,
        ExprKind::Field(a, _)
        | ExprKind::Unary(_, a)
        | ExprKind::Is(a, _)
        | ExprKind::As(a, _)
        | ExprKind::Named(_, a)
        | ExprKind::NullCond(a)
        | ExprKind::NullCheck(a)
        | ExprKind::Await(a)
        | ExprKind::Cast(_, a) => writes_locals(a),
        ExprKind::Index(a, b) | ExprKind::Coalesce(a, b) => writes_locals(a) || writes_locals(b),
        ExprKind::NewArray { len, init, .. } => {
            len.as_deref().is_some_and(writes_locals) || init.iter().flatten().any(writes_locals)
        }
        ExprKind::Binary(_, a, b) => writes_locals(a) || writes_locals(b),
        ExprKind::Cond(a, b, c) => writes_locals(a) || writes_locals(b) || writes_locals(c),
        ExprKind::Switch(a, arms) => writes_locals(a) || arms.iter().any(|x| writes_locals(&x.value)),
        ExprKind::Call(c, args) => writes_locals(c) || args.iter().any(writes_locals),
        ExprKind::New(_, args) | ExprKind::Interp(args) => args.iter().any(writes_locals),
        _ => false,
    }
}

/// Which locals / parameters lambdas capture: a name used inside a lambda
/// that resolves to a declaration outside it.
#[derive(Default)]
struct Capture {
    /// declarations in scope: name, position, lambda depth
    scopes: Vec<Vec<(String, Pos, usize)>>,
    depth: usize,
    out: HashSet<Pos>,
}

impl Capture {
    fn declare(&mut self, name: &str, pos: Pos) {
        let d = self.depth;
        self.scopes
            .last_mut()
            .unwrap()
            .push((name.to_string(), pos, d));
    }

    fn use_name(&mut self, name: &str) {
        let found = self
            .scopes
            .iter()
            .rev()
            .flat_map(|s| s.iter().rev())
            .find(|(n, _, _)| n == name);
        if let Some(&(_, pos, d)) = found
            && d < self.depth
        {
            self.out.insert(pos);
        }
    }

    fn block(&mut self, b: &Block) {
        self.scopes.push(vec![]);
        for s in b {
            self.stmt(s);
        }
        self.scopes.pop();
    }

    fn stmt(&mut self, s: &Stmt) {
        match s {
            Stmt::Local {
                name, init, pos, ..
            } => {
                if let Some(e) = init {
                    self.expr(e);
                }
                self.declare(name, *pos);
            }
            Stmt::Expr(e) => self.expr(e),
            Stmt::If { cond, then, els } => {
                self.expr(cond);
                self.block(then);
                if let Some(b) = els {
                    self.block(b);
                }
            }
            Stmt::While { cond, body } => {
                self.expr(cond);
                self.block(body);
            }
            Stmt::For {
                init,
                cond,
                step,
                body,
            } => {
                self.scopes.push(vec![]);
                if let Some(i) = init {
                    self.stmt(i);
                }
                for e in cond.iter().chain(step) {
                    self.expr(e);
                }
                self.block(body);
                self.scopes.pop();
            }
            Stmt::Return { value, .. } => {
                if let Some(e) = value {
                    self.expr(e);
                }
            }
            Stmt::Break(_) | Stmt::Continue(_) => {}
            Stmt::Throw { value, .. } => {
                if let Some(e) = value {
                    self.expr(e);
                }
            }
            Stmt::Try {
                body,
                catches,
                finally,
                ..
            } => {
                self.block(body);
                for c in catches {
                    self.scopes.push(vec![]);
                    if let Some(n) = &c.name {
                        self.declare(n, c.pos);
                    }
                    if let Some(f) = &c.filter {
                        self.expr(f);
                    }
                    self.block(&c.body);
                    self.scopes.pop();
                }
                if let Some(f) = finally {
                    self.block(f);
                }
            }
            Stmt::Block(b) => self.block(b),
            Stmt::Using { name, init, body, pos, .. } => {
                self.expr(init);
                self.scopes.push(vec![]);
                self.declare(name, *pos);
                self.block(body);
                self.scopes.pop();
            }
            Stmt::Foreach {
                name,
                iter,
                body,
                pos,
                ..
            } => {
                self.expr(iter);
                self.scopes.push(vec![]);
                self.declare(name, *pos);
                self.block(body);
                self.scopes.pop();
            }
            // the labels are constants
            Stmt::Switch {
                value, sections, ..
            } => {
                self.expr(value);
                sections.iter().for_each(|s| self.block(&s.body));
            }
        }
    }

    fn expr(&mut self, e: &Expr) {
        match &e.kind {
            ExprKind::Name(n) => self.use_name(n),
            ExprKind::Field(a, _)
            | ExprKind::TypeArgs(a, _)
            | ExprKind::Unary(_, a)
            | ExprKind::Is(a, _)
            | ExprKind::As(a, _)
            | ExprKind::Cast(_, a)
            | ExprKind::Named(_, a)
            | ExprKind::NullCond(a)
            | ExprKind::NullCheck(a)
            | ExprKind::Await(a)
            | ExprKind::IncDec(a, _, _) => self.expr(a),
            ExprKind::Index(a, b)
            | ExprKind::Binary(_, a, b)
            | ExprKind::Assign(a, _, b)
            | ExprKind::CoalesceAssign(a, b)
            | ExprKind::Coalesce(a, b) => {
                self.expr(a);
                self.expr(b);
            }
            ExprKind::Cond(a, b, c) => {
                self.expr(a);
                self.expr(b);
                self.expr(c);
            }
            ExprKind::Switch(a, arms) => {
                self.expr(a);
                arms.iter().for_each(|x| self.expr(&x.value));
            }
            ExprKind::Call(c, args) => {
                self.expr(c);
                args.iter().for_each(|a| self.expr(a));
            }
            ExprKind::New(_, args) | ExprKind::Interp(args) => {
                args.iter().for_each(|a| self.expr(a))
            }
            ExprKind::NewArray { len, init, .. } => {
                if let Some(l) = len {
                    self.expr(l);
                }
                init.iter().flatten().for_each(|a| self.expr(a));
            }
            ExprKind::Lambda(l) => {
                self.depth += 1;
                self.scopes.push(vec![]);
                for p in &l.params {
                    self.declare(&p.name, p.pos);
                }
                match &l.body {
                    LambdaBody::Expr(b) => self.expr(b),
                    LambdaBody::Block(b) => self.block(b),
                }
                self.scopes.pop();
                self.depth -= 1;
            }
            ExprKind::Int(_)
            | ExprKind::Float(_)
            | ExprKind::Char(_)
            | ExprKind::Str(_)
            | ExprKind::Bool(_)
            | ExprKind::Null
            | ExprKind::This
            | ExprKind::Default(_)
            | ExprKind::Base => {}
        }
    }
}

/// The framework class of a primitive type's name (`int` → `Ferrite.Int`):
/// its static methods are the type's (`int.Parse`, `s.Trim()`).
fn prim_class_name(name: &str) -> Option<&'static str> {
    Some(match name {
        "int" => "Ferrite.Int",
        "float" => "Ferrite.Float",
        "bool" => "Ferrite.Bool",
        "char" => "Ferrite.Char",
        "byte" => "Ferrite.Byte",
        "string" => "Ferrite.String",
        _ => return None,
    })
}

/// The instruction reading an element of an array of `elem`s (of a type
/// parameter's: the loader's choice by its argument's shape, from the
/// destination's kind).
fn get_op(elem: Ty) -> u8 {
    match elem {
        Ty::Byte => op::BGET,
        Ty::Param(..) => op::AGET_P,
        _ => op::AGET,
    }
}

/// The instruction writing an element of an array of `elem`s (a type
/// parameter's: by the value's register's kind).
fn put_op(elem: Ty) -> u8 {
    match elem {
        Ty::Byte => op::BPUT,
        Ty::Param(..) => op::APUT_P,
        _ => op::APUT,
    }
}
