// Copyright 2016-2018 Mozilla
//
// Licensed under the Apache License, Version 2.0 (the "License"); you may not use
// this file except in compliance with the License. You may obtain a copy of the
// License at http://www.apache.org/licenses/LICENSE-2.0
// Unless required by applicable law or agreed to in writing, software distributed
// under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR
// CONDITIONS OF ANY KIND, either express or implied. See the License for the
// specific language governing permissions and limitations under the License.

//extern crate mentat;
use mentat::{
    self, kw, Binding, CacheAction, CacheDirection, Entid, HasSchema, Queryable, Schema, Store,
    TypedValue,
};
use mentat_core::{self, CachedAttributes};

use std::collections::BTreeSet;

use mentat_db::cache::SQLiteAttributeCache;

fn populate_db() -> Store {
    let mut store = Store::open("").expect("opened");
    {
        let mut write = store.begin_transaction().expect("began transaction");
        let _report = write
            .transact(
                r#"[
            {:db/ident       :foo/bar
             :db/valueType   :db.type/long
             :db/cardinality :db.cardinality/one },
            {:db/ident       :foo/baz
             :db/valueType   :db.type/boolean
             :db/cardinality :db.cardinality/one },
            {:db/ident       :foo/bap
             :db/valueType   :db.type/string
             :db/cardinality :db.cardinality/many}]"#,
            )
            .expect("transaction expected to succeed");
        let _report = write
            .transact(
                r#"[
            {:db/ident       :item/one
             :foo/bar        100
             :foo/baz        false
             :foo/bap        ["one","two","buckle my shoe"] },
            {:db/ident       :item/two
             :foo/bar        200
             :foo/baz        true
             :foo/bap        ["three", "four", "knock at my door"] }]"#,
            )
            .expect("transaction expected to succeed");
        write.commit().expect("committed");
    }
    store
}

fn assert_value_present_for_attribute(
    schema: &Schema,
    attribute_cache: &mut SQLiteAttributeCache,
    attribute: Entid,
    entity: Entid,
    value: TypedValue,
) {
    let one = attribute_cache.get_value_for_entid(schema, attribute, entity);
    assert!(attribute_cache
        .get_values_for_entid(schema, attribute, entity)
        .is_none());

    assert_eq!(one, Some(&value));
}

fn assert_values_present_for_attribute(
    schema: &Schema,
    attribute_cache: &mut SQLiteAttributeCache,
    attribute: Entid,
    entity: Entid,
    values: Vec<TypedValue>,
) {
    assert!(attribute_cache
        .get_value_for_entid(schema, attribute, entity)
        .is_none());
    let actual: BTreeSet<TypedValue> = attribute_cache
        .get_values_for_entid(schema, attribute, entity)
        .expect("Non-None")
        .clone()
        .into_iter()
        .collect();
    let expected: BTreeSet<TypedValue> = values.into_iter().collect();

    assert_eq!(actual, expected);
}

#[test]
fn test_add_to_cache() {
    let mut store = populate_db();
    let schema = &store.conn().current_schema();
    let mut attribute_cache = SQLiteAttributeCache::default();
    let kw = kw!(:foo/bar);
    let attr: Entid = schema
        .get_entid(&kw)
        .expect("Expected entid for attribute")
        .into();

    {
        assert!(attribute_cache.value_pairs(schema, attr).is_none());
    }

    attribute_cache
        .register(schema, store.sqlite_mut(), attr)
        .expect("No errors on add to cache");
    {
        let cached_values = attribute_cache.value_pairs(schema, attr).expect("non-None");
        assert!(!cached_values.is_empty());
        let flattened: BTreeSet<TypedValue> = cached_values.values().cloned().flatten().collect();
        let expected: BTreeSet<TypedValue> = vec![TypedValue::Long(100), TypedValue::Long(200)]
            .into_iter()
            .collect();
        assert_eq!(flattened, expected);
    }
}

#[test]
fn test_add_attribute_already_in_cache() {
    let mut store = populate_db();
    let schema = store.conn().current_schema();

    let kw = kw!(:foo/bar);
    let attr: Entid = schema
        .get_entid(&kw)
        .expect("Expected entid for attribute")
        .into();
    let mut attribute_cache = SQLiteAttributeCache::default();

    let one = schema.get_entid(&kw!(:item/one)).expect("one");
    let two = schema.get_entid(&kw!(:item/two)).expect("two");
    attribute_cache
        .register(&schema, store.sqlite_mut(), attr)
        .expect("No errors on add to cache");
    assert_value_present_for_attribute(
        &schema,
        &mut attribute_cache,
        attr,
        one.into(),
        TypedValue::Long(100),
    );
    attribute_cache
        .register(&schema, store.sqlite_mut(), attr)
        .expect("No errors on add to cache");
    assert_value_present_for_attribute(
        &schema,
        &mut attribute_cache,
        attr,
        two.into(),
        TypedValue::Long(200),
    );
}

