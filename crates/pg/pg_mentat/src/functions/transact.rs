use crate::error::{self, MentatError};
use crate::functions::store_management;
use crate::functions::write_locks::{CallLocks, StoreUse};
use crate::types::instant::{sql_instant_from_micros, sql_micros_from_instant};
use edn::entities::{BuiltinTxFn, OpType, TX_TEMPID};
use edn::parse;
use pgrx::datum::DatumWithOid;
use pgrx::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};

mod plan;
mod rows;
mod tx_order;

use crate::error::TX_PENDING;
use plan::{lookup_placeholder, Change, Op, Plan, Request, Stop};
use rows::{by_index, Datom, Rows};

type BoxErr = Box<dyn std::error::Error + Send + Sync>;

thread_local! {
    /// Cached `store_id` for the current `execute_transaction_inner` call.
    ///
    /// `get_store_id_from_schema()` is called for every datom operation
    /// (insert, retract, duplicate-check, unique-check). Without caching
    /// this fires `SELECT store_id FROM mentat.stores WHERE store_name = $1`
    /// ~4,032 times per typical transaction. Setting this once at transaction
    /// entry and checking it as a fast-path reduces that to a single DB query
    /// per transaction.
    static TX_STORE_ID: Cell<Option<i64>> = const { Cell::new(None) };

    /// Schema cache of the store the current transaction writes (#337).
    /// Attribute and ident resolution must read the target store's schema,
    /// not the default store's.
    static TX_CACHE: Cell<Option<&'static crate::cache::SchemaCache>> = const { Cell::new(None) };

    /// Idents this transaction renamed, old ident -> entid. Datomic's rename
    /// ([{:db/id :old :db/ident :new}]) names the entity by its old ident, so
    /// the old one resolves for the rest of the transaction. Also an ident it
    /// gives itself ("datomic.tx"), until it has an entid.
    static TX_RENAMED: RefCell<BTreeMap<String, i64>> = const { RefCell::new(BTreeMap::new()) };
}

/// The entid `ident` names in the transacted store, or named before this
/// transaction renamed it.
fn resolve_ident(ident: &str) -> Option<i64> {
    store_cache()
        .resolve_ident(ident)
        .or_else(|| TX_RENAMED.with(|r| r.borrow().get(ident).copied()))
}

/// The schema cache of the store being transacted (the default store outside
/// a transaction).
fn store_cache() -> &'static crate::cache::SchemaCache {
    TX_CACHE
        .with(|c| c.get())
        .unwrap_or_else(crate::cache::get_cache)
}

/// RAII guard that tears down per-transaction context on drop.
///
/// Created at the top of `execute_transaction_inner`; dropped when the
/// function returns (success or failure). Clears:
///   - `TX_STORE_ID` — the cached store_id for this transaction
///   - cache-generation bypass via `cache::end_tx_cache_bypass()`
struct TxContextGuard;

impl Drop for TxContextGuard {
    fn drop(&mut self) {
        TX_STORE_ID.with(|f| f.set(None));
        TX_CACHE.with(|c| c.set(None));
        TX_RENAMED.with(|r| r.borrow_mut().clear());
        crate::cache::end_tx_cache_bypass();
    }
}

/// Maximum number of retries for serialization failures (SQLSTATE 40001).
const MAX_SERIALIZATION_RETRIES: u32 = 5;

/// Base delay in milliseconds for exponential backoff on serialization retry.
const BASE_RETRY_DELAY_MS: u64 = 10;

/// Entids for built-in schema attributes (from bootstrap data in 06_bootstrap_data.sql).
mod bootstrap_entids {
    pub const DB_IDENT: i64 = 10;
    pub const DB_VALUE_TYPE: i64 = 11;
    pub const DB_CARDINALITY: i64 = 12;
    pub const DB_UNIQUE: i64 = 13;
    pub const DB_INDEX: i64 = 14;
    pub const DB_FULLTEXT: i64 = 15;
    pub const DB_COMPONENT: i64 = 16;
    pub const DB_NO_HISTORY: i64 = 17;
    pub const DB_IS_COMPONENT: i64 = 18;
    #[expect(dead_code)]
    pub const DB_DOC: i64 = 19;
    pub const DB_TX_INSTANT: i64 = 50;
}

/// Schema attribute properties collected during the first pass.
#[derive(Default)]
struct SchemaBuilder {
    ident: Option<String>,       // :db/ident value (keyword as ":ns/name")
    value_type: Option<String>,  // value_type enum string (e.g. "string", "long")
    cardinality: Option<String>, // cardinality enum string ("one" or "many")
    unique: Option<String>,      // unique_type enum string ("value" or "identity")
    indexed: Option<bool>,       // :db/index
    fulltext: Option<bool>,      // :db/fulltext
    component: Option<bool>,     // :db/isComponent or :db/component
    no_history: Option<bool>,    // :db/noHistory
}

impl SchemaBuilder {
    /// Does it assert an attribute property? A bare :db/ident only names an
    /// entity (an enum value like :status/open, or a partition).
    fn defines_attribute(&self) -> bool {
        self.value_type.is_some()
            || self.cardinality.is_some()
            || self.unique.is_some()
            || self.indexed.is_some()
            || self.fulltext.is_some()
            || self.component.is_some()
            || self.no_history.is_some()
    }

    /// Fold `other`'s properties into this one; this one's win where both are
    /// set (two values of one cardinality-one attribute are rejected later, as
    /// datoms).
    fn merge(&mut self, other: SchemaBuilder) {
        self.ident = self.ident.take().or(other.ident);
        self.value_type = self.value_type.take().or(other.value_type);
        self.cardinality = self.cardinality.take().or(other.cardinality);
        self.unique = self.unique.take().or(other.unique);
        self.indexed = self.indexed.or(other.indexed);
        self.fulltext = self.fulltext.or(other.fulltext);
        self.component = self.component.or(other.component);
        self.no_history = self.no_history.or(other.no_history);
    }
}

/// Typed value for a pending datom, replacing the old BYTEA encoding.
/// Each variant maps to a specific typed column in the datoms table.
#[derive(Debug, Clone)]
enum TypedValue {
    Ref(i64),
    Boolean(bool),
    Long(i64),
    Double(f64),
    Text(String),
    Keyword(String),
    Instant(i64), // microseconds since epoch
    Uuid(uuid::Uuid),
    Bytes(Vec<u8>),
}

impl TypedValue {
    /// Return the value_type_tag for this value.
    fn type_tag(&self) -> i16 {
        match self {
            TypedValue::Ref(_) => 0,
            TypedValue::Boolean(_) => 1,
            TypedValue::Long(_) => 2,
            TypedValue::Double(_) => 3,
            TypedValue::Instant(_) => 4,
            TypedValue::Text(_) => 7,
            TypedValue::Keyword(_) => 8,
            TypedValue::Uuid(_) => 10,
            TypedValue::Bytes(_) => 11,
        }
    }
}

/// `f` with one bit pattern per value PostgreSQL tells apart: NaN equals NaN,
/// and -0.0 equals 0.0.
fn canonical_double_bits(f: f64) -> u64 {
    if f.is_nan() {
        f64::NAN.to_bits()
    } else if f == 0.0 {
        0
    } else {
        f.to_bits()
    }
}

/// Equality is PostgreSQL's, since the stored rows' keys use it.
impl PartialEq for TypedValue {
    fn eq(&self, other: &Self) -> bool {
        use TypedValue::*;
        match (self, other) {
            (Ref(a), Ref(b)) | (Long(a), Long(b)) | (Instant(a), Instant(b)) => a == b,
            (Boolean(a), Boolean(b)) => a == b,
            (Double(a), Double(b)) => canonical_double_bits(*a) == canonical_double_bits(*b),
            (Text(a), Text(b)) | (Keyword(a), Keyword(b)) => a == b,
            (Uuid(a), Uuid(b)) => a == b,
            (Bytes(a), Bytes(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for TypedValue {}

impl std::hash::Hash for TypedValue {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.type_tag().hash(state);
        match self {
            TypedValue::Ref(i) | TypedValue::Long(i) | TypedValue::Instant(i) => i.hash(state),
            TypedValue::Boolean(b) => b.hash(state),
            TypedValue::Double(f) => canonical_double_bits(*f).hash(state),
            TypedValue::Text(s) | TypedValue::Keyword(s) => s.hash(state),
            TypedValue::Uuid(u) => u.hash(state),
            TypedValue::Bytes(b) => b.hash(state),
        }
    }
}

/// A single parsed assertion ready for insertion.
struct PendingDatom {
    e: i64,
    a: i64,
    v: TypedValue,
    added: bool,
}

/// Map a keyword ident like ":db.type/string" to the value_type enum label "string".
fn keyword_to_value_type(kw: &edn::symbols::Keyword) -> Option<&'static str> {
    let name = kw.name();
    match name {
        "ref" => Some("ref"),
        "boolean" => Some("boolean"),
        "instant" => Some("instant"),
        "long" => Some("long"),
        "double" => Some("double"),
        "string" => Some("string"),
        "keyword" => Some("keyword"),
        "uuid" => Some("uuid"),
        "bytes" => Some("bytes"),
        _ => None,
    }
}

/// Map a keyword ident like ":db.cardinality/one" to the cardinality_type enum label.
fn keyword_to_cardinality(kw: &edn::symbols::Keyword) -> Option<&'static str> {
    match kw.name() {
        "one" => Some("one"),
        "many" => Some("many"),
        _ => None,
    }
}

/// Map a keyword ident like ":db.unique/value" to the unique_type enum label.
fn keyword_to_unique(kw: &edn::symbols::Keyword) -> Option<&'static str> {
    match kw.name() {
        "value" => Some("value"),
        "identity" => Some("identity"),
        _ => None,
    }
}

/// Helper to describe an EDN value type for error messages.
/// Map a PostgreSQL schema name to a store name.
///
/// `mentat` (the default schema) → `default`. Any other schema is expected
/// to be named `mentat_<store_name>`; the prefix is stripped. If the schema
/// doesn't follow that convention we fall through to `default` — the worst
/// case is over-invalidation, which is correct if not optimal.
fn schema_to_store_name(schema: &str) -> &str {
    if schema == "mentat" {
        "default"
    } else if let Some(name) = schema.strip_prefix("mentat_") {
        name
    } else {
        "default"
    }
}

/// Check if a transaction result indicates schema-affecting changes.
///
/// The transaction result JSON includes a `"schema_changed"` field set by
/// `execute_transaction_inner` when any datom's attribute matches a
/// schema-defining entid (`:db/ident`, `:db/valueType`, `:db/cardinality`,
/// `:db/unique`, `:db/index`, `:db/fulltext`, `:db/isComponent`,
/// `:db/noHistory`).
fn transaction_touched_schema(result_json: &str) -> bool {
    // Fast path: check for the marker in the JSON result
    result_json.contains("\"schema_changed\":true")
}

fn value_type_name(value: &edn::Value) -> &'static str {
    match value {
        edn::Value::Nil => "nil",
        edn::Value::Boolean(_) => "boolean",
        edn::Value::Integer(_) => "integer",
        edn::Value::BigInteger(_) => "biginteger",
        edn::Value::Float(_) => "float/double",
        edn::Value::Instant(_) => "instant",
        edn::Value::Uuid(_) => "uuid",
        edn::Value::Text(_) => "text/string",
        edn::Value::Keyword(_) => "keyword",
        edn::Value::PlainSymbol(_) => "symbol",
        edn::Value::NamespacedSymbol(_) => "namespaced symbol",
        edn::Value::Vector(_) => "vector",
        edn::Value::List(_) => "list",
        edn::Value::Set(_) => "set",
        edn::Value::Map(_) => "map",
        _ => "unknown",
    }
}

