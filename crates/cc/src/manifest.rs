//! `package.toml`: what a package is and what it needs.
//!
//! ```toml
//! id = "com.example.hello"       # package id: lower-case segments, dots
//! version = 3                    # positive integer, raised by every release
//! label = "Hello"                # display name (optional)
//! kind = "app"                   # or "library" (default: app)
//! window = "statusbar"           # an app's window (default: "app")
//!
//! [permissions]                  # an app's, each with why it asks (for the user)
//! internet = "To fetch the forecast"
//!
//! [requires]                     # libraries, minimum versions
//! "com.example.geo" = 2
//! ```
//!
//! A TOML subset: `key = value` lines (strings, integers, one-line arrays of
//! strings), `#` comments, the tables `[permissions]` and `[requires]`.

use ferrite_format::{permissions, window};

use crate::{Diag, Pos};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub id: String,
    pub version: u32,
    pub label: Option<String>,
    pub library: bool,
    /// `permissions` bits
    pub permissions: u32,
    /// why the app asks for each permission, one a bit set, lowest first
    pub reasons: Vec<String>,
    /// `window` value
    pub window: u16,
    /// package id, minimum version
    pub requires: Vec<(String, u32)>,
}

enum Value {
    Str(String),
    Int(u32),
    /// (no key takes one now: `permissions = [...]` is told what to write)
    List,
}

