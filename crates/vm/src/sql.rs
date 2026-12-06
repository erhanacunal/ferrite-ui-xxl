//! `Ferrite.SqliteDatabase` and `SqliteStatement` (`lib/Sqlite.fr`): their
//! SQLite objects (`ferrite_sqlite`) by the objects' handles, dropped after
//! the collection that frees them, as images are. A database is the app's
//! file `name` (`Vm::files`) opened as an image in memory; after each call
//! that may have committed (outside a transaction, the header's change
//! counter moved) the image is written back whole: `Files::write`
//! replaces a file at once, so the file is always a committed state.

use alloc::collections::BTreeMap;
use alloc::string::String;

use ferrite_sqlite::{Database, Statement, Step};

use crate::intrinsics::Op;
use crate::{Fault, Vm};

/// What SQLite's error codes the framework sees beyond SQLite's own: more
/// than one statement in a `Prepare`, none.
const MORE_THAN_ONE: u32 = -1i32 as u32;
const NONE: u32 = -2i32 as u32;

pub(crate) struct Db {
    db: Database,
    /// the app's file (None: in memory only)
    file: Option<String>,
    /// the change counter the file has
    saved: Option<u32>,
    /// the last failure's message
    error: String,
}

pub(crate) struct Stmt {
    stmt: Statement,
    /// its database object's handle
    db: u32,
    /// the last failure's message
    error: String,
}

#[derive(Default)]
pub(crate) struct Sql {
    dbs: BTreeMap<u32, Db>,
    stmts: BTreeMap<u32, Stmt>,
    /// why the last open or prepare failed (its object has no entry)
    failed: String,
}

impl Sql {
    /// After a collection: what freed objects held, finalized and closed.
    pub(crate) fn swept(&mut self, live: impl Fn(u32) -> bool) {
        self.stmts.retain(|&h, _| live(h));
        self.dbs.retain(|&h, _| live(h));
    }
}

/// An app's database: the most bytes, a file's.
const LIMIT: usize = crate::FILE_MAX;

impl Vm {
    /// Unix ms and the zone for SQLite's 'now' / 'localtime'.
    fn sql_clock(&self) {
        let unix_ms = self.wall_us_for_sql() / 1000 + 946_684_800_000;
        let zone = self
            .system
            .and_then(|s| s.setting("time.zone"))
            .and_then(|z| z.trim().parse::<i32>().ok())
            .unwrap_or(0);
        ferrite_sqlite::set_clock(unix_ms, zone.clamp(-24 * 60, 24 * 60) * 60);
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

    /// Database `h`'s image written to its file if a commit moved it:
    /// SQLite's IOERR when it couldn't be.
    fn sql_save(&mut self, h: u32) -> u32 {
        let (files, app) = (self.files, self.app_id());
        let Some(d) = self.sql.dbs.get_mut(&h) else { return 0 };
        if !d.db.autocommit() {
            return 0;
        }
        let counter = d.db.change_counter();
        if counter.is_none() || counter == d.saved {
            return 0;
        }
        if let (Some(name), Some(f), Some(app)) = (&d.file, files, app) {
            let ok = d.db.with_image(|i| i.is_some_and(|i| f.write(&app, name, i)));
            if !ok {
                d.error = "the database's file couldn't be written".into();
                return ferrite_sqlite::IOERR as u32;
            }
        }
        d.saved = counter;
        0
    }

    /// A failure's code, its message kept for `ErrorOf`.
    fn sql_failed(slot: &mut String, e: ferrite_sqlite::Error) -> u32 {
        *slot = e.message;
        e.code as u32
    }

    pub(crate) fn sql(&mut self, op: Op, a: &[u32]) -> Result<u32, Fault> {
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
                let image = match (&file, self.files, self.app_id()) {
                    (Some(name), Some(f), Some(app)) => f.read(&app, name).unwrap_or_default(),
                    _ => alloc::vec::Vec::new(),
                };
                self.sql_clock();
                let opened = if image.len() > LIMIT {
                    Err(ferrite_sqlite::Error::new(ferrite_sqlite::TOOBIG, "the database's file is too big"))
                } else {
                    Database::open(&image, LIMIT).and_then(|db| {
                        // a file that isn't a database fails here, not later
                        db.exec("SELECT count(*) FROM sqlite_schema").map(|_| db)
                    })
                };
                match opened {
                    Ok(db) => {
                        let saved = db.change_counter();
                        self.sql.dbs.insert(
                            a[0],
                            Db {
                                db,
                                file,
                                saved,
                                error: String::new(),
                            },
                        );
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
                let sql = self.text(a[1])?;
                self.sql_clock();
                let d = self.sql_db(a[0])?;
                let r = match d.db.exec(&sql) {
                    Ok(()) => 0,
                    Err(e) => Self::sql_failed(&mut d.error, e),
                };
                let saved = self.sql_save(a[0]);
                if r != 0 { r } else { saved }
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
                self.sql_clock();
                let st = self.sql_stmt(a[0])?;
                let db = st.db;
                let r = match st.stmt.step() {
                    Ok(Step::Row) => ferrite_sqlite::ROW as u32,
                    Ok(Step::Done) => ferrite_sqlite::DONE as u32,
                    Err(e) => Self::sql_failed(&mut st.error, e),
                };
                let saved = self.sql_save(db);
                if saved != 0 {
                    let e = self.sql_db(db)?.error.clone();
                    self.sql_stmt(a[0])?.error = e;
                    return Ok(saved);
                }
                r
            }
            Op::SqlReset | Op::SqlFinalize => {
                let st = self.sql_stmt(a[0])?;
                let db = st.db;
                if matches!(op, Op::SqlReset) {
                    st.stmt.reset();
                } else {
                    self.sql.stmts.remove(&a[0]);
                }
                self.sql_save(db);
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

    fn wall_us_for_sql(&self) -> i64 {
        self.now as i64 + self.system.map_or(0, |s| s.wall_offset_us())
    }
}
