//! Requests: from EDN text, or from a value the Transit decoder produced, to
//! an [`Operation`].
//!
//! A request is a map `{:op <keyword> :args {...} :request-id "..."}`. Queries,
//! pull patterns and transaction data can be EDN data or a string holding EDN.

use super::{
    Anomaly, AnomalyCategory, Basis, Datoms, DatomsIndex, Operation, Query, DEFAULT_STORE,
};
use edn::symbols::Keyword;
use edn::types::ToMicros;
use edn::Value;
use serde_json::json;
use std::collections::BTreeMap;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ParseError {
    #[error("Failed to parse request: {0}")]
    Syntax(String),
    #[error("Missing required field: {0}")]
    MissingField(String),
    #[error("Invalid operation: {0}")]
    InvalidOperation(String),
    #[error("Invalid argument: {0}")]
    Invalid(String),
}

impl From<ParseError> for Anomaly {
    fn from(err: ParseError) -> Self {
        Self {
            category: AnomalyCategory::Incorrect,
            message: err.to_string(),
            db_error: Some("db.error/invalid-request".to_string()),
        }
    }
}

type Args = BTreeMap<Value, Value>;

/// Decode an EDN request body.
pub fn read_edn(input: &str) -> Result<Value, ParseError> {
    edn::parse::value(input)
        .map(|v| v.without_spans())
        .map_err(|e| ParseError::Syntax(e.to_string()))
}

/// Parse an EDN request body.
pub fn parse_request(input: &str) -> Result<Operation, ParseError> {
    parse_operation(&read_edn(input)?)
}

/// The request's `:request-id`, which the WebSocket reply repeats.
pub fn request_id(request: &Value) -> Option<String> {
    let Value::Map(map) = request else {
        return None;
    };
    match get(map, "request-id")? {
        Value::Text(id) => Some(id.clone()),
        other => Some(other.to_string()),
    }
}

/// Every argument that some operation takes.
const ARGUMENTS: &[&str] = &[
    "args",
    "attrid",
    "components",
    "connection-id",
    "db-id",
    "db-name",
    "end",
    "entid",
    "entity-id",
    "entity-ids",
    "ident",
    "index",
    "limit",
    "offset",
    "pattern",
    "query",
    "start",
    "t",
    "timeout",
    "tx-data",
];

/// Refuse keys that nothing reads. One that is misspelt or in the wrong map would be
/// ignored otherwise, and without its `:db-name` a write goes to the default store.
fn known_keys(map: &Args, known: &[&str], place: &str) -> Result<(), ParseError> {
    let is_known = |key: &Value| matches!(key, Value::Keyword(k) if k.namespace().is_none() && known.contains(&k.name()));
    match map.keys().find(|key| !is_known(key)) {
        None => Ok(()),
        Some(key) => Err(ParseError::Invalid(format!("unknown key {key} in {place}"))),
    }
}

