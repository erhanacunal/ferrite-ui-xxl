//! The VM's [`System`] and [`Files`] as messages (docs/plan.md, "Processes isolated by the
//! MMU", step 3): a [`Client`] encodes each call (`ferrite_abi::msg::Call`) and hands the bytes
//! to its transport; the host decodes them, runs them on its own `System` and `Files`
//! ([`serve`]) and answers in bytes. Today the transport is a function in the same address
//! space (the board's, the sim's); once the VM runs in user mode it is an `svc`, and nothing
//! else changes.
//!
//! Who asks is the transport's to say ([`serve`]'s `pid`), not the call's: a process can't
//! speak for another. What it may ask is its app's permissions' ([`permit`], before
//! [`serve`]): the VM checks them itself, but a process in user mode is trusted for nothing.

use alloc::string::String;
use alloc::vec::Vec;

use ferrite_abi::binder::Call as BinderCall;
use ferrite_abi::msg::{Answer, Call};

use crate::{Files, Notification, PackageInfo, System};

/// Whether app `app` with `permissions` (its manifest's, `ferrite_format::permissions`) may
/// make `call`: the call to serve (its files made its own app's), or the answer it gets
/// instead. The VM's checks (`intrinsics::permission`, an app not removing or stopping itself),
/// a message to another process only of the app's own kinds (`what` not negative),
/// and the files: an app's own (a name, not a path), another's only listed, sized and deleted,
/// with `packages` (Settings' storage and "clear storage"); the storage's (`crate::storage`):
/// the shared volume with `storage`, another app's with `all_files`, paths checked, no
/// volume's top removed or moved, no folder into itself.
pub fn permit(call: Call, app: &str, permissions: u32) -> Result<Call, Answer> {
    use ferrite_abi::msg::{NOTIFICATION_TEXT_MAX, NOTIFICATION_TITLE_MAX};
    use ferrite_format::permissions::{APPS, INTERNET, NOTIFICATIONS, PACKAGES, POWER, SETTINGS, WINDOWS};
    use crate::{FILE_MAX, FILE_SIZE_MAX};
    let may = |p: u32| permissions & p == p;
    let other = |id: &str| id != app;
    let bad = |n: &str| n.is_empty() || n.contains(['/', '\\']) || n == "." || n == "..";
    let own = || String::from(app);
    Ok(match call {
        Call::Start(_) if !may(APPS) => return Err(Answer::OptU32(None)),
        Call::Front(_) if !may(APPS) => return Err(Answer::Bool(false)),
        Call::Home | Call::Recents if !may(APPS) => return Err(Answer::Unit),
        Call::SetSetting(..) if !may(SETTINGS) => return Err(Answer::Bool(false)),
        Call::Uninstall(id) if !may(PACKAGES) || !other(&id) => {
            return Err(Answer::Done(Err(String::from("not permitted"))));
        }
        Call::StopPackage(id) if !may(PACKAGES) || !other(&id) => return Err(Answer::U32(0)),
        // (an app never allows itself anything)
        Call::SetPermission(id, ..) if !may(PACKAGES) || !other(&id) => return Err(Answer::Bool(false)),
        Call::HttpStart(..) if !may(INTERNET) => return Err(Answer::Bool(false)),
        // notifications: an app's own, with `notifications`; all of them, the status bar's
        Call::Notify(..) if !may(NOTIFICATIONS) => return Err(Answer::Bool(false)),
        Call::Notify(_, ref title, ref text)
            if title.len() > NOTIFICATION_TITLE_MAX || text.len() > NOTIFICATION_TEXT_MAX =>
        {
            return Err(Answer::Bool(false));
        }
        Call::Notifications if !may(WINDOWS) => return Err(Answer::Notifications(Vec::new())),
        Call::OpenNotification(..) | Call::ExpandBar(_) if !may(WINDOWS) => return Err(Answer::Bool(false)),
        Call::DismissNotification(..) if !may(WINDOWS) => return Err(Answer::Unit),
        Call::Power(_) if !may(POWER) => return Err(Answer::Bool(false)),
        // (a negative `what` is the system's: a key, a touch, a notice)
        Call::Send(_, what, ..) if what < 0 => return Err(Answer::Bool(false)),
        Call::FileRead(_, n) if bad(&n) => return Err(Answer::OptBytes(None)),
        Call::FileSize(a, n) if bad(&n) || other(&a) && !may(PACKAGES) => return Err(Answer::OptU64(None)),
        Call::FileWrite(_, n, _) if bad(&n) => return Err(Answer::Bool(false)),
        Call::FileDelete(a, n) if bad(&n) || other(&a) && !may(PACKAGES) => return Err(Answer::Bool(false)),
        Call::FileList(a) if other(&a) && !may(PACKAGES) => return Err(Answer::Strs(Vec::new())),
        Call::FileRead(_, n) => Call::FileRead(own(), n),
        Call::FileWrite(_, n, d) => Call::FileWrite(own(), n, d),
        // a part of a file: the app's own, at most FILE_MAX bytes a call, no file past FILE_SIZE_MAX
        Call::FileReadAt(_, n, ..) if bad(&n) => return Err(Answer::OptBytes(None)),
        Call::FileWriteAt(_, n, at, d)
            if bad(&n) || d.len() > FILE_MAX || at.saturating_add(d.len() as u64) > FILE_SIZE_MAX =>
        {
            return Err(Answer::Bool(false));
        }
        Call::FileSetLen(_, n, len) if bad(&n) || len > FILE_SIZE_MAX => return Err(Answer::Bool(false)),
        Call::FileSync(_, n) if bad(&n) => return Err(Answer::Bool(false)),
        Call::FileReadAt(_, n, at, len) => Call::FileReadAt(own(), n, at, len.min(FILE_MAX as u32)),
        Call::FileWriteAt(_, n, at, d) => Call::FileWriteAt(own(), n, at, d),
        Call::FileSetLen(_, n, len) => Call::FileSetLen(own(), n, len),
        Call::FileSync(_, n) => Call::FileSync(own(), n),
        // the storage
        Call::StorageApps if !may(ferrite_format::permissions::ALL_FILES) => return Err(Answer::Strs(alloc::vec![own()])),
        c @ (Call::StorageList(..)
        | Call::StorageEntry(..)
        | Call::StorageRead(..)
        | Call::StorageWrite(..)
        | Call::StorageSetLen(..)
        | Call::StorageSync(..)
        | Call::StorageMakeDir(..)
        | Call::StorageRemove(..)
        | Call::StorageRename(..)) => return storage_permit(c, app, permissions),
        // (the system's own, not a process's)
        Call::Ended(..) | Call::Libraries(_) | Call::Threads(..) => return Err(Answer::Unit),
        // (a region is the board's kernel's: its userland answers it before this)
        Call::SendShared(..) => return Err(Answer::Bool(false)),
        // a service is named for its package: `id` or `id.<more>` (no app takes another's)
        Call::Binder(BinderCall::AddService(name, _))
            if !(name == app || name.strip_prefix(app).is_some_and(|r| r.starts_with('.') && r.len() > 1)) =>
        {
            return Err(Answer::Bool(false));
        }
        c => c,
    })
}

