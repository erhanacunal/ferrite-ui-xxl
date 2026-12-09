//! Recursive-descent parser (C#-like syntax, docs/language.md).

use crate::ast::*;
use crate::lexer::{Piece, Tok, Token};
use crate::{Diag, Pos};

pub struct Parser {
    toks: Vec<Token>,
    at: usize,
    /// `lock` statements so far: each one's hidden local is its own
    locks: u32,
    /// inside a `lock`'s body (a lambda's body is outside): no `await` there
    in_lock: u32,
    /// the errors it went on after (`failed`)
    errors: Vec<Diag>,
}

type R<T> = Result<T, Diag>;

impl Parser {
    pub fn new(toks: Vec<Token>) -> Parser {
        Parser { toks, at: 0, locks: 0, in_lock: 0, errors: Vec::new() }
    }

    /// The file, and every error in it: after one, it goes on at the next
    /// statement or member (`skip`).
    pub fn unit_all(mut self) -> (Unit, Vec<Diag>) {
        let u = self.unit();
        let mut errors = core::mem::take(&mut self.errors);
        match u {
            Ok(u) => (u, errors),
            Err(d) => {
                errors.push(d);
                (Unit::default(), errors)
            }
        }
    }

    /// Error `d` noted, to go on after it; past `MAX_ERRORS`, the end.
    fn failed(&mut self, d: Diag) -> R<()> {
        if self.errors.len() + 1 >= crate::MAX_ERRORS {
            return Err(d);
        }
        self.errors.push(d);
        Ok(())
    }

    /// After an error in what started at token `at`: from there to its end, a `;` or
    /// a `{ }` (and an `else`, `catch` or `finally` after it), or to the `}` around it
    /// (not taken).
    fn skip(&mut self, at: usize) {
        self.at = at;
        let mut depth = 0u32;
        loop {
            match self.peek() {
                Tok::Eof => return,
                Tok::Sym(";") if depth == 0 => {
                    self.bump();
                    return;
                }
                Tok::Sym("{") => depth += 1,
                Tok::Sym("}") if depth == 0 => return,
                Tok::Sym("}") => {
                    depth -= 1;
                    if depth == 0 {
                        self.bump();
                        if !matches!(self.peek(), Tok::Sym("else" | "catch" | "finally")) {
                            return;
                        }
                        continue;
                    }
                }
                _ => {}
            }
            self.bump();
        }
    }

    fn peek(&self) -> &Tok {
        &self.toks[self.at].tok
    }
    fn peek_at(&self, n: usize) -> &Tok {
        &self.toks[(self.at + n).min(self.toks.len() - 1)].tok
    }
    fn pos(&self) -> Pos {
        self.toks[self.at].pos
    }
    fn bump(&mut self) -> Tok {
        let t = self.toks[self.at].tok.clone();
        if self.at + 1 < self.toks.len() {
            self.at += 1;
        }
        t
    }
    fn is(&self, s: &str) -> bool {
        matches!(self.peek(), Tok::Sym(x) if *x == s)
    }
    fn eat(&mut self, s: &str) -> bool {
        if self.is(s) {
            self.bump();
            true
        } else {
            false
        }
    }
    fn expect(&mut self, s: &str) -> R<()> {
        if self.eat(s) {
            Ok(())
        } else {
            Err(self.unexpected(&format!("`{s}`")))
        }
    }
    fn unexpected(&self, wanted: &str) -> Diag {
        let found = match self.peek() {
            Tok::Ident(n) => format!("`{n}`"),
            Tok::Int(v) => format!("`{v}`"),
            Tok::Float(v) => format!("`{v}`"),
            Tok::Char(c) => format!("`'{}'`", char::from_u32(*c).unwrap_or('?')),
            Tok::Str(s) => format!("\"{s}\""),
            Tok::Interp(_) => "an interpolated string".to_string(),
            Tok::Sym(s) => format!("`{s}`"),
            Tok::Eof => "end of file".to_string(),
        };
        Diag::new(self.pos(), format!("expected {wanted}, found {found}"))
    }
    fn ident(&mut self) -> R<String> {
        match self.peek().clone() {
            Tok::Ident(n) => {
                self.bump();
                Ok(n)
            }
            _ => Err(self.unexpected("a name")),
        }
    }

    /// A file: `using`s, an optional file-scoped `namespace`, classes.
    pub fn unit(&mut self) -> R<Unit> {
        let mut u = Unit::default();
        loop {
            if self.eat("using") {
                u.usings.push(self.qname()?);
                self.expect(";")?;
            } else if self.is("namespace") {
                let pos = self.pos();
                self.bump();
                if !u.namespace.is_empty() {
                    return Err(Diag::new(pos, "one `namespace` per file"));
                }
                u.namespace = self.qname()?;
                self.expect(";")?;
            } else {
                break;
            }
        }
        while *self.peek() != Tok::Eof {
            if self.is("using") || self.is("namespace") {
                return Err(self.unexpected("a class (`using` / `namespace` go first)"));
            }
            let pos = self.pos();
            let mods = self.mods()?;
            if mods.is_const {
                return Err(Diag::new(pos, "only a field can be `const`"));
            }
            let at = self.at;
            let c = if self.is("delegate") { self.delegate() } else { self.class(mods) };
            match c {
                Ok(c) => u.classes.push(c),
                Err(d) => {
                    self.failed(d)?;
                    self.skip(at);
                }
            }
        }
        Ok(u)
    }

    /// `A.B.C`
    fn qname(&mut self) -> R<String> {
        let mut n = self.ident()?;
        while self.is(".") && matches!(self.peek_at(1), Tok::Ident(_)) {
            self.bump();
            n.push('.');
            n.push_str(&self.ident()?);
        }
        Ok(n)
    }

    fn mods(&mut self) -> R<Mods> {
        let mut m = Mods::default();
        loop {
            if self.eat("public") || self.eat("protected") {
            } else if self.eat("private") {
                m.is_private = true;
            } else if self.eat("static") {
                m.is_static = true;
            } else if self.eat("extern") {
                m.is_extern = true;
            } else if self.eat("virtual") {
                m.is_virtual = true;
            } else if self.eat("override") {
                m.is_override = true;
            } else if self.eat("abstract") {
                m.is_abstract = true;
            } else if self.eat("event") {
                m.is_event = true;
            } else if self.eat("const") {
                m.is_const = true;
            } else if self.eat("async") {
                m.is_async = true;
            } else {
                return Ok(m);
            }
        }
    }

