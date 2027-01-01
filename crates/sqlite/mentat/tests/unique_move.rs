//! Moving a `:db/unique` value from one entity to another in one transaction
//! (reported 2026-11-18 against pg_mentat 1.20.0). An explicit entid never
//! upserts, as in Datomic: asserting a value another entity holds is a
//! `:db.error/unique-conflict`. Retracting it from the holder in the same
//! transaction frees it. pg_mentat's upsert_tests.rs
//! (test_upsert_move_unique_value_in_one_transaction) runs the same cases.

extern crate mentat;

use mentat::{Queryable, Store};

/// The entities holding `v` for attribute `a`, sorted.
fn holders(s: &Store, a: &str, v: &str) -> Vec<i64> {
    let q = format!(r#"[:find [?e ...] :where [?e {a} "{v}"]]"#);
    let mut es: Vec<i64> = s
        .q_once(&q, None)
        .unwrap_or_else(|e| panic!("{q}: {e:?}"))
        .results
        .into_coll()
        .expect("coll")
        .into_iter()
        .map(|b| b.into_entid().expect("entid"))
        .collect();
    es.sort();
    es
}

fn conflict(s: &mut Store, tx: &str) {
    let e = s.transact(tx).expect_err(tx).to_string();
    assert!(e.contains(":db.error/unique-conflict"), "{tx}: {e}");
}

#[test]
fn move_a_unique_value_in_one_transaction() {
    let mut s = Store::open("").expect("opened");
    s.transact(
        "[{:db/ident :mv/n :db/valueType :db.type/string :db/cardinality :db.cardinality/one}]",
    )
    .unwrap();
    for card in ["one", "many"] {
        for uniq in ["identity", "value"] {
            let a = format!(":mv/{card}-{uniq}");
            s.transact(&format!(
                "[{{:db/ident {a} :db/valueType :db.type/string \
                   :db/cardinality :db.cardinality/{card} :db/unique :db.unique/{uniq} \
                   :db/index true}}]"
            ))
            .unwrap();
            let moves = [
                r#"[[:db/retract S A "V"] [:db/add C A "V"]]"#,
                r#"[[:db/add C A "V"] [:db/retract S A "V"]]"#,
                r#"[[:db/retractEntity S] {:db/id C A "V"}]"#,
            ];
            for (i, mv) in moves.iter().enumerate() {
                let v = format!("v{i}");
                let r = s
                    .transact(&format!(
                        r#"[{{:db/id "c" :mv/n "C"}} {{:db/id "s" :mv/n "S" {a} "{v}"}}]"#
                    ))
                    .unwrap();
                let (c, sh) = (r.tempids["c"], r.tempids["s"]);
                // Alone, the assertion on C is a conflict.
                conflict(&mut s, &format!(r#"[[:db/add {c} {a} "{v}"]]"#));
                assert_eq!(holders(&s, &a, &v), vec![sh], "{a}");
                // With the retraction from S in the same transaction, it moves.
                let tx = mv
                    .replace('S', &sh.to_string())
                    .replace('C', &c.to_string())
                    .replace('A', &a)
                    .replace(r#""V""#, &format!(r#""{v}""#));
                s.transact(&tx).unwrap_or_else(|e| panic!("{tx}: {e}"));
                assert_eq!(holders(&s, &a, &v), vec![c], "{tx}");
            }
            // A tempid still upserts into the holder of an identity value.
            let h = s
                .transact(&format!(r#"[{{:db/id "h" :mv/n "H" {a} "w"}}]"#))
                .unwrap()
                .tempids["h"];
            if uniq == "identity" {
                let r = s
                    .transact(&format!(r#"[{{:db/id "x" {a} "w" :mv/n "X"}}]"#))
                    .unwrap();
                assert_eq!(r.tempids["x"], h, "{a}");
            } else {
                conflict(&mut s, &format!(r#"[{{:db/id "x" {a} "w"}}]"#));
            }
            // Two explicit entities can't both assert one new value.
            let r = s
                .transact(r#"[{:db/id "p" :mv/n "P"} {:db/id "q" :mv/n "Q"}]"#)
                .unwrap();
            let (p, q) = (r.tempids["p"], r.tempids["q"]);
            conflict(
                &mut s,
                &format!(r#"[[:db/add {p} {a} "z"] [:db/add {q} {a} "z"]]"#),
            );
            assert!(holders(&s, &a, "z").is_empty(), "{a}");
        }
    }
}

/// A tempid that names an identity value the same transaction takes away from its holder.  The
/// tempid upserts to the holder (as pg_mentat and Datomic resolve it, on the database before the
/// transaction), so the transaction asserts and retracts one datom, or gives the holder two
/// values: an error, never a name that silently belongs to nobody.
#[test]
fn a_tempid_cannot_take_a_value_released_in_the_same_transaction() {
    let mut s = Store::open("").expect("opened");
    s.transact(
        "[{:db/ident :mv/id :db/valueType :db.type/string :db/cardinality :db.cardinality/one
           :db/unique :db.unique/identity :db/index true}
          {:db/ident :mv/ref :db/valueType :db.type/ref :db/cardinality :db.cardinality/one}
          {:db/ident :mv/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one}]",
    )
    .unwrap();
    let e = s
        .transact(r#"[{:db/id "e" :mv/id "ann" :mv/n 1}]"#)
        .unwrap()
        .tempids["e"];
    for (tx, kind) in [
        (
            r#"[[:db/retract EID :mv/id "ann"] {:mv/id "ann" :mv/n 9}]"#,
            "AddRetractConflict",
        ),
        (
            r#"[[:db/retract EID :mv/id "ann"] [:db/add "x" :mv/id "ann"]]"#,
            "AddRetractConflict",
        ),
        (
            r#"[[:db/retract [:mv/id "ann"] :mv/id "ann"] {:db/id "x" :mv/id "ann"}]"#,
            "AddRetractConflict",
        ),
        (
            r#"[[:db/retractEntity EID] {:db/id "x" :mv/id "ann" :mv/n 9}]"#,
            "AddRetractConflict",
        ),
        (
            r#"[[:db/retractEntity [:mv/id "ann"]] {:mv/id "ann"}]"#,
            "AddRetractConflict",
        ),
        (
            r#"[[:db/cas EID :mv/id "ann" "bob"] {:mv/id "ann" :mv/n 9}]"#,
            "AddRetractConflict",
        ),
        (
            r#"[[:db/add EID :mv/id "bob"] {:mv/id "ann" :mv/n 9}]"#,
            "CardinalityOneAddConflict",
        ),
        (
            r#"[{:db/id [:mv/id "ann"] :mv/id "bob"} {:db/id "x" :mv/id "ann"}]"#,
            "CardinalityOneAddConflict",
        ),
        (
            r#"[[:db/add EID :mv/id "bob"] {:mv/id "new" :mv/ref {:mv/id "ann"}}]"#,
            "CardinalityOneAddConflict",
        ),
    ] {
        let tx = tx.replace("EID", &e.to_string());
        let err = s.transact(&tx).expect_err(&tx).to_string();
        assert!(err.contains(kind), "{tx}: {err}");
        assert_eq!(holders(&s, ":mv/id", "ann"), vec![e], "{tx}");
    }
}

/// Upserting through one identity attribute can assert another.
#[test]
fn an_upserting_entity_keeps_its_other_identity_values() {
    let mut s = Store::open("").expect("opened");
    s.transact(
        "[{:db/ident :mv/id :db/valueType :db.type/string :db/cardinality :db.cardinality/one
           :db/unique :db.unique/identity :db/index true}
          {:db/ident :mv/mail :db/valueType :db.type/string :db/cardinality :db.cardinality/one
           :db/unique :db.unique/identity :db/index true}
          {:db/ident :mv/key :db/valueType :db.type/ref :db/cardinality :db.cardinality/one
           :db/unique :db.unique/identity :db/index true}]",
    )
    .unwrap();
    let r = s
        .transact(r#"[{:db/id "a" :mv/id "ann"} {:db/id "b" :mv/id "bob"}]"#)
        .unwrap();
    let (a, b) = (r.tempids["a"], r.tempids["b"]);
    s.transact(r#"[{:mv/id "ann" :mv/mail "a@x"}]"#).unwrap();
    assert_eq!(holders(&s, ":mv/mail", "a@x"), vec![a]);
    // And a second time, now through the new value, renaming the entity.
    s.transact(r#"[{:mv/id "ann2" :mv/mail "a@x"}]"#).unwrap();
    assert_eq!(holders(&s, ":mv/id", "ann2"), vec![a]);
    assert!(holders(&s, ":mv/id", "ann").is_empty());

    // Two upserts, one an identity ref to the other: this panicked.
    let r = s
        .transact(r#"[{:db/id "x" :mv/id "ann2" :mv/key "y"} {:db/id "y" :mv/id "bob"}]"#)
        .unwrap();
    assert_eq!((r.tempids["x"], r.tempids["y"]), (a, b));
    // The ref alone now finds the entity.
    let r = s
        .transact(r#"[{:db/id "x" :mv/key "y" :mv/mail "a2@x"} {:db/id "y" :mv/id "bob"}]"#)
        .unwrap();
    assert_eq!(r.tempids["x"], a);
    assert_eq!(holders(&s, ":mv/mail", "a2@x"), vec![a]);
}

/// Tempids that assert one identity value are one entity, also when only some of them name an
/// entity that exists, and through a chain of such values, in any order.
#[test]
fn tempids_that_share_a_new_identity_value_are_one_entity() {
    let mut s = Store::open("").expect("opened");
    s.transact(
        "[{:db/ident :mv/id :db/valueType :db.type/string :db/cardinality :db.cardinality/one
           :db/unique :db.unique/identity :db/index true}
          {:db/ident :mv/mail :db/valueType :db.type/string :db/cardinality :db.cardinality/one
           :db/unique :db.unique/identity :db/index true}
          {:db/ident :mv/nr :db/valueType :db.type/long :db/cardinality :db.cardinality/one
           :db/unique :db.unique/identity :db/index true}
          {:db/ident :mv/key :db/valueType :db.type/ref :db/cardinality :db.cardinality/one
           :db/unique :db.unique/identity :db/index true}
          {:db/ident :mv/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one}]",
    )
    .unwrap();
    let r = s
        .transact(r#"[{:db/id "a" :mv/id "ann"} {:db/id "b" :mv/id "bob"} {:db/id "k" :mv/n 0}]"#)
        .unwrap();
    let (a, k) = (r.tempids["a"], r.tempids["k"]);
    let chain = [
        r#"{:db/id "x" :mv/id "ann" :mv/mail "a@x"}"#,
        r#"{:db/id "y" :mv/mail "a@x" :mv/nr 7}"#,
        r#"{:db/id "z" :mv/nr 7 :mv/n 1}"#,
    ];
    for order in [[0, 1, 2], [2, 1, 0], [1, 2, 0]] {
        let tx = format!("[{}]", order.map(|i| chain[i]).join(" "));
        // The second time every value is known.
        for _ in 0..2 {
            let r = s.transact(&tx).unwrap_or_else(|e| panic!("{tx}: {e}"));
            assert_eq!(["x", "y", "z"].map(|t| r.tempids[t]), [a; 3], "{tx}");
        }
        assert_eq!(holders(&s, ":mv/mail", "a@x"), vec![a]);
        s.transact(&format!(
            r#"[[:db/retract {a} :mv/mail "a@x"] [:db/retract {a} :mv/nr 7]]"#
        ))
        .unwrap();
    }
    // Identity refs: to an entity that exists, by entid and by tempid, and to a new one.
    for tx in [
        format!(r#"[{{:db/id "x" :mv/id "ann" :mv/key {k}}} {{:db/id "y" :mv/key {k} :mv/n 2}}]"#),
        r#"[{:db/id "x" :mv/id "ann" :mv/key "new"} {:db/id "y" :mv/key "new" :mv/n 3}
            {:db/id "new" :mv/n 4}]"#
            .to_string(),
        r#"[{:db/id "x" :mv/id "ann" :mv/key "r"} {:db/id "y" :mv/key "r" :mv/n 5}
            {:db/id "r" :mv/id "bob"}]"#
            .to_string(),
    ] {
        let r = s.transact(&tx).unwrap_or_else(|e| panic!("{tx}: {e}"));
        assert_eq!([r.tempids["x"], r.tempids["y"]], [a, a], "{tx}");
    }
    // "p" is "q", as both are "new2", so "y" has the key of "x".  And three that have the last
    // one as their key, the last one itself among them.
    for (tx, one) in [
        (
            r#"[{:db/id "x" :mv/id "ann" :mv/key "p"} {:db/id "y" :mv/key "q" :mv/n 6}
                {:db/id "p" :mv/mail "new2"} {:db/id "q" :mv/mail "new2"}]"#,
            ["x", "y", "y"],
        ),
        (
            r#"[{:db/id "x" :mv/key "y"} {:db/id "y" :mv/key "z"} {:db/id "z" :mv/key "z"}]"#,
            ["x", "y", "z"],
        ),
    ] {
        let r = s.transact(tx).unwrap_or_else(|e| panic!("{tx}: {e}"));
        let [x, y, z] = one.map(|t| r.tempids[t]);
        assert!(x == y && y == z, "{tx}: {:?}", r.tempids);
    }
    // Two entities that exist can't share one.
    conflict(
        &mut s,
        r#"[{:mv/id "ann" :mv/mail "m"} {:mv/id "bob" :mv/mail "m"}]"#,
    );
}

/// An identity ref can name its entity by entid in one place and by a tempid in another.  That
/// these are one value is known only once the tempid has resolved.
#[test]
fn an_identity_ref_by_entid_and_by_tempid_is_one_value() {
    let mut s = Store::open("").expect("opened");
    s.transact(
        "[{:db/ident :mv/id :db/valueType :db.type/string :db/cardinality :db.cardinality/one
           :db/unique :db.unique/identity :db/index true}
          {:db/ident :mv/key :db/valueType :db.type/ref :db/cardinality :db.cardinality/one
           :db/unique :db.unique/identity :db/index true}
          {:db/ident :mv/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one}]",
    )
    .unwrap();
    let r = s
        .transact(
            r#"[{:db/id "a" :mv/id "ann"} {:db/id "b" :mv/id "bob"} {:db/id "c" :mv/id "cat"}]"#,
        )
        .unwrap();
    let [a, b, c] = ["a", "b", "c"].map(|t| r.tempids[t]);
    // Neither "x" nor "y" exists.
    let r = s
        .transact(&format!(
            r#"[{{:db/id "x" :mv/key {b}}} {{:db/id "y" :mv/key "r" :mv/n 1}}
                {{:db/id "r" :mv/id "bob"}}]"#
        ))
        .unwrap();
    assert_eq!(r.tempids["x"], r.tempids["y"]);
    // "x" does, and so "y" does.
    let r = s
        .transact(&format!(
            r#"[{{:db/id "x" :mv/id "ann" :mv/key {c}}} {{:db/id "y" :mv/key "r" :mv/n 2}}
                {{:db/id "r" :mv/id "cat"}}]"#
        ))
        .unwrap();
    assert_eq!([r.tempids["x"], r.tempids["y"]], [a, a]);
}
