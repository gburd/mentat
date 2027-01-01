# SQL Function Reference

`CREATE EXTENSION pg_mentat` makes functions in two schemas. The short names (`mentat.t`, `mentat.q`, ...) and most helpers are in the schema `mentat`. The `edn_*` and `mentat_*` functions and those that take a store (`t(store, ...)`, `q(store, ...)`, `create_store`, `subscribe`, ...) are in the schema you install the extension in, `public` by default.

## Function Naming Convention

pg_mentat provides two sets of function names:

**Convenience aliases** for the default store, in the schema `mentat`:

<!-- doc-sql
SELECT edn_t('[{:db/ident :person/name :db/valueType :db.type/string :db/cardinality :db.cardinality/one}
                {:db/ident :person/age :db/valueType :db.type/long :db/cardinality :db.cardinality/one}
                {:db/ident :person/email :db/valueType :db.type/string :db/cardinality :db.cardinality/one}
                {:db/ident :person/active :db/valueType :db.type/boolean :db/cardinality :db.cardinality/one}]');
SELECT edn_t('[{:db/id 10001 :person/name "Alice" :person/age 30 :person/email "a@b.com"}
                {:db/id 1000042 :person/name "Carol"} {:db/id 1000043 :person/name "Dave"}]');
-->

```sql
SELECT mentat.t('[{:person/name "Alice"}]');
SELECT mentat.q('[:find ?e :where [?e :person/name "Alice"]]');
SELECT mentat.pull('[*]', 10001);
```

**Core functions** use the cross-backend `edn_*` names shared with the SQLite
and DuckDB extensions (since 1.9.0):

```sql
SELECT edn_t('[{:person/name "Alice"}]');
SELECT edn_q('[:find ?e :where [?e :person/name "Alice"]]', '{}');
SELECT edn_pull('[*]', 10001);
```

```sql,script
SELECT edn_eval('(+ 1 2)');   -- only in builds with the `script` feature
```

**Deprecated names.** Before 1.9.0 these were `mentat_transact`, `mentat_query`,
`mentat_pull` and `mentat_eval`. The old names still work: they are thin SQL
wrappers over the `edn_*` functions (`COMMENT`ed as deprecated) and will be
removed in a future major release. Other functions keep their `mentat_` prefix.

### Quick Reference

| Convenience alias | Full function | Description |
|-------------------|--------------|-------------|
| `mentat.t(edn)` | `edn_t(edn)` | Transact EDN data |
| `mentat.q(query, inputs)` | `edn_q(query, inputs)` | Run a Datalog query |
| -- | `edn_q_rows(query, inputs)` | Run a query, one JSONB row per result |
| `mentat.pull(pattern, eid)` | `edn_pull(pattern, eid)` | Pull entity attributes |
| `mentat.pull_many(pattern, eids)` | `mentat_pull_many(pattern, eids)` | Pull multiple entities |
| `mentat.entity(eid)` | `mentat_entity(eid)` | All attributes as JSON |
| `mentat.schema()` | `mentat_schema()` | Current schema |
| `mentat.explain(query)` | `mentat_explain(query)` | Show generated SQL |
| `mentat.stats()` | `mentat_query_stats()` | Execution statistics |
| `mentat.storage()` | `mentat_storage_stats()` | Storage statistics |
| `mentat.cache_stats()` | `mentat_stmt_cache_stats()` | Statement cache info |
| `mentat.cache_clear()` | `mentat_stmt_cache_clear()` | Clear statement cache |

---

## Transaction Functions

### `mentat.t(edn)` / `edn_t(edn)`

Execute a transaction. Returns a JSON transaction report:

```json
{"db-before": {"basis-t": 1000000000001}, "db-after": {"basis-t": 1000000000002},
 "tx-data": [[e, a, v, tx, added], ...], "tempids": {"tempid-1": 1000003},
 "schema_changed": false, "datoms_asserted": 2, "datoms_retracted": 0}
```

