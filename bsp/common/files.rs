//! USERDATA's files, both boards': the mounted ext4 (`ext4_rs`, async,
//! behind the HAL's ext4 crate; the board's `storage::init` mounts it).
//! Each call here is a job, the jobs run one at a time, in order; the job
//! in flight is polled under a lock by whoever drives it: [`storage_task`]
//! (CPU0, where the eMMC's interrupt is taken; woken through it, its
//! transfers awaited: the HAL's `PartitionBlocks::set_async`), or a caller
//! that can't await, waiting ([`Op::wait`], any core: it drives the jobs
//! itself, so it never waits on a task its own core would have to run). A
//! call gives an [`Op`]: awaited by a task, waited for, or looked at
//! ([`Op::take`]) by a process's thread parked on it (`userland`'s
//! `State::File`, woken by `procs::poke`). Before the task runs (at boot)
//! the transfers are polled.
//! Names on disk are lower case. Ours:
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
use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, Ordering};
use core::task::{Context, Poll};

use embassy_sync::waitqueue::AtomicWaker;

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

/// The mounted file system, or none (a job has it while it runs).
pub type Slot = Option<Box<Fs>>;

/// Files [`read`] gives while no file system is mounted: (path as
/// [`path`] makes it, bytes). The tablet's `storage` puts CACHE's
/// `SYSTEM/` here while USERDATA isn't formatted, so its WiFi comes up.
pub static STAND_IN: SpinLock<Vec<(String, Vec<u8>)>> = SpinLock::new(Vec::new());

// ---- the jobs, and whoever drives them ----

/// A job's work: an async function of the file system.
pub type Work<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

/// A job in flight: the file system moved in, given back at its end.
type Flight = Pin<Box<dyn Future<Output = Slot>>>;
type Job = Box<dyn FnOnce(Slot) -> Flight + Send>;

/// The file system between jobs, the job in flight. Polled under this lock,
/// by one core at a time: [`storage_task`], or a caller waiting ([`Op::wait`]).
struct Driver {
    fs: Slot,
    flight: Option<Flight>,
}

// SAFETY: the job in flight (its future, what it borrows) is touched only
// under the lock, one core at a time; nothing in it is a core's own.
unsafe impl Send for Driver {}

static DRIVER: SpinLock<Driver> = SpinLock::new(Driver { fs: None, flight: None });
static JOBS: SpinLock<VecDeque<Job>> = SpinLock::new(VecDeque::new());
/// [`storage_task`]'s waker: a job given, or a waiter gone (it polls again
/// with its own waker).
static TASK: AtomicWaker = AtomicWaker::new();
/// The task runs: the eMMC's transfers awaited from the next job on.
static RUNNING: AtomicBool = AtomicBool::new(false);

/// The file system mounted (`storage::init`, at boot: no job in flight).
pub fn set_mounted(fs: Box<Fs>) {
    DRIVER.lock().fs = Some(fs);
}

/// Polls the job in flight with `cx`, the next ones started as each ends;
/// until one waits (true) or none is left.
fn drive(cx: &mut Context<'_>) -> bool {
    let mut d = DRIVER.lock();
    loop {
        if d.flight.is_none() {
            let Some(job) = JOBS.lock().pop_front() else {
                return false;
            };
            let mut fs = d.fs.take();
            if RUNNING.load(Ordering::Acquire)
                && let Some(fs) = fs.as_deref_mut()
            {
                fs.device().set_async(true);
            }
            d.flight = Some(job(fs));
        }
        let Some(flight) = d.flight.as_mut() else { return false };
        match flight.as_mut().poll(cx) {
            Poll::Ready(fs) => {
                d.fs = fs;
                d.flight = None;
            }
            Poll::Pending => return true,
        }
    }
}

/// What a job gives back, once it has run.
struct Done<T> {
    value: SpinLock<Option<T>>,
    waker: AtomicWaker,
    /// the process woken when it is done (a thread parked on it)
    poke: Option<u32>,
}

