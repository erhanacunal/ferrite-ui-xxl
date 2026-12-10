//! What a process asks of the system, as bytes (docs/plan.md, "Processes isolated by the MMU",
//! step 3): a [`Call`] and its [`Answer`], each encoded whole ([`Call::encode`],
//! [`Call::decode`]). The VM's `System` and `Files` (`ferrite_vm::sys::Client`) send calls this
//! way and the host answers them (`ferrite_vm::sys::serve`): in the same address space for now,
//! across `svc` once the VM runs in user mode. Decoding never trusts the bytes: anything short,
//! too long or not UTF-8 where text must be is refused (`None`).
//!
//! Nothing in a call points into the caller's memory: strings, bytes and samples are copied.
//! Sounds are loaded once ([`Call::SoundLoad`]: an id) and then played by id.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use ferrite_net::{Outcome, Request, Response};

/// A file or a directory of the storage (`Ferrite.Storage`, `Files::entries` / `entry`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileEntry {
    /// its name in its directory (the volume's own: "")
    pub name: String,
    pub dir: bool,
    /// a file's bytes (a directory's: 0)
    pub size: u64,
    /// when it last changed: seconds since 1970 UTC (0: not known)
    pub modified: u64,
}

/// A package as `Ferrite.PackageManager` tells of it (`System::package`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PackageInfo {
    pub id: String,
    /// the manifest's label, else the id
    pub label: String,
    pub version: u32,
    /// it has a `Program` (else a library)
    pub app: bool,
    /// its window's kind (`ferrite_format::window`)
    pub window: u16,
    /// the permissions it asks for (`ferrite_format::permissions`)
    pub permissions: u32,
    /// why it asks for each: one a bit of `permissions`, lowest first
    pub reasons: Vec<String>,
    /// of those, the ones the user allowed (a process of it has them), and
    /// the ones the user was asked about (allowed or not); the system
    /// image's are allowed
    pub granted: u32,
    pub asked: u32,
    /// the packages it requires: (id, version)
    pub requires: Vec<(String, u32)>,
    /// in the system image; installed (both: an update of the image's)
    pub system: bool,
    pub installed: bool,
    /// the module's bytes (the one in use)
    pub size: u64,
    /// its running processes
    pub pids: Vec<u32>,
}

impl PackageInfo {
    /// What module `m` (`size` bytes) says of itself.
    pub fn of(m: &ferrite_format::Module, size: u64) -> PackageInfo {
        use ferrite_format::module::NONE;
        let id = String::from(m.str(m.name));
        PackageInfo {
            label: match m.label {
                NONE => id.clone(),
                l => String::from(m.str(l)),
            },
            id,
            version: m.package_version,
            app: m.entry != NONE,
            window: m.window,
            permissions: m.permissions,
            reasons: m.reasons.iter().map(|&r| String::from(m.str(r))).collect(),
            requires: m.requires.iter().map(|r| (String::from(m.str(r.name)), r.version)).collect(),
            size,
            ..PackageInfo::default()
        }
    }

    /// The permissions the user hasn't been asked about yet (a launcher
    /// asks before it starts it).
    pub fn unasked(&self) -> u32 {
        self.permissions & !self.asked
    }

    /// One to start from a launcher: an app with an app's window.
    pub fn launchable(&self) -> bool {
        self.app && self.window == ferrite_format::window::APP
    }
}

/// A notification an app posted (`Ferrite.Notifications`, Android's): kept by the system
/// until its app cancels it, the user dismisses or opens it, or the app is stopped or removed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Notification {
    /// its app's package
    pub app: String,
    /// the app's number for it (another with the same replaces it)
    pub id: i32,
    pub title: String,
    pub text: String,
    /// when it was posted: seconds since 2000 UTC (`Ferrite.DateTime`'s)
    pub when: u32,
}

/// The most of a notification's title and text (bytes of UTF-8): longer ones are cut.
pub const NOTIFICATION_TITLE_MAX: usize = 256;
pub const NOTIFICATION_TEXT_MAX: usize = 1024;

