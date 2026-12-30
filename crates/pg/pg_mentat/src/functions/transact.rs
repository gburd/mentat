use crate::error::{self, MentatError};
use crate::functions::store_management;
use crate::functions::write_locks;
use crate::types::instant::{sql_instant_from_micros, sql_micros_from_instant};
use edn::entities::{BuiltinTxFn, OpType, TX_TEMPID};
use edn::parse;
use pgrx::datum::DatumWithOid;
use pgrx::prelude::*;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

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
    /// the old one resolves for the rest of the transaction.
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

/// Execute the `:db.fn/retractEntity` transaction function.
///
/// Queries all current datoms for the given entity and generates retraction
/// datoms for each one, effectively removing the entity from the database.
///
/// In Datomic, `:db/retractEntity` retracts all datoms where the entity
/// appears in the `e` position. Component attributes are handled recursively
/// (retract entity cascades to component references).
fn execute_retract_entity_fn(
    e: i64,
    qs: &str,
    pending_datoms: &mut Vec<PendingDatom>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut visited = std::collections::HashSet::new();
    execute_retract_entity_recursive(e, qs, pending_datoms, &mut visited)
}

/// Recursive implementation of entity retraction with cycle detection.
/// Cascades through `:db/isComponent` ref attributes.
fn execute_retract_entity_recursive(
    e: i64,
    qs: &str,
    pending_datoms: &mut Vec<PendingDatom>,
    visited: &mut std::collections::HashSet<i64>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Cycle guard: skip if already processing this entity
    if !visited.insert(e) {
        return Ok(());
    }

    let retract_query = format!(
        "SELECT a, value_type_tag, v_ref, v_bool, v_long, v_double, \
                v_text, v_keyword, v_instant, v_uuid, v_bytes \
         FROM {}.current_datoms WHERE e = $1",
        qs
    );
    // Read the current-state projection, not the append-only log: the log
    // keeps a replaced value's old assertion (added = true) beside its later
    // retraction, so an `added = true` scan of `datoms` would re-retract
    // superseded values (the same reason :db.fn/cas reads current_datoms).

    // Collect datoms and identify component refs to cascade
    let mut component_targets: Vec<i64> = Vec::new();

    Spi::connect(|client| {
        let rows = client.select(&retract_query, None, &[DatumWithOid::from(e)])?;

        for row in rows {
            let a: i64 = row.get(1)?.ok_or("Missing attribute")?;
            let v_type_tag: i16 = row.get(2)?.ok_or("Missing type tag")?;
            let v = read_typed_value_from_row(&row, v_type_tag, 2)?;

            // Check if this is a ref with :db/isComponent = true
            if v_type_tag == crate::types::constants::type_tag::REF {
                if let Some(attr_info) = store_cache().get_attribute(a) {
                    if attr_info.component {
                        if let TypedValue::Ref(target) = &v {
                            component_targets.push(*target);
                        }
                    }
                }
            }

            pending_datoms.push(PendingDatom {
                e,
                a,
                v,
                added: false,
            });
        }

        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })?;

    // Retract INBOUND references (issue #326): every live datom whose value is
    // a ref to `e` -- `[?referrer ?ref-attr e]`. Datomic's retractEntity does
    // this so no dangling ref to the retracted entity survives. It retracts
    // only the ref datom; the referring entity itself is left intact. (Outbound
    // :db/isComponent children are cascaded separately below.)
    let inbound_query = format!(
        "SELECT e, a FROM {}.current_datoms \
         WHERE value_type_tag = $1 AND v_ref = $2",
        qs
    );
    Spi::connect(|client| {
        let rows = client.select(
            &inbound_query,
            None,
            &[
                DatumWithOid::from(crate::types::constants::type_tag::REF),
                DatumWithOid::from(e),
            ],
        )?;
        for row in rows {
            let referrer: i64 = row.get(1)?.ok_or("Missing referrer e")?;
            let a: i64 = row.get(2)?.ok_or("Missing attribute")?;
            // A self-reference (e -> e) was already collected as an outbound
            // datom of `e`; skip it here so it isn't queued twice.
            if referrer == e {
                continue;
            }
            pending_datoms.push(PendingDatom {
                e: referrer,
                a,
                v: TypedValue::Ref(e),
                added: false,
            });
        }
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
    })?;

    // Recursively retract component entities
    for target in component_targets {
        execute_retract_entity_recursive(target, qs, pending_datoms, visited)?;
    }

    Ok(())
}

/// Queue a `:db.fn/cas` (compare-and-swap): `[:db/cas e a old new]` sets attribute `a`
/// on entity `e` to `new` if and only if its current value is `old` (no value, for
/// `nil`). This encodes the values and queues the datoms; `check_cas` compares with
/// the current value once the transaction's write locks are held (#376).
///
/// Pushes a retraction of the old value (unless nil, or equal to the new one: `[:db/cas
/// e a v v]` is a no-op, as in Datomic, whose cas expands to the assertion alone) and an
/// assertion of the new value into `pending_datoms`.
fn queue_cas(
    e: i64,
    a: i64,
    old_edn: &edn::Value,
    new_edn: &edn::Value,
    qs: &str,
    tempid_map: &mut BTreeMap<String, i64>,
    pending_datoms: &mut Vec<PendingDatom>,
) -> Result<PendingCas, Box<dyn std::error::Error + Send + Sync>> {
    let old = match old_edn {
        edn::Value::Nil => None,
        v => Some(encode_attr_value(a, v, tempid_map, qs)?),
    };
    let new = encode_attr_value(a, new_edn, tempid_map, qs)?;
    if let Some(old_val) = old.clone().filter(|old_val| *old_val != new) {
        pending_datoms.push(PendingDatom {
            e,
            a,
            v: old_val,
            added: false,
        });
    }
    pending_datoms.push(PendingDatom {
        e,
        a,
        v: new,
        added: true,
    });
    Ok(PendingCas {
        e,
        a,
        old,
        old_edn: old_edn.clone(),
    })
}

/// A queued `:db/cas`: what `(e, a)` must hold for it to apply.
struct PendingCas {
    e: i64,
    a: i64,
    old: Option<TypedValue>,
    old_edn: edn::Value,
}

/// Check a queued `:db/cas` against the current value: fails with `CasFailed` if
/// `(e, a)` does not hold exactly the expected old value (none, for nil).
fn check_cas(cas: &PendingCas, qs: &str) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let (e, a) = (cas.e, cas.a);

    // Get current value(s) for this (e, a) pair from the current-state
    // projection. Append-only model: the log retains historical assertions,
    // so an `added=true` scan of mentat.datoms would return superseded
    // values too. mentat.current_datoms holds only live values.
    let cas_query = format!(
        "SELECT value_type_tag, v_ref, v_bool, v_long, v_double, \
                v_text, v_keyword, v_instant, v_uuid, v_bytes \
         FROM {}.current_datoms WHERE e = $1 AND a = $2",
        qs
    );
    let current_values: Vec<TypedValue> = Spi::connect(|client| {
        let rows = client.select(
            &cas_query,
            None,
            &[DatumWithOid::from(e), DatumWithOid::from(a)],
        )?;

        let mut vals = Vec::new();
        for row in rows {
            let v_type_tag: i16 = row.get(1)?.ok_or("Missing type tag")?;
            let v = read_typed_value_from_row(&row, v_type_tag, 1)?;
            vals.push(v);
        }
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>(vals)
    })?;

    // Check cardinality -- CAS on cardinality-many with multiple values is an error
    if let Some(attr_info) = lookup_attribute_info(a) {
        if attr_info.cardinality == "many" && current_values.len() > 1 {
            let attr_name = store_cache()
                .get_ident(a)
                .unwrap_or_else(|| format!("entid:{}", a));
            return Err(MentatError::CasFailed {
                entity: e,
                attr: attr_name,
                expected: "at most one existing value".to_string(),
                actual: format!(
                    "cardinality-many attribute has {} values; \
                     CAS requires at most one existing value",
                    current_values.len()
                ),
            }
            .into());
        }
    }

    // Compare current database state with expected old value: none for nil,
    // otherwise exactly one matching value.
    let cas_matches = match &cas.old {
        None => current_values.is_empty(),
        Some(old_val) => current_values.len() == 1 && current_values[0] == *old_val,
    };

    if !cas_matches {
        // Build a human-readable description of the current value
        let current_desc = if current_values.is_empty() {
            "nil".to_string()
        } else {
            current_values
                .iter()
                .map(format_typed_value)
                .collect::<Vec<_>>()
                .join(", ")
        };
        let attr_name = store_cache()
            .get_ident(a)
            .unwrap_or_else(|| format!("entid:{}", a));
        return Err(MentatError::CasFailed {
            entity: e,
            attr: attr_name,
            expected: format!("{:?}", cas.old_edn),
            actual: current_desc,
        }
        .into());
    }
    Ok(())
}

