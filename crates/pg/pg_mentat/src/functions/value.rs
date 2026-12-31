//! The value types of the store, a decoded value, and an input value.
//!
//! A query result keeps its type from the SQL column it is read from to the
//! JSON it is printed as ([`Scalar`]); an input value takes the type of the
//! place it is used in ([`Lit::as_type`]).

use crate::error::MentatError;
use crate::types::constants::type_tag;
use serde_json::{json, Value as Json};

pub(crate) type Error = Box<dyn std::error::Error + Send + Sync>;

/// A `:db/valueType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Ty {
    Ref,
    Bool,
    Long,
    Double,
    Instant,
    Str,
    Kw,
    Uuid,
    Bytes,
}

impl Ty {
    pub(crate) const ALL: [Ty; 9] = [
        Ty::Ref,
        Ty::Bool,
        Ty::Long,
        Ty::Double,
        Ty::Instant,
        Ty::Str,
        Ty::Kw,
        Ty::Uuid,
        Ty::Bytes,
    ];

    /// The type named by a schema row's `value_type` or a `:db.type/<name>`.
    pub(crate) fn from_name(name: &str) -> Option<Ty> {
        Ty::ALL.into_iter().find(|t| t.name() == name)
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Ty::Ref => "ref",
            Ty::Bool => "boolean",
            Ty::Long => "long",
            Ty::Double => "double",
            Ty::Instant => "instant",
            Ty::Str => "string",
            Ty::Kw => "keyword",
            Ty::Uuid => "uuid",
            Ty::Bytes => "bytes",
        }
    }

    pub(crate) fn sql(self) -> &'static str {
        match self {
            Ty::Ref | Ty::Long => "BIGINT",
            Ty::Bool => "BOOLEAN",
            Ty::Double => "DOUBLE PRECISION",
            Ty::Instant => "pg_catalog.timestamptz",
            Ty::Str | Ty::Kw => "pg_catalog.text",
            Ty::Uuid => "pg_catalog.uuid",
            Ty::Bytes => "pg_catalog.bytea",
        }
    }

    /// The column that holds a value of this type where a row can hold a
    /// value of any type.
    pub(crate) fn col(self) -> &'static str {
        match self {
            Ty::Ref => "v_ref",
            Ty::Bool => "v_bool",
            Ty::Long => "v_long",
            Ty::Double => "v_double",
            Ty::Instant => "v_instant",
            Ty::Str => "v_text",
            Ty::Kw => "v_keyword",
            Ty::Uuid => "v_uuid",
            Ty::Bytes => "v_bytes",
        }
    }

    pub(crate) fn tag(self) -> i16 {
        match self {
            Ty::Ref => type_tag::REF,
            Ty::Bool => type_tag::BOOLEAN,
            Ty::Long => type_tag::LONG,
            Ty::Double => type_tag::DOUBLE,
            Ty::Instant => type_tag::INSTANT,
            Ty::Str => type_tag::STRING,
            Ty::Kw => type_tag::KEYWORD,
            Ty::Uuid => type_tag::UUID,
            Ty::Bytes => type_tag::BYTES,
        }
    }

    /// The default store's log table, by which auto-index evidence is kept.
    pub(crate) fn log_table(self) -> &'static str {
        match self {
            Ty::Ref => "mentat.datoms_ref_new",
            Ty::Bool => "mentat.datoms_boolean_new",
            Ty::Long => "mentat.datoms_long_new",
            Ty::Double => "mentat.datoms_double_new",
            Ty::Instant => "mentat.datoms_instant_new",
            Ty::Str => "mentat.datoms_text_new",
            Ty::Kw => "mentat.datoms_keyword_new",
            Ty::Uuid => "mentat.datoms_uuid_new",
            Ty::Bytes => "mentat.datoms_bytes_new",
        }
    }

    /// The `<ty>` of the `datoms_<ty>_new` and `current_<ty>` tables.
    pub(crate) fn table(self) -> &'static str {
        match self {
            Ty::Str => "text",
            _ => self.name(),
        }
    }

    /// The letter that starts the text form of a value whose type is known
    /// only at run time ([`Scalar::decode`]).
    pub(crate) fn letter(self) -> char {
        match self {
            Ty::Ref => 'r',
            Ty::Bool => 'b',
            Ty::Long => 'l',
            Ty::Double => 'd',
            Ty::Instant => 'i',
            Ty::Str => 's',
            Ty::Kw => 'k',
            Ty::Uuid => 'u',
            Ty::Bytes => 'x',
        }
    }

    pub(crate) fn is_number(self) -> bool {
        matches!(self, Ty::Long | Ty::Double | Ty::Ref)
    }
}

/// How values print as JSON.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Style {
    /// edn_q: an instant is ISO 8601 text.
    Query,
    /// edn_pull: an instant is its microseconds since 1970.
    Pull,
    /// The `"tagged": true` option: every value that plain JSON can't tell
    /// from another type is `{"_t": <type>, "v": <value>}`.
    Tagged,
}

