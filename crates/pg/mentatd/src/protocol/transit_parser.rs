//! Decoding Transit+JSON and Transit+MessagePack to an EDN value.
//!
//! Both encodings carry the same strings: a `~` tag marks a type
//! (`~:kw`, `~$sym`, `~i123`, `~u<uuid>`, `~m<millis>`), `["~#tag", rep]` a
//! composite one, and `["^ ", k, v, ...]` a map. A writer sends a keyword,
//! symbol, tag or map key it has already sent as a short `^` code, so the
//! reader numbers those strings as they arrive ([`KeyCache`]).
//!
//! See <https://github.com/cognitect/transit-format>.

use super::parser::{read_edn, ParseError};
use base64::Engine;
use edn::Value;
use std::collections::BTreeMap;

/// Deeper requests are refused, so that a crafted one can't overflow the stack.
const MAX_NESTING_DEPTH: usize = 64;

type Res<T> = Result<T, ParseError>;

fn invalid(what: impl std::fmt::Display) -> ParseError {
    ParseError::Syntax(format!("invalid Transit: {what}"))
}

/// Decode a Transit+JSON document.
pub fn read_transit_json(input: &str) -> Res<Value> {
    let json: serde_json::Value = serde_json::from_str(input).map_err(invalid)?;
    from_json(&json, &mut KeyCache::default(), 0)
}

/// Decode a Transit+MessagePack document.
pub fn read_transit_msgpack(input: &[u8]) -> Res<Value> {
    let mut reader = Msgpack { buf: input };
    let value = reader.value(&mut KeyCache::default(), false, 0)?;
    if !reader.buf.is_empty() {
        return Err(invalid("bytes after the end of the document"));
    }
    Ok(value)
}

/// Transit's code numbering: a code is one or two base-44 digits after `^`,
/// and the numbering starts over when two digits are used up.
#[derive(Default)]
struct KeyCache {
    strings: Vec<String>,
    /// How many bytes the codes so far stood for.
    expanded: usize,
}

impl KeyCache {
    const DIGITS: usize = 44;
    /// Codes of two bytes can stand for a string of megabytes, over and over. A big
    /// transaction with long attribute names needs several times its own size.
    const MAX_EXPANDED: usize = 4 * crate::server::MAX_BODY_SIZE;

    /// The string `s` stands for: itself, or the earlier one its code names.
    fn resolve(&mut self, s: &str, is_map_key: bool) -> Res<String> {
        if s != "^ " && s.starts_with('^') {
            let index = s[1..].bytes().try_fold(0, |n, b| {
                Some(n * Self::DIGITS + usize::from(b.checked_sub(b'0')?))
            });
            let string = index
                .and_then(|i| self.strings.get(i))
                .ok_or_else(|| invalid(format!("unknown cache code {s:?}")))?;
            self.expanded += string.len();
            if self.expanded > Self::MAX_EXPANDED {
                return Err(invalid("the cache codes stand for too much text"));
            }
            return Ok(string.clone());
        }
        let tagged = ["~:", "~$", "~#"].iter().any(|t| s.starts_with(t));
        if s.len() > 3 && (is_map_key || tagged) {
            if self.strings.len() == Self::DIGITS * Self::DIGITS {
                self.strings.clear();
            }
            self.strings.push(s.to_string());
        }
        Ok(s.to_string())
    }
}

/// What the first element of an array says the array is.
enum ArrayKind {
    Map,
    Tagged(String),
    Plain(Value),
}

fn array_kind(first: String) -> Res<ArrayKind> {
    if first == "^ " {
        Ok(ArrayKind::Map)
    } else if let Some(tag) = first.strip_prefix("~#") {
        Ok(ArrayKind::Tagged(tag.to_string()))
    } else {
        decode_string(&first).map(ArrayKind::Plain)
    }
}

