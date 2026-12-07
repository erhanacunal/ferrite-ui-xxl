//! `Ferrite.SqliteDatabase` and `SqliteStatement` (`lib/Sqlite.fr`): their
//! SQLite objects (`ferrite_sqlite`) by the objects' handles, dropped after
//! the collection that frees them, as images are. A database is the app's
//! file `name` (`Vm::files`), read and written a page at a time by SQLite
//! ([`AppFiles`], `Files::read_at` / `write_at` / `sync`), its rollback
//! journal the file `NAME-journal` beside it: a commit is SQLite's, a
//! power cut leaves the last one (the journal rolls back a half-done one
//! when the database is next opened).

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use ferrite_sqlite::{Database, Statement, Step};

use crate::intrinsics::Op;
use crate::{Fault, Files, Vm};

/// An app's files as SQLite's store: a database and its journals only.
struct AppFiles {
    files: &'static dyn Files,
    app: String,
}

// SAFETY: a store is called only holding SQLite's lock, for calls on its
// own database, which one VM owns; a host's `Files` is a static that any
// of its processes' VMs calls.
unsafe impl Send for AppFiles {}
unsafe impl Sync for AppFiles {}

/// Whether `name` is a database's file: a file's name, its journal
/// (`NAME-journal`) or a super-journal (`NAME-mj` and 9 hex digits).
fn db_file_ok(name: &str) -> bool {
    if crate::file_name_ok(name) {
        return true;
    }
    if let Some(base) = name.strip_suffix("-journal") {
        return crate::file_name_ok(base);
    }
    match name.len().checked_sub(12).and_then(|i| Some((name.get(..i)?, name.get(i..)?))) {
        Some((base, mj)) => {
            crate::file_name_ok(base)
                && mj.starts_with("-mj")
                && mj[3..].bytes().all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b))
        }
        None => false,
    }
}

impl ferrite_sqlite::Store for AppFiles {
    fn id(&self) -> &str {
        &self.app
    }
    fn allows(&self, name: &str) -> bool {
        db_file_ok(name)
    }
    fn read(&self, name: &str, offset: u64, len: usize) -> Option<Vec<u8>> {
        if !db_file_ok(name) {
            return None;
        }
        // (no file: nothing in it)
        match self.files.read_at(&self.app, name, offset, len) {
            Some(d) => Some(d),
            None => self.files.size(&self.app, name).is_none().then(Vec::new),
        }
    }
    fn write(&self, name: &str, offset: u64, data: &[u8]) -> bool {
        let end = offset.saturating_add(data.len() as u64);
        db_file_ok(name) && end <= crate::FILE_SIZE_MAX && self.files.write_at(&self.app, name, offset, data)
    }
    fn truncate(&self, name: &str, len: u64) -> bool {
        db_file_ok(name) && len <= crate::FILE_SIZE_MAX && self.files.set_len(&self.app, name, len)
    }
    fn sync(&self, name: &str) -> bool {
        db_file_ok(name) && self.files.sync(&self.app, name)
    }
    fn size(&self, name: &str) -> Option<u64> {
        if !db_file_ok(name) {
            return None;
        }
        self.files.size(&self.app, name)
    }
    fn delete(&self, name: &str) -> bool {
        db_file_ok(name) && self.files.delete(&self.app, name)
    }
}

/// What SQLite's error codes the framework sees beyond SQLite's own: more
/// than one statement in a `Prepare`, none.
const MORE_THAN_ONE: u32 = -1i32 as u32;
const NONE: u32 = -2i32 as u32;

pub(crate) struct Db {
    db: Database,
    /// the last failure's message
    error: String,
}

pub(crate) struct Stmt {
    stmt: Statement,
    /// its database object's handle
    db: u32,
    /// the last failure's message
    error: String,
    /// its last step took less than [`SLOW_US`]: the next runs on the VM's
    /// thread (a trip to the host's costs more than it); a new one's first
    /// goes there (timed one step in [`TIMED`] while quick: the clock can
    /// be a call to the kernel)
    quick: bool,
    steps: u32,
}

const TIMED: u32 = 16;

/// A step that took this long (µs) makes its statement's next go to the
/// host's thread (`Stmt::quick`).
const SLOW_US: u64 = 2000;

