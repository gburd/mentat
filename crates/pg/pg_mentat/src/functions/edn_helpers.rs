/// Comprehensive EDN-based helper functions for pg_mentat
///
/// These functions provide EDN-native interfaces for batch operations,
/// import/export, and advanced query patterns.
use crate::error::MentatError;
use crate::functions::edn_functions::edn_value_to_json;
use pgrx::datum::DatumWithOid;
use pgrx::prelude::*;
use pgrx::spi::Spi;
use pgrx::JsonB;
use serde_json::{json, Value as JsonValue};

/// Execute multiple operations in a single EDN batch document
///
/// Supports: :query, :transact, :pull, :entity operations
///
/// Example:
/// ```sql
/// SELECT mentat.batch('[
///   [:query [:find ?e :where [?e :person/name]]]
///   [:query [:find ?e :in $ ?n :where [?e :person/name ?n]] {:inputs ["Alice"]}]
///   [:transact [{:db/id "new" :person/name "Alice"}]]
///   [:pull [:person/name :person/email] 100]
///   [:entity 101]
/// ]');
/// ```
///
/// Returns JSONB array with results for each operation:
/// ```json
/// [
///   {"type": "query", "results": [[100], [101]]},
///   {"type": "transact", "tx-id": 1001, "tempids": {"new": 102}},
///   {"type": "pull", "result": {":person/name": "Alice", ...}},
///   {"type": "entity", "result": {":db/id": 101, ...}}
/// ]
/// ```
#[pg_extern(schema = "mentat")]
fn batch(edn_batch: &str) -> Result<JsonB, Box<dyn std::error::Error + Send + Sync>> {
    use edn::parse;

    // Parse the EDN batch document
    let value_and_span = parse::value(edn_batch)?;
    let value = value_and_span.without_spans();

    // Expect a vector of operations
    let ops = match value {
        edn::Value::Vector(v) => v,
        _ => return Err(MentatError::InvalidTransaction {
            message: "Batch document must be an EDN vector of operations. Example: [[:query ...] [:transact ...]]".to_string(),
        }.into()),
    };

    let mut results = Vec::new();

    // Execute each operation in sequence
    for op in ops {
        match op {
            edn::Value::Vector(ref op_vec) if !op_vec.is_empty() => {
                let op_type = &op_vec[0];

                let result = match op_type {
                    edn::Value::Keyword(kw) if kw.namespace().is_none() => match kw.name() {
                        "query" => execute_query_op(&op_vec)?,
                        "transact" => execute_transact_op(&op_vec)?,
                        "pull" => execute_pull_op(&op_vec)?,
                        "entity" => execute_entity_op(&op_vec)?,
                        "schema" => execute_schema_op()?,
                        other => return Err(MentatError::UnknownBatchOp {
                            op: other.to_string(),
                        }.into()),
                    },
                    _ => return Err(MentatError::BatchMissingArg {
                        op: "batch".to_string(),
                        message: "Each batch operation must start with a keyword (:query, :transact, :pull, :entity, :schema).".to_string(),
                    }.into()),
                };

                results.push(result);
            }
            _ => return Err(MentatError::BatchMissingArg {
                op: "batch".to_string(),
                message: "Each batch operation must be a vector starting with a keyword. Example: [:query [:find ?e :where [?e :attr ?v]]]".to_string(),
            }.into()),
        }
    }

    Ok(JsonB(json!(results)))
}

/// Helper: Execute a query operation: `[:query [:find ...]]`, with the options
/// of `edn_q` in a map after it if there are any, or the query's clauses
/// without the vector around them, `[:query :find ...]`.
fn execute_query_op(
    op_vec: &[edn::Value],
) -> Result<JsonValue, Box<dyn std::error::Error + Send + Sync>> {
    let (query, options) = match &op_vec[1..] {
        [query @ edn::Value::Vector(_)] => (query.to_string(), json!({})),
        [query @ edn::Value::Vector(_), edn::Value::Map(options)] => {
            let mut json = serde_json::Map::new();
            for (k, v) in options {
                let key = match k {
                    edn::Value::Text(s) => s.clone(),
                    k => k.to_string().trim_start_matches(':').to_string(),
                };
                json.insert(key, edn_value_to_json(v));
            }
            (query.to_string(), JsonValue::Object(json))
        }
        clauses @ [edn::Value::Keyword(_), ..] => {
            let query = edn::Value::Vector(clauses.to_vec());
            (query.to_string(), json!({}))
        }
        _ => {
            return Err(MentatError::BatchMissingArg {
                op: "query".to_string(),
                message: "Requires a query, and after it at most a map of options. Example: \
                          [:query [:find ?e :in $ ?n :where [?e :person/name ?n]] \
                          {:inputs [\"Alice\"]}]"
                    .to_string(),
            }
            .into())
        }
    };
    let result = crate::functions::query::mentat_query(&query, JsonB(options))?;

    Ok(json!({
        "type": "query",
        "results": result.0
    }))
}

