// Copyright 2026 Greg Burd
//
// Licensed under the Apache License, Version 2.0 (the "License"); you may not use
// this file except in compliance with the License. You may obtain a copy of the
// License at http://www.apache.org/licenses/LICENSE-2.0
// Unless required by applicable law or agreed to in writing, software distributed
// under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR
// CONDITIONS OF ANY KIND, either express or implied. See the License for the
// specific language governing permissions and limitations under the License.

//! A transaction that fails, or is only speculative, inside an `InProgress` leaves nothing
//! behind: not in the store, the schema, the attribute cache, or what observers hear.

use std::sync::{mpsc, Arc, Mutex};

use mentat::{kw, CacheDirection, HasSchema, Queryable, Store, TxObserver};

fn setup() -> (Store, i64) {
    let mut s = Store::open("").expect("opened");
    s.transact(
        "[{:db/ident :f/v :db/valueType :db.type/long :db/cardinality :db.cardinality/one}
          {:db/ident :f/id :db/valueType :db.type/string :db/cardinality :db.cardinality/one
           :db/unique :db.unique/identity :db/index true}]",
    )
    .expect("schema");
    let r = s.transact(r#"[{:db/id "a" :f/id "a" :f/v 1}]"#).expect("a");
    (s, r.tempids["a"])
}

/// Every user datom in the log, as text.
fn log(s: &Store) -> Vec<String> {
    let mut stmt = s
        .sqlite_ref()
        .prepare("SELECT e || ' ' || a || ' ' || v || ' ' || tx || ' ' || added FROM transactions ORDER BY 1")
        .unwrap();
    let rows = stmt.query_map([], |r| r.get(0)).unwrap();
    rows.map(|r| r.unwrap()).collect()
}

fn q(s: &impl Queryable, query: &str) -> String {
    format!("{:?}", s.q_once(query, None).expect(query).results)
}

// Fails in the last stage, after the datoms and the log are written: a unique attribute
// needs :db/index.
fn late_failure(a: i64) -> String {
    format!(
        "[[:db/add {a} :f/v 5]
          {{:db/ident :bad/one :db/unique :db.unique/value :db/valueType :db.type/string
            :db/cardinality :db.cardinality/one}}]"
    )
}