/// Allocate a transaction ID using lock-free sequence allocation.
///
/// PostgreSQL sequences are atomic — no two callers get the same value.
/// The `transactions` table has a PRIMARY KEY on `tx`, so duplicate inserts
/// are impossible with a sequence. SERIALIZABLE isolation + retry logic
/// (already in place in `execute_transaction_body`) handles actual data
/// conflicts (same entity being modified concurrently).
///
/// `basis_t` is derived from the actual maximum committed transaction ID
/// preceding ours, queried via an index-only scan on transactions(tx).
/// This handles gaps in the sequence (e.g., from rolled-back transactions
/// or sequence cache eviction on backend restart).
fn allocate_tx_id(qs: &str) -> Result<(i64, i64, i64), Box<dyn std::error::Error + Send + Sync>> {
    // Allocate transaction ID from the sequence (atomic, no lock needed)
    let tx_id = Spi::get_one::<i64>(&format!("SELECT nextval('{}.partition_tx_seq')", qs))
        .ok()
        .flatten()
        .ok_or_else(|| MentatError::AllocationFailed {
            partition: "db.part/tx".to_string(),
        })?;

    // basis_t is the most recent committed transaction before ours.
    // We query the actual MAX(tx) rather than assuming tx_id - 1, because
    // sequences can have gaps (rolled-back txns, cache eviction on restart).
    // This is an index-only scan on the PRIMARY KEY — negligible cost.
    let basis_t_before = Spi::get_one::<i64>(&format!(
        "SELECT COALESCE(MAX(tx), 0) FROM {}.transactions WHERE tx < {}",
        qs, tx_id
    ))
    .ok()
    .flatten()
    .unwrap_or(tx_id - 1); // Fallback for empty table (bootstrap)

    // Create transaction record and get the timestamp as microseconds since epoch.
    // The PRIMARY KEY constraint on tx guarantees uniqueness.
    let tx_instant_micros = Spi::get_one_with_args::<i64>(
        &format!(
            "INSERT INTO {}.transactions (tx, tx_instant) VALUES ($1, CURRENT_TIMESTAMP) \
             RETURNING {}",
            qs,
            sql_micros_from_instant("tx_instant")
        ),
        &[DatumWithOid::from(tx_id)],
    )
    .ok()
    .flatten()
    .ok_or_else(|| MentatError::TransactionFailed {
        message: format!(
            "Failed to create transaction record. \
             The {}.transactions table may be missing or the insert failed.",
            qs
        ),
    })?;

    Ok((basis_t_before, tx_id, tx_instant_micros))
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
    // included): the store's key, shared. repair_moved_idents holds it
    // exclusive, so a writer waits here, then reloads the cache it made stale
    // (begin_tx_cache_bypass, below). See write_locks.rs.
    // TX_STORE_ID is still None here, so this reads mentat.stores.
    let tx_store_id = get_store_id_from_schema(&qs)?;
    write_locks::lock_store(tx_store_id);

    // User-defined transaction functions (issue #325): expand every
    // `[:my/fn & args]` whose head ident carries a `:db/fn` into the tx-data
    // it returns, BEFORE the two-pass pipeline below. The expansion is plain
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

    // Allocate transaction ID with advisory lock protection
    let (basis_t_before, tx_id, tx_instant_micros) = allocate_tx_id(&qs)?;
    // For a subscription token's "tx" (#379): transaction-local, so a later
    // transaction never sees it; keyed by schema, since every store's tx
    // sequence uses the same band.
    Spi::run_with_args(
        "SELECT pg_catalog.set_config('mentat.current_tx', $1, true)",
        &[DatumWithOid::from(format!("{schema}:{tx_id}").as_str())],
    )?;

    // --- Per-transaction context setup ---
    // (1) Check cache generation once — bypass all subsequent checks within
    //     this transaction (~17,870 round-trips eliminated per typical call).
    // (2) Resolve store_id once — bypasses ~4,032 per-datom lookups.
    // TxContextGuard clears both on drop (success or early-return via `?`).
    let store_name_raw = schema_to_store_name(schema);
    crate::cache::begin_tx_cache_bypass(store_name_raw);
    TX_STORE_ID.with(|f| f.set(Some(tx_store_id)));
    TX_CACHE.with(|c| c.set(Some(crate::cache::get_cache_for_store(store_name_raw))));
    let _tx_ctx_guard = TxContextGuard;
    // --- End per-transaction context setup ---

    // Insert :db/txInstant datom for this transaction using typed column
    // Straight into the narrow table, not through the store's `datoms` view:
    // statement triggers on the view (subscriptions, on-write materialized
    // views) must fire once, after all of the transaction's data is in (the
    // zero-row INSERT at the end), not here, before it.
    Spi::run_with_args(
        &format!(
            "INSERT INTO {}.datoms_instant_new (store_id, e, a, v, tx, added) \
             VALUES ($1, $2, $3, {}, $5, $6) \
             ON CONFLICT DO NOTHING",
            qs,
            sql_instant_from_micros("$4")
        ),
        &[
            DatumWithOid::from(tx_store_id),
            DatumWithOid::from(tx_id),
            DatumWithOid::from(bootstrap_entids::DB_TX_INSTANT),
            DatumWithOid::from(tx_instant_micros),
            DatumWithOid::from(tx_id),
            DatumWithOid::from(true),
        ],
    )?;

    // The txInstant datom is cardinality-one and Datalog-queryable
    // ([?tx :db/txInstant ?inst]); mirror it into the current-state
    // projection so current-time reads resolve it from current_instant like
    // any other live datom. It is never retracted, so a plain upsert keyed
    // by (store_id, e=tx_id, a=DB_TX_INSTANT) suffices.
    Spi::run_with_args(
        &format!(
            "INSERT INTO {}.current_instant (store_id, e, a, v, tx) \
             VALUES ($1, $2, $3, {}, $5) \
             ON CONFLICT (store_id, e, a, v) DO UPDATE SET tx = EXCLUDED.tx",
            qs,
            sql_instant_from_micros("$4")
        ),
        &[
            DatumWithOid::from(tx_store_id),
            DatumWithOid::from(tx_id),
            DatumWithOid::from(bootstrap_entids::DB_TX_INSTANT),
            DatumWithOid::from(tx_instant_micros),
            DatumWithOid::from(tx_id),
        ],
    )?;

    // ========================================================================
    // Three-pass transaction processing:
    //   Pass 1: Scan for schema definitions, allocate tempids for schema entities
    //   Install: Write new attributes to mentat.schema and mentat.idents
    //   Pass 2: Parse ALL assertions (idents now resolvable), insert datoms
    // ========================================================================

    // Datomic's reserved tempid "datomic.tx" names this transaction (#414).
    let mut tempid_map: BTreeMap<String, i64> = BTreeMap::from([(TX_TEMPID.to_string(), tx_id)]);
    let mut schema_builders: BTreeMap<i64, SchemaBuilder> = BTreeMap::new();
    // Track entity IDs allocated for map entities (by index) so Pass 2 reuses
    // the same IDs instead of calling nextval again.
    let mut map_entity_ids: std::collections::HashMap<usize, i64> =
        std::collections::HashMap::new();
    // Each :db/ident this transaction asserts, with the entities that assert
    // it, in transaction order (resolve_ident_upserts).
    let mut ident_claims: Vec<(String, i64)> = Vec::new();

    // --- Pass 1: Scan for schema definitions ---
    // Only process :db/ident, :db/valueType, :db/cardinality, etc. assertions.
    // Allocate tempids encountered so they're stable across passes.
    for (entity_idx, entity_value) in entities.iter().enumerate() {
        match entity_value {
            edn::Value::Vector(ref entity_vec) if entity_vec.len() >= 4 => {
                // Only process :db/add
                match &entity_vec[0] {
                    edn::Value::Keyword(kw) if kw.name() == "add" => {}
                    _ => continue,
                };

                // Allocate/resolve the entity tempid so it's stable
                let e = resolve_entity_place(&entity_vec[1], &mut tempid_map, &qs)?;

                // Try to resolve the attribute -- but only if it's a known
                // bootstrap schema attribute. We use try_resolve here because
                // user-defined attributes won't be in the DB yet.
                let a = match try_resolve_attribute(&entity_vec[2]) {
                    Some(a) => a,
                    None => continue, // Not a bootstrap attr, skip in schema scan
                };

                collect_schema_assertion(e, a, &entity_vec[3], &mut schema_builders);
                claim_ident(e, a, &entity_vec[3], &mut ident_claims);
            }
            edn::Value::Map(ref map) => {
                // Resolve entity for stable tempid allocation.
                // Store the allocated ID so Pass 2 reuses it.
                let e = if let Some(id_val) = map.get(&edn::Value::Keyword(
                    edn::symbols::Keyword::namespaced("db", "id"),
                )) {
                    resolve_entity_place(id_val, &mut tempid_map, &qs)?
                } else {
                    let id = Spi::get_one::<i64>(&format!(
                        "SELECT nextval('{}.partition_user_seq')",
                        qs
                    ))
                    .ok()
                    .flatten()
                    .ok_or_else(|| MentatError::AllocationFailed {
                        partition: "db.part/user".to_string(),
                    })?;
                    map_entity_ids.insert(entity_idx, id);
                    id
                };

                for (attr_key, attr_value) in map {
                    if let edn::Value::Keyword(kw) = attr_key {
                        if is_db_id(kw) {
                            continue;
                        }
                    }
                    let a = match try_resolve_attribute(attr_key) {
                        Some(a) => a,
                        None => continue,
                    };
                    collect_schema_assertion(e, a, attr_value, &mut schema_builders);
                    claim_ident(e, a, attr_value, &mut ident_claims);
                }
            }
            _ => {}
        }
    }

    // --- Install new schema attributes ---
    // This writes to mentat.idents and mentat.schema so that resolve_attribute()
    // will succeed for newly-defined attributes in Pass 2.
    //
    // Atomic schema installation: wrap schema install + datom insertion in a
    // savepoint. If datom insertion (Pass 2) fails, the savepoint rollback
    // undoes the schema writes too, preventing stale schema from persisting
    // without corresponding data.
    let has_schema_changes = !schema_builders.is_empty();

    // A schema change bumps the store's generation row when the call ends, and
    // holds that row lock until commit. Take it first, before installing an
    // ident or taking any write lock: schema-changing transactions then wait
    // for each other here, holding nothing the other needs (#413). Then reload
    // the schema cache if the one we waited for committed a change. No other
    // schema change can commit while we hold the row.
    if has_schema_changes {
        crate::cache::lock_store_generation(store_name_raw)?;
        store_cache().refresh_if_stale();
    }

    // :db/ident is :db.unique/identity (#415): a new entity of this transaction
    // that names an existing ident is that ident's entity, and two that name one
    // new ident are one entity. Resolved under the generation lock, so the
    // idents read here are the committed ones.
    // The transaction ("datomic.tx") is never remapped (see Phase A).
    let fresh: std::collections::BTreeSet<i64> = tempid_map
        .values()
        .chain(map_entity_ids.values())
        .copied()
        .filter(|&e| e != tx_id)
        .collect();
    // The datoms follow through upsert_remaps, below.
    let ident_remaps = resolve_ident_upserts(&ident_claims, &fresh, &qs)?;
    for (from, to) in &ident_remaps {
        if let Some(b) = schema_builders.remove(from) {
            schema_builders.entry(*to).or_default().merge(b);
        }
    }

    // An alteration that existing data can violate (many -> one, adding
    // :db/unique) checks that data: it locks the attribute exclusively first, so
    // no writer of it is in flight or can start until this transaction ends
    // (#376). Writers take the same key shared (`lock_for_writes`).
    let altered: Vec<(u32, u32)> = schema_builders
        .iter()
        .filter(|(&entid, b)| {
            store_cache().get_attribute(entid).is_some_and(|old| {
                (old.cardinality == "many" && b.cardinality.as_deref() == Some("one"))
                    || (old.unique_constraint.is_none() && b.unique.is_some())
            })
        })
        .map(|(&entid, _)| write_locks::attr_key(tx_store_id, entid))
        .collect();
    if !altered.is_empty() {
        write_locks::lock_all(altered, Vec::new());
    }

    // Install schema attributes (if any). In pgrx tests, we rely on the
    // outer transaction for atomicity. In production, the extension function
    // call is already wrapped in a transaction by PostgreSQL.
    install_schema_attributes(&schema_builders, &qs)?;

    // --- Pass 2: Parse ALL assertions and insert datoms ---
    // Now all idents (both bootstrap and newly-defined) are resolvable.
    let mut pending_datoms: Vec<PendingDatom> = Vec::new();
    // :db/cas calls, checked once the transaction's write locks are held.
    let mut pending_cas: Vec<PendingCas> = Vec::new();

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
                        let e = resolve_entity_place(&entity_vec[1], &mut tempid_map, &qs)?;
                        if e == tx_id {
                            return Err(MentatError::InvalidTransaction {
                                message: ":db/retractEntity cannot retract the transaction \
                                          being committed"
                                    .to_string(),
                            }
                            .into());
                        }
                        execute_retract_entity_fn(e, &qs, &mut pending_datoms)?;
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
                        let e = resolve_entity_place(&entity_vec[1], &mut tempid_map, &qs)?;
                        let a = resolve_attribute(&entity_vec[2])?;
                        pending_cas.push(queue_cas(
                            e,
                            a,
                            &entity_vec[3],
                            &entity_vec[4],
                            &qs,
                            &mut tempid_map,
                            &mut pending_datoms,
                        )?);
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

                let e = resolve_entity_place(&entity_vec[1], &mut tempid_map, &qs)?;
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
                    let v = encode_attr_value(a, value, &mut tempid_map, &qs)?;
                    pending_datoms.push(PendingDatom { e, a, v, added });
                }
            }
            edn::Value::Map(ref map) => {
                // Reuse entity ID from Pass 1 if one was pre-allocated,
                // otherwise allocate a new one (for non-schema map entities).
                let e = if let Some(id_val) = map.get(&edn::Value::Keyword(
                    edn::symbols::Keyword::namespaced("db", "id"),
                )) {
                    resolve_entity_place(id_val, &mut tempid_map, &qs)?
                } else if let Some(&pre_allocated) = map_entity_ids.get(&entity_idx) {
                    pre_allocated
                } else {
                    Spi::get_one::<i64>(&format!("SELECT nextval('{}.partition_user_seq')", qs))
                        .ok()
                        .flatten()
                        .ok_or_else(|| MentatError::AllocationFailed {
                            partition: "db.part/user".to_string(),
                        })?
                };

                for (attr_key, attr_value) in map {
                    if let edn::Value::Keyword(kw) = attr_key {
                        if is_db_id(kw) {
                            continue;
                        }
                    }

                    let a = resolve_attribute(attr_key)?;
                    for value in exploded_values(a, attr_value) {
                        let v = encode_attr_value(a, value, &mut tempid_map, &qs)?;
                        pending_datoms.push(PendingDatom {
                            e,
                            a,
                            v,
                            added: true,
                        });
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

    // Concurrent writers (#376), part 1: before any read of current data, take
    // each written attribute's key shared (an alteration of it takes it
    // exclusive) and each asserted :db/unique value's key, so two transactions
    // can't both find a unique value free. See write_locks.rs.
    let locked_whole = lock_for_writes(&pending_datoms, &pending_cas, tx_store_id);

    // "datomic.tx" is in the report only if the transaction used it.
    let tx_tempid_used = pending_datoms
        .iter()
        .any(|d| d.e == tx_id || d.v == TypedValue::Ref(tx_id))
        || pending_cas.iter().any(|c| c.e == tx_id);
    if !tx_tempid_used {
        tempid_map.remove(TX_TEMPID);
    }

    // --- Upsert resolution for :db.unique/identity attributes ---
    // In Datomic, when a tempid-allocated entity asserts a value for a
    // :db.unique/identity attribute that already exists in the database,
    // the tempid should resolve to the existing entity's ID (upsert)
    // rather than causing a unique constraint violation.
    //
    // Two phases:
    //   Phase A: Check the DB for existing entities with the same value.
    //   Phase B: Within the transaction, merge tempids that assert the same
    //            identity-unique value (in-transaction unification).
    let mut upsert_remaps: BTreeMap<i64, i64> = ident_remaps; // old_eid -> target_eid

    // Phase A: DB-level upsert resolution. Only an entity this transaction
    // allocated (a tempid, or a map without :db/id) upserts, as in Datomic. An
    // explicit entid, and the transaction itself, is never remapped: a unique
    // value it asserts that another entity holds is a conflict, unless this
    // transaction retracts it from that entity (validate_datom_constraints).
    for datom in &pending_datoms {
        if !datom.added || !fresh.contains(&datom.e) {
            continue;
        }
        if let Some(attr_info) = lookup_attribute_info(datom.a) {
            if attr_info.unique_constraint.as_deref() == Some("identity") {
                if let Ok(Some(existing_eid)) = check_unique_typed_value(datom.a, &datom.v, &qs) {
                    if existing_eid != datom.e {
                        // Check for conflicting remaps: if this tempid was already
                        // remapped to a different entity, that's an error (two
                        // identity-unique attrs on the same tempid point to
                        // different existing entities).
                        if let Some(&prev_remap) = upsert_remaps.get(&datom.e) {
                            if prev_remap != existing_eid {
                                return Err(MentatError::InvalidTransaction {
                                    message: format!(
                                        "Conflicting upsert: tempid for entity {} resolves to \
                                         both {} and {} via different :db.unique/identity attributes",
                                        datom.e, prev_remap, existing_eid
                                    ),
                                }.into());
                            }
                        } else {
                            upsert_remaps.insert(datom.e, existing_eid);
                        }
                    }
                }
            }
        }
    }

    // Phase B: In-transaction tempid merging for :db.unique/identity
    // When two different tempids in the same transaction assert the same value
    // for an identity-unique attribute, merge them to the same entity ID
    // (the first one seen becomes the canonical entity).
    {
        // Collect (index, attr_id, effective_eid) for identity-unique assertions
        let mut identity_assertions: Vec<(usize, i64, i64)> = Vec::new();

        for (idx, datom) in pending_datoms.iter().enumerate() {
            if !datom.added || datom.e == tx_id {
                continue;
            }
            if let Some(attr_info) = lookup_attribute_info(datom.a) {
                if attr_info.unique_constraint.as_deref() == Some("identity") {
                    let effective_e = upsert_remaps.get(&datom.e).copied().unwrap_or(datom.e);
                    identity_assertions.push((idx, datom.a, effective_e));
                }
            }
        }
        // An entity this transaction allocated that is still unresolved (not
        // upserted in Phase A) can merge; an explicit entid, or an entity a
        // tempid upserted into, can't be merged into another.
        let mergeable =
            |remaps: &BTreeMap<i64, i64>, e: i64| fresh.contains(&e) && !remaps.contains_key(&e);

        // For each pair, check if they share the same (attr, value) but different
        // entities. Resolve each endpoint through the existing remap chain at
        // comparison time (not at collection time): with three+ tempids sharing
        // one identity value, an earlier pair may already have merged one of
        // them, and we must follow that merge so all of them collapse to a
        // single canonical entity instead of raising a false "conflicting
        // upsert". `effective_e` captured during collection only reflects
        // Phase A remaps, so we re-resolve here.
        fn resolve_root(remaps: &BTreeMap<i64, i64>, mut e: i64) -> i64 {
            // Follow the chain to its root. The map is acyclic by construction
            // (we only ever point a higher/younger tempid at an existing root),
            // but bound the walk defensively.
            for _ in 0..remaps.len() + 1 {
                match remaps.get(&e) {
                    Some(&next) if next != e => e = next,
                    _ => break,
                }
            }
            e
        }

        for i in 0..identity_assertions.len() {
            for j in (i + 1)..identity_assertions.len() {
                let (idx_i, a_i, _e_i) = identity_assertions[i];
                let (idx_j, a_j, _e_j) = identity_assertions[j];

                if a_i != a_j {
                    continue;
                }
                if pending_datoms[idx_i].v != pending_datoms[idx_j].v {
                    continue;
                }

                // Same attr and value -- unify the two entities' roots.
                let root_i = resolve_root(&upsert_remaps, pending_datoms[idx_i].e);
                let root_j = resolve_root(&upsert_remaps, pending_datoms[idx_j].e);
                if root_i == root_j {
                    continue; // already unified
                }
                // A fresh root merges into the other one (first seen wins when
                // both are fresh). Two explicit entids are left apart: asserting
                // one identity value on both is a unique conflict.
                let (canonical, merged) = if mergeable(&upsert_remaps, root_j) {
                    (root_i, root_j)
                } else if mergeable(&upsert_remaps, root_i) {
                    (root_j, root_i)
                } else {
                    continue;
                };
                upsert_remaps.insert(merged, canonical);
            }
        }
    }

    // Flatten the remap map so every entry points directly at its final root.
    // Phase A + Phase B can produce multi-step chains (a -> b -> c); the
    // single-lookup apply step below only resolves one hop, so collapse the
    // chains here to guarantee all datoms land on the canonical entity.
    if !upsert_remaps.is_empty() {
        let keys: Vec<i64> = upsert_remaps.keys().copied().collect();
        for k in keys {
            let mut root = k;
            for _ in 0..upsert_remaps.len() + 1 {
                match upsert_remaps.get(&root) {
                    Some(&next) if next != root => root = next,
                    _ => break,
                }
            }
            if root != k {
                upsert_remaps.insert(k, root);
            }
        }
    }

    // An ident claimed by an entity that upserted into another through a
    // :db.unique/identity attribute ({:db/ident :color/new :c/name "sea"}) is
    // that entity's, with the rest of the map (#415).
    let mut moved_claim = false;
    for (ident, e) in &ident_claims {
        let Some(&to) = upsert_remaps.get(e) else {
            continue;
        };
        if ident_row(ident, &qs) == Some(to) {
            continue;
        }
        if schema_builders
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
        install_ident(ident, to, &qs)?;
        moved_claim = true;
    }
    if moved_claim {
        store_cache().invalidate();
    }

    // Apply upsert remaps to all pending datoms and the tempid map
    if !upsert_remaps.is_empty() {
        for datom in &mut pending_datoms {
            if let Some(&new_eid) = upsert_remaps.get(&datom.e) {
                datom.e = new_eid;
            }
            // Also remap ref values that point to remapped entities
            if let TypedValue::Ref(ref_id) = &datom.v {
                if let Some(&new_ref) = upsert_remaps.get(ref_id) {
                    datom.v = TypedValue::Ref(new_ref);
                }
            }
        }
        // Update tempid_map so the TxReport reflects the upsert resolution
        for (_tempid, eid) in tempid_map.iter_mut() {
            if let Some(&new_eid) = upsert_remaps.get(eid) {
                *eid = new_eid;
            }
        }
    }

    // A transaction is a set of datoms: the same assertion twice, as given or
    // after two tempids merged, is one.
    let mut seen = std::collections::HashSet::new();
    pending_datoms.retain(|d| !d.added || seen.insert((d.e, d.a, d.v.clone())));

    // A tempid that is a ref value but the entity of no assertion (after upserts) would be a
    // new entity with no datoms: Datomic's :db.error/tempid-not-an-entity (#384).
    {
        let entities: std::collections::HashSet<i64> = pending_datoms
            .iter()
            .filter(|d| d.added)
            .map(|d| d.e)
            .collect();
        let values: std::collections::HashSet<i64> = pending_datoms
            .iter()
            .filter_map(|d| match d.v {
                TypedValue::Ref(r) if d.added => Some(r),
                _ => None,
            })
            .collect();
        if let Some((tempid, _)) = tempid_map
            .iter()
            .find(|(_, &e)| e != tx_id && values.contains(&e) && !entities.contains(&e))
        {
            return Err(MentatError::TempIdNotAnEntity {
                tempid: tempid.clone(),
            }
            .into());
        }
    }

    // Concurrent writers (#376), part 2: with the entities now fixed, lock every
    // cardinality-one (e, a) the transaction writes and every (e, a) a :db/cas
    // reads, then check each cas. A second writer of one (e, a) waits here for the
    // first to commit, and (under READ COMMITTED) then reads the first's value.
    for cas in &mut pending_cas {
        cas.e = upsert_remaps.get(&cas.e).copied().unwrap_or(cas.e);
    }
    lock_values(&pending_datoms, &pending_cas, &locked_whole, tx_store_id);
    for cas in &pending_cas {
        check_cas(cas, &qs)?;
    }

    // A transaction is a set of datoms: asserting and retracting the same one is a
    // conflict, in either order (#368, #369), as on the embedded engine and in Datomic.
    // Without this, retract-then-add deleted the value and add-then-retract failed inside
    // the batch INSERT.
    if pending_datoms.iter().any(|d| !d.added) {
        let asserted: std::collections::HashSet<_> = pending_datoms
            .iter()
            .filter(|d| d.added)
            .map(|d| (d.e, d.a, &d.v))
            .collect();
        if let Some(d) = pending_datoms
            .iter()
            .find(|d| !d.added && asserted.contains(&(d.e, d.a, &d.v)))
        {
            let attr = store_cache()
                .get_ident(d.a)
                .unwrap_or_else(|| d.a.to_string());
            return Err(MentatError::InvalidTransaction {
                message: format!(
                    "cardinality conflicts: AddRetractConflict {{ e: {}, a: {}, vs: {{{}}} }}: \
                     a transaction cannot assert and retract the same datom",
                    d.e,
                    attr,
                    format_typed_value(&d.v)
                ),
            }
            .into());
        }
    }

    // A retraction of a datom that isn't live is a no-op (#362): it is not
    // logged and not reported, as on the embedded engine and in Datomic.
    let dead = dead_retractions(&pending_datoms, &qs)?;
    if !dead.is_empty() {
        let mut i = 0;
        pending_datoms.retain(|_| {
            i += 1;
            !dead.contains(&(i - 1))
        });
    }

    // An explicit :db/txInstant on the transaction ("datomic.tx") replaces the one
    // allocate_tx_id wrote, in the log, the projection and mentat.transactions.
    let mut tx_instant_micros = tx_instant_micros;
    let explicit: std::collections::BTreeSet<i64> = pending_datoms
        .iter()
        .filter_map(|d| match d.v {
            TypedValue::Instant(m)
                if d.added && d.e == tx_id && d.a == bootstrap_entids::DB_TX_INSTANT =>
            {
                Some(m)
            }
            _ => None,
        })
        .collect();
    if explicit.len() > 1 {
        return Err(MentatError::CardinalityViolation {
            attr: ":db/txInstant".to_string(),
            entity: tx_id,
            count: explicit.len(),
        }
        .into());
    }
    if let Some(&micros) = explicit.first() {
        pending_datoms.retain(|d| {
            !(d.added
                && d.e == tx_id
                && d.a == bootstrap_entids::DB_TX_INSTANT
                && matches!(d.v, TypedValue::Instant(_)))
        });
        let inst = sql_instant_from_micros("$2");
        for sql in [
            format!("UPDATE {qs}.transactions SET tx_instant = {inst} WHERE tx = $1"),
            format!(
                "UPDATE {qs}.datoms_instant_new SET v = {inst} \
                 WHERE store_id = $3 AND e = $1 AND a = $4 AND tx = $1"
            ),
            format!(
                "UPDATE {qs}.current_instant SET v = {inst} \
                 WHERE store_id = $3 AND e = $1 AND a = $4"
            ),
        ] {
            Spi::run_with_args(
                &sql,
                &[
                    DatumWithOid::from(tx_id),
                    DatumWithOid::from(micros),
                    DatumWithOid::from(tx_store_id),
                    DatumWithOid::from(bootstrap_entids::DB_TX_INSTANT),
                ],
            )?;
        }
        tx_instant_micros = micros;
    }

    // Validate and insert all datoms.
    // If schema was installed (savepoint active), catch errors to rollback
    // the savepoint before propagating.
    let datom_result = insert_datoms(&pending_datoms, tx_id, &qs).and_then(|n| {
        // One zero-row statement through the store's `datoms` view, now that
        // every datom is written: it fires the view's statement triggers
        // (subscriptions, on-write materialized views) once, on the
        // transaction's own data.
        Spi::run(&format!(
            "INSERT INTO {qs}.datoms (e, a, value_type_tag, tx, added) \
             SELECT 0, 0, 0::SMALLINT, 0, true WHERE false"
        ))?;
        Ok(n)
    });

    match datom_result {
        Ok(changed) => {
            let datoms_asserted = changed.iter().filter(|d| d.4).count();
            let datoms_retracted = changed.len() - datoms_asserted;
            // All datoms inserted successfully. PostgreSQL's transaction
            // management will commit schema + datoms atomically.

            // Build Datomic-compatible TxReport response with all 4 required fields:
            //   :db-before  - database value before the transaction
            //   :db-after   - database value after the transaction
            //   :tx-data    - all datoms produced by the transaction
            //   :tempids    - mapping of tempid strings to allocated entity IDs

            // Build tempids JSON object
            let tempids_json: Vec<String> = tempid_map
                .iter()
                .map(|(k, v)| format!("\"{}\":{}", k, v))
                .collect();

            // Build tx-data: array of [e, a, v, tx, added] for each datom in the transaction.
            // Include the implicit :db/txInstant datom first (matches Datomic ordering),
            // then the datoms the transaction changed, as in Datomic: with the retraction
            // a cardinality-one replacement implies, without no-op re-assertions.
            let mut tx_data_entries: Vec<String> = Vec::with_capacity(changed.len() + 1);

            // The :db/txInstant datom
            let tx_instant_tv = TypedValue::Instant(tx_instant_micros);
            tx_data_entries.push(format!(
                "[{},{},{},{},{}]",
                tx_id,
                bootstrap_entids::DB_TX_INSTANT,
                format_typed_value_for_json(&tx_instant_tv),
                tx_id,
                true
            ));

            for (e, a, v, tx, added) in &changed {
                tx_data_entries.push(format!(
                    "[{},{},{},{},{}]",
                    e,
                    a,
                    format_typed_value_for_json(v),
                    tx,
                    added
                ));
            }

            let tx_data_json = format!("[{}]", tx_data_entries.join(","));

            Ok(format!(
                "{{\"db-before\":{{\"basis-t\":{}}},\"db-after\":{{\"basis-t\":{}}},\"tx-data\":{},\"tempids\":{{{}}},\"schema_changed\":{},\"datoms_asserted\":{},\"datoms_retracted\":{}}}",
                basis_t_before,
                tx_id,
                tx_data_json,
                tempids_json.join(","),
                has_schema_changes,
                datoms_asserted,
                datoms_retracted
            ))
        }
        Err(e) => {
            // Datom insertion failed. PostgreSQL will automatically roll back
            // the entire transaction (including schema changes). Invalidate
            // caches in case they were populated during schema installation.
            if has_schema_changes {
                store_cache().invalidate();
                crate::functions::query::clear_stmt_cache();
            }
            Err(e)
        }
    }
}

/// Outcome of a cardinality-one check, returned by
/// `retract_existing_cardinality_one` to decouple the retraction
/// decision from the actual INSERT (which is now deferred to the batch).
enum CardinalityOneResult {
    /// The new value equals the existing value; skip the entire datom
    /// (idempotent assertion).
    Skip,
    /// No existing value; insert the new datom normally.
    Insert,
    /// An existing different value was found and marked retracted via an
    /// UPDATE.  The caller must queue a retraction datom `(e, a, old_v,
    /// tx, false)` before queuing the new assertion.
    Replace(TypedValue),
}

/// Insert all pending datoms, validating constraints and handling cardinality
/// semantics. Returns the number of datoms processed.
///
/// The `schema` parameter is the quoted PostgreSQL schema name.
/// Returns the datoms the transaction asserted and retracted, `(e, a, v, tx, added)`, for
/// the report's counts (#281) and tx-data: the rows written to the log, without skipped
/// no-ops, plus the value a :db/noHistory replacement retracts (which is not logged). The
/// `:db/txInstant` datom is written elsewhere.
fn insert_datoms(
    pending_datoms: &[PendingDatom],
    tx_id: i64,
    schema: &str,
) -> Result<Vec<(i64, i64, TypedValue, i64, bool)>, Box<dyn std::error::Error + Send + Sync>> {
    let datom_count = pending_datoms.len();

    // Collect all rows that need to be written to the type-specific tables.
    // Deferred to a single batch INSERT per type at the end of the loop,
    // reducing ~463 per-datom INSERTs to at most 9 (one per type table).
    let mut rows_to_insert: Vec<(i64, i64, TypedValue, i64, bool)> =
        Vec::with_capacity(datom_count);
    let mut unlogged_retractions: Vec<(i64, i64, TypedValue, i64, bool)> = Vec::new();
    let mut fulltext_values: Vec<String> = Vec::new();

    for datom in pending_datoms {
        // Only validate assertions (added=true), not retractions
        if datom.added {
            validate_datom_constraints(datom, pending_datoms, schema)?;

            // For cardinality-one attributes, automatically retract any existing
            // value before asserting the new one (Datomic upsert semantics).
            // For cardinality-many attributes, allow multiple values - no retraction,
            // but skip if the exact (e, a, v) triple already exists (idempotent).
            if let Some(attr_info) = lookup_attribute_info(datom.a) {
                // :db/noHistory attributes keep ONLY the current value: no
                // assert/retract trail accumulates. On assertion we
                // physically prune the prior log row(s) for this (e,a)
                // (cardinality-one) or (e,a,v) duplicates (cardinality-many)
                // and skip queuing any retraction datom. The current-state
                // projection is maintained as usual, so reads are unchanged.
                if attr_info.no_history {
                    match attr_info.cardinality.as_str() {
                        "one" => {
                            // Idempotent: if the current value already equals
                            // the new one, skip entirely.
                            match retract_existing_cardinality_one(
                                datom.e, datom.a, &datom.v, schema,
                            )? {
                                CardinalityOneResult::Skip => continue,
                                CardinalityOneResult::Insert => {}
                                // Not logged, but the transaction did retract it: the
                                // report and tx-data say so, as for any replacement.
                                CardinalityOneResult::Replace(old_v) => unlogged_retractions
                                    .push((datom.e, datom.a, old_v, tx_id, false)),
                            }
                            // Prune ALL prior log rows for this (e,a): noHistory
                            // keeps no trail, so the old assertion/retraction
                            // rows are physically removed before the new
                            // assertion is written.
                            prune_no_history_ea(datom.e, datom.a, &datom.v, schema)?;
                            // The new value differs from the old (we did not
                            // Skip), and for cardinality-one each value is a
                            // distinct projection PK (store_id,e,a,v), so the
                            // old projection row would otherwise linger. Prune
                            // the projection for this (e,a) too; the upsert
                            // below re-inserts the current value.
                            prune_projection_ea(datom.e, datom.a, &datom.v, schema)?;
                        }
                        "many" => {
                            if is_duplicate_cardinality_many(datom.e, datom.a, &datom.v, schema)? {
                                continue;
                            }
                            // For cardinality-many noHistory, prune only stale
                            // rows of this exact (e,a,v) (e.g. a prior
                            // retraction of the same value) so re-assertion
                            // doesn't accumulate history.
                            prune_no_history_eav(datom.e, datom.a, &datom.v, schema)?;
                        }
                        _ => {
                            return Err(MentatError::InvalidCardinality {
                                cardinality: attr_info.cardinality.clone(),
                                attr_entid: datom.a,
                            }
                            .into());
                        }
                    }
                    // Queue only the new assertion; no retraction trail.
                    rows_to_insert.push((datom.e, datom.a, datom.v.clone(), tx_id, true));
                    if datom.added && is_fulltext_attribute(datom.a) {
                        if let TypedValue::Text(ref text_value) = datom.v {
                            fulltext_values.push(text_value.clone());
                        }
                    }
                    continue;
                }
                match attr_info.cardinality.as_str() {
                    "one" => {
                        match retract_existing_cardinality_one(datom.e, datom.a, &datom.v, schema)?
                        {
                            CardinalityOneResult::Skip => continue, // idempotent
                            CardinalityOneResult::Insert => { /* no retraction needed */ }
                            CardinalityOneResult::Replace(old_v) => {
                                // Queue retraction datom for the old value.
                                rows_to_insert.push((datom.e, datom.a, old_v, tx_id, false));
                            }
                        }
                    }
                    "many" => {
                        if is_duplicate_cardinality_many(datom.e, datom.a, &datom.v, schema)? {
                            continue;
                        }
                    }
                    _ => {
                        return Err(MentatError::InvalidCardinality {
                            cardinality: attr_info.cardinality.clone(),
                            attr_entid: datom.a,
                        }
                        .into());
                    }
                }
            }

            // Queue the new assertion.
            rows_to_insert.push((datom.e, datom.a, datom.v.clone(), tx_id, true));

            // Populate fulltext for fulltext-enabled string attributes.
            if datom.added && is_fulltext_attribute(datom.a) {
                if let TypedValue::Text(ref text_value) = datom.v {
                    fulltext_values.push(text_value.clone());
                }
            }
        } else {
            // Explicit retraction (added=false): append the retraction datom.
            //
            // Append-only model (1.5.0): we do NOT flip the existing
            // assertion row's `added` flag. The datom log is immutable; a
            // retraction is a new datom (e, a, v, tx, false). Current-time
            // queries resolve liveness from the current-state projection
            // (which this retraction removes the value from via
            // maintain_current_projection), and as-of queries resolve via
            // the latest-tx-wins / NOT EXISTS-newer supersession logic over
            // the immutable log.
            rows_to_insert.push((datom.e, datom.a, datom.v.clone(), tx_id, false));
        }
    }

    // Dedup by the full PK (e, a, v, tx, added). Some transaction paths queue
    // the same datom twice: :db.fn/cas pushes a retraction of the old value,
    // and so does an explicit :db/retract of the value a cardinality-one
    // assertion replaces (#12); the replace logic above queues it again.
    // The log holds one row and the report counts one retraction.
    let mut seen = std::collections::HashSet::new();
    rows_to_insert.retain(|(e, a, v, tx, added)| seen.insert((*e, *a, v.clone(), *tx, *added)));

    // Flush all collected datoms via one batch INSERT per type table.
    batch_insert_datoms(&rows_to_insert, schema)?;

    // Maintain the current-state projection from the same rows: assertions
    // upsert into mentat.current_<type>, retractions delete from it. This
    // keeps the projection in lock-step with the append-only log inside the
    // same transaction. See sql/24_current_projection.sql.
    maintain_current_projection(&rows_to_insert, schema)?;

    // Fulltext inserts remain per-row (typically low volume).
    for text_value in &fulltext_values {
        Spi::run_with_args(
            &format!("INSERT INTO {}.fulltext (text_value) VALUES ($1)", schema),
            &[DatumWithOid::from(text_value.as_str())],
        )?;
    }

    // An explicit retraction (or :db/cas's) of the value a noHistory replacement retracts
    // is already in the log rows: count it once.
    rows_to_insert.extend(
        unlogged_retractions
            .into_iter()
            .filter(|(e, a, v, tx, added)| seen.insert((*e, *a, v.clone(), *tx, *added))),
    );
    Ok(rows_to_insert)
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

/// The entity that holds `ident` in the store, if any: the one with a live
/// `:db/ident` datom for it. A bootstrap ident (entid < 100) is held by its
/// `idents` row, as a named store has no datoms for them. A row with no datom
/// is an ident retracted from its entity (or a row the #415 bug moved), which
/// no entity holds.
fn ident_holder(
    ident: &str,
    schema: &str,
) -> Result<Option<i64>, Box<dyn std::error::Error + Send + Sync>> {
    let stored = TypedValue::Keyword(ident.trim_start_matches(':').to_string());
    if let Some(e) = check_unique_typed_value(bootstrap_entids::DB_IDENT, &stored, schema)? {
        return Ok(Some(e));
    }
    Ok(ident_row(ident, schema).filter(|&e| e < 100))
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
fn entity_in_use(e: i64, schema: &str) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    let store_id = get_store_id_from_schema(schema)?;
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

/// Point `ident` at `entid` in `<schema>.idents`, which maps each ident to one
/// entity and each entity to one ident. An ident never moves silently (#415):
/// if another entity holds it, this is a unique conflict. Its row moves when
/// no entity holds it (retracted from its entity earlier), or when `entid`
/// holds it and the row is one the #415 bug moved to an entity with no data.
/// An entity that had another ident is renamed (Datomic's rename: assert the
/// new ident on the same entity), an attribute's schema row with it.
fn install_ident(
    ident: &str,
    entid: i64,
    schema: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let Some(old) = ident_row(ident, schema) else {
        return write_ident(ident, entid, schema);
    };
    if old == entid {
        return Ok(());
    }
    let holder = ident_holder(ident, schema)?;
    if let Some(h) = holder.filter(|&h| h != entid) {
        return Err(MentatError::InvalidTransaction {
            message: format!(
                "{ident} is the :db/ident of entity {h}; entity {entid} can't also have it \
                 (:db/ident is :db.unique/identity). To move it, retract it in an earlier \
                 transaction: [:db/retract {h} :db/ident {ident}]."
            ),
        }
        .into());
    }
    if holder == Some(entid) && entity_in_use(old, schema)? {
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
    fresh: &std::collections::BTreeSet<i64>,
    schema: &str,
) -> Result<BTreeMap<i64, i64>, Box<dyn std::error::Error + Send + Sync>> {
    let mut owner: BTreeMap<&str, i64> = BTreeMap::new();
    for (ident, _) in claims {
        if !owner.contains_key(ident.as_str()) {
            if let Some(h) = ident_holder(ident, schema)? {
                owner.insert(ident, h);
            }
        }
    }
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
    schema: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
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
            install_ident(&ident, entid, schema)?;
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
            let store_id = get_store_id_from_schema(schema)?;
            // Does some (e) or (v) group of this attribute's live datoms hold two rows?
            let violated = |group_by: &str| {
                let sql = format!(
                    "SELECT EXISTS(SELECT 1 FROM {schema}.{table} WHERE store_id = $1 AND a = $2 \
                     GROUP BY {group_by} HAVING count(*) > 1)"
                );
                let args = [DatumWithOid::from(store_id), DatumWithOid::from(entid)];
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
        install_ident(&ident, entid, schema)?;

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
///
/// The `schema` parameter is the quoted PostgreSQL schema name.
fn resolve_entity_place(
    value: &edn::Value,
    tempid_map: &mut std::collections::BTreeMap<String, i64>,
    schema: &str,
) -> Result<i64, Box<dyn std::error::Error + Send + Sync>> {
    match value {
        edn::Value::Integer(i) => Ok(*i),
        edn::Value::Text(ref s) => {
            // Tempid: allocate or reuse
            if let Some(&existing) = tempid_map.get::<str>(s.as_ref()) {
                Ok(existing)
            } else {
                let entid = Spi::get_one::<i64>(&format!(
                    "SELECT nextval('{}.partition_user_seq')",
                    schema
                ))
                .ok()
                .flatten()
                .ok_or_else(|| MentatError::AllocationFailed {
                    partition: "db.part/user".to_string(),
                })?;
                tempid_map.insert(s.to_string(), entid);
                Ok(entid)
            }
        }
        edn::Value::Keyword(kw) => {
            // Resolve keyword ident using cache (works for all stores since the
            // cache is populated from the store's schema/idents tables).
            let ident_str = format!("{}", kw);
            // Try the cache first, then fall back to direct DB lookup in the
            // store's idents table.
            let entid = resolve_ident(&ident_str)
                .or_else(|| {
                    Spi::get_one_with_args::<i64>(
                        &format!("SELECT entid FROM {}.idents WHERE ident = $1", schema),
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

            let typed_val = encode_value(&vec[1])?;

            // Query for entity with this unique attribute value using typed columns
            let eid = check_unique_typed_value(a, &typed_val, schema)?.ok_or_else(
                || -> Box<dyn std::error::Error + Send + Sync> {
                    let attr_ident_display = store_cache()
                        .get_ident(a)
                        .unwrap_or_else(|| format!("entid:{}", a));
                    MentatError::LookupRefNotFound {
                        attr: attr_ident_display,
                        message: "Ensure an entity with this attribute value has been transacted."
                            .to_string(),
                    }
                    .into()
                },
            )?;

            Ok(eid)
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

/// Try to resolve an attribute, returning None if not found.
/// Used during the schema-scanning pass where user-defined attributes
/// may not yet exist in the database.
fn try_resolve_attribute(value: &edn::Value) -> Option<i64> {
    match value {
        edn::Value::Integer(i) => Some(*i),
        edn::Value::Keyword(kw) => {
            let ident_str = format!("{}", kw);
            resolve_ident(&ident_str)
        }
        _ => None,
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
///
/// The `schema` parameter is the quoted PostgreSQL schema name.
fn encode_ref_value(
    value: &edn::Value,
    tempid_map: &mut BTreeMap<String, i64>,
    schema: &str,
) -> Result<TypedValue, Box<dyn std::error::Error + Send + Sync>> {
    let entity_id = resolve_entity_place(value, tempid_map, schema)?;
    Ok(TypedValue::Ref(entity_id))
}

/// Encode `value` for attribute `a`: a ref attribute resolves it as an entity reference.
fn encode_attr_value(
    a: i64,
    value: &edn::Value,
    tempid_map: &mut BTreeMap<String, i64>,
    schema: &str,
) -> Result<TypedValue, Box<dyn std::error::Error + Send + Sync>> {
    if lookup_value_type(a).as_deref() == Some("ref") {
        encode_ref_value(value, tempid_map, schema)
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

/// Validate all constraints for a datom before insertion.
///
/// The `schema` parameter is the quoted PostgreSQL schema name.
fn validate_datom_constraints(
    datom: &PendingDatom,
    all_pending: &[PendingDatom],
    schema: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let attr_info = lookup_attribute_info(datom.a).ok_or_else(
        || -> Box<dyn std::error::Error + Send + Sync> {
            let ident_name = store_cache()
                .get_ident(datom.a)
                .unwrap_or_else(|| format!("entid:{}", datom.a));
            error::attribute_not_found(&ident_name, store_cache().db_schema()).into()
        },
    )?;

    // 1. Type validation
    let expected_type_tag = value_type_to_tag(&attr_info.value_type);
    let got_type_tag = datom.v.type_tag();
    if got_type_tag != expected_type_tag {
        let ident_name = store_cache()
            .get_ident(datom.a)
            .unwrap_or_else(|| format!("entid:{}", datom.a));
        let got_type_name = tag_to_value_type_name(got_type_tag);
        return Err(MentatError::TypeMismatch {
            attr: ident_name,
            expected: attr_info.value_type.clone(),
            got: got_type_name.to_string(),
            expected_tag: expected_type_tag,
            got_tag: got_type_tag,
        }
        .into());
    }

    // 2. Cardinality validation
    match attr_info.cardinality.as_str() {
        "one" => {
            // For cardinality-one, check within this transaction for multiple assertions of same (e, a)
            let count_in_tx = all_pending
                .iter()
                .filter(|d| d.e == datom.e && d.a == datom.a && d.added)
                .count();

            if count_in_tx > 1 {
                let ident_name = store_cache()
                    .get_ident(datom.a)
                    .unwrap_or_else(|| format!("entid:{}", datom.a));
                return Err(MentatError::CardinalityViolation {
                    attr: ident_name,
                    entity: datom.e,
                    count: count_in_tx,
                }
                .into());
            }

            // Note: existing values for cardinality-one attributes are handled by
            // retract_existing_cardinality_one() during insertion, implementing
            // Datomic's upsert semantics (automatically retract old, assert new).
        }
        "many" => {
            // For cardinality-many, multiple values are allowed.
            // No validation needed - just add new datoms without retracting existing ones.
        }
        _ => {
            return Err(MentatError::InvalidCardinality {
                cardinality: attr_info.cardinality.clone(),
                attr_entid: datom.a,
            }
            .into());
        }
    }

    // 3. Unique constraint validation
    if let Some(ref unique_type) = attr_info.unique_constraint {
        // Check within this transaction for duplicate values from different entities
        let dup_in_tx = all_pending
            .iter()
            .find(|d| d.a == datom.a && d.v == datom.v && d.e != datom.e && d.added);

        if let Some(other) = dup_in_tx {
            // For :db.unique/identity, in-transaction duplicates from different
            // entities should have been resolved by the upsert remapping pass.
            // If we still see them here, it means two different non-tempid entities
            // are asserting the same identity value, which is a real conflict.
            // For :db.unique/value, always error on duplicates.
            let ident_name = store_cache()
                .get_ident(datom.a)
                .unwrap_or_else(|| format!("entid:{}", datom.a));
            return Err(MentatError::UniqueConstraintViolation {
                attr: ident_name,
                unique_type: unique_type.clone(),
                value: format_typed_value(&datom.v),
                existing_eid: other.e,
                new_eid: datom.e,
            }
            .into());
        }

        // Check existing datoms in database. The value's advisory lock was taken
        // before upsert resolution (lock_for_writes), so no concurrent writer can
        // claim it between this check and our commit.
        let existing_entity = check_unique_typed_value(datom.a, &datom.v, schema)?;

        // A value this transaction retracts from its holder is free for another
        // entity: one transaction can move a unique value (as Datomic checks
        // uniqueness on the resulting database).
        let released = |holder: i64| {
            all_pending
                .iter()
                .any(|d| !d.added && d.e == holder && d.a == datom.a && d.v == datom.v)
        };
        if let Some(existing_e) = existing_entity.filter(|&h| !released(h)) {
            if existing_e != datom.e {
                // For :db.unique/identity, this should not happen after the
                // upsert remapping pass -- the datom.e should have been remapped
                // to existing_e already. If it wasn't remapped, it means the
                // entity ID was a literal (not a tempid), so this is a real
                // conflict regardless of unique type.
                let ident_name = store_cache()
                    .get_ident(datom.a)
                    .unwrap_or_else(|| format!("entid:{}", datom.a));
                return Err(MentatError::UniqueConstraintViolation {
                    attr: ident_name,
                    unique_type: unique_type.clone(),
                    value: format_typed_value(&datom.v),
                    existing_eid: existing_e,
                    new_eid: datom.e,
                }
                .into());
            }
            // existing_e == datom.e: the entity already has this value for this
            // unique attribute. This is fine -- it's either an upsert (identity)
            // or an idempotent re-assertion (value). No error needed.
        }
    }

    Ok(())
}

/// For cardinality-one attributes, retract any existing value for this (entity, attribute)
/// pair before asserting a new value. This implements Datomic's upsert semantics.
/// If the new value is identical to the existing value, no retraction is needed (idempotent).
///
/// The `schema` parameter is the quoted PostgreSQL schema name.
/// Parse a value-as-text plus its narrow-table type tag back into a
/// `TypedValue`. Shared by both the fast (single-table) and slow
/// (UNION-ALL) variants of `find_current_value_for_ea_typed` so the
/// decoding is identical.
fn parse_typed_value_from_tag(
    type_tag: i16,
    value_str: String,
) -> Result<TypedValue, Box<dyn std::error::Error + Send + Sync>> {
    let typed_value = match type_tag {
        0 => TypedValue::Ref(value_str.parse().map_err(|_| "Invalid ref")?),
        1 => TypedValue::Boolean(value_str.parse().map_err(|_| "Invalid boolean")?),
        2 => TypedValue::Long(value_str.parse().map_err(|_| "Invalid long")?),
        3 => TypedValue::Double(value_str.parse().map_err(|_| "Invalid double")?),
        4 => TypedValue::Instant(value_str.parse().map_err(|_| "Invalid instant")?),
        7 => TypedValue::Text(value_str),
        8 => TypedValue::Keyword(value_str),
        10 => TypedValue::Uuid(value_str.parse().map_err(|_| "Invalid UUID")?),
        11 => {
            let decoded = hex::decode(&value_str).map_err(|_| "Invalid hex")?;
            TypedValue::Bytes(decoded)
        }
        _ => return Err(format!("Unknown type_tag: {}", type_tag).into()),
    };
    Ok(typed_value)
}

/// Decide what a cardinality-one assertion of `new_v` for `(e, a)` implies
/// against the current value held in the projection:
///
/// * `Skip`         -- new_v equals the current value (idempotent no-op).
/// * `Insert`       -- no current value exists; just assert new_v.
/// * `Replace(old)` -- a different current value exists; the caller must
///   append a retraction datom `(e, a, old, tx, false)` before the new
///   assertion.
///
/// Append-only model (1.5.0): this NO LONGER flips the existing log row's
/// `added` flag. The datom log is immutable. The current value is read from
/// the current-state projection (mentat.current_<type>), which is the
/// authoritative, latest-tx-wins source; maintain_current_projection then
/// applies the retraction (delete old) + assertion (upsert new) to keep the
/// projection correct.
fn retract_existing_cardinality_one(
    entity_id: i64,
    attr_id: i64,
    new_v: &TypedValue,
    schema: &str,
) -> Result<CardinalityOneResult, Box<dyn std::error::Error + Send + Sync>> {
    let store_id = get_store_id_from_schema(schema)?;

    // Read the current value (if any) from the projection -- authoritative
    // and latest-tx-wins-correct, unlike a raw `added=true` scan of the
    // append-only log.
    let existing = current_projection_value_for_ea(schema, store_id, entity_id, attr_id, new_v)?;

    if let Some(old_v) = existing {
        if old_v == *new_v {
            return Ok(CardinalityOneResult::Skip); // idempotent
        }
        // Different value: caller appends the retraction datom. No log flip.
        return Ok(CardinalityOneResult::Replace(old_v));
    }

    Ok(CardinalityOneResult::Insert)
}

/// Read the current value of a cardinality-one (e, a) from the current-state
/// projection. `type_hint` selects which current_<type> table to query (a
/// cardinality-one attribute's type is fixed, so the current value lives in
/// exactly one projection table). Returns None if no current value exists.
fn current_projection_value_for_ea(
    schema: &str,
    store_id: i64,
    entity_id: i64,
    attr_id: i64,
    type_hint: &TypedValue,
) -> Result<Option<TypedValue>, Box<dyn std::error::Error + Send + Sync>> {
    let (table, tag): (&str, i16) = match type_hint {
        TypedValue::Ref(_) => ("current_ref", 0),
        TypedValue::Boolean(_) => ("current_boolean", 1),
        TypedValue::Long(_) => ("current_long", 2),
        TypedValue::Double(_) => ("current_double", 3),
        TypedValue::Instant(_) => ("current_instant", 4),
        TypedValue::Text(_) => ("current_text", 7),
        TypedValue::Keyword(_) => ("current_keyword", 8),
        TypedValue::Uuid(_) => ("current_uuid", 10),
        TypedValue::Bytes(_) => ("current_bytes", 11),
    };
    let value_expr = match tag {
        4 => format!("{}::text", sql_micros_from_instant("v")),
        7 | 8 => "v".to_string(),
        11 => "encode(v, 'hex')".to_string(),
        _ => "v::text".to_string(),
    };
    let query = format!(
        "SELECT {value_expr} AS value FROM {schema}.{table} \
         WHERE store_id = $1 AND e = $2 AND a = $3 LIMIT 1"
    );
    Spi::connect(|client| {
        let mut rows = client.select(
            &query,
            None,
            &[
                DatumWithOid::from(store_id),
                DatumWithOid::from(entity_id),
                DatumWithOid::from(attr_id),
            ],
        )?;
        if let Some(row) = rows.next() {
            let value_str: String = row.get(1)?.ok_or("Missing value")?;
            Ok(Some(parse_typed_value_from_tag(tag, value_str)?))
        } else {
            Ok(None)
        }
    })
}

/// For cardinality-many attributes, check if the exact (e, a, v) triple already
/// exists with added=true. If so, the assertion is idempotent and should be
/// skipped to avoid duplicate datoms (matching Datomic semantics).
///
/// The `schema` parameter is the quoted PostgreSQL schema name.
fn is_duplicate_cardinality_many(
    entity_id: i64,
    attr_id: i64,
    v: &TypedValue,
    schema: &str,
) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
    let store_id = get_store_id_from_schema(schema)?;

    // Append-only model: "is this (e,a,v) already live?" is answered by the
    // current-state projection (presence == live), NOT by an `added=true`
    // scan of the immutable log (which would also match a value that was
    // later retracted). Each current_<type> table has no `added` column;
    // a row's existence means the value is currently asserted.
    let exists = match v {
        TypedValue::Ref(id) => Spi::get_one_with_args::<bool>(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM {schema}.current_ref \
             WHERE store_id = $1 AND e = $2 AND a = $3 AND v = $4)"
            ),
            &[
                DatumWithOid::from(store_id),
                DatumWithOid::from(entity_id),
                DatumWithOid::from(attr_id),
                DatumWithOid::from(*id),
            ],
        ),
        TypedValue::Boolean(b) => Spi::get_one_with_args::<bool>(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM {schema}.current_boolean \
             WHERE store_id = $1 AND e = $2 AND a = $3 AND v = $4)"
            ),
            &[
                DatumWithOid::from(store_id),
                DatumWithOid::from(entity_id),
                DatumWithOid::from(attr_id),
                DatumWithOid::from(*b),
            ],
        ),
        TypedValue::Long(n) => Spi::get_one_with_args::<bool>(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM {schema}.current_long \
             WHERE store_id = $1 AND e = $2 AND a = $3 AND v = $4)"
            ),
            &[
                DatumWithOid::from(store_id),
                DatumWithOid::from(entity_id),
                DatumWithOid::from(attr_id),
                DatumWithOid::from(*n),
            ],
        ),
        TypedValue::Double(f) => Spi::get_one_with_args::<bool>(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM {schema}.current_double \
             WHERE store_id = $1 AND e = $2 AND a = $3 AND v = $4)"
            ),
            &[
                DatumWithOid::from(store_id),
                DatumWithOid::from(entity_id),
                DatumWithOid::from(attr_id),
                DatumWithOid::from(*f),
            ],
        ),
        TypedValue::Text(s) => Spi::get_one_with_args::<bool>(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM {schema}.current_text \
             WHERE store_id = $1 AND e = $2 AND a = $3 AND v = $4)"
            ),
            &[
                DatumWithOid::from(store_id),
                DatumWithOid::from(entity_id),
                DatumWithOid::from(attr_id),
                DatumWithOid::from(s.as_str()),
            ],
        ),
        TypedValue::Keyword(s) => Spi::get_one_with_args::<bool>(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM {schema}.current_keyword \
             WHERE store_id = $1 AND e = $2 AND a = $3 AND v = $4)"
            ),
            &[
                DatumWithOid::from(store_id),
                DatumWithOid::from(entity_id),
                DatumWithOid::from(attr_id),
                DatumWithOid::from(s.as_str()),
            ],
        ),
        TypedValue::Instant(micros) => Spi::get_one_with_args::<bool>(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM {schema}.current_instant \
                 WHERE store_id = $1 AND e = $2 AND a = $3 AND v = {})",
                sql_instant_from_micros("$4")
            ),
            &[
                DatumWithOid::from(store_id),
                DatumWithOid::from(entity_id),
                DatumWithOid::from(attr_id),
                DatumWithOid::from(*micros),
            ],
        ),
        TypedValue::Uuid(u) => {
            let uuid_str = u.to_string();
            Spi::get_one_with_args::<bool>(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM {schema}.current_uuid \
                 WHERE store_id = $1 AND e = $2 AND a = $3 AND v = $4::UUID)"
                ),
                &[
                    DatumWithOid::from(store_id),
                    DatumWithOid::from(entity_id),
                    DatumWithOid::from(attr_id),
                    DatumWithOid::from(uuid_str.as_str()),
                ],
            )
        }
        TypedValue::Bytes(b) => Spi::get_one_with_args::<bool>(
            &format!(
                "SELECT EXISTS(SELECT 1 FROM {schema}.current_bytes \
             WHERE store_id = $1 AND e = $2 AND a = $3 AND v = $4)"
            ),
            &[
                DatumWithOid::from(store_id),
                DatumWithOid::from(entity_id),
                DatumWithOid::from(attr_id),
                DatumWithOid::from(b.clone()),
            ],
        ),
    }
    .ok()
    .flatten()
    .unwrap_or(false);

    Ok(exists)
}

