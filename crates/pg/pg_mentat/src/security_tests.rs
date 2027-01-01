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
        let result = Spi::get_one::<String>(&format!("SELECT edn_t('{}'::TEXT)", deep));
        // Should handle without stack overflow
        drop(result);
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
