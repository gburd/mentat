// Copyright 2026 Greg Burd
//
// Licensed under the Apache License, Version 2.0 (the "License"); you may not use
// this file except in compliance with the License. You may obtain a copy of the
// License at http://www.apache.org/licenses/LICENSE-2.0
// Unless required by applicable law or agreed to in writing, software distributed
// under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR
// CONDITIONS OF ANY KIND, either express or implied. See the License for the
// specific language governing permissions and limitations under the License.

//! Queries whose answer depends on the type or the scope of a variable: values of different types
//! that SQL takes for equal, fulltext values in the log, variables local to an `or-join`, a
//! `not-join` or a rule, and constants.

use mentat::{Binding, QueryInputs, QueryResults, Queryable, Store, TypedValue, Variable};

const SCHEMA: &str = r#"[
  {:db/ident :v/id :db/valueType :db.type/string  :db/cardinality :db.cardinality/one
   :db/unique :db.unique/identity :db/index true}
  {:db/ident :v/l  :db/valueType :db.type/long    :db/cardinality :db.cardinality/one}
  {:db/ident :v/l2 :db/valueType :db.type/long    :db/cardinality :db.cardinality/one}
  {:db/ident :v/d  :db/valueType :db.type/double  :db/cardinality :db.cardinality/one}
  {:db/ident :v/b  :db/valueType :db.type/boolean :db/cardinality :db.cardinality/one}
  {:db/ident :v/r  :db/valueType :db.type/ref     :db/cardinality :db.cardinality/one}
  {:db/ident :v/i  :db/valueType :db.type/instant :db/cardinality :db.cardinality/one}
  {:db/ident :v/s  :db/valueType :db.type/string  :db/cardinality :db.cardinality/one}
  {:db/ident :v/k  :db/valueType :db.type/keyword :db/cardinality :db.cardinality/one}
  {:db/ident :v/ft :db/valueType :db.type/string  :db/cardinality :db.cardinality/one
   :db/fulltext true :db/index true}]"#;

/// Entity "one" has the value 1 of every type stored as a number.
fn setup() -> Store {
    let mut s = Store::open("").expect("opened");
    s.transact(SCHEMA).expect("schema");
    s.transact(
        r#"[{:db/id "one" :v/id "one" :v/l 1 :v/l2 1 :v/d 1.0 :v/b true :v/r 1 :v/s "1" :v/k :k/x
             :v/i #inst "1970-01-01T00:00:00.000001Z"}
            {:v/id "five" :v/l 5 :v/r "one"}]"#,
    )
    .expect("data");
    s
}

fn text(b: &Binding) -> String {
    match b {
        Binding::Scalar(TypedValue::String(s)) => s.to_string(),
        Binding::Scalar(TypedValue::Keyword(k)) => k.to_string(),
        Binding::Scalar(TypedValue::Long(n)) => n.to_string(),
        Binding::Scalar(TypedValue::Boolean(n)) => n.to_string(),
        Binding::Scalar(TypedValue::Double(n)) => format!("{:?}", n.0),
        b => format!("{b:?}"),
    }
}

/// The rows, each as text, sorted.
fn rows(results: QueryResults) -> Vec<String> {
    let mut v: Vec<String> = match results {
        QueryResults::Scalar(b) => b.iter().map(text).collect(),
        QueryResults::Coll(bs) => bs.iter().map(text).collect(),
        QueryResults::Tuple(t) => t
            .iter()
            .map(|bs| bs.iter().map(text).collect::<Vec<_>>().join(" "))
            .collect(),
        QueryResults::Rel(r) => r
            .rows()
            .map(|bs| bs.iter().map(text).collect::<Vec<_>>().join(" "))
            .collect(),
    };
    v.sort();
    v
}

fn expect(s: &Store, query: &str, want: &[&str]) {
    let out = s
        .q_once(query, None)
        .unwrap_or_else(|e| panic!("{query}: {e}"));
    assert_eq!(rows(out.results), want, "{query}");
}

fn expect_in(s: &Store, query: &str, inputs: QueryInputs, want: &[&str]) {
    let out = s
        .q_once(query, inputs)
        .unwrap_or_else(|e| panic!("{query}: {e}"));
    assert_eq!(rows(out.results), want, "{query}");
}

fn var(name: &str) -> Variable {
    Variable::from_valid_name(name)
}