    fn class(&mut self, class_mods: Mods) -> R<ClassDecl> {
        let pos = self.pos();
        let is_interface = self.eat("interface");
        if !is_interface {
            self.expect("class")?;
        }
        let name = self.ident()?;
        let mut type_params = self.type_params()?;
        let mut bases = vec![];
        if self.eat(":") {
            bases.push(self.base_ty()?);
            while self.eat(",") {
                bases.push(self.base_ty()?);
            }
        }
        self.wheres(&mut type_params)?;
        self.expect("{")?;
        let mut c = ClassDecl {
            name,
            bases,
            type_params,
            is_interface,
            is_abstract: class_mods.is_abstract,
            is_delegate: false,
            fields: vec![],
            methods: vec![],
            ctors: vec![],
            pos,
        };
        while !self.eat("}") {
            if *self.peek() == Tok::Eof {
                return Err(self.unexpected("`}`"));
            }
            let at = self.at;
            if let Err(d) = self.member(&mut c, is_interface) {
                self.failed(d)?;
                self.skip(at);
            }
        }
        Ok(c)
    }

    /// A class's member (`c.name`'s), into `c`.
    fn member(&mut self, c: &mut ClassDecl, is_interface: bool) -> R<()> {
        let pos = self.pos();
        let mods = self.mods()?;
        if matches!(self.peek(), Tok::Ident(n) if *n == c.name)
            && *self.peek_at(1) == Tok::Sym("(")
        {
            if mods.is_const {
                return Err(Diag::new(pos, "only a field can be `const`"));
            }
            self.bump();
            let params = self.params()?;
            let base_args = if self.eat(":") {
                self.expect("base")?;
                Some(self.args()?)
            } else {
                None
            };
            let body = Some(self.block()?);
            let name = ".ctor".into();
            c.ctors.push(MethodDecl {
                name,
                ret: Type::Void,
                params,
                body,
                mods,
                base_args,
                type_params: vec![],
                pos,
            });
            return Ok(());
        }
        let ty = self.ty()?;
        // an indexer: `T this[int i] { get ... set ... }`, its accessors
        // `get_Item(i)` / `set_Item(i, value)`
        if self.is("this") && *self.peek_at(1) == Tok::Sym("[") {
            if mods.is_const || mods.is_static {
                return Err(Diag::new(pos, "an indexer is neither const nor static"));
            }
            self.bump();
            let params = self.params_in("[", "]")?;
            if params.len() != 1 || params[0].default.is_some() {
                return Err(Diag::new(pos, "an indexer takes one parameter (no default)"));
            }
            self.property_with(c, ty, "Item".into(), params, mods, pos)?;
            return Ok(());
        }
        let name = self.ident()?;
        let mut type_params = if self.is("<") {
            self.type_params()?
        } else {
            vec![]
        };
        if !type_params.is_empty() && !self.is("(") {
            return Err(Diag::new(pos, "only a method has type parameters"));
        }
        if mods.is_const && (self.is("{") || self.is("=>") || self.is("(")) {
            return Err(Diag::new(pos, "only a field can be `const`"));
        }
        if self.is("{") || self.is("=>") {
            self.property(c, ty, name, mods, pos)?;
        } else if self.is("(") {
            let params = self.params()?;
            self.wheres(&mut type_params)?;
            let body = if mods.is_extern || mods.is_abstract || is_interface {
                self.expect(";")?;
                None
            } else {
                Some(self.block()?)
            };
            c.methods.push(MethodDecl {
                name,
                ret: ty,
                params,
                body,
                mods,
                base_args: None,
                type_params,
                pos,
            });
        } else {
            let init = if self.eat("=") {
                Some(self.expr()?)
            } else {
                None
            };
            self.expect(";")?;
            c.fields.push(FieldDecl {
                name,
                ty,
                init,
                mods,
                pos,
            });
        }
        Ok(())
    }

    /// `<T, U>` after a class's name (none: empty).
    fn type_params(&mut self) -> R<Vec<TypeParamDecl>> {
        let mut ps: Vec<TypeParamDecl> = vec![];
        if !self.eat("<") {
            return Ok(ps);
        }
        loop {
            let pos = self.pos();
            // `in T` / `out T` (variance), `out` a name otherwise
            let variance = if self.eat("in") {
                ferrite_format::param_flags::IN
            } else if matches!(self.peek(), Tok::Ident(w) if w == "out")
                && matches!(self.peek_at(1), Tok::Ident(_))
            {
                self.bump();
                ferrite_format::param_flags::OUT
            } else {
                0
            };
            let name = self.ident()?;
            if ps.iter().any(|p| p.name == name) {
                return Err(Diag::new(pos, format!("type parameter `{name}` is given twice")));
            }
            ps.push(TypeParamDecl {
                name,
                class: false,
                bounds: vec![],
                variance,
                pos,
            });
            if !self.eat(",") {
                break;
            }
        }
        self.close_angle()?;
        Ok(ps)
    }

    /// `where T : class, IFoo` clauses, one per parameter.
    fn wheres(&mut self, ps: &mut [TypeParamDecl]) -> R<()> {
        while matches!(self.peek(), Tok::Ident(w) if w == "where") {
            self.bump();
            let pos = self.pos();
            let name = self.ident()?;
            let Some(k) = ps.iter().position(|p| p.name == name) else {
                return Err(Diag::new(pos, format!("`{name}` is not a type parameter here")));
            };
            if ps[k].class || !ps[k].bounds.is_empty() {
                return Err(Diag::new(pos, format!("`where {name}` is given twice")));
            }
            self.expect(":")?;
            loop {
                if self.is("class") {
                    if ps[k].class || !ps[k].bounds.is_empty() {
                        return Err(Diag::new(self.pos(), "`class` comes first in a `where`"));
                    }
                    self.bump();
                    ps[k].class = true;
                } else {
                    let t = self.base_ty()?;
                    ps[k].bounds.push(t);
                }
                if !self.eat(",") {
                    break;
                }
            }
        }
        Ok(())
    }

    /// The `>` that closes a type argument list; of a `>>` / `>>>` the
    /// first (the rest stays for the lists around).
    fn close_angle(&mut self) -> R<()> {
        match self.peek() {
            Tok::Sym(">") => {
                self.bump();
            }
            Tok::Sym(">>") => self.toks[self.at].tok = Tok::Sym(">"),
            Tok::Sym(">>>") => self.toks[self.at].tok = Tok::Sym(">>"),
            _ => return Err(self.unexpected("`>`")),
        }
        Ok(())
    }