#[test]
fn a_failed_transact_leaves_nothing_behind() {
    let (mut s, a) = setup();
    s.cache(&kw!(:f/v), CacheDirection::Both).unwrap();
    let v = format!("[:find ?v . :where [{a} :f/v ?v]]");
    for bad in [
        late_failure(a),
        // Fails on a unique conflict, before anything is written.
        format!(r#"[[:db/add {a} :f/v 5] {{:db/id "x" :f/id "n"}} [:db/add 1 :f/id "a"]]"#),
        // Fails to parse.
        format!("[[:db/add {a} :f/v 5]"),
    ] {
        let mut ip = s.begin_transaction().unwrap();
        let first = ip.transact(format!("[[:db/add {a} :f/v 2]]")).unwrap();
        ip.transact(bad.as_str()).expect_err(&bad);
        assert_eq!(q(&ip, &v), "Scalar(Some(Scalar(Long(2))))", "{bad}");
        // A later transaction gets an id of its own, and the failed one's writes aren't in it.
        let next = ip.transact(format!("[[:db/add {a} :f/v 3]]")).unwrap();
        assert_eq!(next.tx_id, first.tx_id + 1);
        ip.commit().unwrap();

        assert_eq!(q(&s, &v), "Scalar(Some(Scalar(Long(3))))", "{bad}");
        assert_eq!(q(&s, "[:find ?e . :where [?e :f/v 5]]"), "Scalar(None)");
        let schema = s.current_schema().unwrap();
        assert!(schema.get_entid(&kw!(:bad/one)).is_none());
        assert!(log(&s).iter().all(|d| !d.contains("bad/one")), "{bad}");
        let last = s.last_tx_id();
        assert_eq!(s.transact("[]").unwrap().tx_id, last + 1, "{bad}");
        s.transact(&format!("[[:db/add {a} :f/v 1]]")).unwrap();
    }
}

#[test]
fn a_failed_first_transact_then_commit_saves_nothing() {
    let (mut s, a) = setup();
    let before = log(&s);
    let mut ip = s.begin_transaction().unwrap();
    ip.transact(late_failure(a).as_str()).unwrap_err();
    ip.commit().unwrap();
    assert_eq!(log(&s), before);
}

// SQLite can end the whole transaction on an error.  What the caller committed after that would
// be a transaction of its own, without the earlier writes.
#[test]
fn commit_fails_once_sqlite_has_rolled_back() {
    let (mut s, a) = setup();
    let before = log(&s);
    let mut ip = s.begin_transaction().unwrap();
    ip.transact(format!("[[:db/add {a} :f/v 2]]")).unwrap();
    ip.transaction.execute_batch("ROLLBACK").unwrap();
    for _ in 0..2 {
        let e = ip.transact(format!("[[:db/add {a} :f/v 3]]")).unwrap_err();
        assert!(e.to_string().contains("rolled back"), "{e}");
    }
    let e = ip.commit().unwrap_err();
    assert!(e.to_string().contains("rolled back"), "{e}");
    assert_eq!(log(&s), before);
    s.transact(&format!("[[:db/add {a} :f/v 4]]")).unwrap();
}

/// Rolling back to a savepoint also undoes what the `InProgress` holds in memory.  It kept an
/// attribute that the store no longer had, so later transactions could write to it.
#[test]
fn rollback_to_a_savepoint_leaves_nothing_behind() {
    let (mut s, a) = setup();
    s.cache(&kw!(:f/v), CacheDirection::Both).unwrap();
    let f_v = s.current_schema().unwrap().get_entid(&kw!(:f/v)).unwrap().0;
    let (send, heard) = mpsc::channel();
    let send = Mutex::new(send);
    s.register_observer(
        "watch".to_string(),
        Arc::new(TxObserver::new([f_v].into(), move |_, batch| {
            let txs: Vec<i64> = batch.into_iter().map(|(tx, _)| *tx).collect();
            send.lock().unwrap().send(txs).unwrap();
        })),
    );
    let mut ip = s.begin_transaction().unwrap();
    let kept = ip.transact(format!("[[:db/add {a} :f/v 2]]")).unwrap();
    ip.savepoint("sp").unwrap();
    let undone = ip
        .transact(format!(
            r#"[[:db/add {a} :f/v 3] {{:db/id "new" :f/id "new"}}
                {{:db/ident :f/new :db/valueType :db.type/long :db/cardinality :db.cardinality/one}}]"#
        ))
        .unwrap();
    ip.rollback_savepoint("sp").unwrap();
    let value = format!("[:find ?v . :where [{a} :f/v ?v]]");
    assert!(q(&ip, &value).contains("Long(2)"));
    assert_eq!(ip.last_tx_id(), kept.tx_id);
    let to_new = format!("[[:db/add {a} :f/new 5]]");
    assert!(ip.transact(to_new.as_str()).is_err());
    let again = ip.transact(r#"[{:db/id "b" :f/id "b"}]"#).unwrap();
    assert_eq!(again.tx_id, undone.tx_id);
    assert_eq!(again.tempids["b"], undone.tempids["new"]);
    ip.release_savepoint("sp").unwrap();
    ip.commit().unwrap();

    assert!(q(&s, &value).contains("Long(2)"));
    assert!(s.transact(&to_new).is_err());
    let wait = std::time::Duration::from_secs(5);
    assert_eq!(heard.recv_timeout(wait).unwrap(), vec![kept.tx_id]);
}

#[test]
fn speculation_stays_out_of_the_cache_and_observers() {
    let (mut s, a) = setup();
    s.cache(&kw!(:f/v), CacheDirection::Both).unwrap();
    let f_v = s.current_schema().unwrap().get_entid(&kw!(:f/v)).unwrap().0;
    let (send, heard) = mpsc::channel();
    let send = Mutex::new(send);
    s.register_observer(
        "watch".to_string(),
        Arc::new(TxObserver::new([f_v].into(), move |_, batch| {
            let txs: Vec<i64> = batch.into_iter().map(|(tx, _)| *tx).collect();
            send.lock().unwrap().send(txs).unwrap();
        })),
    );
    let mut ip = s.begin_transaction().unwrap();
    ip.transact_speculative(format!("[[:db/add {a} :f/v 70]]"))
        .unwrap();
    assert_eq!(q(&ip, "[:find ?e . :where [?e :f/v 70]]"), "Scalar(None)");
    let real = ip.transact(format!("[[:db/add {a} :f/v 2]]")).unwrap();
    ip.commit().unwrap();
    assert_eq!(q(&s, "[:find ?e . :where [?e :f/v 70]]"), "Scalar(None)");

    // The no-op assertion after it (#377) is not heard either.
    s.transact(&format!("[[:db/add {a} :f/v 2]]")).unwrap();
    let last = s.transact(&format!("[[:db/add {a} :f/v 9]]")).unwrap();
    let wait = std::time::Duration::from_secs(5);
    assert_eq!(heard.recv_timeout(wait).unwrap(), vec![real.tx_id]);
    assert_eq!(heard.recv_timeout(wait).unwrap(), vec![last.tx_id]);
}
