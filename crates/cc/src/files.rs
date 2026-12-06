//! `Ferrite.Files` and `Ferrite.Storage` on the host (`Vm::files`): the apps' files and the
//! shared storage in memory (the sim's own, so the same inputs give the same pixels; gone when
//! it ends) or in a directory (`--data DIR`: an app's in `DIR/<app id>/`, the shared volume in
//! `DIR/@shared/`, kept from run to run). The store is this thread's: a `Sim` and `fr run`
//! each set theirs.
//!
//! A volume (`ferrite_vm::Files`' `vol`) is `""`, the shared one, or an app's id; a path in it
//! (`rel`) is parts joined by `/`, checked before they get here (`ferrite_vm::storage`); `""`
//! is the volume's top, there before anything is in it. An app's own files (`Ferrite.Files`)
//! are the files at its volume's top.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;

use ferrite_vm::FileEntry;

/// A thing in memory.
enum Node {
    File(Vec<u8>),
    Dir,
}

/// (volume, path) to what is there; a volume's top is not in it.
type Tree = BTreeMap<(String, String), Node>;

enum Store {
    Memory(Tree),
    Dir(PathBuf),
}

thread_local! {
    static STORE: RefCell<Store> = const { RefCell::new(Store::Memory(BTreeMap::new())) };
}

/// The folder the shared volume is in, in `--data DIR` (no package id starts so).
const SHARED_DIR: &str = "@shared";

/// From now on this thread's apps keep their files in memory, none yet.
pub fn use_memory() {
    STORE.with(|s| *s.borrow_mut() = Store::Memory(BTreeMap::new()));
}

/// From now on this thread's apps keep their files in `dir/<app id>/`, the shared storage in
/// `dir/@shared/`.
pub fn use_dir(dir: PathBuf) {
    STORE.with(|s| *s.borrow_mut() = Store::Dir(dir));
}

fn key(vol: &str, rel: &str) -> (String, String) {
    (vol.into(), rel.into())
}

/// Volume `vol`'s folder in `d`.
fn top(d: &std::path::Path, vol: &str) -> PathBuf {
    d.join(if vol.is_empty() { SHARED_DIR } else { vol })
}

/// `rel` of volume `vol` in `d`.
fn at(d: &std::path::Path, vol: &str, rel: &str) -> PathBuf {
    let mut p = top(d, vol);
    for part in rel.split('/').filter(|p| !p.is_empty()) {
        p.push(part);
    }
    p
}

/// `rel`'s folder ("" for a thing at the top).
fn parent(rel: &str) -> &str {
    rel.rfind('/').map_or("", |i| &rel[..i])
}

/// Whether folder `rel` of volume `vol` is in memory `m` (the top always is).
fn is_dir(m: &Tree, vol: &str, rel: &str) -> bool {
    rel.is_empty() || matches!(m.get(&key(vol, rel)), Some(Node::Dir))
}

/// The keys in memory `m` under `rel` of volume `vol` (not it).
fn under(m: &Tree, vol: &str, rel: &str) -> Vec<(String, String)> {
    let prefix = if rel.is_empty() { String::new() } else { format!("{rel}/") };
    (m.keys())
        .filter(|k| k.0 == vol && k.1.starts_with(&prefix) && k.1 != rel)
        .cloned()
        .collect()
}