#[test]
fn test_remove_from_cache() {
    let mut store = populate_db();
    let schema = store.conn().current_schema();

    let kwr = kw!(:foo/bar);
    let entidr: Entid = schema
        .get_entid(&kwr)
        .expect("Expected entid for attribute")
        .into();
    let kwz = kw!(:foo/baz);
    let entidz: Entid = schema
        .get_entid(&kwz)
        .expect("Expected entid for attribute")
        .into();
    let kwp = kw!(:foo/bap);
    let entidp: Entid = schema
        .get_entid(&kwp)
        .expect("Expected entid for attribute")
        .into();

    let mut attribute_cache = SQLiteAttributeCache::default();

    let one = schema.get_entid(&kw!(:item/one)).expect("one");
    let two = schema.get_entid(&kw!(:item/two)).expect("two");
    assert!(attribute_cache
        .get_value_for_entid(&schema, entidz, one.into())
        .is_none());
    assert!(attribute_cache
        .get_values_for_entid(&schema, entidz, one.into())
        .is_none());
    assert!(attribute_cache
        .get_value_for_entid(&schema, entidz, two.into())
        .is_none());
    assert!(attribute_cache
        .get_values_for_entid(&schema, entidz, two.into())
        .is_none());
    assert!(attribute_cache
        .get_value_for_entid(&schema, entidp, one.into())
        .is_none());
    assert!(attribute_cache
        .get_values_for_entid(&schema, entidp, one.into())
        .is_none());

    attribute_cache
        .register(&schema, store.sqlite_mut(), entidr)
        .expect("No errors on add to cache");
    assert_value_present_for_attribute(
        &schema,
        &mut attribute_cache,
        entidr,
        one.into(),
        TypedValue::Long(100),
    );
    assert_value_present_for_attribute(
        &schema,
        &mut attribute_cache,
        entidr,
        two.into(),
        TypedValue::Long(200),
    );
    attribute_cache
        .register(&schema, store.sqlite_mut(), entidz)
        .expect("No errors on add to cache");
    assert_value_present_for_attribute(
        &schema,
        &mut attribute_cache,
        entidz,
        one.into(),
        TypedValue::Boolean(false),
    );
    assert_value_present_for_attribute(
        &schema,
        &mut attribute_cache,
        entidz,
        one.into(),
        TypedValue::Boolean(false),
    );
    attribute_cache
        .register(&schema, store.sqlite_mut(), entidp)
        .expect("No errors on add to cache");
    assert_values_present_for_attribute(
        &schema,
        &mut attribute_cache,
        entidp,
        one.into(),
        vec![
            TypedValue::typed_string("buckle my shoe"),
            TypedValue::typed_string("one"),
            TypedValue::typed_string("two"),
        ],
    );
    assert_values_present_for_attribute(
        &schema,
        &mut attribute_cache,
        entidp,
        two.into(),
        vec![
            TypedValue::typed_string("knock at my door"),
            TypedValue::typed_string("three"),
            TypedValue::typed_string("four"),
        ],
    );

    // test that we can remove an item from cache
    attribute_cache.unregister(entidz);
    assert!(!attribute_cache.is_attribute_cached_forward(entidz));
    assert!(attribute_cache
        .get_value_for_entid(&schema, entidz, one.into())
        .is_none());
    assert!(attribute_cache
        .get_values_for_entid(&schema, entidz, one.into())
        .is_none());
    assert!(attribute_cache
        .get_value_for_entid(&schema, entidz, two.into())
        .is_none());
    assert!(attribute_cache
        .get_values_for_entid(&schema, entidz, two.into())
        .is_none());
}

#[test]
fn test_remove_attribute_not_in_cache() {
    let store = populate_db();
    let mut attribute_cache = SQLiteAttributeCache::default();

    let schema = store.conn().current_schema();
    let kw = kw!(:foo/baz);
    let entid = schema
        .get_entid(&kw)
        .expect("Expected entid for attribute")
        .0;
    attribute_cache.unregister(entid);
    assert!(!attribute_cache.is_attribute_cached_forward(entid));
}