    /// At `i`, a `<`: if a type argument list follows, the index after
    /// its `>` (a `>>` may close it and the one around: `depth`).
    fn skip_type_args(&self, mut i: usize) -> Option<usize> {
        let mut depth = 0usize;
        loop {
            match self.peek_at(i) {
                Tok::Sym("<") => depth += 1,
                Tok::Sym(c @ (">" | ">>" | ">>>")) => {
                    let n = c.len();
                    if n > depth {
                        return None;
                    }
                    depth -= n;
                    if depth == 0 {
                        return Some(i + 1);
                    }
                }
                Tok::Ident(_)
                | Tok::Sym("." | "," | "[" | "]")
                | Tok::Sym("int" | "bool" | "float" | "string" | "char" | "byte") => {}
                _ => return None,
            }
            i += 1;
        }
    }

    /// At a `<` after a name in an expression: a type argument list (C#'s
    /// rule, narrowed: it parses as one and a `(` or a `.` follows)?
    fn at_type_args(&self) -> bool {
        self.is("<")
            && self
                .skip_type_args(0)
                .is_some_and(|i| matches!(self.peek_at(i), Tok::Sym("(" | ".")))
    }

    /// `<T, U>` in an expression.
    fn type_args(&mut self) -> R<Vec<Type>> {
        self.expect("<")?;
        let mut args = vec![self.ty()?];
        while self.eat(",") {
            args.push(self.ty()?);
        }
        self.close_angle()?;
        Ok(args)
    }

    /// `delegate R Name(params);`
    fn delegate(&mut self) -> R<ClassDecl> {
        let pos = self.pos();
        self.expect("delegate")?;
        let ret = self.ty()?;
        let name = self.ident()?;
        let mut type_params = self.type_params()?;
        let params = self.params()?;
        self.wheres(&mut type_params)?;
        self.expect(";")?;
        let invoke = MethodDecl {
            name: "Invoke".into(),
            ret,
            params,
            body: None,
            mods: Mods {
                is_abstract: true,
                ..Mods::default()
            },
            base_args: None,
            type_params: vec![],
            pos,
        };
        Ok(ClassDecl {
            name,
            bases: vec![],
            type_params,
            is_interface: false,
            is_abstract: true,
            is_delegate: true,
            fields: vec![],
            methods: vec![invoke],
            ctors: vec![],
            pos,
        })
    }

    /// After `(`: a lambda's parameter list (`) =>` after the matching `)`)?
    fn at_lambda(&self) -> bool {
        let mut depth = 1;
        let mut i = 0;
        loop {
            match self.peek_at(i) {
                Tok::Sym("(") => depth += 1,
                Tok::Sym(")") => {
                    depth -= 1;
                    if depth == 0 {
                        return *self.peek_at(i + 1) == Tok::Sym("=>");
                    }
                }
                Tok::Sym(";" | "{" | "}") | Tok::Eof => return false,
                _ => {}
            }
            i += 1;
        }
    }

    /// A lambda after its parameters: `=> expr` or `=> { ... }`.
    fn lambda_body(&mut self, params: Vec<LambdaParam>) -> R<ExprKind> {
        self.expect("=>")?;
        // (a lambda's body isn't its `lock`'s)
        let in_lock = core::mem::replace(&mut self.in_lock, 0);
        let body = if self.is("{") {
            self.block().map(LambdaBody::Block)
        } else {
            self.expr().map(|e| LambdaBody::Expr(Box::new(e)))
        };
        self.in_lock = in_lock;
        Ok(ExprKind::Lambda(Box::new(Lambda { params, body: body?, is_async: false })))
    }

    /// A property: its accessors become methods `get_X` / `set_X(value)`; an
    /// auto-property (`{ get; set; }`) also gets a private backing field
    /// `<X>`.
    fn property(
        &mut self,
        c: &mut ClassDecl,
        ty: Type,
        name: String,
        mods: Mods,
        pos: Pos,
    ) -> R<()> {
        self.property_with(c, ty, name, vec![], mods, pos)
    }

    /// A property, or an indexer (`index`: its parameter, before the
    /// setter's `value`).
    fn property_with(
        &mut self,
        c: &mut ClassDecl,
        ty: Type,
        name: String,
        index: Vec<Param>,
        mods: Mods,
        pos: Pos,
    ) -> R<()> {
        let no_body = mods.is_abstract || mods.is_extern || c.is_interface;
        // (present, body, private)
        let mut get: Option<(Option<Block>, bool)> = None;
        let mut set: Option<(Option<Block>, bool)> = None;
        if self.eat("=>") {
            let e = self.expr()?;
            self.expect(";")?;
            get = Some((
                Some(vec![Stmt::Return {
                    value: Some(e),
                    pos,
                }]),
                false,
            ));
        } else {
            self.expect("{")?;
            while !self.eat("}") {
                let apos = self.pos();
                let private = self.eat("private");
                let which = match self.bump() {
                    Tok::Ident(w) if w == "get" || w == "set" => w,
                    _ => return Err(Diag::new(apos, "`get` or `set`")),
                };
                let is_get = which == "get";
                let body = if self.eat(";") {
                    None
                } else if self.eat("=>") {
                    let e = self.expr()?;
                    self.expect(";")?;
                    Some(if is_get {
                        vec![Stmt::Return {
                            value: Some(e),
                            pos: apos,
                        }]
                    } else {
                        vec![Stmt::Expr(e)]
                    })
                } else {
                    Some(self.block()?)
                };
                let slot = if is_get { &mut get } else { &mut set };
                if slot.is_some() {
                    return Err(Diag::new(apos, format!("`{which}` twice")));
                }
                *slot = Some((body, private));
            }
        }
        if get.is_none() && set.is_none() {
            return Err(Diag::new(
                pos,
                format!("property `{name}` needs `get` or `set`"),
            ));
        }
        let has_body = get.as_ref().is_some_and(|g| g.0.is_some())
            || set.as_ref().is_some_and(|s| s.0.is_some());
        let any_empty = get.as_ref().is_some_and(|g| g.0.is_none())
            || set.as_ref().is_some_and(|s| s.0.is_none());
        let auto = !no_body && !has_body;
        if auto && !index.is_empty() {
            return Err(Diag::new(pos, "an indexer's accessors have bodies"));
        }
        if no_body && has_body {
            return Err(Diag::new(
                pos,
                format!("abstract / interface property `{name}` has no bodies"),
            ));
        }
        if !no_body && has_body && any_empty {
            return Err(Diag::new(
                pos,
                format!("property `{name}`: give every accessor a body, or none"),
            ));
        }
        if auto && get.is_none() {
            return Err(Diag::new(
                pos,
                format!("auto-property `{name}` needs `get`"),
            ));
        }
        let init = if self.eat("=") {
            let e = self.expr()?;
            self.expect(";")?;
            Some(e)
        } else {
            None
        };
        if init.is_some() && !auto {
            return Err(Diag::new(pos, "only an auto-property has an initializer"));
        }
        let backing = format!("<{name}>");
        let name_expr = |n: &str| Expr {
            kind: ExprKind::Name(n.to_string()),
            pos,
        };
        if auto {
            let fmods = Mods {
                is_private: true,
                is_static: mods.is_static,
                ..Mods::default()
            };
            c.fields.push(FieldDecl {
                name: backing.clone(),
                ty: ty.clone(),
                init,
                mods: fmods,
                pos,
            });
        }
        if let Some((body, private)) = get {
            let body = match body {
                _ if auto => Some(vec![Stmt::Return {
                    value: Some(name_expr(&backing)),
                    pos,
                }]),
                b => b,
            };
            c.methods.push(MethodDecl {
                name: format!("get_{name}"),
                ret: ty.clone(),
                params: index.clone(),
                body,
                mods: Mods {
                    is_private: mods.is_private || private,
                    ..mods
                },
                base_args: None,
                type_params: vec![],
                pos,
            });
        }
        if let Some((body, private)) = set {
            let body = match body {
                _ if auto => {
                    let assign = ExprKind::Assign(
                        Box::new(name_expr(&backing)),
                        None,
                        Box::new(name_expr("value")),
                    );
                    Some(vec![Stmt::Expr(Expr { kind: assign, pos })])
                }
                b => b,
            };
            c.methods.push(MethodDecl {
                name: format!("set_{name}"),
                ret: Type::Void,
                params: index
                    .into_iter()
                    .chain([Param {
                        name: "value".into(),
                        ty,
                        default: None,
                        pos,
                    }])
                    .collect(),
                body,
                mods: Mods {
                    is_private: mods.is_private || private,
                    ..mods
                },
                base_args: None,
                type_params: vec![],
                pos,
            });
        }
        Ok(())
    }

