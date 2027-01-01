// A subscription notifies only if a transaction changed an attribute its query reads
// (functions/subscriptions.rs, query_attributes). An attribute missed there loses
// notifications silently. So: random writes, and after each one, every subscription
// whose result changed must have sent one.

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    const QUERIES: &[&str] = &[
        "[:find ?e :where [?e :s/n 1]]",
        "[:find (max ?v) . :where [_ :s/n ?v]]",
        "[:find ?e :where [?e :s/id] (not [?e :s/m 1])]",
        "[:find ?e :where [?e :s/id] (not-join [?e] [?e :s/r ?x] [?x :s/n 1])]",
        "[:find ?e :where (or [?e :s/n 2] [?e :s/m 2])]",
        "[:find ?e :where (or-join [?e] (and [?e :s/r ?x] [?x :s/n 2]) [?e :s/t \"no\"])]",
        "[:find ?a ?b :with [[(up ?a ?b) [?a :s/r ?b]] [(up ?a ?b) [?a :s/r ?c] (up ?c ?b)]] \
          :where (up ?a ?b)]",
        "[:find ?a :with [[(big ?a) [?a :s/n ?v] [(> ?v 1)]] [(big ?a) [?a :s/m 3]]] :where (big ?a)]",
        "[:find (pull ?e [*]) :where [?e :s/id \"e1\"]]",
        "[:find (pull ?e [:s/id {:s/r [:s/n {:s/r [:s/m]}]}]) :where [?e :s/id]]",
        "[:find (pull ?e [{:s/_r [:s/n]}]) :where [?e :s/id]]",
        "[:find (pull ?e [{:s/c [*]}]) :where [?e :s/id]]",
        "[:find ?e ?v :where [?e :s/id] [(get-else $ ?e :s/n 0) ?v]]",
        "[:find ?e :where [?e :s/id] [(missing? $ ?e :s/m)]]",
        "[:find ?e ?v :where [(fulltext $ :s/t \"run\") [[?e ?v]]]]",
        "[:find ?e ?a :where [?e ?a 1]]",
        "[:find ?v :where [(ground :s/n) ?a] [_ ?a ?v]]",
        "[:find ?e :where [?e :s/k :k/a]]",
        "[:find ?x :where [?e :s/_r ?x]]",
        "[:find (count ?t) . :where [?t :db/txInstant]]",
        "[:find ?tx ?i :where [_ :s/n 1 ?tx] [?tx :db/txInstant ?i]]",
        "[:find ?tx ?v :where [?tx :db/txInstant] [?tx :s/m ?v]]",
        "[:find ?e ?v ?tx ?op :where [?e :s/n ?v ?tx ?op]]",
        "[:find ?e ?i :where [?e :db/ident ?i]]",
        "[:find ?a :where [?a :db/cardinality :db.cardinality/many]]",
    ];

    const SCHEMA: &str = "[{:db/ident :s/id :db/valueType :db.type/string \
           :db/cardinality :db.cardinality/one :db/unique :db.unique/identity} \
          {:db/ident :s/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one} \
          {:db/ident :s/m :db/valueType :db.type/long :db/cardinality :db.cardinality/many} \
          {:db/ident :s/r :db/valueType :db.type/ref :db/cardinality :db.cardinality/one} \
          {:db/ident :s/c :db/valueType :db.type/ref :db/cardinality :db.cardinality/many \
           :db/isComponent true} \
          {:db/ident :s/t :db/valueType :db.type/string :db/cardinality :db.cardinality/one \
           :db/fulltext true} \
          {:db/ident :s/k :db/valueType :db.type/ref :db/cardinality :db.cardinality/one} \
          {:db/ident :k/a} {:db/ident :k/b}]";

    fn run(sql: &str) {
        Spi::run(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    fn t(edn: &str) {
        Spi::run_with_args("SELECT t('sf', $1)", &[edn.into()])
            .unwrap_or_else(|e| panic!("{edn}: {e}"));
    }

    /// Each query's result, its rows sorted, and how many notifications it has sent.
    fn results() -> Vec<(String, i64)> {
        let of = |(i, query): (usize, &&str)| {
            let (rows, sent) = Spi::get_two_with_args::<String, i64>(
                "SELECT CASE pg_catalog.jsonb_typeof(r) WHEN 'array' THEN \
                          (SELECT pg_catalog.string_agg(x::text, ' ' ORDER BY x::text) \
                             FROM pg_catalog.jsonb_array_elements(r) x) ELSE r::text END, \
                        COALESCE(NULLIF(pg_catalog.current_setting($2, true), '')::bigint, 0) \
                   FROM (SELECT q('sf', $1, '{}'::jsonb) -> 'result' AS r) x",
                &[
                    (*query).into(),
                    format!("mentat.sub_count_sf_{i}").as_str().into(),
                ],
            )
            .unwrap_or_else(|e| panic!("{query}: {e}"));
            (rows.unwrap_or_default(), sent.unwrap_or_default())
        };
        QUERIES.iter().enumerate().map(of).collect()
    }

    /// Runs writes, and checks what the subscriptions make of each.
    struct Checker {
        last: Vec<(String, i64)>,
        changes: Vec<usize>,
    }

    impl Checker {
        fn after(&mut self, what: &str) {
            let now = results();
            for (i, ((old, sent), (new, sent_now))) in self.last.iter().zip(&now).enumerate() {
                if old != new {
                    self.changes[i] += 1;
                    assert!(
                        sent_now > sent,
                        "{what} changed the result of {} and sent nothing: {old} -> {new}",
                        QUERIES[i]
                    );
                }
            }
            self.last = now;
        }

        fn t(&mut self, edn: &str) {
            t(edn);
            self.after(edn);
        }

        fn sql(&mut self, sql: &str) {
            run(sql);
            self.after(sql);
        }
    }

    fn entity(id: &str) -> String {
        Spi::get_one_with_args::<i64>(
            "SELECT e FROM mentat_sf.current_text WHERE v = $1",
            &[id.into()],
        )
        .expect(id)
        .map_or_else(|| panic!("no {id}"), |e| e.to_string())
    }

    #[pg_test]
    fn a_subscription_hears_of_every_change_of_its_result() {
        crate::ensure_extension_loaded();
        run("SELECT create_store('sf')");
        t(SCHEMA);
        for (i, query) in QUERIES.iter().enumerate() {
            Spi::run_with_args(
                "SELECT subscribe('sf', $1, $2)",
                &[format!("sf_{i}").as_str().into(), (*query).into()],
            )
            .unwrap_or_else(|e| panic!("{query}: {e}"));
        }
        let mut c = Checker {
            last: results(),
            changes: vec![0; QUERIES.len()],
        };
        for i in 0..5 {
            c.t(&format!("[{{:s/id \"e{i}\"}}]"));
        }

        // One change each, to tell the attributes apart. A fixed sequence (an LCG), so
        // that a failure repeats.
        let mut state: u64 = 42;
        let mut below = |n: u64| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) % n
        };
        for _ in 0..70 {
            let (e, x) = (below(5), below(5));
            let e = format!("[:s/id \"e{e}\"]");
            let v = below(3) + 1;
            let edn = match below(14) {
                0 | 1 => format!("[:db/add {e} :s/n {v}]"),
                2 | 3 => format!("[:db/add {e} :s/m {v}]"),
                4 => format!("[:db/retract {e} :s/m {v}]"),
                5 => format!("[:db/retract {e} :s/n {v}]"),
                6 | 7 => format!("[:db/add {e} :s/r [:s/id \"e{x}\"]]"),
                8 => format!("{{:db/id {e} :s/c [{{:s/n {v} :s/c [{{:s/m {v}}}]}}]}}"),
                9 => format!(
                    "[:db/add {e} :s/t \"{} {v}\"]",
                    ["running", "run", "walk"][v as usize - 1]
                ),
                10 => format!("[:db/add {e} :s/k :k/{}]", ["a", "b"][v as usize % 2]),
                11 => format!("[:db/add \"datomic.tx\" :s/m {v}]"),
                12 => format!("[:db/retractEntity {e}] {{:s/id \"new{x}\"}}"),
                _ => format!("{{:s/id \"o{x}\" :db/doc \"other {v}\"}}"),
            };
            c.t(&format!("[{edn}]"));
            for i in 0..5 {
                // retractEntity took one.
                let there = Spi::get_one_with_args::<bool>(
                    "SELECT EXISTS (SELECT 1 FROM mentat_sf.current_text WHERE v = $1)",
                    &[format!("e{i}").as_str().into()],
                );
                if there != Ok(Some(true)) {
                    c.t(&format!("[{{:s/id \"e{i}\"}}]"));
                }
            }
        }

        // What a query names by its ident.
        c.t("[[:db/add [:s/id \"e1\"] :s/k :k/a] [:db/add [:s/id \"e2\"] :s/k :k/b]]");
        c.t("[{:db/id :k/a :db/ident :k/z}]");
        c.t("[{:db/id :k/b :db/ident :k/a}]");
        c.t("[[:db/retract :k/a :db/ident :k/a]]");
        c.t("[{:db/id [:s/id \"e3\"] :db/ident :k/a}]");
        c.t("[[:db/add [:s/id \"e4\"] :s/k [:s/id \"e3\"]]]");
        // The language of a fulltext attribute.
        c.t("[[:db/add [:s/id \"e1\"] :s/t \"running\"]]");
        c.t("[[:db/add :s/t :db/doc \"[fts:lang=simple]\"]]");
        // Queries of the schema.
        c.t("[{:db/ident :s/late :db/valueType :db.type/long :db/cardinality :db.cardinality/many}]");
        c.t("[[:db/add :s/late :db/cardinality :db.cardinality/one]]");
        c.t("[[:db/add :s/late :db/cardinality :db.cardinality/many]]");
        // Another attribute gets the ident that the queries name. A transaction can't do
        // that while they are subscribed, since they would fail in between.
        c.t("[{:db/ident :s/n2 :db/valueType :db.type/long :db/cardinality :db.cardinality/one}]");
        c.t("[[:db/add [:s/id \"e1\"] :s/n2 1]]");
        for table in ["schema", "idents"] {
            for (from, to) in [(":s/n", ":s/n1"), (":s/n2", ":s/n")] {
                run(&format!(
                    "UPDATE mentat_sf.{table} SET ident = '{to}' WHERE ident = '{from}'"
                ));
            }
        }
        run("UPDATE mentat.cache_generation SET gen = gen + 1 WHERE store_name = 'sf'");
        // Fires the triggers: a result is skipped if it is the one sent last.
        c.sql("DELETE FROM mentat_sf.datoms WHERE false");
        c.t("[[:db/add [:s/id \"e1\"] :s/n 2]]");
        c.t("[[:db/add [:s/id \"e2\"] :s/n1 3]]");
        // pg_mentat before 1.19.0 could point the ident of an attribute at an entity
        // that has nothing to do with it (#415). Queries go by the schema table.
        run("UPDATE mentat_sf.idents SET entid = 999999 WHERE ident = ':s/m'");
        for (e, v) in [(1, 7), (2, 1), (2, 2), (3, 3)] {
            c.t(&format!("[[:db/add [:s/id \"e{e}\"] :s/m {v}]]"));
        }
        // Not through t(): the datoms view, and excision.
        let n = "(SELECT entid FROM mentat_sf.schema WHERE ident = ':s/n')";
        c.sql(&format!(
            "INSERT INTO mentat_sf.datoms (e, a, value_type_tag, v_long, tx, added) \
             VALUES (2000000, {n}, 2, 1, (SELECT max(tx) FROM mentat_sf.transactions), true)"
        ));
        run("UPDATE mentat_sf.partitions SET allow_excision = true");
        c.t("[[:db/add [:s/id \"e1\"] :s/r [:s/id \"e1\"]] [:db/add [:s/id \"e1\"] :s/n 1]]");
        c.t("[{:s/id \"x\" :s/n 1 :s/m [2 3] :s/t \"running\" :s/k :k/a :s/c [{:s/n 9}]}]");
        c.sql(&format!(
            "SELECT mentat_excise(ARRAY[{}], 'sf')",
            entity("x")
        ));

        // The repairs of the current state. An entity loses its value there. The rebuild
        // brings it back, or the repair, if it had been retracted once.
        for (repair, history) in [
            (
                "SELECT mentat.rebuild_current_projection(store_id) FROM mentat.stores \
                  WHERE store_name = 'sf'",
                &["[{:s/id \"r1\" :s/m 41}]"][..],
            ),
            (
                "SELECT mentat.repair_tx_order('sf', false, 'log')",
                &[
                    "[{:s/id \"r2\" :s/m 42}]",
                    "[[:db/retract [:s/id \"r2\"] :s/m 42]]",
                    "[[:db/add [:s/id \"r2\"] :s/m 42]]",
                ],
            ),
        ] {
            for edn in history {
                c.t(edn);
            }
            run("DELETE FROM mentat_sf.current_long WHERE v IN (41, 42)");
            c.sql("DELETE FROM mentat_sf.datoms WHERE false");
            let missing = QUERIES.iter().position(|q| q.contains("missing?"));
            let missing = missing.expect("a query that hears of it");
            let before = c.changes[missing];
            c.sql(repair);
            assert_eq!(c.changes[missing], before + 1, "{repair}");
        }

        for (query, n) in QUERIES.iter().zip(&c.changes) {
            assert!(*n >= 3, "only {n} changes of the result of {query}");
        }
    }

    /// A write that lacks a privilege says so, and blames no query for it.
    #[pg_test]
    fn a_writer_without_a_privilege_is_not_told_to_remove_the_query() {
        crate::ensure_extension_loaded();
        run("SELECT create_store('np')");
        run(
            "SELECT t('np', '[{:db/ident :n/n :db/valueType :db.type/long \
                              :db/cardinality :db.cardinality/one}]')",
        );
        run(
            "CREATE FUNCTION pg_temp.capture(stmt TEXT) RETURNS TEXT LANGUAGE plpgsql AS \
             $$ BEGIN EXECUTE stmt; RETURN ''; EXCEPTION WHEN OTHERS THEN RETURN SQLSTATE || ' ' || SQLERRM; END $$",
        );
        run("CREATE ROLE np_writer NOLOGIN; \
             GRANT USAGE ON SCHEMA mentat, mentat_np TO np_writer; \
             GRANT SELECT ON mentat.stores, mentat.cache_generation TO np_writer; \
             GRANT DELETE ON mentat_np.datoms TO np_writer");
        let query = "[:find ?v :where [_ :n/n ?v]]";
        for (make, remove) in [
            (
                format!("SELECT subscribe('np', 'np', '{query}')"),
                "SELECT unsubscribe('np', 'np')",
            ),
            (
                format!("SELECT materialize('np', 'np', '{query}', 'on_write')"),
                "SELECT drop_matview('np', 'np')",
            ),
        ] {
            run(&make);
            run("SET LOCAL ROLE np_writer");
            let error = Spi::get_one::<String>(
                "SELECT pg_temp.capture('DELETE FROM mentat_np.datoms WHERE false')",
            );
            run("RESET ROLE");
            let error = error.expect("capture").unwrap_or_default();
            assert!(error.starts_with("42501 "), "{make}: {error}");
            assert!(!error.contains("removes it"), "{make}: {error}");
            run(remove);
        }
    }

    /// Each write runs a subscription's query and fails if it does. So subscribe() takes
    /// no query that fails, and a write that fails because one broke later says whose it
    /// is and how to remove it. The same goes for an on_write view.
    #[pg_test]
    fn a_broken_query_is_refused_or_named() {
        crate::ensure_extension_loaded();
        run("SELECT create_store('bq')");
        run(
            "CREATE FUNCTION pg_temp.capture(stmt TEXT) RETURNS TEXT LANGUAGE plpgsql AS \
             $$ BEGIN EXECUTE stmt; RETURN ''; EXCEPTION WHEN OTHERS THEN RETURN SQLERRM; END $$",
        );
        let error = |sql: &str| {
            Spi::get_one_with_args::<String>("SELECT pg_temp.capture($1)", &[sql.into()])
                .expect(sql)
                .unwrap_or_default()
        };
        let write = |edn: &str| error(&format!("SELECT t('bq', '{edn}')"));
        // The store's triggers after it. (What restore_triggers() returns counts what other
        // tests have committed too.)
        let restore = || -> i64 {
            run("SELECT mentat.restore_triggers()");
            Spi::get_one(
                "SELECT count(*) FROM pg_trigger WHERE tgrelid = 'mentat_bq.datoms'::regclass \
                  AND tgname ~ '^mentat_(sub|matview)_trg_'",
            )
            .expect("triggers")
            .expect("count")
        };
        let schema = "[{:db/ident :b/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one} \
                       {:db/ident :b/o :db/valueType :db.type/long :db/cardinality :db.cardinality/one}]";
        assert_eq!(write(schema), "");
        assert_eq!(write("[{:b/n 1}]"), "");
        for (query, why) in [
            (
                "[:find ?v :in $ ?e :where [?e :b/n ?v]]",
                ":in ?e declared but no input",
            ),
            (
                "[:find ?v :where [_ :b/none ?v]]",
                "Attribute :b/none is not registered",
            ),
            ("hello", "expected"),
        ] {
            for sql in [
                format!("SELECT subscribe('bq', 'bq_bad', '{query}')"),
                format!("SELECT subscribe('bq', 'bq_bad', '{query}', true)"),
                format!("SELECT materialize('bq', 'bq_bad', '{query}', 'on_write')"),
            ] {
                let refused = error(&sql);
                assert!(refused.contains(why), "{sql}: {refused:?}");
                assert_eq!(write("[{:b/o 1}]"), "", "after {sql}");
            }
        }

        // Breaks later: a rename, a limit as the result grows, and (as 1.22.0 left some)
        // an attribute that isn't there.
        let query = "[:find ?v :where [_ :b/n ?v]]";
        for (make, name, remove) in [
            (
                format!("SELECT subscribe('bq', 'bq_sub', '{query}')"),
                "subscription 'bq_sub'",
                "unsubscribe('bq', 'bq_sub')",
            ),
            (
                format!("SELECT materialize('bq', 'bq_view', '{query}', 'on_write')"),
                "on_write view 'bq_view'",
                "drop_matview('bq', 'bq_view')",
            ),
        ] {
            run(&make);
            let rename = write("[{:db/id :b/n :db/ident :b/renamed}]");
            assert!(
                rename.starts_with(":db.error/unknown-attribute"),
                "{rename}"
            );
            assert!(rename.contains(name) && rename.contains(remove), "{rename}");
            assert_eq!(write("[{:b/n 1}]"), "", "the rename was undone");

            let set = |ident: &str, to: &str| {
                for table in ["schema", "idents"] {
                    run(&format!(
                        "UPDATE mentat_bq.{table} SET ident = '{to}' WHERE ident = '{ident}'"
                    ));
                }
                run("UPDATE mentat.cache_generation SET gen = gen + 1 WHERE store_name = 'bq'");
            };
            set(":b/n", ":b/gone");
            let broken = write("[{:b/o 2}]");
            assert!(broken.contains(name) && broken.contains(remove), "{broken}");
            // restore_triggers() goes on. After a restore, when it has no trigger, it gets
            // none.
            restore();
            run("DO $$ DECLARE t NAME; BEGIN \
                   FOR t IN SELECT tgname FROM pg_trigger WHERE tgrelid = 'mentat_bq.datoms'::regclass \
                              AND tgname ~ '^mentat_(sub|matview)_trg_' LOOP \
                     EXECUTE format('DROP TRIGGER %I ON mentat_bq.datoms', t); END LOOP; END $$");
            assert_eq!(restore(), 0, "no trigger for {name}");
            assert_eq!(write("[{:b/o 3}]"), "", "{name} stops no write");
            set(":b/gone", ":b/n");
            assert_eq!(restore(), 1, "{name} works again");
            run(&format!("SELECT {remove}"));
        }

        run(&format!("SELECT subscribe('bq', 'bq_sub', '{query}')"));
        run("SET LOCAL mentat.max_result_rows = 1");
        let limit = write("[{:b/n 2}]");
        assert!(
            limit.starts_with(":db.error/result-limit-exceeded"),
            "{limit}"
        );
        assert!(limit.contains("unsubscribe('bq', 'bq_sub')"), "{limit}");
        assert_eq!(write("[{:b/o 4}]"), "", "an attribute it doesn't read");
        // A view has no such limit, so restore_triggers() doesn't call it broken.
        run("SELECT unsubscribe('bq', 'bq_sub')");
        run(&format!(
            "SELECT materialize('bq', 'bq_view', '{query}', 'on_write')"
        ));
        run("DROP TRIGGER mentat_matview_trg_bq_view ON mentat_bq.datoms");
        assert_eq!(write("[{:b/n 2}]"), "");
        assert_eq!(restore(), 1);
    }
}
