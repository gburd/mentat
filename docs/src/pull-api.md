# Pull API

The Pull API provides a declarative way to retrieve structured data from entities. Instead of writing Datalog queries, you specify a pattern describing which attributes to retrieve and how to navigate references.

## Basic Usage

<!-- doc-sql
SELECT edn_t('[{:db/ident :person/name :db/valueType :db.type/string :db/cardinality :db.cardinality/one}
                {:db/ident :person/age :db/valueType :db.type/long :db/cardinality :db.cardinality/one}
                {:db/ident :person/friends :db/valueType :db.type/ref :db/cardinality :db.cardinality/many}
                {:db/ident :person/manager :db/valueType :db.type/ref :db/cardinality :db.cardinality/one}]');
SELECT edn_t('[{:db/id 10001 :person/name "Alice" :person/age 30 :person/friends 10002}
                {:db/id 10002 :person/name "Bob" :person/age 25 :person/manager 10001}]');
-->

```sql
-- Pull specific attributes
SELECT edn_pull('[:person/name :person/age]', 10001);
-- {":person/name": "Alice", ":person/age": 30}

-- Pull all attributes
SELECT edn_pull('[*]', 10001);
-- {":db/id": 10001, ":person/name": "Alice", ":person/age": 30, ":person/email": ["a@b.com"]}
```

## Pattern Syntax

A pull pattern is an EDN vector containing attribute specs:

```clojure
[<attr-spec> ...]
```

Where each `<attr-spec>` can be:

| Form | Description |
|------|-------------|
| `:keyword` | Simple attribute |
| `[*]` | Wildcard (all attributes) |
| `{:ref-attr <sub-pattern>}` | Map spec (navigate ref) |
| `{:ref-attr N}` | Bounded recursion (N levels deep) |
| `{:ref-attr ...}` | Unbounded recursion (with cycle detection) |
| `:ns/_ref-attr` | Reverse reference lookup |
| `(:attr :as "name")` | Rename in output |
| `(:attr :default value)`, `(default :attr value)` | Default for missing attribute |
| `(:attr :limit N)`, `(limit :attr N)` | Limit cardinality-many results |

The options can be combined, `(:attr :as "name" :limit 5)`, and can be given to the attribute of a map spec, `{(:ref-attr :limit 5) [...]}`.

## Attribute Selection

### Simple Attributes

```sql
SELECT edn_pull('[:person/name :person/age :person/email]', 10001);
```

Returns only the specified attributes, and the entity's `:db/id`.  Missing attributes are omitted from the result.

### Wildcard

```sql
SELECT edn_pull('[*]', 10001);
```

Returns all attributes for the entity, including `:db/id`. Reference attributes return entity IDs (not expanded).

### Wildcard with Overrides

Combine wildcard with specific navigation for refs:

```sql
SELECT edn_pull('[* {:person/friends [:person/name]}]', 10001);
```

## Reference Navigation

### Forward References (Map Specs)

Navigate a reference attribute and pull sub-attributes from the referenced entity:

```sql
SELECT edn_pull(
  '[{:person/friends [:person/name :person/age]}]',
  10001
);
-- {":person/friends": [{":person/name": "Bob", ":person/age": 25}]}
```

Map specs can be nested arbitrarily deep:

```sql
SELECT edn_pull(
  '[{:person/friends [:person/name {:person/friends [:person/name]}]}]',
  10001
);
```

### Reverse References

Use the `_` prefix on a reference attribute to find entities that reference the target entity:

```sql
-- Find who has entity 10001 as a friend
SELECT edn_pull('[:person/name :person/_friends]', 10001);
-- {":person/name": "Alice", ":person/_friends": [{":db/id": 10002}]}
```

Reverse references can also use map specs:

```sql
SELECT edn_pull('[{:person/_friends [:person/name]}]', 10001);
```

## Recursion

### Unbounded Recursion

Use `...` to traverse a reference attribute to arbitrary depth.  Each entity on the way is pulled with the pattern that the recursion stands in, here `[:person/name {:person/manager ...}]`: only the attributes that you name are returned.

```sql
SELECT edn_pull(
  '[:person/name {:person/manager ...}]',
  10001
);
-- Returns the names of the full management chain up to the root
```

