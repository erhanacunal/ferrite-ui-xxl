//! Type checking and code generation: AST → `ferrite_format::Module`.
//!
//! Registers: parameters first, then locals and temporaries. Each register
//! has one kind (primitive / reference) for the whole method; freed ones are
//! reused only by the same kind, so the method's GC map is one bitmap.

use std::collections::HashMap;

use ferrite_format::module::{NONE, flags};
use ferrite_format::op;
use ferrite_format::{ClassDef, FieldDef, Kind, MethodDef, Module};

use crate::ast::*;
use crate::{Diag, Pos};

type R<T> = Result<T, Diag>;

const MAX_REGS: usize = 256;

/// A checked type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ty {
    Void,
    Int,
    Bool,
    /// the type of `null`
    Null,
    Class(usize),
}

impl Ty {
    fn is_ref(self) -> bool {
        matches!(self, Ty::Null | Ty::Class(_))
    }
    fn kind(self) -> Kind {
        match self {
            Ty::Void => Kind::Void,
            Ty::Int => Kind::Int,
            Ty::Bool => Kind::Bool,
            Ty::Null | Ty::Class(_) => Kind::Ref,
        }
    }
}

struct FieldInfo {
    name: String,
    ty: Ty,
    slot: u16,
    owner: usize,
    private: bool,
}

struct MethodInfo {
    class: usize,
    name: String,
    params: Vec<Ty>,
    ret: Ty,
    is_static: bool,
    is_extern: bool,
    is_ctor: bool,
    private: bool,
    pos: Pos,
}

struct ClassInfo {
    name: String,
    base: Option<usize>,
    /// all fields, inherited first; index = slot
    fields: Vec<FieldInfo>,
    /// own methods by name
    methods: HashMap<String, usize>,
    ctor: usize,
}

pub struct Gen<'a> {
    decls: &'a [ClassDecl],
    classes: Vec<ClassInfo>,
    by_name: HashMap<String, usize>,
    methods: Vec<MethodInfo>,
    /// method → (class decl, Some(index in decl.methods) / None = constructor)
    sources: Vec<(usize, Option<usize>)>,
    strings: Vec<String>,
    string_ids: HashMap<String, u32>,
}