/// The indexes of the retractions in `datoms` whose datom is not live: not in the
/// current-state projection (#362). (A retraction of a datom the transaction also asserts is
/// rejected before this.) One query per value type, whatever the number of retractions; the
/// probes are bound as arrays, and only the misses (usually none) come back.
fn dead_retractions(
    datoms: &[PendingDatom],
    schema: &str,
) -> Result<std::collections::HashSet<usize>, Box<dyn std::error::Error + Send + Sync>> {
    use std::collections::{HashMap, HashSet};
    let mut dead = HashSet::new();
    if datoms.iter().all(|d| d.added) {
        return Ok(dead);
    }
    // projection table -> (indexes, e, a, v as text) to look up
    type Probe = (Vec<i64>, Vec<i64>, Vec<i64>, Vec<String>);
    let mut probes: HashMap<&'static str, Probe> = HashMap::new();
    for (i, d) in datoms.iter().enumerate().filter(|(_, d)| !d.added) {
        let p = probes.entry(current_projection_table(&d.v)).or_default();
        p.0.push(i as i64);
        p.1.push(d.e);
        p.2.push(d.a);
        p.3.push(match &d.v {
            TypedValue::Ref(n) | TypedValue::Long(n) | TypedValue::Instant(n) => n.to_string(),
            TypedValue::Boolean(b) => b.to_string(),
            // {:?} keeps every digit; PostgreSQL reads "inf", "-inf" and "NaN".
            TypedValue::Double(f) => format!("{f:?}"),
            TypedValue::Text(s) | TypedValue::Keyword(s) => s.clone(),
            TypedValue::Uuid(u) => u.to_string(),
            TypedValue::Bytes(b) => hex::encode(b),
        });
    }
    let store_id = get_store_id_from_schema(schema)?;
    let instant = sql_instant_from_micros("t.v");
    for (table, (idx, es, as_, vs)) in probes {
        let v = match table {
            "current_ref" | "current_long" => "t.v::bigint",
            "current_boolean" => "t.v::boolean",
            "current_double" => "t.v::double precision",
            "current_instant" => instant.as_str(),
            "current_uuid" => "t.v::uuid",
            "current_bytes" => "decode(t.v, 'hex')",
            _ => "t.v",
        };
        let sql = format!(
            "SELECT array_agg(t.i) FROM unnest($2::bigint[], $3::bigint[], $4::bigint[], $5::text[]) \
             AS t(i, e, a, v) WHERE NOT EXISTS (SELECT 1 FROM {schema}.{table} AS c \
             WHERE c.store_id = $1 AND c.e = t.e AND c.a = t.a AND c.v = {v})"
        );
        let args = [
            DatumWithOid::from(store_id),
            DatumWithOid::from(idx),
            DatumWithOid::from(es),
            DatumWithOid::from(as_),
            DatumWithOid::from(vs),
        ];
        if let Some(missed) = Spi::get_one_with_args::<Vec<i64>>(&sql, &args)? {
            dead.extend(missed.into_iter().map(|i| i as usize));
        }
    }
    Ok(dead)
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

/// Part 1 of the write locks (see write_locks.rs), taken before the
/// transaction reads current data: every written attribute's key shared, and
/// every asserted :db/unique value's key. If the per-value keys of both parts
/// would exceed the budget, every attribute that needs them is locked
/// exclusive instead, and returned: part 2 takes no keys for those.
///
/// The schema cache was loaded before these locks were held, so it can
/// predate an alteration of an attribute written here that committed in
/// between (one in progress holds the attribute's key exclusive, so none can
/// commit once the key is held). So reload the cache if the schema moved, and
/// lock again for what the new schema asks.
fn lock_for_writes(
    datoms: &[PendingDatom],
    cas: &[PendingCas],
    store_id: i64,
) -> std::collections::BTreeSet<i64> {
    loop {
        let mut shared = Vec::new();
        let mut unique: BTreeMap<i64, Vec<(u32, u32)>> = BTreeMap::new();
        let mut ea: BTreeMap<i64, usize> = BTreeMap::new();
        for d in datoms {
            shared.push(write_locks::attr_key(store_id, d.a));
            let Some(info) = lookup_attribute_info(d.a) else {
                continue;
            };
            if d.added && info.unique_constraint.is_some() {
                let bytes = typed_value_key_bytes(&d.v);
                unique.entry(d.a).or_default().push(write_locks::unique_key(
                    store_id,
                    d.a,
                    d.v.type_tag(),
                    &bytes,
                ));
            }
            if info.cardinality == "one" {
                *ea.entry(d.a).or_default() += 1;
            }
        }
        for c in cas {
            *ea.entry(c.a).or_default() += 1;
        }
        // An upper bound on part 2's keys: upsert resolution only merges entities.
        let n = unique.values().map(Vec::len).sum::<usize>() + ea.values().sum::<usize>();
        let (exclusive, whole) = if write_locks::within_budget(n) {
            let keys = unique.into_values().flatten().collect();
            (keys, std::collections::BTreeSet::new())
        } else {
            let whole: std::collections::BTreeSet<i64> =
                unique.into_keys().chain(ea.into_keys()).collect();
            let keys = whole
                .iter()
                .map(|&a| write_locks::attr_key(store_id, a))
                .collect();
            (keys, whole)
        };
        write_locks::lock_all(exclusive, shared);
        if !store_cache().refresh_if_stale() {
            return whole;
        }
    }
}

/// Part 2 of the write locks, once upsert resolution has fixed the entities:
/// the (e, a) key of every cardinality-one datom the transaction asserts or
/// retracts, and of every (e, a) a :db/cas reads, except on the attributes
/// part 1 locked whole.
fn lock_values(
    datoms: &[PendingDatom],
    cas: &[PendingCas],
    whole: &std::collections::BTreeSet<i64>,
    store_id: i64,
) {
    let card_one = |a: i64| lookup_attribute_info(a).is_some_and(|info| info.cardinality == "one");
    let keys: Vec<(u32, u32)> = datoms
        .iter()
        .filter(|d| card_one(d.a))
        .map(|d| (d.e, d.a))
        .chain(cas.iter().map(|c| (c.e, c.a)))
        .filter(|(_, a)| !whole.contains(a))
        .map(|(e, a)| write_locks::ea_key(store_id, e, a))
        .collect();
    if !keys.is_empty() {
        write_locks::lock_all(keys, Vec::new());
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
        TypedValue::Ref(id) => format!("{}", id),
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

/// Insert a single datom with typed value columns into the store's datoms table.
///
/// The `schema` parameter is the quoted PostgreSQL schema name.
/// Get store_id from store name via stores metadata table.
/// Returns 0 for "default" store, or the assigned store_id for other stores.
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

/// Escape a string value for embedding as a SQL single-quoted literal.
///
/// With `standard_conforming_strings = on` (the PostgreSQL default since 9.1)
/// the only character that needs escaping in a standard string literal is the
/// single quote, doubled as `''`. Backslashes are **not** special.
fn sql_escape_str(s: &str) -> String {
    s.replace('\'', "''")
}

/// Batch-insert all collected datoms into the appropriate type-specific
/// tables using one multi-row `INSERT … VALUES` per non-empty type group.
///
/// For a transaction asserting N datoms across K distinct value types, this
/// issues at most K INSERT statements instead of N. For the production
/// workload (~463 datoms/tx, mostly instants), K ≤ 9 (one per type table).
///
/// All type tables live in the `mentat` schema regardless of store; the
/// `store_id` column (via `TX_STORE_ID` fast-path) disambiguates stores.
fn batch_insert_datoms(
    rows: &[(i64, i64, TypedValue, i64, bool)],
    schema: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if rows.is_empty() {
        return Ok(());
    }

    // `rows` has no duplicates (insert_datoms collapses them): a single
    // INSERT ... ON CONFLICT cannot list the same key twice.

    // TX_STORE_ID fast-path: no DB query after the first call in this tx.
    let store_id = get_store_id_from_schema(schema)?;

    // Per-type accumulators: each entry is one row in the VALUES clause.
    let mut ref_vals: Vec<String> = Vec::new();
    let mut bool_vals: Vec<String> = Vec::new();
    let mut long_vals: Vec<String> = Vec::new();
    let mut double_vals: Vec<String> = Vec::new();
    let mut instant_vals: Vec<String> = Vec::new();
    let mut text_vals: Vec<String> = Vec::new();
    let mut kw_vals: Vec<String> = Vec::new();
    let mut uuid_vals: Vec<String> = Vec::new();
    let mut bytes_vals: Vec<String> = Vec::new();

    for (e, a, v, tx, added) in rows {
        let added_sql = if *added { "true" } else { "false" };
        match v {
            TypedValue::Ref(ref_id) => {
                ref_vals.push(format!(
                    "({},{},{},{},{},{})",
                    store_id, e, a, ref_id, tx, added_sql
                ));
            }
            TypedValue::Boolean(b) => {
                bool_vals.push(format!(
                    "({},{},{},{},{},{})",
                    store_id,
                    e,
                    a,
                    if *b { "true" } else { "false" },
                    tx,
                    added_sql
                ));
            }
            TypedValue::Long(n) => {
                long_vals.push(format!(
                    "({},{},{},{},{},{})",
                    store_id, e, a, n, tx, added_sql
                ));
            }
            TypedValue::Double(f) => {
                // Use ::double precision cast to prevent PostgreSQL from
                // treating integer-looking values (e.g. "1") as integers.
                let v_sql = if f.is_nan() {
                    "'NaN'::double precision".to_string()
                } else if f.is_infinite() {
                    if *f > 0.0 {
                        "'Infinity'::double precision".to_string()
                    } else {
                        "'-Infinity'::double precision".to_string()
                    }
                } else {
                    format!("{:e}::double precision", f)
                };
                double_vals.push(format!(
                    "({},{},{},{},{},{})",
                    store_id, e, a, v_sql, tx, added_sql
                ));
            }
            TypedValue::Instant(micros) => {
                instant_vals.push(format!(
                    "({},{},{},{},{},{})",
                    store_id,
                    e,
                    a,
                    sql_instant_from_micros(&micros.to_string()),
                    tx,
                    added_sql
                ));
            }
            TypedValue::Text(s) => {
                text_vals.push(format!(
                    "({},{},{},'{}',{},{})",
                    store_id,
                    e,
                    a,
                    sql_escape_str(s),
                    tx,
                    added_sql
                ));
            }
            TypedValue::Keyword(s) => {
                kw_vals.push(format!(
                    "({},{},{},'{}',{},{})",
                    store_id,
                    e,
                    a,
                    sql_escape_str(s),
                    tx,
                    added_sql
                ));
            }
            TypedValue::Uuid(u) => {
                uuid_vals.push(format!(
                    "({},{},{},'{}',{},{})",
                    store_id, e, a, u, tx, added_sql
                ));
            }
            TypedValue::Bytes(b) => {
                bytes_vals.push(format!(
                    "({},{},{},decode('{}','hex'),{},{})",
                    store_id,
                    e,
                    a,
                    hex::encode(b),
                    tx,
                    added_sql
                ));
            }
        }
    }

    // Helper closure: flush one type group as a single INSERT.
    let flush =
        |table: &str, vals: Vec<String>| -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            if vals.is_empty() {
                return Ok(());
            }
            Spi::run(&format!(
                "INSERT INTO {}.{} (store_id,e,a,v,tx,added) VALUES {} \
             ON CONFLICT (store_id,e,a,v,tx) DO UPDATE SET added = EXCLUDED.added",
                schema,
                table,
                vals.join(",")
            ))?;
            Ok(())
        };

    flush("datoms_ref_new", ref_vals)?;
    flush("datoms_boolean_new", bool_vals)?;
    flush("datoms_long_new", long_vals)?;
    flush("datoms_double_new", double_vals)?;
    flush("datoms_instant_new", instant_vals)?;
    flush("datoms_text_new", text_vals)?;
    flush("datoms_keyword_new", kw_vals)?;
    flush("datoms_uuid_new", uuid_vals)?;
    flush("datoms_bytes_new", bytes_vals)?;

    Ok(())
}

/// Render a TypedValue as a SQL literal for the `v` column, matching the
/// encoding `batch_insert_datoms` uses. Shared with the current-projection
/// maintenance so both produce byte-identical value SQL.
fn typed_value_sql_literal(v: &TypedValue) -> String {
    match v {
        TypedValue::Ref(id) => id.to_string(),
        TypedValue::Boolean(b) => {
            if *b {
                "true".to_string()
            } else {
                "false".to_string()
            }
        }
        TypedValue::Long(n) => n.to_string(),
        TypedValue::Double(f) => {
            if f.is_nan() {
                "'NaN'::double precision".to_string()
            } else if f.is_infinite() {
                if *f > 0.0 {
                    "'Infinity'::double precision".to_string()
                } else {
                    "'-Infinity'::double precision".to_string()
                }
            } else {
                format!("{:e}::double precision", f)
            }
        }
        TypedValue::Instant(micros) => sql_instant_from_micros(&micros.to_string()),
        TypedValue::Text(s) => format!("'{}'", sql_escape_str(s)),
        TypedValue::Keyword(s) => format!("'{}'", sql_escape_str(s)),
        TypedValue::Uuid(u) => format!("'{}'::uuid", u),
        TypedValue::Bytes(b) => format!("decode('{}','hex')", hex::encode(b)),
    }
}

/// The current_<type> projection table name for a TypedValue.
fn current_projection_table(v: &TypedValue) -> &'static str {
    match v {
        TypedValue::Ref(_) => "current_ref",
        TypedValue::Boolean(_) => "current_boolean",
        TypedValue::Long(_) => "current_long",
        TypedValue::Double(_) => "current_double",
        TypedValue::Instant(_) => "current_instant",
        TypedValue::Text(_) => "current_text",
        TypedValue::Keyword(_) => "current_keyword",
        TypedValue::Uuid(_) => "current_uuid",
        TypedValue::Bytes(_) => "current_bytes",
    }
}

/// Prune ALL prior projection rows for a (store_id, e, a) on a :db/noHistory
/// cardinality-one attribute. Because each distinct value is its own
/// projection PK (store_id,e,a,v), replacing the value would otherwise leave
/// the old projection row behind (the normal retraction-driven delete is
/// skipped for noHistory). The caller's subsequent projection upsert
/// re-inserts the current value.
fn prune_projection_ea(
    e: i64,
    a: i64,
    type_hint: &TypedValue,
    schema: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let store_id = get_store_id_from_schema(schema)?;
    let table = current_projection_table(type_hint);
    Spi::run_with_args(
        &format!(
            "DELETE FROM {}.{} WHERE store_id = $1 AND e = $2 AND a = $3",
            schema, table
        ),
        &[
            DatumWithOid::from(store_id),
            DatumWithOid::from(e),
            DatumWithOid::from(a),
        ],
    )?;
    Ok(())
}

/// The append-only log table name for a TypedValue.
fn log_table_for(v: &TypedValue) -> &'static str {
    match v {
        TypedValue::Ref(_) => "datoms_ref_new",
        TypedValue::Boolean(_) => "datoms_boolean_new",
        TypedValue::Long(_) => "datoms_long_new",
        TypedValue::Double(_) => "datoms_double_new",
        TypedValue::Instant(_) => "datoms_instant_new",
        TypedValue::Text(_) => "datoms_text_new",
        TypedValue::Keyword(_) => "datoms_keyword_new",
        TypedValue::Uuid(_) => "datoms_uuid_new",
        TypedValue::Bytes(_) => "datoms_bytes_new",
    }
}