/// [`permit`] for a call of the storage's.
fn storage_permit(call: Call, app: &str, permissions: u32) -> Result<Call, Answer> {
    use crate::storage::{may, rel_ok, volume_ok};
    use crate::{FILE_MAX, FILE_SIZE_MAX};
    let ok = |v: &str, r: &str| volume_ok(v) && rel_ok(r) && may(v, app, permissions);
    let no = Answer::Bool(false);
    let refused = match &call {
        Call::StorageList(v, r) if !ok(v, r) => Answer::Entries(None),
        Call::StorageEntry(v, r) if !ok(v, r) => Answer::Entry(None),
        Call::StorageRead(v, r, ..) if !ok(v, r) || r.is_empty() => Answer::OptBytes(None),
        Call::StorageWrite(v, r, at, d)
            if !ok(v, r) || r.is_empty() || d.len() > FILE_MAX || at.saturating_add(d.len() as u64) > FILE_SIZE_MAX =>
        {
            no
        }
        Call::StorageSetLen(v, r, len) if !ok(v, r) || r.is_empty() || *len > FILE_SIZE_MAX => no,
        Call::StorageSync(v, r) | Call::StorageMakeDir(v, r) | Call::StorageRemove(v, r)
            if !ok(v, r) || r.is_empty() =>
        {
            no
        }
        Call::StorageRename(v, r, v2, r2) => {
            let into = v == v2 && (r2 == r || r2.strip_prefix(r.as_str()).is_some_and(|t| t.starts_with('/')));
            if !ok(v, r) || !ok(v2, r2) || r.is_empty() || r2.is_empty() || into {
                no
            } else {
                return Ok(call);
            }
        }
        Call::StorageRead(v, r, at, len) => {
            return Ok(Call::StorageRead(v.clone(), r.clone(), *at, (*len).min(FILE_MAX as u32)));
        }
        _ => return Ok(call),
    };
    Err(refused)
}

