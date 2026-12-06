//! The SQLite calls the wrapper makes (sqlite3.h's), and `c/ferrite_sqlite.c`'s.

use core::ffi::{c_char, c_int, c_uchar, c_void};

#[repr(C)]
pub struct sqlite3 {
    _private: [u8; 0],
}

#[repr(C)]
pub struct sqlite3_stmt {
    _private: [u8; 0],
}

pub const OK: c_int = 0;
pub const ERROR: c_int = 1;
pub const NOMEM: c_int = 7;
pub const IOERR: c_int = 10;
pub const FULL: c_int = 13;
pub const TOOBIG: c_int = 18;
pub const MISUSE: c_int = 21;
pub const RANGE: c_int = 25;
pub const ROW: c_int = 100;
pub const DONE: c_int = 101;

pub const INTEGER: c_int = 1;
pub const FLOAT: c_int = 2;
pub const TEXT: c_int = 3;
pub const BLOB: c_int = 4;
pub const NULL: c_int = 5;

pub const OPEN_READWRITE: c_int = 0x0000_0002;
pub const OPEN_CREATE: c_int = 0x0000_0004;
pub const OPEN_EXRESCODE: c_int = 0x0200_0000;

pub const DESERIALIZE_FREEONCLOSE: u32 = 1;
pub const DESERIALIZE_RESIZEABLE: u32 = 2;
pub const SERIALIZE_NOCOPY: u32 = 1;

type Callback = Option<unsafe extern "C" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int>;

unsafe extern "C" {
    pub fn ferrite_sqlite_init() -> c_int;
    pub fn ferrite_sqlite_size_limit(db: *mut sqlite3, max: i64) -> c_int;
    pub fn ferrite_sqlite_bind_text(s: *mut sqlite3_stmt, i: c_int, text: *const c_char, n: c_int) -> c_int;
    pub fn ferrite_sqlite_bind_blob(s: *mut sqlite3_stmt, i: c_int, data: *const c_void, n: c_int) -> c_int;

    pub fn sqlite3_open_v2(name: *const c_char, db: *mut *mut sqlite3, flags: c_int, vfs: *const c_char) -> c_int;
    pub fn sqlite3_close_v2(db: *mut sqlite3) -> c_int;
    pub fn sqlite3_errmsg(db: *mut sqlite3) -> *const c_char;
    pub fn sqlite3_errstr(rc: c_int) -> *const c_char;
    pub fn sqlite3_exec(
        db: *mut sqlite3,
        sql: *const c_char,
        callback: Callback,
        arg: *mut c_void,
        err: *mut *mut c_char,
    ) -> c_int;
    pub fn sqlite3_malloc64(n: u64) -> *mut c_void;
    pub fn sqlite3_deserialize(db: *mut sqlite3, schema: *const c_char, data: *mut u8, size: i64, capacity: i64, flags: u32) -> c_int;
    pub fn sqlite3_serialize(db: *mut sqlite3, schema: *const c_char, size: *mut i64, flags: u32) -> *mut u8;
    pub fn sqlite3_changes64(db: *mut sqlite3) -> i64;
    pub fn sqlite3_last_insert_rowid(db: *mut sqlite3) -> i64;
    pub fn sqlite3_get_autocommit(db: *mut sqlite3) -> c_int;

    pub fn sqlite3_prepare_v3(
        db: *mut sqlite3,
        sql: *const c_char,
        n: c_int,
        flags: u32,
        stmt: *mut *mut sqlite3_stmt,
        tail: *mut *const c_char,
    ) -> c_int;
    pub fn sqlite3_db_handle(s: *mut sqlite3_stmt) -> *mut sqlite3;
    pub fn sqlite3_step(s: *mut sqlite3_stmt) -> c_int;
    pub fn sqlite3_reset(s: *mut sqlite3_stmt) -> c_int;
    pub fn sqlite3_clear_bindings(s: *mut sqlite3_stmt) -> c_int;
    pub fn sqlite3_finalize(s: *mut sqlite3_stmt) -> c_int;
    pub fn sqlite3_stmt_readonly(s: *mut sqlite3_stmt) -> c_int;
    pub fn sqlite3_bind_parameter_count(s: *mut sqlite3_stmt) -> c_int;
    pub fn sqlite3_bind_parameter_index(s: *mut sqlite3_stmt, name: *const c_char) -> c_int;
    pub fn sqlite3_bind_int64(s: *mut sqlite3_stmt, i: c_int, v: i64) -> c_int;
    pub fn sqlite3_bind_double(s: *mut sqlite3_stmt, i: c_int, v: f64) -> c_int;
    pub fn sqlite3_bind_null(s: *mut sqlite3_stmt, i: c_int) -> c_int;
    pub fn sqlite3_column_count(s: *mut sqlite3_stmt) -> c_int;
    pub fn sqlite3_column_name(s: *mut sqlite3_stmt, i: c_int) -> *const c_char;
    pub fn sqlite3_column_type(s: *mut sqlite3_stmt, i: c_int) -> c_int;
    pub fn sqlite3_column_int64(s: *mut sqlite3_stmt, i: c_int) -> i64;
    pub fn sqlite3_column_double(s: *mut sqlite3_stmt, i: c_int) -> f64;
    pub fn sqlite3_column_text(s: *mut sqlite3_stmt, i: c_int) -> *const c_uchar;
    pub fn sqlite3_column_blob(s: *mut sqlite3_stmt, i: c_int) -> *const c_void;
    pub fn sqlite3_column_bytes(s: *mut sqlite3_stmt, i: c_int) -> c_int;
}