#[test]
fn test_fetch_attribute_value_for_entid() {
    let mut store = populate_db();
    let schema = store.conn().current_schema();

    let entities = store
        .q_once(r#"[:find ?e . :where [?e :foo/bar 100]]"#, None)
        .expect("Expected query to work")
        .into_scalar()
        .expect("expected scalar results");
    let entid = match entities {
        Some(Binding::Scalar(TypedValue::Ref(entid))) => entid,
        x => panic!("expected Some(Ref), got {:?}", x),
    };

    let kwr = kw!(:foo/bar);
    let attr_entid = schema
        .get_entid(&kwr)
        .expect("Expected entid for attribute")
        .0;

    let mut attribute_cache = SQLiteAttributeCache::default();

    attribute_cache
        .register(&schema, store.sqlite_mut(), attr_entid)
        .expect("No errors on add to cache");
    let val = attribute_cache
        .get_value_for_entid(&schema, attr_entid, entid)
        .expect("Expected value");
    assert_eq!(*val, TypedValue::Long(100));
}

#[test]
fn test_fetch_attribute_values_for_entid() {
    let mut store = populate_db();
    let schema = store.conn().current_schema();

    let entities = store
        .q_once(r#"[:find ?e . :where [?e :foo/bar 100]]"#, None)
        .expect("Expected query to work")
        .into_scalar()
        .expect("expected scalar results");
    let entid = match entities {
        Some(Binding::Scalar(TypedValue::Ref(entid))) => entid,
        x => panic!("expected Some(Ref), got {:?}", x),
    };

    let kwp = kw!(:foo/bap);
    let attr_entid = schema
        .get_entid(&kwp)
        .expect("Expected entid for attribute")
        .0;

    let mut attribute_cache = SQLiteAttributeCache::default();

    attribute_cache
        .register(&schema, store.sqlite_mut(), attr_entid)
        .expect("No errors on add to cache");
    let val = attribute_cache
        .get_values_for_entid(&schema, attr_entid, entid)
        .expect("Expected value");
    assert_eq!(
        *val,
        vec![
            TypedValue::typed_string("buckle my shoe"),
            TypedValue::typed_string("one"),
            TypedValue::typed_string("two")
        ]
    );
}

/// The cache answers as the store does after a transaction: a value retracted or replaced earlier
/// in the same `InProgress`, a replaced unique value (#377), and an attribute whose cardinality
/// changed.
#[test]
fn test_cache_follows_transactions() {
    let mut store = Store::open("").expect("opened");
    store
        .transact(
            "[{:db/ident :c/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one}
              {:db/ident :c/id :db/valueType :db.type/string :db/cardinality :db.cardinality/one
               :db/unique :db.unique/identity :db/index true}]",
        )
        .expect("schema");
    let a = store
        .transact(r#"[{:db/id "a" :c/n 1 :c/id "A"}]"#)
        .expect("a")
        .tempids["a"];
    store.cache(&kw!(:c/n), CacheDirection::Both).unwrap();
    store.cache(&kw!(:c/id), CacheDirection::Both).unwrap();
    fn values(q: &impl Queryable, query: &str) -> usize {
        q.q_once(query, None)
            .expect(query)
            .into_rel()
            .unwrap()
            .row_count()
    }
    let live = format!("[:find ?v :where [{a} :c/n ?v]]");

    let mut ip = store.begin_transaction().unwrap();
    ip.transact(format!("[[:db/retract {a} :c/n 1]]")).unwrap();
    assert_eq!(values(&ip, &live), 0);
    ip.commit().unwrap();
    assert_eq!(values(&store, &live), 0);

    // A caller that still holds the cache doesn't stop the commit.
    let held = store.conn().current_cache();
    store
        .transact(&format!(
            r#"[[:db/add {a} :c/id "B"] [:db/add {a} :c/n 1]]"#
        ))
        .unwrap();
    drop(held);
    assert_eq!(values(&store, r#"[:find ?e :where [?e :c/id "A"]]"#), 0);
    assert_eq!(values(&store, r#"[:find ?e :where [?e :c/id "B"]]"#), 1);

    store
        .transact("[[:db/add :c/n :db/cardinality :db.cardinality/many]]")
        .unwrap();
    assert_eq!(values(&store, &live), 1);
    store.transact(&format!("[[:db/add {a} :c/n 2]]")).unwrap();
    assert_eq!(values(&store, &live), 2);
}

/// A cached attribute whose uniqueness or cardinality changes is read again, and the values it had
/// before don't come back, in an `InProgress` or after it.
#[test]
fn test_cache_follows_schema_changes() {
    let mut store = Store::open("").expect("opened");
    store
        .transact(
            "[{:db/ident :c/s :db/valueType :db.type/string :db/cardinality :db.cardinality/one
               :db/index true}]",
        )
        .expect("schema");
    let a = store
        .transact(r#"[{:db/id "a" :c/s "x"}]"#)
        .expect("a")
        .tempids["a"];
    store.cache(&kw!(:c/s), CacheDirection::Both).unwrap();
    fn found(q: &impl Queryable) -> usize {
        let query = r#"[:find ?e :where [?e :c/s "x"]]"#;
        let rows = q.q_once(query, None).expect(query).into_rel();
        rows.unwrap().row_count()
    }
    store
        .transact("[[:db/add :c/s :db/unique :db.unique/value]]")
        .unwrap();
    assert_eq!(found(&store), 1);

    let mut ip = store.begin_transaction().unwrap();
    ip.transact(format!(r#"[[:db/retract {a} :c/s "x"]]"#))
        .unwrap();
    ip.transact("[[:db/add :c/s :db/cardinality :db.cardinality/many]]")
        .unwrap();
    assert_eq!(found(&ip), 0);
    ip.commit().unwrap();
    assert_eq!(found(&store), 0);
}

/// An attribute that is cached again in the `InProgress` that stopped caching it is read again.  The
/// values from before came back, although transactions had changed them meanwhile.
#[test]
fn test_cache_an_attribute_again() {
    for (change, want) in [
        ("[[:db/retract EID :c/n 1]]", 0),
        ("[[:db/add EID :c/n 2]]", 0),
        ("[[:db/add \"b\" :c/n 1]]", 2),
    ] {
        let mut store = Store::open("").expect("opened");
        store
            .transact("[{:db/ident :c/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one}]")
            .expect("schema");
        let a = store
            .transact(r#"[{:db/id "a" :c/n 1}]"#)
            .expect("a")
            .tempids["a"];
        fn found(q: &impl Queryable, query: &str) -> usize {
            let rows = q.q_once(query, None).expect(query).into_rel();
            rows.unwrap().row_count()
        }
        let by_entity = format!("[:find ?v :where [{a} :c/n ?v]]");
        store.cache(&kw!(:c/n), CacheDirection::Both).unwrap();
        let mut ip = store.begin_transaction().unwrap();
        ip.cache(&kw!(:c/n), CacheDirection::Both, CacheAction::Deregister)
            .unwrap();
        ip.transact(change.replace("EID", &a.to_string())).unwrap();
        let uncached = found(&ip, &by_entity);
        ip.cache(&kw!(:c/n), CacheDirection::Both, CacheAction::Register)
            .unwrap();
        let by_value = "[:find ?e :where [?e :c/n 1]]";
        assert_eq!(found(&ip, &by_entity), uncached, "{change}");
        assert_eq!(found(&ip, by_value), want, "{change}");
        ip.commit().unwrap();
        assert_eq!(found(&store, &by_entity), uncached, "{change}, after it");
        assert_eq!(found(&store, by_value), want, "{change}, after it");
    }
}

/// A forward-cached attribute with several values: a pattern on it answers with all of them.
#[test]
fn test_pattern_on_a_cached_cardinality_many_attribute() {
    let mut store = Store::open("").expect("opened");
    store
        .transact(
            "[{:db/ident :c/m :db/valueType :db.type/long :db/cardinality :db.cardinality/many}]",
        )
        .expect("schema");
    let a = store
        .transact(r#"[{:db/id "a" :c/m [1 2]}]"#)
        .expect("a")
        .tempids["a"];
    store.cache(&kw!(:c/m), CacheDirection::Both).unwrap();
    let found = store
        .q_once(&format!("[:find ?v :where [{a} :c/m ?v]]"), None)
        .unwrap();
    assert_eq!(found.into_rel().unwrap().row_count(), 2);
}

/// `lookup_values` on a cached cardinality-one attribute, and `lookup_value` on a cached
/// cardinality-many one, found nothing.
#[test]
fn test_lookups_agree_with_and_without_a_cache() {
    let mut store = Store::open("").unwrap();
    store
        .transact(
            "[{:db/ident :t/one :db/valueType :db.type/long :db/cardinality :db.cardinality/one}
              {:db/ident :t/many :db/valueType :db.type/long :db/cardinality :db.cardinality/many}]",
        )
        .unwrap();
    let e = store
        .transact(r#"[{:db/id "e" :t/one 1 :t/many 2} {:db/id "none" :db/doc "d"}]"#)
        .unwrap()
        .tempids;
    let lookups = |s: &Store| {
        let mut found = vec![];
        for e in [e["e"], e["none"]] {
            for a in [kw!(:t/one), kw!(:t/many)] {
                found.push((
                    s.lookup_value_for_attribute(e, &a).unwrap(),
                    s.lookup_values_for_attribute(e, &a).unwrap(),
                ));
            }
        }
        found
    };
    let before = lookups(&store);
    assert_eq!(
        before[0],
        (Some(TypedValue::Long(1)), vec![TypedValue::Long(1)])
    );
    for a in [kw!(:t/one), kw!(:t/many)] {
        store.cache(&a, CacheDirection::Forward).unwrap();
    }
    assert_eq!(lookups(&store), before);
}
