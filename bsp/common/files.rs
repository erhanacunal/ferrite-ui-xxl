//! USERDATA's files, both boards': the mounted ext4 (`ext4_rs`, behind
//! the HAL's ext4 crate; the board's `storage::init` mounts it) behind a
//! spin lock (interrupts are masked on the core that holds it, for the
//! length of one call). Names on disk are lower case. Ours:
//!
//! - [`PACKAGES`] (`xxl/packages/<id>.frx`): installed modules, apps and
//!   libraries (`net` saves them, `apps` loads them);
//! - [`PSTORE_FILE`] in [`DIR`] (`xxl/pstore.txt`): the last report a HAL
//!   test left in the pstore (the phone's firmware saves it at boot);
//! - [`BOOT_FILE`] in [`DIR`] (`xxl/boot.txt`): the package id of the app to
//!   run at boot;
//! - [`DATA`] (`xxl/data/<id>/`): each app's own files (`Ferrite.Files`,
//!   `BoardFiles` in `process`);
//! - [`SYSTEM_DIR`] (`system/`): the board's WiFi settings and chip firmware,
//!   shared with uart_boot (read only here; [`STAND_IN`] while there is no
//!   file system).
//!
//! Files are replaced whole: written as `NAME.new`, renamed over `NAME`,
//! committed, so a power loss leaves the old file or the new one. The board's
//! `storage` module re-exports these.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::hal::SpinLock;
use crate::hal::ext4_rs::{self, Error as E, Ext4, Kind};

pub const DIR: &str = "xxl";
pub const PACKAGES: &str = "xxl/packages";
pub const DATA: &str = "xxl/data";
pub const BOOT_FILE: &str = "boot.txt";
/// In [`DIR`]: the last report a HAL test left in the pstore (the phone's firmware).
pub const PSTORE_FILE: &str = "pstore.txt";
pub const SYSTEM_DIR: &str = "system";

/// The file system on the board's block device.
pub type Fs = Ext4<crate::hal::Blocks>;

/// The mounted file system (`storage::init` puts it here).
pub static FS: SpinLock<Option<Box<Fs>>> = SpinLock::new(None);

/// Files [`read`] gives while no file system is mounted: (path as
/// [`path`] makes it, bytes). The tablet's `storage` puts CACHE's
/// `SYSTEM/` here while USERDATA isn't formatted, so its WiFi comes up.
pub static STAND_IN: SpinLock<Vec<(String, Vec<u8>)>> = SpinLock::new(Vec::new());

fn path(dir: &str, name: &str) -> String {
    format!("/{dir}/{name}").to_ascii_lowercase()
}

/// `f` on the mounted file system; `Err(None)` when there is none.
fn with<T>(f: impl FnOnce(&mut Fs) -> Result<T, E>) -> Result<T, Option<E>> {
    let mut g = FS.lock();
    let fs = g.as_deref_mut().ok_or(None)?;
    f(fs).map_err(Some)
}

/// Text for an error of [`with`].
pub fn error_text(e: Option<E>) -> String {
    match e {
        None => String::from("no storage (USERDATA not mounted)"),
        Some(e) => format!("{e}"),
    }
}

/// `dir/name` whole, if it is a file of at most `max` bytes.
pub fn read(dir: &str, name: &str, max: usize) -> Option<Vec<u8>> {
    let at = path(dir, name);
    let found = with(|fs| {
        let Some(ino) = fs.lookup(&at)? else {
            return Ok(None);
        };
        let m = fs.metadata(ino)?;
        if m.kind != Kind::File || m.size > max as u64 {
            return Ok(None);
        }
        let mut buf = alloc::vec![0u8; m.size as usize];
        let n = fs.read_at(ino, 0, &mut buf)?;
        buf.truncate(n);
        Ok(Some(buf))
    });
    match found {
        Ok(data) => data,
        Err(None) => STAND_IN
            .lock()
            .iter()
            .find(|(p, d)| *p == at && d.len() <= max)
            .map(|(_, d)| d.clone()),
        Err(Some(_)) => None,
    }
}

fn ensure_dirs(fs: &mut Fs, dir: &str) -> Result<(), E> {
    let mut at = String::new();
    for c in dir.split('/').filter(|c| !c.is_empty()) {
        at.push('/');
        at.push_str(&c.to_ascii_lowercase());
        match fs.mkdir(&at) {
            Ok(_) | Err(E::Exists) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Writes `dir/name` whole (directories made as needed) and commits.
pub fn write(dir: &str, name: &str, data: &[u8]) -> Result<(), String> {
    let target = path(dir, name);
    let temporary = format!("{target}.new");
    with(|fs| {
        let r = (|| {
            ensure_dirs(fs, dir)?;
            match fs.remove(&temporary) {
                Ok(()) | Err(E::NotFound) => {}
                Err(e) => return Err(e),
            }
            let ino = fs.create(&temporary)?;
            if fs.write_at(ino, 0, data)? != data.len() {
                return Err(E::NoSpace);
            }
            fs.rename(&temporary, &target)?;
            fs.sync()
        })();
        if r.is_err() {
            let _ = fs.remove(&temporary);
            let _ = fs.sync();
        }
        r
    })
    .map_err(error_text)
}

/// Removes `dir/name`; whether it was there.
pub fn remove(dir: &str, name: &str) -> Result<bool, String> {
    let at = path(dir, name);
    with(|fs| match fs.remove(&at) {
        Ok(()) => fs.sync().map(|_| true),
        Err(E::NotFound) => Ok(false),
        Err(e) => Err(e),
    })
    .map_err(error_text)
}

/// USERDATA's size and what is free of it, in bytes.
pub fn usage() -> Option<(u64, u64)> {
    let s = with(|fs| Ok(fs.stats())).ok()?;
    let block = ext4_rs::BLOCK_SIZE as u64;
    Some((s.blocks * block, s.free_blocks * block))
}

/// The bytes of the files under `dir`, its directories' too (0 when it
/// isn't there).
pub fn tree_size(dir: &str) -> u64 {
    fn walk(fs: &mut Fs, ino: u32, depth: u32) -> Result<u64, E> {
        let mut found = Vec::new();
        fs.read_dir(ino, |e| {
            if e.name != b"." && e.name != b".." && e.kind != Kind::Other {
                found.push((e.ino, e.kind));
            }
            true
        })?;
        let mut total = 0;
        for (ino, kind) in found {
            total += match kind {
                Kind::Dir if depth < 8 => walk(fs, ino, depth + 1)?,
                Kind::Dir => 0,
                _ => fs.metadata(ino)?.size,
            };
        }
        Ok(total)
    }
    let at = format!("/{dir}").to_ascii_lowercase();
    with(|fs| match fs.lookup(&at)? {
        Some(ino) => walk(fs, ino, 0),
        None => Ok(0),
    })
    .unwrap_or(0)
}

/// The files in `dir`: (name, size). Empty when it isn't there.
pub fn list(dir: &str) -> Result<Vec<(String, u64)>, String> {
    let at = format!("/{dir}").to_ascii_lowercase();
    with(|fs| {
        let Some(ino) = fs.lookup(&at)? else {
            return Ok(Vec::new());
        };
        let mut names = Vec::new();
        fs.read_dir(ino, |e| {
            if e.kind == Kind::File {
                names.push((String::from_utf8_lossy(e.name).into_owned(), e.ino));
            }
            true
        })?;
        let mut out = Vec::with_capacity(names.len());
        for (n, ino) in names {
            out.push((n, fs.metadata(ino)?.size));
        }
        Ok(out)
    })
    .map_err(error_text)
}