/// A file's or a folder's entry from its metadata.
fn entry_of(name: String, m: &std::fs::Metadata) -> FileEntry {
    let modified = (m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    FileEntry { name, dir: m.is_dir(), size: if m.is_dir() { 0 } else { m.len() }, modified }
}

/// File `name` of app `app`, if there is one.
pub fn read(app: &str, name: &str) -> Option<Vec<u8>> {
    STORE.with(|s| match &*s.borrow() {
        Store::Memory(m) => match m.get(&key(app, name)) {
            Some(Node::File(d)) => Some(d.clone()),
            _ => None,
        },
        Store::Dir(d) => std::fs::read(at(d, app, name)).ok(),
    })
}

/// Makes file `name` of app `app` hold `data`: whether it was written.
pub fn write(app: &str, name: &str, data: &[u8]) -> bool {
    STORE.with(|s| match &mut *s.borrow_mut() {
        Store::Memory(m) => match m.get(&key(app, name)) {
            Some(Node::Dir) => false,
            _ => {
                m.insert(key(app, name), Node::File(data.to_vec()));
                true
            }
        },
        Store::Dir(d) => {
            // whole or not at all: written aside, renamed over it
            let dir = top(d, app);
            let new = dir.join(format!("{name}.new"));
            let ok = std::fs::create_dir_all(&dir).is_ok()
                && std::fs::write(&new, data).is_ok()
                && std::fs::rename(&new, dir.join(name)).is_ok();
            if !ok {
                let _ = std::fs::remove_file(&new);
            }
            ok
        }
    })
}

/// Removes file `name` of app `app`: whether it was there.
pub fn delete(app: &str, name: &str) -> bool {
    STORE.with(|s| match &mut *s.borrow_mut() {
        Store::Memory(m) => match m.get(&key(app, name)) {
            Some(Node::File(_)) => m.remove(&key(app, name)).is_some(),
            _ => false,
        },
        Store::Dir(d) => std::fs::remove_file(at(d, app, name)).is_ok(),
    })
}

/// Everything of app `app` removed, its folders too (it was uninstalled).
pub fn clear_app(app: &str) {
    STORE.with(|s| match &mut *s.borrow_mut() {
        Store::Memory(m) => m.retain(|k, _| k.0 != app),
        Store::Dir(d) => {
            let _ = std::fs::remove_dir_all(top(d, app));
        }
    })
}

/// The names of app `app`'s files.
pub fn list(app: &str) -> Vec<String> {
    STORE.with(|s| match &*s.borrow() {
        Store::Memory(m) => (m.iter())
            .filter(|(k, n)| k.0 == app && !k.1.contains('/') && matches!(n, Node::File(_)))
            .map(|(k, _)| k.1.clone())
            .collect(),
        Store::Dir(d) => match std::fs::read_dir(top(d, app)) {
            Ok(rd) => rd
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
                .filter_map(|e| e.file_name().into_string().ok())
                .collect(),
            Err(_) => Vec::new(),
        },
    })
}

/// Up to `len` bytes of file `rel` of volume `vol` from `offset`, if it is a file.
pub fn read_at(vol: &str, rel: &str, offset: u64, len: usize) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    STORE.with(|s| match &*s.borrow() {
        Store::Memory(m) => {
            let Some(Node::File(d)) = m.get(&key(vol, rel)) else { return None };
            let start = usize::try_from(offset).unwrap_or(usize::MAX).min(d.len());
            Some(d[start..start.saturating_add(len).min(d.len())].to_vec())
        }
        Store::Dir(d) => {
            let p = at(d, vol, rel);
            if !p.is_file() {
                return None;
            }
            let mut f = std::fs::File::open(p).ok()?;
            f.seek(SeekFrom::Start(offset)).ok()?;
            let mut out = Vec::new();
            f.take(len as u64).read_to_end(&mut out).ok()?;
            Some(out)
        }
    })
}

/// The bytes of file `name` of app `app`, if there is one.
pub fn size(app: &str, name: &str) -> Option<u64> {
    entry(app, name).filter(|e| !e.dir).map(|e| e.size)
}

/// File `rel` of volume `vol` to read and write, made if it isn't there (its folder must be).
fn open_rw(d: &std::path::Path, vol: &str, rel: &str) -> Option<std::fs::File> {
    let p = at(d, vol, rel);
    if rel.contains('/') {
        if !p.parent()?.is_dir() {
            return None;
        }
    } else {
        std::fs::create_dir_all(top(d, vol)).ok()?;
    }
    let mut o = std::fs::OpenOptions::new();
    o.read(true).write(true).create(true).truncate(false);
    o.open(p).ok()
}

/// The file `rel` of volume `vol` in memory `m`, made if it isn't there and its folder is.
fn file_mut<'a>(m: &'a mut Tree, vol: &str, rel: &str) -> Option<&'a mut Vec<u8>> {
    if !is_dir(m, vol, parent(rel)) {
        return None;
    }
    match m.entry(key(vol, rel)).or_insert_with(|| Node::File(Vec::new())) {
        Node::File(d) => Some(d),
        Node::Dir => None,
    }
}

/// `data` written into file `rel` of volume `vol` at `offset` (made if it isn't there).
pub fn write_at(vol: &str, rel: &str, offset: u64, data: &[u8]) -> bool {
    use std::io::{Seek, SeekFrom, Write};
    let Some(end) = offset.checked_add(data.len() as u64) else { return false };
    STORE.with(|s| match &mut *s.borrow_mut() {
        Store::Memory(m) => {
            let Ok(end) = usize::try_from(end) else { return false };
            let Some(d) = file_mut(m, vol, rel) else { return false };
            if d.len() < end {
                d.resize(end, 0);
            }
            d[offset as usize..end].copy_from_slice(data);
            true
        }
        Store::Dir(d) => open_rw(d, vol, rel)
            .is_some_and(|mut f| f.seek(SeekFrom::Start(offset)).is_ok() && f.write_all(data).is_ok()),
    })
}

