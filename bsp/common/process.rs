//! The apps' processes as the cores run them, both boards'
//! (docs/plan.md, phase 4): each its own VM in a task ([`process_task`]) of
//! the embassy executor of the core it was placed on (`procs::CORES`, the
//! one with the fewest), which runs a slice of instructions then yields to
//! that core's others, with `Debug.Print` / `Debug.Log` on the console and
//! in the log ring (`out`; lines tagged `[pid]` while several run), and
//! messages from outside handed to its looper (`procs::send`).
//!
//! The board gives `crate::SYSTEM` (`Ferrite.System`), `display::window_size`,
//! `audio::stop_owner` and `standby::park_task`.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::pin::Pin;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use core::task::Poll;

use embassy_executor::Spawner;
use embassy_time::{Instant, Timer};
use ferrite_abi::msg::Event;
use ferrite_vm::{Fault, FaultAt, Heap, Host, Limits, Slice, Vm};

use crate::hal::{Mct, SpinLock, cpu, cpufreq, soc};
use crate::out::say;
use crate::{apps, audio, display, procs, standby, storage};

pub const COUNTS_PER_US: u64 = soc::MCT_CLOCK_HZ as u64 / 1_000_000;

/// A running app: its own VM (program, heap, frames).
struct Proc {
    pid: u32,
    app: String,
    vm: Vm,
    /// MCT counts spent in its slices
    busy: u64,
    /// its frames as words ([`ferrite_gfx::wire`]): the process's side (to be in user mode), the
    /// kernel's (what it has of the process's lists and images)
    encoder: ferrite_gfx::wire::Encoder,
    decoder: ferrite_gfx::wire::Decoder,
}

/// The clipboard (`Ferrite.Clipboard`): every app's, any core's.
pub static CLIPBOARD: SpinLock<String> = SpinLock::new(String::new());

/// The notifications shown (`Ferrite.Notifications`): every app's, any core's; kept while the
/// board runs (not across a restart, as Android's).
static NOTES: SpinLock<ferrite_vm::notify::Notifications> = SpinLock::new(ferrite_vm::notify::Notifications::new());

/// Every process told the notifications changed (the status bar lists them again).
fn notes_changed() {
    let n = NOTES.lock().len();
    procs::broadcast(procs::NOTIFICATIONS_CHANGED, n as i32, None);
}

/// Process `pid`'s app posts notification `id`: whether it shows.
pub fn notify(pid: u32, id: i32, title: &str, text: &str) -> bool {
    let Some(app) = procs::list().into_iter().find(|p| p.pid == pid).map(|p| p.app) else {
        return false;
    };
    let when = (crate::clock::now_us() / 1_000_000).clamp(0, u32::MAX as i64) as u32;
    let n = ferrite_vm::Notification { app, id, title: title.into(), text: text.into(), when };
    let shown = NOTES.lock().post(n);
    if shown {
        notes_changed();
    }
    shown
}

/// App `app`'s notification `id` (None: all of its) gone (its own cancel; the app stopped or
/// removed).
pub fn cancel_notes(app: &str, id: Option<i32>) {
    let gone = NOTES.lock().cancel(app, id);
    if gone {
        notes_changed();
    }
}

/// Process `pid`'s app's notification `id` (None: all of its) gone.
pub fn cancel_notification(pid: u32, id: Option<i32>) {
    if let Some(app) = procs::list().into_iter().find(|p| p.pid == pid).map(|p| p.app) {
        cancel_notes(&app, id);
    }
}

/// The notifications shown, newest first.
pub fn notifications() -> Vec<ferrite_vm::Notification> {
    NOTES.lock().list()
}

/// The user opened app `app`'s notification `id` (dismissed: `open` false): it goes; opened,
/// the app comes in front (started if it doesn't run) and is told. Whether it was there.
pub fn take_notification(app: &str, id: i32, open: bool) -> bool {
    let there = NOTES.lock().take(app, id).is_some();
    if !there {
        return false;
    }
    notes_changed();
    if open && let Some(pid) = ferrite_vm::System::start(&crate::SYSTEM, app) {
        let _ = procs::send(Some(pid), procs::Msg::new(procs::NOTIFICATION_OPENED, id, None));
    }
    true
}