    /// A type: a base type, then `[]` per array dimension.
    fn ty(&mut self) -> R<Type> {
        let mut t = self.base_ty()?;
        while self.is("[") && *self.peek_at(1) == Tok::Sym("]") {
            self.bump();
            self.bump();
            t = Type::Array(Box::new(t));
        }
        Ok(t)
    }

    fn base_ty(&mut self) -> R<Type> {
        Ok(match self.peek().clone() {
            Tok::Sym("float") => {
                self.bump();
                Type::Float
            }
            Tok::Sym("string") => {
                self.bump();
                Type::Str
            }
            Tok::Sym("void") => {
                self.bump();
                Type::Void
            }
            Tok::Sym("int") => {
                self.bump();
                Type::Int
            }
            Tok::Sym("bool") => {
                self.bump();
                Type::Bool
            }
            Tok::Sym("char") => {
                self.bump();
                Type::Char
            }
            Tok::Sym("byte") => {
                self.bump();
                Type::Byte
            }
            Tok::Ident(_) => {
                let name = self.qname()?;
                if self.eat("<") {
                    let mut args = vec![self.ty()?];
                    while self.eat(",") {
                        args.push(self.ty()?);
                    }
                    self.close_angle()?;
                    Type::Inst(name, args)
                } else {
                    Type::Class(name)
                }
            }
            _ => return Err(self.unexpected("a type")),
        })
    }

    fn params(&mut self) -> R<Vec<Param>> {
        self.params_in("(", ")")
    }

    /// Parameters between `open` and `close` (an indexer's: `[` `]`).
    fn params_in(&mut self, open: &str, close: &'static str) -> R<Vec<Param>> {
        self.expect(open)?;
        let mut ps = Vec::new();
        if !self.eat(close) {
            loop {
                let pos = self.pos();
                let ty = self.ty()?;
                let name = self.ident()?;
                let default = if self.eat("=") {
                    Some(self.expr()?)
                } else {
                    None
                };
                ps.push(Param {
                    name,
                    ty,
                    default,
                    pos,
                });
                if self.eat(close) {
                    break;
                }
                self.expect(",")?;
            }
        }
        Ok(ps)
    }

    fn block(&mut self) -> R<Block> {
        self.expect("{")?;
        self.rest_of_block()
    }

    /// A block's statements up to its `}`; a `using` declaration's body
    /// the rest of them.
    fn rest_of_block(&mut self) -> R<Block> {
        let mut stmts = Vec::new();
        while !self.eat("}") {
            if *self.peek() == Tok::Eof {
                return Err(self.unexpected("`}`"));
            }
            let at = self.at;
            match self.block_stmt(&mut stmts) {
                Ok(true) => break,
                Ok(false) => {}
                Err(d) => {
                    self.failed(d)?;
                    self.skip(at);
                }
            }
        }
        Ok(stmts)
    }

    /// A statement of a block into `stmts`; true: it was a `using` declaration, the
    /// rest of the block its body.
    fn block_stmt(&mut self, stmts: &mut Block) -> R<bool> {
        {
            if self.is("using") && *self.peek_at(1) != Tok::Sym("(") {
                let pos = self.pos();
                self.bump();
                let Stmt::Local { name, ty, init, .. } = self.local()? else { unreachable!() };
                let Some(init) = init else {
                    return Err(Diag::new(pos, "a `using` declaration needs a value: `using var x = ...;`"));
                };
                self.expect(";")?;
                let body = self.rest_of_block()?;
                stmts.push(Stmt::Using { name, ty, init, body, pos });
                return Ok(true);
            }
            stmts.push(self.stmt()?);
        }
        Ok(false)
    }

    /// Does a local declaration start here?
    fn at_local(&self) -> bool {
        match self.peek() {
            // `int.Parse(...)` is an expression
            Tok::Sym("int" | "bool" | "float" | "string" | "char" | "byte") => {
                *self.peek_at(1) != Tok::Sym(".")
            }
            Tok::Sym("var") => true,
            // `T x`, `A.B.T x`, `T[] x`
            Tok::Ident(_) => {
                let i = self.skip_type_name(0);
                matches!(self.peek_at(i), Tok::Ident(_))
            }
            _ => false,
        }
    }

    /// The index after a (dotted) class name at `i`, its type arguments
    /// and its `[]`s.
    fn skip_type_name(&self, mut i: usize) -> usize {
        i += 1;
        while *self.peek_at(i) == Tok::Sym(".") && matches!(self.peek_at(i + 1), Tok::Ident(_)) {
            i += 2;
        }
        if *self.peek_at(i) == Tok::Sym("<")
            && let Some(j) = self.skip_type_args(i)
        {
            i = j;
        }
        while *self.peek_at(i) == Tok::Sym("[") && *self.peek_at(i + 1) == Tok::Sym("]") {
            i += 2;
        }
        i
    }

