//! mentat_duckdb_store end to end, on a real DuckDB (bundled client library):
//! datoms land in DuckDB tables, and the engine's transact / query / pull /
//! history / as-of / cas / retractEntity behave as on SQLite.

use duckdb::Connection;
use mentat_duckdb_store::{failpoints, DuckStore, SqlConn};
use mentat_duckdb_store_tests::DuckConn;
use mentat_query_algebrizer::{QueryInputs, TemporalBound};
use mentat_query_projector::QueryResults;

use core_traits::{Binding, TypedValue};

fn rows(out: QueryResults) -> Vec<Vec<String>> {
    fn cell(b: &Binding) -> String {
        match b {
            Binding::Scalar(TypedValue::String(s)) => s.to_string(),
            Binding::Scalar(TypedValue::Long(l)) => l.to_string(),
            Binding::Scalar(TypedValue::Ref(r)) => r.to_string(),
            Binding::Scalar(TypedValue::Double(d)) => d.to_string(),
            Binding::Scalar(TypedValue::Boolean(b)) => b.to_string(),
            Binding::Scalar(TypedValue::Keyword(k)) => k.to_string(),
            other => format!("{other:?}"),
        }
    }
    let mut v: Vec<Vec<String>> = match out {
        QueryResults::Scalar(s) => s.iter().map(|b| vec![cell(b)]).collect(),
        QueryResults::Coll(c) => c.iter().map(|b| vec![cell(b)]).collect(),
        QueryResults::Tuple(t) => t.iter().map(|r| r.iter().map(cell).collect()).collect(),
        QueryResults::Rel(r) => r.rows().map(|r| r.iter().map(cell).collect()).collect(),
    };
    v.sort();
    v
}

fn q(store: &DuckStore, query: &str) -> Vec<Vec<String>> {
    rows(store.q(query, None, None).expect(query).results)
}

const SCHEMA: &str = r#"[
  {:db/ident :person/name  :db/valueType :db.type/string :db/cardinality :db.cardinality/one :db/unique :db.unique/identity :db/index true}
  {:db/ident :person/age   :db/valueType :db.type/long   :db/cardinality :db.cardinality/one}
  {:db/ident :person/score :db/valueType :db.type/double :db/cardinality :db.cardinality/one}
  {:db/ident :person/tag   :db/valueType :db.type/keyword :db/cardinality :db.cardinality/many}
  {:db/ident :person/friend :db/valueType :db.type/ref   :db/cardinality :db.cardinality/many}
]"#;

fn seeded(c: &Connection) -> DuckStore<'_> {
    let conn: &dyn SqlConn = Box::leak(Box::new(DuckConn::new(c)));
    let s = DuckStore::new(conn, "default").unwrap();
    s.transact(SCHEMA).expect("schema");
    s.transact(
        r#"[{:db/id "a" :person/name "Alice" :person/age 30 :person/score 9.5 :person/tag [:t/x :t/y]}
            {:db/id "b" :person/name "Bob"   :person/age 25 :person/score 5.0 :person/friend "a"}]"#,
    )
    .expect("data");
    s
}