/// [`permit`], then [`serve`]: what a process's call gets.
pub fn serve_permitted(
    system: &dyn System,
    files: Option<&dyn Files>,
    pid: u32,
    app: &str,
    permissions: u32,
    bytes: &[u8],
) -> Vec<u8> {
    let Some(call) = Call::decode(bytes) else {
        return Answer::Unit.encode();
    };
    match permit(call, app, permissions) {
        Ok(call) => serve_call(system, files, pid, call),
        Err(answer) => answer,
    }
    .encode()
}

/// Sends a call's bytes, returns the answer's.
pub type Transport = fn(&[u8]) -> Vec<u8>;

/// [`System`] and [`Files`] through a [`Transport`].
pub struct Client(pub Transport);

impl Client {
    fn ask(&self, call: Call) -> Option<Answer> {
        Answer::decode(&(self.0)(&call.encode()))
    }
    fn unit(&self, call: Call) {
        self.ask(call);
    }
    fn bool(&self, call: Call) -> bool {
        matches!(self.ask(call), Some(Answer::Bool(true)))
    }
    fn u32(&self, call: Call) -> u32 {
        match self.ask(call) {
            Some(Answer::U32(v)) => v,
            _ => 0,
        }
    }
    fn opt_str(&self, call: Call) -> Option<String> {
        match self.ask(call) {
            Some(Answer::OptStr(v)) => v,
            _ => None,
        }
    }
    fn strs(&self, call: Call) -> Vec<String> {
        match self.ask(call) {
            Some(Answer::Strs(v)) => v,
            _ => Vec::new(),
        }
    }
}

// (the pids the VM passes are its own: the host knows them, the calls don't carry them)
impl System for Client {
    fn start(&self, id: &str) -> Option<u32> {
        match self.ask(Call::Start(id.into())) {
            Some(Answer::OptU32(v)) => v,
            _ => None,
        }
    }
    fn front(&self, pid: u32) -> bool {
        self.bool(Call::Front(pid))
    }
    fn home(&self) {
        self.unit(Call::Home)
    }
    fn recents(&self) {
        self.unit(Call::Recents)
    }
    fn to_back(&self, _pid: u32) -> bool {
        self.bool(Call::ToBack)
    }
    fn setting(&self, key: &str) -> Option<String> {
        self.opt_str(Call::Setting(key.into()))
    }
    fn info(&self, key: &str) -> Option<String> {
        self.opt_str(Call::Info(key.into()))
    }
    fn set_setting(&self, key: &str, value: &str) -> bool {
        self.bool(Call::SetSetting(key.into(), value.into()))
    }
    fn packages(&self) -> Vec<String> {
        self.strs(Call::Packages)
    }
    fn package(&self, id: &str) -> Option<PackageInfo> {
        match self.ask(Call::Package(id.into())) {
            Some(Answer::Package(p)) => p.map(|p| *p),
            _ => None,
        }
    }
    fn uninstall(&self, id: &str) -> Result<(), String> {
        match self.ask(Call::Uninstall(id.into())) {
            Some(Answer::Done(d)) => d,
            _ => Err(String::from("no answer")),
        }
    }
    fn stop(&self, id: &str) -> u32 {
        self.u32(Call::StopPackage(id.into()))
    }
    fn set_permission(&self, id: &str, bit: u32, allowed: bool) -> bool {
        self.bool(Call::SetPermission(id.into(), bit, allowed))
    }
    fn wall_offset_us(&self) -> i64 {
        match self.ask(Call::WallOffset) {
            Some(Answer::I64(v)) => v,
            _ => 0,
        }
    }
    fn clipboard(&self) -> Option<String> {
        self.opt_str(Call::Clipboard)
    }
    fn set_clipboard(&self, text: &str) -> bool {
        self.bool(Call::SetClipboard(text.into()))
    }
    fn notify(&self, _pid: u32, id: i32, title: &str, text: &str) -> bool {
        self.bool(Call::Notify(id, title.into(), text.into()))
    }
    fn cancel_notification(&self, _pid: u32, id: Option<i32>) {
        self.unit(Call::CancelNotification(id))
    }
    fn notifications(&self) -> Vec<Notification> {
        match self.ask(Call::Notifications) {
            Some(Answer::Notifications(v)) => v,
            _ => Vec::new(),
        }
    }
    fn open_notification(&self, app: &str, id: i32) -> bool {
        self.bool(Call::OpenNotification(app.into(), id))
    }
    fn dismiss_notification(&self, app: &str, id: i32) {
        self.unit(Call::DismissNotification(app.into(), id))
    }
    fn expand_bar(&self, _pid: u32, rows: u32) -> bool {
        self.bool(Call::ExpandBar(rows))
    }
    fn power(&self, _pid: u32, off: bool) -> bool {
        self.bool(Call::Power(off))
    }
    fn sound_load(&self, _pid: u32, pcm: ferrite_audio::Pcm) -> u32 {
        self.u32(Call::SoundLoad(pcm.frames))
    }
    fn sound_unload(&self, _pid: u32, sound: u32) {
        self.unit(Call::SoundUnload(sound))
    }
    fn sound_play(&self, _pid: u32, sound: u32, volume: f32, looping: bool) -> u32 {
        self.u32(Call::SoundPlay(sound, volume, looping))
    }
    fn sound_stop(&self, _pid: u32, id: u32) {
        self.unit(Call::SoundStop(id))
    }
    fn sound_playing(&self, id: u32) -> bool {
        self.bool(Call::SoundPlaying(id))
    }
    fn http_start(&self, _pid: u32, id: u32, request: ferrite_net::Request) -> bool {
        self.bool(Call::HttpStart(id, request))
    }
    fn http_cancel(&self, _pid: u32, id: u32) {
        self.unit(Call::HttpCancel(id))
    }
    fn has_vibrator(&self) -> bool {
        self.bool(Call::HasVibrator)
    }
    fn vibrate(&self, _pid: u32, ms: u32) {
        self.unit(Call::Vibrate(ms))
    }
    fn send(&self, to: u32, what: i32, arg: i32, text: Option<&str>) -> bool {
        self.bool(Call::Send(to, what, arg, text.map(String::from)))
    }
    fn log(&self, _pid: u32, text: &str) {
        self.unit(Call::Log(text.into()))
    }
    fn binder(&self, _pid: u32, call: BinderCall) -> Answer {
        let refused = crate::binder_refused(&call);
        self.ask(Call::Binder(call)).unwrap_or(refused)
    }
}