    fn local(&mut self) -> R<Stmt> {
        let pos = self.pos();
        let ty = if self.eat("var") {
            None
        } else {
            Some(self.ty()?)
        };
        let name = self.ident()?;
        let init = if self.eat("=") {
            Some(self.expr()?)
        } else {
            None
        };
        Ok(Stmt::Local {
            name,
            ty,
            init,
            pos,
        })
    }

    fn stmt(&mut self) -> R<Stmt> {
        let pos = self.pos();
        if self.is("const") {
            return Err(Diag::new(
                pos,
                "a `const` is declared in a class, not in a method",
            ));
        }
        if self.is("{") {
            return Ok(Stmt::Block(self.block()?));
        }
        if self.eat("if") {
            self.expect("(")?;
            let cond = self.expr()?;
            self.expect(")")?;
            let then = self.body()?;
            let els = if self.eat("else") {
                Some(self.body()?)
            } else {
                None
            };
            return Ok(Stmt::If { cond, then, els });
        }
        if self.eat("while") {
            self.expect("(")?;
            let cond = self.expr()?;
            self.expect(")")?;
            return Ok(Stmt::While {
                cond,
                body: self.body()?,
            });
        }
        if self.eat("for") {
            self.expect("(")?;
            let init = if self.is(";") {
                None
            } else if self.at_local() {
                Some(Box::new(self.local()?))
            } else {
                Some(Box::new(Stmt::Expr(self.expr()?)))
            };
            self.expect(";")?;
            let cond = if self.is(";") {
                None
            } else {
                Some(self.expr()?)
            };
            self.expect(";")?;
            let step = if self.is(")") {
                None
            } else {
                Some(self.expr()?)
            };
            self.expect(")")?;
            return Ok(Stmt::For {
                init,
                cond,
                step,
                body: self.body()?,
            });
        }
        if self.eat("throw") {
            let value = if self.is(";") {
                None
            } else {
                Some(self.expr()?)
            };
            self.expect(";")?;
            return Ok(Stmt::Throw { value, pos });
        }
        if self.eat("try") {
            let body = self.block()?;
            let mut catches = Vec::new();
            while self.is("catch") {
                let cpos = self.pos();
                self.bump();
                let (ty, name) = if self.eat("(") {
                    let ty = self.ty()?;
                    let name = if matches!(self.peek(), Tok::Ident(_)) {
                        Some(self.ident()?)
                    } else {
                        None
                    };
                    self.expect(")")?;
                    (Some(ty), name)
                } else {
                    (None, None)
                };
                // `when (cond)`: `when` a name elsewhere
                let filter = if matches!(self.peek(), Tok::Ident(w) if w == "when") {
                    self.bump();
                    self.expect("(")?;
                    let e = self.expr()?;
                    self.expect(")")?;
                    Some(e)
                } else {
                    None
                };
                catches.push(Catch {
                    ty,
                    name,
                    filter,
                    body: self.block()?,
                    pos: cpos,
                });
            }
            let finally = if self.eat("finally") {
                Some(self.block()?)
            } else {
                None
            };
            if catches.is_empty() && finally.is_none() {
                return Err(Diag::new(pos, "a `try` needs a `catch` or a `finally`"));
            }
            return Ok(Stmt::Try {
                body,
                catches,
                finally,
                pos,
            });
        }
        if self.eat("switch") {
            self.expect("(")?;
            let value = self.expr()?;
            self.expect(")")?;
            self.expect("{")?;
            let mut sections = Vec::new();
            while !self.eat("}") {
                let mut labels = Vec::new();
                loop {
                    let lpos = self.pos();
                    if self.eat("case") {
                        labels.push(Label {
                            value: Some(self.expr()?),
                            pos: lpos,
                        });
                    } else if self.eat("default") {
                        labels.push(Label { value: None, pos: lpos });
                    } else {
                        break;
                    }
                    self.expect(":")?;
                }
                if labels.is_empty() {
                    return Err(self.unexpected("`case` or `default`"));
                }
                let mut body = Vec::new();
                while !self.is("case") && !self.is("default") && !self.is("}") {
                    body.push(self.stmt()?);
                }
                sections.push(Section { labels, body });
            }
            return Ok(Stmt::Switch {
                value,
                sections,
                pos,
            });
        }
        // `using (var x = e) body`, `using (e) body`
        if self.eat("using") {
            if !self.eat("(") {
                return Err(Diag::new(pos, "a `using` declaration goes in a block: `{ using var x = ...; }`"));
            }
            let (name, ty, init) = if self.at_local() {
                let Stmt::Local { name, ty, init, .. } = self.local()? else { unreachable!() };
                let Some(init) = init else {
                    return Err(Diag::new(pos, "a `using` declaration needs a value: `using (var x = ...)`"));
                };
                (name, ty, init)
            } else {
                self.locks += 1;
                (format!("using#{}", self.locks), None, self.expr()?)
            };
            self.expect(")")?;
            let body = self.body()?;
            return Ok(Stmt::Using { name, ty, init, body, pos });
        }
        // `lock (e) body`: C#'s, on a `Ferrite.Lock` (or anything with `Enter()` and
        // `Exit()`): `{ var l = e; l.Enter(); try { body } finally { l.Exit(); } }`
        if self.eat("lock") {
            self.expect("(")?;
            let value = self.expr()?;
            self.expect(")")?;
            self.in_lock += 1;
            let body = self.body();
            self.in_lock -= 1;
            let body = body?;
            self.locks += 1;
            let name = format!("lock#{}", self.locks);
            let call = |method: &str| {
                let target = Expr { kind: ExprKind::Name(name.clone()), pos };
                let callee = Expr { kind: ExprKind::Field(Box::new(target), method.into()), pos };
                Stmt::Expr(Expr { kind: ExprKind::Call(Box::new(callee), Vec::new()), pos })
            };
            return Ok(Stmt::Block(vec![
                Stmt::Local { name: name.clone(), ty: None, init: Some(value), pos },
                call("Enter"),
                Stmt::Try { body, catches: Vec::new(), finally: Some(vec![call("Exit")]), pos },
            ]));
        }
        if self.eat("foreach") {
            self.expect("(")?;
            let ty = if self.eat("var") {
                None
            } else {
                Some(self.ty()?)
            };
            let name = self.ident()?;
            self.expect("in")?;
            let iter = self.expr()?;
            self.expect(")")?;
            let body = self.body()?;
            return Ok(Stmt::Foreach {
                ty,
                name,
                iter,
                body,
                pos,
            });
        }
        if self.eat("return") {
            let value = if self.is(";") {
                None
            } else {
                Some(self.expr()?)
            };
            self.expect(";")?;
            return Ok(Stmt::Return { value, pos });
        }
        if self.eat("break") {
            self.expect(";")?;
            return Ok(Stmt::Break(pos));
        }
        if self.eat("continue") {
            self.expect(";")?;
            return Ok(Stmt::Continue(pos));
        }
        let s = if self.at_local() {
            self.local()?
        } else {
            Stmt::Expr(self.expr()?)
        };
        self.expect(";")?;
        Ok(s)
    }

