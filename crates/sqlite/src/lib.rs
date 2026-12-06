//! SQLite (`vendor/sqlite`, 3.54.1, public domain) for `Ferrite.Sqlite`:
//! a database is a file of a [`Store`] (an app's own files), read and
//! written a page at a time through our VFS (`c/ferrite_sqlite.c`), its
//! rollback journal a file beside it (`NAME-journal`): SQLite's own
//! commit, so a power cut leaves the last commit, however large the file.
//! Temporary files are in memory; a database may be in memory only
//! ([`Database::memory`]).
//!
//! One SQLite for the whole system, built without threads: every call
//! goes through [`with`], a spin lock (any core). SQLite calls back only
//! into the allocator, the clock ([`set_clock`]), the randomness and the
//! files here; a file's call goes to its store (`Store`'s methods run
//! holding the lock: they must not call SQLite), never into a VM.

#![no_std]

extern crate alloc;

#[cfg(all(target_arch = "arm", target_os = "none"))]
mod bare;
mod ffi;

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::alloc::Layout;
use core::cell::UnsafeCell;
use core::ffi::{c_char, c_int, c_void};
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU32, Ordering};

pub use ffi::{
    BLOB, BUSY, CANTOPEN, DONE, ERROR, FLOAT, FULL, INTEGER, IOERR, MISUSE, NOMEM, NULL, OK, RANGE,
    ROW, TEXT, TOOBIG,
};

/// A failed call: SQLite's result code and its message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    pub code: i32,
    pub message: String,
}

impl Error {
    pub fn new(code: i32, message: &str) -> Error {
        Error {
            code,
            message: message.into(),
        }
    }
}

/// Where a database's files are: the database `NAME` and its journal
/// `NAME-journal` (a transaction on several databases: `NAME-mjXXXXXXXX`
/// too, a super-journal). Its methods are called holding SQLite's lock:
/// none may call SQLite.
pub trait Store {
    /// Whose files these are: stores with the same id see the same files
    /// (their connections lock them against each other).
    fn id(&self) -> &str;
    /// Whether `name` may be one of its files (else SQLite can't open it).
    fn allows(&self, name: &str) -> bool;
    /// At most `len` bytes of file `name` from `offset` (fewer at its end):
    /// None when it can't be read (no file reads as none: `Some` empty).
    fn read(&self, name: &str, offset: u64, len: usize) -> Option<Vec<u8>>;
    /// `data` written into file `name` at `offset` (the file made if it
    /// isn't there): whether it was.
    fn write(&self, name: &str, offset: u64, data: &[u8]) -> bool;
    /// File `name` made `len` bytes long: whether it was.
    fn truncate(&self, name: &str, len: u64) -> bool;
    /// What was written to file `name` made lasting: whether it was.
    fn sync(&self, name: &str) -> bool;
    /// File `name`'s bytes (None: there is none).
    fn size(&self, name: &str) -> Option<u64>;
    /// File `name` removed: whether it was there.
    fn delete(&self, name: &str) -> bool;
}

/// The most bytes one read or write asks a store for.
const PART: usize = 1 << 20;

/// A file SQLite has open, by the number its C side keeps.
struct Open {
    store: Arc<dyn Store>,
    name: String,
    /// its lock: NONE, SHARED, RESERVED, PENDING or EXCLUSIVE
    level: c_int,
    /// removed when closed
    delete: bool,
}

/// The locks connections hold on one file (os_unix's, between the
/// connections of one SQLite).
#[derive(Default)]
struct Locks {
    /// connections at SHARED or above
    shared: u32,
    /// one connection at RESERVED or above (the writer)
    reserved: bool,
    /// it waits for the others to leave (no new SHARED)
    pending: bool,
    exclusive: bool,
}

const LOCK_NONE: c_int = 0;
const LOCK_SHARED: c_int = 1;
const LOCK_RESERVED: c_int = 2;
const LOCK_PENDING: c_int = 3;
const LOCK_EXCLUSIVE: c_int = 4;

#[derive(Default)]
struct State {
    /// sqlite3_initialize's result, once it ran
    init: Option<c_int>,
    /// the store of the database the running call is on (a file SQLite
    /// opens, deletes or looks for is its)
    store: Option<Arc<dyn Store>>,
    files: BTreeMap<u32, Open>,
    last: u32,
    /// by (store id, file name)
    locks: BTreeMap<(String, String), Locks>,
}