/// Helper: Execute a transact operation: `[:transact [item ...]]`, or the items
/// without the vector around them, `[:transact item ...]`.
fn execute_transact_op(
    op_vec: &[edn::Value],
) -> Result<JsonValue, Box<dyn std::error::Error + Send + Sync>> {
    let is_item = |v: &edn::Value| match v {
        edn::Value::Map(_) => true,
        edn::Value::Vector(v) => matches!(v.first(), Some(edn::Value::Keyword(_))),
        _ => false,
    };
    let items = match &op_vec[1..] {
        [edn::Value::Vector(items)] if !is_item(&op_vec[1]) => items,
        items => items,
    };
    if op_vec.len() < 2 || !items.iter().all(is_item) {
        return Err(MentatError::BatchMissingArg {
            op: "transact".to_string(),
            message: "Requires transaction data: maps, or vectors that start with a keyword. \
                      Example: [:transact [[:db/add \"new\" :person/name \"Alice\"]]]"
                .to_string(),
        }
        .into());
    }
    let tx_data = edn::Value::Vector(items.to_vec()).to_string();
    let result_str = crate::functions::transact::mentat_transact(&tx_data)?;
    let result: JsonValue = serde_json::from_str(&result_str)?;

    Ok(json!({
        "type": "transact",
        "result": result
    }))
}

/// Helper: Execute a pull operation
///
/// Supports both single entity and multi-entity pulls:
///   [:pull [:person/name] 100]
///   [:pull [:person/name] [100 101 102]]
fn execute_pull_op(
    op_vec: &[edn::Value],
) -> Result<JsonValue, Box<dyn std::error::Error + Send + Sync>> {
    if op_vec.len() < 3 {
        return Err(MentatError::BatchMissingArg {
            op: "pull".to_string(),
            message: "Requires a pattern and entity ID(s). Example: [:pull [:person/name] 100] or [:pull [:person/name] [100 101]]".to_string(),
        }.into());
    }

    // Get pattern string
    let pattern_str = op_vec[1].to_string();

    match &op_vec[2] {
        edn::Value::Integer(n) => {
            // Single entity pull
            let result = crate::functions::pull::mentat_pull(&pattern_str, *n)?;
            Ok(json!({
                "type": "pull",
                "result": result.0
            }))
        }
        edn::Value::Vector(ids) => {
            // Multi-entity pull
            let mut entity_ids = Vec::with_capacity(ids.len());
            for id_val in ids {
                match id_val {
                    edn::Value::Integer(n) => entity_ids.push(*n),
                    _ => return Err(MentatError::BatchMissingArg {
                        op: "pull".to_string(),
                        message: "Entity IDs must be integers. Example: [:pull [:person/name] [100 101]]".to_string(),
                    }.into()),
                }
            }
            let result = crate::functions::pull::mentat_pull_many(&pattern_str, entity_ids)?;
            Ok(json!({
                "type": "pull-many",
                "results": result.0
            }))
        }
        _ => Err(MentatError::BatchMissingArg {
            op: "pull".to_string(),
            message: "Entity ID must be an integer or vector of integers. Example: [:pull [:person/name] 100] or [:pull [:person/name] [100 101]]".to_string(),
        }.into()),
    }
}

/// Helper: Execute an entity operation
fn execute_entity_op(
    op_vec: &[edn::Value],
) -> Result<JsonValue, Box<dyn std::error::Error + Send + Sync>> {
    if op_vec.len() < 2 {
        return Err(MentatError::BatchMissingArg {
            op: "entity".to_string(),
            message: "Requires an entity ID. Example: [:entity 100]".to_string(),
        }
        .into());
    }

    // Get entity ID
    let entity_id = match &op_vec[1] {
        edn::Value::Integer(n) => *n,
        _ => {
            return Err(MentatError::BatchMissingArg {
                op: "entity".to_string(),
                message: "Entity ID must be an integer. Example: [:entity 100]".to_string(),
            }
            .into())
        }
    };

    // Execute entity lookup
    let result = crate::functions::entity::mentat_entity(entity_id)?;

    Ok(json!({
        "type": "entity",
        "result": result.0
    }))
}

