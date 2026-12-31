/// EDN function suite for working with native Edn types.
///
/// Provides jsonb-style accessor and introspection functions:
/// - edn_get_key / edn_get_idx: access map keys and vector indices
/// - edn_array_elements: set-returning function for vector/list elements
/// - edn_typeof: type name introspection
/// - edn_exists: key existence check
/// - edn_map_keys: set-returning function for map keys
/// - edn_each: set-returning function for map key-value pairs
/// - edn_array_length: collection length
/// - edn_to_jsonb / jsonb_to_edn: conversion between EDN and JSONB
use crate::types::edn::Edn;
use ordered_float::OrderedFloat;
use pgrx::prelude::*;
use pgrx::JsonB;
use serde_json::Value as JsonValue;

// ---------------------------------------------------------------------------
// Accessors
// ---------------------------------------------------------------------------

/// Get a value from a map by string key (parsed as EDN keyword or value).
///
/// The key string is first tried as a keyword (with or without leading colon),
/// then as a plain string lookup.
///
/// ```sql
/// SELECT mentat.edn_get_key('{:name "Alice"}'::edn, ':name');
/// -- => "Alice"
/// ```
#[pg_extern(schema = "mentat", immutable, parallel_safe)]
fn edn_get_key(map: Edn, key: &str) -> Option<Edn> {
    match map.inner() {
        edn::Value::Map(m) => map_keys_for(key)
            .find_map(|k| m.get(&k))
            .map(|v| Edn::new(v.clone())),
        _ => None,
    }
}

/// What `key` can name in a map, in order: the keyword it spells, with or
/// without its colon, and the string.
fn map_keys_for(key: &str) -> impl Iterator<Item = edn::Value> {
    let keyword = edn::Keyword::read(&format!(":{}", key.strip_prefix(':').unwrap_or(key)));
    let text = edn::Value::Text(key.to_string());
    keyword.map(edn::Value::Keyword).into_iter().chain([text])
}

/// Get a value from a vector or list by 0-based index.
///
/// Negative indices are not supported and return NULL.
///
/// ```sql
/// SELECT mentat.edn_get_idx('[10 20 30]'::edn, 1);
/// -- => 20
/// ```
#[pg_extern(schema = "mentat", immutable, parallel_safe)]
fn edn_get_idx(value: Edn, idx: i32) -> Option<Edn> {
    if idx < 0 {
        return None;
    }
    let idx = idx as usize;
    match value.inner() {
        edn::Value::Vector(v) => v.get(idx).map(|e| Edn::new(e.clone())),
        edn::Value::List(l) => l.iter().nth(idx).map(|e| Edn::new(e.clone())),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Set-returning functions
// ---------------------------------------------------------------------------

/// Return each element of a vector or list as a separate row.
///
/// ```sql
/// SELECT * FROM mentat.edn_array_elements('[1 2 3]'::edn);
/// -- value
/// -- -----
/// -- 1
/// -- 2
/// -- 3
/// ```
#[pg_extern(schema = "mentat", immutable, parallel_safe)]
fn edn_array_elements(value: Edn) -> TableIterator<'static, (name!(value, Edn),)> {
    let elements: Vec<(Edn,)> = match value.inner() {
        edn::Value::Vector(v) => v.iter().map(|e| (Edn::new(e.clone()),)).collect(),
        edn::Value::List(l) => l.iter().map(|e| (Edn::new(e.clone()),)).collect(),
        edn::Value::Set(s) => s.iter().map(|e| (Edn::new(e.clone()),)).collect(),
        _ => Vec::new(),
    };
    TableIterator::new(elements)
}

/// Return each key of a map as a separate row.
///
/// ```sql
/// SELECT * FROM mentat.edn_map_keys('{:a 1 :b 2}'::edn);
/// -- key
/// -- ---
/// -- :a
/// -- :b
/// ```
#[pg_extern(schema = "mentat", immutable, parallel_safe)]
fn edn_map_keys(value: Edn) -> TableIterator<'static, (name!(key, Edn),)> {
    let keys: Vec<(Edn,)> = match value.inner() {
        edn::Value::Map(m) => m.keys().map(|k| (Edn::new(k.clone()),)).collect(),
        _ => Vec::new(),
    };
    TableIterator::new(keys)
}