pub fn generate(decls: &[ClassDecl], require_entry: bool) -> R<Module> {
    let mut g = Gen {
        decls,
        classes: vec![],
        by_name: HashMap::new(),
        methods: vec![],
        sources: vec![],
        strings: vec![],
        string_ids: HashMap::new(),
    };
    g.declare()?;
    let entry = match g.by_name.get("Program") {
        Some(&c) => {
            g.check_entry(c)?;
            c as u32
        }
        None if require_entry => {
            return Err(Diag::new(Pos::default(), "no `class Program` (the program's entry)"));
        }
        None => NONE,
    };
    let mut methods = Vec::with_capacity(g.methods.len());
    for mi in 0..g.methods.len() {
        methods.push(g.method(mi)?);
    }
    let classes = (0..g.classes.len()).map(|c| g.class_def(c)).collect();
    Ok(Module { strings: g.strings, classes, methods, entry })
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

    fn resolve(&self, t: &Type, pos: Pos) -> R<Ty> {
        Ok(match t {
            Type::Void => Ty::Void,
            Type::Int => Ty::Int,
            Type::Bool => Ty::Bool,
            Type::Class(n) => match self.by_name.get(n) {
                Some(&c) => Ty::Class(c),
                None => return Err(Diag::new(pos, format!("unknown type `{n}`"))),
            },
        })
    }

    fn ty_name(&self, t: Ty) -> String {
        match t {
            Ty::Void => "void".into(),
            Ty::Int => "int".into(),
            Ty::Bool => "bool".into(),
            Ty::Null => "null".into(),
            Ty::Class(c) => self.classes[c].name.clone(),
        }
    }

    fn is_subclass(&self, mut c: usize, of: usize) -> bool {
        loop {
            if c == of {
                return true;
            }
            match self.classes[c].base {
                Some(b) => c = b,
                None => return false,
            }
        }
    }

    /// Can a value of type `from` be stored where `to` is expected?
    fn assignable(&self, from: Ty, to: Ty) -> bool {
        match (from, to) {
            (Ty::Null, Ty::Class(_)) => true,
            (Ty::Class(a), Ty::Class(b)) => self.is_subclass(a, b),
            _ => from == to && from != Ty::Void,
        }
    }

    fn expect_ty(&self, got: Ty, want: Ty, pos: Pos) -> R<()> {
        if self.assignable(got, want) {
            Ok(())
        } else {
            Err(Diag::new(pos, format!("expected `{}`, found `{}`", self.ty_name(want), self.ty_name(got))))
        }
    }

    // --- declarations ---

    /// Order classes so a base comes before its subclasses, then lay out
    /// fields and collect method signatures.
    fn declare(&mut self) -> R<()> {
        let mut index: HashMap<&str, usize> = HashMap::new();
        for (i, d) in self.decls.iter().enumerate() {
            if index.insert(&d.name, i).is_some() {
                return Err(Diag::new(d.pos, format!("class `{}` is declared twice", d.name)));
            }
        }
        // topological order by base
        let mut order: Vec<usize> = Vec::new();
        let mut state = vec![0u8; self.decls.len()]; // 0 new, 1 visiting, 2 done
        fn visit(
            i: usize,
            decls: &[ClassDecl],
            index: &HashMap<&str, usize>,
            state: &mut [u8],
            order: &mut Vec<usize>,
        ) -> R<()> {
            match state[i] {
                2 => return Ok(()),
                1 => return Err(Diag::new(decls[i].pos, format!("class `{}` inherits from itself", decls[i].name))),
                _ => {}
            }
            state[i] = 1;
            if let Some(b) = &decls[i].base {
                let Some(&bi) = index.get(b.as_str()) else {
                    return Err(Diag::new(decls[i].pos, format!("unknown base class `{b}`")));
                };
                visit(bi, decls, index, state, order)?;
            }
            state[i] = 2;
            order.push(i);
            Ok(())
        }
        for i in 0..self.decls.len() {
            visit(i, self.decls, &index, &mut state, &mut order)?;
        }
        let mut decl_class = vec![0; self.decls.len()];
        for (c, &d) in order.iter().enumerate() {
            decl_class[d] = c;
            self.by_name.insert(self.decls[d].name.clone(), c);
        }
        for &d in &order {
            let decl = &self.decls[d];
            let c = self.classes.len();
            let base = decl.base.as_ref().map(|b| self.by_name[b]);
            let mut fields: Vec<FieldInfo> = match base {
                Some(b) => self.classes[b]
                    .fields
                    .iter()
                    .map(|f| FieldInfo { name: f.name.clone(), ..*f })
                    .collect(),
                None => vec![],
            };
            for f in &decl.fields {
                if f.mods.is_static {
                    return Err(Diag::new(
                        f.pos,
                        "static fields are not allowed (no global state): keep it in an object",
                    ));
                }
                if fields.iter().any(|x| x.name == f.name) {
                    return Err(Diag::new(f.pos, format!("field `{}` is already declared", f.name)));
                }
                let ty = self.resolve(&f.ty, f.pos)?;
                if ty == Ty::Void {
                    return Err(Diag::new(f.pos, "a field can't be `void`"));
                }
                let slot = fields.len() as u16;
                fields.push(FieldInfo { name: f.name.clone(), ty, slot, owner: c, private: f.mods.is_private });
            }
            self.classes.push(ClassInfo {
                name: decl.name.clone(),
                base,
                fields,
                methods: HashMap::new(),
                ctor: 0,
            });
            // constructor (implicit when absent)
            if decl.ctors.len() > 1 {
                return Err(Diag::new(decl.ctors[1].pos, "only one constructor per class (no overloading yet)"));
            }
            let (params, pos, private) = match decl.ctors.first() {
                Some(k) => (self.params(&k.params)?, k.pos, k.mods.is_private),
                None => (vec![], decl.pos, false),
            };
            self.classes[c].ctor = self.methods.len();
            self.sources.push((d, None));
            self.methods.push(MethodInfo {
                class: c,
                name: ".ctor".into(),
                params,
                ret: Ty::Void,
                is_static: false,
                is_extern: false,
                is_ctor: true,
                private,
                pos,
            });
            for (k, m) in decl.methods.iter().enumerate() {
                if m.mods.is_extern != m.body.is_none() {
                    return Err(Diag::new(m.pos, "an `extern` method has no body, others need one"));
                }
                if self.lookup_method(c, &m.name).is_some() {
                    return Err(Diag::new(
                        m.pos,
                        format!("method `{}` is already declared (no overloading or overriding yet)", m.name),
                    ));
                }
                let mi = self.methods.len();
                self.classes[c].methods.insert(m.name.clone(), mi);
                self.sources.push((d, Some(k)));
                let params = self.params(&m.params)?;
                let ret = self.resolve(&m.ret, m.pos)?;
                self.methods.push(MethodInfo {
                    class: c,
                    name: m.name.clone(),
                    params,
                    ret,
                    is_static: m.mods.is_static,
                    is_extern: m.mods.is_extern,
                    is_ctor: false,
                    private: m.mods.is_private,
                    pos: m.pos,
                });
            }
        }
        let _ = decl_class;
        if self.methods.len() > u16::MAX as usize || self.classes.len() > u16::MAX as usize {
            return Err(Diag::new(Pos::default(), "too many classes or methods"));
        }
        Ok(())
    }

    fn params(&self, ps: &[Param]) -> R<Vec<Ty>> {
        let mut out = vec![];
        for (i, p) in ps.iter().enumerate() {
            if ps[..i].iter().any(|q| q.name == p.name) {
                return Err(Diag::new(p.pos, format!("parameter `{}` is declared twice", p.name)));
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
        let pos = self.decls.iter().find(|d| d.name == "Program").unwrap().pos;
        let main = self.classes[c].methods.get("Main").map(|&m| &self.methods[m]);
        match main {
            Some(m) if !m.is_static && m.params.is_empty() && m.ret == Ty::Void => {}
            _ => return Err(Diag::new(pos, "`Program` needs an instance method `void Main()`")),
        }
        if !self.methods[self.classes[c].ctor].params.is_empty() {
            return Err(Diag::new(pos, "`Program`'s constructor can't take parameters"));
        }
        Ok(())
    }

    fn lookup_method(&self, mut c: usize, name: &str) -> Option<usize> {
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
        let info = &self.classes[c];
        let super_class = info.base.map_or(NONE, |b| b as u32);
        let own: Vec<(String, Ty)> =
            info.fields.iter().filter(|f| f.owner == c).map(|f| (f.name.clone(), f.ty)).collect();
        let fields = own
            .into_iter()
            .map(|(n, ty)| FieldDef {
                name: self.intern(&n),
                kind: ty.kind(),
                class: match ty {
                    Ty::Class(k) => k as u32,
                    _ => NONE,
                },
            })
            .collect();
        ClassDef { name, super_class, fields }
    }

    // --- methods ---

    fn method(&mut self, mi: usize) -> R<MethodDef> {
        let info = &self.methods[mi];
        let (class, is_static, ret) = (info.class, info.is_static, info.ret);
        let mut params: Vec<Kind> = vec![];
        if !is_static {
            params.push(Kind::Ref);
        }
        params.extend(info.params.iter().map(|t| t.kind()));
        let mut f = flags::STATIC * is_static as u16;
        if info.is_extern {
            f |= flags::NATIVE;
        }
        if info.is_ctor {
            f |= flags::CTOR;
        }
        let name = info.name.clone();
        let def_base = MethodDef {
            class: class as u32,
            name: self.intern(&name),
            flags: f,
            ret: ret.kind(),
            params,
            regs: 0,
            ref_regs: vec![],
            code: vec![],
        };
        if self.methods[mi].is_extern {
            let n = def_base.params.len();
            let mut refs = vec![0u8; n.div_ceil(8)];
            for (i, k) in def_base.params.iter().enumerate() {
                if *k == Kind::Ref {
                    refs[i / 8] |= 1 << (i % 8);
                }
            }
            return Ok(MethodDef { regs: n as u16, ref_regs: refs, ..def_base });
        }
        let (d, k) = self.sources[mi];
        let decl = &self.decls[d];
        let mut fx = Fx::new(class, is_static, ret);
        if !is_static {
            fx.alloc(true, Pos::default())?; // this = r0
        }
        let (body, param_decls): (&Block, &[Param]) = match k {
            Some(k) => (decl.methods[k].body.as_ref().unwrap(), &decl.methods[k].params),
            None => match decl.ctors.first() {
                Some(c) => (c.body.as_ref().unwrap(), &c.params),
                None => (&EMPTY, &[]),
            },
        };
        fx.scopes.push(vec![]);
        for (p, &t) in param_decls.iter().zip(&self.methods[mi].params.clone()) {
            let r = fx.alloc(t.is_ref(), p.pos)?;
            fx.scopes.last_mut().unwrap().push((p.name.clone(), Local { reg: r, ty: t }));
        }
        if self.methods[mi].is_ctor {
            self.ctor_prologue(&mut fx, class)?;
        }
        self.block(&mut fx, body)?;
        if ret == Ty::Void {
            fx.emit(&[op::RET_VOID]);
        } else if !always_returns(body) {
            return Err(Diag::new(self.methods[mi].pos, "not all code paths return a value"));
        } else if fx.needs_tail() {
            // only reachable by the verifier's eyes: keep code from running off the end
            let r = fx.temp(ret.is_ref(), Pos::default())?;
            fx.emit_ri(op::CONST, r, 0);
            fx.emit(&[op::RET, r]);
        }
        fx.patch()?;
        let regs = fx.kinds.len();
        let mut ref_regs = vec![0u8; regs.div_ceil(8)];
        for (r, &is_ref) in fx.kinds.iter().enumerate() {
            if is_ref {
                ref_regs[r / 8] |= 1 << (r % 8);
            }
        }
        Ok(MethodDef { regs: regs as u16, ref_regs, code: fx.code, ..def_base })
    }

    /// The base class's constructor (no arguments), then this class's field
    /// initializers.
    fn ctor_prologue(&mut self, fx: &mut Fx, class: usize) -> R<()> {
        if let Some(b) = self.classes[class].base {
            let bc = self.classes[b].ctor;
            if !self.methods[bc].params.is_empty() {
                return Err(Diag::new(
                    self.methods[self.classes[class].ctor].pos,
                    format!("base class `{}` needs constructor arguments (`: base(...)` comes later)", self.classes[b].name),
                ));
            }
            let first = fx.block_regs(&[true], Pos::default())?;
            fx.emit(&[op::MOV, first, 0]);
            fx.emit_call(bc, first, 1);
            fx.free_block(first, 1);
        }
        let decl = self.decls.iter().find(|d| d.name == self.classes[class].name).unwrap();
        for fd in &decl.fields {
            if let Some(init) = &fd.init {
                let f = self.classes[class].fields.iter().position(|f| f.name == fd.name).unwrap();
                let (fty, slot) = (self.classes[class].fields[f].ty, self.classes[class].fields[f].slot);
                let v = self.expr(fx, init)?;
                self.expect_ty(v.ty, fty, init.pos)?;
                fx.emit_rrf(op::PUTF, v.reg, 0, slot);
                fx.release(v);
            }
        }
        Ok(())
    }

    // --- statements ---

    fn block(&mut self, fx: &mut Fx, b: &Block) -> R<()> {
        fx.scopes.push(vec![]);
        for s in b {
            self.stmt(fx, s)?;
        }
        for (_, l) in fx.scopes.pop().unwrap() {
            fx.free(l.reg);
        }
        Ok(())
    }

    fn stmt(&mut self, fx: &mut Fx, s: &Stmt) -> R<()> {
        match s {
            Stmt::Local { name, ty, init, pos } => {
                if fx.find(name).is_some() {
                    return Err(Diag::new(*pos, format!("`{name}` is already declared here")));
                }
                let declared = match ty {
                    Some(t) => Some(self.resolve(t, *pos)?),
                    None => None,
                };
                let ty = match (declared, init) {
                    (Some(Ty::Void), _) => return Err(Diag::new(*pos, "a variable can't be `void`")),
                    (Some(t), Some(e)) => {
                        let r = fx.alloc(t.is_ref(), *pos)?;
                        let v = self.expr_to(fx, e, r)?;
                        self.expect_ty(v, t, e.pos)?;
                        fx.scopes.last_mut().unwrap().push((name.clone(), Local { reg: r, ty: t }));
                        return Ok(());
                    }
                    (Some(t), None) => t,
                    (None, Some(e)) => {
                        let v = self.expr(fx, e)?;
                        if matches!(v.ty, Ty::Void | Ty::Null) {
                            return Err(Diag::new(*pos, "can't infer a type for `var` from this"));
                        }
                        let r = fx.alloc(v.ty.is_ref(), *pos)?;
                        fx.mov(r, v.reg);
                        fx.release(v);
                        fx.scopes.last_mut().unwrap().push((name.clone(), Local { reg: r, ty: v.ty }));
                        return Ok(());
                    }
                    (None, None) => return Err(Diag::new(*pos, "`var` needs an initializer")),
                };
                // declared without initializer: zero / null
                let r = fx.alloc(ty.is_ref(), *pos)?;
                fx.emit_ri(op::CONST, r, 0);
                fx.scopes.last_mut().unwrap().push((name.clone(), Local { reg: r, ty }));
            }
            Stmt::Expr(e) => {
                if !matches!(e.kind, ExprKind::Assign(..) | ExprKind::Call(..) | ExprKind::IncDec(..) | ExprKind::New(..)) {
                    return Err(Diag::new(e.pos, "only assignments, calls, `++`/`--` and `new` can be statements"));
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
            Stmt::While { cond, body } => {
                let top = fx.label();
                let end = fx.label();
                fx.bind(top);
                self.cond_jump(fx, cond, end)?;
                fx.loops.push(Loop { brk: end, cont: top });
                self.block(fx, body)?;
                fx.loops.pop();
                fx.jump(op::JMP, None, top);
                fx.bind(end);
            }
            Stmt::For { init, cond, step, body } => {
                fx.scopes.push(vec![]);
                if let Some(i) = init {
                    self.stmt(fx, i)?;
                }
                let top = fx.label();
                let cont = fx.label();
                let end = fx.label();
                fx.bind(top);
                if let Some(c) = cond {
                    self.cond_jump(fx, c, end)?;
                }
                fx.loops.push(Loop { brk: end, cont });
                self.block(fx, body)?;
                fx.loops.pop();
                fx.bind(cont);
                if let Some(s) = step {
                    let v = self.discarded(fx, s)?;
                    fx.release(v);
                }
                fx.jump(op::JMP, None, top);
                fx.bind(end);
                for (_, l) in fx.scopes.pop().unwrap() {
                    fx.free(l.reg);
                }
            }
            Stmt::Return { value, pos } => match (value, fx.ret) {
                (None, Ty::Void) => fx.emit(&[op::RET_VOID]),
                (None, _) => return Err(Diag::new(*pos, "this method must return a value")),
                (Some(e), Ty::Void) => return Err(Diag::new(e.pos, "a `void` method returns no value")),
                (Some(e), want) => {
                    let v = self.expr(fx, e)?;
                    self.expect_ty(v.ty, want, e.pos)?;
                    fx.emit(&[op::RET, v.reg]);
                    fx.release(v);
                }
            },
            Stmt::Break(pos) | Stmt::Continue(pos) => {
                let Some(l) = fx.loops.last() else {
                    return Err(Diag::new(*pos, "`break` / `continue` outside a loop"));
                };
                let target = if matches!(s, Stmt::Break(_)) { l.brk } else { l.cont };
                fx.jump(op::JMP, None, target);
            }
            Stmt::Block(b) => self.block(fx, b)?,
        }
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
            _ => {
                let v = self.expr(fx, e)?;
                self.expect_ty(v.ty, Ty::Bool, e.pos)?;
                fx.jump(op::JNZ, Some(v.reg), target);
                fx.release(v);
                Ok(())
            }
        }
    }

    // --- expressions ---

    /// Evaluate `e` into register `dst`; returns its type.
    fn expr_to(&mut self, fx: &mut Fx, e: &Expr, dst: u8) -> R<Ty> {
        let v = self.expr(fx, e)?;
        if v.ty == Ty::Void {
            return Err(Diag::new(e.pos, "this has no value (`void`)"));
        }
        if v.ty.is_ref() != fx.kinds[dst as usize] {
            return Err(Diag::new(e.pos, format!("unexpected `{}` here", self.ty_name(v.ty))));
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
                Ok(Val::fixed(Ty::Class(fx.class), 0))
            }
            ExprKind::Name(n) => {
                if let Some(l) = fx.find(n) {
                    return Ok(Val::fixed(l.ty, l.reg));
                }
                let (fty, slot) = self.this_field(fx, n, pos)?;
                let r = fx.temp(fty.is_ref(), pos)?;
                fx.emit_rrf(op::GETF, r, 0, slot);
                Ok(Val::temp(fty, r))
            }
            ExprKind::Field(obj, name) => {
                if let ExprKind::Name(cn) = &obj.kind
                    && fx.find(cn).is_none()
                    && self.by_name.contains_key(cn)
                    && !self.has_field(fx.class, cn)
                {
                    return Err(Diag::new(pos, format!("`{cn}.{name}`: classes have no static fields")));
                }
                let o = self.expr(fx, obj)?;
                let Ty::Class(c) = o.ty else {
                    return Err(Diag::new(pos, format!("`{}` has no fields", self.ty_name(o.ty))));
                };
                let (fty, slot) = self.field_of(fx, c, name, pos)?;
                fx.release(o);
                let r = fx.temp(fty.is_ref(), pos)?;
                fx.emit_rrf(op::GETF, r, o.reg, slot);
                Ok(Val::temp(fty, r))
            }
            ExprKind::Call(callee, args) => self.call(fx, callee, args, pos),
            ExprKind::New(cn, args) => {
                let Some(&c) = self.by_name.get(cn) else {
                    return Err(Diag::new(pos, format!("unknown class `{cn}`")));
                };
                let ctor = self.classes[c].ctor;
                if self.methods[ctor].private && fx.class != c {
                    return Err(Diag::new(pos, format!("`{cn}`'s constructor is private")));
                }
                let first = self.args_block(fx, ctor, args, pos, true)?;
                fx.emit_rc(op::NEW, first, c as u16);
                let argc = 1 + args.len();
                fx.emit_call(ctor, first, argc as u8);
                // keep the instance, free the argument registers
                fx.free_block(first + 1, argc - 1);
                Ok(Val::temp(Ty::Class(c), first))
            }
            ExprKind::Binary(op_, a, b) => self.binary(fx, *op_, a, b, pos),
            ExprKind::Unary(u, a) => {
                let v = self.expr(fx, a)?;
                let (want, code) = match u {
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
            ExprKind::Cond(c, a, b) => {
                let else_l = fx.label();
                let end = fx.label();
                self.cond_jump(fx, c, else_l)?;
                let va = self.expr(fx, a)?;
                if va.ty == Ty::Void {
                    return Err(Diag::new(a.pos, "this has no value (`void`)"));
                }
                let r = fx.temp(va.ty.is_ref(), pos)?;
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
                    return Err(Diag::new(pos, format!(
                        "`?:` branches differ: `{}` and `{}`", self.ty_name(va.ty), self.ty_name(vb.ty))));
                };
                fx.mov(r, vb.reg);
                fx.release(vb);
                fx.bind(end);
                Ok(Val::temp(ty, r))
            }
            ExprKind::Assign(target, op_, value) => self.assign(fx, target, *op_, value, pos),
            ExprKind::IncDec(target, d, prefix) => self.inc_dec(fx, target, *d, *prefix, pos),
        }
    }

    fn has_field(&self, c: usize, name: &str) -> bool {
        self.classes[c].fields.iter().any(|f| f.name == name)
    }

    /// Field `name` of class `c` as seen from the current method.
    fn field_of(&self, fx: &Fx, c: usize, name: &str, pos: Pos) -> R<(Ty, u16)> {
        let Some(f) = self.classes[c].fields.iter().find(|f| f.name == name) else {
            return Err(Diag::new(pos, format!("`{}` has no field `{name}`", self.classes[c].name)));
        };
        if f.private && f.owner != fx.class {
            return Err(Diag::new(pos, format!("field `{name}` is private")));
        }
        Ok((f.ty, f.slot))
    }

    /// A bare name that isn't a local: a field of `this`.
    fn this_field(&self, fx: &Fx, n: &str, pos: Pos) -> R<(Ty, u16)> {
        if !self.has_field(fx.class, n) {
            return Err(Diag::new(pos, format!("unknown name `{n}`")));
        }
        if fx.is_static {
            return Err(Diag::new(pos, format!("field `{n}` used in a static method")));
        }
        self.field_of(fx, fx.class, n, pos)
    }

    /// Evaluate arguments into a fresh block of registers (the receiver slot
    /// first for instance methods; `receiver_slot` reserves it unfilled).
    fn args_block(&mut self, fx: &mut Fx, mi: usize, args: &[Expr], pos: Pos, receiver_slot: bool) -> R<u8> {
        let m = &self.methods[mi];
        if args.len() != m.params.len() {
            return Err(Diag::new(pos, format!(
                "`{}` takes {} argument(s), given {}", m.name, m.params.len(), args.len())));
        }
        let params = m.params.clone();
        let mut kinds: Vec<bool> = vec![];
        if receiver_slot {
            kinds.push(true);
        }
        kinds.extend(params.iter().map(|t| t.is_ref()));
        let first = fx.block_regs(&kinds, pos)?;
        let skip = receiver_slot as u8;
        for (i, (a, &t)) in args.iter().zip(&params).enumerate() {
            let got = self.expr_to(fx, a, first + skip + i as u8)?;
            self.expect_ty(got, t, a.pos)?;
        }
        Ok(first)
    }

    fn call(&mut self, fx: &mut Fx, callee: &Expr, args: &[Expr], pos: Pos) -> R<Val> {
        // Resolve: (method, receiver expression or None = this / static)
        enum Recv<'e> {
            This,
            Static,
            Expr(&'e Expr),
        }
        let (mi, recv) = match &callee.kind {
            ExprKind::Name(n) => {
                let Some(mi) = self.lookup_method(fx.class, n) else {
                    return Err(Diag::new(pos, format!("unknown method `{n}`")));
                };
                let recv = if self.methods[mi].is_static { Recv::Static } else { Recv::This };
                (mi, recv)
            }
            ExprKind::Field(obj, n) => {
                let static_class = match &obj.kind {
                    ExprKind::Name(cn) if fx.find(cn).is_none() && !self.has_field(fx.class, cn) => {
                        self.by_name.get(cn).copied()
                    }
                    _ => None,
                };
                if let Some(c) = static_class {
                    let Some(mi) = self.lookup_method(c, n) else {
                        return Err(Diag::new(pos, format!("`{}` has no method `{n}`", self.classes[c].name)));
                    };
                    if !self.methods[mi].is_static {
                        return Err(Diag::new(pos, format!("`{n}` is an instance method: call it on an object")));
                    }
                    (mi, Recv::Static)
                } else {
                    (usize::MAX, Recv::Expr(obj))
                }
            }
            _ => return Err(Diag::new(pos, "this can't be called")),
        };
        let (mi, recv_val) = match recv {
            Recv::Expr(obj) => {
                let ExprKind::Field(_, n) = &callee.kind else { unreachable!() };
                let o = self.expr(fx, obj)?;
                let Ty::Class(c) = o.ty else {
                    return Err(Diag::new(pos, format!("`{}` has no methods", self.ty_name(o.ty))));
                };
                let Some(mi) = self.lookup_method(c, n) else {
                    return Err(Diag::new(pos, format!("`{}` has no method `{n}`", self.classes[c].name)));
                };
                if self.methods[mi].is_static {
                    return Err(Diag::new(pos, format!(
                        "`{n}` is static: call it as `{}.{n}`", self.classes[self.methods[mi].class].name)));
                }
                (mi, Some(o))
            }
            Recv::This => {
                if fx.is_static {
                    return Err(Diag::new(pos, format!("instance method `{}` called from a static method", self.methods[mi].name)));
                }
                (mi, Some(Val::fixed(Ty::Class(fx.class), 0)))
            }
            Recv::Static => (mi, None),
        };
        if self.methods[mi].private && self.methods[mi].class != fx.class {
            return Err(Diag::new(pos, format!("method `{}` is private", self.methods[mi].name)));
        }
        if self.methods[mi].is_ctor {
            return Err(Diag::new(pos, "constructors are called with `new`"));
        }
        let has_recv = recv_val.is_some();
        let first = self.args_block(fx, mi, args, pos, has_recv)?;
        if let Some(o) = recv_val {
            if !(o.temp && args.is_empty() && fx.retarget(o.reg, first)) {
                fx.mov(first, o.reg);
            }
            fx.release(o);
        }
        let argc = has_recv as usize + args.len();
        fx.emit_call(mi, first, argc as u8);
        fx.free_block(first, argc);
        let ret = self.methods[mi].ret;
        if ret == Ty::Void {
            return Ok(Val { ty: Ty::Void, reg: 0, temp: false });
        }
        let r = fx.temp(ret.is_ref(), pos)?;
        fx.emit(&[op::RESULT, r]);
        Ok(Val::temp(ret, r))
    }

    fn binary(&mut self, fx: &mut Fx, o: BinOp, a: &Expr, b: &Expr, pos: Pos) -> R<Val> {
        if matches!(o, BinOp::AndAnd | BinOp::OrOr) {
            let r = fx.temp(false, pos)?;
            let end = fx.label();
            let ta = self.expr_to(fx, a, r)?;
            self.expect_ty(ta, Ty::Bool, a.pos)?;
            fx.jump(if o == BinOp::AndAnd { op::JZ } else { op::JNZ }, Some(r), end);
            let tb = self.expr_to(fx, b, r)?;
            self.expect_ty(tb, Ty::Bool, b.pos)?;
            fx.bind(end);
            return Ok(Val::temp(Ty::Bool, r));
        }
        let va = self.expr(fx, a)?;
        let va = fx.stabilize(va, b, pos)?;
        let vb = self.expr(fx, b)?;
        let (code, ty) = match o {
            BinOp::Eq | BinOp::Ne => {
                let ok = (va.ty == vb.ty && va.ty != Ty::Void)
                    || (va.ty.is_ref() && vb.ty.is_ref()
                        && (self.assignable(va.ty, vb.ty) || self.assignable(vb.ty, va.ty)));
                if !ok {
                    return Err(Diag::new(pos, format!(
                        "can't compare `{}` with `{}`", self.ty_name(va.ty), self.ty_name(vb.ty))));
                }
                (if o == BinOp::Eq { op::EQ } else { op::NE }, Ty::Bool)
            }
            _ => {
                self.expect_ty(va.ty, Ty::Int, a.pos)?;
                self.expect_ty(vb.ty, Ty::Int, b.pos)?;
                arith(o)
            }
        };
        fx.release(vb);
        fx.release(va);
        let r = fx.temp(false, pos)?;
        fx.emit(&[code, r, va.reg, vb.reg]);
        Ok(Val::temp(ty, r))
    }

    fn assign(&mut self, fx: &mut Fx, target: &Expr, o: Option<BinOp>, value: &Expr, pos: Pos) -> R<Val> {
        if let Some(BinOp::AndAnd | BinOp::OrOr) = o {
            unreachable!("not a compound operator");
        }
        match &target.kind {
            ExprKind::Name(n) if fx.find(n).is_some() => {
                let l = fx.find(n).unwrap();
                match o {
                    None => {
                        let t = self.expr_to(fx, value, l.reg)?;
                        self.expect_ty(t, l.ty, value.pos)?;
                    }
                    Some(o) => {
                        self.expect_ty(l.ty, Ty::Int, target.pos)?;
                        let v = self.expr(fx, value)?;
                        self.expect_ty(v.ty, Ty::Int, value.pos)?;
                        fx.emit(&[arith(o).0, l.reg, l.reg, v.reg]);
                        fx.release(v);
                    }
                }
                Ok(Val::fixed(l.ty, l.reg))
            }
            ExprKind::Name(_) | ExprKind::Field(..) => {
                let (obj, fty, slot) = self.field_target(fx, target)?;
                let r = fx.temp(fty.is_ref(), pos)?;
                match o {
                    None => {
                        let t = self.expr_to(fx, value, r)?;
                        self.expect_ty(t, fty, value.pos)?;
                    }
                    Some(o) => {
                        self.expect_ty(fty, Ty::Int, target.pos)?;
                        fx.emit_rrf(op::GETF, r, obj.reg, slot);
                        let v = self.expr(fx, value)?;
                        self.expect_ty(v.ty, Ty::Int, value.pos)?;
                        fx.emit(&[arith(o).0, r, r, v.reg]);
                        fx.release(v);
                    }
                }
                fx.emit_rrf(op::PUTF, r, obj.reg, slot);
                fx.release(obj);
                Ok(Val::temp(fty, r))
            }
            _ => Err(Diag::new(target.pos, "can't assign to this")),
        }
    }

    /// The object and slot an assignment to a field writes.
    fn field_target(&mut self, fx: &mut Fx, target: &Expr) -> R<(Val, Ty, u16)> {
        match &target.kind {
            ExprKind::Name(n) => {
                let (t, s) = self.this_field(fx, n, target.pos)?;
                Ok((Val::fixed(Ty::Class(fx.class), 0), t, s))
            }
            ExprKind::Field(obj, n) => {
                let o = self.expr(fx, obj)?;
                let Ty::Class(c) = o.ty else {
                    return Err(Diag::new(target.pos, format!("`{}` has no fields", self.ty_name(o.ty))));
                };
                let (t, s) = self.field_of(fx, c, n, target.pos)?;
                // the value is evaluated next: keep the object in a temp
                let o = fx.copy_to_temp(o, target.pos)?;
                Ok((o, t, s))
            }
            _ => unreachable!(),
        }
    }

    fn inc_dec(&mut self, fx: &mut Fx, target: &Expr, d: i32, prefix: bool, pos: Pos) -> R<Val> {
        let one = fx.temp(false, pos)?;
        fx.emit_ri(op::CONST, one, d);
        let result = match &target.kind {
            ExprKind::Name(n) if fx.find(n).is_some() => {
                let l = fx.find(n).unwrap();
                self.expect_ty(l.ty, Ty::Int, target.pos)?;
                if prefix {
                    fx.emit(&[op::ADD, l.reg, l.reg, one]);
                    Val::fixed(Ty::Int, l.reg)
                } else {
                    let old = fx.temp(false, pos)?;
                    fx.mov(old, l.reg);
                    fx.emit(&[op::ADD, l.reg, l.reg, one]);
                    Val::temp(Ty::Int, old)
                }
            }
            ExprKind::Name(_) | ExprKind::Field(..) => {
                let (obj, fty, slot) = self.field_target(fx, target)?;
                self.expect_ty(fty, Ty::Int, target.pos)?;
                let cur = fx.temp(false, pos)?;
                fx.emit_rrf(op::GETF, cur, obj.reg, slot);
                let newv = fx.temp(false, pos)?;
                fx.emit(&[op::ADD, newv, cur, one]);
                fx.emit_rrf(op::PUTF, newv, obj.reg, slot);
                fx.release(obj);
                if prefix {
                    fx.free(cur);
                    Val::temp(Ty::Int, newv)
                } else {
                    fx.free(newv);
                    Val::temp(Ty::Int, cur)
                }
            }
            _ => return Err(Diag::new(target.pos, "`++` / `--` need a variable or a field")),
        };
        fx.free(one);
        Ok(result)
    }
}

static EMPTY: Block = Vec::new();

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

/// Does every path through `b` end in `return`?
fn always_returns(b: &Block) -> bool {
    b.iter().any(|s| match s {
        Stmt::Return { .. } => true,
        Stmt::Block(b) => always_returns(b),
        Stmt::If { then, els: Some(els), .. } => always_returns(then) && always_returns(els),
        Stmt::While { cond, body } => is_true(cond) && !breaks(body),
        Stmt::For { cond: None, body, .. } => !breaks(body),
        _ => false,
    })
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
        _ => false, // nested loops own their breaks
    })
}

#[derive(Clone, Copy)]
struct Local {
    reg: u8,
    ty: Ty,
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
        Val { ty, reg, temp: true }
    }
    fn fixed(ty: Ty, reg: u8) -> Val {
        Val { ty, reg, temp: false }
    }
}

