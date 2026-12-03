//! The VM's [`System`] and [`Files`] as messages (docs/plan.md, "Processes isolated by the
//! MMU", step 3): a [`Client`] encodes each call (`ferrite_abi::msg::Call`) and hands the bytes
//! to its transport; the host decodes them, runs them on its own `System` and `Files`
//! ([`serve`]) and answers in bytes. Today the transport is a function in the same address
//! space (the board's, the sim's); once the VM runs in user mode it is an `svc`, and nothing
//! else changes.
//!
//! Who asks is the transport's to say ([`serve`]'s `pid`), not the call's: a process can't
//! speak for another.

use alloc::string::String;
use alloc::vec::Vec;

use ferrite_abi::msg::{Answer, Call};

use crate::{Files, PackageInfo, System};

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
            Some(Answer::Package(p)) => p,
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
}

/// The host's side: call `bytes` of process `pid` run on `system` and `files` (none: the
/// file calls answer as if no file were there), its answer's bytes. Bytes that aren't a call
/// get an answer no call expects (each side's default).
pub fn serve(system: &dyn System, files: Option<&dyn Files>, pid: u32, bytes: &[u8]) -> Vec<u8> {
    let Some(call) = Call::decode(bytes) else {
        return Answer::Unit.encode();
    };
    let a = match call {
        Call::Start(id) => Answer::OptU32(system.start(&id)),
        Call::Front(p) => Answer::Bool(system.front(p)),
        Call::Home => (system.home(), Answer::Unit).1,
        Call::Recents => (system.recents(), Answer::Unit).1,
        Call::ToBack => Answer::Bool(system.to_back(pid)),
        Call::Setting(k) => Answer::OptStr(system.setting(&k)),
        Call::Info(k) => Answer::OptStr(system.info(&k)),
        Call::SetSetting(k, v) => Answer::Bool(system.set_setting(&k, &v)),
        Call::Packages => Answer::Strs(system.packages()),
        Call::Package(id) => Answer::Package(system.package(&id)),
        Call::Uninstall(id) => Answer::Done(system.uninstall(&id)),
        Call::StopPackage(id) => Answer::U32(system.stop(&id)),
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
        Call::FileRead(app, name) => Answer::OptBytes(files.and_then(|f| f.read(&app, &name))),
        Call::FileWrite(app, name, data) => Answer::Bool(files.is_some_and(|f| f.write(&app, &name, &data))),
        Call::FileDelete(app, name) => Answer::Bool(files.is_some_and(|f| f.delete(&app, &name))),
        Call::FileList(app) => Answer::Strs(files.map(|f| f.list(&app)).unwrap_or_default()),
        Call::FileSize(app, name) => Answer::OptU64(files.and_then(|f| f.size(&app, &name))),
        Call::Log(t) => (system.log(pid, &t), Answer::Unit).1,
        // (the kernel's own, about the process: not the system's)
        Call::Ended(..) => Answer::Unit,
    };
    a.encode()
}