/// Iterate over map entries, returning each key-value pair as a row.
///
/// ```sql
/// SELECT * FROM mentat.edn_each('{:a 1 :b 2}'::edn);
/// -- key | value
/// -- ----+------
/// -- :a  | 1
/// -- :b  | 2
/// ```
#[pg_extern(schema = "mentat", immutable, parallel_safe)]
fn edn_each(value: Edn) -> TableIterator<'static, (name!(key, Edn), name!(value, Edn))> {
    let pairs: Vec<(Edn, Edn)> = match value.inner() {
        edn::Value::Map(m) => m
            .iter()
            .map(|(k, v)| (Edn::new(k.clone()), Edn::new(v.clone())))
            .collect(),
        _ => Vec::new(),
    };
    TableIterator::new(pairs)
}

// ---------------------------------------------------------------------------
// Introspection
// ---------------------------------------------------------------------------

/// Return the EDN type name of a value as a string.
///
/// Possible return values: "nil", "boolean", "integer", "float",
/// "big_integer", "instant", "text", "uuid", "symbol",
/// "namespaced_symbol", "keyword", "vector", "list", "set", "map", "bytes".
///
/// ```sql
/// SELECT mentat.edn_typeof('42'::edn);
/// -- => "integer"
/// SELECT mentat.edn_typeof('[:a :b]'::edn);
/// -- => "vector"
/// ```
#[pg_extern(schema = "mentat", immutable, parallel_safe)]
fn edn_typeof(value: Edn) -> &'static str {
    match value.inner() {
        edn::Value::Nil => "nil",
        edn::Value::Boolean(_) => "boolean",
        edn::Value::Integer(_) => "integer",
        edn::Value::Float(_) => "float",
        edn::Value::BigInteger(_) => "big_integer",
        edn::Value::Instant(_) => "instant",
        edn::Value::Text(_) => "text",
        edn::Value::Uuid(_) => "uuid",
        edn::Value::PlainSymbol(_) => "symbol",
        edn::Value::NamespacedSymbol(_) => "namespaced_symbol",
        edn::Value::Keyword(_) => "keyword",
        edn::Value::Vector(_) => "vector",
        edn::Value::List(_) => "list",
        edn::Value::Set(_) => "set",
        edn::Value::Map(_) => "map",
        edn::Value::Bytes(_) => "bytes",
    }
}

/// Check whether a key exists in a map.
///
/// The key is parsed similarly to `edn_get_key`: tried as a keyword first
/// (namespaced, then plain), then as a text key.
///
/// ```sql
/// SELECT mentat.edn_exists('{:name "Alice"}'::edn, ':name');
/// -- => true
/// ```
#[pg_extern(schema = "mentat", immutable, parallel_safe)]
fn edn_exists(value: Edn, key: &str) -> bool {
    match value.inner() {
        edn::Value::Map(m) => map_keys_for(key).any(|k| m.contains_key(&k)),
        _ => false,
    }
}

/// Return the number of elements in a vector, list, set, or map.
///
/// Returns 0 for non-collection types.
///
/// ```sql
/// SELECT mentat.edn_array_length('[1 2 3]'::edn);
/// -- => 3
/// ```
#[pg_extern(schema = "mentat", immutable, parallel_safe)]
fn edn_array_length(value: Edn) -> i32 {
    match value.inner() {
        edn::Value::Vector(v) => v.len() as i32,
        edn::Value::List(l) => l.len() as i32,
        edn::Value::Set(s) => s.len() as i32,
        edn::Value::Map(m) => m.len() as i32,
        _ => 0,
    }
}

// ---------------------------------------------------------------------------
// EDN <-> JSONB conversion
// ---------------------------------------------------------------------------

