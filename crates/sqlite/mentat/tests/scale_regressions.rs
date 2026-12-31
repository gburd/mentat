// Copyright 2026 the Mentat authors
//
// Licensed under the Apache License, Version 2.0 (the "License"); you may not use
// this file except in compliance with the License. You may obtain a copy of the
// License at http://www.apache.org/licenses/LICENSE-2.0
// Unless required by applicable law or agreed to in writing, software distributed
// under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR
// CONDITIONS OF ANY KIND, either express or implied. See the License for the
// specific language governing permissions and limitations under the License.

//! Regressions for the engine bugs the scale benchmark found
//! (benchmarks/results/scale-2026-09-27T010840Z/findings.md).

use std::time::Duration;

use mentat::{
    IntoResult, QueryExplanation, QueryInputs, Queryable, Store, TemporalBound, TypedValue,
    Variable,
};

fn schema(store: &mut Store) {
    store
        .transact(
            r#"[
        {:db/ident :s/name :db/valueType :db.type/string :db/cardinality :db.cardinality/one}
        {:db/ident :s/n    :db/valueType :db.type/long   :db/cardinality :db.cardinality/one}
        {:db/ident :s/tag  :db/valueType :db.type/string :db/cardinality :db.cardinality/many}
    ]"#,
        )
        .expect("schema");
}

fn count(store: &Store, q: &str) -> i64 {
    store
        .q_once(q, None)
        .into_scalar_result()
        .expect("q")
        .and_then(|b| b.into_long())
        .expect("a count")
}

