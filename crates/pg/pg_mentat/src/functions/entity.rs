use crate::error::MentatError;
use pgrx::datum::DatumWithOid;
use pgrx::prelude::*;
use pgrx::JsonB;
use serde_json::json;

use crate::functions::value::{Scalar, Style};
use crate::types::constants::type_tag;
use crate::types::instant::sql_micros_from_instant;

/// Fetch all datoms for a specific entity and return as JSON
///
/// Returns entity data as a JSON map:
/// ```json
/// {
///   ":person/name": "Alice",
///   ":person/age": 30,
///   ":db/id": 123
/// }
/// ```
#[pg_extern]
pub fn mentat_entity(entity_id: i64) -> Result<JsonB, Box<dyn std::error::Error + Send + Sync>> {
    entity("default", entity_id)
}

/// Fetch all datoms for a specific entity from a named store and return as JSON
///
/// Returns entity data as a JSON map from the specified store.
/// Queries type-specific tables using UNION ALL with store_id filtering.
///
/// # Example
/// ```sql
/// SELECT mentat.entity('my_store', 123);
/// ```
#[pg_extern]
pub fn entity(
    store: &str,
    entity_id: i64,
) -> Result<JsonB, Box<dyn std::error::Error + Send + Sync>> {
    entity_json(store, entity_id, Style::Pull).map(JsonB)
}

