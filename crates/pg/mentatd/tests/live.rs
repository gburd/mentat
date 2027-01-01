//! Tests against a PostgreSQL server that has pg_mentat available:
//!
//!   DATABASE_URL=postgresql://... cargo test -p mentatd --test live -- --ignored
//!
//! The database must have the extension installed and the role must be allowed
//! to create stores. Each test works in a store of its own.

mod helpers;
use helpers::TestServer;
use reqwest::{Method, StatusCode};

/// A server and a store with two people in it.
struct Fixture {
    server: TestServer,
    store: String,
}

impl Fixture {
    async fn new() -> Self {
        let server = TestServer::start().await;
        let store = format!("t{}", uuid::Uuid::new_v4().simple());
        let f = Self { server, store };
        assert_eq!(f.raw(&f.named(":create-db", "")).await, "{:result true}");
        f.ok(
            ":transact",
            "{:tx-data [
              {:db/ident :p/name :db/valueType :db.type/string :db/cardinality :db.cardinality/one
               :db/unique :db.unique/identity}
              {:db/ident :p/age :db/valueType :db.type/long :db/cardinality :db.cardinality/one}
              {:db/ident :p/score :db/valueType :db.type/double :db/cardinality :db.cardinality/one}
              {:db/ident :p/kind :db/valueType :db.type/keyword :db/cardinality :db.cardinality/one}
              {:db/ident :p/born :db/valueType :db.type/instant :db/cardinality :db.cardinality/one}
              {:db/ident :p/uid :db/valueType :db.type/uuid :db/cardinality :db.cardinality/one}
              {:db/ident :p/key :db/valueType :db.type/bytes :db/cardinality :db.cardinality/one}
              {:db/ident :p/friend :db/valueType :db.type/ref :db/cardinality :db.cardinality/many}]}",
        )
        .await;
        f.ok(
            ":transact",
            r#"{:tx-data [
              {:db/id "a" :p/name "Alice" :p/age 30 :p/score 2.0 :p/kind :kind/x
               :p/born #inst "1969-12-31T23:59:59.500Z"
               :p/uid #uuid "550e8400-e29b-41d4-a716-446655440000" :p/key #bytes "00ff"}
              {:db/id "b" :p/name "Bob" :p/age 9 :p/friend "a"}]}"#,
        )
        .await;
        f
    }

    fn named(&self, op: &str, args: &str) -> String {
        let args = args.trim();
        let args = args.strip_prefix('{').unwrap_or("}");
        format!("{{:op {op} :args {{:db-name \"{}\" {args}}}", self.store)
    }

    /// The EDN reply to an EDN request.
    async fn raw(&self, request: &str) -> String {
        let reply = self
            .server
            .client
            .request(Method::POST, "/")
            .header("content-type", "application/edn")
            .body(request.to_string())
            .send()
            .await
            .expect("no reply");
        assert_eq!(reply.status(), StatusCode::OK);
        reply.text().await.unwrap()
    }

    /// The result of an operation on this store.
    async fn ok(&self, op: &str, args: &str) -> String {
        let reply = self.raw(&self.named(op, args)).await;
        let result = reply.strip_prefix("{:result ");
        let result = result.unwrap_or_else(|| panic!("{op} {args}\n{reply}"));
        result.strip_suffix('}').unwrap().to_string()
    }

    /// The error an operation on this store gives.
    async fn err(&self, op: &str, args: &str) -> String {
        let reply = self.raw(&self.named(op, args)).await;
        assert!(reply.starts_with("{:error "), "{op} {args}\n{reply}");
        reply
    }

    async fn query(&self, query: &str, args: &str) -> String {
        self.ok(":q", &format!("{{:query {query} :args {args}}}"))
            .await
    }

    async fn basis_t(&self) -> i64 {
        self.ok(":basis-t", "{}").await.parse().unwrap()
    }

    async fn id_of(&self, name: &str) -> i64 {
        let query = "[:find ?e . :in ?n :where [?e :p/name ?n]]";
        self.query(query, &format!("[{name:?}]"))
            .await
            .parse()
            .unwrap()
    }
}

