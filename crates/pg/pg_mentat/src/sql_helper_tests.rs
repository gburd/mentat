// The small SQL functions around the engine: the ones on `mentat.edn` values,
// the `mentat.*` aliases, and Datalog views.

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;

    fn setup() {
        crate::ensure_extension_loaded();
        Spi::run("SELECT bootstrap_schema()").expect("bootstrap_schema failed");
    }

    /// `expression` as text ("NULL" for null).
    fn eval(expression: &str) -> String {
        Spi::get_one::<String>(&format!("SELECT coalesce(({expression})::text, 'NULL')"))
            .unwrap_or_else(|e| panic!("{expression}: {e}"))
            .unwrap()
    }

    #[pg_test]
    fn edn_value_functions() {
        setup();
        for (expression, expected) in [
            ("mentat.edn_typeof('{:a 1}')", "map"),
            ("mentat.edn_typeof('[1]')", "vector"),
            ("mentat.edn_typeof(':k')", "keyword"),
            ("mentat.edn_typeof('1.5')", "float"),
            ("mentat.edn_typeof('nil')", "nil"),
            ("mentat.edn_typeof(mentat.edn_get_key('{:a [1 2]}', ':a'))", "vector"),
            ("mentat.edn_get_key('{:a 1}', ':b')", "NULL"),
            ("mentat.edn_get_idx('[10 20]', 1)", "20"),
            ("mentat.edn_get_idx('[10 20]', 9)", "NULL"),
            ("edn_nth('[10 20]', 1)", "20"),
            ("mentat.edn_exists('{:a 1}', ':a')", "true"),
            ("mentat.edn_exists('{:a 1}', ':b')", "false"),
            ("mentat.edn_array_length('[1 2]')", "2"),
            ("edn_count('[1 2 3]')", "3"),
            (
                "SELECT string_agg(e::text, ',') FROM mentat.edn_array_elements('[1 :two]') e",
                "1,:two",
            ),
            (
                "SELECT string_agg(k::text, ',' ORDER BY k::text) FROM mentat.edn_map_keys('{:a 1 :b 2}') k",
                ":a,:b",
            ),
            (
                "SELECT string_agg(key::text || value::text, ',' ORDER BY key::text) \
                 FROM mentat.edn_each('{:a 1 :b 2}') AS x(key, value)",
                ":a1,:b2",
            ),
            ("edn_count(edn_keys('{:a 1 :b 2}'))", "2"),
            ("edn_count(edn_values('{:a 1 :b 2}'))", "2"),
            (
                "mentat.edn_to_jsonb('{:a [1 2.5 nil true \"s\" :k]}')",
                "{\":a\": [1, 2.5, null, true, \"s\", \":k\"]}",
            ),
            (
                "mentat.edn_to_jsonb(mentat.jsonb_to_edn('{\"a\": [1, 2.5, null, true, \"s\"]}'))",
                "{\"a\": [1, 2.5, null, true, \"s\"]}",
            ),
            ("mentat.edn_eq('[1]', '[1]')", "true"),
            ("mentat.edn_ne('[1]', '[1]')", "false"),
        ] {
            let expression = match expression.starts_with("SELECT") {
                true => format!("({expression})"),
                false => expression.to_string(),
            };
            assert_eq!(eval(&expression), expected, "{expression}");
        }
        for (kind, value) in [
            ("map", "{}"),
            ("set", "#{1}"),
            ("list", "(1)"),
            ("vector", "[]"),
            ("nil", "nil"),
            ("text", "\"a\""),
            ("keyword", ":a"),
            ("integer", "1"),
            ("float", "1.5"),
            ("boolean", "true"),
        ] {
            assert_eq!(eval(&format!("edn_is_{kind}('{value}')")), "true", "{kind}");
            assert_eq!(eval(&format!("edn_is_{kind}('x')")), "false", "{kind}");
        }
    }

    #[pg_test]
    fn aliases_and_datalog_views() {
        setup();
        Spi::run(
            "SELECT edn_t('[{:db/ident :v/n :db/valueType :db.type/string :db/cardinality :db.cardinality/one}]'),
                    edn_t('[{:v/n \"one\"}]')",
        )
        .expect("data");
        Spi::run(
            "SELECT mentat.create_datalog_view('public.v_n', '[:find ?e ?n :where [?e :v/n ?n]]')",
        )
        .expect("create_datalog_view");
        assert_eq!(eval("(SELECT string_agg(n::text, ',') FROM v_n)"), "one");
        Spi::run("SELECT edn_t('[{:v/n \"two\"}]')").expect("data");
        assert_eq!(eval("(SELECT count(*) FROM v_n)"), "2");
        assert_eq!(
            eval("(SELECT (mentat.datom_value_at_tx(e, ':v/n', tx)).v_text FROM mentat.current_text WHERE v = 'one')"),
            "one"
        );
        assert_eq!(eval("mentat.cache_clear()"), "ok");
        assert_eq!(eval("mentat.cache_stats()->>'size'"), "0");
        assert_eq!(
            eval("mentat.explain('[:find ?n :where [_ :v/n ?n]]')#>>'{datalog_plan,patterns,0,attribute}'"),
            ":v/n"
        );
        assert_eq!(eval("mentat.storage()->'tables' ? 'mentat.stores'"), "true");
    }
}
