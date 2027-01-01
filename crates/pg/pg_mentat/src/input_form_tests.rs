// A value given in :in takes the type of the place it is used in, in every
// binding form. A uuid, an instant, a keyword or a boolean used to match
// nothing, everything, or raise an SQL error, depending on the form.

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;
    use serde_json::{json, Value};

    const UUID: &str = "ff62d552-6569-4d1b-b667-04703041dfc4";
    const MICROS: i64 = 1_577_836_800_000_000;

    /// One entity with a value of each type, "yes", and one with others, "no".
    fn setup() -> i64 {
        crate::ensure_extension_loaded();
        Spi::run("SELECT bootstrap_schema()").expect("bootstrap_schema failed");
        let tx = |edn: &str| crate::functions::transact::mentat_transact(edn).expect(edn);
        let attrs: Vec<String> = [
            "ref", "boolean", "long", "double", "instant", "string", "keyword", "uuid", "bytes",
        ]
        .iter()
        .map(|t| {
            format!(
                "{{:db/ident :i/{t} :db/valueType :db.type/{t} \
                 :db/cardinality :db.cardinality/one}}"
            )
        })
        .collect();
        tx(&format!(
            "[{} {{:db/ident :i/id :db/valueType :db.type/string \
              :db/cardinality :db.cardinality/one :db/unique :db.unique/identity}}
             {{:db/ident :i/key :db/valueType :db.type/uuid \
              :db/cardinality :db.cardinality/one :db/unique :db.unique/value}}]",
            attrs.join(" ")
        ));
        let r = tx(&format!(
            "[{{:db/id \"y\" :i/id \"yes\" :i/ref \"y\" :i/boolean true :i/long 5 :i/double 5.0
               :i/instant #inst \"2020-01-01T00:00:00Z\" :i/string \"5\" :i/keyword :a/b
               :i/uuid #uuid \"{UUID}\" :i/bytes #bytes 0a0b :i/key #uuid \"{UUID}\"}}
              {{:db/id \"n\" :i/id \"no\" :i/ref \"y\" :i/boolean false :i/long 6 :i/double 6.5
               :i/instant #inst \"2021-01-01T00:00:00Z\" :i/string \":a/b\" :i/keyword :a/c
               :i/uuid #uuid \"00000000-0000-0000-0000-000000000001\" :i/bytes #bytes 0c}}]"
        ));
        let r: Value = serde_json::from_str(&r).expect("report");
        r["tempids"]["y"].as_i64().expect("y")
    }

    fn run(query: &str, inputs: Value) -> Result<Value, String> {
        let r = crate::functions::query::mentat_query(query, pgrx::JsonB(inputs))
            .map_err(|e| e.to_string())?;
        Ok(match r.0["result"].clone() {
            Value::Array(mut v) => {
                v.sort_by_key(Value::to_string);
                Value::Array(v)
            }
            v => v,
        })
    }

    /// `value` given for a place of type `ty` finds `want`, in each form and
    /// used in a pattern, in a predicate and in a not.
    fn check(ty: &str, value: &Value, want: &[&str]) {
        let place = format!("[?e :i/id ?id] [?e :i/{ty} ?v]");
        let known = format!("[?e :i/id ?id] [?e :i/{ty} ?x] [(= ?x ?v)]");
        let not = format!("[?e :i/id ?id] (not [?e :i/{ty} ?v])");
        let others: Vec<&str> = ["no", "yes"]
            .into_iter()
            .filter(|i| !want.contains(i))
            .collect();
        for (form, input) in [
            ("?v", value.clone()),
            ("[?v]", json!([value])),
            ("[?v _]", json!([value, 1])),
            ("[?v ...]", json!([value])),
            ("[[?v]]", json!([[value]])),
            ("[[?v _]]", json!([[value, 1]])),
        ] {
            for (clauses, want) in [(&place, want), (&known, want), (&not, &others[..])] {
                let query = format!("[:find [?id ...] :in $ {form} :where {clauses}]");
                assert_eq!(
                    run(&query, json!({"inputs": [input]})),
                    Ok(json!(want)),
                    "{query} {input}"
                );
            }
        }
    }

    #[pg_test]
    fn plain_values_take_the_type_of_their_place() {
        let y = setup();
        for (ty, value, want) in [
            ("boolean", json!(true), &["yes"][..]),
            ("long", json!(5), &["yes"]),
            ("long", json!(5.5), &[]),
            ("long", json!("5"), &[]),
            ("double", json!(5), &["yes"]),
            ("double", json!(6.5), &["no"]),
            ("instant", json!("2020-01-01T00:00:00Z"), &["yes"]),
            ("instant", json!("2020-01-01T01:00:00+01:00"), &["yes"]),
            ("instant", json!("2020-01-01"), &["yes"]),
            ("instant", json!(MICROS), &["yes"]),
            ("instant", json!("not a date"), &[]),
            ("string", json!("5"), &["yes"]),
            ("string", json!(5), &[]),
            // A plain string that starts with ':' is a keyword.
            ("string", json!(":a/b"), &[]),
            ("keyword", json!(":a/b"), &["yes"]),
            ("uuid", json!(UUID), &["yes"]),
            ("uuid", json!(UUID.to_uppercase()), &["yes"]),
            ("uuid", json!("5"), &[]),
            ("bytes", json!("0a0b"), &["yes"]),
            ("ref", json!(y), &["no", "yes"]),
            ("ref", json!([":i/id", "yes"]), &["no", "yes"]),
            ("ref", json!([":i/key", UUID]), &["no", "yes"]),
            ("ref", json!([":i/id", "nobody"]), &[]),
        ] {
            check(ty, &value, want);
        }
    }

    /// A value has the type of its typed places in the others too, which can
    /// hold a value of any type: JSON writes an entity as a number.
    #[pg_test]
    fn a_typed_place_types_the_others() {
        let y = setup();
        let or = "(or [(= 1 1)] [(= 2 2)]) ".repeat(5);
        for (typed, untyped, value, want) in [
            (
                "[?v :i/id \"yes\"]",
                "[?f _ ?v]",
                json!(y),
                &["no", "yes"][..],
            ),
            ("[?v :i/id \"yes\"]", "[?f ?a ?v]", json!(y), &["no", "yes"]),
            ("[?v :i/id \"yes\"]", "(not [?f _ ?v])", json!(y), &[]),
            (
                "[?v :i/id \"yes\"]",
                "[?f _ ?x] [(= ?x ?v)]",
                json!(y),
                &["no", "yes"],
            ),
            (
                "[?v :i/id \"yes\"]",
                "(or-join [?f ?v] [?f _ ?v] [?f :i/ref ?v])",
                json!(y),
                &["no", "yes"],
            ),
            ("[?v :i/id \"yes\"]", "(r ?f ?v)", json!(y), &["no", "yes"]),
            (
                "[_ :i/instant ?v]",
                "[?f _ ?v]",
                json!("2020-01-01"),
                &["yes"],
            ),
            ("[_ :i/uuid ?v]", "[?f _ ?v]", json!(UUID), &["yes"]),
            (
                "[?f :i/double ?v]",
                "[(/ ?v 2) ?h] [(> ?h 2.2)]",
                json!(5),
                &["yes"],
            ),
            (
                "[(type ?v :db.type/ref)]",
                "[?f _ ?v]",
                json!(y),
                &["no", "yes"],
            ),
            // The attribute has the last word.
            (
                "[?f :i/double ?v]",
                "[(type ?v :db.type/long)]",
                json!(5),
                &[],
            ),
            // A place in a not says nothing about the value outside of it.
            (
                "[_ :i/id _]",
                "[?f _ ?v] (not [?v :i/id _])",
                json!(5),
                &["yes"],
            ),
        ] {
            for (form, input) in [("?v", value.clone()), ("[?v]", json!([value]))] {
                for clauses in [
                    format!("{typed} {untyped}"),
                    format!("{untyped} {typed}"),
                    format!("{or} {typed} {untyped}"),
                ] {
                    let query = format!(
                        "[:find [?id ...] :in {form} :rules [[(r ?x ?y) [?x _ ?y]]] \
                         :where [?f :i/id ?id] {clauses}]"
                    );
                    let got = run(&query, json!({"inputs": [input]}));
                    assert_eq!(got, Ok(json!(want)), "{query} {input}");
                }
            }
        }
        let query = format!(
            "[:find [?id ...] :where [(ground {y}) ?v] [?v :i/id \"yes\"] [?f _ ?v] [?f :i/id ?id]]"
        );
        assert_eq!(run(&query, json!({})), Ok(json!(["no", "yes"])));
    }

    /// Given rows take their type from a type clause, and from a comparison in an or,
    /// also in one that is kept as a condition because it has too many combinations.
    #[pg_test]
    fn given_rows_take_their_type_from_clauses_without_a_place() {
        let y = setup();
        let many = "(or [(= 1 1)] [(= 2 2)]) ".repeat(7);
        let instant = json!("2020-01-01T00:00:00Z");
        let either = "[?f :i/instant ?i] (or [(= ?i ?v)] [(= ?v :none)])";
        for (clauses, value, want) in [
            (
                "[?f _ ?v] [(type ?v :db.type/ref)]".to_string(),
                json!(y),
                &["no", "yes"][..],
            ),
            (
                "[?f _ ?v] [(type ?v :db.type/instant)]".to_string(),
                instant.clone(),
                &["yes"],
            ),
            (either.to_string(), instant.clone(), &["yes"]),
            (format!("{either} {many}"), instant, &["yes"]),
        ] {
            for (form, input) in [
                ("?v", value.clone()),
                ("[?v]", json!([value])),
                ("[?v ...]", json!([value])),
                ("[[?v]]", json!([[value]])),
            ] {
                let query = format!("[:find [?id ...] :in {form} :where [?f :i/id ?id] {clauses}]");
                let got = run(&query, json!({"inputs": [input]}));
                assert_eq!(got, Ok(json!(want)), "{query} {input}");
            }
        }
        let query = format!(
            "[:find [?id ...] :where [?f :i/id ?id] [(ground [{y}]) [?v ...]] [?f _ ?v] \
             [(type ?v :db.type/ref)]]"
        );
        assert_eq!(run(&query, json!({})), Ok(json!(["no", "yes"])));
    }

    /// Two more things that type a value: what the query around a not has bound it to,
    /// and a rule's own patterns.
    #[pg_test]
    fn a_value_is_typed_around_a_not_and_in_a_rule() {
        setup();
        let input = json!({"inputs": ["2020-01-01T00:00:00Z"]});
        for (clauses, want) in [
            (
                "[(get-else $ ?f :i/instant #inst \"1999-01-01T00:00:00Z\") ?v] (not [?f _ ?v])",
                json!([]),
            ),
            ("(r ?f ?v) [?g _ ?v]", json!(["yes"])),
        ] {
            let query = format!(
                "[:find [?id ...] :in ?v :rules [[(r ?x ?y) [?x :i/instant ?y]]] \
                 :where [?f :i/id ?id] {clauses}]"
            );
            assert_eq!(run(&query, input.clone()), Ok(want), "{query}");
        }
    }

    #[pg_test]
    fn tagged_values_have_the_type_of_their_tag() {
        setup();
        let tag = |t: &str, v: Value| json!({"_t": t, "v": v});
        for (ty, value, want) in [
            ("instant", tag("inst", json!(MICROS)), &["yes"][..]),
            ("uuid", tag("uuid", json!(UUID)), &["yes"]),
            ("double", tag("double", json!(5)), &["yes"]),
            ("double", tag("double", json!("Infinity")), &[]),
            ("keyword", tag("keyword", json!(":a/b")), &["yes"]),
            ("string", tag("string", json!(":a/b")), &["no"]),
            ("bytes", tag("bytes", json!("0a0b")), &["yes"]),
            // A type of its own: no match for a value of another.
            ("string", tag("uuid", json!(UUID)), &[]),
        ] {
            check(ty, &value, want);
        }
        for bad in [
            json!({"_t": "inst", "v": "2020"}),
            json!({"_t": "uuid", "v": "x"}),
            json!({"_t": "double", "v": "inf"}),
            json!({"_t": "nope", "v": 1}),
            json!({"v": 1}),
            json!({"_t": "inst", "v": 1, "w": 2}),
        ] {
            for (form, input) in [("?v", bad.clone()), ("[?v ...]", json!([bad]))] {
                let query = format!("[:find ?e :in {form} :where [?e :i/long ?v]]");
                let err = run(&query, json!({"inputs": [input]})).expect_err(&query);
                assert!(err.contains("is not an input value"), "{bad}: {err}");
            }
        }
    }

    /// An input that one branch of an or reads as an entity, a uuid or a
    /// double, and another only passes on, is one value.
    #[pg_test]
    fn one_value_in_every_branch() {
        let y = setup();
        for (value, reads) in [
            (json!(y), "[?v :i/id _]"),
            (json!(UUID), "[?e :i/uuid ?v]"),
            (json!(5.5), "[?e :i/double ?v]"),
            (json!(y), "[_ :i/ref ?v] (not [?v :i/id \"no\"])"),
        ] {
            for (form, input) in [
                ("?v", value.clone()),
                ("[?v _]", json!([value, 1])),
                ("[?v ...]", json!([value])),
                ("[[?v _]]", json!([[value, 1]])),
            ] {
                let or = format!("(or-join [?e ?v] (and {reads} [?e :i/id _]) [?e :i/id _])");
                let query =
                    |find: &str| format!("[:find {find} :in {form} :where [?e :i/id _] {or}]");
                for (find, want) in [
                    ("?v", json!([[value]])),
                    ("(count ?v) .", json!(1)),
                    ("(count-distinct ?v) .", json!(1)),
                ] {
                    let got = run(&query(find), json!({"inputs": [input.clone()]}));
                    assert_eq!(got, Ok(want), "{} {input}", query(find));
                }
            }
        }
        // 5 for a double is 5.0 everywhere.
        let query = "[:find ?v :in ?v :where [?e :i/id _]
                      (or-join [?e ?v] [?e :i/double ?v] [?e :i/id _])]";
        assert_eq!(run(query, json!({"inputs": [5]})), Ok(json!([[5.0]])));
        // As a constant too.
        let query = format!("[:find ?v :where [(ground {y}) ?v] (or [?v :i/id _] [_ :i/long 5])]");
        assert_eq!(run(&query, json!({})), Ok(json!([[y]])), "{query}");
    }

    /// Several relations, an attribute, a variable no pattern binds, empty
    /// collections, and a tuple of the wrong size.
    #[pg_test]
    fn other_input_forms() {
        setup();
        for (query, inputs, want) in [
            (
                "[:find [?id ...] :in [[?id ?n]] [[?n ?k]]
                  :where [?e :i/id ?id] [?e :i/long ?n] [?e :i/keyword ?k]]",
                json!([[["yes", 5], ["no", 6]], [[5, ":a/b"], [6, ":a/b"]]]),
                json!(["yes"]),
            ),
            (
                "[:find [?v ...] :in [?a ...] :where [?e :i/id \"yes\"] [?e ?a ?v]]",
                json!([[":i/long", ":i/keyword"]]),
                json!([":a/b", 5]),
            ),
            (
                "[:find ?id ?s :in [[?id ?s]] :where [?e :i/id ?id] [(> ?s 80)]]",
                json!([[["yes", 95], ["no", 72], ["nobody", 99]]]),
                json!([["yes", 95]]),
            ),
            (
                "[:find [?id ...] :in [?lo ?hi] :where [?e :i/id ?id] [?e :i/long ?n]
                  [(<= ?lo ?n)] [(<= ?n ?hi)]]",
                json!([[6, 10]]),
                json!(["no"]),
            ),
            (
                "[:find [?id ...] :in [?n ...] :where [?e :i/id ?id] [?e :i/long ?n]]",
                json!([[]]),
                json!([]),
            ),
            (
                "[:find [?id ...] :in [?n ...] :where [?e :i/id ?id] (not [?e :i/long ?n])]",
                json!([[]]),
                json!([]),
            ),
            (
                "[:find [?id ...] :in ?k :where [?e :i/id ?id] :limit ?k]",
                json!([1]),
                json!(["no"]),
            ),
        ] {
            let got = run(query, json!({"inputs": inputs.clone()})).expect(query);
            if query.contains(":limit") {
                assert_eq!(got.as_array().map(Vec::len), Some(1), "{query}");
            } else {
                assert_eq!(got, want, "{query} {inputs}");
            }
        }
        for (query, inputs, want) in [
            (
                "[:find ?e :in [?a ?b] :where [?e :i/long ?a]]",
                json!([[1]]),
                "takes 2 values",
            ),
            (
                "[:find ?e :in [[?a]] :where [?e :i/long ?a]]",
                json!([[[1, 2]]]),
                "takes 1 values",
            ),
            (
                "[:find ?e :in ?k :where [?e :i/long _] :limit ?k]",
                json!(["x"]),
                "invalid-limit",
            ),
        ] {
            let err = run(query, json!({"inputs": inputs})).expect_err(query);
            assert!(err.contains(want), "{query}: {err}");
        }
    }

    /// "tagged": true marks the values whose type plain JSON can't tell.
    #[pg_test]
    fn tagged_results() {
        let y = setup();
        let all = |inputs: Value| {
            let r = run(
                "[:find [?r ?b ?l ?d ?i ?s ?k ?u ?x] :where [?e :i/id \"no\"] [?e :i/ref ?r]
                  [?e :i/boolean ?b] [?e :i/long ?l] [?e :i/double ?d] [?e :i/instant ?i]
                  [?e :i/string ?s] [?e :i/keyword ?k] [?e :i/uuid ?u] [?e :i/bytes ?x]]",
                inputs,
            );
            r.expect("all types")
                .as_array()
                .expect("tuple")
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
        };
        let mut want = [
            json!(y),
            json!(false),
            json!(6),
            json!({"_t": "double", "v": 6.5}),
            json!({"_t": "inst", "v": 1_609_459_200_000_000_i64}),
            json!({"_t": "string", "v": ":a/b"}),
            json!(":a/c"),
            json!({"_t": "uuid", "v": "00000000-0000-0000-0000-000000000001"}),
            json!({"_t": "bytes", "v": "0c"}),
        ]
        .map(|v| v.to_string());
        want.sort();
        assert_eq!(all(json!({"tagged": true})), want);
        assert!(!all(json!({})).iter().any(|v| v.contains("_t")));
        // Types that the query can't know before it runs.
        let any = "[:find [?v ...] :where [?e :i/id \"no\"] [?e ?a ?v] (or [?e :i/uuid ?v] \
                   [?e :i/double ?v] [?e :i/string ?v])]";
        assert_eq!(
            run(any, json!({"tagged": true})),
            Ok(json!([
                {"_t": "double", "v": 6.5},
                {"_t": "string", "v": ":a/b"},
                {"_t": "uuid", "v": "00000000-0000-0000-0000-000000000001"},
            ]))
        );
        // A tagged result is an input as it is.
        for ty in ["double", "instant", "uuid", "string", "keyword", "bytes"] {
            let v = run(
                &format!("[:find ?v . :where [?e :i/id \"no\"] [?e :i/{ty} ?v]]"),
                json!({"tagged": true}),
            )
            .expect(ty);
            check(ty, &v, &["no"]);
        }
        let err = run(any, json!({"tagged": 1})).expect_err("tagged: 1");
        assert!(err.contains("\"tagged\" must be a boolean"), "{err}");
    }

    /// JSON has no NaN and no infinity: they are tagged in every result.
    #[pg_test]
    fn doubles_that_json_cannot_hold() {
        setup();
        crate::functions::transact::mentat_transact(
            "[{:i/id \"nan\" :i/double #f NaN} {:i/id \"inf\" :i/double #f +Infinity}]",
        )
        .expect("data");
        for (id, v) in [("nan", "NaN"), ("inf", "Infinity")] {
            let query = format!("[:find ?v . :where [?e :i/id \"{id}\"] [?e :i/double ?v]]");
            let tagged = json!({"_t": "double", "v": v});
            assert_eq!(run(&query, json!({})), Ok(tagged.clone()), "{id}");
            let query = "[:find [?id ...] :in ?v :where [?e :i/id ?id] [?e :i/double ?v]]";
            assert_eq!(run(query, json!({"inputs": [tagged]})), Ok(json!([id])));
        }
    }
}
