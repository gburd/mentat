# Datalog Query Language

pg_mentat implements the Datomic dialect of Datalog. Queries are written in EDN (Extensible Data Notation) and passed to `edn_q()` as text strings.

## Query Structure

A query has the general form:

```clojure
[:find <find-spec>
 :in <input-bindings>       ;; optional
 :with <with-vars>          ;; optional
 :rules <rules>             ;; optional
 :where <clauses>
 :order <variables>         ;; optional
 :limit <n> :offset <n>]    ;; optional
```

## Find Specifications

<!-- doc-sql
SELECT edn_t('[{:db/ident :person/name :db/valueType :db.type/string :db/cardinality :db.cardinality/one}
                {:db/ident :person/age :db/valueType :db.type/long :db/cardinality :db.cardinality/one}
                {:db/ident :person/email :db/valueType :db.type/string :db/cardinality :db.cardinality/one}
                {:db/ident :person/city :db/valueType :db.type/string :db/cardinality :db.cardinality/one}
                {:db/ident :person/parent :db/valueType :db.type/ref :db/cardinality :db.cardinality/many}]');
SELECT edn_t('[{:db/id 10001 :person/name "Alice" :person/age 30 :person/email "a@b.com" :person/city "NYC" :person/parent 10002}
                {:db/id 10002 :person/name "Bob" :person/age 55}]');
-->

The `:find` clause determines the shape of the result.  The answer is always under the key `"result"`.  A relation also has it under `"results"`, with the names of its `"columns"`.

### Relation (default)

Returns a collection of tuples (array of arrays):

```sql
SELECT edn_q('[:find ?name ?age
                      :where
                      [?e :person/name ?name]
                      [?e :person/age ?age]]', '{}');
-- Result: {"columns":["?name","?age"],"result":[["Alice",30],["Bob",25]],"results":[["Alice",30],["Bob",25]]}
```

### Collection

Returns a flat array of values (single variable, all matches):

```sql
SELECT edn_q('[:find [?name ...]
                      :where [?e :person/name ?name]]', '{}');
-- Result: {"result":["Alice","Bob","Carol"]}
```

### Tuple

Returns a single tuple (first match only):

```sql
SELECT edn_q('[:find [?name ?age]
                      :where
                      [?e :person/name ?name]
                      [?e :person/age ?age]]', '{}');
-- Result: {"result":["Alice",30]}
```

### Scalar

Returns a single value (first match, first variable):

```sql
SELECT edn_q('[:find ?name .
                      :where [?e :person/name ?name]]', '{}');
-- Result: {"result":"Alice"}
```

### Order, limit and offset

`:order` sorts by one or more variables, which need not be in the `:find`.  Values sort in their own type; where a variable has values of several types, they sort by type, with longs and doubles as one.

```sql
SELECT edn_q('[:find ?name :in ?n
                      :where [?e :person/name ?name] [?e :person/age ?age]
                      :order (desc ?age) ?name
                      :limit ?n :offset 1]', '{"inputs": [10]}');
```

A query with aggregates can be ordered by the plain variables of its `:find`.

## Values in results

| Value type | JSON |
|---|---|
| string | string |
| keyword | string with its colon, `":status/active"` |
| long, ref | number |
| double | number; `{"_t": "double", "v": "NaN"}`, `"Infinity"` or `"-Infinity"` for those three |
| boolean | `true` / `false` |
| instant | string, `"2024-01-15T10:30:00.000000Z"` (in a pull: microseconds since 1970) |
| uuid | string |
| bytes | string of hex digits |

A value keeps its type whatever it looks like: the string `"02134"` stays a string.  JSON itself can't tell some of these types apart.  With the option `"tagged": true` they are marked, in a query, in a pull inside a query, and in `edn_pull`:

| Value | With `"tagged": true` |
|---|---|
| instant | `{"_t": "inst", "v": 1705314600000000}` |
| uuid | `{"_t": "uuid", "v": "550e8400-..."}` |
| double | `{"_t": "double", "v": 2.5}` |
| bytes | `{"_t": "bytes", "v": "0a0b"}` |
| string that starts with `:` | `{"_t": "string", "v": ":not-a-keyword"}` |

Everything else stays plain, and the keys of a pull stay `":ns/attr"`.

## Where Clauses