/// The processes' sounds (`System::sound_load`): id → (pid, frames).
static SOUNDS: SpinLock<BTreeMap<u32, (u32, Arc<ferrite_audio::Pcm>)>> = SpinLock::new(BTreeMap::new());
static LAST_SOUND: AtomicU32 = AtomicU32::new(0);
/// The most frames of sounds a process may have loaded (32 MiB: some 3 minutes).
const SOUND_FRAMES_MAX: usize = 8 << 20;

/// Process `pid`'s sound kept: its id.
pub fn sound_load(pid: u32, pcm: ferrite_audio::Pcm) -> u32 {
    let mut sounds = SOUNDS.lock();
    // (the kernel's memory a process may hold in sounds: refused past it, id 0)
    let held: usize = sounds.values().filter(|v| v.0 == pid).map(|v| v.1.frames.len()).sum();
    if held + pcm.frames.len() > SOUND_FRAMES_MAX {
        say!("[{pid}] a sound refused: its sounds past {} MiB", (SOUND_FRAMES_MAX * 4) >> 20);
        return 0;
    }
    let id = LAST_SOUND.fetch_add(1, Ordering::Relaxed) + 1;
    sounds.insert(id, (pid, Arc::new(pcm)));
    id
}

/// Process `pid`'s sound `id` forgotten.
pub fn sound_unload(pid: u32, id: u32) {
    let mut s = SOUNDS.lock();
    if s.get(&id).is_some_and(|v| v.0 == pid) {
        s.remove(&id);
    }
}

/// Process `pid` has ended: its sounds stop and are forgotten.
pub fn forget_sounds(pid: u32) {
    audio::stop_owner(pid);
    SOUNDS.lock().retain(|_, v| v.0 != pid);
}

/// Process `pid`'s sound `id`, if it is one of its.
pub fn sound(pid: u32, id: u32) -> Option<Arc<ferrite_audio::Pcm>> {
    SOUNDS.lock().get(&id).filter(|v| v.0 == pid).map(|v| v.1.clone())
}

/// The process whose VM each core runs now: who a call through [`CLIENT`] is from (as the
/// kernel will know who made an `svc`).
static CALLER: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];

fn set_caller(pid: u32) {
    CALLER[cpu::id()].store(pid, Ordering::Relaxed);
}

/// What the processes ask of the system, in bytes ([`ferrite_vm::sys`]): served at once, for
/// the process this core runs.
static CLIENT: ferrite_vm::sys::Client = ferrite_vm::sys::Client(call);

fn call(bytes: &[u8]) -> Vec<u8> {
    let pid = CALLER[cpu::id()].load(Ordering::Relaxed);
    let (app, permissions) = procs::grants(pid).unwrap_or_default();
    ferrite_vm::sys::serve_permitted(&crate::SYSTEM, Some(&FILES), pid, &app, permissions, bytes)
}

/// The packages run at boot besides the app: the status bar, the launcher.
pub const STATUS_BAR: &str = "ferrite.statusbar";
pub const LAUNCHER: &str = "ferrite.launcher";

/// Processes whose task runs (for the `[pid]` tags).
pub(crate) static RUNNING: AtomicUsize = AtomicUsize::new(0);