    /// A statement as a block (the body of if / while / for).
    fn body(&mut self) -> R<Block> {
        if self.is("{") {
            self.block()
        } else {
            Ok(vec![self.stmt()?])
        }
    }

    pub fn expr(&mut self) -> R<Expr> {
        let lhs = self.cond()?;
        let pos = self.pos();
        if self.eat("??=") {
            let rhs = self.expr()?;
            return Ok(self.in_chain(lhs, pos, |l| ExprKind::CoalesceAssign(l, Box::new(rhs))));
        }
        let op = match self.peek() {
            Tok::Sym("=") => None,
            Tok::Sym(s) => match compound(s) {
                Some(op) => Some(op),
                None => return Ok(lhs),
            },
            _ => return Ok(lhs),
        };
        self.bump();
        let rhs = self.expr()?;
        Ok(self.in_chain(lhs, pos, |l| ExprKind::Assign(l, op, Box::new(rhs))))
    }

    /// An assignment `make(target)` at `pos`; to a `?.` chain (`a?.b = v`,
    /// C# 14) it goes inside the chain, so nothing of it (`v` neither)
    /// runs when `a` is null.
    fn in_chain(&self, lhs: Expr, pos: Pos, make: impl FnOnce(Box<Expr>) -> ExprKind) -> Expr {
        if let ExprKind::NullCond(chain) = lhs.kind {
            return Expr {
                kind: ExprKind::NullCond(Box::new(Expr {
                    kind: make(chain),
                    pos,
                })),
                pos: lhs.pos,
            };
        }
        Expr {
            kind: make(Box::new(lhs)),
            pos,
        }
    }

    fn cond(&mut self) -> R<Expr> {
        let c = self.coalesce()?;
        if !self.is("?") {
            return Ok(c);
        }
        let pos = self.pos();
        self.bump();
        let a = self.expr()?;
        self.expect(":")?;
        let b = self.cond()?;
        Ok(Expr {
            kind: ExprKind::Cond(Box::new(c), Box::new(a), Box::new(b)),
            pos,
        })
    }

    /// `a ?? b`: under `||`, over `?:`, from the right (`a ?? b ?? c` is
    /// `a ?? (b ?? c)`).
    fn coalesce(&mut self) -> R<Expr> {
        let a = self.binary(0)?;
        if !self.is("??") {
            return Ok(a);
        }
        let pos = self.pos();
        self.bump();
        let b = self.coalesce()?;
        Ok(Expr {
            kind: ExprKind::Coalesce(Box::new(a), Box::new(b)),
            pos,
        })
    }

    fn binary(&mut self, min: u8) -> R<Expr> {
        let mut lhs = self.unary()?;
        // `e switch { ... }` binds tighter than any binary operator
        while self.is("switch") {
            let pos = self.pos();
            self.bump();
            lhs = Expr {
                kind: ExprKind::Switch(Box::new(lhs), self.arms()?),
                pos,
            };
        }
        while let Tok::Sym(s) = self.peek() {
            // `is` / `as` bind like the relational operators, a type follows
            if (*s == "is" || *s == "as") && REL >= min {
                let pos = self.pos();
                let is = *s == "is";
                self.bump();
                let t = self.ty()?;
                let e = Box::new(lhs);
                let kind = if is {
                    ExprKind::Is(e, t)
                } else {
                    ExprKind::As(e, t)
                };
                lhs = Expr { kind, pos };
                continue;
            }
            let Some((op, prec)) = binop(s) else { break };
            if prec < min {
                break;
            }
            let pos = self.pos();
            self.bump();
            let rhs = self.binary(prec + 1)?;
            lhs = Expr {
                kind: ExprKind::Binary(op, Box::new(lhs), Box::new(rhs)),
                pos,
            };
        }
        Ok(lhs)
    }

    /// A switch expression's `{ K => a, L or M => b, _ => c }`.
    fn arms(&mut self) -> R<Vec<Arm>> {
        self.expect("{")?;
        let mut arms = Vec::new();
        while !self.eat("}") {
            let mut labels = vec![self.pattern()?];
            while matches!(self.peek(), Tok::Ident(w) if w == "or") {
                self.bump();
                labels.push(self.pattern()?);
            }
            self.expect("=>")?;
            let value = self.expr()?;
            arms.push(Arm { labels, value });
            if !self.eat(",") {
                self.expect("}")?;
                break;
            }
        }
        if arms.is_empty() {
            return Err(Diag::new(self.pos(), "a switch expression needs an arm"));
        }
        Ok(arms)
    }

    /// An arm's constant, or `_` (None).
    fn pattern(&mut self) -> R<Label> {
        let pos = self.pos();
        let ends = |t: &Tok| matches!(t, Tok::Sym("=>")) || matches!(t, Tok::Ident(w) if w == "or");
        if let Tok::Ident(n) = self.peek().clone()
            && ends(self.peek_at(1))
        {
            // a bare name (not a lambda's parameter)
            self.bump();
            let value = (n != "_").then_some(Expr {
                kind: ExprKind::Name(n),
                pos,
            });
            return Ok(Label { value, pos });
        }
        Ok(Label {
            value: Some(self.binary(0)?),
            pos,
        })
    }

    fn unary(&mut self) -> R<Expr> {
        let pos = self.pos();
        if self.eat("await") {
            if self.in_lock > 0 {
                return Err(Diag::new(pos, "`await` can't be in a `lock`'s body (its lock would be held while the method waits)"));
            }
            let e = self.unary()?;
            return Ok(Expr {
                kind: ExprKind::Await(Box::new(e)),
                pos,
            });
        }
        let op = match self.peek() {
            Tok::Sym("-") => Some(UnOp::Neg),
            Tok::Sym("!") => Some(UnOp::Not),
            Tok::Sym("~") => Some(UnOp::Inv),
            Tok::Sym("+") => {
                self.bump();
                return self.unary();
            }
            Tok::Sym(s @ ("++" | "--")) => {
                let d = if *s == "++" { 1 } else { -1 };
                self.bump();
                let e = self.unary()?;
                return Ok(Expr {
                    kind: ExprKind::IncDec(Box::new(e), d, true),
                    pos,
                });
            }
            _ => None,
        };
        if let Some(op) = op {
            self.bump();
            let e = self.unary()?;
            // fold a negative literal so i32::MIN is writable
            if let (UnOp::Neg, ExprKind::Int(v)) = (op, &e.kind) {
                return Ok(Expr {
                    kind: ExprKind::Int(-v),
                    pos,
                });
            }
            if let (UnOp::Neg, ExprKind::Float(v)) = (op, &e.kind) {
                return Ok(Expr {
                    kind: ExprKind::Float(-v),
                    pos,
                });
            }
            return Ok(Expr {
                kind: ExprKind::Unary(op, Box::new(e)),
                pos,
            });
        }
        self.postfix()
    }