### Basic Pattern

A pattern matches datoms against the EAV model:

```clojure
[?entity :attribute ?value]
[?entity :attribute "literal"]
[?entity :attribute]          ;; value ignored (existence check)
```

Each position can be a variable (`?x`), a literal, or blank (`_`).

```sql
SELECT edn_q('[:find ?e
                      :where
                      [?e :person/name "Alice"]]', '{}');
```

### Multiple Patterns (Implicit AND)

Multiple patterns in `:where` are joined -- a variable must unify across all patterns:

```sql
SELECT edn_q('[:find ?name ?email
                      :where
                      [?e :person/name ?name]
                      [?e :person/email ?email]]', '{}');
```

### NOT Clauses

Exclude results matching a pattern:

```clojure
[:find ?name
 :where
 [?e :person/name ?name]
 (not [?e :person/age 25])]
```

Compiles to `NOT EXISTS (subquery)`.

A variable that the rest of the query does not bind is the `not`'s own: `(not [?e :person/friend ?f])` keeps those without any friend.

### NOT-JOIN

`not-join` lists the variables it shares with the rest of the query.  Any other variable in it is its own, even if one outside has the same name:

```clojure
[:find ?name
 :where
 [?e :person/name ?name]
 (not-join [?e]
   [?e :person/retired true])]
```

### OR Clauses

Match any of several alternatives:

```clojure
[:find ?name
 :where
 [?e :person/name ?name]
 (or [?e :person/role "admin"]
     [?e :person/role "superuser"])]
```

A branch of several clauses is an `(and ...)`.  An `or` can hold a `not` or another `or`, and a query can have several.  An `or` can have any number of branches.

With a few branches, each combination of them becomes a query of its own, which gives PostgreSQL the most freedom.  With more than 16 combinations, an `or` becomes one table instead, if each of its branches binds all of the variables that the `or` shares with the rest of the query, with patterns or rules, and to values of the same type.  An `or` of predicates only becomes a condition.  Any other `or` stays written out: a query with several of those is refused with `:db.error/query-too-large` when they combine to more than 256 alternatives, or to more than PostgreSQL can plan in about 200 MB of memory.  To avoid that, repeat the pattern that binds the variable in each branch, or move the `or` into a rule:

```clojure
;; ?n comes from outside of the or
[?e :person/name ?n]
(or-join [?e ?n] (and [?e :person/age 30] [(!= ?n "Bob")]) ...)

;; each branch binds ?n by itself
(or-join [?e ?n] (and [?e :person/name ?n] [?e :person/age 30] [(!= ?n "Bob")]) ...)
```

`not`s can be up to 50 deep inside each other.  A query with only one `or` is never refused, so if its branches use outside variables, it can still need much memory to plan: about 2 GB with 100 branches beside 100 `not`s, and 5 GB beside 50 patterns with a variable or `_` as the attribute.

### OR-JOIN

`or-join` lists the variables it shares with the rest of the query, as `not-join` does:

```clojure
[:find ?name
 :where
 [?e :person/name ?name]
 (or-join [?e]
   [?e :person/active true]
   [?e :person/admin true])]
```

## Predicates

Predicates filter results using comparison operators. They appear in the `:where` clause with function-call syntax:

```clojure
[(> ?age 21)]
[(< ?price 100.0)]
[(<= ?start ?end)]
[(>= ?score 90)]
[(= ?status "active")]
[(!= ?role "banned")]
```

### Arithmetic

Arithmetic expressions bind their result to a variable:

```clojure
[:find ?name ?total
 :where
 [?e :person/name ?name]
 [?e :order/price ?price]
 [?e :order/quantity ?qty]
 [(* ?price ?qty) ?total]
 [(> ?total 1000)]]
```

Supported operators: `+`, `-`, `*`, `/`.  Two longs give a long, and `/` drops the remainder (Datomic gives a ratio); with a double the result is a double.  An argument that is no number is an error.

### String Predicates (Extension)

Every backend (pg_mentat, the embedded engine, DuckDB) extends Datomic's
predicate set with pattern matching and Clojure's string tests:

```clojure
[(like ?name "Ali%")]               ; case-sensitive; % any run, _ one character
[(ilike ?email "%@EXAMPLE.COM")]    ; case-insensitive
[(like ?code "50\\%")]             ; \ escapes % and _
[(starts-with? ?name "Al")]
[(ends-with? ?file ".edn")]
[(includes? ?title ?word)]
```