/// The runs for this core (`procs::RUNS`): a process loaded here and its
/// task spawned on this core's executor.
#[embassy_executor::task(pool_size = 2)]
pub async fn control_task(spawner: Spawner, core: usize) {
    const _: () = assert!(procs::CORES.len() == 2);
    let at = procs::CORES.iter().position(|&c| c == core).unwrap();
    spawner.spawn(standby::park_task(core).unwrap());
    // (where a process of the other core runs its threads here: `userland::helper`)
    #[cfg(feature = "user")]
    crate::userland::set_spawner(at, spawner.make_send());
    let mct = Mct::new();
    loop {
        let procs::Run { pid, app, program } = procs::RUNS[at].receive().await;
        if program {
            #[cfg(feature = "user")]
            let r = crate::userland::spawn(spawner, pid, &app, at);
            #[cfg(not(feature = "user"))]
            let r: Result<(), String> = Err(String::from("no user mode on this board"));
            if let Err(e) = r {
                say!("[{pid}] {e}");
                procs::ended(pid, 0, e);
            }
            continue;
        }
        // an app in user mode, run by the runtime (`process.isolated`; always one with native
        // libraries)
        #[cfg(feature = "user")]
        if crate::settings::ISOLATED.load(Ordering::Relaxed) || crate::apps::has_natives(&app) {
            if let Err(e) = crate::userland::spawn_vm(spawner, pid, &app, at) {
                say!("[{pid}] {e}");
                procs::ended(pid, 0, e);
            }
            continue;
        }
        let r = spawn(pid, &app, mct)
            .and_then(|p| process_task(p, mct, at).map_err(|_| String::from("too many processes")));
        match r {
            Ok(token) => {
                RUNNING.fetch_add(1, Ordering::Relaxed);
                spawner.spawn(token);
            }
            Err(e) => {
                say!("[{pid}] {e}");
                procs::ended(pid, 0, e);
            }
        }
    }
}

/// A process: a slice of instructions, then the others' turn (`yield_now`
/// puts it in the executor's next batch), or asleep till the looper's next
/// message is due or one comes from outside; until it is done, faults or is
/// killed. It runs its slice in chunks: between them it takes its mail and
/// gives up the rest of the slice if a process of this core has woken.
#[embassy_executor::task(pool_size = 16)]
async fn process_task(mut p: Proc, mct: Mct, at: usize) {
    const _: () = assert!(procs::MAX == 16);
    let (mut used, mut seen, mut decoded) = (0, u32::MAX, 0);
    let (mut idle, mut gc_ticks) = (0, 0);
    // the MCT's count (embassy's `Instant` is it in µs)
    let mut t = mct.count();
    let result = loop {
        // (no await from here to the next turn: no other process runs on this core meanwhile)
        set_caller(p.pid);
        p.vm.now = t / COUNTS_PER_US;
        // frozen while the recent apps show: until it goes on (or is killed)
        if procs::frozen(p.pid) {
            if procs::progress(p.pid, p.vm.steps, p.busy / COUNTS_PER_US) {
                break String::from("killed");
            }
            procs::wait(p.pid, Some(u64::MAX));
            wake(p.pid, u64::MAX).await;
            procs::wait(p.pid, None);
            used = 0;
            t = mct.count();
            continue;
        }
        // its mail as bytes (what the process will take by a call): its window's state first
        let mail = procs::take(p.pid, &mut seen);
        let events: Vec<Event> = (mail.state.map(|(shown, top)| Event::Window(shown, top)).into_iter())
            .chain(mail.msgs.into_iter().map(|m| match (m.http, m.binder) {
                (_, Some(e)) => Event::Binder(e),
                (Some((id, outcome)), None) => Event::Http(id, outcome),
                (None, None) => Event::Message(m.what, m.arg, m.text, m.at),
            }))
            .collect();
        if !events.is_empty() {
            for e in Event::decode_all(&Event::encode_all(&events)).unwrap_or_default() {
                match e {
                    Event::Window(shown, top) => {
                        // its window on the screen or not, and what covers its top
                        p.vm.hold_frames(!shown);
                        if p.vm.insets[1] != top {
                            p.vm.insets[1] = top;
                            p.vm.deliver(INSETS, top as i32, None);
                        }
                    }
                    Event::Http(id, outcome) => {
                        p.vm.http_done(id, outcome);
                    }
                    Event::Message(what, arg, text, at) => {
                        p.vm.deliver_at(what, arg, text.as_deref(), at);
                    }
                    // (never made here: a region is a process's in user mode)
                    Event::Shared(..) => {}
                    Event::Binder(e) => p.vm.binder_event(e),
                }
            }
        }
        // the frame clock: the display's
        p.vm.vsync = procs::VSYNC_US.load(Ordering::Acquire);
        p.vm.frame_us = u64::from(procs::FRAME_US.load(Ordering::Relaxed));
        let r =
            p.vm.resume(&mut Console, procs::CHUNK);
        if let Some(frame) = p.vm.take_frame() {
            match p.decoder.decode(&p.encoder.encode(&frame)) {
                Ok(frame) => procs::show(p.pid, frame),
                Err(e) => break alloc::format!("its frame refused: {e:?}"),
            }
        }
        // (its time: its mail, its instructions, its frame, as a process in user mode counts)
        let end = mct.count();
        p.busy += end - t;
        t = end;
        if p.vm.idle_collections != idle {
            idle = p.vm.idle_collections;
            let mhz = (cpufreq::arm_hz() / 1_000_000).max(1) as u64;
            let st = p.vm.heap.stats();
            say!(
                "[{}] collected while idle in {} us ({} objects live, arena {} words)",
                p.pid,
                (p.vm.gc_ticks - gc_ticks) / mhz,
                st.live_objects,
                st.arena_words
            );
        }
        gc_ticks = p.vm.gc_ticks;
        if p.vm.decoded != decoded {
            decoded = p.vm.decoded;
            let mhz = (cpufreq::arm_hz() / 1_000_000).max(1) as u64;
            let (w, h, ticks) = p.vm.last_decode;
            say!(
                "[{}] image {w}x{h} decoded in {} us ({decoded} images, {} us in all)",
                p.pid,
                ticks / mhz,
                p.vm.decode_ticks / mhz
            );
        }
        let wait = match r {
            Ok(Slice::Yield) => None,
            Ok(Slice::Wait(t)) => Some(t),
            Ok(Slice::Done) => break String::from("ok"),
            Err(f) => break fault_text(&p.vm, f),
        };
        if wait.is_none() {
            used += procs::CHUNK;
            if used < procs::SLICE && !procs::woken(at, t / COUNTS_PER_US) {
                continue;
            }
        }
        used = 0;
        if procs::progress(p.pid, p.vm.steps, p.busy / COUNTS_PER_US) {
            break String::from("killed");
        }
        match wait {
            Some(t) => {
                procs::wait(p.pid, Some(t));
                wake(p.pid, t).await;
                procs::wait(p.pid, None);
            }
            None => {
                yield_now().await;
                // a woken one may be in the same batch, after this one (a
                // batch runs newest first): let it run before going on
                for _ in 0..4 {
                    if !procs::woken(at, Instant::now().as_micros()) {
                        break;
                    }
                    yield_now().await;
                }
            }
        }
        t = mct.count();
    };
    RUNNING.fetch_sub(1, Ordering::Relaxed);
    forget_sounds(p.pid);
    report(&p, &result);
}

