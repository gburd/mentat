//! Transit wire format serialization for Datomic protocol compatibility.
//!
//! Transit is a data format created by Cognitect (the creators of Datomic)
//! that extends JSON/MessagePack with tagged types for keywords, symbols, UUIDs,
//! dates, and other rich types that JSON cannot natively represent.
//!
//! There is no maintained Rust Transit library on crates.io, so this module
//! implements a minimal Transit+JSON encoder following the Transit
//! specification at <https://github.com/cognitect/transit-format>.
//!
//! ## Transit+JSON encoding conventions
//!
//! - Keywords: `"~:db/name"` (string with `~:` prefix)
//! - Symbols: `"~$my-sym"` (string with `~$` prefix)
//! - Integers (> i32): `"~i12345678901234"` (tagged string)
//! - Maps with non-string keys: `["^ ", key1, val1, key2, val2, ...]`
//! - UUIDs: `"~u550e8400-e29b-41d4-a716-446655440000"`
//! - Dates: `"~m1234567890"` (milliseconds since epoch)
//!
//! ## Transit+MessagePack
//!
//! Uses the same tagging conventions but encoded in MessagePack binary format
//! for better performance and smaller payloads. This module includes a minimal
//! MessagePack encoder (no external crate required) that covers the Transit
//! value types: nil, bool, integer, string, array, and map-as-array.

use super::{Response, ResponseValue};
use base64::Engine;
use std::fmt::Write;

// ---------------------------------------------------------------------------
// Transit+JSON
// ---------------------------------------------------------------------------

/// Serialize a reply to Transit+JSON, with the request's `:request-id` if it
/// had one.
pub fn serialize_transit_json(response: &Response, request_id: Option<&str>) -> String {
    let mut output = String::from("[\"^ \"");
    for (key, value) in response.entries(request_id) {
        write!(output, ",\"~:{key}\",").ok();
        value_to_transit_json(&value, &mut output);
    }
    output.push(']');
    output
}

/// A string as Transit writes it: `~` escapes a first character that would
/// otherwise mark a tag or a cache code.
fn transit_string(s: &str) -> String {
    if s.starts_with(['~', '^', '`']) {
        format!("~{s}")
    } else {
        s.to_string()
    }
}

/// `s` as a JSON string literal.
fn json_string(s: &str) -> String {
    serde_json::Value::from(s).to_string()
}

/// Convert a `ResponseValue` to Transit+JSON and append to the output string.
fn value_to_transit_json(value: &ResponseValue, output: &mut String) {
    match value {
        ResponseValue::Nil => output.push_str("null"),
        ResponseValue::String(s) => {
            output.push_str(&json_string(&transit_string(s)));
        }
        ResponseValue::Boolean(b) => {
            output.push_str(if *b { "true" } else { "false" });
        }
        ResponseValue::Integer(i) => {
            // Transit encodes integers that exceed JSON safe integer range as tagged strings
            if *i > 2_147_483_647 || *i < -2_147_483_648 {
                write!(output, "\"~i{}\"", i).ok();
            } else {
                write!(output, "{}", i).ok();
            }
        }
        ResponseValue::Float(f) => {
            // Transit encodes floats as JSON numbers
            if f.is_finite() {
                write!(output, "{:?}", f).ok();
            } else if f.is_nan() {
                output.push_str("\"~zNaN\"");
            } else if f.is_sign_positive() {
                output.push_str("\"~zINF\"");
            } else {
                output.push_str("\"~z-INF\"");
            }
        }
        ResponseValue::Keyword(k) => {
            // Keywords use the ~: prefix in Transit
            output.push_str(&json_string(&format!("~:{k}")));
        }
        ResponseValue::Instant(micros) => {
            // Transit instant: "~m<millis>" (milliseconds since epoch)
            let millis = micros.div_euclid(1000);
            write!(output, "\"~m{}\"", millis).ok();
        }
        ResponseValue::Uuid(u) => {
            // Transit UUID: "~u<uuid-string>"
            write!(output, "\"~u{}\"", u).ok();
        }
        ResponseValue::Bytes(b) => {
            write!(output, "\"~b{}\"", to_base64(b)).ok();
        }
        ResponseValue::List(items) => {
            // Lists are tagged arrays: ["~#list", [items...]]
            output.push_str("[\"~#list\",[");
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    output.push(',');
                }
                value_to_transit_json(item, output);
            }
            output.push_str("]]");
        }
        ResponseValue::Vector(items) => {
            // Vectors are plain JSON arrays in Transit
            output.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    output.push(',');
                }
                value_to_transit_json(item, output);
            }
            output.push(']');
        }
        ResponseValue::Map(entries) => {
            // Maps use the cmap form: ["^ ", key1, val1, ...]
            output.push_str("[\"^ \"");
            for (k, v) in entries {
                output.push(',');
                value_to_transit_json(k, output);
                output.push(',');
                value_to_transit_json(v, output);
            }
            output.push(']');
        }
        ResponseValue::DbSnapshot { db_id, basis_t } => {
            // DbSnapshot as a tagged value: ["~#db", ["db_id", basis_t]]
            write!(output, "[\"~#db\",[{},{}]]", json_string(db_id), basis_t).ok();
        }
    }
}