/// A value of the store.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Scalar {
    Ref(i64),
    Bool(bool),
    Long(i64),
    Double(f64),
    /// Microseconds since 1970.
    Instant(i64),
    Str(String),
    /// Without the leading ':'.
    Kw(String),
    Uuid(uuid::Uuid),
    Bytes(Vec<u8>),
}

impl Scalar {
    pub(crate) fn ty(&self) -> Ty {
        match self {
            Scalar::Ref(_) => Ty::Ref,
            Scalar::Bool(_) => Ty::Bool,
            Scalar::Long(_) => Ty::Long,
            Scalar::Double(_) => Ty::Double,
            Scalar::Instant(_) => Ty::Instant,
            Scalar::Str(_) => Ty::Str,
            Scalar::Kw(_) => Ty::Kw,
            Scalar::Uuid(_) => Ty::Uuid,
            Scalar::Bytes(_) => Ty::Bytes,
        }
    }

    pub(crate) fn json(&self, style: Style) -> Json {
        let tagged = style == Style::Tagged;
        let tag = |t: &str, v: Json| json!({"_t": t, "v": v});
        match self {
            Scalar::Ref(n) | Scalar::Long(n) => json!(n),
            Scalar::Bool(b) => json!(b),
            // JSON has no NaN or infinity.
            Scalar::Double(f) if !f.is_finite() => tag("double", json!(self.text())),
            Scalar::Double(f) if tagged => tag("double", json!(f)),
            Scalar::Double(f) => json!(f),
            Scalar::Instant(us) if tagged => tag("inst", json!(us)),
            Scalar::Instant(us) if style == Style::Pull => json!(us),
            Scalar::Uuid(_) if tagged => tag("uuid", json!(self.text())),
            Scalar::Bytes(_) if tagged => tag("bytes", json!(self.text())),
            Scalar::Str(s) if tagged && s.starts_with(':') => tag("string", json!(s)),
            _ => json!(self.text()),
        }
    }

    /// The value as text: an SQL view's column.
    pub(crate) fn text(&self) -> String {
        match self {
            Scalar::Ref(n) | Scalar::Long(n) => n.to_string(),
            Scalar::Bool(b) => b.to_string(),
            Scalar::Double(f) if f.is_nan() => "NaN".to_string(),
            Scalar::Double(f) if f.is_infinite() => {
                if *f > 0.0 { "Infinity" } else { "-Infinity" }.to_string()
            }
            Scalar::Double(f) => json!(f).to_string(),
            Scalar::Instant(us) => iso_instant(*us),
            Scalar::Str(s) => s.clone(),
            Scalar::Kw(k) => format!(":{k}"),
            Scalar::Uuid(u) => u.to_string(),
            Scalar::Bytes(b) => hex::encode(b),
        }
    }

    /// Read the text form of a value whose type is known only at run time: its
    /// type's letter, then the value, as [`Term::encoded`] writes it in SQL.
    /// 'n' is a sum of longs, which is a long unless it is too large for one.
    ///
    /// [`Term::encoded`]: crate::functions::term::Term::encoded
    pub(crate) fn decode(s: &str) -> Result<Scalar, Error> {
        let mut chars = s.chars();
        let letter = chars.next();
        let body = chars.as_str();
        let bad = || -> Error {
            MentatError::DataCorruption {
                message: format!("Unreadable query result value: {s}"),
            }
            .into()
        };
        let int = || body.parse::<i64>().map_err(|_| bad());
        let float = || body.parse::<f64>().map_err(|_| bad());
        Ok(match letter {
            Some('r') => Scalar::Ref(int()?),
            Some('b') => Scalar::Bool(body == "true"),
            Some('l') => Scalar::Long(int()?),
            Some('n') => int()
                .map(Scalar::Long)
                .or_else(|_| float().map(Scalar::Double))?,
            Some('d') => Scalar::Double(f64::from_bits(int()?.cast_unsigned())),
            Some('i') => Scalar::Instant(int()?),
            Some('s') => Scalar::Str(body.to_string()),
            Some('k') => Scalar::Kw(body.to_string()),
            Some('u') => Scalar::Uuid(body.parse().map_err(|_| bad())?),
            Some('x') => Scalar::Bytes(hex::decode(body).map_err(|_| bad())?),
            _ => return Err(bad()),
        })
    }
}

/// `YYYY-MM-DDTHH:MM:SS.ffffffZ`.
fn iso_instant(us: i64) -> String {
    match chrono::DateTime::from_timestamp_micros(us) {
        Some(t) => t.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string(),
        None => us.to_string(),
    }
}

/// The microseconds since 1970 of an ISO 8601 instant or date.
fn parse_instant(s: &str) -> Option<i64> {
    if let Ok(t) = chrono::DateTime::parse_from_rfc3339(s) {
        return Some(t.timestamp_micros());
    }
    let day = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok()?;
    Some(day.and_hms_opt(0, 0, 0)?.and_utc().timestamp_micros())
}