Each `v` in `tx-data` says its type:

| Type | Example |
|------|---------|
| ref, long | `42` |
| boolean | `true` |
| keyword | `":status/open"` |
| string | `"plain"`, or `{"_t": "string", "v": ":looks/like-a-keyword"}` if it starts with `:` (since 1.23.0) |
| double | `{"_t": "double", "v": 2.5}`; NaN and the infinities have a string: `{"_t": "double", "v": "NaN"}`, `"Infinity"`, `"-Infinity"` (since 1.23.0) |
| instant | `{"_t": "inst", "v": 1714000000000000}`, in microseconds since 1970 |
| uuid | `{"_t": "uuid", "v": "550e8400-e29b-41d4-a716-446655440000"}` |
| bytes | `{"_t": "bytes", "v": "00ff"}`, in hex (a plain string before 1.23.0) |

`mentat_with` returns the same report. It is always valid JSON (before 1.23.0 a
NaN, a control character, or a tempid with a quote broke it).

`datoms_asserted` / `datoms_retracted` count the datoms the transaction wrote,
leaving out its `:db/txInstant`; both are 0 when the transaction changed
nothing (e.g. it re-asserted values already there). The embedded engine's
`TxReport` and the DuckDB extension's `edn_t` report the same counts.

`edn_t` runs in the caller's transaction, at its isolation level. Under READ
COMMITTED (the default) and SERIALIZABLE, concurrent transactions keep a
cardinality-one attribute to one live value, `:db/cas` is atomic, a
`:db/unique` value stays on one entity, and a schema alteration to
`:db.cardinality/one` or `:db/unique` can't race a write: a second writer of
the same value waits for the first to commit, then replaces its value (or its
cas fails). Under SERIALIZABLE it may get a serialization failure instead;
retry. Avoid REPEATABLE READ. There a racing replacement or cas fails with a
serialization error, but two first assertions of one attribute on one entity,
two new entities claiming one unique value, or a write racing a many-to-one
alteration can both commit and leave two live values.

The locks are advisory ones, which `pg_locks` shows with `classid` 1299084336 to
1299084340. Each locked value takes a slot in PostgreSQL's shared lock table. A
transaction that writes more values than `max_locks_per_transaction` (64 by default)
locks the whole attribute instead, so other writers of that attribute wait until it
ends. Raise the setting if large transactions run beside other writers.

The entity a lookup ref (`[:attr value]`) or an upsert names is looked up under
those locks (since 1.23.0): it still has that value when the transaction commits.
`:db/retractEntity` retracts what the entity holds once the transactions that are
changing one of its values have ended. It doesn't keep others from adding to the
entity: a concurrent transaction that names it by its entity id, or by an ident, can
give it another value of a cardinality-many attribute, a value of an attribute it had
none of, or a new ref to it, and that stays.
One that names it by a lookup ref waits, and then finds no such entity.

A transaction that calls
a transaction function (`:db/fn`), or retracts a `:db/ident`, has the store to
itself: it waits for the store's open transactions, and later ones wait for it.
So a transaction function that reads a value and returns a plain assertion of
a new one loses no update, as in Datomic. If one takes long, or your own
transaction stays open after it, every other writer of the store waits.

A serialization failure (SQLSTATE 40001) or a deadlock (40P01) is PostgreSQL's
own error: retry the whole transaction. `edn_t` doesn't retry by itself.

One call in a transaction of its own (autocommit) that changes no schema can't
deadlock with others like it. A transaction with several calls holds the locks of
the first while it waits for those of the next, so it can. To avoid that:

- write in the same order everywhere, entities and stores;
- change the schema, call a transaction function, retract a `:db/ident`, or run
  `mentat_excise` in the first call, or in a transaction of its own. Each of
  these needs the store more or less to itself, so after a write in the same
  transaction it waits for others that can be waiting for that write;