fn to_base64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

// ---------------------------------------------------------------------------
// Transit+MessagePack (minimal encoder, no external crate)
// ---------------------------------------------------------------------------

/// Serialize a reply to Transit+MessagePack, with the request's `:request-id`
/// if it had one.
pub fn serialize_transit_msgpack(response: &Response, request_id: Option<&str>) -> Vec<u8> {
    let entries = response.entries(request_id);
    let mut buf = Vec::with_capacity(256);
    msgpack_write_array_len(&mut buf, 1 + entries.len() * 2);
    msgpack_write_str(&mut buf, "^ ");
    for (key, value) in entries {
        msgpack_write_str(&mut buf, &format!("~:{key}"));
        value_to_msgpack(&value, &mut buf);
    }
    buf
}

/// Encode a `ResponseValue` as Transit-tagged MessagePack.
fn value_to_msgpack(value: &ResponseValue, buf: &mut Vec<u8>) {
    match value {
        ResponseValue::Nil => buf.push(0xc0),
        ResponseValue::Boolean(b) => buf.push(if *b { 0xc3 } else { 0xc2 }),
        ResponseValue::String(s) => {
            msgpack_write_str(buf, &transit_string(s));
        }
        ResponseValue::Integer(i) => {
            // Transit: large ints are tagged strings; msgpack can handle
            // 64-bit ints natively, so we encode them directly.
            msgpack_write_i64(buf, *i);
        }
        ResponseValue::Float(f) => {
            // Encode as msgpack float64
            msgpack_write_f64(buf, *f);
        }
        ResponseValue::Keyword(k) => {
            let tagged = format!("~:{k}");
            msgpack_write_str(buf, &tagged);
        }
        ResponseValue::Instant(micros) => {
            // Transit instant: "~m<millis>" as a tagged string
            let millis = micros.div_euclid(1000);
            let tagged = format!("~m{millis}");
            msgpack_write_str(buf, &tagged);
        }
        ResponseValue::Uuid(u) => {
            // Transit UUID: "~u<uuid-string>"
            let tagged = format!("~u{u}");
            msgpack_write_str(buf, &tagged);
        }
        ResponseValue::Bytes(b) => {
            msgpack_write_str(buf, &format!("~b{}", to_base64(b)));
        }
        ResponseValue::List(items) => {
            // ["~#list", [items...]]
            msgpack_write_array_len(buf, 2);
            msgpack_write_str(buf, "~#list");
            msgpack_write_array_len(buf, items.len());
            for item in items {
                value_to_msgpack(item, buf);
            }
        }
        ResponseValue::Vector(items) => {
            msgpack_write_array_len(buf, items.len());
            for item in items {
                value_to_msgpack(item, buf);
            }
        }
        ResponseValue::Map(entries) => {
            // Encode as array: ["^ ", k1, v1, k2, v2, ...]
            let len = 1 + entries.len() * 2;
            msgpack_write_array_len(buf, len);
            msgpack_write_str(buf, "^ ");
            for (k, v) in entries {
                value_to_msgpack(k, buf);
                value_to_msgpack(v, buf);
            }
        }
        ResponseValue::DbSnapshot { db_id, basis_t } => {
            // Encode as ["~#db", ["db_id", basis_t]]
            msgpack_write_array_len(buf, 2);
            msgpack_write_str(buf, "~#db");
            msgpack_write_array_len(buf, 2);
            msgpack_write_str(buf, db_id);
            msgpack_write_i64(buf, *basis_t);
        }
    }
}