    fn postfix(&mut self) -> R<Expr> {
        let start = self.pos();
        let mut e = self.primary()?;
        // a `?.` in the chain: the whole of it is a `NullCond`
        let mut cond = false;
        loop {
            let pos = self.pos();
            if self.eat("?.") {
                cond = true;
                let name = self.ident()?;
                let at = e.pos;
                e = Expr {
                    kind: ExprKind::Field(
                        Box::new(Expr {
                            kind: ExprKind::NullCheck(Box::new(e)),
                            pos: at,
                        }),
                        name,
                    ),
                    pos,
                };
            } else if self.eat("?[") {
                cond = true;
                let i = self.expr()?;
                self.expect("]")?;
                let at = e.pos;
                e = Expr {
                    kind: ExprKind::Index(
                        Box::new(Expr {
                            kind: ExprKind::NullCheck(Box::new(e)),
                            pos: at,
                        }),
                        Box::new(i),
                    ),
                    pos,
                };
            } else if self.eat(".") {
                let name = self.ident()?;
                e = Expr {
                    kind: ExprKind::Field(Box::new(e), name),
                    pos,
                };
                if self.at_type_args() {
                    let args = self.type_args()?;
                    e = Expr {
                        kind: ExprKind::TypeArgs(Box::new(e), args),
                        pos,
                    };
                }
            } else if self.is("(") {
                let args = self.args()?;
                e = Expr {
                    kind: ExprKind::Call(Box::new(e), args),
                    pos,
                };
            } else if self.eat("[") {
                let i = self.expr()?;
                self.expect("]")?;
                e = Expr {
                    kind: ExprKind::Index(Box::new(e), Box::new(i)),
                    pos,
                };
            } else if self.is("++") || self.is("--") {
                let d = if self.is("++") { 1 } else { -1 };
                self.bump();
                e = Expr {
                    kind: ExprKind::IncDec(Box::new(e), d, false),
                    pos,
                };
            } else if cond {
                return Ok(Expr {
                    kind: ExprKind::NullCond(Box::new(e)),
                    pos: start,
                });
            } else {
                return Ok(e);
            }
        }
    }

    /// After a `(`: is this a cast `(T)e`? A type, `)`, then something that
    /// starts an operand (not `+` / `-`, so `(a) - b` stays a subtraction).
    fn at_cast(&self) -> bool {
        // the index after the type
        let i = match self.peek_at(0) {
            Tok::Sym("int" | "bool" | "float" | "string" | "char" | "byte") => {
                let mut i = 1;
                while *self.peek_at(i) == Tok::Sym("[") && *self.peek_at(i + 1) == Tok::Sym("]") {
                    i += 2;
                }
                i
            }
            Tok::Ident(_) => self.skip_type_name(0),
            _ => return false,
        };
        if *self.peek_at(i) != Tok::Sym(")") {
            return false;
        }
        // `(int)-x` is a cast too when the type is a keyword
        let keyword = matches!(self.peek_at(0), Tok::Sym(_));
        matches!(
            self.peek_at(i + 1),
            Tok::Ident(_)
                | Tok::Int(_)
                | Tok::Float(_)
                | Tok::Char(_)
                | Tok::Str(_)
                | Tok::Interp(_)
                | Tok::Sym("int" | "bool" | "float" | "string" | "char" | "byte")
                | Tok::Sym("(" | "this" | "base" | "new" | "null" | "true" | "false" | "!" | "~")
        ) || keyword && matches!(self.peek_at(i + 1), Tok::Sym("-" | "+"))
    }

    /// After `new`: a class name followed by `[` (an array of objects)?
    fn is_array_new(&self) -> bool {
        let mut i = 1;
        while *self.peek_at(i) == Tok::Sym(".") && matches!(self.peek_at(i + 1), Tok::Ident(_)) {
            i += 2;
        }
        if *self.peek_at(i) == Tok::Sym("<")
            && let Some(j) = self.skip_type_args(i)
        {
            i = j;
        }
        *self.peek_at(i) == Tok::Sym("[")
    }

    fn args(&mut self) -> R<Vec<Expr>> {
        self.expect("(")?;
        let mut args = Vec::new();
        if !self.eat(")") {
            loop {
                // `name: value`
                if matches!(self.peek(), Tok::Ident(_)) && *self.peek_at(1) == Tok::Sym(":") {
                    let pos = self.pos();
                    let name = self.ident()?;
                    self.expect(":")?;
                    let value = Box::new(self.expr()?);
                    args.push(Expr {
                        kind: ExprKind::Named(name, value),
                        pos,
                    });
                } else {
                    args.push(self.expr()?);
                }
                if self.eat(")") {
                    break;
                }
                self.expect(",")?;
            }
        }
        Ok(args)
    }

