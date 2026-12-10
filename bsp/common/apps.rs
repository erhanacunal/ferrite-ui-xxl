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
use ferrite_vm::{Bases, Images, Native, Natives, PackageInfo, Program};

use crate::hal::SpinLock;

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
/// installed one, else the image's (`image`: the image's first). An
/// installed one this firmware can't read (a module format older than it)
/// gives way to the image's, if any.
fn find(id: &str, extra: Option<(&str, &[u8])>, image: bool) -> Result<Module, String> {
    let read = |b: &[u8]| Module::read(b).map_err(|e| format!("{id}: bad module ({e:?})"));
    if let Some((x, b)) = extra
        && x == id
    {
        return read(b);
    }
    let bundled = bundled().into_iter().find(|(x, _)| x == id);
    if let Some(b) = (!image || bundled.is_none())
        .then(|| storage::read(storage::PACKAGES, &file_name(id), MODULE_MAX).wait())
        .flatten()
    {
        match (read(&b), &bundled) {
            (Err(e), Some(_)) => crate::out::say!("{e}: the image's instead"),
            // (installed before the permissions had reasons: the loader refuses it)
            (Ok(m), Some(_)) if m.reasons.len() != m.permissions.count_ones() as usize => {
                crate::out::say!("{id}: installed without its permissions' reasons: the image's instead");
            }
            (Ok(m), None) if m.reasons.len() != m.permissions.count_ones() as usize => {
                return Err(format!(
                    "{id} was built before permissions had reasons: build and install it again"
                ));
            }
            (r, _) => return r,
        }
    }
    match bundled {
        Some((_, b)) => read(b),
        None => Err(format!("package {id} is not installed")),
    }
}

/// The apps there are to start (`System.Apps`): (id, label), the image's
/// then the installed ones, not libraries nor the system's windows.
pub fn apps() -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut add = |bytes: &[u8]| {
        let Ok(m) = Module::read(bytes) else {
            return;
        };
        let id = m.str(m.name).to_string();
        if m.entry == ferrite_format::module::NONE
            || m.window != ferrite_format::window::APP
            || out.iter().any(|a| a.0 == id)
        {
            return;
        }
        let label = match m.label {
            ferrite_format::module::NONE => id.clone(),
            l => m.str(l).to_string(),
        };
        out.push((id, label));
    };
    for (_, b) in bundled() {
        add(b);
    }
    for (name, _) in storage::list(storage::PACKAGES).wait().unwrap_or_default() {
        if name.ends_with(".frx")
            && let Some(b) = storage::read(storage::PACKAGES, &name, MODULE_MAX).wait()
        {
            add(&b);
        }
    }
    out
}

/// The installed packages' ids (`storage::PACKAGES`), from its files.
fn installed_from(files: Vec<(String, u64)>) -> Vec<String> {
    (files.into_iter())
        .filter_map(|(name, _)| name.strip_suffix(".frx").map(String::from))
        .filter(|id| valid_id(id))
        .collect()
}

fn installed_ids() -> Vec<String> {
    installed_from(storage::list(storage::PACKAGES).wait().unwrap_or_default())
}

/// What `ids` and `info` read from USERDATA (a module's facts, not its processes), kept:
/// the launcher asks of every package after any install, and each read of its file holds
/// the asking core ~12 ms. Dropped when a package changes (`forget`); `changes` counts the
/// changes, so a read that began before one isn't kept.
struct Known {
    changes: u32,
    ids: Option<Vec<String>>,
    infos: alloc::collections::BTreeMap<String, Option<PackageInfo>>,
}

static KNOWN: SpinLock<Known> = SpinLock::new(Known { changes: 0, ids: None, infos: alloc::collections::BTreeMap::new() });

/// Package `id` installed or removed: what was known of it (and the list) read again.
pub fn forget(id: &str) {
    let mut k = KNOWN.lock();
    k.changes = k.changes.wrapping_add(1);
    k.ids = None;
    k.infos.remove(id);
}

fn known_changes() -> u32 {
    KNOWN.lock().changes
}

/// Whether `Packages` / `Package(id)` are answered from what is known (else a job of the
/// storage's: `ids_in`, `info_in`).
pub fn known(call: &ferrite_abi::msg::Call) -> bool {
    use ferrite_abi::msg::Call as C;
    let k = KNOWN.lock();
    match call {
        C::Packages => k.ids.is_some(),
        C::Package(id) => k.infos.contains_key(id.as_str()),
        _ => true,
    }
}

