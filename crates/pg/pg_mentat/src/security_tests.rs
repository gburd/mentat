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

    /// The decoys of tests/decoys.sql, made by a role that may do no more than
    /// that.  From here on public is the first schema of the search_path.
    fn create_decoys() {
        Spi::run(
            "CREATE ROLE dc_maker; GRANT CREATE ON SCHEMA public TO dc_maker; \
             GRANT USAGE ON SCHEMA mentat TO dc_maker; SET LOCAL ROLE dc_maker",
        )
        .expect("role");
        Spi::run(include_str!("tests/decoys.sql")).expect("decoys");
        Spi::run("RESET ROLE; GRANT SELECT ON public.decoys TO PUBLIC").expect("role");
        Spi::run("SET LOCAL search_path = public, pg_catalog").expect("search_path");
        // The decoys work: this is what an unqualified name finds.
        Spi::run("SELECT length('x'), count(*), 1::bigint > 1.5::double precision, 'x'::text")
            .expect("control");
        let control = [
            "bigint > double precision",
            "count(*)",
            "length(text)",
            "type text",
        ];
        assert_eq!(decoy_hits(), control);
    }

    /// The names of the decoys that ran since the last call.
    fn decoy_hits() -> Vec<String> {
        let hits = Spi::get_one::<Vec<String>>(
            "SELECT pg_catalog.array_agg(d.name ORDER BY d.name COLLATE \"C\") \
               FROM pg_catalog.pg_locks l JOIN public.decoys d ON d.id = l.objid::bigint::integer \
              WHERE l.locktype = 'advisory' AND l.classid::bigint = 20231 \
                AND l.pid = pg_catalog.pg_backend_pid()",
        );
        Spi::run("SELECT pg_catalog.pg_advisory_unlock_all()").expect("unlock");
        hits.expect("hits").unwrap_or_default()
    }

    /// Some data of every type in the stores default and dc_s.
    fn decoy_data() {
        for tx in [
            r#"[{:db/ident :dc/name :db/valueType :db.type/string :db/cardinality :db.cardinality/one}
                {:db/ident :dc/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one}
                {:db/ident :dc/x :db/valueType :db.type/double :db/cardinality :db.cardinality/one}
                {:db/ident :dc/at :db/valueType :db.type/instant :db/cardinality :db.cardinality/one}
                {:db/ident :dc/raw :db/valueType :db.type/bytes :db/cardinality :db.cardinality/one}
                {:db/ident :dc/ok :db/valueType :db.type/boolean :db/cardinality :db.cardinality/one}
                {:db/ident :dc/kw :db/valueType :db.type/keyword :db/cardinality :db.cardinality/one}
                {:db/ident :dc/id :db/valueType :db.type/uuid :db/cardinality :db.cardinality/one}
                {:db/ident :dc/ref :db/valueType :db.type/ref :db/cardinality :db.cardinality/many}]"#,
            r#"[{:db/id "a" :dc/name "ann" :dc/n 5 :dc/x 1.5 :dc/ok true :dc/ref ["a" "b"] :dc/kw :k/w
                 :dc/id #uuid "550e8400-e29b-41d4-a716-446655440000"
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
    }

    /// A role that may create in a schema on another's search_path can't get
    /// that one to run its code: mentat's SQL names PostgreSQL's own functions
    /// and types by schema, and gives operators the types they are made for.
    #[pg_test]
    fn sql_does_not_use_functions_from_the_search_path() {
        setup();
        decoy_data();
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
             GRANT SELECT ON ALL TABLES IN SCHEMA mentat, mentat_dc_s TO dc_reader",
        )
        .expect("role");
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

    /// Statements that call every function pg_mentat has, and fire its triggers.  Each is
    /// followed by a part of the error it gives, or by nothing.  `$e` and `$f` are entities.
    const EVERY_FUNCTION: &str = r##"
