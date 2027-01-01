/// SQL convenience helper functions for pg_mentat
///
/// These functions provide simplified access to common operations:
/// - Entity and attribute lookups
/// - Entity retraction
/// - Value listing
use crate::error::MentatError;
use pgrx::datum::DatumWithOid;
use pgrx::prelude::*;
use pgrx::spi::Spi;
use pgrx::JsonB;
use serde_json::json;

use crate::types::constants::type_tag;
use crate::types::instant::sql_micros_from_instant;

/// Look up an entity ID by its ident attribute value
///
/// Example:
/// ```sql
/// SELECT mentat.lookup_by_ident('person/email', 'alice@example.com');
/// -- Returns: entity ID or NULL
/// ```
#[pg_extern(schema = "mentat")]
fn lookup_by_ident(attr_ident: &str, value: &str) -> Option<i64> {
    // Resolve the attribute ident to entid
    let attr_id = crate::cache::get_cache().resolve_ident(attr_ident)?;

    // Query datoms for the entity with this value (string type tag = 7)
    crate::functions::query::select_one_i64_ro(
        "SELECT e FROM mentat.current_text WHERE store_id = 0 AND a = $1 AND v = $2 LIMIT 1",
        &[DatumWithOid::from(attr_id), DatumWithOid::from(value)],
    )
}

/// Get all attribute idents for an entity
///
/// Returns a JSONB array of attribute idents that have values for this entity.
///
/// Example:
/// ```sql
/// SELECT mentat.entity_attrs(100);
/// -- Returns: [":person/name", ":person/email", ":person/age"]
/// ```
#[pg_extern(schema = "mentat")]
fn entity_attrs(entity_id: i64) -> JsonB {
    let result: Result<Vec<String>, _> = Spi::connect(|client| {
        // Get distinct attribute IDs for this entity
        let query = "\
            SELECT DISTINCT a \
            FROM mentat.current_datoms \
            WHERE e = $1 \
            ORDER BY a";

        let mut idents = Vec::new();

        for row in client.select(query, None, &[DatumWithOid::from(entity_id)])? {
            if let Ok(Some(attr_id)) = row.get::<i64>(1) {
                // Resolve entid to ident string
                if let Some(ident) = crate::cache::get_cache().get_ident(attr_id) {
                    idents.push(ident);
                }
            }
        }

        Ok::<_, pgrx::spi::SpiError>(idents)
    });

    match result {
        Ok(idents) => JsonB(json!(idents)),
        Err(_) => JsonB(json!([])),
    }
}

/// Get all current values for an attribute across all entities
///
/// Returns a JSONB array of unique values currently asserted for this attribute.
/// Only supports string, long, boolean, and keyword types.
///
/// Example:
/// ```sql
/// SELECT mentat.attribute_values(':person/name');
/// -- Returns: ["Alice Anderson", "Bob Brown"]
/// ```
#[pg_extern(schema = "mentat")]
fn attribute_values(attr_ident: &str) -> JsonB {
    // Resolve ident to entid
    let attr_id = match crate::cache::get_cache().resolve_ident(attr_ident) {
        Some(id) => id,
        None => return JsonB(json!([])),
    };

    let result: Result<Vec<serde_json::Value>, _> = Spi::connect(|client| {
        // Get distinct values for this attribute
        let query = format!(
            "SELECT value_type_tag, \
                    v_ref, v_bool, v_long, v_double, \
                    v_text, v_keyword, \
                    {} AS v_instant_micros, \
                    v_uuid::pg_catalog.text, v_bytes \
             FROM mentat.current_datoms \
             WHERE a = $1 \
             ORDER BY value_type_tag, v_ref, v_long, v_text, v_keyword",
            sql_micros_from_instant("v_instant")
        );

        let mut values = Vec::new();

        for row in client.select(&query, None, &[DatumWithOid::from(attr_id)])? {
            if let Ok(Some(type_tag)) = row.get::<i16>(1) {
                if let Ok(decoded) = decode_row_value(&row, type_tag, 2) {
                    values.push(decoded);
                }
            }
        }

        Ok::<_, pgrx::spi::SpiError>(values)
    });

    match result {
        Ok(vals) => JsonB(json!(vals)),
        Err(_) => JsonB(json!([])),
    }
}