/// Retrieve available attribute idents from the cache for use in error messages.
#[expect(dead_code, reason = "Used by error reporting paths not yet wired")]
fn get_available_attributes_hint() -> String {
    let available = error::get_available_attributes();
    if available.is_empty() {
        "No schema attributes found. Did you forget to define schema with edn_t?".to_string()
    } else if available.len() > 20 {
        let shown: Vec<&str> = available.iter().take(20).map(|s| s.as_str()).collect();
        format!("Available attributes (first 20): {}", shown.join(", "))
    } else {
        let shown: Vec<&str> = available.iter().map(|s| s.as_str()).collect();
        format!("Available attributes: {}", shown.join(", "))
    }
}

/// Process an EDN transaction and return a TxReport
///
/// Accepts an EDN transaction like:
/// ```edn
/// [[:db/add "tempid" :person/name "Alice"]
///  [:db/add "tempid" :person/age 30]]
/// ```
///
/// When transactions include schema-defining assertions (:db/ident, :db/valueType,
/// :db/cardinality, etc.), the mentat.schema and mentat.idents tables are updated
/// so that newly defined attributes become immediately resolvable.
///
/// Uses a three-pass approach to handle transactions that both define schema
/// attributes and reference them in the same transaction:
///   Pass 1: Scan for schema definitions, allocate tempids, build pending ident map
///   Install: Write new schema to mentat.schema and mentat.idents
///   Pass 2: Parse all assertions using the now-resolvable idents, insert datoms
///
/// Transaction isolation: The entire transaction body executes inside a single
/// SPI connection block. SPI manages the subtransaction boundary so that all
/// reads and writes see a consistent snapshot. If any error occurs, SPI
/// automatically rolls back the subtransaction, preventing partial schema or
/// datom writes from persisting.
///
/// This is the backwards-compatible version that operates on the default store.
#[pg_extern(name = "edn_t")]
pub fn mentat_transact(edn_tx: &str) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    execute_transaction_body("mentat", edn_tx)
}

/// Process an EDN transaction against a named store.
///
/// Like `edn_t` but targets a specific store created with
/// `mentat_create_store`. The `store_name` parameter selects which
/// PostgreSQL schema to operate on.
///
/// # Example
/// ```sql
/// SELECT mentat_transact_full('my_store',
///   '[[:db/add "t" :person/name "Alice"]]');
/// ```
#[pg_extern]
pub fn t(
    store_name: &str,
    edn_tx: &str,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let schema_name = resolve_store_schema(store_name)?;
    execute_transaction_body(&schema_name, edn_tx)
}

/// Speculatively apply an EDN transaction without committing to the database.
///
/// Equivalent to Datomic's `d/with`: applies the transaction in a savepoint,
/// captures the transaction report (tempid resolution, tx-data, db-before,
/// db-after), then rolls back the savepoint so no persistent changes are made.
///
/// This enables "what-if" transaction previews for UI applications, validation
/// of complex transactions before committing, and testing transaction logic
/// without side effects.
///
/// Returns the same JSON transaction report format as `edn_t`:
/// ```json
/// {
///   "db-before": {"basis-t": <N>},
///   "db-after": {"basis-t": <M>},
///   "tx-data": [[e, a, v, tx, added], ...],
///   "tempids": {"tempid-string": entity-id, ...}
/// }
/// ```
///
/// # Example
/// ```sql
/// SELECT mentat.mentat_with('[[:db/add "t" :person/name "Alice"]]');
/// ```
#[pg_extern]
pub fn mentat_with(edn_tx: &str) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    execute_speculative_transaction("mentat", edn_tx)
}

/// Speculatively apply an EDN transaction against a named store without
/// committing.
///
/// Like `mentat_with` but targets a specific store. See `mentat_with` for
/// full documentation.
///
/// # Example
/// ```sql
/// SELECT mentat.with('my_store',
///   '[[:db/add "t" :person/name "Alice"]]');
/// ```
#[pg_extern(name = "with")]
pub fn mentat_with_store(
    store_name: &str,
    edn_tx: &str,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let schema_name = resolve_store_schema(store_name)?;
    execute_speculative_transaction(&schema_name, edn_tx)
}

/// List available built-in transaction functions.
///
/// Returns a JSON array describing each built-in transaction function,
/// including its name, argument format, and description. This allows
/// clients to discover available functions programmatically.
///
/// # Example
/// ```sql
/// SELECT mentat.transaction_fns();
/// ```
///
/// Returns:
/// ```json
/// [
///   {"name": ":db.fn/cas", "args": "e a old-value new-value",
///    "description": "Compare-and-swap: atomically set attribute to new value if current value matches old value"},
///   {"name": ":db.fn/retractEntity", "args": "entity-id",
///    "description": "Retract all datoms for an entity"}
/// ]
/// ```
#[pg_extern(name = "transaction_fns")]
pub fn mentat_transaction_fns() -> String {
    r#"[{"name":":db.fn/cas","args":"e a old-value new-value","description":"Compare-and-swap: atomically set attribute to new value if current value matches old value. Fails if current value does not match old-value. Use nil as old-value to assert that no value currently exists."},{"name":":db.fn/retractEntity","args":"entity-id","description":"Retract all datoms for an entity. Also accepted as :db/retractEntity."}]"#.to_string()
}

/// Execute a speculative transaction using a SAVEPOINT.
///
/// This runs the full transaction processing pipeline (parsing, tempid
/// resolution, constraint checking, datom insertion) inside a PostgreSQL
/// SAVEPOINT, captures the transaction report, then rolls back the savepoint
/// to undo all database modifications.
///
/// The approach guarantees that speculative transactions produce identical
/// results to committed transactions (same constraint checking, same tempid
/// allocation, same cardinality handling) because they use the exact same
/// code path.
fn execute_speculative_transaction(
    schema: &str,
    edn_tx: &str,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    use pgrx::spi::Spi;

    // Use a PL/pgSQL function with EXCEPTION block to get proper subtransaction
    // isolation. This works in all contexts (client connections, SPI, pgrx tests)
    // because PL/pgSQL manages subtransaction lifecycle and snapshot ownership
    // correctly, unlike manual BeginInternalSubTransaction which causes
    // "snapshot reference not owned by resource owner" errors when SPI snapshots
    // outlive the subtransaction.
    //
    // mentat._speculative_exec (sql/31_speculative_exec.sql) executes the real
    // transaction, then raises a marker exception carrying the report, which
    // rolls the writes back; its EXCEPTION handler returns the report. It is
    // the extension's: before 1.19.0 this created it on every call, which
    // only the mentat schema's owner may (#403).
    let result = Spi::get_one_with_args::<String>(
        "SELECT mentat._speculative_exec($1, $2)",
        &[
            pgrx::datum::DatumWithOid::from(schema),
            pgrx::datum::DatumWithOid::from(edn_tx),
        ],
    )?
    .ok_or_else(|| "Speculative transaction returned NULL".to_string())?;

    // Invalidate caches since the subtransaction rollback may have left stale state
    crate::cache::get_cache_for_store(schema_to_store_name(schema)).invalidate();
    crate::functions::query::clear_stmt_cache();

    Ok(result)
}

/// Resolve a store name to its PostgreSQL schema name.
///
/// For "default", returns "mentat". For other names, validates the store
/// name and returns the corresponding schema (e.g., "mentat_<name>").
/// Does NOT check whether the store actually exists in the metadata table;
/// the first SQL statement that references the schema will fail if it's
/// missing, which is acceptable for the transact path.
fn resolve_store_schema(
    store_name: &str,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    if store_name == "default" {
        return Ok("mentat".to_string());
    }
    store_management::validate_store_name(store_name)?;
    Ok(store_management::get_schema_for_store(store_name))
}

/// Check whether an error is a PostgreSQL serialization failure (SQLSTATE 40001)
/// or deadlock detected (SQLSTATE 40P01). These are retriable errors.
fn is_serialization_failure(err: &(dyn std::error::Error + Send + Sync)) -> bool {
    let msg = err.to_string();
    // PostgreSQL serialization failure indicators
    msg.contains("40001")
        || msg.contains("serialization_failure")
        || msg.contains("could not serialize access")
        || msg.contains("40P01")
        || msg.contains("deadlock detected")
}

// ============================================================================
// Transaction Function Framework
// ============================================================================

/// Recognize a keyword as a built-in transaction function invocation.
///
/// Returns `Some(BuiltinTxFn)` if the keyword matches a known transaction
/// function, or `None` if it's not a recognized function.
///
/// Supported patterns:
///   - `:db.fn/cas` -> `BuiltinTxFn::Cas`
///   - `:db.fn/retractEntity` -> `BuiltinTxFn::RetractEntity`
///   - `:db/retractEntity` -> `BuiltinTxFn::RetractEntity`
fn recognize_tx_fn(kw: &edn::symbols::Keyword) -> Option<BuiltinTxFn> {
    match (kw.namespace(), kw.name()) {
        (Some("db.fn"), "cas") | (Some("db"), "cas") => Some(BuiltinTxFn::Cas),
        (Some("db.fn"), "retractEntity")
        | (Some("db"), "retractEntity")
        | (None, "retractEntity") => Some(BuiltinTxFn::RetractEntity),
        _ => None,
    }
}

/// The operations of `[:db/cas e a old new]`: set attribute `a` of `e` to `new` if and
/// only if its current value is `old` (no value, for `nil`). The comparison is made once
/// the transaction's write locks are held (#376; see plan.rs).
///
/// It retracts the old value (unless nil, or equal to the new one: `[:db/cas e a v v]` is
/// a no-op, as in Datomic, whose cas expands to the assertion alone) and asserts the new.
fn cas_ops(
    e: i64,
    a: i64,
    old_edn: &edn::Value,
    new_edn: &edn::Value,
    names: &mut Names<'_>,
) -> Result<Vec<Op>, BoxErr> {
    let old = match old_edn {
        edn::Value::Nil => None,
        v => Some(encode_attr_value(a, v, names)?),
    };
    let new = encode_attr_value(a, new_edn, names)?;
    let mut ops = Vec::with_capacity(3);
    if let Some(v) = old.clone().filter(|old| *old != new) {
        ops.push(Op::Write(PendingDatom {
            e,
            a,
            v,
            added: false,
        }));
    }
    ops.push(Op::Write(PendingDatom {
        e,
        a,
        v: new,
        added: true,
    }));
    ops.push(Op::Cas(PendingCas {
        e,
        a,
        old,
        old_edn: old_edn.clone(),
    }));
    Ok(ops)
}