    fn primary(&mut self) -> R<Expr> {
        let pos = self.pos();
        let save = self.at;
        let kind = match self.bump() {
            Tok::Int(v) => ExprKind::Int(v),
            Tok::Float(v) => ExprKind::Float(v),
            Tok::Char(c) => ExprKind::Char(c),
            Tok::Str(s) => ExprKind::Str(s),
            Tok::Interp(pieces) => interp(pieces)?,
            // `int.Parse(s)`, `string.Join(...)`: the type's framework class
            Tok::Sym(k @ ("int" | "bool" | "float" | "string" | "char" | "byte")) if self.is(".") => {
                ExprKind::Name(k.to_string())
            }
            Tok::Ident(n) if self.is("=>") => {
                let params = vec![LambdaParam {
                    name: n,
                    ty: None,
                    pos,
                }];
                self.lambda_body(params)?
            }
            Tok::Ident(n) if self.at_type_args() => {
                let args = self.type_args()?;
                ExprKind::TypeArgs(Box::new(Expr { kind: ExprKind::Name(n), pos }), args)
            }
            Tok::Ident(n) => ExprKind::Name(n),
            Tok::Sym("(") if self.at_lambda() => {
                let mut params = vec![];
                if !self.eat(")") {
                    loop {
                        let ppos = self.pos();
                        let untyped = matches!(self.peek(), Tok::Ident(_))
                            && matches!(self.peek_at(1), Tok::Sym("," | ")"));
                        let ty = if untyped { None } else { Some(self.ty()?) };
                        let name = self.ident()?;
                        params.push(LambdaParam {
                            name,
                            ty,
                            pos: ppos,
                        });
                        if self.eat(")") {
                            break;
                        }
                        self.expect(",")?;
                    }
                }
                self.lambda_body(params)?
            }
            // `async x => ...`, `async (x) => ...`
            Tok::Sym("async") => {
                let mut e = self.primary()?;
                match &mut e.kind {
                    ExprKind::Lambda(l) => l.is_async = true,
                    _ => return Err(Diag::new(pos, "`async` here makes a lambda: `async (x) => ...`")),
                }
                return Ok(Expr { kind: e.kind, pos });
            }
            Tok::Sym("true") => ExprKind::Bool(true),
            Tok::Sym("false") => ExprKind::Bool(false),
            Tok::Sym("null") => ExprKind::Null,
            Tok::Sym("this") => ExprKind::This,
            Tok::Sym("default") if self.is("(") => {
                self.bump();
                let t = self.ty()?;
                self.expect(")")?;
                ExprKind::Default(t)
            }
            Tok::Sym("base") => ExprKind::Base,
            Tok::Sym("(") if self.at_cast() => {
                let t = self.ty()?;
                self.expect(")")?;
                let e = self.unary()?;
                ExprKind::Cast(t, Box::new(e))
            }
            Tok::Sym("(") => {
                let e = self.expr()?;
                self.expect(")")?;
                return Ok(e);
            }
            Tok::Sym("new") => {
                if matches!(self.peek(), Tok::Ident(_)) && !self.is_array_new() {
                    let ty = self.base_ty()?;
                    ExprKind::New(ty, self.args()?)
                } else {
                    let base = self.base_ty()?;
                    self.expect("[")?;
                    let len = if self.is("]") {
                        None
                    } else {
                        Some(Box::new(self.expr()?))
                    };
                    self.expect("]")?;
                    // `new int[n][]`: the elements are `int[]`
                    let mut elem = base;
                    while self.is("[") && *self.peek_at(1) == Tok::Sym("]") {
                        self.bump();
                        self.bump();
                        elem = Type::Array(Box::new(elem));
                    }
                    let init = if self.eat("{") {
                        let mut items = vec![];
                        while !self.eat("}") {
                            items.push(self.expr()?);
                            if !self.eat(",") {
                                self.expect("}")?;
                                break;
                            }
                        }
                        Some(items)
                    } else {
                        None
                    };
                    if len.is_none() && init.is_none() {
                        return Err(Diag::new(pos, "`new T[]` needs a length or `{ elements }`"));
                    }
                    ExprKind::NewArray { elem, len, init }
                }
            }
            _ => {
                self.at = save;
                return Err(self.unexpected("an expression"));
            }
        };
        Ok(Expr { kind, pos })
    }
}

fn compound(s: &str) -> Option<BinOp> {
    Some(match s {
        "+=" => BinOp::Add,
        "-=" => BinOp::Sub,
        "*=" => BinOp::Mul,
        "/=" => BinOp::Div,
        "%=" => BinOp::Rem,
        "&=" => BinOp::And,
        "|=" => BinOp::Or,
        "^=" => BinOp::Xor,
        "<<=" => BinOp::Shl,
        ">>=" => BinOp::Shr,
        ">>>=" => BinOp::Ushr,
        _ => return None,
    })
}

/// Precedence of the relational operators (and `is` / `as`).
const REL: u8 = 7;

/// Operator and precedence (higher binds tighter).
fn binop(s: &str) -> Option<(BinOp, u8)> {
    Some(match s {
        "||" => (BinOp::OrOr, 1),
        "&&" => (BinOp::AndAnd, 2),
        "|" => (BinOp::Or, 3),
        "^" => (BinOp::Xor, 4),
        "&" => (BinOp::And, 5),
        "==" => (BinOp::Eq, 6),
        "!=" => (BinOp::Ne, 6),
        "<" => (BinOp::Lt, 7),
        "<=" => (BinOp::Le, 7),
        ">" => (BinOp::Gt, 7),
        ">=" => (BinOp::Ge, 7),
        "<<" => (BinOp::Shl, 8),
        ">>" => (BinOp::Shr, 8),
        ">>>" => (BinOp::Ushr, 8),
        "+" => (BinOp::Add, 9),
        "-" => (BinOp::Sub, 9),
        "*" => (BinOp::Mul, 10),
        "/" => (BinOp::Div, 10),
        "%" => (BinOp::Rem, 10),
        _ => return None,
    })
}

/// `$"..."`: its text and holes as the parts of one concatenation. A hole
/// `{e:format}` is `e.ToString(format)`; `{e,width}` pads that (or `e`'s
/// text) with spaces on the left (`-width`: on the right).
fn interp(pieces: Vec<Piece>) -> R<ExprKind> {
    let mut parts = Vec::new();
    for piece in pieces {
        match piece {
            Piece::Text(t) => parts.push(Expr {
                kind: ExprKind::Str(t),
                pos: Pos::default(),
            }),
            Piece::Hole {
                toks,
                align,
                format,
                pos,
            } => {
                let mut p = Parser::new(toks);
                let mut e = p.expr()?;
                if *p.peek() != Tok::Eof {
                    return Err(p.unexpected("the end of the hole (`?:` goes in parentheses)"));
                }
                let call = |e: Expr, name: &str, args: Vec<Expr>| Expr {
                    kind: ExprKind::Call(
                        Box::new(Expr {
                            kind: ExprKind::Field(Box::new(e), name.to_string()),
                            pos,
                        }),
                        args,
                    ),
                    pos,
                };
                let lit = |kind: ExprKind| Expr { kind, pos };
                if let Some(f) = format {
                    e = call(e, "ToString", vec![lit(ExprKind::Str(f))]);
                }
                if let Some(w) = align {
                    // the text of `e` (as a hole: null is ""), padded
                    let text = Expr {
                        kind: ExprKind::Interp(vec![e]),
                        pos,
                    };
                    let (name, w) = if w < 0 { ("PadRight", -w) } else { ("PadLeft", w) };
                    e = call(
                        text,
                        name,
                        vec![lit(ExprKind::Int(w)), lit(ExprKind::Char(' ' as u32))],
                    );
                }
                parts.push(e);
            }
        }
    }
    Ok(ExprKind::Interp(parts))
}