struct Lock {
    busy: AtomicBool,
    state: UnsafeCell<Option<State>>,
}

// SAFETY: `state` is reached only holding `busy`.
unsafe impl Sync for Lock {}

static LOCK: Lock = Lock {
    busy: AtomicBool::new(false),
    state: UnsafeCell::new(None),
};

/// The state, holding the lock (SQLite's callbacks: inside [`with`]).
///
/// # Safety
/// `busy` held; the reference dropped before another is made (none is
/// kept across a call into SQLite or a store).
unsafe fn state() -> &'static mut State {
    // SAFETY: as the caller says
    unsafe { (*LOCK.state.get()).get_or_insert_with(State::default) }
}

/// Run `f` holding SQLite (spinning while another core has it), SQLite
/// initialized first (Err when it couldn't be), the files SQLite opens
/// meanwhile `store`'s.
fn with<R>(store: Option<&Arc<dyn Store>>, f: impl FnOnce() -> R) -> Result<R, Error> {
    while LOCK
        .busy
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    // SAFETY: `busy` taken; the reference not kept across `f`.
    let rc = unsafe {
        let st = state();
        st.store = store.cloned();
        // the C side's init, once, before any other SQLite call
        *st.init.get_or_insert_with(|| ffi::ferrite_sqlite_init())
    };
    let r = if rc == OK {
        Ok(f())
    } else {
        Err(Error::new(rc, "SQLite can't start"))
    };
    // SAFETY: as above
    unsafe { state().store = None };
    LOCK.busy.store(false, Ordering::Release);
    r
}

/// Unix milliseconds and the zone (seconds east of UTC) for `'now'` and
/// `'localtime'`; a host sets them before its calls.
static NOW_MS: AtomicI64 = AtomicI64::new(0);
static ZONE_S: AtomicI32 = AtomicI32::new(0);
static RANDOM: AtomicU32 = AtomicU32::new(0x9e37_79b9);

pub fn set_clock(unix_ms: i64, zone_s: i32) {
    NOW_MS.store(unix_ms, Ordering::Relaxed);
    ZONE_S.store(zone_s, Ordering::Relaxed);
}

/// The text SQLite gives (null: "").
///
/// # Safety
/// `p` null or a NUL-terminated string.
unsafe fn text(p: *const c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: as the caller says
    let bytes = unsafe { core::ffi::CStr::from_ptr(p) }.to_bytes();
    String::from_utf8_lossy(bytes).into_owned()
}

/// `db`'s last error, `rc` its code.
///
/// # Safety
/// `db` an open connection (or null), under the lock.
unsafe fn error(db: *mut ffi::sqlite3, rc: c_int) -> Error {
    // SAFETY: as the caller says
    let message = unsafe {
        if db.is_null() {
            text(ffi::sqlite3_errstr(rc))
        } else {
            text(ffi::sqlite3_errmsg(db))
        }
    };
    Error { code: rc, message }
}

/// A connection to one database. Dropped: closed (its statements may
/// outlive it: SQLite keeps it until they are finalized).
pub struct Database {
    db: *mut ffi::sqlite3,
    /// where its files are (None: in memory)
    store: Option<Arc<dyn Store>>,
}

// SAFETY: the connection (and its store) is used only under the lock, from
// one owner.
unsafe impl Send for Database {}

impl Database {
    /// A database in memory only, empty.
    pub fn memory() -> Result<Database, Error> {
        Self::connect(c":memory:", None)
    }

    /// The database `name` of `store` (made when it is first written),
    /// never larger than `limit` bytes (past it: FULL). A file that isn't
    /// a database fails at its first statement.
    pub fn open(name: &str, store: Arc<dyn Store>, limit: u64) -> Result<Database, Error> {
        if !store.allows(name) {
            return Err(Error::new(CANTOPEN, "not a name for a database"));
        }
        let path = c_string(name)?;
        let path = core::ffi::CStr::from_bytes_with_nul(&path).map_err(|_| Error::new(MISUSE, "bad name"))?;
        let db = Self::connect(path, Some(store))?;
        // its pages: as the file has them (a new one: SQLite's 4096)
        let page = db.query_int("PRAGMA page_size")?.max(512) as u64;
        // a rollback journal emptied at each commit, not removed (no
        // directory changed each time); the cache kept while the file stays
        db.exec("PRAGMA journal_mode=TRUNCATE")?;
        db.exec(&alloc::format!("PRAGMA max_page_count={}", (limit / page).max(1)))?;
        Ok(db)
    }

