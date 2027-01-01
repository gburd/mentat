// Comprehensive parser tests for mentatd protocol parser.
//
// Tests cover:
// 1. All operation types parsing
// 2. Missing required fields
// 3. Invalid operation names
// 4. Invalid EDN input
// 5. Optional field handling
// 6. Edge cases in field values

use mentatd::protocol::parser::parse_request;
use mentatd::protocol::{DatomsIndex, Operation, Query};

// ============================================================================
// 1. List Databases
// ============================================================================

#[test]
fn test_parse_list_dbs() {
    let req = parse_request("{:op :list-dbs}").expect("parse failed");
    assert!(matches!(req, Operation::ListDatabases));
}

#[test]
fn test_parse_list_dbs_catalog_form() {
    let req = parse_request("{:op :datomic.catalog/list-dbs}").expect("parse failed");
    assert!(matches!(req, Operation::ListDatabases));
}

// ============================================================================
// 2. Create Database
// ============================================================================

#[test]
fn test_parse_create_db() {
    let req = parse_request("{:op :create-db :args {:db-name \"mydb\"}}").expect("parse failed");
    match req {
        Operation::CreateDatabase { db_name } => assert_eq!(db_name, "mydb"),
        _ => panic!("Expected CreateDatabase"),
    }
}

#[test]
fn test_parse_create_db_catalog_form() {
    let req = parse_request("{:op :datomic.catalog/create-db :args {:db-name \"testdb\"}}")
        .expect("parse failed");
    match req {
        Operation::CreateDatabase { db_name } => assert_eq!(db_name, "testdb"),
        _ => panic!("Expected CreateDatabase"),
    }
}

#[test]
fn test_parse_create_db_missing_name() {
    let result = parse_request("{:op :create-db}");
    assert!(result.is_err());
}

// ============================================================================
// 3. Delete Database
// ============================================================================

#[test]
fn test_parse_delete_db() {
    let req = parse_request("{:op :delete-db :args {:db-name \"olddb\"}}").expect("parse failed");
    match req {
        Operation::DeleteDatabase { db_name } => assert_eq!(db_name, "olddb"),
        _ => panic!("Expected DeleteDatabase"),
    }
}

#[test]
fn test_parse_delete_db_missing_name() {
    let result = parse_request("{:op :delete-db}");
    assert!(result.is_err());
}

// ============================================================================
// 4. Connect
// ============================================================================

#[test]
fn test_parse_connect() {
    let req = parse_request("{:op :connect :args {:db-name \"mydb\"}}").expect("parse failed");
    match req {
        Operation::Connect { db_name } => assert_eq!(db_name, "mydb"),
        _ => panic!("Expected Connect"),
    }
}

// ============================================================================
// 5. Db
// ============================================================================

#[test]
fn test_the_connection_id_names_the_store() {
    for (args, expected) in [
        (
            "{:connection-id \"acme/550e8400-e29b-41d4-a716-446655440000\"}",
            "acme",
        ),
        (
            "{:connection-id \"550e8400-e29b-41d4-a716-446655440000\"}",
            "default",
        ),
        ("{:connection-id \"acme/1\" :db-name \"other\"}", "other"),
        ("{}", "default"),
    ] {
        match parse_request(&format!("{{:op :db :args {args}}}")).expect("parse failed") {
            Operation::Db { store } => assert_eq!(store, expected, "{args}"),
            _ => panic!("Expected Db"),
        }
    }
}

// ============================================================================
// 6. Query
// ============================================================================

fn query(args: &str) -> Query {
    match parse_request(&format!("{{:op :q :args {args}}}")).expect("parse failed") {
        Operation::Query(query) => query,
        _ => panic!("Expected Query"),
    }
}

#[test]
fn test_parse_query() {
    // EDN data and a string of EDN mean the same.
    for text in [
        "[:find ?e :where [?e :a/b \"x\\\"y\"]]",
        "\"[:find ?e :where [?e :a/b 1]]\"",
    ] {
        let q = query(&format!("{{:query {text}}}"));
        assert!(q.query.contains(":find ?e :where"), "{}", q.query);
        assert!(edn::parse::value(&q.query).is_ok());
        assert_eq!(
            (q.args.len(), q.timeout, q.limit, q.offset),
            (0, None, None, None)
        );
        assert_eq!(
            (q.basis.as_of, q.basis.since, q.basis.history),
            (None, None, false)
        );
    }
    let q = query("{:query [:find ?e] :timeout 5000 :limit 10 :offset 5}");
    assert_eq!(
        (q.timeout, q.limit, q.offset),
        (Some(5000), Some(10), Some(5))
    );
    assert!(parse_request("{:op :q :args {}}").is_err());
    assert!(parse_request("{:op :q :args {:query [:find ?e] :limit -1}}").is_err());
}

