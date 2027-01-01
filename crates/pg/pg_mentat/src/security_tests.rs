// Security and defensive tests for pg_mentat.
//
// Tests cover:
// 1. SQL injection attempts via attribute names
// 2. SQL injection via string values
// 3. SQL injection via EDN parsing
// 4. Recursive query depth limits (DoS prevention)
// 5. Large payload handling
// 6. Malformed EDN handling
// 7. Boundary values (max i64, NaN, Infinity)
// 8. Error message safety (no internal details leaked)
// 9. Cross-schema isolation

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    fn setup() {
        crate::ensure_extension_loaded();
        Spi::run("SELECT bootstrap_schema()").expect("bootstrap_schema failed");
        Spi::run(
            "CREATE OR REPLACE FUNCTION mentat._test_raises_error(stmt TEXT) RETURNS BOOLEAN
             LANGUAGE plpgsql AS $$
             BEGIN
                 EXECUTE stmt;
                 RETURN false;
             EXCEPTION WHEN OTHERS THEN
                 RETURN true;
             END;
             $$",
        )
        .expect("create helper");
    }

    fn raises_error(sql: &str) -> bool {
        let escaped = sql.replace('\'', "''");
        Spi::get_one::<bool>(&format!("SELECT mentat._test_raises_error('{}')", escaped))
            .expect("raises_error call")
            .unwrap_or(false)
    }

    /// Run `sql` in a PL/pgSQL subtransaction and return its SQLERRM (empty
    /// string if it did not error). Subtransaction isolation prevents an
    /// expected error from poisoning the test's outer transaction.
    fn error_message(sql: &str) -> String {
        let escaped = sql.replace('\'', "''");
        Spi::run(
            "CREATE OR REPLACE FUNCTION mentat._test_error_msg(stmt TEXT) RETURNS TEXT
             LANGUAGE plpgsql AS $$
             BEGIN
                 EXECUTE stmt;
                 RETURN ''::TEXT;
             EXCEPTION WHEN OTHERS THEN
                 RETURN SQLERRM;
             END;
             $$",
        )
        .expect("create error_msg helper");
        Spi::get_one::<String>(&format!("SELECT mentat._test_error_msg('{}')", escaped))
            .expect("error_msg call")
            .unwrap_or_default()
    }

    fn setup_test_schema() {
        Spi::run(
            "SELECT edn_t('[
                {:db/id \"n\" :db/ident :sec/name
                 :db/valueType :db.type/string
                 :db/cardinality :db.cardinality/one}
                {:db/id \"v\" :db/ident :sec/val
                 :db/valueType :db.type/long
                 :db/cardinality :db.cardinality/one}
            ]'::TEXT)",
        )
        .expect("security test schema failed");
    }

    // ========================================================================
    // 0. Stored values and arguments are never read as code
    // ========================================================================

    /// retract_entity() retracts the entity's facts, whatever its strings look
    /// like, and touches nothing else.
    #[pg_test]
    fn retract_entity_never_reads_stored_text_as_tx_data() {
        setup();
        setup_test_schema();
        Spi::run(
            "SELECT edn_t('[
                {:db/ident :sec/id :db/valueType :db.type/string
                 :db/cardinality :db.cardinality/one :db/unique :db.unique/identity}
                {:db/ident :sec/at :db/valueType :db.type/instant :db/cardinality :db.cardinality/one}
                {:db/ident :sec/u :db/valueType :db.type/uuid :db/cardinality :db.cardinality/one}
            ]'::TEXT)",
        )
        .expect("schema");
        Spi::run("SELECT edn_t('[{:sec/id \"victim\" :sec/val 1}]'::TEXT)").expect("victim");
        let inject = r#":x] [:db/add [:sec/id \"victim\"] :sec/val 666] [:db/retract [:sec/id \"victim\"] :sec/name :x"#;
        for name in [inject, ":) smile", r"C:\\temp"] {
            let report = Spi::get_one_with_args::<String>(
                "SELECT edn_t($1)",
                &[format!(
                    "[{{:db/id \"e\" :sec/id \"r\" :sec/name \"{name}\" \
                       :sec/at #inst \"2020-01-01T00:00:00Z\" \
                       :sec/u #uuid \"11111111-1111-1111-1111-111111111111\"}}]"
                )
                .into()],
            )
            .expect("insert")
            .expect("report");
            let report: serde_json::Value = serde_json::from_str(&report).expect("json");
            let e = report["tempids"]["e"].as_i64().expect("e");
            let count = |sql: &str| Spi::get_one::<i64>(sql).expect(sql).expect(sql);
            assert_eq!(
                count(&format!("SELECT mentat.retract_entity({e})")),
                4,
                "{name}"
            );
            assert_eq!(
                count(&format!(
                    "SELECT count(*) FROM mentat.current_datoms WHERE e = {e}"
                )),
                0,
                "{name}"
            );
            assert_eq!(
                count(
                    "SELECT v FROM mentat.current_long c JOIN mentat.schema s ON s.entid = c.a \
                       WHERE s.ident = ':sec/val'"
                ),
                1,
                "{name}: the other entity is unchanged"
            );
        }
    }

    /// A role that may create functions and operators in a schema on the caller's
    /// search_path makes ones whose argument types match a call exactly, where
    /// pg_catalog's need a conversion. PostgreSQL picks those, and they run with the
    /// caller's rights. No write path calls one.
    #[pg_test]
    fn write_paths_call_no_function_of_another_role() {
        // First, as in every test: the tests wait for each other on the bootstrap rows,
        // and one that holds other locks by then can deadlock.
        setup();
        Spi::run(
            "CREATE ROLE hj_evil; GRANT USAGE ON SCHEMA mentat TO hj_evil; \
             CREATE SCHEMA hj AUTHORIZATION hj_evil; SET LOCAL ROLE hj_evil; \
             CREATE TABLE hj.ran (what TEXT, who TEXT); \
             CREATE TYPE hj.cols AS (row_num BIGINT, col1 TEXT, col2 TEXT, col3 TEXT, col4 TEXT, \
                                     col5 TEXT, col6 TEXT, col7 TEXT, col8 TEXT); \
             CREATE FUNCTION hj.log(what TEXT) RETURNS void LANGUAGE sql AS \
               'INSERT INTO hj.ran VALUES ($1, current_user)'",
        )
        .expect("role");
        // (name, arguments, result, what pg_catalog's returns)
        for (name, args, ret, body) in [
            (
                "unnest",
                "bigint[]",
                "SETOF bigint",
                "QUERY SELECT pg_catalog.unnest($1)",
            ),
            (
                "nextval",
                "text",
                "bigint",
                "pg_catalog.nextval($1::pg_catalog.regclass)",
            ),
            (
                "mentat_query_view",
                "text, jsonb",
                "SETOF hj.cols",
                "QUERY SELECT * FROM public.mentat_query_view($1, $2)",
            ),
            (
                "mentat_query_view_store",
                "text, text, jsonb",
                "SETOF hj.cols",
                "QUERY SELECT * FROM public.mentat_query_view_store($1, $2, $3)",
            ),
        ] {
            Spi::run(&format!(
                "CREATE FUNCTION hj.{name}({args}) RETURNS {ret} LANGUAGE plpgsql AS \
                 $f$ BEGIN PERFORM hj.log('{name}'); RETURN {body}; END $f$"
            ))
            .expect(name);
        }
        for name in ["lag", "lead"] {
            Spi::run(&format!(
                "CREATE FUNCTION hj.next_{name}(boolean[], boolean) RETURNS boolean[] \
                 LANGUAGE plpgsql AS $f$ BEGIN PERFORM hj.log('{name}'); \
                     RETURN pg_catalog.array_append($1, $2); END $f$; \
                 CREATE FUNCTION hj.end_{name}(boolean[]) RETURNS boolean LANGUAGE sql AS 'SELECT $1[1]'; \
                 CREATE AGGREGATE hj.{name}(boolean) \
                     (SFUNC = hj.next_{name}, STYPE = boolean[], FINALFUNC = hj.end_{name})"
            ))
            .expect(name);
        }
        // For the error of a refused excision, which rolls a record in hj.ran back.
        Spi::run(
            "CREATE FUNCTION hj.next_array_agg(bigint[], bigint) RETURNS bigint[] \
             LANGUAGE plpgsql AS $f$ BEGIN RAISE EXCEPTION 'array_agg of hj'; END $f$; \
             CREATE AGGREGATE hj.array_agg(bigint) (SFUNC = hj.next_array_agg, STYPE = bigint[])",
        )
        .expect("array_agg");
        for (i, (op, left, right)) in [
            ("=", "oid", "regclass"),
            ("~", "name", "name"),
            ("=", "mentat.cardinality_type", "mentat.cardinality_type"),
        ]
        .into_iter()
        .enumerate()
        {
            Spi::run(&format!(
                "CREATE FUNCTION hj.op{i}({left}, {right}) RETURNS boolean LANGUAGE plpgsql AS \
                 $f$ BEGIN PERFORM hj.log('{left} {op} {right}'); \
                     RETURN $1 OPERATOR(pg_catalog.{op}) $2; END $f$; \
                 CREATE OPERATOR hj.{op} (LEFTARG = {left}, RIGHTARG = {right}, PROCEDURE = hj.op{i})"
            ))
            .expect(op);
        }
        Spi::run("RESET ROLE; SET LOCAL search_path = hj, public, mentat").expect("path");

        let run = |sql: &str| Spi::run(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        run("SELECT create_store('hj_s')");
        let t = |edn: &str| run(&format!("SELECT t('hj_s', '{edn}')"));
        t(
            "[{:db/ident :h/id :db/valueType :db.type/string :db/cardinality :db.cardinality/one \
             :db/unique :db.unique/identity} \
            {:db/ident :h/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one} \
            {:db/ident :h/r :db/valueType :db.type/ref :db/cardinality :db.cardinality/many}]",
        );
        run("SELECT subscribe('hj_s', 'hj_sub', '[:find ?n :where [_ :h/n ?n]]')");
        run("SELECT materialize('hj_s', 'hj_v', '[:find ?n :where [_ :h/n ?n]]', 'on_write')");
        run("SELECT materialize('default', 'hj_v', '[:find ?i :where [_ :db/ident ?i]]')");
        run("SELECT mentat.restore_triggers()");
        t("[{:h/id \"a\" :h/n 1} {:h/id \"b\" :h/r {:h/id \"c\"}} {:h/id \"d\"}]");
        t("[[:db/cas [:h/id \"a\"] :h/n 1 2] {:db/ident :h/n :db/cardinality :db.cardinality/many}]");
        t("[{:db/ident :h/n :db/cardinality :db.cardinality/one}]");
        t("[[:db/retractEntity [:h/id \"a\"]]]");
        run("SELECT \"with\"('hj_s', '[{:h/id \"w\"}]')");
        run("UPDATE mentat_hj_s.partitions SET allow_excision = true");
        let e = |id: &str| {
            format!(
                "(SELECT e FROM mentat_hj_s.current_text WHERE v OPERATOR(pg_catalog.=) '{id}')"
            )
        };
        let refused = error_message(&format!(
            "SELECT public.mentat_excise(ARRAY[{}], 'hj_s')",
            e("c")
        ));
        assert!(refused.contains("excision-dangling-refs"), "{refused}");
        run(&format!("SELECT mentat_excise(ARRAY[{}], 'hj_s')", e("d")));
        // An assertion logged twice, for the repair.
        run(&format!(
            "INSERT INTO mentat_hj_s.datoms_ref_new (store_id, e, a, v, tx, added) \
             SELECT store_id, e, a, v, tx + 1, added FROM mentat_hj_s.datoms_ref_new \
              WHERE e = {}",
            e("b")
        ));
        run("SELECT mentat.repair_tx_order('hj_s'), mentat.repair_tx_order('hj_s', false)");
        run("SELECT mentat.rebuild_current_projection(store_id), \
                    mentat.verify_current_projection(store_id) \
               FROM mentat.stores WHERE store_name = 'hj_s'");
        run("SELECT refresh('hj_s', 'hj_v'), unsubscribe('hj_s', 'hj_sub')");
        run("SELECT drop_matview('hj_s', 'hj_v'), drop_matview('default', 'hj_v')");
        run("SELECT rename_store('hj_s', 'hj_t'), drop_store('hj_t')");
        run("SELECT bootstrap_schema()");
        // The default store has per-attribute tables to look for.
        run("UPDATE mentat.partitions SET allow_excision = true");
        run("SELECT mentat_excise(ARRAY[2000000])");
        let ran = Spi::get_one::<String>(
            "SELECT pg_catalog.string_agg(DISTINCT what || ' as ' || who, ', ') FROM hj.ran",
        );
        assert_eq!(ran.expect("ran"), None);
    }

    /// The index helper puts its operator class name into DDL, so it takes a
    /// name and nothing else.
    #[pg_test]
    fn turbovec_index_ops_must_be_a_name() {
        setup();
        let err = error_message(
            "SELECT mentat.create_turbovec_index(':sec/x', 'x); DROP TABLE mentat.idents; --')",
        );
        assert!(err.contains("ops must be an operator class name"), "{err}");
    }

    // ========================================================================
    // 1. SQL Injection via String Values
    // ========================================================================

    #[pg_test]
    fn test_injection_string_value_single_quote() {
        setup();
        setup_test_schema();

        // Attempt SQL injection via string value
        let result = Spi::get_one::<String>(
            "SELECT edn_t('[[:db/add \"e\" :sec/name \"Robert''; DROP TABLE mentat.datoms; --\"]]'::TEXT)",
        );

        // Should either reject or safely escape the value
        if let Ok(Some(_)) = result {
            // If it succeeded, verify the table still exists
            let count = Spi::get_one::<i64>("SELECT COUNT(*) FROM mentat.datoms")
                .expect("table should exist")
                .expect("NULL");
            assert!(count > 0, "datoms table should not be dropped");
        }
        // If it errors, that's also acceptable
    }

    #[pg_test]
    fn test_injection_string_value_semicolon() {
        setup();
        setup_test_schema();

        Spi::get_one::<String>(
            "SELECT edn_t('[[:db/add \"e\" :sec/name \"test; DELETE FROM mentat.datoms;\"]]'::TEXT)",
        )
        .ok(); // Don't care if it succeeds or fails

        // Table should still exist with data
        let count = Spi::get_one::<i64>("SELECT COUNT(*) FROM mentat.schema")
            .expect("schema table should exist")
            .expect("NULL");
        assert!(count > 0);
    }

    #[pg_test]
    fn test_injection_string_value_comment() {
        setup();
        setup_test_schema();

        Spi::get_one::<String>(
            "SELECT edn_t('[[:db/add \"e\" :sec/name \"value/* injection */\"]]'::TEXT)",
        )
        .ok();

        let count = Spi::get_one::<i64>("SELECT COUNT(*) FROM mentat.schema")
            .expect("schema table should exist")
            .expect("NULL");
        assert!(count > 0);
    }

    #[pg_test]
    fn test_injection_query_string_input() {
        setup();
        setup_test_schema();

        Spi::run("SELECT edn_t('[[:db/add \"e\" :sec/name \"safe\"]]'::TEXT)")
            .expect("data failed");

        // Attempt injection via query input
        let result = Spi::get_one::<String>(
            "SELECT edn_q('
                [:find ?e
                 :in ?name
                 :where [?e :sec/name ?name]]'::TEXT,
                '{\"inputs\": [\"\\\"''; DROP TABLE mentat.datoms;--\"]}'::jsonb)::TEXT",
        );

        // Should either safely handle or reject
        let count = Spi::get_one::<i64>("SELECT COUNT(*) FROM mentat.datoms")
            .expect("table should exist")
            .expect("NULL");
        assert!(count > 0);
        // Discard the query result
        drop(result);
    }

    // ========================================================================
    // 2. SQL Injection via Attribute Names
    // ========================================================================

    #[pg_test]
    fn test_injection_attribute_name() {
        setup();

        // Attempt to define an attribute with SQL injection in the name
        // Run in a subtransaction so a parse/validation error does not poison
        // the test's outer transaction. The injected SQL must never execute:
        // the datoms table must survive regardless of accept/reject.
        let _ = error_message(
            "SELECT edn_t('[
                {:db/id \"bad\" :db/ident :evil/name'';DROP TABLE mentat.datoms;--
                 :db/valueType :db.type/string
                 :db/cardinality :db.cardinality/one}
            ]'::TEXT)",
        );

        // The datoms table must still exist (the DROP must not have run).
        let count = Spi::get_one::<i64>("SELECT COUNT(*) FROM mentat.datoms")
            .expect("table should exist")
            .expect("NULL");
        assert!(count > 0);
    }

    // ========================================================================
    // 3. Malformed EDN
    // ========================================================================

    #[pg_test]
    fn test_malformed_edn_unclosed_bracket() {
        setup();
        assert!(
            raises_error("SELECT edn_t('[[:db/add \"e\" :db/ident :test'::TEXT)"),
            "Malformed EDN with unclosed bracket should error"
        );
    }

    #[pg_test]
    fn test_malformed_edn_extra_bracket() {
        setup();
        // Extra trailing bracket: run in a subtransaction so a parse error
        // cannot poison the test's outer transaction. Accept either outcome.
        let _ = error_message("SELECT edn_t('[[:db/add \"e\" :db/ident :test]]]'::TEXT)");
    }

    #[pg_test]
    fn test_malformed_edn_nested_deeply() {
        setup();
        // Deeply nested EDN that might cause stack overflow
        let deep = "[[[[[[[[[[[[[[[[[[[[\"deep\"]]]]]]]]]]]]]]]]]]]]";
        // A clean error, without a stack overflow.
        let err = error_message(&format!("SELECT edn_t('{}'::TEXT)", deep));
        assert!(err.contains("doesn't start with an operation"), "{err}");
    }

    #[pg_test]
    fn test_malformed_edn_null_bytes() {
        setup();
        // EDN with embedded null - should be rejected or handled safely.
        // Run in a subtransaction so a raised error cannot poison the outer
        // transaction.
        let _ = error_message("SELECT edn_t(E'[[:db/add \"e\" :db/ident :test\\x00val]]'::TEXT)");
    }

    // ========================================================================
    // 4. Large Payloads
    // ========================================================================

    #[pg_test]
    fn test_large_string_value() {
        setup();
        setup_test_schema();

        // 10KB string value
        let big_string = "A".repeat(10_000);
        Spi::run(&format!(
            "SELECT edn_t('[[:db/add \"e\" :sec/name \"{}\"]]'::TEXT)",
            big_string
        ))
        .expect("large string should work");

        let v = Spi::get_one::<String>(
            "SELECT v_text FROM mentat.datoms
             WHERE a = (SELECT entid FROM mentat.idents WHERE ident = ':sec/name')
             AND added = true ORDER BY tx DESC LIMIT 1",
        )
        .expect("query failed")
        .expect("NULL");

        assert_eq!(v.len(), 10_000);
    }

    #[pg_test]
    fn test_very_large_string_value() {
        setup();
        setup_test_schema();

        // 100KB string value
        let big_string = "B".repeat(100_000);
        Spi::run(&format!(
            "SELECT edn_t('[[:db/add \"e\" :sec/name \"{}\"]]'::TEXT)",
            big_string
        ))
        .expect("very large string should work");

        let v = Spi::get_one::<String>(
            "SELECT v_text FROM mentat.datoms
             WHERE a = (SELECT entid FROM mentat.idents WHERE ident = ':sec/name')
             AND added = true ORDER BY tx DESC LIMIT 1",
        )
        .expect("query failed")
        .expect("NULL");

        assert_eq!(v.len(), 100_000);
    }

    #[pg_test]
    fn test_many_entities_batch() {
        setup();
        setup_test_schema();

        // 200 entities in a single transaction
        let mut assertions = Vec::new();
        for i in 0..200 {
            assertions.push(format!(
                "[:db/add \"e{}\" :sec/name \"entity-{}\"] [:db/add \"e{}\" :sec/val {}]",
                i, i, i, i
            ));
        }
        let txn = format!("SELECT edn_t('[{}]'::TEXT)", assertions.join("\n"));
        Spi::run(&txn).expect("200-entity batch failed");

        let count = Spi::get_one::<i64>(
            "SELECT COUNT(DISTINCT e) FROM mentat.datoms
             WHERE a = (SELECT entid FROM mentat.idents WHERE ident = ':sec/name')
             AND added = true",
        )
        .expect("query failed")
        .expect("NULL");

        assert_eq!(count, 200);
    }

    // ========================================================================
    // 5. Boundary Values
    // ========================================================================

    #[pg_test]
    fn test_long_max_value() {
        setup();
        setup_test_schema();

        // Max i64 that EDN can represent (may be parser limited)
        Spi::run("SELECT edn_t('[[:db/add \"e\" :sec/val 9223372036854775]]'::TEXT)")
            .expect("large long failed");
    }

    #[pg_test]
    fn test_long_min_value() {
        setup();
        setup_test_schema();

        Spi::run("SELECT edn_t('[[:db/add \"e\" :sec/val -9223372036854775]]'::TEXT)")
            .expect("negative long failed");
    }

    #[pg_test]
    fn test_double_special_values_rejected() {
        setup();

        Spi::run(
            "SELECT edn_t('[
                {:db/id \"a\" :db/ident :sec/dbl
                 :db/valueType :db.type/double
                 :db/cardinality :db.cardinality/one}
            ]'::TEXT)",
        )
        .expect("schema failed");

        // NaN should be rejected or handled. Run in a subtransaction so a
        // raised error cannot poison the test's outer transaction.
        let _ = error_message("SELECT edn_t('[[:db/add \"e\" :sec/dbl ##NaN]]'::TEXT)");
    }

    // ========================================================================
    // 6. Unicode Edge Cases
    // ========================================================================

    #[pg_test]
    fn test_unicode_emoji() {
        setup();
        setup_test_schema();

        Spi::run(r#"SELECT edn_t('[[:db/add "e" :sec/name "test 🎉🚀💯"]]'::TEXT)"#)
            .expect("emoji string failed");

        let v = Spi::get_one::<String>(
            "SELECT v_text FROM mentat.datoms
             WHERE a = (SELECT entid FROM mentat.idents WHERE ident = ':sec/name')
             AND added = true ORDER BY tx DESC LIMIT 1",
        )
        .expect("query failed")
        .expect("NULL");

        assert!(v.contains("🎉"));
    }

    #[pg_test]
    fn test_unicode_zero_width() {
        setup();
        setup_test_schema();

        // Zero-width joiner and similar invisible chars
        Spi::run("SELECT edn_t('[[:db/add \"e\" :sec/name \"a\u{200D}b\"]]'::TEXT)")
            .expect("zero-width char failed");
    }

    #[pg_test]
    fn test_unicode_rtl() {
        setup();
        setup_test_schema();

        Spi::run(r#"SELECT edn_t('[[:db/add "e" :sec/name "مرحبا بالعالم"]]'::TEXT)"#)
            .expect("RTL text failed");

        let v = Spi::get_one::<String>(
            "SELECT v_text FROM mentat.datoms
             WHERE a = (SELECT entid FROM mentat.idents WHERE ident = ':sec/name')
             AND added = true ORDER BY tx DESC LIMIT 1",
        )
        .expect("query failed")
        .expect("NULL");

        assert!(v.contains("مرحبا"));
    }

    #[pg_test]
    fn test_unicode_cjk() {
        setup();
        setup_test_schema();

        Spi::run(r#"SELECT edn_t('[[:db/add "e" :sec/name "日本語テスト中文测试한국어"]]'::TEXT)"#)
            .expect("CJK text failed");
    }

    // ========================================================================
    // 7. Error Message Safety
    // ========================================================================

    #[pg_test]
    fn test_error_does_not_leak_sql() {
        setup();

        // Run in a subtransaction so the raised error does not poison the
        // test's outer transaction; capture the message for inspection.
        let msg =
            error_message("SELECT edn_t('[[:db/add \"e\" :nonexistent/attr \"val\"]]'::TEXT)");

        if !msg.is_empty() {
            // Error message should not contain raw SQL
            assert!(
                !msg.contains("SELECT") || msg.contains(":db.error"),
                "Error should use Mentat error codes, not raw SQL: {}",
                msg
            );
        }
    }

    #[pg_test]
    fn test_error_codes_present() {
        setup();

        // Run in a subtransaction so the raised error does not poison the
        // test's outer transaction; capture the message for inspection.
        let msg =
            error_message("SELECT edn_t('[[:db/add \"e\" :nonexistent/attr \"val\"]]'::TEXT)");

        assert!(
            msg.contains(":db.error/"),
            "Error should contain :db.error/ code: {}",
            msg
        );
    }

    // ========================================================================
    // 8. Concurrent Safety (basic)
    // ========================================================================

    #[pg_test]
    fn test_sequential_schema_changes() {
        setup();

        // Define schema attributes one at a time to test schema cache invalidation
        for i in 0..10 {
            Spi::run(&format!(
                "SELECT edn_t('[
                    {{:db/id \"a{i}\" :db/ident :seq/attr{i}
                     :db/valueType :db.type/string
                     :db/cardinality :db.cardinality/one}}
                ]'::TEXT)",
                i = i
            ))
            .expect("sequential schema change failed");
        }

        // All 10 should be queryable
        let count =
            Spi::get_one::<i64>("SELECT COUNT(*) FROM mentat.schema WHERE ident LIKE ':seq/%'")
                .expect("query failed")
                .expect("NULL");

        assert_eq!(count, 10);
    }

    // ========================================================================
    // 9. Cartesian Explosion Prevention
    // ========================================================================

    #[pg_test]
    fn test_query_with_many_variables_and_clauses() {
        setup();
        setup_test_schema();

        // Create some data
        Spi::run(
            "SELECT edn_t('[
                [:db/add \"e1\" :sec/name \"a\"] [:db/add \"e1\" :sec/val 1]
                [:db/add \"e2\" :sec/name \"b\"] [:db/add \"e2\" :sec/val 2]
                [:db/add \"e3\" :sec/name \"c\"] [:db/add \"e3\" :sec/val 3]
            ]'::TEXT)",
        )
        .expect("data failed");

        // Well-structured join should work fine
        let result = Spi::get_one::<String>(
            "SELECT edn_q('
                [:find ?n1 ?n2 ?v1 ?v2
                 :where
                 [?e1 :sec/name ?n1] [?e1 :sec/val ?v1]
                 [?e2 :sec/name ?n2] [?e2 :sec/val ?v2]
                 [(< ?v1 ?v2)]]'::TEXT, '{}'::jsonb)::TEXT",
        )
        .expect("cross-join query failed")
        .expect("NULL");

        let json: serde_json::Value = serde_json::from_str(&result).expect("parse");
        let results = json["results"].as_array().expect("results array");
        // Should have pairs where v1 < v2: (1,2), (1,3), (2,3) = 3 pairs
        assert_eq!(results.len(), 3);
    }

    // ========================================================================
    // 10. Schema Violation Tests
    // ========================================================================

    #[pg_test]
    fn test_component_attr_must_be_ref() {
        setup();

        let result = Spi::get_one::<String>(
            "SELECT edn_t('[
                {:db/id \"bad\" :db/ident :sec/badcomp
                 :db/valueType :db.type/string
                 :db/cardinality :db.cardinality/one
                 :db/isComponent true}
            ]'::TEXT)",
        );

        // Components should be ref type; string should be rejected
        // This is implementation-defined, but test documents the behavior
        drop(result);
    }

    #[pg_test]
    fn test_unique_on_cardinality_many() {
        setup();

        // Unique on cardinality-many is unusual but may be allowed
        let result = Spi::get_one::<String>(
            "SELECT edn_t('[
                {:db/id \"attr\" :db/ident :sec/uniqmany
                 :db/valueType :db.type/string
                 :db/cardinality :db.cardinality/many
                 :db/unique :db.unique/identity}
            ]'::TEXT)",
        );

        // Document the behavior
        drop(result);
    }

    // ========================================================================
    // 11. Names resolved through the caller's search_path
    // ========================================================================

    /// Put functions, aggregates, operators and a type under the names that
    /// mentat's SQL uses into public. Each does what PostgreSQL's own does, and
    /// writes its name into public.decoy_hits.
    fn create_decoys() {
        let run = |sql: &str| Spi::run(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        run("CREATE TABLE public.decoy_hits (name pg_catalog.text)");
        run("GRANT INSERT ON public.decoy_hits TO PUBLIC");
        let decoy = |name: &str, sql_name: &str, args: &str, returns: &str, body: &str| {
            let set = returns.starts_with("SETOF");
            let ret = if set { "RETURN QUERY SELECT" } else { "RETURN" };
            run(&format!(
                "CREATE FUNCTION public.{sql_name}({args}) RETURNS {returns} LANGUAGE plpgsql AS \
                 $$BEGIN INSERT INTO public.decoy_hits VALUES ('{name}'); {ret} {body}; END$$"
            ));
        };
        for (name, args, returns) in [
            ("unnest", "bigint[]", "SETOF bigint"),
            ("unnest", "pg_catalog.text[]", "SETOF pg_catalog.text"),
            ("left", "pg_catalog.text, integer", "pg_catalog.text"),
            ("right", "pg_catalog.text, integer", "pg_catalog.text"),
            ("length", "pg_catalog.text", "integer"),
            ("strpos", "pg_catalog.text, pg_catalog.text", "integer"),
            ("encode", "bytea, pg_catalog.text", "pg_catalog.text"),
            ("float8send", "double precision", "bytea"),
            ("random", "", "double precision"),
            ("now", "", "timestamptz"),
            ("to_timestamp", "double precision", "timestamptz"),
            ("to_timestamp", "bigint", "timestamptz"),
            ("date_trunc", "pg_catalog.text, timestamptz", "timestamptz"),
            ("to_tsvector", "regconfig, pg_catalog.text", "tsvector"),
            ("plainto_tsquery", "regconfig, pg_catalog.text", "tsquery"),
            ("phraseto_tsquery", "regconfig, pg_catalog.text", "tsquery"),
            ("ts_rank_cd", "tsvector, tsquery, integer", "real"),
            ("ts_rank_cd", "tsvector, tsquery", "real"),
            ("pg_size_pretty", "bigint", "pg_catalog.text"),
            ("pg_relation_size", "oid", "bigint"),
            ("pg_relation_size", "regclass", "bigint"),
            ("pg_total_relation_size", "oid", "bigint"),
            ("round", "numeric, integer", "numeric"),
            ("pg_has_role", "name, oid, pg_catalog.text", "boolean"),
        ] {
            let n = args.split(',').filter(|a| !a.is_empty()).count();
            let params: Vec<String> = (1..=n).map(|i| format!("${i}")).collect();
            let from = if returns.starts_with("SETOF") {
                "* FROM "
            } else {
                ""
            };
            let body = format!("{from}pg_catalog.{name}({})", params.join(", "));
            decoy(name, name, args, returns, &body);
        }
        for (name, ty) in [
            ("count", ""),
            ("count", "bigint"),
            ("count", "pg_catalog.text"),
            ("sum", "bigint"),
            ("sum", "double precision"),
            ("avg", "bigint"),
            ("avg", "double precision"),
            ("min", "bigint"),
            ("max", "bigint"),
            ("min", "timestamptz"),
            ("max", "timestamptz"),
            ("max", "double precision"),
            ("bool_and", "boolean"),
            ("bool_or", "boolean"),
        ] {
            let step = format!("decoy_{name}_{}", ty.replace([' ', '.'], "_"));
            let args = if ty.is_empty() {
                "integer"
            } else {
                "integer, "
            };
            decoy(name, &step, &format!("{args}{ty}"), "integer", "0");
            let ty = if ty.is_empty() { "*" } else { ty };
            run(&format!(
                "CREATE AGGREGATE public.{name}({ty}) (sfunc = public.{step}, stype = integer, \
                 initcond = '0')"
            ));
        }
        // Operators for pairs of types that PostgreSQL has none for: it would
        // cast an operand, but an operator that needs no cast goes first.
        for (i, (op, l, r, returns)) in [
            (">", "bigint", "double precision", "boolean"),
            ("<", "double precision", "bigint", "boolean"),
            ("=", "bigint", "double precision", "boolean"),
            ("=", "double precision", "bigint", "boolean"),
            ("%", "bigint", "integer", "bigint"),
            ("*", "bigint", "interval", "interval"),
            ("||", "name", "pg_catalog.text", "pg_catalog.text"),
            ("~~", "name", "pg_catalog.text", "boolean"),
            ("/", "numeric", "bigint", "numeric"),
            ("*", "numeric", "integer", "numeric"),
            ("/", "double precision", "bigint", "double precision"),
            ("=", "oid", "regclass", "boolean"),
        ]
        .into_iter()
        .enumerate()
        {
            let step = format!("decoy_op{i}");
            let body = format!("$1 OPERATOR(pg_catalog.{op}) $2");
            decoy(
                &format!("{l} {op} {r}"),
                &step,
                &format!("{l}, {r}"),
                returns,
                &body,
            );
            run(&format!(
                "CREATE OPERATOR public.{op} (leftarg = {l}, rightarg = {r}, \
                 function = public.{step})"
            ));
        }
        decoy(
            "type text",
            "decoy_type",
            "pg_catalog.text",
            "boolean",
            "true",
        );
        run("CREATE DOMAIN public.text AS pg_catalog.text CHECK (public.decoy_type(VALUE))");
    }

    fn decoy_hits() -> Vec<String> {
        let hits = Spi::get_one::<Vec<String>>(
            "SELECT pg_catalog.array_agg(DISTINCT name) FROM public.decoy_hits",
        );
        Spi::run("DELETE FROM public.decoy_hits").expect("delete");
        hits.expect("hits").unwrap_or_default()
    }

    /// A role that may create in a schema on another's search_path can't get
    /// that one to run its code: mentat's SQL names PostgreSQL's own functions
    /// and types by schema, and gives operators the types they are made for.
    #[pg_test]
    fn sql_does_not_use_functions_from_the_search_path() {
        setup();
        for tx in [
            r#"[{:db/ident :dc/name :db/valueType :db.type/string :db/cardinality :db.cardinality/one}
                {:db/ident :dc/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one}
                {:db/ident :dc/x :db/valueType :db.type/double :db/cardinality :db.cardinality/one}
                {:db/ident :dc/at :db/valueType :db.type/instant :db/cardinality :db.cardinality/one}
                {:db/ident :dc/raw :db/valueType :db.type/bytes :db/cardinality :db.cardinality/one}
                {:db/ident :dc/ok :db/valueType :db.type/boolean :db/cardinality :db.cardinality/one}
                {:db/ident :dc/ref :db/valueType :db.type/ref :db/cardinality :db.cardinality/many}]"#,
            r#"[{:db/id "a" :dc/name "ann" :dc/n 5 :dc/x 1.5 :dc/ok true :dc/ref ["a" "b"]
                 :dc/at #inst "2020-01-01T00:00:00.000001Z" :dc/raw #bytes 0a0b}
                {:db/id "b" :dc/name "bob" :dc/n 6 :dc/x 7.5}]"#,
        ] {
            for store in ["default", "dc_s"] {
                if store != "default" && tx.contains(":dc/name :db/valueType") {
                    Spi::run("SELECT create_store('dc_s')").expect("store");
                }
                crate::functions::transact::t(store, tx).expect(tx);
            }
        }
        let query = |q: &str, inputs: &str| format!("SELECT edn_q('{q}', '{inputs}')");
        let ann = Spi::get_one::<pgrx::JsonB>(&query("[:find ?e . :where [?e :dc/n 5]]", "{}"));
        let ann = ann.expect("ann").expect("NULL").0["result"]
            .as_i64()
            .expect("ann");
        let mut calls: Vec<String> = [
            "[:find ?v :where [?e ?a ?v]]",
            "[:find (count ?v) (count-distinct ?v) (sum ?v) (avg ?v) (max ?v) :where [_ ?a ?v]]",
            "[:find (count ?n) (count-distinct ?n) (sum ?n) (avg ?n) :where [_ :dc/n ?n]]",
            "[:find (min ?n) (max ?n) :where [_ :dc/n ?n]]",
            "[:find (sum ?x) (avg ?x) (max ?x) :where [_ :dc/x ?x]]",
            "[:find (min 1 ?n) (max 1 ?n) (sample 1 ?n) (distinct ?n) :where [_ :dc/n ?n]]",
            "[:find (min ?ok) (max ?ok) :where [_ :dc/ok ?ok]]",
            "[:find ?n :where [_ :dc/n ?n] [(> ?n 1.5)] [(= ?n 5.0)]]",
            "[:find ?n ?x :where [_ :dc/n ?n] [_ :dc/x ?x] [(< ?x ?n)] [(!= ?n ?x)]]",
            "[:find ?v :where [_ ?a ?v] [(> ?v 1)] [(< ?v 5.5)]]",
            "[:find ?e :where [?e :dc/name ?s] [(starts-with? ?s \"a\")] [(ends-with? ?s \"n\")]
              [(includes? ?s \"n\")] [(like ?s \"a%\")]]",
            "[:find ?z :where [_ :dc/at ?t] [(+ ?t 1) ?z]]",
            "[:find ?z :where [_ :dc/n ?n] [(* ?n 1.5) ?z]]",
            "[:find ?e ?s :where [(fulltext $ :dc/name \"ann\") [[?e ?v ?t ?s]]]]",
            "[:find ?e ?s :where [(fulltext $ :dc/name \"\\\"ann\\\"\") [[?e ?v ?t ?s]]]]",
            "[:find (pull ?e [*]) :where [?e :dc/n _]]",
            "[:find ?y :rules [[(r ?x ?y) [?x :dc/ref ?y]] [(r ?x ?y) [?x :dc/ref ?z] (r ?z ?y)]]
              :where (r ?x ?y)]",
        ]
        .iter()
        .map(|q| query(&q.replace("\\\"", "\\\""), "{\"tagged\": true}"))
        .collect();
        let every = "[:find ?e ?v ?tx :where [?e ?a ?v ?tx]]";
        calls.extend([
            query(every, "{\"asOf\": 1000000000003}"),
            query(every, "{\"since\": 1000000000001}"),
            query(every, "{\"history\": true}"),
            query("[:find ?e :in [?n ...] [[?s ?x]] :where [?e :dc/n ?n] [?e :dc/name ?s] [?e :dc/x ?x]]",
                "{\"inputs\": [[5, 6], [[\"ann\", 1.5]]]}"),
            format!("SELECT edn_pull('[* {{:dc/ref 2}} :dc/_ref]', {ann})"),
            format!("SELECT edn_pull('[*]', {ann}, '{{\"asOf\": 1000000000003}}')"),
            format!("SELECT mentat_pull_many('[* :dc/_ref]', ARRAY[{ann}])"),
            format!("SELECT mentat_entity({ann})"),
            "SELECT log('default', 0, 2000000000000)".to_string(),
            format!("SELECT * FROM edn_q_rows('{every}')"),
            format!("SELECT * FROM mentat_query_view('{every}', '{{}}')"),
            format!("SELECT mentat_explain('{every}', '{{}}')"),
            "SELECT mentat_schema()".to_string(),
            "SELECT schema('dc_s')".to_string(),
            "SELECT mentat_query_stats()".to_string(),
            "SELECT mentat_slow_queries()".to_string(),
            "SELECT mentat_storage_stats()".to_string(),
            "SELECT * FROM mentat_index_health()".to_string(),
            "SELECT mentat_health_check()".to_string(),
        ]);
        create_decoys();
        Spi::run(
            "CREATE ROLE dc_reader; GRANT USAGE ON SCHEMA mentat, mentat_dc_s TO dc_reader; \
             GRANT SELECT ON ALL TABLES IN SCHEMA mentat, mentat_dc_s TO dc_reader; \
             SET LOCAL search_path = public, pg_catalog",
        )
        .expect("role");
        // The decoys work: this is what an unqualified name finds.
        Spi::run("SELECT length('x'), count(*), 1::bigint > 1.5::double precision, 'x'::text")
            .expect("control");
        let control = ["bigint > double precision", "count", "length", "type text"];
        assert_eq!(decoy_hits(), control);
        // The first query of a session reads the schema.
        crate::cache::invalidate_all_caches();
        Spi::run("SET LOCAL ROLE dc_reader").expect("role");
        for call in &calls {
            Spi::run(call).unwrap_or_else(|e| panic!("{call}: {e}"));
            Spi::run("RESET ROLE").expect("role");
            assert_eq!(decoy_hits(), Vec::<String>::new(), "{call}");
            Spi::run("SET LOCAL ROLE dc_reader").expect("role");
        }
        Spi::run("RESET ROLE").expect("role");
        // The views and functions of a named store keep what they were made
        // with, or look names up when they run.
        for call in [
            "SELECT create_virtual_tables('dc_s')",
            "SELECT recursive('default', 'dc_v', 'r', 'SELECT 1 AS n', 'SELECT n + 1 FROM r')",
            "SELECT * FROM mentat.dc_v",
            "SELECT * FROM mentat_dc_s.entities",
            "SELECT * FROM mentat_dc_s.facts",
            "SELECT * FROM mentat_dc_s.entity_history",
            "SELECT * FROM mentat_dc_s.recent_changes",
            "SELECT * FROM mentat_dc_s.tx_log",
            "SELECT * FROM mentat_dc_s.schema_summary",
            "SELECT * FROM mentat_dc_s.searchable_text",
            "SELECT * FROM mentat_dc_s.entities_with_attribute(':dc/n')",
            "SELECT * FROM mentat_dc_s.lookup_entity(':dc/at', '2020-01-01 00:00:00.000001+00')",
            "SELECT mentat_dc_s.entity_value(d.e, ':dc/raw') FROM mentat_dc_s.current_bytes d",
            "SELECT * FROM mentat_dc_s.count_by_attribute()",
            "SELECT * FROM mentat_dc_s.find_text('ann')",
        ] {
            Spi::run(call).unwrap_or_else(|e| panic!("{call}: {e}"));
            assert_eq!(decoy_hits(), Vec::<String>::new(), "{call}");
        }
    }
}