/// Parse a manifest; errors point into it (file index `file`).
pub fn parse(file: u16, text: &str) -> Result<Manifest, Diag> {
    let mut id = None;
    let mut version = None;
    let mut label = None;
    let mut library = false;
    let mut perms = 0;
    let mut reasons: Vec<(u32, String)> = vec![];
    let mut win = window::APP;
    let mut requires: Vec<(String, u32)> = vec![];
    let mut seen: Vec<String> = vec![];
    // the table the lines are in: none, `[requires]`, `[permissions]`
    let mut table = "";
    let mut tables: Vec<&str> = vec![];
    for (n, raw) in text.lines().enumerate() {
        let pos = |col: usize| Pos {
            file,
            line: n as u32 + 1,
            col: col as u32 + 1,
        };
        let line = strip_comment(raw).trim_end();
        let body = line.trim_start();
        let indent = line.len() - body.len();
        if body.is_empty() {
            continue;
        }
        if body.starts_with('[') {
            let name = match body {
                "[requires]" => "requires",
                "[permissions]" => "permissions",
                _ => {
                    return Err(Diag::new(
                        pos(indent),
                        "the tables are `[permissions]` and `[requires]`",
                    ));
                }
            };
            if tables.contains(&name) || seen.iter().any(|k| k == name) {
                return Err(Diag::new(pos(indent), format!("`{body}` appears twice")));
            }
            tables.push(name);
            table = name;
            continue;
        }
        let Some(eq) = body.find('=') else {
            return Err(Diag::new(pos(indent), "expected `key = value`"));
        };
        let key = body[..eq].trim();
        let key = match key.strip_prefix('"').and_then(|k| k.strip_suffix('"')) {
            Some(k) => k,
            None => key,
        };
        let vcol = indent + eq + 1 + (body[eq + 1..].len() - body[eq + 1..].trim_start().len());
        let value = value(body[eq + 1..].trim()).map_err(|m| Diag::new(pos(vcol), m))?;
        if table == "permissions" {
            let Some(b) = permissions::by_name(key) else {
                let known: Vec<&str> = permissions::NAMES.iter().map(|(n, _)| *n).collect();
                return Err(Diag::new(
                    pos(indent),
                    format!("unknown permission `{key}` (known: {})", known.join(", ")),
                ));
            };
            let Value::Str(why) = value else {
                return Err(Diag::new(pos(vcol), "a permission's value is why the app asks for it: a string"));
            };
            let why = why.trim();
            if why.is_empty() {
                return Err(Diag::new(pos(vcol), "a permission needs a reason: why the app asks for it"));
            }
            if why.chars().count() > REASON_MAX {
                return Err(Diag::new(
                    pos(vcol),
                    format!("a reason is at most {REASON_MAX} characters"),
                ));
            }
            if perms & b != 0 {
                return Err(Diag::new(pos(indent), format!("`{key}` is asked for twice")));
            }
            perms |= b;
            reasons.push((b, why.to_string()));
            continue;
        }
        if table == "requires" {
            check_id(key).map_err(|m| Diag::new(pos(indent), m))?;
            let Value::Int(v) = value else {
                return Err(Diag::new(
                    pos(vcol),
                    "a required version is a positive integer",
                ));
            };
            if requires.iter().any(|(k, _)| k == key) {
                return Err(Diag::new(pos(indent), format!("`{key}` is required twice")));
            }
            requires.push((key.to_string(), v));
            continue;
        }
        if seen.iter().any(|k| k == key) {
            return Err(Diag::new(pos(indent), format!("`{key}` is set twice")));
        }
        seen.push(key.to_string());
        let wrong = |what: &str| Diag::new(pos(vcol), format!("`{key}` is {what}"));
        match (key, value) {
            ("id", Value::Str(s)) => {
                check_id(&s).map_err(|m| Diag::new(pos(vcol), m))?;
                id = Some(s);
            }
            ("id", _) => return Err(wrong("a string")),
            ("version", Value::Int(v)) => version = Some(v),
            ("version", _) => return Err(wrong("a positive integer")),
            ("label", Value::Str(s)) => label = Some(s),
            ("label", _) => return Err(wrong("a string")),
            ("kind", Value::Str(s)) => match s.as_str() {
                "app" => library = false,
                "library" => library = true,
                _ => return Err(wrong("`\"app\"` or `\"library\"`")),
            },
            ("kind", _) => return Err(wrong("`\"app\"` or `\"library\"`")),
            ("permissions", _) => {
                return Err(Diag::new(
                    pos(indent),
                    "permissions are a table, each with why the app asks for it: \
                     `[permissions]`, then `internet = \"To fetch the forecast\"`",
                ));
            }
            ("window", Value::Str(s)) => match window::by_name(&s) {
                Some(w) => win = w,
                None => {
                    let known: Vec<&str> = window::NAMES.iter().map(|(n, _)| *n).collect();
                    return Err(Diag::new(
                        pos(vcol),
                        format!("unknown window `{s}` (known: {})", known.join(", ")),
                    ));
                }
            },
            ("window", _) => return Err(wrong("a string")),
            _ => {
                return Err(Diag::new(
                    pos(indent),
                    format!("unknown key `{key}` (id, version, label, kind, window)"),
                ));
            }
        }
    }
    let start = Pos {
        file,
        line: 1,
        col: 1,
    };
    let id = id.ok_or_else(|| Diag::new(start, "the manifest needs an `id`"))?;
    let version = version.ok_or_else(|| Diag::new(start, "the manifest needs a `version`"))?;
    if library && perms != 0 {
        return Err(Diag::new(
            start,
            "a library has no permissions (the app using it asks for them)",
        ));
    }
    if win != window::APP && library {
        return Err(Diag::new(start, "a library has no window"));
    }
    if win != window::APP && perms & permissions::WINDOWS == 0 {
        return Err(Diag::new(
            start,
            "a window that isn't an app's needs the permission `windows`",
        ));
    }
    reasons.sort_by_key(|r| r.0);
    if requires.iter().any(|(r, _)| *r == id) {
        return Err(Diag::new(start, "a package can't require itself"));
    }
    Ok(Manifest {
        id,
        version,
        label,
        library,
        permissions: perms,
        reasons: reasons.into_iter().map(|r| r.1).collect(),
        window: win,
        requires,
    })
}

/// The longest reason for a permission, in characters (a line or two in the
/// dialog that asks the user).
pub const REASON_MAX: usize = 200;

/// Package ids: dot-separated segments of `a-z 0-9 _`, each starting with a
/// letter.
pub fn check_id(id: &str) -> Result<(), String> {
    let ok = !id.is_empty()
        && id.split('.').all(|s| {
            s.starts_with(|c: char| c.is_ascii_lowercase())
                && s.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        });
    if ok {
        Ok(())
    } else {
        Err(format!(
            "`{id}` isn't a package id (lower-case segments joined by dots: `com.example.app`)"
        ))
    }
}

/// The line without a `#` comment (outside strings).
fn strip_comment(line: &str) -> &str {
    let mut in_str = false;
    for (i, c) in line.char_indices() {
        match c {
            '"' => in_str = !in_str,
            '#' if !in_str => return &line[..i],
            _ => {}
        }
    }
    line
}