/// A queued `:db/cas`: what `(e, a)` must hold for it to apply.
struct PendingCas {
    e: i64,
    a: i64,
    old: Option<TypedValue>,
    old_edn: edn::Value,
}

/// Draw the transaction's id and write its `transactions` row, at `instant` (Unix
/// microseconds) or now. Returns (the latest transaction before it, its id, its instant).
///
/// Called with every lock the transaction needs held. The sequence hands ids out in
/// increasing order, so an earlier writer of any datom this transaction writes, which held
/// that datom's lock until it committed, has a smaller id (#412).
fn record_transaction(rows: &Rows<'_>, instant: Option<i64>) -> Result<(i64, i64, i64), BoxErr> {
    let qs = rows.qs;
    // The sequence has CACHE 1. In a store an older version created or dumped it has
    // CACHE 100, and a backend's cached ids can be older than another's: drawing `CACHE`
    // ids ends in a block taken just now, whose ids are above every other.
    let mut tx = None;
    rows::run(
        "SELECT pg_catalog.max(pg_catalog.nextval(s.seqrelid)) \
           FROM pg_catalog.pg_sequence s, pg_catalog.generate_series(1, s.seqcache) \
          WHERE s.seqrelid = $1::pg_catalog.regclass"
            .to_string(),
        &[format!("{qs}.partition_tx_seq").into()],
        |row| {
            tx = row.get::<i64>(1)?;
            Ok(())
        },
    )?;
    let tx = tx.ok_or_else(|| MentatError::AllocationFailed {
        partition: "db.part/tx".to_string(),
    })?;
    let (mut basis, mut written) = (None, None);
    rows::run(
        format!(
            "WITH t AS (INSERT INTO {qs}.transactions (tx, tx_instant) \
                        VALUES ($1, COALESCE({}, CURRENT_TIMESTAMP)) RETURNING tx_instant) \
             SELECT (SELECT COALESCE(MAX(tx), 0) FROM {qs}.transactions WHERE tx < $1), {} FROM t",
            sql_instant_from_micros("$2"),
            sql_micros_from_instant("tx_instant")
        ),
        &[tx.into(), instant.into()],
        |row| {
            (basis, written) = (row.get::<i64>(1)?, row.get::<i64>(2)?);
            Ok(())
        },
    )?;
    match (basis, written) {
        (Some(basis), Some(instant)) => Ok((basis, tx, instant)),
        _ => Err(MentatError::TransactionFailed {
            message: format!("no row was written to {qs}.transactions"),
        }
        .into()),
    }
}

/// The entids a transaction's entity places stand for.
struct Names<'s> {
    /// The quoted PostgreSQL schema name.
    qs: &'s str,
    /// Tempid -> the entid allocated for it (`TX_PENDING` for "datomic.tx").
    tempids: BTreeMap<String, i64>,
    /// The entids allocated for maps without a :db/id, by position.
    anonymous: HashMap<usize, i64>,
    /// Every entid allocated.
    fresh: HashSet<i64>,
    /// The (attribute, value) of each lookup ref, and where it is in the list.
    lookups: Vec<(i64, TypedValue)>,
    lookup_ids: HashMap<(i64, TypedValue), usize>,
    /// "datomic.tx" was used.
    tx_named: bool,
}

impl<'s> Names<'s> {
    fn new(qs: &'s str) -> Self {
        Names {
            qs,
            // Datomic's reserved tempid "datomic.tx" names this transaction (#414).
            tempids: BTreeMap::from([(TX_TEMPID.to_string(), TX_PENDING)]),
            anonymous: HashMap::new(),
            fresh: HashSet::new(),
            lookups: Vec::new(),
            lookup_ids: HashMap::new(),
            tx_named: false,
        }
    }

    fn allocate(&mut self) -> Result<i64, BoxErr> {
        let sql = format!("SELECT nextval('{}.partition_user_seq')", self.qs);
        let e = Spi::get_one::<i64>(&sql)?.ok_or_else(|| MentatError::AllocationFailed {
            partition: "db.part/user".to_string(),
        })?;
        self.fresh.insert(e);
        Ok(e)
    }

    /// The entity of the map at `index`, which has no :db/id.
    fn anonymous(&mut self, index: usize) -> Result<i64, BoxErr> {
        if let Some(&e) = self.anonymous.get(&index) {
            return Ok(e);
        }
        let e = self.allocate()?;
        self.anonymous.insert(index, e);
        Ok(e)
    }

    fn tempid(&mut self, name: &str) -> Result<i64, BoxErr> {
        self.tx_named |= name == TX_TEMPID;
        if let Some(&e) = self.tempids.get(name) {
            return Ok(e);
        }
        let e = self.allocate()?;
        self.tempids.insert(name.to_string(), e);
        Ok(e)
    }

    fn clear_lookups(&mut self) {
        self.lookups.clear();
        self.lookup_ids.clear();
    }

    /// The placeholder for the entity whose unique attribute `a` is `v`.
    fn lookup(&mut self, a: i64, v: TypedValue) -> i64 {
        let next = self.lookups.len();
        let i = *self.lookup_ids.entry((a, v.clone())).or_insert(next);
        if i == next {
            self.lookups.push((a, v));
        }
        lookup_placeholder(i)
    }
}

/// Internal function containing the actual transaction logic.
///
/// The `schema` parameter is the PostgreSQL schema name (e.g., "mentat" for
/// the default store, or "mentat_<name>" for a named store). All SQL
/// queries are parameterized with this schema.
///
/// Runs within the caller's PostgreSQL transaction. Uses savepoints to ensure
/// that schema installation and datom insertion are atomic: if Pass 2 (datom
/// insertion) fails after schema was written in Pass 1, the savepoint rollback
/// undoes the schema changes too.
///
/// Transaction isolation: Uses SERIALIZABLE isolation to prevent lost updates,
/// non-repeatable reads, and phantom reads under concurrent writes. When two
/// transactions conflict, PostgreSQL raises SQLSTATE 40001
/// (serialization_failure). Serialization failures are automatically retried
/// with exponential backoff (up to MAX_SERIALIZATION_RETRIES attempts).
fn execute_transaction_body(
    schema: &str,
    edn_tx: &str,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let mut attempt: u32 = 0;

    loop {
        attempt += 1;

        match execute_transaction_inner(schema, edn_tx) {
            Ok(result) => {
                // Only invalidate the schema cache and bump the cross-backend
                // generation counter if this transaction touched schema-defining
                // attributes. Pure data writes skip this overhead.
                let store_name = schema_to_store_name(schema);
                if transaction_touched_schema(&result) {
                    crate::cache::invalidate_store_cache(store_name);
                    crate::cache::bump_store_generation(store_name);
                }
                crate::auto_index::after_transact();
                return Ok(result);
            }
            Err(err) => {
                if is_serialization_failure(err.as_ref()) && attempt < MAX_SERIALIZATION_RETRIES {
                    // Exponential backoff: 10ms, 20ms, 40ms, 80ms, 160ms
                    let delay_ms = BASE_RETRY_DELAY_MS * (1u64 << (attempt - 1));

                    // Use pg_sleep for the delay since we're inside SPI.
                    // Savepoint rollback happens automatically on error, so
                    // the next attempt starts with a clean slate.
                    let _ = Spi::run(&format!("SELECT pg_sleep({})", delay_ms as f64 / 1000.0));

                    // Continue to next attempt
                    continue;
                }

                // Not a serialization failure or retries exhausted
                if is_serialization_failure(err.as_ref()) {
                    return Err(MentatError::SerializationFailure {
                        message: format!(
                            "Transaction failed after {} attempts due to concurrent \
                             modifications. The transaction was retried with exponential \
                             backoff but could not be serialized. Original error: {}",
                            attempt, err
                        ),
                        attempt,
                    }
                    .into());
                }

                return Err(err);
            }
        }
    }
}

/// The inner transaction body, called by `execute_transaction_body` which
/// handles retry logic for serialization failures.
fn execute_transaction_inner(
    schema: &str,
    edn_tx: &str,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    // Quote the schema name for safe SQL interpolation
    let qs = store_management::quote_ident(schema);

    // Parse EDN transaction
    let value_and_span = parse::value(edn_tx)?;
    let value = value_and_span.without_spans();

    // Before any ident is resolved or the schema cache read (tx-fn expansion
    // included): the store's key (write_locks.rs). repair_moved_idents holds it
    // exclusive, so a writer waits here, then reloads the cache it made stale
    // (begin_tx_cache_bypass, below).
    // TX_STORE_ID is still None here, so this reads mentat.stores.
    let tx_store_id = get_store_id_from_schema(&qs)?;
    let mut locks = CallLocks::new(tx_store_id, store_use(&value));

    // User-defined transaction functions (issue #325): expand every
    // `[:my/fn & args]` whose head ident carries a `:db/fn` into the tx-data
    // it returns, BEFORE the passes below. The expansion is plain
    // tx-data, so the rest of the transactor (tempids, upserts, built-ins,
    // cardinality) handles it unchanged.
    #[cfg(feature = "script")]
    let value = super::txfn::expand_user_tx_fns(value, &qs, schema_to_store_name(schema))?;

    // Validate it's a vector
    let entities = match value {
        edn::Value::Vector(ref vec) => vec,
        _ => {
            return Err(MentatError::InvalidTransaction {
                message: format!(
                    "Transaction must be a vector of entities, got {}. \
                 Expected EDN like: [[:db/add \"tempid\" :attr \"value\"]]",
                    value_type_name(&value)
                ),
            }
            .into())
        }
    };

    // --- Per-transaction context setup ---
    // (1) Check cache generation once — bypass all subsequent checks within
    //     this transaction (~17,870 round-trips eliminated per typical call).
    // (2) Resolve store_id once — bypasses ~4,032 per-datom lookups.
    // TxContextGuard clears both on drop (success or early-return via `?`).
    let store_name = schema_to_store_name(schema);
    crate::cache::begin_tx_cache_bypass(store_name);
    TX_STORE_ID.with(|f| f.set(Some(tx_store_id)));
    TX_CACHE.with(|c| c.set(Some(crate::cache::get_cache_for_store(store_name))));
    let _tx_ctx_guard = TxContextGuard;
    // --- End per-transaction context setup ---

    let rows = Rows {
        qs: &qs,
        store_id: tx_store_id,
    };
    let mut names = Names::new(&qs);

    // First the schema: attributes and idents the transaction defines are
    // written to <schema>.schema and <schema>.idents, so that the rest of it can
    // use them.
    let schema_change = install_schema(entities, &mut names, &mut locks, &rows)?;

    // Then the data. Planning takes the locks it needs and can find, once it
    // holds them, that what it read is out of date: then it starts over.
    let plan = loop {
        names.clear_lookups();
        let ops = parse_ops(entities, &mut names)?;
        let request = Request {
            ops: &ops,
            lookups: &names.lookups,
            fresh: &names.fresh,
            tempids: &names.tempids,
            ident_upserts: &schema_change.ident_upserts,
        };
        match plan::plan(&request, &mut locks, &rows) {
            Ok(plan) => break plan,
            Err(Stop::Restart) => continue,
            Err(Stop::Fail(e)) => return Err(e),
        }
    };
    schema_change.move_idents(&plan, &rows)?;

    // Every lock is held: only now does the transaction get its id.
    let mut written = write_plan(plan, schema, &rows, &schema_change)?;
    if !names.tx_named {
        written.tempids.remove(TX_TEMPID);
    }
    Ok(report(&written, schema_change.changed()))
}