/// Helper: Execute a schema operation
fn execute_schema_op() -> Result<JsonValue, Box<dyn std::error::Error + Send + Sync>> {
    let result = crate::functions::schema::mentat_schema()?;

    Ok(json!({
        "type": "schema",
        "result": result.0
    }))
}

use crate::types::constants::type_tag;
use crate::types::instant::sql_micros_from_instant;

/// An entity's attributes and their values, by attribute ident.
type Facts = std::collections::BTreeMap<String, Vec<edn::Value>>;

/// Export entities to EDN format
///
/// Takes a list of entity IDs and exports them as EDN transaction data
/// that can be imported into another database.
///
/// Example:
/// ```sql
/// SELECT mentat.export_edn(ARRAY[100, 101, 102]);
/// ```
///
/// Returns:
/// ```edn
/// [
///   {:db/id "100"
///    :person/name "Alice"
///    :person/friend [ "101" ]}
///   {:db/id "101"
///    :person/name "Bob"}
/// ]
/// ```
///
/// The ids are tempids: entity ids mean nothing in another store, which may
/// have given them to other entities or do so later. A ref to an entity that
/// isn't exported is its ident, or its entity id if it has none.
#[pg_extern(schema = "mentat")]
fn export_edn(entity_ids: Vec<i64>) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let cache = crate::cache::get_cache();
    let mut entities = std::collections::BTreeMap::<i64, Facts>::new();
    // First what is exported, so that a ref can tell.
    let exported: std::collections::BTreeSet<i64> = Spi::connect(|client| {
        client
            .select(
                "SELECT DISTINCT e FROM mentat.current_datoms WHERE e = ANY($1)",
                None,
                &[DatumWithOid::from(entity_ids)],
            )?
            .map(|row| Ok(row.get::<i64>(1)?.unwrap_or_default()))
            .collect::<Result<_, pgrx::spi::SpiError>>()
    })?;
    // System entities have the same idents in every store.
    let entity = |e: i64, exported: bool| match cache.get_ident(e) {
        Some(ident) if !exported || e < FIRST_USER_ENTID => keyword_value(&ident),
        _ if exported => Ok(edn::Value::Text(e.to_string())),
        _ => Ok(edn::Value::Integer(e)),
    };
    let query = format!(
        "SELECT e, a, value_type_tag, \
                v_ref, v_bool, v_long, v_double, \
                v_text, v_keyword, \
                {} AS v_instant_micros, \
                v_uuid::pg_catalog.text, v_bytes \
         FROM mentat.current_datoms \
         WHERE e = ANY($1) \
         ORDER BY e, a",
        sql_micros_from_instant("v_instant")
    );
    Spi::connect(|client| {
        let ids: Vec<i64> = exported.iter().copied().collect();
        for row in client.select(&query, None, &[DatumWithOid::from(ids)])? {
            let missing = |column: &str| MentatError::DataCorruption {
                message: format!("a current datom has no {column}"),
            };
            let e = row.get::<i64>(1)?.ok_or_else(|| missing("entity"))?;
            let a = row.get::<i64>(2)?.ok_or_else(|| missing("attribute"))?;
            let tag = row.get::<i16>(3)?.ok_or_else(|| missing("type"))?;
            let value = match row_value_to_edn(&row, tag, 4)? {
                edn::Value::Integer(v) if tag == type_tag::REF => entity(v, exported.contains(&v))?,
                value => value,
            };
            let ident = cache
                .get_ident(a)
                .ok_or_else(|| MentatError::AttributeNotFound {
                    attr: format!("entid:{a}"),
                    available: crate::error::get_available_attributes(),
                    suggestion: None,
                })?;
            let facts = entities.entry(e).or_default();
            facts.entry(ident).or_default().push(value);
        }
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })?;

    let mut parts = Vec::with_capacity(entities.len());
    for (e, facts) in entities {
        let mut part = format!("{{:db/id {}", entity(e, true)?);
        for (ident, mut values) in facts {
            let many = cache
                .get_attribute_by_ident(&ident)
                .is_some_and(|attr| attr.cardinality == "many");
            // `[:some/ident :other/ident]` could be a lookup ref; three values
            // can't, and repeating one changes nothing.
            if let [first @ edn::Value::Keyword(_), _] = values.as_slice() {
                values.push(first.clone());
            }
            let value = match values.as_slice() {
                [value] if !many => value.clone(),
                _ => edn::Value::Vector(values),
            };
            part.push_str(&format!("\n   {} {value}", keyword_value(&ident)?));
        }
        part.push('}');
        parts.push(part);
    }
    Ok(format!("[\n  {}\n]", parts.join("\n  ")))
}

