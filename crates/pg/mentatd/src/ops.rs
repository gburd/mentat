//! Running operations: every one is a call to pg_mentat, or a read of one of
//! its tables where it has no function for the job.

use crate::metrics;
use crate::protocol::parser::{db_id, ParseError};
use crate::protocol::{
    Anomaly, AnomalyCategory, Basis, Datoms, DatomsIndex, Operation, Query, ResponseValue,
    DEFAULT_STORE,
};
use crate::server::AppState;
use deadpool_postgres::Client;
use edn::types::ToMicros;
use serde_json::{json, Value as Json};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio_postgres::error::SqlState;
use tokio_postgres::types::ToSql;
use tracing::{info, warn};

#[derive(Debug, Error)]
pub enum OpError {
    #[error(transparent)]
    Parse(#[from] ParseError),
    #[error("No database connection: {0}")]
    Pool(#[from] deadpool_postgres::PoolError),
    #[error("{}", .0.as_db_error().map_or_else(|| .0.to_string(), |e| e.message().to_string()))]
    Database(#[from] tokio_postgres::Error),
    #[error("{0} not found")]
    NotFound(String),
    #[error("Unexpected reply from pg_mentat: {0}")]
    Reply(String),
    #[error("{0}")]
    Extension(String),
    #[error(
        "Service temporarily unavailable: {errors} connection errors in the last {window_secs}s"
    )]
    CircuitOpen { errors: u64, window_secs: u64 },
}

type Res<T> = Result<T, OpError>;

impl From<OpError> for Anomaly {
    fn from(err: OpError) -> Self {
        let message = err.to_string();
        let (category, code) = match err {
            OpError::Parse(e) => return e.into(),
            OpError::Pool(_) => (AnomalyCategory::Unavailable, "unavailable".to_string()),
            OpError::CircuitOpen { .. } => (
                AnomalyCategory::Unavailable,
                "circuit-breaker-open".to_string(),
            ),
            OpError::NotFound(_) => (AnomalyCategory::NotFound, "not-found".to_string()),
            OpError::Reply(_) => (AnomalyCategory::Fault, "fault".to_string()),
            OpError::Extension(_) => (AnomalyCategory::Unavailable, "unavailable".to_string()),
            OpError::Database(e) => classify(&e),
        };
        Self {
            category,
            message,
            db_error: Some(format!("db.error/{code}")),
        }
    }
}

/// The category and `:db.error/` name of a database error. pg_mentat starts
/// its messages with the name; PostgreSQL's own errors go by their SQLSTATE.
fn classify(err: &tokio_postgres::Error) -> (AnomalyCategory, String) {
    use AnomalyCategory::*;
    let Some(db) = err.as_db_error() else {
        return (Unavailable, "unavailable".to_string());
    };
    let state = db.code().code();
    let code = db
        .message()
        .strip_prefix(":db.error/")
        .and_then(|m| m.split_whitespace().next());
    if is_retryable(err) {
        return (Unavailable, "conflict".to_string());
    }
    let category = match (code, state) {
        (Some("query-timeout"), _) | (_, "57014") => Interrupted,
        (Some("store-not-found" | "ident-not-found" | "lookup-ref-not-found"), _) => NotFound,
        (Some("internal" | "data-corruption" | "allocation-failed"), _) => Fault,
        (Some(_), _) => Incorrect,
        (None, "42501") => Forbidden,
        (None, s) if is_unavailable_state(s) => Unavailable,
        (None, s) if ["22", "23", "42"].iter().any(|class| s.starts_with(class)) => Incorrect,
        (None, _) => Fault,
    };
    let code = code.unwrap_or(match category {
        Interrupted => "query-timeout",
        Forbidden => "forbidden",
        Unavailable => "unavailable",
        Incorrect => "invalid-request",
        NotFound | Fault => "fault",
    });
    (category, code.to_string())
}

/// SQLSTATEs that say the server can't serve anyone right now: connection
/// trouble, resources used up, shutting down or starting up.
fn is_unavailable_state(state: &str) -> bool {
    ["08", "53", "57P"]
        .iter()
        .any(|class| state.starts_with(class))
}

fn is_retryable(err: &tokio_postgres::Error) -> bool {
    matches!(
        err.code(),
        Some(&SqlState::T_R_SERIALIZATION_FAILURE | &SqlState::T_R_DEADLOCK_DETECTED)
    )
}

impl OpError {
    /// Does this error say the database itself is in trouble, rather than the
    /// request? Only those count toward the circuit breaker.
    fn is_systemic(&self) -> bool {
        match self {
            Self::Pool(_) => true,
            Self::Database(e) => e.code().is_none_or(|c| is_unavailable_state(c.code())),
            _ => false,
        }
    }
}

/// Run an operation, with the circuit breaker, metrics and log line that go
/// with every one.
pub async fn execute(op: Operation, state: &AppState) -> Res<ResponseValue> {
    let breaker = state.circuit_breaker();
    if !matches!(op, Operation::Health) {
        if let Some((errors, window_secs)) = breaker.open().await {
            return Err(OpError::CircuitOpen {
                errors,
                window_secs,
            });
        }
    }
    let name = name(&op);
    let start = Instant::now();
    let result = run(op, state).await;
    let elapsed = start.elapsed();
    metrics::observe_operation(name, elapsed.as_secs_f64());
    match &result {
        Ok(_) => info!("{name}: {elapsed:?}"),
        Err(e) => {
            // The message can quote the request's data, so it isn't logged by
            // default.
            let anomaly_code = match e {
                OpError::Database(e) => classify(e).1,
                _ => String::new(),
            };
            warn!("{name} failed after {elapsed:?} {anomaly_code}");
            tracing::debug!("{name}: {e}");
            metrics::ERROR_COUNT.inc();
            if e.is_systemic() {
                breaker.record_error().await;
            }
        }
    }
    result
}

fn name(op: &Operation) -> &'static str {
    match op {
        Operation::Health => "health",
        Operation::ListDatabases => "list-dbs",
        Operation::CreateDatabase { .. } => "create-db",
        Operation::DeleteDatabase { .. } => "delete-db",
        Operation::Connect { .. } => "connect",
        Operation::Db { .. } => "db",
        Operation::DbSnapshot { .. } => "db-snapshot",
        Operation::BasisT { .. } => "basis-t",
        Operation::DbStats { .. } => "db-stats",
        Operation::Query(_) => "q",
        Operation::Pull { .. } => "pull",
        Operation::PullMany { .. } => "pull-many",
        Operation::Datoms(_) => "datoms",
        Operation::TxRange { .. } => "tx-range",
        Operation::Entid { .. } => "entid",
        Operation::Ident { .. } => "ident",
        Operation::Transact { .. } => "transact",
        Operation::With { .. } => "with",
    }
}