/// A process's request, one of `System`'s or `Files`' methods. Who asks (the pid, the
/// package) is the host's to know, not the call's: where a method of `System` takes a pid,
/// the caller's is meant, but where it names another process (`Front`, `Send`).
#[derive(Clone, Debug, PartialEq)]
pub enum Call {
    /// `System::start`: [`Answer::OptU32`].
    Start(String),
    /// `System::front`: [`Answer::Bool`].
    Front(u32),
    /// `System::home`: [`Answer::Unit`].
    Home,
    /// `System::recents`: [`Answer::Unit`].
    Recents,
    /// `System::to_back` (the caller): [`Answer::Bool`].
    ToBack,
    /// `System::setting`: [`Answer::OptStr`].
    Setting(String),
    /// `System::info`: [`Answer::OptStr`].
    Info(String),
    /// `System::set_setting` (key, value): [`Answer::Bool`].
    SetSetting(String, String),
    /// `System::packages`: [`Answer::Strs`].
    Packages,
    /// `System::package`: [`Answer::Package`].
    Package(String),
    /// `System::uninstall`: [`Answer::Done`].
    Uninstall(String),
    /// `System::stop` (a package's processes): [`Answer::U32`].
    StopPackage(String),
    /// `System::set_permission` (package, permission bit, allowed): [`Answer::Bool`].
    SetPermission(String, u32, bool),
    /// `System::wall_offset_us`: [`Answer::I64`].
    WallOffset,
    /// `System::clipboard`: [`Answer::OptStr`].
    Clipboard,
    /// `System::set_clipboard`: [`Answer::Bool`].
    SetClipboard(String),
    /// `System::sound_load` (its frames): [`Answer::U32`], the sound's id (0: none).
    SoundLoad(Vec<u32>),
    /// `System::sound_unload`: [`Answer::Unit`].
    SoundUnload(u32),
    /// `System::sound_play` (sound, volume, looping): [`Answer::U32`], the playing's id.
    SoundPlay(u32, f32, bool),
    /// `System::sound_stop`: [`Answer::Unit`].
    SoundStop(u32),
    /// `System::sound_playing`: [`Answer::Bool`].
    SoundPlaying(u32),
    /// `System::http_start` (id, request): [`Answer::Bool`].
    HttpStart(u32, Request),
    /// `System::http_cancel`: [`Answer::Unit`].
    HttpCancel(u32),
    /// `System::has_vibrator`: [`Answer::Bool`].
    HasVibrator,
    /// `System::vibrate` (ms): [`Answer::Unit`].
    Vibrate(u32),
    /// `System::send` (to, what, arg, text): [`Answer::Bool`].
    Send(u32, i32, i32, Option<String>),
    /// `System::notify` (id, title, text): [`Answer::Bool`].
    Notify(i32, String, String),
    /// `System::cancel_notification` (an id, None: all the caller's): [`Answer::Unit`].
    CancelNotification(Option<i32>),
    /// `System::notifications`: [`Answer::Notifications`].
    Notifications,
    /// `System::open_notification` (app, id): [`Answer::Bool`].
    OpenNotification(String, i32),
    /// `System::dismiss_notification` (app, id): [`Answer::Unit`].
    DismissNotification(String, i32),
    /// `System::expand_bar` (the rows shown, in units): [`Answer::Bool`].
    ExpandBar(u32),
    /// `System::power` (true: off, false: a restart): [`Answer::Bool`].
    Power(bool),
    /// `Files::read` (app, name): [`Answer::OptBytes`].
    FileRead(String, String),
    /// `Files::write` (app, name, data): [`Answer::Bool`].
    FileWrite(String, String, Vec<u8>),
    /// `Files::delete` (app, name): [`Answer::Bool`].
    FileDelete(String, String),
    /// `Files::list` (app): [`Answer::Strs`].
    FileList(String),
    /// `Files::size` (app, name): [`Answer::OptU64`].
    FileSize(String, String),
    /// `Files::read_at` (app, name, offset, most bytes): [`Answer::OptBytes`].
    FileReadAt(String, String, u64, u32),
    /// `Files::write_at` (app, name, offset, data): [`Answer::Bool`].
    FileWriteAt(String, String, u64, Vec<u8>),
    /// `Files::set_len` (app, name, length): [`Answer::Bool`].
    FileSetLen(String, String, u64),
    /// `Files::sync` (app, name): [`Answer::Bool`].
    FileSync(String, String),
    /// The storage (`Ferrite.Storage`): a volume (`""` the shared one, else an app's own
    /// files, by its id) and a path in it (`a/b`, `""` the volume itself; each part checked by
    /// `ferrite_vm::storage`). `Files::entries` (volume, path): [`Answer::Entries`], none if it
    /// isn't a directory.
    StorageList(String, String),
    /// `Files::entry` (volume, path): [`Answer::Entry`].
    StorageEntry(String, String),
    /// `Files::read_in` (volume, path, offset, most bytes): [`Answer::OptBytes`].
    StorageRead(String, String, u64, u32),
    /// `Files::write_in` (volume, path, offset, data): [`Answer::Bool`].
    StorageWrite(String, String, u64, Vec<u8>),
    /// `Files::set_len_in` (volume, path, length): [`Answer::Bool`].
    StorageSetLen(String, String, u64),
    /// `Files::sync_in` (volume, path): [`Answer::Bool`].
    StorageSync(String, String),
    /// `Files::make_dir` (volume, path): [`Answer::Bool`].
    StorageMakeDir(String, String),
    /// `Files::remove` (volume, path; a file or an empty directory): [`Answer::Bool`].
    StorageRemove(String, String),
    /// `Files::rename` (volume, path, to volume, to path): [`Answer::Bool`].
    StorageRename(String, String, String, String),
    /// `Files::apps`: the ids of the apps with files ([`Answer::Strs`]).
    StorageApps,
    /// `System::log`: a line of `Ferrite.Debug`'s: [`Answer::Unit`].
    Log(String),
    /// The process is ending (the runtime's last call before `EXIT`): how (`ok`, a fault's
    /// text, ...), the instructions it ran: [`Answer::Unit`]. (What the user is told is the
    /// kernel's to say.)
    Ended(String, u64),
    /// Where the process's native libraries are (name, start, past the end), for the kernel
    /// to name a fault's place: [`Answer::Unit`].
    Libraries(Vec<(String, u32, u32)>),
    /// The VM's threads now (the main one too) and its isolates, for the list of processes
    /// (`fr ps`): sent when they change: [`Answer::Unit`].
    Threads(u32, u32),
    /// `Process.SendShared`: as [`Call::Send`], with region handle `.4` (`call::SHARE_NEW`'s,
    /// or one received) to read and write (`.5`) or only to read: [`Answer::Bool`].
    SendShared(u32, i32, i32, Option<String>, u32, bool),
    /// Binder's (`crate::binder`)
    Binder(crate::binder::Call),
}

