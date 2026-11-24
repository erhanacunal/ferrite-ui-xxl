//! Packages: where a module comes from, and what an app needs loaded.
//!
//! A package id resolves to the installed module (`storage::PACKAGES`,
//! `<id>.frx`) if there is one, else to the one compiled into the image
//! (`bundle.bin`, build.rs: the framework, the default app and its
//! libraries). So `fr install` may replace even the framework without a new
//! firmware. An app's modules load dependencies first (its `requires`,
//! depth first).

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use ferrite_format::Module;
use ferrite_vm::{Native, Natives, Program};

use crate::storage;

/// The modules compiled into the image, dependencies first, the default app
/// last.
static BUNDLE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/bundle.bin"));

/// Largest module accepted.
pub const MODULE_MAX: usize = 8 << 20;

/// The image's modules: (package id, bytes).
pub fn bundled() -> Vec<(String, &'static [u8])> {
    let word = |at: usize| u32::from_le_bytes(BUNDLE[at..at + 4].try_into().unwrap()) as usize;
    let mut out = Vec::new();
    let mut at = 4;
    for _ in 0..word(0) {
        let len = word(at);
        let bytes = &BUNDLE[at + 4..at + 4 + len];
        at += 4 + len;
        if let Ok(m) = Module::read(bytes) {
            out.push((m.str(m.name).to_string(), bytes));
        }
    }
    out
}

/// The image's default app.
pub fn default_app() -> String {
    bundled().pop().map_or_else(String::new, |(id, _)| id)
}

pub fn file_name(id: &str) -> String {
    format!("{id}.frx")
}

/// A package id as a file name allows: `[a-z0-9._-]`, not starting with `.`.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 100
        && !id.starts_with('.')
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
}

/// Package `id`'s module: `extra` if it is that one (being installed), the
/// installed one, else the image's. An installed one this firmware can't
/// read (a module format older than it) gives way to the image's, if any.
fn find(id: &str, extra: Option<(&str, &[u8])>) -> Result<Module, String> {
    let read = |b: &[u8]| Module::read(b).map_err(|e| format!("{id}: bad module ({e:?})"));
    if let Some((x, b)) = extra
        && x == id
    {
        return read(b);
    }
    let bundled = bundled().into_iter().find(|(x, _)| x == id);
    if let Some(b) = storage::read(storage::PACKAGES, &file_name(id), MODULE_MAX) {
        match (read(&b), &bundled) {
            (Err(e), Some(_)) => crate::out::say!("{e}: the image's instead"),
            (r, _) => return r,
        }
    }
    match bundled {
        Some((_, b)) => read(b),
        None => Err(format!("package {id} is not installed")),
    }
}

/// `id` and everything it requires, dependencies first.
pub fn modules(id: &str, extra: Option<(&str, &[u8])>) -> Result<Vec<Module>, String> {
    let mut out: Vec<Module> = Vec::new();
    // depth first: (id, its requires taken yet)
    let mut stack: Vec<(String, Option<Module>)> = alloc::vec![(id.to_string(), None)];
    let mut open: Vec<String> = Vec::new();
    while let Some((x, m)) = stack.pop() {
        if out.iter().any(|m| m.str(m.name) == x) {
            continue;
        }
        match m {
            Some(m) => {
                open.retain(|o| *o != x);
                out.push(m);
            }
            None => {
                if open.contains(&x) {
                    return Err(format!("packages require each other: {x}"));
                }
                let m = find(&x, extra)?;
                let reqs: Vec<String> = m
                    .requires
                    .iter()
                    .map(|r| m.str(r.name).to_string())
                    .collect();
                open.push(x.clone());
                stack.push((x, Some(m)));
                for r in reqs.into_iter().rev() {
                    stack.push((r, None));
                }
            }
        }
    }
    Ok(out)
}

/// A program of `mods` (dependencies first), linked.
pub fn link(mods: Vec<Module>) -> Result<Program, String> {
    let mut prog = Program::new();
    for m in mods {
        let id = m.str(m.name).to_string();
        prog.load(m, &mut Board)
            .map_err(|e| format!("load {id}: {e:?}"))?;
    }
    Ok(prog)
}

/// The board's natives (`main::Console` runs them).
pub struct Board;

pub const PRINT: u32 = 1;
pub const LOG: u32 = 2;
pub const MICROS: u32 = 3;

impl Natives for Board {
    fn resolve(&mut self, class: &str, method: &str) -> Option<Native> {
        match (class, method) {
            ("Ferrite.Debug", "Print") => Some(Native::open(PRINT)),
            ("Ferrite.Debug", "Log") => Some(Native::open(LOG)),
            ("Ferrite.Debug", "Micros") => Some(Native::open(MICROS)),
            _ => None,
        }
    }
}
