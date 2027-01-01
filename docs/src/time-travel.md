# Time Travel

pg_mentat maintains a complete history of every assertion and retraction. Unlike conventional databases that overwrite data in place, pg_mentat is accumulate-only: retracting a fact records the retraction as a new event rather than deleting the original assertion.

This immutable history enables temporal queries -- looking at the database as it existed at any past transaction.

## Concepts

### Transaction IDs

Every transaction has a 64-bit integer id (`tx`), larger than the id of every
transaction whose changes it could see or replace. Per fact, ids are in the
order in which the changes took effect: if two transactions assert or retract
the same `[entity attribute value]`, or change the same cardinality-one
attribute of one entity, the later one has the larger id. So `asOf`, `since`
and history are right for every fact: `asOf` never shows two values of a
cardinality-one attribute, or a value that had been retracted by then.

Between transactions that have nothing in common the order is not the order of
their commits. Writers of different facts run at the same time, and the one that
commits first can have the larger id. A reader that takes the newest `tx` it can
see and later asks for `asOf` that `tx` can therefore see a transaction with a
smaller id that was still open the first time. Datomic runs one transaction at a
time, so there this can't happen. If you need it, for example to page through
changes with `since`, serialize the writers yourself: take one advisory lock of
your own at the start of each writing transaction, and hold it to the end.