#[derive(Default)]
pub(crate) struct Sql {
    dbs: BTreeMap<u32, Db>,
    stmts: BTreeMap<u32, Stmt>,
    /// why the last open or prepare failed (its object has no entry)
    failed: String,
    /// a database or statement out with a job on the host's thread
    /// (`sql_off`): the other calls wait till it is back
    pub(crate) busy: bool,
    /// the wall clock's offset and the zone (seconds) the system gave, and
    /// when (`Vm::now`): asked again after [`CLOCK_KEPT_US`], not each step
    /// (two calls to the system each)
    clock: Option<(u64, i64, i32)>,
}

/// How long [`Sql::clock`] is kept (a change of the clock or the zone is
/// seen this late).
const CLOCK_KEPT_US: u64 = 1_000_000;

/// What a job off the VM's thread has of the app's SQLite: a database or a
/// statement, by its object's handle, out of its table meanwhile.
enum Held {
    Db(u32, Db),
    Stmt(u32, Stmt),
}

impl Sql {
    /// After a collection: what freed objects held, finalized and closed.
    pub(crate) fn swept(&mut self, live: impl Fn(u32) -> bool) {
        self.stmts.retain(|&h, _| live(h));
        self.dbs.retain(|&h, _| live(h));
    }
}

/// An app's database: the most bytes (a page short of what an `int` reaches).
const LIMIT: u64 = crate::FILE_SIZE_MAX - 65536;

impl Vm {
    /// Unix ms and the zone for SQLite's 'now' / 'localtime'.
    fn sql_clock(&mut self) {
        let now = self.now;
        let (offset, zone) = match self.sql.clock {
            Some((at, offset, zone)) if now.wrapping_sub(at) < CLOCK_KEPT_US => (offset, zone),
            _ => {
                let offset = self.system.map_or(0, |s| s.wall_offset_us());
                let zone = self
                    .system
                    .and_then(|s| s.setting("time.zone"))
                    .and_then(|z| z.trim().parse::<i32>().ok())
                    .unwrap_or(0)
                    .clamp(-24 * 60, 24 * 60)
                    * 60;
                self.sql.clock = Some((now, offset, zone));
                (offset, zone)
            }
        };
        let unix_ms = (now as i64 + offset) / 1000 + 946_684_800_000;
        ferrite_sqlite::set_clock(unix_ms, zone);
    }

    fn sql_db(&mut self, h: u32) -> Result<&mut Db, Fault> {
        if h == 0 {
            return Err(Fault::NullReference);
        }
        self.sql.dbs.get_mut(&h).ok_or(Fault::BadAccess)
    }

    fn sql_stmt(&mut self, h: u32) -> Result<&mut Stmt, Fault> {
        if h == 0 {
            return Err(Fault::NullReference);
        }
        self.sql.stmts.get_mut(&h).ok_or(Fault::BadAccess)
    }

    /// A failure's code, its message kept for `ErrorOf`.
    fn sql_failed(slot: &mut String, e: ferrite_sqlite::Error) -> u32 {
        *slot = e.message;
        e.code as u32
    }

    /// `work` on what `take` takes out of the tables, off the VM's thread
    /// where it can (`run_off`), then put back; meanwhile the other SQLite
    /// calls wait (`Block::SqlBusy`): SQLite's lock would hold them anyway.
    fn sql_off(
        &mut self,
        worth: bool,
        take: impl FnOnce(&mut Sql) -> Result<Held, Fault>,
        work: impl FnOnce(&mut Held) -> u32 + Send + 'static,
    ) -> Result<u32, Fault> {
        let (held, r) = match self.job_result::<(Held, u32)>() {
            Some(r) => {
                let r = r?;
                self.sql.busy = false;
                r
            }
            None => {
                if self.sql.busy {
                    return Err(self.wait_for(crate::threads::Block::SqlBusy).err().unwrap_or(Fault::Blocked));
                }
                let mut held = take(&mut self.sql)?;
                match self.run_off(worth, move || {
                    let r = work(&mut held);
                    (held, r)
                }) {
                    Ok(r) => r,
                    Err(f) => {
                        if f == Fault::Blocked {
                            self.sql.busy = true;
                        }
                        return Err(f);
                    }
                }
            }
        };
        match held {
            Held::Db(h, d) => {
                self.sql.dbs.insert(h, d);
            }
            Held::Stmt(h, s) => {
                self.sql.stmts.insert(h, s);
            }
        }
        Ok(r)
    }