A recursion that goes deeper than [`mentat.max_recursion_depth`](configuration.md#mentatmax_recursion_depth) (default 100) is an error.

(Before 1.23.0 a recursion returned every attribute of the entities below the first, and stopped at 100 levels without notice.)

### Bounded Recursion

Specify a maximum depth as an integer, counted from where the recursion stands:

```sql
SELECT edn_pull(
  '[:person/name {:person/friends 2}]',
  10001
);
-- Navigates friends-of-friends (2 levels) then stops
```

### Cycle Detection

When traversing cyclic graphs (e.g., mutual friendships), an entity is not expanded again below itself. Such a reference appears as `{:db/id <id>}` without further expansion.

## Modifiers

They apply to the attribute they are given to, so one attribute can appear several times under different names.

### Default Values

Provide a fallback value when an attribute is missing:

```sql
SELECT edn_pull(
  '[(:person/nickname :default "N/A") :person/name]',
  10001
);
-- {":person/nickname": "N/A", ":person/name": "Alice"}
```

### Rename (`:as`)

Rename an attribute in the output.  The name is a string, or a keyword, which keeps its colon:

```sql
SELECT edn_pull(
  '[(:person/name :as "name") (:person/age :as :years)]',
  10001
);
-- {":db/id": 10001, "name": "Alice", ":years": 30}
```

### Limit

Cap the number of values returned for cardinality-many attributes.  Without a limit it is 1000; `:limit nil` returns all, and so does `*`.  The values come in order.

```sql
SELECT edn_pull(
  '[(:person/email :limit 3)]',
  10001
);
-- Returns at most 3 email addresses
```

## Component Auto-Expansion

Attributes marked with `:db/isComponent true` in the schema are automatically expanded (pulled recursively) without needing an explicit map spec:

```sql
-- If :order/line-items is a component attribute:
SELECT edn_pull('[*]', 20001);
-- Line items are fully expanded, not just entity IDs
```

## Pull Many

Pull the same pattern for multiple entities:

```sql
SELECT mentat_pull_many(
  '[:person/name :person/age]',
  ARRAY[10001, 10002, 10003]
);
-- [{":person/name":"Alice",":person/age":30}, {":person/name":"Bob",":person/age":25}, ...]
```

The results are in the order of the ids, and an id given twice has two.  An entity that does not exist returns only its id, `{":db/id": 999}`.

## Pull in Queries

A `:find` can pull each entity it finds:

```sql
SELECT edn_q('[:find (pull ?e [:person/name {:person/friends [:person/name]}])
               :where [?e :person/age ?a] [(> ?a 21)]
               :limit 10]', '{}')->'result';
```

Each entity gives one row, and only the entities of the result are pulled.  A pattern in a `:find` has attributes, `*`, reverse attributes, map specs and `:attr :as :name`; for recursion and the other options, find the ids first and pass them to `mentat_pull_many`:

```sql
SELECT mentat_pull_many(
  '[:person/name {:person/manager ...}]',
  ARRAY(SELECT jsonb_array_elements_text(
    edn_q('[:find [?e ...] :where [?e :person/age ?a] [(> ?a 21)]]', '{}')->'result')::bigint)
);
```

## Options

`edn_pull(pattern, id, options)` and `pull(store, pattern, id, options)` take `"asOf"` and `"since"`, to pull a [past state](time-travel.md#pull-with-as-of), and `"tagged"`.  A pull returns an instant as microseconds since 1970 and a uuid as a string; with `"tagged": true` they are [marked with their type](datalog.md#values-in-results):

```sql
SELECT edn_pull('[:person/name :person/born]', 10001, '{"tagged": true}');
-- {":db/id": 10001, ":person/name": "Alice", ":person/born": {"_t": "inst", "v": 638928000000000}}
```

## Performance Considerations

- **Wildcard** queries scan all nine type tables for the entity -- use specific attributes when you know what you need.
- **Pulls are read level by level.**  Each level of the pattern takes a few SQL queries, whatever the number of entities, so `mentat_pull_many` and a pull in a `:find` cost far less than `edn_pull` in a loop.
- **Reverse references on a historical basis (embedded SQLite and DuckDB).**
  On the current basis and under `since`, a reverse lookup (`:ns/_ref`) uses
  the value index on `datoms` (since 1.18.0; before, it searched every datom
  of the attribute). As of T it reads the transaction log, whose index is
  ordered by attribute then entity, so each pulled entity's lookup searches
  every log row of that ref attribute: about 10 ms per entity for a
  200,000-row attribute on SQLite. A covering `(a, v, e, tx, added)` index
  on the log would make it 0.1 ms, but would add about 26 bytes per ref log
  row (12% on a measured store), so mentat does not create one. pg_mentat
  indexes the log by value (`idx_datoms_ref_new_vaet`) and is not affected.
