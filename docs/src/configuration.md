# Configuration (GUCs)

pg_mentat exposes its configuration through PostgreSQL's Grand Unified Configuration (GUC) system. All parameters use the `mentat.` prefix and can be set at the session, transaction, or system level.

The settings exist once a session has loaded pg_mentat's library: by its first call of one of the functions, by `LOAD 'pg_mentat';`, or from the start with `shared_preload_libraries`.  Before that, `SHOW` doesn't know them, and neither does `ALTER SYSTEM` up to PostgreSQL 16.  `SET` takes any name that starts with `mentat.`, so a misspelled one gives no error.

## Setting Parameters

```sql
LOAD 'pg_mentat';  -- if the session hasn't used it yet

-- Session level
SET mentat.query_timeout_ms = 60000;

-- Transaction level (reverts after transaction)
SET LOCAL mentat.max_result_rows = 500000;

-- System level (requires superuser, persists across restarts)
ALTER SYSTEM SET mentat.slow_query_threshold_ms = 200;
SELECT pg_reload_conf();

-- Per-query (via SET LOCAL in a transaction block)
BEGIN;
SET LOCAL mentat.enable_optimizer_hints = true;
SELECT edn_q('[:find ?ident :where [_ :db/ident ?ident]]', '{}');
COMMIT;
```

<!-- doc-sql
LOAD 'pg_mentat';
ALTER SYSTEM RESET mentat.slow_query_threshold_ms;
SELECT edn_t('[{:db/ident :person/name :db/valueType :db.type/string :db/cardinality :db.cardinality/one}]');
-->

## Query Execution Parameters

### `mentat.query_timeout_ms`

| Property | Value |
|----------|-------|
| Type | integer |
| Default | 30000 (30 seconds) |
| Range | 0 - 2147483647 |
| Context | userset |

Maximum time for a single Datalog query or pull in milliseconds: `edn_q`, `edn_q_rows`, `mentat_explain`, `edn_pull`, `mentat_pull_many`, and the functions built on them.  The time counts from reading the query to building its result, so compiling and planning are part of it.  Each query has its own time, also when one SQL statement or PL/pgSQL function runs several; a query that runs inside another, in a row security policy for example, shares the outer one's.  Set to 0 to disable (not recommended in production).

It does not apply to SQL views of a Datalog query: those of `create_datalog_view`, `create_datalog_materialized_view`, and `materialize`, and `mentat_query_view`, which they call.  A write to the store refreshes the `on_write` ones, and `pg_restore` refreshes all, so a limit there would stop writes and restores.  `statement_timeout` applies to all of them.

A query that runs out of time fails with SQLSTATE `57014` (`query_canceled`) and an error that names this setting:

```
ERROR:  :db.error/query-timeout Query exceeded the timeout of 30000ms. Adjust mentat.query_timeout_ms or optimize the query.
HINT:   SET LOCAL mentat.query_timeout_ms = 300000 (0 = no limit) allows this transaction's queries more time.
```

It works beside PostgreSQL's `statement_timeout` and never changes it: whichever is shorter ends the query.  PL/pgSQL's `WHEN OTHERS` does not catch this error; name `query_canceled` to handle it.

The limit needs one of the 10 timers that PostgreSQL has for all extensions of a session.  If the others have taken all of them, PostgreSQL ends the session at its first query with `FATAL: cannot add more timeout reasons`.  With `mentat.query_timeout_ms = 0` no timer is used.

Queries and pulls run without PostgreSQL's JIT compilation (`jit = off` until the query ends, whatever the session has).  A timeout or a cancel can't stop JIT while it compiles, which takes minutes for a very large query, and it does not make these queries faster.  A view or materialized view of a Datalog query runs it through `mentat_query_view`, also in a refresh, so it runs without JIT too.  The SQL statement around it, for example your join of two such views, runs with the session's own settings.

#### After a large import

PostgreSQL plans joins by the statistics of the tables, which `ANALYZE` collects.  Without them, or with those from before an attribute was added, joins can be many times slower.  Run `ANALYZE` when an import has finished, and after the first data of new attributes.

Autovacuum does it too, but only when enough has changed: 10,000 rows in a table of current values (one for each value type), or 50,000 in a table of the history.  So it never analyzes a small store, or a value type with few values in a large one, unless you do.

pg_mentat works around missing statistics, so that such queries end.  It leaves nested loops out of the plans of joins that PostgreSQL could only guess at (`enable_nestloop = off` for that query).  Once some of the tables that a query reads have statistics, it does so only if the query joins one without them with itself.  It also makes PostgreSQL expect the rows of an average attribute for one that is newer than the statistics.  A lookup can then take some milliseconds more.

Before 1.23.0 this setting did not stop a running query.  Instead, it replaced the caller's `statement_timeout` for the rest of the transaction.

```sql
SET mentat.query_timeout_ms = 60000;  -- 60 seconds
```