async fn run(op: Operation, state: &AppState) -> Res<ResponseValue> {
    use ResponseValue::{Boolean, Integer, Keyword, Vector};
    match op {
        Operation::Health => Ok(ResponseValue::String("healthy".to_string())),
        Operation::Query(query) => Ok(run_query(&query, state).await?.result),
        Operation::Transact { store, tx_data } => transact(&store, &tx_data, state).await,
        op => {
            let client = state.pool().get().await?;
            let ext = state.extension_schema(&client).await?;
            match op {
                Operation::ListDatabases => {
                    let sql = "SELECT store_name FROM mentat.stores ORDER BY store_id";
                    let rows = client.query(sql, &[]).await?;
                    let names = rows.iter().map(|r| ResponseValue::String(r.get(0)));
                    Ok(Vector(names.collect()))
                }
                // Datomic answers whether the call changed anything.
                Operation::CreateDatabase { db_name } => {
                    let sql = format!(
                        "SELECT {ext}.create_store($1::pg_catalog.text, NULL::pg_catalog.text)"
                    );
                    let done = client.execute(&sql, &[&db_name]).await;
                    Ok(Boolean(changed(done, "store-exists")?))
                }
                Operation::DeleteDatabase { db_name } => {
                    let sql = format!("SELECT {ext}.drop_store($1::pg_catalog.text)");
                    let done = client.execute(&sql, &[&db_name]).await;
                    Ok(Boolean(changed(done, "store-not-found")?))
                }
                Operation::Connect { db_name } => connect(&client, &db_name).await,
                Operation::Db { store } => {
                    let t = basis_t(&client, &store).await?;
                    Ok(keyword_map(vec![
                        ("db-id", ResponseValue::String(db_id(&store, t))),
                        ("db-name", ResponseValue::String(store)),
                        ("basis-t", Integer(t)),
                        ("t", Integer(t)),
                        ("next-t", Integer(t + 1)),
                    ]))
                }
                Operation::DbSnapshot { store } => {
                    let basis_t = basis_t(&client, &store).await?;
                    let db_id = db_id(&store, basis_t);
                    Ok(ResponseValue::DbSnapshot { db_id, basis_t })
                }
                Operation::BasisT { store } => Ok(Integer(basis_t(&client, &store).await?)),
                Operation::DbStats { store } => db_stats(&client, &store).await,
                Operation::Pull {
                    basis,
                    pattern,
                    entity_id,
                } => {
                    let entities = pull(&client, &ext, &basis, &pattern, &[entity_id]).await?;
                    Ok(entities.into_iter().next().unwrap_or(ResponseValue::Nil))
                }
                Operation::PullMany {
                    basis,
                    pattern,
                    entity_ids,
                } => Ok(Vector(
                    pull(&client, &ext, &basis, &pattern, &entity_ids).await?,
                )),
                Operation::Datoms(datoms) => read_datoms(&client, &datoms).await,
                Operation::TxRange { store, start, end } => {
                    tx_range(&client, &store, start, end).await
                }
                Operation::Entid { store, ident } => {
                    let schema = schema_of(&client, &store).await?;
                    match entid(&client, &schema, &ident).await? {
                        Some(e) => Ok(Integer(e)),
                        None => Err(OpError::NotFound(format!("Ident {ident}"))),
                    }
                }
                Operation::Ident { store, entid } => {
                    let schema = schema_of(&client, &store).await?;
                    let sql = format!("SELECT ident FROM {schema}.idents WHERE entid = $1");
                    match client.query_opt(&sql, &[&entid]).await? {
                        Some(row) => {
                            let ident: &str = row.get(0);
                            Ok(Keyword(ident.trim_start_matches(':').to_string()))
                        }
                        None => Err(OpError::NotFound(format!("An ident for entity {entid}"))),
                    }
                }
                Operation::With { store, tx_data } => {
                    let sql =
                        format!(r#"SELECT {ext}."with"($1::pg_catalog.text, $2::pg_catalog.text)"#);
                    let row = client.query_one(&sql, &[&store, &tx_data]).await?;
                    tx_report(row.get(0))
                }
                Operation::Health | Operation::Query(_) | Operation::Transact { .. } => {
                    unreachable!("handled above")
                }
            }
        }
    }
}

/// `Ok(false)` for the one error that means there was nothing to do.
fn changed(done: Result<u64, tokio_postgres::Error>, nothing_to_do: &str) -> Res<bool> {
    match done {
        Ok(_) => Ok(true),
        Err(e) if classify(&e).1 == nothing_to_do => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// The name of the PostgreSQL database also connects, to the default store:
/// that is what `:connect` accepted before it named stores.
async fn connect(client: &Client, db_name: &str) -> Res<ResponseValue> {
    let sql = "SELECT EXISTS (SELECT 1 FROM mentat.stores WHERE store_name = $1), \
               $1 = pg_catalog.current_database()";
    let row = client.query_one(sql, &[&db_name]).await?;
    let store = match (row.get(0), row.get(1)) {
        (true, _) => db_name,
        (false, true) => DEFAULT_STORE,
        (false, false) => return Err(OpError::NotFound(format!("Database {db_name:?}"))),
    };
    let connection_id = format!("{store}/{}", uuid::Uuid::new_v4());
    Ok(keyword_map(vec![
        ("connection-id", ResponseValue::String(connection_id)),
        ("db-name", ResponseValue::String(db_name.to_string())),
        ("status", ResponseValue::String("connected".to_string())),
    ]))
}

/// A query's answer, and the names of its columns.
pub struct QueryResult {
    pub columns: Vec<String>,
    pub result: ResponseValue,
}

pub async fn run_query(query: &Query, state: &AppState) -> Res<QueryResult> {
    metrics::QUERY_COUNT.inc();
    let start = Instant::now();
    let mut options = basis_options(&query.basis);
    options["inputs"] = json!(query.args);
    if let Some(limit) = query.limit {
        options["limit"] = json!(limit);
    }
    if let Some(offset) = query.offset {
        options["offset"] = json!(offset);
    }
    let params: [&(dyn ToSql + Sync); 3] = [&query.basis.store, &query.query, &options];

    let mut client = state.pool().get().await?;
    let ext = state.extension_schema(&client).await?;
    let sql =
        &format!("SELECT {ext}.q($1::pg_catalog.text, $2::pg_catalog.text, $3::pg_catalog.jsonb)");
    let row = match query.timeout {
        // A request can shorten the server's limit, not lengthen it.
        Some(ms) if state.timeout_ms() == 0 || ms < state.timeout_ms() => {
            let tx = client.transaction().await?;
            let ms = ms.max(1); // 0 would mean no limit at all
            tx.batch_execute(&format!("SET LOCAL statement_timeout = {ms}"))
                .await?;
            let row = tx.query_one(sql, &params).await?;
            tx.commit().await?;
            row
        }
        _ => client.query_one(sql, &params).await?,
    };
    metrics::QUERY_DURATION.observe(start.elapsed().as_secs_f64());

    let mut reply = json_at(&row, 0)?;
    let result = reply
        .get_mut("result")
        .map(Json::take)
        .ok_or_else(|| OpError::Reply("a query result without \"result\"".to_string()))?;
    let columns = reply["columns"].as_array().into_iter().flatten();
    Ok(QueryResult {
        columns: columns
            .filter_map(|c| c.as_str().map(String::from))
            .collect(),
        result: from_json(result),
    })
}

/// Pull every entity in one statement, so that one `statement_timeout` bounds
/// them all.
async fn pull(
    client: &Client,
    ext: &str,
    basis: &Basis,
    pattern: &str,
    entities: &[i64],
) -> Res<Vec<ResponseValue>> {
    let options = basis_options(basis);
    let sql = format!(
        "SELECT {ext}.pull($1::pg_catalog.text, $2::pg_catalog.text, id, $4::pg_catalog.jsonb) \
         FROM pg_catalog.unnest($3::bigint[]) WITH ORDINALITY AS ids (id, n) ORDER BY n"
    );
    let rows = client
        .query(&sql, &[&basis.store, &pattern, &entities, &options])
        .await?;
    rows.iter().map(|r| json_at(r, 0).map(from_json)).collect()
}

/// The JSON in a column. serde_json refuses some that PostgreSQL can send: more
/// than 128 levels of nesting.
fn json_at(row: &tokio_postgres::Row, column: usize) -> Res<Json> {
    row.try_get(column).map_err(|e| {
        let cause = std::error::Error::source(&e).map_or(e.to_string(), ToString::to_string);
        OpError::Reply(cause)
    })
}

/// pg_mentat's options for a basis. `tagged` makes it mark the values JSON
/// can't tell apart (see [`from_json`]).
fn basis_options(basis: &Basis) -> Json {
    let mut options = json!({"tagged": true});
    if let Some(t) = basis.as_of {
        options["asOf"] = json!(t);
    }
    if let Some(t) = basis.since {
        options["since"] = json!(t);
    }
    if basis.history {
        options["history"] = json!(true);
    }
    options
}

/// How often a transaction runs before a conflict is the caller's problem.
const MAX_ATTEMPTS: u32 = 4;

async fn transact(store: &str, tx_data: &str, state: &AppState) -> Res<ResponseValue> {
    metrics::TRANSACTION_COUNT.inc();
    let start = Instant::now();
    let mut attempt = 1;
    let row = loop {
        let client = state.pool().get().await?;
        let ext = state.extension_schema(&client).await?;
        let sql = format!("SELECT {ext}.t($1::pg_catalog.text, $2::pg_catalog.text)");
        match client.query_one(&sql, &[&store, &tx_data]).await {
            Ok(row) => break row,
            // Both abort the transaction, so running it again is safe.
            Err(e) if is_retryable(&e) => {
                metrics::TRANSACTION_CONFLICTS.inc();
                if attempt == MAX_ATTEMPTS {
                    metrics::TRANSACTION_RETRY_EXHAUSTED.inc();
                    return Err(e.into());
                }
                metrics::TRANSACTION_RETRIES.inc();
                drop(client);
                tokio::time::sleep(Duration::from_millis(10 << attempt)).await;
                attempt += 1;
            }
            Err(e) => {
                if classify(&e).1 == "unique-conflict" {
                    metrics::TRANSACTION_UNIQUE_VIOLATIONS.inc();
                }
                return Err(e.into());
            }
        }
    };
    metrics::TRANSACTION_DURATION.observe(start.elapsed().as_secs_f64());
    tx_report(row.get(0))
}

/// Datomic's transaction report. The keys of `:tempids` are the transaction's
/// own strings, not keywords.
fn tx_report(report: &str) -> Res<ResponseValue> {
    let mut report: Json = serde_json::from_str(report)
        .map_err(|e| OpError::Reply(format!("a transaction report that isn't JSON: {e}")))?;
    let mut entries = Vec::new();
    for key in ["db-before", "db-after", "tx-data"] {
        entries.push((key, from_json(report[key].take())));
    }
    let tempids = match report["tempids"].take() {
        Json::Object(ids) => ids
            .into_iter()
            .map(|(k, v)| (ResponseValue::String(k), from_json(v)))
            .collect(),
        _ => Vec::new(),
    };
    entries.push(("tempids", ResponseValue::Map(tempids)));
    Ok(keyword_map(entries))
}

/// The quoted name of the schema that holds a store's tables.
async fn schema_of(client: &Client, store: &str) -> Res<String> {
    let sql = "SELECT pg_catalog.quote_ident(schema_name) FROM mentat.stores WHERE store_name = $1";
    match client.query_opt(sql, &[&store]).await? {
        Some(row) => Ok(row.get(0)),
        None => Err(OpError::NotFound(format!("Database {store:?}"))),
    }
}

async fn basis_t(client: &Client, store: &str) -> Res<i64> {
    let schema = schema_of(client, store).await?;
    let sql = format!("SELECT COALESCE(pg_catalog.max(tx), 0) FROM {schema}.transactions");
    Ok(client.query_one(&sql, &[]).await?.get(0))
}

async fn entid(client: &Client, schema: &str, ident: &str) -> Res<Option<i64>> {
    let sql = format!("SELECT entid FROM {schema}.idents WHERE ident = $1");
    Ok(client.query_opt(&sql, &[&ident]).await?.map(|r| r.get(0)))
}

async fn db_stats(client: &Client, store: &str) -> Res<ResponseValue> {
    let schema = schema_of(client, store).await?;
    let sql = format!(
        "SELECT (SELECT pg_catalog.count(*) FROM {schema}.datoms WHERE added), \
                (SELECT pg_catalog.count(*) FROM {schema}.transactions), \
                (SELECT pg_catalog.count(*) FROM {schema}.schema), \
                (SELECT COALESCE(pg_catalog.max(tx), 0) FROM {schema}.transactions)"
    );
    let row = client.query_one(&sql, &[]).await?;
    let keys = ["datoms", "transactions", "schema-attributes", "basis-t"];
    let counts = keys.into_iter().enumerate();
    Ok(keyword_map(
        counts
            .map(|(i, key)| (key, ResponseValue::Integer(row.get(i))))
            .collect(),
    ))
}

// A name without its schema finds functions and operators in every schema of the
// role's search_path, and an exact match for the argument types wins wherever it
// is. So SQL here names pg_catalog, and casts operands to types it has an exact
// operator for.

/// A datom's value as pg_mentat's tagged JSON.
const VALUE_JSON: &str = "CASE value_type_tag \
     WHEN 0 THEN pg_catalog.to_jsonb(v_ref) \
     WHEN 1 THEN pg_catalog.to_jsonb(v_bool) \
     WHEN 2 THEN pg_catalog.to_jsonb(v_long) \
     WHEN 3 THEN pg_catalog.jsonb_build_object('_t', 'double', 'v', v_double) \
     WHEN 4 THEN pg_catalog.jsonb_build_object('_t', 'inst', 'v', \
         (EXTRACT(EPOCH FROM pg_catalog.date_trunc('second', v_instant))::bigint \
             OPERATOR(pg_catalog.*) 1000000::bigint) \
         OPERATOR(pg_catalog.+) (EXTRACT(MICROSECONDS FROM v_instant)::bigint \
             OPERATOR(pg_catalog.%) 1000000::bigint)) \
     WHEN 7 THEN pg_catalog.jsonb_build_object('_t', 'string', 'v', v_text) \
     WHEN 8 THEN pg_catalog.jsonb_build_object('_t', 'keyword', 'v', v_keyword) \
     WHEN 10 THEN pg_catalog.jsonb_build_object('_t', 'uuid', 'v', v_uuid) \
     WHEN 11 THEN pg_catalog.jsonb_build_object('_t', 'bytes', 'v', \
         pg_catalog.encode(v_bytes, 'hex')) END";

/// Index order among values: by type, then by value.
const VALUE_ORDER: &str = "value_type_tag, v_ref, v_bool, v_long, v_double, \
     v_text COLLATE \"C\", v_keyword COLLATE \"C\", v_instant, v_uuid, v_bytes";

/// SQL conditions and their parameters. Every parameter is text that the SQL
/// casts, so that one list can hold them all.
#[derive(Default)]
struct Conditions {
    sql: Vec<String>,
    params: Vec<String>,
}

impl Conditions {
    fn param(&mut self, value: impl ToString) -> String {
        self.params.push(value.to_string());
        format!("(${}::pg_catalog.text)", self.params.len())
    }

    /// `e` or `a` equals an entity id, or the entity an ident names.
    async fn entity(
        &mut self,
        column: &str,
        value: &edn::Value,
        client: &Client,
        schema: &str,
    ) -> Res<()> {
        let id = match value {
            edn::Value::Integer(id) => *id,
            edn::Value::Keyword(k) => entid(client, schema, &k.to_string())
                .await?
                .ok_or_else(|| OpError::NotFound(format!("Ident {k}")))?,
            other => {
                return Err(ParseError::Invalid(format!(
                    "expected an entity id or an ident, got {other}"
                ))
                .into())
            }
        };
        let p = self.param(id);
        self.sql.push(format!("{column} = {p}::bigint"));
        Ok(())
    }

    /// The value compares (`op`) with `value`, among values of its type. A
    /// keyword in place of a ref names the entity.
    fn value(&mut self, op: &str, value: &edn::Value, schema: &str) -> Res<()> {
        let sql = match value {
            edn::Value::Boolean(b) => format!("v_bool {op} {}::boolean", self.param(b)),
            edn::Value::Integer(i) => {
                let p = self.param(i);
                format!("(v_long {op} {p}::bigint OR v_ref {op} {p}::bigint)")
            }
            edn::Value::Float(f) => format!("v_double {op} {}::pg_catalog.float8", self.param(f.0)),
            edn::Value::Text(s) => format!("v_text COLLATE \"C\" {op} {}", self.param(s)),
            edn::Value::Keyword(k) => {
                let p = self.param(k);
                format!(
                    "(v_keyword COLLATE \"C\" {op} pg_catalog.ltrim({p}, ':') \
                     OR v_ref {op} (SELECT entid FROM {schema}.idents WHERE ident = {p}))"
                )
            }
            edn::Value::Instant(t) => {
                let p = self.param(t.to_micros());
                format!(
                    "v_instant {op} (pg_catalog.to_timestamp( \
                         ({p}::bigint OPERATOR(pg_catalog./) 1000000::bigint)::pg_catalog.float8) \
                     OPERATOR(pg_catalog.+) \
                         (({p}::bigint OPERATOR(pg_catalog.%) 1000000::bigint)::pg_catalog.float8 \
                         OPERATOR(pg_catalog.*) interval '1 microsecond'))"
                )
            }
            edn::Value::Uuid(u) => format!("v_uuid {op} {}::pg_catalog.uuid", self.param(u)),
            edn::Value::Bytes(b) => {
                let p = self.param(hex::encode(b));
                format!("v_bytes {op} pg_catalog.decode({p}, 'hex')")
            }
            other => {
                return Err(ParseError::Invalid(format!("{other} can't be a datom's value")).into())
            }
        };
        self.sql.push(sql);
        Ok(())
    }

    fn tx(&mut self, op: &str, tx: i64) {
        let p = self.param(tx);
        self.sql.push(format!("tx {op} {p}::bigint"));
    }

    /// The datoms of `source` that meet every condition.
    async fn read(
        &self,
        client: &Client,
        source: &str,
        order: &str,
        limit: Option<u64>,
    ) -> Res<Vec<tokio_postgres::Row>> {
        let mut sql = format!("SELECT e, a, {VALUE_JSON}, tx, added FROM {source}");
        if !self.sql.is_empty() {
            sql += &format!(" WHERE {}", self.sql.join(" AND "));
        }
        sql += &format!(" ORDER BY {order}");
        if let Some(limit) = limit {
            sql += &format!(" LIMIT {limit}");
        }
        let params: Vec<&(dyn ToSql + Sync)> = self.params.iter().map(|p| p as _).collect();
        Ok(client.query(&sql, &params).await?)
    }
}

/// `[e a v tx added]`
fn datom(row: &tokio_postgres::Row) -> Res<ResponseValue> {
    Ok(ResponseValue::Vector(vec![
        ResponseValue::Integer(row.get(0)),
        ResponseValue::Integer(row.get(1)),
        from_json(json_at(row, 2)?),
        ResponseValue::Integer(row.get(3)),
        ResponseValue::Boolean(row.get(4)),
    ]))
}

async fn read_datoms(client: &Client, datoms: &Datoms) -> Res<ResponseValue> {
    let schema = schema_of(client, &datoms.store).await?;
    let parts = match datoms.index {
        DatomsIndex::EAVT => ["e", "a", "v", "tx"],
        DatomsIndex::AEVT => ["a", "e", "v", "tx"],
        DatomsIndex::AVET => ["a", "v", "e", "tx"],
        DatomsIndex::VAET => ["v", "a", "e", "tx"],
    };
    if datoms.components.len() > parts.len() {
        return Err(ParseError::Invalid("an index has four components".to_string()).into());
    }
    let mut conditions = Conditions::default();
    if datoms.index == DatomsIndex::VAET {
        conditions.sql.push("value_type_tag = 0".to_string());
    }
    for (part, value) in parts.iter().zip(&datoms.components) {
        match *part {
            "v" => conditions.value("=", value, &schema)?,
            part => conditions.entity(part, value, client, &schema).await?,
        }
    }
    if let Some(start) = &datoms.start {
        conditions.value(">=", start, &schema)?;
    }
    if let Some(end) = &datoms.end {
        conditions.value("<", end, &schema)?;
    }
    let order = parts.map(|p| if p == "v" { VALUE_ORDER } else { p });
    let source = format!("{schema}.current_datoms");
    let rows = conditions
        .read(client, &source, &order.join(", "), datoms.limit)
        .await?;
    let datoms = rows.iter().map(datom).collect::<Res<_>>()?;
    Ok(ResponseValue::Vector(datoms))
}

/// The log from `start` up to but not including `end`: `{:t tx :data [datom]}`
/// for each transaction.
async fn tx_range(
    client: &Client,
    store: &str,
    start: Option<i64>,
    end: Option<i64>,
) -> Res<ResponseValue> {
    let schema = schema_of(client, store).await?;
    let mut conditions = Conditions::default();
    if let Some(start) = start {
        conditions.tx(">=", start);
    }
    if let Some(end) = end {
        conditions.tx("<", end);
    }
    let source = format!("{schema}.datoms");
    let order = format!("tx, e, a, added, {VALUE_ORDER}");
    let rows = conditions.read(client, &source, &order, None).await?;
    let transactions = rows
        .chunk_by(|x, y| x.get::<_, i64>(3) == y.get::<_, i64>(3))
        .map(|rows| {
            let datoms = rows.iter().map(datom).collect::<Res<_>>()?;
            Ok(keyword_map(vec![
                ("t", ResponseValue::Integer(rows[0].get(3))),
                ("data", ResponseValue::Vector(datoms)),
            ]))
        });
    Ok(ResponseValue::Vector(transactions.collect::<Res<_>>()?))
}

fn keyword_map(entries: Vec<(&str, ResponseValue)>) -> ResponseValue {
    let entries = entries
        .into_iter()
        .map(|(k, v)| (ResponseValue::Keyword(k.to_string()), v));
    ResponseValue::Map(entries.collect())
}

/// Read pg_mentat's JSON. Types JSON lacks come as `{"_t": type, "v": value}`;
/// a plain string that starts with `:` is a keyword, and so is a map's key.
fn from_json(json: Json) -> ResponseValue {
    match json {
        Json::Null => ResponseValue::Nil,
        Json::Bool(b) => ResponseValue::Boolean(b),
        Json::Number(n) => n
            .as_i64()
            .map(ResponseValue::Integer)
            .or_else(|| n.as_f64().map(ResponseValue::Float))
            .unwrap_or_else(|| ResponseValue::String(n.to_string())),
        Json::String(s) => match s.strip_prefix(':') {
            Some(keyword) => ResponseValue::Keyword(keyword.to_string()),
            None => ResponseValue::String(s),
        },
        Json::Array(items) => ResponseValue::Vector(items.into_iter().map(from_json).collect()),
        Json::Object(map) => {
            if let Some(value) = tagged(&map) {
                return value;
            }
            let entries = map.into_iter().map(|(k, v)| (map_key(k), from_json(v)));
            ResponseValue::Map(entries.collect())
        }
    }
}

/// A keyword, except for a name a pull's `:as` gave that can't be one, such as
/// `"two words"`.
fn map_key(key: String) -> ResponseValue {
    let name = key.strip_prefix(':').unwrap_or(&key);
    let text = format!(":{name}");
    match crate::protocol::parser::read_edn(&text) {
        Ok(edn::Value::Keyword(k)) if k.to_string() == text => {
            ResponseValue::Keyword(name.to_string())
        }
        _ => ResponseValue::String(key),
    }
}

fn tagged(map: &serde_json::Map<String, Json>) -> Option<ResponseValue> {
    let (tag, v) = (map.get("_t")?.as_str()?, map.get("v")?);
    let text = || v.as_str().map(str::to_string);
    match tag {
        "inst" => v.as_i64().map(ResponseValue::Instant),
        // NaN and the infinities are strings, which f64 parses.
        "double" => v
            .as_f64()
            .or_else(|| v.as_str()?.parse().ok())
            .map(ResponseValue::Float),
        "uuid" => text().map(ResponseValue::Uuid),
        "string" => text().map(ResponseValue::String),
        "keyword" => text().map(|k| ResponseValue::Keyword(k.trim_start_matches(':').to_string())),
        "bytes" => hex::decode(v.as_str()?).ok().map(ResponseValue::Bytes),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tagged_json_keeps_its_types() {
        for (json, value) in [
            (json!(5), ResponseValue::Integer(5)),
            (json!({"_t": "double", "v": 5}), ResponseValue::Float(5.0)),
            (
                json!({"_t": "double", "v": "-Infinity"}),
                ResponseValue::Float(f64::NEG_INFINITY),
            ),
            (json!(":a/b"), ResponseValue::Keyword("a/b".into())),
            (
                json!({"_t": "string", "v": ":)"}),
                ResponseValue::String(":)".into()),
            ),
            (json!({"_t": "inst", "v": -1}), ResponseValue::Instant(-1)),
            (
                json!({"_t": "bytes", "v": "00ff"}),
                ResponseValue::Bytes(vec![0, 255]),
            ),
            (
                json!({":as \"x\"": 1, "two words": 2, "Name": 3}),
                ResponseValue::Map(vec![
                    (
                        ResponseValue::String(":as \"x\"".into()),
                        ResponseValue::Integer(1),
                    ),
                    (
                        ResponseValue::Keyword("Name".into()),
                        ResponseValue::Integer(3),
                    ),
                    (
                        ResponseValue::String("two words".into()),
                        ResponseValue::Integer(2),
                    ),
                ]),
            ),
            (
                json!({":db/id": 1, ":p/_boss": [2]}),
                keyword_map(vec![
                    ("db/id", ResponseValue::Integer(1)),
                    (
                        "p/_boss",
                        ResponseValue::Vector(vec![ResponseValue::Integer(2)]),
                    ),
                ]),
            ),
        ] {
            assert_eq!(from_json(json.clone()), value, "{json}");
        }
    }

    #[test]
    fn tempids_are_strings_in_a_transaction_report() {
        let report = r#"{"db-before":{"basis-t":1},"db-after":{"basis-t":2},"tx-data":[],
                         "tempids":{":t":7},"schema_changed":false}"#;
        let ResponseValue::Map(entries) = tx_report(report).unwrap() else {
            panic!("not a map");
        };
        assert_eq!(entries.len(), 4);
        assert_eq!(
            entries[3].1,
            ResponseValue::Map(vec![(
                ResponseValue::String(":t".into()),
                ResponseValue::Integer(7)
            )])
        );
    }
}