/// Prune ALL prior log rows for a (store_id, e, a) on a :db/noHistory
/// cardinality-one attribute, before the new assertion is written. noHistory
/// keeps no assert/retract trail -- only the current value survives in the
/// log (and the projection). `type_hint` selects the typed log table; a
/// cardinality-one attribute's type is fixed.
fn prune_no_history_ea(
    e: i64,
    a: i64,
    type_hint: &TypedValue,
    schema: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let store_id = get_store_id_from_schema(schema)?;
    let table = log_table_for(type_hint);
    Spi::run_with_args(
        &format!(
            "DELETE FROM {}.{} WHERE store_id = $1 AND e = $2 AND a = $3",
            schema, table
        ),
        &[
            DatumWithOid::from(store_id),
            DatumWithOid::from(e),
            DatumWithOid::from(a),
        ],
    )?;
    Ok(())
}

/// Prune prior log rows for a specific (store_id, e, a, v) on a :db/noHistory
/// cardinality-many attribute, so re-assertion of the same value doesn't
/// accumulate a history trail. Only the exact value is pruned; other live
/// values for the same (e, a) are untouched.
fn prune_no_history_eav(
    e: i64,
    a: i64,
    v: &TypedValue,
    schema: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let store_id = get_store_id_from_schema(schema)?;
    let table = log_table_for(v);
    let v_sql = typed_value_sql_literal(v);
    // v_sql is a SQL literal (escaped for text/keyword, decode() for bytes,
    // numeric/typed literals otherwise) produced by the same helper the
    // batch insert uses, so it is safe to interpolate.
    Spi::run_with_args(
        &format!(
            "DELETE FROM {}.{} WHERE store_id = $1 AND e = $2 AND a = $3 AND v = {}",
            schema, table, v_sql
        ),
        &[
            DatumWithOid::from(store_id),
            DatumWithOid::from(e),
            DatumWithOid::from(a),
        ],
    )?;
    Ok(())
}

