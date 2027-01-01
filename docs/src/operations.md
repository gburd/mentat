# Operations: Throughput, Bloat, and the Live Projection

This page covers the operational concerns that matter when pg_mentat is
the identity / knowledge-graph backbone of a production service: how to
make `mentat.t()` ingest fast, how to keep the narrow datom tables from
bloating, and how to read the "current value" of an attribute cheaply.

It is written against real production feedback (an 82 GB store used as a
community-stats identity backbone). The version that introduced the
accessors and autovacuum defaults described here is **1.4.0**.

## 1. `mentat.t()` throughput

### What costs time per call

Each `mentat.t()` call does, regardless of batch size:

1. Parse the EDN and resolve idents and tempids.
2. Lock what it writes and look up the current values, to resolve lookup refs
   and upserts, check constraints, and decide assert / replace / skip: a few
   SELECTs per touched type table, whatever the number of datoms.
3. Draw a transaction id and insert the `mentat.transactions` row + the
   `:db/txInstant` datom.
4. Batch-insert the new datom rows (one INSERT per touched type table).

The per-call floor (~1–2 ms in the project's benchmark; higher under
production latency and replication) is **tx allocation + the txInstant
datom + savepoint setup**. It is *fixed per call*, so the way to amortize
it is fewer, larger transactions — not smaller batches.

### Make backfills fast: one tx, many facts

Batch as many assertions as possible into a **single** `mentat.t()`
call. The per-call overhead is paid once; the per-datom cost scales
linearly and is cheap. A 250k-fact backfill batched at, say, 5,000
facts/tx is 50 calls — not 1,250.

```sql,ignore
-- Good: 5000 facts, ONE tx, ONE tx-allocation overhead.
SELECT mentat.t($edn$[
  {:db/id "c1" :contribution/key "..." :contribution/kind :commit ...}
  {:db/id "c2" ...}
  ... 4998 more ...
]$edn$);
```

The larger the batch, the closer you get to the per-datom floor. There
is no fixed upper bound other than statement memory; batches of several
thousand facts are routinely fine.