#[test]
fn datoms_live_in_duckdb_tables() {
    let c = Connection::open_in_memory().unwrap();
    let _s = seeded(&c);
    let n: i64 = c
        .query_row(
            "SELECT count(*) FROM mentat.datoms WHERE a > 65535",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(n >= 9, "user datoms in mentat.datoms: {n}");
    let names: Vec<String> = c
        .prepare("SELECT union_extract(d.v, 's') FROM mentat.datoms d JOIN mentat.idents i ON i.e = d.a \
                  WHERE union_extract(i.v, 's') = ':person/name' ORDER BY 1")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(names, vec!["Alice".to_string(), "Bob".to_string()]);
}

#[test]
fn query_patterns_joins_and_predicates() {
    let c = Connection::open_in_memory().unwrap();
    let s = seeded(&c);
    assert_eq!(
        q(
            &s,
            "[:find ?n ?a :where [?e :person/name ?n] [?e :person/age ?a]]"
        ),
        vec![
            vec!["Alice".to_string(), "30".into()],
            vec!["Bob".into(), "25".into()]
        ]
    );
    assert_eq!(
        q(
            &s,
            "[:find ?n :where [?e :person/age ?a] [(> ?a 26)] [?e :person/name ?n]]"
        ),
        vec![vec!["Alice".to_string()]]
    );
    // Numeric predicate on a double attribute with an integer constant (SQLite compares across INTEGER/REAL).
    assert_eq!(
        q(
            &s,
            "[:find ?n :where [?e :person/score ?x] [(< ?x 6)] [?e :person/name ?n]]"
        ),
        vec![vec!["Bob".to_string()]]
    );
    // Ref join.
    assert_eq!(
        q(&s, "[:find ?fn :where [?b :person/name \"Bob\"] [?b :person/friend ?f] [?f :person/name ?fn]]"),
        vec![vec!["Alice".to_string()]]
    );
    // Cardinality many + keyword values. (Keyword values must be namespaced:
    // the shared codec, SQLite included, rejects a bare `:x`.)
    assert_eq!(
        q(&s, "[:find ?t :where [_ :person/tag ?t]]"),
        vec![vec![":t/x".to_string()], vec![":t/y".into()]]
    );
    // Aggregates.
    assert_eq!(
        q(&s, "[:find (count ?e) . :where [?e :person/name _]]"),
        vec![vec!["2".to_string()]]
    );
    assert_eq!(
        q(&s, "[:find (sum ?a) . :where [_ :person/age ?a]]"),
        vec![vec!["55".to_string()]]
    );
    assert_eq!(
        q(&s, "[:find (max ?x) . :where [_ :person/score ?x]]"),
        vec![vec!["9.5".to_string()]]
    );
    // not / or.
    assert_eq!(
        q(
            &s,
            "[:find ?n :where [?e :person/name ?n] (not [?e :person/friend _])]"
        ),
        vec![vec!["Alice".to_string()]]
    );
}

#[test]
fn inputs_upsert_cardinality_one_and_tx_fns() {
    let c = Connection::open_in_memory().unwrap();
    let s = seeded(&c);
    let out = s
        .q(
            "[:find ?a . :in ?n :where [?e :person/name ?n] [?e :person/age ?a]]",
            Some(QueryInputs::with_value_sequence(vec![(
                edn::query::Variable::from_valid_name("?n"),
                TypedValue::typed_string("Bob"),
            )])),
            None,
        )
        .unwrap();
    assert_eq!(rows(out.results), vec![vec!["25".to_string()]]);

    // Upsert by :db.unique/identity + cardinality-one replacement.
    s.transact(r#"[{:person/name "Alice" :person/age 31}]"#)
        .unwrap();
    assert_eq!(
        q(
            &s,
            "[:find ?a . :where [?e :person/name \"Alice\"] [?e :person/age ?a]]"
        ),
        vec![vec!["31".to_string()]]
    );
    assert_eq!(
        q(&s, "[:find (count ?e) . :where [?e :person/name _]]"),
        vec![vec!["2".to_string()]]
    );

    // :db.fn/cas, and a failing cas leaves the store unchanged (atomic).
    let alice = q(&s, "[:find ?e . :where [?e :person/name \"Alice\"]]")[0][0].clone();
    s.transact(&format!("[[:db.fn/cas {alice} :person/age 31 32]]"))
        .unwrap();
    assert!(s
        .transact(&format!(
            "[[:db.fn/cas {alice} :person/age 99 1] [:db/add {alice} :person/age 50]]"
        ))
        .is_err());
    assert_eq!(
        q(
            &s,
            "[:find ?a . :where [?e :person/name \"Alice\"] [?e :person/age ?a]]"
        ),
        vec![vec!["32".to_string()]]
    );

    // retractEntity.
    let bob = q(&s, "[:find ?e . :where [?e :person/name \"Bob\"]]")[0][0].clone();
    s.transact(&format!("[[:db/retractEntity {bob}]]")).unwrap();
    assert_eq!(
        q(&s, "[:find ?n :where [_ :person/name ?n]]"),
        vec![vec!["Alice".to_string()]]
    );
}

/// #384: a tempid used only as a ref value fails the transaction; one with a datom of its
/// own, or that upserts, is fine.
#[test]
fn tempid_used_only_as_a_value_is_rejected() {
    let c = Connection::open_in_memory().unwrap();
    let s = seeded(&c);
    let err = s
        .transact(r#"[{:person/name "Carol" :person/friend ["t1"]}]"#)
        .expect_err("value-only tempid")
        .to_string();
    assert!(
        err.contains(":db.error/tempid-not-an-entity") && err.contains("\"t1\""),
        "{err}"
    );
    assert!(q(&s, "[:find ?e :where [?e :person/name \"Carol\"]]").is_empty());
    s.transact(
        r#"[{:person/name "Carol" :person/friend ["t1" "a"]} {:db/id "t1" :person/name "Dan"}
            {:db/id "a" :person/name "Alice"}]"#,
    )
    .expect("t1 has a datom; a upserts to Alice");
    assert_eq!(
        q(&s, "[:find ?n :where [?c :person/name \"Carol\"] [?c :person/friend ?f] [?f :person/name ?n]]"),
        vec![vec!["Alice".to_string()], vec!["Dan".to_string()]]
    );
}

#[test]
fn history_as_of_since() {
    let c = Connection::open_in_memory().unwrap();
    let s = seeded(&c);
    let t1 = s.last_tx().unwrap();
    s.transact(r#"[{:person/name "Alice" :person/age 40}]"#)
        .unwrap();
    let as_of = s
        .q(
            "[:find ?a . :where [?e :person/name \"Alice\"] [?e :person/age ?a]]",
            None,
            Some(TemporalBound::AsOf(t1)),
        )
        .unwrap();
    assert_eq!(rows(as_of.results), vec![vec!["30".to_string()]]);
    // `since` bounds history patterns (as on SQLite): only the datoms of the
    // later transaction, i.e. the retraction of 30 and the assertion of 40.
    let since = s
        .q(
            "[:find ?a ?added :where [_ :person/age ?a ?tx ?added]]",
            None,
            Some(TemporalBound::Since(t1)),
        )
        .unwrap();
    assert_eq!(
        rows(since.results),
        vec![
            vec!["30".to_string(), "false".into()],
            vec!["40".to_string(), "true".into()]
        ]
    );
    // A current-state pattern under since: only the live datoms added after
    // t1 (Datomic's since; issue #364), not the retraction of 30.
    let since_now = s
        .q(
            "[:find ?a :where [_ :person/age ?a]]",
            None,
            Some(TemporalBound::Since(t1)),
        )
        .unwrap();
    assert_eq!(rows(since_now.results), vec![vec!["40".to_string()]]);
    // A 5-place history pattern sees the retraction of 30.
    let hist = q(
        &s,
        "[:find ?a ?added :where [?e :person/name \"Alice\"] [?e :person/age ?a ?tx ?added]]",
    );
    assert!(
        hist.contains(&vec!["30".to_string(), "false".into()]),
        "{hist:?}"
    );
    assert!(
        hist.contains(&vec!["40".to_string(), "true".into()]),
        "{hist:?}"
    );
}

#[test]
fn pull_and_named_stores() {
    let c = Connection::open_in_memory().unwrap();
    let s = seeded(&c);
    let out = s
        .q(
            "[:find (pull ?e [:person/name :person/age]) . :where [?e :person/name \"Bob\"]]",
            None,
            None,
        )
        .unwrap();
    let QueryResults::Scalar(Some(Binding::Map(m))) = out.results else {
        panic!("{:?}", out.results)
    };
    assert_eq!(m.0.len(), 2, "{m:?}");

    // A second, path-named store is a separate DuckDB schema.
    let conn2: &dyn SqlConn = Box::leak(Box::new(DuckConn::new(&c)));
    let other = DuckStore::new(conn2, "/tmp/demo.mentat").unwrap();
    other.transact(SCHEMA).unwrap();
    other.transact(r#"[{:person/name "Zed"}]"#).unwrap();
    assert_eq!(
        q(&other, "[:find ?n :where [_ :person/name ?n]]"),
        vec![vec!["Zed".to_string()]]
    );
    assert_eq!(
        q(&s, "[:find (count ?e) . :where [?e :person/name _]]"),
        vec![vec!["2".to_string()]]
    );
    assert!(
        other.schema_name().starts_with("mentat_tmp_demo_mentat_"),
        "{}",
        other.schema_name()
    );
}

#[test]
fn persists_in_a_duckdb_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.duckdb");
    {
        let c = Connection::open(&path).unwrap();
        let _s = seeded(&c);
    }
    let c = Connection::open(&path).unwrap();
    let n: i64 = c
        .query_row("SELECT count(*) FROM mentat.transactions", [], |r| r.get(0))
        .unwrap();
    assert!(n > 0);
    let conn: &dyn SqlConn = Box::leak(Box::new(DuckConn::new(&c)));
    let s = DuckStore::new(conn, "default").unwrap();
    assert_eq!(
        q(&s, "[:find (count ?e) . :where [?e :person/name _]]"),
        vec![vec!["2".to_string()]]
    );
}

/// A store reopens from its WAL: the database closed without a checkpoint
/// (as when the DuckDB process exits after `edn_t`). A named `CREATE TYPE`
/// in the store's schema broke WAL replay on DuckDB 1.5.6.
#[test]
fn reopens_from_wal_without_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("w.duckdb");
    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch("PRAGMA disable_checkpoint_on_shutdown")
            .unwrap();
        let _s = seeded(&c);
    }
    assert!(
        dir.path().join("w.duckdb.wal").exists(),
        "expected an un-checkpointed WAL"
    );
    let c = Connection::open(&path).expect("WAL replays");
    let conn: &dyn SqlConn = Box::leak(Box::new(DuckConn::new(&c)));
    let s = DuckStore::new(conn, "default").unwrap();
    assert_eq!(
        q(&s, "[:find (count ?e) . :where [?e :person/name _]]"),
        vec![vec!["2".to_string()]]
    );
}

/// Stores from 1.11.0-1.14.0 carry ART indexes that duckdb/duckdb#26828
/// corrupts on WAL replay; opening such a store drops them, and a store
/// created now has none.
#[test]
fn legacy_secondary_indexes_are_dropped_on_open() {
    let index_count = |c: &Connection| -> i64 {
        c.query_row(
            "SELECT count(*) FROM duckdb_indexes() WHERE schema_name = 'mentat'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    let c = Connection::open_in_memory().unwrap();
    let _s = seeded(&c);
    assert_eq!(index_count(&c), 0, "new stores have no secondary indexes");

    // Recreate the 1.14.0 layout: its indexes, and no
    // `legacy_indexes_dropped` meta row.
    c.execute_batch(
        "CREATE INDEX idx_datoms_ea ON mentat.datoms (e, a); \
         CREATE INDEX idx_datoms_a ON mentat.datoms (a); \
         CREATE INDEX idx_tt_tx ON mentat.timelined_transactions (tx); \
         DELETE FROM mentat.meta WHERE key = 'legacy_indexes_dropped'; \
         UPDATE mentat.meta SET value = '1' WHERE key = 'generation';",
    )
    .unwrap();
    assert_eq!(index_count(&c), 3);
    let conn: &dyn SqlConn = Box::leak(Box::new(DuckConn::new(&c)));
    let s = DuckStore::new(conn, "default").unwrap();
    let names = q(&s, "[:find ?n :where [_ :person/name ?n]]");
    assert_eq!(names.len(), 2, "the store still answers: {names:?}");
    assert_eq!(index_count(&c), 0, "legacy indexes dropped on open");
    // Recorded, so later opens don't look again.
    let recorded: i64 = c
        .query_row(
            "SELECT count(*) FROM mentat.meta WHERE key = 'legacy_indexes_dropped'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(recorded, 1);
}

/// The same query, run before and after each write, on two stores sharing
/// one connection, sees every write. On DuckDB 1.5.x a reused prepared plan
/// keeps the statistics it was planned with (duckdb/duckdb#24696): one
/// planned while an attribute had no datoms kept returning nothing.
#[test]
fn repeated_queries_see_new_datoms() {
    let c = Connection::open_in_memory().unwrap();
    let conn: &dyn SqlConn = Box::leak(Box::new(DuckConn::new(&c)));
    let (one, two) = (
        DuckStore::new(conn, "one").unwrap(),
        DuckStore::new(conn, "two").unwrap(),
    );
    let count = "[:find (count ?e) . :where [?e :person/age _]]";
    let pull = "[:find (pull ?e [:person/age]) . :where [?e :person/name \"P\"]]";
    for s in [&one, &two] {
        s.transact(SCHEMA).unwrap();
        assert_eq!(q(s, count), vec![vec!["0".to_string()]]);
    }
    for (i, w) in ["one", "one", "two", "one", "two"].iter().enumerate() {
        let s = if *w == "one" { &one } else { &two };
        s.transact(&format!("[{{:person/name \"p{i}\" :person/age {i}}}]"))
            .unwrap();
        let (n1, n2) = (q(&one, count), q(&two, count));
        let want = |store: &str| {
            let n = ["one", "one", "two", "one", "two"][..=i]
                .iter()
                .filter(|x| **x == store)
                .count();
            vec![vec![n.to_string()]]
        };
        assert_eq!((n1, n2), (want("one"), want("two")), "after write {i}");
    }
    // A pull before and after its entity gains an attribute.
    one.transact("[{:person/name \"P\"}]").unwrap();
    let before = format!("{:?}", one.q(pull, None, None).unwrap().results);
    one.transact("[{:person/name \"P\" :person/age 77}]")
        .unwrap();
    let after = format!("{:?}", one.q(pull, None, None).unwrap().results);
    assert!(
        !before.contains("77") && after.contains("77"),
        "{before} / {after}"
    );
}

/// A query run before an attribute (and its entid) exists sees it after.
#[test]
fn query_before_a_new_attribute_sees_it_after() {
    let c = Connection::open_in_memory().unwrap();
    let s = seeded(&c);
    let ids = "[:find (count ?e) . :where [?e :person/email _]]";
    let by_value = "[:find ?e . :where [?e :person/email \"z@x\"]]";
    // Before the attribute exists: no rows (not an error).
    let before = format!("{:?}", s.q(ids, None, None).unwrap().results);
    assert!(!before.contains("Long(1)"), "{before}");
    s.transact(
        "[{:db/ident :person/email :db/valueType :db.type/string :db/cardinality :db.cardinality/one}]",
    )
    .unwrap();
    assert_eq!(q(&s, ids), vec![vec!["0".to_string()]]);
    assert_eq!(q(&s, by_value), Vec::<Vec<String>>::new());
    let e = s
        .transact("[{:db/id \"z\" :person/email \"z@x\"}]")
        .unwrap()
        .tempids["z"];
    assert_eq!(q(&s, ids), vec![vec!["1".to_string()]]);
    assert_eq!(q(&s, by_value), vec![vec![e.to_string()]]);
}

/// A panic inside a write (`transact`, `with`) rolls its DuckDB transaction
/// back. The extension reuses connections (and duckdb-rs turns the panic
/// into an error), so a transaction left open would keep the speculative
/// rows visible on that connection and wedge every later write to the store.
#[test]
fn a_panic_mid_write_leaves_no_transaction_open() {
    let c = Connection::open_in_memory().unwrap();
    let s = seeded(&c);
    let other = c.try_clone().unwrap();
    let count = |c: &Connection| -> i64 {
        c.query_row("SELECT count(*) FROM mentat.datoms", [], |r| r.get(0))
            .unwrap()
    };
    let before = count(&c);
    // The failpoint fires in `apply` after the engine's writes.
    let panics = |f: &dyn Fn()| {
        failpoints::arm("apply");
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        assert!(r.is_err(), "the failpoint didn't fire");
    };
    panics(&|| drop(s.with_speculative(&[r#"[{:person/name "Ghost"}]"#])));
    assert_eq!(count(&c), before, "with: rows left on this connection");
    panics(&|| drop(s.transact(r#"[{:person/name "Ghost"}]"#)));
    assert_eq!(count(&c), before, "transact: rows left on this connection");
    assert_eq!(count(&other), before);
    // No transaction open on the connection, and both connections write.
    c.execute_batch("BEGIN; ROLLBACK").unwrap();
    s.transact(r#"[{:person/name "Real"}]"#).unwrap();
    let odc = DuckConn::new(&other);
    DuckStore::new(&odc as &dyn SqlConn, "default")
        .unwrap()
        .transact(r#"[{:person/name "Other"}]"#)
        .unwrap();
    let mut names: Vec<String> = q(&s, "[:find ?n :where [_ :person/name ?n]]")
        .into_iter()
        .flatten()
        .collect();
    names.sort();
    assert_eq!(names, ["Alice", "Bob", "Other", "Real"]);
}

/// A store from before 1.18 has an (empty, unused) `fulltext_values` table;
/// opening it replaces the table with the view `(fulltext ...)` joins, and
/// fulltext values transacted before then match.
#[test]
fn pre_1_18_fulltext_table_is_upgraded_on_open() {
    let c = Connection::open_in_memory().unwrap();
    let s = seeded(&c);
    s.transact(
        "[{:db/ident :person/bio :db/valueType :db.type/string :db/cardinality :db.cardinality/one :db/fulltext true :db/index true}]",
    )
    .unwrap();
    s.transact(r#"[{:person/name "Alice" :person/bio "Hello darkness"}]"#)
        .unwrap();
    c.execute_batch(
        "DROP VIEW mentat.fulltext_values; \
         CREATE TABLE mentat.fulltext_values (rowid_ BIGINT, text VARCHAR NOT NULL, searchid BIGINT); \
         DELETE FROM mentat.meta WHERE key = 'views_1_18'; \
         UPDATE mentat.meta SET value = '1' WHERE key = 'generation';",
    )
    .unwrap();
    let conn: &dyn SqlConn = Box::leak(Box::new(DuckConn::new(&c)));
    let s = DuckStore::new(conn, "default").unwrap();
    assert_eq!(
        q(
            &s,
            "[:find ?n :where [(fulltext $ :person/bio \"DARKNESS\") [[?e]]] [?e :person/name ?n]]"
        ),
        vec![vec!["Alice".to_string()]]
    );
    let views: i64 = c
        .query_row(
            "SELECT count(*) FROM duckdb_views() WHERE schema_name = 'mentat' AND view_name = 'fulltext_values'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(views, 1);
    // Recorded, so later opens don't look again.
    let recorded: i64 = c
        .query_row(
            "SELECT count(*) FROM mentat.meta WHERE key = 'views_1_18'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(recorded, 1);
}

/// A 1.15-1.17 store (an old, empty `fulltext_values` table) opened
/// read-only -- the whole file, or ATTACHed READ_ONLY -- answers queries,
/// `(fulltext ...)` included: `open` doesn't try to upgrade it, and fulltext
/// reads the texts from `datoms`.
#[test]
fn pre_1_18_store_opens_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.duckdb");
    let names = "[:find ?n :where [_ :person/name ?n]]";
    let fts =
        "[:find ?n :where [(fulltext $ :person/bio \"darkness\") [[?e]]] [?e :person/name ?n]]";
    {
        let c = Connection::open(&path).unwrap();
        let s = seeded(&c);
        s.transact(
            "[{:db/ident :person/bio :db/valueType :db.type/string :db/cardinality :db.cardinality/one :db/fulltext true :db/index true}]",
        )
        .unwrap();
        s.transact(r#"[{:person/name "Alice" :person/bio "Hello darkness"}]"#)
            .unwrap();
        // The 1.15-1.17 layout: no legacy indexes, but no meta row saying
        // so either (those releases never wrote it).
        c.execute_batch(
            "DROP VIEW mentat.fulltext_values; \
             CREATE TABLE mentat.fulltext_values (rowid_ BIGINT, text VARCHAR NOT NULL, searchid BIGINT); \
             DELETE FROM mentat.meta WHERE key IN ('views_1_18', 'legacy_indexes_dropped'); \
             UPDATE mentat.meta SET value = '1' WHERE key = 'generation';",
        )
        .unwrap();
    }
    let want = vec![vec!["Alice".to_string()], vec!["Bob".to_string()]];
    {
        let c = Connection::open_with_flags(
            &path,
            duckdb::Config::default()
                .access_mode(duckdb::AccessMode::ReadOnly)
                .unwrap(),
        )
        .unwrap();
        let conn: &dyn SqlConn = Box::leak(Box::new(DuckConn::new(&c)));
        let s = DuckStore::new(conn, "default").unwrap();
        assert_eq!(q(&s, names), want);
        assert_eq!(q(&s, fts), vec![vec!["Alice".to_string()]]);
    }
    {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(&format!("ATTACH '{}' AS old (READ_ONLY)", path.display()))
            .unwrap();
        let conn: &dyn SqlConn = Box::leak(Box::new(DuckConn::new(&c)));
        let s = DuckStore::new(conn, "old.").unwrap();
        assert_eq!(q(&s, names), want);
        assert_eq!(q(&s, fts), vec![vec!["Alice".to_string()]]);
    }
    // Writable once: upgraded, and fulltext finds the old text. (A new
    // generation, so this thread's cached schema doesn't skip the upgrade.)
    let c = Connection::open(&path).unwrap();
    c.execute_batch("UPDATE mentat.meta SET value = '2' WHERE key = 'generation'")
        .unwrap();
    let conn: &dyn SqlConn = Box::leak(Box::new(DuckConn::new(&c)));
    let s = DuckStore::new(conn, "default").unwrap();
    assert_eq!(q(&s, fts), vec![vec!["Alice".to_string()]]);
}

/// A 1.11-1.14 store (a legacy index, no `legacy_indexes_dropped` row) can't
/// drop its indexes read-only, and must not be queried with them (#385):
/// opened read-only -- the whole file, or ATTACHed READ_ONLY -- it fails
/// with a message saying to open it writable once, every time (nothing is
/// cached). One writable open drops them; read-only opens work after that.
#[test]
fn legacy_index_store_read_only_says_open_writable() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.duckdb");
    let names = "[:find ?n :where [_ :person/name ?n]]";
    let want = vec![vec!["Alice".to_string()], vec!["Bob".to_string()]];
    {
        let c = Connection::open(&path).unwrap();
        seeded(&c);
        c.execute_batch(
            "CREATE INDEX idx_datoms_ea ON mentat.datoms (e, a); \
             DELETE FROM mentat.meta WHERE key = 'legacy_indexes_dropped'; \
             UPDATE mentat.meta SET value = '1' WHERE key = 'generation'; \
             CHECKPOINT;",
        )
        .unwrap();
    }
    let read_only = || {
        Connection::open_with_flags(
            &path,
            duckdb::Config::default()
                .access_mode(duckdb::AccessMode::ReadOnly)
                .unwrap(),
        )
        .unwrap()
    };
    let attached = || {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(&format!("ATTACH '{}' AS old (READ_ONLY)", path.display()))
            .unwrap();
        c
    };
    // (connection, store name) -> the query's result.
    let query = |c: &Connection, store: &str| {
        let conn: &dyn SqlConn = Box::leak(Box::new(DuckConn::new(c)));
        DuckStore::new(conn, store)
            .unwrap()
            .q(names, None, None)
            .map(|o| rows(o.results))
            .map_err(|e| e.to_string())
    };
    for _ in 0..2 {
        for (c, store) in [(read_only(), "default"), (attached(), "old.")] {
            let e = query(&c, store).expect_err("a legacy index, read-only");
            assert!(
                e.contains("created by mentat 1.11-1.14")
                    && e.contains("duckdb/duckdb#26828")
                    && e.contains("writable")
                    && !e.contains("Cannot execute statement"),
                "{e}"
            );
        }
    }
    // Writable once, on this same thread: drops the index, records it.
    {
        let c = Connection::open(&path).unwrap();
        assert_eq!(query(&c, "default").unwrap(), want);
        let n: i64 = c
            .query_row(
                "SELECT (SELECT count(*) FROM duckdb_indexes() WHERE schema_name = 'mentat') * 10 \
                 + (SELECT count(*) FROM mentat.meta WHERE key = 'legacy_indexes_dropped')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "no index left, the row recorded");
    }
    // Read-only works now: on this thread, and on a new one (no cached
    // schema to skip the check).
    assert_eq!(query(&read_only(), "default").unwrap(), want);
    assert_eq!(query(&attached(), "old.").unwrap(), want);
    std::thread::scope(|t| {
        t.spawn(|| {
            assert_eq!(query(&read_only(), "default").unwrap(), want);
            assert_eq!(query(&attached(), "old.").unwrap(), want);
        });
    });
}

/// `'db.name'` addresses store `name` in an ATTACHed database: every row
/// lands in that file, not in the main one; the store reopens from the file
/// (also from an un-checkpointed WAL), under another ATTACH name, and when the
/// file is opened directly.
#[test]
fn stores_in_an_attached_database() {
    let dir = std::env::temp_dir().join(format!("mentat-duck-attach-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (main, other) = (dir.join("home.duckdb"), dir.join("other.duckdb"));
    let count = "[:find (count ?e) . :where [?e :person/name _]]";
    let fts = "[:find ?n :where [(fulltext $ :person/bio \"dark*\") [[?e]]] [?e :person/name ?n]]";
    let attach = |c: &Connection, alias: &str| {
        c.execute_batch(&format!("ATTACH '{}' AS {alias}", other.display()))
            .unwrap();
    };
    {
        let c = Connection::open(&main).unwrap();
        attach(&c, "otherdb");
        let conn: &dyn SqlConn = Box::leak(Box::new(DuckConn::new(&c)));
        let s = DuckStore::new(conn, "otherdb.people").unwrap();
        assert_eq!(s.catalog_name(), "otherdb");
        s.transact(SCHEMA).unwrap();
        s.transact(
            "[{:db/ident :person/bio :db/valueType :db.type/string :db/cardinality :db.cardinality/one :db/fulltext true :db/index true}]",
        )
        .unwrap();
        s.transact(r#"[{:person/name "Ann" :person/bio "Hello darkness"} {:person/name "Ben"}]"#)
            .unwrap();
        assert_eq!(q(&s, count), vec![vec!["2".to_string()]]);
        assert_eq!(q(&s, fts), vec![vec!["Ann".to_string()]]);
        // `'otherdb.'` is otherdb's default store; the main database's
        // stores are separate, and the main file holds no store at all.
        let d = DuckStore::new(conn, "otherdb.").unwrap();
        assert_eq!((d.catalog_name(), d.schema_name()), ("otherdb", "mentat"));
        d.transact(SCHEMA).unwrap();
        let m = DuckStore::new(conn, "people").unwrap();
        assert_eq!(m.catalog_name(), "home");
        m.transact(SCHEMA).unwrap();
        assert_eq!(q(&m, count), vec![vec!["0".to_string()]]);
        let where_: Vec<(String, String)> = c
            .prepare(
                "SELECT database_name, schema_name FROM duckdb_tables() \
                 WHERE table_name = 'datoms' ORDER BY ALL",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            where_,
            vec![
                ("home".to_string(), m.schema_name().to_string()),
                ("otherdb".to_string(), "mentat".to_string()),
                ("otherdb".to_string(), s.schema_name().to_string()),
            ]
        );
        // Close without a checkpoint: the attached file reopens from its WAL.
        c.execute_batch("PRAGMA disable_checkpoint_on_shutdown")
            .unwrap();
        s.transact(r#"[{:person/name "Cy"}]"#).unwrap();
    }
    {
        // Attached under another name.
        let c = Connection::open(&main).unwrap();
        attach(&c, "Again");
        let conn: &dyn SqlConn = Box::leak(Box::new(DuckConn::new(&c)));
        let s = DuckStore::new(conn, "again.people").unwrap();
        assert_eq!(s.catalog_name(), "Again");
        assert_eq!(q(&s, count), vec![vec!["3".to_string()]]);
        assert_eq!(q(&s, fts), vec![vec!["Ann".to_string()]]);
        s.transact(r#"[{:person/name "Di"}]"#).unwrap();
    }
    // The file on its own, as the main database: the same store, by name.
    let c = Connection::open(&other).unwrap();
    let conn: &dyn SqlConn = Box::leak(Box::new(DuckConn::new(&c)));
    let s = DuckStore::new(conn, "people").unwrap();
    assert_eq!(q(&s, count), vec![vec!["4".to_string()]]);
    assert_eq!(q(&s, fts), vec![vec!["Ann".to_string()]]);
    let _ = std::fs::remove_dir_all(dir);
}

/// A name whose prefix is not an attached database is a store in the home
/// database, as before; so is a dotted name already in use there.
#[test]
fn dotted_names_without_an_attached_database() {
    let c = Connection::open_in_memory().unwrap();
    let conn: &dyn SqlConn = Box::leak(Box::new(DuckConn::new(&c)));
    let s = DuckStore::new(conn, "nodb.people").unwrap();
    assert_eq!(s.catalog_name(), "memory");
    assert!(s.schema_name().starts_with("mentat_nodb_people_"));
    s.transact(SCHEMA).unwrap();
    c.execute_batch("ATTACH ':memory:' AS nodb").unwrap();
    let again = DuckStore::new(conn, "nodb.people").unwrap();
    assert_eq!(
        again.catalog_name(),
        "memory",
        "an existing store keeps its name"
    );
    let fresh = DuckStore::new(conn, "nodb.fresh").unwrap();
    assert_eq!(fresh.catalog_name(), "nodb");
}

/// A store made before 1.18 named its own schema in its view bodies
/// (`FROM mentat_x.datoms`). Attached under another name they resolve, even
/// read-only. Attached under the schema's own name DuckDB calls that name
/// ambiguous; `open` rewrites them unqualified (writable databases only), so
/// queries, history and fulltext work, and keep working read-only after.
#[test]
fn pre_1_18_views_work_attached() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.duckdb");
    let names = "[:find ?n :where [_ :person/name ?n]]";
    let fts =
        "[:find ?n :where [(fulltext $ :person/bio \"darkness\") [[?e]]] [?e :person/name ?n]]";
    // History reads the `transactions` view.
    let hist = "[:find ?added :where [_ :person/name \"Bob\" ?tx ?added]]";
    {
        let c = Connection::open(&path).unwrap();
        let conn: &dyn SqlConn = Box::leak(Box::new(DuckConn::new(&c)));
        let s = DuckStore::new(conn, "x").unwrap();
        s.transact(SCHEMA).unwrap();
        s.transact(
            "[{:db/ident :person/bio :db/valueType :db.type/string :db/cardinality :db.cardinality/one :db/fulltext true :db/index true}]",
        )
        .unwrap();
        let bob = s
            .transact(
                r#"[{:person/name "Alice" :person/bio "Hello darkness"} {:db/id "b" :person/name "Bob"}]"#,
            )
            .unwrap()
            .tempids["b"];
        s.transact(&format!(r#"[[:db/retract {bob} :person/name "Bob"]]"#))
            .unwrap();
        // The 1.17 view bodies, schema-qualified, and its fulltext table.
        let x = s.schema_name().to_string();
        c.execute_batch(&format!(
            "DROP VIEW {x}.transactions; DROP VIEW {x}.fulltext_datoms; DROP VIEW {x}.all_datoms; \
             DROP VIEW {x}.fulltext_values; \
             CREATE VIEW {x}.transactions AS SELECT e, a, v, value_type_tag, tx, added, \
               v_i, v_d, v_s FROM {x}.timelined_transactions WHERE timeline = 0; \
             CREATE TABLE {x}.fulltext_values (rowid_ BIGINT, text VARCHAR NOT NULL, searchid BIGINT); \
             CREATE VIEW {x}.fulltext_datoms AS SELECT e, a, v, tx, value_type_tag, index_avet, \
               index_vaet, index_fulltext, unique_value, v_i, v_d, v_s FROM {x}.datoms WHERE index_fulltext; \
             CREATE VIEW {x}.all_datoms AS SELECT e, a, v, tx, value_type_tag, index_avet, \
               index_vaet, index_fulltext, unique_value, v_i, v_d, v_s FROM {x}.datoms; \
             DELETE FROM {x}.meta WHERE key = 'views_1_18'; \
             UPDATE {x}.meta SET value = '1' WHERE key = 'generation';"
        ))
        .unwrap();
    }
    // Also under the store schema's own name, where DuckDB calls an
    // unqualified `mentat_x_...` ambiguous (catalog or schema).
    let x = {
        let c = Connection::open_in_memory().unwrap();
        let conn: &dyn SqlConn = Box::leak(Box::new(DuckConn::new(&c)));
        DuckStore::new(conn, "x").unwrap().schema_name().to_string()
    };
    for (alias, mode) in [
        ("side", " (READ_ONLY)"),
        ("side", ""),
        (x.as_str(), ""),
        (x.as_str(), " (READ_ONLY)"),
    ] {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(&format!("ATTACH '{}' AS {alias}{mode}", path.display()))
            .unwrap();
        let conn: &dyn SqlConn = Box::leak(Box::new(DuckConn::new(&c)));
        let s = DuckStore::new(conn, &format!("{alias}.x")).unwrap();
        assert_eq!(
            q(&s, names),
            vec![vec!["Alice".to_string()]],
            "{alias}{mode}"
        );
        assert_eq!(q(&s, fts), vec![vec!["Alice".to_string()]], "{alias}{mode}");
        assert_eq!(
            q(&s, hist),
            vec![vec!["false".to_string()], vec!["true".to_string()]],
            "{alias}{mode}"
        );
        s.last_tx().unwrap();
    }
}

/// #414: the reserved tempid "datomic.tx" names the transaction being committed.
#[test]
fn datomic_tx_tempid_names_the_transaction() {
    // 'static, for the tx-function (script::transact) at the end.
    let c: &'static Connection = Box::leak(Box::new(Connection::open_in_memory().unwrap()));
    let s = seeded(c);
    s.transact(
        r#"[{:db/ident :tx/src :db/valueType :db.type/string :db/cardinality :db.cardinality/one}
            {:db/ident :person/tx :db/valueType :db.type/ref :db/cardinality :db.cardinality/one}
            {:db/ident :person/code :db/valueType :db.type/string :db/cardinality :db.cardinality/one
             :db/unique :db.unique/value :db/index true}]"#,
    )
    .expect("schema");
    s.transact(r#"[{:person/name "Alice" :person/code "c1"}]"#)
        .expect("code");
    let before = s.last_tx().unwrap();
    let src = |tx: i64| q(&s, &format!("[:find ?s . :where [{tx} :tx/src ?s]]"));

    // Map form, read back joined to the data.
    let r = s
        .transact(r#"[{:db/id "datomic.tx" :tx/src "import"} {:person/name "Carol"}]"#)
        .expect("map form");
    assert_eq!(r.tempids.get("datomic.tx"), Some(&r.tx_id));
    assert_eq!(src(r.tx_id), vec![vec!["import".to_string()]]);
    assert_eq!(
        q(
            &s,
            "[:find ?s . :where [?e :person/name \"Carol\" ?tx] [?tx :tx/src ?s]]"
        ),
        vec![vec!["import".to_string()]]
    );
    // List form, as a ref value, and through tx-data.
    let r2 = s
        .transact(
            r#"[[:db/add "datomic.tx" :tx/src "list"] [:db/add "d" :person/name "Dan"]
                [:db/add "d" :person/tx "datomic.tx"]]"#,
        )
        .expect("list form");
    assert_eq!(r2.tempids.get("datomic.tx"), Some(&r2.tx_id));
    assert_eq!(
        q(
            &s,
            "[:find ?s . :where [?e :person/name \"Dan\"] [?e :person/tx ?t] [?t :tx/src ?s]]"
        ),
        vec![vec!["list".to_string()]]
    );
    assert_eq!(
        q(
            &s,
            &format!(
                "[:find ?v . :where [(tx-data $ {}) [[?e ?a ?v]]] [?a :db/ident :tx/src]]",
                r2.tx_id
            )
        ),
        vec![vec!["list".to_string()]]
    );
    // Not used: not reported.
    let r3 = s.transact(r#"[{:person/name "Eve"}]"#).unwrap();
    assert!(!r3.tempids.contains_key("datomic.tx"), "{:?}", r3.tempids);

    // As of a transaction before the annotation, it isn't there.
    let as_of = |t| {
        rows(
            s.q(
                "[:find ?s . :where [?e :person/name \"Carol\" ?tx] [?tx :tx/src ?s]]",
                None,
                Some(TemporalBound::AsOf(t)),
            )
            .unwrap()
            .results,
        )
    };
    assert!(as_of(before).is_empty());
    assert_eq!(as_of(r.tx_id), vec![vec!["import".to_string()]]);

    // A value-only tempid beside it still fails (#384).
    let err = s
        .transact(r#"[{:db/id "datomic.tx" :person/friend ["t9"]}]"#)
        .expect_err("t9")
        .to_string();
    assert!(
        err.contains(":db.error/tempid-not-an-entity") && err.contains("\"t9\""),
        "{err}"
    );

    // An explicit :db/txInstant.
    let r4 = s
        .transact(r#"[{:db/id "datomic.tx" :db/txInstant #inst "2017-06-16T00:56:41.257Z"}]"#)
        .expect("txInstant");
    assert_eq!(r4.tx_instant.to_rfc3339(), "2017-06-16T00:56:41.257+00:00");

    // A tx-function returning {:db/id "datomic.tx" ...}.
    let conn: &'static dyn SqlConn = Box::leak(Box::new(DuckConn::new(c)));
    mentat_duckdb_store::script::transact(
        conn,
        "default",
        r#"[{:db/ident :tx/stamp :db/fn "(fn [db who] [{:db/id \"datomic.tx\" :tx/src who}])"}]"#,
    )
    .expect("install");
    let r5 = mentat_duckdb_store::script::transact(conn, "default", r#"[[:tx/stamp "bob"]]"#)
        .expect("tx-fn");
    assert_eq!(src(r5.tx_id), vec![vec!["bob".to_string()]]);
}

/// #414: "datomic.tx" asserting a :db/unique value another entity holds is a unique
/// conflict, as on SQLite and pg_mentat.
#[test]
fn datomic_tx_tempid_unique_conflict() {
    let c = Connection::open_in_memory().unwrap();
    let s = seeded(&c);
    s.transact(
        r#"[{:db/ident :person/code :db/valueType :db.type/string :db/cardinality :db.cardinality/one
             :db/unique :db.unique/value :db/index true}]"#,
    )
    .expect("schema");
    s.transact(r#"[{:person/name "Alice" :person/code "c1"}]"#)
        .expect("code");
    for (tx, attr, value) in [
        (
            r#"[{:db/id "datomic.tx" :person/name "Alice"}]"#,
            ":person/name",
            "\"Alice\"",
        ),
        (
            r#"[{:db/id "datomic.tx" :person/code "c1"}]"#,
            ":person/code",
            "\"c1\"",
        ),
        (
            r#"[{:db/id "datomic.tx" :person/code "n"} {:person/name "P" :person/code "n"}]"#,
            ":person/code",
            "\"n\"",
        ),
    ] {
        let err = s.transact(tx).expect_err(tx).to_string();
        assert!(
            err.contains(":db.error/unique-conflict")
                && err.contains(&format!("'{attr}'"))
                && err.contains(value),
            "{tx}: {err}"
        );
    }
}

/// Moving a :db/unique value from one entity to another in one transaction, as on SQLite and
/// pg_mentat (crates/sqlite/mentat/tests/unique_move.rs): an explicit entid asserting a value
/// another entity holds is a unique conflict, not a silent no-op; retracting it from the holder
/// in the same transaction frees it.
#[test]
fn move_a_unique_value_in_one_transaction() {
    let c = Connection::open_in_memory().unwrap();
    let s = seeded(&c);
    let holders = |v: &str| q(&s, &format!(r#"[:find ?e :where [?e :person/name "{v}"]]"#));
    let r = s
        .transact(r#"[{:db/id "c" :person/age 1} {:db/id "s" :person/name "Jane"}]"#)
        .unwrap();
    let (c_, s_) = (r.tempids["c"], r.tempids["s"]);
    let err = s
        .transact(&format!(r#"[[:db/add {c_} :person/name "Jane"]]"#))
        .expect_err("alone")
        .to_string();
    assert!(err.contains(":db.error/unique-conflict"), "{err}");
    assert_eq!(holders("Jane"), vec![vec![s_.to_string()]]);
    s.transact(&format!(
        r#"[[:db/add {c_} :person/name "Jane"] [:db/retract {s_} :person/name "Jane"]]"#
    ))
    .expect("move");
    assert_eq!(holders("Jane"), vec![vec![c_.to_string()]]);
}

/// A tempid can't take an identity value released in the same transaction, and an upserting
/// tempid keeps its other identity values, as on SQLite (crates/sqlite/mentat/tests/unique_move.rs).
/// Both lost the value.
#[test]
fn identity_values_are_never_dropped() {
    let c = Connection::open_in_memory().unwrap();
    let s = seeded(&c);
    s.transact(
        "[{:db/ident :person/mail :db/valueType :db.type/string :db/cardinality :db.cardinality/one
           :db/unique :db.unique/identity :db/index true}]",
    )
    .unwrap();
    let alice = |s: &DuckStore| q(s, r#"[:find ?e :where [?e :person/name "Alice"]]"#);
    let before = alice(&s);
    let e = &before[0][0];
    for (tx, kind) in [
        (
            format!(
                r#"[[:db/retract {e} :person/name "Alice"] {{:person/name "Alice" :person/age 1}}]"#
            ),
            "AddRetractConflict",
        ),
        (
            format!(r#"[[:db/retractEntity {e}] {{:db/id "x" :person/name "Alice"}}]"#),
            "AddRetractConflict",
        ),
        (
            format!(r#"[[:db/add {e} :person/name "Al"] {{:person/name "Alice" :person/age 1}}]"#),
            "CardinalityOneAddConflict",
        ),
    ] {
        let err = s.transact(&tx).expect_err(&tx).to_string();
        assert!(err.contains(kind), "{tx}: {err}");
        assert_eq!(alice(&s), before, "{tx}");
    }
    s.transact(r#"[{:person/name "Alice" :person/mail "a@x"}]"#)
        .unwrap();
    assert_eq!(
        q(&s, r#"[:find ?e :where [?e :person/mail "a@x"]]"#),
        before
    );
}

/// Tempids that assert one identity value are one entity, also when only one of them names an
/// entity that exists, as on SQLite (crates/sqlite/mentat/tests/unique_move.rs).
#[test]
fn tempids_that_share_a_new_identity_value_are_one_entity() {
    let c = Connection::open_in_memory().unwrap();
    let s = seeded(&c);
    s.transact(
        "[{:db/ident :person/mail :db/valueType :db.type/string :db/cardinality :db.cardinality/one
           :db/unique :db.unique/identity :db/index true}]",
    )
    .unwrap();
    let r = s
        .transact(
            r#"[{:db/id "y" :person/mail "a@x" :person/age 7}
                {:db/id "x" :person/name "Alice" :person/mail "a@x"}]"#,
        )
        .unwrap();
    let alice = q(&s, r#"[:find ?e :where [?e :person/name "Alice"] [?e :person/age 7]]"#);
    assert_eq!(alice, vec![vec![r.tempids["y"].to_string()]]);
    assert_eq!(r.tempids["x"], r.tempids["y"]);
}

/// One transaction can look up identity values of several types.
#[test]
fn identity_values_of_several_types() {
    let c = Connection::open_in_memory().unwrap();
    let s = seeded(&c);
    s.transact(
        r#"[{:db/ident :i/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one
             :db/unique :db.unique/identity :db/index true}
            {:db/ident :i/k :db/valueType :db.type/keyword :db/cardinality :db.cardinality/one
             :db/unique :db.unique/identity :db/index true}
            {:db/ident :i/d :db/valueType :db.type/double :db/cardinality :db.cardinality/one
             :db/unique :db.unique/identity :db/index true}
            {:db/ident :i/u :db/valueType :db.type/uuid :db/cardinality :db.cardinality/one
             :db/unique :db.unique/identity :db/index true}
            {:db/ident :i/r :db/valueType :db.type/ref :db/cardinality :db.cardinality/one}]"#,
    )
    .unwrap();
    let all = r#"{:db/id "x" :person/name "Alice" :i/n 3 :i/k :k/a :i/d 3.0
                  :i/u #uuid "11111111-1111-4111-8111-111111111111"}"#;
    let x = s.transact(&format!("[{all}]")).unwrap().tempids["x"];
    assert_eq!(s.transact(&format!("[{all}]")).unwrap().tempids["x"], x);
    let r = s
        .transact(
            r#"[{:db/id "a" :i/n 3 :i/r [:person/name "Alice"]} {:db/id "b" :i/d 3.0}
                {:db/id "c" :i/k :k/a} [:db/add [:i/n 3] :person/age 5]
                {:db/id "d" :i/u #uuid "11111111-1111-4111-8111-111111111111"}
                {:db/id "new" :i/n 4 :i/d 4.0}]"#,
        )
        .unwrap();
    assert_eq!(["a", "b", "c", "d"].map(|t| r.tempids[t]), [x; 4]);
    assert_ne!(r.tempids["new"], x);
}

/// A transaction that fails after its datoms are written (a unique attribute needs :db/index)
/// leaves nothing, and its id goes to the next one.
#[test]
fn a_failed_transact_leaves_nothing_behind() {
    let c = Connection::open_in_memory().unwrap();
    let s = seeded(&c);
    let ages = |s: &DuckStore| q(s, "[:find ?e ?a :where [?e :person/age ?a]]");
    let (before, last) = (ages(&s), s.last_tx().unwrap());
    s.transact(
        r#"[{:person/name "Alice" :person/age 99}
            {:db/ident :bad/one :db/unique :db.unique/value :db/valueType :db.type/string
             :db/cardinality :db.cardinality/one}]"#,
    )
    .expect_err("invalid attribute");
    assert_eq!((ages(&s), s.last_tx().unwrap()), (before, last));
    let next = s
        .transact(r#"[{:person/name "Alice" :person/age 31}]"#)
        .unwrap();
    assert_eq!(next.tx_id, last + 1);
}
