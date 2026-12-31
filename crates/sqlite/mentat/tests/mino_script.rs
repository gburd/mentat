//! SQLite-backend-specific scripting behaviors that are NOT part of the shared
//! Datomic-model suite (`mentat_script::model_tests`, run in
//! `tests/script_model.rs`): Mentat's honest refusal to run arbitrary Datalog
//! against a historical basis (it has no as-of query rewrite), and the instant
//! OUTPUT path through the as-of `datoms` reconstruction. The portable model
//! behaviors live in the shared suite so both backends prove them once.
//!
//! Only exercised with `--features mino`.
#![cfg(feature = "mino")]

use mentat::script::Interpreter;
use mentat::Queryable;

/// Open an in-memory store, define `:person/name`, and insert Alice.
fn seeded() -> Interpreter {
    let mut it = Interpreter::new();
    it.eval("(def c (mentat.store/open))").unwrap();
    it.eval_to_string(
        "(mentat.store/transact c \
           [{:db/ident :person/name \
             :db/valueType :db.type/string \
             :db/cardinality :db.cardinality/one}])",
    )
    .expect("schema transact failed");
    it.eval_to_string("(mentat.store/transact c [{:person/name \"Alice\"}])")
        .expect("data transact failed");
    it
}

/// SQLite's `datoms` renders the attribute place as a KEYWORD (pg renders it
/// as an entid). This backend-specific tuple shape lives here; the shared model
/// suite asserts only the portable facts (starts with `[`, contains the value).
#[test]
fn datoms_render_the_attribute_as_a_keyword() {
    let mut it = seeded();
    let ds = it
        .eval_to_string("(mentat.store/datoms (mentat.store/db c))")
        .expect("datoms failed");
    assert!(ds.starts_with('['), "datoms: {ds}");
    assert!(ds.contains(":person/name \"Alice\""), "datoms: {ds}");
}

#[test]
fn q_against_as_of_basis_runs_temporal_datalog() {
    let mut it = seeded();
    let basis: i64 = it
        .eval_to_string("(:mentat.store/basis-tx (mentat.store/db c))")
        .unwrap()
        .parse()
        .unwrap();
    it.eval_to_string("(mentat.store/transact c [{:person/name \"Zed\"}])")
        .unwrap();
    // Issue #328: Datalog against an as-of basis runs on that basis (it used to
    // error). It must not silently run against the current basis either: Zed,
    // added after `basis`, is invisible.
    let then = it
        .eval_to_string(&format!(
            "(mentat.store/q (mentat.store/as-of (mentat.store/db c) {basis}) \
               '[:find ?n :where [?e :person/name ?n]])"
        ))
        .expect("q against an as-of basis");
    assert!(then.contains("Alice"), "got: {then}");
    assert!(!then.contains("Zed"), "as-of must hide later facts: {then}");
}

