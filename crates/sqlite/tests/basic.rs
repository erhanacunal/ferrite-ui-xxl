//! The wrapper on the host: a database made in a store's files, opened
//! again; one larger than memory would like, read a page at a time; a
//! power cut at every write of a transaction (the journal rolls it back);
//! two connections' locks; the size limit; the clock and the zone; FTS5
//! and the math functions.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use ferrite_sqlite::{Database, Statement, Step, Store};

/// Files in memory; after `writes_left` writes reach 0, every write fails
/// and `cut` keeps the files as they were then (a power cut).
#[derive(Default)]
struct Mem {
    files: Mutex<BTreeMap<String, Vec<u8>>>,
    writes_left: Mutex<Option<usize>>,
    cut: Mutex<Option<BTreeMap<String, Vec<u8>>>>,
    reads: Mutex<usize>,
}

impl Mem {
    fn with(files: BTreeMap<String, Vec<u8>>) -> Arc<Mem> {
        Arc::new(Mem {
            files: Mutex::new(files),
            ..Default::default()
        })
    }
    /// Whether a change may happen (else the power is cut now).
    fn may_change(&self) -> bool {
        let mut left = self.writes_left.lock().unwrap();
        match *left {
            Some(0) => {
                let mut cut = self.cut.lock().unwrap();
                if cut.is_none() {
                    *cut = Some(self.files.lock().unwrap().clone());
                }
                false
            }
            Some(n) => {
                *left = Some(n - 1);
                true
            }
            None => true,
        }
    }
}

impl Store for Mem {
    fn id(&self) -> &str {
        "test"
    }
    fn allows(&self, name: &str) -> bool {
        !name.is_empty() && !name.contains('/')
    }
    fn read(&self, name: &str, offset: u64, len: usize) -> Option<Vec<u8>> {
        *self.reads.lock().unwrap() += 1;
        let f = self.files.lock().unwrap();
        let Some(d) = f.get(name) else { return Some(Vec::new()) };
        let start = (offset as usize).min(d.len());
        Some(d[start..(start + len).min(d.len())].to_vec())
    }
    fn write(&self, name: &str, offset: u64, data: &[u8]) -> bool {
        if !self.may_change() {
            return false;
        }
        let mut f = self.files.lock().unwrap();
        let d = f.entry(name.into()).or_default();
        let end = offset as usize + data.len();
        if d.len() < end {
            d.resize(end, 0);
        }
        d[offset as usize..end].copy_from_slice(data);
        true
    }
    fn truncate(&self, name: &str, len: u64) -> bool {
        if !self.may_change() {
            return false;
        }
        self.files.lock().unwrap().entry(name.into()).or_default().resize(len as usize, 0);
        true
    }
    fn sync(&self, _name: &str) -> bool {
        true
    }
    fn size(&self, name: &str) -> Option<u64> {
        self.files.lock().unwrap().get(name).map(|d| d.len() as u64)
    }
    fn delete(&self, name: &str) -> bool {
        self.may_change() && self.files.lock().unwrap().remove(name).is_some()
    }
}

const LIMIT: u64 = 1 << 30;

fn rows(db: &Database, sql: &str) -> Vec<String> {
    let (mut s, _) = db.prepare(sql).unwrap().unwrap();
    let mut out = Vec::new();
    while s.step().unwrap() == Step::Row {
        let cols: Vec<String> = (0..s.column_count())
            .map(|i| s.column_text(i).unwrap_or_else(|| "NULL".into()))
            .collect();
        out.push(cols.join("|"));
    }
    out
}