The first argument is a string value (a keyword value matches on its text
without the leading `:`, e.g. `"k/alpha"`). Where its type is not known in
advance, as for `?v` in `[?e ?a ?v]`, only strings match; on pg_mentat add
`[(type ?v :db.type/keyword)]` to match the keywords instead. The second is a string: a
constant or a bound variable. On the embedded engine and DuckDB a `like` /
`ilike` pattern must be a constant or an `:in` value. On the embedded engine
`ilike` folds ASCII letters only (`"É"` does not match `"é"`); PostgreSQL and
DuckDB fold all of Unicode.

### Type Safety

Two values compare if they are

- both numbers (long or double): by value, so `5` equals `5.0`;
- an entity id and a number, where the variable is known to be an entity (`?e`, or the value of a ref attribute);
- both strings or keywords;
- of the same type.

Any other comparison is false, for every operator.  So `!=` is not the complement of `=` across types: where `?v` can be a long or a string, `[(!= ?v "c")]` keeps the strings other than `"c"` and drops all longs, and `[(!= ?v 5)]` drops all strings.  To keep them, leave out what you don't want with a `not`: `(not [(= ?v "c")])`.

A keyword compares with a string by its text, which has no colon.  `[(= ?k "status/active")]` matches the keyword `:status/active`; `[(= ?k ":status/active")]` never does.  `<`, `>`, `<=` and `>=` order by the same text.  To compare with a keyword, write it as one: `[(= ?k :status/active)]`.

This holds too when the type is not known in advance, as for `?v` in `[?e ?a ?v]`, except that a ref among such values compares only with other entities.  (Before 1.23.0 such a value was compared with a string as text, so `[(= ?v "5")]` matched the long 5, and an incompatible comparison on a typed attribute was an SQL error.)  `[(type ?v :db.type/long)]` keeps only the values of one type.  A join is stricter than a comparison: a variable in two patterns has the same value in both, and `5` and `5.0` are two values.

## Query Functions

### ground

Bind a constant value to a variable:

```clojure
[:find ?name
 :where
 [(ground 42) ?answer]
 [?e :person/age ?answer]
 [?e :person/name ?name]]
```

### get-else

Return a default value when an attribute is missing:

```clojure
[:find ?name ?age
 :where
 [?e :person/name ?name]
 [(get-else $ ?e :person/age 0) ?age]]
```

Compiles to a correlated `COALESCE((SELECT v ... WHERE e = ?e AND a = :attr), default)`,
so it works with any number of patterns. As in Datomic, it is an error on a
cardinality-many attribute. As-of and since queries read the value at that
basis. The result can be projected, ordered, aggregated, and used in
predicates, arithmetic and `not` (`[(get-else $ ?e :a 0) ?x] [(> ?x 1)]`). The
default can be of another type than the attribute. The embedded SQLite and
DuckDB backends support get-else and missing? too (1.17.0).

### missing?

Test that an entity lacks an attribute:

```clojure
[:find ?name
 :where
 [?e :person/name ?name]
 [(missing? $ ?e :person/email)]]
```

Compiles to `NOT EXISTS` subquery.

## Aggregates

Aggregate functions wrap find variables:

```clojure
[:find (count ?e) .
 :where [?e :person/name]]

[:find ?dept (avg ?salary) (max ?salary)
 :where
 [?e :person/department ?dept]
 [?e :person/salary ?salary]]
```

### Supported Aggregates