/// The inst/uuid representation the layer emits round-trips through the mino
/// reader/printer: `read_one(pr-str v) == v`. #uuid reads to a real UUID value
/// and prints back as `#uuid "…"`; #inst reads to the
/// `clojure.instant/read-instant-date` constructor form (which re-reads
/// identically). Both round-trip stably.
#[test]
fn inst_and_uuid_representations_round_trip_through_the_reader() {
    use mino_rs::printer::print_str;
    use mino_rs::reader::read_one;
    for lit in [
        r#"#inst "2017-01-01T00:00:00Z""#,
        r#"#uuid "12345678-1234-5678-1234-567812345678""#,
    ] {
        let (v, _) = read_one(lit).expect("read literal");
        let printed = print_str(&v);
        let (v2, _) = read_one(&printed).expect("re-read printed form");
        assert_eq!(
            printed,
            print_str(&v2),
            "pr-str/read-string round-trip must be stable for {lit}"
        );
    }
    let (inst, _) = read_one(r#"#inst "2017-01-01T00:00:00Z""#).unwrap();
    assert_eq!(
        print_str(&inst),
        "(clojure.instant/read-instant-date \"2017-01-01T00:00:00Z\")"
    );
    let (uuid, _) = read_one(r#"#uuid "12345678-1234-5678-1234-567812345678""#).unwrap();
    assert_eq!(
        print_str(&uuid),
        "#uuid \"12345678-1234-5678-1234-567812345678\""
    );
}

/// The instant OUTPUT path is real: an as-of `datoms` reconstruction replays
/// the `transactions` table, which carries the per-tx `:db/txInstant`
/// (instant-typed) datom. It comes out as an instant value: it prints as an
/// `#inst` literal, and `inst?` holds.
#[test]
fn instants_read_from_the_store_are_instants() {
    let mut it = seeded();
    let basis: i64 = it
        .eval_to_string("(:mentat.store/basis-tx (mentat.store/db c))")
        .unwrap()
        .parse()
        .unwrap();
    let ds = it
        .eval_to_string(&format!(
            "(mentat.store/datoms (mentat.store/as-of (mentat.store/db c) {basis}))"
        ))
        .expect("as-of datoms failed");
    assert!(
        ds.contains(":db/txInstant #inst \""),
        "as-of datoms should carry an instant (:db/txInstant): {ds}"
    );
}

/// `with_default_path`: a no-arg `(mentat.store/open)` opens the host-supplied
/// file, so writes persist to it and are visible to a plain `Store::open`.
#[test]
fn with_default_path_makes_no_arg_open_use_that_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("default.db");
    let path = path.to_str().unwrap().to_string();

    let mut it = Interpreter::with_default_path(&path);
    it.eval("(def c (mentat.store/open))").unwrap();
    it.eval_to_string(
        "(mentat.store/transact c [{:db/ident :person/name \
           :db/valueType :db.type/string :db/cardinality :db.cardinality/one}])",
    )
    .unwrap();
    it.eval_to_string("(mentat.store/transact c [{:person/name \"Zed\"}])")
        .unwrap();
    drop(it);

    use mentat::{IntoResult, Queryable};
    let store = mentat::Store::open(&path).unwrap();
    let name = store
        .q_once("[:find ?n . :where [_ :person/name ?n]]", None)
        .into_scalar_result()
        .unwrap()
        .and_then(|b| b.into_string());
    assert_eq!(name.as_deref().map(|s| s.as_str()), Some("Zed"));

    // Plain `new()` is still in-memory: a no-arg open does not see Zed.
    let mut fresh = Interpreter::new();
    fresh.eval("(def c (mentat.store/open))").unwrap();
    let r = fresh
        .eval_to_string(
            "(mentat.store/q (mentat.store/db c) '[:find ?n :where [_ :person/name ?n]])",
        )
        .unwrap_or_default();
    assert!(!r.contains("Zed"), "in-memory store leaked: {r}");
}

/// A script reaches the store its host gave it and in-memory ones. No other
/// file is opened, created or told apart from one that doesn't exist, however
/// its path is written.
#[test]
fn a_script_opens_no_file_but_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let path = |name: &str| dir.path().join(name).display().to_string();
    let (main, other) = (path("main.db"), path("other.db"));
    let mut store = mentat::Store::open(&other).unwrap();
    store
        .transact(
            "[{:db/ident :s/v :db/valueType :db.type/long :db/cardinality :db.cardinality/one}]",
        )
        .unwrap();
    store.transact("[{:s/v 4711}]").unwrap();
    drop(store);
    std::fs::create_dir(path("sub")).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&other, path("link.db")).unwrap();
    let files = || {
        let names = std::fs::read_dir(dir.path()).unwrap();
        let mut names: Vec<_> = names.map(|f| f.unwrap().file_name()).collect();
        names.sort();
        names
    };
    let before = files();

    let paths = [
        other.clone(),
        path("made.db"),
        path("link.db"),
        path("sub/../main.db"),
        path("sub/../other.db"),
        format!("{main} "),
        format!("file:{other}"),
        format!("file:{}?mode=rwc", path("made.db")),
        format!("file://{other}?immutable=1"),
        "file::memory:?cache=shared".into(),
        "other.db".into(),
        "./made.db".into(),
        ".".into(),
        " ".into(),
    ];
    for mut it in [Interpreter::new(), Interpreter::with_default_path(&main)] {
        for path in &paths {
            let err = it
                .eval_to_string(&format!("(mentat.store/open {path:?})"))
                .expect_err(path);
            assert!(err.contains("a script can't open"), "{path}: {err}");
        }
    }
    let err = Interpreter::new().eval(&format!("(mentat.store/open {main:?})"));
    assert!(err.is_err(), "new() has no file of its own");
    assert_eq!(files(), before);

    // Its own store by name, and in-memory ones.
    let mut it = Interpreter::with_default_path(&main);
    let n = it.eval_to_string(&format!(
        "(def named (mentat.store/open {main:?}))
         (mentat.store/transact named
           [{{:db/ident :o/v :db/valueType :db.type/long :db/cardinality :db.cardinality/one}}])
         (mentat.store/transact named [{{:o/v 1}}])
         (map (fn [c] (count (mentat.store/entities (mentat.store/db c) :db/ident)))
              [(mentat.store/open \"\") (mentat.store/open \":memory:\")])
         (count (mentat.store/entities (mentat.store/db (mentat.store/open)) :o/v))"
    ));
    assert_eq!(n.unwrap(), "1");

    // A transaction function has less: only the store it runs on.
    let mut store = mentat::Store::open(&main).unwrap();
    store
        .transact(r#"[{:db/ident :f/open :db/fn "(fn [db p] (mentat.store/open p) [])"}]"#)
        .unwrap();
    let before = files();
    for path in paths.iter().chain([&main, &String::new()]) {
        let err = store.transact(&format!("[[:f/open {path:?}]]"));
        let err = err.expect_err(path).to_string();
        assert!(
            err.contains(":db.error/txfn-store-scope"),
            "{path:?}: {err}"
        );
    }
    assert_eq!(files(), before);
}

/// A transaction that fails while its functions are looked up leaves the store
/// alone. The store used to be swapped for an empty in-memory one meanwhile,
/// and stayed swapped when the parser panicked: later writes returned `Ok` and
/// were lost.
#[test]
fn a_failed_expansion_keeps_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db").display().to_string();
    let mut store = mentat::Store::open(&path).unwrap();
    store
        .transact(
            r#"[{:db/ident :m/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one}
                {:db/ident :fn/f :db/fn "(fn [db] [{:m/n 1}])"}]"#,
        )
        .unwrap();
    store.transact("[[:fn/f] {:m/n 2}]").unwrap();
    for bad in [
        "[[:db/add \"c\" :m/n 9223372036854775808]]",
        "[[:fn/f] [:fn/f 1]]",
        "[[:fn/f]",
    ] {
        store.transact(bad).expect_err(bad);
    }
    store.transact("[{:m/n 3}]").unwrap();
    drop(store);
    let store = mentat::Store::open(&path).unwrap();
    let out = store
        .q_once("[:find [?n ...] :where [_ :m/n ?n]]", None)
        .unwrap();
    assert_eq!(out.into_coll().unwrap().len(), 3);
}