### `mentat.max_result_rows`

| Property | Value |
|----------|-------|
| Type | integer |
| Default | 100000 |
| Range | 0 - 2147483647 |
| Context | userset |

Maximum number of result rows returned by a single query. Prevents cartesian explosions from consuming all available memory. Set to 0 for unlimited (not recommended in production).

It applies to `edn_q` and `edn_q_rows` alike, only when the query has no
explicit `:limit` / `"limit"` input. It does not apply to SQL views of a
Datalog query (`mentat_query_view`, `create_datalog_view`, `materialize`),
which have all of their rows. A query that would return more rows
fails -- it is never silently truncated -- with an error naming the
setting and a value to try:

```
ERROR:  :db.error/result-limit-exceeded Query returned more than mentat.max_result_rows = 100000 rows.
        Raise it for this transaction with SET LOCAL mentat.max_result_rows = 1000000 (0 = unlimited),
        add :limit to the query or a "limit" input, or stream the rows with edn_q_rows.
```

```sql
SET mentat.max_result_rows = 50000;
```

### `mentat.max_recursion_depth`

| Property | Value |
|----------|-------|
| Type | integer |
| Default | 100 |
| Range | 1 - 10000 |
| Context | userset |

How many levels an unbounded recursion in a pull pattern, `{:attr ...}`, may go down.  A pull that would go deeper fails and names this setting; it is not cut off.  A recursion with a depth of its own, `{:attr 5}`, is not limited by it.

It does not apply to rules.  A recursive rule stops by itself when a round finds no new rows, so a cycle in the data does not make it endless.  Only a rule that computes new values, such as `[(n ?y) (n ?x) [(+ ?x 1) ?y]]`, can run on, and `mentat.query_timeout_ms` stops that one.

Before 1.23.0 this setting had no effect, and an unbounded pull was cut off after 100 levels without notice.

```sql
SET mentat.max_recursion_depth = 50;
```

### `mentat.temp_file_limit`

| Property | Value |
|----------|-------|
| Type | string |
| Default | `"1GB"` |
| Context | userset |

Maximum disk space for intermediate results during query execution (sorts, hash joins, materialization).  It is PostgreSQL's `temp_file_limit` while the query runs, and the caller's own value returns afterwards.  `'-1'` means no limit.

`temp_file_limit` is a superuser parameter, so it is applied only when the
caller may set it (a non-superuser's queries run under the server's own
`temp_file_limit`). When a query exceeds it, the error names this setting
and suggests a value (4x the current one):

```
ERROR:  :db.error/temp-file-limit-exceeded temporary file size exceeds temp_file_limit (1048576kB)
        (edn_q applies temp_file_limit from mentat.temp_file_limit = 1GB)
HINT:   As a superuser: SET LOCAL mentat.temp_file_limit = '4GB' (or '-1' for no limit), ...
```

```sql
SET mentat.temp_file_limit = '2GB';
```

## Optimizer Parameters

### `mentat.enable_optimizer_hints`

| Property | Value |
|----------|-------|
| Type | boolean |
| Default | false |
| Context | userset |

When enabled, pg_mentat applies optimizer hints during query execution:
- Sets `work_mem` to `mentat.default_work_mem` for complex queries (multiple joins, aggregates, CTEs)
- May disable sequential scan for queries that should use indexes

Enable this if you observe suboptimal query plans. Disable if it conflicts with your global PostgreSQL tuning.

```sql
SET mentat.enable_optimizer_hints = true;
```

### `mentat.default_work_mem`

| Property | Value |
|----------|-------|
| Type | string |
| Default | `"64MB"` |
| Context | userset |

The `work_mem` value applied during Mentat query execution when `mentat.enable_optimizer_hints` is true. Only affects queries with multiple joins, aggregates, or CTEs.

```sql
SET mentat.default_work_mem = '128MB';
```

## Explain Parameters

### `mentat.explain_format`

| Property | Value |
|----------|-------|
| Type | string |
| Default | `"text"` |
| Context | userset |

Output format for `mentat_explain()` plans. Valid values: `text`, `json`, `yaml`, `xml`.

```sql
SET mentat.explain_format = 'json';
SELECT mentat_explain('[:find ?e :where [?e :person/name]]', '{}');
```

## Monitoring Parameters

### `mentat.slow_query_threshold_ms`

| Property | Value |
|----------|-------|
| Type | integer |
| Default | 100 |
| Range | 0 - 2147483647 |
| Context | userset |

Queries exceeding this threshold (in milliseconds) are logged at `WARNING` level with their execution time and generated SQL. Set to 0 to disable slow query logging.

```sql
SET mentat.slow_query_threshold_ms = 200;
```

### `mentat.log_all_queries`

| Property | Value |
|----------|-------|
| Type | boolean |
| Default | false |
| Context | userset |

When enabled, logs the generated SQL for every query (not just slow ones). Useful for debugging but verbose. Not recommended in production.