/// `Ferrite.Input.Insets`: a window's insets changed.
const INSETS: i32 = -6;

/// Until `t` (µs; MAX: no time), a message for process `pid` or its kill.
pub(crate) async fn wake(pid: u32, t: u64) {
    let mut timer = (t != u64::MAX).then(|| Timer::at(Instant::from_micros(t)));
    core::future::poll_fn(|cx| {
        if procs::poll_wake(pid, cx.waker()) {
            return Poll::Ready(());
        }
        match timer.as_mut() {
            Some(tm) => Pin::new(tm).poll(cx),
            None => Poll::Pending,
        }
    })
    .await
}

/// `Process.Send` to another process (`System::send`).
pub fn send_message(pid: u32, what: i32, arg: i32, text: Option<&str>) -> bool {
    let text = text.map(String::from);
    procs::send(Some(pid), procs::Msg::new(what, arg, text)).is_ok()
}

/// `Ferrite.Files` on the board: `storage::DATA/<app id>/` on USERDATA
/// (none without it). A call holds the file system's lock on the app's
/// core for its length (a write commits: some ms).
pub(crate) struct BoardFiles;

impl BoardFiles {
    fn dir(app: &str) -> String {
        alloc::format!("{}/{app}", storage::DATA)
    }

    /// Storage volume `vol`'s folder (from the top, without `/`): the shared one's, an app's.
    fn top(vol: &str) -> String {
        if vol.is_empty() { String::from(storage::SHARED) } else { Self::dir(vol).to_ascii_lowercase() }
    }

    /// Path `rel` of volume `vol` from `/` (its case kept: the volume's own lower case).
    fn at(vol: &str, rel: &str) -> String {
        if rel.is_empty() { alloc::format!("/{}", Self::top(vol)) } else { alloc::format!("/{}/{rel}", Self::top(vol)) }
    }