    fn connect(name: &core::ffi::CStr, store: Option<Arc<dyn Store>>) -> Result<Database, Error> {
        let db = with(store.as_ref(), || {
            let mut db = core::ptr::null_mut();
            // SAFETY: under the lock; our VFS (the default). On failure the
            // handle is closed here (not by a Database's drop, which takes
            // the lock).
            unsafe {
                let flags = ffi::OPEN_READWRITE | ffi::OPEN_CREATE | ffi::OPEN_EXRESCODE;
                let rc = ffi::sqlite3_open_v2(name.as_ptr(), &mut db, flags, core::ptr::null());
                if rc != OK {
                    let e = error(db, rc);
                    ffi::sqlite3_close_v2(db);
                    return Err(e);
                }
                Ok(db)
            }
        })??;
        Ok(Database { db, store })
    }

    /// The first column of the first row `sql` gives (0: none).
    fn query_int(&self, sql: &str) -> Result<i64, Error> {
        let Some((mut s, _)) = self.prepare(sql)? else { return Ok(0) };
        Ok(match s.step()? {
            Step::Row => s.column_int64(0),
            Step::Done => 0,
        })
    }

    /// Run `sql`: every statement in it, rows thrown away.
    pub fn exec(&self, sql: &str) -> Result<(), Error> {
        let sql = c_string(sql)?;
        with(self.store.as_ref(), || {
            // SAFETY: under the lock; `sql` NUL-terminated, no callback.
            unsafe {
                let rc = ffi::sqlite3_exec(
                    self.db,
                    sql.as_ptr() as *const c_char,
                    None,
                    core::ptr::null_mut(),
                    core::ptr::null_mut(),
                );
                if rc != OK { Err(error(self.db, rc)) } else { Ok(()) }
            }
        })?
    }

    /// The first statement of `sql` and the bytes it took (None: only
    /// white space and comments there).
    pub fn prepare(&self, sql: &str) -> Result<Option<(Statement, usize)>, Error> {
        // NUL-terminated, its length with the NUL: SQLite's fast way
        let text = c_string(sql)?;
        with(self.store.as_ref(), || {
            let mut stmt = core::ptr::null_mut();
            let mut tail: *const c_char = core::ptr::null();
            let start = text.as_ptr() as *const c_char;
            // SAFETY: under the lock; `text` NUL-terminated, `n` counts the NUL
            unsafe {
                let rc = ffi::sqlite3_prepare_v3(
                    self.db,
                    start,
                    text.len() as c_int,
                    0,
                    &mut stmt,
                    &mut tail,
                );
                if rc != OK {
                    return Err(error(self.db, rc));
                }
                let used = if tail.is_null() {
                    sql.len()
                } else {
                    (tail.offset_from(start) as usize).min(sql.len())
                };
                // (lazily: a Statement dropped here would take the lock again)
                let store = self.store.clone();
                Ok((!stmt.is_null()).then(|| (Statement { stmt, store }, used)))
            }
        })?
    }

    /// Rows the last INSERT, UPDATE or DELETE changed.
    pub fn changes(&self) -> i64 {
        // SAFETY: under the lock
        with(self.store.as_ref(), || unsafe { ffi::sqlite3_changes64(self.db) }).unwrap_or(0)
    }

    pub fn last_insert_rowid(&self) -> i64 {
        // SAFETY: under the lock
        with(self.store.as_ref(), || unsafe { ffi::sqlite3_last_insert_rowid(self.db) }).unwrap_or(0)
    }

    /// Outside a transaction (none begun, or the last one ended).
    pub fn autocommit(&self) -> bool {
        // SAFETY: under the lock
        with(self.store.as_ref(), || unsafe { ffi::sqlite3_get_autocommit(self.db) != 0 }).unwrap_or(true)
    }

}

impl Drop for Database {
    fn drop(&mut self) {
        // SAFETY: under the lock; close_v2 waits for its statements (a
        // transaction left open rolled back: its files written)
        let _ = with(self.store.as_ref(), || unsafe { ffi::sqlite3_close_v2(self.db) });
    }
}

/// What a step came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Row,
    Done,
}

/// A prepared statement. Dropped: finalized.
pub struct Statement {
    stmt: *mut ffi::sqlite3_stmt,
    /// its database's
    store: Option<Arc<dyn Store>>,
}