/// Entity ids below this belong to the attributes and idents every store has;
/// `mentat.partition_db_seq` starts here.
const FIRST_USER_ENTID: i64 = 100;

/// The first transaction after the one that made a store's system entities;
/// `mentat.partition_tx_seq` starts here.
const FIRST_TX: i64 = 1_000_000_000_000;

/// The keyword that `stored` holds, with or without its colon.
fn keyword_value(stored: &str) -> Result<edn::Value, MentatError> {
    edn::Keyword::read(&format!(":{}", stored.trim_start_matches(':')))
        .map(edn::Value::Keyword)
        .ok_or_else(|| MentatError::DataCorruption {
            message: format!("{stored:?} is not a keyword"),
        })
}

/// Import entities from EDN format
///
/// Takes EDN transaction data and imports it into the database.
/// Supports both tempid allocation and explicit entity IDs.
///
/// Example:
/// ```sql
/// SELECT mentat.import_edn('[
///   {:db/id "alice"
///    :person/name "Alice"
///    :person/email "alice@example.com"}
///   {:db/id "bob"
///    :person/name "Bob"}
/// ]');
/// ```
///
/// Returns transaction report:
/// ```json
/// {
///   "tx-id": 1001,
///   "tempids": {"alice": 100, "bob": 101},
///   "datoms-inserted": 4
/// }
/// ```
#[pg_extern(schema = "mentat")]
fn import_edn(edn_data: &str) -> Result<JsonB, Box<dyn std::error::Error + Send + Sync>> {
    // Import is just a transact operation
    let result_str = crate::functions::transact::mentat_transact(edn_data)?;
    let result: JsonValue = serde_json::from_str(&result_str)?;
    Ok(JsonB(result))
}

/// Query and export matching entities to EDN
///
/// Executes a query and exports all matching entities to EDN format.
///
/// Example:
/// ```sql
/// SELECT mentat.query_export_edn(
///   '[:find ?e :where [?e :person/name]]',
///   '{}'
/// );
/// ```
#[pg_extern(schema = "mentat")]
fn query_export_edn(
    query: &str,
    inputs: JsonB,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    // Execute query to get entity IDs
    let result = crate::functions::query::mentat_query(query, inputs)?;

    // The first column of a relation, or the values of any other find spec.
    let rows = result.0.get("results").or_else(|| result.0.get("result"));
    let entity_ids = match rows {
        Some(JsonValue::Array(rows)) => rows
            .iter()
            .filter_map(|row| row.get(0).unwrap_or(row).as_i64())
            .collect(),
        Some(JsonValue::Number(n)) => n.as_i64().into_iter().collect(),
        _ => Vec::new(),
    };

    // Export entities
    export_edn(entity_ids)
}

/// Export entire database to EDN format
///
/// Exports all entities with their facts, the schema included, as EDN
/// transaction data that `mentat.import_edn` can load into an empty store.
/// **Warning:** Can be very large for big databases.
///
/// Transactions are left out unless they carry facts besides their time or
/// something refers to them; those are imported as ordinary entities.
///
/// Example:
/// ```sql
/// SELECT mentat.export_all_edn();
/// ```
#[pg_extern(schema = "mentat")]
fn export_all_edn() -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let entity_ids: Vec<i64> = Spi::connect(|client| {
        client
            .select(
                "SELECT DISTINCT e FROM mentat.current_datoms \
                 WHERE a <> (SELECT entid FROM mentat.idents WHERE ident = ':db/txInstant') \
                   AND NOT (e < $1 AND a < $1 AND tx < $2) \
                 UNION \
                 SELECT v FROM mentat.current_ref r \
                 WHERE store_id = 0 AND EXISTS \
                     (SELECT FROM mentat.current_instant WHERE store_id = 0 AND e = r.v)",
                None,
                &[
                    DatumWithOid::from(FIRST_USER_ENTID),
                    DatumWithOid::from(FIRST_TX),
                ],
            )?
            .map(|row| Ok(row.get::<i64>(1)?.unwrap_or_default()))
            .collect::<Result<_, pgrx::spi::SpiError>>()
    })?;

    export_edn(entity_ids)
}

