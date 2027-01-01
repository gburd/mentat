// Each variable of a query means one thing wherever it stands: beside an or,
// in a nested or, in the scope of a not-join or or-join, in a rule, and in an
// expression. Every case here returned a wrong answer, or an SQL error, when
// the parts of a query were compiled apart and their text put together.

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;
    use serde_json::{json, Value};

    /// ann 5, bob 10, cid 7 and dee 30; eve has only a name. ann's friends
    /// are bob and cid, bob's is cid, dee's is ann; the bosses are
    /// dee -> cid -> bob -> ann.
    fn setup() {
        crate::ensure_extension_loaded();
        Spi::run("SELECT bootstrap_schema()").expect("bootstrap_schema failed");
        let attr = |name: &str, ty: &str, card: &str, more: &str| {
            format!(
                "{{:db/ident :q/{name} :db/valueType :db.type/{ty} \
                 :db/cardinality :db.cardinality/{card} {more}}}"
            )
        };
        tx(&format!(
            "[{} {} {} {} {} {} {} {} {}]",
            attr("name", "string", "one", ":db/unique :db.unique/identity"),
            attr("age", "long", "one", ""),
            attr("score", "double", "one", ""),
            attr("ok", "boolean", "one", ""),
            attr("kw", "keyword", "one", ""),
            attr("at", "instant", "one", ""),
            attr("friend", "ref", "many", ""),
            attr("boss", "ref", "one", ""),
            attr("bio", "string", "one", ":db/fulltext true"),
        ));
        tx(
            r#"[{:db/id "a" :q/name "ann" :q/age 5 :q/score 1.5 :q/ok true :q/kw :k/x
                :q/at #inst "2020-01-01T00:00:00Z" :q/friend ["b" "c"] :q/bio "quick fox"}
               {:db/id "b" :q/name "bob" :q/age 10 :q/score -2.5 :q/ok false :q/kw :k/y
                :q/at #inst "2021-01-01T00:00:00Z" :q/friend ["c"] :q/boss "a" :q/bio "lazy dog"}
               {:db/id "c" :q/name "cid" :q/age 7 :q/score -10.25 :q/kw :k/x :q/boss "b"
                :q/bio "quick dog"}
               {:db/id "d" :q/name "dee" :q/age 30 :q/score 0.1 :q/boss "c" :q/friend ["a"]}
               {:db/id "e" :q/name "eve"}]"#,
        );
    }

    fn tx(edn: &str) {
        crate::functions::transact::mentat_transact(edn).expect(edn);
    }

    /// The query's answer, or its error. Rows and collections are sorted
    /// unless the query orders them.
    fn answer(query: &str) -> Result<Value, String> {
        let r = crate::functions::query::mentat_query(query, pgrx::JsonB(json!({})))
            .map_err(|e| e.to_string())?;
        Ok(match r.0["result"].clone() {
            Value::Array(mut v) if !query.contains(":order") && !query.contains(" . ") => {
                v.sort_by_key(Value::to_string);
                Value::Array(v)
            }
            v => v,
        })
    }

    fn check(cases: &[(&str, Value)]) {
        setup();
        for (query, want) in cases {
            assert_eq!(answer(query).as_ref(), Ok(want), "{query}");
        }
    }

    /// The names a :where leaves, given that it binds ?n to one.
    fn names(cases: &[(&str, &[&str])]) {
        setup();
        for (clauses, want) in cases {
            let query = format!("[:find [?n ...] :where [?e :q/name ?n] {clauses}]");
            assert_eq!(answer(&query), Ok(json!(want)), "{query}");
        }
    }

    #[pg_test]
    fn expressions_beside_an_or() {
        check(&[
            (
                "[:find ?n ?x :where [?e :q/name ?n] [(ground \"hello\") ?x]
                  (or [?e :q/age 5] [?e :q/age 10])]",
                json!([["ann", "hello"], ["bob", "hello"]]),
            ),
            (
                "[:find ?n ?x :where [?e :q/name ?n] [(get-else $ ?e :q/kw :k/none) ?x]
                  (or [?e :q/age 5] [?e :q/name \"eve\"])]",
                json!([["ann", ":k/x"], ["eve", ":k/none"]]),
            ),
            (
                "[:find ?n ?x :where [?e :q/name ?n] [?e :q/age ?a] [(* ?a 2) ?x]
                  (or [?e :q/kw :k/y] [?e :q/age 30])]",
                json!([["bob", 20], ["dee", 60]]),
            ),
            (
                "[:find [?n ...] :where [(fulltext $ :q/bio \"dog\") [[?e ?t]]] [?e :q/name ?n]
                  (or [?e :q/age 10] [?e :q/age 5])]",
                json!(["bob"]),
            ),
        ]);
    }

    #[pg_test]
    fn nested_or_and_not() {
        names(&[
            (
                "(or (and [?e :q/kw :k/x] (or [?e :q/age 5] [?e :q/age 6])) [?e :q/age 30])",
                &["ann", "dee"],
            ),
            (
                "(or [?e :q/age 5] [?e :q/age 10]) (or [?e :q/kw :k/x] [?e :q/ok false])",
                &["ann", "bob"],
            ),
            (
                "(not (or [?e :q/age 5] (and [?e :q/kw :k/x] [?e :q/age 7])))",
                &["bob", "dee", "eve"],
            ),
            (
                "(not [?e :q/age ?a] (not [?e :q/kw :k/x]))",
                &["ann", "cid", "eve"],
            ),
            (
                "(or-join [?e] (and [?e :q/boss ?x] (or-join [?x] [?x :q/age 7] [?x :q/age 5])))",
                &["bob", "dee"],
            ),
            ("(not [?e ?a 5])", &["bob", "cid", "dee", "eve"]),
        ]);
    }

    /// A variable that a branch does not bind is not bound in a not-join in
    /// it, also if one outside has its name.
    #[pg_test]
    fn a_listed_variable_has_to_be_bound() {
        setup();
        let query = "[:find ?e :where [?e :q/friend ?x]
                      (or-join [?e] (and [?e :q/age 5] (not-join [?e ?x] [?e :q/ok false])))]";
        let err = answer(query).expect_err(query);
        assert!(
            err.contains("Variable ?x of (not-join ...) is not bound"),
            "{err}"
        );
    }

    /// A variable that an or-join or not-join doesn't list is its own.
    #[pg_test]
    fn joins_have_their_own_variables() {
        let friend = "[?e :q/name ?n] [?e :q/friend ?x] [?x :q/name ?f]";
        let cases = [
            (
                format!("{friend} (not-join [?e] [?e :q/friend ?x] [?x :q/name \"bob\"])"),
                json!([["bob", "cid"], ["dee", "ann"]]),
            ),
            (
                format!("{friend} (or-join [?e] (and [?e :q/friend ?x] [?x :q/name \"bob\"]))"),
                json!([["ann", "bob"], ["ann", "cid"]]),
            ),
            // Its ?f is not the outer one: ?x has no friend of another age than 5.
            (
                format!("{friend} (not-join [?x] [?x :q/friend ?f] (not-join [?f] [?f :q/age 5]))"),
                json!([["ann", "cid"], ["bob", "cid"]]),
            ),
        ];
        setup();
        for (clauses, want) in cases {
            let query = format!("[:find ?n ?f :where {clauses}]");
            assert_eq!(answer(&query), Ok(want), "{query}");
        }
    }

    /// A not sees what every kind of clause outside it binds.
    #[pg_test]
    fn not_sees_all_outer_bindings() {
        names(&[
            (
                "[(get-else $ ?e :q/age 5) ?g] (not [?e :q/age ?g])",
                &["eve"],
            ),
            (
                "[(ground [5 7]) [?g ...]] [?e :q/age _] (not [?e :q/age ?g])",
                &["ann", "bob", "cid", "dee"],
            ),
            (
                "[?e :q/age ?a] [(+ ?a 3) ?g] (not [_ :q/age ?g])",
                &["ann", "bob", "dee"],
            ),
            ("[?e :q/age ?a] (not [?o :q/age ?b] [(> ?b ?a)])", &["dee"]),
        ]);
    }

    /// Arithmetic on doubles is not done on whole numbers.
    #[pg_test]
    fn arithmetic_keeps_doubles() {
        check(&[
            (
                "[:find ?s ?x :where [?e :q/score ?s] [(* ?s 2) ?x] :order ?s]",
                json!([[-10.25, -20.5], [-2.5, -5.0], [0.1, 0.2], [1.5, 3.0]]),
            ),
            (
                "[:find ?x . :where [_ :q/age ?a] [(= ?a 5)] [(/ ?a 2.0) ?x]]",
                json!(2.5),
            ),
            (
                "[:find ?x . :where [_ :q/age ?a] [(= ?a 5)] [(/ ?a 2) ?x]]",
                json!(2),
            ),
            (
                "[:find ?x . :where [?e :q/age 5] [?e :q/age ?a] [?e :q/score ?s] [(* ?s ?a) ?x]]",
                json!(7.5),
            ),
            (
                "[:find ?x . :where [?e :q/name \"eve\"] [(get-else $ ?e :q/score -1.5) ?s]
              [(- ?s 1) ?x]]",
                json!(-2.5),
            ),
            (
                "[:find ?x . :where [?e :q/name \"eve\"] [(ground -1) ?x]]",
                json!(-1),
            ),
        ]);
    }

    /// A variable's name can hold any character of a symbol.
    #[pg_test]
    fn names_with_operators_in_them() {
        setup();
        for v in [
            "?x-1", "?a+b", "?a*b", "?x?", "?x!", "?<x", "?x=1", "?x&y", "?x%", "?x$1",
        ] {
            let query = format!(
                "[:find ?z ?w :where [?a :q/age ?x] [?b :q/age {v}] [(= ?x 5)] [(= {v} 30)]
                  [(+ {v} 100) ?z] [(- {v} ?x) ?w]]"
            );
            assert_eq!(answer(&query), Ok(json!([[130, 25]])), "{query}");
        }
    }

    /// Two values compare if they are numbers, or strings and keywords, or of
    /// one type. Any other comparison is false, != too, whether or not the
    /// value's type is known before the query runs.
    #[pg_test]
    fn incompatible_types_do_not_compare() {
        setup();
        // Every value of ann and bob that is no ref: ?v has no type.
        let any = |pred: &str| {
            answer(&format!(
                "[:find [?v ...] :where (or [?e :q/age ?v] [?e :q/name ?v] [?e :q/kw ?v]) \
                 [?e :q/boss _] {pred}]"
            ))
        };
        assert_eq!(any("[(= ?v \"7\")]"), Ok(json!([])));
        assert_eq!(any("[(< ?v \"c\")]"), Ok(json!(["bob"])));
        assert_eq!(
            any("[(> :k/y ?v)]"),
            Ok(json!([":k/x", "bob", "cid", "dee"]))
        );
        // Not the complement of (= ?v "cid"): the numbers are gone too.
        assert_eq!(
            any("[(!= ?v \"cid\")]"),
            Ok(json!([":k/x", ":k/y", "bob", "dee"]))
        );
        assert_eq!(any("[(!= ?v 7)]"), Ok(json!([10, 30])));
        assert_eq!(any("[(type ?v :db.type/long)]"), Ok(json!([10, 30, 7])));
        // A keyword compares with a string by its text, which has no colon.
        assert_eq!(any("[(= ?v \"k/x\")]"), Ok(json!([":k/x"])));
        assert_eq!(any("[(= ?v \":k/x\")]"), Ok(json!([])));
        assert_eq!(any("[(= ?v :k/x)]"), Ok(json!([":k/x"])));
        for (clauses, want) in [
            ("[?e :q/age ?v] [(= ?v \"5\")]", json!([])),
            ("[?e :q/age ?v] [(!= ?v \"5\")]", json!([])),
            ("[?e :q/kw ?v] [(= ?v \"k/x\")]", json!([":k/x"])),
            ("[?e :q/kw ?v] [(= ?v \":k/x\")]", json!([])),
            ("[?e :q/kw ?v] [(> ?v \"k/x\")]", json!([":k/y"])),
            ("[?e :q/kw ?v] [(> ?v :k/x)]", json!([":k/y"])),
            (
                "[?e :q/at ?v] [(< ?v #inst \"2020-06-01T00:00:00Z\")]",
                json!(["2020-01-01T00:00:00.000000Z"]),
            ),
            ("[?e :q/ok ?v] [(!= ?v true)]", json!([false])),
        ] {
            let query = format!("[:find [?v ...] :where {clauses}]");
            assert_eq!(answer(&query), Ok(want), "{query}");
        }
    }

    /// `n` ors of `m` branches each, on ages from `from` up.
    fn ors(n: usize, m: usize, from: usize) -> String {
        let or = |i: usize| {
            let arms = (0..m).map(|j| format!("[?e :q/age {}]", from + i * m + j));
            format!("(or {})", arms.collect::<Vec<_>>().join(" "))
        };
        (0..n).map(or).collect::<Vec<_>>().join(" ")
    }

    /// An or can have any number of branches, and a query any number of ors.
    #[pg_test]
    fn wide_and_many_ors() {
        let wide = ors(1, 600, 6);
        names(&[
            (&wide, &["bob", "cid", "dee"]),
            (&format!("(not {wide})"), &["ann", "eve"]),
            (
                &format!("[?e :q/boss ?b] {wide} (not [?b :q/age 7])"),
                &["bob", "cid"],
            ),
            // 7 is in every one of these.
            (
                &"(or [?e :q/age 7] [?e :q/kw :k/y]) ".repeat(12),
                &["bob", "cid"],
            ),
            (
                &"(or [?e :q/age 7] [(= ?n \"ann\")]) ".repeat(7),
                &["ann", "cid"],
            ),
            (&ors(12, 20, 1), &[]),
        ]);
        let rule = format!("[:find (count ?e) . :rules [[(r ?e) {wide}]] :where (r ?e)]");
        assert_eq!(answer(&rule), Ok(json!(3)));
    }

    /// A wide or beside a pattern on a table without statistics, as after a
    /// large import: its branches are run once, not for each row beside them.
    #[pg_test]
    fn a_wide_or_without_statistics() {
        setup();
        let ages: Vec<String> = (1000..1400).map(|i| format!("{{:q/age {i}}}")).collect();
        tx(&format!("[{}]", ages.join(" ")));
        Spi::run("SET LOCAL mentat.query_timeout_ms = 5000").expect("guc");
        let or = ors(1, 1000, 1001);
        for (clauses, want) in [
            (format!("[?e :q/age _] {or}"), 399),
            (format!("[?e :q/age _] (not {or})"), 5),
        ] {
            let query = format!("[:find (count ?e) . :where {clauses}]");
            assert_eq!(answer(&query), Ok(json!(want)), "{}", &query[..60]);
        }
    }

    /// The SQL grows with the query, not with the number of ways through its
    /// ors and nots, or a query of 1 kB takes gigabytes to plan. What can only
    /// be written out has a limit.
    #[pg_test]
    fn nested_ors_do_not_multiply() {
        setup();
        let nested = |depth: usize| {
            (0..depth).fold("[?e :q/age 7]".to_string(), |inner, i| {
                format!(
                    "(not [?e :q/age _] (or [?e :q/age 7] [?e :q/age {}]) {inner})",
                    100 + i
                )
            })
        };
        let query = |clauses: &str| format!("[:find [?n ...] :where [?e :q/name ?n] {clauses}]");
        let sql = |clauses: &str| {
            let r =
                crate::functions::query::mentat_query_sql(&query(clauses), pgrx::JsonB(json!({})));
            r.map(|r| r.0["sql"].as_str().map_or(0, str::len))
                .map_err(|e| e.to_string())
        };
        assert!(
            sql(&nested(14)).expect("sql") < 60_000,
            "{:?}",
            sql(&nested(14))
        );
        assert_eq!(
            answer(&query(&nested(14))),
            Ok(json!(["ann", "bob", "cid", "dee", "eve"]))
        );
        assert_eq!(
            answer(&query(&nested(15))),
            Ok(json!(["ann", "bob", "dee", "eve"]))
        );
        // Each branch compares with a variable from outside of the or.
        let open =
            "(or (and [?e :q/age 7] [(!= ?n \"x\")]) (and [?e :q/kw :k/x] [(!= ?n \"y\")])) ";
        assert_eq!(answer(&query(&open.repeat(5))), Ok(json!(["ann", "cid"])));
        let not = |n: usize, inner: &str| {
            (0..n).fold(inner.to_string(), |c, _| format!("(not [?e :q/age _] {c})"))
        };
        let patterns =
            "[?e :q/age ?a] [?e :q/score ?s] [?e :q/bio ?b] [?e :q/boss ?o] [?o :q/age ?c] ";
        let three =
            "(or (and [?e :q/age 7] [(!= ?n \"x\")]) (and [?e :q/kw :k/x] [(!= ?n \"y\")]) \
                     (and [?e :q/ok true] [(!= ?n \"z\")])) ";
        for (clauses, limit) in [
            (open.repeat(9), "256 alternatives"),
            (format!("(not {}) ", open.repeat(6)).repeat(9), "1000 parts"),
            (format!("{patterns}{}", three.repeat(4)), "243 MB of memory"),
            (not(51, "[?e :q/age 7]"), "50 nots inside"),
        ] {
            let err = sql(&clauses).expect_err(&clauses);
            assert!(
                err.contains(":db.error/query-too-large") && err.contains(limit),
                "{limit}: {err}"
            );
        }
        assert!(sql(&not(50, "[?e :q/age 7]")).is_ok());
        // A function of a function, and a rule that calls a rule, twice each.
        let sums: String = (0..40)
            .map(|i| format!("[(- ?x{i} ?x{i}) ?x{}] ", i + 1))
            .collect();
        let query = format!("[:find ?x40 . :where [?e :q/name \"ann\"] [?e :q/age ?x0] {sums}]");
        assert_eq!(answer(&query), Ok(json!(0)));
        let rules: String = (0..20)
            .map(|i| format!("[(r{i} ?e) (r{0} ?e) (r{0} ?e)] ", i + 1))
            .collect();
        let query = format!(
            "[:find (count ?e) . :rules [{rules} [(r20 ?e) [?e :q/kw :k/x]]] :where (r0 ?e)]"
        );
        assert_eq!(answer(&query), Ok(json!(2)));
    }

    /// A function that can't take a variable's type is an error, unless the
    /// variable has another type in another branch of an or: then the branch
    /// has no match.
    #[pg_test]
    fn functions_of_the_wrong_type() {
        setup();
        let query = "[:find ?x . :where [?e :q/name ?n] [(+ ?n 1) ?x]]";
        let err = answer(query).expect_err(query);
        assert!(err.contains("takes numbers; ?n is a string"), "{err}");
        let query = "[:find [?x ...] :where (or [?e :q/name ?v] [?e :q/age ?v]) [(+ ?v 1) ?x]
                      :order ?x]";
        assert_eq!(answer(query), Ok(json!([6, 8, 11, 31])));
        // get-else's result is a stored value: 5 does not meet 5.0.
        for (default, want) in [("5.0", json!([])), ("5", json!(["ann"]))] {
            let query = format!(
                "[:find [?n ...] :where [?e :q/name ?n] [?e :q/age ?a] [?o :q/name \"eve\"]
                  [(get-else $ ?o :q/score {default}) ?a]]"
            );
            assert_eq!(answer(&query), Ok(want), "{query}");
        }
    }

    /// That holds whatever other clauses the query has: an or that gives the
    /// variable no other type does not hide the error, and neither does one
    /// inside a not or a rule.
    #[pg_test]
    fn a_wrong_type_is_an_error_if_no_branch_avoids_it() {
        setup();
        let or = "(or [?e :q/kw :k/x] [?e :q/ok false])";
        for clauses in [
            format!("[?e :q/name ?v] {or} [(+ ?v 1) ?x]"),
            "(or [?e :q/name ?v] [?e :q/kw ?v]) [(+ ?v 1) ?x]".to_string(),
            format!("[?e :q/name ?v] (not {or} [(+ ?v 1) ?x])"),
            "[?e :q/name ?v] (r ?e)".to_string(),
        ] {
            let query = format!(
                "[:find ?v :rules [[(r ?e) [?e :q/name ?n] {or} [(+ ?n 1) ?x]]] :where {clauses}]"
            );
            let err = answer(&query).expect_err(&query);
            assert!(err.contains("takes numbers"), "{query}: {err}");
        }
        let sum =
            |v: &str| format!("[:find (sum {v}) . :where [?e :q/name ?n] [?e :q/age ?a] {or}]");
        assert_eq!(answer(&sum("?a")), Ok(json!(22)));
        let err = answer(&sum("?n")).expect_err("sum of names");
        assert!(err.contains("sum takes numbers; ?n is a string"), "{err}");
    }

    /// An attribute that isn't in the schema is an error wherever it is used:
    /// it made a not or missing? keep everyone and a rule keep no one.
    #[pg_test]
    fn unknown_attributes_are_errors_everywhere() {
        setup();
        for clause in [
            "[?e :q/agee 5]",
            "(not [?e :q/agee 5])",
            "(or [?e :q/age 5] [?e :q/agee 5])",
            "[(missing? $ ?e :q/agee)]",
            "[(get-else $ ?e :q/agee 1) ?x]",
            "[(fulltext $ :q/agee \"x\") [[?e ?t]]]",
            "(r ?e)",
        ] {
            let query = format!(
                "[:find ?e :rules [[(r ?e) [?e :q/agee 5]]] :where [?e :q/name _] {clause}]"
            );
            let err = answer(&query).expect_err(&query);
            assert!(
                err.contains(":db.error/unknown-attribute") && err.contains(":q/agee"),
                "{query}: {err}"
            );
        }
    }

    /// The one database a query reads can have a name, as in Datomic.
    #[pg_test]
    fn named_sources() {
        setup();
        for (sources, clauses) in [
            ("$", "[$ ?e :q/age 5]"),
            ("$db", "[$db ?e :q/age 5]"),
            ("$db", "[?e :q/age 5]"),
            (
                "$db",
                "[?e :q/kw :k/x] [(get-else $db ?e :q/age 0) ?a] [(= ?a 5)]",
            ),
        ] {
            let query = format!(
                "[:find ?n . :in {sources} :rules [[(r ?e) {clauses}]]
                  :where [?e :q/name ?n] {clauses} (r ?e)]"
            );
            assert_eq!(answer(&query), Ok(json!("ann")), "{query}");
        }
        for (sources, clause, want) in [
            ("$ $b", "[$b ?e :q/age 5]", ":in declares $ and $b"),
            ("$a $b", "[$b ?e :q/age 5]", ":in declares $a and $b"),
            ("$ $b", "[(missing? $b ?e :q/age)]", ":in declares $ and $b"),
            ("$", "[$b ?e :q/age 5]", ":in does not declare $b"),
        ] {
            let query = format!("[:find ?n :in {sources} :where [$ ?e :q/name ?n] {clause}]");
            let err = answer(&query).expect_err(&query);
            assert!(
                err.contains(":db.error/unsupported-source") && err.contains(want),
                "{query}: {err}"
            );
        }
    }

    /// :limit, :offset, :order and aggregates take effect on every query.
    #[pg_test]
    fn order_limit_and_aggregates() {
        let age = "[?e :q/name ?n] [(get-else $ ?e :q/age 0) ?x]";
        let cases = [
            (
                format!("[:find [?x ...] :where {age} :order ?x]"),
                json!([0, 5, 7, 10, 30]),
            ),
            (
                format!("[:find [?x ...] :where {age} :order (desc ?x) :limit 2]"),
                json!([30, 10]),
            ),
            (
                format!("[:find [?n ...] :where {age} :order ?x :offset 3]"),
                json!(["bob", "dee"]),
            ),
            (
                "[:find (min 2 ?a) . :where [_ :q/age ?a]]".into(),
                json!([5, 7]),
            ),
            (
                "[:find (max 2 ?a) . :where [_ :q/age ?a]]".into(),
                json!([30, 10]),
            ),
            (
                "[:find (count ?e) :where [?e :q/age _]]".into(),
                json!([[4]]),
            ),
            (
                "[:find (sum ?s) . :where [?e :q/name _] [(get-else $ ?e :q/score 0.5) ?s]
               [(> ?s 0.2)]]"
                    .into(),
                json!(2.0),
            ),
        ];
        setup();
        for (query, want) in cases {
            assert_eq!(answer(&query), Ok(want), "{query}");
        }
        // The second value, not the second time the first one is found.
        let second = "[:find ?k . :where [_ :q/kw ?k] :order ?k :offset 1]";
        assert_eq!(answer(second), Ok(json!(":k/y")));
        let sample = |n: usize| {
            let r = answer(&format!("[:find (sample {n} ?a) . :where [_ :q/age ?a]]"));
            r.expect("sample").as_array().expect("array").len()
        };
        assert_eq!((sample(2), sample(9)), (2, 4));
    }

    /// Rules by any name, and with several recursive clauses.
    #[pg_test]
    fn rule_names_and_recursion() {
        setup();
        let (a, b) = (
            format!("{}1", "r".repeat(70)),
            format!("{}2", "r".repeat(70)),
        );
        for (rules, calls, want) in [
            (
                "[(select ?e) [?e :q/age 5]]".to_string(),
                "(select ?e)".to_string(),
                json!(["ann"]),
            ),
            (
                format!("[({a} ?e) [?e :q/kw :k/x]] [({b} ?e) [?e :q/age 5]]"),
                format!("({a} ?e) ({b} ?e)"),
                json!(["ann"]),
            ),
            (
                "[(r ?x ?y) [?x :q/boss ?y]] [(r ?x ?y) [?x :q/boss ?z] (r ?z ?y)]
                 [(r ?x ?y) [?x :q/friend ?z] (r ?z ?y)]"
                    .to_string(),
                "[?d :q/name \"dee\"] (r ?d ?e)".to_string(),
                json!(["ann", "bob", "cid"]),
            ),
            (
                "[(young ?e) [?e :q/age ?a] (or [(< ?a 6)] [(= ?a 7)]) (not [?e :q/ok true])]"
                    .to_string(),
                "(young ?e)".to_string(),
                json!(["cid"]),
            ),
        ] {
            let query = format!("[:find [?n ...] :rules [{rules}] :where [?e :q/name ?n] {calls}]");
            assert_eq!(answer(&query), Ok(want), "{query}");
        }
        // A long to start with, and doubles from the recursive clause.
        let query = "[:find [?v ...] :rules [[(r ?v) [_ :q/age ?v] [(< ?v 6)]]
                      [(r ?v) (r ?w) [(+ ?w 0.5) ?v] [(< ?v 7)]]] :where (r ?v) :order ?v]";
        assert_eq!(answer(query), Ok(json!([5, 5.5, 6.0, 6.5])));
        for (rules, want) in [
            (
                "[(r ?x ?y) [?x :q/boss ?y]] [(r ?x ?y) (r ?x ?z) (r ?z ?y)]",
                "calls the rule 2 times",
            ),
            (
                "[(r ?x ?y) (s ?x ?y)] [(s ?x ?y) (r ?x ?y)]",
                "call each other",
            ),
            (
                "[(r ?x ?y) [?x :q/boss ?y] (not (r ?y ?x))]",
                "calls itself inside a not",
            ),
        ] {
            let query = format!("[:find ?x :rules [{rules}] :where (r ?x ?y)]");
            let err = answer(&query).expect_err(&query);
            assert!(err.contains(want), "{query}: {err}");
        }
    }
}