/// What the transaction as given does to the store as a whole.
fn store_use(value: &edn::Value) -> StoreUse {
    let edn::Value::Vector(entities) = value else {
        return StoreUse::Write;
    };
    // A transaction function can read anything, so a transaction that calls one
    // runs alone, as every transaction does in Datomic (#410).
    if entities.iter().any(calls_tx_fn) {
        return StoreUse::Whole;
    }
    if schema_assertions(entities).is_empty() {
        return StoreUse::Write;
    }
    // Planning can find that a retraction needs the store to itself (plan.rs),
    // but not once a schema change is written.
    let retracts = |entity: &edn::Value| match entity {
        edn::Value::Vector(items) => {
            matches!(items.first(), Some(edn::Value::Keyword(kw)) if kw.name().starts_with("retract"))
        }
        _ => false,
    };
    if entities.iter().any(retracts) {
        StoreUse::Whole
    } else {
        StoreUse::Schema
    }
}

/// Is it a call of a user-defined transaction function? (Or of one that doesn't
/// exist, which fails later.)
#[cfg(feature = "script")]
fn calls_tx_fn(entity: &edn::Value) -> bool {
    mentat_script::txfn::invocation_head(entity).is_some()
}

/// Without the `script` feature there are none.
#[cfg(not(feature = "script"))]
fn calls_tx_fn(_: &edn::Value) -> bool {
    false
}

/// The schema a transaction defines or alters, installed.
#[derive(Default)]
struct SchemaChange {
    builders: BTreeMap<i64, SchemaBuilder>,
    /// Each :db/ident it asserts, with the entity that asserts it.
    ident_claims: Vec<(String, i64)>,
    ident_upserts: BTreeMap<i64, i64>,
    /// The ident the transaction gives itself.
    tx_ident: Option<String>,
}

impl SchemaChange {
    fn changed(&self) -> bool {
        !self.builders.is_empty() || self.tx_ident.is_some()
    }

    /// An ident claimed by an entity that upserted into another through a
    /// :db.unique/identity attribute ({:db/ident :color/new :c/name "sea"}) is
    /// that entity's, with the rest of the map (#415).
    fn move_idents(&self, plan: &Plan, rows: &Rows<'_>) -> Result<(), BoxErr> {
        let mut moved = false;
        for (ident, e) in &self.ident_claims {
            let to = plan.entities.resolve(*e);
            if to == *e || ident_row(ident, rows.qs) == Some(to) {
                continue;
            }
            if self
                .builders
                .get(e)
                .is_some_and(SchemaBuilder::defines_attribute)
            {
                return Err(MentatError::InvalidTransaction {
                    message: format!(
                        "the attribute definition of {ident} upserts into entity {to} through \
                         a :db.unique/identity attribute; define the attribute on its own entity"
                    ),
                }
                .into());
            }
            install_ident(ident, to, rows)?;
            moved = true;
        }
        if moved {
            store_cache().invalidate();
        }
        Ok(())
    }
}

/// Find the schema-defining assertions (:db/ident, :db/valueType, ...) and
/// install the attributes and idents they define.
fn install_schema(
    entities: &[edn::Value],
    names: &mut Names<'_>,
    locks: &mut CallLocks,
    rows: &Rows<'_>,
) -> Result<SchemaChange, BoxErr> {
    let found = schema_assertions(entities);
    if found.is_empty() {
        return Ok(SchemaChange::default());
    }
    // The store's key is held in a mode only one schema change can hold, and the
    // cache was checked after that, so no other can commit now (#413).
    let mut change = loop {
        match schema_change(&found, names, locks, rows) {
            Ok(change) => break change,
            Err(Stop::Restart) => continue,
            Err(Stop::Fail(e)) => return Err(e),
        }
    };
    locks.pin();

    // The transaction has no entid yet: its ident is installed once it does
    // (write_plan). Until then the ident names the placeholder.
    if let Some(b) = change.builders.remove(&TX_PENDING) {
        if b.defines_attribute() {
            return Err(MentatError::InvalidTransaction {
                message: "the transaction (\"datomic.tx\") can't be a schema attribute".to_string(),
            }
            .into());
        }
        if let Some(ident) = &b.ident {
            if let Some(holder) = ident_holders(&[ident], rows)?[0] {
                return Err(ident_taken(ident, holder, TX_PENDING).into());
            }
            TX_RENAMED.with(|r| r.borrow_mut().insert(ident.clone(), TX_PENDING));
        }
        change.tx_ident = b.ident;
    }
    install_schema_attributes(&change.builders, rows)?;
    Ok(change)
}

/// The entity of a schema-defining assertion: as given, or of the map without a
/// :db/id at this position.
enum SchemaEntity<'v> {
    Given(&'v edn::Value),
    Anonymous(usize),
}

/// The schema-defining attribute an attribute place names. Read off the text: the
/// built-in idents are fixed, and this runs before any lock that lets others be
/// resolved.
fn schema_attribute(attr: &edn::Value) -> Option<i64> {
    use bootstrap_entids::*;
    match attr {
        edn::Value::Integer(i) => Some(*i).filter(|a| (DB_IDENT..=DB_IS_COMPONENT).contains(a)),
        edn::Value::Keyword(kw) if kw.namespace() == Some("db") => match kw.name() {
            "ident" => Some(DB_IDENT),
            "valueType" => Some(DB_VALUE_TYPE),
            "cardinality" => Some(DB_CARDINALITY),
            "unique" => Some(DB_UNIQUE),
            "index" => Some(DB_INDEX),
            "fulltext" => Some(DB_FULLTEXT),
            "component" => Some(DB_COMPONENT),
            "noHistory" => Some(DB_NO_HISTORY),
            "isComponent" => Some(DB_IS_COMPONENT),
            _ => None,
        },
        _ => None,
    }
}

/// The transaction's assertions of schema-defining attributes, in order.
fn schema_assertions(entities: &[edn::Value]) -> Vec<(SchemaEntity<'_>, i64, &edn::Value)> {
    let mut found = Vec::new();
    for (i, entity) in entities.iter().enumerate() {
        match entity {
            edn::Value::Vector(items) if items.len() >= 4 => {
                let is_add = matches!(&items[0], edn::Value::Keyword(kw) if kw.name() == "add");
                if let Some(a) = schema_attribute(&items[2]).filter(|_| is_add) {
                    found.push((SchemaEntity::Given(&items[1]), a, &items[3]));
                }
            }
            edn::Value::Map(map) => {
                let id = map.get(&edn::Value::Keyword(edn::symbols::Keyword::namespaced(
                    "db", "id",
                )));
                for (attr, value) in map {
                    if let Some(a) = schema_attribute(attr) {
                        let entity = id.map_or(SchemaEntity::Anonymous(i), SchemaEntity::Given);
                        found.push((entity, a, value));
                    }
                }
            }
            _ => {}
        }
    }
    found
}