    /// The volume's folder made when `rel` would be made at its top.
    fn ready(vol: &str, rel: &str) -> bool {
        rel.contains('/') || storage::make_dirs(&Self::top(vol)).wait()
    }
}

/// (seconds since 1970)
fn file_entry(name: String, dir: bool, size: u64, mtime: u32) -> ferrite_vm::FileEntry {
    ferrite_vm::FileEntry { name, dir, size, modified: u64::from(mtime) }
}

impl ferrite_vm::Files for BoardFiles {
    fn read(&self, app: &str, name: &str) -> Option<alloc::vec::Vec<u8>> {
        storage::read(&Self::dir(app), name, ferrite_vm::FILE_MAX).wait()
    }

    fn write(&self, app: &str, name: &str, data: &[u8]) -> bool {
        storage::write(&Self::dir(app), name, data).wait().is_ok()
    }

    fn delete(&self, app: &str, name: &str) -> bool {
        storage::remove(&Self::dir(app), name).wait().unwrap_or(false)
    }

    fn size(&self, app: &str, name: &str) -> Option<u64> {
        storage::size(&Self::dir(app), name).wait()
    }

    fn read_at(&self, app: &str, name: &str, offset: u64, len: usize) -> Option<alloc::vec::Vec<u8>> {
        storage::read_at(&Self::dir(app), name, offset, len.min(ferrite_vm::FILE_MAX)).wait()
    }

    fn write_at(&self, app: &str, name: &str, offset: u64, data: &[u8]) -> bool {
        storage::write_at(&Self::dir(app), name, offset, data).wait().is_ok()
    }

    fn set_len(&self, app: &str, name: &str, len: u64) -> bool {
        storage::set_len(&Self::dir(app), name, len).wait().is_ok()
    }

    fn sync(&self, _app: &str, _name: &str) -> bool {
        storage::sync().wait().is_ok()
    }

    fn entries(&self, vol: &str, rel: &str) -> Option<alloc::vec::Vec<ferrite_vm::FileEntry>> {
        match storage::entries_path(&Self::at(vol, rel)).wait() {
            Some(v) => Some(v.into_iter().map(|(n, d, s, t)| file_entry(n, d, s, t)).collect()),
            // a volume's top, before anything is in it
            None if rel.is_empty() => Some(alloc::vec::Vec::new()),
            None => None,
        }
    }

    fn entry(&self, vol: &str, rel: &str) -> Option<ferrite_vm::FileEntry> {
        let name = String::from(rel.rsplit('/').next().unwrap_or(""));
        match storage::stat_path(&Self::at(vol, rel)).wait() {
            Some((d, s, t)) => Some(file_entry(name, d, s, t)),
            None if rel.is_empty() => Some(file_entry(name, true, 0, 0)),
            None => None,
        }
    }

    fn read_in(&self, vol: &str, rel: &str, offset: u64, len: usize) -> Option<alloc::vec::Vec<u8>> {
        storage::read_path(&Self::at(vol, rel), offset, len.min(ferrite_vm::FILE_MAX)).wait()
    }

    fn write_in(&self, vol: &str, rel: &str, offset: u64, data: &[u8]) -> bool {
        Self::ready(vol, rel) && storage::write_path(&Self::at(vol, rel), offset, data).wait()
    }

    fn set_len_in(&self, vol: &str, rel: &str, len: u64) -> bool {
        Self::ready(vol, rel) && storage::set_len_path(&Self::at(vol, rel), len).wait()
    }

    fn sync_in(&self, _vol: &str, _rel: &str) -> bool {
        storage::sync().wait().is_ok()
    }

    fn make_dir(&self, vol: &str, rel: &str) -> bool {
        Self::ready(vol, rel) && storage::mkdir_path(&Self::at(vol, rel)).wait()
    }

    fn remove(&self, vol: &str, rel: &str) -> bool {
        storage::remove_path(&Self::at(vol, rel)).wait()
    }

    fn rename(&self, vol: &str, rel: &str, to_vol: &str, to: &str) -> bool {
        Self::ready(to_vol, to) && storage::rename_path(&Self::at(vol, rel), &Self::at(to_vol, to)).wait()
    }