/// A job given to the storage: its outcome awaited, waited for or looked
/// at. Dropped, the job still runs (a change is never cut short).
pub struct Op<T> {
    done: Arc<Done<T>>,
}

impl<T> Op<T> {
    /// Its outcome, if the job has run (taken: once).
    pub fn take(&self) -> Option<T> {
        self.done.value.lock().take()
    }

    /// Its outcome, driving the jobs on this core till it has run (code
    /// that can't await; any core, at boot too).
    pub fn wait(self) -> T {
        let mut cx = Context::from_waker(core::task::Waker::noop());
        loop {
            if let Some(v) = self.take() {
                // (the task polls again: what it waits on registered its waker, not ours)
                TASK.wake();
                return v;
            }
            drive(&mut cx);
            core::hint::spin_loop();
        }
    }
}

impl<T> Future for Op<T> {
    type Output = T;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        if let Some(v) = self.take() {
            return Poll::Ready(v);
        }
        self.done.waker.register(cx.waker());
        match self.take() {
            Some(v) => Poll::Ready(v),
            None => Poll::Pending,
        }
    }
}

/// Boxes a job's work (what [`op`]'s closures give).
pub fn work<'a, T>(f: impl Future<Output = T> + 'a) -> Work<'a, T> {
    Box::pin(f)
}

/// `f` on the file system as a job (`poke`: the process woken when it is
/// done).
pub fn op_for<T, F>(poke: Option<u32>, f: F) -> Op<T>
where
    T: Send + 'static,
    F: for<'a> FnOnce(&'a mut Slot) -> Work<'a, T> + Send + 'static,
{
    let done = Arc::new(Done { value: SpinLock::new(None), waker: AtomicWaker::new(), poke });
    let d = done.clone();
    let job: Job = Box::new(move |mut fs: Slot| -> Flight {
        Box::pin(async move {
            let v = f(&mut fs).await;
            *d.value.lock() = Some(v);
            d.waker.wake();
            if let Some(pid) = d.poke {
                crate::procs::poke(pid);
            }
            fs
        })
    });
    JOBS.lock().push_back(job);
    TASK.wake();
    Op { done }
}

/// `f` on the file system as a job.
pub fn op<T, F>(f: F) -> Op<T>
where
    T: Send + 'static,
    F: for<'a> FnOnce(&'a mut Slot) -> Work<'a, T> + Send + 'static,
{
    op_for(None, f)
}

/// Runs `future` to its end here, polling it: the mount at boot, its
/// transfers polled (no executor yet).
pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = core::pin::pin!(future);
    let mut cx = Context::from_waker(core::task::Waker::noop());
    loop {
        if let Poll::Ready(v) = future.as_mut().poll(&mut cx) {
            return v;
        }
        core::hint::spin_loop();
    }
}

/// How often [`storage_task`] looks at a job that waits, interrupt or not.
const WATCH: embassy_time::Duration = embassy_time::Duration::from_millis(50);

/// The storage's task (CPU0, the board's `main`): drives the jobs, woken by the
/// eMMC's interrupt (through what the job in flight awaits) or a new job.
/// From its start the transfers are awaited (`set_async`).
#[embassy_executor::task]
pub async fn storage_task() {
    RUNNING.store(true, Ordering::Release);
    // While a job waits, polled again every `WATCH` too: the eMMC's waits
    // look at their deadlines only when polled (no timers: a waiter polls
    // them with a waker of its own), so a lost interrupt still times out.
    let mut watch: Option<embassy_time::Timer> = None;
    core::future::poll_fn(|cx| {
        TASK.register(cx.waker());
        loop {
            if !drive(cx) {
                watch = None;
                return Poll::<()>::Pending;
            }
            let timer = watch.get_or_insert_with(|| embassy_time::Timer::after(WATCH));
            if Pin::new(timer).poll(cx).is_pending() {
                return Poll::Pending;
            }
            watch = None;
        }
    })
    .await
}