/// Turn a decoded request into an operation.
pub fn parse_operation(request: &Value) -> Result<Operation, ParseError> {
    let Value::Map(map) = request else {
        return Err(ParseError::Invalid("the request must be a map".into()));
    };
    known_keys(
        map,
        &["op", "args", "request-id"],
        "the request; an operation's arguments go in :args",
    )?;
    let op = match get(map, "op") {
        Some(Value::Keyword(k)) => k.name(),
        Some(_) => return Err(ParseError::Invalid(":op must be a keyword".into())),
        None => return Err(ParseError::MissingField("op".into())),
    };
    let no_args = Args::new();
    let args = match get(map, "args") {
        Some(Value::Map(args)) => args,
        Some(_) => return Err(ParseError::Invalid(":args must be a map".into())),
        None => &no_args,
    };
    known_keys(args, ARGUMENTS, ":args")?;

    Ok(match op {
        "health" => Operation::Health,
        "list-dbs" => Operation::ListDatabases,
        "create-db" => Operation::CreateDatabase {
            db_name: required(text(args, "db-name")?, "db-name")?,
        },
        "delete-db" => Operation::DeleteDatabase {
            db_name: required(text(args, "db-name")?, "db-name")?,
        },
        "connect" => Operation::Connect {
            db_name: required(text(args, "db-name")?, "db-name")?,
        },
        "db" => Operation::Db {
            store: store(args)?,
        },
        "db-snapshot" => Operation::DbSnapshot {
            store: store(args)?,
        },
        "basis-t" => Operation::BasisT {
            store: store(args)?,
        },
        "db-stats" => Operation::DbStats {
            store: store(args)?,
        },
        "q" => Operation::Query(query(args, basis(args)?)?),
        "as-of" => {
            let t = Some(required(int(args, "t")?, "t")?);
            let basis = Basis {
                as_of: t,
                ..basis(args)?
            };
            Operation::Query(query(args, basis)?)
        }
        "since" => {
            let t = Some(required(int(args, "t")?, "t")?);
            let basis = Basis {
                since: t,
                ..basis(args)?
            };
            Operation::Query(query(args, basis)?)
        }
        "history" => {
            let basis = Basis {
                history: true,
                ..basis(args)?
            };
            Operation::Query(query(args, basis)?)
        }
        "pull" => Operation::Pull {
            basis: basis(args)?,
            pattern: edn_text(args, "pattern")?,
            entity_id: required(int(args, "entity-id")?, "entity-id")?,
        },
        "pull-many" => Operation::PullMany {
            basis: basis(args)?,
            pattern: edn_text(args, "pattern")?,
            entity_ids: required(items(args, "entity-ids")?, "entity-ids")?
                .iter()
                .map(|id| match id {
                    Value::Integer(i) => Ok(*i),
                    other => Err(ParseError::Invalid(format!(
                        ":entity-ids holds integers, got {other}"
                    ))),
                })
                .collect::<Result<_, _>>()?,
        },
        "datoms" => Operation::Datoms(Datoms {
            store: store(args)?,
            index: datoms_index(args)?,
            components: items(args, "components")?.unwrap_or_default(),
            start: None,
            end: None,
            limit: count(args, "limit")?,
        }),
        "index-range" => Operation::Datoms(Datoms {
            store: store(args)?,
            index: DatomsIndex::AVET,
            components: vec![keyword(args, "attrid")?],
            start: get(args, "start").cloned(),
            end: get(args, "end").cloned(),
            limit: count(args, "limit")?,
        }),
        "tx-range" => Operation::TxRange {
            store: store(args)?,
            start: int(args, "start")?,
            end: int(args, "end")?,
        },
        "entid" => Operation::Entid {
            store: store(args)?,
            ident: keyword(args, "ident")?.to_string(),
        },
        "ident" => Operation::Ident {
            store: store(args)?,
            entid: required(int(args, "entid")?, "entid")?,
        },
        "transact" => Operation::Transact {
            store: store(args)?,
            tx_data: edn_text(args, "tx-data")?,
        },
        "with" => Operation::With {
            store: store(args)?,
            tx_data: edn_text(args, "tx-data")?,
        },
        other => return Err(ParseError::InvalidOperation(other.to_string())),
    })
}

fn query(args: &Args, basis: Basis) -> Result<Query, ParseError> {
    Ok(Query {
        basis,
        query: edn_text(args, "query")?,
        args: items(args, "args")?
            .unwrap_or_default()
            .iter()
            .map(input_json)
            .collect::<Result<_, _>>()?,
        timeout: count(args, "timeout")?,
        limit: count(args, "limit")?,
        offset: count(args, "offset")?,
    })
}

/// The store the arguments name: `:db-name`, or the one `:connect` put in the
/// `:connection-id`. The ids of 1.22 had no store in them and mean the default.
fn store(args: &Args) -> Result<String, ParseError> {
    if get(args, "db-id").is_some() {
        return Err(ParseError::Invalid(
            ":db-id works with queries, :pull and :pull-many only; name the store with :db-name"
                .to_string(),
        ));
    }
    if let Some(name) = text(args, "db-name")? {
        return Ok(name);
    }
    if args.contains_key(&Value::Keyword(Keyword::plain("db-name"))) {
        return Err(ParseError::Invalid(
            ":db-name is nil; leave it out for the default store".to_string(),
        ));
    }
    let Some(id) = text(args, "connection-id")? else {
        return Ok(DEFAULT_STORE.to_string());
    };
    match id.split_once('/') {
        Some((store, _)) => Ok(store.to_string()),
        None if uuid::Uuid::parse_str(&id).is_ok() => Ok(DEFAULT_STORE.to_string()),
        None => Err(ParseError::Invalid(format!(
            "unknown :connection-id {id:?}; name the store with :db-name"
        ))),
    }
}

/// What a read sees: the database value `:db-id` names, else the store now.
fn basis(args: &Args) -> Result<Basis, ParseError> {
    let (store, as_of) = match text(args, "db-id")? {
        Some(id) => {
            let (store, t) = parse_db_id(&id)
                .ok_or_else(|| ParseError::Invalid(format!("unknown :db-id {id:?}")))?;
            (store, Some(t))
        }
        None => (store(args)?, None),
    };
    Ok(Basis {
        store,
        as_of,
        since: None,
        history: false,
    })
}

/// The id of a store's database value as of `t`. The id carries both, so the
/// server keeps no state for it and it never expires.
pub fn db_id(store: &str, t: i64) -> String {
    format!("{store}@{t}")
}

fn parse_db_id(id: &str) -> Option<(String, i64)> {
    let (store, t) = id.rsplit_once('@')?;
    Some((store.to_string(), t.parse().ok()?))
}