// SAFETY: used only under the lock, from one owner.
unsafe impl Send for Statement {}

impl Statement {
    fn check(&self, rc: c_int) -> Result<(), Error> {
        if rc == OK {
            return Ok(());
        }
        // SAFETY: under the lock (every caller's): the statement's connection
        Err(unsafe { error(ffi::sqlite3_db_handle(self.stmt), rc) })
    }

    pub fn step(&mut self) -> Result<Step, Error> {
        with(self.store.as_ref(), || {
            // SAFETY: under the lock
            match unsafe { ffi::sqlite3_step(self.stmt) } {
                ROW => Ok(Step::Row),
                DONE => Ok(Step::Done),
                rc => Err(self.check(rc).unwrap_err()),
            }
        })?
    }

    /// Back to its start (its bindings kept).
    pub fn reset(&mut self) {
        // SAFETY: under the lock
        let _ = with(self.store.as_ref(), || unsafe { ffi::sqlite3_reset(self.stmt) });
    }

    pub fn clear_bindings(&mut self) {
        // SAFETY: under the lock
        let _ = with(self.store.as_ref(), || unsafe { ffi::sqlite3_clear_bindings(self.stmt) });
    }

    /// Parameters `?`, `?N`, `:name`: the largest index.
    pub fn parameter_count(&self) -> i32 {
        // SAFETY: under the lock
        with(self.store.as_ref(), || unsafe { ffi::sqlite3_bind_parameter_count(self.stmt) }).unwrap_or(0)
    }

    /// The index of parameter `name` (with its `:`, `@` or `$`), 0: none.
    pub fn parameter_index(&self, name: &str) -> i32 {
        let Ok(name) = c_string(name) else { return 0 };
        // SAFETY: under the lock; `name` NUL-terminated
        with(self.store.as_ref(), || unsafe {
            ffi::sqlite3_bind_parameter_index(self.stmt, name.as_ptr() as *const c_char)
        })
        .unwrap_or(0)
    }

    pub fn bind_int64(&mut self, i: i32, v: i64) -> Result<(), Error> {
        // SAFETY: under the lock
        with(self.store.as_ref(), || self.check(unsafe { ffi::sqlite3_bind_int64(self.stmt, i, v) }))?
    }

    pub fn bind_double(&mut self, i: i32, v: f64) -> Result<(), Error> {
        // SAFETY: under the lock
        with(self.store.as_ref(), || self.check(unsafe { ffi::sqlite3_bind_double(self.stmt, i, v) }))?
    }

    pub fn bind_null(&mut self, i: i32) -> Result<(), Error> {
        // SAFETY: under the lock
        with(self.store.as_ref(), || self.check(unsafe { ffi::sqlite3_bind_null(self.stmt, i) }))?
    }

    pub fn bind_text(&mut self, i: i32, v: &str) -> Result<(), Error> {
        let n = c_int::try_from(v.len()).map_err(|_| Error::new(TOOBIG, "string or blob too big"))?;
        // SAFETY: under the lock; copied (SQLITE_TRANSIENT)
        with(self.store.as_ref(), || {
            self.check(unsafe {
                ffi::ferrite_sqlite_bind_text(self.stmt, i, v.as_ptr() as *const c_char, n)
            })
        })?
    }

    pub fn bind_blob(&mut self, i: i32, v: &[u8]) -> Result<(), Error> {
        let n = c_int::try_from(v.len()).map_err(|_| Error::new(TOOBIG, "string or blob too big"))?;
        // SAFETY: under the lock; copied (SQLITE_TRANSIENT)
        with(self.store.as_ref(), || {
            self.check(unsafe {
                ffi::ferrite_sqlite_bind_blob(self.stmt, i, v.as_ptr() as *const c_void, n)
            })
        })?
    }

    pub fn column_count(&self) -> i32 {
        // SAFETY: under the lock
        with(self.store.as_ref(), || unsafe { ffi::sqlite3_column_count(self.stmt) }).unwrap_or(0)
    }

    /// Column `i`'s name ("" outside the columns).
    pub fn column_name(&self, i: i32) -> String {
        // SAFETY: under the lock; null outside the columns
        with(self.store.as_ref(), || unsafe { text(ffi::sqlite3_column_name(self.stmt, i)) }).unwrap_or_default()
    }

