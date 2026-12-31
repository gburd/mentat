pub mod parser;
pub mod serializer;
pub mod transit_parser;
pub mod transit_serializer;

use parser::ParseError;
use std::borrow::Cow;

/// The encodings a request and its reply can use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Edn,
    TransitJson,
    TransitMsgpack,
}

impl Format {
    pub fn content_type(self) -> &'static str {
        match self {
            Self::Edn => "application/edn",
            Self::TransitJson => "application/transit+json",
            Self::TransitMsgpack => "application/transit+msgpack",
        }
    }

    /// The format a `Content-Type` header names; anything else reads as EDN.
    pub fn of_content_type(content_type: &str) -> Self {
        Self::of_media_type(content_type).unwrap_or(Self::Edn)
    }

    /// The format an `Accept` header prefers, if it names one of ours.
    pub fn accepted(accept: &str) -> Option<Self> {
        let mut best: Option<(f32, Self)> = None;
        for entry in accept.split(',') {
            let quality = entry
                .split(';')
                .skip(1)
                .find_map(|p| p.trim().strip_prefix("q="))
                .map_or(1.0, |q| q.parse().unwrap_or(1.0));
            if let Some(format) = Self::of_media_type(entry) {
                if best.is_none_or(|(q, _)| quality > q) {
                    best = Some((quality, format));
                }
            }
        }
        best.map(|(_, format)| format)
    }

    fn of_media_type(entry: &str) -> Option<Self> {
        let media_type = entry.split(';').next().unwrap_or_default().trim();
        [Self::Edn, Self::TransitJson, Self::TransitMsgpack]
            .into_iter()
            .find(|f| f.content_type().eq_ignore_ascii_case(media_type))
    }

    /// Decode a request body.
    pub fn read(self, body: &[u8]) -> Result<edn::Value, ParseError> {
        if self == Self::TransitMsgpack {
            return transit_parser::read_transit_msgpack(body);
        }
        let text = std::str::from_utf8(body).map_err(|e| ParseError::Syntax(e.to_string()))?;
        match self {
            Self::TransitJson => transit_parser::read_transit_json(text),
            _ => parser::read_edn(text),
        }
    }

    /// Encode a reply.
    pub fn write(self, response: &Response, request_id: Option<&str>) -> Vec<u8> {
        match self {
            Self::Edn => serializer::serialize_response(response, request_id).into_bytes(),
            Self::TransitJson => {
                transit_serializer::serialize_transit_json(response, request_id).into_bytes()
            }
            Self::TransitMsgpack => {
                transit_serializer::serialize_transit_msgpack(response, request_id)
            }
        }
    }
}

/// The store an operation uses when it names none.
pub const DEFAULT_STORE: &str = "default";

/// What a read sees: a store, and which part of its history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Basis {
    pub store: String,
    pub as_of: Option<i64>,
    pub since: Option<i64>,
    pub history: bool,
}

/// A decoded request. "Database" is Datomic's word; each one is a mentat store.
#[derive(Debug, Clone)]
pub enum Operation {
    Health,

    ListDatabases,
    CreateDatabase {
        db_name: String,
    },
    DeleteDatabase {
        db_name: String,
    },
    Connect {
        db_name: String,
    },

    Db {
        store: String,
    },
    DbSnapshot {
        store: String,
    },
    BasisT {
        store: String,
    },
    DbStats {
        store: String,
    },

    /// `:q`, `:as-of`, `:since` and `:history`.
    Query(Query),
    Pull {
        basis: Basis,
        pattern: String,
        entity_id: i64,
    },
    PullMany {
        basis: Basis,
        pattern: String,
        entity_ids: Vec<i64>,
    },
    /// `:datoms` and `:index-range`.
    Datoms(Datoms),
    TxRange {
        store: String,
        start: Option<i64>,
        end: Option<i64>,
    },
    Entid {
        store: String,
        ident: String,
    },
    Ident {
        store: String,
        entid: i64,
    },

    Transact {
        store: String,
        tx_data: String,
    },
    With {
        store: String,
        tx_data: String,
    },
}

#[derive(Debug, Clone)]
pub struct Query {
    pub basis: Basis,
    /// The query as EDN text.
    pub query: String,
    /// One value per `:in` binding, in pg_mentat's tagged JSON form.
    pub args: Vec<serde_json::Value>,
    /// Milliseconds.
    pub timeout: Option<u64>,
    pub limit: Option<u64>,
    pub offset: Option<u64>,
}

/// Current datoms in index order: those whose leading index parts equal
/// `components` and, for `:index-range`, whose value is in `[start, end)`.
#[derive(Debug, Clone)]
pub struct Datoms {
    pub store: String,
    pub index: DatomsIndex,
    pub components: Vec<edn::Value>,
    pub start: Option<edn::Value>,
    pub end: Option<edn::Value>,
    pub limit: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatomsIndex {
    EAVT,
    AEVT,
    AVET,
    VAET,
}

#[derive(Debug, Clone)]
pub enum Response {
    Success { result: ResponseValue },
    Error { anomaly: Anomaly },
}

impl Response {
    /// The entries of the reply map, in every encoding: `:result` or `:error`,
    /// then the `:request-id` it answers.
    fn entries(&self, request_id: Option<&str>) -> Vec<(&'static str, Cow<'_, ResponseValue>)> {
        let mut entries = vec![match self {
            Self::Success { result } => ("result", Cow::Borrowed(result)),
            Self::Error { anomaly } => ("error", Cow::Owned(anomaly.to_value())),
        }];
        if let Some(id) = request_id {
            entries.push(("request-id", Cow::Owned(ResponseValue::String(id.into()))));
        }
        entries
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ResponseValue {
    Nil,
    String(String),
    Boolean(bool),
    Integer(i64),
    Float(f64),
    Keyword(String),
    /// Microseconds since the Unix epoch. EDN carries all of them; Transit
    /// instants are milliseconds.
    Instant(i64),
    Uuid(String),
    Bytes(Vec<u8>),
    List(Vec<ResponseValue>),
    Vector(Vec<ResponseValue>),
    Map(Vec<(ResponseValue, ResponseValue)>),
    DbSnapshot {
        db_id: String,
        basis_t: i64,
    },
}

#[derive(Debug, Clone)]
pub struct Anomaly {
    pub category: AnomalyCategory,
    pub message: String,
    /// A keyword without its colon, such as `db.error/unique-conflict`.
    pub db_error: Option<String>,
}

impl Anomaly {
    fn to_value(&self) -> ResponseValue {
        let keyword = |k: &str| ResponseValue::Keyword(k.to_string());
        let mut entries = vec![
            (
                keyword("cognitect.anomalies/category"),
                keyword(&self.category.as_keyword()[1..]),
            ),
            (
                keyword("cognitect.anomalies/message"),
                ResponseValue::String(self.message.clone()),
            ),
        ];
        if let Some(code) = &self.db_error {
            entries.push((keyword("db/error"), keyword(code)));
        }
        ResponseValue::Map(entries)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnomalyCategory {
    Incorrect,
    Forbidden,
    NotFound,
    Unavailable,
    Interrupted,
    Fault,
}

impl AnomalyCategory {
    pub fn as_keyword(&self) -> &'static str {
        match self {
            Self::Incorrect => ":cognitect.anomalies/incorrect",
            Self::Forbidden => ":cognitect.anomalies/forbidden",
            Self::NotFound => ":cognitect.anomalies/not-found",
            Self::Unavailable => ":cognitect.anomalies/unavailable",
            Self::Interrupted => ":cognitect.anomalies/interrupted",
            Self::Fault => ":cognitect.anomalies/fault",
        }
    }
}