/// Resolve the entities of the schema-defining assertions, and lock the
/// attributes whose existing data the change can violate.
fn schema_change(
    found: &[(SchemaEntity<'_>, i64, &edn::Value)],
    names: &mut Names<'_>,
    locks: &mut CallLocks,
    rows: &Rows<'_>,
) -> Result<SchemaChange, Stop> {
    names.clear_lookups();
    let mut places = Vec::with_capacity(found.len());
    for (entity, _, _) in found {
        places.push(match entity {
            SchemaEntity::Anonymous(i) => names.anonymous(*i)?,
            SchemaEntity::Given(place) => resolve_entity_place(place, names)?,
        });
    }
    for (a, v) in &names.lookups {
        locks.want_lookup(*a, v.type_tag(), &typed_value_key_bytes(v));
    }
    locks.ensure()?;
    let looked_up = plan::resolve_lookups(&names.lookups, rows)?;

    let mut change = SchemaChange::default();
    for ((_, a, value), place) in found.iter().zip(places) {
        let e = looked_up.get(&place).copied().unwrap_or(place);
        collect_schema_assertion(e, *a, value, &mut change.builders);
        claim_ident(e, *a, value, &mut change.ident_claims);
    }

    // :db/ident is :db.unique/identity (#415): a new entity of this transaction
    // that names an existing ident is that ident's entity, and two that name one
    // new ident are one entity. No other schema change is running, so the
    // idents read here are the committed ones. The datoms follow in plan.rs.
    change.ident_upserts = resolve_ident_upserts(&change.ident_claims, &names.fresh, rows)?;
    for (from, to) in &change.ident_upserts {
        if let Some(b) = change.builders.remove(from) {
            change.builders.entry(*to).or_default().merge(b);
        }
    }

    // An alteration that existing data can violate (many -> one, adding
    // :db/unique) checks that data: it locks the attribute exclusively first, so
    // no writer of it is in flight or can start until this transaction ends
    // (#376). one -> many too: which keys a writer of the attribute takes depends
    // on its cardinality.
    for (&entid, b) in &change.builders {
        let altered = store_cache().get_attribute(entid).is_some_and(|old| {
            b.cardinality
                .as_ref()
                .is_some_and(|c| *c != old.cardinality)
                || (old.unique_constraint.is_none() && b.unique.is_some())
        });
        if altered {
            locks.want_alteration(entid);
        }
    }
    locks.ensure()?;
    Ok(change)
}

/// The transaction's operations, with idents and tempids resolved. Every ident
/// is resolvable now, including the ones this transaction defines.
fn parse_ops(entities: &[edn::Value], names: &mut Names<'_>) -> Result<Vec<Op>, BoxErr> {
    let mut ops: Vec<Op> = Vec::new();

    for (entity_idx, entity_value) in entities.iter().enumerate() {
        match entity_value {
            // Handle built-in transaction functions via the dispatch framework.
            // Recognized functions: :db.fn/cas, :db/cas, :db.fn/retractEntity,
            // :db/retractEntity, :retractEntity
            edn::Value::Vector(ref entity_vec)
                if entity_vec.len() >= 2
                    && matches!(&entity_vec[0], edn::Value::Keyword(kw) if recognize_tx_fn(kw).is_some()) =>
            {
                let kw = match &entity_vec[0] {
                    edn::Value::Keyword(kw) => kw,
                    _ => continue, // unreachable due to guard
                };
                let tx_fn = match recognize_tx_fn(kw) {
                    Some(f) => f,
                    None => continue, // unreachable due to guard
                };

                match tx_fn {
                    BuiltinTxFn::RetractEntity => {
                        if entity_vec.len() != 2 {
                            return Err(MentatError::InvalidTransaction {
                                message: format!(
                                    ":db.fn/retractEntity requires exactly 1 argument (entity-id), \
                                     got {}. Format: [:db.fn/retractEntity entity-id]",
                                    entity_vec.len() - 1
                                ),
                            }
                            .into());
                        }
                        let e = resolve_entity_place(&entity_vec[1], names)?;
                        if e == TX_PENDING {
                            return Err(MentatError::InvalidTransaction {
                                message: ":db/retractEntity cannot retract the transaction \
                                          being committed"
                                    .to_string(),
                            }
                            .into());
                        }
                        ops.push(Op::RetractEntity(e));
                    }
                    BuiltinTxFn::Cas => {
                        if entity_vec.len() != 5 {
                            return Err(MentatError::InvalidTransaction {
                                message: format!(
                                    ":db.fn/cas requires exactly 4 arguments \
                                     (entity attr old-value new-value), got {}. \
                                     Format: [:db.fn/cas e a old-val new-val]",
                                    entity_vec.len() - 1
                                ),
                            }
                            .into());
                        }
                        let e = resolve_entity_place(&entity_vec[1], names)?;
                        let a = resolve_attribute(&entity_vec[2])?;
                        ops.extend(cas_ops(e, a, &entity_vec[3], &entity_vec[4], names)?);
                    }
                }
            }
            // Handle :db/add and :db/retract - format: [:db/add e a v] or [:db/retract e a v]
            edn::Value::Vector(ref entity_vec) if entity_vec.len() >= 4 => {
                let op = match &entity_vec[0] {
                    edn::Value::Keyword(kw) if kw.name() == "add" => OpType::Add,
                    edn::Value::Keyword(kw) if kw.name() == "retract" => OpType::Retract,
                    // Fail loud: a vector that begins with a keyword but is not a
                    // recognized operation (e.g. [:db/invalid ...]) is an unknown
                    // transaction operation, not silently-skippable data.
                    edn::Value::Keyword(kw) => {
                        return Err(MentatError::InvalidTransaction {
                            message: format!(
                                "unknown transaction operation '{}'. Expected one of \
                                 :db/add, :db/retract, :db/cas, :db.fn/cas, \
                                 :db/retractEntity, :db.fn/retractEntity.",
                                kw
                            ),
                        }
                        .into());
                    }
                    _ => continue,
                };

                let e = resolve_entity_place(&entity_vec[1], names)?;
                let a = resolve_attribute(&entity_vec[2])?;
                let added = matches!(op, OpType::Add);
                // List form takes one value (Datomic's grammar), so on a ref attribute a
                // vector is a lookup ref under any :db/unique attribute, never a list (#152).
                let values = if lookup_value_type(a).as_deref() == Some("ref") {
                    vec![&entity_vec[3]]
                } else {
                    exploded_values(a, &entity_vec[3])
                };
                for value in values {
                    let v = encode_attr_value(a, value, names)?;
                    ops.push(Op::Write(PendingDatom { e, a, v, added }));
                }
            }
            edn::Value::Map(ref map) => {
                let e = if let Some(id_val) = map.get(&edn::Value::Keyword(
                    edn::symbols::Keyword::namespaced("db", "id"),
                )) {
                    resolve_entity_place(id_val, names)?
                } else {
                    names.anonymous(entity_idx)?
                };

                for (attr_key, attr_value) in map {
                    if let edn::Value::Keyword(kw) = attr_key {
                        if is_db_id(kw) {
                            continue;
                        }
                    }

                    let a = resolve_attribute(attr_key)?;
                    for value in exploded_values(a, attr_value) {
                        let v = encode_attr_value(a, value, names)?;
                        ops.push(Op::Write(PendingDatom {
                            e,
                            a,
                            v,
                            added: true,
                        }));
                    }
                }
            }
            // Fail loud: a vector beginning with a keyword that reached here
            // matched none of the operation arms above (too few elements, e.g.
            // [:db/add] or [:db/add "e"]). Such an assertion is malformed
            // rather than silently-skippable data.
            edn::Value::Vector(ref entity_vec)
                if matches!(entity_vec.first(), Some(edn::Value::Keyword(_))) =>
            {
                let kw = match entity_vec.first() {
                    Some(edn::Value::Keyword(kw)) => kw,
                    _ => unreachable!("guard guarantees leading keyword"),
                };
                return Err(MentatError::InvalidTransaction {
                    message: format!(
                        "malformed assertion starting with '{}': got {} element(s). \
                         Expected [:db/add e a v] or [:db/retract e a v] (4 elements), \
                         [:db/cas e a old new] (5 elements), or \
                         [:db/retractEntity e] (2 elements).",
                        kw,
                        entity_vec.len()
                    ),
                }
                .into());
            }
            _ => {}
        }
    }
    Ok(ops)
}

/// The transaction report, as in Datomic: the database before and after it, the
/// datoms it changed (with the retraction a cardinality-one replacement implies,
/// without no-op re-assertions), and its tempids' entids.
fn report(written: &Written, schema_changed: bool) -> String {
    let tempids: Vec<String> = written
        .tempids
        .iter()
        .map(|(name, e)| format!("\"{name}\":{e}"))
        .collect();
    let tx_data: Vec<String> = written
        .changes
        .iter()
        .map(|c| {
            format!(
                "[{},{},{},{},{}]",
                c.e,
                c.a,
                format_typed_value_for_json(&c.v),
                written.tx,
                c.added
            )
        })
        .collect();
    // Not counting the :db/txInstant datom.
    let asserted = written.changes.iter().filter(|c| c.added).count() - 1;
    let retracted = written.changes.iter().filter(|c| !c.added).count();
    format!(
        "{{\"db-before\":{{\"basis-t\":{}}},\"db-after\":{{\"basis-t\":{}}},\"tx-data\":[{}],\
         \"tempids\":{{{}}},\"schema_changed\":{schema_changed},\
         \"datoms_asserted\":{asserted},\"datoms_retracted\":{retracted}}}",
        written.basis,
        written.tx,
        tx_data.join(","),
        tempids.join(",")
    )
}

/// What a transaction did.
struct Written {
    /// The latest transaction before it.
    basis: i64,
    tx: i64,
    /// Its :db/txInstant datom, then the datoms it changed.
    changes: Vec<Change>,
    tempids: BTreeMap<String, i64>,
}

/// Give the transaction its id and write what it changes.
fn write_plan(
    plan: Plan,
    schema: &str,
    rows: &Rows<'_>,
    schema_change: &SchemaChange,
) -> Result<Written, BoxErr> {
    let Plan {
        mut changes,
        forget_pairs,
        forget_datoms,
        mut tempids,
        entities: _,
    } = plan;
    // An explicit :db/txInstant on the transaction is its time.
    let is_instant = |c: &Change| c.e == TX_PENDING && c.a == bootstrap_entids::DB_TX_INSTANT;
    let explicit = changes.iter().find(|c| is_instant(c)).map(|c| c.v.clone());
    changes.retain(|c| !is_instant(c));
    let explicit = match explicit {
        Some(TypedValue::Instant(micros)) => Some(micros),
        _ => None,
    };
    let (basis, tx, instant) = record_transaction(rows, explicit)?;
    // For a subscription token's "tx" (#379): transaction-local, so a later
    // transaction never sees it; keyed by schema, since every store's tx
    // sequence uses the same band.
    Spi::run_with_args(
        "SELECT pg_catalog.set_config('mentat.current_tx', $1, true)",
        &[format!("{schema}:{tx}").into()],
    )?;
    if let Some(ident) = &schema_change.tx_ident {
        install_ident(ident, tx, rows)?;
        store_cache().invalidate();
    }

    // The :db/txInstant datom comes first, as in Datomic.
    changes.insert(
        0,
        Change {
            e: tx,
            a: bootstrap_entids::DB_TX_INSTANT,
            v: TypedValue::Instant(instant),
            added: true,
            logged: true,
        },
    );
    for c in &mut changes {
        if c.e == TX_PENDING {
            c.e = tx;
        }
        if c.v == TypedValue::Ref(TX_PENDING) {
            c.v = TypedValue::Ref(tx);
        }
    }

    by_index(|| {
        // A :db/noHistory attribute keeps only its current value in the log.
        let mut forget: BTreeMap<&str, Vec<(i64, i64)>> = BTreeMap::new();
        for (pair, value_type) in &forget_pairs {
            forget.entry(value_type).or_default().push(*pair);
        }
        for (value_type, pairs) in forget {
            rows.forget(value_type, &pairs)?;
        }
        let datoms: Vec<Datom<'_>> = forget_datoms.iter().map(|(e, a, v)| (*e, *a, v)).collect();
        rows.delete_log(&datoms)?;

        let logged: Vec<(Datom<'_>, bool)> = changes
            .iter()
            .filter(|c| c.logged)
            .map(|c| ((c.e, c.a, &c.v), c.added))
            .collect();
        rows.append(&logged, tx)?;
        let current = |added: bool| -> Vec<Datom<'_>> {
            changes
                .iter()
                .filter(|c| c.added == added)
                .map(|c| (c.e, c.a, &c.v))
                .collect()
        };
        rows.delete_current(&current(false))?;
        rows.add_current(&current(true), tx)
    })?;

    let fulltext: Vec<String> = changes
        .iter()
        .filter(|c| c.added && is_fulltext_attribute(c.a))
        .filter_map(|c| match &c.v {
            TypedValue::Text(s) => Some(s.clone()),
            _ => None,
        })
        .collect();
    if !fulltext.is_empty() {
        Spi::run_with_args(
            &format!(
                "INSERT INTO {}.fulltext (text_value) SELECT pg_catalog.unnest($1)",
                rows.qs
            ),
            &[fulltext.into()],
        )?;
    }

    // One zero-row statement through the store's `datoms` view, now that every
    // datom is written: it fires the view's statement triggers (subscriptions,
    // on-write materialized views) once, on the transaction's own data.
    Spi::run(&format!(
        "INSERT INTO {}.datoms (e, a, value_type_tag, tx, added) \
         SELECT 0, 0, 0::SMALLINT, 0, true WHERE false",
        rows.qs
    ))?;
    if let Some(e) = tempids.get_mut(TX_TEMPID) {
        *e = tx;
    }
    Ok(Written {
        basis,
        tx,
        changes,
        tempids,
    })
}

/// Collect schema-defining assertions for an entity.
///
/// When an assertion targets a built-in schema attribute (:db/ident, :db/valueType, etc.),
/// record the value in the SchemaBuilder for that entity so we can install the attribute
/// definition before inserting datoms.
/// Returns true if `kw` is the `:db/id` pseudo-attribute used to bind a
/// tempid to an entity inside a map-form entity.
///
/// EDN parses `:db/id` as `Keyword::namespaced("db", "id")`. Older code in
/// this file compared `kw.name() == "db/id"` and looked up the map with
/// `Keyword::plain("db/id")` — both of those silently fail for the parsed
/// keyword (namespace="db", name="id"), so `:db/id` was being treated as
/// an unknown user attribute. That broke every `{:db/id ... :foo 1}`
/// map-form transaction. Always go through this helper.
#[inline]
fn is_db_id(kw: &edn::symbols::Keyword) -> bool {
    kw.namespace() == Some("db") && kw.name() == "id"
}

/// Record that entity `e` asserts `[e :db/ident value]`.
fn claim_ident(e: i64, a: i64, value: &edn::Value, claims: &mut Vec<(String, i64)>) {
    if a == bootstrap_entids::DB_IDENT {
        if let edn::Value::Keyword(kw) = value {
            claims.push((format!("{kw}"), e));
        }
    }
}

/// The entity that holds each ident in the store, if any: the one with a live
/// `:db/ident` datom for it. A bootstrap ident (entid < 100) is held by its
/// `idents` row, as a named store has no datoms for them. A row with no datom
/// is an ident retracted from its entity (or a row the #415 bug moved), which
/// no entity holds.
fn ident_holders(idents: &[&str], rows: &Rows<'_>) -> Result<Vec<Option<i64>>, BoxErr> {
    let stored: Vec<TypedValue> = idents
        .iter()
        .map(|i| TypedValue::Keyword(i.trim_start_matches(':').to_string()))
        .collect();
    let keys: Vec<(i64, &TypedValue)> = stored
        .iter()
        .map(|v| (bootstrap_entids::DB_IDENT, v))
        .collect();
    let mut holders = by_index(|| rows.holders(&keys))?;
    for (ident, holder) in idents.iter().zip(&mut holders) {
        *holder = holder.or_else(|| store_cache().resolve_ident(ident).filter(|&e| e < 100));
    }
    Ok(holders)
}

/// The entid `<schema>.idents` maps `ident` to.
fn ident_row(ident: &str, schema: &str) -> Option<i64> {
    Spi::get_one_with_args::<i64>(
        &format!("SELECT entid FROM {schema}.idents WHERE ident = $1"),
        &[DatumWithOid::from(ident)],
    )
    .ok()
    .flatten()
}

/// Does entity `e` have a live datom, as entity, attribute or ref value?
fn entity_in_use(e: i64, rows: &Rows<'_>) -> Result<bool, BoxErr> {
    let Rows {
        qs: schema,
        store_id,
    } = *rows;
    let tables = [
        "ref", "boolean", "long", "double", "instant", "text", "keyword", "uuid", "bytes",
    ];
    let mut arms: Vec<String> = tables
        .iter()
        .map(|t| {
            format!("SELECT 1 FROM {schema}.current_{t} WHERE store_id = $1 AND (e = $2 OR a = $2)")
        })
        .collect();
    arms.push(format!(
        "SELECT 1 FROM {schema}.current_ref WHERE store_id = $1 AND v = $2"
    ));
    let sql = format!("SELECT EXISTS ({})", arms.join(" UNION ALL "));
    let args = [DatumWithOid::from(store_id), DatumWithOid::from(e)];
    Ok(Spi::get_one_with_args::<bool>(&sql, &args)?.unwrap_or(false))
}

fn ident_taken(ident: &str, holder: i64, entid: i64) -> MentatError {
    MentatError::InvalidTransaction {
        message: format!(
            "{ident} is the :db/ident of entity {holder}; entity {} can't also have it \
             (:db/ident is :db.unique/identity). To move it, retract it in an earlier \
             transaction: [:db/retract {holder} :db/ident {ident}].",
            error::entity_name(entid)
        ),
    }
}

/// Point `ident` at `entid` in `<schema>.idents`, which maps each ident to one
/// entity and each entity to one ident. An ident never moves silently (#415):
/// if another entity holds it, this is a unique conflict. Its row moves when
/// no entity holds it (retracted from its entity earlier), or when `entid`
/// holds it and the row is one the #415 bug moved to an entity with no data.
/// An entity that had another ident is renamed (Datomic's rename: assert the
/// new ident on the same entity), an attribute's schema row with it.
fn install_ident(ident: &str, entid: i64, rows: &Rows<'_>) -> Result<(), BoxErr> {
    let schema = rows.qs;
    let Some(old) = ident_row(ident, schema) else {
        return write_ident(ident, entid, schema);
    };
    if old == entid {
        return Ok(());
    }
    let holder = ident_holders(&[ident], rows)?[0];
    if let Some(h) = holder.filter(|&h| h != entid) {
        return Err(ident_taken(ident, h, entid).into());
    }
    if holder == Some(entid) && entity_in_use(old, rows)? {
        let store = schema_to_store_name(schema);
        return Err(MentatError::InvalidTransaction {
            message: format!(
                "{ident} is the :db/ident of entity {entid}, but the store's idents table \
                 maps it to entity {old}, which has data (moved by pg_mentat 1.18.0 or \
                 earlier, issue #415). See SELECT * FROM mentat.moved_idents('{store}') and \
                 mentat.repair_moved_idents('{store}')."
            ),
        }
        .into());
    }
    write_ident(ident, entid, schema)
}

fn write_ident(
    ident: &str,
    entid: i64,
    schema: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let args = [DatumWithOid::from(ident), DatumWithOid::from(entid)];
    // An entity's other ident is removed (a rename); the old one still names
    // it for the rest of this transaction.
    if let Some(old) = Spi::get_one_with_args::<String>(
        &format!(
            "WITH d AS (DELETE FROM {schema}.idents WHERE entid = $2 AND ident <> $1 \
             RETURNING ident) SELECT min(ident) FROM d"
        ),
        &args,
    )? {
        TX_RENAMED.with(|r| r.borrow_mut().insert(old, entid));
    }
    Spi::run_with_args(
        &format!(
            "INSERT INTO {schema}.idents (ident, entid) VALUES ($1, $2) \
             ON CONFLICT (ident) DO UPDATE SET entid = EXCLUDED.entid"
        ),
        &args,
    )?;
    Spi::run_with_args(
        &format!("UPDATE {schema}.schema SET ident = $1 WHERE entid = $2 AND ident <> $1"),
        &args,
    )?;
    Ok(())
}

/// Upsert on :db/ident, as on the embedded engine and in Datomic (#415). An
/// entity this transaction allocated (`fresh`: a tempid, or a map without
/// :db/id) that asserts an ident is the entity holding that ident, if one does;
/// else the transaction's explicit entid asserting it; else the first fresh
/// entity asserting it. Returns the remapping (allocated entid -> entid); the
/// datoms follow it, and the :db.unique/identity upsert step then finds them
/// on the right entity. An explicit entid is never remapped: if it asserts an
/// ident another entity holds, installing the ident fails.
fn resolve_ident_upserts(
    claims: &[(String, i64)],
    fresh: &HashSet<i64>,
    rows: &Rows<'_>,
) -> Result<BTreeMap<i64, i64>, BoxErr> {
    let idents: Vec<&str> = claims.iter().map(|(ident, _)| ident.as_str()).collect();
    let mut owner: HashMap<&str, i64> = idents
        .iter()
        .zip(ident_holders(&idents, rows)?)
        .filter_map(|(&ident, holder)| Some((ident, holder?)))
        .collect();
    for (ident, e) in claims.iter().filter(|(_, e)| !fresh.contains(e)) {
        owner.entry(ident.as_str()).or_insert(*e);
    }
    let mut remaps: BTreeMap<i64, i64> = BTreeMap::new();
    for (ident, e) in claims.iter().filter(|(_, e)| fresh.contains(e)) {
        let target = *owner.entry(ident.as_str()).or_insert(*e);
        match remaps.get(e) {
            Some(&t) if t != target => {
                return Err(MentatError::InvalidTransaction {
                    message: format!(
                        "Conflicting upsert: entity {e} names {ident}, the :db/ident of \
                         entity {target}, and an ident of entity {t}"
                    ),
                }
                .into())
            }
            Some(_) => {}
            None if target != *e => {
                remaps.insert(*e, target);
            }
            None => {}
        }
    }
    Ok(remaps)
}

fn collect_schema_assertion(
    entity_id: i64,
    attr_entid: i64,
    value: &edn::Value,
    builders: &mut BTreeMap<i64, SchemaBuilder>,
) {
    match attr_entid {
        bootstrap_entids::DB_IDENT => {
            if let edn::Value::Keyword(kw) = value {
                let ident_str = format!("{}", kw);
                builders.entry(entity_id).or_default().ident = Some(ident_str);
            }
        }
        bootstrap_entids::DB_VALUE_TYPE => {
            if let edn::Value::Keyword(kw) = value {
                if let Some(vt) = keyword_to_value_type(kw) {
                    builders.entry(entity_id).or_default().value_type = Some(vt.to_string());
                }
            }
        }
        bootstrap_entids::DB_CARDINALITY => {
            if let edn::Value::Keyword(kw) = value {
                if let Some(ct) = keyword_to_cardinality(kw) {
                    builders.entry(entity_id).or_default().cardinality = Some(ct.to_string());
                }
            }
        }
        bootstrap_entids::DB_UNIQUE => {
            if let edn::Value::Keyword(kw) = value {
                if let Some(ut) = keyword_to_unique(kw) {
                    builders.entry(entity_id).or_default().unique = Some(ut.to_string());
                }
            }
        }
        bootstrap_entids::DB_INDEX => {
            if let edn::Value::Boolean(b) = value {
                builders.entry(entity_id).or_default().indexed = Some(*b);
            }
        }
        bootstrap_entids::DB_FULLTEXT => {
            if let edn::Value::Boolean(b) = value {
                builders.entry(entity_id).or_default().fulltext = Some(*b);
            }
        }
        bootstrap_entids::DB_COMPONENT | bootstrap_entids::DB_IS_COMPONENT => {
            if let edn::Value::Boolean(b) = value {
                builders.entry(entity_id).or_default().component = Some(*b);
            }
        }
        bootstrap_entids::DB_NO_HISTORY => {
            if let edn::Value::Boolean(b) = value {
                builders.entry(entity_id).or_default().no_history = Some(*b);
            }
        }
        _ => {}
    }
}

/// Install new schema attributes into the store's schema and idents tables.
///
/// For each entity that asserts attribute properties, insert or update a row
/// in <schema>.schema and <schema>.idents. A new attribute needs :db/ident,
/// :db/valueType and :db/cardinality; an existing one keeps what is not
/// asserted. This must happen before datoms are
/// inserted so that foreign key constraints on datoms.a are satisfied.
///
/// The `schema` parameter is the quoted PostgreSQL schema name.
fn install_schema_attributes(
    builders: &BTreeMap<i64, SchemaBuilder>,
    rows: &Rows<'_>,
) -> Result<(), BoxErr> {
    let schema = rows.qs;
    let cache = store_cache();
    for (&entid, builder) in builders {
        // An entity is an ATTRIBUTE definition if it asserts any attribute
        // property. A bare :db/ident is just naming an entity (e.g. an enum
        // value like :status/open, or a partition) -- a legitimate Datomic
        // pattern, NOT an incomplete attribute. For those we install the
        // ident mapping and move on.
        let is_attribute_definition = builder.defines_attribute();
        // The schema as it was before this transaction: an attribute that
        // already exists is being altered, and keeps what this transaction
        // does not change (#286). Its ident may come from an earlier one.
        let existing = cache.get_attribute(entid);

        let ident = match builder.ident.clone().or_else(|| cache.get_ident(entid)) {
            Some(i) => i,
            None => {
                if is_attribute_definition {
                    return Err(MentatError::InvalidTransaction {
                        message: format!(
                            "incomplete schema attribute definition (entity {}): \
                             missing :db/ident. A schema attribute requires \
                             :db/ident, :db/valueType, and :db/cardinality.",
                            entid
                        ),
                    }
                    .into());
                }
                // No ident and not an attribute def -> nothing to install.
                continue;
            }
        };

        // A bare :db/ident (no attribute property): install the ident-only
        // mapping for the named entity and skip attribute-column handling.
        if !is_attribute_definition {
            install_ident(&ident, entid, rows)?;
            continue;
        }

        let missing = |what: &str| -> Box<dyn std::error::Error + Send + Sync> {
            MentatError::InvalidTransaction {
                message: format!(
                    "incomplete schema attribute definition for '{}': \
                     missing {}. A schema attribute requires \
                     :db/ident, :db/valueType, and :db/cardinality.",
                    ident, what
                ),
            }
            .into()
        };
        // As on the embedded engine: an existing attribute's type and
        // fulltext flag cannot change (re-asserting the same value is fine).
        if let Some(a) = &existing {
            let changed = builder
                .value_type
                .as_ref()
                .is_some_and(|vt| *vt != a.value_type)
                || builder.fulltext.is_some_and(|f| f != a.fulltext);
            if changed {
                return Err(MentatError::InvalidTransaction {
                    message: format!(
                        "Schema alteration for existing attribute {} is not valid: \
                         :db/valueType and :db/fulltext cannot change.",
                        ident
                    ),
                }
                .into());
            }
        }
        let value_type = match (&builder.value_type, &existing) {
            (Some(vt), _) => vt.clone(),
            (None, Some(a)) => a.value_type.clone(),
            (None, None) => return Err(missing(":db/valueType")),
        };
        let cardinality = match (&builder.cardinality, &existing) {
            (Some(c), _) => c.clone(),
            (None, Some(a)) => a.cardinality.clone(),
            (None, None) => return Err(missing(":db/cardinality")),
        };
        let old = existing.as_ref();
        let unique = builder
            .unique
            .clone()
            .or_else(|| old.and_then(|a| a.unique_constraint.clone()));
        let indexed = builder.indexed.or(old.map(|a| a.indexed)).unwrap_or(false);
        let fulltext = builder
            .fulltext
            .or(old.map(|a| a.fulltext))
            .unwrap_or(false);
        let component = builder
            .component
            .or(old.map(|a| a.component))
            .unwrap_or(false);
        let no_history = builder
            .no_history
            .or(old.map(|a| a.no_history))
            .unwrap_or(false);

        // As on the embedded engine (update_metadata): an alteration the existing data
        // violates is rejected, so a cardinality-one attribute never holds two values and a
        // unique one never holds a value twice.
        if let Some(a) = old {
            // value_type is a schema enum label; "string" values live in current_text.
            let table = match value_type.as_str() {
                "string" => "current_text".to_string(),
                vt => format!("current_{vt}"),
            };
            // Does some (e) or (v) group of this attribute's live datoms hold two rows?
            let violated = |group_by: &str| {
                let sql = format!(
                    "SELECT EXISTS(SELECT 1 FROM {schema}.{table} WHERE store_id = $1 AND a = $2 \
                     GROUP BY {group_by} HAVING count(*) > 1)"
                );
                let args = [DatumWithOid::from(rows.store_id), DatumWithOid::from(entid)];
                Spi::get_one_with_args::<bool>(&sql, &args).map(|b| b.unwrap_or(false))
            };
            let cannot = |what: &str| -> Box<dyn std::error::Error + Send + Sync> {
                MentatError::InvalidTransaction {
                    message: format!("Cannot alter schema attribute {ident} to be {what}"),
                }
                .into()
            };
            if a.cardinality == "many" && cardinality == "one" && violated("e")? {
                return Err(cannot(":db.cardinality/one"));
            }
            if a.unique_constraint.is_none() {
                if let Some(u) = &unique {
                    if violated("v")? {
                        return Err(cannot(&format!(":db.unique/{u}")));
                    }
                }
            }
        }

        // Insert into idents (keyword -> entid mapping)
        install_ident(&ident, entid, rows)?;

        // Build the unique_constraint DatumWithOid: either a text value or NULL.
        let unique_datum = match &unique {
            Some(u) => DatumWithOid::from(u.as_str()),
            None => DatumWithOid::null::<String>(),
        };

        // Insert into schema with all attribute properties.
        // Cast text parameters to the correct PostgreSQL enum types.
        // Note: enum types (mentat.value_type etc.) live in the mentat schema
        // and are shared across all stores.
        Spi::run_with_args(
            &format!(
                "INSERT INTO {schema}.schema \
                    (entid, ident, value_type, cardinality, unique_constraint, \
                     indexed, fulltext, component, no_history) \
                 VALUES ($1, $2, $3::mentat.value_type, $4::mentat.cardinality_type, \
                         $5::mentat.unique_type, $6, $7, $8, $9) \
                 ON CONFLICT (entid) DO UPDATE SET \
                    ident = EXCLUDED.ident, \
                    value_type = EXCLUDED.value_type, \
                    cardinality = EXCLUDED.cardinality, \
                    unique_constraint = EXCLUDED.unique_constraint, \
                    indexed = EXCLUDED.indexed, \
                    fulltext = EXCLUDED.fulltext, \
                    component = EXCLUDED.component, \
                    no_history = EXCLUDED.no_history",
                schema = schema
            ),
            &[
                DatumWithOid::from(entid),
                DatumWithOid::from(ident.as_str()),
                DatumWithOid::from(value_type.as_str()),
                DatumWithOid::from(cardinality.as_str()),
                unique_datum,
                DatumWithOid::from(indexed),
                DatumWithOid::from(fulltext),
                DatumWithOid::from(component),
                DatumWithOid::from(no_history),
            ],
        )?;
    }

    // Invalidate schema cache after schema changes
    store_cache().invalidate();

    // Invalidate prepared statement cache since schema changes may
    // alter query plans (e.g., new attributes change subquery results).
    crate::functions::query::clear_stmt_cache();

    Ok(())
}

/// Resolve entity place (entid, tempid, ident, or lookup ref)
///
/// Supports:
///   - Integer: direct entity ID
///   - Text: tempid string (allocate or reuse)
///   - Keyword: resolve ident to entity ID
///   - Vector (2 elements): lookup ref like `[:person/email "alice@example.com"]`
///     The attribute must have a unique constraint (:db.unique/identity or :db.unique/value).
///     It gives a placeholder, which plan.rs resolves.
fn resolve_entity_place(value: &edn::Value, names: &mut Names<'_>) -> Result<i64, BoxErr> {
    match value {
        // Not a tempid, as in older Datomic code, and no entity has one. (The
        // placeholders of this transaction's own entities are negative.)
        edn::Value::Integer(i) if *i < 0 => Err(MentatError::InvalidEntityPlace {
            got_type: "negative integer (a tempid is a string)".to_string(),
            got_value: i.to_string(),
        }
        .into()),
        edn::Value::Integer(i) => Ok(*i),
        edn::Value::Text(s) => names.tempid(s),
        edn::Value::Keyword(kw) => {
            // Resolve keyword ident using cache (works for all stores since the
            // cache is populated from the store's schema/idents tables).
            let ident_str = format!("{}", kw);
            // Try the cache first, then fall back to direct DB lookup in the
            // store's idents table.
            let entid = resolve_ident(&ident_str)
                .or_else(|| {
                    Spi::get_one_with_args::<i64>(
                        &format!("SELECT entid FROM {}.idents WHERE ident = $1", names.qs),
                        &[DatumWithOid::from(ident_str.as_str())],
                    )
                    .ok()
                    .flatten()
                })
                .ok_or_else(|| MentatError::EntityNotFound {
                    ident: ident_str.clone(),
                    message: "Ensure this ident was previously defined via edn_t with :db/ident."
                        .to_string(),
                })?;
            Ok(entid)
        }
        edn::Value::Vector(ref vec) if vec.len() == 2 => {
            // Lookup ref: [:attribute value]
            // Example: [:person/email "alice@example.com"]
            match &vec[0] {
                edn::Value::Keyword(_) => {}
                other => {
                    return Err(MentatError::InvalidEntityPlace {
                        got_type: value_type_name(other).to_string(),
                        got_value: format!(
                            "Lookup ref first element must be a keyword attribute, got {}",
                            other
                        ),
                    }
                    .into())
                }
            }

            let a = resolve_attribute(&vec[0])?;

            // Validate the attribute has a unique constraint
            let attr_ident_display = store_cache()
                .get_ident(a)
                .unwrap_or_else(|| format!("entid:{}", a));
            let attr_info = lookup_attribute_info(a).ok_or_else(
                || -> Box<dyn std::error::Error + Send + Sync> {
                    error::attribute_not_found(&attr_ident_display, store_cache().db_schema())
                        .into()
                },
            )?;
            if attr_info.unique_constraint.is_none() {
                return Err(MentatError::LookupRefRequiresUnique {
                    attr: attr_ident_display,
                }
                .into());
            }

            // Resolved under the value's lock (plan.rs).
            let v = encode_value(&vec[1])?;
            Ok(names.lookup(a, v))
        }
        other => Err(MentatError::InvalidEntityPlace {
            got_type: value_type_name(other).to_string(),
            got_value: other.to_string(),
        }
        .into()),
    }
}

/// Resolve attribute (entid or ident) using cache. Errors if the ident is not found.
fn resolve_attribute(value: &edn::Value) -> Result<i64, Box<dyn std::error::Error + Send + Sync>> {
    match value {
        edn::Value::Integer(i) => Ok(*i),
        edn::Value::Keyword(kw) => {
            // Use Display format (:namespace/name) to match schema ident storage
            let ident_str = format!("{}", kw);
            resolve_ident(&ident_str).ok_or_else(|| -> Box<dyn std::error::Error + Send + Sync> {
                error::attribute_not_found(&ident_str, store_cache().db_schema()).into()
            })
        }
        other => Err(MentatError::InvalidAttribute {
            got_type: value_type_name(other).to_string(),
            got_value: other.to_string(),
        }
        .into()),
    }
}

/// Encode EDN value as a TypedValue for insertion into typed columns.
fn encode_value(
    value: &edn::Value,
) -> Result<TypedValue, Box<dyn std::error::Error + Send + Sync>> {
    match value {
        edn::Value::Boolean(b) => Ok(TypedValue::Boolean(*b)),
        edn::Value::Integer(i) => Ok(TypedValue::Long(*i)),
        edn::Value::Text(ref s) => Ok(TypedValue::Text(s.clone())),
        edn::Value::Float(f) => {
            let val: f64 = f.into_inner();
            Ok(TypedValue::Double(val))
        }
        edn::Value::Instant(dt) => {
            let micros = dt.timestamp_micros();
            Ok(TypedValue::Instant(micros))
        }
        edn::Value::Uuid(u) => Ok(TypedValue::Uuid(*u)),
        edn::Value::Bytes(b) => {
            // edn::Value::Bytes wraps bytes::Bytes; TypedValue::Bytes is Vec<u8>.
            Ok(TypedValue::Bytes(b.to_vec()))
        }
        edn::Value::Keyword(kw) => {
            // Store keyword without leading colon, using slash separator
            // e.g., :person/name -> "person/name"
            let display = format!("{}", kw); // produces ":person/name"
            let s = if display.starts_with(':') {
                display[1..].to_string()
            } else {
                display
            };
            Ok(TypedValue::Keyword(s))
        }
        other => Err(MentatError::UnsupportedValueType {
            got_type: value_type_name(other).to_string(),
            got_value: other.to_string(),
        }
        .into()),
    }
}

/// Encode a value for a ref-type attribute. The value should be a tempid (string),
/// integer entity ID, or keyword ident. Returns TypedValue::Ref with the entity ID.
fn encode_ref_value(value: &edn::Value, names: &mut Names<'_>) -> Result<TypedValue, BoxErr> {
    let entity_id = resolve_entity_place(value, names)?;
    Ok(TypedValue::Ref(entity_id))
}

/// Encode `value` for attribute `a`: a ref attribute resolves it as an entity reference.
fn encode_attr_value(
    a: i64,
    value: &edn::Value,
    names: &mut Names<'_>,
) -> Result<TypedValue, BoxErr> {
    if lookup_value_type(a).as_deref() == Some("ref") {
        encode_ref_value(value, names)
    } else {
        encode_value(value)
    }
}

/// The values a map-form value stands for, as on the embedded engine (#152): on a
/// cardinality-many attribute a vector is a list of values (nested vectors flatten). On a
/// cardinality-many ref, `[:identity/attr v]` is one lookup ref (DataScript's rule for the
/// ambiguity: only a :db.unique/identity attribute), and otherwise each element is one value,
/// so an inner vector is a lookup ref on any :db/unique attribute (resolve_entity_place).
/// Anything else is one value; a lookup ref in any other place may use any unique attribute.
/// (List form's value on a ref attribute is always one value; see the :db/add arm.)
fn exploded_values(a: i64, value: &edn::Value) -> Vec<&edn::Value> {
    fn is_identity_lookup_ref(v: &edn::Value) -> bool {
        match v {
            edn::Value::Vector(pair) if pair.len() == 2 => match &pair[0] {
                edn::Value::Keyword(kw) => store_cache()
                    .get_attribute_by_ident(&format!("{kw}"))
                    .is_some_and(|attr| attr.unique_constraint.as_deref() == Some("identity")),
                _ => false,
            },
            _ => false,
        }
    }
    fn flatten<'v>(v: &'v edn::Value, out: &mut Vec<&'v edn::Value>) {
        match v {
            edn::Value::Vector(vs) => vs.iter().for_each(|x| flatten(x, out)),
            _ => out.push(v),
        }
    }
    let Some(info) = lookup_attribute_info(a) else {
        return vec![value];
    };
    if info.cardinality != "many" {
        return vec![value];
    }
    match value {
        edn::Value::Vector(_) if info.value_type == "ref" && is_identity_lookup_ref(value) => {
            vec![value]
        }
        edn::Value::Vector(vs) if info.value_type == "ref" => vs.iter().collect(),
        _ => {
            let mut out = Vec::new();
            flatten(value, &mut out);
            out
        }
    }
}

/// Look up the value_type of an attribute (using cache).
/// Returns the value_type string (e.g., "string", "long", "ref") or None if not found.
fn lookup_value_type(attr_id: i64) -> Option<String> {
    store_cache()
        .get_attribute(attr_id)
        .map(|info| info.value_type)
}

/// Check if an attribute has fulltext=true (using cache).
fn is_fulltext_attribute(attr_id: i64) -> bool {
    store_cache()
        .get_attribute(attr_id)
        .map(|info| info.fulltext)
        .unwrap_or(false)
}

/// Look up attribute metadata from cache (or database if not cached)
fn lookup_attribute_info(attr_id: i64) -> Option<crate::cache::AttributeInfo> {
    store_cache().get_attribute(attr_id)
}

/// Map a type tag back to a human-readable value type name (for error messages).
fn tag_to_value_type_name(tag: i16) -> &'static str {
    match tag {
        0 => "ref",
        1 => "boolean",
        2 => "long",
        3 => "double",
        4 => "instant",
        7 => "string",
        8 => "keyword",
        10 => "uuid",
        11 => "bytes",
        _ => "unknown",
    }
}