    /// INTEGER, FLOAT, TEXT, BLOB or NULL: the current row's value's.
    pub fn column_type(&self, i: i32) -> i32 {
        // SAFETY: under the lock (outside the columns or a row: NULL)
        with(self.store.as_ref(), || unsafe { ffi::sqlite3_column_type(self.stmt, i) }).unwrap_or(NULL)
    }

    pub fn column_int64(&self, i: i32) -> i64 {
        // SAFETY: under the lock
        with(self.store.as_ref(), || unsafe { ffi::sqlite3_column_int64(self.stmt, i) }).unwrap_or(0)
    }

    pub fn column_double(&self, i: i32) -> f64 {
        // SAFETY: under the lock
        with(self.store.as_ref(), || unsafe { ffi::sqlite3_column_double(self.stmt, i) }).unwrap_or(0.0)
    }

    /// The value as text (None: NULL); bad UTF-8 as U+FFFD.
    pub fn column_text(&self, i: i32) -> Option<String> {
        with(self.store.as_ref(), || {
            // SAFETY: under the lock; the bytes, then their count (in that
            // order, as SQLite asks), valid until the next call on it
            unsafe {
                let p = ffi::sqlite3_column_text(self.stmt, i);
                if p.is_null() {
                    return None;
                }
                let n = ffi::sqlite3_column_bytes(self.stmt, i).max(0) as usize;
                let bytes = core::slice::from_raw_parts(p, n);
                Some(String::from_utf8_lossy(bytes).into_owned())
            }
        })
        .ok()
        .flatten()
    }

    /// The value as bytes (None: NULL).
    pub fn column_blob(&self, i: i32) -> Option<Vec<u8>> {
        with(self.store.as_ref(), || {
            // SAFETY: under the lock; as column_text
            unsafe {
                if ffi::sqlite3_column_type(self.stmt, i) == NULL {
                    return None;
                }
                let p = ffi::sqlite3_column_blob(self.stmt, i) as *const u8;
                let n = ffi::sqlite3_column_bytes(self.stmt, i).max(0) as usize;
                if p.is_null() || n == 0 {
                    return Some(Vec::new());
                }
                Some(core::slice::from_raw_parts(p, n).to_vec())
            }
        })
        .ok()
        .flatten()
    }

    /// It writes nothing (a SELECT).
    pub fn readonly(&self) -> bool {
        // SAFETY: under the lock
        with(self.store.as_ref(), || unsafe { ffi::sqlite3_stmt_readonly(self.stmt) != 0 }).unwrap_or(false)
    }
}

impl Drop for Statement {
    fn drop(&mut self) {
        // SAFETY: under the lock; finalized once
        let _ = with(self.store.as_ref(), || unsafe { ffi::sqlite3_finalize(self.stmt) });
    }
}

/// `s` with a NUL after it (one inside: MISUSE).
fn c_string(s: &str) -> Result<Vec<u8>, Error> {
    if s.as_bytes().contains(&0) {
        return Err(Error::new(MISUSE, "a NUL character in the text"));
    }
    let mut v = Vec::with_capacity(s.len() + 1);
    v.extend_from_slice(s.as_bytes());
    v.push(0);
    Ok(v)
}

// The VFS's files (the C side's `vfs_*` and `file_*`), holding the lock ----

/// The C string `p` (null or not UTF-8: None).
///
/// # Safety
/// `p` null or NUL-terminated.
unsafe fn name_of<'a>(p: *const c_char) -> Option<&'a str> {
    if p.is_null() {
        return None;
    }
    // SAFETY: as the caller says
    unsafe { core::ffi::CStr::from_ptr(p) }.to_str().ok()
}

/// The running call's store.
fn current() -> Option<Arc<dyn Store>> {
    // SAFETY: a callback, inside `with`; the reference dropped at once
    unsafe { state().store.clone() }
}

/// Open file `id`'s store and name.
fn file(id: u32) -> Option<(Arc<dyn Store>, String)> {
    // SAFETY: a callback, inside `with`; the reference dropped at once
    unsafe { state().files.get(&id).map(|o| (o.store.clone(), o.name.clone())) }
}

const OPEN_DELETEONCLOSE: c_int = 0x0000_0008;