/// Equal in SQL is not equal: a join, an input or a constant matches only values of its type.
#[test]
fn values_of_different_types_are_different() {
    let s = setup();
    let attrs = |v: &str| {
        format!(
            "[:find [?i ...] :where [?e :v/id \"one\"] [?e {v} ?v] [?e ?a ?v] [?a :db/ident ?i]]"
        )
    };
    expect(&s, &attrs(":v/l"), &[":v/l", ":v/l2"]);
    for a in [":v/d", ":v/b", ":v/r", ":v/i"] {
        expect(&s, &attrs(a), &[a]);
    }
    // The variable can be a long but not a double; the values it is compared with can be both.
    expect(
        &s,
        "[:find [?i ...] :where [?e :v/id \"one\"] (or [?e :v/l ?v] [?e :v/s ?v]) [?e ?a ?v]
          [?a :db/ident ?i]]",
        &[":v/l", ":v/l2", ":v/s"],
    );
    // An `or` of patterns with the same variables in the same places is one pattern in SQL.
    expect(
        &s,
        "[:find [?i ...] :where [?e :v/id \"one\"] [?e :v/l ?v] (or [?e ?a ?v] [?e ?a ?v])
          [?a :db/ident ?i]]",
        &[":v/l", ":v/l2"],
    );
    // Neither side's attribute is known.
    expect(
        &s,
        "[:find ?i ?j :where [?e :v/id \"one\"] [?e ?a ?v] [?e ?b ?v] [?a :db/ident ?i]
          [?b :db/ident ?j] (not [?b :db/ident ?i])]",
        &[":v/l :v/l2", ":v/l2 :v/l"],
    );
    let with = |v: TypedValue, coll: bool| match coll {
        false => QueryInputs::with_value_sequence(vec![(var("?v"), v)]),
        true => QueryInputs::with_collection(var("?v"), vec![v]),
    };
    for (v, want) in [
        (TypedValue::Long(1), &[":v/l", ":v/l2"][..]),
        (TypedValue::Double(1.0.into()), &[":v/d"]),
        (TypedValue::Boolean(true), &[":v/b"]),
        (TypedValue::Ref(1), &[":v/r"]),
        (TypedValue::typed_string("1"), &[":v/s"]),
    ] {
        for (coll, binding) in [(false, "?v"), (true, "[?v ...]")] {
            let q = format!(
                "[:find [?i ...] :in {binding} :where [?e :v/id \"one\"] [?e ?a ?v] [?a :db/ident ?i]]"
            );
            expect_in(&s, &q, with(v.clone(), coll), want);
        }
    }
    let constant = |v: &str| {
        format!("[:find [?i ...] :where [?e :v/id \"one\"] [?e ?a {v}] [?a :db/ident ?i]]")
    };
    // An integer is a long or an entity.
    expect(&s, &constant("1"), &[":v/l", ":v/l2", ":v/r"]);
    expect(&s, &constant("1.0"), &[":v/d"]);
    expect(&s, &constant("true"), &[":v/b"]);
}

/// The same on the log: under as-of and in a history pattern.
#[test]
fn values_of_different_types_are_different_in_the_past() {
    let s = setup();
    let t = s.last_tx_id();
    let as_of = |q: &str| rows(s.q_once_as_of(q, None, t).expect(q).results);
    let join =
        "[:find [?i ...] :where [?e :v/id \"one\"] [?e :v/l ?v] [?e ?a ?v] [?a :db/ident ?i]]";
    assert_eq!(as_of(join), [":v/l", ":v/l2"]);
    let double = "[:find [?i ...] :where [?e ?a 1.0] [?a :db/ident ?i]]";
    assert_eq!(as_of(double), [":v/d"]);
    expect(
        &s,
        "[:find [?i ...] :where [?e :v/id \"one\"] [?e :v/b ?v] [?e ?a ?v _ ?op] [?a :db/ident ?i]]",
        &[":v/b"],
    );
}

