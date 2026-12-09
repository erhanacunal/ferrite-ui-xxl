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

pub struct Source<'a> {
    pub name: &'a str,
    pub text: &'a str,
}

pub use codegen::{CORE_NAMESPACE, Options};

/// Compile `sources` into one module, against the library modules `libs`
/// (their classes are imported, not copied).
pub fn compile(sources: &[Source], libs: &[Module], opts: &Options) -> Result<Module, Diag> {
    let mut units = Vec::new();
    for (i, s) in sources.iter().enumerate() {
        let toks = lexer::lex(i as u16, s.text)?;
        units.push(parser::Parser::new(toks).unit()?);
    }
    // a method's source: its file's name, without the folders
    let files: Vec<&str> = sources.iter().map(|s| s.name.rsplit(['/', '\\']).next().unwrap_or(s.name)).collect();
    codegen::generate(&units, &files, libs, opts)
}
