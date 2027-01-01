// mentat.query_timeout_ms stops the statement that runs the query, and no
// limit of a query outlives it. The timeout used to be a SET LOCAL
// statement_timeout, which has no effect on the running statement and stayed
// for the rest of the transaction, over the caller's own.

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    /// Run `sql` as the work of a query of its own, which does not notice a
    /// timeout before it ends if `sql` is `spin` or `spin and fail`.
    #[pg_extern]
    fn ql_as_query(sql: &str) -> Result<i32, Box<dyn std::error::Error + Send + Sync>> {
        crate::functions::limits::run(|| {
            if sql.starts_with("spin") {
                let start = std::time::Instant::now();
                while start.elapsed().as_millis() < 300 {}
                if sql != "spin" {
                    pgrx::error!("failed late");
                }
                return Ok(1);
            }
            Spi::run(sql)?;
            Ok(1)
        })
    }

    /// 300 entities; `SLOW` joins them four times, which takes minutes.
    const SLOW: &str = "[:find (count ?v) . :where [_ :ql/n ?v] [_ :ql/n ?b] [_ :ql/n ?c] \
                        [_ :ql/n ?d] [(+ ?b ?c) ?x] [(< ?x ?d)]]";

    fn setup() {
        crate::ensure_extension_loaded();
        Spi::run("SELECT bootstrap_schema()").expect("bootstrap_schema failed");
        Spi::run(
            "SELECT edn_t('[{:db/ident :ql/n :db/valueType :db.type/long \
             :db/cardinality :db.cardinality/one}]')",
        )
        .expect("schema");
        Spi::run(
            "SELECT edn_t('[' || string_agg('{:ql/n ' || i || '}', ' ') || ']') \
             FROM generate_series(1, 300) i",
        )
        .expect("data");
        // Runs `stmt` in a subtransaction: its SQLSTATE, message and hint, or ''.
        Spi::run(
            "CREATE FUNCTION pg_temp.try(stmt TEXT) RETURNS TEXT LANGUAGE plpgsql AS $$
             DECLARE h TEXT;
             BEGIN
               EXECUTE stmt;
               RETURN '';
             EXCEPTION WHEN query_canceled OR others THEN
               GET STACKED DIAGNOSTICS h = PG_EXCEPTION_HINT;
               RETURN SQLSTATE || ' ' || SQLERRM || ' ' || h;
             END $$",
        )
        .expect("try");
    }

    fn text(sql: &str) -> String {
        Spi::get_one::<String>(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
            .unwrap_or_default()
    }

    fn attempt(stmt: &str) -> String {
        text(&format!(
            "SELECT pg_temp.try('{}')",
            stmt.replace('\'', "''")
        ))
    }

    #[pg_test]
    fn query_timeout_stops_the_running_statement() {
        setup();
        Spi::run("SET LOCAL mentat.query_timeout_ms = 200").expect("guc");
        // Any number: a rule that counts up for ever.
        let endless = "[:find (max ?n) . :rules [[(n ?x) [(ground 1) ?x]] \
                       [(n ?y) (n ?x) [(+ ?x 1) ?y]]] :where (n ?n)]";
        for query in [SLOW, endless] {
            for call in [
                format!("SELECT edn_q('{query}', '{{}}')"),
                format!("SELECT * FROM edn_q_rows('{query}', '{{}}')"),
            ] {
                let start = std::time::Instant::now();
                let err = attempt(&call);
                assert!(
                    err.starts_with("57014 :db.error/query-timeout"),
                    "{call}: {err}"
                );
                assert!(
                    err.contains("SET LOCAL mentat.query_timeout_ms = 2000"),
                    "{err}"
                );
                assert!(
                    start.elapsed().as_secs() < 20,
                    "{call}: {:?}",
                    start.elapsed()
                );
            }
        }
    }

    /// The rows of a :find with many columns are found long before they are read.
    #[pg_test]
    fn query_timeout_stops_reading_wide_rows() {
        setup();
        Spi::run("SET LOCAL mentat.query_timeout_ms = 200").expect("guc");
        // Entities, so that PostgreSQL has nothing to sort: that it can stop.
        let query = format!(
            "[:find {} :where [?a :ql/n _] [?b :ql/n _]]",
            "?a ?b ".repeat(50)
        );
        let start = std::time::Instant::now();
        let err = attempt(&format!("SELECT edn_q('{query}', '{{}}')"));
        assert!(err.starts_with("57014 :db.error/query-timeout"), "{err}");
        assert!(start.elapsed().as_secs() < 3, "{:?}", start.elapsed());
    }

    /// The limits are for answers. A view has all of its rows, however long that
    /// takes: a write to the store refreshes some, and so does pg_restore.
    #[pg_test]
    fn views_have_no_limits() {
        setup();
        // The trigger of an on_write view locks its store's tables, so a store
        // of its own keeps this test out of the way of others.
        Spi::run("SELECT create_store('ql_s')").expect("store");
        schema(&[("ql/n", "long")]);
        entities(1..301, |i| format!(":ql/n {i}"));
        let query = "[:find ?v :where [_ :ql/n ?v] [_ :ql/n ?b] [(+ ?v ?b) ?x] [(> ?x 5)]]";
        // The trigger of an on_write view needs PostgreSQL 14.
        let (policy, refresh) = if cfg!(feature = "pg13") {
            ("manual", "SELECT refresh('ql_s', 'ql_written')")
        } else {
            ("on_write", "SELECT 1")
        };
        let call = format!("SELECT edn_q('{query}', '{{}}')");
        Spi::run("SET LOCAL mentat.max_result_rows = 299").expect("guc");
        assert!(attempt(&call).contains(":db.error/result-limit-exceeded"));
        Spi::run("SET LOCAL mentat.query_timeout_ms = 1").expect("guc");
        assert!(attempt(&call).starts_with("57014 :db.error/query-timeout"));
        for stmt in [
            format!("SELECT mentat.create_datalog_view('ql_view', '{query}')"),
            format!("SELECT mentat.create_datalog_materialized_view('ql_mat', '{query}')"),
            "REFRESH MATERIALIZED VIEW ql_mat".to_string(),
            format!("SELECT materialize('ql_s', 'ql_written', '{query}', '{policy}')"),
            "SELECT t('ql_s', '[{:ql/n 1000}]')".to_string(),
            refresh.to_string(),
        ] {
            assert_eq!(attempt(&stmt), "", "{stmt}");
        }
        for (rows, want) in [
            ("ql_view", "300"),
            ("ql_mat", "300"),
            ("mentat_ql_s.ql_written", "301"),
            (&format!("mentat_query_view('{query}', '{{}}')"), "300"),
            (
                &format!("mentat_query_view_store('ql_s', '{query}', '{{}}')"),
                "301",
            ),
        ] {
            let count = format!("SELECT count(*)::text FROM {rows}");
            assert_eq!(text(&count), want, "{rows}");
        }
    }

    /// The time counts from the text of the query: a large one can take long to
    /// compile and plan, and a pull to put together.
    #[pg_test]
    fn query_timeout_covers_compiling_and_pulls() {
        setup();
        Spi::run(
            "SELECT edn_t('[{:db/ident :ql/next :db/valueType :db.type/ref \
             :db/cardinality :db.cardinality/many}]')",
        )
        .expect("schema");
        // Two ways on from each of 17 steps.
        Spi::run(
            "SELECT edn_t('[' || string_agg(format('[:db/add \"s%s%s\" :ql/next \"s%s%s\"]', \
             i, a, i + 1, b), ' ') || ' [:db/add \"s1a\" :ql/n 1000] [:db/add \"s18a\" :ql/n 1] [:db/add \"s18b\" :ql/n 2]]') \
             FROM generate_series(1, 17) i, unnest('{a,b}'::text[]) a, unnest('{a,b}'::text[]) b",
        )
        .expect("graph");
        let first = Spi::get_one::<i64>(
            "SELECT (edn_q('[:find ?e . :where [?e :ql/n 1000]]', '{}')->>'result')::bigint",
        )
        .expect("first")
        .expect("NULL");
        let pattern = "[:ql/n {:ql/next ...}]";
        let clauses = (0..2000)
            .map(|i| format!("[(!= ?n {i})]"))
            .collect::<String>();
        let query = format!("[:find ?e :where [?e :ql/n ?n] {clauses}]");
        // No execution, for which there was a timer before.
        let compile = format!("SELECT mentat_explain('{query}', '{{}}')");
        for call in [
            compile,
            format!("SELECT edn_pull('{pattern}', {first})"),
            format!("SELECT edn_pull('{pattern}', {first}, '{{}}')"),
            format!("SELECT mentat_pull_many('{pattern}', ARRAY[{first}])"),
        ] {
            Spi::run("SET LOCAL mentat.query_timeout_ms = 0").expect("guc");
            assert_eq!(attempt(&call), "", "{call}");
            Spi::run("SET LOCAL mentat.query_timeout_ms = 1").expect("guc");
            let err = attempt(&call);
            assert!(
                err.starts_with("57014 :db.error/query-timeout"),
                "{call}: {err}"
            );
        }
    }

    /// A query that another one runs, in a trigger or a row security policy,
    /// is part of it: it neither gets more time nor takes the timer away.
    #[pg_test]
    fn a_query_in_a_query_shares_its_time() {
        setup();
        let quick = "PERFORM edn_q('[:find ?e . :where [?e :ql/n 5]]', '{}');";
        let nested = format!(
            "SELECT tests.ql_as_query($$DO 'BEGIN {} PERFORM pg_sleep(0.1); END'$$)",
            format!("{quick} PERFORM pg_sleep(0.1); ")
                .repeat(8)
                .replace('\'', "''")
        );
        Spi::run("SET LOCAL mentat.query_timeout_ms = 300").expect("guc");
        let err = attempt(&nested);
        assert!(err.starts_with("57014 :db.error/query-timeout"), "{err}");
        assert_eq!(attempt("SELECT pg_sleep(0.6)"), "");
    }

    /// Time that runs out after the last interrupt check of a query is that
    /// query's timeout. It does not cancel what the caller does next, and not
    /// the handler of another error.
    #[pg_test]
    fn a_late_timeout_stays_with_its_query() {
        setup();
        Spi::run("SET LOCAL mentat.query_timeout_ms = 100").expect("guc");
        let err = attempt("SELECT tests.ql_as_query('spin')");
        assert!(err.starts_with("57014 :db.error/query-timeout"), "{err}");
        let err = attempt("SELECT tests.ql_as_query('spin and fail')");
        assert!(err.contains("failed late"), "{err}");
        assert_eq!(attempt("SELECT pg_sleep(0.3)"), "");
    }

    /// The timer is off after a query, whether it answers or fails, and each
    /// query of a statement has its own time.
    #[pg_test]
    fn query_timeout_ends_with_the_query() {
        setup();
        Spi::run("SET LOCAL mentat.query_timeout_ms = 300").expect("guc");
        let quick = "SELECT edn_q('[:find (count ?e) . :where [?e :ql/n _]]', '{}')";
        let fails =
            "SELECT edn_q('[:find ?x :where [?e :ql/n ?n] [(- ?n ?n) ?z] [(/ ?n ?z) ?x]]', \
                     '{}')";
        for (stmt, sqlstate) in [(quick, ""), (fails, "22012")] {
            assert_eq!(attempt(stmt).get(..5).unwrap_or(""), sqlstate, "{stmt}");
            assert_eq!(attempt("SELECT pg_sleep(0.6)"), "", "after {stmt}");
        }
        // A timeout that was caught leaves nothing behind either.
        let slow = format!("SELECT edn_q('{SLOW}', '{{}}')");
        assert!(attempt(&slow).starts_with("57014"));
        assert_eq!(attempt("SELECT pg_sleep(0.6)"), "");
        // Eight times 100 ms, in one statement.
        let many = format!("SELECT ({quick}), pg_sleep(0.1) FROM generate_series(1, 8)");
        assert_eq!(attempt(&many), "");
        Spi::run("SET LOCAL mentat.query_timeout_ms = 0").expect("guc");
        assert_eq!(attempt(quick), "");
    }

    /// A query leaves the caller's settings as they were.
    #[pg_test]
    fn settings_do_not_outlive_the_query() {
        setup();
        for guc in [
            "statement_timeout = '10min'",
            "temp_file_limit = '7MB'",
            "work_mem = '3MB'",
            "enable_seqscan = on",
            "jit = on",
            "mentat.enable_optimizer_hints = on",
        ] {
            Spi::run(&format!("SET LOCAL {guc}")).expect(guc);
        }
        let settings = || {
            text(
                "SELECT string_agg(name || '=' || setting, ' ' ORDER BY name) FROM pg_settings \
                 WHERE name IN ('statement_timeout', 'temp_file_limit', 'work_mem', \
                 'enable_seqscan', 'jit')",
            )
        };
        let before = settings();
        let count = "[:find (count ?e) . :where [?e :ql/n _]]";
        // Not in a block with an exception handler, whose end resets settings.
        for call in [
            format!("SELECT edn_q('{count}', '{{}}')"),
            format!("SELECT * FROM edn_q_rows('{count}', '{{}}')"),
            format!("SELECT * FROM mentat_query_view('{count}', '{{}}')"),
            format!("SELECT mentat_explain('{count}', '{{}}')"),
        ] {
            Spi::run(&call).expect(&call);
            assert_eq!(settings(), before, "{call}");
        }
        attempt("SELECT edn_q('[:find ?x :where [?e :ql/n _]]', '{}')");
        assert_eq!(settings(), before);
    }

    /// Compiling a plan can't be interrupted, so a query does not do it, at any
    /// cost, and mentat_explain shows the plan that runs.
    #[pg_test]
    fn queries_run_without_jit() {
        setup();
        Spi::run("SET LOCAL jit = on; SET LOCAL jit_above_cost = 0").expect("guc");
        let jit = "DO 'BEGIN ASSERT pg_catalog.current_setting(''jit'') = ''off''; END'";
        assert_eq!(attempt(&format!("SELECT tests.ql_as_query($${jit}$$)")), "");
        let plan = text(
            "SELECT mentat_explain('[:find (count ?e) . :where [?e :ql/n _]]', '{}')\
             ->>'explain_plan'",
        );
        assert!(
            plan.contains("Aggregate") && !plan.contains("JIT:"),
            "{plan}"
        );
        assert_eq!(text("SHOW jit"), "on");
    }

    /// On tables without statistics, as after an import, PostgreSQL expects one
    /// row of each attribute and would join them in nested loops, which takes
    /// time by the product of their sizes.
    #[pg_test]
    fn joins_without_statistics_are_not_nested_loops() {
        setup();
        let attrs: String = (0..8)
            .map(|i| {
                format!(
                    "{{:db/ident :nl/a{i} :db/valueType :db.type/long \
                     :db/cardinality :db.cardinality/one}} "
                )
            })
            .collect();
        let entity = |n: i64| {
            let values: String = (0..8).map(|i| format!(":nl/a{i} {n} ")).collect();
            format!("{{{values}}} ")
        };
        let entities: String = (0..1500).map(entity).collect();
        for tx in [attrs, entities] {
            crate::functions::transact::mentat_transact(&format!("[{tx}]")).expect("tx");
        }
        let star: String = (0..8).map(|i| format!("[?e :nl/a{i} ?v{i}] ")).collect();
        let query = format!("[:find (sum ?v7) . :where {star}]");
        let plan = |query: &str| {
            text(&format!(
                "SELECT mentat_explain('{query}', '{{}}')->>'explain_plan'"
            ))
        };
        assert!(!plan(&query).contains("Nested Loop"), "{}", plan(&query));
        Spi::run("SET LOCAL mentat.query_timeout_ms = 5000").expect("guc");
        assert_eq!(
            text(&format!("SELECT edn_q('{query}', '{{}}')->>'result'")),
            "1124250"
        );
        // With statistics PostgreSQL chooses, and one entity is a lookup.
        Spi::run("ANALYZE mentat.current_long").expect("analyze");
        let one = format!("[:find ?v7 . :where [?e :nl/a0 700] {star}]");
        assert!(plan(&one).contains("Nested Loop"), "{}", plan(&one));
        assert_eq!(
            text(&format!("SELECT edn_q('{one}', '{{}}')->>'result'")),
            "700"
        );
    }

    /// A store of its own, so that no other test analyzes its tables: `n` entities
    /// with the same number as :o/a and :o/b, and as text :o/s.
    fn own_store(n: usize) {
        setup();
        Spi::run("SELECT create_store('ql_s')").expect("store");
        schema(&[("o/a", "long"), ("o/b", "long"), ("o/s", "string")]);
        entities(0..n, |i| format!(":o/a {i} :o/b {i} :o/s \"text {i}\""));
    }

    fn own_tx(edn: &str) {
        crate::functions::transact::t("ql_s", edn).expect("tx");
    }

    fn schema(attrs: &[(&str, &str)]) {
        let attr = |(name, ty): &(&str, &str)| {
            format!(
                "{{:db/ident :{name} :db/valueType :db.type/{ty} \
                 :db/cardinality :db.cardinality/one}} "
            )
        };
        own_tx(&format!("[{}]", attrs.iter().map(attr).collect::<String>()));
    }

    fn entities(of: std::ops::Range<usize>, values: impl Fn(usize) -> String) {
        let entity = |i| format!("{{{}}} ", values(i));
        own_tx(&format!("[{}]", of.map(entity).collect::<String>()));
    }

    fn own(query: &str, inputs: &str) -> String {
        text(&format!(
            "SELECT q('ql_s', '{query}', '{inputs}')->>'result'"
        ))
    }

    /// PostgreSQL expects one row of an attribute or a transaction that its
    /// statistics don't list. Those since the last ANALYZE can have many.
    #[pg_test]
    fn what_is_newer_than_the_statistics_is_not_rare() {
        own_store(1000);
        Spi::run("ANALYZE mentat_ql_s.current_text, mentat_ql_s.current_long").expect("analyze");
        let analyzed = text("SELECT max(tx)::text FROM mentat_ql_s.current_long");
        schema(&[("n/note", "string"), ("n/qty", "long"), ("n/few", "long")]);
        entities(1000..5000, |i| {
            format!(
                ":o/a {i} :o/b {i} :o/s \"text {i}\" :n/note \"note {i}\" :n/qty {i} {}",
                if i < 1050 { ":n/few 1" } else { "" }
            )
        });
        Spi::run("SET LOCAL mentat.query_timeout_ms = 1000").expect("guc");
        let search = "[(fulltext $ :n/note \"1077\") [[?e ?t]]]";
        for (clauses, inputs, want) in [
            (format!("{search} [?e :n/qty ?n]"), "{}".to_string(), "1"),
            (
                "[?e :o/a ?n] [?e :o/s ?t]".to_string(),
                format!("{{\"since\": {analyzed}}}"),
                "4000",
            ),
        ] {
            let query = format!("[:find (count ?n) . :where {clauses}]");
            assert_eq!(own(&query, &inputs), want, "{query} {inputs}");
        }
        // It is right about the attributes it lists, and about small ones.
        let sql = |attr: &str| {
            let query = format!("[:find ?e :where [?e {attr} 7]]");
            text(&format!(
                "SELECT mentat_query_sql_store('ql_s', '{query}', '{{}}')->>'sql'"
            ))
        };
        for (attr, average) in [(":n/qty", true), (":n/few", false), (":o/a", false)] {
            let sql = sql(attr);
            assert_eq!(sql.contains("a = (SELECT "), average, "{attr}: {sql}");
        }
    }

    /// When nested loops are left out: a table is small and without statistics,
    /// or the joins have no constant to start from. Beside tables with statistics,
    /// only if the query joins two without them, or one with itself.
    #[pg_test]
    fn where_joins_are_guesswork() {
        own_store(1500);
        let values: String = (0..7).map(|i| format!("[?e :o/b ?v{i}] ")).collect();
        let one = "[:find ?e . :where [?e :o/a 7] [?e :o/s ?t]]".to_string();
        let nine = format!("[:find ?e . :where [?e :o/a 7] [?e :o/s ?t] {values}]");
        let all = "[:find (count ?e) . :where [?e :o/a ?n] [?f :o/b ?n] [?f :o/s ?t]]".to_string();
        let itself = "[:find ?f . :where [?e :o/a 7] [?e :o/s ?t] [?f :o/s ?t]]".to_string();
        let nested = |query: &str, options: &str| {
            text(&format!(
                "SELECT mentat_explain_store('ql_s', '{query}', '{options}')->>'explain_plan'"
            ))
            .contains("Nested Loop")
        };
        // As if the tables had so many rows.
        let rows = |table: &str, rows: i64| {
            Spi::run(&format!(
                "UPDATE pg_class SET reltuples = {rows}, relpages = pg_relation_size(oid) / \
                 current_setting('block_size')::int WHERE oid = 'mentat_ql_s.{table}'::regclass"
            ))
            .expect("rows");
        };
        let now = |want: [bool; 4], what: &str| {
            let got = [&one, &nine, &all, &itself].map(|q| nested(q, "{}"));
            assert_eq!(got, want, "{what}: one, nine, all, itself");
        };
        now([false, false, false, false], "small");
        rows("current_long", 1_000_000);
        rows("current_text", 1_000_000);
        now([true, true, false, true], "large");
        rows("current_text", 1500);
        now([true, false, false, true], "one large");
        // The statistics of one of the two are there.
        Spi::run("ANALYZE mentat_ql_s.current_long").expect("analyze");
        now([true, true, true, false], "one unknown");
        rows("current_long", 1_000_000);
        rows("current_text", 1_000_000);
        now([false, true, true, true], "one unknown, both large");
        rows("current_long", 1500);
        // It was empty at the last VACUUM.
        rows("current_text", 0);
        now([true, true, true, false], "one unknown, expected empty");
        Spi::run("ANALYZE mentat_ql_s.current_text").expect("analyze");
        assert!(nested(&one, "{}"), "both known");
        schema(&[("n/ok", "boolean")]);
        entities(1500..1550, |i| format!(":o/a {i} :n/ok true"));
        let tiny = "[:find ?e . :where [?e :o/a 7] [?e :n/ok ?t]]";
        assert!(nested(tiny, "{}"), "the unknown one is tiny");
        schema(&[("n/rate", "double"), ("n/kind", "keyword")]);
        entities(2000..3500, |i| {
            format!(":o/a {i} :n/rate {i}.5 :n/kind :k/a")
        });
        let two = "[:find ?r . :where [?e :o/a 7] [?e :n/rate ?r] [?e :n/kind ?k]]";
        assert!(!nested(two, "{}"), "two unknown");
        Spi::run("ANALYZE mentat_ql_s.current_keyword").expect("analyze");
        assert!(nested(two, "{}"), "one of the two known");
    }

    /// A session does not keep the plan of a query that it made while the store
    /// was empty.
    #[pg_test]
    fn a_plan_from_before_an_import_is_not_kept() {
        own_store(0);
        let query =
            "[:find ?e ?f :in ?n :where [?e :o/a ?v] [?f :o/b ?v] [?f :o/a ?w] [(> ?w ?n)]]";
        let ask = || own(query, "{\"inputs\": [5]}");
        // PostgreSQL keeps a plan for all inputs from the sixth time on.
        for _ in 0..7 {
            assert_eq!(ask(), "[]");
        }
        // Another session's transaction doesn't empty this one's cache of plans.
        Spi::run(
            "INSERT INTO mentat_ql_s.current_long (store_id, e, a, v, tx) \
             SELECT s.store_id, 5000000 + i, a.entid, i, 1 FROM generate_series(1, 1500) i, \
             mentat.stores s, mentat_ql_s.schema a \
             WHERE s.store_name = 'ql_s' AND a.ident IN (':o/a', ':o/b')",
        )
        .expect("rows");
        Spi::run("SET LOCAL mentat.query_timeout_ms = 3000").expect("guc");
        assert_eq!(ask().matches("[").count(), 1 + 1495);
    }

    /// The time grows with the store, not with its square, also where PostgreSQL
    /// expects too few rows: a wide or runs once, not for each row beside it, the
    /// ors of a not are joined with each other, and so are nots inside nots.
    #[pg_test]
    fn no_clause_is_run_for_each_row() {
        own_store(1000);
        schema(&[("n/ok", "boolean")]);
        let analyze = || {
            Spi::run(
                "ANALYZE mentat_ql_s.current_long, mentat_ql_s.current_text, \
                 mentat_ql_s.current_boolean",
            )
            .expect("analyze");
        };
        let count = |clauses: &str, limit_ms: i32| {
            Spi::run(&format!("SET LOCAL mentat.query_timeout_ms = {limit_ms}")).expect("guc");
            let query = format!("[:find (count ?e) . :where [?e :o/a ?a] {clauses}]");
            own(&query, "{}")
        };
        analyze();
        // PostgreSQL takes each of the two for true of one row in 200.
        let few = "[(- ?a ?a) ?x] [(= ?x 0)] [(* ?a 0) ?y] [(= ?y 0)]";
        let arms: String = (500..1100).map(|i| format!("[?e :o/b {i}] ")).collect();
        assert_eq!(count(&format!("{few} (or {arms})"), 8000), "500");
        entities(1000..5000, |i| {
            format!(":o/a {i} :o/b {i} :n/ok {}", i % 2 == 0)
        });
        analyze();
        let pairs: String = (0..4)
            .map(|i| {
                format!(
                    "(or [?e :o/b {}] [?e :n/ok true] [?e :n/ok false]) ",
                    9000 + i
                )
            })
            .collect();
        assert_eq!(count(&format!("(not {pairs})"), 5000), "1000");
        let nots = (0..14).fold("[?e :n/ok true]".to_string(), |inner, _| {
            format!("(not [?e _ ?a] {inner})")
        });
        assert_eq!(count(&nots, 2000), "2000");
    }

    /// mentat.temp_file_limit = '-1' is no limit, as the error's hint says.
    #[pg_test]
    fn temp_file_limit_can_be_turned_off() {
        setup();
        Spi::run("SET LOCAL work_mem = '64kB'").expect("guc");
        Spi::run("SET LOCAL temp_file_limit = '64kB'").expect("guc");
        let sort = "SELECT edn_q('[:find ?a ?b :where [?a :ql/n ?x] [?b :ql/n ?y] [(+ ?x ?y) ?z] \
                    :order ?z :limit 50000]', '{}')";
        Spi::run("SET LOCAL mentat.temp_file_limit = '64kB'").expect("guc");
        assert!(attempt(sort).contains("(or '-1' for no limit)"));
        Spi::run("SET LOCAL mentat.temp_file_limit = '-1'").expect("guc");
        assert_eq!(attempt(sort), "");
    }

    /// recursive()'s max_depth is a depth, not a number of rows.
    #[pg_test]
    fn recursive_view_limits_depth() {
        setup();
        Spi::run(
            "CREATE TABLE ql_edge AS SELECT 0 AS parent, i AS child FROM generate_series(1, 150) i",
        )
        .expect("edges");
        Spi::run("INSERT INTO ql_edge SELECT i, i + 1 FROM generate_series(150, 400) i")
            .expect("chain");
        let rows = |depth: &str| {
            Spi::get_one_with_args::<String>(
                &format!("SELECT recursive('default', 'ql_v', 'r', $1, $2 {depth})"),
                &[
                    "SELECT child, ARRAY[child] AS path FROM ql_edge WHERE parent = 0".into(),
                    "SELECT e.child, r.path || e.child FROM r JOIN ql_edge e ON e.parent = r.child"
                        .into(),
                ],
            )
            .expect("recursive");
            let n = Spi::get_one::<i64>("SELECT count(*) FROM mentat.ql_v");
            Spi::run("SELECT drop_recursive('default', 'ql_v')").expect("drop");
            n.expect("count").expect("NULL")
        };
        // 150 children, and below the last one a chain of 251.
        assert_eq!(rows(""), 150 + 99);
        assert_eq!(rows(", 1"), 150);
        assert_eq!(rows(", 3"), 152);
        assert_eq!(rows(", 0"), 150 + 251);
    }
}