    fn apps(&self) -> alloc::vec::Vec<String> {
        let mut ids = storage::folders(storage::DATA).wait();
        ids.sort();
        ids
    }

    fn list(&self, app: &str) -> alloc::vec::Vec<String> {
        let files = storage::list(&Self::dir(app)).wait().unwrap_or_default();
        // (a write cut short leaves `NAME.new`)
        files
            .into_iter()
            .map(|f| f.0)
            .filter(|n| !n.ends_with(".new"))
            .collect()
    }
}

pub(crate) static FILES: BoardFiles = BoardFiles;

/// Whether `call` is one of the files' (a job of the storage's: [`file_op`]), or asks of the
/// packages what isn't known yet (`apps::known`: their files read there too).
pub(crate) fn is_file(call: &ferrite_abi::msg::Call) -> bool {
    use ferrite_abi::msg::Call as C;
    matches!(
        call,
        C::FileRead(..)
            | C::FileWrite(..)
            | C::FileDelete(..)
            | C::FileList(..)
            | C::FileSize(..)
            | C::FileReadAt(..)
            | C::FileWriteAt(..)
            | C::FileSetLen(..)
            | C::FileSync(..)
            | C::StorageList(..)
            | C::StorageEntry(..)
            | C::StorageRead(..)
            | C::StorageWrite(..)
            | C::StorageSetLen(..)
            | C::StorageSync(..)
            | C::StorageMakeDir(..)
            | C::StorageRemove(..)
            | C::StorageRename(..)
            | C::StorageApps
    ) || (matches!(call, C::Packages | C::Package(_)) && !crate::apps::known(call))
        || matches!(call, C::Info(k) if k.starts_with("storage."))
}

/// A process's file call (permitted: `sys::permit`) as a job of the storage's, its answer's
/// bytes; process `pid` poked when it is done (its thread parked on it: `userland`'s
/// `State::File`). What `serve_call` does with [`BoardFiles`], awaited.
pub(crate) fn file_op(pid: u32, call: ferrite_abi::msg::Call) -> storage::Op<Vec<u8>> {
    storage::op_for(Some(pid), move |fs| storage::work(async move { serve_file(fs, call).await.encode() }))
}

async fn ready_in(fs: &mut storage::Slot, vol: &str, rel: &str) -> bool {
    rel.contains('/') || storage::make_dirs_in(fs, &BoardFiles::top(vol)).await
}