/// #370, #372: a fulltext value in the log is the rowid of its text.
#[test]
fn fulltext_values_in_the_past() {
    let mut s = setup();
    let t0 = s.last_tx_id();
    let r = s
        .transact(r#"[{:db/id "x" :v/id "x" :v/ft "hello world"}]"#)
        .unwrap();
    let (x, t1) = (r.tempids["x"], r.tx_id);
    let t2 = s
        .transact(&format!(r#"[[:db/add {x} :v/ft "goodbye"]]"#))
        .unwrap()
        .tx_id;
    let value = "[:find [?v ...] :where [_ :v/ft ?v]]";
    let by_value = r#"[:find [?i ...] :where [?e :v/ft "hello world"] [?e :v/id ?i]]"#;
    let any = format!("[:find [?v ...] :where [{x} ?a ?v]]");
    let past = |q: &str, t| rows(s.q_once_as_of(q, None, t).expect(q).results);
    assert_eq!(past(value, t1), ["hello world"]);
    assert_eq!(past(value, t2), ["goodbye"]);
    assert_eq!(past(by_value, t1), ["x"]);
    assert!(past(by_value, t2).is_empty());
    assert_eq!(past(&any, t1), ["hello world", "x"]);
    let since = |q: &str, t| rows(s.q_once_since(q, None, t).expect(q).results);
    assert_eq!(since(value, t0), ["goodbye"]);
    assert_eq!(since(value, t1), ["goodbye"]);
    let search =
        |word: &str| format!("[:find [?v ...] :where [(fulltext $ :v/ft \"{word}\") [[?e ?v]]]]");
    assert_eq!(past(&search("hello"), t1), ["hello world"]);
    assert!(past(&search("goodbye"), t1).is_empty());
    assert!(past(&search("hello"), t2).is_empty());
    assert_eq!(since(&search("goodbye"), t1), ["goodbye"]);
    assert!(since(&search("goodbye"), t2).is_empty());
    let input = QueryInputs::with_value_sequence(vec![(
        var("?v"),
        TypedValue::typed_string("hello world"),
    )]);
    let q = "[:find [?i ...] :in ?v :where [?e :v/ft ?v] [?e :v/id ?i]]";
    assert_eq!(rows(s.q_once_as_of(q, input, t1).unwrap().results), ["x"]);
    expect(
        &s,
        &format!("[:find ?v ?op :where [{x} :v/ft ?v _ ?op]]"),
        &["goodbye true", "hello world false", "hello world true"],
    );
    expect(
        &s,
        &format!("[:find [?v ...] :where [(tx-data $ {t1}) [[?e _ ?v]]] [?e :v/id _]]"),
        &["hello world", "x"],
    );
}

/// -1 is no entity id, but it is a long.
#[test]
fn negative_integers_can_be_bound() {
    let s = setup();
    expect(&s, "[:find ?l . :where [(ground -1) ?l]]", &["-1"]);
    expect(
        &s,
        "[:find [?l ...] :where [(ground [5 -1]) [?l ...]]]",
        &["-1", "5"],
    );
    expect(
        &s,
        "[:find ?i ?l :where [?e :v/id ?i] [(get-else $ ?e :v/l2 -1) ?l]]",
        &["five -1", "one 1"],
    );
}

/// The type of a variable of a nested `or-join`, and its other variables, stay inside.
#[test]
fn or_join_and_not_join_variables_are_local() {
    let s = setup();
    // Panicked: the inner ?b has no type in the outer one.
    expect(
        &s,
        "[:find [?i ...] :where [?e :v/id ?i]
          (or-join [?e] (and [?e :v/id _] (or-join [?b] [?e :v/r ?b] [?b :v/l _])))]",
        &["five", "one"],
    );
    // ?v is another variable inside.
    expect(
        &s,
        "[:find ?i ?v :where [?e :v/id ?i] [?e :v/l ?v] (or-join [?e] [?e :v/s ?v] [?e :v/r ?v])]",
        &["five 5", "one 1"],
    );
    expect(
        &s,
        "[:find [?i ...] :where [?e :v/id ?i]
          (not (or-join [?e] (and [?e :v/r ?b] [?b :v/id _])))]",
        &["one"],
    );
    expect(
        &s,
        "[:find [?i ...] :where [?e :v/id ?i] (not (not-join [?e] [?e :v/s ?s]))]",
        &["one"],
    );
}

/// ?v is an id in the query and something else in the rule, in every place a clause can have one.
#[test]
fn rule_variables_are_local() {
    let s = setup();
    for (body, want) in [
        ("[(ground 5) ?v] [?f :v/l ?v]", &["five"][..]),
        ("[(ground [5 6]) [?v ...]] [?f :v/l ?v]", &["five"]),
        ("[(ground [5 6]) [?v _]] [?f :v/l ?v]", &["five"]),
        ("[(ground [[5 6]]) [[?v _]]] [?f :v/l ?v]", &["five"]),
        (
            "[?f :v/id _] [(get-else $ ?f :v/s \"none\") ?v] [(like ?v \"n%\")]",
            &["five"],
        ),
        ("[?f _ ?v] [(type ?v :db.type/keyword)]", &["one"]),
        ("[?f :v/l ?v] (or-join [?v] [_ :v/l2 ?v])", &["one"]),
        ("[?f :v/l ?v] (not-join [?v] [_ :v/l2 ?v])", &["five"]),
        ("[?f :v/l _ _ ?v]", &["five", "one"]),
    ] {
        let query =
            format!("[:find [?v ...] :rules [[(r ?f) {body}]] :where [?e :v/id ?v] (r ?e)]");
        expect(&s, &query, want);
    }
    // ?x is one variable for both, and the ?a in the join is neither.
    expect(
        &s,
        "[:find [?i ...] :rules [[(r ?a ?b) [?a :v/id _] (or-join [?b] [?a :v/r ?b])]]
          :where [?x :v/id ?i] (r ?x ?x)]",
        &["one"],
    );
    // In this join neither ?a nor ?b is ?x, and they aren't each other.
    expect(
        &s,
        "[:find [?i ...]
          :rules [[(r ?a ?b) [?a :v/l ?n] [?b :v/l ?n]
                             (or-join [?n] (and [?a :v/l ?n] [?b :v/l2 1]))]]
          :where [?x :v/id ?i] (r ?x ?x)]",
        &["five", "one"],
    );
    // A rule for two equal variables found every pair.
    let same = |args: &str| {
        format!(
            "[:find [?i ...] :rules [[(r ?a ?a) [?a :v/l2 _]]]
              :where [?x :v/id ?i] [?y :v/id _] (r {args})]"
        )
    };
    expect(&s, &same("?x ?x"), &["one"]);
    let e = s.q_once(&same("?x ?y"), None).unwrap_err().to_string();
    assert!(e.contains("?a var in a rule head is duplicated"), "{e}");
}