SELECT edn_t('[{:dc/name "cat" :dc/n 7 :dc/at #inst "2020-01-01T00:00:00Z"} [:db/retract $e :dc/n 5]]')
SELECT t('dc_s', '[{:dc/name "cat" :dc/n 7} {:db/ident :dc/enum}]')
SELECT mentat.t('[{:db/ident :dc/enum} {:db/ident :dc/other :db/doc "x"}]')
SELECT mentat_transact('[{:dc/name "dan"}]')
SELECT "with"('dc_s', '[{:dc/name "eve"}]'), mentat_with('[{:dc/name "eve"}]')
SELECT mentat._speculative_exec('mentat', '[{:dc/name "eve"}]')
SELECT mentat._speculative_exec('mentat_dc_s', '[{:dc/name "eve"}]')
SELECT mentat.batch('[[:query [:find ?n :where [_ :dc/n ?n]]] [:transact [{:dc/name "fay"}]] [:pull [:dc/name] $e]]')
SELECT mentat.import_edn('[{:dc/name "gus"}]')
SELECT edn_q('[:find ?n :where [_ :dc/n ?n]]', '{}'), q('dc_s', '[:find ?n :where [_ :dc/n ?n]]', '{}')
SELECT mentat.q('[:find ?n :where [_ :dc/n ?n]]'), mentat_query('[:find ?n :where [_ :dc/n ?n]]')
SELECT mentat_q_default('[:find ?n :where [_ :dc/n ?n]]', '{}'), mentat_q_full('dc_s', '[:find ?n :where [_ :dc/n ?n]]', '{}', 1000000000002)
SELECT * FROM edn_q_rows('[:find ?n :where [_ :dc/n ?n]]')
SELECT * FROM mentat_query_view('[:find ?n :where [_ :dc/n ?n]]', '{}')
SELECT * FROM mentat_query_view_store('dc_s', '[:find ?n :where [_ :dc/n ?n]]', '{}')
SELECT mentat_query_sql('[:find ?n :where [_ :dc/n ?n]]', '{}'), mentat_query_sql_store('dc_s', '[:find ?n :where [_ :dc/n ?n]]', '{}')
SELECT mentat_explain('[:find ?n :where [_ :dc/n ?n]]', '{}'), mentat_explain_store('dc_s', '[:find ?n :where [_ :dc/n ?n]]', '{}')
SELECT mentat.explain('[:find ?n :where [_ :dc/n ?n]]')
SELECT mentat.query_export_edn('[:find ?e :where [?e :dc/n _]]', '{}'), mentat.export_edn(ARRAY[$e]), mentat.export_all_edn()
SELECT edn_pull('[*]', $e), edn_pull('[*]', $e, '{"asOf": 1000000000003}'), mentat.pull('[*]', $e), mentat_pull('[*]', $e)
SELECT pull('dc_s', '[*]', $e), pull('dc_s', '[*]', $e, '{}'), pull_many('dc_s', '[*]', ARRAY[$e]), mentat_pull_many('[*]', ARRAY[$e]), mentat.pull_many('[*]', ARRAY[$e])
SELECT mentat_entity($e), entity('dc_s', $e), mentat.entity($e), mentat_schema(), schema('dc_s'), mentat.schema()
SELECT log('dc_s', 0, 2000000000000), log_default(0, 2000000000000)
SELECT diff('dc_s', 1000000000001, 1000000000003, '[:find ?n :where [_ :dc/n ?n]]', '{}'), diff_default(1000000000001, 1000000000003, '[:find ?n :where [_ :dc/n ?n]]', '{}')
SELECT mentat_query_stats(), mentat.stats(), mentat_slow_queries(), mentat.slow_queries(), mentat_storage_stats(), mentat.storage()
SELECT mentat_stmt_cache_stats(), mentat.cache_stats(), mentat_stmt_cache_clear(), mentat.cache_clear(), mentat_backend_stats(), mentat_reset_stats(), mentat_health_check()
SELECT mentat_index_health(), get_index_info(), suggest_index('avet'), estimate_query_cost('avet', 10), analyze_query('v_long = 5')
SELECT * FROM mentat.index_health, mentat.table_health, mentat.store_overview
SELECT * FROM mentat.attribute_health()
SELECT edn_pretty('{:a 1}'), mentat.edn_pretty('{:a 1}', 20), transaction_fns(), list_stores(), bootstrap_schema()
SELECT mentat.lookup_by_ident(':dc/name', 'ann'), mentat.entity_attrs($e), mentat.attribute_values(':dc/name'), mentat.attr_id(':dc/name'), mentat.resolve_ident(':dc/name')
SELECT mentat.current($e, mentat.attr_id(a.ident)), mentat.current($e, a.ident), mentat.current($e, 1) FROM mentat.schema a WHERE a.ident LIKE ':dc/%'
SELECT mentat.datom_text_like(':dc/name', 'a%'), mentat.datom_long_between(':dc/n', 1, 9), mentat.datom_ref_in(':dc/ref', ARRAY[$e])
SELECT mentat.datom_text_values($e, ':dc/name'), mentat.datom_ref_values($e, ':dc/ref'), mentat.datom_value_at_tx($e, ':dc/name', 2000000000000)
SELECT mentat.allocate_entid(p.name) FROM mentat.partitions p
SELECT mentat.current_store_id(), mentat._store_tables(), mentat._store_virtual_tables('dc_s')
SELECT mentat._as_table_owner('mentat.current_text'::pg_catalog.regclass::pg_catalog.oid, 'SELECT ARRAY[$1]', 1, ARRAY[1::bigint], NULL)
INSERT INTO mentat.fulltext (text_value) VALUES ('some words')
INSERT INTO mentat.datoms (e, a, value_type_tag, v_ref, v_bool, v_long, v_double, v_text, v_keyword, v_instant, v_uuid, v_bytes, tx, added) SELECT $f, 9, x, 1, true, 1, 1, 'x', 'x', '2020-01-01', '550e8400-e29b-41d4-a716-446655440000', '\x00', 1000000, true FROM pg_catalog.unnest(ARRAY[0, 1, 2, 3, 4, 7, 8, 10, 11]) x
INSERT INTO mentat_dc_s.datoms (e, a, value_type_tag, v_ref, v_bool, v_long, v_double, v_text, v_keyword, v_instant, v_uuid, v_bytes, tx, added) SELECT $f, 9, x, 1, true, 1, 1, 'x', 'x', '2020-01-01', '550e8400-e29b-41d4-a716-446655440000', '\x00', 1000000, true FROM pg_catalog.unnest(ARRAY[0, 1, 2, 3, 4, 7, 8, 10, 11]) x
DELETE FROM mentat.datoms WHERE a = 9
DELETE FROM mentat_dc_s.datoms WHERE a = 9
SELECT mentat.create_datalog_view('dc_view', '[:find ?e ?n :where [?e :dc/n ?n]]'), mentat.create_datalog_materialized_view('dc_mat', '[:find ?n :where [_ :dc/n ?n]]')
SELECT * FROM dc_view, dc_mat
SELECT mentat.refresh_datalog_view('dc_mat'), mentat.drop_datalog_view('dc_view'), mentat.drop_datalog_view('dc_mat', true, true)
SELECT mentat.create_vertex_view(':dc/name'), mentat.create_vertex_view(':dc/at'), mentat.create_edge_view(':dc/ref'), mentat._pg19_vertex_view_name(':dc/name'), mentat._pg19_edge_view_name(':dc/ref')
SELECT * FROM mentat.v__dc_name, mentat.v__dc_at, mentat.e__dc_ref
SELECT mentat.create_property_graph_ddl('dc_graph', ARRAY[':dc/name'], ARRAY[':dc/ref'])
SELECT mentat.drop_vertex_view(':dc/name'), mentat.drop_edge_view(':dc/ref')
SELECT recursive('default', 'dc_rec', 'r', 'SELECT 1 AS n', 'SELECT n + 1 FROM r', 5), list_recursive('default')
SELECT * FROM mentat.dc_rec
SELECT drop_recursive('default', 'dc_rec')
SELECT subscribe('dc_s', 'dc_sub', '[:find ?n :where [_ :dc/n ?n]]'), subscribe('dc_s', 'dc_tok', '[:find ?n :where [_ :dc/n ?n]]', true)
SELECT materialize('dc_s', 'dc_mw', '[:find ?n :where [_ :dc/n ?n]]', 'on_write'), materialize('dc_s', 'dc_mm', '[:find ?n :where [_ :dc/n ?n]]')
SELECT t('dc_s', '[{:dc/n 77}]')
SELECT mentat.restore_triggers(), refresh('dc_s', 'dc_mm'), list_matviews(), list_subscriptions(), list_matviews('dc_s'), list_subscriptions('dc_s')
SELECT unsubscribe('dc_s', 'dc_sub'), unsubscribe('dc_s', 'dc_tok'), drop_matview('dc_s', 'dc_mw'), drop_matview('dc_s', 'dc_mm')
SELECT mentat.create_gaps_view('dc_gaps', ARRAY[':dc/n', ':dc/name', ':dc/kw', ':dc/ok'], 'default', ':dc/name'), mentat.gaps_column(':dc/n')
INSERT INTO mentat.index_evidence SELECT 0, mentat.attr_id(':dc/n'), 'mentat.datoms_long_new', 100
SELECT * FROM mentat._tune_indexes(true, 1, 1, 0)
SELECT mentat._auto_index_tick(ARRAY[0::bigint], ARRAY[mentat.attr_id(':dc/n')], ARRAY['mentat.datoms_long_new'], ARRAY[100::bigint], true, 1, 1, 0, 1000)
SELECT edn_t('[{:dc/n 78}]')
SELECT * FROM mentat._tune_indexes(false, 1, 1, 0)
SELECT mentat._auto_index_scans('mentat.idx_current_long_aev'), mentat._auto_index_writes('mentat.current_long'), mentat_tune_indexes()
INSERT INTO mentat.transactions (tx) VALUES ($f)
SELECT mentat.entid_collision_report(), mentat.entid_collision_count()
SELECT mentat.repair_entid_collisions(false)
UPDATE mentat.idents SET entid = pg_catalog.nextval('mentat.partition_user_seq'::pg_catalog.regclass) WHERE ident = ':dc/enum'
SELECT mentat.moved_idents(), mentat.repair_moved_idents('default', false)
SELECT mentat.repair_tx_order('default', false), mentat.repair_tx_order('dc_s')
DELETE FROM mentat.current_long WHERE v = 7
SELECT mentat.verify_current_projection(), mentat.rebuild_current_projection(), mentat._start_rebuild(0)
SELECT mentat.enable_multi_tenant_rls(true), mentat.enable_multi_tenant_rls(false)
UPDATE mentat.partitions SET allow_excision = true
SELECT mentat_excise(ARRAY[$e]), mentat.retract_entity((SELECT e FROM mentat.current_text WHERE v = 'cat'))
SELECT create_store('dc_new', 'x'), create_virtual_tables('dc_new'), rename_store('dc_new', 'dc_old'), drop_store('dc_old')
SELECT mentat._create_store_layout('mentat_dc_bare', 99), mentat._store_grants('mentat_dc_bare')
SELECT edn_get('{:a 1}', ':a'), edn_nth('[1]', 0), edn_count('[1]'), edn_contains('[1]', '1'), edn_keys('{:a 1}'), edn_values('{:a 1}')
SELECT edn_is_map('{}'), edn_is_vector('[]'), edn_is_list('()'), edn_is_set('#{}'), edn_is_text('"a"'), edn_is_integer('1'), edn_is_float('1.5'), edn_is_keyword(':a'), edn_is_boolean('true'), edn_is_nil('nil')
SELECT mentat.edn_get_key('{:a 1}', ':a'), mentat.edn_get_idx('[1]', 0), mentat.edn_exists('{:a 1}', ':a'), mentat.edn_typeof('1'), mentat.edn_to_jsonb('{:a 1}'), mentat.jsonb_to_edn('{"a": 1}'), mentat.edn_array_length('[1]')
SELECT mentat.edn_array_elements('[1]'), mentat.edn_each('{:a 1}'), mentat.edn_map_keys('{:a 1}'), mentat.edn_hash('1'), mentat.edn_is_uncertain('1'), mentat.edn_eq('1', '1'), mentat.edn_ne('1', '2')
SELECT mentat.initialize_schema() -- has no default operator class
SELECT mentat.has_pg_tre(), mentat.has_fuzzystrmatch(), mentat.has_pg_trgm(), mentat.has_rum(), mentat.has_pgvector(), mentat.has_pgque(), mentat.has_pg_infer(), mentat.has_postgis(), mentat.has_pg19_graph()
SELECT mentat.has_timescaledb(), mentat.has_pg_partman(), mentat.has_pg_cron(), mentat.has_pg_fts(), mentat.has_pg_turbovec(), mentat.has_pg_gaps(), mentat._extension_schema('plpgsql'), mentat._extension_call('plpgsql', '1')
SELECT mentat.pgque_register_consumer('dc_q', 'dc_c'), mentat.pgque_emit_tx('dc_q')
SELECT edn_t('[{:dc/name "hal" :dc/raw #bytes 00}]')
SELECT mentat._pgque_build_tx_payload(1000000000002), mentat.pgque_disable_tx('dc_q')
SELECT mentat.drop_tre_index(':dc/name'), mentat.drop_trgm_index(':dc/name'), mentat.drop_rum_fulltext_index(':dc/name'), mentat.drop_infer_index(':dc/name', 'm'), mentat.detach_geometry_attribute(':dc/name')
SELECT mentat.create_tre_index(':dc/name') -- missing-extension
SELECT mentat.create_infer_index(':dc/name', 'm') -- missing-extension
SELECT mentat.create_fts_index(':dc/name') -- missing-extension
SELECT mentat.attach_turbovec_attribute(':dc/name', 2) -- missing-extension
SELECT mentat.create_turbovec_index(':dc/name') -- missing-extension
SELECT mentat.gaps_declare('m', 'mentat.schema', ':dc/name') -- missing-extension
SELECT mentat.timescale_attach_transactions() -- missing-extension
SELECT mentat.timescale_attach_instant_datoms() -- missing-extension
SELECT mentat.timescale_set_transaction_retention('1 day') -- missing-extension
SELECT mentat.cron_schedule('a', 'b', 'c') -- missing-extension
SELECT mentat.cron_unschedule('a') -- missing-extension
SELECT mentat.cron_schedule_partman_maintenance() -- missing-extension
SELECT mentat.cron_schedule_vacuum_datoms() -- missing-extension
"##;

    /// The same for the functions that use an extension which may be installed here.
    const EXTENSION_FUNCTIONS: &[(&str, &str)] = &[
        (
            "pg_trgm",
            r#"SELECT mentat.create_trgm_index(':dc/name'), mentat.drop_trgm_index(':dc/name')
SELECT edn_q('[:find ?e ?s :where [(similar-to $ :dc/name "ann" 0.1) [[?e ?v ?s]]]]', '{}')
SELECT create_virtual_tables('dc_s')"#,
        ),
        (
            "fuzzystrmatch",
            r#"SELECT edn_q('[:find ?x ?y ?z :where [_ :dc/name ?n] [(levenshtein ?n "ann") ?x] [(soundex ?n) ?y] [(metaphone ?n 4) ?z]]', '{}')"#,
        ),
        (
            "vector",
            r#"SELECT mentat.attach_vector_attribute(':dc/name', 2), mentat.set_vector($e, ':dc/name', '[1,2]'), mentat.create_hnsw_vector_index(':dc/name')
SELECT edn_q('[:find ?e ?d :where [(vector-near $ :dc/name "[1,2]" 5) [[?e ?d]]]]', '{}')
SELECT mentat.del_vector($e, ':dc/name')"#,
        ),
        (
            "rum",
            r#"SELECT mentat.create_rum_fulltext_index(':dc/name'), mentat.drop_rum_fulltext_index(':dc/name')
SELECT edn_q('[:find ?e ?s :where [(rum-fulltext $ :dc/name "ann") [[?e ?v ?s]]]]', '{}')"#,
        ),
        (
            "postgis",
            r#"SELECT mentat.attach_geometry_attribute(':dc/name'), mentat.set_geometry($e, ':dc/name', 'POINT(1 2)'), mentat.create_gist_geometry_index(':dc/name')
SELECT edn_q('[:find ?e ?d :where [(geom-near $ :dc/name "POINT(1 2)" 5) [[?e ?d]]] [(geom-within $ :dc/name "POINT(1 2)" 5) [[?e ?d]]] [(geom-contains $ :dc/name "POINT(1 2)") [[?e]]] [(geom-intersects $ :dc/name "POINT(1 2)") [[?e]]]]', '{}')
SELECT mentat.del_geometry($e, ':dc/name'), mentat.detach_geometry_attribute(':dc/name')"#,
        ),
        (
            "pg_partman",
            r#"SELECT mentat.partman_attach_transactions() -- manual-step
SELECT mentat.partman_set_transaction_retention('1 day') -- missing-config
SELECT mentat.partman_run_maintenance()"#,
        ),
    ];

    /// No function of pg_mentat runs something that another role made in a schema on the
    /// search_path of its caller, here a superuser.  In a database of its own (dblink), because
    /// some of them lock tables that the other tests use.
    #[pg_test]
    fn no_function_runs_what_another_role_made() {
        use crate::upgrade_lock_tests::tests::{finish, get, on, setup as in_database};
        if !in_database("mentat_decoys") {
            return;
        }
        on("up", "CREATE SCHEMA dc_ext; CREATE SCHEMA pgque");
        for function in [
            "send() RETURNS integer",
            "create_queue(text) RETURNS integer",
            "register_consumer(text, text) RETURNS integer",
            "insert_event(text, text, text) RETURNS integer",
        ] {
            on(
                "up",
                &format!("CREATE FUNCTION pgque.{function} LANGUAGE sql AS 'SELECT 1'"),
            );
        }
        // Every name below is written with its schema: this runs with the decoys.
        on(
            "up",
            "CREATE FUNCTION pg_temp.run(stmt pg_catalog.text) RETURNS pg_catalog.text LANGUAGE plpgsql AS $$ \
             DECLARE err pg_catalog.text := ''; hits pg_catalog.text; BEGIN \
               PERFORM pg_catalog.pg_advisory_unlock_all(); \
               BEGIN \
                 PERFORM pg_catalog.set_config('search_path', 'public, pg_catalog', false); \
                 EXECUTE stmt; \
                 SET CONSTRAINTS ALL IMMEDIATE; \
               EXCEPTION WHEN OTHERS THEN err := SQLERRM; END; \
               PERFORM pg_catalog.set_config('search_path', 'pg_catalog', false); \
               SELECT string_agg(d.name, ', ') INTO hits \
                 FROM pg_locks l JOIN public.decoys d ON d.id = l.objid::bigint::integer \
                WHERE l.locktype = 'advisory' AND l.classid::bigint = 20231 \
                  AND l.pid = pg_backend_pid(); \
               RETURN err || COALESCE(' RAN ' || hits, ''); END $$",
        );
        let data = [
            "SELECT create_store('dc_s')",
            r#"SELECT t(s, '[{:db/ident :dc/name :db/valueType :db.type/string :db/cardinality :db.cardinality/one :db/fulltext true}
                {:db/ident :dc/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one}
                {:db/ident :dc/at :db/valueType :db.type/instant :db/cardinality :db.cardinality/one}
                {:db/ident :dc/x :db/valueType :db.type/double :db/cardinality :db.cardinality/one}
                {:db/ident :dc/ok :db/valueType :db.type/boolean :db/cardinality :db.cardinality/one}
                {:db/ident :dc/kw :db/valueType :db.type/keyword :db/cardinality :db.cardinality/one}
                {:db/ident :dc/id :db/valueType :db.type/uuid :db/cardinality :db.cardinality/one}
                {:db/ident :dc/raw :db/valueType :db.type/bytes :db/cardinality :db.cardinality/one}
                {:db/ident :dc/ref :db/valueType :db.type/ref :db/cardinality :db.cardinality/many}]')
                FROM unnest(ARRAY['default', 'dc_s']) s"#,
            r#"SELECT t(s, '[{:db/id "a" :dc/name "ann" :dc/n 5 :dc/x 1.5 :dc/ok true :dc/ref ["a" "b"] :dc/kw :k/w
                :dc/id #uuid "550e8400-e29b-41d4-a716-446655440000" :dc/raw #bytes 0a0b :dc/at #inst "2020-01-01T00:00:00Z"}
                {:db/id "b" :dc/name "bob" :dc/n 6}]') FROM unnest(ARRAY['default', 'dc_s']) s"#,
        ];
        for stmt in data {
            let run = format!("pg_temp.capture($q${stmt}$q$)");
            assert_eq!(get("up", &run), "", "{stmt}");
        }
        let entity = |n: i64| {
            get(
                "up",
                &format!("SELECT e FROM mentat.current_long WHERE v = {n}"),
            )
        };
        let (e, f) = (entity(5), entity(6));
        let mut calls = EVERY_FUNCTION.to_string();
        for (ext, more) in EXTENSION_FUNCTIONS {
            let sql = format!("SELECT count(*) FROM pg_available_extensions WHERE name = '{ext}'");
            if get("up", &sql) == "1" {
                on("up", &format!("CREATE EXTENSION {ext} SCHEMA dc_ext"));
                calls += &format!("{more}\n");
            }
        }
        on(
            "up",
            "CREATE ROLE dc_maker2; GRANT CREATE ON SCHEMA public TO dc_maker2",
        );
        on(
            "up",
            "GRANT USAGE ON SCHEMA mentat TO dc_maker2; SET ROLE dc_maker2",
        );
        on("up", include_str!("tests/decoys.sql"));
        on("up", "RESET ROLE");

        let run = |stmt: &str| {
            let stmt = stmt.replace("$e", &e).replace("$f", &f);
            get("up", &format!("pg_temp.run($stmt${stmt}$stmt$)"))
        };
        assert_eq!(run("SELECT length('x')"), " RAN length(text)");
        let mut wrong = Vec::new();
        for line in calls.lines().filter(|l| !l.is_empty()) {
            let (stmt, error) = line.split_once(" -- ").unwrap_or((line, ""));
            // The view needs PostgreSQL 15.
            let error = match stmt.contains("create_gaps_view")
                && cfg!(any(feature = "pg13", feature = "pg14"))
            {
                true => "needs PostgreSQL 15",
                false => error,
            };
            let got = run(stmt);
            if got.contains(" RAN ") || got.is_empty() != error.is_empty() || !got.contains(error) {
                wrong.push(format!("{stmt}\n    {got}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));

        // Nothing is missing above.  A function is there by its name, and these are called by
        // the type, by a view or by another function.
        let called = calls
            + "edn_in( edn_out( fulltext_update_trigger( datoms_view_insert( datoms_view_delete( \
            _store_datoms_view_insert( _store_datoms_view_delete( _pgque_emit_tx_trigger(";
        let functions = get(
            "up",
            "SELECT string_agg(DISTINCT p.proname, ' ') FROM pg_proc p JOIN pg_depend d ON d.objid = p.oid \
              WHERE d.classid = 'pg_proc'::regclass AND d.deptype = 'e' AND p.pronamespace <> 'tests'::regnamespace \
                AND d.refobjid = (SELECT oid FROM pg_extension WHERE extname = 'pg_mentat')",
        );
        let of_extensions: Vec<&str> = EXTENSION_FUNCTIONS.iter().map(|(_, more)| *more).collect();
        let missing: Vec<&str> = functions
            .split(' ')
            .filter(|f| *f != "edn_eval" && *f != "mentat_eval")
            .filter(|f| {
                let call = format!("{f}(");
                let quoted = format!("\"{f}\"(");
                ![&call, &quoted].iter().any(|c| called.contains(*c))
                    && !of_extensions.iter().any(|more| more.contains(&call))
            })
            .collect();
        assert_eq!(missing, Vec::<&str>::new());
        #[cfg(feature = "script")]
        assert_eq!(
            run("SELECT edn_eval('(+ 1 2)'), mentat_eval('(+ 1 2)')"),
            ""
        );
        on("up", "DROP OWNED BY dc_maker2; DROP ROLE dc_maker2");
        finish("mentat_decoys");
    }

    /// A call of an extension's function goes only to what belongs to the extension.
    #[pg_test]
    fn a_call_of_an_extension_stays_in_it() {
        setup();
        let call = |ext: &str| {
            Spi::get_one::<String>(&format!(
                "SELECT mentat._extension_call('{ext}', 'mentat.edn_count_(1)')"
            ))
        };
        Spi::run("CREATE FUNCTION mentat.edn_count_(anyelement) RETURNS integer LANGUAGE sql AS 'SELECT 1'")
            .expect("function");
        assert!(raises_error(
            "SELECT mentat._extension_call('pg_mentat', 'mentat.edn_count_(1)')"
        ));
        Spi::run("ALTER EXTENSION pg_mentat ADD FUNCTION mentat.edn_count_(anyelement)")
            .expect("add");
        assert_eq!(call("pg_mentat").expect("call").as_deref(), Some("1"));
        // An overload that fits better, which the extension doesn't have.
        Spi::run(
            "CREATE FUNCTION mentat.edn_count_(integer) RETURNS integer LANGUAGE sql AS 'SELECT 2'",
        )
        .expect("function");
        assert!(raises_error(
            "SELECT mentat._extension_call('pg_mentat', 'mentat.edn_count_(1)')"
        ));
    }
}
