// Queries that scripts/pg/fuzz_queries.py made up, with the answers of its
// brute-force evaluator. Each combines or, not, or-join, not-join, rules,
// functions and inputs in a way that nobody wrote by hand. To replace them:
//
//     fuzz_queries.py load && fuzz_queries.py cases 250 <seed> > src/fuzz_cases.json

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;
    use serde_json::{json, Value};

    #[pg_test]
    fn generated_queries_have_the_right_answers() {
        crate::ensure_extension_loaded();
        Spi::run("SELECT bootstrap_schema()").expect("bootstrap_schema failed");
        let file: Value = serde_json::from_str(include_str!("fuzz_cases.json")).expect("cases");
        let list = |v: &Value| v.as_array().expect("array").clone();
        // The first transaction is the schema.
        let mut txs = Vec::new();
        for tx in list(&file["transactions"]) {
            let edn = tx.as_str().expect("EDN");
            let r = crate::functions::transact::mentat_transact(edn).expect(edn);
            let r: Value = serde_json::from_str(&r).expect("report");
            txs.push(r["db-after"]["basis-t"].clone());
        }
        let sorted = |v: &Value| {
            let mut rows: Vec<String> = list(v).iter().map(Value::to_string).collect();
            rows.sort();
            rows
        };
        let cases = list(&file["cases"]);
        assert!(cases.len() >= 200, "{} cases", cases.len());
        for case in cases {
            let query = case[0].as_str().expect("query");
            let mut options = case[1].clone();
            for basis in ["asOf", "since"] {
                if let Some(n) = options[basis].as_u64() {
                    options[basis] = txs[usize::try_from(n).expect("tx") + 1].clone();
                }
            }
            options["tagged"] = json!(true);
            // With many alternatives, an or is compiled another way.
            let many = "(or [(= 1 1)] [(= 2 2)]) ".repeat(5);
            for query in [
                query.to_string(),
                query.replace(":where ", &format!(":where {many}")),
            ] {
                let options = pgrx::JsonB(options.clone());
                let got = crate::functions::query::mentat_query(&query, options)
                    .unwrap_or_else(|e| panic!("{query} {}: {e}", case[1]));
                assert_eq!(
                    sorted(&got.0["results"]),
                    sorted(&case[2]),
                    "{query} {}",
                    case[1]
                );
            }
        }
    }
}