/// File `rel` of volume `vol` made `len` bytes long (made if it isn't there).
pub fn set_len(vol: &str, rel: &str, len: u64) -> bool {
    STORE.with(|s| match &mut *s.borrow_mut() {
        Store::Memory(m) => {
            let Ok(len) = usize::try_from(len) else { return false };
            file_mut(m, vol, rel).map(|d| d.resize(len, 0)).is_some()
        }
        Store::Dir(d) => open_rw(d, vol, rel).is_some_and(|f| f.set_len(len).is_ok()),
    })
}

/// What was written to file `rel` of volume `vol` made lasting.
pub fn sync(vol: &str, rel: &str) -> bool {
    STORE.with(|s| match &*s.borrow() {
        Store::Memory(m) => matches!(m.get(&key(vol, rel)), Some(Node::File(_))),
        Store::Dir(d) => std::fs::OpenOptions::new()
            .write(true)
            .open(at(d, vol, rel))
            .is_ok_and(|f| f.sync_all().is_ok()),
    })
}

/// What `rel` of volume `vol` is, if it is there (a volume's top always is).
pub fn entry(vol: &str, rel: &str) -> Option<FileEntry> {
    let name = String::from(rel.rsplit('/').next().unwrap_or(""));
    STORE.with(|s| match &*s.borrow() {
        Store::Memory(_) if rel.is_empty() => Some(FileEntry { name, dir: true, ..Default::default() }),
        Store::Memory(m) => match m.get(&key(vol, rel))? {
            Node::File(d) => Some(FileEntry { name, size: d.len() as u64, ..Default::default() }),
            Node::Dir => Some(FileEntry { name, dir: true, ..Default::default() }),
        },
        Store::Dir(d) => match std::fs::metadata(at(d, vol, rel)) {
            Ok(m) => Some(entry_of(name, &m)),
            Err(_) if rel.is_empty() => Some(FileEntry { name, dir: true, ..Default::default() }),
            Err(_) => None,
        },
    })
}

/// What is in folder `rel` of volume `vol`, if it is one.
pub fn entries(vol: &str, rel: &str) -> Option<Vec<FileEntry>> {
    STORE.with(|s| match &*s.borrow() {
        Store::Memory(m) => {
            if !is_dir(m, vol, rel) {
                return None;
            }
            let start = if rel.is_empty() { 0 } else { rel.len() + 1 };
            Some(
                (m.iter())
                    .filter(|(k, _)| k.0 == vol && k.1.len() > start && parent(&k.1) == rel)
                    .map(|(k, n)| match n {
                        Node::File(d) => FileEntry { name: k.1[start..].into(), size: d.len() as u64, ..Default::default() },
                        Node::Dir => FileEntry { name: k.1[start..].into(), dir: true, ..Default::default() },
                    })
                    .collect(),
            )
        }
        Store::Dir(d) => match std::fs::read_dir(at(d, vol, rel)) {
            Ok(rd) => Some(
                rd.filter_map(|e| e.ok())
                    .filter_map(|e| Some(entry_of(e.file_name().into_string().ok()?, &e.metadata().ok()?)))
                    .collect(),
            ),
            Err(_) if rel.is_empty() => Some(Vec::new()),
            Err(_) => None,
        },
    })
}

/// A folder `rel` made in volume `vol` (its parent there, the name not taken).
pub fn make_dir(vol: &str, rel: &str) -> bool {
    STORE.with(|s| match &mut *s.borrow_mut() {
        Store::Memory(m) => {
            if rel.is_empty() || !is_dir(m, vol, parent(rel)) || m.contains_key(&key(vol, rel)) {
                return false;
            }
            m.insert(key(vol, rel), Node::Dir);
            true
        }
        Store::Dir(d) => std::fs::create_dir_all(top(d, vol)).is_ok() && std::fs::create_dir(at(d, vol, rel)).is_ok(),
    })
}

/// File or empty folder `rel` of volume `vol` removed.
pub fn remove(vol: &str, rel: &str) -> bool {
    STORE.with(|s| match &mut *s.borrow_mut() {
        Store::Memory(m) => {
            if rel.is_empty() || !under(m, vol, rel).is_empty() {
                return false;
            }
            m.remove(&key(vol, rel)).is_some()
        }
        Store::Dir(d) => {
            let p = at(d, vol, rel);
            if p.is_dir() { std::fs::remove_dir(p).is_ok() } else { std::fs::remove_file(p).is_ok() }
        }
    })
}

