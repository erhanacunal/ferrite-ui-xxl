//! The ferrite compiler: C#-like source → `ferrite_format::Module`.
//!
//! A program's sources compile into one module; the framework (`lib/`) is a
//! separate library module the program imports from, linked at load.

pub mod ast;
pub mod codegen;
pub mod dis;
pub mod files;
pub mod lexer;
pub mod manifest;
pub mod net;
pub mod package;
pub mod parser;
pub mod sim;

use std::fmt;

use ferrite_format::Module;

/// A source position: file index, 1-based line and column.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Pos {
    pub file: u16,
    pub line: u32,
    pub col: u32,
}

/// A compile error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diag {
    pub pos: Pos,
    pub msg: String,
}

impl Diag {
    pub fn new(pos: Pos, msg: impl Into<String>) -> Diag {
        Diag {
            pos,
            msg: msg.into(),
        }
    }

    /// As [`render`](Self::render), a warning: `file:line:col: warning: message`.
    pub fn render_warning(&self, names: &[&str]) -> String {
        Diag { msg: format!("warning: {}", self.msg), ..self.clone() }.render(names)
    }

    /// `file:line:col: message` with the file name from `names` (no
    /// position: the whole package, just the message).
    pub fn render(&self, names: &[&str]) -> String {
        if self.pos.line == 0 {
            return self.msg.clone();
        }
        let file = names.get(self.pos.file as usize).copied().unwrap_or("?");
        format!("{file}:{}:{}: {}", self.pos.line, self.pos.col, self.msg)
    }
}

impl fmt::Display for Diag {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}:{}: {}", self.pos.line, self.pos.col, self.msg)
    }
}

/// At most this many errors are told (the compiler stops there).
pub const MAX_ERRORS: usize = 100;

pub struct Source<'a> {
    pub name: &'a str,
    pub text: &'a str,
}

pub use codegen::{CORE_NAMESPACE, Options};

/// What compiling gave: the module (none after an error), every error
/// (`MAX_ERRORS` at most), what it warns of.
pub struct Compiled {
    pub module: Option<Module>,
    pub errors: Vec<Diag>,
    pub warnings: Vec<Diag>,
}

/// Compile `sources` into one module, against the library modules `libs`
/// (their classes are imported, not copied): its first error, if any.
pub fn compile(sources: &[Source], libs: &[Module], opts: &Options) -> Result<Module, Diag> {
    let c = compile_all(sources, libs, opts);
    match c.module {
        Some(m) => Ok(m),
        None => Err(c.errors.into_iter().next().expect("an error")),
    }
}

/// Compile `sources` as `compile` does, telling every error (a file's
/// syntax errors, else its code's) and the warnings.
pub fn compile_all(sources: &[Source], libs: &[Module], opts: &Options) -> Compiled {
    let mut units = Vec::new();
    let mut errors = Vec::new();
    for (i, s) in sources.iter().enumerate() {
        match lexer::lex(i as u16, s.text) {
            Ok(toks) => {
                let (u, e) = parser::Parser::new(toks).unit_all();
                errors.extend(e);
                units.push(u);
            }
            Err(d) => errors.push(d),
        }
    }
    if !errors.is_empty() {
        errors.truncate(MAX_ERRORS);
        return Compiled { module: None, errors, warnings: Vec::new() };
    }
    // a method's source: its file's name, without the folders
    let files: Vec<&str> = sources.iter().map(|s| s.name.rsplit(['/', '\\']).next().unwrap_or(s.name)).collect();
    let (r, mut warnings) = codegen::generate(&units, &files, libs, opts);
    warnings.sort_by_key(|w| (w.pos.file, w.pos.line, w.pos.col));
    match r {
        Ok(m) => Compiled { module: Some(m), errors: Vec::new(), warnings },
        Err(errors) => Compiled { module: None, errors, warnings },
    }
}
