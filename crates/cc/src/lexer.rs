//! Tokens.

use crate::{Diag, Pos};

#[derive(Clone, Debug, PartialEq)]
pub enum Tok {
    Ident(String),
    Int(i64),
    Float(f32),
    /// a character literal (a code point)
    Char(u32),
    /// a string literal's text (escapes resolved)
    Str(String),
    /// a keyword or punctuation, as written
    Sym(&'static str),
    /// `$"..."`: its text and its holes, in order
    Interp(Vec<Piece>),
    Eof,
}

/// A part of an interpolated string.
#[derive(Clone, Debug, PartialEq)]
pub enum Piece {
    /// text (escapes and `{{` / `}}` resolved)
    Text(String),
    /// `{expr,align:format}`: the expression's tokens (ending with `Eof`),
    /// the width (negative: on the left) and the format, as written
    Hole {
        toks: Vec<Token>,
        align: Option<i64>,
        format: Option<String>,
        pos: Pos,
    },
}

const KEYWORDS: &[&str] = &[
    "class",
    "static",
    "const",
    "extern",
    "public",
    "private",
    "protected",
    "void",
    "int",
    "bool",
    "char",
    "byte",
    "float",
    "string",
    "var",
    "foreach",
    "switch",
    "case",
    "default",
    "delegate",
    "event",
    "in",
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
    "try",
    "catch",
    "finally",
    "throw",
    "lock",
    "async",
    "await",
];

// Longest first.
const PUNCT: &[&str] = &[
    ">>>=", "<<=", ">>=", ">>>", "??=", "&&", "||", "==", "!=", "<=", ">=", "<<", ">>", "++", "--", "+=", "??", "?.", "?[",
    "-=", "*=", "/=", "%=", "&=", "|=", "^=", "=>", "{", "}", "(", ")", ";", ",", ".", "=", "+",
    "-", "*", "/", "%", "<", ">", "!", "~", "&", "|", "^", "[", "]", ":", "?",
];

#[derive(Clone, Debug, PartialEq)]
pub struct Token {
    pub tok: Tok,
    pub pos: Pos,
}

/// A `\` escape's character (`e` the byte after the `\`).
fn escape(e: u8) -> Option<char> {
    Some(match e {
        b'n' => '\n',
        b't' => '\t',
        b'r' => '\r',
        b'0' => '\0',
        b'\\' => '\\',
        b'"' => '"',
        b'\'' => '\'',
        _ => return None,
    })
}

const BAD_ESCAPE: &str = "unknown escape (`\\n \\t \\r \\0 \\\\ \\\" \\'`)";

pub fn lex(file: u16, src: &str) -> Result<Vec<Token>, Diag> {
    lex_at(file, src, 1, 1)
}

/// The tokens of `src`, which starts at `line`, `col` of the file.
fn lex_at(file: u16, src: &str, line: u32, col: u32) -> Result<Vec<Token>, Diag> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let (mut i, mut line, mut col) = (0usize, line, col);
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
        if b[i..].starts_with(b"$\"") {
            let (pieces, end) = interpolated(file, src, i, line, col)?;
            col += src[i..end].chars().count() as u32;
            i = end;
            out.push(Token {
                tok: Tok::Interp(pieces),
                pos: p,
            });
            continue;
        }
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
        } else if ch == b'"' || ch == b'\'' {
            // a string, or a character (its code as an int)
            let quote = ch;
            i += 1;
            let mut text = String::new();
            loop {
                let Some(&c) = b.get(i) else {
                    return Err(Diag::new(p, "unterminated literal"));
                };
                if c == b'\n' {
                    return Err(Diag::new(p, "unterminated literal (a line break inside)"));
                }
                i += 1;
                if c == quote {
                    break;
                }
                if c != b'\\' {
                    // copy the whole UTF-8 character
                    let n = src[i - 1..].chars().next().unwrap().len_utf8();
                    text.push_str(&src[i - 1..i - 1 + n]);
                    i += n - 1;
                    continue;
                }
                let e = b.get(i).copied().unwrap_or(0);
                i += 1;
                text.push(escape(e).ok_or_else(|| Diag::new(p, BAD_ESCAPE))?);
            }
            let tok = if quote == b'"' {
                Tok::Str(text)
            } else {
                let mut cs = text.chars();
                match (cs.next(), cs.next()) {
                    (Some(c), None) => Tok::Char(c as u32),
                    _ => return Err(Diag::new(p, "a character literal holds one character")),
                }
            };
            col += src[start..i].chars().count() as u32;
            out.push(Token { tok, pos: p });
            continue;
        } else if ch.is_ascii_digit() && !(b[i..].starts_with(b"0x") || b[i..].starts_with(b"0X")) {
            // decimal: an int, or a float with `.digits`, an exponent or `f`
            while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'_') {
                i += 1;
            }
            let mut is_float = false;
            if b.get(i) == Some(&b'.') && b.get(i + 1).is_some_and(|c| c.is_ascii_digit()) {
                is_float = true;
                i += 1;
                while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'_') {
                    i += 1;
                }
            }
            if matches!(b.get(i), Some(b'e' | b'E')) {
                let mut j = i + 1;
                if matches!(b.get(j), Some(b'+' | b'-')) {
                    j += 1;
                }
                if b.get(j).is_some_and(|c| c.is_ascii_digit()) {
                    is_float = true;
                    i = j;
                    while i < b.len() && b[i].is_ascii_digit() {
                        i += 1;
                    }
                }
            }
            let text: String = src[start..i].chars().filter(|&c| c != '_').collect();
            if matches!(b.get(i), Some(b'f' | b'F')) {
                is_float = true;
                i += 1;
            }
            if i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                return Err(Diag::new(p, format!("bad number `{}`", &src[start..=i])));
            }
            let tok = if is_float {
                let v: f32 = text
                    .parse()
                    .map_err(|_| Diag::new(p, format!("bad number `{text}`")))?;
                Tok::Float(v)
            } else {
                let v = text
                    .parse::<i64>()
                    .ok()
                    .filter(|&v| v <= u32::MAX as i64)
                    .ok_or_else(|| Diag::new(p, format!("bad number `{}`", &src[start..i])))?;
                Tok::Int(v)
            };
            out.push(Token { tok, pos: p });
        } else if ch.is_ascii_digit() {
            let (radix, digits) = {
                i += 2;
                (16, i)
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

/// The interpolated string `$"..."` at `src[at..]` (at `line`, `col`):
/// its pieces and where it ends.
fn interpolated(
    file: u16,
    src: &str,
    at: usize,
    line: u32,
    col: u32,
) -> Result<(Vec<Piece>, usize), Diag> {
    let b = src.as_bytes();
    let p = Pos { file, line, col };
    // the position of byte `k` (on the same line)
    let at_byte = |k: usize| Pos {
        col: col + src[at..k].chars().count() as u32,
        ..p
    };
    let unterminated = |k: usize| {
        let why = if b.get(k) == Some(&b'\n') {
            "unterminated literal (a line break inside)"
        } else {
            "unterminated literal"
        };
        Diag::new(p, why)
    };
    let mut pieces = Vec::new();
    let mut text = String::new();
    let mut i = at + 2;
    loop {
        let Some(&c) = b.get(i).filter(|&&c| c != b'\n') else {
            return Err(unterminated(i));
        };
        match c {
            b'"' => {
                i += 1;
                break;
            }
            b'\\' => {
                let e = b.get(i + 1).copied().unwrap_or(0);
                text.push(escape(e).ok_or_else(|| Diag::new(p, BAD_ESCAPE))?);
                i += 2;
            }
            b'{' if b.get(i + 1) == Some(&b'{') => {
                text.push('{');
                i += 2;
            }
            b'}' if b.get(i + 1) == Some(&b'}') => {
                text.push('}');
                i += 2;
            }
            b'}' => {
                return Err(Diag::new(
                    at_byte(i),
                    "a `}` alone in an interpolated string (`}}` writes one)",
                ));
            }
            b'{' => {
                if !text.is_empty() {
                    pieces.push(Piece::Text(core::mem::take(&mut text)));
                }
                let hp = at_byte(i);
                let start = i + 1;
                // the expression ends at a `,` or `:` outside brackets
                // (`?:` goes in parentheses), or at the closing `}`
                let (mut j, mut depth) = (start, 0i32);
                let (mut comma, mut colon) = (None, None);
                loop {
                    let Some(&c) = b.get(j).filter(|&&c| c != b'\n') else {
                        return Err(unterminated(j));
                    };
                    match c {
                        b'"' | b'\'' if colon.is_none() => {
                            // a literal inside: skipped
                            j += 1;
                            loop {
                                match b.get(j) {
                                    None | Some(b'\n') => return Err(unterminated(j)),
                                    Some(b'\\') => j += 2,
                                    Some(&q) if q == c => break,
                                    _ => j += 1,
                                }
                            }
                        }
                        b'(' | b'[' | b'{' if colon.is_none() => depth += 1,
                        b')' | b']' if colon.is_none() => depth -= 1,
                        b'}' if depth > 0 && colon.is_none() => depth -= 1,
                        b'}' => break,
                        b',' if depth == 0 && comma.is_none() && colon.is_none() => {
                            comma = Some(j)
                        }
                        b':' if depth == 0 && colon.is_none() => colon = Some(j),
                        _ => {}
                    }
                    j += 1;
                }
                let end = comma.or(colon).unwrap_or(j);
                if src[start..end].trim().is_empty() {
                    return Err(Diag::new(hp, "an empty `{}` in an interpolated string"));
                }
                let toks = lex_at(file, &src[start..end], line, at_byte(start).col)?;
                let align = match comma {
                    Some(k) => Some(
                        src[k + 1..colon.unwrap_or(j)]
                            .trim()
                            .parse::<i64>()
                            .ok()
                            .filter(|v| v.abs() <= 1000)
                            .ok_or_else(|| {
                                Diag::new(
                                    at_byte(k),
                                    "a hole's width is a number up to 1000 (`{x,8}`; `{x,-8}`: on the left)",
                                )
                            })?,
                    ),
                    None => None,
                };
                let format = colon
                    .map(|k| src[k + 1..j].to_string())
                    .filter(|f| !f.is_empty());
                pieces.push(Piece::Hole {
                    toks,
                    align,
                    format,
                    pos: hp,
                });
                i = j + 1;
            }
            _ => {
                let n = src[i..].chars().next().unwrap().len_utf8();
                text.push_str(&src[i..i + n]);
                i += n;
            }
        }
    }
    if !text.is_empty() {
        pieces.push(Piece::Text(text));
    }
    Ok((pieces, i))
}