/// File `name` of the running call's store opened: its number (0: it
/// can't be).
#[unsafe(no_mangle)]
unsafe extern "C" fn ferrite_sqlite_file_open(name: *const c_char, flags: c_int) -> u32 {
    // SAFETY: SQLite's file name, NUL-terminated
    let Some(name) = (unsafe { name_of(name) }) else { return 0 };
    let Some(store) = current().filter(|s| s.allows(name)) else { return 0 };
    // SAFETY: a callback, inside `with`
    let st = unsafe { state() };
    let mut id = st.last;
    loop {
        id = id.wrapping_add(1).max(1);
        if !st.files.contains_key(&id) {
            break;
        }
    }
    st.last = id;
    let open = Open {
        store,
        name: name.into(),
        level: LOCK_NONE,
        delete: flags & OPEN_DELETEONCLOSE != 0,
    };
    st.files.insert(id, open);
    id
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_file_close(id: u32) {
    ferrite_sqlite_file_unlock(id, LOCK_NONE);
    // SAFETY: a callback, inside `with`; the reference dropped before the store's call
    let open = unsafe { state().files.remove(&id) };
    if let Some(o) = open.filter(|o| o.delete) {
        o.store.delete(&o.name);
    }
}

/// Up to `n` bytes of file `id` from `at` into `buf`: how many there were
/// (-1: an error).
#[unsafe(no_mangle)]
unsafe extern "C" fn ferrite_sqlite_file_read(id: u32, buf: *mut c_void, n: c_int, at: i64) -> c_int {
    let (Some((store, name)), Ok(n), Ok(mut at)) = (file(id), usize::try_from(n), u64::try_from(at)) else {
        return -1;
    };
    // SAFETY: SQLite's buffer of `n` bytes
    let buf = unsafe { core::slice::from_raw_parts_mut(buf as *mut u8, n) };
    let mut got = 0;
    while got < n {
        let Some(part) = store.read(&name, at, (n - got).min(PART)) else { return -1 };
        let k = part.len().min(n - got);
        buf[got..got + k].copy_from_slice(&part[..k]);
        got += k;
        at += k as u64;
        if k == 0 {
            break;
        }
    }
    got as c_int
}

/// `n` bytes of `buf` written into file `id` at `at`: whether they were.
#[unsafe(no_mangle)]
unsafe extern "C" fn ferrite_sqlite_file_write(id: u32, buf: *const c_void, n: c_int, at: i64) -> c_int {
    let (Some((store, name)), Ok(n), Ok(at)) = (file(id), usize::try_from(n), u64::try_from(at)) else {
        return 0;
    };
    // SAFETY: SQLite's `n` bytes
    let data = unsafe { core::slice::from_raw_parts(buf as *const u8, n) };
    let ok = (data.chunks(PART).enumerate()).all(|(i, part)| store.write(&name, at + (i * PART) as u64, part));
    // (nothing to write still makes the file)
    (ok && (n > 0 || store.write(&name, at, &[]))) as c_int
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_file_truncate(id: u32, size: i64) -> c_int {
    match (file(id), u64::try_from(size)) {
        (Some((store, name)), Ok(size)) => store.truncate(&name, size) as c_int,
        _ => 0,
    }
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_file_sync(id: u32) -> c_int {
    file(id).is_some_and(|(store, name)| store.sync(&name)) as c_int
}

/// File `id`'s bytes (none there yet: 0; -1: an error).
#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_file_size(id: u32) -> i64 {
    match file(id) {
        Some((store, name)) => store.size(&name).map_or(0, |n| n.min(i64::MAX as u64) as i64),
        None => -1,
    }
}

/// File `id`'s locks: (store id, name) and its level, `f` on them.
fn locks<R>(id: u32, f: impl FnOnce(&mut Locks, &mut c_int) -> R) -> Option<R> {
    // SAFETY: a callback, inside `with`; the reference dropped at its end
    let st = unsafe { state() };
    let o = st.files.get_mut(&id)?;
    let key = (String::from(o.store.id()), o.name.clone());
    let l = st.locks.entry(key.clone()).or_default();
    let r = f(l, &mut o.level);
    if l.shared == 0 && !l.reserved && !l.pending && !l.exclusive {
        st.locks.remove(&key);
    }
    Some(r)
}

/// File `id` locked up to `want` (SHARED, RESERVED or EXCLUSIVE): OK, or
/// BUSY while another connection's lock is in the way.
#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_file_lock(id: u32, want: c_int) -> c_int {
    locks(id, |l, level| {
        if *level >= want {
            return OK;
        }
        match want {
            LOCK_SHARED => {
                if l.pending || l.exclusive {
                    return BUSY;
                }
                l.shared += 1;
                *level = LOCK_SHARED;
            }
            LOCK_RESERVED => {
                if l.reserved {
                    return BUSY;
                }
                l.reserved = true;
                *level = LOCK_RESERVED;
            }
            _ => {
                // PENDING on the way: no new readers; EXCLUSIVE once the others left
                if *level < LOCK_RESERVED {
                    if l.reserved {
                        return BUSY;
                    }
                    l.reserved = true;
                }
                l.pending = true;
                *level = LOCK_PENDING;
                if l.shared > 1 {
                    return BUSY;
                }
                l.exclusive = true;
                *level = LOCK_EXCLUSIVE;
            }
        }
        OK
    })
    .unwrap_or(ffi::IOERR_LOCK)
}

/// File `id`'s lock down to `to` (SHARED or NONE).
#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_file_unlock(id: u32, to: c_int) {
    locks(id, |l, level| {
        if *level >= LOCK_RESERVED && to < LOCK_RESERVED {
            // (the writer's alone)
            (l.reserved, l.pending, l.exclusive) = (false, false, false);
        }
        if *level >= LOCK_SHARED && to < LOCK_SHARED {
            l.shared = l.shared.saturating_sub(1);
        }
        *level = (*level).min(to);
    });
}