struct Loop {
    brk: usize,
    cont: usize,
}

/// Per-method code generation state.
struct Fx {
    class: usize,
    is_static: bool,
    ret: Ty,
    code: Vec<u8>,
    /// per register: holds references
    kinds: Vec<bool>,
    free_prim: Vec<u8>,
    free_ref: Vec<u8>,
    scopes: Vec<Vec<(String, Local)>>,
    loops: Vec<Loop>,
    labels: Vec<Option<usize>>,
    patches: Vec<(usize, usize)>,
    /// start of the last instruction
    last: usize,
}

impl Fx {
    fn new(class: usize, is_static: bool, ret: Ty) -> Fx {
        Fx {
            class,
            is_static,
            ret,
            code: vec![],
            kinds: vec![],
            free_prim: vec![],
            free_ref: vec![],
            scopes: vec![],
            loops: vec![],
            labels: vec![],
            patches: vec![],
            last: usize::MAX,
        }
    }

    fn find(&self, name: &str) -> Option<Local> {
        self.scopes.iter().rev().flat_map(|s| s.iter().rev()).find(|(n, _)| n == name).map(|(_, l)| *l)
    }

    fn new_reg(&mut self, is_ref: bool, pos: Pos) -> R<u8> {
        if self.kinds.len() >= MAX_REGS {
            return Err(Diag::new(pos, "method too large (over 256 registers)"));
        }
        self.kinds.push(is_ref);
        Ok((self.kinds.len() - 1) as u8)
    }