| Aggregate | Description |
|-----------|-------------|
| `(count ?x)` | Number of different tuples (see [With Clause](#with-clause)) |
| `(count-distinct ?x)` | Number of different values |
| `(distinct ?x)` | List of the different values |
| `(sum ?x)` | Sum of numeric values |
| `(avg ?x)` | Average of numeric values |
| `(min ?x)`, `(max ?x)` | Smallest, largest value; a double if `?x` can be a long or a double |
| `(min N ?x)`, `(max N ?x)` | List of the N smallest, or N largest, largest first |
| `(sample N ?x)` | List of up to N different values, picked at random |

Non-aggregated variables in the find spec become the `GROUP BY` columns automatically.

A relation has its rows in a list, also when its only element is an aggregate: `[:find (count ?e) :where ...]` returns `[[5]]`.  For the bare number use a scalar find, `[:find (count ?e) . :where ...]`.  (Before 1.23.0 both returned `5`.)

A double holds integers exactly up to 2^53.  Where `?x` can be a long or a double and longs may be larger, use `(max 1 ?x)` or `(min 1 ?x)`: they return a list with the value as it is stored.

Over no rows, `count` and `count-distinct` return 0 and the other aggregates return nothing: a scalar or tuple find gives nil, a collection or relation find gives no values.

## Rules

Rules are named, reusable query fragments.  Define them in the `:rules` section of the query, each as a vector of a head and its clauses.  (Datomic passes rules as an input, `:in $ %`; that form is not supported.)

### Basic Rules

```sql
SELECT edn_q('[:find ?name
               :rules [[(adult ?p) [?p :person/age ?age] [(>= ?age 18)]]]
               :where (adult ?e) [?e :person/name ?name]]', '{}');
```

A rule's clauses can be anything that `:where` allows, `or`, `not` and other rules included.  Its variables are its own.

### Recursive Rules

Rules can reference themselves for graph traversal:

```sql
-- Find all ancestors (transitive parent-of)
SELECT edn_q('[:find ?ancestor
               :in ?person
               :rules [[(ancestor ?p ?a) [?p :person/parent ?a]]
                       [(ancestor ?p ?a) [?p :person/parent ?mid] (ancestor ?mid ?a)]]
               :where (ancestor ?person ?ancestor)]',
             '{"inputs": [10001]}');
```

Recursive rules compile to PostgreSQL `WITH RECURSIVE`.  They end when a round finds no new rows, so a cycle in the data is no problem, and there is no limit on the depth.  A rule that computes new values for ever, such as `[(n ?y) (n ?x) [(+ ?x 1) ?y]]`, is stopped by [`mentat.query_timeout_ms`](configuration.md#mentatquery_timeout_ms).

A clause can call its own rule once, and not inside a `not`.  Two rules that call each other are not supported: write them as one.  Each of these is an error that says so.

### Multi-head Rules

Multiple rule definitions with the same name act as alternatives (logical OR):

```clojure
:rules [[(related ?a ?b) [?a :person/friends ?b]]
        [(related ?a ?b) [?a :person/colleagues ?b]]]
```

### Rule heads take variables only

As in Datomic, every argument of a rule head is a variable. A constant in the
head, such as `[(isa ?e :role/dev) [?e :person/role :role/dev]]`, is rejected
with `:db.error/invalid-rule`. To match a constant, bind a variable in the head
and pass the constant where the rule is invoked:

```clojure
[:find ?e
 :rules [[(isa ?e ?r) [?e :person/role ?r]]]
 :where (isa ?e :role/dev)]
```

A rule invocation takes variables and constants (numbers, strings, keywords,
booleans, instants, uuids).

## Input Bindings

The `:in` clause declares external parameters.  `"inputs"` has one value for each binding form, in order.  `$`, the database, can be written but takes no value: a query with `:in $ ?min-age` has one input.  It can have another name, `:in $people` with `[$people ?e :person/name ?n]`.  A query reads one database, so patterns that name a source are an error if `:in` declares two.

### Passing each type

A plain JSON value takes the type of the place where its variable is used:

| Type of the place | Plain JSON | Tagged |
|---|---|---|
| string | `"Alice"` | `{"_t": "string", "v": ":starts-with-a-colon"}` |
| keyword | `":status/active"` | `{"_t": "keyword", "v": ":status/active"}` |
| long | `42` | |
| double | `2.5`, `2` | `{"_t": "double", "v": 2.5}`; `"NaN"`, `"Infinity"`, `"-Infinity"` |
| boolean | `true` | |
| instant | `"2024-01-15T10:30:00Z"`, `"2024-01-15"`, or microseconds since 1970 | `{"_t": "inst", "v": 1705314600000000}` |
| uuid | `"550e8400-e29b-41d4-a716-446655440000"` | `{"_t": "uuid", "v": "550e8400-..."}` |
| bytes | `"0a0b"` (hex) | `{"_t": "bytes", "v": "0a0b"}` |
| entity: `?e`, an attribute, a ref value, a transaction | an entity id, an ident `":person/name"`, or a lookup ref `[":person/email", "a@example.com"]` | |

A variable can also stand in a place that takes a value of any type, such as `?v` in `[?e ?a ?v]`.  There its value has the type that the variable's other places in the same list of clauses give it, whatever their order.  For the values of a collection, tuple, or relation, a comparison such as `[(< ?v ?t)]` is such a place too; for a single value it isn't.  Without any, it has the type JSON gives it: a number is a long, so an entity id finds no refs.  Say that it is one for that: `[?e ?a ?v] [(type ?v :db.type/ref)]`.

A plain string that starts with `:` is a keyword, everywhere.  To pass such a string as a string, tag it.  A tagged value has the type of its tag and matches no value of another type.  The tags are those of results with `"tagged": true`, so a result can be passed on as it is, with one exception: a ref comes back as a plain number, and in a place for a value of any type that is a long (see above).  They work in every binding form.

A value that can't have the type of its place, such as `"abc"` for a long, matches nothing.  A tag that doesn't exist or doesn't fit its value is an error, and so is a lookup ref on an attribute that is not `:db/unique`.

### Scalar Binding

```clojure
[:find ?name
 :in $ ?min-age
 :where
 [?e :person/name ?name]
 [?e :person/age ?age]
 [(>= ?age ?min-age)]]
```

```sql
SELECT edn_q(
  '[:find ?name :in $ ?min-age :where [?e :person/name ?name] [?e :person/age ?age] [(>= ?age ?min-age)]]',
  '{"inputs": [21]}'
);
```

### Collection Binding

Match against a set of values.  An empty one matches nothing.

```clojure
[:find ?name
 :in $ [?city ...]
 :where
 [?e :person/name ?name]
 [?e :person/city ?city]]
```

```sql
SELECT edn_q(
  '[:find ?name :in $ [?city ...] :where [?e :person/name ?name] [?e :person/city ?city]]',
  '{"inputs": [["NYC", "SF", "LA"]]}'
);
```

Compiles to `= ANY (...)` or a join with the values.  `[?attr ...]` with a list of idents works in the attribute place.

### Tuple Binding

Bind multiple variables at once, `{"inputs": [["Alice", "Smith"]]}`:

```clojure
[:find ?name
 :in $ [?first ?last]
 :where
 [?e :person/first-name ?first]
 [?e :person/last-name ?last]
 [?e :person/name ?name]]
```

### Relation Binding

Pass a table of values:

```clojure
[:find ?name ?score
 :in $ [[?name ?score]]
 :where
 [?e :person/name ?name]
 [(> ?score 80)]]
```

```sql
SELECT edn_q(
  '[:find ?name ?score :in $ [[?name ?score]] :where [?e :person/name ?name] [(> ?score 80)]]',
  '{"inputs": [[["Alice", 95], ["Bob", 72], ["Carol", 88]]]}'
);
```

A query can have several relations; those that share a variable are joined on it.

## With Clause

The `:with` clause includes variables in grouping without including them in results. This prevents unwanted deduplication:

```clojure
[:find (count ?name) .
 :with ?e
 :where [?e :person/name ?name]]
```

Without `:with ?e`, duplicate names would be counted once. With it, each entity contributes separately.

## Query Options

Options are passed in the JSON `inputs` parameter:

| Key | Type | Description |
|-----|------|-------------|
| `"inputs"` | array | One value for each binding form in `:in` (none for `$`) |
| `"asOf"` | integer | The database as of this transaction: values retracted at or before it are hidden |
| `"since"` | integer | The current datoms transacted after this transaction (Datomic's `since`); a history pattern `[?e ?a ?v ?tx ?added]` sees every datom after it, retractions too |
| `"history"` | boolean | Every pattern reads the log, assertions and retractions |
| `"limit"` | integer | Maximum result rows; overrides `:limit` |
| `"offset"` | integer | Skip this many result rows; overrides `:offset` |
| `"tagged"` | boolean | Mark the type of values in the result: see [Values in results](#values-in-results) |

`asOf` and `since` may be combined.

```sql
SELECT edn_q(
  '[:find ?name :where [?e :person/name ?name]]',
  '{"asOf": 1000, "limit": 10}'
);
```