/// Bug 1: `insert_non_fts_searches` chunks by `max_vars / 6` but asserted
/// `6 * n < max_vars`, so the first full chunk (5461 datoms at the default
/// 32766 variables) panicked. One tx of 20,000 datoms must succeed.
#[test]
fn test_huge_transaction() {
    let mut store = Store::open("").expect("open");
    schema(&mut store);
    // 10,000 entities x 2 cardinality-one attributes = 20,000 datoms (Inexact search path).
    let mut tx = String::from("[");
    for i in 0..10_000 {
        tx.push_str(&format!(r#"{{:s/name "n{i}" :s/n {i}}}"#));
    }
    tx.push(']');
    store.transact(&tx).expect("20k-datom tx");
    assert_eq!(
        count(&store, "[:find (count ?e) . :where [?e :s/n _]]"),
        10_000
    );
    assert_eq!(
        count(&store, "[:find (count ?e) . :where [?e :s/name _]]"),
        10_000
    );

    // And the cardinality-many (Exact search) path: 6,000 values on one entity.
    let mut tx = String::from(r#"[{:db/id "x" :s/tag ["#);
    for i in 0..6_000 {
        tx.push_str(&format!(r#""t{i}" "#));
    }
    tx.push_str("]}]");
    store.transact(&tx).expect("6k-value card-many tx");
    assert_eq!(
        count(&store, "[:find (count ?t) . :where [_ :s/tag ?t]]"),
        6_000
    );
}

/// Bug 1, the lookup-ref path (`resolve_avs`, 4 bindings per row): more than
/// max_vars/4 lookup refs in one tx.
#[test]
fn test_many_lookup_refs_in_one_tx() {
    let mut store = Store::open("").expect("open");
    store
        .transact(
            r#"[{:db/ident :u/email :db/valueType :db.type/string :db/cardinality :db.cardinality/one
                 :db/unique :db.unique/identity :db/index true}
                {:db/ident :u/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one}]"#,
        )
        .expect("schema");
    let n = 9_000;
    let mut tx = String::from("[");
    for i in 0..n {
        tx.push_str(&format!(r#"{{:u/email "e{i}"}}"#));
    }
    tx.push(']');
    store.transact(&tx).expect("users");
    let mut tx = String::from("[");
    for i in 0..n {
        tx.push_str(&format!(
            r#"[:db/add (lookup-ref :u/email "e{i}") :u/n {i}]"#
        ));
    }
    tx.push(']');
    store.transact(&tx).expect("9k lookup refs");
    assert_eq!(count(&store, "[:find (count ?e) . :where [?e :u/n _]]"), n);
}

/// Checking the unique values of a transaction took time in the square of their number: 32,000 of
/// them 20 s.  Compared with the same transaction on an attribute that isn't unique.
#[test]
fn test_many_unique_values_in_one_tx() {
    let mut store = Store::open("").expect("open");
    store
        .transact(
            r#"[{:db/ident :u/id :db/valueType :db.type/long :db/cardinality :db.cardinality/one
                 :db/unique :db.unique/value :db/index true}
                {:db/ident :u/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one
                 :db/index true}]"#,
        )
        .expect("schema");
    let mut time = |attribute: &str| {
        let tx: String = (0..15_000)
            .map(|i| format!("{{{attribute} {i}}}"))
            .collect();
        let start = std::time::Instant::now();
        store.transact(&format!("[{tx}]")).expect(attribute);
        start.elapsed()
    };
    let (plain, unique) = (time(":u/n"), time(":u/id"));
    assert!(unique < 8 * plain, "{plain:?}, unique: {unique:?}");
}

/// The value that a tempid upserts by is in the store: writing it again made an upsert as slow as
/// a new entity.
#[test]
fn test_upserts_do_not_write_what_they_upsert_by() {
    let mut store = Store::open("").expect("open");
    store
        .transact(
            "[{:db/ident :u/id :db/valueType :db.type/long :db/cardinality :db.cardinality/one
               :db/unique :db.unique/identity :db/index true}
              {:db/ident :u/key :db/valueType :db.type/string :db/cardinality :db.cardinality/one
               :db/unique :db.unique/identity :db/index true}
              {:db/ident :u/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one}]",
        )
        .expect("schema");
    store.transact("[{:u/id 1 :u/n 1}]").expect("new");
    let report = store
        .transact("[{:u/id 1 :u/key \"a\" :u/n 2} {:u/id 2 :u/n 3}]")
        .expect("one upsert");
    assert_eq!(
        (report.datoms_asserted, report.datoms_retracted),
        (Some(4), Some(1))
    );
    // What the transaction looked for in the datoms, to write what isn't there.
    let mut searched = store
        .sqlite_ref()
        .prepare("SELECT i.v FROM idents AS i, temp.search_results WHERE i.e = a0 ORDER BY i.v")
        .expect("search results");
    let searched: Vec<String> = searched
        .query_map([], |row| row.get(0))
        .and_then(|rows| rows.collect())
        .expect("search results");
    assert_eq!(
        searched,
        [":db/txInstant", ":u/id", ":u/key", ":u/n", ":u/n"]
    );
}

/// A list linked by identity refs resolves one link per step.  Each step looked at all links: a
/// list of 3,000 took 10 times as long as in 1.22.0, and two equal ones of 1,000 a minute.
#[test]
fn test_lists_linked_by_identity_refs() {
    let list = |name: &str, n: usize| -> String {
        let links = (0..n).map(|i| {
            format!(
                "{{:db/id \"{name}{i}\" :l/n {i} :l/next \"{name}{}\"}}",
                i + 1
            )
        });
        links
            .chain([format!("{{:db/id \"{name}{n}\" :l/id 7}}")])
            .collect()
    };
    for (what, tx) in [
        ("a list", format!("[{}]", list("a", 1_500))),
        (
            "two equal lists",
            format!("[{}{}]", list("a", 250), list("b", 250)),
        ),
    ] {
        let mut store = Store::open("").expect("open");
        store
            .transact(
                "[{:db/ident :l/next :db/valueType :db.type/ref :db/cardinality :db.cardinality/one
                   :db/unique :db.unique/identity :db/index true}
                  {:db/ident :l/id :db/valueType :db.type/long :db/cardinality :db.cardinality/one
                   :db/unique :db.unique/identity :db/index true}
                  {:db/ident :l/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one}]",
            )
            .expect("schema");
        // The first time nothing is known, so there are no steps.
        let mut time = || {
            let start = std::time::Instant::now();
            let report = store.transact(&tx).expect(what);
            (start.elapsed(), report.tempids)
        };
        let ((new, tempids), (known, same_tempids)) = (time(), time());
        assert_eq!(tempids, same_tempids, "{what}");
        assert!(known < 5 * new, "{what}: {new:?}, all known: {known:?}");
    }
}