    pub(crate) fn sql(&mut self, op: Op, a: &[u32]) -> Result<u32, Fault> {
        if self.sql.busy {
            // a call off the VM's thread has a database or statement out: this one waits
            // (or, the thread's own, run again, takes its outcome)
            return self.sql_off(true, |_| Err(Fault::BadAccess), |_| 0);
        }
        Ok(match op {
            Op::SqlOpen => {
                if a[0] == 0 {
                    return Err(Fault::NullReference);
                }
                self.sql.dbs.remove(&a[0]);
                let file = if a[1] == 0 { None } else { Some(self.text(a[1])?) };
                if file.as_deref().is_some_and(|f| !crate::file_name_ok(f)) {
                    return Err(Fault::BadAccess);
                }
                self.sql_clock();
                let opened = match (file, self.files, self.app_id()) {
                    (Some(name), Some(files), Some(app)) => {
                        let store = Arc::new(AppFiles { files, app });
                        Database::open(&name, store, LIMIT).and_then(|db| {
                            // a file that isn't a database fails here, not later
                            db.exec("SELECT count(*) FROM sqlite_schema").map(|_| db)
                        })
                    }
                    // no place for files: in memory only
                    _ => Database::memory(),
                };
                match opened {
                    Ok(db) => {
                        self.sql.dbs.insert(a[0], Db { db, error: String::new() });
                        0
                    }
                    Err(e) => {
                        self.sql.failed = e.message;
                        e.code as u32
                    }
                }
            }
            Op::SqlClose => {
                let h = a[0];
                self.sql_db(h)?;
                self.sql.stmts.retain(|_, s| s.db != h);
                self.sql.dbs.remove(&h);
                0
            }
            Op::SqlExec => {
                let (h, sql) = (a[0], self.text(a[1])?);
                self.sql_clock();
                self.sql_db(h)?;
                return self.sql_off(
                    true,
                    |s| s.dbs.remove(&h).map(|d| Held::Db(h, d)).ok_or(Fault::BadAccess),
                    move |held| match held {
                        Held::Db(_, d) => match d.db.exec(&sql) {
                            Ok(()) => 0,
                            Err(e) => Self::sql_failed(&mut d.error, e),
                        },
                        Held::Stmt(..) => 0,
                    },
                );
            }
            Op::SqlError => {
                let e = match self.sql.dbs.get(&a[0]) {
                    Some(d) => d.error.clone(),
                    None => self.sql.failed.clone(),
                };
                self.new_string(e.as_bytes())?
            }
            Op::SqlChanges => self.sql_db(a[0])?.db.changes().clamp(0, i32::MAX as i64) as u32,
            Op::SqlLastRowId => {
                let id = self.sql_db(a[0])?.db.last_insert_rowid();
                i32::try_from(id).map_err(|_| Fault::NegativeSize)? as u32
            }
            Op::SqlAutocommit => self.sql_db(a[0])?.db.autocommit() as u32,
            Op::SqlPrepare => {
                let (s, h) = (a[0], a[1]);
                if s == 0 {
                    return Err(Fault::NullReference);
                }
                self.sql.stmts.remove(&s);
                let sql = self.text(a[2])?;
                let d = self.sql_db(h)?;
                match d.db.prepare(&sql) {
                    Ok(None) => NONE,
                    Ok(Some((stmt, used))) => {
                        let rest = &sql[used..];
                        let more = match d.db.prepare(rest) {
                            Ok(None) => false,
                            Ok(Some(_)) | Err(_) => true,
                        };
                        if more {
                            MORE_THAN_ONE
                        } else {
                            self.sql.stmts.insert(
                                s,
                                Stmt {
                                    stmt,
                                    db: h,
                                    error: String::new(),
                                    quick: false,
                                    steps: 0,
                                },
                            );
                            0
                        }
                    }
                    Err(e) => {
                        let code = e.code as u32;
                        d.error = e.message.clone();
                        self.sql.failed = e.message;
                        code
                    }
                }
            }
            Op::SqlStep => {
                let h = a[0];
                self.sql_clock();
                let worth = !self.sql_stmt(h)?.quick;
                let clock = self.time_us;
                return self.sql_off(
                    worth,
                    |s| s.stmts.remove(&h).map(|st| Held::Stmt(h, st)).ok_or(Fault::BadAccess),
                    move |held| match held {
                        Held::Stmt(_, st) => {
                            st.steps = st.steps.wrapping_add(1);
                            let timed = !st.quick || st.steps % TIMED == 0;
                            let t0 = clock.filter(|_| timed).map(|c| c());
                            let r = match st.stmt.step() {
                                Ok(Step::Row) => ferrite_sqlite::ROW as u32,
                                Ok(Step::Done) => ferrite_sqlite::DONE as u32,
                                Err(e) => Self::sql_failed(&mut st.error, e),
                            };
                            // (no clock: quick, the tests' way, where time is the turn's)
                            match (clock, t0) {
                                (None, _) => st.quick = true,
                                (Some(c), Some(t0)) => st.quick = c().saturating_sub(t0) < SLOW_US,
                                _ => {}
                            }
                            r
                        }
                        Held::Db(..) => 0,
                    },
                );
            }
            Op::SqlReset | Op::SqlFinalize => {
                let st = self.sql_stmt(a[0])?;
                if matches!(op, Op::SqlReset) {
                    st.stmt.reset();
                } else {
                    self.sql.stmts.remove(&a[0]);
                }
                0
            }
            Op::SqlClear => {
                self.sql_stmt(a[0])?.stmt.clear_bindings();
                0
            }
            Op::SqlStmtError => {
                let e = match self.sql.stmts.get(&a[0]) {
                    Some(s) => s.error.clone(),
                    None => self.sql.failed.clone(),
                };
                self.new_string(e.as_bytes())?
            }
            Op::SqlBindInt | Op::SqlBindFloat | Op::SqlBindString | Op::SqlBindBlob | Op::SqlBindNull => {
                let i = a[1] as i32;
                let text = match op {
                    Op::SqlBindString => Some(self.text(a[2])?),
                    _ => None,
                };
                let blob = match op {
                    Op::SqlBindBlob => Some(self.bytes_of(a[2])?),
                    _ => None,
                };
                let st = self.sql_stmt(a[0])?;
                let r = match op {
                    Op::SqlBindInt => st.stmt.bind_int64(i, a[2] as i32 as i64),
                    Op::SqlBindFloat => st.stmt.bind_double(i, f32::from_bits(a[2]) as f64),
                    Op::SqlBindString => st.stmt.bind_text(i, text.as_deref().unwrap_or("")),
                    Op::SqlBindBlob => st.stmt.bind_blob(i, blob.as_deref().unwrap_or(&[])),
                    _ => st.stmt.bind_null(i),
                };
                match r {
                    Ok(()) => 0,
                    Err(e) => Self::sql_failed(&mut st.error, e),
                }
            }
            Op::SqlParamCount => self.sql_stmt(a[0])?.stmt.parameter_count() as u32,
            Op::SqlParamIndex => {
                let name = self.text(a[1])?;
                self.sql_stmt(a[0])?.stmt.parameter_index(&name) as u32
            }
            Op::SqlColCount => self.sql_stmt(a[0])?.stmt.column_count() as u32,
            Op::SqlColName => {
                let name = self.sql_stmt(a[0])?.stmt.column_name(a[1] as i32);
                self.new_string(name.as_bytes())?
            }
            Op::SqlColType => self.sql_stmt(a[0])?.stmt.column_type(a[1] as i32) as u32,
            Op::SqlColFits => {
                let v = self.sql_stmt(a[0])?.stmt.column_int64(a[1] as i32);
                i32::try_from(v).is_ok() as u32
            }
            Op::SqlColInt => self.sql_stmt(a[0])?.stmt.column_int64(a[1] as i32) as i32 as u32,
            Op::SqlColFloat => (self.sql_stmt(a[0])?.stmt.column_double(a[1] as i32) as f32).to_bits(),
            Op::SqlColString => match self.sql_stmt(a[0])?.stmt.column_text(a[1] as i32) {
                Some(t) => self.new_string(t.as_bytes())?,
                None => 0,
            },
            Op::SqlColBlob => match self.sql_stmt(a[0])?.stmt.column_blob(a[1] as i32) {
                Some(b) if b.len() <= crate::FILE_MAX => self.new_bytes(&b)?,
                Some(_) => return Err(Fault::OutOfMemory),
                None => 0,
            },
            _ => return Err(Fault::BadAccess),
        })
    }
}
