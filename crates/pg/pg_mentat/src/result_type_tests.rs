// A query result carries its value's type. The type used to be guessed from
// the text of the value, so the string "02134" came back as the number 2134,
// "true" as a boolean and "NaN" as null.

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;
    use serde_json::{json, Value};

    /// Strings that look like another type, like the encodings the query
    /// compiler has used internally, or like JSON.
    const STRINGS: [&str; 22] = [
        "02134",
        "1e5",
        "-0",
        "+7",
        "42",
        "1.5",
        "true",
        "false",
        "null",
        "inf",
        "NaN",
        "Infinity",
        ":kw",
        "",
        " ",
        "d:1",
        "s",
        "sx",
        "VAR_REF:?n",
        "$1",
        "{\"a\": 1}",
        "[1]",
    ];

    fn setup() {
        crate::ensure_extension_loaded();
        Spi::run("SELECT bootstrap_schema()").expect("bootstrap_schema failed");
        crate::functions::transact::mentat_transact(
            "[{:db/ident :rt/id :db/valueType :db.type/long :db/cardinality :db.cardinality/one}
              {:db/ident :rt/s :db/valueType :db.type/string :db/cardinality :db.cardinality/one
               :db/fulltext true}
              {:db/ident :rt/none :db/valueType :db.type/string :db/cardinality :db.cardinality/one}]",
        )
        .expect("schema");
        let data: Vec<String> = STRINGS
            .iter()
            .enumerate()
            .map(|(i, s)| format!("{{:rt/id {i} :rt/s {}}}", json!(s)))
            .collect();
        crate::functions::transact::mentat_transact(&format!("[{}]", data.join(" ")))
            .expect("data");
    }

    fn q(query: &str, inputs: Value) -> Value {
        crate::functions::query::mentat_query(query, pgrx::JsonB(inputs))
            .unwrap_or_else(|e| panic!("{query}: {e}"))
            .0["result"]
            .clone()
    }

    /// Each stored string comes back as itself, from every kind of query.
    #[pg_test]
    fn strings_that_look_like_other_types_stay_strings() {
        setup();
        let has = "[[(has ?e ?v) [?e :rt/s ?v]]]";
        for (i, s) in STRINGS.iter().enumerate() {
            let e = format!("[?e :rt/id {i}]");
            let lit = json!(s).to_string();
            let scalar = [
                format!("[:find ?v . :where {e} [?e :rt/s ?v]]"),
                format!("[:find ?v . :where {e} [?e ?a ?v] [?e :rt/s ?v]]"),
                format!("[:find (min ?v) . :where {e} [?e :rt/s ?v]]"),
                format!("[:find (max ?v) . :where {e} [?e :rt/s ?v]]"),
                format!("[:find ?v . :where {e} [(get-else $ ?e :rt/s \"x\") ?v]]"),
                format!("[:find ?v . :where {e} [(get-else $ ?e :rt/none {lit}) ?v]]"),
                format!("[:find ?v . :where {e} [(ground {lit}) ?v]]"),
                format!("[:find ?v . :where {e} (or [?e :rt/s ?v] [?e :rt/none ?v])]"),
                format!("[:find ?v . :rules {has} :where {e} (has ?e ?v)]"),
            ];
            for query in &scalar {
                assert_eq!(q(query, json!({})), json!(s), "{query}");
            }
            let find = |f: &str| format!("[:find {f} :where {e} [?e :rt/s ?v]]");
            assert_eq!(q(&find("?v"), json!({})), json!([[s]]), "relation {s:?}");
            assert_eq!(q(&find("[?v ...]"), json!({})), json!([s]), "coll {s:?}");
            assert_eq!(q(&find("[?v ?e]"), json!({}))[0], json!(s), "tuple {s:?}");
            for opts in [
                json!({"asOf": i64::MAX}),
                json!({"since": 0}),
                json!({"history": true}),
            ] {
                assert_eq!(q(&find("?v ."), opts.clone()), json!(s), "{opts} {s:?}");
            }
            let row = Spi::get_one_with_args::<pgrx::JsonB>(
                "SELECT edn_q_rows($1, '{}')",
                &[find("?v").into()],
            );
            assert_eq!(
                row.expect("rows").expect("NULL").0,
                json!([s]),
                "rows {s:?}"
            );
            let col = Spi::get_one_with_args::<String>(
                "SELECT col1 FROM mentat_query_view($1, '{}')",
                &[find("?v").into()],
            );
            assert_eq!(col.expect("view").as_deref(), Some(*s), "view {s:?}");
        }
        assert_eq!(
            q(
                "[:find ?v . :where [(fulltext $ :rt/s \"02134\") [[?e ?v]]]]",
                json!({})
            ),
            json!("02134")
        );
    }
}