/// Each `:in` value keeps its type on the way to pg_mentat.
#[test]
fn test_query_inputs_keep_their_types() {
    let q = query(
        "{:query [:find ?e] :args [\"Alice\" 30 2.0 true :a/b \":)\" [1 [\"x\" :y]] \
          #inst \"1970-01-01T00:00:00.000001Z\" \
          #uuid \"550e8400-e29b-41d4-a716-446655440000\"]}",
    );
    assert_eq!(
        serde_json::json!(q.args),
        serde_json::json!([
            "Alice",
            30,
            {"_t": "double", "v": 2.0},
            true,
            ":a/b",
            {"_t": "string", "v": ":)"},
            [1, ["x", ":y"]],
            {"_t": "inst", "v": 1},
            {"_t": "uuid", "v": "550e8400-e29b-41d4-a716-446655440000"},
        ])
    );
    assert!(parse_request("{:op :q :args {:query [:find ?e] :args [{:a 1}]}}").is_err());
}

// ============================================================================
// 7. Transact
// ============================================================================

#[test]
fn test_parse_transact() {
    let request = "{:op :transact :args {:tx-data [[:db/add \"e\" :a/b \"say \\\"hi\\\"\"]]}}";
    match parse_request(request).expect("parse failed") {
        Operation::Transact { store, tx_data } => {
            assert_eq!(store, "default");
            assert_eq!(tx_data, r#"[ [ :db/add "e" :a/b "say \"hi\"" ] ]"#);
        }
        _ => panic!("Expected Transact"),
    }
    assert!(parse_request("{:op :transact :args {:connection-id \"abc\"}}").is_err());
}

// ============================================================================
// 8. Pull
// ============================================================================

#[test]
fn test_parse_pull() {
    let req =
        parse_request("{:op :pull :args {:pattern [:person/name :person/age] :entity-id 10001}}")
            .expect("parse failed");
    match req {
        Operation::Pull {
            pattern, entity_id, ..
        } => {
            assert!(pattern.contains(":person/name"));
            assert_eq!(entity_id, 10001);
        }
        _ => panic!("Expected Pull"),
    }
}

// ============================================================================
// 9. Time Travel Operations
// ============================================================================

#[test]
fn test_parse_the_basis_of_a_query() {
    for (op, args, as_of, since, history) in [
        (":as-of", ":t 7", Some(7), None, false),
        (":since", ":t 7", None, Some(7), false),
        (":history", "", None, None, true),
        (":q", ":db-id \"default@9\"", Some(9), None, false),
    ] {
        let request = format!("{{:op {op} :args {{:query [:find ?e] {args}}}}}");
        match parse_request(&request).expect("parse failed") {
            Operation::Query(q) => assert_eq!(
                (q.basis.as_of, q.basis.since, q.basis.history),
                (as_of, since, history),
                "{request}"
            ),
            _ => panic!("Expected Query"),
        }
    }
    assert!(parse_request("{:op :as-of :args {:query [:find ?e]}}").is_err());
    assert!(parse_request("{:op :q :args {:query [:find ?e] :db-id \"nope\"}}").is_err());
}

// ============================================================================
// 10. Datoms
// ============================================================================

#[test]
fn test_parse_datoms() {
    match parse_request("{:op :datoms :args {:index :avet :components [:p/age 30]}}") {
        Ok(Operation::Datoms(d)) => {
            assert_eq!(d.index, DatomsIndex::AVET);
            assert_eq!(d.components.len(), 2);
        }
        other => panic!("Expected Datoms, got {other:?}"),
    }
    let range = "{:op :index-range :args {:attrid \"p/age\" :start 5 :end 40 :limit 3}}";
    match parse_request(range) {
        Ok(Operation::Datoms(d)) => {
            assert_eq!(d.components[0].to_string(), ":p/age");
            assert_eq!(d.start, Some(edn::Value::Integer(5)));
            assert_eq!((d.end, d.limit), (Some(edn::Value::Integer(40)), Some(3)));
        }
        other => panic!("Expected Datoms, got {other:?}"),
    }
    assert!(parse_request("{:op :datoms :args {:index :nope}}").is_err());
    assert!(parse_request("{:op :index-range :args {:attrid \":a} {:b\"}}").is_err());
}

// ============================================================================
// 11. TX Range
// ============================================================================

#[test]
fn test_parse_tx_range() {
    let req =
        parse_request("{:op :tx-range :args {:start 1000001 :end 1000010}}").expect("parse failed");
    match req {
        Operation::TxRange { start, end, .. } => {
            assert_eq!(start, Some(1000001));
            assert_eq!(end, Some(1000010));
        }
        _ => panic!("Expected TxRange"),
    }
}

#[test]
fn test_parse_tx_range_no_bounds() {
    let req = parse_request("{:op :tx-range :args {}}").expect("parse failed");
    match req {
        Operation::TxRange { start, end, .. } => {
            assert!(start.is_none());
            assert!(end.is_none());
        }
        _ => panic!("Expected TxRange"),
    }
}

// ============================================================================
// 12. With (speculative transaction)
// ============================================================================

#[test]
fn test_parse_with() {
    let req =
        parse_request("{:op :with :args {:tx-data [[:db/add \"e\" :person/name \"Alice\"]]}}")
            .expect("parse failed");
    match req {
        Operation::With { tx_data, .. } => {
            assert!(tx_data.contains(":person/name"));
        }
        _ => panic!("Expected With"),
    }
}

// ============================================================================
// 13. BasisT and Health
// ============================================================================

#[test]
fn test_parse_basis_t() {
    let req = parse_request("{:op :basis-t}").expect("parse failed");
    assert!(matches!(req, Operation::BasisT { .. }));
}

#[test]
fn test_parse_health() {
    let req = parse_request("{:op :health}").expect("parse failed");
    assert!(matches!(req, Operation::Health));
}

#[test]
fn test_parse_db_snapshot() {
    let req = parse_request("{:op :db-snapshot}").expect("parse failed");
    assert!(matches!(req, Operation::DbSnapshot { .. }));
}

// ============================================================================
// 14. Error Cases
// ============================================================================

#[test]
fn test_parse_invalid_edn() {
    let result = parse_request("not valid edn");
    assert!(result.is_err());
}

#[test]
fn test_parse_not_a_map() {
    let result = parse_request("[1 2 3]");
    assert!(result.is_err());
}

#[test]
fn test_parse_missing_op() {
    let result = parse_request("{:db-name \"test\"}");
    assert!(result.is_err());
}

#[test]
fn test_parse_op_not_keyword() {
    let result = parse_request("{:op \"list-dbs\"}");
    assert!(result.is_err());
}

#[test]
fn test_parse_unknown_op() {
    let result = parse_request("{:op :nonexistent-operation}");
    assert!(result.is_err());
}

#[test]
fn test_parse_empty_map() {
    let result = parse_request("{}");
    assert!(result.is_err());
}

#[test]
fn test_parse_empty_string() {
    let result = parse_request("");
    assert!(result.is_err());
}

// ============================================================================
// 16. Edge Cases
// ============================================================================

#[test]
fn test_parse_whitespace_tolerance() {
    let req = parse_request("  {   :op   :list-dbs   }  ").expect("whitespace should be tolerated");
    assert!(matches!(req, Operation::ListDatabases));
}

#[test]
fn test_parse_unicode_in_db_name() {
    let req =
        parse_request("{:op :create-db :args {:db-name \"日本語db\"}}").expect("parse failed");
    match req {
        Operation::CreateDatabase { db_name } => assert_eq!(db_name, "日本語db"),
        _ => panic!("Expected CreateDatabase"),
    }
}

/// A store's name in the wrong place would send a write to the default store.
#[test]
fn unknown_keys_are_refused() {
    for (request, key) in [
        (
            r#"{:op :transact :db-name "acme" :args {:tx-data []}}"#,
            ":db-name",
        ),
        (r#"{:op :transact :args {:db "acme" :tx-data []}}"#, ":db"),
        (
            r#"{:op :transact :args {:x/db-name "acme" :tx-data []}}"#,
            ":x/db-name",
        ),
        (
            r#"{:op :transact :args {"db-name" "acme" :tx-data []}}"#,
            "\"db-name\"",
        ),
        (
            "{:op :q :args {:query [:find ?e :where [?e :a _]] :limt 2}}",
            ":limt",
        ),
    ] {
        let error = mentatd::protocol::parser::parse_request(request).unwrap_err();
        let expected = format!("unknown key {key} in ");
        assert!(error.to_string().contains(&expected), "{request}: {error}");
    }
}

/// Each of these would send a write to the default store.
#[test]
fn a_store_that_is_not_named_right_is_refused() {
    for args in ["{:db-name nil}", "{:connection-id \"acme\"}"] {
        let request = format!("{{:op :db-stats :args {args}}}");
        assert!(parse_request(&request).is_err(), "{args}");
    }
}