/// Convert an EDN value to JSONB.
///
/// Mapping:
/// - nil        -> null
/// - boolean    -> boolean
/// - integer    -> number
/// - float      -> number
/// - text       -> string
/// - keyword    -> string (":ns/name" form)
/// - vector     -> array
/// - list       -> array
/// - set        -> array (sorted)
/// - map        -> object (keys converted to strings)
/// - uuid       -> string
/// - instant    -> string (ISO-8601)
/// - big_integer -> string (with "N" suffix)
/// - bytes      -> string (hex-encoded)
/// - symbol     -> string
///
/// ```sql
/// SELECT mentat.edn_to_jsonb('{:name "Alice" :age 30}'::edn);
/// -- => {"":name": "Alice", ":age": 30}
/// ```
#[pg_extern(schema = "mentat", immutable, parallel_safe)]
fn edn_to_jsonb(value: Edn) -> JsonB {
    JsonB(edn_value_to_json(value.inner()))
}

/// Convert a JSONB value to EDN.
///
/// Mapping:
/// - null    -> nil
/// - boolean -> boolean
/// - number  -> integer (if no fractional part) or float
/// - string  -> keyword if the whole string is one (":ns/name"), else text
/// - array   -> vector
/// - object  -> map (keys become keywords or text as strings do)
///
/// ```sql
/// SELECT mentat.jsonb_to_edn('{":name": "Alice", "age": 30}'::jsonb);
/// -- => { :name "Alice" "age" 30 }
/// ```
#[pg_extern(schema = "mentat", immutable, parallel_safe)]
fn jsonb_to_edn(value: JsonB) -> Result<Edn, Box<dyn std::error::Error + Send + Sync>> {
    // By way of its text, so that the limits of the type's input apply: a value
    // past them could be stored but not dumped and restored.
    Ok(crate::types::edn::parse_and_validate(
        &json_to_edn_value(&value.0).to_string(),
    )?)
}

// ---------------------------------------------------------------------------
// Internal conversion helpers
// ---------------------------------------------------------------------------

pub(crate) fn edn_value_to_json(value: &edn::Value) -> JsonValue {
    match value {
        edn::Value::Nil => JsonValue::Null,
        edn::Value::Boolean(b) => JsonValue::Bool(*b),
        edn::Value::Integer(n) => serde_json::json!(*n),
        edn::Value::Float(f) => {
            let f = f.into_inner();
            if f.is_finite() {
                serde_json::json!(f)
            } else {
                // NaN / Infinity cannot be represented in JSON
                JsonValue::Null
            }
        }
        edn::Value::BigInteger(n) => JsonValue::String(format!("{n}N")),
        edn::Value::Instant(dt) => {
            use chrono::SecondsFormat;
            JsonValue::String(dt.to_rfc3339_opts(SecondsFormat::AutoSi, true))
        }
        edn::Value::Text(s) => JsonValue::String(s.clone()),
        edn::Value::Uuid(u) => JsonValue::String(u.hyphenated().to_string()),
        edn::Value::PlainSymbol(s) => JsonValue::String(s.to_string()),
        edn::Value::NamespacedSymbol(s) => JsonValue::String(s.to_string()),
        edn::Value::Keyword(k) => JsonValue::String(k.to_string()),
        edn::Value::Vector(v) => JsonValue::Array(v.iter().map(edn_value_to_json).collect()),
        edn::Value::List(l) => JsonValue::Array(l.iter().map(edn_value_to_json).collect()),
        edn::Value::Set(s) => JsonValue::Array(s.iter().map(edn_value_to_json).collect()),
        edn::Value::Map(m) => {
            let mut obj = serde_json::Map::new();
            for (k, v) in m {
                let key_str = match k {
                    edn::Value::Keyword(kw) => kw.to_string(),
                    edn::Value::Text(s) => s.clone(),
                    other => format!("{other}"),
                };
                obj.insert(key_str, edn_value_to_json(v));
            }
            JsonValue::Object(obj)
        }
        edn::Value::Bytes(b) => JsonValue::String(hex::encode(b)),
    }
}