/// Maintain the current-state projection from the batch of (e,a,v,tx,added)
/// rows just written to the log.
///
/// Assertions (added=true) upsert into mentat.current_<type>; retractions
/// (added=false) delete the matching (store_id,e,a,v) projection row.
///
/// Batched per type table (one INSERT ... ON CONFLICT and one DELETE per
/// type that appears in the batch) so a 463-datom tx issues at most ~18
/// statements, not 463. Cardinality-one replace is expressed in the log as
/// a retraction of the old value + an assertion of the new; the
/// corresponding projection ops (delete old v, upsert new v) leave exactly
/// one row per (e,a) -- the PK (store_id,e,a,v) does not enforce that, the
/// transact path's cardinality handling does, identically to how it governs
/// the log.
fn maintain_current_projection(
    rows: &[(i64, i64, TypedValue, i64, bool)],
    schema: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if rows.is_empty() {
        return Ok(());
    }
    let store_id = get_store_id_from_schema(schema)?;

    // Per-type accumulators. Upserts are keyed by their conflict tuple
    // (store_id,e,a,v) so a single INSERT ... ON CONFLICT never lists the
    // same row twice (PostgreSQL rejects that with "ON CONFLICT DO UPDATE
    // command cannot affect row a second time"). The last write in the
    // batch for a given conflict key wins (highest tx, since rows are in
    // assertion order).
    //
    // Ordered maps: every transaction writes the tables, and the rows within
    // each, in one order, so two writers of the same cardinality-many values
    // wait for each other instead of deadlocking on the primary key (#411).
    use std::collections::BTreeMap;
    // table -> ( (e,a,v_sql) -> values_row )
    let mut upserts: BTreeMap<&'static str, BTreeMap<(i64, i64, String), String>> = BTreeMap::new();
    // table -> set of (e,a,v_sql) delete tuples (dedup via map key)
    let mut deletes: BTreeMap<&'static str, BTreeMap<(i64, i64, String), String>> = BTreeMap::new();

    for (e, a, v, tx, added) in rows {
        let table = current_projection_table(v);
        let v_sql = typed_value_sql_literal(v);
        let key = (*e, *a, v_sql.clone());
        if *added {
            // Last assertion of this (e,a,v) in the batch wins. Also drop any
            // pending delete of the same key (retract-then-reassert in one tx
            // ends with the value live).
            deletes.get_mut(table).map(|m| m.remove(&key));
            upserts
                .entry(table)
                .or_default()
                .insert(key, format!("({},{},{},{},{})", store_id, e, a, v_sql, tx));
        } else {
            // Retraction. Drop any pending upsert of the same key (assert-then-
            // retract in one tx ends with the value gone), and queue a delete.
            upserts.get_mut(table).map(|m| m.remove(&key));
            deletes
                .entry(table)
                .or_default()
                .insert(key, format!("({},{},{},{})", store_id, e, a, v_sql));
        }
    }

    // Apply deletes first, then upserts: within a single tx a value can be
    // retracted then re-asserted (cardinality-many) or replaced
    // (cardinality-one: old retracted, new asserted). Deleting first then
    // upserting yields the correct final set in both cases.
    for (table, tuples) in &deletes {
        if tuples.is_empty() {
            continue;
        }
        let rows_sql: Vec<&String> = tuples.values().collect();
        let joined = rows_sql
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(",");
        Spi::run(&format!(
            "DELETE FROM {}.{} WHERE (store_id,e,a,v) IN (VALUES {})",
            schema, table, joined
        ))?;
    }
    for (table, vals) in &upserts {
        if vals.is_empty() {
            continue;
        }
        let rows_sql: Vec<&String> = vals.values().collect();
        let joined = rows_sql
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(",");
        Spi::run(&format!(
            "INSERT INTO {}.{} (store_id,e,a,v,tx) VALUES {} \
             ON CONFLICT (store_id,e,a,v) DO UPDATE SET tx = EXCLUDED.tx",
            schema, table, joined
        ))?;
    }

    Ok(())
}