/// An `or` and a `not` share their variables with the query, but not those local to a rule in them.
#[test]
fn rules_in_or_and_not() {
    let mut s = setup();
    s.transact(r#"[{:v/id "one" :v/ft "a fox"} {:v/id "five" :v/ft "a hen"}]"#)
        .expect("texts");
    let rules = r#"[(fox ?f) [(fulltext $ :v/ft "fox") [[?f ?v]]]]
                   [(hen ?f) [(fulltext $ :v/ft "hen") [[?f ?v]]]]
                   [(l ?f) [?f :v/l ?v]]
                   [(l2 ?f) [?f :v/l2 ?w]]
                   [(any ?f) [?x :v/l ?v]]
                   [(fox-or-l2 ?f) (or (fox ?f) (l2 ?f))]
                   [(name ?n) [(like ?n "o%")] [_ :v/l ?v]]"#;
    for (clause, want) in [
        ("(or (fox ?e) (hen ?e))", &["five", "one"][..]),
        ("(or (l ?e) (l2 ?e))", &["five", "one"]),
        ("(or (fox ?e) [?e :v/l 7])", &["one"]),
        ("(or (fox-or-l2 ?e) [?e :v/l 7])", &["one"]),
        ("(not (fox ?e))", &["five"]),
        ("(not (l2 ?e))", &["five"]),
        ("(not (l ?e) (l2 ?e))", &["five"]),
        ("(not (fox-or-l2 ?e))", &["five"]),
        // One arm can only compare a variable.
        ("(or (name ?v))", &["one"]),
        // No variable is shared.
        ("(not (any ?e))", &[]),
    ] {
        let query = format!("[:find [?v ...] :rules [{rules}] :where [?e :v/id ?v] {clause}]");
        expect(&s, &query, want);
    }
}

/// A variable of a `not-join` or `or-join` that only a nested one mentions, as a variable of its
/// own, is no condition on the body.
#[test]
fn join_variables_that_the_body_does_not_use() {
    let s = setup();
    // One entity has both a :v/l of 1 and the :v/s "1".
    let nested = "(or-join [?s] (and [?e :v/l 1] [?e :v/s ?s]))";
    let other = "(or-join [?s] (and [?e :v/l 5] [?e :v/s ?s]))";
    let ids = |clause: &str| format!("[:find [?i ...] :where [?e :v/id ?i] [_ :v/s ?s] {clause}]");
    let all = ["five", "one"];
    for (clause, want) in [
        (format!("(not-join [?s ?e] {nested})"), &[][..]),
        (format!("(not-join [?s ?e] {other})"), &all),
        (format!("(not-join [?s ?e] (not {nested}))"), &all),
        (
            "(not-join [?s ?e] (not-join [?s] [?e :v/l 1] [?e :v/s ?s]))".to_string(),
            &all,
        ),
        (format!("(or-join [?s ?e] {nested})"), &all),
        (format!("(or-join [?s ?e] {other})"), &[]),
        (format!("(or-join [?s ?e] {nested} {other})"), &all),
        // The inner ?x is another one, also with as many variables in the list as in the arm.
        (
            format!("[?e :v/l ?x] (or-join [?s ?e] (and [_ :v/s ?x] [_ :v/s ?s] {nested}))"),
            &all,
        ),
    ] {
        expect(&s, &ids(&clause), want);
    }
    // The first arm has no value for ?e, unless that is known.
    let clause = format!("(or-join [?s ?e] {nested} [?e :v/l 5])");
    assert!(s.q_once(&ids(&clause), None).is_err());
    let one = s.q_once("[:find ?e . :where [?e :v/id \"one\"]]", None);
    let one = one.unwrap().into_scalar().unwrap().unwrap().into_entid();
    expect_in(
        &s,
        &format!("[:find [?i ...] :in ?e :where [?e :v/id ?i] [_ :v/s ?s] (or-join [?s ?e] {nested} (and [?e :v/l 5] [_ :v/s ?s]))]"),
        QueryInputs::with_value_sequence(vec![(var("?e"), TypedValue::Ref(one.unwrap()))]),
        &["one"],
    );
}

/// The computed tables of a `not-join` body and of the enclosing query had the same names.
#[test]
fn not_join_over_an_or_join() {
    let s = setup();
    let ids = QueryInputs::with_collection(
        var("?i"),
        vec![
            TypedValue::typed_string("one"),
            TypedValue::typed_string("five"),
        ],
    );
    expect_in(
        &s,
        "[:find [?i ...] :in [?i ...] :where (not-join [?i] (or-join [?i] (and [?e :v/id ?i] [?e :v/s _])))]",
        ids,
        &["five"],
    );
}

/// #401: `or` arms that bind one variable to values of different types.
#[test]
fn or_over_attributes_of_different_types() {
    let s = setup();
    expect(
        &s,
        "[:find [?v ...] :where [?e :v/id \"one\"] (or [?e :v/l ?v] [?e :v/b ?v] [?e :v/k ?v])]",
        &["1", ":k/x", "true"],
    );
    let ordered = "[:find ?v :where [?e :v/id _] (or [?e :v/l ?v] [?e :v/d ?v]) :order ?v]";
    expect(&s, ordered, &["1", "1.0", "5"]);
}

/// An arm that a function rules out by the type of its argument emptied the whole `or-join`, or
/// wasn't valid SQL, depending on its place.
#[test]
fn or_join_with_an_arm_of_the_wrong_type() {
    let s = setup();
    let (good, bad) = ("[?e :v/l ?v]", "(and [?f :v/r ?v] [(like ?v \"a%\")])");
    for arms in [format!("{good} {bad}"), format!("{bad} {good}")] {
        for before in ["", "[?g _ ?v]"] {
            expect(
                &s,
                &format!("[:find [?v ...] :where {before} (or-join [?v] {arms})]"),
                &["1", "5"],
            );
        }
        expect(
            &s,
            &format!(
                "[:find [?i ...] :where [?g :v/id ?i] [?g :v/l ?v] (not (or-join [?v] {arms}))]"
            ),
            &[],
        );
        // Every arm of the inner one is empty.
        expect(
            &s,
            &format!("[:find [?v ...] :where (or-join [?v] {arms} (or-join [?v] {bad} {bad}))]"),
            &["1", "5"],
        );
    }
    expect(
        &s,
        &format!("[:find [?v ...] :where (or-join [?v] {bad} {bad})]"),
        &[],
    );
}

/// A comparison with a value of the wrong type is an error only if no clause lets the variable have
/// a right one: here it has no rows.
#[test]
fn comparison_with_a_type_that_another_clause_rules_out() {
    let s = setup();
    let long_or_string = "(or [?e :v/l ?v] [?e :v/s ?v])";
    let string = "(or [_ :v/s ?v] (and [_ :v/s ?v] [_ :v/l _]))";
    let no_long = "(and [_ :v/l ?v] [(like ?v \"a%\")])";
    let no_x = "(and [_ :v/l ?x] [(like ?x \"a%\")])";
    let query = |find: &str, clauses: &str| format!("[:find {find} :where {clauses}]");
    for clauses in [
        format!("(or-join [?v] [_ :v/s ?v] {no_long}) [(!= ?v 5)]"),
        format!("(or-join [?v] {no_long} [_ :v/s ?v]) [(!= ?v 5)]"),
        format!("{long_or_string} {string} [(!= ?v 5)]"),
        format!("(or-join [?v] (and {long_or_string} {string}) [_ :v/s ?v]) [(!= ?v 5)]"),
        // Every arm of the inner or-join is ruled out.
        format!("(or-join [?v] [_ :v/s ?v] (or-join [?v] {no_long} {no_long})) [(!= ?v 5)]"),
        // An arm that can't match, whose ?v could have any type, or isn't looked at.
        "(or-join [?v] [_ :v/s ?v] (and [_ :v/l ?x] [(like ?x \"a%\")] [_ _ ?v])) [(!= ?v 5)]"
            .to_string(),
        format!(
            "(or-join [?v] [_ :v/s ?v] (and (or-join [?x] {no_x} {no_x}) [_ :v/l ?v])) [(!= ?v 5)]"
        ),
        // The ?v of the or-join is another one.
        "[_ :v/r ?v] (or-join [?e] [?e :v/l ?v] [?e :v/b _]) [(!= ?v 5)]".to_string(),
    ] {
        expect(&s, &query("[?v ...]", &clauses), &[]);
    }
    let not = format!("[?e :v/id ?i] {long_or_string} {string} (not [(< ?v 5)])");
    expect(&s, &query("[?i ...]", &not), &["one"]);
    // The type that is ruled out isn't one the results can have.
    let sum = "(or-join [?v] [_ :v/l ?v] (and [_ :v/r ?v] [(like ?v \"a%\")]))";
    expect(&s, &query("(sum ?v) .", sum), &["6"]);
    for clauses in [
        "[_ :v/s ?v]",
        string,
        "(or-join [?v] [_ :v/s ?v] [_ :v/k ?v])",
    ] {
        let e = s.q_once(&query("?v", &format!("{clauses} [(!= ?v 5)]")), None);
        let e = e.expect_err("no clause lets ?v be a number").to_string();
        assert!(e.contains("invalid argument"), "{e}");
    }
}

/// An arm that asks for the type of a variable that it doesn't bind is an error, but not if the
/// query has no rows whatever the arm finds.
#[test]
fn or_join_arm_with_only_a_type() {
    let s = setup();
    let long = "(or-join [?v] [(type ?v :db.type/long)] [_ :v/l ?v])";
    let none = "(or-join [?v] [(type ?v :db.type/long)] [(type ?v :db.type/string)])";
    let query = |clauses: String| format!("[:find [?v ...] :where [_ ?a ?v] {clauses}]");
    for or_join in [long, none] {
        for empty in ["[(type ?a :db.type/string)]", "[_ :v/l \"a string\"]"] {
            expect(&s, &query(format!("{or_join} {empty}")), &[]);
            expect(
                &s,
                &query(format!("[_ :v/l ?v] (not {or_join} {empty})")),
                &["1", "5"],
            );
        }
        for clauses in [or_join.to_string(), format!("(not {or_join})")] {
            let e = s.q_once(&query(clauses), None).expect_err(or_join);
            assert!(e.to_string().contains("unbound variable ?v"), "{e}");
        }
    }
    // The types that the arms ask for rule out the type that a later clause gives ?v.
    for a in [":v/s", ":v/k"] {
        let clauses = format!(
            "(or-join [?v] [(type ?v :db.type/boolean)] [(type ?v :db.type/long)]) [_ {a} ?v]"
        );
        expect(&s, &query(clauses), &[]);
    }
    // Where the type is known, there is nothing left to ask.
    let known = format!("(or-join [?v] [_ :v/s ?v] (and [_ :v/l ?v] {none}))");
    expect(&s, &query(known), &["1", "1", "5"]);
}

/// An `or-join` arm that finds values of any type reads the type from its own table, also if the
/// query around it knows a column with the type.
#[test]
fn or_join_arms_have_their_own_types() {
    let s = setup();
    let values = |clauses: &str| {
        let q = format!("[:find (count ?v) . :where {clauses}]");
        rows(s.q_once(&q, None).expect(&q).results)
    };
    let all = values("[_ _ ?v]");
    assert_ne!(all, ["0"]);
    assert_eq!(values("[_ _ ?v] (or-join [?v] [?f _ ?v] [_ _ ?v])"), all);
}

/// An arm can find values of a type its variable can't have.  The UNION took such a value and the
/// equal one of the right type for the same, and could keep the wrong one: 1 for 1.0.
#[test]
fn or_join_keeps_longs_and_doubles_apart() {
    let s = setup();
    let never = "(and [?e :v/id \"none\"] [?e :v/s ?v])";
    for (a, want) in [(":v/d", ["1", "1.0"]), (":v/l", ["1", "1"])] {
        for arms in [format!("{never} [?e _ ?v]"), format!("[?e _ ?v] {never}")] {
            let query = format!(
                "[:find [?v ...] :where [?e :v/id \"one\"] (or [?e {a} ?v] [?e :v/s ?v])
                  (or-join [?e ?v] {arms})]"
            );
            expect(&s, &query, &want);
        }
    }
}