/// A `:in` value in the JSON form pg_mentat's queries take: values JSON can't
/// tell apart carry their type.
fn input_json(value: &Value) -> Result<serde_json::Value, ParseError> {
    Ok(match value {
        Value::Boolean(b) => json!(b),
        Value::Integer(i) => json!(i),
        Value::Keyword(k) => json!(k.to_string()),
        Value::Text(s) if s.starts_with(':') => json!({"_t": "string", "v": s}),
        Value::Text(s) => json!(s),
        Value::Float(f) if f.is_finite() => json!({"_t": "double", "v": f.0}),
        Value::Float(f) if f.is_nan() => json!({"_t": "double", "v": "NaN"}),
        Value::Float(f) if f.0 > 0.0 => json!({"_t": "double", "v": "Infinity"}),
        Value::Float(_) => json!({"_t": "double", "v": "-Infinity"}),
        Value::Instant(t) => json!({"_t": "inst", "v": t.to_micros()}),
        Value::Uuid(u) => json!({"_t": "uuid", "v": u.to_string()}),
        Value::Bytes(b) => json!({"_t": "bytes", "v": hex::encode(b)}),
        Value::Vector(vs) => vs.iter().map(input_json).collect::<Result<_, _>>()?,
        Value::List(vs) => vs.iter().map(input_json).collect::<Result<_, _>>()?,
        Value::Set(vs) => vs.iter().map(input_json).collect::<Result<_, _>>()?,
        other => {
            return Err(ParseError::Invalid(format!(
                "{other} can't be a query input"
            )))
        }
    })
}

fn get<'a>(map: &'a Args, key: &str) -> Option<&'a Value> {
    map.get(&Value::Keyword(Keyword::plain(key)))
        .filter(|v| **v != Value::Nil)
}

fn required<T>(value: Option<T>, key: &str) -> Result<T, ParseError> {
    value.ok_or_else(|| ParseError::MissingField(key.to_string()))
}

fn text(args: &Args, key: &str) -> Result<Option<String>, ParseError> {
    match get(args, key) {
        None => Ok(None),
        Some(Value::Text(s)) => Ok(Some(s.clone())),
        Some(other) => Err(ParseError::Invalid(format!(
            ":{key} must be a string, got {other}"
        ))),
    }
}

fn int(args: &Args, key: &str) -> Result<Option<i64>, ParseError> {
    match get(args, key) {
        None => Ok(None),
        Some(Value::Integer(i)) => Ok(Some(*i)),
        Some(other) => Err(ParseError::Invalid(format!(
            ":{key} must be an integer, got {other}"
        ))),
    }
}

fn count(args: &Args, key: &str) -> Result<Option<u64>, ParseError> {
    int(args, key)?
        .map(|i| {
            u64::try_from(i)
                .map_err(|_| ParseError::Invalid(format!(":{key} can't be negative, got {i}")))
        })
        .transpose()
}

fn items(args: &Args, key: &str) -> Result<Option<Vec<Value>>, ParseError> {
    match get(args, key) {
        None => Ok(None),
        Some(Value::Vector(vs)) => Ok(Some(vs.clone())),
        Some(Value::List(vs)) => Ok(Some(vs.iter().cloned().collect())),
        Some(other) => Err(ParseError::Invalid(format!(
            ":{key} must be a vector, got {other}"
        ))),
    }
}

/// EDN text from a field that holds EDN data or a string of EDN.
fn edn_text(args: &Args, key: &str) -> Result<String, ParseError> {
    required(get(args, key), key).map(|v| match v {
        Value::Text(s) => s.clone(),
        data => data.to_string(),
    })
}

/// A keyword, or a string that spells one with or without its colon.
fn keyword(args: &Args, key: &str) -> Result<Value, ParseError> {
    let invalid = |v: &Value| ParseError::Invalid(format!(":{key} must be a keyword, got {v}"));
    match required(get(args, key), key)? {
        k @ Value::Keyword(_) => Ok(k.clone()),
        v @ Value::Text(s) => match read_edn(&format!(":{}", s.trim_start_matches(':'))) {
            Ok(k @ Value::Keyword(_)) => Ok(k),
            _ => Err(invalid(v)),
        },
        other => Err(invalid(other)),
    }
}

fn datoms_index(args: &Args) -> Result<DatomsIndex, ParseError> {
    let index = keyword(args, "index")?.to_string();
    match index.to_ascii_lowercase().as_str() {
        ":eavt" => Ok(DatomsIndex::EAVT),
        ":aevt" => Ok(DatomsIndex::AEVT),
        ":avet" => Ok(DatomsIndex::AVET),
        ":vaet" => Ok(DatomsIndex::VAET),
        _ => Err(ParseError::Invalid(format!(
            ":index must be :eavt, :aevt, :avet or :vaet, got {index}"
        ))),
    }
}