// ---------------------------------------------------------------------------
// Minimal MessagePack encoder
//
// Implements just enough of the msgpack spec for our Transit values:
// nil, bool, fixint, int8/16/32/64, str8/16/32, fixarray/array16/array32.
// See https://github.com/msgpack/msgpack/blob/master/spec.md
// ---------------------------------------------------------------------------

fn msgpack_write_array_len(buf: &mut Vec<u8>, len: usize) {
    if len <= 15 {
        #[allow(clippy::cast_possible_truncation)]
        buf.push(0x90 | (len as u8));
    } else if len <= 0xFFFF {
        buf.push(0xdc);
        #[allow(clippy::cast_possible_truncation)]
        buf.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        buf.push(0xdd);
        #[allow(clippy::cast_possible_truncation)]
        buf.extend_from_slice(&(len as u32).to_be_bytes());
    }
}

fn msgpack_write_str(buf: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    let len = bytes.len();
    if len <= 31 {
        #[allow(clippy::cast_possible_truncation)]
        buf.push(0xa0 | (len as u8));
    } else if len <= 0xFF {
        buf.push(0xd9);
        #[allow(clippy::cast_possible_truncation)]
        buf.push(len as u8);
    } else if len <= 0xFFFF {
        buf.push(0xda);
        #[allow(clippy::cast_possible_truncation)]
        buf.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        buf.push(0xdb);
        #[allow(clippy::cast_possible_truncation)]
        buf.extend_from_slice(&(len as u32).to_be_bytes());
    }
    buf.extend_from_slice(bytes);
}

fn msgpack_write_i64(buf: &mut Vec<u8>, val: i64) {
    if val >= 0 {
        #[allow(clippy::cast_sign_loss)]
        msgpack_write_u64(buf, val as u64);
    } else if val >= -32 {
        // negative fixint: 111XXXXX
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        buf.push(val as u8);
    } else if val >= i64::from(i8::MIN) {
        buf.push(0xd0);
        #[allow(clippy::cast_possible_truncation)]
        buf.push(val as u8);
    } else if val >= i64::from(i16::MIN) {
        buf.push(0xd1);
        #[allow(clippy::cast_possible_truncation)]
        buf.extend_from_slice(&(val as i16).to_be_bytes());
    } else if val >= i64::from(i32::MIN) {
        buf.push(0xd2);
        #[allow(clippy::cast_possible_truncation)]
        buf.extend_from_slice(&(val as i32).to_be_bytes());
    } else {
        buf.push(0xd3);
        buf.extend_from_slice(&val.to_be_bytes());
    }
}

fn msgpack_write_f64(buf: &mut Vec<u8>, val: f64) {
    buf.push(0xcb); // float 64 format
    buf.extend_from_slice(&val.to_be_bytes());
}