async fn serve_file(fs: &mut storage::Slot, call: ferrite_abi::msg::Call) -> ferrite_abi::msg::Answer {
    use ferrite_abi::msg::{Answer as A, Call as C};
    use ferrite_vm::FILE_MAX;
    let dir = BoardFiles::dir;
    let at = BoardFiles::at;
    match call {
        // (what isn't known yet of the packages: read here, not on the asking core)
        C::Packages => A::Strs(crate::apps::ids_in(fs).await),
        C::Package(id) => A::Package(crate::apps::info_in(fs, &id).await.map(alloc::boxed::Box::new)),
        C::Info(key) => A::OptStr(storage::info_in(fs, &key).await),
        C::FileRead(app, name) => A::OptBytes(storage::read_in(fs, storage::path(&dir(&app), &name), FILE_MAX).await),
        C::FileWrite(app, name, data) => A::Bool(storage::write_in(fs, &dir(&app), &name, &data).await.is_ok()),
        C::FileDelete(app, name) => {
            A::Bool(storage::remove_in(fs, storage::path(&dir(&app), &name)).await.unwrap_or(false))
        }
        C::FileList(app) => {
            let at = alloc::format!("/{}", dir(&app)).to_ascii_lowercase();
            let files = storage::list_in(fs, at).await.unwrap_or_default();
            // (a write cut short leaves `NAME.new`)
            A::Strs(files.into_iter().map(|f| f.0).filter(|n| !n.ends_with(".new")).collect())
        }
        C::FileSize(app, name) => A::OptU64(storage::size_in(fs, storage::path(&dir(&app), &name)).await),
        C::FileReadAt(app, name, offset, len) => A::OptBytes(
            storage::read_path_in(fs, storage::path(&dir(&app), &name), offset, (len as usize).min(FILE_MAX)).await,
        ),
        C::FileWriteAt(app, name, offset, data) => {
            A::Bool(storage::write_at_in(fs, &dir(&app), &name, offset, &data).await.is_ok())
        }
        C::FileSetLen(app, name, len) => A::Bool(storage::set_len_in(fs, &dir(&app), &name, len).await.is_ok()),
        C::FileSync(..) | C::StorageSync(..) => A::Bool(storage::sync_in(fs).await.is_ok()),
        C::StorageList(vol, rel) => A::Entries(match storage::entries_path_in(fs, at(&vol, &rel)).await {
            Some(v) => Some(v.into_iter().map(|(n, d, s, t)| file_entry(n, d, s, t)).collect()),
            // a volume's top, before anything is in it
            None if rel.is_empty() => Some(Vec::new()),
            None => None,
        }),
        C::StorageEntry(vol, rel) => {
            let name = String::from(rel.rsplit('/').next().unwrap_or(""));
            A::Entry(match storage::stat_path_in(fs, at(&vol, &rel)).await {
                Some((d, s, t)) => Some(file_entry(name, d, s, t)),
                None if rel.is_empty() => Some(file_entry(name, true, 0, 0)),
                None => None,
            })
        }
        C::StorageRead(vol, rel, offset, len) => {
            A::OptBytes(storage::read_path_in(fs, at(&vol, &rel), offset, (len as usize).min(FILE_MAX)).await)
        }
        C::StorageWrite(vol, rel, offset, data) => A::Bool(
            ready_in(fs, &vol, &rel).await && storage::write_path_in(fs, &at(&vol, &rel), offset, &data).await,
        ),
        C::StorageSetLen(vol, rel, len) => {
            A::Bool(ready_in(fs, &vol, &rel).await && storage::set_len_path_in(fs, &at(&vol, &rel), len).await)
        }
        C::StorageMakeDir(vol, rel) => {
            A::Bool(ready_in(fs, &vol, &rel).await && storage::mkdir_path_in(fs, &at(&vol, &rel)).await)
        }
        C::StorageRemove(vol, rel) => A::Bool(storage::remove_path_in(fs, &at(&vol, &rel)).await),
        C::StorageRename(vol, rel, to_vol, to) => A::Bool(
            ready_in(fs, &to_vol, &to).await && storage::rename_path_in(fs, &at(&vol, &rel), &at(&to_vol, &to)).await,
        ),
        C::StorageApps => {
            let mut ids = storage::folders_in(fs, alloc::format!("/{}", storage::DATA).to_ascii_lowercase()).await;
            ids.sort();
            A::Strs(ids)
        }
        _ => A::Unit,
    }
}