/// A value the query or its inputs spell out.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Lit {
    /// An EDN constant, or a tagged JSON input: a value of this type only.
    Exact(Scalar),
    /// A plain JSON input. JSON has fewer types than EDN, so it takes the
    /// type of the place it is used in.
    Plain(Json),
}

impl Lit {
    /// A value under `"inputs"`: plain JSON, or `{"_t": <type>, "v": ..}`.
    pub(crate) fn from_json(v: &Json) -> Result<Lit, Error> {
        let Json::Object(o) = v else {
            return Ok(Lit::Plain(v.clone()));
        };
        let bad = || -> Error {
            MentatError::InvalidQuery {
                message: format!("{v} is not an input value"),
                suggestion: Some(
                    "Pass a plain JSON value, or {\"_t\": type, \"v\": value} with the type \
                     \"inst\" (microseconds), \"uuid\", \"double\" (a number, \"NaN\", \
                     \"Infinity\" or \"-Infinity\"), \"keyword\", \"string\" or \"bytes\" (hex)."
                        .to_string(),
                ),
            }
            .into()
        };
        let (Some(tag), Some(x), 2) = (o.get("_t").and_then(Json::as_str), o.get("v"), o.len())
        else {
            return Err(bad());
        };
        let text = x.as_str();
        let value = match (tag, text) {
            ("inst", _) => x.as_i64().map(Scalar::Instant),
            ("uuid", Some(s)) => s.parse().ok().map(Scalar::Uuid),
            ("double", Some("NaN")) => Some(Scalar::Double(f64::NAN)),
            ("double", Some("Infinity")) => Some(Scalar::Double(f64::INFINITY)),
            ("double", Some("-Infinity")) => Some(Scalar::Double(f64::NEG_INFINITY)),
            ("double", None) => x.as_f64().map(Scalar::Double),
            ("keyword", Some(s)) => s.strip_prefix(':').map(|k| Scalar::Kw(k.to_string())),
            ("string", Some(s)) => Some(Scalar::Str(s.to_string())),
            ("bytes", Some(s)) => hex::decode(s).ok().map(Scalar::Bytes),
            _ => None,
        };
        value.map(Lit::Exact).ok_or_else(bad)
    }

    /// The value as one of type `ty`, or None when it has no such value (it
    /// then equals nothing of that type). A ref needs the store to resolve an
    /// ident or a lookup ref, so the compiler converts to that one itself.
    pub(crate) fn as_type(&self, ty: Ty) -> Option<Scalar> {
        let plain = match self {
            Lit::Exact(s) => return (s.ty() == ty).then(|| s.clone()),
            Lit::Plain(v) => v,
        };
        match (ty, plain) {
            (Ty::Bool, Json::Bool(b)) => Some(Scalar::Bool(*b)),
            (Ty::Long, Json::Number(n)) => n.as_i64().map(Scalar::Long),
            (Ty::Double, Json::Number(n)) => n.as_f64().map(Scalar::Double),
            (Ty::Instant, Json::Number(n)) => n.as_i64().map(Scalar::Instant),
            (_, Json::String(s)) => match (ty, s.strip_prefix(':')) {
                (Ty::Kw, Some(k)) => Some(Scalar::Kw(k.to_string())),
                (Ty::Str, None) => Some(Scalar::Str(s.clone())),
                (Ty::Instant, None) => parse_instant(s).map(Scalar::Instant),
                (Ty::Uuid, None) => s.parse().ok().map(Scalar::Uuid),
                (Ty::Bytes, None) => hex::decode(s).ok().map(Scalar::Bytes),
                _ => None,
            },
            _ => None,
        }
    }

    /// The type the value has where its place has none. None for null.
    pub(crate) fn natural_type(&self) -> Option<Ty> {
        match self {
            Lit::Exact(s) => Some(s.ty()),
            Lit::Plain(Json::Bool(_)) => Some(Ty::Bool),
            Lit::Plain(Json::Number(n)) if n.is_i64() => Some(Ty::Long),
            Lit::Plain(Json::Number(_)) => Some(Ty::Double),
            Lit::Plain(Json::String(s)) if s.starts_with(':') => Some(Ty::Kw),
            Lit::Plain(Json::String(_)) => Some(Ty::Str),
            // A lookup ref.
            Lit::Plain(Json::Array(_)) => Some(Ty::Ref),
            Lit::Plain(_) => None,
        }
    }

    /// The text a string predicate (`like`, `starts-with?`) matches with. An
    /// input there is text, so a leading ':' has no meaning.
    pub(crate) fn as_text(&self) -> Option<String> {
        match self {
            Lit::Exact(Scalar::Str(s) | Scalar::Kw(s)) => Some(s.clone()),
            Lit::Plain(Json::String(s)) => Some(s.clone()),
            _ => None,
        }
    }
}
