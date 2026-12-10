//! The ferrite VM: loads a module, runs `Program.Main()`.
//!
//! Register-based interpreter over `ferrite_format::op`. A frame is a window
//! of the register file; a call copies its arguments into the callee's first
//! registers. References are heap handles; the collector finds them through
//! each method's reference-register bitmap (precise GC).
#![cfg_attr(not(test), no_std)]
// `become` (threaded dispatch, `tc`): what ferrite-ui-xl runs on the board
#![feature(explicit_tail_calls)]
#![allow(incomplete_features)]
extern crate alloc;

pub mod heap;
pub mod hosted;
pub mod isolate;
mod binder;
pub mod aot;
pub mod memory;
pub mod notify;
mod generic;
mod image;
mod inline;
pub mod offload;
pub mod table;
mod intrinsics;
mod sql;
pub mod storage;
pub mod sys;
pub mod link;
mod tc;
pub mod threads;
pub mod types;

use alloc::string::String;
use alloc::vec::Vec;
use ferrite_format::module::{NONE, flags};
use ferrite_format::op;

pub use heap::Heap;
pub use link::{Base, Bases, Images, LoadError, Method, Native, Natives, Package, Program};
pub use table::Table;
pub use offload::Offload;

/// Class ids of the built-in heap objects (outside the program's classes).
pub mod builtin {
    /// an array of primitives: one word per element
    pub const ARRAY_PRIM: u32 = 0xFFFF_FF00;
    /// an array of references
    pub const ARRAY_REF: u32 = 0xFFFF_FF01;
    /// a string: slot 0 = byte length, slot 1 = length in chars (code
    /// points), then the UTF-8 bytes packed little-endian, four per word
    pub const STRING: u32 = 0xFFFF_FF02;
    /// words before a string's bytes
    pub const STRING_HEADER: usize = 2;
    /// a byte array: slot 0 = its length, then the bytes packed
    /// little-endian, four per word
    pub const ARRAY_BYTE: u32 = 0xFFFF_FF03;
}