/// Convert a typed value from an SPI row to an EDN value (a ref to its entity
/// id).
///
/// Columns at col_offset:
///   +0 = v_ref, +1 = v_bool, +2 = v_long, +3 = v_double,
///   +4 = v_text, +5 = v_keyword, +6 = v_instant_micros, +7 = v_uuid::TEXT, +8 = v_bytes
fn row_value_to_edn(
    row: &pgrx::spi::SpiHeapTupleData<'_>,
    type_tag: i16,
    col_offset: usize,
) -> Result<edn::Value, Box<dyn std::error::Error + Send + Sync>> {
    let missing = || MentatError::DataCorruption {
        message: format!("Missing value for type_tag {type_tag}"),
    };
    let unreadable = |v: &dyn std::fmt::Display| MentatError::DataCorruption {
        message: format!("{v} is not a value of type_tag {type_tag}"),
    };
    Ok(match type_tag {
        type_tag::REF => edn::Value::Integer(row.get(col_offset)?.ok_or_else(missing)?),
        type_tag::BOOLEAN => edn::Value::Boolean(row.get(col_offset + 1)?.ok_or_else(missing)?),
        type_tag::LONG => edn::Value::Integer(row.get(col_offset + 2)?.ok_or_else(missing)?),
        type_tag::DOUBLE => edn::Value::from_float(row.get(col_offset + 3)?.ok_or_else(missing)?),
        type_tag::STRING => edn::Value::Text(row.get(col_offset + 4)?.ok_or_else(missing)?),
        type_tag::KEYWORD => {
            let k: String = row.get(col_offset + 5)?.ok_or_else(missing)?;
            keyword_value(&k)?
        }
        type_tag::INSTANT => {
            let micros: i64 = row.get(col_offset + 6)?.ok_or_else(missing)?;
            edn::Value::Instant(
                edn::DateTime::from_timestamp_micros(micros).ok_or_else(|| unreadable(&micros))?,
            )
        }
        type_tag::UUID => {
            let u: String = row.get(col_offset + 7)?.ok_or_else(missing)?;
            edn::Value::Uuid(edn::Uuid::parse_str(&u).map_err(|_| unreadable(&u))?)
        }
        type_tag::BYTES => {
            let b: Vec<u8> = row.get(col_offset + 8)?.ok_or_else(missing)?;
            edn::Value::Bytes(b.into())
        }
        _ => return Err(MentatError::UnsupportedType { type_tag }.into()),
    })
}

/// Pretty-print an EDN string with proper indentation
///
/// Parses the input EDN and formats it with smart line-breaking:
/// compact for simple values, expanded for complex/nested structures.
///
/// The optional `width` parameter controls the target line width (default: 80).
/// Shorter widths produce more vertical output; longer widths keep more on one line.
///
/// Example:
/// ```sql
/// SELECT edn_pretty('{:person/name "Alice" :person/age 30}');
/// -- Returns:
/// -- {:person/age 30
/// --  :person/name "Alice"}
///
/// SELECT edn_pretty('[:find ?e :where [?e :person/name]]', 40);
/// -- Returns:
/// -- [:find
/// --  ?e
/// --  :where
/// --  [?e :person/name]]
/// ```
#[pg_extern(immutable, parallel_safe)]
fn edn_pretty(
    edn_input: &str,
    width: default!(Option<i32>, "NULL"),
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    use edn::parse;

    let width = match width {
        Some(w) if w > 0 => w as usize,
        Some(_) => {
            return Err(MentatError::InvalidQuery {
                message: "width must be a positive integer".to_string(),
                suggestion: Some("Use a positive integer like 40, 80, or 120".to_string()),
            }
            .into());
        }
        None => 80,
    };

    let value = parse::value(edn_input)
        .map_err(|e| MentatError::InvalidQuery {
            message: format!("Failed to parse EDN: {}", e),
            suggestion: Some(
                "Ensure the input is valid EDN. Example: {:key \"value\"}".to_string(),
            ),
        })?
        .without_spans();

    value
        .to_pretty(width)
        .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> {
            MentatError::InvalidQuery {
                message: format!("Failed to format EDN: {}", e),
                suggestion: None,
            }
            .into()
        })
}

#[cfg(any(test, feature = "pg_test"))]
#[pg_schema]
mod tests {
    use super::*;

    #[pg_test]
    fn test_edn_helpers_compile() {
        crate::ensure_extension_loaded();
        // Compilation test
        assert!(true);
    }

