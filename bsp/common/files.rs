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
//! committed, so a power loss leaves the old file or the new one. Or
//! changed in place, a part at a time ([`read_at`], [`write_at`],
//! [`set_len`]: an app's SQLite database), lasting once [`sync`] commits.
//! The board's `storage` module re-exports these.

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

/// At most `len` bytes of `dir/name` from `offset` (fewer at its end), if
/// it is a file.
pub fn read_at(dir: &str, name: &str, offset: u64, len: usize) -> Option<Vec<u8>> {
    let at = path(dir, name);
    with(|fs| {
        let Some(ino) = fs.lookup(&at)? else {
            return Ok(None);
        };
        let m = fs.metadata(ino)?;
        if m.kind != Kind::File {
            return Ok(None);
        }
        let n = m.size.saturating_sub(offset).min(len as u64) as usize;
        let mut buf = alloc::vec![0u8; n];
        let got = if n == 0 { 0 } else { fs.read_at(ino, offset, &mut buf)? };
        buf.truncate(got);
        Ok(Some(buf))
    })
    .ok()
    .flatten()
}

/// The bytes of `dir/name`, if it is a file.
pub fn size(dir: &str, name: &str) -> Option<u64> {
    let at = path(dir, name);
    with(|fs| match fs.lookup(&at)? {
        Some(ino) => {
            let m = fs.metadata(ino)?;
            Ok((m.kind == Kind::File).then_some(m.size))
        }
        None => Ok(None),
    })
    .ok()
    .flatten()
}

/// `dir/name`'s inode, the file (and its directories) made if it isn't there.
fn open_or_create(fs: &mut Fs, dir: &str, at: &str) -> Result<ext4_rs::Ino, E> {
    match fs.lookup(at) {
        Ok(Some(ino)) => Ok(ino),
        Ok(None) | Err(E::NotFound) => {
            ensure_dirs(fs, dir)?;
            fs.create(at)
        }
        Err(e) => Err(e),
    }
}

/// Writes `data` into `dir/name` at `offset`, in place (the file made if
/// it isn't there); not committed: [`sync`] does.
pub fn write_at(dir: &str, name: &str, offset: u64, data: &[u8]) -> Result<(), String> {
    let at = path(dir, name);
    with(|fs| {
        let ino = open_or_create(fs, dir, &at)?;
        if fs.metadata(ino)?.kind != Kind::File {
            return Err(E::IsDir);
        }
        if !data.is_empty() && fs.write_at(ino, offset, data)? != data.len() {
            return Err(E::NoSpace);
        }
        Ok(())
    })
    .map_err(error_text)
}

/// `dir/name` made `len` bytes long (the file made if it isn't there); not
/// committed: [`sync`] does.
pub fn set_len(dir: &str, name: &str, len: u64) -> Result<(), String> {
    let at = path(dir, name);
    with(|fs| {
        let ino = open_or_create(fs, dir, &at)?;
        if fs.metadata(ino)?.kind != Kind::File {
            return Err(E::IsDir);
        }
        fs.set_len(ino, len)
    })
    .map_err(error_text)
}

