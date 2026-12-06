# SQLite

The amalgamation of SQLite 3.54.1 (`sqlite3.c`, `sqlite3.h`), from
<https://www.sqlite.org/2026/sqlite-amalgamation-3540100.zip>
(SHA3-256 `92281c86e2957f9b9305890f9ac04204caa7b677cc868dc326d942689df28e30`),
unchanged. SQLite is in the public domain.

Built by `crates/sqlite/build.rs` (its options there); used by
`crates/vm` for `Ferrite.SqliteDatabase` (`lib/Sqlite.fr`).

To update: replace both files from a newer amalgamation, the version and
hash here and in `crates/sqlite`'s docs, then `cargo test -p
ferrite-sqlite` and the lang test `sqlite_databases`.
