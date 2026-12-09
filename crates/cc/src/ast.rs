//! Syntax tree.

use crate::Pos;

#[derive(Clone, Debug, PartialEq)]
pub enum Type {
    Void,
    Int,
    Bool,
    Float,
    Str,
    Char,
    Byte,
    /// a class name as written (`View`, `Ferrite.UI.View`)
    Class(String),
    /// a generic class with its arguments (`List<int>`)
    Inst(String, Vec<Type>),
    /// `T[]`
    Array(Box<Type>),
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Mods {
    pub is_static: bool,
    pub is_extern: bool,
    pub is_private: bool,
    pub is_virtual: bool,
    pub is_override: bool,
    pub is_abstract: bool,
    /// `event`: a delegate field others only `+=` / `-=`
    pub is_event: bool,
    /// `const`: a field that is a value the compiler knows
    pub is_const: bool,
    /// `async`: a method that may `await` (returns `void`, `Task` or `Task<T>`)
    pub is_async: bool,
}

#[derive(Debug)]
pub struct ClassDecl {
    pub name: String,
    /// `: A, IB, IC` as written: a class may name its base class first, then
    /// interfaces; an interface names the interfaces it extends
    pub bases: Vec<Type>,
    /// `<T, U>` and their `where`s
    pub type_params: Vec<TypeParamDecl>,
    pub is_interface: bool,
    pub is_abstract: bool,
    /// `delegate R Name(params);`: an abstract class with `abstract R Invoke(params)`
    pub is_delegate: bool,
    pub fields: Vec<FieldDecl>,
    pub methods: Vec<MethodDecl>,
    pub ctors: Vec<MethodDecl>,
    pub pos: Pos,
}

/// A type parameter: `T` and its `where T : class, IFoo`.
#[derive(Clone, Debug)]
pub struct TypeParamDecl {
    pub name: String,
    /// `class`: a reference type
    pub class: bool,
    /// a class and interfaces it must be
    pub bounds: Vec<Type>,
    /// `out T` / `in T`: `param_flags::OUT` / `IN` (0: invariant)
    pub variance: u8,
    pub pos: Pos,
}

#[derive(Debug)]
pub struct FieldDecl {
    pub name: String,
    pub ty: Type,
    pub init: Option<Expr>,
    pub mods: Mods,
    pub pos: Pos,
}

#[derive(Clone, Debug)]
pub struct Param {
    pub name: String,
    pub ty: Type,
    /// `= constant`: what the parameter is in a call that leaves it out
    /// (a constant expression: literals, `const`s, operators)
    pub default: Option<Expr>,
    pub pos: Pos,
}

#[derive(Debug)]
pub struct MethodDecl {
    pub name: String,
    pub ret: Type,
    pub params: Vec<Param>,
    /// None for `extern`, `abstract` and interface methods
    pub body: Option<Block>,
    pub mods: Mods,
    /// a constructor's `: base(args)`
    pub base_args: Option<Vec<Expr>>,
    /// a generic method's `<T>` and its `where`s
    pub type_params: Vec<TypeParamDecl>,
    pub pos: Pos,
}

/// One source file: its namespace, `using`s and classes.
#[derive(Debug, Default)]
pub struct Unit {
    /// `namespace A.B;` (empty = the global namespace)
    pub namespace: String,
    pub usings: Vec<String>,
    pub classes: Vec<ClassDecl>,
}

pub type Block = Vec<Stmt>;

#[derive(Clone, Debug)]
pub struct Lambda {
    pub params: Vec<LambdaParam>,
    pub body: LambdaBody,
    /// `async (x) => ...`
    pub is_async: bool,
}

#[derive(Clone, Debug)]
pub struct LambdaParam {
    pub name: String,
    /// written type (`(int x) => ...`), else from the delegate
    pub ty: Option<Type>,
    pub pos: Pos,
}

#[derive(Clone, Debug)]
pub enum LambdaBody {
    Expr(Box<Expr>),
    Block(Block),
}

#[derive(Clone, Debug)]
pub enum Stmt {
    /// `T x = e;` or `var x = e;` (`ty` None)
    Local {
        name: String,
        ty: Option<Type>,
        init: Option<Expr>,
        pos: Pos,
    },
    Expr(Expr),
    If {
        cond: Expr,
        then: Block,
        els: Option<Block>,
    },
    While {
        cond: Expr,
        body: Block,
    },
    For {
        init: Option<Box<Stmt>>,
        cond: Option<Expr>,
        step: Option<Expr>,
        body: Block,
    },
    Return {
        value: Option<Expr>,
        pos: Pos,
    },
    Break(Pos),
    Continue(Pos),
    Block(Block),
    /// `foreach (T x in e)` / `foreach (var x in e)` over an array or a string
    Foreach {
        ty: Option<Type>,
        name: String,
        iter: Expr,
        body: Block,
        pos: Pos,
    },
    /// `throw e;`, `throw;` (in a `catch`: its exception again)
    Throw {
        value: Option<Expr>,
        pos: Pos,
    },
    /// `try { } catch (T e) { } ... finally { }`
    Try {
        body: Block,
        catches: Vec<Catch>,
        finally: Option<Block>,
        pos: Pos,
    },
    /// `using (var x = e) body`, `using (e) body` (`name` a hidden one),
    /// `using var x = e;` (the rest of its block the body): `x.Dispose()`
    /// however the body is left, unless `x` is null
    Using {
        name: String,
        ty: Option<Type>,
        init: Expr,
        body: Block,
        pos: Pos,
    },
    /// `switch (value) { case K: ... default: ... }`
    Switch {
        value: Expr,
        sections: Vec<Section>,
        pos: Pos,
    },
}

/// A `switch` statement's section: its labels (`case K:`, `default:`) and
/// its statements, which must not run on into the next section's.
#[derive(Clone, Debug)]
pub struct Section {
    pub labels: Vec<Label>,
    pub body: Block,
}

/// A `case` label's constant, a switch expression arm's (`K or L =>`),
/// or `default:` / `_` (None).
#[derive(Clone, Debug)]
pub struct Label {
    pub value: Option<Expr>,
    pub pos: Pos,
}

/// A switch expression's arm: `K or L => value`, `_ => value`.
#[derive(Clone, Debug)]
pub struct Arm {
    pub labels: Vec<Label>,
    pub value: Expr,
}

/// `catch (T name) { }`, `catch (T) { }`, `catch { }` (any exception),
/// each with an optional filter: `catch (T e) when (cond) { }`.
#[derive(Clone, Debug)]
pub struct Catch {
    pub ty: Option<Type>,
    pub name: Option<String>,
    pub filter: Option<Expr>,
    pub body: Block,
    pub pos: Pos,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    And,
    Or,
    Xor,
    Shl,
    Shr,
    Ushr,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    AndAnd,
    OrOr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnOp {
    Neg,
    Not,
    Inv,
}

#[derive(Clone, Debug)]
pub struct Expr {
    pub kind: ExprKind,
    pub pos: Pos,
}

#[derive(Clone, Debug)]
pub enum ExprKind {
    Int(i64),
    Float(f32),
    /// `'a'`: a code point
    Char(u32),
    Str(String),
    /// `$"..."`: the parts of one concatenation (text, holes)
    Interp(Vec<Expr>),
    Bool(bool),
    Null,
    This,
    Name(String),
    Field(Box<Expr>, String),
    /// a name or member with type arguments: `Max<int>`, `Bag<int>` (as in
    /// `Bag<int>.M()`)
    TypeArgs(Box<Expr>, Vec<Type>),
    /// `callee(args)`: callee is a `Name` or a `Field`
    Call(Box<Expr>, Vec<Expr>),
    /// `new A.B(args)`: the class name as written
    New(Type, Vec<Expr>),
    /// `name: value`, an argument for the parameter of that name
    Named(String, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    Unary(UnOp, Box<Expr>),
    /// `target = value` / `target op= value` (op Some)
    Assign(Box<Expr>, Option<BinOp>, Box<Expr>),
    /// `++x` / `x++` / `--x` / `x--`: (target, +1 or -1, prefix)
    IncDec(Box<Expr>, i32, bool),
    Cond(Box<Expr>, Box<Expr>, Box<Expr>),
    /// `base` (only as `base.Method(args)`)
    Base,
    /// `e is T`
    Is(Box<Expr>, Type),
    /// `e as T`
    As(Box<Expr>, Type),
    /// `(T)e`
    Cast(Type, Box<Expr>),
    /// `default(T)`: its zero (0, false, 0.0, null)
    Default(Type),
    /// `a[i]`
    Index(Box<Expr>, Box<Expr>),
    /// `(a, b) => e`, `x => { ... }`
    Lambda(Box<Lambda>),
    /// `await e` (in an `async` method or lambda)
    Await(Box<Expr>),
    /// a postfix chain with a `?.` in it (`a?.b.C()`): null as soon as an
    /// object checked in it (`NullCheck`) is null, the rest not evaluated
    NullCond(Box<Expr>),
    /// the object before a `?.` (inside a `NullCond`)
    NullCheck(Box<Expr>),
    /// `a ?? b`: `a` unless it is null (or its `?.` chain gave out), else `b`
    Coalesce(Box<Expr>, Box<Expr>),
    /// `a ??= b`: `b` into `a` (evaluated then) when `a` is null
    CoalesceAssign(Box<Expr>, Box<Expr>),
    /// `value switch { K => a, L or M => b, _ => c }`
    Switch(Box<Expr>, Vec<Arm>),
    /// `new T[n]` (elements of type `T`; `new int[n][]`: `int[]`) or
    /// `new T[] { a, b }`
    NewArray {
        elem: Type,
        len: Option<Box<Expr>>,
        init: Option<Vec<Expr>>,
    },
}