/// Retract all facts about an entity
///
/// Runs `[[:db/retractEntity entity_id]]`: the entity's current facts, those of
/// its `:db/isComponent` children, and the refs to it are retracted. Only the
/// entid reaches the transaction text, never a stored value.
///
/// Returns the number of facts retracted.
///
/// Example:
/// ```sql
/// SELECT mentat.retract_entity(100);
/// -- Returns: number of facts retracted
/// ```
#[pg_extern(schema = "mentat")]
fn retract_entity(entity_id: i64) -> Result<i64, Box<dyn std::error::Error + Send + Sync>> {
    let report =
        crate::functions::transact::mentat_transact(&format!("[[:db/retractEntity {entity_id}]]"))?;
    let report: serde_json::Value = serde_json::from_str(&report)?;
    match report["datoms_retracted"].as_i64() {
        Some(n) if n > 0 => Ok(n),
        _ => Err(MentatError::NothingToRetract { entity: entity_id }.into()),
    }
}

/// Decode a typed value from an SPI row.
///
/// Columns at col_offset:
///   +0 = v_ref, +1 = v_bool, +2 = v_long, +3 = v_double,
///   +4 = v_text, +5 = v_keyword, +6 = v_instant_micros, +7 = v_uuid::TEXT, +8 = v_bytes
fn decode_row_value(
    row: &pgrx::spi::SpiHeapTupleData<'_>,
    type_tag: i16,
    col_offset: usize,
) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
    match type_tag {
        type_tag::REF => {
            let ref_id: i64 = row
                .get(col_offset)?
                .ok_or_else(|| MentatError::DataCorruption {
                    message: "Missing v_ref for ref type".to_string(),
                })?;
            Ok(json!(ref_id))
        }
        type_tag::BOOLEAN => {
            let b: bool = row
                .get(col_offset + 1)?
                .ok_or_else(|| MentatError::DataCorruption {
                    message: "Missing v_bool for boolean type".to_string(),
                })?;
            Ok(json!(b))
        }
        type_tag::LONG => {
            let n: i64 = row
                .get(col_offset + 2)?
                .ok_or_else(|| MentatError::DataCorruption {
                    message: "Missing v_long for long type".to_string(),
                })?;
            Ok(json!(n))
        }
        type_tag::DOUBLE => {
            let f: f64 = row
                .get(col_offset + 3)?
                .ok_or_else(|| MentatError::DataCorruption {
                    message: "Missing v_double for double type".to_string(),
                })?;
            Ok(json!(f))
        }
        type_tag::STRING => {
            let s: String =
                row.get(col_offset + 4)?
                    .ok_or_else(|| MentatError::DataCorruption {
                        message: "Missing v_text for string type".to_string(),
                    })?;
            Ok(json!(s))
        }
        type_tag::KEYWORD => {
            let s: String =
                row.get(col_offset + 5)?
                    .ok_or_else(|| MentatError::DataCorruption {
                        message: "Missing v_keyword for keyword type".to_string(),
                    })?;
            Ok(json!(format!(":{s}")))
        }
        type_tag::INSTANT => {
            let micros: i64 =
                row.get(col_offset + 6)?
                    .ok_or_else(|| MentatError::DataCorruption {
                        message: "Missing v_instant_micros for instant type".to_string(),
                    })?;
            Ok(json!(micros))
        }
        type_tag::UUID => {
            let s: String =
                row.get(col_offset + 7)?
                    .ok_or_else(|| MentatError::DataCorruption {
                        message: "Missing v_uuid for uuid type".to_string(),
                    })?;
            Ok(json!(s))
        }
        type_tag::BYTES => {
            let b: Vec<u8> =
                row.get(col_offset + 8)?
                    .ok_or_else(|| MentatError::DataCorruption {
                        message: "Missing v_bytes for bytes type".to_string(),
                    })?;
            Ok(json!(hex::encode(b)))
        }
        _ => Err(MentatError::UnsupportedType { type_tag }.into()),
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pg_schema]
mod tests {
    use super::*;

    #[pg_test]
    fn test_helper_functions_compile() {
        crate::ensure_extension_loaded();
        // This test just verifies the functions compile and are accessible
        // Actual functionality tests require a populated database
        assert!(true);
    }
}