/// What a VM's process is to run ([`crate::call::BOOT`]): who it is, its window, its modules.
/// The zygote's names no app (`app` empty): only the framework, to link and be copied
/// ([`crate::call::ZYGOTE`]); a copy's then has its app's modules without the framework's.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Boot {
    pub pid: u32,
    /// its package
    pub app: String,
    /// its window: its size in units, the pixels a unit
    pub screen: (u32, u32),
    pub density: u32,
    /// its modules, dependencies first (the framework's first): their bytes
    pub modules: Vec<Vec<u8>>,
    /// the framework's linked base (`ferrite_vm::Base::write`), if the kernel has one for the
    /// first module and this firmware (`stamp`)
    pub image: Option<Vec<u8>>,
    pub stamp: String,
    /// the permissions the user allowed its app (`ferrite_format::permissions`; its process
    /// has those its module asks for only as far as these, `Program::grant`)
    pub granted: u32,
}

impl Boot {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u32(self.pid);
        w.str(&self.app);
        w.u32(self.screen.0);
        w.u32(self.screen.1);
        w.u32(self.density);
        w.seq(&self.modules, |w, m| w.bytes(m));
        w.opt(self.image.as_deref(), Writer::bytes);
        w.str(&self.stamp);
        w.u32(self.granted);
        w.0
    }

    pub fn decode(bytes: &[u8]) -> Option<Boot> {
        let mut r = Reader(bytes);
        let b = Boot {
            pid: r.u32()?,
            app: r.str()?,
            screen: (r.u32()?, r.u32()?),
            density: r.u32()?,
            modules: r.seq(4, Reader::bytes)?,
            image: r.opt(Reader::bytes)?,
            stamp: r.str()?,
            granted: r.u32()?,
        };
        r.done().then_some(b)
    }
}

/// What comes to a process from outside, for its looper (the board's mail): taken in a batch,
/// [`Event::encode_all`].
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// a message (`Vm::deliver_at`): what, arg, text, when it came (µs)
    Message(i32, i32, Option<String>, u64),
    /// HTTP request `id`'s outcome (`Vm::http_done`)
    Http(u32, Outcome),
    /// its window: whether it is on the screen (frames come), its top inset
    Window(bool, u32),
    /// a message with a region (`Process.SendShared`): what, arg, text, when it came, the
    /// region's handle in this process, its bytes, whether it may write it
    Shared(i32, i32, Option<String>, u64, u32, u32, bool),
    /// Binder's (`crate::binder`): a transaction, a reply, a death, a node let go
    Binder(crate::binder::Event),
}

/// What a [`Call`] gets back (its variant says which).
#[derive(Clone, Debug, PartialEq)]
pub enum Answer {
    Unit,
    Bool(bool),
    U32(u32),
    OptU32(Option<u32>),
    I64(i64),
    OptU64(Option<u64>),
    OptStr(Option<String>),
    Strs(Vec<String>),
    /// (boxed: the answers stay small)
    Package(Option<Box<PackageInfo>>),
    Done(Result<(), String>),
    OptBytes(Option<Vec<u8>>),
    Entries(Option<Vec<FileEntry>>),
    Entry(Option<FileEntry>),
    Notifications(Vec<Notification>),
}

/// Bytes being written.
#[derive(Default)]
pub struct Writer(pub Vec<u8>);

impl Writer {
    pub fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    pub fn bool(&mut self, v: bool) {
        self.u8(v as u8);
    }
    pub fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    pub fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    pub fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    pub fn bytes(&mut self, v: &[u8]) {
        self.u32(v.len() as u32);
        self.0.extend_from_slice(v);
    }
    pub fn str(&mut self, v: &str) {
        self.bytes(v.as_bytes());
    }
    pub fn opt<T>(&mut self, v: Option<T>, f: impl FnOnce(&mut Self, T)) {
        self.bool(v.is_some());
        if let Some(v) = v {
            f(self, v);
        }
    }
    pub fn seq<T>(&mut self, v: &[T], mut f: impl FnMut(&mut Self, &T)) {
        self.u32(v.len() as u32);
        for x in v {
            f(self, x);
        }
    }
}

/// Bytes being read: every read checks there are enough.
pub struct Reader<'a>(pub &'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if n > self.0.len() {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    pub fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    pub fn bool(&mut self) -> Option<bool> {
        match self.u8()? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }
    pub fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }
    pub fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    pub fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    pub fn bytes(&mut self) -> Option<Vec<u8>> {
        let n = self.u32()? as usize;
        Some(self.take(n)?.to_vec())
    }
    pub fn str(&mut self) -> Option<String> {
        String::from_utf8(self.bytes()?).ok()
    }
    pub fn opt<T>(&mut self, f: impl FnOnce(&mut Self) -> Option<T>) -> Option<Option<T>> {
        Some(if self.bool()? { Some(f(self)?) } else { None })
    }
    /// A sequence of things at least `least` bytes each: its count checked against the bytes
    /// left first, so a count can't make it allocate more than the message holds.
    pub fn seq<T>(&mut self, least: usize, mut f: impl FnMut(&mut Self) -> Option<T>) -> Option<Vec<T>> {
        let n = self.u32()? as usize;
        if n.checked_mul(least.max(1))? > self.0.len() {
            return None;
        }
        let mut v = Vec::with_capacity(n);
        for _ in 0..n {
            v.push(f(self)?);
        }
        Some(v)
    }
    /// Whether it is all read.
    pub fn done(&self) -> bool {
        self.0.is_empty()
    }
}

