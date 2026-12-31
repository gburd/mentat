//! The transactions and queries the differential test runs on both engines,
//! shared with the import test (and parsed by `test/import-1.10.py`).

use core_traits::Binding;
use mentat_query_projector::QueryResults;

/// A query result as text, rows sorted, for comparing two engines.
pub fn norm(r: QueryResults) -> String {
    fn b(x: &Binding) -> String {
        format!("{x:?}")
    }
    match r {
        QueryResults::Scalar(s) => format!("scalar {:?}", s.as_ref().map(b)),
        QueryResults::Coll(c) => {
            let mut v: Vec<String> = c.iter().map(b).collect();
            v.sort();
            format!("coll {v:?}")
        }
        QueryResults::Tuple(t) => {
            format!("tuple {:?}", t.map(|t| t.iter().map(b).collect::<Vec<_>>()))
        }
        QueryResults::Rel(r) => {
            let mut v: Vec<String> = r
                .rows()
                .map(|row| row.iter().map(b).collect::<Vec<_>>().join(" | "))
                .collect();
            v.sort();
            format!("rel {v:?}")
        }
    }
}

pub const TXS: &[&str] = &[
    r#"[{:db/ident :p/name   :db/valueType :db.type/string  :db/cardinality :db.cardinality/one :db/unique :db.unique/identity :db/index true}
        {:db/ident :p/age    :db/valueType :db.type/long    :db/cardinality :db.cardinality/one :db/index true}
        {:db/ident :p/height :db/valueType :db.type/double  :db/cardinality :db.cardinality/one}
        {:db/ident :p/alive  :db/valueType :db.type/boolean :db/cardinality :db.cardinality/one}
        {:db/ident :p/born   :db/valueType :db.type/instant :db/cardinality :db.cardinality/one}
        {:db/ident :p/id     :db/valueType :db.type/uuid    :db/cardinality :db.cardinality/one :db/unique :db.unique/value :db/index true}
        {:db/ident :p/role   :db/valueType :db.type/keyword :db/cardinality :db.cardinality/many}
        {:db/ident :p/likes  :db/valueType :db.type/ref     :db/cardinality :db.cardinality/many}
        {:db/ident :p/boss   :db/valueType :db.type/ref     :db/cardinality :db.cardinality/one}
        {:db/ident :p/nick   :db/valueType :db.type/string  :db/cardinality :db.cardinality/many}
        {:db/ident :p/blob   :db/valueType :db.type/bytes   :db/cardinality :db.cardinality/one}]"#,
    r#"[{:db/id "a" :p/name "Alice" :p/age 30 :p/height 1.65 :p/alive true  :p/born #inst "1990-01-02T03:04:05.000Z"
         :p/id #uuid "11111111-1111-4111-8111-111111111111" :p/role [:r/admin :r/dev] :p/nick ["Al" "Ally"]}
        {:db/id "b" :p/name "Bob"   :p/age 25 :p/height 1.80 :p/alive true  :p/born #inst "1995-06-07T08:09:10.000Z"
         :p/id #uuid "22222222-2222-4222-8222-222222222222" :p/role [:r/dev] :p/boss "a" :p/likes ["a"]}
        {:db/id "c" :p/name "Carol" :p/age 41 :p/height 1.70 :p/alive false :p/born #inst "1980-11-12T13:14:15.000Z"
         :p/role [:r/ops] :p/boss "a" :p/likes ["a" "b"]}
        {:db/id "d" :p/name "Dan"   :p/age 25 :p/height 5.0}]"#,
    r#"[{:p/name "Alice" :p/age 31}]"#,
    r#"[{:p/name "Dan" :p/height 1.9}]"#,
    r#"[{:p/name "Eve" :p/age 25 :p/blob #bytes 010203}]"#,
    // A long and an equal double on one entity: two values of a set (#391).
    r#"[{:p/name "Fay" :p/age 2 :p/height 2.0}]"#,
    // No-ops, a cardinality-one replacement, a retraction of an absent value (#281).
    r#"[{:p/name "Eve" :p/age 25} [:db/retract [:p/name "Eve"] :p/age 99] [:db/retract [:p/name "Eve"] :p/nick "x"]]"#,
    r#"[{:p/name "Eve" :p/age 26} {:p/name "Bob" :p/nick ["Bobby"]}]"#,
    // A non-namespaced keyword value (#123).
    r#"[{:p/name "Dan" :p/role [:plain]}]"#,
    // [a v] lookup refs as entity, :db/id, cardinality-one and -many ref values (#152).
    r#"[{:db/id [:p/name "Eve"] :p/boss [:p/name "Carol"] :p/likes [[:p/name "Bob"] [:p/name "Dan"]]}]"#,
];