/// Map value_type string to type tag (matches encoding in encode_value)
fn value_type_to_tag(value_type: &str) -> i16 {
    match value_type {
        "ref" => 0,
        "boolean" => 1,
        "long" => 2,
        "double" => 3,
        "instant" => 4,
        "string" => 7,
        "keyword" => 8,
        "uuid" => 10,
        "bytes" => 11,
        _ => -1,
    }
}

/// The bytes a :db/unique value's lock key hashes (with its type tag).
fn typed_value_key_bytes(v: &TypedValue) -> Vec<u8> {
    match v {
        TypedValue::Ref(i) | TypedValue::Long(i) | TypedValue::Instant(i) => {
            i.to_le_bytes().to_vec()
        }
        TypedValue::Boolean(b) => vec![u8::from(*b)],
        TypedValue::Double(f) => canonical_double_bits(*f).to_le_bytes().to_vec(),
        TypedValue::Text(s) | TypedValue::Keyword(s) => s.as_bytes().to_vec(),
        TypedValue::Uuid(u) => u.as_bytes().to_vec(),
        TypedValue::Bytes(b) => b.clone(),
    }
}

/// Format a TypedValue into a JSON-compatible representation for tx-data.
///
/// Uses type-tagged objects for types that JSON cannot natively distinguish:
/// - Instants:  `{"_t":"inst","v":<micros>}` (microseconds since Unix epoch)
/// - UUIDs:     `{"_t":"uuid","v":"<uuid-string>"}`
/// - Doubles:   `{"_t":"double","v":<number>}`
/// - Keywords:  Encoded as `":keyword"` (prefix `:` allows detection)
/// - Refs, Booleans, Longs, Text: Plain JSON values (natively distinguishable)
fn format_typed_value_for_json(v: &TypedValue) -> String {
    match v {
        TypedValue::Ref(id) => format!("{}", id),
        TypedValue::Boolean(b) => format!("{}", b),
        TypedValue::Long(n) => format!("{}", n),
        TypedValue::Double(f) => {
            // Type-tagged to distinguish from integers
            format!("{{\"_t\":\"double\",\"v\":{}}}", f)
        }
        TypedValue::Instant(micros) => {
            // Type-tagged instant with microseconds since epoch
            format!("{{\"_t\":\"inst\",\"v\":{}}}", micros)
        }
        TypedValue::Text(s) => {
            let escaped = s
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n")
                .replace('\r', "\\r")
                .replace('\t', "\\t");
            format!("\"{}\"", escaped)
        }
        TypedValue::Keyword(s) => format!("\":{}\"", s),
        TypedValue::Uuid(u) => {
            // Type-tagged UUID
            format!("{{\"_t\":\"uuid\",\"v\":\"{}\"}}", u)
        }
        TypedValue::Bytes(b) => {
            let hex: String = b.iter().map(|byte| format!("{:02x}", byte)).collect();
            format!("\"{}\"", hex)
        }
    }
}