#[tokio::test]
#[ignore = "requires live PostgreSQL"]
async fn every_find_spec() {
    let f = Fixture::new().await;
    let where_ = ":where [?e :p/name ?n] [?e :p/age ?a] :order (asc ?a)]";
    for (find, expected) in [
        ("[:find ?n ?a", r#"[["Bob" 9] ["Alice" 30]]"#),
        ("[:find [?n ...]", r#"["Bob" "Alice"]"#),
        ("[:find [?n ?a]", r#"["Bob" 9]"#),
        ("[:find ?n .", r#""Bob""#),
        ("[:find (count ?e) .", "2"),
        ("[:find (count ?e)", "[[2]]"),
    ] {
        let query = match find.contains("count") {
            true => format!("{find} :where [?e :p/name _]]"),
            false => format!("{find} {where_}"),
        };
        assert_eq!(f.query(&query, "[]").await, expected, "{find}");
    }
}

#[tokio::test]
#[ignore = "requires live PostgreSQL"]
async fn query_inputs_match_values_of_every_type() {
    let f = Fixture::new().await;
    for (attribute, input) in [
        (":p/name", r#""Alice""#),
        (":p/age", "30"),
        (":p/score", "2.0"),
        (":p/kind", ":kind/x"),
        (":p/born", r#"#inst "1969-12-31T23:59:59.500Z""#),
        (":p/uid", r#"#uuid "550e8400-e29b-41d4-a716-446655440000""#),
        (":p/key", r#"#bytes "00ff""#),
    ] {
        let query = format!("[:find [?n ...] :in $ ?v :where [?e {attribute} ?v] [?e :p/name ?n]]");
        assert_eq!(
            f.query(&query, &format!("[{input}]")).await,
            r#"["Alice"]"#,
            "{attribute}"
        );
        // And the value reads back as it was written.
        let query = format!("[:find ?v . :where [?e :p/name \"Alice\"] [?e {attribute} ?v]]");
        assert_eq!(f.query(&query, "[]").await, input);
    }
    let collection =
        "[:find [?a ...] :in [?n ...] :where [?e :p/name ?n] [?e :p/age ?a] :order ?a]";
    assert_eq!(f.query(collection, r#"[["Alice" "Bob"]]"#).await, "[9 30]");
    let relation = "[:find ?n . :in [[?n ?a]] :where [?e :p/name ?n] [?e :p/age ?a]]";
    let rows = r#"[[["Alice" 9] ["Bob" 9]]]"#;
    assert_eq!(f.query(relation, rows).await, r#""Bob""#);
}

/// The same query, before and after a write through mentatd and one that goes
/// around it.
#[tokio::test]
#[ignore = "requires live PostgreSQL"]
async fn reads_see_every_committed_write() {
    let f = Fixture::new().await;
    let names = "[:find [?n ...] :where [_ :p/name ?n] :order ?n]";
    assert_eq!(f.query(names, "[]").await, r#"["Alice" "Bob"]"#);
    f.ok(":transact", r#"{:tx-data [{:p/name "Carol"}]}"#).await;
    assert_eq!(f.query(names, "[]").await, r#"["Alice" "Bob" "Carol"]"#);

    let other = TestServer::start().await;
    let request = f.named(":transact", r#"{:tx-data [{:p/name "Dave"}]}"#);
    let post = other.client.request(Method::POST, "/");
    let post = post.header("content-type", "application/edn").body(request);
    assert!(post.send().await.unwrap().status().is_success());
    let all = r#"["Alice" "Bob" "Carol" "Dave"]"#;
    assert_eq!(f.query(names, "[]").await, all);
}

#[tokio::test]
#[ignore = "requires live PostgreSQL"]
async fn limit_offset_and_timeout() {
    let f = Fixture::new().await;
    let names = "[:find [?n ...] :where [_ :p/name ?n] :order ?n]";
    let page = format!("{{:query {names} :limit 1 :offset 1}}");
    assert_eq!(f.ok(":q", &page).await, r#"["Bob"]"#);

    f.ok(
        ":transact",
        &format!(
            "{{:tx-data [{}]}}",
            (0..2000)
                .map(|i| format!("{{:p/age {i}}}"))
                .collect::<String>()
        ),
    )
    .await;
    let slow = "[:find (count ?a) . :where [?a :p/age _] [?b :p/age _] [?c :p/age _]]";
    let error = f
        .err(":q", &format!("{{:query {slow} :timeout 300}}"))
        .await;
    assert!(
        error.contains(":cognitect.anomalies/interrupted"),
        "{error}"
    );
}

#[tokio::test]
#[ignore = "requires live PostgreSQL"]
async fn time_travel() {
    let f = Fixture::new().await;
    let t = f.basis_t().await;
    let db = f.ok(":db", "{}").await;
    let id = format!("{}@{t}", f.store);
    assert!(db.contains(&format!(":db-id {id:?}")), "{db}");
    f.ok(
        ":transact",
        r#"{:tx-data [[:db/add [:p/name "Bob"] :p/age 10]]}"#,
    )
    .await;

    let age = "[:find ?a . :where [?e :p/name \"Bob\"] [?e :p/age ?a]]";
    assert_eq!(f.query(age, "[]").await, "10");
    let at = |rest: String| format!("{{:query {age} {rest}}}");
    assert_eq!(f.ok(":as-of", &at(format!(":t {t}"))).await, "9");
    // A database value needs no store name, and never expires.
    let request = format!("{{:op :q :args {{:query {age} :db-id {id:?}}}}}");
    assert_eq!(f.raw(&request).await, "{:result 9}");

    let bob = f.id_of("Bob").await;
    let pull = format!("{{:pattern [:p/age] :entity-id {bob} :db-id {id:?}}}");
    let pulled = f.ok(":pull", &pull).await;
    assert!(pulled.contains(":p/age 9"), "{pulled}");

    let history = format!("[:find ?a ?op :where [{bob} :p/age ?a _ ?op] :order ?a ?op]");
    assert_eq!(
        f.ok(":history", &format!("{{:query {history}}}")).await,
        "[[9 false] [9 true] [10 true]]"
    );
    let since = format!("{{:query [:find [?a ...] :where [_ :p/age ?a]] :t {t}}}");
    assert_eq!(f.ok(":since", &since).await, "[10]");
}

#[tokio::test]
#[ignore = "requires live PostgreSQL"]
async fn transaction_reports_and_with() {
    let f = Fixture::new().await;
    let t = f.basis_t().await;
    let speculative = f
        .ok(":with", r#"{:tx-data [{:db/id "n" :p/name "Spec"}]}"#)
        .await;
    assert!(speculative.contains(r#""Spec""#), "{speculative}");
    assert!(speculative.contains(r#":tempids {"n" "#), "{speculative}");
    assert_eq!(f.basis_t().await, t);

    let report = f
        .ok(":transact", r#"{:tx-data [{:p/name ":) \"q\" \\"}]}"#)
        .await;
    let before = format!("{{:db-before {{:basis-t {t}}} :db-after {{:basis-t ");
    assert!(report.starts_with(&before), "{report}");
    assert!(report.contains(r#"":) \"q\" \\""#), "{report}");
}

#[tokio::test]
#[ignore = "requires live PostgreSQL"]
async fn datoms_and_index_range() {
    let f = Fixture::new().await;
    f.ok(
        ":transact",
        r#"{:tx-data [[:db/add [:p/name "Bob"] :p/age 100]]}"#,
    )
    .await;
    let (alice, bob) = (f.id_of("Alice").await, f.id_of("Bob").await);
    let age = f.ok(":entid", "{:ident :p/age}").await;
    let t = f.basis_t().await;
    let bobs = format!("[{bob} {age} 100 {t} true]");

    // Only the current value, not the one it replaced.
    let datoms = |index: &str, parts: String| format!("{{:index {index} :components [{parts}]}}");
    for (index, parts) in [
        (":eavt", format!("{bob} :p/age")),
        (":aevt", format!(":p/age {bob}")),
        (":avet", ":p/age 100".to_string()),
    ] {
        let found = f.ok(":datoms", &datoms(index, parts)).await;
        assert_eq!(found, format!("[{bobs}]"), "{index}");
    }
    let refs = f.ok(":datoms", &datoms(":vaet", alice.to_string())).await;
    assert!(refs.starts_with(&format!("[[{bob} ")), "{refs}");
    let unknown = datoms(":aevt", ":p/agee".to_string());
    assert!(f.err(":datoms", &unknown).await.contains(":p/agee"));

    // Numbers compare as numbers, and the end is exclusive.
    for (range, count) in [
        (":start 5 :end 100", 1),
        (":start 5 :end 101", 2),
        (":start 31", 1),
        ("", 2),
        (":limit 1", 1),
    ] {
        let args = format!("{{:attrid :p/age {range}}}");
        let found = f.ok(":index-range", &args).await;
        assert_eq!(found.matches(" true]").count(), count, "{range}: {found}");
    }
}

#[tokio::test]
#[ignore = "requires live PostgreSQL"]
async fn tx_range_pull_many_idents_and_stats() {
    let f = Fixture::new().await;
    let t = f.basis_t().await;
    let log = f.ok(":tx-range", &format!("{{:start {t}}}")).await;
    assert!(log.starts_with(&format!("[{{:t {t} :data [[")), "{log}");
    assert_eq!(log.matches(":data").count(), 1);
    let before = f.ok(":tx-range", &format!("{{:end {t}}}")).await;
    assert!(!before.contains(&format!(":t {t} ")), "{before}");

    let (alice, bob) = (f.id_of("Alice").await, f.id_of("Bob").await);
    let args = format!("{{:pattern [:p/name] :entity-ids [{bob} {alice}]}}");
    let people = f.ok(":pull-many", &args).await;
    assert!(people.find("Bob") < people.find("Alice"), "{people}");

    let age = f.ok(":entid", "{:ident \":p/age\"}").await;
    let ident = f.ok(":ident", &format!("{{:entid {age}}}")).await;
    assert_eq!(ident, ":p/age");
    assert!(f
        .err(":entid", "{:ident :no/such}")
        .await
        .contains(":cognitect.anomalies/not-found"));
    let stats = f.ok(":db-stats", "{}").await;
    assert!(stats.contains(&format!(":basis-t {t}")), "{stats}");
}

#[tokio::test]
#[ignore = "requires live PostgreSQL"]
async fn databases_are_stores() {
    let f = Fixture::new().await;
    assert_eq!(f.raw(&f.named(":create-db", "")).await, "{:result false}");
    let stores = f.raw("{:op :list-dbs}").await;
    assert!(stores.contains(&f.store) && stores.contains("\"default\""));

    let connected = f.ok(":connect", "{}").await;
    let id = connected.split('"').nth(1).unwrap();
    assert!(id.starts_with(&f.store), "{connected}");
    let names = "[:find (count ?e) . :where [?e :p/name _]]";
    let request = format!("{{:op :q :args {{:query {names} :connection-id {id:?}}}}}");
    assert_eq!(f.raw(&request).await, "{:result 2}");

    assert_eq!(f.raw(&f.named(":delete-db", "")).await, "{:result true}");
    assert_eq!(f.raw(&f.named(":delete-db", "")).await, "{:result false}");
    for (op, args) in [
        (":connect", "{}"),
        (":basis-t", "{}"),
        (":q", "{:query [:find ?e :where [?e :db/ident _]]}"),
        (":transact", "{:tx-data []}"),
    ] {
        let error = f.err(op, args).await;
        assert!(error.contains(":cognitect.anomalies/not-found"), "{error}");
    }
    let bad = f.raw(r#"{:op :create-db :args {:db-name "a; b"}}"#).await;
    assert!(bad.contains(":db.error/invalid-store-name"), "{bad}");
}

#[tokio::test]
#[ignore = "requires live PostgreSQL"]
async fn a_bad_request_says_what_is_wrong_and_blocks_nobody() {
    let f = Fixture::new().await;
    for _ in 0..60 {
        let error = f
            .err(":q", "{:query [:find ?e :where [?e :p/nmae _]]}")
            .await;
        assert!(error.contains(":cognitect.anomalies/incorrect"), "{error}");
        assert!(error.contains(":p/nmae"), "{error}");
    }
    let taken = r#"{:tx-data [[:db/add [:p/name "Bob"] :p/name "Alice"]]}"#;
    let error = f.err(":transact", taken).await;
    assert!(error.contains(":db.error/unique-conflict"), "{error}");
    f.basis_t().await;
}

/// Concurrent increments: a conflict is retried, and none is lost.
#[tokio::test]
#[ignore = "requires live PostgreSQL"]
async fn concurrent_transactions() {
    let f = std::sync::Arc::new(Fixture::new().await);
    let writers = (0..20).map(|i| {
        let f = f.clone();
        tokio::spawn(async move {
            let tx = format!("{{:tx-data [{{:p/name \"w{i}\" :p/friend [:p/name \"Alice\"]}}]}}");
            f.ok(":transact", &tx).await;
        })
    });
    for writer in writers.collect::<Vec<_>>() {
        writer.await.unwrap();
    }
    let friends = "[:find (count ?e) . :where [?e :p/friend ?a] [?a :p/name \"Alice\"]]";
    assert_eq!(f.query(friends, "[]").await, "21");
}

#[tokio::test]
#[ignore = "requires live PostgreSQL"]
async fn transit_over_http_and_streaming() {
    let f = Fixture::new().await;
    let query = "[:find ?n ?u :in $ ?a :where [?e :p/age ?a] [?e :p/name ?n] [?e :p/uid ?u]]";
    // `^2` is the cache code for the second `~:args`.
    let body = format!(
        r#"["^ ","~:op","~:q","~:request-id","r1","~:args",["^ ","~:db-name","{}","~:query","{query}","^2",[30]]]"#,
        f.store
    );
    let post = f.server.client.request(Method::POST, "/api/query");
    let post = post.header("content-type", "application/transit+json");
    let reply = post.body(body).send().await.unwrap();
    assert_eq!(reply.headers()["content-type"], "application/transit+json");
    assert_eq!(
        reply.text().await.unwrap(),
        r#"["^ ","~:result",[["Alice","~u550e8400-e29b-41d4-a716-446655440000"]],"~:request-id","r1"]"#
    );

    let names = "{:query [:find ?n :in ?a :where [?e :p/age ?a] [?e :p/name ?n]] :args [9]}";
    let post = f.server.client.request(Method::POST, "/stream/query");
    let post = post.header("content-type", "application/edn");
    let events = post.body(f.named(":q", names)).send().await.unwrap();
    assert_eq!(
        events.text().await.unwrap(),
        "event: columns\ndata: {:result [\"?n\"]}\n\n\
         event: batch\ndata: {:result [[\"Bob\"]]}\n\n\
         event: done\ndata: {:result {:total-rows 1 :batches 1}}\n\n"
    );
}

/// Functions and operators in another schema of the role's search_path, whose
/// argument types match better than the built-in ones, must not run.
#[tokio::test]
#[ignore = "requires live PostgreSQL"]
async fn only_the_built_in_functions_run() {
    let mut f = Fixture::new().await;
    let decoys = format!("decoys_{}", f.store);
    let config = mentatd::config::Config::from_env();
    let pool = mentatd::pool::create_pool(&config.database, std::time::Duration::from_secs(9));
    let client = pool.unwrap().get().await.unwrap();
    let mut sql = format!("CREATE SCHEMA {decoys}; SET search_path = {decoys};");
    let fails = "language plpgsql as $$ begin raise exception 'a decoy ran'; end $$;";
    for signature in [
        "to_jsonb(bigint) returns jsonb",
        "to_jsonb(boolean) returns jsonb",
        "jsonb_build_object(text, text, text, double precision) returns jsonb",
        "jsonb_build_object(text, text, text, bigint) returns jsonb",
        "jsonb_build_object(text, text, text, text) returns jsonb",
        "jsonb_build_object(text, text, text, uuid) returns jsonb",
        "to_timestamp(bigint) returns timestamptz",
        "ltrim(text, \"char\") returns text",
        "quote_ident(name) returns text",
        "q(text, text, text) returns jsonb",
        "q(text, text, jsonb) returns jsonb",
        "t(text, text) returns text",
        "\"with\"(text, text) returns text",
        "pull(text, text, bigint, jsonb) returns jsonb",
        "create_store(text) returns text",
        "create_store(text, text) returns text",
        "drop_store(text) returns text",
        "big(bigint, integer) returns bigint",
        "span(bigint, interval) returns interval",
    ] {
        sql += &format!("create function {signature} {fails}");
    }
    for (op, right, function) in [
        ("%", "integer", "big"),
        ("*", "integer", "big"),
        ("/", "integer", "big"),
        ("*", "interval", "span"),
    ] {
        sql += &format!(
            "create operator {op} (leftarg = bigint, rightarg = {right}, function = {function});"
        );
    }
    client.batch_execute(&sql).await.unwrap();

    f.server = TestServer::start_with(|c| {
        let url = &mut c.database.connection_string;
        *url += &match (url.contains("://"), url.contains('?')) {
            (false, _) => format!(" options='-csearch_path={decoys},public'"),
            (true, true) => format!("&options=-csearch_path%3D{decoys},public"),
            (true, false) => format!("?options=-csearch_path%3D{decoys},public"),
        };
    })
    .await;
    let alice = f.id_of("Alice").await;
    for (op, args) in [
        (":tx-range", "{}".to_string()),
        (":datoms", "{:index :eavt}".to_string()),
        (
            ":index-range",
            r#"{:attrid :p/born :start #inst "1960-01-01T00:00:00Z"}"#.to_string(),
        ),
        (
            ":datoms",
            "{:index :avet :components [:p/kind :kind/x]}".to_string(),
        ),
        (":pull", format!("{{:pattern [*] :entity-id {alice}}}")),
        (":transact", r#"{:tx-data [{:p/name "Eve"}]}"#.to_string()),
        (":with", r#"{:tx-data [{:p/name "Mallory"}]}"#.to_string()),
        (":db-stats", "{}".to_string()),
        (":delete-db", "{}".to_string()),
        (":create-db", "{}".to_string()),
    ] {
        f.ok(op, &args).await;
    }
    let drop = format!("DROP SCHEMA {decoys} CASCADE");
    client.batch_execute(&drop).await.unwrap();
}

#[tokio::test]
#[ignore = "requires live PostgreSQL"]
async fn a_db_id_where_it_has_no_meaning_is_refused() {
    let f = Fixture::new().await;
    let id = format!("{}@{}", f.store, f.basis_t().await);
    for (op, args) in [
        (":transact", "{:tx-data []}"),
        (":with", "{:tx-data []}"),
        (":datoms", "{:index :eavt}"),
        (":tx-range", "{}"),
        (":basis-t", "{}"),
    ] {
        let args = args.strip_prefix('{').unwrap();
        let request = format!("{{:op {op} :args {{:db-id {id:?} {args}}}");
        let reply = f.raw(&request).await;
        assert!(reply.contains(":db-id works with"), "{op}: {reply}");
    }
}

/// serde_json can't read a reply this deep.
#[tokio::test]
#[ignore = "requires live PostgreSQL"]
async fn a_reply_that_is_too_deep_is_an_error() {
    let f = Fixture::new().await;
    let chain: String = (0..140)
        .map(|i| {
            format!(
                "{{:db/id \"n{i}\" :p/name \"n{i}\" :p/friend \"n{}\"}}",
                i + 1
            )
        })
        .collect();
    let tx = format!("{{:tx-data [{chain} {{:db/id \"n140\" :p/name \"n140\"}}]}}");
    f.ok(":transact", &tx).await;
    let start = f.id_of("n0").await;
    let pull = |depth| format!("{{:pattern [{{:p/friend {depth}}}] :entity-id {start}}}");
    f.ok(":pull", &pull(20)).await;
    let error = f.err(":pull", &pull(139)).await;
    assert!(error.contains("recursion limit"), "{error}");
}

/// One time limit for all entities of a `:pull-many`.
#[tokio::test]
#[ignore = "requires live PostgreSQL"]
async fn pull_many_has_one_time_limit() {
    let mut f = Fixture::new().await;
    f.server = TestServer::start_with(|c| c.server.timeout = 1).await;
    let alice = f.id_of("Alice").await.to_string();
    let args = format!(
        "{{:pattern [*] :entity-ids [{}]}}",
        vec![alice; 200_000].join(" ")
    );
    let start = std::time::Instant::now();
    let error = f.err(":pull-many", &args).await;
    assert!(
        error.contains(":cognitect.anomalies/interrupted"),
        "{error}"
    );
    assert!(start.elapsed().as_secs() < 5, "{:?}", start.elapsed());
}

/// Every double comes back as it was sent, in both directions and all formats.
#[tokio::test]
#[ignore = "requires live PostgreSQL"]
async fn doubles_keep_every_digit() {
    let f = Fixture::new().await;
    // serde_json's fast parser gets the last digit of these wrong.
    let doubles = [
        "0.9073038322028689",
        "0.9538142134665243",
        "1.7976931348623157e308",
    ];
    let post = |body: String| {
        let request = f.server.client.request(Method::POST, "/");
        let request = request
            .header("content-type", "application/transit+json")
            .body(body);
        async { request.send().await.unwrap().text().await.unwrap() }
    };
    for d in doubles {
        let store = &f.store;
        let tx = format!(
            r#"["^ ","~:op","~:transact","~:args",["^ ","~:db-name","{store}","~:tx-data",[["~:db/add",["~:p/name","Bob"],"~:p/score",{d}]]]]"#
        );
        let report = post(tx).await;
        assert!(report.contains("~:result"), "{report}");
        let score = "[:find ?s . :where [?e :p/name \"Bob\"] [?e :p/score ?s]]";
        assert_eq!(f.query(score, "[]").await, d);
        let holder = "[:find ?n . :in ?s :where [?e :p/score ?s] [?e :p/name ?n]]";
        assert_eq!(f.query(holder, &format!("[{d}]")).await, "\"Bob\"", "{d}");
    }
}

/// The program itself, on a port of its own.
struct Program {
    process: std::process::Child,
    port: u16,
}

impl Program {
    async fn start(host: &str) -> Self {
        let port = {
            let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            free.local_addr().unwrap().port()
        };
        let process = std::process::Command::new(env!("CARGO_BIN_EXE_mentatd"))
            .env("MENTATD_HOST", host)
            .env("MENTATD_PORT", port.to_string())
            .env("RUST_LOG", "warn")
            .spawn()
            .unwrap();
        let program = Self { process, port };
        for _ in 0..100 {
            if program.connect(host).is_ok() {
                return program;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("mentatd doesn't listen on {host}");
    }

    fn connect(&self, host: &str) -> std::io::Result<std::net::TcpStream> {
        std::net::TcpStream::connect((host.trim_matches(['[', ']']), self.port))
    }

    /// Seconds from SIGTERM to the end.
    async fn stop(mut self) -> u64 {
        let pid = self.process.id().to_string();
        let start = std::time::Instant::now();
        let kill = std::process::Command::new("kill").arg(pid).status();
        assert!(kill.unwrap().success());
        while self.process.try_wait().unwrap().is_none() {
            if start.elapsed().as_secs() > 20 {
                self.process.kill().unwrap();
                panic!("still running");
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        start.elapsed().as_secs()
    }
}

#[tokio::test]
#[ignore = "requires live PostgreSQL"]
async fn it_stops_even_if_a_client_never_finishes_its_request() {
    use std::io::Write;
    assert!(Program::start("127.0.0.1").await.stop().await < 3);

    let program = Program::start("127.0.0.1").await;
    let mut client = program.connect("127.0.0.1").unwrap();
    client
        .write_all(b"POST / HTTP/1.1\r\nhost: x\r\ncontent-length: 9\r\n\r\n{")
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(program.stop().await < 12);
    drop(client);
}

#[tokio::test]
#[ignore = "requires live PostgreSQL"]
async fn an_ipv6_address_can_have_brackets() {
    for host in ["::1", "[::1]"] {
        Program::start(host).await.stop().await;
    }
}