/// Get the column name for a TypedValue.
#[expect(dead_code, reason = "Utility for future direct-insert optimization")]
fn typed_value_column(v: &TypedValue) -> &'static str {
    match v {
        TypedValue::Ref(_) => "v_ref",
        TypedValue::Boolean(_) => "v_bool",
        TypedValue::Long(_) => "v_long",
        TypedValue::Double(_) => "v_double",
        TypedValue::Instant(_) => "v_instant",
        TypedValue::Text(_) => "v_text",
        TypedValue::Keyword(_) => "v_keyword",
        TypedValue::Uuid(_) => "v_uuid",
        TypedValue::Bytes(_) => "v_bytes",
    }
}

/// Check for unique constraint violation by looking up existing datom with same (a, v).
/// Reads the current-state projection: the append-only log keeps a value an
/// entity has given up, which would upsert into (or conflict with) its former
/// holder (#393).
///
/// The `schema` parameter is the quoted PostgreSQL schema name.
fn check_unique_typed_value(
    attr_id: i64,
    v: &TypedValue,
    schema: &str,
) -> Result<Option<i64>, Box<dyn std::error::Error + Send + Sync>> {
    // Get store_id from schema
    let store_id = get_store_id_from_schema(schema)?;

    // Query the appropriate type-specific table based on value type
    let result = match v {
        TypedValue::Ref(id) => Spi::get_one_with_args::<i64>(
            &format!(
                "SELECT e FROM {schema}.current_ref \
                 WHERE store_id = $1 AND a = $2 AND v = $3 LIMIT 1"
            ),
            &[
                DatumWithOid::from(store_id),
                DatumWithOid::from(attr_id),
                DatumWithOid::from(*id),
            ],
        ),
        TypedValue::Boolean(b) => Spi::get_one_with_args::<i64>(
            &format!(
                "SELECT e FROM {schema}.current_boolean \
                 WHERE store_id = $1 AND a = $2 AND v = $3 LIMIT 1"
            ),
            &[
                DatumWithOid::from(store_id),
                DatumWithOid::from(attr_id),
                DatumWithOid::from(*b),
            ],
        ),
        TypedValue::Long(n) => Spi::get_one_with_args::<i64>(
            &format!(
                "SELECT e FROM {schema}.current_long \
                 WHERE store_id = $1 AND a = $2 AND v = $3 LIMIT 1"
            ),
            &[
                DatumWithOid::from(store_id),
                DatumWithOid::from(attr_id),
                DatumWithOid::from(*n),
            ],
        ),
        TypedValue::Double(f) => Spi::get_one_with_args::<i64>(
            &format!(
                "SELECT e FROM {schema}.current_double \
                 WHERE store_id = $1 AND a = $2 AND v = $3 LIMIT 1"
            ),
            &[
                DatumWithOid::from(store_id),
                DatumWithOid::from(attr_id),
                DatumWithOid::from(*f),
            ],
        ),
        TypedValue::Text(s) => Spi::get_one_with_args::<i64>(
            &format!(
                "SELECT e FROM {schema}.current_text \
                 WHERE store_id = $1 AND a = $2 AND v = $3 LIMIT 1"
            ),
            &[
                DatumWithOid::from(store_id),
                DatumWithOid::from(attr_id),
                DatumWithOid::from(s.as_str()),
            ],
        ),
        TypedValue::Keyword(s) => Spi::get_one_with_args::<i64>(
            &format!(
                "SELECT e FROM {schema}.current_keyword \
                 WHERE store_id = $1 AND a = $2 AND v = $3 LIMIT 1"
            ),
            &[
                DatumWithOid::from(store_id),
                DatumWithOid::from(attr_id),
                DatumWithOid::from(s.as_str()),
            ],
        ),
        TypedValue::Instant(micros) => Spi::get_one_with_args::<i64>(
            &format!(
                "SELECT e FROM {schema}.current_instant \
                 WHERE store_id = $1 AND a = $2 AND v = {} LIMIT 1",
                sql_instant_from_micros("$3")
            ),
            &[
                DatumWithOid::from(store_id),
                DatumWithOid::from(attr_id),
                DatumWithOid::from(*micros),
            ],
        ),
        TypedValue::Uuid(u) => {
            let uuid_str = u.to_string();
            Spi::get_one_with_args::<i64>(
                &format!(
                    "SELECT e FROM {schema}.current_uuid \
                     WHERE store_id = $1 AND a = $2 AND v = $3::UUID LIMIT 1"
                ),
                &[
                    DatumWithOid::from(store_id),
                    DatumWithOid::from(attr_id),
                    DatumWithOid::from(uuid_str.as_str()),
                ],
            )
        }
        TypedValue::Bytes(b) => Spi::get_one_with_args::<i64>(
            &format!(
                "SELECT e FROM {schema}.current_bytes \
                 WHERE store_id = $1 AND a = $2 AND v = $3 LIMIT 1"
            ),
            &[
                DatumWithOid::from(store_id),
                DatumWithOid::from(attr_id),
                DatumWithOid::from(b.clone()),
            ],
        ),
    }
    .ok()
    .flatten();

    Ok(result)
}