fn msgpack_write_u64(buf: &mut Vec<u8>, val: u64) {
    if val <= 127 {
        #[allow(clippy::cast_possible_truncation)]
        buf.push(val as u8);
    } else if val <= u64::from(u8::MAX) {
        buf.push(0xcc);
        #[allow(clippy::cast_possible_truncation)]
        buf.push(val as u8);
    } else if val <= u64::from(u16::MAX) {
        buf.push(0xcd);
        #[allow(clippy::cast_possible_truncation)]
        buf.extend_from_slice(&(val as u16).to_be_bytes());
    } else if val <= u64::from(u32::MAX) {
        buf.push(0xce);
        #[allow(clippy::cast_possible_truncation)]
        buf.extend_from_slice(&(val as u32).to_be_bytes());
    } else {
        buf.push(0xcf);
        buf.extend_from_slice(&val.to_be_bytes());
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::Anomaly;
    use crate::protocol::AnomalyCategory;

    // -- Transit+JSON tests ------------------------------------------------

    #[test]
    fn test_transit_json_string() {
        let response = Response::Success {
            result: ResponseValue::String("hello".to_string()),
        };
        let output = serialize_transit_json(&response, None);
        assert_eq!(output, r#"["^ ","~:result","hello"]"#);
    }

    #[test]
    fn test_transit_json_nil() {
        let response = Response::Success {
            result: ResponseValue::Nil,
        };
        let output = serialize_transit_json(&response, None);
        assert_eq!(output, r#"["^ ","~:result",null]"#);
    }

    #[test]
    fn test_transit_json_boolean() {
        let response = Response::Success {
            result: ResponseValue::Boolean(true),
        };
        let output = serialize_transit_json(&response, None);
        assert_eq!(output, r#"["^ ","~:result",true]"#);
    }

    #[test]
    fn test_transit_json_small_integer() {
        let response = Response::Success {
            result: ResponseValue::Integer(42),
        };
        let output = serialize_transit_json(&response, None);
        assert_eq!(output, r#"["^ ","~:result",42]"#);
    }

    #[test]
    fn test_transit_json_large_integer() {
        let response = Response::Success {
            result: ResponseValue::Integer(9_999_999_999),
        };
        let output = serialize_transit_json(&response, None);
        assert_eq!(output, r#"["^ ","~:result","~i9999999999"]"#);
    }

    #[test]
    fn test_transit_json_keyword() {
        let response = Response::Success {
            result: ResponseValue::Keyword("db/name".to_string()),
        };
        let output = serialize_transit_json(&response, None);
        assert_eq!(output, r#"["^ ","~:result","~:db/name"]"#);
    }

    #[test]
    fn test_transit_json_vector() {
        let response = Response::Success {
            result: ResponseValue::Vector(vec![
                ResponseValue::Integer(1),
                ResponseValue::String("two".to_string()),
            ]),
        };
        let output = serialize_transit_json(&response, None);
        assert_eq!(output, r#"["^ ","~:result",[1,"two"]]"#);
    }

    #[test]
    fn test_transit_json_list() {
        let response = Response::Success {
            result: ResponseValue::List(vec![ResponseValue::Integer(1), ResponseValue::Integer(2)]),
        };
        let output = serialize_transit_json(&response, None);
        assert_eq!(output, r#"["^ ","~:result",["~#list",[1,2]]]"#);
    }

    #[test]
    fn test_transit_json_map() {
        let response = Response::Success {
            result: ResponseValue::Map(vec![(
                ResponseValue::Keyword("connection-id".to_string()),
                ResponseValue::String("abc-123".to_string()),
            )]),
        };
        let output = serialize_transit_json(&response, None);
        assert_eq!(
            output,
            r#"["^ ","~:result",["^ ","~:connection-id","abc-123"]]"#
        );
    }

    #[test]
    fn test_transit_json_nested_vectors() {
        let response = Response::Success {
            result: ResponseValue::Vector(vec![
                ResponseValue::Vector(vec![
                    ResponseValue::Integer(10001),
                    ResponseValue::String("Alice".to_string()),
                ]),
                ResponseValue::Vector(vec![
                    ResponseValue::Integer(10002),
                    ResponseValue::String("Bob".to_string()),
                ]),
            ]),
        };
        let output = serialize_transit_json(&response, None);
        assert_eq!(
            output,
            r#"["^ ","~:result",[[10001,"Alice"],[10002,"Bob"]]]"#
        );
    }

    #[test]
    fn test_transit_json_error() {
        let response = Response::Error {
            anomaly: Anomaly {
                category: AnomalyCategory::NotFound,
                message: "Database not found".to_string(),
                db_error: Some("db.error/not-found".to_string()),
            },
        };
        let output = serialize_transit_json(&response, None);
        assert!(output.contains("~:cognitect.anomalies/not-found"));
        assert!(output.contains("Database not found"));
        assert!(output.contains("~:db.error/not-found"));
    }

    #[test]
    fn test_transit_json_string_escape_tilde() {
        let response = Response::Success {
            result: ResponseValue::String("~special".to_string()),
        };
        let output = serialize_transit_json(&response, None);
        assert_eq!(output, r#"["^ ","~:result","~~special"]"#);
    }

    // -- Transit+MessagePack tests -----------------------------------------

    #[test]
    fn test_transit_msgpack_nonempty() {
        let response = Response::Success {
            result: ResponseValue::Integer(42),
        };
        let bytes = serialize_transit_msgpack(&response, None);
        assert!(!bytes.is_empty());
        // First byte should be fixarray(3) = 0x93
        assert_eq!(bytes[0], 0x93);
    }

    #[test]
    fn test_transit_msgpack_nil() {
        let response = Response::Success {
            result: ResponseValue::Nil,
        };
        let bytes = serialize_transit_msgpack(&response, None);
        // fixarray(3), fixstr "^ ", fixstr "~:result", nil
        assert!(bytes.contains(&0xc0));
    }

    #[test]
    fn test_transit_msgpack_boolean() {
        let response_t = Response::Success {
            result: ResponseValue::Boolean(true),
        };
        let bytes_t = serialize_transit_msgpack(&response_t, None);
        assert!(bytes_t.contains(&0xc3)); // true

        let response_f = Response::Success {
            result: ResponseValue::Boolean(false),
        };
        let bytes_f = serialize_transit_msgpack(&response_f, None);
        assert!(bytes_f.contains(&0xc2)); // false
    }

    #[test]
    fn test_transit_msgpack_string_content() {
        let response = Response::Success {
            result: ResponseValue::String("hello".to_string()),
        };
        let bytes = serialize_transit_msgpack(&response, None);
        // "hello" should appear in the binary output
        let hello_bytes = b"hello";
        assert!(bytes.windows(hello_bytes.len()).any(|w| w == hello_bytes));
    }

    #[test]
    fn test_transit_msgpack_keyword_tagged() {
        let response = Response::Success {
            result: ResponseValue::Keyword("db/name".to_string()),
        };
        let bytes = serialize_transit_msgpack(&response, None);
        // "~:db/name" should appear in binary
        let kw_bytes = b"~:db/name";
        assert!(bytes.windows(kw_bytes.len()).any(|w| w == kw_bytes));
    }

    #[test]
    fn test_transit_msgpack_vector() {
        let response = Response::Success {
            result: ResponseValue::Vector(vec![
                ResponseValue::Integer(1),
                ResponseValue::Integer(2),
                ResponseValue::Integer(3),
            ]),
        };
        let bytes = serialize_transit_msgpack(&response, None);
        // The inner vector [1, 2, 3] should be fixarray(3) = 0x93
        // It appears somewhere in the byte stream
        assert!(bytes.contains(&0x93));
    }

    #[test]
    fn test_transit_msgpack_large_integer() {
        let response = Response::Success {
            result: ResponseValue::Integer(1_000_000),
        };
        let bytes = serialize_transit_msgpack(&response, None);
        assert!(!bytes.is_empty());
        // 1_000_000 = 0x000F_4240, encoded as uint32 (0xce prefix)
        assert!(bytes.contains(&0xce));
    }

    #[test]
    fn test_transit_msgpack_negative_integer() {
        let response = Response::Success {
            result: ResponseValue::Integer(-100),
        };
        let bytes = serialize_transit_msgpack(&response, None);
        // -100 fits in int8 (0xd0 prefix)
        assert!(bytes.contains(&0xd0));
    }

    #[test]
    fn test_transit_msgpack_error() {
        let response = Response::Error {
            anomaly: Anomaly {
                category: AnomalyCategory::Fault,
                message: "test error".to_string(),
                db_error: None,
            },
        };
        let bytes = serialize_transit_msgpack(&response, None);
        assert!(!bytes.is_empty());
        // Should contain the category string
        let cat = b"cognitect.anomalies/fault";
        assert!(bytes.windows(cat.len()).any(|w| w == cat));
    }

    // -- Minimal msgpack encoder unit tests --------------------------------

    #[test]
    fn test_msgpack_fixint() {
        let mut buf = Vec::new();
        msgpack_write_i64(&mut buf, 0);
        assert_eq!(buf, vec![0x00]);

        buf.clear();
        msgpack_write_i64(&mut buf, 127);
        assert_eq!(buf, vec![0x7f]);

        buf.clear();
        msgpack_write_i64(&mut buf, -1);
        assert_eq!(buf, vec![0xff]); // negative fixint

        buf.clear();
        msgpack_write_i64(&mut buf, -32);
        assert_eq!(buf, vec![0xe0]); // negative fixint min
    }

    #[test]
    fn test_msgpack_int8() {
        let mut buf = Vec::new();
        msgpack_write_i64(&mut buf, -33);
        assert_eq!(buf, vec![0xd0, 0xdf]); // int8 format
    }

    #[test]
    fn test_msgpack_uint8() {
        let mut buf = Vec::new();
        msgpack_write_i64(&mut buf, 200);
        assert_eq!(buf, vec![0xcc, 200]); // uint8
    }

    #[test]
    fn test_msgpack_fixstr() {
        let mut buf = Vec::new();
        msgpack_write_str(&mut buf, "abc");
        assert_eq!(buf, vec![0xa3, b'a', b'b', b'c']);
    }

    #[test]
    fn test_msgpack_fixarray() {
        let mut buf = Vec::new();
        msgpack_write_array_len(&mut buf, 3);
        assert_eq!(buf, vec![0x93]);
    }

    // -- Content-type negotiation tests ------------------------------------
}