/// Whether a connection holds RESERVED or above on file `id`.
#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_file_reserved(id: u32) -> c_int {
    locks(id, |l, _| l.reserved || l.pending || l.exclusive).unwrap_or(false) as c_int
}

/// File `name` of the running call's store removed: 1, 0 when it wasn't
/// there, -1 when it can't be.
#[unsafe(no_mangle)]
unsafe extern "C" fn ferrite_sqlite_file_delete(name: *const c_char) -> c_int {
    // SAFETY: SQLite's file name
    let name = unsafe { name_of(name) };
    match (current(), name) {
        (Some(store), Some(name)) if store.allows(name) => store.delete(name) as c_int,
        _ => -1,
    }
}

/// Whether file `name` of the running call's store is there with something
/// in it.
#[unsafe(no_mangle)]
unsafe extern "C" fn ferrite_sqlite_file_exists(name: *const c_char) -> c_int {
    // SAFETY: SQLite's file name
    let name = unsafe { name_of(name) };
    match (current(), name) {
        (Some(store), Some(name)) if store.allows(name) => store.size(name).is_some_and(|n| n > 0) as c_int,
        _ => 0,
    }
}

// What the C side calls ---------------------------------------------------

fn layout(size: u32) -> Option<Layout> {
    Layout::from_size_align(size as usize, 8).ok()
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_alloc(size: u32) -> *mut c_void {
    match layout(size) {
        // SAFETY: a non-zero layout (C asks for at least 9 bytes)
        Some(l) if size > 0 => unsafe { alloc::alloc::alloc(l).cast() },
        _ => core::ptr::null_mut(),
    }
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_dealloc(p: *mut c_void, size: u32) {
    if let (false, Some(l)) = (p.is_null(), layout(size)) {
        // SAFETY: a block from ferrite_sqlite_alloc / _realloc of `size`
        unsafe { alloc::alloc::dealloc(p.cast(), l) }
    }
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_realloc(p: *mut c_void, size: u32, new_size: u32) -> *mut c_void {
    match layout(size) {
        // SAFETY: a block of `size` from here, a non-zero new size
        Some(l) if new_size > 0 => unsafe { alloc::alloc::realloc(p.cast(), l, new_size as usize).cast() },
        _ => core::ptr::null_mut(),
    }
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_now_ms() -> i64 {
    NOW_MS.load(Ordering::Relaxed)
}

#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_zone_s() -> i32 {
    ZONE_S.load(Ordering::Relaxed)
}

/// xorshift32 seeded by the clock: random() and temporary names, nothing
/// that needs to be secret.
#[unsafe(no_mangle)]
extern "C" fn ferrite_sqlite_random(out: *mut c_void, n: c_int) {
    let mut x = RANDOM.load(Ordering::Relaxed) ^ (NOW_MS.load(Ordering::Relaxed) as u32);
    for i in 0..n.max(0) as usize {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        // SAFETY: `out` holds `n` bytes
        unsafe { (out as *mut u8).add(i).write(x as u8) };
    }
    RANDOM.store(x, Ordering::Relaxed);
}