fn value(v: &str) -> Result<Value, String> {
    if let Some(s) = v.strip_prefix('"') {
        return string(s).map(Value::Str);
    }
    if let Some(inner) = v.strip_prefix('[') {
        let inner = inner
            .strip_suffix(']')
            .ok_or("a list ends with `]` on its line")?;
        for part in inner.split(',') {
            let p = part.trim();
            if p.is_empty() {
                continue; // `[]`, a trailing comma
            }
            let s = p.strip_prefix('"').ok_or("list items are strings")?;
            string(s)?;
        }
        return Ok(Value::List);
    }
    match v.replace('_', "").parse::<u32>() {
        Ok(n) if n > 0 => Ok(Value::Int(n)),
        _ => Err(format!(
            "expected a string, a positive integer or a list, found `{v}`"
        )),
    }
}

/// A string's text after its opening quote (no escapes).
fn string(s: &str) -> Result<String, String> {
    match s.strip_suffix('"') {
        Some(t) if !t.contains('"') && !t.contains('\\') => Ok(t.to_string()),
        _ => Err("a string is `\"text\"` (no escapes)".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full() {
        let m = parse(
            0,
            r#"
            # a comment
            id = "com.example.hello"
            version = 3
            label = "Hello # world"

            [permissions]
            audio = "To play the alarm"
            internet = "To fetch # the news"

            [requires]
            "com.example.geo" = 2
            ferrite.framework = 1
            "#,
        )
        .unwrap();
        assert_eq!(m.id, "com.example.hello");
        assert_eq!(m.version, 3);
        assert_eq!(m.label.as_deref(), Some("Hello # world"));
        assert!(!m.library);
        assert_eq!(m.permissions, permissions::INTERNET | permissions::AUDIO);
        // (lowest bit first)
        assert_eq!(m.reasons, ["To fetch # the news", "To play the alarm"]);
        assert_eq!(
            m.requires,
            vec![
                ("com.example.geo".into(), 2),
                ("ferrite.framework".into(), 1)
            ]
        );
    }

    #[test]
    fn errors() {
        let cases = [
            ("version = 1", "needs an `id`"),
            ("id = \"a.b\"", "needs a `version`"),
            ("id = \"A.b\"\nversion = 1", "isn't a package id"),
            ("id = \"a..b\"\nversion = 1", "isn't a package id"),
            ("id = \"a\"\nversion = 0", "expected a string"),
            (
                "id = \"a\"\nversion = \"1\"",
                "`version` is a positive integer",
            ),
            ("id = \"a\"\nversion = 1\nversion = 2", "set twice"),
            (
                "id = \"a\"\nversion = 1\nname = \"x\"",
                "unknown key `name`",
            ),
            (
                "id = \"a\"\nversion = 1\n[permissions]\ncamera = \"x\"",
                "unknown permission `camera`",
            ),
            (
                "id = \"a\"\nversion = 1\nkind = \"library\"\n[permissions]\naudio = \"x\"",
                "has no permissions",
            ),
            (
                "id = \"a\"\nversion = 1\npermissions = [\"audio\"]",
                "permissions are a table",
            ),
            ("id = \"a\"\nversion = 1\n[permissions]\naudio = \" \"", "needs a reason"),
            ("id = \"a\"\nversion = 1\n[permissions]\naudio = 1", "why the app asks"),
            (
                "id = \"a\"\nversion = 1\n[permissions]\naudio = \"x\"\naudio = \"y\"",
                "asked for twice",
            ),
            (
                "id = \"a\"\nversion = 1\n[permissions]\n[permissions]",
                "appears twice",
            ),
            (
                "id = \"a\"\nversion = 1\nwindow = \"dock\"",
                "unknown window `dock`",
            ),
            (
                "id = \"a\"\nversion = 1\nwindow = \"statusbar\"",
                "needs the permission `windows`",
            ),
            (
                "id = \"a\"\nversion = 1\nkind = \"library\"\nwindow = \"statusbar\"",
                "has no window",
            ),
            ("id = \"a\"\nversion = 1\n[deps]", "the tables are"),
            (
                "id = \"a\"\nversion = 1\n[requires]\na = 1",
                "require itself",
            ),
            (
                "id = \"a\"\nversion = 1\n[requires]\nb = \"x\"",
                "positive integer",
            ),
        ];
        for (src, want) in cases {
            let e = parse(0, src).expect_err(src).msg;
            assert!(e.contains(want), "{src}: expected `{want}`, got `{e}`");
        }
        let e = parse(0, "id = \"a\"\n  version = x").unwrap_err();
        assert_eq!((e.pos.line, e.pos.col), (2, 13));
    }
}