fn from_json(json: &serde_json::Value, cache: &mut KeyCache, depth: usize) -> Res<Value> {
    use serde_json::Value as J;
    if depth > MAX_NESTING_DEPTH {
        return Err(invalid(format!("nested deeper than {MAX_NESTING_DEPTH}")));
    }
    let depth = depth + 1;
    Ok(match json {
        J::Null => Value::Nil,
        J::Bool(b) => Value::Boolean(*b),
        J::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => Value::Integer(i),
            (None, Some(f)) if n.is_f64() => Value::Float(f.into()),
            _ => return Err(invalid(format!("{n} doesn't fit in 64 bits"))),
        },
        J::String(s) => decode_string(&cache.resolve(s, false)?)?,
        J::Array(items) => {
            let mut rest = items.iter();
            let mut out = Vec::with_capacity(items.len());
            if let Some(J::String(first)) = items.first() {
                rest.next();
                match array_kind(cache.resolve(first, false)?)? {
                    ArrayKind::Map => {
                        let mut map = BTreeMap::new();
                        while let Some(k) = rest.next() {
                            let v = rest
                                .next()
                                .ok_or_else(|| invalid("a map key without a value"))?;
                            let k = match k {
                                J::String(k) => decode_string(&cache.resolve(k, true)?)?,
                                k => from_json(k, cache, depth)?,
                            };
                            map.insert(k, from_json(v, cache, depth)?);
                        }
                        return Ok(Value::Map(map));
                    }
                    ArrayKind::Tagged(tag) => {
                        let (Some(rep), None) = (rest.next(), rest.next()) else {
                            return Err(invalid(format!("tag {tag:?} takes one value")));
                        };
                        return decode_tagged(&tag, from_json(rep, cache, depth)?);
                    }
                    ArrayKind::Plain(value) => out.push(value),
                }
            }
            for item in rest {
                out.push(from_json(item, cache, depth)?);
            }
            Value::Vector(out)
        }
        // The verbose form: plain JSON objects, and no cache codes.
        J::Object(entries) => {
            if let (1, Some((k, rep))) = (entries.len(), entries.iter().next()) {
                if let Some(tag) = k.strip_prefix("~#") {
                    return decode_tagged(tag, from_json(rep, cache, depth)?);
                }
            }
            let mut map = BTreeMap::new();
            for (k, v) in entries {
                map.insert(decode_string(k)?, from_json(v, cache, depth)?);
            }
            Value::Map(map)
        }
    })
}

/// A keyword or symbol, checked by reading it as EDN: its name goes into EDN
/// text later, and must not be able to end the token there.
fn token(text: &str) -> Res<Value> {
    match read_edn(text) {
        Ok(v @ (Value::Keyword(_) | Value::PlainSymbol(_) | Value::NamespacedSymbol(_)))
            if v.to_string() == text =>
        {
            Ok(v)
        }
        _ => Err(invalid(format!("{text:?} is not a keyword or symbol"))),
    }
}

/// Decode a string, tagged or not.
fn decode_string(s: &str) -> Res<Value> {
    let Some(tagged) = s.strip_prefix('~') else {
        return Ok(Value::Text(s.to_string()));
    };
    let mut chars = tagged.chars();
    let tag = chars.next().ok_or_else(|| invalid("an empty tag"))?;
    let rest = chars.as_str();
    let bad = || invalid(format!("bad value {s:?}"));
    Ok(match tag {
        '~' | '^' | '`' => Value::Text(tagged.to_string()),
        ':' => token(tagged)?,
        '$' => token(rest)?,
        'i' => Value::Integer(rest.parse().map_err(|_| bad())?),
        // The EDN reader limits how long the number can be.
        'n' => match read_edn(&format!("{rest}N"))? {
            v @ Value::BigInteger(_) => v,
            _ => return Err(bad()),
        },
        'd' => Value::Float(rest.parse::<f64>().map_err(|_| bad())?.into()),
        'z' => Value::Float(
            match rest {
                "NaN" => f64::NAN,
                "INF" => f64::INFINITY,
                "-INF" => f64::NEG_INFINITY,
                _ => return Err(bad()),
            }
            .into(),
        ),
        'u' => Value::Uuid(rest.parse().map_err(|_| bad())?),
        'm' => millis(rest.parse().map_err(|_| bad())?).ok_or_else(bad)?,
        't' => match read_edn(&format!("#inst \"{rest}\"")) {
            Ok(v @ Value::Instant(_)) => v,
            _ => return Err(bad()),
        },
        'b' => Value::Bytes(
            base64::engine::general_purpose::STANDARD
                .decode(rest)
                .map_err(|_| bad())?
                .into(),
        ),
        'c' | 'r' => Value::Text(rest.to_string()),
        '_' => Value::Nil,
        '?' => Value::Boolean(rest == "t"),
        _ => return Err(invalid(format!("unsupported tag in {s:?}"))),
    })
}

fn millis(ms: i64) -> Option<Value> {
    edn::DateTime::from_timestamp_millis(ms).map(Value::Instant)
}