/// Format a TypedValue into a human-readable string for error messages.
fn format_typed_value(v: &TypedValue) -> String {
    match v {
        TypedValue::Ref(id) => error::entity_name(*id),
        TypedValue::Boolean(b) => format!("{}", b),
        TypedValue::Long(n) => format!("{}", n),
        TypedValue::Double(f) => format!("{}", f),
        TypedValue::Text(s) => format!("\"{}\"", s),
        TypedValue::Keyword(s) => format!(":{}", s),
        TypedValue::Instant(micros) => format!("<instant:{}>", micros),
        TypedValue::Uuid(u) => format!("#uuid \"{}\"", u),
        TypedValue::Bytes(b) => format!("<bytes:{}>", hex::encode(b)),
    }
}

/// Get store_id for the current transaction's schema.
///
/// **Fast path**: returns the `TX_STORE_ID` thread-local set by
/// `execute_transaction_inner` at transaction start. This eliminates the
/// `SELECT store_id FROM mentat.stores WHERE ...` round-trip that would
/// otherwise fire ~4,032 times per typical transaction.
///
/// **Slow path** (first call, or any call outside a transaction): derives the
/// store name from the schema string and queries `mentat.stores`.
pub(crate) fn get_store_id_from_schema(
    schema: &str,
) -> Result<i64, Box<dyn std::error::Error + Send + Sync>> {
    // Fast path: use the cached store_id for this transaction.
    if let Some(id) = TX_STORE_ID.with(|f| f.get()) {
        return Ok(id);
    }

    // Slow path: extract store name and look up in the metadata table.
    let schema = schema.trim_matches('"');
    let store_name = if schema == "mentat" {
        "default"
    } else if let Some(name) = schema.strip_prefix("mentat_") {
        name
    } else {
        return Err(MentatError::InvalidStoreName {
            store_name: schema.to_string(),
            reason: "Schema must be 'mentat' or 'mentat_*'".to_string(),
        }
        .into());
    };

    // An aggregate always returns a row; Spi::get_one is an error on none.
    let store_id: Option<i64> = Spi::get_one_with_args(
        "SELECT pg_catalog.min(store_id) FROM mentat.stores WHERE store_name = $1",
        &[DatumWithOid::from(store_name)],
    )?;

    store_id.ok_or_else(|| {
        MentatError::StoreNotFound {
            store_name: store_name.to_string(),
        }
        .into()
    })
}
