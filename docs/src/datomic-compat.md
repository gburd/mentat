# Datomic Compatibility

pg_mentat implements the core Datomic data model and query language as a PostgreSQL extension. This document reflects the actual implementation status of the current codebase.

## Overview

pg_mentat provides Datomic-compatible schema, transactions, and Datalog queries via SQL functions. The companion [`mentatd`](mentatd.md) server has an HTTP API modelled on Datomic's client API; Datomic's own client libraries can't talk to it.

---

## Transaction Operations

| Feature | Datomic | pg_mentat | Status |
|---------|---------|-----------|--------|
| `:db/add` | Yes | Yes | **Complete** |
| `:db/retract` | Yes | Yes | **Complete** |
| `:db/retractEntity` | Yes | Yes | **Complete** -- cascades `:db/isComponent` children and retracts inbound refs (1.14.0); accepts a lookup ref |
| `:db.fn/cas` | Yes | Yes | **Complete** -- compare-and-swap; accepts a lookup ref |
| `with` (speculative) | Yes | Yes | **Complete** -- `mentat_with()` |
| Map notation | Yes | Yes | **Complete** -- maps nest (since 1.23.0 on pg_mentat): the value of a ref attribute can be a map, if the attribute is a `:db/isComponent` or the nested map has a `:db/id` or a `:db.unique/identity` attribute |
| Tempids | Yes | Yes | **Complete** -- a tempid used only as a ref value, never as the entity of a datom and not upserting, fails with `:db.error/tempid-not-an-entity` naming it, as in Datomic (1.19.0; it used to make an entity with no datoms). The reserved tempid `"datomic.tx"` names the transaction being committed (1.19.0); see [The transaction tempid](#the-transaction-tempid-datomictx) |
| Lookup refs | Yes | Yes | **Complete** -- `[:unique/attr v]` (or `(lookup-ref a v)`) in entity position, `:db/id`, and as the value of a ref attribute; in map form, for a cardinality-many ref, `[[:a/id 1] [:a/id 2]]` is a list of lookup refs (see [Lookup refs in a list of values](#lookup-refs-in-a-list-of-values)). The embedded engine and DuckDB accept the vector form since 1.18.0 |
| Upsert (unique/identity) | Yes | Yes | **Complete** |
| Tx metadata (:db/txInstant) | Yes | Yes | **Complete** -- annotate the transaction with `"datomic.tx"` (1.19.0) |
| Negative tempids | Yes | No | N/A -- use string tempids. Since 1.23.0 a negative entity id is an error in an assertion; before, data was stored on it, which `:db/retract`, `:db/retractEntity`, and `mentat_excise` still remove |
| Unknown or malformed items | Error | Error | Since 1.23.0 an item that isn't one of the forms below is an error. Before, pg_mentat skipped a list `(...)`, a scalar, or a vector without an operation, ignored extra arguments, and took `:any-ns/add` for `:db/add` |
| `:db/fn` (database functions) | Yes (Clojure) | Yes (mino) | pg_mentat 1.14.0 (`script` builds); embedded SQLite (`mino` feature) and the DuckDB extension in 1.15.0 -- sandboxed mino `(fn [db & args] ...)` returning tx-data; see [Transaction functions](#transaction-functions) |

### Lookup refs in a list of values

A lookup ref `[:attr v]` names the entity whose `:attr` is `v`, for any
`:db/unique` attribute (`:db.unique/identity` or `:db.unique/value`), in
`:db/id`, entity position, and as the value of a cardinality-one ref. The
embedded engine and DuckDB also take one in reverse notation
(`{:a/_ref [:attr v]}`); pg_mentat has no reverse notation in transactions.

In list form, `[:db/add e a v]` takes one value, as in Datomic, so on a ref
attribute (cardinality-one or -many) a vector `v` is always a lookup ref, and
an error if it doesn't resolve. To add several values, use several `:db/add`s
or map form.

The whole value of a cardinality-many ref attribute in map form is the one
ambiguous place: a two-element vector there can be one lookup ref or a list
of two values. Every backend reads it the way DataScript does: when the first
element is the ident of a `:db.unique/identity` attribute, the vector is one
lookup ref. Otherwise it is a list of values, and each vector in that list is
a lookup ref (any `:db/unique` attribute; one that doesn't resolve is an
error).

```clojure
;; :user/id is :db.unique/identity, :user/email is :db.unique/value
{:form/owners [:user/id "u1"]}                   ; one ref: the entity with :user/id "u1"
{:form/owners [[:user/id "u1"] [:user/id "u2"]]} ; two refs, one per lookup ref
{:form/owners [[:user/email "a@x"]]}             ; one ref, by :user/email
{:db/id [:user/email "a@x"] :user/name "A"}      ; :db/id may use either kind
;; :user/name is not unique
{:form/fields [:user/email :user/name]}          ; two refs, to the two attribute entities
;; list form: one value
[:db/add "f" :form/owners [:user/email "a@x"]]   ; one ref, by :user/email
[:db/add "f" :form/fields [:user/email :user/name]] ; error: a lookup ref that does not resolve
```

A plain string in that list is a tempid, so `{:form/owners [:user/email "a@x"]}`
is a ref to the `:user/email` attribute plus the tempid `"a@x"`, which is used
only as a value and fails with `:db.error/tempid-not-an-entity` (since 1.19.0).
Write `[[:user/email "a@x"]]` for the lookup ref.

`:db/ident` is itself `:db.unique/identity`, so `[:db/ident :user/name]` is a
lookup ref to the entity named `:user/name`, not refs to `:db/ident` and
`:user/name`. The same goes for a list whose first element names any identity
attribute. To write two refs in that case, make the first one a lookup ref
(or use entids):

```clojure
{:form/fields [[:db/ident :user/id] :user/name]} ; two refs: :user/id and :user/name
```

### Upsert and moving a unique value

Only an entity the transaction creates (a tempid, or a map without `:db/id`)
upserts: when it asserts a `:db.unique/identity` value another entity holds,
it becomes that entity, as Datomic documents. An explicit entid never
upserts. Asserting a `:db.unique/identity` or `:db.unique/value` value that
another entity holds on an explicit entid is `:db.error/unique-conflict`,
naming the attribute, the value and both entities, on every backend (since
1.21.0). Before that, pg_mentat moved the assertion onto the holder, so
`[[:db/add C :person/handle "jdoe"]]` with the value on another entity
changed nothing and reported nothing, and the embedded engine failed with
an internal error.

Uniqueness is checked on the database the transaction leaves behind, as in
Datomic: a value the transaction retracts from its holder is free for
another entity in the same transaction. So one transaction can move a
unique value, in either order, or by retracting the old holder:

```clojure
[[:db/retract S :person/handle "jdoe"] [:db/add C :person/handle "jdoe"]]
[[:db/retractEntity S] {:db/id C :person/handle "jdoe"}]
```

The new holder must be an explicit entid. A tempid that names the value
upserts into the old holder, so the transaction would assert and retract one
datom, or give the holder two values: it fails with a cardinality conflict.
(Before 1.23.0 the embedded engine and DuckDB accepted it and dropped the
assertion, so the value was left on no entity.)

Two explicit entities asserting one new unique value in one transaction is
a conflict too; two tempids asserting one `:db.unique/identity` value are
one entity. If one of them upserts, through that value or another, both are
the entity it names (since 1.23.0 on the embedded engine and DuckDB; before
that the value was dropped):

```clojure
[{:person/handle "jdoe" :person/email "j@x"} {:person/email "j@x" :person/age 7}]
```

### Re-asserting and renaming an ident

`:db/ident` is `:db.unique/identity`, so a map or list entity that names an
existing ident upserts into that ident's entity (since 1.19.0 on pg_mentat;
1.18.0 and earlier moved the ident to a new entity, see
[Operations](operations.md#idents-moved-by-1180-and-earlier-415)). Re-running
a schema install or `[{:db/ident :color/red :db/doc "red"}]` changes
nothing but the asserted values.

Rename an ident by asserting a new one on the same entity, by entid or by the
old ident, as Datomic documents:

```clojure
[{:db/id :color/blue :db/ident :color/azure}]
[[:db/add :color/red :db/ident :color/scarlet]]
```

An attribute's schema is renamed with it. Unlike Datomic, the old ident is
not kept: in Datomic "both the new ident and the old ident will refer to the
entity" until the old one is given to another entity. On pg_mentat and the
embedded engine the old ident is gone once the renaming transaction commits:
a write that uses it fails with `ident-not-found`, and a query that uses it
as a constant matches nothing. Move readers and writers to the new ident
when you rename.

On the embedded engine and DuckDB one transaction can move an ident to
another entity, by retracting it from the first and asserting it on the
second by entid (since 1.23.0; before that both lost it). On pg_mentat that
is an error: retract the ident in one transaction, then assert it on the
other.

### The transaction tempid "datomic.tx"

The reserved tempid `"datomic.tx"` names the transaction being committed, as
in Datomic, on every backend (since 1.19.0; before, it was an ordinary tempid
and made a new entity). Use it to put metadata on the transaction, in map or
list form, or as a ref value:

```clojure
[{:db/id "datomic.tx" :audit/user "bob"}
 [:db/add "datomic.tx" :audit/source "import"]
 {:person/name "Alice" :person/import "datomic.tx"}]

;; read it back with the data it wrote
[:find ?user :where [?e :person/name "Alice" ?tx] [?tx :audit/user ?user]]
```

The tempids map has `"datomic.tx"` (the tx id) only when the transaction used
it. The embedded engine and DuckDB also accept `(transaction-tx)` for the same
entity. A tx-function may return `{:db/id "datomic.tx" ...}`.

Code written for 1.18 or earlier may rely on the old meaning. There,
`tempids` mapped `"datomic.tx"` to a new entity of its own, separate from
the transaction; since 1.19.0 it maps it to the transaction id, the 4th
element of each `tx-data` row. Code that takes it for a separate annotation
entity must change. For example, code that counts a transaction's own rows
(its `:db/txInstant` and its annotations) as "the rows whose entity is the
transaction, plus the rows whose entity is `tempids->>'datomic.tx'`" now
counts the `:db/txInstant` row twice. On pg_mentat the new meaning comes
with the library: once the 1.19 `pg_mentat.so` is loaded (at the server's
restart), `t()` reports it, before `ALTER EXTENSION pg_mentat UPDATE` runs.

The transaction is a new entity and never upserts: asserting a
`:db.unique/identity` or `:db.unique/value` value another entity holds is
`:db.error/unique-conflict`, naming the attribute and value. An explicit
`:db/txInstant` on it replaces the transaction's time (on pg_mentat in the
log, the current state and `mentat.transactions`); neither backend checks it
against earlier transactions or the clock, which Datomic does. On pg_mentat,
`mentat.entid_collision_report()` does not count a transaction's own
annotations as entid collisions (see [Operations](operations.md#pre-156-stores-overflow-and-collisions)).

### Transaction functions

On every backend with the scripting interpreter -- pg_mentat built with the
`script` feature, the embedded store built with `mino`, the SQLite extension,
and the DuckDB extension -- an ident carrying `:db/fn` is a transaction
function. Its value is mino (a Clojure dialect) source for
`(fn [db & args] ...)` returning tx-data, which is spliced into the calling
transaction (and may itself invoke tx-functions, built-ins, or lookup refs):

```sql,script
SELECT edn_t('[{:db/ident :acct/id :db/valueType :db.type/string
                :db/cardinality :db.cardinality/one :db/unique :db.unique/identity}
               {:db/ident :acct/balance :db/valueType :db.type/long
                :db/cardinality :db.cardinality/one}]');
SELECT edn_t('[{:acct/id "A-1" :acct/balance 100}]');

SELECT edn_t($$[{:db/ident :acct/deposit
                 :db/fn "(fn [db id amt]
                           (let [bal (ffirst (mentat.store/q db
                                       '[:find ?b :in $ ?id :where [?e :acct/id ?id] [?e :acct/balance ?b]]
                                       id))]
                             [[:db/cas [:acct/id id] :acct/balance bal (+ bal amt)]]))"}]$$);

SELECT edn_t('[[:acct/deposit "A-1" 50]]');
```

The function sees the database as of the start of the transaction (as in
Datomic) and runs in the same sandbox as `edn_eval`: no filesystem or network,
bounded by `mentat.script_max_steps` / `_heap_bytes` / `_depth`, and
`mentat.txfn_max_depth` (default 16; `MENTAT_TXFN_MAX_DEPTH` on the embedded
and DuckDB backends) bounds tx-functions calling tx-functions. On PostgreSQL it
runs as the calling role. The embedded and DuckDB stores define the `:db/fn`
attribute the first time a transaction installs a function; pg_mentat
bootstraps it. Use `:db.fn/cas` in the returned tx-data for an
atomic read-modify-write, as above. On pg_mentat a tx-function invoked on a
named store (`t('acme', ...)`, `with('acme', ...)`) is looked up in that
store, and its `db` reads that store (since 1.19.0; 1.18.0 refused it). On no
backend can a tx-function open another store or transact; see
[Scripting](scripting.md#security--edn_eval).

Arguments arrive as data, as in Datomic: a string is that string, whatever it
contains, and a list or a symbol is not evaluated.  `#inst` keeps its
microseconds in both directions.  A `#bytes` argument is an error, because mino
has no type for it.

---

## Query Operations

### Find Specifications

| Feature | Datomic | pg_mentat | Status |
|---------|---------|-----------|--------|
| Relation `[:find ?x ?y]` | Yes | Yes | **Complete** |
| Collection `[:find [?x ...]]` | Yes | Yes | **Complete** |
| Tuple `[:find [?x ?y]]` | Yes | Yes | **Complete** |
| Scalar `[:find ?x .]` | Yes | Yes | **Complete** |

### Where Clauses

| Feature | Datomic | pg_mentat | Status |
|---------|---------|-----------|--------|
| Basic patterns | Yes | Yes | **Complete** |
| NOT clauses | Yes | Yes | **Complete** -- NOT EXISTS subquery |
| NOT-JOIN | Yes | Yes | **Complete** |
| OR clauses | Yes | Yes | **Complete** -- UNION |
| OR-JOIN | Yes | Yes | **Complete** |

### Input Bindings

| Feature | Datomic | pg_mentat | Status |
|---------|---------|-----------|--------|
| Scalar `:in ?x` | Yes | Yes | **Complete** |
| Collection `:in [?x ...]` | Yes | Yes | **Complete** |
| Tuple `:in [?x ?y]` | Yes | Yes | **Complete** |
| Relation `:in [[?x ?y]]` | Yes | Yes | **Complete** |

### Query Functions

| Function | Datomic | pg_mentat | Status |
|----------|---------|-----------|--------|
| `get-else` | Yes | Yes | **Complete** -- pg_mentat: a correlated subquery + COALESCE, usable in predicates; embedded SQLite/DuckDB: desugared to or-join (1.17.0). Rejects cardinality-many (as Datomic) |
| `missing?` | Yes | Yes | **Complete** -- NOT EXISTS subquery (embedded: `not`, 1.17.0) |
| `ground` | Yes | Yes | **Complete** -- constant binding |
| `get-some` | Yes | No | Not implemented |
| `tuple` | Yes | No | Not implemented |
| `untuple` | Yes | No | Not implemented |

### Predicates

| Feature | Datomic | pg_mentat | Status |
|---------|---------|-----------|--------|
| `=`, `!=` | Yes | Yes | **Complete** |
| `<`, `>`, `<=`, `>=` | Yes | Yes | **Complete** |
| Arithmetic (`+`, `-`, `*`, `/`) | Yes | Yes | **Complete** |
| `like` / `ilike` | N/A | Yes | **Extension** -- PostgreSQL LIKE/ILIKE |
| Type-safety guard | Yes | Yes | **Complete** -- mismatched types produce empty set |

### Aggregates

| Aggregate | Datomic | pg_mentat | Status |
|-----------|---------|-----------|--------|
| `count` | Yes | Yes | **Complete** |
| `count-distinct` | Yes | Yes | **Complete** |
| `sum` | Yes | Yes | **Complete** |
| `min` | Yes | Yes | **Complete** |
| `max` | Yes | Yes | **Complete** |
| `avg` | Yes | Yes | **Complete** |
| `sample` | Yes | Yes | **Complete** |
| `median` | Yes | No | Not implemented |
| `variance` | Yes | No | Not implemented |
| `stddev` | Yes | No | Not implemented |

### Rules

| Feature | Datomic | pg_mentat | Status |
|---------|---------|-----------|--------|
| Named rules | Yes | Yes | **Complete** |
| Recursive rules | Yes | Yes | **Complete** -- WITH RECURSIVE CTE |
| Rule sets (multiple heads) | Yes | Yes | **Complete** |
| Rules with predicates | Yes | Yes | **Complete** |

---

## Pull API

| Feature | Datomic | pg_mentat | Status |
|---------|---------|-----------|--------|
| Attribute selection | Yes | Yes | **Complete** |
| Wildcard `[*]` | Yes | Yes | **Complete** |
| Reverse lookup `[:_attr]` | Yes | Yes | **Complete** |
| Nested/map specs | Yes | Yes | **Complete** |
| Recursion `{:attr ...}` | Yes | Yes | **Complete** -- cycle detection |
| Bounded recursion `{:attr N}` | Yes | Yes | **Complete** |
| Default values | Yes | Yes | **Complete** |
| Rename (`:as`) | Yes | Yes | **Complete** |
| Limit (`:limit N`) | Yes | Yes | **Complete** |
| Component auto-expand | Yes | Yes | **Complete** |
| `pull-many` | Yes | Yes | **Complete** |
| Namespace wildcard | Yes | No | Not implemented |

---

## Schema

| Feature | Datomic | pg_mentat | Status |
|---------|---------|-----------|--------|
| `:db/ident` | Yes | Yes | **Complete** |
| `:db/valueType` | Yes | Yes | **Complete** (9 types) |
| `:db/cardinality` | Yes | Yes | **Complete** (one/many) |
| `:db/unique` (value) | Yes | Yes | **Complete** |
| `:db/unique` (identity) | Yes | Yes | **Complete** + upsert (tempids only); see [Upsert and moving a unique value](#upsert-and-moving-a-unique-value) |
| `:db/index` | Yes | Yes | **Complete** |
| `:db/fulltext` | Yes | Yes | **Complete** -- BM25 scoring |
| `:db/isComponent` | Yes | Yes | **Complete** -- cascade retraction |
| `:db/noHistory` | Yes | Yes | **Complete** |
| `:db/doc` | Yes | Yes | **Complete** |
| Schema alteration | Yes | Yes | **Complete** |

### Value Types

| Type | Datomic | pg_mentat | Storage |
|------|---------|-----------|---------|
| `:db.type/boolean` | Yes | Yes | `BOOLEAN` in `datoms_boolean_new` |
| `:db.type/long` | Yes | Yes | `BIGINT` in `datoms_long_new` |
| `:db.type/double` | Yes | Yes | `DOUBLE PRECISION` in `datoms_double_new` |
| `:db.type/string` | Yes | Yes | `TEXT` in `datoms_text_new` |
| `:db.type/keyword` | Yes | Yes | `TEXT` in `datoms_keyword_new` |
| `:db.type/ref` | Yes | Yes | `BIGINT` in `datoms_ref_new` |
| `:db.type/instant` | Yes | Yes | `TIMESTAMPTZ` in `datoms_instant_new` |
| `:db.type/uuid` | Yes | Yes | `UUID` in `datoms_uuid_new` |
| `:db.type/bytes` | Yes | Yes | `BYTEA` in `datoms_bytes_new` |
| `:db.type/bigint` | Yes | No | Not implemented |
| `:db.type/bigdec` | Yes | No | Not implemented |
| `:db.type/uri` | Yes | No | **Not Planned** -- use string |
| `:db.type/tuple` | Yes | No | **Not Planned** -- Datomic Cloud only |

---

## Time-Travel

| Feature | Datomic | pg_mentat | Status |
|---------|---------|-----------|--------|
| `as-of` | Yes | Yes | **Complete** -- `mentat_as_of()` |
| `since` | Yes | Yes | **Complete** -- `mentat_since()` |
| `history` | Yes | Yes | **Complete** -- `mentat_history()` |
| `tx-range` | Yes | Yes | **Complete** -- `mentat_tx_range()` |
| Basis-t | Yes | Yes | **Complete** -- MAX(tx) query |

---

## Excision

| Feature | Datomic | pg_mentat | Status |
|---------|---------|-----------|--------|
| Entity excision | Yes | Yes | **Complete** -- `mentat_excise()` |
| Partition gating | Yes | Yes | **Complete** -- `allow_excision` flag |
| Schema protection | Yes | Yes | **Complete** -- entid < 10000 blocked |
| Dangling ref check | Yes | Yes | **Complete** |
| Excision log | N/A | Yes | **Extension** -- audit trail |

---

## Subscriptions / tx-report-queue

| Feature | Datomic | pg_mentat | Status |
|---------|---------|-----------|--------|
| tx-report-queue | Yes | Yes | **Complete** -- LISTEN/NOTIFY triggers |
| Subscribe by query | No | Yes | **Extension** -- `mentat_subscribe()` |
| Unsubscribe | Yes | Yes | **Complete** -- `mentat_unsubscribe()` |

---

## mentatd HTTP Protocol

The operations match the Datomic client API; the wire protocol does not, so Datomic's own client libraries can't connect.  See [mentatd](mentatd.md).

| Feature | Datomic Client | mentatd | Status |
|---------|---------------|---------|--------|
| list-databases | Yes | Yes | **Complete** |
| create-database | Yes | Yes | **Complete** |
| delete-database | Yes | Yes | **Complete** |
| connect | Yes | Yes | **Complete** |
| transact | Yes | Yes | **Complete** |
| query, as-of, since, history | Yes | Yes | **Complete** |
| pull | Yes | Yes | **Complete** |
| with | Yes | Yes | **Complete** |
| datoms, index-range, tx-range | Yes | Yes | **Complete** |
| filter, qseq | Yes | No | Not implemented |
| EDN serialization | Yes | Yes | **Complete** |
| Transit+JSON | Yes | Yes | **Complete** |
| CORS | N/A | Yes | For the origins in `allowed_origins` |
| HTTP/2 | Yes | No | Not implemented |
| Streaming responses | Yes | Partial | `/stream/query` sends batches of a finished result |

---

## Known Incompatibilities

| Feature | Reason | Workaround |
|---------|--------|------------|
| `:db/fn` body language | Datomic fns are JVM Clojure; pg_mentat runs sandboxed mino | Port the body (same contract: `db` + args -> tx-data) |
| Peer mode | Architecture incompatible (embedded JVM) | Use mentatd HTTP API |
| Datomic Analytics | Proprietary | PostgreSQL analytics tools |
| Negative tempids | Not supported | Use string tempids |
| Peer cache | No equivalent | Application-layer caching |

---

## Migration from Datomic

Schema definitions transfer directly. Remove `#db/id` partition references:

```clojure
;; Datomic
[{:db/id #db/id[:db.part/db]
  :db/ident :person/name
  :db/valueType :db.type/string
  :db/cardinality :db.cardinality/one
  :db.install/_attribute :db.part/db}]

;; pg_mentat (same minus partition boilerplate)
[{:db/ident :person/name
  :db/valueType :db.type/string
  :db/cardinality :db.cardinality/one}]
```

Queries work unchanged. Transactions work unchanged. Pull patterns work unchanged.