/// Bug 2: an interrupted query used to panic in the projector
/// (`rows.next().unwrap()`) and poison the Store's metadata mutex, so every
/// later call failed. It must return an error and leave the Store usable.
#[test]
fn test_interrupted_query_leaves_store_usable() {
    let mut store = Store::open("").expect("open");
    schema(&mut store);
    let mut tx = String::from("[");
    for i in 0..2_000 {
        tx.push_str(&format!(r#"{{:s/n {i}}}"#));
    }
    tx.push(']');
    store.transact(&tx).expect("data");

    // A 2000^3 cross join: runs for minutes unless interrupted.
    let slow = "[:find ?a ?b ?c :where [?a :s/n _] [?b :s/n _] [?c :s/n _]]";
    let h = store.sqlite_ref().get_interrupt_handle();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        h.interrupt();
    });
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| store.q_once(slow, None)));
    t.join().unwrap();
    let r = r.expect("an interrupted query must not panic");
    let e = r.expect_err("an interrupted query must fail");
    assert!(e.to_string().contains("interrupt"), "error: {e}");

    // The same Store keeps working: queries, pull and transact.
    assert_eq!(
        count(&store, "[:find (count ?e) . :where [?e :s/n _]]"),
        2_000
    );
    store
        .transact(r#"[{:s/n 5000}]"#)
        .expect("tx after interrupt");
    assert_eq!(
        count(&store, "[:find (count ?e) . :where [?e :s/n _]]"),
        2_001
    );
}

fn plan(store: &Store, q: &str, inputs: Option<QueryInputs>, t: Option<TemporalBound>) -> String {
    match store.q_explain_temporal(q, inputs, t).expect("explain") {
        QueryExplanation::ExecutionPlan { steps, .. } => steps
            .iter()
            .map(|s| s.detail.clone())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => panic!("expected a plan"),
    }
}