- don't retract, in a later call, the value by which other transactions look the
  entity up;
- better, put everything in one call: its items can be about any number of
  entities.

And retry on 40P01 all the same.

A trigger on a store's tables can call `t()` or `edn_t` itself, on any store. It
can't change a fact that the transaction that fired it is writing.

The transaction gets its id (`basis-t`) once it holds its locks. See
[Transaction IDs](time-travel.md#transaction-ids) for the order that gives.

```sql
SELECT mentat.t('[
  {:db/id "tempid-1"
   :person/name "Alice"
   :person/age 30}
]');
```

`mentat.t(edn)` and `edn_t(edn)` transact against the default store. For a [named store](multi-tenancy.md), give its name first:

<!-- doc-sql
SELECT create_store('shop');
SELECT t('shop', '[{:db/ident :event/type :db/valueType :db.type/string :db/cardinality :db.cardinality/one}]');
-->

```sql
SELECT t('shop', '[{:event/type "click"}]');
```

### `mentat_with(edn)` — Speculative Transaction

Execute a transaction without persisting it. Returns the same report format, but writes nothing. Useful for validation or "what-if" analysis.

```sql
SELECT mentat_with('[
  {:person/name "Test" :person/age 99}
]');
```

---

## Query Functions

### `mentat.q(query, inputs)` / `edn_q(query, inputs)`

Execute a Datalog query. Returns JSONB with `columns` and `results`.

```sql
-- Simple query
SELECT mentat.q('
  [:find ?name ?age
   :where [?e :person/name ?name]
          [?e :person/age ?age]
          [(> ?age 21)]]
');

-- With input bindings (positional, matching :in clause order)
SELECT mentat.q('
  [:find ?name
   :in $ ?min-age
   :where [?e :person/name ?name]
          [?e :person/age ?age]
          [(>= ?age ?min-age)]]
', '{"inputs": [25]}');
```

The `inputs` parameter is a JSON object, empty (`'{}'`) for none:
- `inputs` has one value for each binding in `:in`, in order;
- the other [query options](datalog.md#query-options) are `asOf`, `since`, `history`, `limit`, `offset`, `tagged`. Since 1.18.0 any other key,
  or a non-integer `asOf` / `since`, is an error; before, it was ignored and
  the query read current state (`{"as_of": T}` returned today's values).

### `edn_q_rows(query, inputs DEFAULT '{}')` -- streamed rows

`RETURNS SETOF JSONB`: one JSON array per result row, in `:find` order,
with the same value encoding and the same `inputs` (`:in` bindings,
`asOf` / `since` / `history`, `limit` / `offset`) as `edn_q`. Use it when
the result is large -- `edn_q` returns one JSONB value, which PostgreSQL
caps at 1 GB and which must be built in memory before the first row
reaches the client -- or when you want to join / filter / aggregate the
rows in SQL:

```sql
SELECT r->>0 AS name, (r->>1)::int AS age
FROM edn_q_rows('[:find ?n ?a :where [?e :person/name ?n] [?e :person/age ?a]]') r
WHERE (r->>1)::int > 21;
```

Rows are read from a cursor in batches of 1000 into a tuplestore, which
PostgreSQL keeps in memory up to `work_mem` and spills to a temp file past
it, so backend memory does not grow with the result. `mentat.max_result_rows`
applies exactly as for `edn_q` (more rows than the limit is an error, not
a silent truncation), so both functions give the same answer for the
same settings; `SET LOCAL mentat.max_result_rows = 0` for an unbounded
stream. Default store only (like `edn_q`).

### `mentat_tune_indexes(dry_run DEFAULT true)` -- automatic indexes

Report (dry run) or apply the automatic index manager's creates / drops:
`RETURNS TABLE(action, index_name, table_name, reason)`. See
[Operations: automatic index management](operations.md#7-automatic-index-management).

### `mentat.explain(query)` / `mentat_explain(query)`

Show the generated SQL and PostgreSQL's EXPLAIN output without executing the query.

```sql
SELECT mentat.explain('[:find ?name :where [?e :person/name ?name]]');
```

### `mentat_query_sql(query, inputs)` — Generated SQL

Return the generated SQL, without running or explaining it, as JSON with the keys `sql`, `columns`, and `datalog`.

```sql
SELECT mentat_query_sql('[:find ?name :where [?e :person/name ?name]]', '{}')->>'sql';
```

### `mentat.create_datalog_view(name, query [, inputs])` — Create SQL VIEW from Datalog

Create a PostgreSQL view of a Datalog query. Its columns have the names of the variables, and are all of type `text`: write `age::bigint` to compare numbers. `mentat.create_datalog_materialized_view` makes a materialized one, and `mentat.drop_datalog_view(name)` drops either (pass `materialized => true` for that).

```sql
SELECT mentat.create_datalog_view('people_over_30', '
  [:find ?name ?age ?email
   :where [?e :person/name ?name]
          [?e :person/age ?age]
          [?e :person/email ?email]
          [(> ?age 30)]]
');

-- Now use it like any SQL view
SELECT * FROM people_over_30 WHERE name LIKE 'A%';
```

---

## Pull Functions

### `mentat.pull(pattern, eid)` / `edn_pull(pattern, eid)`

Pull attributes for a single entity. Returns a nested JSON document.

```sql
-- Pull everything
SELECT mentat.pull('[*]', 10001);

-- Pull specific attributes with nested refs
SELECT mentat.pull('[
  :person/name
  :person/age
  {:person/friends [:person/name :person/age]}
]', 10001);

-- Reverse lookup: who has this entity as a friend?
SELECT mentat.pull('[:person/name :person/_friends]', 10001);

-- With modifiers
SELECT mentat.pull('[
  :person/name
  {(:person/friends :limit 5 :as :top-friends) [:person/name]}
  {(:person/_friends :as :admirers) [:person/name]}
]', 10001);
```

### `edn_pull(pattern, eid, options)`

Pull on a historical basis (since 1.18.0). `options` takes `edn_q`'s temporal
keys: `{"asOf": T}` (the state after transaction T), `{"since": S}` (only the
current datoms transacted after S), or both (the assertions with S < tx <= T
not retracted by T). `'{}'` is the current state. Any other key is an error;
`"history"` does not apply to pull.

```sql
SELECT edn_pull('[:person/name :person/age]', 10001, '{"asOf": 1000}');
```

On a named store, `pull(store, pattern, eid, options)` takes the same
options; `q(store, ...)` uses it for a `(pull ?e [...])` find under `asOf` /
`since`.

### `mentat.pull_many(pattern, eids)` / `mentat_pull_many(pattern, eids)`

Pull the same pattern for multiple entities. Returns a JSON array.

```sql
SELECT mentat.pull_many('[:person/name :person/age]', ARRAY[10001, 10002, 10003]);
```

### `mentat.entity(eid)` / `mentat_entity(eid)`

Return all current attributes for an entity as a flat JSON map (equivalent to `pull('[*]', eid)`).

```sql
SELECT mentat.entity(10001);
```

---

## Schema Functions

### `mentat.schema()` / `mentat_schema()`

Return the full schema as JSON, keyed by attribute ident.

```sql
SELECT mentat.schema();
```

---

## Store Management

### `create_store(name [, description])`

Create a new isolated store with its own schema, tables, and indexes.

```sql
SELECT create_store('analytics', 'Event tracking store');
```

### `drop_store(name)`

Drop a store and all its data (irreversible).

### `list_stores()`

List all stores with metadata.

### `rename_store(old_name, new_name)`

Rename an existing store.

---

## Time Travel Functions

### `log(store, from_tx, to_tx)`

Return the transaction log for a range of transactions.

```sql
SELECT log('default', 1000000000001, 1000000000010);
```

### `diff(store, from_tx, to_tx, query, inputs)`

Run a query as of two transactions and compare: which rows of its result are new at the second, and which are gone.

```sql
SELECT diff('default', 1000000000003, 1000000000007,
            '[:find ?name :where [_ :person/name ?name]]', '{}');
```

### Time-travel via query parameters

`asOf`, `since`, and `history` are [query options](datalog.md#query-options):

```sql
-- The database as of transaction 1000000000005
SELECT mentat.q('
  [:find ?name :where [?e :person/name ?name]]
', '{"asOf": 1000000000005}');
```

---

## Excision Functions

### `mentat_excise(entity_ids, store, reason)`

Permanently remove entities from the database, including all history. This is the only operation that truly deletes data (GDPR compliance). The entities' partition must have `allow_excision = true`, and no other entity may still refer to them.

<!-- doc-sql
UPDATE mentat.partitions SET allow_excision = true;
SELECT create_store('acme');
UPDATE mentat_acme.partitions SET allow_excision = true;
SELECT t('acme', '[{:db/ident :p/name :db/valueType :db.type/string :db/cardinality :db.cardinality/one}]');
SELECT t('acme', '[{:db/id 1000042 :p/name "Eve"}]');
-->

```sql
-- Remove all data for two entities of the default store
SELECT mentat_excise(ARRAY[1000042, 1000043]::BIGINT[]);

-- On a named store, with a reason for mentat.excision_log
SELECT mentat_excise(ARRAY[1000042]::BIGINT[], 'acme', 'GDPR request 17');
```

Excision waits for the store's open transactions to end, and writes to the
store wait until the excising transaction ends, so nothing an open transaction
wrote on the entities survives a reported success (since 1.23.0). A write that
was waiting then runs as if it had started after the excision: a lookup ref to
an excised entity no longer resolves, but a write that names the entity by its
entid creates new data on it. It must run under READ COMMITTED and fails with
`:db.error/excision-isolation` otherwise. Reads don't wait.

An excision by an earlier version could leave behind what another session was writing:
[Excised entities that the log still has](operations.md#excised-entities-that-the-log-still-has)
says how to find and delete it.

Excision deletes the entities' datoms from the log and from the current-state
projection, their text from the store's fulltext table, their rows in the
default store's vector and geometry tables, and an excised enum entity's
`:db/ident`, all in the calling transaction. It refreshes the store's `on_write`
views (since 1.23.0). Any other materialized view (`materialize`, or any
`CREATE MATERIALIZED VIEW` over the store) keeps the rows it computed until it
is refreshed: run `refresh(store, view)` for each one after excising. Before 1.19.0 excision left the current-state projection
in place, so queries, `pull` and `entity` still returned the excised values.

PostgreSQL itself can still hold copies of excised values for a while. The
deleted rows stay on disk as dead tuples until `VACUUM` reclaims them, and
planner statistics (`pg_stats`: most common values, histogram bounds) keep
sampled values until the next `ANALYZE`. Roles that can read `pg_stats` for
those tables can see them. To clear them at once, run `VACUUM ANALYZE` on the
store's `datoms_<type>_new`, `current_<type>` and fulltext tables after
excising. WAL and existing backups keep their copies until they expire.

Every subscription of the store sends a notification after an excision (since
1.23.0). Before, a `subscribe` listener kept the last payload it had received,
which can include the excised values, until a later transaction sent a new one.

---

## Subscription Functions

### `subscribe(store, name, query [, token_only])`

Subscribe to changes matching a Datalog query pattern. Uses PostgreSQL `LISTEN`/`NOTIFY`:
the channel is `mentat_<name>`. After each transaction that can change it (see
below), the payload is the query result as JSON, whether it changed or not.

The payload is the result as the writing transaction saw it. If two transactions
overlap, neither sees the other's changes, so no payload has both, not even the
last one. A listener that needs the current result has to run the query again when
it hears something, as with `token_only` (see below); then it always ends up with
it. (Before 1.23.0 it could miss that too: a session skipped a result equal to the
last one it had sent itself.)

PostgreSQL limits a payload to just under 8000 bytes; a larger result is sent as
a token instead (`{"tx": T, "hash": H, "too_large": true}`, see below), so the
write still succeeds and the listener re-runs the query.

```sql
SELECT subscribe('default', 'new_people',
  '[:find ?e :where [?e :person/name]]');

-- In another session:
LISTEN mentat_new_people;
```

**If the query fails, the write fails.** Each write runs the query, so `subscribe`
runs it once, and refuses one that fails: with an `:in` clause (there is nobody to give
the inputs), or with an attribute the store doesn't have (since 1.23.0). A query can
still break later. A transaction that breaks it, by renaming its attribute or by data
it can't take, fails itself and changes nothing. If its result outgrows
`mentat.max_result_rows` or a time or disk limit, every transaction that runs it fails
until you raise the limit or remove the subscription. The error names the subscription
and the `unsubscribe` call that removes it.

**Which transactions notify.** One that changed an attribute the query reads, whether
the result changed or not, and one that changed the schema or a `:db/ident`. So do
`mentat_excise`, `mentat.rebuild_current_projection`, and a real run of
`mentat.repair_tx_order`. Other repairs, and statements of your own on the store's
tables, don't: run `DELETE FROM mentat.datoms WHERE false` after them (the view in
the store's schema), which notifies every subscription of the store. A trigger of your
own that writes to the store with `t()`, or through its `datoms` view, notifies. One
that writes to its `datoms_<type>_new` or `current_<type>` tables directly doesn't,
unless the transaction that fired it notifies anyway (before 1.23.0 each one did): let
it run that `DELETE` after its write. Since
1.23.0 a transaction that changed only other attributes sends nothing. It isn't
known which attributes a query reads if it has a pull, a variable or an entity id
in the place of an attribute, or a search function other than `fulltext`; then every
transaction notifies, and so does every one at REPEATABLE READ or SERIALIZABLE.

**What it costs writers.** PostgreSQL lets transactions that notify commit one at a
time, each with its own flush of the log to disk. So all transactions that notify,
in the whole database, together commit at the rate of one session: about 1,000 a
second on a disk that flushes in 1 ms, however many clients write. Others are not
held up. Measured with 24 clients and one subscription: 8,690 writes a second to an
attribute the query doesn't read, 990 to one it does.

If that is too slow, name only the attributes you need in the query. Or set
`synchronous_commit = off` for those writers: they reached 16,800 a second then.
The risk is that a crash of the server loses the last transactions, up to about
three times `wal_writer_delay` (0.6 s by default), although the client was told that
they had committed. What is left is consistent: no transaction is lost in part, and
the store isn't damaged.

**Who receives it.** PostgreSQL has no access control on `LISTEN`: every
role that can connect to the database can `LISTEN mentat_<name>` and gets
every payload, whatever its privileges on the store. So the query result
reaches roles that have no `USAGE` on the store's schema. To keep it to
the roles that can read the store, subscribe with `token_only => true`:

```sql
SELECT subscribe('acme', 'payroll', '[:find ?n :where [_ :p/name ?n]]',
  token_only => true);
-- payload: {"tx": 1000000000105, "hash": "9a0364b9e99bb480dd25e1f0284c8555"}
```

The payload is then `{"tx": T, "hash": H}`: `tx` is the id of the
transaction's last `t()` / `edn_t()` on this store, `hash` the md5 of the
result's JSON text: if it is the one you had last, the result hasn't changed.
`tx` is null when the write was a plain statement on
the store's `datoms` view in a transaction that called neither on this
store. The listener re-runs the query itself, with its
own privileges. The channel name, and so the subscription name, is still
visible to every listener.

### `mentat.restore_triggers()`

Make the triggers of all subscriptions and `on_write` views again, and renew
their functions. Returns how many subscriptions and views have theirs, and
says in a WARNING which ones it can't restore. Since 1.23.0. Run it

- after restoring a dump. The default store's triggers are on `mentat.datoms`,
  which belongs to the extension, so `pg_dump` leaves them out. Until then its
  subscriptions send nothing and its `on_write` views keep their old rows;
- once after `ALTER EXTENSION pg_mentat UPDATE`, for the functions of the new
  version.

It runs the query of each, and refreshes the views. One whose query fails it names in
a WARNING, with the call that removes it, and goes on. (Before 1.23.0 `subscribe` took
any query.) That one gets no trigger if it has none, but one that is there stays, and
writes keep failing until you remove the subscription or view. An error that isn't the
query's own (a cancel, a timeout, a missing privilege) ends the call, and nothing has
changed.

```sql
SELECT mentat.restore_triggers();
```

It waits for the open writers of every store that has a subscription or an `on_write`
view, one store after the other by `store_id`, and holds off new ones until its
transaction ends. So call it on its own, not in a longer transaction. Queries go on,
except those of an `on_write` view itself. A transaction that writes to several such
stores in another order can deadlock with it (SQLSTATE 40P01): retry the one that failed.

The caller must own the functions (whoever called `subscribe` and
`materialize`), or be a superuser.

### `unsubscribe(store, name)`

Remove a subscription.

---

## Materialized View Functions

### `materialize(store, name, query [, refresh_policy])`

Create a materialized view from a Datalog query for faster repeated access.
With the policy `'manual'` (the default) it keeps its rows until you call
`refresh`. With `'on_write'` every transaction that writes to the store
refreshes it, by running the whole query again. If that fails, so does the
transaction, with an error that names the view and the `drop_matview` call that
removes it.

The name of an `on_write` view has at most 40 characters, and can't differ from
another one of the store only in case (since 1.23.0): two such views shared one
trigger, so one of them was never refreshed. `restore_triggers()` names the
views from before that do.

```sql
SELECT materialize('default', 'active_users',
  '[:find ?e ?name :where [?e :person/name ?name] [?e :person/active true]]');
```

### `refresh(store, name)`

Refresh a materialized view with current data.

---

## Statistics & Monitoring

### `mentat.stats()` / `mentat_query_stats()`

Query execution statistics: call counts, timing, cache hit rates.

### `mentat.storage()` / `mentat_storage_stats()`

Storage statistics: row counts, table sizes, index sizes.

### `mentat.cache_stats()` / `mentat_stmt_cache_stats()`

Prepared statement cache statistics.

### `mentat.cache_clear()` / `mentat_stmt_cache_clear()`

Clear the statement cache.

### `mentat_health_check()`

Extension health check (returns JSON with status, version, store count).

### `mentat_slow_queries(threshold_ms)`

Return recently logged slow queries exceeding the given threshold.

---

## EDN Helper Functions

These operate on EDN-formatted text values and are installed in the `public` schema for convenience.

| Function | Description |
|----------|-------------|
| `edn_get(edn, key)` | Extract a value from an EDN map |
| `edn_nth(edn, index)` | Extract Nth element from an EDN vector |
| `edn_count(edn)` | Count elements in an EDN collection |
| `edn_keys(edn)` | Keys of an EDN map as a vector |
| `edn_values(edn)` | Values of an EDN map as a vector |
| `edn_contains(edn, key)` | Check if a map contains a key |
| `mentat.edn_typeof(edn)` | Type of an EDN value |
| `edn_pretty(edn, width)` | Pretty-print EDN with indentation |

---

## Bootstrap Functions

### `bootstrap_schema()`

Re-run the bootstrap schema installation. Called automatically during `CREATE EXTENSION` but can be invoked to repair a corrupted schema.
