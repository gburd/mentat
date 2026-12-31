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
//! that SQL takes for equal, fulltext values in the log, variables local to an `or-join` or
//! `not-join`, and constants.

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