/// Whether `to` of `to_vol` is inside `rel` of `vol`.
fn into(vol: &str, rel: &str, to_vol: &str, to: &str) -> bool {
    vol == to_vol && to.strip_prefix(rel).is_some_and(|t| t.starts_with('/'))
}

/// `rel` of volume `vol` moved to `to` of volume `to_vol` (a file there replaced, an empty
/// folder by a folder).
pub fn rename(vol: &str, rel: &str, to_vol: &str, to: &str) -> bool {
    STORE.with(|s| match &mut *s.borrow_mut() {
        Store::Memory(m) => {
            let Some(from_dir) = m.get(&key(vol, rel)).map(|n| matches!(n, Node::Dir)) else { return false };
            if !is_dir(m, to_vol, parent(to)) || into(vol, rel, to_vol, to) {
                return false;
            }
            if vol == to_vol && rel == to {
                return true;
            }
            match m.get(&key(to_vol, to)) {
                None => {}
                Some(Node::File(_)) if !from_dir => {}
                Some(Node::Dir) if from_dir && under(m, to_vol, to).is_empty() => {}
                Some(_) => return false,
            }
            let mut moving = under(m, vol, rel);
            moving.push(key(vol, rel));
            for k in moving {
                let node = m.remove(&k).expect("listed");
                let moved = format!("{to}{}", &k.1[rel.len()..]);
                m.insert(key(to_vol, &moved), node);
            }
            true
        }
        Store::Dir(d) => {
            let (from, dest) = (at(d, vol, rel), at(d, to_vol, to));
            if !to.contains('/') {
                let _ = std::fs::create_dir_all(top(d, to_vol));
            }
            !into(vol, rel, to_vol, to)
                && from.exists() && dest.parent().is_some_and(|p| p.is_dir()) && std::fs::rename(from, dest).is_ok()
        }
    })
}

/// The ids of the apps with files (a folder), in order.
pub fn apps() -> Vec<String> {
    let mut ids: Vec<String> = STORE.with(|s| match &*s.borrow() {
        Store::Memory(m) => m.keys().filter(|k| !k.0.is_empty()).map(|k| k.0.clone()).collect(),
        Store::Dir(d) => match std::fs::read_dir(d) {
            Ok(rd) => rd
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n != SHARED_DIR)
                .collect(),
            Err(_) => Vec::new(),
        },
    });
    ids.sort();
    ids.dedup();
    ids
}

/// `Vm::files` on the host: this thread's store.
pub struct HostFiles;

pub static HOST_FILES: HostFiles = HostFiles;