/// An arm that finds values of any type for a variable that is a number reports the type of each.
/// It took them all for numbers: `true` and an instant were found as 1.
#[test]
fn or_arm_for_a_number_finds_only_numbers() {
    let s = setup();
    for or in [
        "(or [?e _ ?v] [?e :v/d ?v])",
        "(or-join [?e ?v] [?e _ ?v] (and [?e :v/id _] [?e :v/l ?v]))",
    ] {
        let query = |before: &str| {
            format!(
                "[:find [?v ...] :where {before} [(<= ?v 1)] {or}
                  [?e :v/id \"one\"] [?e ?a ?v] [?a :db/ident ?i]]"
            )
        };
        expect(&s, &query("[_ _ ?v]"), &["1", "1.0"]);
        expect(&s, &query("(or [_ :v/l ?v] [_ :v/d ?v])"), &["1", "1.0"]);
        let entities =
            format!("[:find [?i ...] :where [_ _ ?v] [(<= ?v 1)] {or} [?e :db/ident ?i]]");
        let direct = "[:find [?i ...] :where [_ _ ?v] [(<= ?v 1)] [?e _ ?v] [?e :db/ident ?i]]";
        let direct = rows(s.q_once(direct, None).expect("direct").results);
        assert_eq!(
            rows(s.q_once(&entities, None).expect(or).results),
            direct,
            "{or}"
        );
    }
}

/// Panicked.
#[test]
fn or_without_variables() {
    let s = setup();
    for (or, want) in [
        (
            "(or [_ :v/s \"1\"] (and [_ :v/l 1] [_ :v/l 2]))",
            vec!["five", "one"],
        ),
        ("(or [_ :v/s \"2\"] (and [_ :v/l 1] [_ :v/l 2]))", vec![]),
        (
            "(or-join [?x] (and [?x :v/s \"1\"] [_ :v/l 5]))",
            vec!["five", "one"],
        ),
    ] {
        let query = format!("[:find [?i ...] :where [_ :v/id ?i] {or}]");
        expect(&s, &query, &want);
    }
}

/// A `not` over a pattern without conditions, or an `or` without variables, kept every row.
#[test]
fn not_without_conditions() {
    let s = setup();
    for (body, want) in [
        ("[_ _ _]", vec![]),
        ("(or [_ :v/s \"1\"] (and [_ :v/l 1] [_ :v/l 2]))", vec![]),
        (
            "(or [_ :v/s \"2\"] (and [_ :v/l 1] [_ :v/l 2]))",
            vec!["five", "one"],
        ),
    ] {
        let query = format!("[:find [?i ...] :where [_ :v/id ?i] (not {body})]");
        expect(&s, &query, &want);
    }
}

/// The body of a `not` that the known types and values decide is no condition in SQL, and was
/// taken for no condition at all.
#[test]
fn not_with_a_body_that_is_always_true() {
    let s = setup();
    for (query, want) in [
        (
            "[:find ?v :where [_ :v/l ?v] (not [(type ?v :db.type/long)])]",
            vec![],
        ),
        (
            "[:find ?v :where [_ :v/l ?v] (not [(type ?v :db.type/string)])]",
            vec!["1", "5"],
        ),
        (
            "[:find ?v :where [_ :v/l ?v] (not (not [_ :v/l \"a string\"]))]",
            vec![],
        ),
        (
            "[:find ?v :where [(ground 7) ?v] (not [(ground 7) ?v])]",
            vec![],
        ),
        (
            "[:find ?v :where [(ground 7) ?v] (not [(ground 8) ?v])]",
            vec!["7"],
        ),
    ] {
        expect(&s, query, &want);
    }
}

/// A query that finds only constants looked at none of the tables.
#[test]
fn constants_with_an_or_that_matches_nothing() {
    let s = setup();
    for (or, want) in [
        ("(or [_ :v/s \"none\"] (and [_ :v/l 1] [_ :v/l 2]))", vec![]),
        ("(or [_ :v/s \"1\"] (and [_ :v/l 1] [_ :v/l 2]))", vec!["7"]),
    ] {
        let query = format!("[:find ?v :where [(ground 7) ?v] {or}]");
        expect(&s, &query, &want);
    }
}

/// A constant in :find is still something to group by.
#[test]
fn aggregates_over_a_constant() {
    let s = setup();
    let input =
        |v| QueryInputs::with_value_sequence(vec![(var("?i"), TypedValue::typed_string(v))]);
    let q = "[:find ?i (count ?e) :in ?i :where [?e :v/id ?i]]";
    expect_in(&s, q, input("nobody"), &[]);
    expect_in(&s, q, input("one"), &["one 1"]);
    expect(
        &s,
        "[:find (max ?n) :with ?e :where [?e :v/id _] [(ground 7) ?n]]",
        &["7"],
    );
    expect(
        &s,
        "[:find (sum ?n) :with ?e :where [?e :v/id _] [(ground 7) ?n]]",
        &["14"],
    );
    // Over no rows a count is 0, also when the query is empty for any data.
    for q in [
        r#"[:find (count ?e) . :where [?e :v/id "nobody"]]"#,
        r#"[:find (count ?e) . :where [?e :v/l "a string"]]"#,
        r#"[:find (count-distinct ?e) :where [?e :v/l "a string"]]"#,
    ] {
        expect(&s, q, &["0"]);
    }
    expect(&s, r#"[:find (max ?e) . :where [?e :v/l "a string"]]"#, &[]);
    expect(
        &s,
        r#"[:find ?e (count ?e) :where [?e :v/l "a string"]]"#,
        &[],
    );
}

/// Infinities can be stored and looked for; NaN can't.
#[test]
fn numbers_that_are_not_finite() {
    let mut s = setup();
    s.transact(r#"[{:v/id "inf" :v/d #f +Infinity} {:v/id "-inf" :v/d #f -Infinity}]"#)
        .unwrap();
    let id = |v: &str| format!("[:find [?i ...] :where [?e :v/d {v}] [?e :v/id ?i]]");
    expect(&s, &id("#f +Infinity"), &["inf"]);
    expect(&s, &id("#f -Infinity"), &["-inf"]);
    expect(
        &s,
        "[:find [?i ...] :where [?e :v/d ?d] [(< ?d #f +Infinity)] [?e :v/id ?i]]",
        &["-inf", "one"],
    );
    let e = s.transact(r#"[{:v/id "nan" :v/d #f NaN}]"#).unwrap_err();
    assert!(e.to_string().contains("NaN"), "{e}");
    expect(&s, &id("#f NaN"), &[]);
}

/// The nil UUID is a UUID: storing one made every query that returned it fail.
#[test]
fn the_nil_uuid_can_be_read() {
    let mut s = Store::open("").unwrap();
    s.transact(
        "[{:db/ident :v/u :db/valueType :db.type/uuid :db/cardinality :db.cardinality/one}]",
    )
    .unwrap();
    s.transact(r#"[{:v/u #uuid "00000000-0000-0000-0000-000000000000"}]"#)
        .unwrap();
    let found = s.q_once("[:find ?u . :where [_ :v/u ?u]]", None).unwrap();
    assert_eq!(
        found.into_scalar().unwrap(),
        Some(TypedValue::Uuid(mentat::Uuid::nil()).into())
    );
}

/// A pattern that can't match makes the result empty; the clauses after it aren't errors.
#[test]
fn clauses_after_an_impossible_pattern() {
    let s = setup();
    expect(
        &s,
        "[:find ?g ?l :where [_ :v/l ?x] [?g :v/s ?x] [(get-else $ ?g :v/l2 0) ?l] :order ?l]",
        &[],
    );
}

/// SQLite 3.54.1 lost rows of a UNION that joins a list of constants with `all_datoms`.  It takes
/// some 200 datoms and a fulltext value for SQLite to choose the plan that did.
#[test]
fn constants_beside_values_of_any_attribute() {
    let mut s = setup();
    let more: String = (0..40)
        .map(|i| format!("{{:v/id \"e{i}\" :v/l {i} :v/s \"s{i}\" :v/ft \"text {i}\"}}"))
        .collect();
    s.transact(&format!("[{more}]")).expect("more data");
    let count = |query: &str, inputs: Option<QueryInputs>| {
        let out = s.q_once(query, inputs);
        rows(out.unwrap_or_else(|e| panic!("{query}: {e}")).results).len()
    };
    let values = count("[:find ?v :where [_ _ ?v]]", None);
    let entities = count("[:find ?e :where [?e :v/l _]]", None);
    let want = 2 * values * entities;
    let constants =
        || QueryInputs::with_collection(var("?w"), vec![TypedValue::Long(7), TypedValue::Long(8)]);

    // The constants in an arm.
    let ground = "[:find ?e ?v ?w :where
                   (or-join [?e ?v ?w]
                     (and [?e :v/l _] [_ _ ?v] [(ground [7 8]) [?w ...]])
                     (and [?e :v/s \"none\"] [?e :v/l ?v] [?e :v/l ?w]))]";
    assert_eq!(count(ground, None), want, "{ground}");
    // And as an input.
    let input = "[:find ?e ?v ?w :in [?w ...] :where [?e :v/l _] [_ _ ?v]]";
    assert_eq!(count(input, Some(constants())), want, "{input}");
    let ordered = "[:find ?e ?v ?w :in [?w ...] :where [?e :v/l _] [_ _ ?v] :order ?e ?v ?w]";
    assert_eq!(count(ordered, Some(constants())), want, "{ordered}");
}

/// The values of a query are bound by position, and from the eleventh text on they were bound to the
/// wrong places.
#[test]
fn many_texts_in_one_query() {
    let s = setup();
    for n in [4, 5, 6, 8, 12, 60] {
        let pairs: Vec<[String; 2]> = (0..n).map(|i| [format!("n{i}"), format!("c{i}")]).collect();
        let mut want: Vec<String> = pairs.iter().map(|[n, c]| format!("{n} {c}")).collect();
        want.sort();
        let want: Vec<&str> = want.iter().map(String::as_str).collect();

        // Written in the query, and that query run twice.
        let ground: String = pairs
            .iter()
            .map(|[n, c]| format!("[{n:?} {c:?}]"))
            .collect();
        let query =
            format!("[:find ?n ?c :where [_ :v/id \"one\"] [(ground [{ground}]) [[?n ?c]]]]");
        expect(&s, &query, &want);
        let mut prepared = s.q_prepare(&query, None).expect("prepared");
        for _ in 0..2 {
            assert_eq!(rows(prepared.run(None).unwrap().results), want, "{n}");
        }

        // As a relation input beside another text.
        let relation: Vec<Vec<TypedValue>> = pairs
            .iter()
            .map(|pair| pair.iter().map(TypedValue::typed_string).collect())
            .collect();
        let id =
            QueryInputs::with_value_sequence(vec![(var("?id"), TypedValue::typed_string("one"))]);
        let inputs = QueryInputs::with_relation(vec![var("?n"), var("?c")], relation)
            .merge(id)
            .expect("inputs");
        let query = "[:find ?n ?c :in [[?n ?c]] ?id :where [_ :v/id ?id]]";
        expect_in(&s, query, inputs, &want);
    }
}

/// Each of these keywords is bound more than once, as each is compared by its type too.
#[test]
fn many_keywords_in_one_query() {
    let s = setup();
    expect(
        &s,
        "[:find ?v :where [?e :v/id \"one\"]
          (or-join [?e ?v]
            [?e :v/l ?v]
            (and [?e :v/k :k/x] [(ground :c/a) ?v])
            (and [?e :v/k :k/x] [(ground :c/b) ?v])
            (and [?e :v/k :k/x] [(ground :c/c) ?v])
            (and [?e :v/k :k/x] [(ground :c/d) ?v]))]",
        &["1", ":c/a", ":c/b", ":c/c", ":c/d"],
    );
}
