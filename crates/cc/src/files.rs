//! `Ferrite.Files` on the host (`Vm::files`): the apps' files in memory
//! (the sim's own, so the same inputs give the same pixels; gone when it
//! ends) or in a directory (`--data DIR`: `DIR/<app id>/<name>`, kept from
//! run to run). The store is this thread's: a `Sim` and `fr run` each set
//! theirs.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;

enum Store {
    Memory(BTreeMap<(String, String), Vec<u8>>),
    Dir(PathBuf),
}

thread_local! {
    static STORE: RefCell<Store> = const { RefCell::new(Store::Memory(BTreeMap::new())) };
}

/// From now on this thread's apps keep their files in memory, none yet.
pub fn use_memory() {
    STORE.with(|s| *s.borrow_mut() = Store::Memory(BTreeMap::new()));
}

/// From now on this thread's apps keep their files in `dir/<app id>/`.
pub fn use_dir(dir: PathBuf) {
    STORE.with(|s| *s.borrow_mut() = Store::Dir(dir));
}

/// File `name` of app `app`, if there is one.
pub fn read(app: &str, name: &str) -> Option<Vec<u8>> {
    STORE.with(|s| match &*s.borrow() {
        Store::Memory(m) => m.get(&(app.into(), name.into())).cloned(),
        Store::Dir(d) => std::fs::read(d.join(app).join(name)).ok(),
    })
}

/// Makes file `name` of app `app` hold `data`: whether it was written.
pub fn write(app: &str, name: &str, data: &[u8]) -> bool {
    STORE.with(|s| match &mut *s.borrow_mut() {
        Store::Memory(m) => {
            m.insert((app.into(), name.into()), data.to_vec());
            true
        }
        Store::Dir(d) => {
            // whole or not at all: written aside, renamed over it
            let dir = d.join(app);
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
        Store::Memory(m) => m.remove(&(app.into(), name.into())).is_some(),
        Store::Dir(d) => std::fs::remove_file(d.join(app).join(name)).is_ok(),
    })
}

/// The names of app `app`'s files.
pub fn list(app: &str) -> Vec<String> {
    STORE.with(|s| match &*s.borrow() {
        Store::Memory(m) => (m.keys())
            .filter(|k| k.0 == app)
            .map(|k| k.1.clone())
            .collect(),
        Store::Dir(d) => match std::fs::read_dir(d.join(app)) {
            Ok(rd) => rd
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
                .filter_map(|e| e.file_name().into_string().ok())
                .collect(),
            Err(_) => Vec::new(),
        },
    })
}

/// Up to `len` bytes of file `name` of app `app` from `offset`, if there is one.
pub fn read_at(app: &str, name: &str, offset: u64, len: usize) -> Option<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    STORE.with(|s| match &*s.borrow() {
        Store::Memory(m) => {
            let d = m.get(&(app.into(), name.into()))?;
            let start = usize::try_from(offset).unwrap_or(usize::MAX).min(d.len());
            Some(d[start..start.saturating_add(len).min(d.len())].to_vec())
        }
        Store::Dir(d) => {
            let mut f = std::fs::File::open(d.join(app).join(name)).ok()?;
            f.seek(SeekFrom::Start(offset)).ok()?;
            let mut out = Vec::new();
            f.take(len as u64).read_to_end(&mut out).ok()?;
            Some(out)
        }
    })
}

/// The bytes of file `name` of app `app`, if there is one.
pub fn size(app: &str, name: &str) -> Option<u64> {
    STORE.with(|s| match &*s.borrow() {
        Store::Memory(m) => m.get(&(app.into(), name.into())).map(|d| d.len() as u64),
        Store::Dir(d) => std::fs::metadata(d.join(app).join(name)).ok().filter(|m| m.is_file()).map(|m| m.len()),
    })
}

/// File `name` of app `app` to read and write, made if it isn't there.
fn open_rw(d: &std::path::Path, app: &str, name: &str) -> Option<std::fs::File> {
    let dir = d.join(app);
    std::fs::create_dir_all(&dir).ok()?;
    let mut o = std::fs::OpenOptions::new();
    o.read(true).write(true).create(true).truncate(false);
    o.open(dir.join(name)).ok()
}

/// `data` written into file `name` of app `app` at `offset` (made if it isn't there).
pub fn write_at(app: &str, name: &str, offset: u64, data: &[u8]) -> bool {
    use std::io::{Seek, SeekFrom, Write};
    let Some(end) = offset.checked_add(data.len() as u64) else { return false };
    STORE.with(|s| match &mut *s.borrow_mut() {
        Store::Memory(m) => {
            let Ok(end) = usize::try_from(end) else { return false };
            let d = m.entry((app.into(), name.into())).or_default();
            if d.len() < end {
                d.resize(end, 0);
            }
            d[offset as usize..end].copy_from_slice(data);
            true
        }
        Store::Dir(d) => open_rw(d, app, name)
            .is_some_and(|mut f| f.seek(SeekFrom::Start(offset)).is_ok() && f.write_all(data).is_ok()),
    })
}

/// File `name` of app `app` made `len` bytes long (made if it isn't there).
pub fn set_len(app: &str, name: &str, len: u64) -> bool {
    STORE.with(|s| match &mut *s.borrow_mut() {
        Store::Memory(m) => {
            let Ok(len) = usize::try_from(len) else { return false };
            m.entry((app.into(), name.into())).or_default().resize(len, 0);
            true
        }
        Store::Dir(d) => open_rw(d, app, name).is_some_and(|f| f.set_len(len).is_ok()),
    })
}

/// What was written to file `name` of app `app` made lasting.
pub fn sync(app: &str, name: &str) -> bool {
    STORE.with(|s| match &*s.borrow() {
        Store::Memory(m) => m.contains_key(&(app.into(), name.into())),
        Store::Dir(d) => std::fs::OpenOptions::new()
            .write(true)
            .open(d.join(app).join(name))
            .is_ok_and(|f| f.sync_all().is_ok()),
    })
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
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A part read, written past the end, cut, in memory and in a directory.
    #[test]
    fn parts_of_a_file() {
        let dir = std::env::temp_dir().join(format!("ferrite-files-{}", std::process::id()));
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
}