/// Bug 3: as-of's correlated NOT EXISTS (and since's `tx > T`) had only a
/// `(timeline)` index on timelined_transactions, so every as-of was a scan of
/// all history per outer row. Both must use the covering history index.
#[test]
fn test_as_of_and_since_use_history_index() {
    let mut store = Store::open("").expect("open");
    schema(&mut store);
    let e = *store
        .transact(r#"[{:db/id "e" :s/name "a" :s/n 1}]"#)
        .expect("tx")
        .tempids
        .get("e")
        .unwrap();
    let t = store.last_tx_id();
    store
        .transact(&format!(r#"[[:db/add {e} :s/name "b"]]"#))
        .expect("update");

    let q = "[:find ?v :in ?e :where [?e :s/name ?v]]";
    let inputs = || {
        QueryInputs::with_value_sequence(vec![(
            Variable::from_valid_name("?e"),
            TypedValue::Ref(e),
        )])
    };
    for (q, i) in [
        (q, Some(inputs())),
        ("[:find ?e ?v :where [?e :s/name ?v]]", None),
    ] {
        let as_of = plan(&store, q, i, Some(TemporalBound::AsOf(t)));
        // The outer pattern and the NOT EXISTS probe both search the index.
        assert_eq!(
            as_of
                .matches("USING COVERING INDEX idx_transactions_aevt")
                .count(),
            2,
            "as_of plan should use the history index twice:\n{as_of}"
        );
        assert!(
            !as_of.contains("SCAN "),
            "as_of must not scan history:\n{as_of}"
        );
        assert!(
            !as_of.contains("timeline=?"),
            "as_of must not use the timeline index:\n{as_of}"
        );
    }
    let since = plan(
        &store,
        "[:find ?e :where [?e :s/name _]]",
        None,
        Some(TemporalBound::Since(t)),
    );
    assert!(
        since.contains("USING COVERING INDEX idx_transactions_aevt (a=?"),
        "since plan should use the history index:\n{since}"
    );
    // Results stay right.
    let v = store
        .q_once_as_of(q, inputs(), t)
        .into_rel_result()
        .expect("as_of");
    assert_eq!(v.row_count(), 1);
    assert_eq!(
        v.rows().next().unwrap()[0]
            .clone()
            .into_string()
            .unwrap()
            .as_str(),
        "a"
    );
}

/// A store path inside a fresh temp dir; the dir (with -wal/-shm) is removed
/// when the returned guard drops, even if the test panics.
fn temp_store(name: &str) -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().expect("tempdir");
    let p = dir.path().join(format!("{name}.db"));
    let p = p.to_str().unwrap().to_string();
    (dir, p)
}

fn raw(path: &str, sql: &str) {
    rusqlite::Connection::open(path)
        .expect("raw open")
        .execute_batch(sql)
        .expect(sql);
}

/// Bug 5: `Store::open` derived the partition map by GROUP BY over the whole
/// log (the `parts` view), O(history). The marks now live in `known_parts`.
#[test]
fn test_open_does_not_scan_log() {
    let (_dir, path) = temp_store("open");
    let (next_e, last_tx) = {
        let mut store = Store::open(&path).expect("create");
        schema(&mut store);
        store.transact(r#"[{:s/n 1} {:s/n 2}]"#).expect("tx");
        let e = store.transact(r#"[{:db/id "x" :s/n 3}]"#).expect("tx");
        (*e.tempids.get("x").unwrap() + 1, store.last_tx_id())
    };
    // If open touched the log-derived view, it would now fail.
    raw(&path, "DROP VIEW parts");
    let mut store = Store::open(&path).expect("open without the parts view");
    assert_eq!(store.last_tx_id(), last_tx);
    let r = store
        .transact(r#"[{:db/id "y" :s/n 4}]"#)
        .expect("tx after reopen");
    assert_eq!(*r.tempids.get("y").unwrap(), next_e, "no entid reuse");
    assert_eq!(r.tx_id, last_tx + 1);
}

/// A version-1 store (no history index, no persisted marks) is upgraded on
/// open, with the marks derived once from its log.
#[test]
fn test_v1_store_is_upgraded_on_open() {
    let (_dir, path) = temp_store("v1");
    let (next_e, last_tx) = {
        let mut store = Store::open(&path).expect("create");
        schema(&mut store);
        let e = store.transact(r#"[{:db/id "x" :s/n 3}]"#).expect("tx");
        (*e.tempids.get("x").unwrap() + 1, store.last_tx_id())
    };
    raw(
        &path,
        "DROP INDEX idx_transactions_aevt; ALTER TABLE known_parts DROP COLUMN idx;
         DROP TABLE mentat_managed_indexes; PRAGMA user_version = 1;",
    );
    let mut store = Store::open(&path).expect("upgrade");
    let c = store.sqlite_ref();
    let v: i64 = c
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(v, mentat_db::db::CURRENT_VERSION as i64);
    let n: i64 = c
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name = 'idx_transactions_aevt'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 1);
    assert_eq!(store.last_tx_id(), last_tx);
    let r = store
        .transact(r#"[{:db/id "y" :s/n 4}]"#)
        .expect("tx after upgrade");
    assert_eq!(*r.tempids.get("y").unwrap(), next_e);
}

/// Bug 4: concurrent readers collapsed (8 threads on a 1M-datom store: 20
/// ops/s). The bundled SQLite's SQLITE_ENABLE_MEMORY_MANAGEMENT puts every
/// connection in one page-cache group behind a global mutex. The workspace
/// undoes it (.cargo/config.toml LIBSQLITE3_FLAGS), and every connection maps
/// the file (mmap_size) for builds that don't.
#[test]
fn test_no_shared_page_cache_contention() {
    let (_dir, path) = temp_store("mmap");
    let store = Store::open(&path).expect("open");
    let c = store.sqlite_ref();
    let opts: Vec<String> = c
        .prepare("PRAGMA compile_options")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        !opts.iter().any(|o| o == "ENABLE_MEMORY_MANAGEMENT"),
        "bundled SQLite still has ENABLE_MEMORY_MANAGEMENT: {opts:?}"
    );
    assert!(opts.iter().any(|o| o == "DEFAULT_MEMSTATUS=0"), "{opts:?}");
    let mmap: i64 = c.query_row("PRAGMA mmap_size", [], |r| r.get(0)).unwrap();
    assert_eq!(mmap, 1 << 30);
}

/// Large sorts (an aggregate's GROUP BY) on in-memory temp storage got slower
/// each time one connection repeated them; temp b-trees are file-backed now.
#[test]
fn test_temp_store_is_file_backed() {
    let store = Store::open("").expect("open");
    let t: i64 = store
        .sqlite_ref()
        .query_row("PRAGMA temp_store", [], |r| r.get(0))
        .unwrap();
    assert_eq!(t, 1);
}

/// With a reader always holding a snapshot, the passive autocheckpoint can
/// never restart the WAL, so it grew without bound under sustained load (2.2 GB
/// after a 300 s benchmark; reads 20x slower). A writer now restarts it once it
/// passes `MENTAT_WAL_RESTART_BYTES`.
#[test]
fn test_wal_stays_bounded_under_continuous_readers() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    // 256 KiB threshold keeps the test fast. The env var is read per commit, so
    // set it before any store in this test commits.
    std::env::set_var("MENTAT_WAL_RESTART_BYTES", "262144");
    let (_dir, path) = temp_store("wal-bounded");
    let mut writer = Store::open(&path).expect("open");
    schema(&mut writer);

    // Readers: each has its own Store on the same file and loops on a query
    // inside a read transaction, so some snapshot is (almost) always open.
    let stop = Arc::new(AtomicBool::new(false));
    let readers: Vec<_> = (0..4)
        .map(|_| {
            let (path, stop) = (path.clone(), stop.clone());
            std::thread::spawn(move || {
                let store = Store::open(&path).expect("reader open");
                let mut n = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    let _ = store.q_once("[:find (count ?e) . :where [?e :s/n _]]", None);
                    n += 1;
                }
                n
            })
        })
        .collect();

    // Writer: many small commits, each ~a few KB of WAL.
    let wal = format!("{path}-wal");
    let mut max_wal = 0u64;
    for i in 0..3000 {
        writer
            .transact(&format!(r#"[{{:s/n {i} :s/name "name-{i}"}}]"#))
            .expect("tx");
        max_wal = max_wal.max(std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0));
    }
    stop.store(true, Ordering::Relaxed);
    let reads: u64 = readers.into_iter().map(|h| h.join().unwrap()).sum();
    std::env::remove_var("MENTAT_WAL_RESTART_BYTES");

    assert!(reads > 0, "readers never ran");
    assert_eq!(
        count(&writer, "[:find (count ?e) . :where [?e :s/n _]]"),
        3000
    );
    // Unbounded, 3000 commits leave a multi-MB WAL. Bounded, it stays within a
    // small multiple of the 256 KiB threshold.
    assert!(
        max_wal < 4 * 262_144,
        "WAL grew to {max_wal} bytes with a 262144-byte restart threshold"
    );
}

/// A reverse pull (`:ns/_ref`) finds its referrers through the partial
/// `idx_datoms_vaet`, on the current basis and under since. Through 1.17.x the
/// lookup said `index_vaet <> 0`, which doesn't imply the index's
/// `index_vaet IS NOT 0`, so SQLite searched `idx_datoms_aevt (a=?)`: every
/// datom of the attribute, per pulled entity. (As-of still reads the log,
/// whose only index for this is `(a, e, ...)`: see docs/src/pull.md.)
#[test]
fn test_reverse_pull_uses_the_vaet_index() {
    let sql = "SELECT DISTINCT e FROM datoms WHERE a = 65537 AND v = 9 AND value_type_tag = 0 \
               AND index_vaet IS DISTINCT FROM 0";
    let store = Store::open("").expect("open");
    let plan: String = store
        .sqlite_ref()
        .prepare(&format!(
            "EXPLAIN QUERY PLAN {sql} AND tx > 1 ORDER BY e ASC"
        ))
        .unwrap()
        .query_map([], |r| r.get::<_, String>(3))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .join("\n");
    assert!(plan.contains("idx_datoms_vaet (v=? AND a=?)"), "{plan}");
    // The puller's SQL is this one: pin the predicate it relies on.
    let src = include_str!("../../query-pull/src/lib.rs");
    assert!(
        src.contains("index_vaet IS DISTINCT FROM 0"),
        "Puller::referrers must keep the predicate that matches idx_datoms_vaet"
    );
}

/// A fulltext string is found by the hash of its text, or, where an older version stored it, by
/// reading the texts.  Texts that are alike, or odd in another way, are kept apart, and a text used
/// twice is stored once.
#[test]
fn test_fulltext_texts_are_stored_once() {
    let (_dir, path) = temp_store("fulltext");
    let mut s = Store::open(&path).expect("open");
    s.transact(
        "[{:db/ident :t/id :db/valueType :db.type/long :db/cardinality :db.cardinality/one
           :db/unique :db.unique/identity :db/index true}
          {:db/ident :t/s :db/valueType :db.type/string :db/cardinality :db.cardinality/one
           :db/fulltext true :db/index true}]",
    )
    .expect("schema");
    let prefix = "the same forty characters in every one of these: ";
    let texts = [
        format!("{prefix}a"),
        format!("{prefix}b"),
        String::new(),
        " ".to_string(),
        "É".to_string(),
        "é".to_string(),
        "word".to_string(),
    ];
    let write = |s: &mut Store, from: usize| {
        for (i, t) in texts.iter().enumerate() {
            s.transact(&format!("[{{:t/id {} :t/s {t:?}}}]", from + i))
                .expect(t);
        }
    };
    write(&mut s, 0);
    // As a store from 1.22.0 is, and then as one that 1.22.0 writes again.
    let raw = |s: &Store, sql: &str| s.sqlite_ref().execute_batch(sql).expect("raw SQL");
    raw(&s, "DROP TABLE fulltext_hashes");
    drop(s);
    let mut s = Store::open(&path).expect("reopen");
    write(&mut s, 100);
    raw(
        &s,
        "INSERT INTO fulltext_values (text) VALUES ('from 1.22.0')",
    );
    s.transact("[{:t/id 200 :t/s \"new\"} {:t/id 201 :t/s \"from 1.22.0\"}]")
        .expect("a text no hash covers");
    s.transact("[{:t/id 202 :t/s \"new\"} {:t/id 203 :t/s \"from 1.22.0\"}]")
        .expect("the same texts");

    let one = |sql: &str| -> i64 { s.sqlite_ref().query_row(sql, [], |r| r.get(0)).unwrap() };
    let n = texts.len() as i64 + 2;
    assert_eq!(one("SELECT count(*) FROM fulltext_values"), n);
    assert_eq!(one("SELECT count(*) FROM fulltext_hashes"), n);
    for (i, t) in texts.iter().enumerate() {
        let found = s
            .q_once(
                &format!("[:find [?i ...] :where [?e :t/s {t:?}] [?e :t/id ?i]]"),
                None,
            )
            .unwrap()
            .into_coll()
            .unwrap();
        let mut ids: Vec<i64> = found.into_iter().map(|b| b.into_long().unwrap()).collect();
        ids.sort();
        assert_eq!(ids, [i as i64, i as i64 + 100], "{t:?}");
    }
}

/// A store from 1.22.0 with 3,000 fulltext values, for which `fulltext_hashes` is still to be made.
fn store_without_hashes(name: &str) -> (tempfile::TempDir, Store) {
    let (dir, path) = temp_store(name);
    let mut s = Store::open(&path).expect("open");
    s.transact(
        "[{:db/ident :t/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one}]",
    )
    .expect("schema");
    s.sqlite_ref()
        .execute_batch(
            "WITH RECURSIVE i(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM i WHERE x < 3000)
             INSERT INTO fulltext_values (text) SELECT 'text ' || x FROM i;
             DROP TABLE fulltext_hashes; VACUUM;",
        )
        .expect("a store from 1.22.0");
    (dir, s)
}

/// A store on a full disk can be written for as long as the transaction itself has room, and
/// doesn't try to hash its texts again for each transaction.
#[test]
fn test_hashing_texts_does_not_cost_a_transaction_on_a_full_disk() {
    let (_dir, mut s) = store_without_hashes("full");
    let one =
        |s: &Store, sql: &str| -> i64 { s.sqlite_ref().query_row(sql, [], |r| r.get(0)).unwrap() };
    let pages = one(&s, "PRAGMA page_count");
    one(&s, &format!("PRAGMA max_page_count = {}", pages + 6));
    let hashes = "SELECT count(*) FROM sqlite_master WHERE name = 'fulltext_hashes'";
    s.transact("[{:t/n 1}]").expect("there is room for this");
    assert_eq!(one(&s, hashes), 0, "the test has too much room");
    one(&s, &format!("PRAGMA max_page_count = {}", pages + 1000));
    s.transact("[{:t/n 2}]").expect("there is room for more");
    assert_eq!(one(&s, hashes), 0);
    assert_eq!(count(&s, "[:find (count ?e) . :where [?e :t/n _]]"), 2);
}

/// Hashing many texts is spread over many transactions.  Each stops after 50 ms and writes only the
/// pages of a part of the index: all pages of one large index took longer than the hashes.
#[test]
fn test_texts_are_hashed_in_short_steps() {
    let (_dir, s) = store_without_hashes("steps");
    let c = s.sqlite_ref();
    mentat_db::db::extend_fulltext_hashes(c, false).expect("the table");
    // 500,000 texts with a hash, of which only the last one has to be right.
    c.execute_batch(
        "WITH RECURSIVE i(x) AS (SELECT 3001 UNION ALL SELECT x + 1 FROM i WHERE x < 499999)
         INSERT INTO fulltext_hashes (docid, hash) SELECT x, random() FROM i;
         INSERT INTO fulltext_hashes (docid, hash) VALUES (500000, -5808556873153909620);
         INSERT INTO fulltext_values_content (docid, c0text) VALUES (500000, 'a');",
    )
    .expect("hashes");
    let one = |sql: &str, i: usize| -> i64 { c.query_row(sql, [], |r| r.get(i)).expect(sql) };
    // More texts, without their words, which would take long to make.
    let step = |from: i64, to: i64| {
        c.execute_batch(&format!(
            "WITH RECURSIVE i(x) AS (SELECT {from} UNION ALL SELECT x + 1 FROM i WHERE x < {to})
             INSERT INTO fulltext_values_content (docid, c0text) SELECT x, x || ' is a text' FROM i;
             PRAGMA wal_checkpoint(TRUNCATE);"
        ))
        .expect("texts");
        mentat_db::db::extend_fulltext_hashes(c, false).expect("a step");
        let pages = one("PRAGMA wal_checkpoint", 1);
        (one("SELECT count(*) FROM fulltext_hashes", 0), pages)
    };
    let (hashed, pages) = step(500_001, 505_000);
    assert!(hashed > 500_000 && pages < 600, "{hashed}, {pages} pages");
    let (more, _) = step(505_001, 750_000);
    assert!(hashed < more && more < 750_000, "{hashed} -> {more}");
}

/// Hashing texts doesn't wait for another connection's write, on top of the wait of the
/// transaction it comes before.
#[test]
fn test_hashing_texts_does_not_wait_for_a_writer() {
    let (_dir, s) = store_without_hashes("busy");
    let other = mentat::new_connection(s.sqlite_ref().path().unwrap()).expect("connection");
    other.execute_batch("BEGIN IMMEDIATE").expect("write lock");
    s.sqlite_ref()
        .busy_timeout(Duration::from_secs(20))
        .unwrap();
    let start = std::time::Instant::now();
    mentat_db::db::extend_fulltext_hashes(s.sqlite_ref(), false).expect("left for the next time");
    assert!(start.elapsed() < Duration::from_secs(10));
}