#[test]
fn a_database_written_and_opened_again() {
    let store = Arc::new(Mem::default());
    let db = Database::open("t.db", store.clone(), LIMIT).unwrap();
    db.exec("CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, x REAL, b BLOB)").unwrap();
    let file = || store.files.lock().unwrap().get("t.db").cloned().unwrap();
    assert!(file().starts_with(b"SQLite format 3\0"));
    let (mut s, used) = db.prepare("INSERT INTO t(name, x, b) VALUES (?, ?, ?); SELECT 1").unwrap().unwrap();
    assert_eq!(used, "INSERT INTO t(name, x, b) VALUES (?, ?, ?);".len());
    assert_eq!(s.parameter_count(), 3);
    s.bind_text(1, "çay").unwrap();
    s.bind_double(2, 1.5).unwrap();
    s.bind_blob(3, &[1, 2, 3]).unwrap();
    assert_eq!(s.step().unwrap(), Step::Done);
    assert_eq!(db.last_insert_rowid(), 1);
    assert_eq!(db.changes(), 1);
    // a transaction: written at its commit, the journal emptied after
    db.exec("BEGIN").unwrap();
    db.exec("INSERT INTO t(name) VALUES ('a'); INSERT INTO t(name) VALUES ('b')").unwrap();
    assert!(!db.autocommit());
    db.exec("COMMIT").unwrap();
    assert!(db.autocommit());
    assert_eq!(store.size("t.db-journal"), Some(0));
    drop(s);
    drop(db);

    let db = Database::open("t.db", store.clone(), LIMIT).unwrap();
    assert_eq!(rows(&db, "SELECT id, name, x, hex(b) FROM t"), ["1|çay|1.5|010203", "2|a|NULL|", "3|b|NULL|"]);
    let e = db.exec("INSERT INTO t(id) VALUES (1)").unwrap_err();
    assert_eq!(e.code, 1555, "{e:?}");
    assert!(e.message.contains("UNIQUE"), "{e:?}");
    assert!(db.prepare("").unwrap().is_none());
    assert!(db.prepare("  -- nothing
").unwrap().is_none());
    let e = db.prepare("SELEC 1").err().unwrap();
    assert!(e.message.contains("syntax error"), "{e:?}");

    // a file that isn't a database; a name the store doesn't take
    store.files.lock().unwrap().insert("bad.db".into(), vec![b'x'; 600]);
    let e = Database::open("bad.db", store.clone(), LIMIT).and_then(|d| d.exec("SELECT * FROM sqlite_master")).unwrap_err();
    assert_eq!(e.code, 26, "{e:?}");
    assert_eq!(Database::open("a/b.db", store.clone(), LIMIT).err().unwrap().code, ferrite_sqlite::CANTOPEN);
    // ATTACH: another of the store's files; a name it doesn't take can't be
    db.exec("ATTACH 'other.db' AS o; CREATE TABLE o.u(v); INSERT INTO o.u VALUES (7)").unwrap();
    assert_eq!(rows(&db, "SELECT v FROM o.u"), ["7"]);
    assert!(store.size("other.db").unwrap() > 0);
    assert!(db.exec("ATTACH 'x/y.db' AS p").is_err());
}

#[test]
fn larger_than_a_file_read_whole() {
    let store = Arc::new(Mem::default());
    let db = Database::open("big.db", store.clone(), LIMIT).unwrap();
    db.exec("CREATE TABLE b(id INTEGER PRIMARY KEY, data BLOB)").unwrap();
    db.exec("BEGIN").unwrap();
    for _ in 0..40 {
        db.exec("INSERT INTO b(data) VALUES (randomblob(100000))").unwrap();
    }
    db.exec("COMMIT").unwrap();
    let size = store.size("big.db").unwrap();
    assert!(size > 3 << 20, "{size}");
    drop(db);
    // opened again: only what a query needs is read
    *store.reads.lock().unwrap() = 0;
    let db = Database::open("big.db", store.clone(), LIMIT).unwrap();
    assert_eq!(rows(&db, "SELECT count(*), length(data) FROM b WHERE id = 17"), ["1|100000"]);
    let reads = *store.reads.lock().unwrap();
    assert!(reads < 100, "{reads} reads");
    assert_eq!(rows(&db, "SELECT count(*), sum(length(data)) FROM b"), ["40|4000000"]);
    assert_eq!(rows(&db, "PRAGMA integrity_check"), ["ok"]);
}

#[test]
fn a_power_cut_at_any_write_leaves_a_commit() {
    let before = {
        let store = Arc::new(Mem::default());
        let db = Database::open("p.db", store.clone(), LIMIT).unwrap();
        db.exec("CREATE TABLE t(k INTEGER PRIMARY KEY, v TEXT)").unwrap();
        db.exec("BEGIN").unwrap();
        for i in 0..300 {
            db.exec(&format!("INSERT INTO t VALUES ({i}, '{}')", "x".repeat(200))).unwrap();
        }
        db.exec("COMMIT").unwrap();
        drop(db);
        store.files.lock().unwrap().clone()
    };
    let change = "BEGIN; UPDATE t SET v = 'y' || k; DELETE FROM t WHERE k % 3 = 0; \
                  INSERT INTO t SELECT k + 1000, v FROM t; COMMIT";
    let mut cuts = 0;
    for n in 0.. {
        let store = Mem::with(before.clone());
        *store.writes_left.lock().unwrap() = Some(n);
        let db = Database::open("p.db", store.clone(), LIMIT).unwrap();
        let done = db.exec(change).is_ok();
        drop(db);
        let Some(files) = store.cut.lock().unwrap().take() else {
            assert!(done);
            break;
        };
        cuts += 1;
        // the power back: the journal (if hot) rolls back the half-done one
        let store = Mem::with(files);
        let db = Database::open("p.db", store.clone(), LIMIT).unwrap();
        assert_eq!(rows(&db, "PRAGMA integrity_check"), ["ok"], "cut at write {n}");
        let state = rows(&db, "SELECT count(*), sum(k), min(v) FROM t");
        let old = ["300|44850|".to_string() + &"x".repeat(200)];
        let new = ["400|".to_string() + &260000.to_string() + "|y1"];
        assert!(state == old || state == new, "cut at write {n}: {state:?}");
    }
    assert!(cuts > 10, "{cuts}");
}

#[test]
fn two_connections_lock_each_other() {
    let store = Arc::new(Mem::default());
    let a = Database::open("l.db", store.clone(), LIMIT).unwrap();
    let b = Database::open("l.db", store.clone(), LIMIT).unwrap();
    a.exec("CREATE TABLE t(x); INSERT INTO t VALUES (1)").unwrap();
    assert_eq!(rows(&b, "SELECT x FROM t"), ["1"]);
    // a writer: b reads what was committed, can't write
    a.exec("BEGIN; INSERT INTO t VALUES (2)").unwrap();
    assert_eq!(rows(&b, "SELECT count(*) FROM t"), ["1"]);
    assert_eq!(b.exec("INSERT INTO t VALUES (3)").unwrap_err().code & 0xff, ferrite_sqlite::BUSY);
    // a reader keeps a's commit waiting
    let (mut r, _): (Statement, usize) = b.prepare("SELECT x FROM t").unwrap().unwrap();
    assert_eq!(r.step().unwrap(), Step::Row);
    assert_eq!(a.exec("COMMIT").unwrap_err().code & 0xff, ferrite_sqlite::BUSY);
    r.reset();
    a.exec("COMMIT").unwrap();
    assert_eq!(rows(&b, "SELECT count(*) FROM t"), ["2"]);
    b.exec("INSERT INTO t VALUES (3)").unwrap();
    assert_eq!(rows(&a, "SELECT sum(x) FROM t"), ["6"]);
}

#[test]
fn a_size_limit_the_clock_fts5_and_math() {
    let db = Database::open("s.db", Arc::new(Mem::default()), 64 * 1024).unwrap();
    db.exec("CREATE TABLE big(b BLOB)").unwrap();
    let e = db.exec("INSERT INTO big VALUES (zeroblob(100000))").unwrap_err();
    assert_eq!(e.code & 0xff, ferrite_sqlite::FULL, "{e:?}");

    let db = Database::memory().unwrap();
    // 2026-12-06 13:00:00 UTC, three hours east
    ferrite_sqlite::set_clock(1_796_562_000_000, 3 * 3600);
    assert_eq!(
        rows(&db, "SELECT datetime('now'), datetime('now', 'localtime'), strftime('%w %j', 'now', 'localtime')"),
        ["2026-12-06 13:00:00|2026-12-06 16:00:00|0 340"]
    );
    assert_eq!(rows(&db, "SELECT round(sqrt(2), 4), pow(2, 10), floor(-1.5)"), ["1.4142|1024.0|-2.0"]);
    db.exec("CREATE VIRTUAL TABLE docs USING fts5(body); INSERT INTO docs VALUES ('the quick brown fox'), ('a lazy dog')")
        .unwrap();
    assert_eq!(rows(&db, "SELECT body FROM docs WHERE docs MATCH 'lazy'"), ["a lazy dog"]);
    assert_eq!(rows(&db, "SELECT json_extract('{\"a\":[1,2]}', '$.a[1]')"), ["2"]);
    // a memory database opens no file
    assert!(db.exec("ATTACH 'f.db' AS f").is_err());
}