fn package(w: &mut Writer, p: &PackageInfo) {
    w.str(&p.id);
    w.str(&p.label);
    w.u32(p.version);
    w.bool(p.app);
    w.u16(p.window);
    w.u32(p.permissions);
    w.seq(&p.reasons, |w, r| w.str(r));
    w.u32(p.granted);
    w.u32(p.asked);
    w.seq(&p.requires, |w, (id, v)| {
        w.str(id);
        w.u32(*v);
    });
    w.bool(p.system);
    w.bool(p.installed);
    w.u64(p.size);
    w.seq(&p.pids, |w, &pid| w.u32(pid));
}

fn read_package(r: &mut Reader<'_>) -> Option<PackageInfo> {
    Some(PackageInfo {
        id: r.str()?,
        label: r.str()?,
        version: r.u32()?,
        app: r.bool()?,
        window: r.u16()?,
        permissions: r.u32()?,
        reasons: r.seq(2, Reader::str)?,
        granted: r.u32()?,
        asked: r.u32()?,
        requires: r.seq(8, |r| Some((r.str()?, r.u32()?)))?,
        system: r.bool()?,
        installed: r.bool()?,
        size: r.u64()?,
        pids: r.seq(4, Reader::u32)?,
    })
}

fn entry(w: &mut Writer, e: &FileEntry) {
    w.str(&e.name);
    w.bool(e.dir);
    w.u64(e.size);
    w.u64(e.modified);
}

fn read_entry(r: &mut Reader<'_>) -> Option<FileEntry> {
    Some(FileEntry { name: r.str()?, dir: r.bool()?, size: r.u64()?, modified: r.u64()? })
}

fn notification(w: &mut Writer, n: &Notification) {
    w.str(&n.app);
    w.u32(n.id as u32);
    w.str(&n.title);
    w.str(&n.text);
    w.u32(n.when);
}

fn read_notification(r: &mut Reader<'_>) -> Option<Notification> {
    Some(Notification {
        app: r.str()?,
        id: r.u32()? as i32,
        title: r.str()?,
        text: r.str()?,
        when: r.u32()?,
    })
}

fn request(w: &mut Writer, q: &Request) {
    w.str(&q.method);
    w.str(&q.url);
    w.seq(&q.headers, |w, (k, v)| {
        w.str(k);
        w.str(v);
    });
    w.bytes(&q.body);
    w.u32(q.timeout_ms);
}

fn read_request(r: &mut Reader<'_>) -> Option<Request> {
    Some(Request {
        method: r.str()?,
        url: r.str()?,
        headers: r.seq(8, |r| Some((r.str()?, r.str()?)))?,
        body: r.bytes()?,
        timeout_ms: r.u32()?,
    })
}

