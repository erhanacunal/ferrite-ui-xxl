//! The ferrite compiler: C#-like source → `ferrite_format::Module`.
//!
//! All sources of a program (its files plus the framework library in `lib/`)
//! are compiled together into one module.

pub mod ast;
pub mod codegen;
pub mod dis;
pub mod lexer;
pub mod parser;

use std::fmt;

use ferrite_format::Module;

/// A source position: file index, 1-based line and column.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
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
        Diag { pos, msg: msg.into() }
    }

    /// `file:line:col: message` with the file name from `names`.
    pub fn render(&self, names: &[&str]) -> String {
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

/// Compile `sources` into one module. With `require_entry` a `Program`
/// class must exist (an app); without, it is optional (a library).
pub fn compile(sources: &[Source], require_entry: bool) -> Result<Module, Diag> {
    let mut classes = Vec::new();
    for (i, s) in sources.iter().enumerate() {
        let toks = lexer::lex(i as u16, s.text)?;
        classes.extend(parser::Parser::new(toks).unit()?);
    }
    codegen::generate(&classes, require_entry)
}
