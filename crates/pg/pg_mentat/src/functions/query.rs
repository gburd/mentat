use crate::error::MentatError;
use crate::functions::compile::{var_names, Compiler, Inputs, Rows};
use crate::functions::find::{self, element_name, has_aggregates, Cell, Column, Window};
use crate::functions::store_management::{get_schema_for_store, quote_ident};
use crate::functions::value::{Lit, Scalar, Style, Ty};
use edn::query::{
    Binding, FindSpec, FnArg, Limit, Offset, ParsedQuery, PatternNonValuePlace, PatternValuePlace,
    Variable, WhereClause,
};
use lru::LruCache;
use pgrx::datum::DatumWithOid;
use pgrx::prelude::*;
use pgrx::spi::OwnedPreparedStatement;
use pgrx::JsonB;
use pgrx::PgMemoryContexts;
use serde_json::json;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::num::NonZeroUsize;

type Error = Box<dyn std::error::Error + Send + Sync>;

// ============================================================================
// Prepared Statement Cache
// ============================================================================

/// Cache entry storing a prepared statement and hit count for diagnostics.
struct CacheEntry {
    stmt: OwnedPreparedStatement,
    hits: u64,
}

/// Maximum number of prepared statements to cache per backend.
/// After this limit, the least-recently-used plan is evicted.
const STMT_CACHE_CAPACITY: usize = 256;

// Thread-local prepared statement cache.
//
// Keyed by the generated SQL string and its parameters' type OIDs: a plan is
// prepared for its parameter types, and one SQL text can be bound with
// different types (`[(= ?v ?x)]` with a string, then an integer input). A
// plan run with another type's Datum crashed the backend or compared the
// wrong column. And by the current user: PostgreSQL checks schema USAGE only
// when a query is parsed (table privileges each time a plan runs), so another
// user's plan let a role without USAGE on mentat_<store> read it (#402). The
// cache is emptied when a role changes: a REVOKE of a role membership does
// not invalidate a kept plan. Since PostgreSQL backends
// are single-threaded, a `RefCell` is sufficient (no `Mutex` needed).
// `OwnedPreparedStatement` uses `SPI_keepplan` to persist the plan in
// `TopMemoryContext`, so it survives across SPI connection lifetimes.
//
// Bounded by `STMT_CACHE_CAPACITY` via LRU eviction to prevent unbounded
// memory growth in long-running backends under connection poolers.
thread_local! {
    static STMT_CACHE: RefCell<LruCache<String, CacheEntry>> =
        RefCell::new(LruCache::new(
            // SAFETY: constant is non-zero
            NonZeroUsize::new(STMT_CACHE_CAPACITY).unwrap_or(NonZeroUsize::MIN)
        ));
    /// The role generation the cached plans were made under.
    static STMT_CACHE_GEN: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Clear the prepared statement cache.
/// Called when schema changes invalidate cached plans.
pub fn clear_stmt_cache() {
    STMT_CACHE.with(|cache| {
        cache.borrow_mut().clear();
    });
}

/// Execute a SQL query using the prepared statement cache.
///
/// If a prepared statement for the given SQL already exists in the cache,
/// reuse it. Otherwise, prepare a new statement, cache it via `SPI_keepplan`,
/// and execute it.
///
/// Returns the `SpiTupleTable` for the caller to iterate over.
fn execute_cached_query<'a>(
    client: &pgrx::spi::SpiClient<'a>,
    sql: &str,
    params: &[DatumWithOid<'_>],
    complexity: &QueryComplexity,
) -> Result<pgrx::spi::SpiTupleTable<'a>, pgrx::spi::SpiError> {
    // SPI_prepare'd (cached) plans are made without CURSOR_OPT_PARALLEL_OK,
    // so they never run in parallel; one-shot SPI_execute_with_args plans
    // may. Aggregates scan whole attributes, where parallel workers pay off
    // (q3 at 10M datoms: 214 ms serial vs 65 ms parallel) and a ~0.2 ms
    // replan does not matter, so they skip the plan cache.
    // ponytail: aggregates only; big non-aggregate scans stay serial until
    // pgrx exposes SPI_prepare_cursor (then cache with PARALLEL_OK instead).
    if complexity.has_aggregates {
        return client.select(sql, None, params);
    }
    // Try to execute with a cached statement.
    // The borrow of the RefCell is scoped to the closure and released
    // before the SpiTupleTable is used (it references SPI memory, not the plan).
    let arg_types: Vec<PgOid> = params
        .iter()
        .map(|p| PgOid::from_untagged(p.oid()))
        .collect();
    let (user, gen) = crate::cache::plan_cache_scope();
    if STMT_CACHE_GEN.with(|g| g.replace(gen)) != gen {
        clear_stmt_cache();
    }
    let key = stmt_cache_key(sql, &arg_types, user);
    let cached_result: Option<Result<pgrx::spi::SpiTupleTable<'a>, _>> = STMT_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(entry) = cache.get_mut(&key) {
            entry.hits += 1;
            // Execute using the cached prepared statement.
            // SPI_execute_plan copies what it needs from the plan;
            // the returned SpiTupleTable only references SPI memory context.
            Some(client.select(&entry.stmt, None, params))
        } else {
            None
        }
    });

    if let Some(result) = cached_result {
        crate::monitoring::record_stmt_cache_hit();
        return result;
    }

    // Cache miss: prepare, execute, then cache the plan.
    crate::monitoring::record_stmt_cache_miss();
    let prepared = client.prepare(sql, &arg_types)?;

    // Execute using the borrowed prepared statement (does not consume it).
    let result = client.select(&prepared, None, params)?;

    // Keep the plan (moves it to TopMemoryContext) and cache it.
    // LRU eviction ensures we never exceed STMT_CACHE_CAPACITY entries.
    let owned = prepared.keep();
    STMT_CACHE.with(|cache| {
        cache.borrow_mut().put(
            key,
            CacheEntry {
                stmt: owned,
                hits: 0,
            },
        );
    });

    Ok(result)
}

/// Run `sql` with a cached plan.
pub(crate) fn select_cached<'a>(
    client: &pgrx::spi::SpiClient<'a>,
    sql: &str,
    params: &[DatumWithOid<'_>],
) -> Result<pgrx::spi::SpiTupleTable<'a>, pgrx::spi::SpiError> {
    execute_cached_query(client, sql, params, &QueryComplexity::default())
}

/// The plan cache key: the SQL text, then a NUL, the parameter type OIDs, a
/// NUL and the user's OID (SQL text holds no NUL, so the stats' SQL prefix is
/// the text itself).
fn stmt_cache_key(sql: &str, arg_types: &[PgOid], user: u32) -> String {
    let oids: Vec<String> = arg_types.iter().map(|t| t.value().to_string()).collect();
    format!("{sql}\0{}\0{user}", oids.join(","))
}