impl Call {
    /// Its bytes.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        match self {
            Call::Start(id) => (w.u8(0), w.str(id)).1,
            Call::Front(pid) => (w.u8(1), w.u32(*pid)).1,
            Call::Home => w.u8(2),
            Call::Recents => w.u8(3),
            Call::ToBack => w.u8(4),
            Call::Setting(k) => (w.u8(5), w.str(k)).1,
            Call::Info(k) => (w.u8(6), w.str(k)).1,
            Call::SetSetting(k, v) => (w.u8(7), w.str(k), w.str(v)).2,
            Call::Packages => w.u8(8),
            Call::Package(id) => (w.u8(9), w.str(id)).1,
            Call::Uninstall(id) => (w.u8(10), w.str(id)).1,
            Call::StopPackage(id) => (w.u8(11), w.str(id)).1,
            Call::SetPermission(id, bit, on) => (w.u8(25), w.str(id), w.u32(*bit), w.bool(*on)).3,
            Call::WallOffset => w.u8(12),
            Call::Clipboard => w.u8(13),
            Call::SetClipboard(t) => (w.u8(14), w.str(t)).1,
            Call::SoundLoad(frames) => (w.u8(15), w.seq(frames, |w, &f| w.u32(f))).1,
            Call::SoundUnload(id) => (w.u8(16), w.u32(*id)).1,
            Call::SoundPlay(id, volume, looping) => (w.u8(17), w.u32(*id), w.u32(volume.to_bits()), w.bool(*looping)).3,
            Call::SoundStop(id) => (w.u8(18), w.u32(*id)).1,
            Call::SoundPlaying(id) => (w.u8(19), w.u32(*id)).1,
            Call::HttpStart(id, q) => (w.u8(20), w.u32(*id), request(&mut w, q)).2,
            Call::HttpCancel(id) => (w.u8(21), w.u32(*id)).1,
            Call::HasVibrator => w.u8(22),
            Call::Vibrate(ms) => (w.u8(23), w.u32(*ms)).1,
            Call::Send(to, what, arg, text) => {
                w.u8(24);
                w.u32(*to);
                w.u32(*what as u32);
                w.u32(*arg as u32);
                w.opt(text.as_deref(), Writer::str);
            }
            Call::Notify(id, title, text) => (w.u8(70), w.u32(*id as u32), w.str(title), w.str(text)).3,
            Call::CancelNotification(id) => (w.u8(71), w.opt(id.map(|i| i as u32), Writer::u32)).1,
            Call::Notifications => w.u8(72),
            Call::OpenNotification(app, id) => (w.u8(73), w.str(app), w.u32(*id as u32)).2,
            Call::DismissNotification(app, id) => (w.u8(74), w.str(app), w.u32(*id as u32)).2,
            Call::ExpandBar(rows) => (w.u8(75), w.u32(*rows)).1,
            Call::Power(off) => (w.u8(76), w.u8(*off as u8)).1,
            Call::FileRead(app, name) => (w.u8(30), w.str(app), w.str(name)).2,
            Call::FileWrite(app, name, data) => (w.u8(31), w.str(app), w.str(name), w.bytes(data)).3,
            Call::FileDelete(app, name) => (w.u8(32), w.str(app), w.str(name)).2,
            Call::FileList(app) => (w.u8(33), w.str(app)).1,
            Call::FileSize(app, name) => (w.u8(34), w.str(app), w.str(name)).2,
            Call::FileReadAt(app, name, at, n) => (w.u8(35), w.str(app), w.str(name), w.u64(*at), w.u32(*n)).4,
            Call::FileWriteAt(app, name, at, data) => {
                (w.u8(36), w.str(app), w.str(name), w.u64(*at), w.bytes(data)).4
            }
            Call::FileSetLen(app, name, len) => (w.u8(37), w.str(app), w.str(name), w.u64(*len)).3,
            Call::FileSync(app, name) => (w.u8(38), w.str(app), w.str(name)).2,
            Call::StorageList(v, p) => (w.u8(50), w.str(v), w.str(p)).2,
            Call::StorageEntry(v, p) => (w.u8(51), w.str(v), w.str(p)).2,
            Call::StorageRead(v, p, at, n) => (w.u8(52), w.str(v), w.str(p), w.u64(*at), w.u32(*n)).4,
            Call::StorageWrite(v, p, at, data) => (w.u8(53), w.str(v), w.str(p), w.u64(*at), w.bytes(data)).4,
            Call::StorageSetLen(v, p, len) => (w.u8(54), w.str(v), w.str(p), w.u64(*len)).3,
            Call::StorageSync(v, p) => (w.u8(55), w.str(v), w.str(p)).2,
            Call::StorageMakeDir(v, p) => (w.u8(56), w.str(v), w.str(p)).2,
            Call::StorageRemove(v, p) => (w.u8(57), w.str(v), w.str(p)).2,
            Call::StorageRename(v, p, v2, p2) => (w.u8(58), w.str(v), w.str(p), w.str(v2), w.str(p2)).4,
            Call::StorageApps => w.u8(59),
            Call::Log(t) => (w.u8(40), w.str(t)).1,
            Call::Ended(result, steps) => {
                w.u8(41);
                w.str(result);
                w.u64(*steps);
            }
            Call::Libraries(libs) => {
                w.u8(42);
                w.seq(libs, |w, (name, start, end)| {
                    w.str(name);
                    w.u32(*start);
                    w.u32(*end);
                });
            }
            Call::Threads(threads, isolates) => (w.u8(60), w.u32(*threads), w.u32(*isolates)).2,
            Call::SendShared(to, what, arg, text, handle, writable) => {
                w.u8(43);
                w.u32(*to);
                w.u32(*what as u32);
                w.u32(*arg as u32);
                w.opt(text.as_deref(), Writer::str);
                w.u32(*handle);
                w.bool(*writable);
            }
            Call::Binder(c) => (w.u8(44), c.write(&mut w)).1,
        }
        w.0
    }

    /// The call `bytes` are, all of them.
    pub fn decode(bytes: &[u8]) -> Option<Call> {
        let mut r = Reader(bytes);
        let c = match r.u8()? {
            0 => Call::Start(r.str()?),
            1 => Call::Front(r.u32()?),
            2 => Call::Home,
            3 => Call::Recents,
            4 => Call::ToBack,
            5 => Call::Setting(r.str()?),
            6 => Call::Info(r.str()?),
            7 => Call::SetSetting(r.str()?, r.str()?),
            8 => Call::Packages,
            9 => Call::Package(r.str()?),
            10 => Call::Uninstall(r.str()?),
            11 => Call::StopPackage(r.str()?),
            25 => Call::SetPermission(r.str()?, r.u32()?, r.bool()?),
            12 => Call::WallOffset,
            13 => Call::Clipboard,
            14 => Call::SetClipboard(r.str()?),
            15 => Call::SoundLoad(r.seq(4, Reader::u32)?),
            16 => Call::SoundUnload(r.u32()?),
            17 => Call::SoundPlay(r.u32()?, f32::from_bits(r.u32()?), r.bool()?),
            18 => Call::SoundStop(r.u32()?),
            19 => Call::SoundPlaying(r.u32()?),
            20 => Call::HttpStart(r.u32()?, read_request(&mut r)?),
            21 => Call::HttpCancel(r.u32()?),
            22 => Call::HasVibrator,
            23 => Call::Vibrate(r.u32()?),
            24 => Call::Send(r.u32()?, r.u32()? as i32, r.u32()? as i32, r.opt(Reader::str)?),
            70 => Call::Notify(r.u32()? as i32, r.str()?, r.str()?),
            71 => Call::CancelNotification(r.opt(Reader::u32)?.map(|i| i as i32)),
            72 => Call::Notifications,
            73 => Call::OpenNotification(r.str()?, r.u32()? as i32),
            74 => Call::DismissNotification(r.str()?, r.u32()? as i32),
            75 => Call::ExpandBar(r.u32()?),
            76 => Call::Power(r.u8()? != 0),
            30 => Call::FileRead(r.str()?, r.str()?),
            31 => Call::FileWrite(r.str()?, r.str()?, r.bytes()?),
            32 => Call::FileDelete(r.str()?, r.str()?),
            33 => Call::FileList(r.str()?),
            34 => Call::FileSize(r.str()?, r.str()?),
            35 => Call::FileReadAt(r.str()?, r.str()?, r.u64()?, r.u32()?),
            36 => Call::FileWriteAt(r.str()?, r.str()?, r.u64()?, r.bytes()?),
            37 => Call::FileSetLen(r.str()?, r.str()?, r.u64()?),
            38 => Call::FileSync(r.str()?, r.str()?),
            50 => Call::StorageList(r.str()?, r.str()?),
            51 => Call::StorageEntry(r.str()?, r.str()?),
            52 => Call::StorageRead(r.str()?, r.str()?, r.u64()?, r.u32()?),
            53 => Call::StorageWrite(r.str()?, r.str()?, r.u64()?, r.bytes()?),
            54 => Call::StorageSetLen(r.str()?, r.str()?, r.u64()?),
            55 => Call::StorageSync(r.str()?, r.str()?),
            56 => Call::StorageMakeDir(r.str()?, r.str()?),
            57 => Call::StorageRemove(r.str()?, r.str()?),
            58 => Call::StorageRename(r.str()?, r.str()?, r.str()?, r.str()?),
            59 => Call::StorageApps,
            40 => Call::Log(r.str()?),
            41 => Call::Ended(r.str()?, r.u64()?),
            42 => Call::Libraries(r.seq(12, |r| Some((r.str()?, r.u32()?, r.u32()?)))?),
            60 => Call::Threads(r.u32()?, r.u32()?),
            43 => Call::SendShared(r.u32()?, r.u32()? as i32, r.u32()? as i32, r.opt(Reader::str)?, r.u32()?, r.bool()?),
            44 => Call::Binder(crate::binder::Call::read(&mut r)?),
            _ => return None,
        };
        r.done().then_some(c)
    }
}