/// The bytes of string `h` (None if it isn't a string).
pub fn str_bytes(heap: &Heap, h: u32) -> Option<Vec<u8>> {
    if heap.class_of(h)? != builtin::STRING {
        return None;
    }
    let w = heap.words(h)?;
    let body = w.get(builtin::STRING_HEADER..)?;
    let len = (*w.first()? as usize).min(body.len() * 4);
    let mut out = Vec::with_capacity(len);
    for word in body {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.truncate(len);
    Some(out)
}

/// String `h` as text (invalid UTF-8 replaced).
pub fn read_str(heap: &Heap, h: u32) -> Option<String> {
    str_bytes(heap, h).map(|b| String::from_utf8_lossy(&b).into_owned())
}

/// `step` alone asks `Vm::stop` when the instruction count has these bits
/// clear (the threaded loop at the end of each budget).
const STOP_CHECK: u64 = (1 << 20) - 1;

/// Char `v` (a code point; an invalid one is U+FFFD).
fn char_of(v: u32) -> char {
    char::from_u32(v).unwrap_or('\u{FFFD}')
}

/// `v`'s decimal text, at the end of `buf` (u32 division: no 64-bit
/// helper calls on the board).
fn int_text(v: i32, buf: &mut [u8; 11]) -> &[u8] {
    let mut n = v.unsigned_abs();
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    if v < 0 {
        i -= 1;
        buf[i] = b'-';
    }
    &buf[i..]
}

/// A number for [`format_number`].
#[derive(Clone, Copy)]
enum Number {
    Int(i32),
    Float(f32),
}

/// A number's text by a format (.NET's standard numeric formats, the
/// invariant culture): `G` as `ToString()`; `D`n at least n digits (ints);
/// `X`n / `x`n hex, at least n digits (ints, two's complement); `F`n n
/// decimals; `N`n the same with `,` between thousands; `P`n times 100,
/// n decimals and `%` (n: 0..=99, `F` / `N` / `P` 2 when absent). A half
/// rounds away from zero; a result of zero has no sign. None: not a
/// format.
fn format_number(n: Number, spec: &str) -> Option<String> {
    use core::fmt::Write;
    let mut cs = spec.chars();
    let kind = cs.next()?;
    let digits = cs.as_str();
    let prec = if digits.is_empty() {
        None
    } else if digits.len() <= 2 && digits.bytes().all(|b| b.is_ascii_digit()) {
        Some(digits.parse::<usize>().ok()?)
    } else {
        return None;
    };
    let mut out = String::new();
    // the value exactly (an f32 and an i32 both fit an f64)
    let x = match n {
        Number::Int(v) => v as f64,
        Number::Float(f) => {
            if f.is_nan() {
                return Some("NaN".into());
            }
            if f.is_infinite() {
                return Some(if f < 0.0 { "-Infinity" } else { "Infinity" }.into());
            }
            f as f64
        }
    };
    match (kind, n) {
        ('G' | 'g', Number::Int(v)) if prec.is_none() => {
            let _ = write!(out, "{v}");
        }
        ('G' | 'g', Number::Float(f)) if prec.is_none() => out = float_text(f),
        ('D' | 'd', Number::Int(v)) => {
            let p = prec.unwrap_or(1);
            if v < 0 {
                out.push('-');
            }
            let _ = write!(out, "{:0p$}", (v as i64).unsigned_abs());
        }
        ('X', Number::Int(v)) => {
            let _ = write!(out, "{:0p$X}", v as u32, p = prec.unwrap_or(1));
        }
        ('x', Number::Int(v)) => {
            let _ = write!(out, "{:0p$x}", v as u32, p = prec.unwrap_or(1));
        }
        ('F' | 'f', _) => out = fixed(x, prec.unwrap_or(2), false),
        ('N' | 'n', _) => out = fixed(x, prec.unwrap_or(2), true),
        ('P' | 'p', _) => {
            out = fixed(x * 100.0, prec.unwrap_or(2), false);
            out.push('%');
        }
        _ => return None,
    }
    Some(out)
}

/// `x` with `p` decimals (a half away from zero), `,` between thousands
/// when `group`; no sign when it is all zeros.
fn fixed(x: f64, p: usize, group: bool) -> String {
    use core::fmt::Write;
    let mut exact = String::new();
    // an f32's value has at most 149 decimals: these are exact
    let _ = write!(exact, "{:.150}", x.abs());
    let (int, frac) = exact.split_once('.').unwrap_or((&exact, ""));
    let mut digits: Vec<u8> = int.bytes().chain(frac.bytes().take(p)).collect();
    if frac.as_bytes().get(p).is_some_and(|&d| d >= b'5') {
        let mut k = digits.len();
        loop {
            if k == 0 {
                digits.insert(0, b'1');
                break;
            }
            k -= 1;
            if digits[k] == b'9' {
                digits[k] = b'0';
            } else {
                digits[k] += 1;
                break;
            }
        }
    }
    let whole = digits.len() - p;
    let mut out = String::new();
    if x < 0.0 && digits.iter().any(|&d| d != b'0') {
        out.push('-');
    }
    for (i, &d) in digits[..whole].iter().enumerate() {
        if group && i > 0 && (whole - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(d as char);
    }
    if p > 0 {
        out.push('.');
        out.extend(digits[whole..].iter().map(|&d| d as char));
    }
    out
}

/// A float's text, as `F2S` makes it.
fn float_text(f: f32) -> String {
    use core::fmt::Write;
    let mut s = String::new();
    let _ = write!(s, "{f}");
    s
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    NullReference,
    DivideByZero,
    StackOverflow,
    OutOfMemory,
    /// a field slot outside the object, or a handle that isn't an object
    BadAccess,
    /// `(T)x` on an object that isn't a `T`
    InvalidCast,
    /// an array index outside `0..Length` (or a string's)
    IndexOutOfRange,
    /// `new T[n]` with `n < 0`
    NegativeSize,
    NoEntry,
    /// text that isn't a number (`int.Parse`)
    Format,
    /// a native method needs a permission the app didn't ask for
    PermissionDenied,
    /// raised by a native method (its own code)
    Native(u32),
    /// `Vm::stop` asked for it (the program was stopped from outside)
    Stopped,
    /// an exception no handler took (its handle; `Vm::exception_text`)
    Thrown(u32),
    /// a two-way Binder transaction waits for its reply: the call runs again when it comes
    /// (`binder.rs`; never past `resume`); a thread's wait (`threads.rs`)
    Blocked,
    /// a thread's wait where it can't wait: in a native's call into the VM (thrown as an
    /// `InvalidOperationException`)
    CantWait,
    /// drawing, or a view's node, on a thread but the looper's (an
    /// `InvalidOperationException`: Android's `CalledFromWrongThreadException`)
    WrongThread,
    /// what an isolate can't do: draw, touch views, HTTP, Binder (an
    /// `InvalidOperationException`)
    InIsolate,
    /// `Continuation.Resume` of one that isn't suspended, or is already to go on (an
    /// `InvalidOperationException`)
    NotSuspended,
}

/// The framework's delegate posted to the looper.
const ACTION: &str = "Ferrite.Action";

/// Longest frame a program may record (`Screen`), in words.
const FRAME_WORDS: usize = 1 << 20;
/// How deep `View.Record` may nest.
const RECORDING_DEPTH: usize = 64;
/// How many frames an exception's stack trace keeps (the innermost).
const TRACE_FRAMES: usize = 64;

/// The framework's delegate receiving messages from outside the app.
const HANDLER: &str = "Ferrite.MessageHandler";
/// What `suspend` makes: an `async` method's frame, saved at an `await`.
const CONTINUATION: &str = "Ferrite.Continuation";

/// The looper idle this long (µs) after it last ran something: a time to
/// collect (Flutter's engine: a little more than three frames at 60 Hz
/// without one, then `Dart_NotifyIdle`).
const IDLE_AFTER_US: u64 = 51_000;
/// how long an idle collection may take at most, from when it starts (µs;
/// the engine's deadline)
const IDLE_DEADLINE_US: u64 = 100_000;

/// A package as `Ferrite.PackageManager` tells of it ([`System::package`]).
pub use ferrite_abi::msg::{FileEntry, Notification, PackageInfo};

/// `Vm::system`: the system's services `Ferrite.System` asks for (the
/// board's packages, processes and window manager).
pub trait System {
    /// Starts app `id`, or puts its process in front if it runs: its pid
    /// (None: no such app, or no room for a process).
    fn start(&self, id: &str) -> Option<u32>;
    /// Puts process `pid`'s window in front: whether it has one.
    fn front(&self, pid: u32) -> bool;
    /// The home screen (the launcher) in front.
    fn home(&self);
    /// The recent apps (while they show: back to the app in front).
    fn recents(&self);
    /// Process `pid`'s window behind, the launcher in front, if it is the
    /// app in front (`Screen.ToBack`, Android's `moveTaskToBack`: any app,
    /// for itself): whether it was.
    fn to_back(&self, pid: u32) -> bool {
        let _ = pid;
        false
    }
    /// Setting `key`'s value (`Ferrite.Settings.Get`), None: no such
    /// setting.
    fn setting(&self, key: &str) -> Option<String> {
        let _ = key;
        None
    }
    /// A fact about the device (`Ferrite.Device.Info`: its WiFi, ...),
    /// None: not known.
    fn info(&self, key: &str) -> Option<String> {
        let _ = key;
        None
    }
    /// Changes setting `key` (`Ferrite.Settings.Set`, with the permission
    /// `settings`): whether it took `value`.
    fn set_setting(&self, key: &str, value: &str) -> bool {
        let _ = (key, value);
        false
    }
    /// The packages there are (`Ferrite.PackageManager`): their ids, the
    /// system image's first.
    fn packages(&self) -> Vec<String> {
        Vec::new()
    }
    /// Package `id` (None: there is no such package).
    fn package(&self, id: &str) -> Option<PackageInfo> {
        let _ = id;
        None
    }
    /// Removes installed package `id` (its processes stopped first; one
    /// the image has too goes back to the image's), or why not.
    fn uninstall(&self, id: &str) -> Result<(), String> {
        let _ = id;
        Err(String::from("packages can't be removed here"))
    }
    /// Stops package `id`'s processes: how many.
    fn stop(&self, id: &str) -> u32 {
        let _ = id;
        0
    }
    /// Allows or refuses package `id` permission `bit` (one of
    /// `ferrite_format::permissions`, one it asks for; the user's choice:
    /// a launcher's question, Settings), its processes stopped (a process
    /// has what was allowed when it started): whether it was recorded.
    fn set_permission(&self, id: &str, bit: u32, allowed: bool) -> bool {
        let _ = (id, bit, allowed);
        false
    }
    /// The wall clock (`Ferrite.Clock`): what to add to [`Vm::now`] for
    /// µs since 2000-01-01 00:00 UTC. 0: the clock starts at 2000.
    fn wall_offset_us(&self) -> i64 {
        0
    }
    /// The clipboard's text (`Ferrite.Clipboard`, every app's: Android's
    /// ClipboardManager); None: empty, or this system has none (then the
    /// VM keeps its own, [`Vm::clip`]).
    fn clipboard(&self) -> Option<String> {
        None
    }
    /// Puts `text` on the clipboard: whether this system has one.
    fn set_clipboard(&self, text: &str) -> bool {
        let _ = text;
        false
    }
    /// Keeps `pcm` for process `pid` to play (a `Ferrite.Sound` loaded):
    /// its id, 0 if this system has no sound. The process's sounds go
    /// when it ends, or one by [`System::sound_unload`].
    fn sound_load(&self, pid: u32, pcm: ferrite_audio::Pcm) -> u32 {
        let _ = (pid, pcm);
        0
    }
    /// Forgets process `pid`'s sound `sound` (one playing plays on).
    fn sound_unload(&self, pid: u32, sound: u32) {
        let _ = (pid, sound);
    }
    /// Plays process `pid`'s sound `sound` (`Ferrite.Sound.Play`) at
    /// `volume` (0 to 1, times the system's volume), again and again when
    /// `looping`: the playing's id, 0 if it doesn't play.
    fn sound_play(&self, pid: u32, sound: u32, volume: f32, looping: bool) -> u32 {
        let _ = (pid, sound, volume, looping);
        0
    }
    /// Stops sound `id`, one of process `pid`'s.
    fn sound_stop(&self, pid: u32, id: u32) {
        let _ = (pid, id);
    }
    /// Whether sound `id` still plays.
    fn sound_playing(&self, id: u32) -> bool {
        let _ = id;
        false
    }
    /// Starts process `pid`'s HTTP request `id` (`Ferrite.Http`, with the
    /// permission `internet`): its outcome comes back by [`Vm::http_done`]
    /// with the same id, later, on the process's own thread. False: this
    /// system has no network.
    fn http_start(&self, pid: u32, id: u32, request: ferrite_net::Request) -> bool {
        let _ = (pid, id, request);
        false
    }
    /// Process `pid` no longer waits for request `id`: its outcome may be
    /// dropped.
    fn http_cancel(&self, pid: u32, id: u32) {
        let _ = (pid, id);
    }
    /// Whether this system has a vibration motor (`Ferrite.Vibrator`).
    fn has_vibrator(&self) -> bool {
        false
    }
    /// The motor run for `ms` milliseconds for process `pid` (one running
    /// stops first; 0 stops it).
    fn vibrate(&self, pid: u32, ms: u32) {
        let _ = (pid, ms);
    }
    /// A message for process `to`'s looper (`Process.Send`, not to itself):
    /// whether it was taken.
    fn send(&self, to: u32, what: i32, arg: i32, text: Option<&str>) -> bool {
        let _ = (to, what, arg, text);
        false
    }
    /// A line of process `pid`'s `Ferrite.Debug` (`Print`, `Log`: the
    /// host's natives send it here), for the console.
    fn log(&self, pid: u32, text: &str) {
        let _ = (pid, text);
    }
    /// Process `pid`'s app posts notification `id` (`Ferrite.Notifications.Notify`, with the
    /// permission `notifications`; another of its own with the same id replaced): whether it
    /// shows. Every process is told (`Input.NotificationsChanged`).
    fn notify(&self, pid: u32, id: i32, title: &str, text: &str) -> bool {
        let _ = (pid, id, title, text);
        false
    }
    /// Process `pid`'s app's notification `id` gone (None: all of its own).
    fn cancel_notification(&self, pid: u32, id: Option<i32>) {
        let _ = (pid, id);
    }
    /// The notifications shown, newest first (the status bar's: the permission `windows`).
    fn notifications(&self) -> Vec<Notification> {
        Vec::new()
    }
    /// The user opened app `app`'s notification `id` (the status bar's panel): it goes, the
    /// app comes in front (started if it doesn't run) and is told
    /// (`Input.NotificationOpened`, arg `id`): whether there was the notification.
    fn open_notification(&self, app: &str, id: i32) -> bool {
        let _ = (app, id);
        false
    }
    /// The user dismissed app `app`'s notification `id`.
    fn dismiss_notification(&self, app: &str, id: i32) {
        let _ = (app, id);
    }
    /// The status bar's window shown `rows` units down from its top (its strip at least, the
    /// screen at most: its panel pulled down), for process `pid` (the status bar's): whether
    /// it is the status bar.
    fn expand_bar(&self, pid: u32, rows: u32) -> bool {
        let _ = (pid, rows);
        false
    }
    /// The device off (`off`) or restarted, asked by process `pid` (the permission `power`):
    /// whether it will be (a host without a device: no).
    fn power(&self, pid: u32, off: bool) -> bool {
        let _ = (pid, off);
        false
    }
    /// Binder's (`ferrite_abi::binder::Call`) for process `pid`: a host with a registry
    /// answers; without one there are no services and nothing to call.
    fn binder(&self, pid: u32, call: ferrite_abi::binder::Call) -> ferrite_abi::msg::Answer {
        let _ = pid;
        binder_refused(&call)
    }
}

/// What a Binder call gets where there is no Binder.
pub fn binder_refused(call: &ferrite_abi::binder::Call) -> ferrite_abi::msg::Answer {
    use ferrite_abi::binder::Call;
    use ferrite_abi::msg::Answer;
    match call {
        Call::AddService(..) => Answer::Bool(false),
        Call::GetService(_) => Answer::OptU32(None),
        Call::Transact { .. } => Answer::I64(i64::from(ferrite_abi::binder::INVALID)),
        Call::Reply(..) | Call::Release(..) => Answer::Unit,
    }
}

/// The most a clipboard holds (bytes of UTF-8).
pub const CLIP_MAX: usize = 64 * 1024;

/// `Vm::files`: where an app's own files are kept (Android's internal
/// storage: `Ferrite.Files`, under the app's package id; no other app sees
/// them). Names are checked by [`file_name_ok`] before they get here.
pub trait Files {
    /// File `name` of app `app` whole, if there is one.
    fn read(&self, app: &str, name: &str) -> Option<Vec<u8>>;
    /// Replaces (or makes) file `name` of app `app` with `data`, whole:
    /// whether it was written.
    fn write(&self, app: &str, name: &str, data: &[u8]) -> bool;
    /// Removes file `name` of app `app`: whether it was there.
    fn delete(&self, app: &str, name: &str) -> bool;
    /// The names of app `app`'s files.
    fn list(&self, app: &str) -> Vec<String>;
    /// The bytes of file `name` of app `app`.
    fn size(&self, app: &str, name: &str) -> Option<u64> {
        self.read(app, name).map(|d| d.len() as u64)
    }
    /// At most `len` bytes of file `name` of app `app` from `offset` (fewer
    /// at its end, none past it), if there is the file. (These four by
    /// default through the whole file: a host's own do better.)
    fn read_at(&self, app: &str, name: &str, offset: u64, len: usize) -> Option<Vec<u8>> {
        let d = self.read(app, name)?;
        let start = usize::try_from(offset).unwrap_or(usize::MAX).min(d.len());
        Some(d[start..start.saturating_add(len).min(d.len())].to_vec())
    }
    /// `data` written into file `name` of app `app` at `offset` (the file
    /// made if it isn't there; past its end, zeros up to `offset`):
    /// whether it was. Not lasting before [`Files::sync`]: a power cut
    /// may lose it, or keep a part of it.
    fn write_at(&self, app: &str, name: &str, offset: u64, data: &[u8]) -> bool {
        let Ok(at) = usize::try_from(offset) else { return false };
        let Some(end) = at.checked_add(data.len()) else { return false };
        let mut d = self.read(app, name).unwrap_or_default();
        if d.len() < end {
            d.resize(end, 0);
        }
        d[at..end].copy_from_slice(data);
        self.write(app, name, &d)
    }
    /// File `name` of app `app` made `len` bytes long (cut, or zeros
    /// after it; made if it isn't there): whether it was.
    fn set_len(&self, app: &str, name: &str, len: u64) -> bool {
        let Ok(len) = usize::try_from(len) else { return false };
        let mut d = self.read(app, name).unwrap_or_default();
        d.resize(len, 0);
        self.write(app, name, &d)
    }
    /// What [`Files::write_at`] and [`Files::set_len`] did to file `name`
    /// of app `app` made lasting (a power cut keeps it): whether it was.
    fn sync(&self, app: &str, name: &str) -> bool {
        let _ = (app, name);
        true
    }

    // `Ferrite.Storage` (`storage`): in volume `vol` (`""` the shared one, else app `vol`'s
    // own files, the ones above), path `rel` (`a/b`, each part `storage::part_ok`; `""` the
    // volume's top, there even before anything is in it). Without them (the defaults) the
    // storage is empty and nothing is written.

    /// What is in folder `rel` of volume `vol` (the names, not `.` and `..`), if it is one.
    fn entries(&self, vol: &str, rel: &str) -> Option<Vec<FileEntry>> {
        let _ = (vol, rel);
        None
    }
    /// What `rel` of volume `vol` is, if it is there (`name` its last part, the top's `""`).
    fn entry(&self, vol: &str, rel: &str) -> Option<FileEntry> {
        let _ = (vol, rel);
        None
    }
    /// At most `len` bytes of file `rel` of volume `vol` from `offset` (fewer at its end, none
    /// past it), if it is a file.
    fn read_in(&self, vol: &str, rel: &str, offset: u64, len: usize) -> Option<Vec<u8>> {
        let _ = (vol, rel, offset, len);
        None
    }
    /// `data` written into file `rel` of volume `vol` at `offset`, in place (made if it isn't
    /// there and its folder is; zeros up to `offset`): whether it was. Lasting after
    /// [`Files::sync_in`].
    fn write_in(&self, vol: &str, rel: &str, offset: u64, data: &[u8]) -> bool {
        let _ = (vol, rel, offset, data);
        false
    }
    /// File `rel` of volume `vol` made `len` bytes long (made if it isn't there and its folder
    /// is): whether it was.
    fn set_len_in(&self, vol: &str, rel: &str, len: u64) -> bool {
        let _ = (vol, rel, len);
        false
    }
    /// What was written to `rel` of volume `vol` made lasting: whether it was.
    fn sync_in(&self, vol: &str, rel: &str) -> bool {
        let _ = (vol, rel);
        false
    }
    /// A folder `rel` made in volume `vol` (its parent there; not taken): whether it was.
    fn make_dir(&self, vol: &str, rel: &str) -> bool {
        let _ = (vol, rel);
        false
    }
    /// File or empty folder `rel` of volume `vol` removed: whether it was.
    fn remove(&self, vol: &str, rel: &str) -> bool {
        let _ = (vol, rel);
        false
    }
    /// `rel` of volume `vol` moved to `to` of volume `to_vol` (its folder there; a file there
    /// replaced, as an empty folder by a folder): whether it was. Not a folder into itself.
    fn rename(&self, vol: &str, rel: &str, to_vol: &str, to: &str) -> bool {
        let _ = (vol, rel, to_vol, to);
        false
    }
    /// The ids of the apps that have own files (a folder), in order.
    fn apps(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Largest file `Ferrite.Files` reads or writes whole, and the most bytes
/// one `read_at` / `write_at` takes, in bytes.
pub const FILE_MAX: usize = 1 << 20;

/// Largest file an app's `write_at` / `set_len` make (an `int`'s offsets
/// reach it), in bytes.
pub const FILE_SIZE_MAX: u64 = i32::MAX as u64;

/// Whether `name` may name an app's file: 1 to 64 of `a-z 0-9 . _ -`, not
/// starting with a dot nor ending in `.new` (the board writes a file as
/// `NAME.new` first; its file system keeps names in lower case, so upper
/// case is not taken, rather than two names meeting).
pub fn file_name_ok(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && !name.starts_with('.')
        && !name.ends_with(".new")
        && (name.bytes())
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
}

/// A queued message (`Vm::messages`).
struct Message {
    /// `Vm::now` it runs at, at the earliest
    due: u64,
    /// posting order, among equal `due`
    seq: u64,
    /// posted for a frame (`Looper.PostFrame`): held with the frames
    frame: bool,
    work: Work,
}

enum Work {
    /// `Looper.Post`: an `Action`
    Action(u32),
    /// from outside (`Vm::deliver`): for the `MessageHandler`; `at`: when
    /// it came (`Input.Time`)
    External {
        what: i32,
        arg: i32,
        text: Option<String>,
        at: u64,
        /// a region given with it (`Process.SendShared`)
        region: Option<memory::Region>,
    },
    /// a Binder transaction come in (`binder.rs`)
    Transaction(alloc::boxed::Box<binder::Incoming>),
    /// from isolate `.0` (its `Ferrite.Isolate`): a message, its end (`isolate.rs`)
    Isolate(u32, alloc::boxed::Box<isolate::Came>),
}

/// A loaded `Ferrite.Sound` (`Vm::sounds`).
pub(crate) struct Sound {
    pub(crate) millis: u32,
    /// the system's (`System::sound_load`), 0: none
    pub(crate) id: u32,
}

/// An HTTP request of the app's (`Vm::http`).
pub(crate) struct HttpCall {
    pub(crate) id: u32,
    /// posted when the outcome comes (`HttpCall`'s own)
    pub(crate) action: u32,
    /// None: still on its way
    pub(crate) outcome: Option<ferrite_net::Outcome>,
}

/// HTTP requests a process may have at once.
pub const HTTP_MAX: usize = 32;

/// What `resume` runs next when the frames are empty.
/// When the looper has something to run (`Vm::main_next`).
enum Next {
    At(u64),
    Done,
}

enum Entry {
    /// method `mi` with its only argument (`this`)
    Call(u32, u32),
    External {
        what: i32,
        arg: i32,
        text: Option<String>,
        at: u64,
        region: Option<memory::Region>,
    },
    Transaction(alloc::boxed::Box<binder::Incoming>),
    Isolate(u32, alloc::boxed::Box<isolate::Came>),
    /// a suspended `async` method's frame, to go on (its `Ferrite.Continuation`)
    Resume(u32),
}

/// A microtask (Dart's): run once the frames are empty, before the looper's next message.
#[derive(Clone, Copy)]
enum Micro {
    /// `Looper.PostMicrotask`: an `Action`
    Action(u32),
    /// `Continuation.Resume`: a suspended frame to go on
    Resume(u32),
}

/// How `Vm::resume` came back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slice {
    /// the budget is spent; `resume` again to go on
    Yield,
    /// nothing to run before `Vm::now` reaches this (µs): the next posted
    /// message's time; `u64::MAX`: none, but a message from outside
    /// (`deliver`) may come
    Wait(u64),
    /// `Main()` has returned and no message is left (or `Looper.Quit()`)
    Done,
}

/// Where a fault happened (innermost frame).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FaultAt {
    pub fault: Fault,
    pub method: u32,
    pub pc: u32,
}

/// The host side of native methods.
pub trait Host: Natives {
    /// Run native `id` (from `Natives::resolve`) with `args`.
    fn call(&mut self, id: u32, args: &[u32], heap: &mut Heap) -> Result<u32, Fault>;

    /// Run native `id` with the whole VM at hand, as the interpreter does: a host whose
    /// natives call back into it (`Vm::invoke` with this host: JNI's `Call*Method`; the
    /// runtime's native libraries) overrides it. Handles the native holds while the VM runs
    /// must be kept (`Vm::keep`): a call may collect.
    fn call_vm(&mut self, id: u32, args: &[u32], vm: &mut Vm) -> Result<u32, Fault>
    where
        Self: Sized,
    {
        self.call(id, args, &mut vm.heap)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub heap_initial_words: usize,
    pub heap_limit_words: usize,
    pub max_frames: usize,
    pub max_regs: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            heap_initial_words: 16 * 1024,
            heap_limit_words: 16 * 1024 * 1024 / 4,
            max_frames: 512,
            max_regs: 64 * 1024,
        }
    }
}

// (`repr(C)`: compiled code reads and writes frames in place, `aot::compile`'s `FRAME_*`)
#[derive(Clone, Copy)]
#[repr(C)]
struct Frame {
    method: u32,
    pc: u32,
    base: u32,
    /// past its registers (`base` + the method's register count): where a
    /// frame it calls starts
    end: u32,
    /// where its result goes in `regs` (the caller's `dst`), or `NO_RET`
    ret_to: u32,
    /// called by compiled code: where its return goes on in it (the value in r0,
    /// `ret_to` not written), else 0
    back: u32,
}

/// `Frame::ret_to` of a frame whose result isn't kept in a register (an
/// `invoke`, a call with `NO_REG`).
const NO_RET: u32 = u32::MAX;

/// What a call and a return need of a method, in one place (`Vm::rt`,
/// by method index): ART's `ArtMethod` entry point, beside the `Method`'s
/// 100-odd bytes. Made at `Vm::new`, when the program is whole and no
/// longer changes (`Vm::prog` is read only).
#[derive(Clone, Copy)]
pub(crate) struct Rt {
    /// its code (empty for a native)
    pub(crate) code: *const u8,
    pub(crate) regs: u16,
    pub(crate) flags: u16,
}

/// `Rt::flags`' own bit, past the module's: the method has compiled code (`aot`).
pub(crate) const COMPILED: u16 = 1 << 15;

impl Rt {
    #[inline(always)]
    pub(crate) fn is(&self, flag: u16) -> bool {
        self.flags & flag != 0
    }
}

pub struct Vm {
    /// read only after `new`: shared with the isolates it starts (`isolate.rs`)
    prog: alloc::sync::Arc<Program>,
    /// per method, what the interpreter's calls read (`Rt`)
    rt: Vec<Rt>,
    /// per class, its objects' slots (`tc`'s `new`: one read)
    slots: Vec<u32>,
    pub heap: Heap,
    regs: Vec<u32>,
    frames: Vec<Frame>,
    /// handles kept alive outside any frame (the Program instance)
    pinned: Vec<u32>,
    /// handles a host's native holds during its call (JNI's local references: `keep`)
    locals: Vec<u32>,
    /// per literal: its string, allocated on first use (0 = not yet)
    literals: Vec<u32>,
    ret: u32,
    limits: Limits,
    /// the pc of the instruction `step` runs (a fault's place)
    at: u32,
    /// the types met at run time (docs/generics.md "Types at run time")
    types: types::Types,
    /// where the exception in flight was thrown: method, pc
    thrown_at: (u32, u32),
    /// instructions executed
    pub steps: u64,
    /// instructions its isolates run in turns (by its `resume`, no `Runner`) have run, not
    /// in `steps` (the sim's clock charges them)
    pub isolate_steps: u64,
    /// run with threaded dispatch (`tc`); off: every instruction in `step`
    pub threaded: bool,
    /// a free-running counter (cycles, ns; wraps) to time collections with
    pub clock: Option<fn() -> u32>,
    /// the clock's ticks spent collecting
    pub gc_ticks: u64,
    /// the clock's ticks per µs (0: unknown; an idle collection is then
    /// not timed against the next message)
    pub clock_per_us: u32,
    /// collections done while the looper was idle (`idle`)
    pub idle_collections: u32,
    /// the last collection's clock ticks and the arena words it went over
    gc_cost: (u64, u64),
    /// `now` when the looper last ran something, and whether an idle
    /// check is owed since
    worked_at: u64,
    idle_owed: bool,
    /// images decoded (`Image.Load`), the clock's ticks for them, and the
    /// last one's width, height and ticks
    pub decoded: u32,
    pub decode_ticks: u64,
    pub last_decode: (u32, u32, u64),
    /// asked about every ~million instructions: true stops the program with
    /// `Fault::Stopped`
    pub stop: Option<fn() -> bool>,
    /// `resume`: the top-level run yields once `steps` reaches this
    slice_end: u64,
    /// methods `resume` enters once the frames are empty (the Program
    /// instance as the argument), last first: `Main` after the constructor
    queued: Vec<u32>,
    /// the caller's clock in µs, set before each `resume`: what
    /// `Looper.PostDelayed` counts from and posted messages are due against
    pub now: u64,
    /// the same clock read as it runs (µs): `Looper.Millis()` moves inside
    /// a turn (a long `Main` too). None (the sim: its own clock, the same
    /// inputs the same pixels; the tests): the turn's `now`
    pub time_us: Option<fn() -> u64>,
    /// the looper's queue (`Looper.Post`): run after `Main`, by time then
    /// posting order; its actions are roots
    messages: Vec<Message>,
    posted: u64,
    /// the time between two frames in µs (`Looper.PostFrame`; the host may
    /// set its display's)
    pub frame_us: u64,
    /// when the external message being handled came (`Input.Time`; None:
    /// posted work runs)
    event: Option<u64>,
    /// the frame `Looper.PostFrame` last posted to: its time
    frame_at: u64,
    /// a time the display's frames begin at (µs, as `now`; 0: none known):
    /// they tick every `frame_us` from it, and `Looper.PostFrame`'s frames
    /// follow the ticks (the host sets it: its last vsync)
    pub vsync: u64,
    /// no frame comes (`hold_frames`): what `Looper.PostFrame` posts waits
    frames_held: bool,
    /// what covers the window's edges, in pixels: left, top, right, bottom
    /// (`Screen.Inset`; the host sets it)
    pub insets: [u32; 4],
    /// `Looper.Quit()` was called: done once the running method returns
    quit: bool,
    /// `Ferrite.Action.Invoke`'s vtable slot (`start`), NONE without one
    invoke_slot: u32,
    /// the microtasks (Dart's): before the looper's next message, in order; roots
    micro: alloc::collections::VecDeque<Micro>,
    /// the frames `suspend` (an `await`) saved, by their `Ferrite.Continuation`'s handle:
    /// method, pc to go on at, scheduled; their registers in its `refs` / `words`, an entry
    /// gone with its object or when resumed
    suspended: alloc::collections::BTreeMap<u32, (u32, u32, bool)>,
    /// `Ferrite.Continuation`: its class, its `refs` and `words` slots (`start`)
    cont: Option<(u32, u32, u32)>,
    /// `Looper.SetHandler`'s `MessageHandler` (0: none), a root
    handler: u32,
    /// HTTP requests (`Ferrite.HttpCall`): waiting for their outcome, or
    /// with it until the call takes it; their actions are roots
    http: Vec<HttpCall>,
    http_last: u32,
    /// `Ferrite.MessageHandler.Invoke`'s vtable slot, as `invoke_slot`
    handler_slot: u32,
    /// this program's process id (`Process.Id()`; the host sets it)
    pub pid: u32,
    /// what `Ferrite.System` asks (None: no apps, nothing started)
    pub system: Option<&'static dyn System>,
    /// where `Ferrite.Files` keeps the app's files (None: there are none
    /// and nothing is written)
    pub files: Option<&'static dyn Files>,
    /// the host's threads for an intrinsic's slow work while other threads
    /// run (`offload`; None: done on the VM's). A host that gives one lets
    /// its `files` be called from them too (`files_off`)
    pub offload: Option<&'static dyn Offload>,
    /// the clipboard when the system has none (`System::set_clipboard`
    /// false): this process's alone
    pub clip: Option<String>,
    /// the screen's size in pixels (`Screen.Width()`, `Height()`; the host
    /// sets it): with a [`density`](Self::density), in its units
    pub screen: (u32, u32),
    /// pixels to the app's unit (Android's density, a whole one: the
    /// phone's 3; the host sets it, 1 by default): the app lays out and
    /// draws in units, what it records is in pixels (each coordinate and
    /// size times this, text at its size times this: crisp, and a list
    /// as one in pixels would be, its fast ways kept); the text's measures
    /// in units; `screen` and `insets` and the touches the host gives are
    /// in units
    pub density: u32,
    /// the frame `Screen` calls are recording
    drawing: ferrite_gfx::List,
    /// the last frame `Screen.Show()` ended, till the host takes it
    shown: Option<ferrite_gfx::List>,
    /// decoded pixels of each `Ferrite.Image` object, by its handle; an
    /// entry goes when the collector frees its object (a frame that draws
    /// it keeps its own reference)
    pub(crate) images: alloc::collections::BTreeMap<u32, alloc::sync::Arc<ferrite_gfx::Image>>,
    /// an animated GIF's frames (and the one shown) of the `Ferrite.Image`
    /// objects that hold one, by handle; gone with the image
    pub(crate) gifs: alloc::collections::BTreeMap<u32, (ferrite_image::Gif, u32)>,
    /// `Ferrite.SharedMemory` objects' regions, by handle (dropped after the collection that
    /// frees one: the host's let go)
    pub(crate) regions: alloc::collections::BTreeMap<u32, memory::Region>,
    /// `Ferrite.SqliteDatabase` / `SqliteStatement` objects' SQLite
    /// objects, by handle (`sql.rs`; closed after the collection that frees one)
    pub(crate) sql: sql::Sql,
    /// the region the message being handled came with, until `Process.Received()` takes it
    pub(crate) received: Option<memory::Region>,
    /// who makes regions and gives them to others (None: [`memory::HeapMemory`], to itself
    /// only)
    pub shares: Option<&'static dyn memory::Shares>,
    /// Binder's nodes, proxies and transactions (`binder.rs`)
    binder: binder::State,
    /// running for `resume`: it may yield, and wait in a transaction
    can_block: bool,
    /// told how many threads the program has each time it changes (the runtime's ticker
    /// sets [`threads::SWITCH`] while there are several)
    pub on_threads: Option<fn(usize)>,
    /// the language's threads (`threads.rs`): the running one's registers and frames are
    /// `regs` and `frames`
    threads: threads::Threads,
    /// each loaded `Ferrite.Sound` object, by its handle: its length and
    /// the system's id for its frames (`System::sound_load`; 0: none),
    /// unloaded when the collector frees the object
    pub(crate) sounds: alloc::collections::BTreeMap<u32, Sound>,
    /// each `Ferrite.View` object's render node, by its handle: the list
    /// its last drawing recorded and its box in its parent; goes with its
    /// object, as an image's pixels
    pub(crate) nodes: alloc::collections::BTreeMap<u32, ferrite_gfx::Node>,
    /// the views being recorded (`View.Record`), innermost last: each
    /// with the list that was recording before it
    pub(crate) recording: Vec<(u32, ferrite_gfx::List)>,
    /// frame depth the running `run` returns at
    depth: usize,
    /// the top frame's code while `tc` runs
    code: *const u8,
    /// how `tc::run` ended, and the budget it left
    tc_exit: tc::Exit,
    tc_left: u32,
    /// what `call.virt` / `call.iface` found, by receiver class and
    /// method (`tc::Dispatch`)
    dispatch: tc::Dispatch,
    /// compiled code (`Vm::compile`)
    #[cfg(all(feature = "aot", target_arch = "arm"))]
    aot: aot::State,
    /// per-opcode counts and time, when a clock is set
    #[cfg(feature = "prof")]
    pub prof: Prof,
    /// who runs the isolates it starts on threads of their own (None: its `resume` runs
    /// them in turn)
    pub runner: Option<&'static dyn isolate::Runner>,
    /// told something came from an isolate (its looper may sleep: the board's `POKE`)
    pub wake: Option<fn()>,
    /// the isolates it started, running or with their end not told yet
    kids: Vec<isolate::Kid>,
    kids_last: u32,
    /// the thread whose fault ended the program, if not the main one (`fault_text`)
    faulted_on: Option<String>,
    /// when one it runs in turn wants to run next (`isolate.rs`, `Vm::isolates_turn`)
    isolates_next: u64,
    /// an isolate's: to the VM that started it
    parent: Option<alloc::sync::Arc<isolate::Link>>,
    /// its preemption word (`threads::Switch`): `threads::SWITCH`, an isolate's its link's
    /// (in the `Arc` it holds, `parent`)
    switch: *const threads::Switch,
}

// SAFETY: a VM is moved to another thread only whole, before it runs there (an isolate to its
// `Runner`'s thread); nothing of it is used by two threads at once. Its raw pointers point
// into what it owns or keeps alive (its `Arc<Program>`'s code, its own vectors); its hosts'
// references (`system`, `files`, `shares`, `runner`, ...) are to statics, whose impls are
// reached from any thread (a static is `Sync`); SQLite's objects are behind SQLite's own lock
// (any core, `ferrite_sqlite::with`).
unsafe impl Send for Vm {}

/// The opcode profile: each instruction's time is the clock's advance until
/// the next one starts (a call's includes a native's work, a `new` the
/// collection it caused).
#[cfg(feature = "prof")]
pub struct Prof {
    /// a free-running counter (cycles, ticks); wraps
    pub clock: Option<fn() -> u32>,
    pub counts: [u64; 256],
    pub time: [u64; 256],
    last_op: Option<u8>,
    last_t: u32,
}

#[cfg(feature = "prof")]
impl Prof {
    fn new() -> Prof {
        Prof {
            clock: None,
            counts: [0; 256],
            time: [0; 256],
            last_op: None,
            last_t: 0,
        }
    }

    #[inline(always)]
    fn tick(&mut self, o: Option<u8>) {
        let Some(clock) = self.clock else { return };
        let t = clock();
        if let Some(p) = self.last_op {
            self.time[p as usize] += t.wrapping_sub(self.last_t) as u64;
        }
        if let Some(o) = o {
            self.counts[o as usize] += 1;
        }
        self.last_op = o;
        self.last_t = t;
    }

    /// Opcodes by time, most first: (opcode, count, time).
    pub fn top(&self) -> Vec<(u8, u64, u64)> {
        let mut v: Vec<(u8, u64, u64)> = (0..256)
            .filter(|&o| self.counts[o] > 0)
            .map(|o| (o as u8, self.counts[o], self.time[o]))
            .collect();
        v.sort_by_key(|x| core::cmp::Reverse(x.2));
        v
    }
}

impl Vm {
    /// The program it runs: fixed from `new` on (the interpreter keeps
    /// places in it, `Rt`, `Table::seal`).
    pub fn prog(&self) -> &Program {
        &self.prog
    }

    /// Keeps `h` alive (a root) until `release` goes below it: a handle a host's native holds
    /// while the VM runs for it (JNI's local references). Not a live handle: not kept.
    pub fn keep(&mut self, h: u32) {
        if self.heap.is_live(h) {
            self.locals.push(h);
        }
    }

    /// How many handles are kept (`keep`): where to `release` to.
    pub fn kept(&self) -> usize {
        self.locals.len()
    }

    /// Lets go of the handles kept since `kept` said `mark`.
    pub fn release(&mut self, mark: usize) {
        self.locals.truncate(mark);
    }

    pub fn new(mut prog: Program, limits: Limits) -> Vm {
        // whole now: calls that reach one method become direct
        prog.finish();
        prog.methods.seal();
        Vm::on(alloc::sync::Arc::new(prog), limits)
    }

    /// A VM of `prog`, finished and sealed (`new`'s, or another VM's: an isolate's).
    fn on(prog: alloc::sync::Arc<Program>, limits: Limits) -> Vm {
        let rt = prog
            .methods
            .iter()
            .map(|m| Rt {
                code: m.code.as_ptr(),
                regs: m.regs,
                flags: m.flags,
            })
            .collect();
        let slots = prog.classes.iter().map(|c| c.slots as u32).collect();
        let threads = threads::Threads::new(&prog);
        Vm {
            prog,
            rt,
            slots,
            heap: Heap::new(limits.heap_initial_words, limits.heap_limit_words),
            regs: Vec::new(),
            // `tc`'s call writes frames up to it in place
            frames: Vec::with_capacity(limits.max_frames),
            at: 0,
            types: types::Types::new(),
            thrown_at: (NONE, 0),
            pinned: Vec::new(),
            locals: Vec::new(),
            literals: Vec::new(),
            ret: 0,
            limits,
            steps: 0,
            isolate_steps: 0,
            threaded: true,
            clock: None,
            gc_ticks: 0,
            clock_per_us: 0,
            idle_collections: 0,
            gc_cost: (0, 0),
            worked_at: 0,
            idle_owed: false,
            decoded: 0,
            decode_ticks: 0,
            last_decode: (0, 0, 0),
            stop: None,
            slice_end: u64::MAX,
            queued: Vec::new(),
            now: 0,
            time_us: None,
            messages: Vec::new(),
            posted: 0,
            frame_us: 16_667,
            event: None,
            frame_at: 0,
            vsync: 0,
            frames_held: false,
            insets: [0; 4],
            quit: false,
            invoke_slot: NONE,
            micro: alloc::collections::VecDeque::new(),
            suspended: alloc::collections::BTreeMap::new(),
            cont: None,
            handler: 0,
            handler_slot: NONE,
            http: Vec::new(),
            http_last: 0,
            pid: 1,
            system: None,
            files: None,
            offload: None,
            clip: None,
            screen: (1280, 800),
            density: 1,
            drawing: ferrite_gfx::List::new(),
            shown: None,
            images: alloc::collections::BTreeMap::new(),
            gifs: alloc::collections::BTreeMap::new(),
            regions: alloc::collections::BTreeMap::new(),
            sql: sql::Sql::default(),
            received: None,
            shares: None,
            binder: binder::State::default(),
            can_block: false,
            on_threads: None,
            threads,
            sounds: alloc::collections::BTreeMap::new(),
            nodes: alloc::collections::BTreeMap::new(),
            recording: Vec::new(),
            depth: 0,
            code: core::ptr::null(),
            tc_exit: tc::Exit::Done,
            tc_left: 0,
            dispatch: tc::Dispatch::new(),
            #[cfg(all(feature = "aot", target_arch = "arm"))]
            aot: aot::State::default(),
            #[cfg(feature = "prof")]
            prof: Prof::new(),
            runner: None,
            wake: None,
            kids: Vec::new(),
            kids_last: 0,
            faulted_on: None,
            isolates_next: u64::MAX,
            parent: None,
            switch: &threads::SWITCH,
        }
    }

    /// Set up the program: the entry class's instance created, its
    /// constructor then `void Main()` to run (`resume`).
    pub fn start(&mut self) -> Result<(), FaultAt> {
        self.start_class(self.prog.entry)
    }

    /// As [`start`](Self::start), with class `entry` the program's (an isolate's).
    pub(crate) fn start_class(&mut self, entry: u32) -> Result<(), FaultAt> {
        let at0 = |fault| FaultAt {
            fault,
            method: NONE,
            pc: 0,
        };
        if entry == NONE {
            return Err(at0(Fault::NoEntry));
        }
        let ctor = self
            .prog
            .find_method(entry, ".ctor")
            .ok_or(at0(Fault::NoEntry))?;
        let main = self
            .prog
            .find_method(entry, "Main")
            .ok_or(at0(Fault::NoEntry))?;
        let ok = |mi: u32| {
            let m = &self.prog.methods[mi as usize];
            !m.is(flags::STATIC) && m.params.len() == 1 && m.class == entry
        };
        if !ok(ctor) || !ok(main) {
            return Err(at0(Fault::NoEntry));
        }
        let obj = self.new_object(entry).map_err(at0)?;
        self.pinned.push(obj);
        self.queued = alloc::vec![main, ctor];
        let slot = |name| {
            self.prog
                .class(name)
                .and_then(|c| self.prog.find_method(c, "Invoke"))
                .map_or(NONE, |m| self.prog.methods[m as usize].vslot)
        };
        self.invoke_slot = slot(ACTION);
        self.handler_slot = slot(HANDLER);
        self.cont = self.prog.class(CONTINUATION).and_then(|c| {
            let field = |n| self.prog.find_field(c, n);
            Some((c, field("refs")? as u32, field("words")? as u32))
        });
        Ok(())
    }

    /// `Looper.SetHandler`: who gets the messages from outside (null: no
    /// one; they are then dropped).
    pub(crate) fn set_handler(&mut self, handler: u32) -> Result<(), Fault> {
        if handler != 0 {
            let class = self.heap.class_of(handler).ok_or(Fault::BadAccess)?;
            let ok = self
                .prog
                .class(HANDLER)
                .is_some_and(|h| self.prog.is_instance(class, h));
            if !ok || self.handler_slot == NONE {
                return Err(Fault::InvalidCast);
            }
        }
        if !self.quit {
            self.handler = handler;
        }
        Ok(())
    }

    /// A message from outside the app (another process, the network,
    /// input), for its `MessageHandler`: queued to run at `now`, after
    /// what is already due. False once the app has quit.
    pub fn deliver(&mut self, what: i32, arg: i32, text: Option<&str>) -> bool {
        self.deliver_at(what, arg, text, self.now)
    }

    /// As [`deliver`](Self::deliver), for a message that came at `at` (µs,
    /// `now`'s clock; a touch's time as the controller gave it): what
    /// `Input.Time()` says while it is handled.
    pub fn deliver_at(&mut self, what: i32, arg: i32, text: Option<&str>, at: u64) -> bool {
        self.deliver_with(what, arg, text, at, None)
    }

    /// As [`deliver_at`](Self::deliver_at), with a region the handler takes by
    /// `Process.Received()` (`Process.SendShared`'s).
    pub fn deliver_with(&mut self, what: i32, arg: i32, text: Option<&str>, at: u64, region: Option<memory::Region>) -> bool {
        if self.quit {
            return false;
        }
        self.posted += 1;
        self.messages.push(Message {
            due: self.now,
            seq: self.posted,
            frame: false,
            work: Work::External {
                what,
                arg,
                text: text.map(String::from),
                at,
                region,
            },
        });
        true
    }

    /// `Ferrite.Image` objects holding pixels.
    pub fn images_live(&self) -> usize {
        self.images.len()
    }

    /// The frame `Screen.Show()` last ended, if not taken yet.
    pub fn take_frame(&mut self) -> Option<ferrite_gfx::List> {
        self.shown.take()
    }

    /// The frame being recorded (`Screen`), unless it is too long.
    pub(crate) fn drawing(&mut self) -> Result<&mut ferrite_gfx::List, Fault> {
        if self.drawing.words().len() > FRAME_WORDS {
            return Err(Fault::OutOfMemory);
        }
        Ok(&mut self.drawing)
    }

    /// `Screen.Show()`: the frame recorded so far goes to the host; the next
    /// one starts empty.
    pub(crate) fn show(&mut self) {
        self.shown = Some(core::mem::take(&mut self.drawing));
    }

    /// `Ferrite.View` objects with a render node.
    pub fn nodes_live(&self) -> usize {
        self.nodes.len()
    }

    /// View `view`'s node, made empty at first.
    pub(crate) fn node(&mut self, view: u32) -> &mut ferrite_gfx::Node {
        self.nodes.entry(view).or_insert_with(|| {
            let list = alloc::sync::Arc::new(ferrite_gfx::List::new());
            ferrite_gfx::Node::new(list, 0, 0, 0, 0, false)
        })
    }

    /// `View.Record`: what is drawn from now on is `view`'s own list.
    pub(crate) fn record(&mut self, view: u32) -> Result<(), Fault> {
        if self.recording.len() >= RECORDING_DEPTH {
            return Err(Fault::StackOverflow);
        }
        let outer = core::mem::take(&mut self.drawing);
        self.recording.push((view, outer));
        Ok(())
    }

    /// `View.Recorded`: the list recorded since `View.Record` becomes the
    /// innermost view's; drawing goes on where it was.
    pub(crate) fn recorded(&mut self) {
        if let Some((view, outer)) = self.recording.pop() {
            let list = core::mem::replace(&mut self.drawing, outer);
            self.node(view).list = alloc::sync::Arc::new(list);
        }
    }

    /// `View.Show`: the frame is `root`'s node over black, with the nodes
    /// it reaches as they are now (their lists shared, not copied).
    pub(crate) fn show_view(&mut self, root: u32) {
        let mut frame = ferrite_gfx::List::new();
        frame.clear(0xff00_0000);
        frame.node(root);
        let mut table = alloc::collections::BTreeMap::new();
        let mut todo = alloc::vec![root];
        while let Some(id) = todo.pop() {
            if table.contains_key(&id) {
                continue;
            }
            let Some(node) = self.nodes.get(&id) else {
                continue;
            };
            for op in node.list.ops() {
                if let ferrite_gfx::Op::Node(child) = op {
                    todo.push(child);
                }
            }
            table.insert(id, node.clone());
        }
        frame.set_nodes(table);
        self.shown = Some(frame);
    }

    /// `Ferrite.Sound` object `h` has frames `pcm` now: given to the system
    /// (the ones it had before forgotten there).
    pub(crate) fn sound_loaded(&mut self, h: u32, pcm: ferrite_audio::Pcm) {
        let millis = pcm.millis();
        let id = self.system.map_or(0, |s| s.sound_load(self.pid, pcm));
        let old = self.sounds.insert(h, Sound { millis, id });
        if let (Some(s), Some(old)) = (self.system, old)
            && old.id != 0
        {
            s.sound_unload(self.pid, old.id);
        }
    }

    /// `Process.Send`: to this process itself, else through the system.
    pub(crate) fn send_to(&mut self, pid: u32, what: i32, arg: i32, text: Option<&str>) -> bool {
        if pid == self.pid {
            return self.deliver(what, arg, text);
        }
        self.system.is_some_and(|s| s.send(pid, what, arg, text))
    }

    /// `Process.SendShared`: `region` with the message, to this process itself, else through
    /// the host's [`memory::Shares`] (none: refused).
    pub(crate) fn send_shared(&mut self, pid: u32, what: i32, arg: i32, text: Option<&str>, region: memory::Region, writable: bool) -> bool {
        // (what it may only read, it gives only to read)
        let writable = writable && region.writable;
        if pid == self.pid {
            let r = memory::Region { memory: region.memory, writable };
            return self.deliver_with(what, arg, text, self.now, Some(r));
        }
        self.shares.is_some_and(|s| s.send(pid, what, arg, text, &region.memory, writable))
    }

    /// `Looper.Post` / `PostDelayed`: `action` to run `delay_us` from now.
    pub(crate) fn post(&mut self, action: u32, delay_us: u64) -> Result<(), Fault> {
        self.post_at(action, self.now.saturating_add(delay_us), false)
    }

    /// `Looper.PostFrame`: `action` to run with the next frame's: at the
    /// frame others already wait for, else a frame's time after the last
    /// one (now, when that has passed). So what is posted from a frame's
    /// callbacks runs a frame later, however long they took. With the
    /// display's ticks known (`vsync`), that later frame is at the tick
    /// nearest to a frame's time on: the frames then come with the
    /// display's. While frames are held, it waits for them.
    pub(crate) fn post_frame(&mut self, action: u32) -> Result<(), Fault> {
        if self.frames_held {
            return self.post_at(action, u64::MAX, true);
        }
        if self.frame_at <= self.now {
            let next = self.frame_at.saturating_add(self.frame_us);
            self.frame_at = if next <= self.now {
                self.now
            } else if self.vsync != 0 && self.frame_us != 0 && next >= self.vsync {
                let ticks = (next - self.vsync + self.frame_us / 2) / self.frame_us;
                let at = self.vsync + ticks * self.frame_us;
                if at <= self.now {
                    at + self.frame_us
                } else {
                    at
                }
            } else {
                next
            };
        }
        self.post_at(action, self.frame_at, true)
    }

    /// No frame comes from now on (`hold`: the window isn't shown), or
    /// frames come again: what `Looper.PostFrame` posted and posts waits
    /// meanwhile, and runs at once after (an animation stands still while
    /// its window is hidden, and costs nothing).
    pub fn hold_frames(&mut self, hold: bool) {
        if hold == self.frames_held {
            return;
        }
        self.frames_held = hold;
        let due = if hold { u64::MAX } else { self.now };
        for m in self.messages.iter_mut().filter(|m| m.frame) {
            m.due = due;
        }
        if !hold {
            self.frame_at = self.now;
        }
    }

    /// `action` to run once `now` reaches `due` (`frame`: for a frame).
    fn post_at(&mut self, action: u32, due: u64, frame: bool) -> Result<(), Fault> {
        let class = self.heap.class_of(action).ok_or(Fault::NullReference)?;
        let action_class = self.prog.class(ACTION).ok_or(Fault::BadAccess)?;
        if !self.prog.is_instance(class, action_class) || self.invoke_slot == NONE {
            return Err(Fault::InvalidCast);
        }
        if !self.quit {
            self.posted += 1;
            self.messages.push(Message {
                due,
                seq: self.posted,
                frame,
                work: Work::Action(action),
            });
        }
        Ok(())
    }

    /// `Looper.PostMicrotask`: `action` to run once the frames are empty, before the
    /// looper's next message (Dart's `scheduleMicrotask`).
    pub(crate) fn post_micro(&mut self, action: u32) -> Result<(), Fault> {
        let class = self.heap.class_of(action).ok_or(Fault::NullReference)?;
        let action_class = self.prog.class(ACTION).ok_or(Fault::BadAccess)?;
        if !self.prog.is_instance(class, action_class) || self.invoke_slot == NONE {
            return Err(Fault::InvalidCast);
        }
        if !self.quit {
            self.micro.push_back(Micro::Action(action));
        }
        Ok(())
    }

    /// `suspend`: a `Ferrite.Continuation` holding a copy of the top frame's registers
    /// (method `mi`, at `base`), to go on at `pc` (Dart's `_SuspendState`). The frame
    /// itself goes on.
    fn suspend(&mut self, mi: u32, pc: u32, base: usize) -> Result<u32, Fault> {
        let (class, refs_slot, words_slot) = self.cont.ok_or(Fault::BadAccess)?;
        let n = self.prog.methods[mi as usize].regs as usize;
        let mark = self.kept();
        let r = (|| {
            let refs = self.alloc(builtin::ARRAY_REF, n)?;
            self.keep(refs);
            let words = self.alloc(builtin::ARRAY_PRIM, n)?;
            self.keep(words);
            let k = self.new_object(class)?;
            // (after the allocations: a collection doesn't change a handle)
            let m = &self.prog.methods[mi as usize];
            for r in 0..n {
                let to = if m.is_ref_reg(r) { refs } else { words };
                self.heap.set(to, r, self.regs[base + r]);
            }
            self.heap.set(k, refs_slot as usize, refs);
            self.heap.set(k, words_slot as usize, words);
            Ok(k)
        })();
        self.release(mark);
        let k = r?;
        self.suspended.insert(k, (mi, pc, false));
        Ok(k)
    }

    /// `Continuation.Resume`: `k`'s frame to go on as a microtask. Once: a continuation
    /// that isn't suspended, or is already to go on, is an `InvalidOperationException`.
    pub(crate) fn schedule_resume(&mut self, k: u32) -> Result<(), Fault> {
        match self.suspended.get_mut(&k) {
            Some((_, _, scheduled)) if !*scheduled => *scheduled = true,
            _ => return Err(Fault::NotSuspended),
        }
        if !self.quit {
            self.micro.push_back(Micro::Resume(k));
        }
        Ok(())
    }

    /// Frame 0 for a continuation `k` going on: its method at the pc it was saved for, its
    /// registers as they were (each from its kind's array: whatever is there, a register
    /// is only a word of its kind).
    fn enter_resumed(&mut self, k: u32) -> Result<bool, Fault> {
        let Some((mi, pc, _)) = self.suspended.remove(&k) else {
            return Ok(false);
        };
        let (_, refs_slot, words_slot) = self.cont.ok_or(Fault::BadAccess)?;
        let refs = self.heap.get(k, refs_slot as usize).ok_or(Fault::BadAccess)?;
        let words = self.heap.get(k, words_slot as usize).ok_or(Fault::BadAccess)?;
        let n = self.prog.methods[mi as usize].regs as usize;
        let fits = |h: u32, class: u32| self.heap.class_of(h) == Some(class) && self.heap.slots_of(h) == Some(n);
        if !fits(refs, builtin::ARRAY_REF) || !fits(words, builtin::ARRAY_PRIM) {
            return Err(Fault::BadAccess);
        }
        self.reserve(0, mi)?;
        self.enter(mi, 0, 0, NO_RET);
        let m = &self.prog.methods[mi as usize];
        for r in 0..n {
            let from = if m.is_ref_reg(r) { refs } else { words };
            self.regs[r] = self.heap.get(from, r).unwrap_or(0);
        }
        self.frames.last_mut().unwrap().pc = pc;
        Ok(true)
    }

    /// `Looper.Quit`: nothing more runs once the running method returns.
    pub(crate) fn quit(&mut self) {
        self.quit = true;
        self.handler = 0;
        self.messages.clear();
        self.micro.clear();
        self.stop_isolates();
        for c in core::mem::take(&mut self.http) {
            if c.outcome.is_none()
                && let Some(s) = self.system
            {
                s.http_cancel(self.pid, c.id);
            }
        }
    }

    /// Request `id`'s outcome has come (the host's [`System::http_start`]):
    /// the call's action runs on the looper. False: the app no longer
    /// waits for it.
    pub fn http_done(&mut self, id: u32, outcome: ferrite_net::Outcome) -> bool {
        let now = self.now;
        if self.quit {
            return false;
        }
        let Some(c) = self.http.iter_mut().find(|c| c.id == id && c.outcome.is_none()) else {
            return false;
        };
        c.outcome = Some(outcome);
        let action = c.action;
        self.posted += 1;
        self.messages.push(Message {
            due: now,
            seq: self.posted,
            frame: false,
            work: Work::Action(action),
        });
        true
    }

    /// Whether a request waits for its outcome (the looper waits for it).
    pub fn http_waiting(&self) -> bool {
        self.http.iter().any(|c| c.outcome.is_none())
    }

    /// `HttpCall.Begin`: `request` started, `action` to run when its
    /// outcome comes; its id. With no network (or too many at once), the
    /// outcome is an error at once.
    pub(crate) fn http_begin(&mut self, action: u32, request: Result<ferrite_net::Request, String>) -> Result<u32, Fault> {
        let class = self.heap.class_of(action).ok_or(Fault::NullReference)?;
        let action_class = self.prog.class(ACTION).ok_or(Fault::BadAccess)?;
        if !self.prog.is_instance(class, action_class) || self.invoke_slot == NONE {
            return Err(Fault::InvalidCast);
        }
        self.http_last = self.http_last.wrapping_add(1).max(1);
        let id = self.http_last;
        self.http.push(HttpCall {
            id,
            action,
            outcome: None,
        });
        let failed = match request {
            Err(e) => Some(e),
            Ok(_) if self.http.len() > HTTP_MAX => Some(String::from("Too many requests at once")),
            Ok(r) => match self.system {
                Some(s) if s.http_start(self.pid, id, r) => None,
                _ => Some(String::from("There is no network here")),
            },
        };
        if let Some(e) = failed {
            self.http_done(id, Err(e));
        }
        Ok(id)
    }

    /// `HttpCall.End`: the call is done with request `id` (cancelled if it
    /// is still on its way).
    pub(crate) fn http_end(&mut self, id: u32) {
        if let Some(i) = self.http.iter().position(|c| c.id == id) {
            let c = self.http.remove(i);
            if c.outcome.is_none()
                && let Some(s) = self.system
            {
                s.http_cancel(self.pid, id);
            }
        }
    }

    /// Request `id`'s outcome, if it has come.
    pub(crate) fn http_outcome(&self, id: u32) -> Option<&ferrite_net::Outcome> {
        self.http.iter().find(|c| c.id == id)?.outcome.as_ref()
    }

    /// What to run when the frames are empty: the constructor, `Main`,
    /// then the messages due at `now`. Err: wait or done (nothing queued,
    /// and no handler for messages from outside).
    fn next_entry(&mut self) -> Result<Entry, Slice> {
        if let (Some(mi), Some(&obj)) = (self.queued.pop(), self.pinned.first()) {
            return Ok(Entry::Call(mi, obj));
        }
        if !self.quit
            && let Some(m) = self.micro.pop_front()
        {
            return Ok(match m {
                // checked at `post_micro`: an Action
                Micro::Action(a) => Entry::Call(self.method_in_slot(a, self.invoke_slot), a),
                Micro::Resume(k) => Entry::Resume(k),
            });
        }
        match self.main_next() {
            Next::Done => return Err(Slice::Done),
            Next::At(due) if due > self.now || due == u64::MAX => return Err(Slice::Wait(due)),
            Next::At(_) => {}
        }
        let i = self.next_message().map_or(0, |(i, _)| i);
        Ok(match self.messages.remove(i).work {
            Work::Action(action) => {
                // checked at `post`: an Action, so its class has the slot
                Entry::Call(self.method_in_slot(action, self.invoke_slot), action)
            }
            Work::External { what, arg, text, at, region } => Entry::External { what, arg, text, at, region },
            Work::Isolate(obj, came) => Entry::Isolate(obj, came),
            Work::Transaction(t) => Entry::Transaction(t),
        })
    }

    /// The looper's next message: its index and when it is due.
    fn next_message(&self) -> Option<(usize, u64)> {
        self.messages
            .iter()
            .enumerate()
            .min_by_key(|(_, m)| (m.due, m.seq))
            .map(|(i, m)| (i, m.due))
    }

    /// When the looper has something to run (frames empty): the constructor and `Main`
    /// at once, then its messages by time; `At(u64::MAX)` while it waits for what may come
    /// (a message handler, an HTTP call, Binder's nodes other processes hold, a death to be
    /// told of); `Done` once nothing can, or after `Looper.Quit()`.
    fn main_next(&self) -> Next {
        if !self.queued.is_empty() && !self.pinned.is_empty() {
            return Next::At(0);
        }
        if self.quit {
            return Next::Done;
        }
        if !self.micro.is_empty() {
            return Next::At(0);
        }
        match self.next_message() {
            Some((_, due)) => Next::At(due),
            None if self.handler != 0 || self.http_waiting() || self.binder.keeps_alive() || self.has_isolates() => {
                Next::At(u64::MAX)
            }
            None => Next::Done,
        }
    }

    /// The method in vtable slot `slot` of `obj`'s class.
    fn method_in_slot(&self, obj: u32, slot: u32) -> u32 {
        let class = self.heap.class_of(obj).unwrap_or(0);
        self.prog.classes[class as usize].vtable[slot as usize]
    }

    /// Frame 0 for `entry`: its method and arguments (an external
    /// message's text allocated here: it may collect). False: an external
    /// message without a handler, dropped.
    fn enter_entry(&mut self, entry: Entry) -> Result<bool, Fault> {
        let (mi, args) = match entry {
            Entry::Isolate(obj, came) => return self.enter_isolate(obj, *came),
            Entry::Resume(k) => {
                self.event = None;
                self.received = None;
                return self.enter_resumed(k);
            }
            Entry::Transaction(t) => {
                self.event = None;
                self.received = None;
                return self.enter_transaction(*t);
            }
            Entry::Call(mi, obj) => {
                self.event = None;
                self.received = None;
                (mi, [obj, 0, 0, 0])
            }
            Entry::External { what, arg, text, at, region } => {
                if self.handler == 0 {
                    return Ok(false);
                }
                self.event = Some(at);
                self.received = region;
                let text = match text {
                    Some(t) => self.new_string(t.as_bytes())?,
                    None => 0,
                };
                // checked at `set_handler`: a MessageHandler
                let mi = self.method_in_slot(self.handler, self.handler_slot);
                (mi, [self.handler, what as u32, arg as u32, text])
            }
        };
        let argc = self.prog.methods[mi as usize].params.len().min(args.len());
        self.reserve(0, mi)?;
        self.regs[..argc].copy_from_slice(&args[..argc]);
        self.enter(mi, 0, argc, NO_RET);
        Ok(true)
    }

    /// `start`, then `resume` until done; time is virtual (a wait moves
    /// `now` to the next message's time at once).
    pub fn run_main<H: Host>(&mut self, host: &mut H) -> Result<(), FaultAt> {
        self.start()?;
        loop {
            match self.resume(host, u64::MAX)? {
                Slice::Yield => {}
                // nothing more can come
                Slice::Wait(u64::MAX) | Slice::Done => return Ok(()),
                Slice::Wait(t) => self.now = t,
            }
        }
    }

    /// Run about `budget` more instructions of the program `start` set up
    /// (a call a native makes runs to its end first): the constructor,
    /// `Main()`, then the looper's messages as they come due (`now`). `Wait`
    /// when the next one isn't due yet (or, with a `MessageHandler`, till
    /// one is delivered), `Done` once none is left; a fault ends the program
    /// (frames and messages gone).
    pub fn resume<H: Host>(&mut self, host: &mut H, budget: u64) -> Result<Slice, FaultAt> {
        let host_end = self.steps.saturating_add(budget);
        // an isolate's messages in, its own isolates' turns (`isolate.rs`)
        match self.isolates_turn(host) {
            Ok(next) => self.isolates_next = next,
            Err(fault) => {
                self.end();
                return Err(FaultAt { fault, method: NONE, pc: 0 });
            }
        }
        loop {
            // several threads, or the one blocked: who runs now (`threads.rs`)
            if self.threads.busy()
                && let Err(s) = self.schedule()
            {
                if s == Slice::Done {
                    self.end_threads();
                }
                return Ok({ let s = self.idle(s); self.with_isolates(s) });
            }
            self.slice_end = host_end.min(self.threads.switch_at);
            if self.threads.cur != 0 {
                match self.run_worker(host) {
                    Ok(true) => continue,
                    // blocked, its slice over: another's turn
                    Ok(false) if self.threads.busy() && self.steps < host_end => continue,
                    Ok(false) => return Ok(Slice::Yield),
                    Err(fault) => {
                        let (method, pc) = self.fault_place(fault);
                        // (the report names the thread: `fault_text`)
                        self.faulted_on = Some(self.thread_label(self.threads.cur));
                        self.end();
                        return Err(FaultAt { fault, method, pc });
                    }
                }
            }
            if self.frames.is_empty() {
                let entry = match self.next_entry() {
                    Ok(e) => e,
                    Err(s) => return Ok({ let s = self.idle(s); self.with_isolates(s) }),
                };
                self.worked_at = self.now;
                self.idle_owed = true;
                match self.enter_entry(entry) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(fault) => {
                        self.end();
                        return Err(FaultAt {
                            fault,
                            method: NONE,
                            pc: 0,
                        });
                    }
                }
            }
            // waiting in a Binder transaction: one that comes in meanwhile is served on top of
            // it, else nothing runs till its reply comes
            if self.binder_waiting() {
                let Some(t) = self.take_incoming() else {
                    return Ok(Slice::Wait(u64::MAX));
                };
                if let Err(fault) = self.enter_transaction(*t) {
                    self.end();
                    return Err(FaultAt { fault, method: NONE, pc: 0 });
                }
                continue;
            }
            let floor = self.serving_floor();
            self.can_block = true;
            let r = self.run(host, floor);
            self.can_block = false;
            match r {
                Ok(true) if self.serves_at(floor) && self.frames.len() == floor => {
                    self.served(None);
                    if floor > 0 {
                        continue;
                    }
                    if cfg!(feature = "preempted") {
                        return Ok(Slice::Yield);
                    }
                }
                // (preempted: no budget, back after each entry as a looper's message, so the
                // host sends its frame and looks at its mail)
                Ok(true) if cfg!(feature = "preempted") => return Ok(Slice::Yield),
                Ok(true) => continue,
                Ok(false) if self.binder_waiting() => continue,
                // blocked (a thread's wait), its slice over: another's turn
                Ok(false) if self.threads.busy() && self.steps < host_end => continue,
                Ok(false) => return Ok(Slice::Yield),
                // a transaction served threw: its caller gets the exception, the looper goes on
                Err(Fault::Thrown(h)) if self.serves_at(floor) => {
                    let text = self.exception_text(h);
                    self.frames.truncate(floor);
                    self.served(Some(text));
                }
                Err(fault) => {
                    let (method, pc) = self.fault_place(fault);
                    self.end();
                    return Err(FaultAt { fault, method, pc });
                }
            }
        }
    }

    /// The looper would wait (`slice`): if it has been idle `IDLE_AFTER_US`
    /// since it last ran something and the heap is over half full, collect
    /// now rather than in the middle of the next animation, if the last
    /// collection's pace says it is done before the next message is due
    /// (`IDLE_DEADLINE_US` at most). Not idle that long yet: wait till it
    /// is (a message due sooner comes first, and is work).
    fn idle(&mut self, slice: Slice) -> Slice {
        let Slice::Wait(due) = slice else {
            return slice;
        };
        // (nothing to gain: no wake for it)
        if !self.idle_owed || !self.heap.idle_worth() {
            return slice;
        }
        let at = self.worked_at.saturating_add(IDLE_AFTER_US);
        if self.now < at {
            return Slice::Wait(due.min(at));
        }
        self.idle_owed = false;
        let deadline = due.min(self.now.saturating_add(IDLE_DEADLINE_US));
        if self.now.saturating_add(self.collect_us()) <= deadline {
            self.collect();
            self.idle_collections += 1;
            // as an allocation's collection: a quarter full of live data,
            // grow
            if self.heap.tight(0) {
                self.heap.grow_for(0);
            }
        }
        slice
    }

    /// The host's clock now (µs): read live when it can be, never before
    /// the turn's `now`.
    pub(crate) fn time_now(&self) -> u64 {
        self.time_us.map_or(self.now, |f| f().max(self.now))
    }

    /// A collection's time now (µs) at the last one's pace (0: unknown).
    fn collect_us(&self) -> u64 {
        let (ticks, words) = self.gc_cost;
        if words == 0 || self.clock_per_us == 0 {
            return 0;
        }
        let used = self.heap.stats().used_words as u64;
        used * ticks / words / self.clock_per_us as u64
    }

    /// A fault: the program ends (nothing left to run, nothing taken).
    fn end(&mut self) {
        self.end_threads();
        self.frames.clear();
        self.queued.clear();
        self.quit();
    }

    /// Call method `mi` with `args` (its parameter count) and run it to
    /// completion.
    pub fn invoke<H: Host>(&mut self, host: &mut H, mi: u32, args: &[u32]) -> Result<u32, FaultAt> {
        let can_block = core::mem::replace(&mut self.can_block, false);
        let r = self.invoke_now(host, mi, args);
        self.can_block = can_block;
        r
    }

    fn invoke_now<H: Host>(&mut self, host: &mut H, mi: u32, args: &[u32]) -> Result<u32, FaultAt> {
        let depth = self.frames.len();
        let base = self.frames.last().map_or(0, |f| f.end as usize);
        let m = &self.prog.methods[mi as usize];
        let result = if args.len() != m.params.len() {
            Err(Fault::BadAccess)
        } else if m.is(flags::NATIVE) {
            let n = self.prog.methods[mi as usize].native;
            if n.permission & !self.prog.permissions != 0 {
                Err(Fault::PermissionDenied)
            } else if n.id & intrinsics::BIT != 0 {
                self.intrinsic(n.id & !intrinsics::BIT, args)
            } else {
                self.call_host(host, n.id, args)
            }
        } else {
            self.reserve(base, mi)
                .map(|()| {
                    self.regs[base..base + args.len()].copy_from_slice(args);
                    self.enter(mi, base, args.len(), NO_RET);
                })
                .and_then(|()| self.run(host, depth))
                .map(|_| self.ret)
        };
        result.map_err(|fault| {
            let (method, pc) = match self.fault_place(fault) {
                (NONE, _) => (mi, 0),
                p => p,
            };
            self.frames.truncate(depth);
            FaultAt { fault, method, pc }
        })
    }

    /// The host's native `id`: it may run the VM again (`Host::call_vm`, `invoke`), so the
    /// instruction that called it is where it was, and what it kept is let go, when it
    /// returns.
    fn call_host<H: Host>(&mut self, host: &mut H, id: u32, args: &[u32]) -> Result<u32, Fault> {
        let (at, mark) = (self.at, self.locals.len());
        // (the VM it runs again can't wait: the native's frames are the host's)
        let can_block = core::mem::replace(&mut self.can_block, false);
        let r = host.call_vm(id, args, self);
        self.can_block = can_block;
        self.at = at;
        self.locals.truncate(mark);
        r
    }

    /// Where `fault` happened: an exception where it was thrown, else the
    /// top frame's instruction; at the module's offset (an inlined call's
    /// faults at the call, `Program::origin`).
    fn fault_place(&self, fault: Fault) -> (u32, u32) {
        let (method, pc) = match (fault, self.frames.last()) {
            (Fault::Thrown(_), _) => self.thrown_at,
            (_, Some(f)) => (f.method, f.pc),
            (_, None) => (NONE, 0),
        };
        (method, self.prog.origin(method, pc))
    }

    /// The exception a fault is thrown as: an object of `class`, with a message for the
    /// threads' (the others' the class's own).
    fn fault_object(&mut self, fault: Fault, class: u32) -> Result<u32, Fault> {
        let message = match fault {
            Fault::CantWait => "A thread can't wait in a native's call into the VM.",
            Fault::WrongThread => "Only the looper's thread may draw and touch views.",
            Fault::InIsolate => "An isolate can't draw, touch views, use HTTP or Binder.",
            Fault::NotSuspended => "The continuation isn't suspended, or goes on already.",
            _ => return self.new_object(class),
        };
        let slot = self.prog.class("Ferrite.Exception").and_then(|e| self.prog.find_field(e, "message"));
        let text = self.new_string(message.as_bytes())?;
        let mark = self.kept();
        self.keep(text);
        let h = self.new_object(class);
        self.release(mark);
        let h = h?;
        if let Some(slot) = slot {
            self.heap.set(h, slot as usize, text);
        }
        Ok(h)
    }

    /// The exception class a fault is thrown as (the framework's), if it
    /// is one a program may catch.
    fn exception_class(&self, fault: Fault) -> Option<u32> {
        let name = match fault {
            Fault::NullReference => "Ferrite.NullReferenceException",
            Fault::DivideByZero => "Ferrite.DivideByZeroException",
            Fault::InvalidCast => "Ferrite.InvalidCastException",
            Fault::IndexOutOfRange => "Ferrite.IndexOutOfRangeException",
            Fault::NegativeSize => "Ferrite.OverflowException",
            Fault::Format => "Ferrite.FormatException",
            Fault::CantWait | Fault::WrongThread | Fault::InIsolate | Fault::NotSuspended => {
                "Ferrite.InvalidOperationException"
            }
            _ => return None,
        };
        self.prog.class(name)
    }

    /// `fault` in the frames above `depth` as an exception: the first
    /// handler that covers the instruction and takes it, from the top
    /// frame down (a frame without one is left). Err: none did (the frames
    /// are back to `depth`), or a fault that isn't an exception.
    fn catch(&mut self, fault: Fault, depth: usize) -> Result<(), Fault> {
        let exc = match fault {
            Fault::Thrown(h) => h,
            f => {
                let Some(class) = self.exception_class(f) else {
                    return Err(f);
                };
                let method = self.frames.last().map_or(NONE, |f| f.method);
                let h = self.fault_object(f, class)?;
                // the instruction that faulted
                self.thrown_at = (method, self.at);
                h
            }
        };
        // the top frame's instruction is `at`; a caller's, its call (its
        // pc is past it)
        let mut at = self.at;
        self.note_trace(exc, at);
        while self.frames.len() > depth {
            let f = *self.frames.last().unwrap();
            let class = self.heap.class_of(exc).ok_or(Fault::BadAccess)?;
            let m = &self.prog.methods[f.method as usize];
            let found = m.handlers.iter().find(|h| {
                (h.start as u32) <= at
                    && at < h.end as u32
                    && (h.class == NONE || self.prog.is_instance(class, h.class))
            });
            if let Some(h) = found {
                let (reg, target) = (f.base as usize + h.reg as usize, h.target as u32);
                self.regs[reg] = exc;
                self.frames.last_mut().unwrap().pc = target;
                return Ok(());
            }
            self.frames.pop();
            at = self.frames.last().map_or(0, |f| f.pc.wrapping_sub(1));
        }
        Err(Fault::Thrown(exc))
    }

    /// Exception `exc`'s stack trace, where it is first thrown (one thrown
    /// again keeps its own): the frames' methods and places, the innermost
    /// first (its instruction `at`, each caller's call), at most
    /// [`TRACE_FRAMES`], as pairs (method, the module's offset) in its
    /// hidden `trace` (`Exception.StackTrace`). Without room for it, none.
    fn note_trace(&mut self, exc: u32, at: u32) {
        let Some(slot) = self.trace_slot(exc) else {
            return;
        };
        if self.heap.get(exc, slot) != Some(0) {
            return;
        }
        let mut words = Vec::new();
        for (i, f) in self.frames.iter().rev().take(TRACE_FRAMES).enumerate() {
            let pc = if i == 0 { at } else { f.pc.wrapping_sub(1) };
            words.push(f.method);
            words.push(self.prog.origin(f.method, pc));
        }
        let mark = self.kept();
        self.keep(exc);
        let a = self.alloc(builtin::ARRAY_PRIM, words.len());
        self.release(mark);
        let Ok(a) = a else {
            return;
        };
        if let Some(w) = self.heap.words_mut(a) {
            w.copy_from_slice(&words);
            self.heap.set(exc, slot, a);
        }
    }

    /// The slot of `Exception`'s hidden `trace` in object `exc`, if it is an exception.
    fn trace_slot(&self, exc: u32) -> Option<usize> {
        let e = self.prog.class("Ferrite.Exception")?;
        let class = self.heap.class_of(exc)?;
        if !self.prog.is_instance(class, e) {
            return None;
        }
        self.prog.find_field(e, "trace").map(|s| s as usize)
    }

    /// A stack trace (`Exception.StackTrace`) of the pairs (method, the
    /// module's offset) in `words`: a line a frame, `   at App.Program.Main
    /// in main.fr:line 12` (a module without lines: `(at 12)`, its offset).
    pub(crate) fn trace_text(&self, words: &[u32]) -> String {
        let mut out = String::new();
        for pair in words.chunks_exact(2) {
            let (m, pc) = (pair[0], pair[1]);
            let Some(d) = self.prog.methods.get(m as usize) else {
                continue;
            };
            let class = self.prog.classes.get(d.def.class as usize).map_or("?", |c| c.name.as_str());
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&alloc::format!("   at {class}.{}", d.name));
            let file = (self.prog.literals.get(d.def.source as usize))
                .map(|f| String::from_utf8_lossy(f).into_owned());
            match (file, d.def.line_at(pc)) {
                (Some(f), Some(l)) => out.push_str(&alloc::format!(" in {f}:line {l}")),
                (None, Some(l)) => out.push_str(&alloc::format!(" line {l}")),
                _ => out.push_str(&alloc::format!(" (at {pc})")),
            }
        }
        out
    }

    /// The stack trace of the exception that ended this program by `f`
    /// (empty for a fault, or one without), to log after
    /// [`fault_text`](Self::fault_text).
    pub fn fault_trace(&self, f: FaultAt) -> String {
        let Fault::Thrown(h) = f.fault else {
            return String::new();
        };
        let words = (self.trace_slot(h))
            .and_then(|slot| self.heap.get(h, slot))
            .filter(|&a| a != 0 && self.heap.class_of(a) == Some(builtin::ARRAY_PRIM))
            .and_then(|a| self.heap.words(a));
        match words {
            Some(w) => self.trace_text(w),
            None => String::new(),
        }
    }

    /// What the user is told when this program stops by a fault or an
    /// uncaught exception, `result` ([`fault_text`](Self::fault_text)):
    /// the system's notice to the app in front, a title and the reason on
    /// the next line (`Errors has stopped` / `Ferrite.FormatException:
    /// ... in A.B at 12`); `app` is its package's id, the label its
    /// manifest's.
    pub fn stopped_notice(&self, app: &str, result: &str) -> String {
        let label = (self.prog.packages.iter())
            .find(|p| p.id == app)
            .and_then(|p| p.label.as_deref())
            .unwrap_or(app);
        let reason = result.strip_prefix("uncaught ").unwrap_or(result);
        alloc::format!("{label} has stopped\n{reason}")
    }

    /// How a program ended by `f`: `fault: NullReference in A.B at 12`, or
    /// for an exception no handler took `uncaught Ferrite.FormatException:
    /// its message in A.B at 12`.
    pub fn fault_text(&self, f: FaultAt) -> String {
        let at = match self.prog.methods.get(f.method as usize) {
            Some(d) => alloc::format!(
                " in {}.{} at {}",
                self.prog.classes[d.class as usize].name,
                self.prog.methods[f.method as usize].name,
                f.pc
            ),
            None => String::new(),
        };
        let on = match &self.faulted_on {
            Some(t) => alloc::format!(", on {t}"),
            None => String::new(),
        };
        match f.fault {
            Fault::Thrown(h) => alloc::format!("uncaught {}{at}{on}", self.exception_text(h)),
            fault => alloc::format!("fault: {fault:?}{at}{on}"),
        }
    }

    /// An exception's text: its class and its message (`Ferrite.Exception`'s
    /// `message` field), as an uncaught one is reported.
    pub fn exception_text(&self, h: u32) -> String {
        let Some(class) = self.heap.class_of(h) else {
            return "an exception".into();
        };
        let name = self
            .prog
            .classes
            .get(class as usize)
            .map_or("?", |c| c.name.as_str());
        let message = self
            .prog
            .class("Ferrite.Exception")
            .and_then(|e| self.prog.find_field(e, "message"))
            .and_then(|slot| self.heap.get(h, slot as usize))
            .filter(|&s| s != 0)
            .and_then(|s| read_str(&self.heap, s));
        match message {
            Some(m) => alloc::format!("{name}: {m}"),
            None => name.into(),
        }
    }

    /// Make room for method `mi`'s frame at `base`.
    fn reserve(&mut self, base: usize, mi: u32) -> Result<(), Fault> {
        let n = self.prog.methods[mi as usize].regs as usize;
        if self.frames.len() >= self.limits.max_frames || base + n > self.limits.max_regs {
            return Err(Fault::StackOverflow);
        }
        if self.regs.len() < base + n {
            self.regs.resize(base + n, 0);
        }
        Ok(())
    }

    /// Push method `mi`'s frame at `base`; its first `argc` registers hold the
    /// arguments, the rest are zeroed (references null). Its result goes to
    /// `regs[ret_to]` (`NO_RET`: only `ret`).
    fn enter(&mut self, mi: u32, base: usize, argc: usize, ret_to: u32) {
        let n = self.prog.methods[mi as usize].regs as usize;
        self.regs[base + argc..base + n].fill(0);
        self.frames.push(Frame {
            method: mi,
            pc: 0,
            base: base as u32,
            end: (base + n) as u32,
            ret_to,
            back: 0,
        });
    }

    /// Allocate an instance of `class`, collecting / growing as needed.
    fn new_object(&mut self, class: u32) -> Result<u32, Fault> {
        let slots = self.prog.classes[class as usize].slots as usize;
        self.alloc(class, slots)
    }

    /// A string holding `bytes`.
    /// A new string of UTF-8 `bytes` (invalid sequences are replaced).
    pub fn new_string(&mut self, bytes: &[u8]) -> Result<u32, Fault> {
        let text = String::from_utf8_lossy(bytes);
        let bytes = text.as_bytes();
        let chars = text.chars().count();
        let h = self.alloc(
            builtin::STRING,
            builtin::STRING_HEADER + bytes.len().div_ceil(4),
        )?;
        let w = self.heap.words_mut(h).ok_or(Fault::OutOfMemory)?;
        w[0] = bytes.len() as u32;
        w[1] = chars as u32;
        for (i, chunk) in bytes.chunks(4).enumerate() {
            let mut b = [0u8; 4];
            b[..chunk.len()].copy_from_slice(chunk);
            w[builtin::STRING_HEADER + i] = u32::from_le_bytes(b);
        }
        Ok(h)
    }

    /// Char `i` of string `h` (a code point): direct when the string is
    /// ASCII, else found by decoding.
    fn char_at(&self, h: u32, i: u32) -> Result<u32, Fault> {
        let w = self.heap.words(h).ok_or(Fault::BadAccess)?;
        let (bytes, chars) = (w[0], w[1]);
        if i >= chars {
            return Err(Fault::IndexOutOfRange);
        }
        if bytes == chars {
            let word = w[builtin::STRING_HEADER + i as usize / 4];
            return Ok(word.to_le_bytes()[i as usize % 4] as u32);
        }
        let s = read_str(&self.heap, h).ok_or(Fault::BadAccess)?;
        s.chars()
            .nth(i as usize)
            .map(|c| c as u32)
            .ok_or(Fault::IndexOutOfRange)
    }

    /// The bytes of a string register value (null = empty).
    /// String `h`'s (byte length, char count); null is "".
    fn str_header(&self, h: u32) -> Result<(usize, u32), Fault> {
        if h == 0 {
            return Ok((0, 0));
        }
        if self.heap.class_of(h) != Some(builtin::STRING) {
            return Err(Fault::BadAccess);
        }
        let bytes = self.heap.get(h, 0).ok_or(Fault::BadAccess)?;
        let chars = self.heap.get(h, 1).ok_or(Fault::BadAccess)?;
        Ok((bytes as usize, chars))
    }

    /// A new string of `bytes` bytes and `chars` chars, its text zeroed.
    /// `collect`: collect / grow for room; otherwise None when it doesn't
    /// fit (nothing done).
    fn alloc_string(
        &mut self,
        bytes: usize,
        chars: u32,
        collect: bool,
    ) -> Result<Option<u32>, Fault> {
        let slots = builtin::STRING_HEADER + bytes.div_ceil(4);
        let h = if collect {
            self.alloc(builtin::STRING, slots)?
        } else {
            match self.heap.alloc(builtin::STRING, slots) {
                Some(h) => h,
                None => return Ok(None),
            }
        };
        self.heap.set(h, 0, bytes as u32);
        self.heap.set(h, 1, chars);
        Ok(Some(h))
    }

    /// `a + b` (null is ""): the texts copied inside the heap, already
    /// valid UTF-8 with known char counts. None as `alloc_string`.
    fn concat(&mut self, a: u32, b: u32, collect: bool) -> Result<Option<u32>, Fault> {
        const TEXT: usize = builtin::STRING_HEADER * 4;
        let (la, ca) = self.str_header(a)?;
        let (lb, cb) = self.str_header(b)?;
        // a collection here keeps `a` and `b`: they are in registers
        let Some(h) = self.alloc_string(la + lb, ca + cb, collect)? else {
            return Ok(None);
        };
        let ok = (la == 0 || self.heap.copy_bytes(a, TEXT, h, TEXT, la))
            && (lb == 0 || self.heap.copy_bytes(b, TEXT, h, TEXT + la, lb));
        if ok {
            Ok(Some(h))
        } else {
            Err(Fault::BadAccess)
        }
    }

    /// A new string of `text` (`chars` code points). None as `alloc_string`.
    fn short_string(
        &mut self,
        text: &[u8],
        chars: u32,
        collect: bool,
    ) -> Result<Option<u32>, Fault> {
        let Some(h) = self.alloc_string(text.len(), chars, collect)? else {
            return Ok(None);
        };
        self.heap.write_bytes(h, builtin::STRING_HEADER * 4, text);
        Ok(Some(h))
    }

    /// `i2s` / `b2s` / `c2s` of `v` without a formatter (`f2s` isn't one of
    /// them). None as `alloc_string`.
    fn prim_text(&mut self, o: u8, v: u32, collect: bool) -> Result<Option<u32>, Fault> {
        let mut buf = [0u8; 11];
        match o {
            op::I2S => {
                let t = int_text(v as i32, &mut buf);
                let n = t.len();
                let (from, len) = (buf.len() - n, n);
                self.short_string(&buf[from..from + len], len as u32, collect)
            }
            op::C2S => {
                let t = char_of(v).encode_utf8(&mut buf);
                let n = t.len();
                self.short_string(&buf[..n], 1, collect)
            }
            _ => {
                let t: &[u8] = if v != 0 { b"true" } else { b"false" };
                self.short_string(t, t.len() as u32, collect)
            }
        }
    }

    /// `concat`: the parts (`cat` kind, register in the frame at `base`
    /// pairs) joined into one new string. Measured, allocated once, then
    /// written. A float part needs the formatter: without `collect` (a
    /// `tc` handler) it gives None as a full heap does.
    fn concat_parts(
        &mut self,
        parts: &[u8],
        base: usize,
        collect: bool,
    ) -> Result<Option<u32>, Fault> {
        const TEXT: usize = builtin::STRING_HEADER * 4;
        let mut buf = [0u8; 11];
        let (mut bytes, mut chars) = (0usize, 0u32);
        for p in parts.chunks_exact(2) {
            let v = self.regs[base + p[1] as usize];
            let (b, c) = match p[0] {
                op::cat::STR => self.str_header(v)?,
                op::cat::INT => {
                    let n = int_text(v as i32, &mut buf).len();
                    (n, n as u32)
                }
                op::cat::CHAR => (char_of(v).len_utf8(), 1),
                op::cat::BOOL => (if v != 0 { 4 } else { 5 }, if v != 0 { 4 } else { 5 }),
                _ if !collect => return Ok(None),
                _ => {
                    let n = float_text(f32::from_bits(v)).len();
                    (n, n as u32)
                }
            };
            bytes += b;
            chars += c;
        }
        // a collection here keeps the parts: they are in registers
        let Some(h) = self.alloc_string(bytes, chars, collect)? else {
            return Ok(None);
        };
        let mut at = TEXT;
        for p in parts.chunks_exact(2) {
            let v = self.regs[base + p[1] as usize];
            let ok = match p[0] {
                op::cat::STR => {
                    let (n, _) = self.str_header(v)?;
                    let ok = n == 0 || self.heap.copy_bytes(v, TEXT, h, at, n);
                    at += n;
                    ok
                }
                op::cat::INT => {
                    let t = int_text(v as i32, &mut buf);
                    let n = t.len();
                    let from = buf.len() - n;
                    let ok = self.heap.write_bytes(h, at, &buf[from..]);
                    at += n;
                    ok
                }
                op::cat::CHAR => {
                    let mut c = [0u8; 4];
                    let t = char_of(v).encode_utf8(&mut c);
                    at += t.len();
                    self.heap.write_bytes(h, at - t.len(), t.as_bytes())
                }
                op::cat::BOOL => {
                    let t: &[u8] = if v != 0 { b"true" } else { b"false" };
                    at += t.len();
                    self.heap.write_bytes(h, at - t.len(), t)
                }
                _ => {
                    let t = float_text(f32::from_bits(v));
                    at += t.len();
                    self.heap.write_bytes(h, at - t.len(), t.as_bytes())
                }
            };
            if !ok {
                return Err(Fault::BadAccess);
            }
        }
        Ok(Some(h))
    }

    /// `a == b` by content (null equals only null).
    fn str_eq(&self, a: u32, b: u32) -> Result<bool, Fault> {
        const TEXT: usize = builtin::STRING_HEADER * 4;
        if a == b {
            return Ok(true);
        }
        if a == 0 || b == 0 {
            return Ok(false);
        }
        let (la, ca) = self.str_header(a)?;
        let (lb, cb) = self.str_header(b)?;
        if la != lb || ca != cb {
            return Ok(false);
        }
        let ta = self.heap.slot_bytes(a).ok_or(Fault::BadAccess)?;
        let tb = self.heap.slot_bytes(b).ok_or(Fault::BadAccess)?;
        match (ta.get(TEXT..TEXT + la), tb.get(TEXT..TEXT + lb)) {
            (Some(x), Some(y)) => Ok(x == y),
            _ => Err(Fault::BadAccess),
        }
    }

    /// String `h`'s hash code (`op::hash::STR`).
    /// `hash`'s value of `v` by `how` (`op::hash`; `step`'s and compiled code's).
    pub(crate) fn hash_of(&self, how: u8, v: u32) -> Result<u32, Fault> {
        Ok(match how {
            op::hash::FLOAT if v == 0x8000_0000 => 0,
            op::hash::STR if v != 0 => self.str_hash(v)?,
            _ => v,
        })
    }

    /// `is` / `as` / `cast`'s result for `obj` and `class` (`step`'s and compiled code's).
    pub(crate) fn class_test(&self, o: u8, obj: u32, class: u32) -> Result<u32, Fault> {
        let yes = obj != 0 && {
            let c = self.heap.class_of(obj).ok_or(Fault::BadAccess)?;
            self.prog.is_instance(c, class)
        };
        Ok(match o {
            op::IS => yes as u32,
            op::AS if yes => obj,
            op::AS => 0,
            _ if yes || obj == 0 => obj,
            _ => return Err(Fault::InvalidCast),
        })
    }

    /// `ist` / `ast` / `castt`'s result for `obj` and type `t`.
    pub(crate) fn type_test(&mut self, o: u8, obj: u32, t: u32) -> Result<u32, Fault> {
        let yes = obj != 0 && self.types.is(&self.prog, &self.heap, obj, t);
        Ok(match o {
            op::IST => yes as u32,
            op::AST if yes => obj,
            op::AST => 0,
            _ if yes || obj == 0 && self.types.is_ref(t) => obj,
            _ => return Err(Fault::InvalidCast),
        })
    }

    /// `type` / `view` / `newt`'s result for operand `i` in context `ctx`. `collect`: a
    /// `newt` may make room (`step`'s; compiled code's leaves for it instead).
    pub(crate) fn type_op(&mut self, o: u8, i: u32, ctx: u32, collect: bool) -> Result<u32, Fault> {
        Ok(match o {
            op::TYPE => self.types.resolve_at(&self.prog, i, ctx),
            op::VIEW => self.types.view(&self.prog, ctx, i),
            _ => {
                // (checked at load)
                let (class, desc) = self.prog.newt(i).ok_or(Fault::BadAccess)?;
                let t = self.types.resolve_at(&self.prog, desc, ctx);
                let h = if collect {
                    self.new_object(class)?
                } else {
                    let slots = self.slots[class as usize] as usize;
                    self.heap.alloc(class, slots).ok_or(Fault::OutOfMemory)?
                };
                if let Some(s) = self.types.type_slot(&self.prog, class) {
                    self.heap.set(h, s as usize, t);
                }
                h
            }
        })
    }

    fn str_hash(&self, h: u32) -> Result<u32, Fault> {
        const TEXT: usize = builtin::STRING_HEADER * 4;
        let (len, _) = self.str_header(h)?;
        let t = self.heap.slot_bytes(h).ok_or(Fault::BadAccess)?;
        Ok(op::str_hash(t.get(TEXT..TEXT + len).ok_or(Fault::BadAccess)?))
    }

    /// The length of array `h` (of words, or a byte array's).
    fn array_len(&self, h: u32) -> Result<usize, Fault> {
        if h == 0 {
            return Err(Fault::NullReference);
        }
        match self.heap.class_of(h) {
            Some(builtin::ARRAY_PRIM | builtin::ARRAY_REF) => {
                self.heap.slots_of(h).ok_or(Fault::BadAccess)
            }
            Some(builtin::ARRAY_BYTE) => self.byte_len(h),
            _ => Err(Fault::BadAccess),
        }
    }

    /// Word array `h`'s slot `i` (checked; not a byte array).
    fn element(&self, h: u32, i: u32) -> Result<usize, Fault> {
        if h == 0 {
            return Err(Fault::NullReference);
        }
        let n = match self.heap.class_of(h) {
            Some(builtin::ARRAY_PRIM | builtin::ARRAY_REF) => {
                self.heap.slots_of(h).ok_or(Fault::BadAccess)?
            }
            _ => return Err(Fault::BadAccess),
        };
        if (i as usize) < n {
            Ok(i as usize)
        } else {
            Err(Fault::IndexOutOfRange)
        }
    }

    /// Byte array `h`'s length (checked against its words).
    fn byte_len(&self, h: u32) -> Result<usize, Fault> {
        let n = self.heap.get(h, 0).ok_or(Fault::BadAccess)? as usize;
        let words = self.heap.slots_of(h).ok_or(Fault::BadAccess)?;
        if n.div_ceil(4) + 1 > words {
            return Err(Fault::BadAccess);
        }
        Ok(n)
    }

    /// The length of byte array `h` (null, another class: a fault).
    pub(crate) fn byte_len_checked(&self, h: u32) -> Result<usize, Fault> {
        if h == 0 {
            return Err(Fault::NullReference);
        }
        if self.heap.class_of(h) != Some(builtin::ARRAY_BYTE) {
            return Err(Fault::BadAccess);
        }
        self.byte_len(h)
    }

    /// Byte `i` of byte array `h`: its word's slot and the bit shift.
    fn byte_at(&self, h: u32, i: u32) -> Result<(usize, u32), Fault> {
        if h == 0 {
            return Err(Fault::NullReference);
        }
        if self.heap.class_of(h) != Some(builtin::ARRAY_BYTE) {
            return Err(Fault::BadAccess);
        }
        if i as usize >= self.byte_len(h)? {
            return Err(Fault::IndexOutOfRange);
        }
        Ok((1 + i as usize / 4, (i % 4) * 8))
    }

    /// A new byte array of `n` zeros.
    fn new_bytes_zeroed(&mut self, n: usize) -> Result<u32, Fault> {
        let h = self.alloc(builtin::ARRAY_BYTE, 1 + n.div_ceil(4))?;
        self.heap.set(h, 0, n as u32);
        Ok(h)
    }

    /// A new byte array holding `bytes`.
    pub fn new_bytes(&mut self, bytes: &[u8]) -> Result<u32, Fault> {
        let h = self.new_bytes_zeroed(bytes.len())?;
        let w = self.heap.words_mut(h).ok_or(Fault::OutOfMemory)?;
        for (i, chunk) in bytes.chunks(4).enumerate() {
            let mut b = [0u8; 4];
            b[..chunk.len()].copy_from_slice(chunk);
            w[1 + i] = u32::from_le_bytes(b);
        }
        Ok(h)
    }

    /// The bytes of byte array `h`.
    pub fn bytes_of(&self, h: u32) -> Result<Vec<u8>, Fault> {
        if h == 0 {
            return Err(Fault::NullReference);
        }
        if self.heap.class_of(h) != Some(builtin::ARRAY_BYTE) {
            return Err(Fault::BadAccess);
        }
        let n = self.byte_len(h)?;
        let w = self.heap.words(h).ok_or(Fault::BadAccess)?;
        let mut out = Vec::with_capacity(n.div_ceil(4) * 4);
        for word in &w[1..1 + n.div_ceil(4)] {
            out.extend_from_slice(&word.to_le_bytes());
        }
        out.truncate(n);
        Ok(out)
    }

    /// Allocate `slots` zeroed words of class `class`.
    fn alloc(&mut self, class: u32, slots: usize) -> Result<u32, Fault> {
        if !self.heap.fits(slots) {
            self.collect();
            // a quarter full of live data: grow (at the limit, use what
            // fits)
            if self.heap.tight(slots) && !self.heap.grow_for(slots) && !self.heap.fits(slots) {
                return Err(Fault::OutOfMemory);
            }
        }
        self.heap.alloc(class, slots).ok_or(Fault::OutOfMemory)
    }

    /// Collect now: roots are the pinned handles and every frame's
    /// reference registers.
    pub fn collect(&mut self) {
        let t = self.clock.map(|c| c());
        let words = self.heap.stats().used_words as u64;
        self.collect_now();
        if let (Some(c), Some(t)) = (self.clock, t) {
            let ticks = c().wrapping_sub(t) as u64;
            self.gc_ticks += ticks;
            self.gc_cost = (ticks, words.max(1));
        }
    }

    fn collect_now(&mut self) {
        let Vm {
            prog,
            heap,
            regs,
            frames,
            pinned,
            locals,
            literals,
            messages,
            micro,
            suspended,
            handler,
            http,
            images,
            gifs,
            regions,
            sql,
            sounds,
            nodes,
            system,
            pid,
            binder,
            threads,
            kids,
            ..
        } = self;
        let methods = &prog.methods;
        let regs: &Vec<u32> = regs;
        let frame_refs = frames.iter().flat_map(|f| {
            let m = &methods[f.method as usize];
            let base = f.base as usize;
            (0..m.regs as usize)
                .filter(|&r| m.is_ref_reg(r))
                .map(move |r| regs[base + r])
        });
        let literals = literals.iter().copied();
        let posted = messages.iter().filter_map(|m| match m.work {
            Work::Action(a) => Some(a),
            Work::External { .. } | Work::Transaction(_) | Work::Isolate(..) => None,
        });
        let micro = micro.iter().map(|m| match *m {
            Micro::Action(h) | Micro::Resume(h) => h,
        });
        heap.collect(
            pinned
                .iter()
                .copied()
                .chain(locals.iter().copied())
                .chain(core::iter::once(*handler))
                .chain(literals)
                .chain(posted)
                .chain(micro)
                .chain(http.iter().map(|c| c.action))
                .chain(binder.roots())
                .chain(Vm::isolate_roots(kids))
                .chain(threads.roots(methods))
                .chain(frame_refs),
            &**prog,
        );
        // freed handles are reused only by later allocations
        images.retain(|&h, _| heap.is_live(h));
        suspended.retain(|&h, _| heap.is_live(h));
        gifs.retain(|&h, _| heap.is_live(h));
        regions.retain(|&h, _| heap.is_live(h));
        sql.swept(|h| heap.is_live(h));
        let system = *system;
        binder.swept(
            |h| heap.is_live(h),
            |h, n| {
                system.inspect(|s| {
                    s.binder(*pid, ferrite_abi::binder::Call::Release(h, n));
                });
            },
        );
        sounds.retain(|&h, s| {
            let live = heap.is_live(h);
            if !live && s.id != 0 {
                system.inspect(|sys| sys.sound_unload(*pid, s.id));
            }
            live
        });
        nodes.retain(|&h, _| heap.is_live(h));
    }

    /// Run until the frame stack is back to `depth`: threaded (`tc`), each
    /// instruction it leaves to `step`, or all of them in `step` (`threaded`
    /// off, or profiling).
    /// Ok(false): yielded (only the top-level run, `depth` 0, at
    /// `slice_end`).
    fn run<H: Host>(&mut self, host: &mut H, depth: usize) -> Result<bool, Fault> {
        let outer = core::mem::replace(&mut self.depth, depth);
        let r = self.run_to(host, depth);
        self.depth = outer;
        r
    }

    fn run_to<H: Host>(&mut self, host: &mut H, depth: usize) -> Result<bool, Fault> {
        // (`resume`'s: a slice's end, a Binder transaction's wait)
        let yields = self.can_block;
        loop {
            if yields && self.steps >= self.slice_end {
                return Ok(false);
            }
            if self.use_threaded() {
                let left = if yields {
                    self.slice_end - self.steps
                } else {
                    u64::MAX
                };
                let budget = left.min(tc::BUDGET as u64) as u32;
                #[cfg(all(feature = "aot", target_arch = "arm"))]
                let exit = aot::run(self, budget).unwrap_or_else(|| tc::run(self, budget));
                #[cfg(not(all(feature = "aot", target_arch = "arm")))]
                let exit = tc::run(self, budget);
                match exit {
                    tc::Exit::Done => return Ok(true),
                    tc::Exit::Budget if self.stopped() => {
                        return Err(Fault::Stopped);
                    }
                    // (a `preempted` build's: the host's word, `threads::SWITCH`)
                    tc::Exit::Budget if self.switch_now(yields) => return Ok(false),
                    tc::Exit::Budget | tc::Exit::Again => continue,
                    tc::Exit::Slow => {}
                }
            }
            match self.step(host, depth) {
                Ok(true) => return Ok(true),
                Ok(false) => {}
                Err(Fault::Blocked) => return Ok(false),
                Err(fault) => self.catch(fault, depth)?,
            }
            if self.steps & STOP_CHECK == 0 && self.stopped() {
                return Err(Fault::Stopped);
            }
        }
    }

    fn use_threaded(&self) -> bool {
        #[cfg(feature = "prof")]
        if self.prof.clock.is_some() {
            return false;
        }
        self.threaded
    }

    /// Run the instruction at the top frame's pc (the reference semantics:
    /// `tc`'s handlers do what this does). True when it returned to `depth`.
    fn step<H: Host>(&mut self, host: &mut H, depth: usize) -> Result<bool, Fault> {
        let f = *self.frames.last().unwrap();
        let base = f.base as usize;
        let pc = f.pc as usize;
        // SAFETY: a frame's method (checked when it was called)
        let method = unsafe { self.prog.methods.sealed(f.method as usize) };
        let frame_regs = method.regs as usize;
        let code = &method.code;
        let o = code[pc];
        self.at = pc as u32;
        let a = || code[pc + 1] as usize + base;
        let b = || code[pc + 2] as usize + base;
        let c = || code[pc + 3] as usize + base;
        let u16_at = |i: usize| u16::from_le_bytes([code[pc + i], code[pc + i + 1]]) as usize;
        self.steps += 1;
        #[cfg(feature = "prof")]
        self.prof.tick(Some(o));
        let mut next = pc + op::len(code, pc).unwrap_or(1);
        macro_rules! bin {
            ($f:expr) => {{
                let (x, y) = (self.regs[b()] as i32, self.regs[c()] as i32);
                self.regs[a()] = $f(x, y) as u32;
            }};
        }
        macro_rules! fbin {
            ($f:expr) => {{
                let x = f32::from_bits(self.regs[b()]);
                let y = f32::from_bits(self.regs[c()]);
                self.regs[a()] = $f(x, y);
            }};
        }
        match o {
            op::NOP => {}
            op::MOV => self.regs[a()] = self.regs[b()],
            op::CONST => {
                let v =
                    u32::from_le_bytes([code[pc + 2], code[pc + 3], code[pc + 4], code[pc + 5]]);
                self.regs[a()] = v;
            }
            op::RET | op::RET_VOID => {
                self.ret = if o == op::RET { self.regs[a()] } else { 0 };
                let f = self.frames.pop().unwrap();
                if o == op::RET && f.ret_to != NO_RET {
                    self.regs[f.ret_to as usize] = self.ret;
                }
                if self.frames.len() == depth {
                    #[cfg(feature = "prof")]
                    self.prof.tick(None);
                    return Ok(true);
                }
                return Ok(false);
            }
            op::JMP => next = u16_at(1),
            op::THROW => {
                let e = self.regs[a()];
                if e == 0 {
                    return Err(Fault::NullReference);
                }
                self.thrown_at = (f.method, pc as u32);
                return Err(Fault::Thrown(e));
            }
            op::SUSPEND => {
                let (d, target) = (a(), u16_at(2) as u32);
                self.regs[d] = self.suspend(f.method, target, base)?;
            }
            op::JZ | op::JNZ => {
                if (self.regs[a()] == 0) == (o == op::JZ) {
                    next = u16_at(2);
                }
            }
            op::JEQ..=op::JGE => {
                let (x, y) = (self.regs[a()] as i32, self.regs[b()] as i32);
                if op::compare(o - op::JEQ, x, y) {
                    next = u16_at(3);
                }
            }
            op::JEQI..=op::JGEI => {
                let k = u16_at(2) as i16 as i32;
                if op::compare(o - op::JEQI, self.regs[a()] as i32, k) {
                    next = u16_at(4);
                }
            }
            op::ADDI..=op::USHRI => {
                let k = u16_at(3) as i16 as i32;
                let x = self.regs[b()] as i32;
                // a zero divisor doesn't load
                let v = op::arith_imm(o, x, k).ok_or(Fault::DivideByZero)?;
                self.regs[a()] = v as u32;
            }
            op::ADD => bin!(i32::wrapping_add),
            op::SUB => bin!(i32::wrapping_sub),
            op::MUL => bin!(i32::wrapping_mul),
            op::DIV | op::REM => {
                let (x, y) = (self.regs[b()] as i32, self.regs[c()] as i32);
                if y == 0 {
                    return Err(Fault::DivideByZero);
                }
                let r = if o == op::DIV {
                    x.wrapping_div(y)
                } else {
                    x.wrapping_rem(y)
                };
                self.regs[a()] = r as u32;
            }
            op::AND => bin!(|x, y| x & y),
            op::OR => bin!(|x, y| x | y),
            op::XOR => bin!(|x, y| x ^ y),
            op::SHL => bin!(|x: i32, y: i32| x.wrapping_shl(y as u32)),
            op::SHR => bin!(|x: i32, y: i32| x.wrapping_shr(y as u32)),
            op::USHR => bin!(|x: i32, y: i32| (x as u32).wrapping_shr(y as u32)),
            op::NEG => self.regs[a()] = (self.regs[b()] as i32).wrapping_neg() as u32,
            op::NOT => self.regs[a()] = (self.regs[b()] == 0) as u32,
            op::INV => self.regs[a()] = !self.regs[b()],
            op::EQ => bin!(|x, y| x == y),
            op::NE => bin!(|x, y| x != y),
            op::LT => bin!(|x, y| x < y),
            op::LE => bin!(|x, y| x <= y),
            op::GT => bin!(|x, y| x > y),
            op::GE => bin!(|x, y| x >= y),
            op::NEW => {
                let (d, class) = (a(), u16_at(2) as u32);
                let h = self.new_object(class)?;
                self.regs[d] = h;
            }
            op::GETF => {
                let (d, obj, slot) = (a(), self.regs[b()], u16_at(3));
                if obj == 0 {
                    return Err(Fault::NullReference);
                }
                self.regs[d] = self.heap.get(obj, slot).ok_or(Fault::BadAccess)?;
            }
            op::PUTF => {
                let (obj, v) = (self.regs[b()], self.regs[a()]);
                if obj == 0 {
                    return Err(Fault::NullReference);
                }
                if !self.heap.set(obj, u16_at(3), v) {
                    return Err(Fault::BadAccess);
                }
            }
            op::TYPE | op::NEWT | op::VIEW => {
                let (d, i) = (a(), u16_at(3) as u32);
                let ctx = match code[pc + 2] {
                    op::NO_REG => 0,
                    r => self.regs[r as usize + base],
                };
                self.regs[d] = self.type_op(o, i, ctx, true)?;
            }
            op::TYPEOF => {
                let h = self.regs[b()];
                self.regs[a()] = self.types.type_of(&self.prog, &self.heap, h);
            }
            op::CTX => {
                let (x, y) = (self.regs[b()], self.regs[c()]);
                self.regs[a()] = self.types.ctx(x, y);
            }
            op::IST | op::AST | op::CASTT => {
                let (d, obj, t) = (a(), self.regs[b()], self.regs[c()]);
                self.regs[d] = self.type_test(o, obj, t)?;
            }
            op::IS | op::AS | op::CAST => {
                let (d, obj, class) = (a(), self.regs[b()], u16_at(3) as u32);
                self.regs[d] = self.class_test(o, obj, class)?;
            }
            op::FADD => fbin!(|x: f32, y: f32| (x + y).to_bits()),
            op::FSUB => fbin!(|x: f32, y: f32| (x - y).to_bits()),
            op::FMUL => fbin!(|x: f32, y: f32| (x * y).to_bits()),
            op::FDIV => fbin!(|x: f32, y: f32| (x / y).to_bits()),
            op::FREM => fbin!(|x: f32, y: f32| (x % y).to_bits()),
            op::FNEG => self.regs[a()] = (-f32::from_bits(self.regs[b()])).to_bits(),
            op::FEQ => fbin!(|x, y| (x == y) as u32),
            op::FNE => fbin!(|x, y| (x != y) as u32),
            op::FLT => fbin!(|x, y| (x < y) as u32),
            op::FLE => fbin!(|x, y| (x <= y) as u32),
            op::FGT => fbin!(|x, y| (x > y) as u32),
            op::FGE => fbin!(|x, y| (x >= y) as u32),
            op::I2F => self.regs[a()] = (self.regs[b()] as i32 as f32).to_bits(),
            op::F2I => self.regs[a()] = f32::from_bits(self.regs[b()]) as i32 as u32,
            op::HASH => {
                let v = self.regs[b()];
                self.regs[a()] = self.hash_of(code[pc + 3], v)?;
            }
            op::NEWARR => {
                let n = self.regs[b()] as i32;
                if n < 0 {
                    return Err(Fault::NegativeSize);
                }
                let d = a();
                self.regs[d] = match code[pc + 3] {
                    0 => self.alloc(builtin::ARRAY_PRIM, n as usize)?,
                    2 => self.new_bytes_zeroed(n as usize)?,
                    _ => self.alloc(builtin::ARRAY_REF, n as usize)?,
                };
            }
            op::ALEN => {
                let h = self.regs[b()];
                self.regs[a()] = self.array_len(h)? as u32;
            }
            op::AGET => {
                let h = self.regs[b()];
                let i = self.element(h, self.regs[c()])?;
                self.regs[a()] = self.heap.get(h, i).ok_or(Fault::BadAccess)?;
            }
            op::APUT => {
                let h = self.regs[b()];
                let i = self.element(h, self.regs[c()])?;
                self.heap.set(h, i, self.regs[a()]);
            }
            op::BGET => {
                let h = self.regs[b()];
                let (w, s) = self.byte_at(h, self.regs[c()])?;
                self.regs[a()] = self.heap.get(h, w).ok_or(Fault::BadAccess)? >> s & 0xff;
            }
            op::BPUT => {
                let h = self.regs[b()];
                let (w, s) = self.byte_at(h, self.regs[c()])?;
                let old = self.heap.get(h, w).ok_or(Fault::BadAccess)?;
                let v = (old & !(0xff << s)) | (self.regs[a()] & 0xff) << s;
                self.heap.set(h, w, v);
            }
            op::SCONST => {
                let (d, lit) = (a(), u16_at(2));
                if self.literals.len() < self.prog.literals.len() {
                    self.literals.resize(self.prog.literals.len(), 0);
                }
                if self.literals[lit] == 0 {
                    // (a copy: the program's literals are shared)
                    let bytes = self.prog.literals[lit].clone();
                    let h = self.new_string(&bytes);
                    self.literals[lit] = h?;
                }
                self.regs[d] = self.literals[lit];
            }
            op::SCAT => {
                let (d, x, y) = (a(), self.regs[b()], self.regs[c()]);
                self.regs[d] = self.concat(x, y, true)?.ok_or(Fault::OutOfMemory)?;
            }
            op::CONCAT => {
                let (d, n) = (a(), code[pc + 2] as usize);
                let mut parts = [0u8; 510];
                parts[..2 * n].copy_from_slice(&code[pc + 3..pc + 3 + 2 * n]);
                let h = self.concat_parts(&parts[..2 * n], base, true)?;
                self.regs[d] = h.ok_or(Fault::OutOfMemory)?;
            }
            op::SEQ => {
                let (x, y) = (self.regs[b()], self.regs[c()]);
                let eq = self.str_eq(x, y)?;
                self.regs[a()] = eq as u32;
            }
            op::SLEN | op::SAT => {
                let h = self.regs[b()];
                if h == 0 {
                    return Err(Fault::NullReference);
                }
                if self.heap.class_of(h) != Some(builtin::STRING) {
                    return Err(Fault::BadAccess);
                }
                self.regs[a()] = if o == op::SLEN {
                    self.heap.get(h, 1).ok_or(Fault::BadAccess)?
                } else {
                    self.char_at(h, self.regs[c()])?
                };
            }
            op::F2S => {
                let text = float_text(f32::from_bits(self.regs[b()]));
                let d = a();
                self.regs[d] = self.new_string(text.as_bytes())?;
            }
            op::I2S | op::B2S | op::C2S => {
                let (d, v) = (a(), self.regs[b()]);
                self.regs[d] = self.prim_text(o, v, true)?.ok_or(Fault::OutOfMemory)?;
            }
            op::CALL | op::CALL_VIRT | op::CALL_IFACE => {
                let method = u16_at(1) as u32;
                let (dst, argc) = (code[pc + 3], code[pc + 4] as usize);
                let mut buf = [0u32; 256];
                for (i, &r) in code[pc + 5..pc + 5 + argc].iter().enumerate() {
                    buf[i] = self.regs[base + r as usize];
                }
                let args = &buf[..argc];
                let m = &self.prog.methods[method as usize];
                let recv = if m.is(flags::STATIC) { 0 } else { args[0] };
                if !m.is(flags::STATIC) && recv == 0 {
                    return Err(Fault::NullReference);
                }
                // the receiver's implementation of a virtual / interface method
                let callee = match o {
                    op::CALL => method,
                    _ => {
                        let class = self.heap.class_of(recv).ok_or(Fault::BadAccess)?;
                        let cls = self
                            .prog
                            .classes
                            .get(class as usize)
                            .ok_or(Fault::BadAccess)?;
                        let target = if o == op::CALL_VIRT {
                            cls.vtable
                                .get(self.prog.methods[method as usize].vslot as usize)
                                .copied()
                        } else {
                            cls.itable
                                .binary_search_by_key(&method, |&(m, _)| m)
                                .ok()
                                .map(|i| cls.itable[i].1)
                        };
                        // without a verifier a receiver may be of an unrelated
                        // class: keep the frame shape what was checked
                        target
                            .filter(|&t| self.prog.methods[t as usize].params.len() == argc)
                            .ok_or(Fault::BadAccess)?
                    }
                };
                let cm = &self.prog.methods[callee as usize];
                self.frames.last_mut().unwrap().pc = next as u32;
                if cm.is(flags::NATIVE) {
                    let n = self.prog.methods[callee as usize].native;
                    if n.permission & !self.prog.permissions != 0 {
                        return Err(Fault::PermissionDenied);
                    }
                    let r = if n.id & intrinsics::BIT != 0 {
                        self.intrinsic(n.id & !intrinsics::BIT, args)
                    } else {
                        self.call_host(host, n.id, args)
                    };
                    self.ret = match r {
                        // (the call again when its reply comes)
                        Err(Fault::Blocked) => {
                            self.frames.last_mut().unwrap().pc = pc as u32;
                            return Err(Fault::Blocked);
                        }
                        r => r?,
                    };
                    if dst != op::NO_REG {
                        self.regs[base + dst as usize] = self.ret;
                    }
                } else {
                    let callee_base = base + frame_regs;
                    self.reserve(callee_base, callee)?;
                    self.regs[callee_base..callee_base + argc].copy_from_slice(args);
                    let ret_to = if dst == op::NO_REG {
                        NO_RET
                    } else {
                        (base + dst as usize) as u32
                    };
                    self.enter(callee, callee_base, argc, ret_to);
                }
                return Ok(false);
            }
            _ => unreachable!("opcode checked at load"),
        }
        self.frames.last_mut().unwrap().pc = next as u32;
        Ok(false)
    }
}