/// [`entity`], with the values printed in `style`.
pub(crate) fn entity_json(
    store: &str,
    entity_id: i64,
    style: Style,
) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
    let mut entity_map = serde_json::Map::new();

    // Always include the entity ID
    entity_map.insert(":db/id".to_string(), json!(entity_id));

    // Look up store_id from the store name
    let store_id: i64 = crate::functions::query::select_one_i64_ro(
        "SELECT store_id FROM mentat.stores WHERE store_name = $1",
        &[DatumWithOid::from(store)],
    )
    .ok_or_else(|| MentatError::StoreNotFound {
        store_name: store.to_string(),
    })?;

    let sch = crate::functions::store_management::quote_ident(
        &crate::functions::store_management::get_schema_for_store(store),
    );
    Spi::connect(|client| {
        // Bulk-load a ref-target -> :db/ident map in a single query. This is
        // what lets us render `:db/valueType 70` as `:db.type/ref` instead of
        // a raw entid, matching Datomic's `d/entity` lazy-ident behaviour.
        // One query covers every ref-typed attribute on this entity without
        // N+1 lookups.
        let mut ref_idents: std::collections::HashMap<i64, String> =
            std::collections::HashMap::new();
        let ident_query = format!(
            "SELECT s.entid, s.ident \
             FROM {sch}.schema s \
             WHERE s.entid IN ( \
                 SELECT DISTINCT d.v \
                 FROM {sch}.current_ref d \
                 WHERE d.store_id = $1 AND d.e = $2 \
             )"
        );
        for row in client.select(
            &ident_query,
            None,
            &[DatumWithOid::from(store_id), DatumWithOid::from(entity_id)],
        )? {
            let entid: i64 = row.get(1)?.unwrap_or(0);
            if let Ok(Some(ident)) = row.get::<String>(2) {
                ref_idents.insert(entid, ident);
            }
        }

        // Query all type-specific tables with UNION ALL, joined to schema for
        // ident. The current-state projection: the log keeps every value
        // ever asserted, so a replaced or retracted value would show (#374).
        let query = format!(
            r"
            SELECT s.ident, 0::SMALLINT AS type_tag, d.v::pg_catalog.text AS value
            FROM {sch}.current_ref d
            JOIN {sch}.schema s ON d.a = s.entid
            WHERE d.store_id = $1 AND d.e = $2
            UNION ALL
            SELECT s.ident, 1::SMALLINT, d.v::pg_catalog.text
            FROM {sch}.current_boolean d
            JOIN {sch}.schema s ON d.a = s.entid
            WHERE d.store_id = $1 AND d.e = $2
            UNION ALL
            SELECT s.ident, 2::SMALLINT, d.v::pg_catalog.text
            FROM {sch}.current_long d
            JOIN {sch}.schema s ON d.a = s.entid
            WHERE d.store_id = $1 AND d.e = $2
            UNION ALL
            SELECT s.ident, 3::SMALLINT, d.v::pg_catalog.text
            FROM {sch}.current_double d
            JOIN {sch}.schema s ON d.a = s.entid
            WHERE d.store_id = $1 AND d.e = $2
            UNION ALL
            SELECT s.ident, 4::SMALLINT, {micros}::pg_catalog.text
            FROM {sch}.current_instant d
            JOIN {sch}.schema s ON d.a = s.entid
            WHERE d.store_id = $1 AND d.e = $2
            UNION ALL
            SELECT s.ident, 7::SMALLINT, d.v
            FROM {sch}.current_text d
            JOIN {sch}.schema s ON d.a = s.entid
            WHERE d.store_id = $1 AND d.e = $2
            UNION ALL
            SELECT s.ident, 8::SMALLINT, d.v
            FROM {sch}.current_keyword d
            JOIN {sch}.schema s ON d.a = s.entid
            WHERE d.store_id = $1 AND d.e = $2
            UNION ALL
            SELECT s.ident, 10::SMALLINT, d.v::pg_catalog.text
            FROM {sch}.current_uuid d
            JOIN {sch}.schema s ON d.a = s.entid
            WHERE d.store_id = $1 AND d.e = $2
            UNION ALL
            SELECT s.ident, 11::SMALLINT, pg_catalog.encode(d.v, 'hex')
            FROM {sch}.current_bytes d
            JOIN {sch}.schema s ON d.a = s.entid
            WHERE d.store_id = $1 AND d.e = $2
        ",
            micros = sql_micros_from_instant("d.v")
        );

        for row in client.select(
            &query,
            None,
            &[DatumWithOid::from(store_id), DatumWithOid::from(entity_id)],
        )? {
            let ident: String = row.get(1)?.ok_or_else(|| MentatError::DataIntegrity {
                message: "Missing ident column in schema join for entity query".to_string(),
            })?;
            let v_type_tag: i16 = row.get(2)?.ok_or_else(|| MentatError::DataIntegrity {
                message: "Missing type_tag column in entity query".to_string(),
            })?;
            let value_str: String = row.get(3)?.ok_or_else(|| MentatError::DataIntegrity {
                message: "Missing value column in entity query".to_string(),
            })?;

            // Decode value from the text representation based on type_tag.
            // Refs resolve to their `:db/ident` keyword if the target has one;
            // otherwise they fall back to the raw entid (wrapped as a lookup-ref).
            let decoded_value = if v_type_tag == type_tag::REF {
                let ref_id: i64 = value_str.parse().map_err(|_| MentatError::DataCorruption {
                    message: format!("Invalid ref value: {}", value_str),
                })?;
                match ref_idents.get(&ref_id) {
                    Some(ident) => json!(ident),
                    None => json!({":db/id": ref_id}),
                }
            } else {
                decode_text_value(v_type_tag, &value_str)?.json(style)
            };

            // For cardinality-many attributes, we need to accumulate values
            if let Some(existing) = entity_map.get(&ident) {
                // Convert to array if not already
                let array = if existing.is_array() {
                    let mut arr = existing.as_array().unwrap().clone();
                    arr.push(decoded_value);
                    arr
                } else {
                    vec![existing.clone(), decoded_value]
                };
                entity_map.insert(ident, json!(array));
            } else {
                entity_map.insert(ident, decoded_value);
            }
        }

        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })?;

    Ok(serde_json::Value::Object(entity_map))
}

/// Decode a value other than a ref from its text representation and type_tag.
fn decode_text_value(
    type_tag: i16,
    value_str: &str,
) -> Result<Scalar, Box<dyn std::error::Error + Send + Sync>> {
    let value = match type_tag {
        type_tag::BOOLEAN => value_str.parse().ok().map(Scalar::Bool),
        type_tag::LONG => value_str.parse().ok().map(Scalar::Long),
        type_tag::DOUBLE => value_str.parse().ok().map(Scalar::Double),
        type_tag::INSTANT => value_str.parse().ok().map(Scalar::Instant),
        type_tag::STRING => Some(Scalar::Str(value_str.to_string())),
        type_tag::KEYWORD => Some(Scalar::Kw(value_str.to_string())),
        type_tag::UUID => value_str.parse().ok().map(Scalar::Uuid),
        // Hex-encoded by the SQL query
        type_tag::BYTES => hex::decode(value_str).ok().map(Scalar::Bytes),
        _ => return Err(MentatError::UnsupportedType { type_tag }.into()),
    };
    value.ok_or_else(|| {
        MentatError::DataCorruption {
            message: format!("Invalid value of type {type_tag}: {value_str}"),
        }
        .into()
    })
}