impl Answer {
    /// Its bytes.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        match self {
            Answer::Unit => w.u8(0),
            Answer::Bool(b) => (w.u8(1), w.bool(*b)).1,
            Answer::U32(v) => (w.u8(2), w.u32(*v)).1,
            Answer::OptU32(v) => (w.u8(3), w.opt(*v, Writer::u32)).1,
            Answer::I64(v) => (w.u8(4), w.u64(*v as u64)).1,
            Answer::OptU64(v) => (w.u8(5), w.opt(*v, Writer::u64)).1,
            Answer::OptStr(v) => (w.u8(6), w.opt(v.as_deref(), Writer::str)).1,
            Answer::Strs(v) => (w.u8(7), w.seq(v, |w, s| w.str(s))).1,
            Answer::Package(p) => (w.u8(8), w.opt(p.as_deref(), package)).1,
            Answer::Done(d) => {
                w.u8(9);
                w.opt(d.as_ref().err().map(String::as_str), Writer::str);
            }
            Answer::OptBytes(v) => (w.u8(10), w.opt(v.as_deref(), Writer::bytes)).1,
            Answer::Entries(v) => (w.u8(11), w.opt(v.as_deref(), |w, v| w.seq(v, entry))).1,
            Answer::Entry(v) => (w.u8(12), w.opt(v.as_ref(), entry)).1,
            Answer::Notifications(v) => (w.u8(13), w.seq(v, notification)).1,
        }
        w.0
    }

    /// The answer `bytes` are, all of them.
    pub fn decode(bytes: &[u8]) -> Option<Answer> {
        let mut r = Reader(bytes);
        let a = match r.u8()? {
            0 => Answer::Unit,
            1 => Answer::Bool(r.bool()?),
            2 => Answer::U32(r.u32()?),
            3 => Answer::OptU32(r.opt(Reader::u32)?),
            4 => Answer::I64(r.u64()? as i64),
            5 => Answer::OptU64(r.opt(Reader::u64)?),
            6 => Answer::OptStr(r.opt(Reader::str)?),
            7 => Answer::Strs(r.seq(4, Reader::str)?),
            8 => Answer::Package(r.opt(|r| read_package(r).map(Box::new))?),
            9 => Answer::Done(match r.opt(Reader::str)? {
                Some(e) => Err(e),
                None => Ok(()),
            }),
            10 => Answer::OptBytes(r.opt(Reader::bytes)?),
            // (21 bytes an entry at least)
            11 => Answer::Entries(r.opt(|r| r.seq(21, read_entry))?),
            12 => Answer::Entry(r.opt(read_entry)?),
            // (20 bytes a notification at least)
            13 => Answer::Notifications(r.seq(20, read_notification)?),
            _ => return None,
        };
        r.done().then_some(a)
    }
}

fn response(w: &mut Writer, q: &Response) {
    w.u16(q.status);
    w.str(&q.url);
    w.seq(&q.headers, |w, (k, v)| {
        w.str(k);
        w.str(v);
    });
    w.bytes(&q.body);
}