    /// A register of the given kind (a freed one if any).
    fn alloc(&mut self, is_ref: bool, pos: Pos) -> R<u8> {
        let pool = if is_ref { &mut self.free_ref } else { &mut self.free_prim };
        match pool.pop() {
            Some(r) => Ok(r),
            None => self.new_reg(is_ref, pos),
        }
    }

    fn temp(&mut self, is_ref: bool, pos: Pos) -> R<u8> {
        self.alloc(is_ref, pos)
    }

    fn free(&mut self, r: u8) {
        if self.kinds[r as usize] {
            self.free_ref.push(r);
        } else {
            self.free_prim.push(r);
        }
    }

    fn release(&mut self, v: Val) {
        if v.temp && v.ty != Ty::Void {
            self.free(v.reg);
        }
    }

    /// Consecutive registers of the given kinds (a call's arguments): a run of
    /// free ones if there is one, else new ones at the end.
    fn block_regs(&mut self, kinds: &[bool], pos: Pos) -> R<u8> {
        let n = kinds.len();
        if n == 0 {
            return Ok(self.kinds.len().min(MAX_REGS - 1) as u8);
        }
        let is_free = |fx: &Fx, r: usize| {
            let pool = if fx.kinds[r] { &fx.free_ref } else { &fx.free_prim };
            pool.contains(&(r as u8))
        };
        'start: for s in 0..self.kinds.len().saturating_sub(n - 1) {
            for (i, &k) in kinds.iter().enumerate() {
                if self.kinds[s + i] != k || !is_free(self, s + i) {
                    continue 'start;
                }
            }
            for i in 0..n {
                let r = (s + i) as u8;
                self.free_ref.retain(|&x| x != r);
                self.free_prim.retain(|&x| x != r);
            }
            return Ok(s as u8);
        }
        let first = self.kinds.len();
        for &k in kinds {
            self.new_reg(k, pos)?;
        }
        Ok(first as u8)
    }

    fn free_block(&mut self, first: u8, n: usize) {
        for r in first as usize..first as usize + n {
            self.free(r as u8);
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
        let r = self.temp(v.ty.is_ref(), pos)?;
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
        let writes_a = matches!(
            o,
            op::MOV | op::CONST | op::RESULT | op::NEW | op::GETF | op::NEG | op::NOT | op::INV
        ) || (op::ADD..=op::USHR).contains(&o)
            || (op::EQ..=op::GE).contains(&o);
        if !writes_a || self.code[self.last + 1] != src {
            return false;
        }
        self.code[self.last + 1] = dst;
        true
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

    fn emit_rrf(&mut self, o: u8, a: u8, b: u8, slot: u16) {
        self.last = self.code.len();
        self.code.extend_from_slice(&[o, a, b]);
        self.code.extend_from_slice(&slot.to_le_bytes());
    }

    fn emit_call(&mut self, mi: usize, first: u8, argc: u8) {
        self.last = self.code.len();
        self.code.push(op::CALL);
        self.code.extend_from_slice(&(mi as u16).to_le_bytes());
        self.code.extend_from_slice(&[first, argc]);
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
            pc += op::info(last).map_or(1, |(f, _)| f.size());
        }
        matches!(last, op::RET | op::RET_VOID | op::JMP)
    }

    fn patch(&mut self) -> R<()> {
        if self.code.len() > u16::MAX as usize {
            return Err(Diag::new(Pos::default(), "method too large (over 64 KiB of code)"));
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
        ExprKind::Assign(..) | ExprKind::IncDec(..) => true,
        ExprKind::Field(a, _) | ExprKind::Unary(_, a) => writes_locals(a),
        ExprKind::Binary(_, a, b) => writes_locals(a) || writes_locals(b),
        ExprKind::Cond(a, b, c) => writes_locals(a) || writes_locals(b) || writes_locals(c),
        ExprKind::Call(c, args) => writes_locals(c) || args.iter().any(writes_locals),
        ExprKind::New(_, args) => args.iter().any(writes_locals),
        _ => false,
    }
}