fn ids_from(installed: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = bundled().into_iter().map(|(id, _)| id).collect();
    for id in installed {
        if !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

fn keep_ids(changes: u32, ids: &[String]) {
    let mut k = KNOWN.lock();
    if k.changes == changes {
        k.ids = Some(ids.to_vec());
    }
}

/// Every package's id (`Ferrite.PackageManager`): the image's, then the
/// installed ones not in it.
pub fn ids() -> Vec<String> {
    if let Some(ids) = KNOWN.lock().ids.clone() {
        return ids;
    }
    let changes = known_changes();
    let ids = ids_from(installed_ids());
    keep_ids(changes, &ids);
    ids
}

/// [`ids`] in a job of the storage's.
pub async fn ids_in(fs: &mut storage::Slot) -> Vec<String> {
    if let Some(ids) = KNOWN.lock().ids.clone() {
        return ids;
    }
    let changes = known_changes();
    let at = format!("/{}", storage::PACKAGES).to_ascii_lowercase();
    let ids = ids_from(installed_from(storage::list_in(fs, at).await.unwrap_or_default()));
    keep_ids(changes, &ids);
    ids
}

/// What package `id`'s module says, `installed` the installed one's bytes (if any).
fn info_from(id: &str, installed: Option<Vec<u8>>) -> Option<PackageInfo> {
    let image = bundled().into_iter().find(|(x, _)| x == id).map(|(_, b)| b);
    let (m, size) = match (&installed, image) {
        (Some(b), _) if Module::read(b).is_ok() => (Module::read(b).ok()?, b.len()),
        (_, Some(b)) => (Module::read(b).ok()?, b.len()),
        _ => return None,
    };
    let mut p = PackageInfo::of(&m, size as u64);
    p.system = image.is_some();
    p.installed = installed.is_some();
    Some(p)
}

/// `info` kept (`changes` the changes when its read began), then its processes added.
fn keep_info(changes: u32, id: &str, info: Option<PackageInfo>) -> Option<PackageInfo> {
    let mut k = KNOWN.lock();
    if k.changes == changes {
        k.infos.insert(id.into(), info.clone());
    }
    drop(k);
    with_pids(id, info)
}

fn with_pids(id: &str, info: Option<PackageInfo>) -> Option<PackageInfo> {
    let mut p = info?;
    (p.granted, p.asked) = (granted(id), asked(id));
    p.pids = (crate::procs::list().into_iter())
        .filter(|x| x.running && x.app == id)
        .map(|x| x.pid)
        .collect();
    Some(p)
}

fn known_info(id: &str) -> Option<Option<PackageInfo>> {
    KNOWN.lock().infos.get(id).cloned()
}

/// Package `id` as `Ferrite.PackageManager` tells of it (its module: the
/// installed one if it reads, else the image's).
pub fn info(id: &str) -> Option<PackageInfo> {
    if !valid_id(id) {
        return None;
    }
    if let Some(info) = known_info(id) {
        return with_pids(id, info);
    }
    let changes = known_changes();
    let installed = storage::read(storage::PACKAGES, &file_name(id), MODULE_MAX).wait();
    keep_info(changes, id, info_from(id, installed))
}

/// [`info`] in a job of the storage's.
pub async fn info_in(fs: &mut storage::Slot, id: &str) -> Option<PackageInfo> {
    if !valid_id(id) {
        return None;
    }
    if let Some(info) = known_info(id) {
        return with_pids(id, info);
    }
    let changes = known_changes();
    let installed = storage::read_in(fs, storage::path(storage::PACKAGES, &file_name(id)), MODULE_MAX).await;
    keep_info(changes, id, info_from(id, installed))
}

/// Stops package `id`'s processes: how many.
pub fn stop(id: &str) -> u32 {
    // (its notifications too: Android's force stop)
    crate::process::cancel_notes(id, None);
    let pids: Vec<u32> = (crate::procs::list().into_iter())
        .filter(|x| x.running && x.app == id)
        .map(|x| x.pid)
        .collect();
    for &pid in &pids {
        crate::procs::kill(Some(pid));
    }
    pids.len() as u32
}

/// Removes installed package `id` (`PackageManager.Uninstall`, `DELETE
/// /api/packages/<id>`): its processes stopped; one only installed takes
/// its files along, and isn't removed while another package requires it;
/// one the image has too goes back to the image's.
pub fn uninstall(id: &str) -> Result<(), String> {
    if !valid_id(id) || !installed_ids().iter().any(|x| x == id) {
        return Err(if bundled().iter().any(|(x, _)| x == id) {
            format!("{id} is part of the system")
        } else {
            format!("{id} is not installed")
        });
    }
    let in_image = bundled().iter().any(|(x, _)| x == id);
    if !in_image
        && let Some(user) = ids()
            .into_iter()
            .filter(|x| x != id)
            .find(|x| info(x).is_some_and(|p| p.requires.iter().any(|r| r.0 == id)))
    {
        return Err(format!("{user} requires it"));
    }
    stop(id);
    storage::remove(storage::PACKAGES, &file_name(id)).wait()?;
    // (installed again, it asks again)
    if GRANTS.lock().remove(id).is_some() {
        save_grants();
    }
    if !in_image {
        let dir = format!("{}/{id}", storage::DATA);
        for (name, _) in storage::list(&dir).wait().unwrap_or_default() {
            let _ = storage::remove(&dir, &name).wait();
        }
    }
    crate::out::say!("{id}: uninstalled");
    crate::procs::packages_changed(id, !in_image);
    Ok(())
}

/// `id` and everything it requires, dependencies first.
pub fn modules(id: &str, extra: Option<(&str, &[u8])>) -> Result<Vec<Module>, String> {
    modules_from(id, extra, false)
}

/// `id`'s modules for a process in user mode (it links them itself): `modules`, unless
/// their imports aren't all there (an installed framework older than the image's system
/// apps), then the image's ones where it has them, as `program` does.
pub fn modules_to_run(id: &str) -> Result<Vec<Module>, String> {
    let mods = modules(id, None)?;
    if imports_found(&mods) {
        return Ok(mods);
    }
    match modules_from(id, None, true) {
        Ok(theirs) if imports_found(&theirs) => {
            crate::out::say!("{id}: what it imports isn't installed: the image's modules instead");
            Ok(theirs)
        }
        _ => Ok(mods),
    }
}

/// Whether each module's imported classes and methods are defined by those before it, by
/// name (the link in the process is the one that counts).
fn imports_found(mods: &[Module]) -> bool {
    use alloc::collections::BTreeMap;
    use ferrite_format::module::NONE;
    // a class's name: its module and its index there
    let mut classes: BTreeMap<&str, (usize, u32)> = BTreeMap::new();
    // module `m`'s local class `c` (its own, then its imports, then its
    // instantiations: `List<int>` is `List`'s) where it is defined
    let resolve = |classes: &BTreeMap<&str, (usize, u32)>, m: usize, mut c: u32| {
        let (own, imports) = (mods[m].classes.len() as u32, mods[m].import_classes.len() as u32);
        // (an instantiation names a class before it)
        for _ in 0..8 {
            if c < own + imports {
                break;
            }
            c = mods[m].insts.get((c - own - imports) as usize)?.class;
        }
        if c < own {
            return Some((m, c));
        }
        let name = *mods[m].import_classes.get((c - own) as usize)?;
        classes.get(mods[m].str(name)).copied()
    };
    for (i, m) in mods.iter().enumerate() {
        if m.import_classes.iter().any(|&n| !classes.contains_key(m.str(n))) {
            return false;
        }
        for r in &m.import_methods {
            let name = m.str(r.name);
            let mut at = resolve(&classes, i, r.class);
            let mut found = false;
            for _ in 0..64 {
                let Some((mi, ci)) = at else { break };
                let d = &mods[mi];
                if d.methods.iter().any(|x| x.class == ci && d.str(x.name) == name) {
                    found = true;
                    break;
                }
                let sup = d.classes.get(ci as usize).map_or(NONE, |c| c.super_class);
                at = if sup == NONE { None } else { resolve(&classes, mi, sup) };
            }
            if !found {
                return false;
            }
        }
        for (c, d) in m.classes.iter().enumerate() {
            classes.insert(m.str(d.name), (i, c as u32));
        }
    }
    true
}

/// Whether `id` or what it requires has native libraries (it runs in user mode, whatever
/// `process.isolated` says).
pub fn has_natives(id: &str) -> bool {
    modules(id, None).is_ok_and(|mods| mods.iter().any(|m| !m.libraries.is_empty()))
}

/// The framework linked once, every process's program on it (shared, read
/// only: `ferrite_vm::Base`); made again when another framework is used.
static BASES: SpinLock<Bases> = SpinLock::new(Bases::new());

/// Package `id`'s program: its modules (the installed ones first), linked
/// on the framework's base; if they don't link, the image's ones where it
/// has them (an installed framework older than the image's system apps).
pub fn program(id: &str) -> Result<Program, String> {
    let on_base = |mods: Vec<Module>| {
        // (a VM in the kernel runs no native code: the runtime in user mode does)
        if mods.iter().any(|m| !m.libraries.is_empty()) {
            return Err(format!("{id}: its native libraries run in user mode only"));
        }
        BASES.lock().link_with(mods, &mut Board, Some(&mut BaseImage))
    };
    modules(id, None).and_then(on_base).or_else(|e| {
        let p = modules_from(id, None, true).and_then(on_base).map_err(|_| e.clone())?;
        crate::out::say!("{e}: the image's modules instead");
        Ok(p)
    })
}

/// The framework's base made now (if it isn't the one kept), its image
/// written: after a package is installed (the framework, at its install,
/// not at the next boot).
pub fn prepare_base() -> Result<(), String> {
    let first = modules(&default_app(), None)?.into_iter().next().ok_or("no modules")?;
    BASES.lock().base_of(first, &mut Board, Some(&mut BaseImage)).map(|_| ())
}

/// The framework's linked base as an image (`Base::write`) for a process in
/// user mode to read (`userland::spawn_vm`), and its stamp: of the base of
/// `first` (made if it isn't kept), kept while it is the framework.
pub fn base_image(first: &Module) -> Result<(alloc::sync::Arc<Vec<u8>>, String), String> {
    static KEPT: SpinLock<Option<(u64, alloc::sync::Arc<Vec<u8>>)>> = SpinLock::new(None);
    let key = Bases::key(first);
    let stamp = String::from(crate::version::get());
    if let Some((k, image)) = &*KEPT.lock()
        && *k == key
    {
        return Ok((image.clone(), stamp));
    }
    let base = BASES.lock().base_of(first.clone(), &mut Board, Some(&mut BaseImage))?;
    let image = alloc::sync::Arc::new(base.write(key, &stamp));
    *KEPT.lock() = Some((key, image.clone()));
    Ok((image, stamp))
}

/// The base's image (`ferrite_vm::Images`): `xxl/framework.img`, by the
/// firmware's version (a build without one keeps none).
struct BaseImage;

const IMAGE_FILE: &str = "framework.img";

impl Images for BaseImage {
    fn stamp(&self) -> Option<String> {
        let v = crate::version::get();
        (v != "dev").then(|| v.to_string())
    }

    fn read(&mut self) -> Option<Vec<u8>> {
        storage::read(storage::DIR, IMAGE_FILE, MODULE_MAX).wait()
    }

    fn write(&mut self, image: &[u8]) {
        match storage::write(storage::DIR, IMAGE_FILE, image).wait() {
            Ok(()) => crate::out::say!("apps: the framework's image written ({} bytes)", image.len()),
            Err(e) => crate::out::say!("apps: the framework's image: {e}"),
        }
    }
}

/// `modules`, the image's first if `image`.
fn modules_from(id: &str, extra: Option<(&str, &[u8])>, image: bool) -> Result<Vec<Module>, String> {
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
                let m = find(&x, extra, image)?;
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

/// A program of `mods` (dependencies first), linked: to check them (an install). A module with
/// native libraries leaves the `extern` methods the system hasn't for its process's runtime to
/// bind ([`Unbound`]): such a program is never run here.
pub fn link(mods: Vec<Module>) -> Result<Program, String> {
    let mut prog = Program::new();
    for m in mods {
        let id = m.str(m.name).to_string();
        let r = if m.libraries.is_empty() { prog.load(m, &mut Board) } else { prog.load(m, &mut Unbound) };
        r.map_err(|e| format!("load {id}: {e:?}"))?;
    }
    Ok(prog)
}

/// The system's natives, and any other one taken as its native libraries' (bound by the
/// runtime in its process, docs/plan.md "Native libraries"; an id `Board` hasn't).
struct Unbound;

impl Natives for Unbound {
    fn resolve(&mut self, class: &str, method: &str) -> Option<Native> {
        Board.resolve(class, method).or(Some(Native::open(u32::MAX)))
    }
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

/// What the user decided of the installed packages' permissions, by package:
/// (allowed, asked) `ferrite_format::permissions` bits; `xxl/grants.txt`.
/// The image's packages have what their image module asks for, without a
/// question (Android's system apps).
static GRANTS: SpinLock<alloc::collections::BTreeMap<String, (u32, u32)>> =
    SpinLock::new(alloc::collections::BTreeMap::new());

pub const GRANTS_FILE: &str = "grants.txt";

/// CPU0 at boot, after `storage::init`: the user's decisions read
/// (`id allowed:internet,storage asked:internet,storage` lines).
pub fn load_grants() {
    use ferrite_format::permissions::by_name;
    let Some(text) = storage::read(storage::DIR, GRANTS_FILE, 64 << 10).wait() else {
        return;
    };
    let bits = |list: &str| list.split(',').filter_map(by_name).fold(0, |a, b| a | b);
    let mut g = GRANTS.lock();
    for line in String::from_utf8_lossy(&text).lines() {
        let mut words = line.split_whitespace();
        let (Some(id), Some(allowed), Some(asked)) = (words.next(), words.next(), words.next()) else {
            continue;
        };
        let (Some(allowed), Some(asked)) = (allowed.strip_prefix("allowed:"), asked.strip_prefix("asked:")) else {
            continue;
        };
        if valid_id(id) {
            let asked = bits(asked);
            g.insert(id.into(), (bits(allowed) & asked, asked));
        }
    }
}

fn save_grants() {
    use ferrite_format::permissions::NAMES;
    let names = |b: u32| -> String {
        let n: Vec<&str> = NAMES.iter().filter(|(_, x)| b & x != 0).map(|(n, _)| *n).collect();
        n.join(",")
    };
    let text: String = (GRANTS.lock().iter())
        .map(|(id, &(allowed, asked))| format!("{id} allowed:{} asked:{}\n", names(allowed), names(asked)))
        .collect();
    if let Err(e) = storage::write(storage::DIR, GRANTS_FILE, text.as_bytes()).wait() {
        crate::out::say!("{GRANTS_FILE}: {e}");
    }
}

/// The permissions package `id`'s image module asks for (0: not the image's).
fn image_permissions(id: &str) -> u32 {
    (bundled().into_iter())
        .find(|(x, _)| x == id)
        .and_then(|(_, b)| Module::read(b).ok())
        .map_or(0, |m| m.permissions)
}

/// The permissions the user allowed package `id` (its image's too): a
/// process of it has those its module asks for only as far as these.
pub fn granted(id: &str) -> u32 {
    image_permissions(id) | GRANTS.lock().get(id).map_or(0, |g| g.0)
}

/// The permissions the user was asked about for package `id` (allowed or
/// not; its image's too).
pub fn asked(id: &str) -> u32 {
    image_permissions(id) | GRANTS.lock().get(id).map_or(0, |g| g.1)
}

/// The user allows (`allowed`) or refuses package `id` permission `bit`
/// (`PackageManager.SetPermission`: a launcher's question, Settings): one
/// it asks for and the image's module doesn't (those are the system's);
/// its processes stopped, so the next has it. Whether it was.
pub fn set_permission(id: &str, bit: u32, allowed: bool) -> bool {
    let asks = info(id).map_or(0, |p| p.permissions);
    if bit.count_ones() != 1 || asks & bit == 0 || image_permissions(id) & bit != 0 {
        return false;
    }
    {
        let mut g = GRANTS.lock();
        let e = g.entry(id.into()).or_insert((0, 0));
        e.1 |= bit;
        if allowed { e.0 |= bit } else { e.0 &= !bit }
    }
    save_grants();
    stop(id);
    crate::out::say!("{id}: {} {}", if allowed { "allowed" } else { "refused" }, permission_name(bit));
    crate::procs::packages_changed(id, false);
    true
}

/// Every permission package `id`'s module asks for allowed (`PUT
/// /api/packages/<id>?grant=1`: `fr run --host` shows them and their
/// reasons to the one who runs it).
pub fn grant_all(id: &str, m: &Module) {
    let asks = m.permissions & !image_permissions(id);
    if asks != 0 {
        GRANTS.lock().insert(id.into(), (asks, asks));
        save_grants();
    }
}

fn permission_name(bit: u32) -> &'static str {
    (ferrite_format::permissions::NAMES.iter()).find(|(_, b)| *b == bit).map_or("?", |(n, _)| n)
}