```sql
SET mentat.log_all_queries = true;
```

## Automatic Index Management

See [Operations: automatic index management](operations.md#7-automatic-index-management)
for the rules. All of these are `superuser` context (`ALTER SYSTEM` /
`ALTER DATABASE ... SET` / a superuser's `SET`).

### `mentat.auto_index`

| Property | Value |
|----------|-------|
| Type | enum: `off`, `schema`, `adaptive` |
| Default | `schema` |
| Context | superuser |

- `schema` -- only the indexes the extension ships (EAVT/AEVT/VAET on the
  history tables, AEV/AVET on the current-state projection) are created
  automatically. Evidence is collected; `mentat_tune_indexes()` acts only
  when you call it. Nothing is ever dropped on its own.
- `adaptive` -- additionally run `mentat_tune_indexes(false)` every
  `mentat.auto_index_every_n_tx` `edn_t` calls of a backend.
- `off` -- collect no evidence; `mentat_tune_indexes()` returns nothing.

### `mentat.auto_index_every_n_tx`

| Property | Value |
|----------|-------|
| Type | integer |
| Default | 1000 |
| Range | 0 - 2147483647 |
| Context | superuser |

Every N `edn_t` calls a backend flushes its range-predicate evidence to
`mentat.index_evidence` and, in `adaptive` mode, tunes. 0 disables the
amortized runs.

### `mentat.auto_index_lock_timeout`

| Property | Value |
|----------|-------|
| Type | integer (ms) |
| Default | 100ms |
| Context | superuser |

How long an amortized (`edn_t`-triggered) `CREATE INDEX` may wait for its
table lock. If it would wait longer the run is skipped (`LOG: mentat
auto_index: tuning skipped (55P03: ...)`) and retried at the next tick; the
`edn_t` itself never fails because of it.

### `mentat.auto_index_min_queries`

| Property | Value |
|----------|-------|
| Type | integer |
| Default | 50 |
| Context | superuser |

Range-predicate queries on one attribute (summed over backends, as
flushed) before a range index is created for it.

### `mentat.auto_index_min_rows`

| Property | Value |
|----------|-------|
| Type | integer |
| Default | 100000 |
| Context | superuser |

An attribute with fewer history rows than this gets no index (a scan of it
is already cheap).

### `mentat.auto_index_idle_window`

| Property | Value |
|----------|-------|
| Type | integer (s) |
| Default | 7d |
| Context | superuser |

A managed index whose `idx_scan` has not grown for this long while its
table took writes is dropped. Also the minimum age before any managed
index can be dropped (hysteresis). `0` makes unused managed indexes
droppable at the next run.

## Recommended Production Configuration

```sql
-- postgresql.conf or ALTER SYSTEM
LOAD 'pg_mentat';

-- Prevent runaway queries
ALTER SYSTEM SET mentat.query_timeout_ms = 30000;
ALTER SYSTEM SET mentat.max_result_rows = 100000;
ALTER SYSTEM SET mentat.max_recursion_depth = 100;
ALTER SYSTEM SET mentat.temp_file_limit = '1GB';

-- Monitor performance
ALTER SYSTEM SET mentat.slow_query_threshold_ms = 100;
ALTER SYSTEM SET mentat.log_all_queries = false;

-- Let the optimizer help
ALTER SYSTEM SET mentat.enable_optimizer_hints = true;
ALTER SYSTEM SET mentat.default_work_mem = '64MB';

SELECT pg_reload_conf();
```

<!-- doc-sql
LOAD 'pg_mentat';
ALTER SYSTEM RESET mentat.query_timeout_ms;
ALTER SYSTEM RESET mentat.max_result_rows;
ALTER SYSTEM RESET mentat.max_recursion_depth;
ALTER SYSTEM RESET mentat.temp_file_limit;
ALTER SYSTEM RESET mentat.slow_query_threshold_ms;
ALTER SYSTEM RESET mentat.log_all_queries;
ALTER SYSTEM RESET mentat.enable_optimizer_hints;
ALTER SYSTEM RESET mentat.default_work_mem;
-->

## Recommended Development Configuration

```sql
-- More permissive for development/testing
SET mentat.query_timeout_ms = 0;          -- no timeout
SET mentat.max_result_rows = 0;           -- unlimited
SET mentat.max_recursion_depth = 1000;    -- deep graphs
SET mentat.slow_query_threshold_ms = 0;   -- log everything
SET mentat.log_all_queries = true;        -- see all SQL
SET mentat.explain_format = 'json';       -- structured plans
```

## Viewing Current Settings

```sql
LOAD 'pg_mentat';
SHOW mentat.query_timeout_ms;
SHOW mentat.enable_optimizer_hints;

-- Or view all mentat settings
SELECT name, setting, short_desc
FROM pg_settings
WHERE name LIKE 'mentat.%'
ORDER BY name;
```
