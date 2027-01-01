# Time-Series Storage via TimescaleDB

[TimescaleDB][tsdb] (Apache 2.0 OSS edition) converts regular
PostgreSQL tables into "hypertables" — automatically partitioned by a
time column with chunk-level operations for fast inserts, time-range
queries, retention, and compression.

[tsdb]: https://docs.timescale.com/

The instant-typed datoms of the default store (`mentat.datoms_instant_new`)
can be a hypertable over their value. Treat as a SOFT dependency.

`mentat.transactions` can't be one: TimescaleDB requires the time column in
every unique index, and the primary key of this table is `tx` alone. So
`mentat.timescale_attach_transactions()` and
`mentat.timescale_set_transaction_retention()` fail, in every version so far.

## When to use this

| Use case | Pattern |
|:---|:---|
| Aggregate time-bucketed datom counts | Hypertable + continuous aggregates (raw SQL). |
| High-volume `:db.type/instant` attributes | Hypertable on `mentat.datoms_instant_new(v)`. |

If the store is small (< 10M txs) and history is short (< 1 year),
plain PostgreSQL handles it fine and TimescaleDB adds operational
overhead without measurable benefit.

## Helpers

| Function | Effect |
|:---|:---|
| `mentat.has_timescaledb()` | True if `timescaledb` extension is installed. |
| `mentat.timescale_attach_instant_datoms(chunk_interval default '1 month')` | Convert `mentat.datoms_instant_new` into a hypertable on `v`. The table must be empty, so call it right after `CREATE EXTENSION pg_mentat`. Idempotent. |

## Quick start

```bash
# Install TimescaleDB (Debian/Ubuntu example).
sudo apt-get install timescaledb-2-postgresql-16
# Add to postgresql.conf: shared_preload_libraries = 'timescaledb'
# Restart postgres.
```

```sql
CREATE EXTENSION pg_mentat;
CREATE EXTENSION timescaledb;

-- Before the first instant is stored. Default chunk = 1 month.
SELECT mentat.timescale_attach_instant_datoms();
```

## Caveats

1. **Don't drop chunks.** They hold the history of every instant value, by the
   value and not by the transaction. Without them, `asOf` queries and
   `mentat.rebuild_current_projection` give wrong answers.

2. **Chunk size affects insert latency.** Smaller chunks (1 day vs 1
   month) mean more chunks, more catalog overhead per insert.

3. **CLUSTER doesn't apply.** Hypertable chunks are individually
   `CLUSTER`'able but not as a unit.

4. **Compression is opt-in.** TimescaleDB's columnar compression
   (`ALTER TABLE ... SET (timescaledb.compress = true)` plus
   `add_compression_policy`) is not wrapped here.

5. **Distributed hypertables not supported here.** Multi-node
   TimescaleDB is out of scope for this integration.

## What this does NOT (yet) give you

- **Continuous aggregates wrapped in Datalog.** TimescaleDB's
  `CREATE MATERIALIZED VIEW ... WITH (timescaledb.continuous)` is
  the right tool for "datoms-per-day" rollups; use it directly via
  SQL.
- **Compression policies.** Wrap `add_compression_policy` directly.
- **Retention.** To delete data, use `mentat_excise`
  ([SQL functions](sql-functions.md)) or `:db/noHistory`.

## See also

- [TimescaleDB Hypertable docs](https://docs.timescale.com/use-timescale/latest/hypertables/)
- [pg_partman integration](./pg_partman.md) — declarative
  partitioning without TimescaleDB; PostgreSQL-native.