fn json_to_edn_value(value: &JsonValue) -> edn::Value {
    match value {
        JsonValue::Null => edn::Value::Nil,
        JsonValue::Bool(b) => edn::Value::Boolean(*b),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                edn::Value::Integer(i)
            } else if let Some(f) = n.as_f64() {
                edn::Value::Float(OrderedFloat(f))
            } else {
                // Fallback: render as string
                edn::Value::Text(n.to_string())
            }
        }
        JsonValue::String(s) => json_string_to_edn(s),
        JsonValue::Array(arr) => edn::Value::Vector(arr.iter().map(json_to_edn_value).collect()),
        JsonValue::Object(obj) => edn::Value::Map(
            obj.iter()
                .map(|(k, v)| (json_string_to_edn(k), json_to_edn_value(v)))
                .collect(),
        ),
    }
}

/// A keyword if all of `s` is one, else text: `":) hi"` is a string.
fn json_string_to_edn(s: &str) -> edn::Value {
    edn::Keyword::read(s).map_or_else(|| edn::Value::Text(s.to_string()), edn::Value::Keyword)
}

#[cfg(any(test, feature = "pg_test"))]
#[pg_schema]
mod tests {
    use super::*;

    #[pg_test]
    fn test_edn_functions_compile() {
        crate::ensure_extension_loaded();
        // Compilation test -- verifies all functions are accessible
        assert!(true);
    }

    /// Strings from outside stay strings, whatever they contain, unless they
    /// are exactly a keyword.
    #[pg_test]
    fn test_jsonb_to_edn_strings_are_data() {
        crate::ensure_extension_loaded();
        for (json, edn) in [
            (r#"":u/name""#, ":u/name"),
            (r#"":name""#, ":name"),
            (r#""name""#, r#""name""#),
            (r#"":) hi""#, r#"":) hi""#),
            (r#"":a ""#, r#"":a ""#),
            (r#"":""#, r#"":""#),
            (r#"":a/b/c""#, r#"":a/b/c""#),
            (r#"":a ;""#, r#"":a ;""#),
            (
                r#"[{":u/n":"e",":u/k":":en} {:u/n \"root\" :u/admin true"}]"#,
                r#"[ { :u/n "e" :u/k ":en} {:u/n \"root\" :u/admin true" } ]"#,
            ),
            (r#"{":a 1} {:b": 2, ":c": 3}"#, r#"{ ":a 1} {:b" 2 :c 3 }"#),
        ] {
            let text = Spi::get_one_with_args::<String>(
                "SELECT mentat.jsonb_to_edn($1::jsonb)::text",
                &[json.into()],
            );
            assert_eq!(text.unwrap().unwrap(), edn, "{json}");
        }
        // Neither can a key that isn't a keyword break the lookup.
        let found = |key: &str| {
            Spi::get_one_with_args::<bool>(
                r#"SELECT mentat.edn_exists('{:a/b 1 "" 2 "/x" 3}', $1)"#,
                &[key.into()],
            )
        };
        for key in ["a/b", ":a/b", "", "/x"] {
            assert_eq!(found(key).unwrap(), Some(true), "{key}");
        }
        assert_eq!(found(":a/b 1").unwrap(), Some(false));
    }

    /// What `jsonb_to_edn` returns can always be written as text and read again.
    #[pg_test(
        error = "EDN nesting depth exceeds maximum of 100 (error at 1:201: expected nesting depth at most 100)"
    )]
    fn test_jsonb_to_edn_has_the_limits_of_the_type() {
        crate::ensure_extension_loaded();
        let nested = |n: usize| format!("{}{}", "[".repeat(n), "]".repeat(n));
        let is = |sql: &str, n| Spi::get_one_with_args::<bool>(sql, &[nested(n).into()]);
        let ok = is(
            "SELECT mentat.jsonb_to_edn($1::jsonb)::text::mentat.edn IS NOT NULL",
            100,
        );
        assert_eq!(ok, Ok(Some(true)));
        let _ = is("SELECT mentat.jsonb_to_edn($1::jsonb) IS NOT NULL", 101);
    }
}
