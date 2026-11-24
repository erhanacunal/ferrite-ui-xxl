//! Tokens.

use crate::{Diag, Pos};

#[derive(Clone, Debug, PartialEq)]
pub enum Tok {
    Ident(String),
    Int(i64),
    /// a keyword or punctuation, as written
    Sym(&'static str),
    Eof,
}

const KEYWORDS: &[&str] = &[
    "class",
    "static",
    "extern",
    "public",
    "private",
    "protected",
    "void",
    "int",
    "bool",
    "var",
    "new",
    "return",
    "if",
    "else",
    "while",
    "for",
    "true",
    "false",
    "null",
    "this",
    "break",
    "continue",
    "namespace",
    "using",
    "interface",
    "abstract",
    "virtual",
    "override",
    "base",
    "is",
    "as",
];

// Longest first.
const PUNCT: &[&str] = &[
    ">>>=", "<<=", ">>=", ">>>", "&&", "||", "==", "!=", "<=", ">=", "<<", ">>", "++", "--", "+=",
    "-=", "*=", "/=", "%=", "&=", "|=", "^=", "{", "}", "(", ")", ";", ",", ".", "=", "+", "-",
    "*", "/", "%", "<", ">", "!", "~", "&", "|", "^", "[", "]", ":", "?",
];

pub struct Token {
    pub tok: Tok,
    pub pos: Pos,
}

pub fn lex(file: u16, src: &str) -> Result<Vec<Token>, Diag> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let (mut i, mut line, mut col) = (0usize, 1u32, 1u32);
    let pos = |line, col| Pos { file, line, col };
    while i < b.len() {
        let ch = b[i];
        // whitespace and comments
        if ch == b'\n' {
            i += 1;
            line += 1;
            col = 1;
            continue;
        }
        if ch.is_ascii_whitespace() {
            i += 1;
            col += 1;
            continue;
        }
        if b[i..].starts_with(b"//") {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b[i..].starts_with(b"/*") {
            let start = pos(line, col);
            i += 2;
            col += 2;
            loop {
                if i >= b.len() {
                    return Err(Diag::new(start, "unterminated comment"));
                }
                if b[i..].starts_with(b"*/") {
                    i += 2;
                    col += 2;
                    break;
                }
                if b[i] == b'\n' {
                    line += 1;
                    col = 1;
                } else {
                    col += 1;
                }
                i += 1;
            }
            continue;
        }
        let p = pos(line, col);
        let start = i;
        if ch.is_ascii_alphabetic() || ch == b'_' {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            let word = &src[start..i];
            let tok = match KEYWORDS.iter().find(|k| **k == word) {
                Some(k) => Tok::Sym(k),
                None => Tok::Ident(word.to_string()),
            };
            out.push(Token { tok, pos: p });
        } else if ch.is_ascii_digit() {
            let (radix, digits) = if b[i..].starts_with(b"0x") || b[i..].starts_with(b"0X") {
                i += 2;
                (16, i)
            } else {
                (10, i)
            };
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            let text: String = src[digits..i].chars().filter(|&c| c != '_').collect();
            let v = i64::from_str_radix(&text, radix)
                .ok()
                .filter(|&v| v <= u32::MAX as i64)
                .ok_or_else(|| Diag::new(p, format!("bad number `{}`", &src[start..i])))?;
            out.push(Token {
                tok: Tok::Int(v),
                pos: p,
            });
        } else {
            let rest = &src[i..];
            let Some(s) = PUNCT.iter().find(|s| rest.starts_with(**s)) else {
                let c = rest.chars().next().unwrap();
                return Err(Diag::new(p, format!("unexpected character `{c}`")));
            };
            i += s.len();
            out.push(Token {
                tok: Tok::Sym(s),
                pos: p,
            });
        }
        col += (i - start) as u32;
    }
    out.push(Token {
        tok: Tok::Eof,
        pos: pos(line, col),
    });
    Ok(out)
}
