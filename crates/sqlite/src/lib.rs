//! SQLite (`vendor/sqlite`, 3.54.1, public domain) for `Ferrite.Sqlite`:
//! a database is a memdb image in memory ([`Database::open`] from a file's
//! bytes, [`Database::with_image`] to write it back whole), its journal
//! and temporary files in memory; no VFS reaches a file (`c/ferrite_sqlite.c`).
//!
//! One SQLite for the whole system, built without threads: every call
//! goes through [`with`], a spin lock (any core). SQLite calls back only
//! into the allocator, the clock ([`set_clock`]) and the randomness here,
//! never into a VM.

#![no_std]

extern crate alloc;

#[cfg(all(target_arch = "arm", target_os = "none"))]
mod bare;
mod ffi;

use alloc::string::String;
use alloc::vec::Vec;
use core::alloc::Layout;
use core::cell::UnsafeCell;
use core::ffi::{c_char, c_int, c_void};
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU32, Ordering};

pub use ffi::{
    BLOB, DONE, ERROR, FLOAT, FULL, INTEGER, IOERR, MISUSE, NOMEM, NULL, OK, RANGE, ROW, TEXT,
    TOOBIG,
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

struct Lock {
    busy: AtomicBool,
    /// sqlite3_initialize's result, once it ran
    init: UnsafeCell<Option<c_int>>,
}

// SAFETY: `init` is reached only holding `busy`.
unsafe impl Sync for Lock {}

static LOCK: Lock = Lock {
    busy: AtomicBool::new(false),
    init: UnsafeCell::new(None),
};

/// Run `f` holding SQLite (spinning while another core has it), SQLite
/// initialized first: Err when it couldn't be.
fn with<R>(f: impl FnOnce() -> R) -> Result<R, Error> {
    while LOCK
        .busy
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    // SAFETY: `busy` taken: the only reference until it is released.
    let init = unsafe { &mut *LOCK.init.get() };
    // SAFETY: the C side's init, once, before any other SQLite call.
    let rc = *init.get_or_insert_with(|| unsafe { ffi::ferrite_sqlite_init() });
    let r = if rc == OK {
        Ok(f())
    } else {
        Err(Error::new(rc, "SQLite can't start"))
    };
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

/// A connection to one database, a memdb image. Dropped: closed (its
/// statements may outlive it: SQLite keeps it until they are finalized).
pub struct Database {
    db: *mut ffi::sqlite3,
}

// SAFETY: the connection is used only under the lock, from one owner.
unsafe impl Send for Database {}

impl Database {
    /// A database from `image` (a file's bytes; empty: a new one), never
    /// larger than `limit` bytes (past it: FULL).
    pub fn open(image: &[u8], limit: usize) -> Result<Database, Error> {
        let db = with(|| {
            let mut db = core::ptr::null_mut();
            // SAFETY: under the lock; a private memdb ("db", no '/'), the VFS
            // name a static string. On failure the handle is closed here
            // (not by a Database's drop, which takes the lock).
            unsafe {
                let flags = ffi::OPEN_READWRITE | ffi::OPEN_CREATE | ffi::OPEN_EXRESCODE;
                let rc = ffi::sqlite3_open_v2(c"db".as_ptr(), &mut db, flags, c"memdb".as_ptr());
                let rc = if rc != OK || image.is_empty() {
                    rc
                } else {
                    let n = image.len();
                    let buf = ffi::sqlite3_malloc64(n as u64) as *mut u8;
                    if buf.is_null() {
                        NOMEM
                    } else {
                        core::ptr::copy_nonoverlapping(image.as_ptr(), buf, n);
                        ffi::sqlite3_deserialize(
                            db,
                            c"main".as_ptr(),
                            buf,
                            n as i64,
                            n as i64,
                            ffi::DESERIALIZE_FREEONCLOSE | ffi::DESERIALIZE_RESIZEABLE,
                        )
                    }
                };
                let rc = if rc != OK {
                    rc
                } else {
                    ffi::ferrite_sqlite_size_limit(db, limit as i64);
                    // the journal in memory; a whole image written is the commit
                    ffi::sqlite3_exec(
                        db,
                        c"PRAGMA journal_mode=MEMORY".as_ptr(),
                        None,
                        core::ptr::null_mut(),
                        core::ptr::null_mut(),
                    )
                };
                if rc != OK {
                    let e = error(db, rc);
                    ffi::sqlite3_close_v2(db);
                    return Err(e);
                }
                Ok(db)
            }
        })??;
        Ok(Database { db })
    }

    /// Run `sql`: every statement in it, rows thrown away.
    pub fn exec(&self, sql: &str) -> Result<(), Error> {
        let sql = c_string(sql)?;
        with(|| {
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
        with(|| {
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
                Ok((!stmt.is_null()).then(|| (Statement { stmt }, used)))
            }
        })?
    }

    /// Rows the last INSERT, UPDATE or DELETE changed.
    pub fn changes(&self) -> i64 {
        // SAFETY: under the lock
        with(|| unsafe { ffi::sqlite3_changes64(self.db) }).unwrap_or(0)
    }

    pub fn last_insert_rowid(&self) -> i64 {
        // SAFETY: under the lock
        with(|| unsafe { ffi::sqlite3_last_insert_rowid(self.db) }).unwrap_or(0)
    }

    /// Outside a transaction (none begun, or the last one ended).
    pub fn autocommit(&self) -> bool {
        // SAFETY: under the lock
        with(|| unsafe { ffi::sqlite3_get_autocommit(self.db) != 0 }).unwrap_or(true)
    }

    /// `f` on the database's image as it is now (None: it has no pages).
    pub fn with_image<R>(&self, f: impl FnOnce(Option<&[u8]>) -> R) -> R {
        let mut f = Some(f);
        let r = with(|| {
            let mut size: i64 = 0;
            // SAFETY: under the lock: memdb's own buffer, not copied (null
            // when it has none); read before anything else runs on it.
            unsafe {
                let p = ffi::sqlite3_serialize(
                    self.db,
                    c"main".as_ptr(),
                    &mut size,
                    ffi::SERIALIZE_NOCOPY,
                );
                let image = (!p.is_null() && size > 0)
                    .then(|| core::slice::from_raw_parts(p as *const u8, size as usize));
                (f.take().unwrap())(image)
            }
        });
        match r {
            Ok(r) => r,
            Err(_) => (f.take().unwrap())(None),
        }
    }

    /// The header's change counter, which each committed write moves (None:
    /// no pages).
    pub fn change_counter(&self) -> Option<u32> {
        self.with_image(|i| {
            let i = i?;
            (i.len() >= 100).then(|| u32::from_be_bytes([i[24], i[25], i[26], i[27]]))
        })
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        // SAFETY: under the lock; close_v2 waits for its statements
        let _ = with(|| unsafe { ffi::sqlite3_close_v2(self.db) });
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
        with(|| {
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
        let _ = with(|| unsafe { ffi::sqlite3_reset(self.stmt) });
    }

    pub fn clear_bindings(&mut self) {
        // SAFETY: under the lock
        let _ = with(|| unsafe { ffi::sqlite3_clear_bindings(self.stmt) });
    }

    /// Parameters `?`, `?N`, `:name`: the largest index.
    pub fn parameter_count(&self) -> i32 {
        // SAFETY: under the lock
        with(|| unsafe { ffi::sqlite3_bind_parameter_count(self.stmt) }).unwrap_or(0)
    }

    /// The index of parameter `name` (with its `:`, `@` or `$`), 0: none.
    pub fn parameter_index(&self, name: &str) -> i32 {
        let Ok(name) = c_string(name) else { return 0 };
        // SAFETY: under the lock; `name` NUL-terminated
        with(|| unsafe {
            ffi::sqlite3_bind_parameter_index(self.stmt, name.as_ptr() as *const c_char)
        })
        .unwrap_or(0)
    }

    pub fn bind_int64(&mut self, i: i32, v: i64) -> Result<(), Error> {
        // SAFETY: under the lock
        with(|| self.check(unsafe { ffi::sqlite3_bind_int64(self.stmt, i, v) }))?
    }

    pub fn bind_double(&mut self, i: i32, v: f64) -> Result<(), Error> {
        // SAFETY: under the lock
        with(|| self.check(unsafe { ffi::sqlite3_bind_double(self.stmt, i, v) }))?
    }

    pub fn bind_null(&mut self, i: i32) -> Result<(), Error> {
        // SAFETY: under the lock
        with(|| self.check(unsafe { ffi::sqlite3_bind_null(self.stmt, i) }))?
    }

    pub fn bind_text(&mut self, i: i32, v: &str) -> Result<(), Error> {
        let n = c_int::try_from(v.len()).map_err(|_| Error::new(TOOBIG, "string or blob too big"))?;
        // SAFETY: under the lock; copied (SQLITE_TRANSIENT)
        with(|| {
            self.check(unsafe {
                ffi::ferrite_sqlite_bind_text(self.stmt, i, v.as_ptr() as *const c_char, n)
            })
        })?
    }

    pub fn bind_blob(&mut self, i: i32, v: &[u8]) -> Result<(), Error> {
        let n = c_int::try_from(v.len()).map_err(|_| Error::new(TOOBIG, "string or blob too big"))?;
        // SAFETY: under the lock; copied (SQLITE_TRANSIENT)
        with(|| {
            self.check(unsafe {
                ffi::ferrite_sqlite_bind_blob(self.stmt, i, v.as_ptr() as *const c_void, n)
            })
        })?
    }

    pub fn column_count(&self) -> i32 {
        // SAFETY: under the lock
        with(|| unsafe { ffi::sqlite3_column_count(self.stmt) }).unwrap_or(0)
    }

    /// Column `i`'s name ("" outside the columns).
    pub fn column_name(&self, i: i32) -> String {
        // SAFETY: under the lock; null outside the columns
        with(|| unsafe { text(ffi::sqlite3_column_name(self.stmt, i)) }).unwrap_or_default()
    }

    /// INTEGER, FLOAT, TEXT, BLOB or NULL: the current row's value's.
    pub fn column_type(&self, i: i32) -> i32 {
        // SAFETY: under the lock (outside the columns or a row: NULL)
        with(|| unsafe { ffi::sqlite3_column_type(self.stmt, i) }).unwrap_or(NULL)
    }

    pub fn column_int64(&self, i: i32) -> i64 {
        // SAFETY: under the lock
        with(|| unsafe { ffi::sqlite3_column_int64(self.stmt, i) }).unwrap_or(0)
    }

    pub fn column_double(&self, i: i32) -> f64 {
        // SAFETY: under the lock
        with(|| unsafe { ffi::sqlite3_column_double(self.stmt, i) }).unwrap_or(0.0)
    }

    /// The value as text (None: NULL); bad UTF-8 as U+FFFD.
    pub fn column_text(&self, i: i32) -> Option<String> {
        with(|| {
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
        with(|| {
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
        with(|| unsafe { ffi::sqlite3_stmt_readonly(self.stmt) != 0 }).unwrap_or(false)
    }
}

impl Drop for Statement {
    fn drop(&mut self) {
        // SAFETY: under the lock; finalized once
        let _ = with(|| unsafe { ffi::sqlite3_finalize(self.stmt) });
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