fn read_response(r: &mut Reader<'_>) -> Option<Response> {
    Some(Response {
        status: r.u16()?,
        url: r.str()?,
        headers: r.seq(8, |r| Some((r.str()?, r.str()?)))?,
        body: r.bytes()?,
    })
}

impl Event {
    fn write(&self, w: &mut Writer) {
        match self {
            Event::Message(what, arg, text, at) => {
                w.u8(0);
                w.u32(*what as u32);
                w.u32(*arg as u32);
                w.opt(text.as_deref(), Writer::str);
                w.u64(*at);
            }
            Event::Http(id, outcome) => {
                w.u8(1);
                w.u32(*id);
                match outcome {
                    Ok(q) => (w.u8(0), response(w, q)).1,
                    Err(e) => (w.u8(1), w.str(e)).1,
                }
            }
            Event::Window(shown, top) => (w.u8(2), w.bool(*shown), w.u32(*top)).2,
            Event::Shared(what, arg, text, at, handle, len, writable) => {
                w.u8(3);
                w.u32(*what as u32);
                w.u32(*arg as u32);
                w.opt(text.as_deref(), Writer::str);
                w.u64(*at);
                w.u32(*handle);
                w.u32(*len);
                w.bool(*writable);
            }
            Event::Binder(e) => (w.u8(4), e.write(w)).1,
        }
    }

    fn read(r: &mut Reader<'_>) -> Option<Event> {
        Some(match r.u8()? {
            0 => Event::Message(r.u32()? as i32, r.u32()? as i32, r.opt(Reader::str)?, r.u64()?),
            1 => {
                let id = r.u32()?;
                Event::Http(
                    id,
                    match r.u8()? {
                        0 => Ok(read_response(r)?),
                        1 => Err(r.str()?),
                        _ => return None,
                    },
                )
            }
            2 => Event::Window(r.bool()?, r.u32()?),
            3 => Event::Shared(
                r.u32()? as i32,
                r.u32()? as i32,
                r.opt(Reader::str)?,
                r.u64()?,
                r.u32()?,
                r.u32()?,
                r.bool()?,
            ),
            4 => Event::Binder(crate::binder::Event::read(r)?),
            _ => return None,
        })
    }

    /// `events`' bytes, in their order.
    pub fn encode_all(events: &[Event]) -> Vec<u8> {
        let mut w = Writer::default();
        w.seq(events, |w, e| e.write(w));
        w.0
    }