/// Queries in [`QUERIES`] that both engines reject today. The differential
/// and import tests count both engines failing as agreement only for these;
/// any other query must run. Each is a gap in the embedded engine (SQLite and
/// DuckDB alike): remove it here when the engine learns it.
pub const BOTH_ERR: &[&str] = &[
    // Arithmetic functions (`*`, `+`, ...) are not implemented.
    "[:find ?n ?x :where [?e :p/age ?a] [(* ?a 2) ?x] [?e :p/name ?n]]",
    // `<` and `!=` take numbers and instants only, not strings.
    "[:find ?n :where [_ :p/name ?n] [(< ?n \"Bz\")]]",
    "[:find ?n :where [?e :p/name ?n] [?e :p/nick ?k] [(!= ?k \"Al\")]]",
    // A lookup ref in a pattern's value place doesn't parse.
    "[:find ?n :where [?e :p/boss [:p/name \"Alice\"]] [?e :p/name ?n]]",
];

pub const QUERIES: &[&str] = &[
    "[:find ?n :where [_ :p/name ?n]]",
    "[:find ?n ?a :where [?e :p/name ?n] [?e :p/age ?a]]",
    "[:find ?e . :where [?e :p/name \"Bob\"]]",
    "[:find [?n ...] :where [?e :p/age 25] [?e :p/name ?n]]",
    "[:find [?n ?a] :where [?e :p/name \"Carol\"] [?e :p/name ?n] [?e :p/age ?a]]",
    // Numeric predicates, integer and double constants, both attribute types.
    "[:find ?n :where [?e :p/age ?a] [(> ?a 26)] [?e :p/name ?n]]",
    "[:find ?n :where [?e :p/age ?a] [(<= ?a 25)] [?e :p/name ?n]]",
    "[:find ?n :where [?e :p/height ?h] [(< ?h 2)] [?e :p/name ?n]]",
    "[:find ?n :where [?e :p/height ?h] [(>= ?h 1.7)] [?e :p/name ?n]]",
    "[:find ?n :where [?e :p/age ?a] [(> ?a 30.5)] [?e :p/name ?n]]",
    "[:find ?n :where [?e :p/age ?a] [(!= ?a 25)] [?e :p/name ?n]]",
    // Value equality for every type.
    "[:find ?n :where [?e :p/alive false] [?e :p/name ?n]]",
    "[:find ?n :where [?e :p/role :r/dev] [?e :p/name ?n]]",
    "[:find ?n ?r :where [?e :p/role ?r] [?e :p/name ?n]]",
    "[:find ?n :where [?e :p/role :plain] [?e :p/name ?n]]",
    "[:find ?n :where [?e :p/id #uuid \"22222222-2222-4222-8222-222222222222\"] [?e :p/name ?n]]",
    "[:find ?n :where [?e :p/born ?t] [(< ?t #inst \"1992-01-01T00:00:00.000Z\")] [?e :p/name ?n]]",
    "[:find ?b :where [_ :p/blob ?b]]",
    "[:find ?n :where [?e :p/nick \"Ally\"] [?e :p/name ?n]]",
    // Refs, joins, reverse.
    "[:find ?bn ?n :where [?e :p/boss ?b] [?b :p/name ?bn] [?e :p/name ?n]]",
    "[:find ?n :where [?a :p/name \"Alice\"] [?e :p/likes ?a] [?e :p/name ?n]]",
    "[:find ?n :where [?e :p/name ?n] (not [?e :p/boss _])]",
    "[:find ?n :where [?e :p/name ?n] (or [?e :p/age 25] [?e :p/alive false])]",
    // 2 is Fay's age, 2.0 her height.
    "[:find ?a :where [?e :p/age ?v] (or [?e ?a ?v] [?e ?a ?v])]",
    // An arm that finds longs too, for a variable that can't be one.
    "[:find ?v :where (or [?e :p/height ?v] [?e :p/name ?v]) (or-join [?e ?v] [?e _ ?v] (and [?e :p/name ?v] [?e :p/age 99]))]",
    // Arms without variables.
    "[:find ?n :where [_ :p/name ?n] (or [_ :p/age 3] (and [_ :p/age 25] [_ :p/age 41]))]",
    "[:find ?n :where [_ :p/name ?n] (or [_ :p/age 3] (and [_ :p/age 25] [_ :p/age 4]))]",
    "[:find ?n :where [_ :p/name ?n] (not [_ _ _])]",
    "[:find ?n :where [_ :p/name ?n] (not (or [_ :p/age 3] (and [_ :p/age 25] [_ :p/age 4])))]",
    "[:find ?n :where [_ :p/name ?n] (not [(type ?n :db.type/string)])]",
    // An arm that can't match, by the type of its variable.
    "[:find ?v :where (or-join [?v] [?e :p/age ?v] (and [?e :p/boss ?v] [(like ?v \"a%\")]))]",
    "[:find ?v :where [_ _ ?v] (or-join [?v] (and [?e :p/boss ?v] [(like ?v \"a%\")]) [?e :p/age ?v])]",
    "[:find ?v :where (or-join [?v] [?e :p/name ?v] (and [?e :p/age ?v] [(like ?v \"a%\")])) [(!= ?v 1)]]",
    "[:find ?n :where [?e :p/name ?n] (not-join [?e] [?e :p/role :r/dev])]",
    // The ?e inside is another one.
    "[:find ?n :where [?e :p/name ?n] (not-join [?n ?e] (or-join [?n] (and [?e :p/name ?n] [?e :p/age 25])))]",
    // Aggregates.
    "[:find (count ?e) . :where [?e :p/name _]]",
    "[:find (sum ?a) . :where [_ :p/age ?a]]",
    "[:find (avg ?a) . :where [_ :p/age ?a]]",
    "[:find (max ?a) . :where [_ :p/age ?a]]",
    "[:find (min ?h) . :where [_ :p/height ?h]]",
    "[:find (max ?n) . :where [_ :p/name ?n]]",
    "[:find ?a (count ?e) :where [?e :p/age ?a]]",
    "[:find (sum ?a) . :with ?e :where [?e :p/age ?a]]",
    "[:find (count-distinct ?a) . :where [_ :p/age ?a]]",
    "[:find (max ?t) . :where [_ :p/born ?t]]",
    // count over every value type: on DuckDB it counted a double, string,
    // keyword, uuid or bytes value as nothing (#392). Scalar, grouped, :with.
    "[:find (count ?v) . :where [_ :p/name ?v]]",
    "[:find (count ?v) . :where [_ :p/age ?v]]",
    "[:find (count ?v) . :where [_ :p/height ?v]]",
    "[:find (count ?v) . :where [_ :p/alive ?v]]",
    "[:find (count ?v) . :where [_ :p/born ?v]]",
    "[:find (count ?v) . :where [_ :p/id ?v]]",
    "[:find (count ?v) . :where [_ :p/role ?v]]",
    "[:find (count ?v) . :where [_ :p/likes ?v]]",
    "[:find (count ?v) . :where [_ :p/nick ?v]]",
    "[:find (count ?v) . :where [_ :p/blob ?v]]",
    "[:find ?n (count ?r) :where [?e :p/name ?n] [?e :p/role ?r]]",
    "[:find ?a (count ?h) :where [?e :p/age ?a] [?e :p/height ?h]]",
    "[:find (count ?a) . :with ?e :where [?e :p/age ?a]]",
    "[:find (count ?h) . :with ?e :where [?e :p/height ?h]]",
    "[:find (count ?r) . :with ?e :where [?e :p/role ?r]]",
    // count-distinct (#394): every value type, :with, grouped, beside count,
    // and a variable of several types (a long and an equal double, a ref,
    // a boolean and a long).
    "[:find (count-distinct ?v) . :where [_ :p/name ?v]]",
    "[:find (count-distinct ?v) . :where [_ :p/height ?v]]",
    "[:find (count-distinct ?v) . :where [_ :p/alive ?v]]",
    "[:find (count-distinct ?v) . :where [_ :p/born ?v]]",
    "[:find (count-distinct ?v) . :where [_ :p/id ?v]]",
    "[:find (count-distinct ?v) . :where [_ :p/role ?v]]",
    "[:find (count-distinct ?v) . :where [_ :p/likes ?v]]",
    "[:find (count-distinct ?v) . :where [_ :p/blob ?v]]",
    "[:find (count-distinct ?a) . :with ?e :where [?e :p/age ?a]]",
    "[:find (count-distinct ?a) (count ?a) :with ?e :where [?e :p/age ?a]]",
    "[:find ?al (count-distinct ?a) :where [?e :p/alive ?al] [?e :p/age ?a]]",
    "[:find (count-distinct ?v) . :where [?e :p/name _] [?e ?a ?v]]",
    "[:find ?n (count-distinct ?v) :where [?e :p/name ?n] [?e ?a ?v]]",
    "[:find (count-distinct ?v) . :where (or [?e :p/age ?v] [?e :p/height ?v])]",
    "[:find (count-distinct ?a) . :where [_ :p/age ?a] [(> ?a 99)]]",
    // A variable of longs and doubles: one value per type (#391).
    // (A sum of doubles: SQLite and DuckDB add them in different orders, so
    // compare one that is exact in binary.)
    "[:find (sum ?v) . :where (or [?e :p/age ?v] [?e :p/height ?v]) [(> ?v 1.95)]]",
    "[:find (count ?v) . :where (or [?e :p/age ?v] [?e :p/height ?v])]",
    "[:find (count ?v) . :with ?e :where (or [?e :p/age ?v] [?e :p/height ?v])]",
    "[:find ?v (count ?e) :where (or [?e :p/age ?v] [?e :p/height ?v])]",
    "[:find [?v ...] :where [?e :p/name \"Fay\"] [?e ?a ?v] [(> ?v 1)]]",
    "[:find (sum ?v) . :where [?e :p/name \"Fay\"] [?e ?a ?v] [(> ?v 1)]]",
    // Aggregates over no rows (#237): nil, and 0 for a count. Nobody is 99.
    "[:find (sum ?a) . :where [_ :p/age ?a] [(> ?a 99)]]",
    "[:find (avg ?a) . :where [_ :p/age ?a] [(> ?a 99)]]",
    "[:find (min ?a) . :where [_ :p/age ?a] [(> ?a 99)]]",
    "[:find (max ?a) . :where [_ :p/age ?a] [(> ?a 99)]]",
    "[:find (count ?a) . :where [_ :p/age ?a] [(> ?a 99)]]",
    "[:find (sum ?a) (count ?a) :where [_ :p/age ?a] [(> ?a 99)]]",
    "[:find [(sum ?h) (max ?h)] :where [_ :p/height ?h] [(> ?h 99)]]",
    "[:find ?e (sum ?a) :where [?e :p/age ?a] [(> ?a 99)]]",
    // min/max over refs and tx ids (#249).
    "[:find (max ?tx) . :where [_ :p/age _ ?tx]]",
    "[:find (min ?tx) . :where [_ :p/age _ ?tx]]",
    "[:find ?e (max ?l) :where [?e :p/likes ?l]]",
    // String predicates (#267).
    "[:find ?n :where [_ :p/name ?n] [(like ?n \"A%\")]]",
    "[:find ?n :where [_ :p/name ?n] [(like ?n \"a%\")]]",
    "[:find ?n :where [_ :p/name ?n] [(ilike ?n \"%A%\")]]",
    "[:find ?n :where [_ :p/name ?n] [(like ?n \"_o_\")]]",
    "[:find ?n :where [_ :p/nick ?n] [(like ?n \"Al%\")]]",
    "[:find ?n :where [_ :p/name ?n] [(starts-with? ?n \"Ca\")]]",
    "[:find ?n :where [_ :p/name ?n] [(ends-with? ?n \"e\")]]",
    "[:find ?n :where [_ :p/name ?n] [(includes? ?n \"o\")]]",
    "[:find ?n ?k :where [?e :p/name ?n] [?e :p/nick ?k] [(starts-with? ?n ?k)]]",
    "[:find ?r :where [_ :p/role ?r] [(like ?r \"r/d%\")]]",
    "[:find ?v :where [?e :p/name \"Alice\"] [?e _ ?v] [(includes? ?v \"l\")]]",
    // Strings: ordering and equality compare text, not numbers.
    "[:find ?n :where [_ :p/name ?n] [(< ?n \"Bz\")]]",
    "[:find ?n :where [?e :p/name ?n] [?e :p/nick ?k] [(!= ?k \"Al\")]]",
    // Unbound value type: [?e ?a ?v] with a numeric predicate across types.
    "[:find ?e ?v :where [?e :p/age ?v] [(< ?v 26)]]",
    // Types at the edges.
    "[:find ?n :where [?e :p/height 1.65] [?e :p/name ?n]]",
    "[:find ?n :where [?e :p/age 25.0] [?e :p/name ?n]]",
    "[:find ?n :where [?e :p/alive true] [?e :p/name ?n]]",
    // Functions and bindings.
    "[:find ?n ?x :where [?e :p/age ?a] [(* ?a 2) ?x] [?e :p/name ?n]]",
    "[:find ?n :where [?e :p/name ?n] [(get-else $ ?e :p/height 0.0) ?h] [(> ?h 1.75)]]",
    "[:find ?n :where [?e :p/name ?n] [(missing? $ ?e :p/boss)]]",
    // get-else / missing? with several patterns, a ref-value entity, a
    // predicate on the result (#335; were UnknownFunction on both engines).
    "[:find ?n ?a :where [?e :p/name ?n] [?e :p/alive ?al] [(get-else $ ?e :p/age 0) ?a]]",
    "[:find ?n ?bn :where [?e :p/name ?n] [?e :p/age ?ag] [(get-else $ ?e :p/boss 0) ?b] [(get-else $ ?e :p/height 0.0) ?bn]]",
    "[:find ?n ?bn :where [?e :p/name ?n] [?e :p/boss ?b] [(get-else $ ?b :p/age -1) ?bn]]",
    "[:find ?n :where [?e :p/name ?n] [(get-else $ ?e :p/alive false) ?al] [(get-else $ ?e :p/age 0) ?a] [(> ?a 26)]]",
    "[:find ?n :where [?e :p/name ?n] [?e :p/age 25] [(missing? $ ?e :p/boss)]]",
    "[:find ?n :where [(ground [\"Bob\" \"Zed\"]) [?n ...]] [_ :p/name ?n]]",
    "[:find ?e ?a ?v :where [?e :p/name \"Alice\"] [?e ?a ?v]]",
    // Lookup refs and idents as values.
    "[:find ?n :where [?e :p/boss [:p/name \"Alice\"]] [?e :p/name ?n]]",
    "[:find ?a :where [:db.part/db :db.install/attribute ?a] [?a :db/ident :p/age]]",
    // History (5-place) and tx.
    "[:find ?a ?added :where [?e :p/name \"Alice\"] [?e :p/age ?a ?tx ?added]]",
    "[:find ?h ?added :where [?e :p/name \"Dan\"] [?e :p/height ?h ?tx ?added]]",
    // One variable that is both `added` (a BOOLEAN on DuckDB) and a value.
    "[:find ?n ?b :where [?e :p/alive ?b _ ?b] [?e :p/name ?n]]",
    "[:find ?n ?b :where [?e :p/name ?n] (or [?e :p/alive ?b] [?e :p/age _ _ ?b])]",
    "[:find (max ?added) :where [_ :p/age _ _ ?added]]",
    // Longs and doubles compare as numbers, exactly, wherever they come from.
    "[:find ?n ?a :where [?e :p/name ?n] [?e :p/age ?a] [(!= ?a 25.0)]]",
    "[:find ?n ?h :where [?e :p/name ?n] [?e :p/height ?h] [(!= ?h 2)]]",
    "[:find ?n ?h :where [?e :p/name ?n] [(get-else $ ?e :p/height 5.0) ?h] [(< ?h 4)]]",
    "[:find ?x :where [(ground [9007199254740992 9007199254740993 5]) [?x ...]] [(< 9007199254740992 ?x)]]",
    "[:find ?x ?y :where [(ground [9007199254740992 9007199254740993]) [?x ...]] [(ground [9007199254740992.0 0.5]) [?y ...]] [(<= ?x ?y)]]",
    "[:find ?x ?y :where [(ground [-9223372036854775808 -9007199254740993 5 9007199254740992 9007199254740993 9223372036854775807]) [?x ...]] [(ground [#f -Infinity -9223372036854775808.0 -9007199254740992.0 0.5 5.0 9007199254740992.0 9223372036854775808.0 1e300 #f +Infinity]) [?y ...]] [(< ?x ?y)]]",
    "[:find ?x ?y :where [(ground [-9223372036854775808 -9007199254740993 5 9007199254740992 9007199254740993 9223372036854775807]) [?x ...]] [(ground [#f -Infinity -9223372036854775808.0 -9007199254740992.0 0.5 5.0 9007199254740992.0 9223372036854775808.0 1e300 #f +Infinity]) [?y ...]] [(<= ?x ?y)]]",
    "[:find ?x ?y :where [(ground [-9223372036854775808 -9007199254740993 5 9007199254740992 9007199254740993 9223372036854775807]) [?x ...]] [(ground [#f -Infinity -9223372036854775808.0 -9007199254740992.0 0.5 5.0 9007199254740992.0 9223372036854775808.0 1e300 #f +Infinity]) [?y ...]] [(> ?x ?y)]]",
    "[:find ?x ?y :where [(ground [-9223372036854775808 -9007199254740993 5 9007199254740992 9007199254740993 9223372036854775807]) [?x ...]] [(ground [#f -Infinity -9223372036854775808.0 -9007199254740992.0 0.5 5.0 9007199254740992.0 9223372036854775808.0 1e300 #f +Infinity]) [?y ...]] [(>= ?x ?y)]]",
    "[:find ?x ?y :where [(ground [-9223372036854775808 -9007199254740993 5 9007199254740992 9007199254740993 9223372036854775807]) [?x ...]] [(ground [#f -Infinity -9223372036854775808.0 -9007199254740992.0 0.5 5.0 9007199254740992.0 9223372036854775808.0 1e300 #f +Infinity]) [?y ...]] [(!= ?x ?y)]]",
    // Values that can be strings too: only the numbers among them compare.
    "[:find ?x ?y :where (or [?e :p/age ?x] [?e :p/name ?x]) (or [?f :p/height ?y] [?f :p/name ?y]) [(> ?x ?y)]]",
    "[:find ?x ?y :where (or [?e :p/age ?x] [?e :p/name ?x]) (or [?f :p/height ?y] [?f :p/name ?y]) [(!= ?x ?y)]]",
    "[:find (pull ?e [:p/name :p/age {:p/boss [:p/name]}]) . :where [?e :p/name \"Bob\"]]",
    "[:find (pull ?e [*]) . :where [?e :p/name \"Carol\"]]",
    "[:find (pull ?e [:p/name :p/_boss]) . :where [?e :p/name \"Alice\"]]",
];