/// Read a TypedValue from an SPI row given the type tag and the starting column offset.
/// The columns starting at (offset+1) are: v_ref, v_bool, v_long, v_double, v_text, v_keyword, v_instant, v_uuid, v_bytes
/// (pgrx SPI columns are 1-based, so offset=2 means v_ref is at column 3)
fn read_typed_value_from_row(
    row: &pgrx::spi::SpiHeapTupleData<'_>,
    type_tag: i16,
    offset: usize,
) -> Result<TypedValue, Box<dyn std::error::Error + Send + Sync>> {
    match type_tag {
        0 => {
            let v: i64 = row.get(offset + 1)?.ok_or("Missing v_ref")?;
            Ok(TypedValue::Ref(v))
        }
        1 => {
            let v: bool = row.get(offset + 2)?.ok_or("Missing v_bool")?;
            Ok(TypedValue::Boolean(v))
        }
        2 => {
            let v: i64 = row.get(offset + 3)?.ok_or("Missing v_long")?;
            Ok(TypedValue::Long(v))
        }
        3 => {
            let v: f64 = row.get(offset + 4)?.ok_or("Missing v_double")?;
            Ok(TypedValue::Double(v))
        }
        4 => {
            // Read v_instant - we can read it as i64 microseconds via extract epoch
            // pgrx TimestampWithTimeZone is internally stored as i64 microseconds from Postgres epoch (2000-01-01)
            // We need Unix epoch microseconds, so we'll read it differently.
            // Option: read the column as a String and parse, or use the internal representation.
            // pgrx::datum::TimestampWithTimeZone can be converted to i64 (microseconds from PG epoch)
            let v: pgrx::datum::TimestampWithTimeZone =
                row.get(offset + 7)?.ok_or("Missing v_instant")?;
            // PG epoch is 2000-01-01 00:00:00 UTC, Unix epoch is 1970-01-01
            // Difference: 946684800 seconds = 946684800_000_000 microseconds
            let pg_epoch_offset_micros: i64 = 946_684_800_000_000;
            let pg_micros: i64 = v.into();
            let unix_micros = pg_micros + pg_epoch_offset_micros;
            Ok(TypedValue::Instant(unix_micros))
        }
        7 => {
            let v: String = row.get(offset + 5)?.ok_or("Missing v_text")?;
            Ok(TypedValue::Text(v))
        }
        8 => {
            let v: String = row.get(offset + 6)?.ok_or("Missing v_keyword")?;
            Ok(TypedValue::Keyword(v))
        }
        10 => {
            let v: pgrx::Uuid = row.get(offset + 8)?.ok_or("Missing v_uuid")?;
            let bytes: [u8; 16] = *v.as_bytes();
            Ok(TypedValue::Uuid(uuid::Uuid::from_bytes(bytes)))
        }
        11 => {
            let v: Vec<u8> = row.get(offset + 9)?.ok_or("Missing v_bytes")?;
            Ok(TypedValue::Bytes(v))
        }
        _ => Err(format!("Unknown type tag: {}", type_tag).into()),
    }
}
