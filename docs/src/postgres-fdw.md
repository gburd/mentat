# Cross-Database Datalog with postgres_fdw

`postgres_fdw` is a built-in PostgreSQL contrib extension (PG13+). It
lets one PostgreSQL database run queries against tables on a *different*
PostgreSQL server as if they were local. Combined with pg_mentat,
this gives you cross-database Datalog: one query that joins datoms
from your local store with datoms (or relational rows) on a remote
server.

This is a **cookbook page**, not a new where-fn. Everything here is
plain `postgres_fdw` SQL — pg_mentat just happens to slot in cleanly.

`postgres_fdw` ships with PostgreSQL. No build, no preload.

## When to use this

| Use case | Pattern |
|:---|:---|
| Query datoms across two pg_mentat instances | `IMPORT FOREIGN SCHEMA mentat ...` from each remote, then `[?e :attr ?v]` resolves locally; remote attributes become foreign-table queries. |
| Join datoms to legacy relational tables | Foreign-table the legacy tables, then `(get-else $ ?e :user/email "")` style patterns + raw SQL joins. |
| Read-only replica of a hot pg_mentat for reporting | One central reporting DB foreign-tables N tenant DBs; Datalog queries run on the central side. |

It is **not** a sharding solution. Each remote query goes over the
network with TCP overhead per round-trip. For N>3 remotes joined in
one query, expect minutes-not-milliseconds latency. For a real
sharded multi-store, see Citus integration in `INTEGRATIONS.md`
(Tier 3, currently a stub).

## Setup: one local + one remote pg_mentat

On the **remote** server (we'll call it `tenant_a`):

```sql
-- Standard pg_mentat install on the remote.
CREATE EXTENSION pg_mentat;

-- Some data.
SELECT mentat.t('[
  {:db/ident :issue/title :db/valueType :db.type/string :db/cardinality :db.cardinality/one}
  {:db/ident :issue/status :db/valueType :db.type/keyword :db/cardinality :db.cardinality/one}
]');
SELECT mentat.t('[
  {:db/id "i1" :issue/title "memory leak in cache"   :issue/status :status/open}
  {:db/id "i2" :issue/title "fix typo in docs"       :issue/status :status/closed}
]');
```

On the **local** (central) server:

```sql,ignore
CREATE EXTENSION pg_mentat;
CREATE EXTENSION postgres_fdw;

-- A role that can only read the remote store is enough.
CREATE SERVER tenant_a_srv
  FOREIGN DATA WRAPPER postgres_fdw
  OPTIONS (host 'tenant_a.example.com', port '5432', dbname 'mydb');
CREATE USER MAPPING FOR CURRENT_USER
  SERVER tenant_a_srv
  OPTIONS (user 'reporting', password 'secret');

-- The remote store's current values, as foreign tables.  There is one table
-- for each value type; import the ones you need.
CREATE SCHEMA tenant_a;
IMPORT FOREIGN SCHEMA mentat
  LIMIT TO (current_text, current_keyword, idents)
  FROM SERVER tenant_a_srv INTO tenant_a;
```

The `current_<type>` tables hold the values that are true now.  The
`datoms_<type>_new` tables are the log: a value that was replaced or retracted
is still there with `added = true`, so don't read current state from them.

## Cross-store queries

### Read the remote store with SQL

```sql,ignore
CREATE VIEW tenant_a_open_issues AS
SELECT t.e AS entid, t.v AS title
FROM tenant_a.current_text t
JOIN tenant_a.current_keyword s ON s.store_id = t.store_id AND s.e = t.e
WHERE t.store_id = 0                       -- the default store
  AND t.a = (SELECT entid FROM tenant_a.idents WHERE ident = ':issue/title')
  AND s.a = (SELECT entid FROM tenant_a.idents WHERE ident = ':issue/status')
  AND s.v = 'status/open';                 -- keywords are stored without the colon

SELECT * FROM tenant_a_open_issues ORDER BY title;
```

postgres_fdw sends the filters to the remote server; check with `EXPLAIN
VERBOSE`.  To avoid the round trip, keep a copy:

```sql,ignore
CREATE MATERIALIZED VIEW remote_open_issues AS SELECT * FROM tenant_a_open_issues;
CREATE UNIQUE INDEX ON remote_open_issues (entid);
REFRESH MATERIALIZED VIEW CONCURRENTLY remote_open_issues;   -- on a schedule
```

### Combine it with a local Datalog query

The local store needs `:issue/title` and `:issue/status` too.  Side by side:

```sql,ignore
SELECT title FROM remote_open_issues
UNION
SELECT jsonb_array_elements_text(
         mentat.q('[:find [?title ...]
                    :where [?e :issue/title ?title] [?e :issue/status :status/open]]') -> 'result');
```

Or pass the remote values into the query, which joins them to local data:

```sql,ignore
SELECT mentat.q(
  '[:find ?title ?local-status
    :in [?title ...]
    :where [?e :issue/title ?title] [?e :issue/status ?local-status]]',
  jsonb_build_object('inputs', jsonb_build_array(
    (SELECT jsonb_agg(title) FROM remote_open_issues))));
```

### Several remotes

Repeat `CREATE SERVER` and `IMPORT FOREIGN SCHEMA` for each tenant, into a
schema of its own, and combine the views with `UNION ALL`.  Entity ids are only
unique within one store, so keep a tenant column beside them.

## Performance notes

- **Use FDW pushdown.** Always start with `EXPLAIN VERBOSE` and look
  for `Foreign Scan` with `Remote SQL`. Joins, sorts, aggregates, and
  WHERE-clauses pushdown when types match exactly.
- **Pin `use_remote_estimate = true`** on the foreign server for any
  query the planner gets wrong:

  ```sql,ignore
  ALTER SERVER tenant_a_srv OPTIONS (ADD use_remote_estimate 'true');
  ```

- **Network is always the bottleneck.** 1 ms of round-trip × N rows
  pulled is the floor. Pull aggregates, not rows, when you can.
- **Foreign tables are not indexable from the local side.** Do
  index work on the remote.
- **Read-only by default.** pg_mentat's transact path doesn't
  cross FDW boundaries; `mentat.t` only writes locally. If you need
  to write to a remote pg_mentat, send the EDN over via plain SQL
  (`SELECT mentat.t(...) ON tenant_a_srv` is not possible — you
  need a separate connection).

## Errors

| Error | Cause | Fix |
|:---|:---|:---|
| `permission denied for foreign server` | User mapping missing or pg_hba.conf rejects. | Add user mapping; check `pg_hba.conf` on remote. |
| `relation "mentat.foo" does not exist` | Wrong schema name in IMPORT FOREIGN SCHEMA. | Check remote pg_mentat installed; schema is `mentat`. |
| Slow planning, hash joins on huge remote tables | `use_remote_estimate = false` (default). | Set to `true`; ANALYZE foreign tables. |

## See also

- [Joining mentat to legacy SQL tables](./cookbook-postgres-join.md) —
  same FDW techniques applied to non-pg_mentat tables.
- [`INTEGRATIONS.md`][int] — Citus and pglogical entries for true
  sharding and CDC instead of pull-based federation.

[int]: https://codeberg.org/gregburd/pg_mentat/src/branch/main/docs/INTEGRATIONS.md