    /// The events `bytes` are, all of them.
    pub fn decode_all(bytes: &[u8]) -> Option<Vec<Event>> {
        let mut r = Reader(bytes);
        // (6 bytes an event at least)
        let v = r.seq(6, Event::read)?;
        r.done().then_some(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;
    use alloc::vec;

    fn s(t: &str) -> String {
        t.to_string()
    }

    fn calls() -> Vec<Call> {
        vec![
            Call::Start(s("com.a")),
            Call::Front(7),
            Call::Home,
            Call::Recents,
            Call::ToBack,
            Call::Setting(s("screen.timeout")),
            Call::Info(s("wifi.ssid")),
            Call::SetSetting(s("k"), s("välue")),
            Call::Packages,
            Call::Package(s("com.b")),
            Call::Uninstall(s("com.c")),
            Call::StopPackage(s("com.d")),
            Call::SetPermission(s("com.e"), 1 << 3, true),
            Call::WallOffset,
            Call::Clipboard,
            Call::SetClipboard(s("")),
            Call::SoundLoad(vec![1, 0xFFFF_FFFF, 3]),
            Call::SoundUnload(4),
            Call::SendShared(9, 1, -1, None, 2, true),
            Call::SoundPlay(5, 0.5, true),
            Call::SoundStop(6),
            Call::SoundPlaying(7),
            Call::HttpStart(
                8,
                Request {
                    method: s("POST"),
                    url: s("https://example.com/x"),
                    headers: vec![(s("A"), s("b"))],
                    body: vec![0, 1, 2],
                    timeout_ms: 1000,
                },
            ),
            Call::HttpCancel(9),
            Call::HasVibrator,
            Call::Vibrate(30),
            Call::Send(3, -1, 2, Some(s("hi"))),
            Call::Send(3, 0, 0, None),
            Call::FileRead(s("com.a"), s("f.txt")),
            Call::FileWrite(s("com.a"), s("f.txt"), vec![9; 300]),
            Call::FileDelete(s("com.a"), s("f.txt")),
            Call::FileList(s("com.a")),
            Call::FileSize(s("com.a"), s("f.txt")),
            Call::FileReadAt(s("com.a"), s("f.db"), 1 << 33, 4096),
            Call::FileWriteAt(s("com.a"), s("f.db"), 8192, vec![7; 4096]),
            Call::FileSetLen(s("com.a"), s("f.db"), 12288),
            Call::FileSync(s("com.a"), s("f.db-journal")),
            Call::StorageList(s(""), s("Download")),
            Call::StorageEntry(s("com.a"), s("a/b.txt")),
            Call::StorageRead(s(""), s("Music/ş.wav"), 1 << 33, 4096),
            Call::StorageWrite(s(""), s("x"), 9, vec![1; 70]),
            Call::StorageSetLen(s("com.a"), s("f"), 3),
            Call::StorageSync(s(""), s("x")),
            Call::StorageMakeDir(s(""), s("New folder")),
            Call::StorageRemove(s("com.b"), s("old")),
            Call::StorageRename(s(""), s("a"), s("com.a"), s("b")),
            Call::StorageApps,
            Call::Log(s("a line")),
            Call::Ended(s("uncaught X"), 12345),
            Call::Libraries(vec![(s("libplasma.so"), 0x3800_0000, 0x3801_0000), (s("libc.so"), 1, 2)]),
            Call::Threads(3, 1),
            Call::Notify(-4, s("Download"), s("ğ done")),
            Call::CancelNotification(Some(7)),
            Call::CancelNotification(None),
            Call::Notifications,
            Call::OpenNotification(s("com.a"), 1),
            Call::DismissNotification(s("com.b"), -1),
            Call::ExpandBar(240),
            Call::Power(true),
            Call::Power(false),
        ]
    }

    fn answers() -> Vec<Answer> {
        vec![
            Answer::Unit,
            Answer::Bool(true),
            Answer::U32(42),
            Answer::OptU32(None),
            Answer::OptU32(Some(1)),
            Answer::I64(-5),
            Answer::OptU64(Some(u64::MAX)),
            Answer::OptStr(Some(s("x"))),
            Answer::Strs(vec![s("a"), s("")]),
            Answer::Package(Some(Box::new(PackageInfo {
                id: s("com.a"),
                label: s("A"),
                version: 3,
                app: true,
                window: 1,
                permissions: 6,
                reasons: vec![s("to save"), s("ğ")],
                granted: 2,
                asked: 6,
                requires: vec![(s("ferrite.framework"), 1)],
                system: true,
                installed: false,
                size: 1234,
                pids: vec![2, 5],
            }))),
            Answer::Package(None),
            Answer::Done(Ok(())),
            Answer::Done(Err(s("no"))),
            Answer::OptBytes(Some(vec![1, 2])),
            Answer::Entries(None),
            Answer::Entries(Some(vec![
                FileEntry { name: s("Download"), dir: true, size: 0, modified: 1_700_000_000 },
                FileEntry { name: s("a.txt"), dir: false, size: 1 << 40, modified: 0 },
            ])),
            Answer::Entry(Some(FileEntry::default())),
            Answer::Entry(None),
            Answer::Notifications(vec![]),
            Answer::Notifications(vec![Notification {
                app: s("com.a"),
                id: -2,
                title: s("A title"),
                text: s(""),
                when: 849_001_260,
            }]),
        ]
    }

    #[test]
    fn round_trips() {
        for c in calls() {
            assert_eq!(Call::decode(&c.encode()), Some(c));
        }
        for a in answers() {
            assert_eq!(Answer::decode(&a.encode()), Some(a));
        }
    }

    #[test]
    fn short_or_long_refused() {
        for c in calls() {
            let b = c.encode();
            for n in 0..b.len() {
                assert_eq!(Call::decode(&b[..n]), None, "{c:?} cut at {n}");
            }
            let mut longer = b.clone();
            longer.push(0);
            assert_eq!(Call::decode(&longer), None);
        }
        for a in answers() {
            let b = a.encode();
            for n in 0..b.len() {
                assert_eq!(Answer::decode(&b[..n]), None);
            }
        }
    }

    fn events() -> Vec<Event> {
        vec![
            Event::Message(-1, 65, None, 12_345_678),
            Event::Message(3, 4, Some(s("hé")), 0),
            Event::Window(true, 24),
            Event::Shared(5, -2, Some(s("x")), 99, 3, 4096, false),
            Event::Http(7, Err(s("Couldn't find host"))),
            Event::Http(
                8,
                Ok(Response {
                    status: 200,
                    url: s("https://a/b"),
                    headers: vec![(s("Content-Type"), s("text/plain"))],
                    body: vec![1, 2, 3],
                }),
            ),
        ]
    }

    #[test]
    fn boot_round_trips() {
        let b = Boot {
            pid: 4,
            app: s("com.a"),
            screen: (1280, 752),
            density: 1,
            modules: vec![vec![1, 2, 3], vec![]],
            image: Some(vec![9; 10]),
            stamp: s("2026.12.03.9"),
            granted: 5,
        };
        let e = b.encode();
        assert_eq!(Boot::decode(&e), Some(b));
        for n in 0..e.len() {
            assert_eq!(Boot::decode(&e[..n]), None);
        }
    }

    #[test]
    fn events_round_trip_and_cuts_are_refused() {
        let b = Event::encode_all(&events());
        assert_eq!(Event::decode_all(&b), Some(events()));
        for n in 0..b.len() {
            assert_eq!(Event::decode_all(&b[..n]), None);
        }
        assert_eq!(Event::decode_all(&Event::encode_all(&[])), Some(vec![]));
        // a count of 2^32 - 1 in 5 bytes
        assert_eq!(Event::decode_all(&[0xFF, 0xFF, 0xFF, 0xFF, 0]), None);
    }

    #[test]
    fn hostile_bytes() {
        // a count of 2^32 - 1 strings in a few bytes: refused, nothing allocated for it
        assert_eq!(Answer::decode(&[7, 0xFF, 0xFF, 0xFF, 0xFF, 0]), None);
        // not UTF-8
        assert_eq!(Call::decode(&[0, 1, 0, 0, 0, 0xFF]), None);
        // a bool that is neither
        assert_eq!(Answer::decode(&[1, 2]), None);
        assert_eq!(Call::decode(&[99]), None);
        assert_eq!(Call::decode(&[]), None);
    }
}