    fn setup() {
        crate::ensure_extension_loaded();
        Spi::run("SELECT bootstrap_schema()").expect("bootstrap_schema failed");
        crate::functions::transact::mentat_transact(
            r#"[{:db/ident :eh/s :db/valueType :db.type/string :db/cardinality :db.cardinality/one
                 :db/unique :db.unique/identity}
                {:db/ident :eh/admin :db/valueType :db.type/boolean :db/cardinality :db.cardinality/one}
                {:db/ident :eh/tags :db/valueType :db.type/string :db/cardinality :db.cardinality/many}
                {:db/ident :eh/one :db/valueType :db.type/ref :db/cardinality :db.cardinality/one}
                {:db/ident :eh/refs :db/valueType :db.type/ref :db/cardinality :db.cardinality/many}
                {:db/ident :eh/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one}
                {:db/ident :eh/d :db/valueType :db.type/double :db/cardinality :db.cardinality/many}
                {:db/ident :eh/t :db/valueType :db.type/instant :db/cardinality :db.cardinality/many}
                {:db/ident :eh/u :db/valueType :db.type/uuid :db/cardinality :db.cardinality/one}
                {:db/ident :eh/k :db/valueType :db.type/keyword :db/cardinality :db.cardinality/many}
                {:db/ident :eh/b :db/valueType :db.type/bytes :db/cardinality :db.cardinality/many}]"#,
        )
        .expect("schema");
    }

    fn q(query: &str) -> JsonValue {
        crate::functions::query::mentat_query(query, JsonB(json!({})))
            .unwrap_or_else(|e| panic!("{query}: {e}"))
            .0["results"]
            .clone()
    }

    fn count(query: &str) -> usize {
        q(query).as_array().map_or(0, Vec::len)
    }

    /// Strings that end a string, a map or an operation early if the batch is
    /// pasted together from unescaped text.
    const HOSTILE: &[&str] = &[
        r#"x"} {:db/id "evil" :eh/admin true :eh/s "y"#,
        r#"x"] [:db/add "evil" :eh/admin true] [:db/add "e" :eh/s "y"#,
        r#"x"}] [:transact [{:eh/admin true}]] [:transact [{:eh/s "y"#,
        r#"x"]]] [[:transact [[:db/add "e" :eh/admin true"#,
        r#"\"} {:eh/admin true :eh/s "#,
        r#"\\"} {:eh/admin true} {:eh/s "a"#,
        r#"" :eh/admin true :eh/s2 ""#,
        "\\",
        "\\\\",
        "\"",
        "a\nb} {:eh/admin true}",
        "; {:eh/admin true}",
        "#_ {:eh/admin true}",
        "[[:transact [{:eh/admin true}]]]",
        ":eh/admin",
        "nil",
        "'; SELECT 1; --",
        "$1",
        "é\u{2028}",
        "\u{1}\u{1b}",
        "",
    ];

    #[pg_test]
    fn test_batch_strings_are_data() {
        setup();
        for (i, s) in HOSTILE.iter().enumerate() {
            let text = edn::Value::Text((*s).to_string());
            let key = edn::Value::Text(format!("{i} {s}"));
            // In both forms of :transact, next to another item and alone.
            for ops in [
                format!("[:transact [{{:db/id \"a\" :eh/s {key} :eh/tags [{text}]}} {{:eh/tags [\"x\"]}}]]"),
                format!("[:transact {{:eh/s {key} :eh/tags [{text}]}}]"),
                format!("[:transact [[:db/add [:eh/s {key}] :eh/tags {text}]]]"),
            ] {
                batch(&format!("[{ops}]")).unwrap_or_else(|e| panic!("{ops}: {e}"));
            }
            let found = batch(&format!(
                "[[:query [:find ?e :where [?e :eh/s {key}] [?e :eh/tags {text}]]]
                  [:query [:find ?e :in $ ?s :where [?e :eh/s ?s]] {{:inputs [{key}]}}]]"
            ))
            .unwrap_or_else(|e| panic!("{s:?}: {e}"));
            for i in 0..2 {
                let rows = found.0[i]["results"]["results"].as_array().map(Vec::len);
                assert_eq!(rows, Some(1), "{s:?}: {}", found.0);
            }
        }
        assert_eq!(count("[:find ?e :where [?e :eh/admin _]]"), 0);
        assert_eq!(count("[:find ?e :where [?e :eh/s _]]"), HOSTILE.len());
    }

    #[pg_test]
    fn test_batch_documented_forms() {
        setup();
        let r = batch(
            r#"[[:transact [[:db/add "z" :eh/s "list"] {:eh/s "map"}]]
                [:transact [{:eh/s "one map"}]]
                [:transact {:eh/s "flat"} [:db/add "q" :eh/s "flat list"]]
                [:transact []]
                [:query [:find ?s :where [_ :eh/s ?s]]]
                [:query :find ?s :where [_ :eh/s ?s]]
                [:query [:find ?s :where [_ :eh/s ?s]] {"limit" 2}]
                [:schema]]"#,
        )
        .unwrap()
        .0;
        let asserted: Vec<_> = (0..4).map(|i| &r[i]["result"]["datoms_asserted"]).collect();
        assert_eq!(json!(asserted), json!([2, 1, 2, 0]), "{r}");
        for (i, n) in [(4, 5), (5, 5), (6, 2)] {
            assert_eq!(
                r[i]["results"]["results"].as_array().unwrap().len(),
                n,
                "{r}"
            );
        }
    }

    /// An operation whose shape asserts nothing is an error, not a success.
    #[pg_test]
    fn test_batch_rejects_what_would_do_nothing() {
        setup();
        for bad in [
            "[:transact]",
            "[:transact \"[{:eh/s 1}]\"]",
            "[:transact [\"a\" {:eh/s \"b\"}]]",
            "[:transact [[[:db/add \"z\" :eh/s \"nested\"]]]]",
            "[:transact [{:eh/s \"a\"}] [{:eh/s \"b\"}]]",
            "[:transact [(:db/add \"z\" :eh/s \"list\")]]",
            "[:transact [[\"z\" :eh/s \"no op\"]]]",
            "[:transact nil]",
            "[:query]",
            "[:query [:find ?e :where [?e :eh/s _]] [\"input\"]]",
            "[:query [:find ?e :where [?e :eh/s _]] {} {}]",
        ] {
            assert!(batch(&format!("[{bad}]")).is_err(), "{bad}");
        }
        assert_eq!(count("[:find ?e :where [?e :eh/s _]]"), 0);
    }

    /// What the store holds, with entities named by :eh/s or their ident.
    fn contents() -> Vec<String> {
        let names = "(SELECT e, v AS name FROM mentat.current_text t \
                       JOIN mentat.idents i ON i.entid = t.a AND i.ident = ':eh/s' \
                      UNION SELECT entid, ident FROM mentat.idents)";
        Spi::connect(|client| {
            client
                .select(
                    &format!(
                        "WITH n AS {names} \
                         SELECT format('%s %s %s %s %s %s %s %s %s %s %s', \
                             coalesce(ne.name, '?'), a.ident, nv.name, v_bool, v_long, v_double, \
                             to_json(v_text), v_keyword, v_instant AT TIME ZONE 'UTC', v_uuid, v_bytes) \
                         FROM mentat.current_datoms d JOIN mentat.idents a ON a.entid = d.a \
                         LEFT JOIN n ne ON ne.e = d.e LEFT JOIN n nv ON nv.e = v_ref \
                         WHERE a.ident <> ':db/txInstant' ORDER BY 1"
                    ),
                    None,
                    &[],
                )
                .unwrap()
                .map(|row| row.get::<String>(1).unwrap().unwrap())
                .collect()
        })
    }

    /// A full export loads into an empty store and gives the same data: every
    /// value type, many-valued attributes, refs in a cycle and to idents,
    /// facts on a transaction, and the schema.
    #[pg_test]
    fn test_export_all_imports_into_an_empty_store() {
        setup();
        crate::functions::transact::mentat_transact(
            r##"[{:db/id 500 :db/ident :eh/low :db/valueType :db.type/long
                  :db/cardinality :db.cardinality/one}
                 {:db/id "e" :db/ident :eh.status/active}
                 {:db/id "datomic.tx" :eh/tags ["about the tx"]}
                 {:db/id :db/doc :eh/tags ["on a system entity"]}
                 {:db/id :db/fn :db/doc "a doc on a system entity"}
                 {:db/id "a" :eh/s "say \"hi\" C:\\new\n" :eh/admin true :eh/n -5
                  :eh/tags ["one" "two" "\\" "\"" ""] :eh/one "b" :eh/refs ["a" "b" "e" "datomic.tx"]
                  :eh/d [5.0 -0.5 1e300] :eh/k [:x :y.z/w]
                  :eh/t [#inst "2020-01-01T00:00:00.000001Z" #inst "1969-12-31T23:59:59.5Z"]
                  :eh/u #uuid "12345678-1234-5678-1234-567812345678"
                  :eh/b [#bytes 00ff #bytes ""]}
                 {:db/id "b" :eh/s "b" :eh/one "a" :eh/refs ["e" [:db/ident :eh/s]]}
                 {:db/id "c" :eh/s "c" :eh/k [:eh/s :eh/n] :eh/one :db/doc :eh/refs ["e"]}
                 {:db/id "d" :eh/s "d" :eh/refs [:db/ident :db/doc :db/ident]}
                 {:db/id :eh/s :db/doc "a \"doc\""}]"##,
        )
        .expect("data");
        let before = contents();
        let export = export_all_edn().expect("export");
        // Values come in any order, and one of these two is a lookup ref.
        for pair in ["[ :db/ident :db/doc ]", "[ :db/doc :db/ident ]"] {
            assert!(!export.contains(pair), "{export}");
        }
        // Only the transaction that has a fact of its own.
        assert_eq!(export.matches(":db/txInstant").count(), 1, "{export}");

        for table in [
            "ref", "boolean", "long", "double", "instant", "text", "keyword", "uuid", "bytes",
        ] {
            Spi::run(&format!(
                "DELETE FROM mentat.current_{table} WHERE tx >= 1000000000000"
            ))
            .unwrap();
        }
        for table in ["schema", "idents"] {
            Spi::run(&format!("DELETE FROM mentat.{table} WHERE entid >= 100")).unwrap();
        }
        crate::cache::invalidate_all_caches();
        assert_eq!(count("[:find ?e :where [?e :db/ident :eh/s]]"), 0);

        import_edn(&export).unwrap_or_else(|e| panic!("{e}: {export}"));
        assert_eq!(contents(), before, "{export}");
    }

    /// A partial export names what it leaves out by ident or entity id.
    #[pg_test]
    fn test_export_some() {
        setup();
        let r = crate::functions::transact::mentat_transact(
            r#"[{:db/id "a" :eh/s "a" :eh/one "b" :eh/refs ["a"]} {:db/id "b" :eh/s "b"}]"#,
        )
        .unwrap();
        let ids: JsonValue = serde_json::from_str(&r).unwrap();
        let (a, b) = (ids["tempids"]["a"].clone(), ids["tempids"]["b"].clone());
        assert_eq!(
            export_edn(vec![a.as_i64().unwrap(), 999_999]).unwrap(),
            format!("[\n  {{:db/id \"{a}\"\n   :eh/one {b}\n   :eh/refs [ \"{a}\" ]\n   :eh/s \"a\"}}\n]")
        );
        for query in [
            "[:find ?e :where [?e :eh/s \"a\"]]",
            "[:find [?e ...] :where [?e :eh/s \"a\"]]",
            "[:find ?e . :where [?e :eh/s \"a\"]]",
        ] {
            let export = query_export_edn(query, JsonB(json!({}))).unwrap();
            assert!(export.contains(":eh/s \"a\""), "{query}: {export}");
        }
    }

    #[pg_test]
    fn test_edn_pretty_simple_map() {
        crate::ensure_extension_loaded();
        let result = edn_pretty("{:a 1 :b 2}", None).unwrap();
        assert_eq!(result, "{:a 1 :b 2}");
    }

    #[pg_test]
    fn test_edn_pretty_vector() {
        crate::ensure_extension_loaded();
        let result = edn_pretty("[1 2 3 4 5]", None).unwrap();
        assert_eq!(result, "[1 2 3 4 5]");
    }

    #[pg_test]
    fn test_edn_pretty_narrow_width() {
        crate::ensure_extension_loaded();
        let result = edn_pretty("[1 2 3 4 5 6]", Some(10)).unwrap();
        assert!(
            result.contains('\n'),
            "narrow width should produce multi-line output"
        );
    }

    #[pg_test]
    fn test_edn_pretty_nested() {
        crate::ensure_extension_loaded();
        let result = edn_pretty("{:a [1 2 3] :b {:c 4}}", None).unwrap();
        // Should parse and format without error
        assert!(result.contains(":a"));
        assert!(result.contains(":b"));
    }

    #[pg_test]
    fn test_edn_pretty_invalid_input() {
        crate::ensure_extension_loaded();
        let result = edn_pretty("{invalid", None);
        assert!(result.is_err());
    }

    #[pg_test]
    fn test_edn_pretty_invalid_width() {
        crate::ensure_extension_loaded();
        let result = edn_pretty("{:a 1}", Some(-1));
        assert!(result.is_err());
    }

    #[pg_test]
    fn test_edn_pretty_nil() {
        crate::ensure_extension_loaded();
        let result = edn_pretty("nil", None).unwrap();
        assert_eq!(result, "nil");
    }

    #[pg_test]
    fn test_edn_pretty_set() {
        crate::ensure_extension_loaded();
        let result = edn_pretty("#{1 2 3}", None).unwrap();
        assert!(result.starts_with("#{"));
        assert!(result.ends_with('}'));
    }

    #[pg_test]
    fn test_edn_pretty_list() {
        crate::ensure_extension_loaded();
        let result = edn_pretty("(1 2 3)", None).unwrap();
        assert!(result.starts_with('('));
        assert!(result.ends_with(')'));
    }

    #[pg_test]
    fn test_edn_pretty_keyword() {
        crate::ensure_extension_loaded();
        let result = edn_pretty(":person/name", None).unwrap();
        assert_eq!(result, ":person/name");
    }
}