impl ferrite_vm::Files for HostFiles {
    fn read(&self, app: &str, name: &str) -> Option<Vec<u8>> {
        read(app, name)
    }
    fn write(&self, app: &str, name: &str, data: &[u8]) -> bool {
        write(app, name, data)
    }
    fn delete(&self, app: &str, name: &str) -> bool {
        delete(app, name)
    }
    fn list(&self, app: &str) -> Vec<String> {
        list(app)
    }
    fn size(&self, app: &str, name: &str) -> Option<u64> {
        size(app, name)
    }
    fn read_at(&self, app: &str, name: &str, offset: u64, len: usize) -> Option<Vec<u8>> {
        read_at(app, name, offset, len)
    }
    fn write_at(&self, app: &str, name: &str, offset: u64, data: &[u8]) -> bool {
        write_at(app, name, offset, data)
    }
    fn set_len(&self, app: &str, name: &str, len: u64) -> bool {
        set_len(app, name, len)
    }
    fn sync(&self, app: &str, name: &str) -> bool {
        sync(app, name)
    }
    fn entries(&self, vol: &str, rel: &str) -> Option<Vec<FileEntry>> {
        entries(vol, rel)
    }
    fn entry(&self, vol: &str, rel: &str) -> Option<FileEntry> {
        entry(vol, rel)
    }
    fn read_in(&self, vol: &str, rel: &str, offset: u64, len: usize) -> Option<Vec<u8>> {
        read_at(vol, rel, offset, len)
    }
    fn write_in(&self, vol: &str, rel: &str, offset: u64, data: &[u8]) -> bool {
        write_at(vol, rel, offset, data)
    }
    fn set_len_in(&self, vol: &str, rel: &str, len: u64) -> bool {
        set_len(vol, rel, len)
    }
    fn sync_in(&self, vol: &str, rel: &str) -> bool {
        sync(vol, rel)
    }
    fn make_dir(&self, vol: &str, rel: &str) -> bool {
        make_dir(vol, rel)
    }
    fn remove(&self, vol: &str, rel: &str) -> bool {
        remove(vol, rel)
    }
    fn rename(&self, vol: &str, rel: &str, to_vol: &str, to: &str) -> bool {
        rename(vol, rel, to_vol, to)
    }
    fn apps(&self) -> Vec<String> {
        apps()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each test its own place on disk.
    fn temp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("ferrite-files-{name}-{}", std::process::id()))
    }

    /// A part read, written past the end, cut, in memory and in a directory.
    #[test]
    fn parts_of_a_file() {
        let dir = temp("parts");
        for on_disk in [false, true] {
            if on_disk {
                use_dir(dir.clone());
            } else {
                use_memory();
            }
            assert_eq!(read_at("com.a", "f", 0, 4), None);
            assert_eq!(size("com.a", "f"), None);
            assert!(write_at("com.a", "f", 3, &[7, 8]));
            assert_eq!(read("com.a", "f").unwrap(), [0, 0, 0, 7, 8]);
            assert_eq!(read_at("com.a", "f", 2, 2).unwrap(), [0, 7]);
            assert_eq!(read_at("com.a", "f", 4, 9).unwrap(), [8]);
            assert_eq!(read_at("com.a", "f", 9, 9).unwrap(), [0u8; 0]);
            assert!(set_len("com.a", "f", 1) && sync("com.a", "f"));
            assert_eq!(size("com.a", "f"), Some(1));
            assert!(set_len("com.a", "g", 3));
            assert_eq!(read("com.a", "g").unwrap(), [0, 0, 0]);
            assert!(!sync("com.a", "none"));
        }
        use_memory();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Folders: made, listed, moved with what is in them, removed when empty; the same in
    /// memory and on disk.
    #[test]
    fn folders() {
        let dir = temp("folders");
        for on_disk in [false, true] {
            if on_disk {
                use_dir(dir.clone());
            } else {
                use_memory();
            }
            let names = |vol: &str, rel: &str| -> Option<Vec<String>> {
                let mut v: Vec<String> = entries(vol, rel)?.into_iter().map(|e| e.name).collect();
                v.sort();
                Some(v)
            };
            assert_eq!(names("", ""), Some(vec![]));
            assert_eq!(names("", "Music"), None);
            assert!(make_dir("", "Music") && !make_dir("", "Music"));
            assert!(!make_dir("", "a/b"), "no parent");
            assert!(!write_at("", "a/b.txt", 0, b"x"), "no folder");
            assert!(write_at("", "Music/s.wav", 0, b"RIFF") && make_dir("", "Music/Old"));
            assert_eq!(names("", "Music").unwrap(), ["Old", "s.wav"]);
            let e = entry("", "Music/s.wav").unwrap();
            assert!(!e.dir && e.size == 4 && e.name == "s.wav");
            assert!(entry("", "Music").unwrap().dir && entry("", "").unwrap().dir);
            assert!(!remove("", "Music"), "not empty");
            // moved with what is in it, to another volume too
            assert!(!rename("", "Music", "", "Music/Old/x"), "into itself");
            assert!(rename("", "Music", "com.a", "Tunes"));
            assert_eq!(names("", ""), Some(vec![]));
            assert_eq!(names("com.a", "Tunes").unwrap(), ["Old", "s.wav"]);
            assert_eq!(read_at("com.a", "Tunes/s.wav", 0, 9).unwrap(), b"RIFF");
            assert_eq!(apps(), ["com.a"]);
            // a file over a file; not a file over a folder
            assert!(write("com.a", "f", b"1") && write("com.a", "g", b"2"));
            assert!(rename("com.a", "f", "com.a", "g") && read("com.a", "g").unwrap() == b"1");
            assert!(!rename("com.a", "g", "com.a", "Tunes"));
            assert_eq!(list("com.a"), ["g"]);
            assert!(remove("com.a", "Tunes/s.wav") && remove("com.a", "Tunes/Old") && remove("com.a", "Tunes"));
            clear_app("com.a");
            assert!(apps().is_empty() && list("com.a").is_empty());
        }
        use_memory();
        let _ = std::fs::remove_dir_all(dir);
    }
}