// ---- the operations ----

pub fn path(dir: &str, name: &str) -> String {
    format!("/{dir}/{name}").to_ascii_lowercase()
}

/// The mounted file system; `Err(None)` when there is none.
fn mounted(fs: &mut Slot) -> Result<&mut Fs, Option<E>> {
    fs.as_deref_mut().ok_or(None)
}

/// Text for an error of a file system's call (`None`: none mounted).
pub fn error_text(e: Option<E>) -> String {
    match e {
        None => String::from("no storage (USERDATA not mounted)"),
        Some(e) => format!("{e}"),
    }
}

/// `dir/name` whole, if it is a file of at most `max` bytes.
pub fn read(dir: &str, name: &str, max: usize) -> Op<Option<Vec<u8>>> {
    let at = path(dir, name);
    op(move |fs| work(read_in(fs, at, max)))
}

/// [`read`] in a job: `at` as [`path`] makes it.
pub async fn read_in(fs: &mut Slot, at: String, max: usize) -> Option<Vec<u8>> {
    let found: Result<Option<Vec<u8>>, Option<E>> = async {
        let fs = mounted(fs)?;
        let Some(ino) = fs.lookup(&at).await? else {
            return Ok(None);
        };
        let m = fs.metadata(ino).await?;
        if m.kind != Kind::File || m.size > max as u64 {
            return Ok(None);
        }
        let mut buf = alloc::vec![0u8; m.size as usize];
        let n = fs.read_at(ino, 0, &mut buf).await?;
        buf.truncate(n);
        Ok(Some(buf))
    }
    .await;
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

async fn ensure_dirs(fs: &mut Fs, dir: &str) -> Result<(), E> {
    let mut at = String::new();
    for c in dir.split('/').filter(|c| !c.is_empty()) {
        at.push('/');
        at.push_str(&c.to_ascii_lowercase());
        match fs.mkdir(&at).await {
            Ok(_) | Err(E::Exists) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Writes `dir/name` whole (directories made as needed) and commits.
pub fn write(dir: &str, name: &str, data: &[u8]) -> Op<Result<(), String>> {
    write_owned(dir, name, data.to_vec())
}

/// [`write`] of bytes it is given (not copied again).
pub fn write_owned(dir: &str, name: &str, data: Vec<u8>) -> Op<Result<(), String>> {
    let (dir, name) = (dir.to_string(), name.to_string());
    op(move |fs| work(async move { write_in(fs, &dir, &name, &data).await }))
}

/// [`write`] in a job.
pub async fn write_in(fs: &mut Slot, dir: &str, name: &str, data: &[u8]) -> Result<(), String> {
    let target = path(dir, name);
    let temporary = format!("{target}.new");
    let fs = mounted(fs).map_err(error_text)?;
    let r = async {
        ensure_dirs(fs, dir).await?;
        match fs.remove(&temporary).await {
            Ok(()) | Err(E::NotFound) => {}
            Err(e) => return Err(e),
        }
        let ino = fs.create(&temporary).await?;
        if fs.write_at(ino, 0, data).await? != data.len() {
            return Err(E::NoSpace);
        }
        fs.rename(&temporary, &target).await?;
        fs.sync().await
    }
    .await;
    if r.is_err() {
        let _ = fs.remove(&temporary).await;
        let _ = fs.sync().await;
    }
    r.map_err(|e| error_text(Some(e)))
}

/// At most `len` bytes of `dir/name` from `offset` (fewer at its end), if
/// it is a file.
pub fn read_at(dir: &str, name: &str, offset: u64, len: usize) -> Op<Option<Vec<u8>>> {
    let at = path(dir, name);
    op(move |fs| work(read_path_in(fs, at, offset, len)))
}

/// The bytes of `dir/name`, if it is a file.
pub fn size(dir: &str, name: &str) -> Op<Option<u64>> {
    let at = path(dir, name);
    op(move |fs| work(size_in(fs, at)))
}

/// [`size`] in a job: `at` as [`path`] makes it.
pub async fn size_in(fs: &mut Slot, at: String) -> Option<u64> {
    let fs = mounted(fs).ok()?;
    let ino = fs.lookup(&at).await.ok()??;
    let m = fs.metadata(ino).await.ok()?;
    (m.kind == Kind::File).then_some(m.size)
}

/// `dir/name`'s inode, the file (and its directories) made if it isn't there.
async fn open_or_create(fs: &mut Fs, dir: &str, at: &str) -> Result<ext4_rs::Ino, E> {
    match fs.lookup(at).await {
        Ok(Some(ino)) => Ok(ino),
        Ok(None) | Err(E::NotFound) => {
            ensure_dirs(fs, dir).await?;
            fs.create(at).await
        }
        Err(e) => Err(e),
    }
}

/// Writes `data` into `dir/name` at `offset`, in place (the file made if
/// it isn't there); not committed: [`sync`] does.
pub fn write_at(dir: &str, name: &str, offset: u64, data: &[u8]) -> Op<Result<(), String>> {
    let (dir, name, data) = (dir.to_string(), name.to_string(), data.to_vec());
    op(move |fs| work(async move { write_at_in(fs, &dir, &name, offset, &data).await }))
}

/// [`write_at`] in a job.
pub async fn write_at_in(fs: &mut Slot, dir: &str, name: &str, offset: u64, data: &[u8]) -> Result<(), String> {
    let at = path(dir, name);
    let fs = mounted(fs).map_err(error_text)?;
    async {
        let ino = open_or_create(fs, dir, &at).await?;
        if fs.metadata(ino).await?.kind != Kind::File {
            return Err(E::IsDir);
        }
        if !data.is_empty() && fs.write_at(ino, offset, data).await? != data.len() {
            return Err(E::NoSpace);
        }
        Ok(())
    }
    .await
    .map_err(|e| error_text(Some(e)))
}

/// `dir/name` made `len` bytes long (the file made if it isn't there); not
/// committed: [`sync`] does.
pub fn set_len(dir: &str, name: &str, len: u64) -> Op<Result<(), String>> {
    let (dir, name) = (dir.to_string(), name.to_string());
    op(move |fs| work(async move { set_len_in(fs, &dir, &name, len).await }))
}

/// [`set_len`] in a job.
pub async fn set_len_in(fs: &mut Slot, dir: &str, name: &str, len: u64) -> Result<(), String> {
    let at = path(dir, name);
    let fs = mounted(fs).map_err(error_text)?;
    async {
        let ino = open_or_create(fs, dir, &at).await?;
        if fs.metadata(ino).await?.kind != Kind::File {
            return Err(E::IsDir);
        }
        fs.set_len(ino, len).await
    }
    .await
    .map_err(|e| error_text(Some(e)))
}

/// Everything written so far committed (lasting through a power cut).
pub fn sync() -> Op<Result<(), String>> {
    op(|fs| work(sync_in(fs)))
}

/// [`sync`] in a job.
pub async fn sync_in(fs: &mut Slot) -> Result<(), String> {
    let fs = mounted(fs).map_err(error_text)?;
    fs.sync().await.map_err(|e| error_text(Some(e)))
}

/// Removes `dir/name`; whether it was there.
pub fn remove(dir: &str, name: &str) -> Op<Result<bool, String>> {
    let at = path(dir, name);
    op(move |fs| work(remove_in(fs, at)))
}

/// [`remove`] in a job: `at` as [`path`] makes it.
pub async fn remove_in(fs: &mut Slot, at: String) -> Result<bool, String> {
    let fs = mounted(fs).map_err(error_text)?;
    match fs.remove(&at).await {
        Ok(()) => fs.sync().await.map(|_| true),
        Err(E::NotFound) => Ok(false),
        Err(e) => Err(e),
    }
    .map_err(|e| error_text(Some(e)))
}

/// USERDATA's size and what is free of it, in bytes.
pub fn usage() -> Op<Option<(u64, u64)>> {
    op(|fs| work(async move { usage_in(fs) }))
}

fn usage_in(fs: &mut Slot) -> Option<(u64, u64)> {
    let s = mounted(fs).ok()?.stats();
    let block = ext4_rs::BLOCK_SIZE as u64;
    Some((s.blocks * block, s.free_blocks * block))
}

/// `Device`'s facts of the storage (`System::info`'s `storage.*` keys, KiB): USERDATA's
/// size, what is free, the system's files (WiFi's, the saved firmware). A job of the
/// storage's: a process's call parks only its thread (`process::is_file`).
pub async fn info_in(fs: &mut Slot, key: &str) -> Option<String> {
    match key {
        "storage.total" => usage_in(fs).map(|u| (u.0 / 1024).to_string()),
        "storage.free" => usage_in(fs).map(|u| (u.1 / 1024).to_string()),
        "storage.system" => {
            let bytes = tree_size_in(fs, SYSTEM_DIR).await + tree_size_in(fs, "ferrite").await;
            Some((bytes / 1024).to_string())
        }
        _ => None,
    }
}

/// [`info_in`] waited for (the kernel's VM's calls).
pub fn info(key: &str) -> Option<String> {
    let key = String::from(key);
    op(move |fs| work(async move { info_in(fs, &key).await })).wait()
}

/// The bytes of the files under `dir`, its directories' too (0 when it
/// isn't there).
async fn tree_size_in(fs: &mut Slot, dir: &str) -> u64 {
    fn walk(fs: &mut Fs, ino: u32, depth: u32) -> Work<'_, Result<u64, E>> {
        work(async move {
            let mut found = Vec::new();
            fs.read_dir(ino, |e| {
                if e.name != b"." && e.name != b".." && e.kind != Kind::Other {
                    found.push((e.ino, e.kind));
                }
                true
            })
            .await?;
            let mut total = 0;
            for (ino, kind) in found {
                total += match kind {
                    Kind::Dir if depth < 8 => walk(fs, ino, depth + 1).await?,
                    Kind::Dir => 0,
                    _ => fs.metadata(ino).await?.size,
                };
            }
            Ok(total)
        })
    }
    let at = format!("/{dir}").to_ascii_lowercase();
    let Ok(fs) = mounted(fs) else { return 0 };
    match fs.lookup(&at).await {
        Ok(Some(ino)) => walk(fs, ino, 0).await.unwrap_or(0),
        _ => 0,
    }
}

/// The files in `dir`: (name, size). Empty when it isn't there.
pub fn list(dir: &str) -> Op<Result<Vec<(String, u64)>, String>> {
    let at = format!("/{dir}").to_ascii_lowercase();
    op(move |fs| work(list_in(fs, at)))
}

/// [`list`] in a job: `at` from `/`, lower case.
pub async fn list_in(fs: &mut Slot, at: String) -> Result<Vec<(String, u64)>, String> {
    let fs = mounted(fs).map_err(error_text)?;
    async {
        let Some(ino) = fs.lookup(&at).await? else {
            return Ok(Vec::new());
        };
        let mut names = Vec::new();
        fs.read_dir(ino, |e| {
            if e.kind == Kind::File {
                names.push((String::from_utf8_lossy(e.name).into_owned(), e.ino));
            }
            true
        })
        .await?;
        let mut out = Vec::with_capacity(names.len());
        for (n, ino) in names {
            out.push((n, fs.metadata(ino).await?.size));
        }
        Ok(out)
    }
    .await
    .map_err(|e| error_text(Some(e)))
}

// ---- the storage (`Ferrite.Storage`): whole paths, their case kept ----

/// The shared storage's folder (`Ferrite.Storage`'s `/`): Android's `/sdcard`.
pub const SHARED: &str = "xxl/shared";

/// What is at path `at` (from `/`): a folder, its bytes, when it changed (seconds since 1970).
pub fn stat_path(at: &str) -> Op<Option<(bool, u64, u32)>> {
    let at = at.to_string();
    op(move |fs| work(stat_path_in(fs, at)))
}

/// [`stat_path`] in a job.
pub async fn stat_path_in(fs: &mut Slot, at: String) -> Option<(bool, u64, u32)> {
    let fs = mounted(fs).ok()?;
    let ino = fs.lookup(&at).await.ok()??;
    let m = fs.metadata(ino).await.ok()?;
    Some((m.kind == Kind::Dir, m.size, m.mtime))
}

/// A folder's entry: (name, folder, bytes, when it changed: seconds since 1970).
pub type Entry = (String, bool, u64, u32);

/// What is in folder `at`, if it is one.
pub fn entries_path(at: &str) -> Op<Option<Vec<Entry>>> {
    let at = at.to_string();
    op(move |fs| work(entries_path_in(fs, at)))
}

/// [`entries_path`] in a job.
pub async fn entries_path_in(fs: &mut Slot, at: String) -> Option<Vec<Entry>> {
    let fs = mounted(fs).ok()?;
    let r: Result<Option<Vec<Entry>>, E> = async {
        let Some(ino) = fs.lookup(&at).await? else {
            return Ok(None);
        };
        if fs.metadata(ino).await?.kind != Kind::Dir {
            return Ok(None);
        }
        let mut found = Vec::new();
        fs.read_dir(ino, |e| {
            if e.kind != Kind::Other {
                found.push((String::from_utf8_lossy(e.name).into_owned(), e.ino));
            }
            true
        })
        .await?;
        let mut out = Vec::with_capacity(found.len());
        for (name, ino) in found {
            let m = fs.metadata(ino).await?;
            let dir = m.kind == Kind::Dir;
            out.push((name, dir, if dir { 0 } else { m.size }, m.mtime));
        }
        Ok(Some(out))
    }
    .await;
    r.ok().flatten()
}

/// At most `len` bytes of file `at` from `offset`, if it is a file.
pub fn read_path(at: &str, offset: u64, len: usize) -> Op<Option<Vec<u8>>> {
    let at = at.to_string();
    op(move |fs| work(read_path_in(fs, at, offset, len)))
}

/// [`read_path`] (and [`read_at`]) in a job.
pub async fn read_path_in(fs: &mut Slot, at: String, offset: u64, len: usize) -> Option<Vec<u8>> {
    let fs = mounted(fs).ok()?;
    let r: Result<Option<Vec<u8>>, E> = async {
        let Some(ino) = fs.lookup(&at).await? else {
            return Ok(None);
        };
        let m = fs.metadata(ino).await?;
        if m.kind != Kind::File {
            return Ok(None);
        }
        let n = m.size.saturating_sub(offset).min(len as u64) as usize;
        let mut buf = alloc::vec![0u8; n];
        let got = if n == 0 { 0 } else { fs.read_at(ino, offset, &mut buf).await? };
        buf.truncate(got);
        Ok(Some(buf))
    }
    .await;
    r.ok().flatten()
}

/// File `at`'s inode, made if it isn't there (its folder must be).
async fn file_at(fs: &mut Fs, at: &str) -> Result<ext4_rs::Ino, E> {
    let ino = match fs.lookup(at).await? {
        Some(ino) => ino,
        None => fs.create(at).await?,
    };
    if fs.metadata(ino).await?.kind != Kind::File {
        return Err(E::IsDir);
    }
    Ok(ino)
}

/// `data` written into file `at` at `offset`, in place (made if it isn't there and its folder
/// is); not committed: [`sync`] does.
pub fn write_path(at: &str, offset: u64, data: &[u8]) -> Op<bool> {
    let (at, data) = (at.to_string(), data.to_vec());
    op(move |fs| work(async move { write_path_in(fs, &at, offset, &data).await }))
}

/// [`write_path`] in a job.
pub async fn write_path_in(fs: &mut Slot, at: &str, offset: u64, data: &[u8]) -> bool {
    let Ok(fs) = mounted(fs) else { return false };
    let r: Result<(), E> = async {
        let ino = file_at(fs, at).await?;
        if !data.is_empty() && fs.write_at(ino, offset, data).await? != data.len() {
            return Err(E::NoSpace);
        }
        Ok(())
    }
    .await;
    r.is_ok()
}

/// File `at` made `len` bytes long (made if it isn't there and its folder is); not committed.
pub fn set_len_path(at: &str, len: u64) -> Op<bool> {
    let at = at.to_string();
    op(move |fs| work(async move { set_len_path_in(fs, &at, len).await }))
}

/// [`set_len_path`] in a job.
pub async fn set_len_path_in(fs: &mut Slot, at: &str, len: u64) -> bool {
    let Ok(fs) = mounted(fs) else { return false };
    let r: Result<(), E> = async {
        let ino = file_at(fs, at).await?;
        fs.set_len(ino, len).await
    }
    .await;
    r.is_ok()
}

/// Folder `dir` (from the top, without `/`; lower case) and those above it made.
pub fn make_dirs(dir: &str) -> Op<bool> {
    let dir = dir.to_string();
    op(move |fs| work(async move { make_dirs_in(fs, &dir).await }))
}

/// [`make_dirs`] in a job.
pub async fn make_dirs_in(fs: &mut Slot, dir: &str) -> bool {
    let Ok(fs) = mounted(fs) else { return false };
    ensure_dirs(fs, dir).await.is_ok()
}

/// A folder `at` made (its parent there, the name not taken), committed.
pub fn mkdir_path(at: &str) -> Op<bool> {
    let at = at.to_string();
    op(move |fs| work(async move { mkdir_path_in(fs, &at).await }))
}

/// [`mkdir_path`] in a job.
pub async fn mkdir_path_in(fs: &mut Slot, at: &str) -> bool {
    let Ok(fs) = mounted(fs) else { return false };
    fs.mkdir(at).await.is_ok() && fs.sync().await.is_ok()
}

/// File or empty folder `at` removed, committed.
pub fn remove_path(at: &str) -> Op<bool> {
    let at = at.to_string();
    op(move |fs| work(async move { remove_path_in(fs, &at).await }))
}

/// [`remove_path`] in a job.
pub async fn remove_path_in(fs: &mut Slot, at: &str) -> bool {
    let Ok(fs) = mounted(fs) else { return false };
    fs.remove(at).await.is_ok() && fs.sync().await.is_ok()
}

/// `from` moved to `to` (a file there replaced, an empty folder by a folder), committed.
pub fn rename_path(from: &str, to: &str) -> Op<bool> {
    let (from, to) = (from.to_string(), to.to_string());
    op(move |fs| work(async move { rename_path_in(fs, &from, &to).await }))
}

/// [`rename_path`] in a job.
pub async fn rename_path_in(fs: &mut Slot, from: &str, to: &str) -> bool {
    let Ok(fs) = mounted(fs) else { return false };
    fs.rename(from, to).await.is_ok() && fs.sync().await.is_ok()
}

/// The folders in folder `dir` (from the top, without `/`).
pub fn folders(dir: &str) -> Op<Vec<String>> {
    let at = format!("/{dir}").to_ascii_lowercase();
    op(move |fs| work(folders_in(fs, at)))
}

/// [`folders`] in a job: `at` from `/`, lower case.
pub async fn folders_in(fs: &mut Slot, at: String) -> Vec<String> {
    entries_path_in(fs, at)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|e| e.1)
        .map(|e| e.0)
        .collect()
}
