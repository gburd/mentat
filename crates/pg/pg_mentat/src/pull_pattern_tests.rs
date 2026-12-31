// A pattern pulls the same maps whichever function runs it: edn_pull on one
// entity, mentat_pull_many on several, or a pull in :find. A recursion pulls
// the pattern it stands in, no more, and counts its depth from there.

#[cfg(any(test, feature = "pg_test"))]
#[pgrx::pg_schema]
mod tests {
    use pgrx::prelude::*;
    use serde_json::{json, Value};

    /// dee -> cid -> bob -> ann by :l/boss, a loop ann <-> bob by :l/friend,
    /// and an order with lines, one of which has a part.
    fn setup() -> [i64; 5] {
        crate::ensure_extension_loaded();
        Spi::run("SELECT bootstrap_schema()").expect("bootstrap_schema failed");
        let tx = |edn: &str| crate::functions::transact::mentat_transact(edn).expect(edn);
        tx(
            "[{:db/ident :l/name :db/valueType :db.type/string :db/cardinality :db.cardinality/one}
             {:db/ident :l/age :db/valueType :db.type/long :db/cardinality :db.cardinality/one}
             {:db/ident :l/num :db/valueType :db.type/long :db/cardinality :db.cardinality/many}
             {:db/ident :l/score :db/valueType :db.type/double :db/cardinality :db.cardinality/one}
             {:db/ident :l/at :db/valueType :db.type/instant :db/cardinality :db.cardinality/one}
             {:db/ident :l/uid :db/valueType :db.type/uuid :db/cardinality :db.cardinality/one}
             {:db/ident :l/boss :db/valueType :db.type/ref :db/cardinality :db.cardinality/one}
             {:db/ident :l/friend :db/valueType :db.type/ref :db/cardinality :db.cardinality/many}
             {:db/ident :l/line :db/valueType :db.type/ref :db/cardinality :db.cardinality/many
              :db/isComponent true}]",
        );
        let r = tx(
            r#"[{:db/id "a" :l/name "ann" :l/age 5 :l/num [3 1 2] :l/score 1.5 :l/friend "b"
                        :l/at #inst "2020-01-01T00:00:00Z"
                        :l/uid #uuid "ff62d552-6569-4d1b-b667-04703041dfc4"}
                       {:db/id "b" :l/name "bob" :l/age 10 :l/boss "a" :l/friend "a"}
                       {:db/id "c" :l/name "cid" :l/boss "b"}
                       {:db/id "d" :l/name ":dee" :l/boss "c"}
                       {:db/id "o" :l/name "order" :l/line ["l1" "l2"]}
                       {:db/id "l1" :l/name "one" :l/line "p"}
                       {:db/id "l2" :l/name "two"}
                       {:db/id "p" :l/name "part"}]"#,
        );
        let r: Value = serde_json::from_str(&r).expect("report");
        ["a", "b", "c", "d", "o"].map(|t| r["tempids"][t].as_i64().expect(t))
    }

    /// `pattern` on `ids`, asserting that every way to pull it agrees. A
    /// `find` pattern is one that the :find grammar has too.
    fn pull(pattern: &str, ids: &[i64], find: bool) -> Vec<Value> {
        let one: Vec<Value> = ids
            .iter()
            .map(|id| {
                crate::functions::pull::mentat_pull(pattern, *id)
                    .expect(pattern)
                    .0
            })
            .collect();
        let many = crate::functions::pull::mentat_pull_many(pattern, ids.to_vec());
        assert_eq!(many.expect(pattern).0, json!(one), "pull_many {pattern}");
        for id in ids.iter().filter(|_| find) {
            let query =
                format!("[:find (pull ?e {pattern}) . :where [?e :l/name _] [(= ?e {id})]]");
            let found = crate::functions::query::mentat_query(&query, pgrx::JsonB(json!({})));
            let map = &one[ids.iter().position(|i| i == id).expect("id")];
            assert_eq!(&found.expect(&query).0["result"], map, "{query}");
        }
        one
    }

    #[pg_test]
    fn every_pull_function_agrees() {
        let [a, b, c, _, o] = setup();
        assert_eq!(
            pull("[:l/name :l/_boss]", &[a, b], true),
            [
                json!({":db/id": a, ":l/name": "ann", ":l/_boss": [{":db/id": b}]}),
                json!({":db/id": b, ":l/name": "bob", ":l/_boss": [{":db/id": c}]}),
            ]
        );
        // The first ones in the order of their values.
        assert_eq!(
            pull("[(:l/num :limit 2)]", &[a], false),
            [json!({":db/id": a, ":l/num": [1, 2]})]
        );
        let ann = json!({":db/id": a, ":l/name": "ann"});
        assert_eq!(pull("[:l/name]", &[a, a], true), [ann.clone(), ann]);
        // Components expand all the way down.
        let order = pull("[:l/name :l/line]", &[o], true).remove(0);
        let lines = order[":l/line"].as_array().expect("lines");
        let one = lines
            .iter()
            .find(|l| l[":l/name"] == "one")
            .expect("line one");
        assert_eq!(one[":l/line"][0][":l/name"], "part", "{order}");
        assert_eq!(pull("[*]", &[o], true)[0], order);
        let nested = pull(
            "[:l/name {:l/boss [:l/name {:l/boss [:l/age]}]}]",
            &[c, b, a],
            true,
        );
        assert_eq!(
            nested[0][":l/boss"][":l/boss"],
            json!({":db/id": a, ":l/age": 5})
        );
        assert_eq!(nested[1][":l/boss"], json!({":db/id": a, ":l/name": "ann"}));
        assert_eq!(nested[2], json!({":db/id": a, ":l/name": "ann"}));
    }

    #[pg_test]
    fn a_recursion_pulls_its_own_pattern() {
        let [a, b, c, d, _] = setup();
        let ann = json!({":db/id": a, ":l/name": "ann"});
        let up = |id: i64, name: &str, boss: Value| json!({":db/id": id, ":l/name": name, ":l/boss": boss});
        let all = up(d, ":dee", up(c, "cid", up(b, "bob", ann.clone())));
        assert_eq!(pull("[:l/name {:l/boss ...}]", &[d], false), [all]);
        assert_eq!(
            pull("[:l/name {:l/boss 1}]", &[d], false),
            [up(d, ":dee", json!({":db/id": c, ":l/name": "cid"}))]
        );
        // The depth counts from where the recursion starts.
        assert_eq!(
            pull("[{:l/boss [:l/name {:l/boss 1}]}]", &[d], false),
            [json!({":db/id": d, ":l/boss": up(c, "cid", json!({":db/id": b, ":l/name": "bob"}))})]
        );
        // A loop ends where it comes back to an entity it is inside of.
        assert_eq!(
            pull("[:l/age {:l/friend ...}]", &[a], false),
            [json!({":db/id": a, ":l/age": 5, ":l/friend": [
                {":db/id": b, ":l/age": 10, ":l/friend": [{":db/id": a}]}]})]
        );
        // Down the other way, and two recursions in one pattern.
        let down = pull("[:l/name {:l/_boss ...} {:l/friend 1}]", &[a], false).remove(0);
        assert_eq!(
            down[":l/_boss"][0][":l/_boss"][0][":l/_boss"][0][":l/name"],
            ":dee"
        );
        assert_eq!(down[":l/friend"][0][":l/name"], "bob");
    }

    /// Bob is ann's friend, and she is his boss: two recursions reach him in
    /// one step, each with steps left that the other has used.
    #[pg_test]
    fn an_entity_is_pulled_as_deep_as_each_way_to_it_allows() {
        let [a, b, c, d, _] = setup();
        let cid = json!({":db/id": c, ":l/name": "cid"});
        let mut cid_and_dee = cid.clone();
        cid_and_dee[":l/_boss"] = json!([{":db/id": d, ":l/name": ":dee"}]);
        assert_eq!(
            pull("[:l/name {:l/_boss 2} {:l/friend 1}]", &[a], false),
            [json!({
                ":db/id": a,
                ":l/name": "ann",
                ":l/_boss": [{":db/id": b, ":l/name": "bob", ":l/_boss": [cid],
                              ":l/friend": [{":db/id": a}]}],
                ":l/friend": [{":db/id": b, ":l/name": "bob", ":l/_boss": [cid_and_dee]}]
            })]
        );
    }

    /// An unbounded recursion that is too deep is an error, not a cut-off
    /// answer.
    #[pg_test]
    fn unbounded_recursion_has_a_limit() {
        let [_, _, _, d, _] = setup();
        let pull = |p: &str| {
            crate::functions::pull::mentat_pull(p, d)
                .map(|r| r.0)
                .map_err(|e| e.to_string())
        };
        Spi::run("SET LOCAL mentat.max_recursion_depth = 2").expect("guc");
        let err = pull("[{:l/boss ...}]").expect_err("three levels");
        assert!(err.contains(":db.error/pull-recursion-limit"), "{err}");
        assert!(err.contains("mentat.max_recursion_depth = 2."), "{err}");
        assert!(pull("[{:l/boss 3}]").is_ok(), "an explicit depth");
        Spi::run("SET LOCAL mentat.max_recursion_depth = 3").expect("guc");
        assert!(pull("[{:l/boss ...}]").is_ok());
        // A rule goes as far as the data does.
        Spi::run("SET LOCAL mentat.max_recursion_depth = 1").expect("guc");
        let up = crate::functions::query::mentat_query(
            "[:find (count ?b) . :in ?d :rules [[(up ?x ?y) [?x :l/boss ?y]]
              [(up ?x ?y) [?x :l/boss ?z] (up ?z ?y)]] :where (up ?d ?b)]",
            pgrx::JsonB(json!({"inputs": [d]})),
        );
        assert_eq!(up.expect("rule").0["result"], json!(3));
    }

    /// Recursion follows every path, and 20 steps with two ways on each are a
    /// million. That is an error, before it takes all memory.
    #[pg_test]
    fn a_pull_has_a_largest_size() {
        setup();
        let step = |i: usize, a: &str| {
            format!("[:db/add \"s{i}{a}\" :l/friend \"s{0}a\"] [:db/add \"s{i}{a}\" :l/friend \"s{0}b\"] \
                     [:db/add \"s{i}{a}\" :l/age {i}]", i + 1)
        };
        let steps: String = (0..20).map(|i| step(i, "a") + &step(i, "b")).collect();
        let edn = format!("[{steps} [:db/add \"s20a\" :l/age 20] [:db/add \"s20b\" :l/age 20]]");
        let r = crate::functions::transact::mentat_transact(&edn).expect("graph");
        let r: Value = serde_json::from_str(&r).expect("report");
        let first = r["tempids"]["s0a"].as_i64().expect("s0a");
        let r = crate::functions::pull::mentat_pull("[{:l/friend ...}]", first);
        let err = r.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(err.contains(":db.error/pull-too-large"), "{err}");
    }

    /// One attribute under several names, a name that is a keyword, and the
    /// (limit ..) and (default ..) forms.
    #[pg_test]
    fn attribute_options() {
        let [a, _, c, d, _] = setup();
        assert_eq!(
            pull(
                "[(:l/name :as \"n\") (:l/name :as :name) :l/name (limit :l/num 1)
                  (default :l/none 7) (default :l/age 0)]",
                &[c],
                false
            ),
            [
                json!({":db/id": c, "n": "cid", ":name": "cid", ":l/name": "cid", ":l/age": 0,
                    ":l/none": 7})
            ]
        );
        assert_eq!(
            pull(
                "[{(:l/friend :as \"with\" :limit 1) [:l/name]} (limit :l/num 1)]",
                &[a],
                false
            )[0][":l/num"],
            json!([1])
        );
        // Each reverse attribute has its own limit.
        let edn = format!("[[:db/add {c} :l/friend {a}] [:db/add {d} :l/friend {a}]]");
        crate::functions::transact::mentat_transact(&edn).expect("friends");
        let friends = |pattern: &str| {
            let found = &pull(pattern, &[a], false)[0][":l/_friend"];
            found.as_array().map_or(0, Vec::len)
        };
        assert_eq!(friends("[(:l/_friend :limit 1) (:l/_boss :limit 3)]"), 1);
        assert_eq!(friends("[(:l/_friend :limit 3) (:l/_boss :limit 1)]"), 3);
        assert_eq!(
            pull("[:l/name :as :n]", &[c], true),
            [json!({":db/id": c, ":n": "cid"})]
        );
    }

    /// "tagged": true marks values in a pull as it does in a query.
    #[pg_test]
    fn tagged_pull() {
        let [a, b, _, d, _] = setup();
        let options = || pgrx::JsonB(json!({"tagged": true}));
        let pull = |p: &str, id: i64| {
            crate::functions::pull::mentat_pull_with_options(p, id, options())
                .expect(p)
                .0
        };
        let ann = json!({
            ":db/id": a,
            ":l/name": "ann",
            ":l/age": 5,
            ":l/score": {"_t": "double", "v": 1.5},
            ":l/at": {"_t": "inst", "v": 1_577_836_800_000_000_i64},
            ":l/uid": {"_t": "uuid", "v": "ff62d552-6569-4d1b-b667-04703041dfc4"},
        });
        let attrs = "[:l/name :l/age :l/score :l/at :l/uid]";
        assert_eq!(pull(attrs, a), ann);
        assert_eq!(pull(&format!("[{{:l/boss {attrs}}}]"), b)[":l/boss"], ann);
        assert_eq!(
            pull("[*]", d)[":l/name"],
            json!({"_t": "string", "v": ":dee"})
        );
        let query = format!("[:find [(pull ?e {attrs}) ?s] :where [?e :l/score ?s]]");
        let found = crate::functions::query::mentat_query(&query, options()).expect(&query);
        assert_eq!(found.0["result"], json!([ann, {"_t": "double", "v": 1.5}]));
        let err = crate::functions::pull::mentat_pull_with_options(
            attrs,
            a,
            pgrx::JsonB(json!({"tagged": 1})),
        );
        assert!(err
            .err()
            .is_some_and(|e| e.to_string().contains("must be a boolean")));
    }

    /// A find-pull has one row per entity and pulls only those it returns.
    #[pg_test]
    fn find_pull_limits_entities() {
        let [a, b, c, d, _] = setup();
        let q = |query: &str| {
            crate::functions::query::mentat_query(query, pgrx::JsonB(json!({})))
                .expect(query)
                .0["result"]
                .clone()
        };
        // Three equal maps but for their entity, by age.
        assert_eq!(
            q("[:find [(pull ?e [:l/none]) ...] :where [?e :l/boss _]
                [(get-else $ ?e :l/age 99) ?g] :order ?g ?e :limit 2]"),
            json!([{":db/id": b}, {":db/id": c}])
        );
        assert_eq!(
            q("[:find ?n (pull ?b [:l/name]) :where [?e :l/boss ?b] [?e :l/name ?n] :order ?n]"),
            json!([
                [":dee", {":db/id": c, ":l/name": "cid"}],
                ["bob", {":db/id": a, ":l/name": "ann"}],
                ["cid", {":db/id": b, ":l/name": "bob"}],
            ])
        );
        let rows = Spi::get_one::<i64>(
            "SELECT count(DISTINCT r) FROM edn_q_rows('[:find (pull ?e [*]) :where [?e :l/boss _]]') r",
        );
        assert_eq!(rows.expect("rows"), Some(3));
        let _ = d;
        let query = "[:find (pull ?e [:l/name :as \"n\"]) :where [?e :l/boss _]]";
        let err =
            crate::functions::query::mentat_query(query, pgrx::JsonB(json!({}))).expect_err(query);
        assert!(
            err.to_string().starts_with(":db.error/invalid-pull"),
            "{err}"
        );
    }
}
