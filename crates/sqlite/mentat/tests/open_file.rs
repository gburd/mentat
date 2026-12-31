// Copyright 2026 Greg Burd
//
// Licensed under the Apache License, Version 2.0 (the "License"); you may not use
// this file except in compliance with the License. You may obtain a copy of the
// License at http://www.apache.org/licenses/LICENSE-2.0
// Unless required by applicable law or agreed to in writing, software distributed
// under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR
// CONDITIONS OF ANY KIND, either express or implied. See the License for the
// specific language governing permissions and limitations under the License.

//! What `Store::open` does with the file it is given: create a store in an empty one, open a
//! store, and refuse anything else without changing it. The upgrades of older stores are tested in
//! scale_regressions.rs and auto_index.rs.

use std::path::{Path, PathBuf};

use mentat::{Queryable, Store};

fn error(path: &Path) -> String {
    let path = path.to_str().unwrap();
    match Store::open(path) {
        Ok(_) => panic!("{path} opened"),
        Err(e) => e.to_string(),
    }
}

/// Refused with a message containing `why`, and not modified.
fn refused(path: &Path, why: &str) {
    let before = std::fs::read(path).unwrap();
    let e = error(path);
    assert!(e.contains(why), "{path:?}: {e}");
    assert!(std::fs::read(path).unwrap() == before, "{path:?} changed");
}

fn sqlite_file(dir: &Path, name: &str, sql: &str) -> PathBuf {
    let path = dir.join(name);
    let c = rusqlite::Connection::open(&path).unwrap();
    c.execute_batch(sql).unwrap();
    path
}

#[test]
fn another_applications_database_is_refused_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let notes = "CREATE TABLE notes (t TEXT); INSERT INTO notes VALUES ('x');";
    refused(
        &sqlite_file(dir.path(), "other.db", notes),
        "another application's database (it has a table \"notes\")",
    );
    // Applications number their schemas with user_version too.
    for v in [1, 3, 40] {
        let sql = format!("{notes} PRAGMA user_version = {v};");
        refused(
            &sqlite_file(dir.path(), &format!("other{v}.db"), &sql),
            "another application's database",
        );
    }
    // Tables with the names of mentat's.  The upgrade of an old store began before it failed.
    for v in [0, 1, 2, 3] {
        let sql = format!(
            "CREATE TABLE datoms (x); CREATE TABLE timelined_transactions (x);
             PRAGMA user_version = {v};"
        );
        refused(
            &sqlite_file(dir.path(), &format!("names{v}.db"), &sql),
            "another application's database",
        );
    }
    // Without any table.
    for (name, sql, why) in [
        (
            "view",
            "CREATE VIEW v AS SELECT 1 AS x;",
            "(it has a view \"v\")",
        ),
        ("id", "PRAGMA application_id = 77;", "(application_id 77)"),
    ] {
        refused(&sqlite_file(dir.path(), name, sql), why);
    }
    let text = dir.path().join("text.db");
    std::fs::write(&text, "x".repeat(5000)).unwrap();
    refused(&text, "not a database");
}

/// #272: the fixtures `v1empty.db` and `v1toodle_empty.db` are stores of Mozilla Mentat 0.10 or
/// older, before the layout that `upgrade` handles.
#[test]
fn stores_this_version_cannot_read_are_refused_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures");
    for name in ["v1empty.db", "v1toodle_empty.db"] {
        let path = dir.path().join(name);
        std::fs::copy(fixtures.join(name), &path).expect("copy fixture");
        refused(&path, "Mozilla Mentat 0.10 or older");
    }
    let newer = dir.path().join("newer.db");
    drop(Store::open(newer.to_str().unwrap()).unwrap());
    let c = rusqlite::Connection::open(&newer).unwrap();
    c.execute_batch("PRAGMA user_version = 1000").unwrap();
    drop(c);
    refused(&newer, "newer mentat (store version 1000");
    let c = rusqlite::Connection::open(&newer).unwrap();
    c.execute_batch("PRAGMA user_version = -1").unwrap();
    drop(c);
    refused(&newer, "user_version -1, which no mentat store has");
}

/// An SQL dump leaves the store version out; the error says how to put it back.
#[test]
fn a_store_restored_from_a_dump_needs_its_version() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("restored.db");
    drop(Store::open(path.to_str().unwrap()).unwrap());
    let c = rusqlite::Connection::open(&path).unwrap();
    let version: i64 = c
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    c.pragma_update(None, "user_version", 0).unwrap();
    drop(c);
    refused(&path, "restored from an SQL dump");
    let c = rusqlite::Connection::open(&path).unwrap();
    c.pragma_update(None, "user_version", version).unwrap();
    drop(c);
    Store::open(path.to_str().unwrap()).unwrap();
}

#[test]
fn an_empty_file_becomes_a_store() {
    let dir = tempfile::tempdir().unwrap();
    let zero = dir.path().join("zero.db");
    std::fs::write(&zero, "").unwrap();
    // A database whose tables were all dropped.
    let dropped = sqlite_file(
        dir.path(),
        "dropped.db",
        "CREATE TABLE t (x); DROP TABLE t;",
    );
    for path in [zero, dropped, dir.path().join("new.db")] {
        let path = path.to_str().unwrap();
        let mut s = Store::open(path).expect(path);
        s.transact("[{:db/ident :a/b}]").expect(path);
        drop(s);
        let s = Store::open(path).expect(path);
        let found = s
            .q_once("[:find [?e ...] :where [?e :db/ident :a/b]]", None)
            .unwrap();
        assert_eq!(found.into_coll().unwrap().len(), 1, "{path}");
    }
}

/// Every opener of a new file gets the one store made there; most of them used to fail with
/// "table datoms already exists" or "database is locked".
#[test]
fn a_new_store_opened_by_several_at_once() {
    let dir = tempfile::tempdir().unwrap();
    for round in 0..10 {
        let path = dir.path().join(format!("{round}.db"));
        let path = path.to_str().unwrap();
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for i in 0..8 {
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    let mut s = Store::open(path).expect("opened");
                    s.transact(&format!("[{{:db/ident :a/b{i}}}]"))
                        .expect("transact");
                });
            }
        });
        let s = Store::open(path).unwrap();
        let schema = s.current_schema().unwrap();
        let mine = schema
            .ident_map
            .keys()
            .filter(|k| k.namespace() == Some("a"));
        assert_eq!(mine.count(), 8);
    }
}

#[cfg(unix)]
#[test]
fn read_only_files_and_directories_say_so() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &Path, m| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ro.db");
    drop(Store::open(path.to_str().unwrap()).unwrap());
    if std::fs::OpenOptions::new().write(true).open("/").is_ok() {
        return;
    }

    mode(&path, 0o444).unwrap();
    let mut s = Store::open(path.to_str().unwrap()).expect("a read-only file can be read");
    let e = s.transact("[{:db/ident :a/b}]").unwrap_err().to_string();
    assert!(e.contains("readonly database"), "{e}");
    drop(s);

    // Its own store: reading the one above left the files WAL mode needs beside it.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("x.db");
    drop(Store::open(path.to_str().unwrap()).unwrap());
    mode(dir.path(), 0o555).unwrap();
    let e = error(&path);
    mode(dir.path(), 0o755).unwrap();
    assert!(e.contains("make its directory writable"), "{e}");
}