/// Run a single-column `SELECT` through *read-only* SPI and return the first
/// `i64`, or `None`.
///
/// Why this exists instead of `Spi::get_one_with_args`: that helper routes
/// through `Spi::connect_mut` -> `SpiClient::update` -> `Spi::mark_mutable` ->
/// `pg_sys::GetCurrentTransactionId()`, which *assigns* an XID and raises
/// "cannot assign TransactionIds during recovery" on a hot-standby. Every
/// query resolves its store_id (and, for lookup refs, resolves entities), so
/// those reads tainted the whole Datalog read path. `client.select` runs
/// `SPI_execute_with_args(..., read_only = true, ...)` and never marks the
/// transaction mutable, so it is standby-safe. Shared by the pull, entity,
/// and time-travel read paths, which resolve store_id the same way.
pub(crate) fn select_one_i64_ro(sql: &str, args: &[DatumWithOid<'_>]) -> Option<i64> {
    Spi::connect(|client| client.select(sql, Some(1), args)?.first().get_one::<i64>())
        .ok()
        .flatten()
}

/// `name` (a function or type of extension `ext`) qualified with the schema
/// `ext` is installed in, for the SQL edn_q generates: on PostgreSQL 17
/// CREATE / REFRESH MATERIALIZED VIEW run it with search_path = pg_catalog,
/// pg_temp, as do the pinned trigger functions, so a bare name is not found
/// (#382). The bare name when `ext` isn't installed: the query then fails
/// with PostgreSQL's own "does not exist", as before.
pub(crate) fn ext_qualified(ext: &str, name: &str) -> String {
    match crate::functions::virtual_tables::extension_schema(ext) {
        Some(schema) => format!("{schema}.{name}"),
        None => name.to_string(),
    }
}

/// Operator `op` of extension `ext`, as `OPERATOR(schema.op)` (see
/// [`ext_qualified`]); the bare operator when `ext` isn't installed.
pub(crate) fn ext_operator(ext: &str, op: &str) -> String {
    match crate::functions::virtual_tables::extension_schema(ext) {
        Some(schema) => format!("OPERATOR({schema}.{op})"),
        None => op.to_string(),
    }
}

/// Resolve a schema_prefix (e.g., "mentat." or "\"mentat_foo\".") to a store_id.
///
/// New type-specific tables live in the `mentat` schema and use `store_id` for
/// multi-store isolation. This helper extracts the store name from schema_prefix,
/// queries the `mentat.stores` table, and returns the store_id.
///
/// The result is cached in a thread-local to avoid repeated SPI lookups within
/// the same backend session.
pub(crate) fn resolve_store_id(
    schema_prefix: &str,
) -> Result<i64, Box<dyn std::error::Error + Send + Sync>> {
    // Extract schema name: "mentat." -> "mentat", "\"mentat_foo\"." -> "mentat_foo"
    let schema = schema_prefix.trim_end_matches('.');
    let schema = schema.trim_matches('"');

    let store_name = if schema == "mentat" {
        "default"
    } else if let Some(name) = schema.strip_prefix("mentat_") {
        name
    } else {
        return Err(MentatError::InvalidQuery {
            message: format!("Cannot resolve store_id for schema '{}'", schema),
            suggestion: Some("Schema must be 'mentat' or 'mentat_*'".to_string()),
        }
        .into());
    };

    let store_id: Option<i64> = select_one_i64_ro(
        "SELECT store_id FROM mentat.stores WHERE store_name = $1",
        &[DatumWithOid::from(store_name)],
    );

    store_id.ok_or_else(|| {
        Box::new(MentatError::InvalidQuery {
            message: format!("Store '{}' not found in mentat.stores", store_name),
            suggestion: Some("Create the store first with mentat_create_store()".to_string()),
        }) as Box<dyn std::error::Error + Send + Sync>
    })
}

/// Extract a store name from a schema_prefix for use with the schema cache.
///
/// `"mentat."` -> `"default"`, `"\"mentat_foo\"."` -> `"foo"`.
fn store_name_from_prefix(schema_prefix: &str) -> &str {
    let schema = schema_prefix.trim_end_matches('.');
    let schema = schema.trim_matches('"');
    if schema == "mentat" {
        "default"
    } else {
        schema.strip_prefix("mentat_").unwrap_or("default")
    }
}

// ============================================================================
// Query Complexity and Optimizer Hints
// ============================================================================

/// Describes the complexity of a generated SQL query, used to decide
/// which optimizer hints (SET LOCAL) to apply before execution.
#[derive(Default)]
struct QueryComplexity {
    /// Number of datom table joins (pattern clauses).
    join_count: usize,
    /// Whether the query uses aggregates (COUNT, SUM, etc.).
    has_aggregates: bool,
    /// Whether the query uses CTEs (recursive rules).
    has_cte: bool,
    /// Whether the query uses UNION (OR-join clauses).
    has_union: bool,
}

impl QueryComplexity {
    /// A query is considered "complex" when it has multiple joins,
    /// aggregates, CTEs, or unions -- situations where extra work_mem
    /// and index-scan encouragement tend to help.
    fn is_complex(&self) -> bool {
        self.join_count > 2 || self.has_aggregates || self.has_cte || self.has_union
    }
}

/// Datalog-level query plan exposed by `mentat_explain`.
/// Captures the clause structure, join variables, and table strategy
/// before SQL generation, giving users visibility into the Datalog
/// compilation decisions.
#[derive(Default, serde::Serialize)]
struct DatalogPlan {
    /// Pattern clauses with their table and variable info.
    patterns: Vec<PatternInfo>,
    /// Variables that appear in 2+ patterns (join points).
    join_variables: Vec<String>,
    /// Predicate expressions (e.g. `[(>= ?age 30)]`).
    predicates: Vec<String>,
    /// Number of NOT clauses.
    not_clauses: usize,
    /// Number of OR branches.
    or_branches: usize,
    /// Ground bindings: variable → constant value.
    ground_bindings: HashMap<String, String>,
    /// Where-function expressions (fulltext, arithmetic).
    where_functions: Vec<String>,
    /// Complexity summary.
    complexity: ComplexityInfo,
}

/// Per-pattern metadata for the Datalog plan.
#[derive(Default, serde::Serialize)]
struct PatternInfo {
    /// Pattern index (0-based).
    idx: usize,
    /// Target table (e.g. "datoms_long_new" or "union_all").
    table: String,
    /// Attribute (e.g. ":person/age" or "variable").
    attribute: String,
    /// Position → variable name mappings (e.g. "entity" → "?e").
    variables: HashMap<String, String>,
}

/// Complexity breakdown for the Datalog plan.
#[derive(Default, serde::Serialize)]
struct ComplexityInfo {
    /// Number of pattern joins.
    joins: usize,
    /// Whether the query uses aggregates.
    aggregates: bool,
    /// Whether the query uses CTEs (rules).
    cte: bool,
    /// Whether the query uses UNION (OR clauses).
    union_all: bool,
}

/// Apply optimizer hints and resource limits before executing a Mentat query.
///
/// Sets transaction-local GUCs (`SET LOCAL` semantics) via
/// `pg_sys::set_config_option` with `GUC_ACTION_LOCAL`, NOT via a SQL
/// `SET LOCAL` statement. The reason: a SQL `SET` executed through SPI is
/// rejected with "SET is not allowed in a non-volatile function" once the
/// query path runs under read-only SPI (which it now does so Datalog reads
/// work on a hot-standby, where `Spi::update`/`mark_mutable` would assign an
/// XID and fail with "cannot assign TransactionIds during recovery").
/// `set_config_option` changes the GUC directly in C, which is permitted in
/// a read-only/recovery transaction and reverts automatically at
/// transaction end. This keeps the whole Datalog query path standby-safe
/// without breaking the resource limits.
///
/// Resource limits applied:
/// - `statement_timeout`: prevents runaway queries (mentat.query_timeout_ms)
/// - `temp_file_limit`: prevents disk exhaustion (mentat.temp_file_limit)
/// - `enable_seqscan = off`: encourage index usage on datoms table
/// - `work_mem`: increased for complex queries (mentat.default_work_mem)
///
/// Note: Recursive CTE depth is controlled via the LIMIT clause in the CTE
/// output (see recursive_queries.rs), governed by `mentat.max_recursion_depth`.
fn set_local_guc(name: &str, value: &str) {
    let Ok(c_name) = std::ffi::CString::new(name) else {
        return;
    };
    let Ok(c_value) = std::ffi::CString::new(value) else {
        return;
    };
    // Set with the caller's own privilege: PGC_SUSET for superusers, else
    // PGC_USERSET, exactly as a SQL `SET LOCAL` would. A parameter the caller
    // may not set (temp_file_limit is PGC_SUSET) is then refused, and the
    // refusal must not abort the query: these are best-effort limits and
    // hints, not correctness requirements. elevel 0 with a session source
    // would be promoted to ERROR inside set_config_option, so pass DEBUG1
    // explicitly; set_config_option returns 0 on refusal.
    //
    // Before 1.6.2 this passed PGC_USERSET with elevel 0, so every
    // edn_q by a non-superuser failed with `permission denied to set
    // parameter "temp_file_limit"` (on PG15+ superusers passed the ACL check;
    // on PG13/14 even superusers failed).
    //
    // SAFETY: name/value are valid NUL-terminated C strings for the duration
    // of the call. set_config_option with GUC_ACTION_LOCAL is the C-level
    // equivalent of `SET LOCAL` and is safe in a read-only / recovery
    // transaction.
    unsafe {
        let context = if pgrx::pg_sys::superuser() {
            pgrx::pg_sys::GucContext::PGC_SUSET
        } else {
            pgrx::pg_sys::GucContext::PGC_USERSET
        };
        pgrx::pg_sys::set_config_option(
            c_name.as_ptr(),
            c_value.as_ptr(),
            context,
            pgrx::pg_sys::GucSource::PGC_S_SESSION,
            pgrx::pg_sys::GucAction::GUC_ACTION_LOCAL,
            true,
            pgrx::pg_sys::DEBUG1 as i32,
            false,
        );
    }
}

fn apply_optimizer_hints(_client: &pgrx::spi::SpiClient<'_>, complexity: &QueryComplexity) {
    // --- Resource limits (always applied, regardless of optimizer hints setting) ---

    // Statement timeout: prevents runaway queries
    let timeout_ms = crate::planner::query_timeout_ms();
    if timeout_ms > 0 {
        set_local_guc("statement_timeout", &timeout_ms.to_string());
    }

    // Temp file limit: prevents disk exhaustion from large sorts/hash joins
    let temp_limit = crate::planner::temp_file_limit();
    if temp_limit.chars().all(|c| c.is_ascii_alphanumeric()) {
        set_local_guc("temp_file_limit", &temp_limit);
    }

    // --- Optimizer hints (only when enabled) ---

    if !crate::planner::optimizer_hints_enabled() {
        return;
    }

    // For any Mentat query that touches the datoms table, discourage
    // sequential scans so the planner prefers the covering indexes
    // (EAVT, AEVT, AVET, VAET).
    set_local_guc("enable_seqscan", "off");

    // For complex queries, bump work_mem to allow larger in-memory
    // sorts and hash tables.
    if complexity.is_complex() {
        let work_mem = crate::planner::default_work_mem();
        // Defensive: only pass values that look like a memory size
        // (digits optionally followed by a unit suffix).
        if work_mem.chars().all(|c| c.is_ascii_alphanumeric()) {
            set_local_guc("work_mem", &work_mem);
        }
    }
}

/// Temporal query options parsed from the inputs JSON parameter.
#[derive(Default)]
pub(crate) struct TemporalOption {
    /// If set, only include datoms with tx <= as_of_tx
    pub(crate) as_of: Option<i64>,
    /// If set, only include datoms with tx > since_tx
    pub(crate) since: Option<i64>,
    /// If true, include retracted datoms (added = false) and don't filter by tx
    pub(crate) history: bool,
}

/// The query's options: its inputs JSON but for `"inputs"`.
#[derive(Default)]
struct QueryOptions {
    temporal: TemporalOption,
    /// Overrides the query's own :limit and :offset.
    window: Window,
    tagged: bool,
}

/// Parse the options from the inputs JSON parameter. An unknown key or a
/// value of the wrong type is an error: ignored, the query would answer
/// another question.
fn parse_options(inputs: &serde_json::Value) -> Result<QueryOptions, Error> {
    use serde_json::Value as J;
    let invalid = |message: String| -> Error {
        Box::new(MentatError::InvalidQuery {
            message,
            suggestion: Some(
                "Options are {\"inputs\": [..], \"asOf\": tx, \"since\": tx, \
                 \"history\": bool, \"limit\": n, \"offset\": n, \"tagged\": bool}."
                    .to_string(),
            ),
        })
    };
    let mut opts = QueryOptions::default();
    let Some(obj) = inputs.as_object() else {
        return Ok(opts);
    };
    let flag = |k: &str, v: &J| {
        v.as_bool()
            .ok_or_else(|| invalid(format!("\"{k}\" must be a boolean, got {v}")))
    };
    for (k, v) in obj {
        match (k.as_str(), v) {
            (_, J::Null) | ("inputs", _) => {}
            ("asOf" | "since", v) => {
                let t = v
                    .as_i64()
                    .ok_or_else(|| invalid(format!("\"{k}\" must be an integer tx id, got {v}")))?;
                if k == "asOf" {
                    opts.temporal.as_of = Some(t);
                } else {
                    opts.temporal.since = Some(t);
                }
            }
            ("limit" | "offset", v) => {
                let n = v.as_i64().filter(|n| *n >= 0).ok_or_else(|| {
                    invalid(format!("\"{k}\" must be a non-negative integer, got {v}"))
                })?;
                if k == "limit" {
                    opts.window.limit = Some(n);
                } else {
                    opts.window.offset = Some(n);
                }
            }
            ("history", v) => opts.temporal.history = flag(k, v)?,
            ("tagged", v) => opts.tagged = flag(k, v)?,
            (other, _) => return Err(invalid(format!("unknown option \"{other}\""))),
        }
    }
    Ok(opts)
}

/// A binding form of `:in` as the user wrote it.
fn binding_form(b: &Binding) -> String {
    let vars = |vs: &[edn::query::VariableOrPlaceholder]| {
        let names: Vec<String> = var_names(vs)
            .into_iter()
            .map(|v| v.unwrap_or_else(|| "_".to_string()))
            .collect();
        names.join(" ")
    };
    match b {
        Binding::BindScalar(v) => v.to_string(),
        Binding::BindColl(v) => format!("[{v} ...]"),
        Binding::BindTuple(vs) => format!("[{}]", vars(vs)),
        Binding::BindRel(vs) => format!("[[{}]]", vars(vs)),
    }
}

/// The values of the query's `:in`, from the positional "inputs" array: one
/// element per binding form (a source like `$` is not one). Given `:in $
/// ?name [?age ...]`, `{"inputs": ["Alice", [30, 40]]}`.
///
/// As in Datomic, every binding needs exactly one value, and a tuple exactly
/// as many as it has places: a variable left without one would constrain
/// nothing and match every datom.
fn parse_inputs(parsed: &ParsedQuery, inputs_json: &serde_json::Value) -> Result<Inputs, Error> {
    let invalid = |message: String| -> Error {
        Box::new(MentatError::InvalidQuery {
            message,
            suggestion: Some(
                "Pass one value per :in binding, in order: {\"inputs\": [v1, v2, ...]}."
                    .to_string(),
            ),
        })
    };
    let none = Vec::new();
    let arr = match inputs_json.get("inputs") {
        None => &none,
        Some(serde_json::Value::Array(a)) => a,
        Some(other) => return Err(invalid(format!("\"inputs\" must be an array, got {other}"))),
    };
    let (want, got) = (parsed.in_bindings.len(), arr.len());
    if got < want {
        let form = binding_form(&parsed.in_bindings[got]);
        return Err(invalid(format!(
            ":in {form} declared but no input value was given \
             (expected {want} inputs, got {got})"
        )));
    }
    if got > want {
        return Err(invalid(format!(
            "query has {want} :in binding(s) but \"inputs\" has {got} value(s)"
        )));
    }
    // A value that is no array is a list of one.
    let list = |v: &serde_json::Value| match v {
        serde_json::Value::Array(a) => a.clone(),
        v => vec![v.clone()],
    };
    let lits =
        |vs: &[serde_json::Value]| vs.iter().map(Lit::from_json).collect::<Result<Vec<_>, _>>();
    let mut out = Inputs::default();
    for (binding, value) in parsed.in_bindings.iter().zip(arr) {
        let width = |vars: usize, row: &[Lit]| {
            if row.len() == vars {
                return Ok(());
            }
            Err(invalid(format!(
                ":in {} takes {vars} values, got {}",
                binding_form(binding),
                row.len()
            )))
        };
        match binding {
            Binding::BindScalar(v) => out.give(Some(v.to_string()), Lit::from_json(value)?),
            Binding::BindTuple(vars) => {
                let row = lits(&list(value))?;
                width(vars.len(), &row)?;
                for (var, lit) in var_names(vars).into_iter().zip(row) {
                    out.give(var, lit);
                }
            }
            Binding::BindColl(v) => out.rows.push(Rows {
                vars: vec![Some(v.to_string())],
                rows: lits(&list(value))?.into_iter().map(|v| vec![v]).collect(),
            }),
            Binding::BindRel(vars) => {
                let mut rows = Vec::new();
                for row in list(value) {
                    let row = lits(&list(&row))?;
                    width(vars.len(), &row)?;
                    rows.push(row);
                }
                out.rows.push(Rows {
                    vars: var_names(vars),
                    rows,
                });
            }
        }
    }
    Ok(out)
}

/// The rows the query asks for: its :limit and :offset, unless the options
/// have their own.
fn window(parsed: &ParsedQuery, inputs: &Inputs, options: Window) -> Result<Window, Error> {
    let given = |clause: &str, v: &Variable| -> Result<i64, Error> {
        match inputs.lits.get(v.as_str()).map(|lit| lit.as_type(Ty::Long)) {
            Some(Some(Scalar::Long(n))) if n >= 0 => Ok(n),
            _ => Err(format!(
                ":db.error/invalid-{} :{clause} {v} needs a scalar :in input for {v} that is a \
                 non-negative integer.",
                clause
            )
            .into()),
        }
    };
    let fixed = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
    let limit = match (options.limit, &parsed.limit) {
        (Some(n), _) => Some(n),
        (None, Limit::Fixed(n)) => Some(fixed(*n)),
        (None, Limit::Variable(v)) => Some(given("limit", v)?),
        (None, Limit::Unlimited) => None,
    };
    let offset = match (options.offset, &parsed.offset) {
        (Some(n), _) => Some(n),
        (None, Offset::Fixed(n)) => Some(fixed(*n)),
        (None, Offset::Variable(v)) => Some(given("offset", v)?),
        (None, Offset::Unlimited) => None,
    };
    Ok(Window { limit, offset })
}

/// Resolve a store name to a qualified schema prefix (e.g., "mentat." or "mentat_my_store.").
///
/// The prefix includes the trailing dot, ready to be prepended to table names.
pub(crate) fn resolve_schema_prefix(store_name: &str) -> String {
    let schema = get_schema_for_store(store_name);
    format!("{}.", quote_ident(&schema))
}

/// A compiled Datalog query, ready to execute: shared by edn_q (collects
/// the rows into one JSON value) and edn_q_rows (streams them).
struct PreparedQuery {
    parsed: ParsedQuery,
    find_vars: Vec<String>,
    sql: String,
    params: Vec<DatumWithOid<'static>>,
    complexity: QueryComplexity,
    columns: Vec<Column>,
    style: Style,
    temporal: TemporalOption,
    /// The store a find-pull reads.
    store: String,
    /// mentat.max_result_rows applies (no explicit :limit / "limit").
    max_rows: Option<i32>,
}

fn prepare_query(
    query: &str,
    inputs: &serde_json::Value,
    schema_prefix: &str,
) -> Result<PreparedQuery, Error> {
    let parsed = mentat_core::parse_query(query)?;
    let options = parse_options(inputs)?;
    let inputs = parse_inputs(&parsed, inputs)?;
    let window = window(&parsed, &inputs, options.window)?;
    let store = store_name_from_prefix(schema_prefix).to_string();

    let store_id = resolve_store_id(schema_prefix)?;
    let mut compiler = Compiler::new(
        schema_prefix,
        &store,
        store_id,
        &options.temporal,
        &parsed.rules,
    );
    let alternatives = compiler.query(&parsed.where_clauses, inputs)?;
    let found = find::find(&mut compiler, &parsed, &alternatives, window)?;
    compiler.record_statistics();
    let complexity = QueryComplexity {
        join_count: patterns(&parsed).count(),
        has_aggregates: has_aggregates(&parsed.find_spec),
        has_cte: !parsed.rules.is_empty(),
        has_union: alternatives.len() > 1,
    };
    let params = compiler.params.0;
    let mut sql = found.sql;

    // Enforce max result rows as a safety net: with no explicit LIMIT and a
    // positive mentat.max_result_rows, fetch one extra row to detect (and
    // refuse) truncation instead of returning a silently partial answer.
    let max_rows = crate::planner::max_result_rows();
    let max_rows = (!found.limited && max_rows > 0).then_some(max_rows);
    if let Some(m) = max_rows {
        sql.push_str(&format!(" LIMIT {}", i64::from(m) + 1));
    }

    Ok(PreparedQuery {
        find_vars: parsed.find_spec.columns().map(element_name).collect(),
        parsed,
        sql,
        params,
        complexity,
        columns: found.columns,
        style: if options.tagged {
            Style::Tagged
        } else {
            Style::Query
        },
        temporal: options.temporal,
        store,
        max_rows,
    })
}

/// The patterns of the query's :where that are in no or, not or rule.
fn patterns(parsed: &ParsedQuery) -> impl Iterator<Item = &edn::query::Pattern> {
    parsed.where_clauses.iter().filter_map(|c| match c {
        WhereClause::Pattern(p) => Some(p),
        _ => None,
    })
}

impl PreparedQuery {
    fn read_row(&self, row: &pgrx::spi::SpiHeapTupleData<'_>) -> Result<Vec<Cell>, Error> {
        self.columns
            .iter()
            .enumerate()
            .map(|(i, c)| c.read(row, i + 1))
            .collect()
    }

    /// The rows as JSON arrays. Each entity of a find-pull is pulled once.
    fn render(&self, rows: Vec<Vec<Cell>>) -> Result<Vec<serde_json::Value>, Error> {
        let mut pulled: HashMap<usize, HashMap<i64, serde_json::Value>> = HashMap::new();
        for (i, column) in self.columns.iter().enumerate() {
            let Column::Pull(pattern) = column else {
                continue;
            };
            let ids: BTreeSet<i64> = rows
                .iter()
                .filter_map(|r| match r[i] {
                    Cell::One(Scalar::Ref(e)) => Some(e),
                    _ => None,
                })
                .collect();
            let ids: Vec<i64> = ids.into_iter().collect();
            // A pull has edn_pull's instants, unless they are tagged.
            let style = match self.style {
                Style::Tagged => Style::Tagged,
                _ => Style::Pull,
            };
            let maps = crate::functions::pull::pull_entities(
                &self.store,
                pattern,
                &ids,
                &self.temporal,
                style,
            )?;
            pulled.insert(i, ids.into_iter().zip(maps).collect());
        }
        let cell = |i: usize, c: Cell| match (c, pulled.get(&i)) {
            (Cell::One(Scalar::Ref(e)), Some(maps)) => {
                maps.get(&e).cloned().unwrap_or(serde_json::Value::Null)
            }
            (Cell::One(v), _) => v.json(self.style),
            (Cell::List(vs), _) => vs.iter().map(|v| v.json(self.style)).collect(),
            (Cell::Null, _) => serde_json::Value::Null,
        };
        Ok(rows
            .into_iter()
            .map(|r| r.into_iter().enumerate().map(|(i, c)| cell(i, c)).collect())
            .collect())
    }

    /// The rows as text, for SQL views: a value as itself, a pull or a list
    /// as JSON.
    fn render_text(&self, rows: Vec<Vec<Cell>>) -> Result<Vec<Vec<Option<String>>>, Error> {
        let pulls = self.columns.iter().any(|c| matches!(c, Column::Pull(_)));
        if !pulls {
            let text = |c: Cell| match c {
                Cell::Null => None,
                Cell::One(v) => Some(v.text()),
                Cell::List(vs) => {
                    let list: serde_json::Value = vs.iter().map(|v| v.json(self.style)).collect();
                    Some(list.to_string())
                }
            };
            return Ok(rows
                .into_iter()
                .map(|r| r.into_iter().map(text).collect())
                .collect());
        }
        let text = |v: &serde_json::Value| match v {
            serde_json::Value::Null => None,
            serde_json::Value::String(s) => Some(s.clone()),
            v => Some(v.to_string()),
        };
        Ok(self
            .render(rows)?
            .iter()
            .map(|r| r.as_array().into_iter().flatten().map(text).collect())
            .collect())
    }

    fn result_limit_error(&self, limit: i32) -> Error {
        Box::new(MentatError::ResultLimitExceeded {
            limit,
            message: format!(
                "Raise it for this transaction with SET LOCAL mentat.max_result_rows = {} \
                 (0 = unlimited), add :limit to the query or a \"limit\" input, or stream \
                 the rows with edn_q_rows",
                suggest_limit(limit)
            ),
        })
    }
}

/// The next power of ten above `limit` (a round number to suggest).
fn suggest_limit(limit: i32) -> i64 {
    let mut n: i64 = 10;
    while n <= i64::from(limit) {
        n *= 10;
    }
    n
}

fn spi_exec_error(e: pgrx::spi::SpiError) -> Error {
    Box::new(MentatError::InvalidQuery {
        message: format!("SPI execution error: {}", e),
        suggestion: None,
    })
}

/// Run `f` (which executes generated SQL) and, if PostgreSQL aborts it for
/// exceeding temp_file_limit -- which edn_q sets from mentat.temp_file_limit
/// -- re-raise the error naming the mentat GUC and a value to try. Any other
/// error propagates unchanged.
fn with_limit_hints<R>(f: impl FnOnce() -> R + std::panic::UnwindSafe) -> R {
    use pgrx::pg_sys::panic::{CaughtError, ErrorReport};
    use pgrx::PgSqlErrorCode;
    let mut f = Some(f);
    PgTryBuilder::new(std::panic::AssertUnwindSafe(|| (f.take().expect("once"))()))
        .catch_when(PgSqlErrorCode::ERRCODE_CONFIGURATION_LIMIT_EXCEEDED, |e| {
            let current = crate::planner::temp_file_limit();
            let msg = match &e {
                CaughtError::PostgresError(r) | CaughtError::ErrorReport(r) => {
                    r.message().to_string()
                }
                CaughtError::RustPanic { ereport, .. } => ereport.message().to_string(),
            };
            if !msg.contains("temp_file_limit") {
                e.rethrow();
            }
            ErrorReport::new(
                PgSqlErrorCode::ERRCODE_CONFIGURATION_LIMIT_EXCEEDED,
                format!(
                    ":db.error/temp-file-limit-exceeded {msg} (edn_q applies \
                     temp_file_limit from mentat.temp_file_limit = {current})"
                ),
                "mentat",
            )
            .set_hint(format!(
                "As a superuser: SET LOCAL mentat.temp_file_limit = '{}' (or '-1' for no \
                 limit), or narrow the query (more specific :where clauses, :limit) so it \
                 sorts/hashes less. Large results: stream them with edn_q_rows.",
                suggest_size(&current)
            ))
            .report(pgrx::PgLogLevel::ERROR);
            unreachable!("ERROR does not return")
        })
        .execute()
}

/// Four times a memory-size GUC value like "1GB" / "512MB" (or "4GB").
fn suggest_size(current: &str) -> String {
    let digits: String = current.chars().take_while(|c| c.is_ascii_digit()).collect();
    let unit = &current[digits.len()..];
    match digits.parse::<i64>() {
        Ok(n) if n > 0 => format!("{}{}", n * 4, unit.trim()),
        _ => "4GB".to_string(),
    }
}

/// Internal implementation of the Datalog query executor, parameterized by schema prefix.
///
/// All public query entry points delegate to this function.
pub(crate) fn mentat_query_internal(
    query: &str,
    inputs: JsonB,
    schema_prefix: &str,
) -> Result<JsonB, Error> {
    let mut timer = crate::monitoring::QueryTimer::start(query);
    let pq = prepare_query(query, &inputs.0, schema_prefix)?;
    // Record the generated SQL for monitoring (slow query logging)
    timer.set_sql(&pq.sql);
    let results = with_limit_hints(|| pq.render(fetch_all(&pq)?))?;
    let response = format_find_response(&pq.parsed.find_spec, &pq.find_vars, results);
    let _elapsed_ms = timer.finish();
    Ok(JsonB(response))
}

/// Run the query and read its rows, up to mentat.max_result_rows.
///
/// Read-only SPI connection: the Datalog query path only reads and issues SET
/// LOCAL hints. Using `Spi::connect` (not `connect_mut`) keeps the
/// transaction immutable so no XID is assigned -- required to run on a
/// hot-standby in recovery.
fn fetch_all(pq: &PreparedQuery) -> Result<Vec<Vec<Cell>>, Error> {
    Spi::connect(|client| {
        apply_optimizer_hints(client, &pq.complexity);
        let mut rows = Vec::new();
        let row_limit = pq.max_rows.map_or(usize::MAX, |m| m as usize);
        for row in execute_cached_query(client, &pq.sql, &pq.params, &pq.complexity)
            .map_err(spi_exec_error)?
        {
            if rows.len() >= row_limit {
                return Err(pq.result_limit_error(pq.max_rows.unwrap_or(0)));
            }
            rows.push(pq.read_row(&row)?);
        }
        Ok(rows)
    })
}

/// Execute a Datalog query and return the result rows: one JSON array per
/// row, in :find order (edn_q builds a single JSONB, which PostgreSQL caps
/// at 1 GB).
///
/// A materialize-mode set-returning function: rows are fetched from a cursor
/// in batches of 1000 and appended to a tuplestore, which PostgreSQL keeps in
/// memory up to work_mem and spills to a temp file past it. Each batch's SPI
/// result and decoded values are freed before the next, so backend memory
/// does not grow with the result size.
///
/// Honours mentat.max_result_rows exactly like edn_q (a query that would
/// return more rows fails rather than silently truncating), so the two
/// never disagree; set it to 0 for an unbounded result. The inputs
/// (:in bindings, asOf / since / history, limit / offset) are edn_q's.
///
/// ```sql
/// SELECT r->>0 AS name FROM edn_q_rows('[:find ?n :where [_ :person/name ?n]]') r;
/// ```
// The SQL is spelled out because the Rust signature (fcinfo, no return
// value) is not the SQL one; it is the definition pgrx generated up to 1.17.
#[pg_extern(sql = r#"
CREATE FUNCTION "edn_q_rows"("query" TEXT, "inputs" jsonb DEFAULT '{}')
RETURNS SETOF jsonb STRICT LANGUAGE c
AS 'MODULE_PATHNAME', '@FUNCTION_NAME@';
"#)]
// Not `pub`: only PostgreSQL calls it, with its own fcinfo.
fn mentat_query_rows(
    query: &str,
    inputs: JsonB,
    fcinfo: pg_sys::FunctionCallInfo,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use pg_sys::SetFunctionReturnMode::{SFRM_Materialize, SFRM_Materialize_Random};

    // SAFETY: fcinfo is this call's; resultinfo is checked before use.
    let rsinfo = unsafe {
        let ri = (*fcinfo).resultinfo.cast::<pg_sys::ReturnSetInfo>();
        if !pgrx::is_a(ri.cast(), pg_sys::NodeTag::T_ReturnSetInfo)
            || (*ri).allowedModes & SFRM_Materialize as i32 == 0
            || (*ri).expectedDesc.is_null()
        {
            return Err("edn_q_rows: set-valued function called in a context that \
                        cannot accept a set"
                .into());
        }
        &mut *ri
    };

    let mut timer = crate::monitoring::QueryTimer::start(query);
    let pq = prepare_query(query, &inputs.0, "mentat.")?;
    timer.set_sql(&pq.sql);

    // The tuplestore and its descriptor live for the query. Sized by the
    // caller's work_mem (read before the optimizer hints may raise it).
    // SAFETY: econtext and expectedDesc are valid for a materialize-mode call.
    let (store, desc) = unsafe {
        let random = rsinfo.allowedModes & SFRM_Materialize_Random as i32 != 0;
        PgMemoryContexts::For((*rsinfo.econtext).ecxt_per_query_memory).switch_to(|_| {
            (
                pg_sys::tuplestore_begin_heap(random, false, pg_sys::work_mem),
                pg_sys::CreateTupleDescCopy(rsinfo.expectedDesc),
            )
        })
    };

    with_limit_hints(|| {
        Spi::connect(|client| {
            apply_optimizer_hints(client, &pq.complexity);
            let mut cursor = client
                .try_open_cursor(pq.sql.as_str(), &pq.params)
                .map_err(spi_exec_error)?;
            // Decoded text and JSONB values of one batch; reset per batch.
            let mut scratch = PgMemoryContexts::new("edn_q_rows batch");
            let mut n = 0usize;
            loop {
                let batch = cursor.fetch(1000).map_err(spi_exec_error)?;
                if batch.is_empty() {
                    break;
                }
                // SAFETY: SPI_tuptable is the batch just fetched; it is freed
                // only after the batch is consumed.
                let tuptable = unsafe { pg_sys::SPI_tuptable };
                let res = unsafe {
                    scratch.switch_to(|_| {
                        let mut rows = Vec::with_capacity(batch.len());
                        for row in batch {
                            if pq.max_rows.is_some_and(|m| n + rows.len() >= m as usize) {
                                return Err(pq.result_limit_error(pq.max_rows.unwrap_or(0)));
                            }
                            rows.push(pq.read_row(&row)?);
                        }
                        for row in pq.render(rows)? {
                            let datum = JsonB(row).into_datum();
                            let mut value = datum.unwrap_or(pg_sys::Datum::null());
                            let mut isnull = datum.is_none();
                            // Copies the row into the tuplestore's own context.
                            // `as _`: the arrays are *mut on PG13-16, *const after.
                            pg_sys::tuplestore_putvalues(
                                store,
                                desc,
                                std::ptr::addr_of_mut!(value) as _,
                                std::ptr::addr_of_mut!(isnull) as _,
                            );
                            n += 1;
                        }
                        Ok(())
                    })
                };
                res?;
                // SAFETY: nothing borrows the batch or the scratch values now.
                unsafe {
                    scratch.reset();
                    pg_sys::SPI_freetuptable(tuptable);
                }
            }
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(())
        })
    })?;

    rsinfo.returnMode = SFRM_Materialize;
    rsinfo.setResult = store;
    rsinfo.setDesc = desc;
    let _elapsed_ms = timer.finish();
    Ok(())
}

/// Execute a Datalog query and return results as JSON (default store)
///
/// Supports temporal options via the inputs JSON parameter:
/// - `{"asOf": <tx_id>}` - return datoms as of transaction tx_id
/// - `{"since": <tx_id>}` - return datoms since transaction tx_id
/// - `{"history": true}` - return all datom versions including retractions
///
/// Supports pagination via the inputs JSON parameter:
/// - `{"limit": 1000}` - return at most 1000 results
/// - `{"offset": 100}` - skip the first 100 results
/// - `{"limit": 1000, "offset": 100}` - return results 101-1100
///
/// When both a Datalog `:limit` clause and an inputs `limit` are specified,
/// the inputs `limit` takes precedence.
///
/// `{"tagged": true}` returns every value whose type plain JSON can't tell as
/// `{"_t": type, "v": value}`; see docs/src/datalog.md.
#[pg_extern(name = "edn_q")]
pub fn mentat_query(
    query: &str,
    inputs: JsonB,
) -> Result<JsonB, Box<dyn std::error::Error + Send + Sync>> {
    mentat_query_internal(query, inputs, "mentat.")
}

/// Execute a Datalog query against a named store and return results as JSON.
///
/// This is the 3-parameter version that allows specifying which store to query.
/// Use 'default' to query the default store.
///
/// # Example
/// ```sql
/// SELECT mentat_q_store('my_store', '[:find ?e ?name :where [?e :person/name ?name]]', '{}'::jsonb);
/// ```
#[pg_extern]
pub fn q(
    store_name: &str,
    query: &str,
    inputs: JsonB,
) -> Result<JsonB, Box<dyn std::error::Error + Send + Sync>> {
    let schema_prefix = resolve_schema_prefix(store_name);
    mentat_query_internal(query, inputs, &schema_prefix)
}

/// Execute a Datalog query against a named store with explicit temporal control.
///
/// This is the full 4-parameter version. The `as_of_tx` parameter sets the
/// as-of transaction ID, overriding any `asOf` key in the inputs JSON.
///
/// # Example
/// ```sql
/// SELECT mentat_q_full('my_store', '[:find ?e ?name :where [?e :person/name ?name]]', '{}'::jsonb, 1000042);
/// ```
#[pg_extern]
pub fn mentat_q_full(
    store_name: &str,
    query: &str,
    inputs: JsonB,
    as_of_tx: i64,
) -> Result<JsonB, Box<dyn std::error::Error + Send + Sync>> {
    // Merge as_of_tx into the inputs JSON
    let mut inputs_obj = match inputs.0 {
        serde_json::Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    inputs_obj.insert("asOf".to_string(), json!(as_of_tx));
    let merged_inputs = JsonB(serde_json::Value::Object(inputs_obj));

    let schema_prefix = resolve_schema_prefix(store_name);
    mentat_query_internal(query, merged_inputs, &schema_prefix)
}

/// Execute a Datalog query against the default store (backwards-compatible alias).
///
/// Equivalent to `edn_q(query, inputs)`.
///
/// # Example
/// ```sql
/// SELECT mentat_q_default('[:find ?e ?name :where [?e :person/name ?name]]', '{}'::jsonb);
/// ```
#[pg_extern]
pub fn mentat_q_default(
    query: &str,
    inputs: JsonB,
) -> Result<JsonB, Box<dyn std::error::Error + Send + Sync>> {
    mentat_query_internal(query, inputs, "mentat.")
}

/// The structure of the query for mentat_explain.
fn datalog_plan(pq: &PreparedQuery, schema_prefix: &str) -> DatalogPlan {
    let cache = crate::cache::get_cache_for_store(&pq.store);
    let table = |p: &edn::query::Pattern| {
        let info = match &p.attribute {
            PatternNonValuePlace::Ident(k) => cache.get_attribute_by_ident(&k.to_string()),
            PatternNonValuePlace::Entid(n) => cache.get_attribute(*n),
            _ => None,
        };
        let ty = info.and_then(|i| Ty::from_name(&i.value_type));
        ty.map_or_else(
            || "union_all".to_string(),
            |t| format!("{schema_prefix}datoms_{}_new", t.table()),
        )
    };
    let mut plan = DatalogPlan {
        complexity: ComplexityInfo {
            joins: pq.complexity.join_count,
            aggregates: pq.complexity.has_aggregates,
            cte: pq.complexity.has_cte,
            union_all: pq.complexity.has_union,
        },
        ..DatalogPlan::default()
    };
    let mut uses: BTreeMap<String, usize> = BTreeMap::new();
    for (idx, p) in patterns(&pq.parsed).enumerate() {
        let mut variables = HashMap::new();
        for (place, name) in [
            (&p.entity, "entity"),
            (&p.attribute, "attribute"),
            (&p.tx, "tx"),
        ] {
            if let PatternNonValuePlace::Variable(v) = place {
                variables.insert(name.to_string(), v.to_string());
            }
        }
        if let PatternValuePlace::Variable(v) = &p.value {
            variables.insert("value".to_string(), v.to_string());
        }
        for v in variables.values().collect::<HashSet<_>>() {
            *uses.entry(v.clone()).or_default() += 1;
        }
        let attribute = match &p.attribute {
            PatternNonValuePlace::Ident(k) => k.to_string(),
            PatternNonValuePlace::Entid(n) => format!("entid:{n}"),
            PatternNonValuePlace::Variable(_) => "variable".to_string(),
            PatternNonValuePlace::Placeholder => "_".to_string(),
        };
        plan.patterns.push(PatternInfo {
            idx,
            table: table(p),
            attribute,
            variables,
        });
    }
    plan.join_variables = uses
        .into_iter()
        .filter(|(_, n)| *n >= 2)
        .map(|(v, _)| v)
        .collect();
    for clause in &pq.parsed.where_clauses {
        match clause {
            WhereClause::Pred(p) => {
                let args: Vec<String> = p.args.iter().map(|a| format!("{a:?}")).collect();
                plan.predicates
                    .push(format!("[({} {})]", p.operator.0, args.join(" ")));
            }
            WhereClause::NotJoin(_) => plan.not_clauses += 1,
            WhereClause::OrJoin(o) => plan.or_branches += o.clauses.len(),
            WhereClause::WhereFn(f) => {
                plan.where_functions
                    .push(format!("[({} ...)]", f.operator.0));
                if let ("ground", Binding::BindScalar(v), [arg]) =
                    (f.operator.0.as_str(), &f.binding, f.args.as_slice())
                {
                    let value = match arg {
                        FnArg::Constant(edn::query::NonIntegerConstant::Text(s)) => {
                            json!(s.as_str()).to_string()
                        }
                        arg => arg.to_string(),
                    };
                    plan.ground_bindings.insert(v.to_string(), value);
                }
            }
            _ => {}
        }
    }
    plan
}

/// Internal implementation of EXPLAIN for a Datalog query, parameterized by schema prefix.
fn mentat_explain_internal(
    query: &str,
    inputs: JsonB,
    schema_prefix: &str,
) -> Result<JsonB, Error> {
    let pq = prepare_query(query, &inputs.0, schema_prefix)?;
    let format = match crate::planner::hooks::explain_format()
        .to_uppercase()
        .as_str()
    {
        "JSON" => "JSON",
        "YAML" => "YAML",
        "XML" => "XML",
        _ => "TEXT",
    };
    let explain_sql = format!("EXPLAIN (VERBOSE, FORMAT {format}) {}", pq.sql);
    // Use the mutable (read_only = false) SPI connection: EXPLAIN of a plannable
    // statement is rejected ("EXPLAIN is not allowed in a non-volatile function")
    // when run through a read-only SPI context, even though this function is VOLATILE.
    let plan = Spi::connect_mut(|client| -> Result<String, Error> {
        let arg_types: Vec<PgOid> = pq
            .params
            .iter()
            .map(|p| PgOid::from_untagged(p.oid()))
            .collect();
        let prepared = client.prepare_mut(&explain_sql, &arg_types)?;
        let rows = client.select(&prepared, None, &pq.params)?;
        if format != "TEXT" {
            // One row, of type json, xml or text: all three are stored as text.
            let datum = rows.first().get_datum_by_ordinal(1)?;
            // SAFETY: a non-NULL varlena of UTF-8 text, copied here.
            let plan = datum.and_then(|d| unsafe { String::from_datum(d, false) });
            return plan.ok_or_else(|| "EXPLAIN returned no plan".into());
        }
        let mut lines = Vec::new();
        for row in rows {
            lines.extend(row.get::<String>(1)?);
        }
        Ok(lines.join("\n"))
    })?;
    let plan = if format == "JSON" {
        serde_json::from_str(&plan)?
    } else {
        json!(plan)
    };
    Ok(JsonB(json!({
        "datalog_query": query,
        "datalog_plan": serde_json::to_value(datalog_plan(&pq, schema_prefix))?,
        "generated_sql": pq.sql,
        "explain_plan": plan,
    })))
}

/// Get PostgreSQL query plan for a Datalog query (for debugging slow queries)
///
/// Returns EXPLAIN output showing how PostgreSQL will execute the generated SQL.
/// Useful for understanding index usage, join strategies, and query costs.
///
/// Example usage:
/// ```sql
/// SELECT mentat.mentat_explain(
///     '[:find ?e ?name :where [?e :person/name ?name]]',
///     '{}'::jsonb
/// );
/// ```
#[pg_extern]
pub fn mentat_explain(
    query: &str,
    inputs: JsonB,
) -> Result<JsonB, Box<dyn std::error::Error + Send + Sync>> {
    mentat_explain_internal(query, inputs, "mentat.")
}

/// Get PostgreSQL query plan for a Datalog query against a named store.
///
/// # Example
/// ```sql
/// SELECT mentat.mentat_explain_store('my_store',
///     '[:find ?e ?name :where [?e :person/name ?name]]',
///     '{}'::jsonb
/// );
/// ```
#[pg_extern]
pub fn mentat_explain_store(
    store_name: &str,
    query: &str,
    inputs: JsonB,
) -> Result<JsonB, Box<dyn std::error::Error + Send + Sync>> {
    let schema_prefix = resolve_schema_prefix(store_name);
    mentat_explain_internal(query, inputs, &schema_prefix)
}

/// Return prepared statement cache statistics as JSON.
///
/// Returns: `{"size": <num_cached>, "total_hits": <total_reuse_count>,
///            "entries": [{"sql": "...", "hits": N}, ...]}`
#[pg_extern]
pub fn mentat_stmt_cache_stats() -> JsonB {
    let stats = STMT_CACHE.with(|cache| {
        let cache = cache.borrow();
        let entries: Vec<serde_json::Value> = cache
            .iter()
            .map(|(sql, entry)| {
                let prefix: &str = if sql.len() > 120 {
                    // Find a safe UTF-8 boundary at or before byte 120
                    let mut end = 120;
                    while end > 0 && !sql.is_char_boundary(end) {
                        end -= 1;
                    }
                    &sql[..end]
                } else {
                    sql.as_str()
                };
                json!({
                    "sql_prefix": prefix,
                    "hits": entry.hits,
                })
            })
            .collect();
        let total_hits: u64 = cache.iter().map(|(_, e)| e.hits).sum();
        json!({
            "size": cache.len(),
            "total_hits": total_hits,
            "entries": entries,
        })
    });
    JsonB(stats)
}

/// Clear the prepared statement cache.
///
/// Should be called after schema changes (e.g., new attributes defined via
/// `edn_t`) that may invalidate cached query plans.
#[pg_extern]
pub fn mentat_stmt_cache_clear() -> &'static str {
    clear_stmt_cache();
    "ok"
}

/// Internal implementation of query SQL generation, parameterized by schema prefix.
fn mentat_query_sql_internal(
    query: &str,
    inputs: JsonB,
    schema_prefix: &str,
) -> Result<JsonB, Error> {
    let pq = prepare_query(query, &inputs.0, schema_prefix)?;
    // Build clean column names from the :find variables
    let columns: Vec<String> = pq
        .find_vars
        .iter()
        .map(|v| {
            // Strip the leading '?' and any aggregate wrapper for SQL column names
            let name = v.trim_start_matches('?');
            // Replace special chars with underscore for valid SQL identifiers
            name.replace('/', "_").replace('-', "_").replace('.', "_")
        })
        .collect();

    Ok(JsonB(json!({
        "sql": pq.sql,
        "columns": columns,
        "datalog": query,
    })))
}

/// Return the generated SQL for a Datalog query without executing it.
///
/// It shows what edn_q runs: `$1`, `$2`, .. are parameters, and a column of
/// values of several types is encoded text. To make an SQL view of a Datalog
/// query use mentat.create_datalog_view.
///
/// Returns a JSON object with `sql` (the generated SQL) and `columns`
/// (the list of column names from the :find clause).
///
/// # Example
/// ```sql
/// SELECT mentat.mentat_query_sql(
///     '[:find ?e ?name :where [?e :person/name ?name]]',
///     '{}'::jsonb
/// );
/// -- Returns: {"sql": "SELECT ...", "columns": ["?e", "?name"]}
/// ```
#[pg_extern]
pub fn mentat_query_sql(
    query: &str,
    inputs: JsonB,
) -> Result<JsonB, Box<dyn std::error::Error + Send + Sync>> {
    mentat_query_sql_internal(query, inputs, "mentat.")
}

/// Return the generated SQL for a Datalog query against a named store.
///
/// # Example
/// ```sql
/// SELECT mentat.mentat_query_sql_store('my_store',
///     '[:find ?e ?name :where [?e :person/name ?name]]',
///     '{}'::jsonb
/// );
/// ```
#[pg_extern]
pub fn mentat_query_sql_store(
    store_name: &str,
    query: &str,
    inputs: JsonB,
) -> Result<JsonB, Box<dyn std::error::Error + Send + Sync>> {
    let schema_prefix = resolve_schema_prefix(store_name);
    mentat_query_sql_internal(query, inputs, &schema_prefix)
}

/// Row type for query_view results (row_num, col1..col8).
type QueryViewRow = (
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

/// Internal query view implementation parameterized by schema prefix.
fn mentat_query_view_internal(
    query: &str,
    inputs: JsonB,
    schema_prefix: &str,
) -> Result<Vec<QueryViewRow>, Error> {
    let pq = prepare_query(query, &inputs.0, schema_prefix)?;
    if pq.columns.len() > 8 {
        return Err(Box::new(MentatError::InvalidQuery {
            message: format!(
                "query_view supports up to 8 columns, but this query has {}",
                pq.columns.len()
            ),
            suggestion: Some("Use edn_q() for queries with more than 8 columns".to_string()),
        }));
    }
    let rows = with_limit_hints(|| pq.render_text(fetch_all(&pq)?))?;
    Ok((1i64..)
        .zip(rows)
        .map(|(n, row)| {
            let mut cols: [Option<String>; 8] = Default::default();
            for (col, text) in cols.iter_mut().zip(row) {
                *col = text;
            }
            let [c1, c2, c3, c4, c5, c6, c7, c8] = cols;
            (n, c1, c2, c3, c4, c5, c6, c7, c8)
        })
        .collect())
}

/// Execute a Datalog query and return results as a set of rows.
///
/// Each row is returned as `(row_num, values)` where `values` is a JSON
/// array of the column values as text. This is suitable for building
/// SQL VIEWs via a wrapper function.
///
/// # Example
/// ```sql
/// SELECT * FROM mentat.mentat_query_view(
///     '[:find ?e ?name :where [?e :person/name ?name]]',
///     '{}'::jsonb
/// );
/// ```
#[pg_extern]
pub fn mentat_query_view(
    query: &str,
    inputs: JsonB,
) -> Result<
    TableIterator<
        'static,
        (
            name!(row_num, i64),
            name!(col1, Option<String>),
            name!(col2, Option<String>),
            name!(col3, Option<String>),
            name!(col4, Option<String>),
            name!(col5, Option<String>),
            name!(col6, Option<String>),
            name!(col7, Option<String>),
            name!(col8, Option<String>),
        ),
    >,
    Box<dyn std::error::Error + Send + Sync>,
> {
    let rows = mentat_query_view_internal(query, inputs, "mentat.")?;
    Ok(TableIterator::new(rows))
}

/// Execute a Datalog query against a named store and return results as a set of rows.
///
/// # Example
/// ```sql
/// SELECT * FROM mentat.mentat_query_view_store('my_store',
///     '[:find ?e ?name :where [?e :person/name ?name]]',
///     '{}'::jsonb
/// );
/// ```
#[pg_extern]
pub fn mentat_query_view_store(
    store_name: &str,
    query: &str,
    inputs: JsonB,
) -> Result<
    TableIterator<
        'static,
        (
            name!(row_num, i64),
            name!(col1, Option<String>),
            name!(col2, Option<String>),
            name!(col3, Option<String>),
            name!(col4, Option<String>),
            name!(col5, Option<String>),
            name!(col6, Option<String>),
            name!(col7, Option<String>),
            name!(col8, Option<String>),
        ),
    >,
    Box<dyn std::error::Error + Send + Sync>,
> {
    let schema_prefix = resolve_schema_prefix(store_name);
    let rows = mentat_query_view_internal(query, inputs, &schema_prefix)?;
    Ok(TableIterator::new(rows))
}

/// The query's answer: the value of its :find under "result", for every find
/// spec. A relation has its rows under "results" too, and its "columns".
fn format_find_response(
    find_spec: &FindSpec,
    find_vars: &[String],
    results: Vec<serde_json::Value>,
) -> serde_json::Value {
    let first = |v: serde_json::Value| match v {
        serde_json::Value::Array(row) => row.into_iter().next().unwrap_or_default(),
        v => v,
    };
    match find_spec {
        FindSpec::FindRel(_) => {
            json!({"columns": find_vars, "results": results.clone(), "result": results})
        }
        FindSpec::FindColl(_) => {
            json!({"result": results.into_iter().map(first).collect::<Vec<_>>()})
        }
        FindSpec::FindTuple(_) => json!({"result": results.into_iter().next()}),
        FindSpec::FindScalar(_) => json!({"result": results.into_iter().next().map(first)}),
    }
}

#[cfg(any(test, feature = "pg_test"))]
#[pg_schema]
mod tests {
    use super::*;

    /// Every datom a query reads, retractions included, is read under the
    /// schema of the query's store.
    #[pg_test]
    fn test_datoms_are_read_from_the_given_schema() {
        crate::ensure_extension_loaded();
        for (as_of, since) in [
            (Some(5), Some(3)),
            (Some(5), None),
            (None, Some(3)),
            (None, None),
        ] {
            let temporal = TemporalOption {
                as_of,
                since,
                history: false,
            };
            let c = Compiler::new("\"mentat_s\".", "default", 0, &temporal, &[]);
            for ty in Ty::ALL {
                for history in [false, true] {
                    let sql = c.datoms(ty, None, history);
                    assert!(sql.contains(&format!("FROM \"mentat_s\".")), "{sql}");
                    assert!(!sql.contains("mentat."), "{sql}");
                }
            }
        }
    }
}