impl Files for Client {
    fn read(&self, app: &str, name: &str) -> Option<Vec<u8>> {
        match self.ask(Call::FileRead(app.into(), name.into())) {
            Some(Answer::OptBytes(v)) => v,
            _ => None,
        }
    }
    fn write(&self, app: &str, name: &str, data: &[u8]) -> bool {
        self.bool(Call::FileWrite(app.into(), name.into(), data.to_vec()))
    }
    fn delete(&self, app: &str, name: &str) -> bool {
        self.bool(Call::FileDelete(app.into(), name.into()))
    }
    fn list(&self, app: &str) -> Vec<String> {
        self.strs(Call::FileList(app.into()))
    }
    fn size(&self, app: &str, name: &str) -> Option<u64> {
        match self.ask(Call::FileSize(app.into(), name.into())) {
            Some(Answer::OptU64(v)) => v,
            _ => None,
        }
    }
    fn read_at(&self, app: &str, name: &str, offset: u64, len: usize) -> Option<Vec<u8>> {
        let len = len.min(crate::FILE_MAX) as u32;
        match self.ask(Call::FileReadAt(app.into(), name.into(), offset, len)) {
            Some(Answer::OptBytes(Some(v))) if v.len() <= len as usize => Some(v),
            _ => None,
        }
    }
    fn write_at(&self, app: &str, name: &str, offset: u64, data: &[u8]) -> bool {
        self.bool(Call::FileWriteAt(app.into(), name.into(), offset, data.to_vec()))
    }
    fn set_len(&self, app: &str, name: &str, len: u64) -> bool {
        self.bool(Call::FileSetLen(app.into(), name.into(), len))
    }
    fn sync(&self, app: &str, name: &str) -> bool {
        self.bool(Call::FileSync(app.into(), name.into()))
    }
    fn entries(&self, vol: &str, rel: &str) -> Option<Vec<crate::FileEntry>> {
        match self.ask(Call::StorageList(vol.into(), rel.into())) {
            Some(Answer::Entries(v)) => v,
            _ => None,
        }
    }
    fn entry(&self, vol: &str, rel: &str) -> Option<crate::FileEntry> {
        match self.ask(Call::StorageEntry(vol.into(), rel.into())) {
            Some(Answer::Entry(v)) => v,
            _ => None,
        }
    }
    fn read_in(&self, vol: &str, rel: &str, offset: u64, len: usize) -> Option<Vec<u8>> {
        let len = len.min(crate::FILE_MAX) as u32;
        match self.ask(Call::StorageRead(vol.into(), rel.into(), offset, len)) {
            Some(Answer::OptBytes(Some(v))) if v.len() <= len as usize => Some(v),
            _ => None,
        }
    }
    fn write_in(&self, vol: &str, rel: &str, offset: u64, data: &[u8]) -> bool {
        self.bool(Call::StorageWrite(vol.into(), rel.into(), offset, data.to_vec()))
    }
    fn set_len_in(&self, vol: &str, rel: &str, len: u64) -> bool {
        self.bool(Call::StorageSetLen(vol.into(), rel.into(), len))
    }
    fn sync_in(&self, vol: &str, rel: &str) -> bool {
        self.bool(Call::StorageSync(vol.into(), rel.into()))
    }
    fn make_dir(&self, vol: &str, rel: &str) -> bool {
        self.bool(Call::StorageMakeDir(vol.into(), rel.into()))
    }
    fn remove(&self, vol: &str, rel: &str) -> bool {
        self.bool(Call::StorageRemove(vol.into(), rel.into()))
    }
    fn rename(&self, vol: &str, rel: &str, to_vol: &str, to: &str) -> bool {
        self.bool(Call::StorageRename(vol.into(), rel.into(), to_vol.into(), to.into()))
    }
    fn apps(&self) -> Vec<String> {
        self.strs(Call::StorageApps)
    }
}

