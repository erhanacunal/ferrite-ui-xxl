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
}