/// Decode `["~#tag", rep]`.
fn decode_tagged(tag: &str, rep: Value) -> Res<Value> {
    let unsupported = |rep: &Value| invalid(format!("unsupported value {rep} for tag {tag:?}"));
    Ok(match (tag, rep) {
        ("'", value) => value,
        ("list", Value::Vector(items)) => Value::List(items.into_iter().collect()),
        ("set", Value::Vector(items)) => Value::Set(items.into_iter().collect()),
        ("cmap", Value::Vector(items)) if items.len().is_multiple_of(2) => {
            let mut items = items.into_iter();
            let mut map = BTreeMap::new();
            while let (Some(k), Some(v)) = (items.next(), items.next()) {
                map.insert(k, v);
            }
            Value::Map(map)
        }
        // MessagePack has integers of its own, so these arrive unquoted there.
        ("m", Value::Integer(ms)) => millis(ms).ok_or_else(|| unsupported(&Value::Integer(ms)))?,
        ("u", Value::Vector(halves)) => match halves[..] {
            #[allow(clippy::cast_sign_loss)]
            [Value::Integer(hi), Value::Integer(lo)] => {
                Value::Uuid(uuid::Uuid::from_u64_pair(hi as u64, lo as u64))
            }
            _ => return Err(unsupported(&Value::Vector(halves))),
        },
        (_, rep) => return Err(unsupported(&rep)),
    })
}

/// A cursor over MessagePack bytes.
struct Msgpack<'a> {
    buf: &'a [u8],
}