/// Wakes itself once: the task goes to the end of the run queue.
pub(crate) async fn yield_now() {
    let mut yielded = false;
    core::future::poll_fn(|cx| {
        if yielded {
            Poll::Ready(())
        } else {
            yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    })
    .await
}

/// Process `pid` of package `app`: loaded with what it requires, started.
fn spawn(pid: u32, app: &str, mct: Mct) -> Result<Proc, String> {
    let t = mct.count();
    let mut prog = apps::program(app)?;
    // (only what the user allowed it)
    prog.grant(apps::granted(app));
    let mut vm = Vm::new(prog, Limits::default());
    vm.clock = Some(cpu::read_cycle_counter);
    vm.clock_per_us = cpufreq::arm_hz() / 1_000_000;
    // (the MCT's, as `now`: embassy's `Instant` is it in µs)
    vm.time_us = Some(|| embassy_time::Instant::now().as_micros());
    vm.pid = pid;
    vm.system = Some(&CLIENT);
    vm.files = Some(&CLIENT);
    set_caller(pid);
    // its window: of its kind's size
    let kind = vm.prog().window;
    let (w, h) = display::window_size(kind);
    // (in units: the VM records in pixels)
    let d = display::DENSITY;
    (vm.screen, vm.density) = (((w / d) as u32, (h / d) as u32), d as u32);
    procs::set_kind(pid, kind);
    procs::set_permissions(pid, vm.prog().permissions);
    #[cfg(feature = "prof")]
    {
        vm.prof.clock = Some(cpu::read_cycle_counter);
    }
    vm.start().map_err(|f| fault_text(&vm, f))?;
    say!(
        "[{pid}] {app} loaded on CPU{} in {} us",
        cpu::id(),
        (mct.count() - t) / COUNTS_PER_US
    );
    Ok(Proc {
        pid,
        app: app.into(),
        vm,
        busy: 0,
        encoder: Default::default(),
        decoder: Default::default(),
    })
}

/// How the VM ended by `f`; an uncaught exception's stack trace logged.
fn fault_text(vm: &Vm, f: FaultAt) -> String {
    for line in vm.fault_trace(f).lines() {
        say!("[{}] {line}", vm.pid);
    }
    vm.fault_text(f)
}

/// Process `p` has ended with `result`: its numbers printed, the table told.
fn report(p: &Proc, result: &str) {
    let (vm, pid) = (&p.vm, p.pid);
    let us = (p.busy / COUNTS_PER_US).max(1);
    let st = vm.heap.stats();
    say!(
        "[{pid}] {} ended: {result} [{} steps in {} us = {} steps/us; {} objects live, {} collections]",
        p.app,
        vm.steps,
        us,
        vm.steps / us,
        st.live_objects,
        st.collections
    );
    say!(
        "[{pid}] [collections: {} Mcycles, {} cycles each; arena {} words]",
        vm.gc_ticks / 1_000_000,
        vm.gc_ticks / (st.collections.max(1) as u64),
        st.arena_words
    );
    #[cfg(feature = "prof")]
    print_profile(vm);
    procs::ended(pid, vm.steps, result.into());
    // stopped by a fault or an exception: the user is told (after its
    // window has gone: the app in front then gets it)
    if result != "ok" && result != "killed" {
        procs::notice(procs::stopped_notice(&p.app, result));
    }
}

/// The opcodes by time: count, share, cycles each.
#[cfg(feature = "prof")]
fn print_profile(vm: &Vm) {
    let top = vm.prof.top();
    let (n, t) = top
        .iter()
        .fold((0u64, 0u64), |(n, t), x| (n + x.1, t + x.2));
    say!("opcode          count      %    Mcycles      %  cycles each");
    for (o, c, cy) in top.into_iter().take(24) {
        let name = ferrite_format::op::info(o).map_or("?", |(_, n)| n);
        say!(
            "{name:<10} {c:>10} {:>5}% {:>10} {:>5}% {:>8}",
            c * 100 / n.max(1),
            cy / 1_000_000,
            cy * 100 / t.max(1),
            cy / c.max(1)
        );
    }
}

/// `Ferrite.Debug` (`apps::Board` resolves them): its lines to the system ([`log`]).
struct Console;

impl Console {
    fn line(&self, text: core::fmt::Arguments<'_>) {
        use ferrite_vm::System;
        CLIENT.log(0, &alloc::format!("{text}"));
    }
}

/// A line of process `pid`'s `Ferrite.Debug`: on the console and in the log ring, tagged `[pid]`
/// while several run.
pub fn log(pid: u32, text: &str) {
    if RUNNING.load(Ordering::Relaxed) > 1 {
        say!("[{pid}] {text}");
    } else {
        say!("{text}");
    }
}

impl ferrite_vm::Natives for Console {
    fn resolve(&mut self, class: &str, method: &str) -> Option<ferrite_vm::Native> {
        apps::Board.resolve(class, method)
    }
}

impl Host for Console {
    fn call(&mut self, id: u32, args: &[u32], heap: &mut Heap) -> Result<u32, Fault> {
        match id {
            apps::PRINT => self.line(format_args!("{}", args[0] as i32)),
            apps::LOG if args[0] == 0 => self.line(format_args!("")),
            apps::LOG => {
                let s = ferrite_vm::read_str(heap, args[0]).ok_or(Fault::BadAccess)?;
                self.line(format_args!("{s}"))
            }
            apps::MICROS => return Ok((Mct::new().count() / COUNTS_PER_US) as u32),
            _ => return Err(Fault::Native(id)),
        }
        Ok(0)
    }
}
