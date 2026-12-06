//! The wrapper on the host: a database made, written, its image opened
//! again; the change counter a commit moves; the size limit; the clock
//! and the zone; FTS5 and the math functions.

use ferrite_sqlite::{Database, Step};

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
    let db = Database::open(&[], 1 << 20).unwrap();
    assert_eq!(db.change_counter(), None);
    db.exec("CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT, x REAL, b BLOB)").unwrap();
    let c1 = db.change_counter().unwrap();
    let (mut s, used) = db.prepare("INSERT INTO t(name, x, b) VALUES (?, ?, ?); SELECT 1").unwrap().unwrap();
    assert_eq!(used, "INSERT INTO t(name, x, b) VALUES (?, ?, ?);".len());
    assert_eq!(s.parameter_count(), 3);
    s.bind_text(1, "çay").unwrap();
    s.bind_double(2, 1.5).unwrap();
    s.bind_blob(3, &[1, 2, 3]).unwrap();
    assert_eq!(s.step().unwrap(), Step::Done);
    assert_eq!(db.last_insert_rowid(), 1);
    assert_eq!(db.changes(), 1);
    let c2 = db.change_counter().unwrap();
    assert_ne!(c1, c2);
    // a transaction moves it once, at its commit
    db.exec("BEGIN").unwrap();
    db.exec("INSERT INTO t(name) VALUES ('a'); INSERT INTO t(name) VALUES ('b')").unwrap();
    assert!(!db.autocommit());
    db.exec("COMMIT").unwrap();
    assert!(db.autocommit());
    let image = db.with_image(|i| i.unwrap().to_vec());
    drop(s);
    drop(db);

    let db = Database::open(&image, 1 << 20).unwrap();
    assert_eq!(rows(&db, "SELECT id, name, x, hex(b) FROM t"), ["1|çay|1.5|010203", "2|a|NULL|", "3|b|NULL|"]);
    let e = db.exec("INSERT INTO t(id) VALUES (1)").unwrap_err();
    assert_eq!(e.code, 1555, "{e:?}");
    assert!(e.message.contains("UNIQUE"), "{e:?}");
    assert!(db.prepare("").unwrap().is_none());
    assert!(db.prepare("  -- nothing
").unwrap().is_none());
    let e = db.prepare("SELEC 1").err().unwrap();
    assert!(e.message.contains("syntax error"), "{e:?}");
    assert!(Database::open(b"not a database, not at all, ................................................................................", 1 << 20)
        .and_then(|d| d.exec("SELECT * FROM sqlite_master"))
        .is_err());
}

#[test]
fn a_size_limit_the_clock_fts5_and_math() {
    let db = Database::open(&[], 64 * 1024).unwrap();
    db.exec("CREATE TABLE big(b BLOB)").unwrap();
    let e = db.exec("INSERT INTO big VALUES (zeroblob(100000))").unwrap_err();
    assert_eq!(e.code & 0xff, ferrite_sqlite::FULL, "{e:?}");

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
}