impl<'a> Msgpack<'a> {
    fn take(&mut self, n: usize) -> Res<&'a [u8]> {
        if n > self.buf.len() {
            return Err(invalid("the document ends early"));
        }
        let (taken, rest) = self.buf.split_at(n);
        self.buf = rest;
        Ok(taken)
    }

    /// The next `N` bytes, for a big-endian number.
    fn bytes<const N: usize>(&mut self) -> Res<[u8; N]> {
        let mut out = [0; N];
        out.copy_from_slice(self.take(N)?);
        Ok(out)
    }

    /// A length stored in `width` bytes.
    fn len(&mut self, width: usize) -> Res<usize> {
        Ok(self
            .take(width)?
            .iter()
            .fold(0, |n, b| (n << 8) | usize::from(*b)))
    }

    fn value(&mut self, cache: &mut KeyCache, is_map_key: bool, depth: usize) -> Res<Value> {
        if depth > MAX_NESTING_DEPTH {
            return Err(invalid(format!("nested deeper than {MAX_NESTING_DEPTH}")));
        }
        let first = self.take(1)?[0];
        if let Some(len) = self.string_len(first)? {
            return decode_string(&self.string(len, cache, is_map_key)?);
        }
        Ok(match first {
            0xc0 => Value::Nil,
            0xc2 => Value::Boolean(false),
            0xc3 => Value::Boolean(true),
            0x00..=0x7f => Value::Integer(i64::from(first)),
            0xe0..=0xff => Value::Integer(i64::from(i8::from_be_bytes([first]))),
            0xcc => Value::Integer(i64::from(u8::from_be_bytes(self.bytes()?))),
            0xcd => Value::Integer(i64::from(u16::from_be_bytes(self.bytes()?))),
            0xce => Value::Integer(i64::from(u32::from_be_bytes(self.bytes()?))),
            0xcf => Value::Integer(
                i64::try_from(u64::from_be_bytes(self.bytes()?))
                    .map_err(|_| invalid("an integer that doesn't fit in 64 bits"))?,
            ),
            0xd0 => Value::Integer(i64::from(i8::from_be_bytes(self.bytes()?))),
            0xd1 => Value::Integer(i64::from(i16::from_be_bytes(self.bytes()?))),
            0xd2 => Value::Integer(i64::from(i32::from_be_bytes(self.bytes()?))),
            0xd3 => Value::Integer(i64::from_be_bytes(self.bytes()?)),
            0xca => Value::Float(f64::from(f32::from_be_bytes(self.bytes()?)).into()),
            0xcb => Value::Float(f64::from_be_bytes(self.bytes()?).into()),
            0xc4..=0xc6 => {
                let len = self.len(1 << (first - 0xc4))?;
                Value::Bytes(self.take(len)?.to_vec().into())
            }
            0x90..=0x9f => self.array(usize::from(first & 0x0f), cache, depth)?,
            0xdc | 0xdd => {
                let len = self.len(2 << (first - 0xdc))?;
                self.array(len, cache, depth)?
            }
            0x80..=0x8f => self.map(usize::from(first & 0x0f), cache, depth)?,
            0xde | 0xdf => {
                let len = self.len(2 << (first - 0xde))?;
                self.map(len, cache, depth)?
            }
            other => {
                return Err(invalid(format!(
                    "unsupported MessagePack type 0x{other:02x}"
                )))
            }
        })
    }

    /// The length of the string that starts with byte `first`, if it is one.
    fn string_len(&mut self, first: u8) -> Res<Option<usize>> {
        Ok(match first {
            0xa0..=0xbf => Some(usize::from(first & 0x1f)),
            0xd9..=0xdb => Some(self.len(1 << (first - 0xd9))?),
            _ => None,
        })
    }

    fn string(&mut self, len: usize, cache: &mut KeyCache, is_map_key: bool) -> Res<String> {
        let s = std::str::from_utf8(self.take(len)?).map_err(invalid)?;
        cache.resolve(s, is_map_key)
    }

    fn array(&mut self, len: usize, cache: &mut KeyCache, depth: usize) -> Res<Value> {
        // Every item takes a byte or more: don't trust a bigger count.
        let mut items = Vec::with_capacity(len.min(self.buf.len()));
        let mut left = len;
        let first_is_string = matches!(self.buf.first(), Some(0xa0..=0xbf | 0xd9..=0xdb));
        if len > 0 && first_is_string {
            left -= 1;
            let first = self.take(1)?[0];
            let n = self.string_len(first)?.unwrap_or_default();
            match array_kind(self.string(n, cache, false)?)? {
                ArrayKind::Map if left.is_multiple_of(2) => {
                    return self.map(left / 2, cache, depth)
                }
                ArrayKind::Map => return Err(invalid("a map key without a value")),
                ArrayKind::Tagged(tag) if left == 1 => {
                    return decode_tagged(&tag, self.value(cache, false, depth + 1)?)
                }
                ArrayKind::Tagged(tag) => {
                    return Err(invalid(format!("tag {tag:?} takes one value")))
                }
                ArrayKind::Plain(value) => items.push(value),
            }
        }
        for _ in 0..left {
            items.push(self.value(cache, false, depth + 1)?);
        }
        Ok(Value::Vector(items))
    }

    fn map(&mut self, len: usize, cache: &mut KeyCache, depth: usize) -> Res<Value> {
        let mut map = BTreeMap::new();
        for _ in 0..len {
            let k = self.value(cache, true, depth + 1)?;
            map.insert(k, self.value(cache, false, depth + 1)?);
        }
        Ok(Value::Map(map))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json(input: &str) -> String {
        read_transit_json(input).map_or_else(|e| format!("error: {e}"), |v| v.to_string())
    }

    /// As `json`, without the printer's spacing.
    fn edn(text: &str) -> String {
        read_edn(text).unwrap().to_string()
    }

    #[test]
    fn scalars() {
        for (input, edn) in [
            ("null", "nil"),
            ("true", "true"),
            ("-7", "-7"),
            ("3.5", "3.5"),
            (r#""plain""#, r#""plain""#),
            (r#""~~tilde""#, r#""~tilde""#),
            (r#""~^caret""#, r#""^caret""#),
            (r#""~:db/name""#, ":db/name"),
            (r#""~$?e""#, "?e"),
            (r#""~$...""#, "..."),
            (r#""~i9999999999""#, "9999999999"),
            (r#""~zINF""#, "#f +Infinity"),
            (
                r#""~u550e8400-e29b-41d4-a716-446655440000""#,
                r#"#uuid "550e8400-e29b-41d4-a716-446655440000""#,
            ),
            (r#""~m-1""#, r#"#inst "1969-12-31T23:59:59.999Z""#),
            (r#""~bAP8=""#, "#bytes 00ff"),
            (r#"["~#'","~:quoted"]"#, ":quoted"),
        ] {
            assert_eq!(
                read_edn(&json(input)).unwrap(),
                read_edn(edn).unwrap(),
                "{input}"
            );
        }
    }

    #[test]
    fn collections() {
        assert_eq!(json(r#"["^ ","~:a",[1,"~$x"]]"#), edn("{:a [1 x]}"));
        assert_eq!(json(r#"{"~:a":1}"#), edn("{:a 1}"));
        assert_eq!(json(r#"["~#list",[1,2]]"#), edn("(1 2)"));
        assert_eq!(json(r#"["~#set",[1]]"#), edn("#{1}"));
        assert_eq!(json(r#"["~#cmap",[[1],2]]"#), edn("{[1] 2}"));
    }

    /// A Transit writer sends `~:args` once and then `^1`.
    #[test]
    fn repeated_keys_arrive_as_cache_codes() {
        let input =
            r#"["^ ","~:op","~:q","~:args",["^ ","~:query","[]","^1",["~:person/name","^3"]]]"#;
        assert_eq!(
            json(input),
            edn(r#"{:op :q :args {:query "[]" :args [:person/name :person/name]}}"#)
        );
        assert!(json(r#"["^5"]"#).contains("unknown cache code"));
    }

    /// Names reach pg_mentat inside EDN text, so they must be single tokens.
    #[test]
    fn a_keyword_cannot_carry_other_edn() {
        for hostile in [
            r#""~:a 1} {:b""#,
            r#""~$x] [y""#,
            r#""~:""#,
            r#""~:a/""#,
            r#""~$1""#,
        ] {
            assert!(
                json(hostile).starts_with("error"),
                "{hostile}: {}",
                json(hostile)
            );
        }
        assert_eq!(json(r#""a\" b""#), r#""a\" b""#);
    }

    #[test]
    fn numbers_out_of_range_are_errors() {
        assert!(json("18446744073709551615").starts_with("error"));
        assert!(json(r#""~i9223372036854775808""#).starts_with("error"));
        assert!(read_transit_msgpack(&[0xcf, 0xff, 0, 0, 0, 0, 0, 0, 0]).is_err());
    }

    #[test]
    fn msgpack_values() {
        let read = |b: &[u8]| read_transit_msgpack(b).unwrap().to_string();
        assert_eq!(read(&[0x2a]), "42");
        assert_eq!(read(&[0xff]), "-1");
        assert_eq!(read(&[0xd1, 0xff, 0x7f]), "-129");
        assert_eq!(read(&[0xcb, 0x40, 0x04, 0, 0, 0, 0, 0, 0]), "2.5");
        assert_eq!(read(b"\x93\xa2^ \xa4~:op\xa3~:q"), edn("{:op :q}"));
        assert_eq!(
            read(b"\x81\xa4~:op\x92\xa5~:abc\xa2^1"),
            edn("{:op [:abc :abc]}")
        );
        assert_eq!(
            read(b"\x92\xa3~#m\x01"),
            "#inst \"1970-01-01T00:00:00.001Z\""
        );
        assert!(read_transit_msgpack(&[]).is_err());
        assert!(read_transit_msgpack(&[0x01, 0x02]).is_err());
    }

    /// A few bytes can claim four billion items.
    #[test]
    fn msgpack_does_not_allocate_what_a_length_claims() {
        assert!(read_transit_msgpack(&[0xdd, 0xff, 0xff, 0xff, 0xff]).is_err());
        assert!(read_transit_msgpack(&[0xdf, 0xff, 0xff, 0xff, 0xff]).is_err());
        assert!(read_transit_msgpack(&[0xdb, 0xff, 0xff, 0xff, 0xff]).is_err());
    }

    #[test]
    fn deep_nesting_is_refused() {
        let nested = |n: usize| format!("{}1{}", "[".repeat(n), "]".repeat(n));
        assert!(read_transit_json(&nested(60)).is_ok());
        assert!(read_transit_json(&nested(70)).is_err());
        let mut deep = vec![0x91; 70];
        deep.push(1);
        assert!(read_transit_msgpack(&deep).is_err());
    }

    /// Reading a longer one takes time by the square of its length.
    #[test]
    fn a_big_integer_has_a_limit() {
        assert!(json(&format!("\"~n{}\"", "9".repeat(9_000))).ends_with('N'));
        assert!(json(&format!("\"~n{}\"", "9".repeat(11_000))).starts_with("error"));
    }

    #[test]
    fn cache_codes_cannot_multiply_a_request() {
        let long = "a".repeat(1 << 20);
        let request = |codes: usize| format!("[\"~:{long}\"{}]", ",\"^0\"".repeat(codes));
        assert!(read_transit_json(&request(10)).is_ok());
        let error = read_transit_json(&request(3000)).unwrap_err();
        assert!(error.to_string().contains("cache codes"), "{error}");
    }
}