/// Everything written so far committed (lasting through a power cut).
pub fn sync() -> Result<(), String> {
    with(|fs| fs.sync()).map_err(error_text)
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

// ---- the storage (`Ferrite.Storage`): whole paths, their case kept ----

/// The shared storage's folder (`Ferrite.Storage`'s `/`): Android's `/sdcard`.
pub const SHARED: &str = "xxl/shared";

/// What is at path `at` (from `/`): a folder, its bytes, when it changed (seconds since 1970).
pub fn stat_path(at: &str) -> Option<(bool, u64, u32)> {
    with(|fs| match fs.lookup(at)? {
        Some(ino) => {
            let m = fs.metadata(ino)?;
            Ok(Some((m.kind == Kind::Dir, m.size, m.mtime)))
        }
        None => Ok(None),
    })
    .ok()
    .flatten()
}

/// What is in folder `at`: (name, folder, bytes, when it changed), if it is one.
pub fn entries_path(at: &str) -> Option<Vec<(String, bool, u64, u32)>> {
    with(|fs| {
        let Some(ino) = fs.lookup(at)? else {
            return Ok(None);
        };
        if fs.metadata(ino)?.kind != Kind::Dir {
            return Ok(None);
        }
        let mut found = Vec::new();
        fs.read_dir(ino, |e| {
            if e.kind != Kind::Other {
                found.push((String::from_utf8_lossy(e.name).into_owned(), e.ino));
            }
            true
        })?;
        let mut out = Vec::with_capacity(found.len());
        for (name, ino) in found {
            let m = fs.metadata(ino)?;
            let dir = m.kind == Kind::Dir;
            out.push((name, dir, if dir { 0 } else { m.size }, m.mtime));
        }
        Ok(Some(out))
    })
    .ok()
    .flatten()
}

/// At most `len` bytes of file `at` from `offset`, if it is a file.
pub fn read_path(at: &str, offset: u64, len: usize) -> Option<Vec<u8>> {
    with(|fs| {
        let Some(ino) = fs.lookup(at)? else {
            return Ok(None);
        };
        let m = fs.metadata(ino)?;
        if m.kind != Kind::File {
            return Ok(None);
        }
        let n = m.size.saturating_sub(offset).min(len as u64) as usize;
        let mut buf = alloc::vec![0u8; n];
        let got = if n == 0 { 0 } else { fs.read_at(ino, offset, &mut buf)? };
        buf.truncate(got);
        Ok(Some(buf))
    })
    .ok()
    .flatten()
}

/// File `at`'s inode, made if it isn't there (its folder must be).
fn file_at(fs: &mut Fs, at: &str) -> Result<ext4_rs::Ino, E> {
    let ino = match fs.lookup(at)? {
        Some(ino) => ino,
        None => fs.create(at)?,
    };
    if fs.metadata(ino)?.kind != Kind::File {
        return Err(E::IsDir);
    }
    Ok(ino)
}

/// `data` written into file `at` at `offset`, in place (made if it isn't there and its folder
/// is); not committed: [`sync`] does.
pub fn write_path(at: &str, offset: u64, data: &[u8]) -> bool {
    with(|fs| {
        let ino = file_at(fs, at)?;
        if !data.is_empty() && fs.write_at(ino, offset, data)? != data.len() {
            return Err(E::NoSpace);
        }
        Ok(())
    })
    .is_ok()
}

/// File `at` made `len` bytes long (made if it isn't there and its folder is); not committed.
pub fn set_len_path(at: &str, len: u64) -> bool {
    with(|fs| {
        let ino = file_at(fs, at)?;
        fs.set_len(ino, len)
    })
    .is_ok()
}

/// Folder `dir` (from the top, without `/`; lower case) and those above it made.
pub fn make_dirs(dir: &str) -> bool {
    with(|fs| ensure_dirs(fs, dir)).is_ok()
}

/// A folder `at` made (its parent there, the name not taken), committed.
pub fn mkdir_path(at: &str) -> bool {
    with(|fs| {
        fs.mkdir(at)?;
        fs.sync()
    })
    .is_ok()
}

/// File or empty folder `at` removed, committed.
pub fn remove_path(at: &str) -> bool {
    with(|fs| {
        fs.remove(at)?;
        fs.sync()
    })
    .is_ok()
}

/// `from` moved to `to` (a file there replaced, an empty folder by a folder), committed.
pub fn rename_path(from: &str, to: &str) -> bool {
    with(|fs| {
        fs.rename(from, to)?;
        fs.sync()
    })
    .is_ok()
}

/// The folders in folder `dir` (from the top, without `/`).
pub fn folders(dir: &str) -> Vec<String> {
    let at = format!("/{dir}").to_ascii_lowercase();
    entries_path(&at)
        .unwrap_or_default()
        .into_iter()
        .filter(|e| e.1)
        .map(|e| e.0)
        .collect()
}