A transaction locks each cardinality-one value and `:db/unique` value it
writes, so concurrent writers can't break those rules (see
[`edn_t`](sql-functions.md#transaction-functions)). Past
`max_locks_per_transaction` such values (64 by default) it locks those
attributes whole instead, so a big backfill makes other writers of them
wait until it commits.

### Idempotent re-assertion is already a no-op for the data

If your sync re-asserts a cardinality-one fact whose value already
matches the current value, pg_mentat takes the **Skip** path: no new
datom is written, no retraction is written, the datom table is not
churned. You still pay the per-call tx overhead, so the same advice
applies — batch the no-op re-assertions into few large transactions and
the cost disappears into the per-call floor.

> **Tip.** If your nightly mirror is mostly no-ops (idempotent by a
> `:contribution/key`-style natural key), the cheapest thing you can do
> is widen the batch. The Skip path means the table doesn't grow; the
> only cost left is the per-`t()` tx allocation, which batching
> amortizes.

## 2. Autovacuum and bloat

### The default-scale-factor trap

PostgreSQL's default `autovacuum_vacuum_scale_factor = 0.2` means a
table is vacuumed only after 20% of its rows are dead. On a 50M-row
narrow table that is **10M dead tuples** of slack — autovacuum
effectively never fires, and the table (especially its PK and EAVT
index) bloats without bound. The instant-typed table is the worst case
because monotonic attributes (`:first-seen`, `:last-seen`,
`:observed-at`) are re-asserted on every sync, each generating a
retraction + assertion.

### What 1.4.0 ships

`CREATE EXTENSION pg_mentat` (and the 1.3.0→1.4.0 upgrade) now sets, on
**all nine** `datoms_*_new` tables and on `mentat.transactions`:

```
autovacuum_vacuum_scale_factor  = 0
autovacuum_vacuum_threshold     = 50000
autovacuum_analyze_scale_factor = 0
autovacuum_analyze_threshold    = 50000
```

Since 1.23.0 the analyze settings of the `datoms_*_new` and `current_*` tables are 0.001 and
250, so that small tables get statistics too.

Scale-factor 0 + a fixed 50k-dead-tuple threshold means autovacuum
fires on a **constant** amount of dead tuples regardless of table size.
High-churn deployments can lower the threshold further per table:

```sql
ALTER TABLE mentat.datoms_instant_new
  SET (autovacuum_vacuum_threshold = 10000);
```

### Reclaiming existing bloat

Storage params change *future* triggering; they do not shrink a table
that is already bloated. To reclaim:

```bash
# Online, no exclusive lock, needs pg_repack installed:
pg_repack -t mentat.datoms_instant_new -d yourdb
```

```sql
-- Or, during a maintenance window (takes an ACCESS EXCLUSIVE lock):
VACUUM FULL mentat.datoms_instant_new;
```

Schedule a periodic VACUUM via [pg_cron](./pg_cron.md):

```sql,ignore
SELECT mentat.cron_schedule_vacuum_datoms('0 4 * * *');
```

### Monitoring before it bites

`mentat.attribute_health()` reports live datom counts (the values
entities have now, from the current-state projection) and the
dead-tuple % of each backing log table:

```sql
SELECT * FROM mentat.attribute_health() ORDER BY dead_pct DESC;
```

```
   attr_ident    | value_type |    backing_table      | live_datoms | dead_pct
-----------------+------------+-----------------------+-------------+----------
 :person/seen    | instant    | mentat.datoms_instant_new | 124032  |     31.4
 :person/email   | string     | mentat.datoms_text_new    | 41200   |      2.1
 ...
```

Alert on `dead_pct > 25` to catch bloat before it costs you query
latency or disk.

> **Note on `:last-seen`-style attributes.** Keeping full history of a
> value that changes every sync is inherently bloat-generating: each
> change is a retraction + an assertion. If you do not need the history
> of a monotonic timestamp, mark the attribute **`:db/noHistory true`**
> (see below) — noHistory attributes keep only the current value, so
> they generate no history trail and cannot bloat.

### `:db/noHistory` — non-historical attributes

As of 1.5.0 the datom log is **append-only**: a retraction is a new
immutable datom, never an in-place flip of the prior assertion. That
makes history exact, but it also means an attribute whose value changes
every sync (the `:observed-at` / `:last-seen` class) accumulates one
assert + one retract datom per change — unbounded growth.

Mark such an attribute `:db/noHistory true` to opt out of history:

```clojure
{:db/ident :host/last-seen
 :db/valueType :db.type/instant
 :db/cardinality :db.cardinality/one
 :db/noHistory true}
```

For a `:db/noHistory` attribute, each assertion **physically replaces**
the prior value in the log (and the projection) instead of appending a
retraction + assertion. The log holds exactly the current value:

```sql
-- After 10 updates of the noHistory :host/last-seen of entity 12345:
SELECT count(*) FROM mentat.datoms_instant_new
  WHERE e = 12345 AND a = mentat.attr_id(':host/last-seen');
-- => 1   (a normal attribute would have ~20 rows: 10 asserts + 10 retracts)
```

Semantics:

- **Current-time queries are unchanged** — `[?h :host/last-seen ?t]`
  returns the current value exactly as for a normal attribute.
- **`:as-of` / history queries see only the current value**, because no
  prior versions are retained. This is the deliberate trade: you give
  up time-travel on that attribute in exchange for zero bloat.
- **Per-attribute, not global** — a noHistory attribute and a
  full-history attribute on the same entity each behave correctly.
- This is Datomic-compatible: Datomic's `:db/noHistory` has the same
  "keep only the current value" meaning.

Use it for high-churn, history-irrelevant values (heartbeats,
last-seen timestamps, observed counters). Do **not** use it for
attributes whose history you audit or time-travel.

## 3. The live projection: `mentat.current()` and `mentat.attr_id()`

### The problem with DISTINCT ON / LATERAL views

A view that resolves "the latest value of attribute A for entity E"
typically looks like:

```sql
SELECT DISTINCT ON (e) e, v
FROM mentat.datoms_text_new
WHERE a = mentat.attr_id(':person/name') AND added
ORDER BY e, tx DESC
```

…with a `LEFT JOIN LATERAL (... ORDER BY tx DESC LIMIT 1)` per extra
attribute. That recomputes the latest-per-`(e, a)` on every read and
fans out one lateral per attribute — the dominant cost when refreshing a
materialized view that joins many attributes.

### `mentat.current(e, a)`

`mentat.current()` returns the current value of one attribute for one
entity as text, with a single primary-key lookup on the attribute's
`mentat.current_<type>` projection table, so a replaced or retracted
value is never returned. For a cardinality-many attribute it returns the
value asserted last. It dispatches on the attribute's declared value type
so only one table is touched.

```sql
-- By attribute keyword (resolves the entid for you):
SELECT mentat.current(12345, ':person/canonical-email');

-- Or by attribute entid, if you already have it:
SELECT mentat.current(12345, mentat.attr_id(':person/canonical-email'));
```

Use it in a view to replace the DISTINCT ON / LATERAL machinery:

```sql
CREATE VIEW persons AS
SELECT
    e AS person_id,
    mentat.current(e, ':person/canonical-email') AS email,
    mentat.current(e, ':person/name')            AS name,
    mentat.current(e, ':person/employer')        AS employer
FROM (
    -- the set of person entities (one row per entity)
    SELECT DISTINCT e FROM mentat.current_text
    WHERE store_id = 0 AND a = mentat.attr_id(':person/canonical-email')
) p;
```

Each `mentat.current()` call is an index lookup; the planner folds the
STABLE function once per row. This is dramatically cheaper than a
per-attribute LATERAL on a large fan-out.

### `mentat.attr_id()`

`mentat.attr_id(':ns/name')` resolves an attribute keyword to its entid
for use in SQL and view definitions, so generated viewdefs read
`a = mentat.attr_id(':person/name')` instead of an opaque
`a = 1308861`. It is STABLE, so the planner evaluates it once.

## 4. Health dashboard

| Function | Returns |
|:---|:---|
| `mentat.attr_id(':ns/n')` | The attribute's entid (BIGINT), or NULL. |
| `mentat.current(e, a)` | Current value of attribute for entity, as TEXT. |
| `mentat.attribute_health()` | Per-attribute live datom count + backing-table dead %. |
| `mentat.storage()` | Per-table size + row estimates (pre-existing). |
| `mentat.stats()` | Query-execution statistics (pre-existing). |

A minimal alerting query:

```sql
SELECT attr_ident, live_datoms, dead_pct
FROM mentat.attribute_health()
WHERE dead_pct > 25
ORDER BY dead_pct DESC;
```

## What is NOT solved by auto-indexing

A common first instinct for "pg_mentat is slow" is *missing indexes*.
The shipped set is EAVT / AEVT / VAET / tx covering indexes on the
history tables, AEV + AVET (1.10.0) on the current-state projection, and
an FTS GIN index -- so equality lookups, ref traversal and current-state
value ranges are already index probes. The costs that actually hurt in
production are:

- **per-`t()` transaction overhead** -- solved by batching, not indexing;
- **history-resolution on reads** -- solved by the current-state
  projection (current-time queries read it directly);
- **dead-tuple bloat** -- solved by autovacuum tuning + scheduled
  vacuum, not by indexing.

The one gap the automatic index manager (section 7) fills is value
ranges on one attribute in *temporal* queries. Beyond that, extra indexes
will not move these numbers and will slow `t()` further (every index is
maintained on write).

## 5. Reading from a hot standby (read replica)

The Datalog read path (`mentat.q`, `mentat.pull`, `mentat.entity`,
`:as-of` / `:since` time-travel, `mentat.lookup_by_ident`, and the
`mentat.has_<ext>()` extension detectors) runs on a PostgreSQL hot standby
(streaming-replication read replica). As of 1.5.3–1.5.4 these paths use
read-only SPI and set their resource-limit GUCs via `set_config_option`
rather than a SQL `SET`, so they never try to assign a transaction id
during recovery.

What this means operationally:

- Serve read APIs from the replica. A query such as
  `SELECT mentat.q('[:find ?e :where [?e :db/ident :db/ident]]')` runs on
  the standby with no error.
- Writes (`mentat.t`, excision, entid allocation, schema changes) are
  primary-only by nature — they take a mutable transaction and cannot run
  on a standby. That is expected; route writes to the primary.

No configuration is required; it works whenever the extension is installed
on both hosts (as it must be for replication).

## 6. Entity-id partitions and collision repair

pg_mentat allocates entity ids from three disjoint, bounded per-partition
sequences:

| partition | band | source sequence |
|---|---|---|
| `db.part/db`   | `[0, 1e6)`       | `partition_db_seq`   (schema / bootstrap) |
| `db.part/user` | `[1000001, 1e12)`| `partition_user_seq` (data entities)      |
| `db.part/tx`   | `[1e12, 2e12)`   | `partition_tx_seq`   (transactions)       |

Since 1.5.6 each sequence carries a `MAXVALUE` at its band ceiling, so an
exhausted partition **fails loud** (`nextval: reached maximum value of
sequence`) instead of silently issuing ids that collide with the next
partition's space. `db.part/tx` consumes one id per `mentat.t`; its band
(`~1e12` ids) is effectively unbounded at any realistic write rate.

### Pre-1.5.6 stores: overflow and collisions

Stores created before the bands were bounded ran their sequences
**unbounded to bigint-max**. A long-lived, write-heavy store can therefore
have overflowed the old `[1e4,1e6)` user band and `[1e6,2e6)` tx band into
one another, producing entids used as BOTH a transaction and a user/schema
entity — one integer, two logical entities, so `mentat.entity(E)` returns
the union of both.

Check for this after upgrading:

```sql
SELECT mentat.entid_collision_count();          -- 0 == healthy
SELECT * FROM mentat.entid_collision_report();   -- one row per colliding entid
```

`entid_collision_report()` lists each colliding entid, how many non-tx
datoms it carries, whether it is used as an attribute, and its incoming ref
count. A transaction id counts only if `partition_user_seq` or
`partition_db_seq` could have issued it (it is at most one of their
`last_value`s): a transaction's own annotations (`"datomic.tx"`, 1.19.0) are
datoms on its id and are not collisions. On a store whose user sequence
overflowed past a transaction id, the data can't tell an annotation from a
collision, and both are reported; check the rows before repairing.

### Repairing collisions

`mentat.repair_entid_collisions(dry_run BOOLEAN DEFAULT true, store BIGINT
DEFAULT 0)` renumbers the colliding **non-transaction** entities into fresh
user-band ids — rewriting `e`, `a`, and incoming ref `v` across the nine
log tables and nine current-projection tables, plus the schema/idents
catalogs. The **transaction keeps its id**: a tx id is woven through every
datom's `tx` column and anchors `basis-t` / `:as-of` monotonicity, so it
must not move.

The repair is destructive. It defaults to a dry run. The safe procedure:

```sql
-- 1. See how many would be remapped, changing nothing:
SELECT mentat.repair_entid_collisions(true);

-- 2. Back up the database.

-- 3. In your own transaction, perform the repair:
BEGIN;
SELECT mentat.repair_entid_collisions(false);
SELECT mentat.entid_collision_count();   -- confirm 0 before COMMIT
COMMIT;
```

On a store with many collisions the repair rewrites every datom of each
colliding entity, so run it in a maintenance window and expect it to scale
with the number of affected datoms, not with total store size.

### Idents moved by 1.18.0 and earlier (#415)

Before 1.19.0, re-asserting an existing ident in a map without `:db/id`
(`[{:db/ident :color/red :db/doc "red"}]`, or an idempotent schema install
that lists enum idents) pointed the store's `idents` row at a new, empty
entity. Values written afterwards went to that entity, values written
before stayed on the ident's own entity, so an enum's data split in two
(`[?c :db/ident :color/red] [?e :c/color ?c]` found only the older ones),
and a redefined transaction function stopped being one. 1.19.0 no longer
does this, but it does not change existing data on upgrade. The 1.19.0
upgrade WARNs if the default store has such idents; check every store:

```sql
SELECT * FROM mentat.moved_idents('default');   -- no rows == healthy
```

Each row is one ident: `owner` is the entity with its `:db/ident` datom
(for a bootstrap ident such as `:db/doc`, its fixed entid: re-asserting
`{:db/ident :db/doc :db/doc "..."}` moved it too), `moved_to` the entity
the `idents` row names, `n_datoms` / `n_refs` what
was written to `moved_to` since, and `blocker` why the repair can't merge
the two (NULL if it can).

`mentat.repair_moved_idents(store TEXT DEFAULT 'default', dry_run BOOLEAN
DEFAULT true)` points each ident with no blocker back at its owner, and
moves what was written to `moved_to` onto the owner in the log: datoms
whose entity is `moved_to`, and ref values that point at it. Transaction
ids stay as they are. A datom written through both entities becomes one
datom with one history, and the latest row wins as for any datom: a ref
asserted to the owner and later retracted through `moved_to` is
retracted. Rows that only repeat the state the datom already had are
dropped, which changes no as-of answer: re-loading
`{:c/name "car" :c/color :color/red}` after the move retracted the ref to
the owner and asserted one to `moved_to` in one transaction, and after
the repair car's color is the owner, asserted when it was first written.
The repair then recomputes the current state of the merged datoms from
the log, so current queries and as-of the latest transaction agree, and
checks it. An ident whose repair fails that check, or fails at all, is
rolled back on its own and reported as `failed: <error>`.

It skips (and reports) an ident when both entities have a different
value of one cardinality-one attribute, when `moved_to` was used as an
attribute, or when a `:db.unique` ref attribute has the owner as its
value on one entity and `moved_to` on another (both would hold one
unique value); those need a decision about which value to keep. Fix them
by hand (retract one value), then run the repair again. Values through
each entity that overlapped only in the past are not a blocker (history
can't be changed by hand); as of that time the merged entity shows both.

Each row's `notes` (NULL if none, one line each) says what the merge
changes besides moving `moved_to`'s datoms onto the owner, in a dry run
as in a real run:

- `past overlap: from tx T1 until tx T2, :color/red has two values of
  :c/label: "a" and "b"`: a cardinality-one attribute had one value
  through each entity at once. Queries as of those transactions show
  both (a pull shows one of them).
- `past overlap: from tx T1 until tx T2, entities E1 and E2 both hold
  :c/uv :color/red`: the same for a `:db.unique` ref attribute.
- `[E :c/tags :color/red] is live now and retracted after the repair (a
  later retraction wins)`: the value was asserted to the owner, then
  asserted and retracted through `moved_to`; the latest row wins.

A real run must run under READ COMMITTED (it refuses REPEATABLE READ
and SERIALIZABLE: its snapshot would predate the writers it waits for,
and a ref one of them wrote to `moved_to` would stay there with nothing
listing it). It blocks every transaction on the store (`t()` / `edn_t`,
`mentat_excise`, `rename_store`) from when it starts until the
transaction it runs in ends, and first waits for the ones in flight,
including prepared transactions (check `pg_prepared_xacts` first). A
writer that arrives meanwhile waits before it resolves any ident, then
reloads the idents and writes to the owner, not to `moved_to`, under
READ COMMITTED, the default. A REPEATABLE READ or SERIALIZABLE writer
keeps the idents of its first snapshot, even when `t()` is its only
statement (`default_transaction_isolation`), and its ref to `moved_to`
is then invisible to `moved_idents`, so stop those writers first. Reads
of the store, and other stores, don't wait. Until COMMIT a real run
holds:

- the store's write key, an advisory lock (`pg_locks`: `locktype =
  'advisory'`, `classid = 1299084336` (0x4D6E7430, "Mnt0"), `objsubid =
  2`), exclusive. Every `t()` call on the store takes it shared first,
  so writers of the store wait;
- the store's row in `mentat.cache_generation` (it bumps the
  generation, so every backend reloads its idents), which a
  schema-changing transaction of the store also locks;
- row locks on every log and current row it rewrote or deleted, and
  ROW EXCLUSIVE on the store's tables, which blocks no reader and no
  writer of other rows.

The repair and the dry run scan the store's ref log a few times per
ident. On 200,000 ref datoms with 3 moved idents (91,666 refs to their
`moved_to`): `moved_idents` 0.19 s, dry run 1.3 s, real run 17 s, a
second run 2 ms. Writers of the store wait for all of it, so on a large
store run it in a maintenance window.

```sql
SELECT * FROM mentat.repair_moved_idents('default');           -- dry run
-- back up, then (writers to the store wait until COMMIT):
BEGIN;
SELECT * FROM mentat.repair_moved_idents('default', false);
SELECT * FROM mentat.moved_idents('default');   -- only skipped ones left
COMMIT;
```

An ident re-asserted more than once moved each time; only the last move
is visible, so refs written to an earlier `moved_to` are not found or
repaired.

### The 1.5.6 upgrade caveat (fixed in 1.5.7)

The 1.5.5→1.5.6 migration bounded the sequences with a fixed `MAXVALUE`,
which **aborts** if a sequence has already run past that ceiling
(`RESTART value cannot be greater than MAXVALUE`). Upgrade **directly to
1.5.7 or later**: it ships a direct `1.5.5→1.5.7` path that bounds each
sequence to `GREATEST(intended_ceiling, current_head)` — never below the
live head — so an overflowed store keeps working. Do not stop at 1.5.6 on
a store whose sequences may have overflowed.

### Transaction ids out of order (before 1.23.0)

Up to 1.22.0, sessions drew transaction ids in blocks of 100, before they took
their locks. When two sessions took turns changing one fact, the later change
could get the smaller id. The current state is right in such a store, but its
history isn't: `asOf` can return several values of a cardinality-one attribute,
or a value that had been replaced, and `since` and history list the changes in
the wrong order. Any store that several sessions wrote to can have this. 1.23.0
stops it for new writes; it leaves what is already in the log alone.

`mentat.verify_current_projection(store_id)` counts the facts whose newest log
row disagrees with the current state, for any store (`mentat.stores` has the
ids; 0 is the default store). To list and repair them:

```sql
SELECT * FROM mentat.repair_tx_order('default');          -- a dry run: lists
-- back up, then (writers of the store wait until COMMIT):
BEGIN;
SELECT mentat.rebuild_current_projection(0);              -- first, see below
SELECT * FROM mentat.repair_tx_order('default', false);
SELECT mentat.verify_current_projection(0);               -- 0, or see below
COMMIT;
```

For each entity and attribute (or value, for cardinality-many) whose history
can't have happened in the order of its ids, the repair looks for an order that
can: each change starts from the state the one before it left, and the last
leaves the current value. It then gives the changes the same ids in that order.
No id is added or removed, and no other fact changes. Know what that means:

- the order is a possible one, not always the one that happened. If a value
  came back (1, 2, 1, 3), several orders can fit, and it takes one of them;
- a change can move to another of the transactions that changed the same fact.
  A `tx` your application stored next to a fact, or the annotations of a
  transaction, can then belong to a different change of that fact.

Two sessions could also log one change of a cardinality-many value twice. Then
the repair deletes the spare rows, which recorded no change.

A fact it reports as `skipped` has rows missing from its log, so no order fits:
its current value and its history stay as they are. It doesn't list a current value that
the log has never asserted: the rebuild removes that, unless its entity was
[once excised](#entities-excised-before-1190).

The values of an attribute that was ever `:db.cardinality/many` are repaired one by
one, also if it is `:db.cardinality/one` now: it could rightly hold several of them.

#### Ambiguous facts

If a fact's log makes sense in the order of its ids, but ends at another state than
the current one, the ids can't tell which side is right. The repair changes nothing
then. A dry run and a real run both list the fact with the two readings, and
`rebuild_current_projection` names it in its `WARNING`:

```text
 entity  | attribute | value | action
---------+-----------+-------+--------------------------------------------------------------
 1000004 | :p/tag    | "x"   | ambiguous: by the log it is live, by the current state it is not live
```

Once you know which side to believe, for the whole store, say so:

```sql
SELECT * FROM mentat.repair_tx_order('default', true, trust => 'current');  -- a dry run
```

- `trust => 'current'`: the current state is right. This is likely for a store that
  several sessions wrote to before 1.23.0, where nobody changed the `current_<type>`
  tables by hand. For a value of a cardinality-many attribute, the repair **deletes** the
  log rows that contradict it. For a cardinality-one attribute it changes nothing, and
  reports the fact as `skipped`: settle that one alone, as below.
- `trust => 'log'`: the log is right. This is likely if rows of the `current_<type>`
  tables were lost, for example by a partial restore. The repair changes the current
  state, and deletes only log rows that recorded no change.

To settle one fact only, write it in two transactions: first the opposite of what
you want (retract the value that should be live, or assert the one that should not),
then what you want. A write that changes nothing by the current state isn't logged,
so the second one alone can leave the log as it was.

#### Excised entities that the log still has

Up to 1.22.0, `mentat_excise` could miss what another session was writing on the entity
at that moment. Its rows are still in the log then, where `asOf` and history queries find
them, also if the current state shows nothing of them. Since 1.23.0 an excision waits for
such writers.

A rebuild and a repair of the store (`mentat.rebuild_current_projection`,
`mentat.repair_tx_order`, a dry run too) name such entities in a `WARNING`, if the log and
the current state contradict each other on them. They never delete the rows: only you can
know whose they are. `mentat.excision_log` has the entity ids and the name that the store
had, and not which store it was. After a rename, or a `drop_store`, another store can have
that name, and in it the same ids are other entities.

- In the default store, whose name never changes, a rebuild and a repair keep these facts
  out of the current state.
- In a named store they treat these facts like all others, so **they can make excised data
  current again**. For these, the `WARNING` goes by what `mentat_excise` removed from any
  named store since this store was created, and says which names those stores had.

**If you ever excised data that has to be gone**, for example personal data, those
messages are not enough. The most common race left the value current, so the log and the
current state agree, and nothing names it. List every excised entity that has data in the
store now:

```sql
-- So that no function or operator that another role made can take part.
SET search_path = pg_catalog, pg_temp;

SELECT x.e AS entity, array_agg(DISTINCT l.store_name) AS excised_from, max(l.excised_at)
  FROM mentat.excision_log l CROSS JOIN LATERAL unnest(l.entity_ids) AS x (e)
 WHERE l.store_name = 'default'
   AND (EXISTS (SELECT 1 FROM mentat.datoms d WHERE d.e = x.e)
        OR EXISTS (SELECT 1 FROM mentat.current_datoms c WHERE c.e = x.e))
 GROUP BY x.e ORDER BY x.e;
RESET search_path;
```

For a named store, read `mentat_acme.datoms` and `mentat_acme.current_datoms` instead, and
let `l.store_name` be any name that the store has had. **Look at each entity before you
excise it again**, for example with `SELECT * FROM mentat.datoms WHERE e = 1000004`. It can
have data that somebody wrote on it after the excision, on purpose, and in a named store it
can be another entity than the one that was excised. If the data is left from before the
excision:

<!-- doc-sql
UPDATE mentat.partitions SET allow_excision = true;
-->

```sql
SELECT mentat_excise(ARRAY[1000004], 'default');
```

This deletes all that the store has on the entity. To make a fact of the default store
current that a rebuild keeps out, assert it again.

#### Excised texts

After such a race a text of the excised entity can also stay in the store's `fulltext`
table. No query, `pull`, or `(fulltext ...)` reads that table, but a role that has `SELECT`
on it can. `mentat_excise` can't find the text if the log has no row of it, so delete the
texts that no fact of the store has:

```sql
DELETE FROM mentat.fulltext f
 WHERE NOT EXISTS (SELECT 1 FROM mentat.datoms_text_new d WHERE d.v = f.text_value)
   AND NOT EXISTS (SELECT 1 FROM mentat.current_text c WHERE c.v = f.text_value);
```

This also deletes the replaced values of `:db/noHistory` attributes, whose texts stay there.
For a named store, write `mentat_acme` for `mentat`.

#### What a rebuild does

`mentat.rebuild_current_projection(store_id)` repairs the current-state tables from the
log, and is safe on such a store. It changes only what the log proves: a fact that was
asserted and never retracted is live (in the default store, unless its entity was
[excised](#excised-entities-that-the-log-still-has)), and one that was never asserted is
not, and is deleted. It keeps such a value only if `mentat_excise` once removed an entity
with that id: up to 1.18.0, a value that was [asserted again after an
excision](#entities-excised-before-1190) wasn't logged. A `WARNING` names the entities in both
cases. If rows of the log are gone (deleted history, a restore without the log tables), the
deleted values can have been right, so run the rebuild after `BEGIN`, and read the `WARNING`
before you `COMMIT` or `ROLLBACK`. Where a fact was asserted and
retracted, and its newest log row disagrees with the current state, it keeps the current
state and names the fact in a `WARNING`, with what each side says. `repair_tx_order`
settles most of those, and lists the rest (see above). Up to 1.22.0 the newest row won,
so rows lost from the current-state tables came back, but so did replaced values. To get
lost rows back now, run `repair_tx_order` with `trust => 'log'` after it.

Plan for the time, since every writer of the store waits during both. Measured on a
c7i.8xlarge: a rebuild of 2 million log rows took 9 s. A real run of the repair with
200,000 facts to repair took 40 s and 1.1 GB of memory in its session (a dry run 10 s
and 0.13 GB). A dry run and `verify_current_projection` (3 s) hold off no one.

Up to 1.22.0 `rebuild_current_projection` went by the newest row, so on a store
that several sessions wrote to it could make replaced values current: don't run
that version there. If somebody did, a cardinality-one attribute can have several
current values, and `repair_tx_order` finds the right one from the log. For a
cardinality-many attribute nothing can tell.

## 7. Automatic index management

`mentat_tune_indexes(dry_run BOOLEAN DEFAULT true)` adds indexes where
query evidence says they help and drops the ones it added once they stop
being used. It is small on purpose: one kind of index, two rules, one
registry.

```sql
SELECT * FROM mentat_tune_indexes();        -- what would change (default: dry run)
SELECT * FROM mentat_tune_indexes(false);   -- do it
SELECT * FROM mentat.managed_indexes;       -- what it owns, and why
```

Each row returned is `(action, index_name, table_name, reason)` with
`action` one of `create`, `drop`, `forget` (a managed index someone
dropped by hand), or `skip` (the skip rule below; an amortized run that
hits a lock timeout is `LOG`ged as skipped). Every create / drop is also
`LOG`ged with its reason. `dry_run` changes no index and no registry row.

**Evidence.** Every compiled query with a range predicate (`<`, `<=`,
`>`, `>=`) on the value of a constant-attribute pattern that reads a
history table (as-of / since / history queries) counts one hit for
(store, attribute, table). Hits are per backend and flushed to
`mentat.index_evidence` every `mentat.auto_index_every_n_tx` `edn_t`
calls and by `mentat_tune_indexes()` itself.

**Create rule.** An attribute with at least `mentat.auto_index_min_queries`
hits and at least `mentat.auto_index_min_rows` rows in its history table
gets

```sql,ignore
CREATE INDEX mentat_auto_datoms_<type>_new_a<entid>
  ON mentat.datoms_<type>_new (store_id, v, e, tx) WHERE a = <entid> AND added;
```

Why only this: current-time queries read the projection, whose AVET
index `(store_id, a, v, e)` already turns a range on one attribute into
an index range scan (a 1% range of a 1.3M-value attribute at 10M
datoms: 1.5 ms; a per-attribute partial index measured 1.1 ms -- not worth
an index per attribute). The history
tables' VAET index leads with `v`, not `a`, so for a wide range the
planner scans all of that attribute's values through AEVT with a
`Filter`. The index scan itself gets ~5x cheaper (4.9 ms vs 23.6 ms for
a 25% range of 200k values), but an as-of query also resolves
supersession with an anti-join, so end to end the gain is modest: that
query went 162 -> 141 ms through `edn_q` (-13%), and a narrow (0.5%)
range 2.8 -> 2.6 ms. Expect a real but small win on large, hot
temporal range queries -- not an order of magnitude.

**Skip rule.** An attribute that is at least half of its history table
(from `pg_stats` on `a`) is reported as `skip`: the VAET index is then
already effectively per-attribute (measured: `:issue/priority` at 100% of
`datoms_long_new`, 10M datoms: 655 -> 606 ms for a 62 MB index).
The predicate carries only literals (`store_id` is a bound parameter in
the generated SQL, so it is a key column), and the generated SQL pushes
the attribute down as a literal `a = <entid>`, so the planner can match
it. Caveat: `edn_q` caches prepared statements, and after five runs
PostgreSQL may switch to a generic plan, which assumes `v >= $n` matches
a third of the rows and can prefer AEVT's `e` order for the as-of
anti-join. If the index is then never scanned, the vestigial rule
removes it.

**Vestigial rule.** A managed index whose `idx_scan` has not grown since
it was last seen in use, for at least `mentat.auto_index_idle_window`
(default 7 days), while its table took writes, is dropped. Hysteresis:
nothing is dropped within one window of its creation, and any scan
restarts the clock. A read-only table never loses its indexes (an idle
index there costs nothing).

**Only its own.** The drop rule reads only `mentat.managed_indexes`,
whose `CHECK` pins names to `mentat_auto_*`: primary keys, the shipped
indexes, M1's AVET indexes and user indexes are never candidates.

**Modes** (`mentat.auto_index`, see [configuration](configuration.md)):
`schema` (default) collects evidence and acts only when you call
`mentat_tune_indexes`; `adaptive` also runs it every
`mentat.auto_index_every_n_tx` transactions of a backend, with
`mentat.auto_index_lock_timeout` (default 100 ms) on the `CREATE INDEX`
lock: if it would wait longer the run is skipped and `LOG`ged
(`mentat auto_index: tuning skipped (55P03 ...)`) and retried at the next tick (the evidence is kept), and
the triggering `edn_t` succeeds regardless. Note that the adaptive build
is a plain `CREATE INDEX` inside the caller's transaction: it blocks
writes to that table for the build (seconds per million rows). On a
large store, prefer `schema` mode and run `mentat_tune_indexes(false)` in
a maintenance window, or create the reported index yourself `CONCURRENTLY`
under the reported name and insert its registry row.

## 8. Scaling notes: large results and big stores

Measured on a 32-vCPU box, PostgreSQL 16.15, current-time queries
(`benchmarks/scale`, 1M and 10M datoms; see
`benchmarks/results/pg-autoindex-*` for the full tables).

- **Point lookups and ref traversal are flat in store size.** A
  value-bound pattern (`[?e :user/email ?x]`) is an AVET index probe on
  the current-state projection: ~0.19 ms at 1M and at 10M datoms.
- **Aggregates scale with the attribute, not the store.** `(count ?x)`
  whose tuple is a key of the join (a single cardinality-one pattern, or a
  chain of them) runs as `COUNT(*)` with parallel workers (10M datoms, 1.3M
  values: ~55 ms). When the tuple is not a key (a cardinality-many join, a
  non-unique value) it is de-duplicated first with `SELECT DISTINCT` +
  HashAggregate -- correct, but proportional to the join's size.
- **Results are bounded by `mentat.max_result_rows` (100k).** `edn_q`
  builds its answer as one JSONB value in memory (PostgreSQL caps a
  value at 1 GB). For large results use `edn_q_rows`, which returns one
  row per result and can be consumed by `COPY (SELECT ...) TO STDOUT` or
  a client-side cursor, together with `SET LOCAL mentat.max_result_rows =
  0` -- or paginate with `{"limit": N, "offset": M}` inputs (offsets are
  O(offset); prefer a range predicate on a key for deep pages).
- **Spills.** Large DISTINCT / sort steps spill to disk under
  `work_mem`; `mentat.temp_file_limit` (1 GB) bounds that per query and
  the error names it. Raising `work_mem` for the session (or
  `mentat.default_work_mem` with optimizer hints on) keeps them in memory.
- **Temporal range queries** (as-of / since / history with `<`/`>` on a
  value) are the one access path the shipped indexes do not cover
  per attribute; the automatic index manager (section 7) adds those
  indexes from observed use.


## 9. Upgrading to 1.19.0

The 1.19 library changes how transactions and queries behave as soon as
the server loads it, at the restart after you install it: before
`ALTER EXTENSION pg_mentat UPDATE` runs, and whether or not it does. The
CHANGELOG lists those changes; among them, the tempids map's `"datomic.tx"`
is now the transaction id ([The transaction tempid](datomic-compat.md#the-transaction-tempid-datomictx)).
The 1.19 library runs a 1.18.0 catalog, so a deploy can restart first and
run the update later.

This section describes the scripts of the packages up to 1.22.0. With the 1.23.0
package, an update from 1.18.0 or earlier takes another script, 1.18.0 to 1.22.0, that
does the same with two differences: it gets its locks beside steady writers
([section 10](#10-upgrading-to-1230)), and of excised entities it
[deletes only what it can prove](#entities-excised-before-1190). It is the one you get from
`ALTER EXTENSION pg_mentat UPDATE` with no version. `TO '1.19.1'` still runs the old script.

With a package up to 1.22.0, update from 1.18.0 to 1.19.1 or later, not to 1.19.0:
`ALTER EXTENSION pg_mentat UPDATE` with no version (or `TO '1.19.1'`). The
1.18.0 to 1.19.0 script takes its locks one at a time, as each step needs
them; a `t()` or query that starts while it runs can deadlock with it, and
with writes every few tens of milliseconds it fails nearly every time
(#428). The 1.18.0 to 1.19.1 script runs the same steps, but takes every
lock they need first, in one go:

- ACCESS EXCLUSIVE on each store's tables the steps change or read: its
  `schema`, `idents`, `fulltext`, `current_<type>` and `datoms_<type>_new`
  tables, and on every view in its schema (the default store's and each
  named store's);
- EXCLUSIVE on `mentat.cache_generation`, `mentat.subscriptions` and
  `mentat.materialized_views`, and SHARE on `mentat.stores` (reads go on).

It doesn't queue for a lock (it waits at most 1 ms for each view): if a
reader or writer is using one of those tables, it releases what it took,
sleeps 50-150 ms and tries again, for up to 30 s. So while it tries it
holds nothing, and neither deadlocks nor holds up anyone. Measured on
pg17 with a writer on each of two stores every 20 ms: 10 of 10 updates to
1.19.0 deadlocked, 10 of 10 to 1.19.1 succeeded on the first try, and the
longest write took 0.7 s. If it can't get them in 30 s (a long-running query or an
open transaction on a store table), it fails with SQLSTATE 55P03, `could
not lock the stores' tables`, and changes nothing: run it again, at a
quieter moment or once that transaction ends. Don't set `lock_timeout` for
it; it doesn't need one.

Once it holds the locks, every read and write of the stores waits until it
commits. It then builds indexes:

- Each pg_fts index `mentat.create_fts_index` made (`mentat_fts_<entid>`)
  is dropped from `mentat.datoms_text_new` and built again on
  `mentat.current_text`.
- The full-text GIN index `idx_current_text_fts` is built on
  `mentat.current_text` and on each named store's `current_text`.
- In each named store, the trigram indexes `create_store` made with
  pg_trgm move from `datoms_text_new` / `datoms_keyword_new` to
  `current_text` / `current_keyword`.

It also replaces each named store's views (`facts`, `text_values`, ...)
and gives the nine `mentat.current_<type>` tables their Row-Level Security
policy. On a store of a few hundred thousand datoms the whole upgrade takes
about half a second, and that is how long writes wait. The index builds
read every live string value: measured on an assert-enabled build, a pg_fts
index over 100,000 values took 26 s to rebuild, the trigram move on 383,000
values 0.9 s. On a big store, plan a maintenance window.

### Entities excised before 1.19.0

From 1.5.0 to 1.18.0, `mentat_excise` deleted an entity from the log, and left its current
values, its `:db/ident`, its vectors and geometries, and its text in the fulltext table. If
somebody you excised came back, 1.18.0 made a new entity for the same unique value. From
1.19.0 on, a write by that value would go to the old, excised entity.

So the update from 1.18.0 with the 1.23.0 package **deletes** what is left of an excised
entity, if the log has no row of the entity and nothing refers to it. For the others it
can't know: 1.18.0 logged nothing if somebody asserted a value that the entity still
showed. Each `WARNING` says what it did, with the number of the entities and the first 20 ids:

| `WARNING` | entity | what the update does |
|---|---|---|
| `deleted the values that mentat_excise had left` | excised, and nobody wrote to it since | deletes its current values, its `:db/ident`, vectors, and geometries |
| `had a unique value or a :db/ident that another entity has now` | excised, and another entity has the value, with a row in the log | deletes that one value; not the `:db/ident` of an entity that others refer to, see [below](#after-the-update) |
| `keeps values of ... entities that its log lacks` | excised, and written to or referred to since | keeps all its values |
| `were not looked at`, `could not look` | any, in a store whose tables have several owners, triggers, row security, or other changes | keeps all its values |

It also deletes the texts in the fulltext table that no fact of the store has.

**What it can't tell apart.** If somebody asserted values of an excised entity again, and all
of them were values that the entity still showed, 1.18.0 left no trace of that. The update
deletes these values, and names the entity. It makes no difference how they came back: by
entity id, by the entity's `:db/ident`, with `import_edn` of an earlier export, or because the
same file was loaded again after somebody had set the sequence of entity ids back. The same
goes for an entity that got only a new vector or geometry since, and, up to 1.17.2, for one
that was excised from the default store and whose id was also in a
`mentat_excise(ids, 'acme')`, which deleted its log rows in the default store too. Assert the
values again, or keep them from being deleted, as below.

**A store whose log was edited by hand** is an exception to all this. The update takes a
current value that the log has never asserted as the proof of an excision. If it finds such a
value on an entity that no excision names, the log isn't complete, and it deletes nothing in
that store. That covers deleted history and a restore without the `datoms_<type>_new` tables.
It doesn't cover single log rows that somebody deleted on an entity whose id is in
`mentat.excision_log`.

**To be sure before the update**, list what it can delete, with the version that you have,
before you install the new package. In the default store:

```sql
-- So that no function or operator that another role made can take part.
SET search_path = pg_catalog, pg_temp;

SELECT c.e AS entity, count(*) AS values
  FROM mentat.current_datoms c
 WHERE c.e IN (SELECT unnest(entity_ids) FROM mentat.excision_log WHERE store_name = 'default')
   AND NOT EXISTS (SELECT 1 FROM mentat.datoms d WHERE d.e = c.e)
 GROUP BY c.e ORDER BY c.e;
RESET search_path;
```

For a named store, write `mentat_acme` for `mentat` in `current_datoms` and `datoms`, and
`store_name <> 'default'`: another store can have had its name. The update deletes no current
value of an entity that isn't listed, except a unique value that another entity has too. To
keep an entity, give the log a row of it: retract one of its values and assert it again, in
two transactions.

**Stop the writers** before you install the new package, and until the update is done. The
libraries from 1.19.0 on look unique values up in the current state. So between the two, a
write by a unique value of an excised entity (a customer who comes back) goes to the excised
entity, and the update can only keep the mix of old and new values, and name it.

The update has to run under READ COMMITTED, the default. If it runs out of disk space or
memory while it looks at a store, it fails and changes nothing; make room and run it again.

#### After the update

Look at the entities that it kept, before you go on writing: a write by a unique value of such
an entity goes to it. To delete all that the store has on one, excise it again. See also
[Excised texts](#excised-texts).

```sql
SELECT mentat_excise(ARRAY[1000004], 'default');
```

Don't pass all ids of `mentat.excision_log` to `mentat_excise`: an entity can have been written
again since, on purpose. In a store that the update didn't look at, the query above lists the
entities of which only an excision can have left something, and the one under [Excised
entities](#excised-entities-that-the-log-still-has) lists all that have data.

`mentat.rebuild_current_projection` keeps the kept values too, and names them.
`mentat.verify_current_projection` counts each of them, since the log lacks them. To settle
one that is right, retract it and assert it again, in two transactions.

If an excised entity was in use, and its ident was asserted again on another entity, both have
it: `mentat.moved_idents('default')` lists the ident, and
`mentat.repair_moved_idents('default', false)` merges the two ([above](#idents-moved-by-1180-and-earlier-415)).

**A dump made with 1.18.0 or earlier, restored where 1.23.0 is installed**, doesn't get this
clean-up, because no update runs. Upgrade before you dump. Otherwise run the query above in the
restored database, before the first write, and excise what it lists. `mentat_excise` needs
`allow_excision` of `mentat.partitions` for that, which such a dump doesn't restore.

The packages 1.19.0 to 1.22.0 went by the store's name in `mentat.excision_log`. If a named
store had taken the name of one with excisions, by a rename or after a `drop_store`, that
deleted rows of the wrong store: those of `idents` which
[1.18.0 had moved](#idents-moved-by-1180-and-earlier-415). A transaction that uses such an
ident then fails with `:db.error/ident-not-found`. Queries still find it, so this lists the
idents that have no row, for a store `acme`:

<!-- doc-sql
SELECT create_store('acme');
-->

```sql
SELECT ':' || k.v AS ident, k.e AS entity
  FROM mentat_acme.current_keyword k
 WHERE k.a = 10    -- :db/ident
   AND NOT EXISTS (SELECT 1 FROM mentat_acme.idents i WHERE i.ident = ':' || k.v);
```

Asserting an ident again brings its row back, and changes no fact:

```sql
SELECT t('acme', '[{:db/ident :color/red}]');
```

The ident then names the entity that has it by its `:db/ident` datom. What was written to
the entity to which 1.18.0 had moved the ident is still there. To merge the two, insert the
rows from a backup of `mentat_acme.idents` made before the update instead, and run
`SELECT mentat.repair_moved_idents('acme', false)`. Without the `false` it is a dry run.

## 10. Upgrading to 1.23.0

**If you have subscriptions or `on_write` views, check their queries first.** 1.23.0 reports
mistakes that 1.22.0 passed over, such as an attribute that the store doesn't have in a `not`
or a rule, or a variable of a `not-join` that nothing binds. Every write to the store runs
these queries, so it fails from the moment the new library is loaded. To find them, install
the new package, leave your application connected, and run this in a new session. It changes
nothing, and the sessions that are open go on with the old library:

```sql
-- So that no function or operator that another role made can take part.
SET search_path = pg_catalog, pg_temp;

CREATE FUNCTION pg_temp.query_error(store text, query text) RETURNS text LANGUAGE plpgsql AS $$
BEGIN
  PERFORM public.mentat_explain_store(store, query, '{}'::jsonb);
  RETURN NULL;
EXCEPTION WHEN OTHERS THEN
  RETURN SQLERRM;
END $$;
SELECT * FROM (
  SELECT kind, store_name, name, pg_temp.query_error(store_name, query) AS error
  FROM (SELECT refresh_policy || ' view' AS kind, store_name, view_name AS name, datalog_query AS query
        FROM mentat.materialized_views
        UNION ALL
        SELECT 'subscription', store_name, name, query FROM mentat.subscriptions) AS q
) AS checked
WHERE error IS NOT NULL;
RESET search_path;
```

Each row names one and its error. Remove it with `SELECT drop_matview('<store>', '<name>')` or
`SELECT unsubscribe('<store>', '<name>')`, and make it again with a corrected query. If
pg_mentat is in `shared_preload_libraries`, no session has the new library before the restart:
run the check on a restored copy of the database.

**If you come from 1.18.0 or earlier and ever excised data**, read
[Entities excised before 1.19.0](#entities-excised-before-1190) first. You have to stop the
writers.

**Replicas** whose clients read `mentat.edn` columns need the new library before the primary
writes with it: 1.22.0 can't read such rows.

A session keeps the library it has loaded until it ends, also when the file on disk is a
new one. The library of 1.22.0 and before draws transaction ids too early, so two
sessions that have it can write history out of order
([above](#transaction-ids-out-of-order-before-1230)). So after the update, a write fails
in a session that still has it, and the session has to reconnect. In this order, no write
fails:

1. Install the new package.
2. Reconnect every session: restart the application or its connection pool, and mentatd,
   or end the sessions with `pg_terminate_backend`. If pg_mentat is in `shared_preload_libraries`,
   restart the server: there, a new session gets the library that the server has loaded.
   The new library runs the 1.22.0 catalog, so you can take the next step at any time.
3. Run `ALTER EXTENSION pg_mentat UPDATE`.
4. If you have subscriptions or `on_write` views, run
   `SELECT mentat.restore_triggers();` ([SQL functions](sql-functions.md)).
5. Collect statistics, [as below](#statistics-after-the-update).

**A session that still has the old library after the update** can read, and every
function that writes fails there with SQLSTATE 42883 and PostgreSQL's own message:

```text
ERROR:  could not find function "mentat_transact_wrapper_pg_mentat_was_upgraded_reconnect" in file "/usr/lib/postgresql/17/lib/pg_mentat.so"
```

The first part of the name is that of the function you called, here `edn_t`. It is the
same for a write from a view, a trigger, a PL/pgSQL function, or a prepared statement.
Nothing is written; reconnect. (If new sessions fail too, the server has preloaded the
old library: restart it.) A statement that was already running when the update committed
still ends normally. The old package can't run the upgraded catalog for the same reason:
to go back to 1.22.0, restore a backup. This lists such sessions, on Linux, for a superuser:

```sql
-- So that no function or operator that another role made can take part.
SET search_path = pg_catalog, pg_temp;

SELECT a.pid, a.usename, a.application_name, a.backend_start
  FROM pg_stat_activity a
 WHERE a.datname = current_database() AND a.backend_type = 'client backend'
   AND pg_read_file('/proc/' || a.pid || '/maps') ~ 'pg_mentat\.so \(deleted\)';
RESET search_path;
```

Between steps 1 and 3, an old and a new session write to one store in turns: each waits
for the other's transaction to end, whatever the two write. That is slow, and two such
sessions that write to the same two stores in opposite order, in one transaction each, can
deadlock. It doesn't keep the history in order: an old session goes on using the block of
100 transaction ids that it has drawn, so a later change can still get a smaller id. History
is in order only from the moment when every session has reconnected. `repair_tx_order`
repairs what was written before
([above](#transaction-ids-out-of-order-before-1230)).

**The update** itself has to run in a session you open after installing the package. In
one that has the old library, it fails with `could not find function
"start_rebuild_wrapper"`, and changes nothing.

It defines the functions that write again, to give them their new C symbols. What you set
on them stays: privileges, owner, comment, `SET` clauses, and the objects that use them. One
thing is lost: `ALTER FUNCTION ... DEPENDS ON EXTENSION`. Run it again after the update.

From 1.19.1 or later it takes milliseconds once no transaction that wrote to a store is
open. It waits for such a moment for up to 30 s, and gets it beside clients that write
without a pause, if their transactions are short: with 16 of them, 10 ms each, it took
half a second. While it tries, a write or a query waits 0.25 s for it at most. If a
transaction that wrote to a store stays open for the 30 s, the update fails with SQLSTATE
55P03, `the stores stayed busy`, and changes nothing. End that transaction, or stop the
writers, and run it again. It can also fail so if a transaction that has only read stays
open, and others write to several stores each: end the one that reads.

From 1.18.0 it first waits in the same way for the locks of
[section 9](#9-upgrading-to-1190), for up to 30 s, and fails with `could not lock the
stores' tables` if a transaction that read or wrote a store stays open. Writers can go on:
with 2 to 24 of them that never paused, it took 0.2 to 0.7 s, and the longest write 0.2 s.
Reads and writes then wait until it ends, and it builds indexes: on a big store, plan a
maintenance window. A long autovacuum of a store's table keeps it out as well.

**From 1.17.2 or earlier, beside writers, update in two statements**, each in its own
transaction:

```sql,ignore
ALTER EXTENSION pg_mentat UPDATE TO '1.18.0';
ALTER EXTENSION pg_mentat UPDATE;
```

In one statement, the step to 1.18.0 takes locks that the next step can't let go of. If a
writer waits for one of them and holds another, neither gets on. Then all writers wait for
2 s, and the update fails with SQLSTATE 55P03 and a hint to use two statements, and changes
nothing.

### Statistics after the update

PostgreSQL needs the statistics of `ANALYZE` to plan joins. Up to 1.22.0 autovacuum never
analyzed a table of current values with fewer than 10,000 changes, so a small store, or a value
type with few values, has none. The update changes that for the default store. Run this in
psql, as the owner of the stores or a superuser, for the named ones, and to get the statistics
of all of them now:

```sql
-- So that no function or operator that another role made can take part.
SET search_path = pg_catalog, pg_temp;

SELECT format('ALTER TABLE %s SET (autovacuum_analyze_scale_factor = 0.001, autovacuum_analyze_threshold = 250)',
              c.oid::regclass)
  FROM mentat.stores s
  JOIN pg_class c ON c.relnamespace = s.schema_name::regnamespace AND c.relkind = 'r'
 WHERE 'autovacuum_analyze_scale_factor=0' = ANY (c.reloptions)
   AND (c.relname LIKE 'current\_%' AND 'autovacuum_analyze_threshold=10000' = ANY (c.reloptions)
        OR c.relname LIKE 'datoms\_%\_new' AND 'autovacuum_analyze_threshold=50000' = ANY (c.reloptions))
\gexec

SELECT format('ANALYZE %s', c.oid::regclass)
  FROM mentat.stores s
  JOIN pg_class c ON c.relnamespace = s.schema_name::regnamespace AND c.relkind = 'r'
 WHERE c.relname LIKE 'current\_%' OR c.relname LIKE 'datoms\_%\_new' OR c.relname = 'idents'
\gexec

RESET search_path;
```

psql runs each statement in a transaction of its own, so this holds up nobody and needs few
locks, however many stores there are. Run it also after you restore a dump that an earlier
version made: such a dump has the old settings of named stores. And run the second part after
`pg_upgrade`, and after any restore, because they don't keep the statistics or the count of
changes by which autovacuum goes.

### Functions and operators of other roles

Until 1.22.0 the SQL of pg_mentat called PostgreSQL's functions and operators without their
schema. A role that may create objects in a schema on your `search_path` could add one that
fits better, and whoever used mentat ran it with their own rights. In a database made by
PostgreSQL 14 or earlier, or upgraded or restored from one, that is every role, in `public`.
1.23.0 names the schema, so no such object runs any more, and you need no change for that.
There is one exception: with a `search_path` that lists `pg_catalog` after such a schema
(`public, pg_catalog`), PostgreSQL takes an operator of that schema for its own, here and in
your own queries. Leave `pg_catalog` out of the setting, and it comes first.

The update also takes them out of what 1.22.0 and before had made with them: the views of
named stores, `mentat.index_health`, `mentat.table_health`, and the full-text index on each
store's log. A WARNING names each one and what it used:

```text
WARNING:  pg_mentat upgrade: view mentat_acme.entities used function public.count(bigint), which is neither PostgreSQL's nor pg_mentat's. It doesn't any more.
```

An index that you made with a function of your own is named too, and stays.

To see whether somebody has tried this, list what has the name of something in PostgreSQL
and doesn't belong to an extension, and look at the owner and the source of each. Run it
before the update as well: it tells what the sessions of 1.22.0 could have run.

```sql
-- So that no function or operator that another role made can take part.
SET search_path = pg_catalog, pg_temp;

SELECT 'function' AS kind, p.oid::regprocedure::text AS name, p.proowner::regrole AS owner
  FROM pg_proc p
 WHERE p.pronamespace::regnamespace::text NOT IN ('pg_catalog', 'information_schema', 'mentat')
   AND p.proname IN (SELECT proname FROM pg_proc WHERE pronamespace = 'pg_catalog'::regnamespace)
   AND NOT EXISTS (SELECT FROM pg_depend d
                    WHERE d.classid = 'pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e')
UNION ALL
SELECT 'operator', o.oid::regoperator::text, o.oprowner::regrole
  FROM pg_operator o
 WHERE o.oprnamespace::regnamespace::text NOT IN ('pg_catalog', 'mentat')
   AND NOT EXISTS (SELECT FROM pg_depend d
                    WHERE d.classid = 'pg_operator'::regclass AND d.objid = o.oid AND d.deptype = 'e');
RESET search_path;
```

An empty result doesn't prove that there never was one: its owner can have dropped it.

1.23.0 can't do the same for the statements you type yourself. There PostgreSQL still takes
the function that fits best, and another role can add one to `public` that fits better than,
say, `mentat_excise`, even if you write `public.mentat_excise`. So run
`REVOKE CREATE ON SCHEMA public FROM PUBLIC;` in each database, which is what PostgreSQL 15
and later start with, and do it before you use mentat as a superuser. The statements on this
page that begin with `SET search_path` are safe without it.