Before 1.23.0, sessions drew ids in blocks of 100 and before they took their
locks, so the ids of one fact could be out of order. See
[Operations](operations.md#transaction-ids-out-of-order-before-1230) for how to
find and repair such history.

### Basis-t

The "basis-t" is the most recent transaction ID in the database. It represents the current state.

### Datom Lifecycle

A datom `[entity attribute value tx added]` has five components:
- `added = true` means the fact was asserted at transaction `tx`
- `added = false` means the fact was retracted at transaction `tx`

The "current" value of an attribute is determined by finding the most recent assertion that has not been subsequently retracted.

## As-Of Queries

<!-- doc-sql
SELECT edn_t('[{:db/ident :person/name :db/valueType :db.type/string :db/cardinality :db.cardinality/one}
                {:db/ident :person/age :db/valueType :db.type/long :db/cardinality :db.cardinality/one}
                {:db/ident :person/friend :db/valueType :db.type/ref :db/cardinality :db.cardinality/one}]');
SELECT edn_t('[{:db/id 10001 :person/name "Alice" :person/age 30}]');
-->

Query the database as it appeared at a specific transaction. Only datoms with `tx <= target` are visible, and retracted datoms are excluded.

### Via Query Input

```sql
SELECT edn_q(
  '[:find ?name ?age
    :where
    [?e :person/name ?name]
    [?e :person/age ?age]]',
  '{"asOf": 1050}'
);
```

### Use Cases

- **Audit** -- "What did the data look like when we made that decision?"
- **Debugging** -- "When did this value change?"
- **Reproducibility** -- "Re-run analysis against the same data snapshot"
- **Undo exploration** -- "What was the state before this transaction?"

## Since Queries

Query the current datoms that were asserted after a specific transaction
(Datomic's `since`): a value asserted after T and since retracted or replaced
does not show. To see every change after T, assertions and retractions, use a
history pattern `[?e ?a ?v ?tx ?added]` with `since`.

`asOf` and `since` together give the assertions with `since < tx <= asOf` that
were not retracted by `asOf` (Datomic's `(since (as-of db T) S)`).

Before 1.18.0 `since` returned different results on each backend: pg also
showed values asserted after T and later replaced, and the embedded and
DuckDB engines also counted retractions after T as values. With `:x/n` 1 at
t1, 2 at t2 and 3 at t3, `[:find ?v :where [_ :x/n ?v]]` since t1 now
returns `[3]` everywhere (was `[2 3]` on pg, `[1 2 3]` on SQLite and DuckDB).
pg rejected `asOf` with `since` in `edn_pull`; the embedded engine dropped
`since`.

```sql
SELECT edn_q(
  '[:find ?e ?name
    :where
    [?e :person/name ?name]]',
  '{"since": 1050}'
);
```

### Use Cases

- **Change detection** -- "What entities were modified since my last sync?"
- **Incremental processing** -- "Process only new data since last batch"
- **Event sourcing** -- "What happened since transaction T?"

## History Queries

A pattern with a fifth place reads every assertion and retraction, not only current values:

```sql
SELECT edn_q('[:find ?v ?tx ?added
               :where [10001 :person/name ?v ?tx ?added]
               :order ?tx ?added]', '{}')->'result';
```

**Returns:**

```json
[
  ["Alice Smith", 1001, true],
  ["Alice Smith", 1050, false],
  ["Alice Johnson", 1050, true]
]
```

This shows that:
1. "Alice Smith" was asserted at tx 1001
2. "Alice Smith" was retracted at tx 1050
3. "Alice Johnson" was asserted at tx 1050 (a name change)

## Transaction Log

View every datom, assertions and retractions, of a range of transactions:

```sql
SELECT log('default', 1000, 1100);
```

**Returns:** Array with one object per datom: `e`, `a`, `v`, `tx`, `added` and the transaction's `tx_instant`.

## Diff

Compare two points in time:

```sql
SELECT diff('default', 1000, 1050,
            '[:find ?e ?name :where [?e :person/name ?name]]', '{}');
```

**Returns:** Object with `added` and `removed`, the rows of the query's result that are new or gone at the second transaction, and `unchanged_count`.

## How Time Travel Works Internally

### As-Of Implementation

As-of queries add a `tx <= ?target_tx` filter to every pattern in the generated SQL. The query compiler:
1. Adds `AND d.tx <= $as_of` to each table join
2. Applies retraction filtering: excludes an assertion when a retraction of the
   same entity, attribute and value exists with a later `tx <= target`. This
   hides a value retracted at or before the target whether or not a new value
   replaced it. (Before 1.18.0 pg hid only a cardinality-one value replaced by
   a newer one, so a plainly retracted value, or a retracted cardinality-many
   value, still showed as of a later transaction.)

### Since Implementation

Since queries add `AND d.tx > $since_tx` and the same retraction filtering
(any later retraction, no upper bound), so they return the current datoms
asserted after `since_tx`. A history pattern gets only the tx bound and sees
retractions too.

### History Implementation

History queries bypass the current-value filter entirely, returning all datoms (both assertions and retractions) for the specified entity-attribute pair, ordered by transaction ID.

## Combining Time Travel with Other Features

### Pull with As-Of

`edn_pull` takes the same temporal options as `edn_q` as a third argument
(since 1.18.0):

```sql
-- Alice as of transaction 1000: the values asserted at or before 1000 and
-- not retracted at or before 1000.
SELECT edn_pull('[:person/name :person/age {:person/friend [:person/name]}]',
                10001, '{"asOf": 1000}');

-- Only the current datoms transacted after 1000.
SELECT edn_pull('[*]', 10001, '{"since": 1000}');
```

A pull in the `:find` of a historical query, and `fulltext`, `rum-fulltext`,
`fuzzy-match`, `similar-to` and `infer-near` in its `:where`, read the query's
basis. (Before 1.23.0 the searches read current values.) `bm25-match`,
`vector-near`, `turbovec-near` and the `geom-` functions use an index or a
table that holds current values only, so with `asOf` or `since` they are an
error, `:db.error/unsupported-basis`.

```sql
SELECT edn_q('[:find (pull ?e [:person/age]) :where [?e :person/name "Alice"]]',
             '{"asOf": 1000}');
```

Before 1.18.0 `edn_pull` had no options argument and a find-pull under `asOf`
or `since` returned current values.

### Subscriptions with Since

Subscriptions notify on new transactions. Combine with `since` to process missed changes after reconnection:

```sql
-- On reconnect, catch up from last known tx
SELECT edn_q(
  '[:find ?e ?name :where [?e :person/name ?name]]',
  '{"since": 1050}'
);
```

## Excision

Excision is the only operation that breaks the immutability guarantee. It permanently removes entities and all their history from the database. See [SQL Function Reference](./sql-functions.md#excision-functions) for details.

Excision is gated by a per-partition flag (`allow_excision`) and protected against accidentally excising schema entities (entid < 10000).