#[cfg(test)]
mod format_tests {
    use super::{Number, format_number};

    fn f(n: Number, spec: &str) -> String {
        format_number(n, spec).unwrap_or_else(|| "?".into())
    }

    #[test]
    fn numbers_by_format() {
        use Number::{Float as F, Int as I};
        assert_eq!(f(I(42), "D5"), "00042");
        assert_eq!(f(I(-42), "D5"), "-00042");
        assert_eq!(f(I(255), "X"), "FF");
        assert_eq!(f(I(255), "x4"), "00ff");
        assert_eq!(f(I(-1), "X"), "FFFFFFFF");
        assert_eq!(f(I(1234567), "N0"), "1,234,567");
        assert_eq!(f(I(-1234), "N"), "-1,234.00");
        assert_eq!(f(I(5), "F3"), "5.000");
        assert_eq!(f(F(12.3456), "F2"), "12.35");
        assert_eq!(f(F(2.5), "F0"), "3");
        assert_eq!(f(F(-2.5), "F0"), "-3");
        assert_eq!(f(F(0.125), "F2"), "0.13");
        assert_eq!(f(F(9.999), "F2"), "10.00");
        assert_eq!(f(F(-0.001), "F2"), "0.00");
        assert_eq!(f(F(1234.5), "N1"), "1,234.5");
        assert_eq!(f(F(0.256), "P1"), "25.6%");
        assert_eq!(f(F(1.5), "G"), "1.5");
        assert_eq!(f(I(7), "g"), "7");
        assert_eq!(f(F(f32::NAN), "F2"), "NaN");
        // not formats
        for bad in ["", "Q", "D1x", "F100", "D+2"] {
            assert_eq!(f(I(1), bad), "?", "{bad}");
        }
        assert_eq!(f(F(1.0), "D"), "?");
        assert_eq!(f(F(1.0), "X"), "?");
    }
}