/// The host's side: call `bytes` of process `pid` run on `system` and `files` (none: the
/// file calls answer as if no file were there), its answer's bytes. Bytes that aren't a call
/// get an answer no call expects (each side's default).
pub fn serve(system: &dyn System, files: Option<&dyn Files>, pid: u32, bytes: &[u8]) -> Vec<u8> {
    match Call::decode(bytes) {
        Some(call) => serve_call(system, files, pid, call).encode(),
        None => Answer::Unit.encode(),
    }
}

/// [`serve`] for a call decoded.
pub fn serve_call(system: &dyn System, files: Option<&dyn Files>, pid: u32, call: Call) -> Answer {
    match call {
        Call::Start(id) => Answer::OptU32(system.start(&id)),
        Call::Front(p) => Answer::Bool(system.front(p)),
        Call::Home => (system.home(), Answer::Unit).1,
        Call::Recents => (system.recents(), Answer::Unit).1,
        Call::ToBack => Answer::Bool(system.to_back(pid)),
        Call::Setting(k) => Answer::OptStr(system.setting(&k)),
        Call::Info(k) => Answer::OptStr(system.info(&k)),
        Call::SetSetting(k, v) => Answer::Bool(system.set_setting(&k, &v)),
        Call::Packages => Answer::Strs(system.packages()),
        Call::Package(id) => Answer::Package(system.package(&id).map(alloc::boxed::Box::new)),
        Call::Uninstall(id) => Answer::Done(system.uninstall(&id)),
        Call::StopPackage(id) => Answer::U32(system.stop(&id)),
        Call::SetPermission(id, bit, on) => Answer::Bool(system.set_permission(&id, bit, on)),
        Call::WallOffset => Answer::I64(system.wall_offset_us()),
        Call::Clipboard => Answer::OptStr(system.clipboard()),
        Call::SetClipboard(t) => Answer::Bool(system.set_clipboard(&t)),
        Call::SoundLoad(frames) => Answer::U32(system.sound_load(pid, ferrite_audio::Pcm { frames })),
        Call::SoundUnload(s) => (system.sound_unload(pid, s), Answer::Unit).1,
        Call::SoundPlay(s, volume, looping) => Answer::U32(system.sound_play(pid, s, volume, looping)),
        Call::SoundStop(id) => (system.sound_stop(pid, id), Answer::Unit).1,
        Call::SoundPlaying(id) => Answer::Bool(system.sound_playing(id)),
        Call::HttpStart(id, q) => Answer::Bool(system.http_start(pid, id, q)),
        Call::HttpCancel(id) => (system.http_cancel(pid, id), Answer::Unit).1,
        Call::HasVibrator => Answer::Bool(system.has_vibrator()),
        Call::Vibrate(ms) => (system.vibrate(pid, ms), Answer::Unit).1,
        Call::Send(to, what, arg, text) => Answer::Bool(system.send(to, what, arg, text.as_deref())),
        Call::Notify(id, title, text) => Answer::Bool(system.notify(pid, id, &title, &text)),
        Call::CancelNotification(id) => (system.cancel_notification(pid, id), Answer::Unit).1,
        Call::Notifications => Answer::Notifications(system.notifications()),
        Call::OpenNotification(app, id) => Answer::Bool(system.open_notification(&app, id)),
        Call::DismissNotification(app, id) => (system.dismiss_notification(&app, id), Answer::Unit).1,
        Call::ExpandBar(rows) => Answer::Bool(system.expand_bar(pid, rows)),
        Call::Power(off) => Answer::Bool(system.power(pid, off)),
        Call::FileRead(app, name) => Answer::OptBytes(files.and_then(|f| f.read(&app, &name))),
        Call::FileWrite(app, name, data) => Answer::Bool(files.is_some_and(|f| f.write(&app, &name, &data))),
        Call::FileDelete(app, name) => Answer::Bool(files.is_some_and(|f| f.delete(&app, &name))),
        Call::FileList(app) => Answer::Strs(files.map(|f| f.list(&app)).unwrap_or_default()),
        Call::FileSize(app, name) => Answer::OptU64(files.and_then(|f| f.size(&app, &name))),
        Call::FileReadAt(app, name, at, len) => {
            Answer::OptBytes(files.and_then(|f| f.read_at(&app, &name, at, len as usize)))
        }
        Call::FileWriteAt(app, name, at, data) => {
            Answer::Bool(files.is_some_and(|f| f.write_at(&app, &name, at, &data)))
        }
        Call::FileSetLen(app, name, len) => Answer::Bool(files.is_some_and(|f| f.set_len(&app, &name, len))),
        Call::FileSync(app, name) => Answer::Bool(files.is_some_and(|f| f.sync(&app, &name))),
        Call::StorageList(v, r) => Answer::Entries(files.and_then(|f| f.entries(&v, &r))),
        Call::StorageEntry(v, r) => Answer::Entry(files.and_then(|f| f.entry(&v, &r))),
        Call::StorageRead(v, r, at, len) => Answer::OptBytes(files.and_then(|f| f.read_in(&v, &r, at, len as usize))),
        Call::StorageWrite(v, r, at, d) => Answer::Bool(files.is_some_and(|f| f.write_in(&v, &r, at, &d))),
        Call::StorageSetLen(v, r, len) => Answer::Bool(files.is_some_and(|f| f.set_len_in(&v, &r, len))),
        Call::StorageSync(v, r) => Answer::Bool(files.is_some_and(|f| f.sync_in(&v, &r))),
        Call::StorageMakeDir(v, r) => Answer::Bool(files.is_some_and(|f| f.make_dir(&v, &r))),
        Call::StorageRemove(v, r) => Answer::Bool(files.is_some_and(|f| f.remove(&v, &r))),
        Call::StorageRename(v, r, v2, r2) => Answer::Bool(files.is_some_and(|f| f.rename(&v, &r, &v2, &r2))),
        Call::StorageApps => Answer::Strs(files.map(|f| f.apps()).unwrap_or_default()),
        Call::Log(t) => (system.log(pid, &t), Answer::Unit).1,
        // (the kernel's own, about the process: not the system's)
        Call::Ended(..) | Call::Libraries(_) | Call::Threads(..) => Answer::Unit,
        Call::SendShared(..) => Answer::Bool(false),
        Call::Binder(c) => system.binder(pid, c),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use ferrite_format::permissions::{APPS, INTERNET, PACKAGES, SETTINGS};

    fn s(t: &str) -> String {
        String::from(t)
    }

    #[test]
    fn calls_need_their_permissions() {
        let none = |c: Call| permit(c, "com.a", 0);
        let all = |c: Call| permit(c, "com.a", APPS | INTERNET | PACKAGES | SETTINGS);
        for c in [
            Call::Start(s("com.b")),
            Call::Front(3),
            Call::Home,
            Call::Recents,
            Call::SetSetting(s("brightness"), s("10")),
            Call::Uninstall(s("com.b")),
            Call::StopPackage(s("com.b")),
            Call::SetPermission(s("com.b"), 1, true),
            Call::HttpStart(1, Default::default()),
        ] {
            assert!(none(c.clone()).is_err(), "{c:?}");
            assert_eq!(all(c.clone()), Ok(c));
        }
        // free to all
        for c in [Call::ToBack, Call::Setting(s("gpu")), Call::Packages, Call::Vibrate(10), Call::Log(s("x"))] {
            assert_eq!(none(c.clone()), Ok(c));
        }
        // the system's messages its own
        assert!(all(Call::Send(2, -7, 0, Some(s("X has stopped")))).is_err());
        assert!(none(Call::Send(2, 0, 0, None)).is_ok());
        // not itself
        assert!(all(Call::Uninstall(s("com.a"))).is_err());
        assert!(all(Call::StopPackage(s("com.a"))).is_err());
        assert!(all(Call::SetPermission(s("com.a"), 1, true)).is_err());
        // the system's alone
        assert!(all(Call::Ended(s("ok"), 0)).is_err());
        assert!(all(Call::Libraries(Vec::new())).is_err());
    }

    #[test]
    fn notifications_an_apps_own_or_the_bars() {
        use ferrite_abi::msg::NOTIFICATION_TEXT_MAX;
        use ferrite_format::permissions::{APPS, NOTIFICATIONS, POWER, WINDOWS};
        let p = |c: Call, perms: u32| permit(c, "com.a", perms);
        let post = Call::Notify(1, s("T"), s("x"));
        assert_eq!(p(post.clone(), 0), Err(Answer::Bool(false)));
        assert_eq!(p(post.clone(), NOTIFICATIONS), Ok(post));
        let long = Call::Notify(1, s("T"), "x".repeat(NOTIFICATION_TEXT_MAX + 1));
        assert_eq!(p(long, NOTIFICATIONS), Err(Answer::Bool(false)));
        // its own: free
        assert!(p(Call::CancelNotification(None), 0).is_ok());
        // every app's: the status bar's
        for c in [
            Call::Notifications,
            Call::OpenNotification(s("com.b"), 1),
            Call::DismissNotification(s("com.b"), 1),
            Call::ExpandBar(100),
        ] {
            assert!(p(c.clone(), NOTIFICATIONS).is_err(), "{c:?}");
            assert_eq!(p(c.clone(), WINDOWS), Ok(c));
        }
        // off or a restart: `power`'s
        assert_eq!(p(Call::Power(true), WINDOWS | APPS), Err(Answer::Bool(false)));
        assert_eq!(p(Call::Power(false), POWER), Ok(Call::Power(false)));
    }

    #[test]
    fn files_are_its_own_apps() {
        let p = |c: Call, perms: u32| permit(c, "com.a", perms);
        assert_eq!(p(Call::FileRead(s("com.b"), s("f")), 0), Ok(Call::FileRead(s("com.a"), s("f"))));
        assert_eq!(p(Call::FileSize(s("com.b"), s("f")), PACKAGES), Ok(Call::FileSize(s("com.b"), s("f"))));
        assert_eq!(p(Call::FileSize(s("com.b"), s("f")), 0), Err(Answer::OptU64(None)));
        assert_eq!(
            p(Call::FileWrite(s("com.b"), s("f"), vec![1]), PACKAGES),
            Ok(Call::FileWrite(s("com.a"), s("f"), vec![1]))
        );
        for n in ["", ".", "..", "../x", "a/b", "a\\b"] {
            assert_eq!(p(Call::FileRead(s("com.a"), s(n)), 0), Err(Answer::OptBytes(None)), "{n}");
            assert_eq!(p(Call::FileWrite(s("com.a"), s(n), vec![]), 0), Err(Answer::Bool(false)), "{n}");
            assert_eq!(p(Call::FileDelete(s("com.a"), s(n)), PACKAGES), Err(Answer::Bool(false)), "{n}");
        }
        // another app's: listed and deleted (cleared) with `packages` only
        assert!(p(Call::FileList(s("com.b")), 0).is_err());
        assert!(p(Call::FileDelete(s("com.b"), s("f")), 0).is_err());
        assert_eq!(p(Call::FileList(s("com.b")), PACKAGES), Ok(Call::FileList(s("com.b"))));
        assert_eq!(p(Call::FileDelete(s("com.b"), s("f")), PACKAGES), Ok(Call::FileDelete(s("com.b"), s("f"))));
        assert_eq!(p(Call::FileList(s("com.a")), 0), Ok(Call::FileList(s("com.a"))));
        // a part of a file: its own app's, bounded
        assert_eq!(
            p(Call::FileReadAt(s("com.b"), s("f"), 5, u32::MAX), PACKAGES),
            Ok(Call::FileReadAt(s("com.a"), s("f"), 5, crate::FILE_MAX as u32))
        );
        assert_eq!(
            p(Call::FileWriteAt(s("com.b"), s("f"), 4096, vec![1]), PACKAGES),
            Ok(Call::FileWriteAt(s("com.a"), s("f"), 4096, vec![1]))
        );
        assert_eq!(p(Call::FileSync(s("com.b"), s("f")), 0), Ok(Call::FileSync(s("com.a"), s("f"))));
        assert_eq!(p(Call::FileSetLen(s("com.b"), s("f"), 3), 0), Ok(Call::FileSetLen(s("com.a"), s("f"), 3)));
        let past = crate::FILE_SIZE_MAX;
        assert_eq!(p(Call::FileWriteAt(s("com.a"), s("f"), past, vec![1]), 0), Err(Answer::Bool(false)));
        assert_eq!(p(Call::FileWriteAt(s("com.a"), s("f"), u64::MAX, vec![1]), 0), Err(Answer::Bool(false)));
        assert_eq!(p(Call::FileSetLen(s("com.a"), s("f"), past + 1), 0), Err(Answer::Bool(false)));
        let big = vec![0; crate::FILE_MAX + 1];
        assert_eq!(p(Call::FileWriteAt(s("com.a"), s("f"), 0, big), 0), Err(Answer::Bool(false)));
        for n in ["", "..", "a/b"] {
            assert_eq!(p(Call::FileReadAt(s("com.a"), s(n), 0, 1), 0), Err(Answer::OptBytes(None)), "{n}");
            assert_eq!(p(Call::FileWriteAt(s("com.a"), s(n), 0, vec![]), 0), Err(Answer::Bool(false)), "{n}");
            assert_eq!(p(Call::FileSetLen(s("com.a"), s(n), 0), 0), Err(Answer::Bool(false)), "{n}");
            assert_eq!(p(Call::FileSync(s("com.a"), s(n)), 0), Err(Answer::Bool(false)), "{n}");
        }
    }

    #[test]
    fn the_storage_by_its_permissions() {
        use ferrite_format::permissions::{ALL_FILES, STORAGE};
        let p = |c: Call, perms: u32| permit(c, "com.a", perms);
        let list = |v: &str, r: &str| Call::StorageList(s(v), s(r));
        // the shared volume: `storage`
        assert_eq!(p(list("", "Download"), 0), Err(Answer::Entries(None)));
        assert_eq!(p(list("", "Download"), STORAGE), Ok(list("", "Download")));
        // its own files: always; another's: `all_files`
        assert_eq!(p(list("com.a", ""), 0), Ok(list("com.a", "")));
        assert_eq!(p(list("com.b", ""), STORAGE), Err(Answer::Entries(None)));
        assert_eq!(p(list("com.b", ""), ALL_FILES), Ok(list("com.b", "")));
        assert_eq!(p(Call::StorageApps, STORAGE), Err(Answer::Strs(vec![s("com.a")])));
        assert_eq!(p(Call::StorageApps, ALL_FILES), Ok(Call::StorageApps));
        // paths checked
        let all = STORAGE | ALL_FILES;
        for r in ["..", "a/../b", "/a", "a//b", "a\\b", "a/"] {
            assert_eq!(p(list("", r), all), Err(Answer::Entries(None)), "{r}");
        }
        assert_eq!(p(list("@shared", ""), all), Err(Answer::Entries(None)));
        // no volume's top removed, moved, written; no folder into itself
        assert_eq!(p(Call::StorageRemove(s(""), s("")), all), Err(Answer::Bool(false)));
        assert_eq!(p(Call::StorageMakeDir(s("com.a"), s("")), all), Err(Answer::Bool(false)));
        assert_eq!(p(Call::StorageWrite(s(""), s(""), 0, vec![]), all), Err(Answer::Bool(false)));
        let mv = |a: &str, b: &str| Call::StorageRename(s(""), s(a), s(""), s(b));
        assert_eq!(p(mv("a", "a/b"), all), Err(Answer::Bool(false)));
        assert_eq!(p(mv("a", "a"), all), Err(Answer::Bool(false)));
        assert_eq!(p(mv("a", "ab"), all), Ok(mv("a", "ab")));
        assert_eq!(p(mv("a", ""), all), Err(Answer::Bool(false)));
        let across = Call::StorageRename(s(""), s("x"), s("com.b"), s("x"));
        assert_eq!(p(across.clone(), STORAGE), Err(Answer::Bool(false)));
        assert_eq!(p(across.clone(), all), Ok(across));
        // a read bounded
        assert_eq!(
            p(Call::StorageRead(s(""), s("f"), 0, u32::MAX), STORAGE),
            Ok(Call::StorageRead(s(""), s("f"), 0, crate::FILE_MAX as u32))
        );
        let big = vec![0; crate::FILE_MAX + 1];
        assert_eq!(p(Call::StorageWrite(s(""), s("f"), 0, big), STORAGE), Err(Answer::Bool(false)));
    }
}
