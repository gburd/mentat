# Changelog

All notable changes to mentat (the embedded SQLite store and the `pg_mentat`
PostgreSQL extension, which share one front-end) are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and the project follows [Semantic Versioning](https://semver.org/).

## [1.23.0] - security fixes, correct history, and right answers from every engine

This release fixes what a review of the whole project found.  Several of the
security problems affect the released PostgreSQL packages, so update soon.

### Upgrading

The manual has the details: [Upgrading to 1.23.0](docs/src/operations.md#10-upgrading-to-1230).

- pg_mentat: in this order, no write fails.  Install the package, reconnect every
  session (or restart the server if pg_mentat is in `shared_preload_libraries`),
  run `ALTER EXTENSION pg_mentat UPDATE` in a new session, then
  `SELECT mentat.restore_triggers()` if you have subscriptions or `on_write` views,
  and the statements under
  [Statistics after the update](docs/src/operations.md#statistics-after-the-update).
  A session that still has the old library after that can read, but its writes fail
  until it reconnects.
- Subscriptions and `on_write` views whose query is an error now make every write to
  their store fail as soon as the new library is loaded.  The manual has a query that
  finds them before you reconnect.
- If you come from 1.18.0 or earlier and ever used `mentat_excise`, stop the writers
  from before you install the package until the update is done.  The update also
  deletes what the old `mentat_excise` left behind.  Read
  [what it deletes and keeps](docs/src/operations.md#entities-excised-before-1190) first.
- Read the WARNINGs of the update.  They name views and indexes that used functions of
  other roles, and entities that need a look.
- There is no way back to 1.22.0 except a backup.  Replicas that read `mentat.edn`
  columns need the new library before the primary writes with it.
- mentatd: update the extension first.  mentatd 1.23 refuses to work with an older one.
- Docker: the image of the root `Dockerfile` needs `POSTGRES_PASSWORD` now.  A data
  directory that the old image made still lets everybody in: change `trust` to
  `scram-sha-256` in the last line of its `pg_hba.conf`, and set a password.
- Rust: code that uses `Store::sqlite_ref`, `sqlite_mut`, or `dismantle` moves to
  rusqlite 0.44.  See "Rust API" below.

The PostgreSQL minimums of 1.21.0 (the November 2026 minor releases) still apply.

### Security

PostgreSQL, released packages included:

- pg_mentat's SQL called PostgreSQL's functions and operators without their schema.  A
  role that may create objects in a schema on a caller's `search_path` could add one
  that fits better, and whoever used mentat ran it with their own rights, a superuser
  included.  In databases from before PostgreSQL 15 every role may do that in `public`.
  All SQL names the schema now, and the update takes such functions out of existing
  views and indexes and names them.  Run `REVOKE CREATE ON SCHEMA public FROM PUBLIC;`
  in each database, now and not only until you update: the statements you type yourself
  can still meet such a function.
- `mentat.retract_entity()`, `mentat.batch()`, and `mentat.jsonb_to_edn()` could turn a
  stored or given string into transaction data, which then ran with the caller's rights.
- A query that computes a variable from itself, such as `[(+ ?w 1) ?w]`, ran for ever.
  A chain of functions that each use the one before twice doubled the SQL with every
  step.  Reading a number with 4 million digits took 40 s.  No timeout, cancel, or
  `pg_terminate_backend` stopped any of these.  Numbers have at most 10,000 characters
  now.
- `edn_pretty` of a very long list overflowed the stack, which restarts the server.
- `mentat.create_turbovec_index()` put its `ops` argument into DDL as given.
- `mentat_excise` could miss what an open transaction was writing on the entity and
  still report success.  It waits for the store's open transactions now.  The manual
  has a query for [excised entities that still have data](docs/src/operations.md#excised-entities-that-the-log-still-has).

Scripts and transaction functions (the SQLite and DuckDB extensions, Rust with the `mino`
feature, and pg_mentat built with `--features script`; the released PostgreSQL packages
have no scripts):

- A string argument of a transaction function could run as code.
- `(mentat.store/open "<path>")` opened any mentat store that the process could read, and
  created missing files, also from a transaction function during an ordinary `edn_t`.
- A lookup ref by an attribute that isn't unique, or with a variable as its value, named
  an entity that the writer couldn't name.
- One call could run and allocate without regard to the step, memory, and time limits:
  big integers, data with shared structure, large sets, regexes.
- Ending a session in the middle of a script restarted the PostgreSQL server.  Deeply
  nested data and some regexes crashed the process.

mentatd and Docker:

- `/ws` needs the API key, like every other route.
- Requests with an `Origin` header are refused unless `allowed_origins` lists the origin,
  so a web page can't use a visitor's mentatd.
- `sslmode` and `sslrootcert` in the connection string work.  mentatd always connected
  in clear text.
- The log no longer shows a password given as `password=...`.
- Everybody who reached port 5432 of the root `Dockerfile`'s image was superuser,
  whatever `POSTGRES_PASSWORD` said.  The Compose file opened PostgreSQL, Prometheus,
  Grafana, and the exporter to the network with default passwords.  It binds them to
  127.0.0.1 now (`PG_BIND`, `MENTATD_BIND`, and `MONITORING_BIND` change that).

All: serde_json 1.0.158 (RUSTSEC-2026-0649, -0650, and -0659).

### Fixed: SQLite gave wrong results with more than ten texts or keywords

In 0.14.0 to 1.22.0, a query of the SQLite engine, its extension, the CLI, or the C API
with eleven or more such values could miss rows, or pair values that don't belong
together, without an error.

Count the values written in the query and those given as `:in` inputs together.  Each
different text, uuid, and `#bytes` value counts once, also the patterns of `like` and the
words of `fulltext`.  A keyword counts every time it is used as a value.  Numbers,
booleans, instants, and entity ids never count.  Typical cases are pairs of texts
(`:in [[?first ?last]]`), and a list of ten texts plus one more.  A single list
(`:in [?name ...]`) and no other text was right.

Stored data isn't changed by the bug, but a program that transacts what it has queried can
have written wrong values.  In older releases, split the query.  PostgreSQL and DuckDB
aren't affected.

### Fixed: PostgreSQL, transactions and history

- Transaction ids follow the order of the changes to each fact.  Two sessions that took
  turns on one value could log them the wrong way round, so `asOf` showed replaced
  values (#412).  The new `mentat.repair_tx_order()` repairs such history.
- A transaction reads what it decides by under its locks: lookup refs, upserts, and the
  values that `:db/retractEntity` retracts.  One that calls a transaction function has
  the store to itself, so no update is lost (#410).
- `mentat.rebuild_current_projection` and `mentat.verify_current_projection` read the
  store they are given, not always the default one.  The rebuild changes only what the
  log proves, and names what it deletes and what it can't settle.
- The update from 1.18.0 or earlier cleans up after old excisions only where the store's
  own rows prove one.  It went by the store's name and could delete idents of another
  store.  It also gets in beside clients that write without a pause.
- `subscribe()` refuses a query that fails.  One bad subscription stopped every write to
  the store.  Errors of a write name the subscription or view that caused them.
- `mentat_excise`, the rebuild, and the repair notify subscriptions and refresh
  `on_write` views.  A listener no longer misses a result that equals an earlier one.
- Two `on_write` views whose names differ only in case, or after 40 characters, shared
  one trigger.
- Malformed transaction data is an error.  Lists, scalars, extra arguments, and
  `[:any-ns/add ...]` were skipped or misread, with success reported.
- Retracting part of an attribute's definition is an error (#361).
- Transaction reports are valid JSON for NaN, infinities, control characters, and quotes.
- NaN, and 0.0 beside -0.0, no longer fail with "ON CONFLICT DO UPDATE command cannot
  affect row a second time".  A value too large to store names its attribute.
- `mentat.edn` keeps strings with quotes and backslashes.  A backslash made the row
  unreadable, and with it every scan and `pg_dump` of the table.  Old rows that can be
  read in two ways are found by `mentat.edn_is_uncertain()`; see
  [the type's manual](crates/pg/pg_mentat/docs/EDN_TYPE.md).
- `=` and `<>` work on `mentat.edn` whatever the `search_path` is.
- Exports (`mentat.export_*`) can be imported again.
- Subscriptions and `on_write` views work on PostgreSQL 13.

### Fixed: PostgreSQL, queries and pulls

- Values keep their type.  The string "02134" came back as the number 2134.
- Wrong or missing rows, or SQL errors, with functions, `ground`, and inputs beside an
  `or`; nested `or` and `not`; variables that a `not-join` or `or-join` doesn't list;
  names such as `?x-1` in a function; rules with several recursive clauses; arithmetic
  on doubles.
- Inputs take the type of the place they are used in, in every form of `:in`.  Uuids,
  instants, keywords, and booleans matched nothing, or everything, in some forms.
- Pulls: reverse attributes in `mentat_pull_many`, `:limit`, an entity given twice, and
  components below the first level.
- `mentat.query_timeout_ms` stops queries and pulls.  It had no effect.
- Queries on data that is newer than the last `ANALYZE`, or was never analyzed, no longer
  take minutes: of 266 kinds of query, 50 that didn't end within 10 s on such data do now.
- Autovacuum analyzes small stores.  It waited for 10,000 changes of a table of current
  values, and 50,000 of one of the history, so PostgreSQL planned queries on small ones
  by guesswork.  The update changes that for the default store; for named stores, run
  the statements under "Statistics after the update" in the manual.
- `mentat_index_health()`, `mentat_storage_stats()`, and `mentat_slow_queries()` failed or
  left rows out.
- The short names (`mentat.q`, `mentat.t`, ...) work when the extension isn't in `public`,
  and the pg_partman helpers when pg_partman isn't in `partman`.

### Fixed: SQLite and DuckDB engines

- A map that upserts keeps all its identity values.  `{:p/name "ann" :p/email "a@x"}` on
  an existing "ann" lost the email without an error.
- Two maps that share a new identity value are one entity.  Moving an ident to another
  entity in one transaction works (#421).
- A failed `transact` inside an `InProgress` leaves nothing behind, and
  `rollback_savepoint` also undoes the schema, ids, and cached values.  Half of a failed
  transaction could be committed.
- Attribute caches follow retractions, replaced values, and schema changes (#377).
- Opening another application's SQLite file is refused.  It got mentat's tables.
- C API: a path that isn't UTF-8 fails.  It opened an in-memory store, whose data was lost.
- Values of different types are different, also when the attribute is a variable.  Fulltext
  values can be read and searched in the past (#370, #372).  `or`, `not`, `not-join`, and
  `or-join` give the right rows in many cases where they didn't (#401 among them).
- Rules keep their variables apart from those of the query and of other rules.
- `ground` and `get-else` take negative integers.  A count over no rows is 0.
- Instants before 1970 with a fraction of a second are read correctly.
- CLI: `--query`, `--transact`, and `--import` work.  Only the short forms did.  A failed
  command gives exit code 1.
- DuckDB compares longs and doubles exactly.

### Fixed: all engines

- A double with 16 or 17 digits that came as JSON could lose its last digit, about one in
  ten.  A query given one as an input found nothing, and mentatd could store the wrong
  value.
- Malformed numbers, `#bytes`, and `:a/_` are errors with a position.  They ended the CLI.
- Scripts: a stored string that starts with `:` stays a string, so a transaction function
  that keeps names unique no longer accepts `":bob"` twice.  Instants keep their
  microseconds.  `re-seq` steps over whole characters, and repeated groups in regexes
  give the groups that the pattern asks for.

### Fixed: mentatd

- Query arguments, `:with`, `:tx-range`, `:datoms`, limits, offsets, timeouts, and every
  form of `:find` work, for every value type in EDN and Transit.
- An error of a request no longer says "Database unavailable", and 51 of them no longer
  lock everybody out.
- Results aren't up to five minutes old any more: the result cache is gone.
- `/health` says 503 when PostgreSQL is down or pg_mentat is missing or too old.
- Compose: mentatd was always "unhealthy", so Prometheus and Grafana never started.

### Changed: what a query or transaction answers

- A string never equals a number, also where a value can have any type, in all engines.
  `!=` drops values of other types too.
- PostgreSQL: `[:find (count ?e) :where ...]` without a dot returns `[[5]]`, not `5`, as
  other relations do.  `[:find (count ?e) . :where ...]` still returns `5`.
- PostgreSQL: mistakes that passed unnoticed are errors: an unknown attribute in any
  clause, a lookup ref by an attribute that isn't unique, an unbound variable in a
  `not-join`, arithmetic on a string, a source that `:in` doesn't declare, and `:order` by
  a variable that isn't in the `:find` of an aggregate query.
- PostgreSQL: NaN and the infinities in results are `{"_t": "double", "v": "NaN"}`.  They
  were null.  In `tx-data` of a report, bytes and strings that start with `:` are tagged
  like that too.
- PostgreSQL: a pull deeper than `mentat.max_recursion_depth` (100) is an error, and
  `{:p/boss ...}` returns only the attributes that its pattern names.
- PostgreSQL: a query whose `or`s combine to more than 256 alternatives is refused.
- PostgreSQL: with `asOf` or `since`, `fulltext`, `fuzzy-match`, and `similar-to` search the
  values of that time.  `bm25-match`, `vector-near`, `turbovec-near`, and the `geom-`
  functions are an error there.
- A lookup ref by an attribute that isn't unique is `:db.error/lookup-ref-requires-unique`
  everywhere.
- In EDN, a number, name, or boolean has to end before the next value starts.  `[018]` and
  `[1_000]` were read as two values each.  Printed EDN has escaped strings, and `5.0`
  where it had `5`.
- SQLite and DuckDB: NaN is refused.  A file that isn't a mentat store is refused, and so
  are stores of Mozilla Mentat 0.10 or older (#272).
- Exports name entities by tempids, so importing one into its own store makes new entities
  unless they have an ident or a unique attribute.

### Changed: PostgreSQL writers, subscriptions, and roles

- A transaction notifies a subscription only if it changed an attribute that the query
  reads.  A trigger of your own that writes to the `datoms_<type>_new` or `current_<type>`
  tables no longer notifies: let it run `DELETE FROM mentat.datoms WHERE false` after that.
- A write fails if the query of a subscription it changes takes longer than
  `mentat.query_timeout_ms` (30 s).
- Transactions of several calls can deadlock (SQLSTATE 40P01) where they didn't: a
  transaction function or an excision after a write, for example.  Do these first, and
  retry on 40P01.  `edn_t` no longer claims to retry by itself.
- A role that excises, rebuilds, or repairs needs more privileges; see
  [multi-tenancy](docs/src/multi-tenancy.md).
- A negative entity id is an error in an assertion.  Giving one assertion twice is one
  datom.

### Changed: scripts

- The SQLite extension and `ScriptInterpreter::with_default_path` open only the store they
  were started with, and new in-memory ones.  `ScriptInterpreter::new()` opens in-memory
  stores only.  A transaction function opens only its own store, and can't transact.
- A regex that could take too much time or memory is refused.  Steps count native work, so
  `mentat.script_max_steps` bounds the time of a script, one to three seconds by default.
- PostgreSQL: a script gets `#inst` and `#uuid` values, not text or microseconds.

### Changed: mentatd

- `:create-db`, `:delete-db`, and `:list-dbs` work on stores of the connected database, no
  longer on PostgreSQL databases.
- Unknown settings in `mentatd.toml` are errors.  The settings of the result cache give a
  warning.
- `:db-id` outside queries and pulls is refused, and so is a key that no operation takes,
  such as `:db-name` beside `:op`, a `:db-name` of `nil`, and a `:connection-id` that
  mentatd didn't make.  A write with one went to the default store.
- A name from a pull's `:as` that EDN can't read as a keyword, such as `é` or `a:b`, is a
  string in the result.
- `:pull-many` has one time limit for all its entities.  SIGTERM stops mentatd.

### Faster and slower

- A transaction takes time in line with its size: 8,000 maps in 0.6 s, which took 4.5 to
  7.2 s on PostgreSQL; 100,000 datoms in 0.5 s, which took 7 s on SQLite.
- PostgreSQL: a one-datom transaction takes 1.7 ms with 200,000 idents (106 ms before), and
  a find-pull of 1,000 entities 8 ms (642 ms).
- SQLite: fulltext no longer reads all texts.  At 10,000 texts a search takes 0.4 ms (836 ms
  before).  Stores get a table `fulltext_hashes` for that, and the first few writes after
  the update take about 70 ms longer.
- SQLite and DuckDB: `edn_eval` and calls of transaction functions take 0.2 ms, not 136 ms.
- Slower on PostgreSQL: writes to an attribute that a subscribed query reads, when they
  leave its result as it is (990 instead of 6,480 a second with 24 clients), concurrent
  calls of transaction functions, and aggregates over all values of any type (0.3 s to
  0.8 s at 125,000 entities).
- Slower on SQLite: as-of and history queries for all attributes of one entity, 1.25 to
  1.3 times.
- Slower in scripts: regexes take about twice as long on average, mostly a few
  milliseconds, because they can be stopped now.

### Added

- `"tagged": true` for queries and pulls returns values with their types, as
  `{"_t": "inst", "v": 1705314600000000}`.  Inputs take the same form.
- PostgreSQL: several `or`s in a query, `or` and `not` inside each other, `(min n ?x)`,
  `(max n ?x)`, `(sample n ?x)`, `(distinct ?x)`, `:limit ?n`, and the type clause
  `[(type ?v :db.type/long)]`.  In pulls, an attribute under several `:as` names, and
  options on the attribute of a map.
- PostgreSQL: nested maps and `(lookup-ref a v)` in transactions, `mentat.repair_tx_order()`,
  `mentat.restore_triggers()`, and `mentat.edn_is_uncertain()`.
- C API: `typed_value_into_timestamp_micros` and `value_at_index_into_timestamp_micros`.
  The older functions return seconds, as they always did; their documentation said
  microseconds.

### Removed

- mentatd: `:filter`, `:qseq`, the result cache, 8 metrics, and the alert
  MentatdPoolExhaustion, which fired on every idle server.
- About 14,000 lines of SQL tests, benchmarks, and sources that nothing ran or compiled.

### Rust API

- rusqlite 0.43 -> 0.44 (SQLite 3.55.0) is in mentatdb's API: `Store::sqlite_ref`,
  `sqlite_mut`, and `dismantle`.
- `InProgress.schema` is an `Arc<Schema>`.  Change it with `Arc::make_mut`.
  `InProgress::rollback_savepoint` takes `&mut self`.
- New variants: `MentatError::{InvalidBinding, TransactionRolledBack}`,
  `DbErrorKind::{NotAStore, NotANumber}`, and `ProjectorError::NoTypeAvailable`.
- `mentat_script::install_for_tx_fn` and `lookup_ref_query` have new parameters.
- Deprecated: `create_empty_current_version`, `committed_metadata_assertions`,
  `MentatStoring::unmatched_retractions`, `QueryOutput::empty_factory`,
  `QueryValue::PrimitiveLong`, and `SimpleAggregate::use_static_value`.

### Dependencies and documentation

- pgrx 0.19.5, fancy-regex 0.22, and 123 other crates.  The Nix flake is back on
  nixos-unstable, with LLVM 21.
- CI runs every SQL example of the manual, upgrades from released versions, and mentatd
  against a real server.  53 of 136 examples failed.
- `mentat.timescale_attach_transactions()` and
  `mentat.timescale_set_transaction_retention()` have never worked, and the manual says so.
- PostgreSQL 19 was released without SQL/PGQ, so no released server runs what
  `mentat.create_property_graph_ddl()` makes.

### Known limitations

- DuckDB: an `or` in which a variable is a constant of one type in one arm and of another
  type in another arm is an error or returns the wrong type.  SQLite is right.
- DuckDB: a closed database keeps its file locked until the process ends (#378).
- PostgreSQL: with a `search_path` that lists `pg_catalog` after a schema in which others
  may create objects, their operators still run.  Leave `pg_catalog` out of the setting.

## [1.22.0] — pg_gaps: probabilistic inference over mentat's missing values

Upgrading pg_mentat: `ALTER EXTENSION pg_mentat UPDATE` from 1.21.1 adds the
pg_gaps helper functions (`pg_mentat--1.21.1--1.22.0.sql`) and changes nothing
else. The PostgreSQL minimums of 1.21.0 still apply (the November 2026 minor
releases; see 1.21.0).

### Added

- **pg_gaps integration** (optional; pg_gaps needs PostgreSQL 17+).
  [pg_gaps](https://codeberg.org/gregburd/pg_gaps) answers queries over
  incomplete relations with probabilities from a first-order Bayesian network.
  An entity with no current value for a cardinality-one attribute is exactly a
  missing value to it, and pg_mentat now connects the two:
  - `mentat.create_gaps_view(view, attrs, store, entities)` makes the relation
    pg_gaps models: one row per entity, one text column per attribute, NULL
    where the entity has no current value. Values are spelled as you write a
    domain (`:yn/yes` for an enum ref, `:ns/name` for a keyword, `true`, numbers,
    strings). The view reads the current-state tables, so models see each
    commit, and it is `security_invoker`, so the caller's privileges and
    row-level security apply (PostgreSQL 15+ for that; it refuses older
    servers rather than read as its owner). Works without pg_gaps.
  - `mentat.gaps_declare(model, view, attr, domain, stripe)` declares an
    attribute, by its ident, as a probabilistic attribute of a pg_gaps model,
    with the domain read from the data unless given, and adds its stripe.
  - Datalog where-fns `[(gaps-marginals "model" :attr) [[?e ?value ?p
    ?component]]]` (the posterior of every missing value) and `[(gaps-impute
    "model" :attr) [[?e ?value ?p ?component]]]` (the most likely completion),
    joining back to the entities; the attribute is the view column whose
    comment is its ident.
  - `mentat.has_pg_gaps()` and `mentat.gaps_column(ident)`.
  See docs/src/pg_gaps.md.

### Changed

- Dependencies: `cargo update` (jiff 1.0, url 2.5.9, lru 0.19.1 and others).

## [1.21.1] — the Nix flake builds pg_mentat with the CVE-2026-6460 check, and for PostgreSQL 19

Only the Nix flake changes; the release packages, crates and extensions are
1.21.0's with a new version. `ALTER EXTENSION pg_mentat UPDATE` from 1.21.0
changes nothing (`pg_mentat--1.21.0--1.21.1.sql` is empty).

### Security

- **The flake's pg_mentat builds lacked the CVE-2026-6460 check.** `flake.lock`
  pinned a May 2026 nixpkgs whose PostgreSQL packages (15.17, 16.13, 17.9, 18.3)
  predate the November minor releases, and pgrx 0.19.4 compiles the check in
  only when the headers have it. So `nix build .#pg_mentat-pgNN` from 1.21.0
  (and earlier) built a pg_mentat without it, though the GitHub release
  packages have it. The lock now pins a nixpkgs with 15.20, 16.16, 17.12, 18.7
  and 19.0, and a flake build refuses headers without the fix.

### Changed

- **New flake output `pg_mentat-pg19`** (PostgreSQL 19.0), and `checks.pg19`.
- **Removed flake output `pg_mentat-pg14`**: nixpkgs dropped postgresql_14,
  end-of-life since 2026-11-12. PostgreSQL 14 is still built and tested in CI
  and builds from source with cargo-pgrx.
- The flake's nixpkgs is a nixpkgs master commit (2026-11-20): PostgreSQL 19.0
  had not reached nixos-unstable yet. The next `nix flake update` goes back to
  nixos-unstable.

## [1.21.0] — pgrx 0.19.4 (CVE-2026-6460), PostgreSQL 19.0, explicit entids don't upsert

Upgrading pg_mentat: **first update PostgreSQL to the November 2026 minor
release** (15.20, 16.16, 17.12, 18.7 or 19.0 for the release packages,
which cover 15-19). The 1.21.0 packages are built against those headers and
fail to load into an earlier minor release (`undefined symbol:
DatumGetHeapTupleHeader`); see Security. Building from source for 14 needs
14.25 headers; PostgreSQL 13 is end-of-life and has no fixed release.
`ALTER EXTENSION pg_mentat UPDATE` from 1.20.0 changes nothing
(`pg_mentat--1.20.0--1.21.0.sql` is empty). Read **Fixed**: a transaction
that asserted a unique value another entity holds, on an explicit entid, used
to succeed silently on pg_mentat and now fails with `:db.error/unique-conflict`.

Upgrading a Rust crate: rusqlite 0.41 -> 0.43 (see Changed). Code that uses
the exposed `rusqlite::Connection` moves to 0.43.

### Security

- **pg_mentat is built with pgrx 0.19.4, for CVE-2026-6460.** PostgreSQL
  14.25, 15.20, 16.16, 17.12, 18.7 and 19.0 record a version in each
  composite datum and check it before reading an attribute, so a row formed
  under an incompatible definition of its type raises an ERROR instead of
  being misread. pgrx 0.19.3 read composite attributes with its own code and
  skipped that check; 0.19.4 performs it when built against the fixed headers.
  **Minimum minor releases:** a pg_mentat built against those headers (every
  release package from this one on) won't load into an earlier minor
  release: `CREATE EXTENSION` or the server's load fails with `undefined
  symbol: DatumGetHeapTupleHeader` (tested on 17.11). Update PostgreSQL to the
  November 2026 minor release before installing. PostgreSQL 13 is
  end-of-life (13.23) and gets no fix; pg_mentat still builds and passes its
  tests there, without the check.

### Fixed

- **An explicit entid no longer upserts; one transaction can move a unique
  value** (#424 item 1; reported 2026-11-18). On pg_mentat, asserting a
  `:db.unique/identity` value another entity holds on an explicit entid moved
  the assertion onto the holder: `[[:db/add C :a "v"]]` alone changed
  nothing and reported nothing (the write was lost), and retracting the value
  from its holder S in the same transaction failed with an AddRetractConflict
  naming S. A `:db.unique/value` move failed with `:db.error/unique-conflict`
  although the transaction released the value. The embedded engine and
  DuckDB failed the lone assertion with "failed to add datoms not already
  present". Now, on every backend and as in Datomic: only an entity the
  transaction creates upserts; an explicit entid asserting a value another
  entity holds is `:db.error/unique-conflict`; and uniqueness is checked on
  the resulting database, so retracting the value from its holder in the same
  transaction (either order, or `:db/retractEntity`) frees it. Two explicit
  entities asserting one new unique value is a conflict too. Behaviour change:
  a transaction that relied on the silent no-op now fails; tempid upserts are
  unchanged. Docs: datomic-compat "Upsert and moving a unique value".

### Changed

- **PostgreSQL 19.0 is supported and tested.** CI builds and tests pg19
  against the 19.0 release (it used 19rc1), and the release workflow installs
  pg19 from PGDG's main component. The pg19 packages of 1.20.0 (built on
  19rc1) load and work on 19.0.
- CI: installcheck installs PostgreSQL 16 from PGDG; ubuntu-latest (26.04) has
  none in its archive, so the job failed on every push (#432).
- **rusqlite 0.41.1 -> 0.43.0** (libsqlite3-sys 0.40.0, still SQLite 3.54.1).
  Its 0.42 and 0.43 releases fix several use-after-frees reachable from safe
  API (in sessions, changesets, `column_metadata` and `rarray`, none of which
  mentat uses) and reject empty SQL. Breaking for Rust code that uses the
  exposed `rusqlite::Connection`: it moves to 0.43 with mentat. MSRV stays 1.90.
- Dependencies: every crate on its newest compatible version (`cargo update`);
  synstructure 0.14 in mino_gc_derive (published as mino_gc_derive 0.5.1 and
  mino_gc 0.5.2). Not moved: num-bigint 0.5 (num-rational has no release
  for it), duckdb-rs (the extension's v1.5.6 C API floor), pgrx 0.20 (drops
  PostgreSQL 13 and 14, needs Rust 1.99).
- `deny.toml` ignores RUSTSEC-2026-0543 (chrono unmaintained, informational,
  no fixed version) until 2027-02-01; replacing chrono is #433.

## [1.20.0] — bundled SQLite 3.54.1 (RUSTSEC-2026-0459), stores see other connections' commits

Upgrading a Rust crate: mentat now builds on **rusqlite 0.41** (bundled
SQLite **3.54.1**) and needs **Rust 1.90**. An application that also
depends on rusqlite must move to 0.41 in the same change: two bundled
`libsqlite3-sys` versions can't link into one program (`links =
"sqlite3"`). Read **Breaking (Rust API)**. pg_mentat: no SQL changes; the
upgrade from 1.19.1 is empty (`pg_mentat--1.19.1--1.20.0.sql`). From 1.18.0,
`ALTER EXTENSION pg_mentat UPDATE` goes 1.18.0 -> 1.19.1 -> 1.20.0, so it
takes the 1.19.1 lock-first script and doesn't deadlock with live writers
(#428); never `UPDATE TO '1.19.0'`. The SQLite loadable extension bundles
the fixed SQLite.

### Security

- **Bundled SQLite 3.53.2 -> 3.54.1: RUSTSEC-2026-0459 / CVE-2026-119375 /
  GHSA-72w2-rjgg-q729** (#431). SQLite before 3.54.0 can return uninitialized
  page-cache memory when it opens a database together with a `-wal` file
  whose page size differs from the database's. A crafted pair of files can
  make ordinary queries return stale bytes from the process's memory, and
  a program that writes query results back can then save them into the
  file. Anything that opens a mentat store (`.db` plus `-wal`) it didn't
  write itself is exposed: the embedded crates (`mentatdb`, `mentat_cli`)
  and the SQLite loadable extension (its engine keeps its own bundled copy)
  ship SQLite. `libsqlite3-sys` 0.38.2 -> 0.39.1 via rusqlite 0.40.2 ->
  0.41.1. The DuckDB extension contains no SQLite (since 1.11), and
  pg_mentat and mentatd don't use it. The `sqlcipher` feature builds
  SQLCipher instead, whose bundled SQLite (3.53.4 in `sqlcipher-src`
  419.0.6) is still affected; it isn't part of any released artifact.

### Breaking (Rust API)

- **rusqlite 0.40 -> 0.41.** `Store::sqlite_ref()` / `sqlite_mut()`,
  `Conn::connect` and every other API taking or returning a
  `rusqlite::Connection` now use rusqlite 0.41's type. Code that calls
  rusqlite on it moves to 0.41 too; 0.41 itself changed, among others,
  hook setters (`trace_v2`, `progress_handler`, ...), which take
  `&mut Connection` and return `Result` (rusqlite's use-after-free fix,
  #1899), and `Statement::column_names` returns an iterator.
- **MSRV 1.88 -> 1.90** (rusqlite 0.41 needs 1.89, ordered-float 5.5 1.90).
- `uuid` ~1.25 -> ~1.29 and `http` ~1.1 -> ~1.5 in the published crates.

### Fixed

- **Embedded engine: a `Store` now sees what other connections committed to
  its file.** It read its partition map (the next entid and tx id), schema
  and cached attribute values once, at open. When another process, or a
  second `Store` on the same file, committed, the first handle's next
  transaction reused the tx id and entids the other had just used, so one
  transaction's new entity silently replaced the other's values and its
  `:db/txInstant`; attributes the other connection installed were unknown
  (writes failed with "no entid found for ident", queries found nothing).
  Every transaction and query now checks SQLite's `PRAGMA data_version` and,
  if another connection committed, reads the partition map, schema and
  cached attributes again first. Inside a transaction's `BEGIN IMMEDIATE`,
  no writer can commit between the check and the write. The check costs
  about 1.3 µs per query. A reload happens only after someone else wrote:
  about 0.5 ms with a 200-attribute schema, plus re-reading every cached
  attribute (about 33 ms for 100k cached values) (#430). Reported from Improv;
  every version up to 1.19.1 was affected. (pg_mentat and DuckDB stores
  were not: they read their state from the database on each transaction.)
- New `Store::current_schema()` returns the schema including other
  connections' attributes. `Store::last_tx_id()`, `Store::cache`,
  `QueryBuilder::bind_ref_from_kw`, the CLI's `.schema` / `.query` / `.pull`,
  the FFI's `store_entid_for_attribute`, and scripts' `entity` / `read` /
  input binding now use it. `Store::conn().current_schema()` is still this
  handle's own copy, as of its last read.
- The SQLite and DuckDB extensions' per-thread store cache no longer
  reopens a store after another connection writes; the store refreshes
  itself.

### Changed

- Dependencies: every crate on its newest compatible version
  (`cargo update`); and, inside crates whose types aren't in mentat's API,
  new major versions: petgraph 0.8, fancy-regex 0.20 (mino's regexes;
  mostly matching fixes), dirs 7 (CLI); pg_mentat parking_lot 0.13, lru
  0.19; mentatd tower-http 0.7, tokio-tungstenite 0.30, toml 1.2, lru
  0.19, and dev-only reqwest 0.13, criterion 0.8. duckdb-rs stays on
  1.10506 (DuckDB v1.5.6): that is the extension's C API floor, so one
  binary loads into DuckDB v1.5.6 and v2.0.

## [1.19.1] — the 1.18.0 -> 1.19 upgrade no longer deadlocks with live writers

Upgrading: from 1.18.0, `ALTER EXTENSION pg_mentat UPDATE` now goes straight
to 1.19.1 and takes all its locks before it changes anything (see Fixed).
If it reports that the stores' tables are busy, run it again. From 1.19.0
there is nothing to change. Everything in the 1.19.0 entry applies.

### Fixed

- **pg_mentat: `ALTER EXTENSION pg_mentat UPDATE` from 1.18.0 no longer
  deadlocks with live writers** (#428). The 1.18.0 -> 1.19.0 script took
  its locks one at a time, so a `t()` or query that started while it ran
  deadlocked with it (10 of 10 runs with a writer every 20 ms). A 1.18.0
  database now updates straight to 1.19.1 (`pg_mentat--1.18.0--1.19.1.sql`,
  the same steps), which first takes every lock the steps need, without
  queueing: if a store table is in use it lets go of everything, retries
  for up to 30 s, then fails with SQLSTATE 55P03 ("could not lock the
  stores' tables") and changes nothing. Run it again. This replaces the
  1.19.0 advice to set `lock_timeout`: don't set it for the update. Once it
  has the locks, reads and writes of the stores wait until it commits
  (0.7 s at most in the test above). A database already on 1.19.0 has
  nothing to change (`pg_mentat--1.19.0--1.19.1.sql` is empty).

### Changed

- **Docs: what 1.19 changes before the update runs** (#429). The tempids
  map's `"datomic.tx"` is the transaction id since 1.19.0 (it named a new,
  separate entity before); code that took it for an annotation entity must
  change. The 1.19 library's behaviour changes take effect when the server
  loads it (at the restart), before `ALTER EXTENSION pg_mentat UPDATE`.
  Operations §9 now says to update to 1.19.1 and to retry on the busy
  error.

## [1.19.0] — current-state SQL, concurrent writers, enum idents, tx-fns on named stores

Upgrading: `ALTER EXTENSION pg_mentat UPDATE` reaches 1.19.0 from 1.18.0
(and from 1.17.2 through 1.18.0). It replaces each named store's views
and helpers with ones that read current state, cleans up what
`mentat_excise` left on 1.5.0–1.18.0, adds a fulltext index on
`current_text`, and gives the current-state tables the log's RLS
policies. It holds those locks until it commits: on a big store plan a
window or set `lock_timeout` (see Changed and Operations §9). It does
not repair idents 1.18.0 and earlier moved (#415): run
`mentat.moved_idents()` per store afterwards.

Behaviour changes to check before upgrading:
- a tempid used only as a ref value now fails the transaction (#384);
- an `:in` value that identifies no entity matches nothing;
- asserting an ident another entity holds is an error (#415);
- a transaction function can only reach the store it runs on and can't
  transact (#389, #405);
- `enable_multi_tenant_rls` returns 18 and tenant roles need grants on
  `mentat.current_<type>`;
- a role without rights on a store gets "permission denied" instead of an
  unknown-attribute error (#402).

### Breaking (Rust API)

- **`mentat_db_traits::DbErrorKind` has new variants,
  `TempIdNotAnEntity` and `UniqueConflict`** (#384, #414), and
  **`mentat_query_projector_traits::aggregates::SimpleAggregationOp` has
  `CountDistinct`** (#394). Neither enum is `#[non_exhaustive]`, so an
  exhaustive `match` on one needs a new arm.

### Added

- **pg_mentat: `mentat.moved_idents(store)` and
  `mentat.repair_moved_idents(store, dry_run DEFAULT true)`**, for stores
  where 1.18.0 or earlier moved an ident to a new, empty entity (#415).
  The first lists such idents, including moved bootstrap idents such as
  `:db/doc`, and changes nothing. The second points each ident back at its
  entity and moves what was written to the empty entity onto it, keeping
  transaction ids: a datom written through both entities becomes one, and
  the current state is rebuilt from the log and checked against it. It
  skips an ident, with the reason, when both entities have different
  values of one cardinality-one attribute, a `:db.unique` ref attribute
  would hold the value on two entities, or the empty entity was used as an
  attribute. Its `notes` column, in a dry run too, lists what else the
  merge changes: a cardinality-one attribute or unique value that had two
  values or holders as of past transactions, and values live now that a
  later retraction through the other entity retracts. A real run must run
  under READ COMMITTED and blocks writers of the store until it commits;
  see Operations.
- **The reserved tempid `"datomic.tx"` names the transaction being
  committed** (#414), as in Datomic, on pg_mentat, the embedded engine and
  DuckDB: `[{:db/id "datomic.tx" :audit/user "bob"} ...]` annotates the
  transaction. It works in map form, list form, as a ref value, and in
  tx-data a transaction function returns. The tempids report includes it
  only when the transaction used it. A `:db.unique/identity` or
  `:db.unique/value` value asserted on it that another entity holds fails
  with `:db.error/unique-conflict`. On pg_mentat, an explicit `:db/txInstant`
  on it sets the transaction's time (it is not checked against earlier
  transactions or the clock).
- **pg_mentat: user transaction functions and `edn_eval` work on named
  stores** (#389). A tx-fn invoked with `t('acme', ...)` or `with('acme',
  ...)` runs `acme`'s own `:db/fn`, and its `db` reads `acme`. In
  `edn_eval`, `(mentat.store/open "acme")` opens a named store; every read
  and write through that conn goes to `acme`. An unknown name is
  `:db.error/store-not-found`; a role without `USAGE` on `mentat_acme` gets
  a permission error at the open. In 1.18.0 both were `:db.error/unsupported`.
- **pg_mentat: `subscribe(store, name, query, token_only => true)`** (#379)
  sends `{"tx": T, "hash": H}` instead of the result, so listeners re-run
  the query with their own privileges. `tx` is the current transaction's
  `t()` / `edn_t()` on that store, or null when it called neither.
- **Embedded engine and DuckDB: `count-distinct` (#394).** It failed with "not
  yet implemented: complex aggregates". A variable that can hold values of
  several types counts each value and type together, so 5 and 5.0 (or a ref
  and an equal long) are two.

### Changed

- **pg_mentat: `mentat.current_text` has a GIN index on
  `to_tsvector('english', v)`** (`idx_current_text_fts`), in the default
  store and every named store, so a store's `find_text` and
  `searchable_text` use an index again (100k entities: `find_text('elk')`
  1.1 s → 0.25 s).
- **pg_mentat 1.19.0 upgrade locks:** it rebuilds pg_fts indexes on
  `current_text`, builds `idx_current_text_fts`, and moves each store's
  trigram indexes, holding those locks until it commits, so writes of
  string and keyword values to affected stores wait for the whole upgrade
  (measured: 26 s for a pg_fts index over 100k values on an assert-enabled
  build; 3.3 s for the whole upgrade on 100k entities). Named store views
  are replaced under ACCESS EXCLUSIVE, so queries on a store's views wait
  from when that store is done until commit. As its last step the upgrade
  creates the RLS policies on the nine `mentat.current_<type>` tables; from
  then until commit, every read and write of the default store waits. On a
  big store, plan a window or set `lock_timeout`.
- **pg_mentat: every `t()` / `edn_t` call takes a shared per-store
  advisory lock** (`pg_locks.classid` 1299084336) before it resolves
  idents, and `mentat_excise`, `drop_store` and `rename_store` take it too;
  a real run of `mentat.repair_moved_idents` takes it exclusive, so the
  store's writers wait until the repair commits, then write to the
  repaired entity. No measurable throughput cost.
- **Docs: a renamed entity's old ident is not kept** (pg_mentat and the
  embedded engine), unlike Datomic, which keeps it as an alias. Once the
  rename commits, writes with the old ident fail with `ident-not-found`
  and queries with it match nothing.
- **pg_mentat 1.19.0 upgrade and #415:** the upgrade does not repair
  existing data. It warns if the default store has moved idents; owners of
  named stores should run `SELECT * FROM mentat.moved_idents('<store>')`,
  then `mentat.repair_moved_idents` (a dry run first) if it returns rows.
  An ident re-asserted more than once can only be repaired from its last
  move.
- **pg_mentat: a role without rights on a store gets PostgreSQL's
  "permission denied"** for the store's schema or tables, instead of
  `:db.error/unknown-attribute` (#402). A role that has only column-level
  grants on a store's `schema` / `idents` tables is refused; grant SELECT on
  the tables.
- **pg_mentat 1.19.0 upgrade and `with()`:** between installing the new
  library and running `ALTER EXTENSION pg_mentat UPDATE`, `with()` fails with
  "function mentat._speculative_exec does not exist" on databases that
  never called it; run the UPDATE. The upgrade replaces a
  `mentat._speculative_exec(...)` left by an earlier `with()` call; if a
  user view or function depends on it, the UPDATE fails and stays on
  1.18.0 (#403).
- **A tempid used only as a ref value fails the transaction** (#384), on
  every backend, with `:db.error/tempid-not-an-entity` naming the tempid,
  as in Datomic. A tempid that never names the entity of an assertion and
  doesn't upsert used to get a fresh entid, so the transaction committed a
  ref to an entity with no datoms. Transactions that did this now fail:
  give the tempid a datom of its own, or use a lookup ref. In map form,
  `{:a/refs [:b/unique-value "x"]}` on a cardinality-many ref is a list of
  two values, so `"x"` is such a tempid; write `[[:b/unique-value "x"]]` for
  the lookup ref.
- **pg_mentat: a transaction function can't call `mentat.store/transact` or
  `mentat.store/with`** (`:db.error/txfn-transact`): it returns tx-data, as
  in Datomic. A tx-fn that transacted its own store used to re-run itself
  until "stack depth limit exceeded" (#405).
- **pg_mentat: a new entity asserting a `:db.unique/identity` value that a
  concurrent transaction is asserting upserts into that entity** once the
  other commits (#376). It used to fail with a unique conflict.
- **pg_mentat: subscriptions and `on_write` materialized views created
  before 1.19.0 keep their old trigger bodies**, which don't pin
  `search_path` (#383). The upgrade doesn't regenerate them (their query
  text is in a table the installing role can write); it raises a WARNING
  naming each such trigger function. To pick up the fix, run `unsubscribe`
  then `subscribe` again, or `drop_matview` then `materialize(...,
  'on_write')`.
- **pg_mentat: an `:in` value that identifies no entity matches nothing.**
  A lookup ref nobody holds, an unknown ident, or a string in an entity
  input used to drop its constraint, so the query matched every entity.
  Queries that relied on that now return no rows.
- **pg_mentat: excising an installed attribute is refused** (`mentat_excise`
  on an entity that is an attribute in the schema).
- **Embedded engine: `sum`, `min` and `max` over a variable that can hold both
  longs and doubles always return a double** (#391), as DuckDB and pg_mentat
  do. They used to be a long or a double depending on which row won.
  All-long and all-double results are unchanged. An FFI caller that reads
  such a result with `typed_value_into_long` must check
  `typed_value_value_type` first.

### Fixed

- **pg_mentat: SQL-level reads showed replaced and retracted values**
  (#395). A named store's views and helper functions (`facts`,
  `text_values` and the other per-type value views, `searchable_text`,
  `entity_references`, `reverse_references`, `graph_edges`, `entities`,
  `schema_summary`, `entities_with_attribute`, `lookup_entity`,
  `entity_value`, `count_by_attribute`, `find_text`), the
  `mentat.datom_text_like` / `datom_long_between` / `datom_ref_in` /
  `datom_text_values` / `datom_ref_values` helpers, `mentat.current(e, a)`,
  `attribute_health`'s `live_datoms`, `store_overview`, `bm25-match`,
  `mentat.create_fts_index`, and `create_vertex_view` / `create_edge_view`
  now read the current-state tables. `tx_log`, `entity_history` and
  `recent_changes` still show history. A named store's
  `entities.first_tx` / `first_ts` still mean when the entity was first
  asserted; whole-store scans that read them take about twice as long as
  in 1.18, single-entity lookups are unaffected.
- **pg_mentat 1.19.0 upgrade: entities excised on 1.5.0–1.18.0 no longer
  reappear** in a store's views, `datom_text_like`, `current()` or `q()`
  (#396 follow-up). The upgrade deletes the projection rows, idents,
  fulltext text and default-store vector/geometry rows those excisions
  left, including old text a `:db/noHistory` replacement dropped. On 1.18,
  asserting the value an excised entity still showed wrote no log row, so
  such a value is deleted with the stale ones; a WARNING names, per store,
  the excised entities given values again after the excision, to check. A
  store is skipped with a WARNING if any table it touches is a partition or
  in an inheritance tree, has a DELETE trigger (internal ones included), a
  rule or a foreign key pointing at it, has a column type of its own, or
  has an index, CHECK constraint or statistics object that uses a function,
  operator or type a non-superuser owns; then run `mentat_excise` again on
  the ids `mentat.excision_log` lists.
- **pg_mentat 1.19.0 upgrade:** a 1.17 store the 1.18.0 upgrade skipped no
  longer aborts the upgrade (it gets a WARNING); a lock timeout on a store
  view fails the upgrade instead of leaving that view reading the log;
  options and attributes a store's owner set on store views and functions
  (`security_invoker`, `security_barrier`, SECURITY DEFINER, SET, COST,
  ROWS, LEAKPROOF, PARALLEL, STRICT, volatility) are kept; a procedure with
  a store function's name and arguments is skipped with a WARNING; a store
  whose schema was renamed by hand or is missing, and a pg_fts index the
  upgrade can't parse, each get a WARNING instead of being skipped
  silently.
- **pg_mentat: a keyword in a ref attribute's value place is an ident**
  (#416). `[?e :c/color :color/red]` matched nothing when `:c/color` is a
  ref; it now matches the ident's entity, in plain patterns, `not` /
  `not-join`, `or` and rule bodies, and a keyword `:in` value bound to a ref
  place (scalar, collection, tuple, relation) resolves the same way. A
  keyword in `ground` was encoded wrongly and matched nothing; it now
  matches. An unknown ident matches nothing.
- **pg_mentat: re-asserting a `:db/ident` upserts into its entity** (#415).
  `[{:db/ident :color/red :db/doc "red"}]`, or re-running a schema install,
  moved the ident to a new, empty entity, so later values went there and
  an enum's data split in two; a redefined tx-fn stopped running, and a
  repeated full schema install failed on `schema_ident_key`. `:db/ident` is
  now `:db.unique/identity`, as in Datomic and on the embedded engine.
  Asserting an ident another entity holds is an error; asserting a new
  ident on an entity renames it, by entid or by the old ident
  (`[{:db/id :color/blue :db/ident :color/azure}]`); a map that names a new
  ident and upserts through another unique attribute puts the ident on the
  entity it upserts into.
- **pg_mentat: `mentat.entid_collision_report()` counted a transaction's
  own annotations as entid collisions** (#414), so
  `repair_entid_collisions(false)` would have moved them onto a new entity.
  A transaction id now counts only if `partition_user_seq` or
  `partition_db_seq` could have issued it.
- **Embedded engine: asserting a unique value another entity holds on the
  transaction entity fails with `:db.error/unique-conflict`** naming the
  attribute and value, instead of "failed to add datoms not already
  present". pg_mentat's unique-conflict message now includes the value.
- **pg_mentat: `recursive('default', ...)`, `drop_recursive('default', ...)`
  and `list_recursive('default')` failed with "'default' is a reserved
  name"** (#406).
- **pg_mentat: the schema cache kept attributes a rolled-back transaction or
  savepoint defined** (#404), so a later query in the same session could
  still find them.
- **pg_mentat: `with()` and `mentat_with()` failed for roles that don't own
  the `mentat` schema** (#403). They created their helper function on every
  call; the helper now ships with the extension and the upgrade.
- **pg_mentat: concurrent writers could break cardinality one, `:db/cas`
  and `:db/unique` under READ COMMITTED** (#376). Two sessions replacing one
  cardinality-one value, asserting it for the first time, or running
  `:db/cas` from the same old value could both commit and leave two live
  values; so could a write racing a `:db.cardinality/many` → `one`
  alteration. `edn_t` now takes transaction-scoped advisory locks before it
  reads: a second writer of the same value waits for the first to commit,
  then replaces its value, or its cas fails. Under SERIALIZABLE the second
  writer may get a serialization failure instead; retry it. REPEATABLE READ
  is still not safe for first assertions, unique values or alterations; use
  READ COMMITTED or SERIALIZABLE. A transaction that writes more than
  `max_locks_per_transaction` such values locks those attributes whole until
  it commits (see Operations). Transaction functions, `:db/retractEntity`
  and lookup refs read before these locks, so a read-modify-write through
  them needs SERIALIZABLE or a `:db/cas` (#410).
- **pg_mentat: two transactions that each changed schema and then wrote data
  could deadlock** (#413). A schema-changing `edn_t` call now waits for the
  store's other schema changes to commit before it installs anything:
  schema changes on one store run one transaction at a time. In a
  transaction with several `edn_t` calls, put the schema first.
- **pg_mentat: concurrent writers adding the same cardinality-many values to
  one entity could deadlock** (40P01, about 1 in 400 transactions with 8
  clients) (#411). Current-state rows are written in a fixed order.
- **pg_mentat: a subscription result over PostgreSQL's NOTIFY limit made
  every write to the store fail** (#400). It is sent as a token with
  `"too_large": true`.
- **pg_mentat: a subscription query containing `$$` couldn't be subscribed**
  (#383).
- **pg_mentat: `subscribe('default', …)` and `unsubscribe('default', …)`
  were refused** as a reserved store name.
- **pg_mentat: the 1.19.0 upgrade deletes subscription and materialized-view
  rows left by 1.17's `drop_store`** (#380), and `rename_store` explains
  such rows instead of a raw duplicate-key error.
- **pg_mentat: the 1.19.0 upgrade drops the fulltext and trigram indexes 1.17
  named stores created on the default store's tables** (#381).
- **pg_mentat: `mentat.refresh_datalog_view` couldn't be called on any
  PostgreSQL version** (#398). Its second parameter is now `p_concurrently`.
- **Docs: a subscription's channel is `mentat_<name>`**, not
  `mentat_subscription_<name>`.
- **pg_mentat: `entity(store, eid)` showed every value ever asserted** (#374):
  replaced, retracted and all cardinality-one history. It shows the current
  values. A lookup ref in `:in` inputs resolved to an entity that had given
  up the value; it now resolves on the query's basis, current or as-of /
  since. A lookup ref in a relation input no longer fails with "operator
  does not exist".
- **pg_mentat: a transaction could upsert into, or conflict with, an entity
  that had moved off a unique value**, and a transaction lookup ref could
  resolve to the value's former holder (#393).
- **pg_mentat: `export_edn`, `export_all_edn`, `retract_entity`,
  `attribute_values`, `entity_attrs`, `lookup_by_ident` and
  `mentat_query_stats` read replaced and retracted values.** `mentat_excise`
  refused an entity that a since-retracted reference had pointed at.
- **pg_mentat: `mentat_excise` left the excised values in the current-state
  projection** (#396, since 1.5.0), so queries, `pull` and `entity` still
  returned them. Excision now also removes the projection rows, the store's
  fulltext text, the default store's vector, geometry and turbovec rows, and
  an excised enum's `:db/ident`. Materialized views keep their rows until
  refreshed; dead tuples and `pg_stats` can hold excised values until
  VACUUM / ANALYZE (see the excision docs).
- **pg_mentat: `materialize`, `refresh` and `drop_matview` refused the
  `'default'` store** as a reserved name.
- **pg_mentat: a materialized view with a find-pull or an extension where-fn
  (levenshtein, similar-to, …) failed with "function … does not exist" on
  PostgreSQL 17** (#382). Generated SQL names pg_mentat's and other
  extensions' functions through their schema, which also covers extensions
  installed off the search path.
- **pg_mentat: `sum` / `avg` over a value of unknown type (`[?e ?a ?v]`)
  failed with "invalid input syntax for type numeric"** (#397). `sum` is a
  long, exact above 2^53, when every value is a long, and a double when a
  double is among them; `avg` is a double.
- **pg_mentat: running one Datalog query with an input of a different JSON
  type (a string, then an integer) crashed the backend** (#399, since
  1.2.1). A double constant after a long one in the same query shape found
  nothing. The plan cache now keys on the parameter types.
- **pg_mentat: comparing a value of unknown type with a long above 2^53 lost
  the long's low bits** (part of #388). `<`, `>` and `!=` against a long are
  exact; a long compared with a stored double still goes through double
  precision.
- **DuckDB: `(count ?x)` over a double, string, keyword, uuid or bytes
  attribute returned 0** (#392). Every release from 1.11.0 through 1.18.0 is
  affected; 1.10.3 counted correctly. Counts over longs, refs, instants and
  booleans were right.
- **Embedded engine (SQLite): a set treated a long and an equal double (5 and
  5.0) as one value** (#391), so `sum`, `count` and `[?v ...]` over an `or` of
  a long and a double attribute, or over `[?e ?a ?v]`, dropped one. They are
  kept apart, as in Datomic and pg_mentat. DuckDB already kept them apart.

### Security

- **pg_mentat: with `enable_multi_tenant_rls(true)`, current-time reads
  showed a tenant every store's current values** (`edn_q`,
  `mentat.current()`, the `datom_*` helpers), because the `current_<type>`
  tables had no policy. They now get the same policy and FORCE ROW LEVEL
  SECURITY setting as the log tables; `enable_multi_tenant_rls` toggles all
  18 tables and returns 18 (it returned 9). The upgrade turns RLS on for the
  projections wherever the log tables have it. A tenant role granted the
  log tables but not the projections now gets "permission denied for table
  current_<type>" from `mentat.current()` and the `datom_*` helpers (from
  `edn_q` already since 1.18.0): grant it `SELECT, INSERT, UPDATE, DELETE`
  on the nine `mentat.current_<type>` tables.
- **pg_mentat 1.19.0 upgrade: the excision clean-up runs as superuser in
  tables a store's owner owns.** On PostgreSQL 13/14 it could have fired a
  DELETE trigger the owner attached through a partitioned parent, and on
  any version planning its statements could have run the owner's function
  from an index expression or predicate, a statistics expression, or a
  CHECK constraint. Each of its statements now runs as the store tables'
  owner, in a security-restricted operation with a pinned search_path, as
  VACUUM and `REFRESH MATERIALIZED VIEW` run as a table's owner
  (`mentat._as_table_owner`, superusers only), so code the owner attached
  to those tables runs with the owner's privileges (#426). Stores with such
  code, or whose schema and tables have more than one owner, are also
  skipped with a WARNING.
- **pg_mentat: `q()` / `edn_q()` reused a query plan made for another role**
  (#402). In one session, after a privileged role had run a query, a role
  with table grants but no `USAGE` on `mentat_<store>` could read the store.
  Plans are now kept per role, and removing a role from a group that gave
  it USAGE takes effect at once.
- **pg_mentat: the session's cached store schema answered roles without
  rights on the store** (#402): `q()` and `edn_eval`'s `(entity db :attr)`
  told such a role whether an attribute existed and its value type. They
  now need `USAGE` on the store's schema and `SELECT` on its `schema` and
  `idents` tables.
- **pg_mentat: a transaction function reaches only the store it runs on.** A
  tx-fn runs its author's code with the invoking role's privileges, so
  opening any other store is `:db.error/txfn-store-scope`: the author of a
  `:db/fn` on one store can't use an invoker's rights to read or change
  another store. `edn_eval`, where callers run their own code, may open
  every store the caller can reach.
- **pg_mentat: generated subscription and `on_write` view trigger functions
  pin `search_path` and qualify every call** (#383), so a function of the
  same name in a schema earlier on the writer's path is not called instead.
  See Changed for existing subscriptions and views.
- **pg_mentat: NOTIFY payloads reach every role that can connect and
  LISTEN**, whatever its privileges on the store; this is now documented,
  and `token_only` subscriptions avoid sending results (#379).
- **pg_mentat: any role that could call `edn_q` could crash the backend, and
  restart every session, through the plan cache** (#399).
- **pg_mentat: excised data stayed readable through queries** (#396).

## [1.18.0] — named stores on PostgreSQL, historical pull, DuckDB fulltext, Mozilla-era fixes

Upgrading: `ALTER EXTENSION pg_mentat UPDATE` reaches 1.18.0 from 1.17.2
(and from 1.17.1 through 1.17.2). It rebuilds 1.17 named stores (see
Changed) and adds a `(store_id, tx)` index to each `current_<type>` table.
Read **Breaking (Rust API)** before upgrading a Rust crate: `TxReport`,
`SQLError`, `PullAttributeSpec` and `TemporalBound` changed. Embedded and
DuckDB callers that passed several refs in one list-form `:db/add` must
switch to map form (Changed, #152).

### Breaking (Rust API)

- **`mentat_sql_traits::SQLError` has a new variant, `MalformedMatch`**
  (DuckDB fulltext), and is now `#[non_exhaustive]`: a `match` needs a `_`
  arm.
- **`edn::query::PullAttributeSpec` has a new variant, `Nested`** (map specs
  in pull patterns), and **`TemporalBound` (mentat_query_algebrizer, re-exported
  by mentatdb) a new variant, `AsOfSince`** (#364). An exhaustive `match` on
  either needs a new arm.
- **`TxReport` is `#[non_exhaustive]` (#281).** Code outside mentat_core that
  builds one with a struct literal or matches it exhaustively stops compiling;
  build one with `TxReport::new`. Fields can now be added without another
  break.
- **`TxReport` has two new fields, `datoms_asserted` and `datoms_retracted`,
  both `Option<usize>` (#281).** `None` means the store did not count. Both
  `Some(0)` means the transaction changed nothing; `TxReport::is_empty()` is
  true only then.
- **`MentatStoring` has two new methods, both with defaults**, so an
  out-of-tree store still compiles: `transaction_datom_counts` (default
  `Ok(None)`: the report's counts are `None`) and `unmatched_retractions`
  (default: none, so every retraction reaches the caches and observers, as
  before). The SQLite store implements both; the DuckDB store implements
  `transaction_datom_counts` (it has no caches or observers).
- **`mentat_script::TxReport` has two new public fields, `datoms_asserted`
  and `datoms_retracted` (#281).** Code that builds one with a struct
  literal stops compiling.

### Added

- **DuckDB: `(fulltext $ :attr "query")` on `:db/fulltext` attributes**,
  with SQLite FTS4 query syntax read the way SQLite reads it (words, `AND`,
  `OR`, `NOT`, `NEAR`, parentheses, `"phrases"`, `prefix*`, `^first`,
  `text:`) and whole-token, case-insensitive matching with the token
  characters of SQLite's unicode61 tokenizer. `?score` is 0.0, as on SQLite.
  Each text is checked for the query's words before it is tokenized, so over
  100k texts a one-word query takes about 80 ms and SQLite's longest query
  (4,095 words) about 0.5 s. A malformed or too deeply nested query fails
  with "malformed MATCH expression". Known differences from SQLite (README):
  `NEAR` is `AND`, DuckDB's `lower()` folds about 400 characters SQLite
  doesn't (`İ`), `searchid:` matches nothing, parentheses nest 100 deep
  (SQLite 1000), U+FFFE/U+FFFF are letters.
- **DuckDB: a store can live in an `ATTACH`ed database**, named `'db.name'`
  (`'db.'` is that database's default store). It keeps working when the file
  is attached under another name or opened on its own.
- **Pull reads the query's basis on every backend (#364).** `pull`,
  `entities` and a `(pull ?e [...])` in `:find` on an as-of or since db
  return that basis's values; pg_mentat and DuckDB returned current values,
  and the embedded engine refused. pg_mentat adds
  `edn_pull(pattern, entity_id, options)` with edn_q's `{"asOf": T}` /
  `{"since": S}`.
- **Nested map specs in pull patterns on the embedded engine and DuckDB**
  (`[{:person/friend [:person/name]}]`, forward and reverse), on the same
  basis as the outer pull. Recursion limits (`{:attr 2}`, `...`) stay
  pg_mentat only.
- **DuckDB: `mentat_import(store, path)` imports a 1.10.x SQLite store**
  (the format the DuckDB extension used through 1.10.x, and the embedded
  engine, CLI and SQLite extension's files from schema version 2): every
  entid, tx id, tx instant and partition high-water mark is kept, so as-of,
  since and history answer as before. No SQLite is linked; it uses DuckDB's
  sqlite extension.
- **DuckDB: `mentat.store/with`** applies tx-data speculatively and always
  rolls back; it returned "not supported".
- **pg_mentat: named stores work (#337).** `create_store(name)` builds
  `mentat_<name>` from the default store's own table definitions (one DDL
  source, `mentat._create_store_layout` in sql/30_store_layout.sql), so a
  named store has every table, constraint and shipped index the default
  store has, owned by the creating role and granted like the default store
  (`mentat._store_grants`). `t`, `q`, `pull`, `entity`, schema, log,
  history, as-of / since, `with`, rules, `not`, `or`, get-else, missing?,
  fulltext, fuzzy and trigram where-fns, subscriptions and materialized
  views all read and write the store's own tables; the default store is
  untouched. New `pull(store, pattern, entity_id, options)` pulls as of /
  since a transaction, and a find-pull in `q(store, ...)` uses it. Store
  names are at most 56 characters. Before 1.18.0 `create_store` built a
  layout no release since 1.5.0 could write to. See
  docs/src/multi-tenancy.md.
- **Transaction reports count the datoms asserted and retracted (#281).** The
  counts leave out the transaction's `:db/txInstant`. A redundant assertion
  or a retraction of an absent datom is not counted; replacing a
  cardinality-one value is one of each.
  - Embedded: `TxReport::datoms_asserted` / `datoms_retracted` (above).
  - pg_mentat `edn_t` / `mentat_with` JSON, and the SQLite and DuckDB
    extensions' `edn_t` JSON: `datoms_asserted` / `datoms_retracted` keys
    (the extensions write `null` when the store did not count).
  - Scripting tx report (every backend): `:mentat.store/datoms-asserted` and
    `:mentat.store/datoms-retracted` (`nil` when not counted).
- **`[:unique/attr v]` lookup refs in transactions on the embedded engine and
  DuckDB (#152)**, as pg_mentat already took them in entity position,
  `:db/id` and a ref attribute's value; the embedded engine and DuckDB also
  take them in reverse notation (pg has no reverse notation in transactions). Before, only
  `(lookup-ref a v)` worked there and `[[:db/add [:t/id "e1"] :t/n 5]]` was a
  parse error. pg_mentat now takes a vector of values for a
  cardinality-many attribute (`{:a/many [1 2]}`), which it rejected.
- **`like`, `ilike`, `starts-with?`, `ends-with?` and `includes?` on every
  backend (#267).** The embedded engine and DuckDB had no string predicates;
  pg_mentat had `like` / `ilike`. `like` is case-sensitive, `ilike` is not;
  `%` and `_` are wildcards and `\` escapes them. On the embedded engine and
  DuckDB the pattern must be a constant or an `:in` value, and the embedded
  `ilike` folds ASCII case only.
- **`min` and `max` over refs on the embedded engine (#249)**, so
  `(max ?tx)` is the latest transaction, as on pg_mentat.
- **docs/src/ordered-list.md (#244):** a manually ordered list kept
  consistent by two `:db/fn` transaction functions; a test runs the page.

### Changed

- **DuckDB: the first writable open of a store from before 1.18 replaces its
  empty `fulltext_values` table with a view and rewrites three views whose
  bodies named the store's schema**, once, recorded in the store's `meta`.
  In a read-only database the store opens unchanged and every query works,
  `(fulltext ...)` included (a 1.11-1.14 store that still has its legacy
  indexes must be opened writable once first, #385).
- **since and as-of follow Datomic on every backend (#364).** since T is the
  current datoms transacted after T; as-of T is what was not retracted by
  T; both together are S < tx <= T. With `:x/n` 1, 2, 3 at t1, t2, t3,
  `[:find ?v :where [_ :x/n ?v]]` since t1 returned `[1 2 3]` on the
  embedded engine and DuckDB and `[2 3]` on pg_mentat; all return `[3]`.
  pg_mentat as-of showed a value retracted with no replacement. An `or`,
  get-else and missing? read the basis too. History patterns still show the
  log. On pg_mentat each `current_<type>` table gets a `(store_id, tx)`
  index for since; the upgrade builds it with a plain CREATE INDEX (a
  SHARE lock while it runs), so on a large store pre-build them
  `CONCURRENTLY` under the same names and check `pg_index.indisvalid`.
- **pg_mentat: `edn_q`, `edn_q_rows`, `mentat_query_sql`, `mentat_explain`,
  `query_view` and `edn_pull` reject unknown option keys (#371)** and a
  non-integer `asOf` / `since` or non-boolean `history` with
  `:db.error/invalid-query`. `{"as_of": T}` (an old docs spelling) silently
  returned current state.
- **pg_mentat on a named store (#337):** `vector-near`, `turbovec-near` and
  the `geom-*` where-fns, user transaction functions (an ident with
  `:db/fn`) and `edn_eval`'s `(mentat.store/open "<name>")` are
  `:db.error/unsupported`; they would read the default store (#389).
  The built-in `:db/cas` and `:db/retractEntity` work on every store.
- **pg_mentat subscriptions:** a subscription name is unique across all
  stores ignoring case (a unique index on `lower(name)` in
  `mentat.subscriptions`), because the NOTIFY channel `mentat_<name>` is
  shared; names are at most 48 characters, so the trigger name fits; a
  capitalised channel is printed quoted (`LISTEN "mentat_Names"`).
  Subscriptions and `on_write` materialized views move with `rename_store`
  and are removed by `drop_store`.
- **The 1.18.0 upgrade rebuilds each 1.17 named store** (`ALTER EXTENSION
  pg_mentat UPDATE`): the old schema is renamed `mentat_<name>_pre118` and
  kept, a new empty `mentat_<name>` is built with the store's owner and
  grants, and a WARNING names each store rebuilt or skipped (reserved name,
  dropped schema, already on the 1.18 layout). It also warns about each 1.17
  subscription or materialized view on a rebuilt store (unsubscribe /
  drop_matview, then re-create), about subscription names that collide
  ignoring case (it then skips the unique index and prints the statement to
  run once they are gone), and about names over 48 characters. It deletes
  no rows. It runs as the installing superuser and reads nothing a store
  owner controls.
- **The rules for a vector in a ref attribute's value (#152), the same on
  every backend** (docs/src/datomic-compat.md, "Lookup refs in a list of
  values"):
  - In list form, `[:db/add e a v]` takes one value, as in Datomic, so on a
    ref attribute (cardinality-one or -many) a vector `v` is a lookup ref on
    any `:db/unique` attribute, and an error if it doesn't resolve.
    **This breaks embedded and DuckDB callers** that passed several refs in
    one list-form op: `[:db/add e :ref/many [a b]]` (entids, tempids such as
    `["t1" "t2"]`, or idents) and `[a]` were accepted through 1.17.2 and are
    now errors. Use map form (`{:db/id e :ref/many [a b]}`) or one
    `:db/add` per value. pg_mentat already rejected them. On a non-ref
    cardinality-many attribute, `[:db/add e :nums [1 2]]` still adds both
    values.
  - In map form, the whole value of a cardinality-many ref follows
    DataScript: a two-element vector whose first element names a
    `:db.unique/identity` attribute is one lookup ref; otherwise it is a list
    of values, and each vector in that list is a lookup ref on any
    `:db/unique` attribute (one that doesn't resolve is an error). So
    `{:form/fields [:user/email :user/name]}` with `:user/email`
    `:db.unique/value` is two refs. `:db/ident` is
    `:db.unique/identity`, so `[:db/ident :user/name]` is one ref.
  - `:db/id`, entity position, reverse notation (embedded and DuckDB; pg has
    no reverse notation in transactions) and a cardinality-one ref take a
    lookup ref on any `:db/unique` attribute.
  - A list of lookup refs on a `:db.unique/value` attribute,
    `{:p/likes [[:p/id "a"] [:p/id "b"]]}`, used to be flattened into refs
    to the `:p/id` attribute plus two new empty entities.
- **`[:db/cas e a v v]` with `v` current is a no-op, as in Datomic.** It
  asserts nothing and retracts nothing (the report counts 0 and 0). Through
  1.17.2 pg_mentat deleted the value and the embedded engine rejected it
  as an add/retract conflict. A mismatch still fails.
- **pg_mentat's `tx-data` lists the datoms the transaction changed (#281)**, as
  in Datomic: a cardinality-one replacement shows the old value retracted and
  the new one asserted, and a re-assertion of a value already there is left
  out. Before, `tx-data` echoed the input. A `:db/noHistory` replacement
  counts one assertion and one retraction on every backend; pg still logs no
  retraction for it.
- **Schema alterations (#286).** A new attribute needs `:db/ident`,
  `:db/valueType` and `:db/cardinality` on every backend; the embedded engine
  used to default the cardinality to one and install one with no ident.
  Existing attributes can still be altered one property at a time, and a
  store whose attributes predate the rule still opens. pg_mentat now applies
  an alteration of an existing attribute (it treated one as nothing),
  rejects a change of `:db/valueType` or `:db/fulltext`, and rejects
  many -> one when an entity has two values and adding `:db/unique` when two
  datoms share a value, with the embedded engine's messages. The embedded
  engine now allows many -> one when no entity has two values (it rejected
  every one).
- **mentat_ffi catches panics at its C entry points (#266)**: the message
  goes to the `ExternError` out parameter where there is one (or the `err`
  field of an `InProgressTransactResult`), and the function returns null, 0
  or nothing. The fourteen scalar getters with no error out parameter
  (`typed_value_into_*`, `value_at_index_into_*`, `store_entid_for_attribute`,
  `tx_report_get_entid`, `tx_report_get_tx_instant`, `changelist_entry_at`)
  still abort on a panic, since 0 is a valid value. The crate docs and
  README say a Store and its handles must not be used from two threads at
  once (#248).
- **The CLI's command parser uses peg instead of combine (#264).**
  `.timer off` parses now; everything else parses as before.
- **pg_mentat: non-recursive rules are inlined (`NOT MATERIALIZED`)**, so the
  query's filters reach them: a 200k-entity rule invoked twice went from
  157 ms to about 15 ms (1.25x a plain pattern).
- **pg_mentat: a rule column of one known type is one CTE column.** A
  transitive closure uses the same temp disk as 1.17.2 again; a 7000-node
  chain fits under the default 1 GB `mentat.temp_file_limit`.
- **pg_mentat: `edn_q_rows` streams through a tuplestore**: on 5M rows peak
  memory went from 1.2 GB to 38 MB.

### Fixed

- **pg_mentat: an `or` aggregates over all its arms (#390).** Each arm
  aggregated its own rows, so `[:find (sum ?v) . :where (or [?e :p/age ?v]
  [?e :p/score ?v])]` returned one arm's sum (87 where the rule form gives
  102.0), and count, min and avg were one arm's too. Two arms of one
  attribute broke it as well: `(count ?e)` over `(or [?e :p/age 30] [?e
  :p/age 12])` was 1. A variable that an `or` binds to a long in one arm and
  a double in another now compares, orders and aggregates as a number, as a
  rule column does; one bound to a string or another type in some arm
  compares as a value of unknown type, so `[(= ?v "c")]` no longer fails
  with "operator does not exist: bigint = text". `:order` on an `or`
  variable is numeric (it was text order). An `or` whose arms differ in type
  is compiled twice; its auto-index evidence counts once. pg_mentat keeps 5
  and 5.0 as two values, as Datomic does; the embedded engine and DuckDB
  merge them (#391).
- **DuckDB: a store made by 1.11.0-1.14.0 opened read-only failed every call
  with DuckDB's "Cannot execute statement of type DROP ... read-only mode"**
  ([#385](https://codeberg.org/gregburd/mentat/issues/385)). Opening such a
  store drops its old ART indexes, which DuckDB 1.4-1.5 can corrupt
  (duckdb/duckdb#26828), and a read-only database (`duckdb -readonly`,
  `ATTACH ... (READ_ONLY)`) can't. It now fails with a message that names the
  store and says to open the database writable once; read-only opens work
  after that. Stores from 1.15.0 on open read-only as before.
- **DuckDB: creating or first opening a store while `mentat_import` ran on
  another connection could crash the process** (DuckDB 1.5.6's sqlite
  extension segfaults when a catalog function such as `duckdb_tables()`
  runs during a SQLite DETACH). mentat no longer reads DuckDB's catalog
  functions when it opens a store.
- **DuckDB: with `errors_as_json` on** (`SET GLOBAL errors_as_json = true`,
  Python's `connect(config={"errors_as_json": "true"})`, or the 2.0 CLI's
  `-agent` mode), new stores and `'db.name'` stores work; on 1.5.6 they
  failed.
- **DuckDB: two `mentat_import`s into same-named stores in two attached
  databases** can no longer detach each other's source file.
- **Upserts and lookup refs resolve in O(pairs x log store)** on the
  embedded engine, the SQLite extension and DuckDB. Bulk upserts were
  quadratic: a 1M-row import against 1.17.1 did not finish in 15 minutes.
  A store with fulltext values pays one `fulltext_values` scan per
  statement, only when the batch names a `:db/fulltext` attribute.
- **DuckDB: with the extension loaded into more than one database in a
  process, every database's calls ran on the first one** (#363, 1.11.0
  through 1.17.2): `edn_t` and `mentat_import` wrote to the first database
  and `edn_q`, `edn_pull` and `edn_eval` read from it. Each database now has
  its own connection pool.
- **DuckDB: a panic inside a transaction, `with` or `mentat_import` rolls
  back and detaches**; it left the pooled connection inside a transaction
  and wedged writes to the store until restart.
- **DuckDB: stores open while a SQLite mentat file is attached**; every
  other call failed with "Parser Error: syntax error at or near "0"".
- **pg_mentat: subscriptions and `on_write` materialized views ran one
  transaction behind** (#337 review): the statement trigger fired before the
  transaction's data was written, so the last write before a quiet period
  was never notified or refreshed. This affected the default store too.
- **pg_mentat: instants are exact to the microsecond in every year 1-9999 on
  every PostgreSQL version (#375).** They were written with
  `to_timestamp(double)`, which loses a microsecond outside roughly
  1932-2100 (`#inst "9999-12-31T23:59:59.999999Z"` was stored as
  10000-01-01). On pg13, where `EXTRACT` returns double precision, reads
  were off by up to 20 microseconds far from 1970. A card-one replacement
  of a fractional-second instant left two live values, since the old
  value was read rounded to the second. Pull, entity, `attribute_values`,
  `retract_entity` and `export_edn` read `.700001` as `01.700001`. Every
  conversion now goes through one exact write and one exact read.

  **Upgrade note:** no migration rewrites instants already stored. One that
  an earlier version stored with a lost microsecond (outside roughly
  1932-2100, or any fractional second written through a path that rounded)
  keeps the stored value, and 1.18.0 reads it exactly. So a query, a
  `:db/retract` or a `:db/cas` that names the *original* `#inst` no longer
  matches it: the retract silently retracts nothing, and on a
  cardinality-many attribute a re-assertion adds a second value next to
  the stored one. Read the stored value back (pull or q) and use that, or
  re-assert the intended value on a cardinality-one attribute, which
  replaces it.
- **A retraction of an absent value is a no-op on every backend (#362).** On
  the embedded engine and DuckDB, `[:db/retract e :a 7]` on a
  cardinality-one attribute holding 1 retracted the 1; it also emptied the
  attribute cache and notified transaction observers. pg_mentat kept the
  value but logged the retraction and put it in `tx-data`. On the embedded
  engine, `:db/retractEntity` on an entity with a fulltext value failed with
  `BadSQLValuePair`, and an `#inst` with sub-microsecond digits is now
  truncated to the microsecond where it becomes a value, as storage holds
  it.
- **pg_mentat: asserting and retracting the same datom in one transaction is
  an `AddRetractConflict` (#368, #369)**, as on the embedded engine.
  `[[:db/retract e a 1] [:db/add e a 1]]` with 1 live used to delete 1;
  `[[:db/add e a 5] [:db/retract e a 5]]` failed with PostgreSQL's "ON
  CONFLICT DO UPDATE command cannot affect row a second time".
- **pg_mentat: renaming a unique value and retracting the old one in one
  transaction logs and counts one retraction (#12).**
- **Ordering comparisons on a value of unknown type (`[_ ?a ?v] [(> ?v 1)]`)
  apply to comparable values only (#179).** The embedded engine failed with
  "bad SQL (value_type_tag, value) pair" and pg_mentat with "operator does
  not exist: text > bigint".
- **pg_mentat: string predicates on a value of unknown type match strings
  only (#267)**; `[(starts-with? ?v "1")]` matched the long 17 and the
  keyword `:k/17`.
- **`sum`, `avg`, `min` and `max` over no rows return nothing; `count` is 0
  (#237).** The embedded engine and DuckDB failed on `sum`; pg_mentat
  returned one row of NULL.
- **Embedded: a non-namespaced keyword value (`:plain`) reads back (#123)**;
  a stored keyword with an empty namespace is an error, not a panic.
- **Embedded: a bare integer in value position no longer matches a fulltext
  datom whose text has that rowid (#145).**
- **Embedded: schema validation errors name the attribute (#253)**
  ("... for :t/ft", not "for entid: 65539").
- Tests: datom index flags follow the attribute (#119); QueryBuilder keeps
  its `query` field (#225); crates/sqlite/fixtures is documented and the
  fixtures still load or are refused untouched (#272).
- **pg_mentat rules:**
  - head variables bound to non-ref values (strings, numbers, booleans,
    keywords, instants, uuids, bytes) return their values; they came back
    NULL.
  - invocations that share a variable join on it, a constant argument
    filters the rule, a rule invoked twice gives two rows of the rule, and
    an undefined rule is `:db.error/rule-not-found` even without `:rules`.
  - a recursive rule's clauses can come in any order, and arithmetic on a
    value its recursive call binds stays a long, so `(depth ?e 2)` matches.
  - a constant in a rule head is `:db.error/invalid-rule` and a wrong
    argument count is `:db.error/rule-arity`, as in Datomic.
  - rule names with `-`, `?` or capitals work (they were spliced into the
    SQL unquoted).
  - a rule column holding longs in one clause and doubles in another
    compares, orders and aggregates as numbers (max/min/sum come back as a
    double). Before, comparisons failed with "operator does not exist: text >
    bigint" and max, min, sum and `:order` were wrong.
- **pg_mentat: an `or` that binds a `:find` variable next to a base pattern**
  no longer fails with `:db.error/unbound-variable`; an `:in` value for a
  variable bound only by a rule invocation constrains it.
- **5-place history patterns (`[?e ?a ?v ?tx ?added]`) inside `not`, `or` and
  rule bodies read the log** and bind `?tx` and `?added`, on pg_mentat and
  the embedded engine.
- **pg_mentat: comparisons with a value of unknown type** (`[_ ?a ?v]`, or a
  rule column of mixed types) never raise a SQL type error. Against a number,
  instant, boolean or entity they match only values of that kind; against a
  string they compare as text. An instant comparison is exact to the
  microsecond (#375), and a function result (`[(+ 50 0) ?x] [(< ?v ?x)]`)
  compares as a number, as the same constant does. Note that `!=` against an
  entity matches only other entities, so it is not the complement of `=`
  across types.
- **pg_mentat: a function result for a variable that a pattern also binds
  constrains it:** `[(+ 12 0) ?k] [?x :p/age ?k]` returns the `?x` aged 12;
  it returned every `?x` (also in 1.17.2). The generated variable can't
  collide with a query variable, and an `or` arm's function result no longer
  replaces the query's.

### Known issues

- **DuckDB: every database that loads mentat stays open until the process
  exits** (before 1.18.0 only the first did), so closing a file database
  and opening it again in the same process hangs, and closed databases keep
  their memory and threads (#378, #363).
- **pg_mentat `:db/cas` and cardinality-one replacement are atomic only
  under SERIALIZABLE (#376).** Under READ COMMITTED two concurrent cas calls
  from the same old value can both commit and leave two live values on a
  cardinality-one attribute. As in 1.17.2.
- **A tempid used only as a ref value creates an entity with no datoms
  (#384)**, on every backend; Datomic rejects it.
- **pg_mentat: an 8-hop pattern chain spends about 340 ms planning (#386)**,
  as on 1.17.2; rules no longer hide it. Expensive non-recursive rule bodies
  run once per invocation (#387). Longs above 2^53 compare as doubles
  against values of unknown type (#388).
- **pg_mentat: LISTEN has no access control (#379)**: any role that can
  connect can LISTEN on a store's subscription channel. 1.17 `create_store`
  left per-store fulltext/trigram indexes on the default store's tables
  (#381); `materialize()` with a find-pull fails on PostgreSQL 17 (#382);
  generated subscription trigger functions don't pin `search_path` (#383).

## [1.17.2] — security: pg_mentat install script

### Security

- **pg_mentat: a database owner could become superuser by installing the
  extension.** pg_mentat has been a trusted extension since 1.17.0, so a role
  with `CREATE` on the database can run `CREATE EXTENSION pg_mentat`, and the
  install script then runs as the bootstrap superuser. Three blocks in that
  script called `format()`, `array_length()` and `jsonb_build_object()`
  without a schema. A function of the same name and argument types created in
  `public` beforehand was chosen over the built-in, and ran as superuser. The
  script now calls `pg_catalog.format()` and the others, and pins
  `search_path` to `pg_catalog, pg_temp` inside each block. A CI check
  (`scripts/pg/check-script-search-path.py`) fails on any call the script
  makes through the search path. 1.17.0 and 1.17.1 are
  affected; earlier versions weren't trusted, so only a superuser could
  install them.
- **Upgrading doesn't undo an install that already happened.** If a role that
  isn't a superuser installed 1.17.0 or 1.17.1 in a database where it could
  create functions in `public`, check for functions named `format`,
  `array_length` or `jsonb_build_object` outside `pg_catalog`, and check
  which roles have `rolsuper`:
  ```sql
  SELECT n.nspname, p.proname, pg_get_function_identity_arguments(p.oid)
    FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
   WHERE p.proname IN ('format', 'array_length', 'jsonb_build_object')
     AND n.nspname <> 'pg_catalog';
  SELECT rolname FROM pg_roles WHERE rolsuper;
  ```

`ALTER EXTENSION pg_mentat UPDATE TO '1.17.2'` is a no-op step from 1.17.1.

## [1.17.1] — the DuckDB extension loads into DuckDB 2.0

### Changed

- **The DuckDB extension loads into DuckDB v1.5.6 and v2.0.** It is built on
  DuckDB's stable C API now (`USE_UNSTABLE_C_API` dropped from
  `crates/duckdb/Makefile`; the floor stays `TARGET_DUCKDB_VERSION=v1.5.6`).
  The footer says `C_STRUCT` with a v1.5.6 floor instead of
  `C_STRUCT_UNSTABLE`. Through 1.17.0 a binary loaded only into exactly
  v1.5.6, and DuckDB 2.0 refused it ("built specifically for DuckDB version
  'v1.5.6'"). Since duckdb/community-extensions#3079 (2026-10-15) the
  Community Extensions registry builds and publishes with DuckDB 2.0 (pinned
  to d54cbbe3, `v2.0.0`, since 2026-10-20), so a version-locked build there
  would not load for 2.0 users. No source change: nothing the extension
  uses is unstable-only. A DuckDB patch release no longer needs a mentat
  release. See `crates/duckdb/README.md`, "Pinned versions".
- CI (`test-duckdb`, and release's `build-duckdb-ext`) runs the new
  `crates/duckdb/test/cross-version.sh` on one binary: footer check,
  `test/smoke.sh` under the DuckDB v1.5.6 and 2.0 (d54cbbe3) CLIs, and the
  SQLLogicTest and concurrency test under the duckdb 1.5.6 and 2.0 dev
  Python packages. `scripts/duckdb-clis.sh` fetches v1.5.6 and builds the
  2.0 CLI from source at the registry's commit.
- No PostgreSQL, SQLite or library change. `pg_mentat--1.17.0--1.17.1.sql`
  is a no-op edge that keeps the versions in step.

### Security

- Cargo.lock: rustls-webpki 0.103.16 (RUSTSEC-2026-0382) and webpki-roots
  1.0.10 (RUSTSEC-2026-0381), both distrusted emSign intermediates. They
  come in only through duckdb-rs's build-time downloader (`ureq`).

## [1.17.0] — trusted install, get-else/missing? everywhere, predicates on computed values

### Added

- **pg_mentat is a trusted extension (#331).** A role with `CREATE` on the
  database (e.g. the database owner) can `CREATE EXTENSION pg_mentat` without
  being a superuser.
  - The control file is `superuser = true` + `trusted = true`. PostgreSQL
    honors `trusted` only with `superuser = true`. pgrx accepts that
    combination, so the release-time injection is gone.
  - The script runs as the bootstrap superuser and grants the installing role
    (`@extowner@`) `USAGE` on `mentat` and full table/sequence privileges,
    `WITH GRANT OPTION`, so it can grant access to other roles.
  - PUBLIC gets nothing, as before.
  - Arming RLS and `mentat_tune_indexes(false)` still need the table owner
    (a superuser).
  - Restore a non-superuser's dump as that role so its privileges come back.

  See `docs/src/multi-tenancy.md`, "Installing as a non-superuser". Before,
  `trusted = true` sat next to `superuser = false`, which PostgreSQL ignores:
  a non-superuser install failed with `permission denied for language c`.
- **`get-else` and `missing?` on the embedded SQLite store and the DuckDB
  extension (#335).** They are desugared in the shared algebrizer:
  - `missing?` becomes `(not ...)`;
  - `get-else` becomes an `or-join` of "has the attribute" and "lacks it,
    ground the default", where the second arm reuses a sibling pattern that
    binds the entity;
  - cardinality-many is rejected, as in Datomic and pg_mentat.

  Before, both were `UnknownFunction`. The DuckDB differential test had both
  queries and passed only because both engines failed; it now fails if a
  get-else/missing? query errors on both.
- **Predicates on computed values (pg_mentat, #334).** A get-else result, an
  arithmetic result or another where-fn result can now feed a predicate:
  `[(get-else $ ?e :a 0) ?x] [(> ?x 1)]` and `[(* ?n 2) ?d] [(> ?d 4)]`.
  get-else gets a native-typed form for predicates and arithmetic, so
  `[(get-else ...) ?r] [(+ ?r 10) ?s]` works too.

### Fixed

- **EDN parser: `+`, `-` and `/` are symbols**, as the EDN spec says
  (`-foo` / `+foo` too, unless a digit follows; `-5` is still an integer).
  Before, the arithmetic where-fns `[(+ ...)]`, `[(- ...)]` and `[(/ ...)]`
  were a parse error, though pg_mentat implements them.
- **pg_mentat `create_store()` failed on every call** with `syntax error at
  or near "CASE"`. The generated `lookup_entity` function used a `CASE`
  expression where PL/pgSQL needs one `RETURN QUERY` per branch. It also
  creates its optional indexes on the shared tables only when the caller owns
  them, so a non-superuser can call it.

### Known issues

- **Writing to a store made by `create_store()` still fails**, with
  `relation "mentat_<name>.current_instant" does not exist`, for superusers
  too. It has been broken since 1.5.0, when the transactor started writing
  per-schema projection tables that `create_store()` never creates. Use
  `mentat.stores` rows keyed by `store_id`, as in docs/src/multi-tenancy.md.
  Fixing it needs a design decision (#337).

## [1.16.1] — get-else fix

### Fixed

- **pg_mentat: `get-else` failed in any query with more than one `:where`
  pattern** (report 2026-10-18). Such queries raised `invalid reference to
  FROM-clause entry for table "datomsN"` on every call. This had been the case
  since get-else was added. `(get-else $ ?e :attr default)` compiled to a
  `LEFT JOIN` appended after a comma-separated `FROM` list. PostgreSQL binds an
  explicit `JOIN` tighter than a comma, so its `ON` clause could only see the
  last `FROM` item. Unless the pattern binding `?e` came last, it failed.
  get-else is now a correlated `COALESCE((SELECT ...), default)` in the
  projection. It works with any number of patterns, in any order, any number of
  times per query. The entity can also be a ref value bound by another pattern.
  Regression tests: `crates/pg/pg_mentat/src/get_else_tests.rs`.
- **pg_mentat 1.16.0 release tarballs would not load on Debian 12, Ubuntu
  22.04, RHEL 9 or Amazon Linux 2023.** `CREATE EXTENSION` failed with
  `version 'GLIBC_2.38'` (or `2.39`) `not found`. The 1.16.0 `.so` was built
  on the runner's Ubuntu 24.04 (glibc 2.39) with Rust 1.96. It picked up a
  reference to Rust std's `pidfd_spawnp` and to `__isoc23_sscanf` (from an
  inline function in PostgreSQL's `xlog_internal.h`, which glibc 2.38+
  redirects). Releases up to 1.15.0 needed glibc 2.34. The release job now
  builds in a `debian:bookworm` container (glibc 2.36), which brings the
  requirement back to 2.34. A new `glibc floor` check fails the release if the
  `.so` needs anything newer than GLIBC_2.34. The CLI, SQLite and DuckDB
  extension assets were not affected (they still needed 2.34). (#336)
- **pg_mentat: `get-else` under `asOf`/`since`** now returns the value at that
  basis. It used to read every assertion in the log, so a superseded or later
  value could show up.

### Changed

- **pg_mentat: `get-else` on a cardinality-many attribute is an error**
  (`:db.error/fn-arg ... not supported for cardinality-many`), as in Datomic.
  It used to return one row per value, and only in single-pattern queries.
  Bind such an attribute with a pattern instead.

### Known issues

- A get-else (or arithmetic) result can't be used in a predicate yet:
  `[(get-else $ ?e :a 0) ?x] [(> ?x 1)]` errors with `unbound-var` (#334).
  This was already the case before 1.16.1.
- The embedded SQLite store and the DuckDB extension don't implement
  `get-else` or `missing?` (#335).
- Non-superuser `CREATE EXTENSION` (#331): unchanged from 1.16.0.

## [1.16.0] — PostgreSQL 19 support

pg_mentat builds and runs on PostgreSQL 19 (tested on 19rc1). Release builds
now ship tarballs for PostgreSQL 15, 16, 17, 18 and 19; 18 and 19 are new.
Upgrading from 1.15.0 is a no-op `ALTER EXTENSION pg_mentat UPDATE`: no
schema change. Nothing changed for the embedded SQLite or DuckDB backends,
apart from dependency updates.

### Added

- **PostgreSQL 19 support (pg_mentat).** pg_mentat now builds on pgrx 0.19.3,
  which adds PostgreSQL 19, and has a `pg19` feature. pgrx 0.17 has no
  PostgreSQL 19 bindings, so pg_mentat could not build there. Tested on
  19rc1: the full pgrx suite passes with and without `script`. CI adds `pg19`
  to the `test-pg` matrix. pgrx 0.19.3's `download` still fetches 19beta4, so
  CI builds 19rc1 from source.
- **Release tarballs for PostgreSQL 18 and 19** (`pg_mentat-pg18.tar.gz`,
  `pg_mentat-pg19.tar.gz`). They are built against PGDG's `postgresql-18` and
  `postgresql-19` packages (19 is at 19~rc1, from the PGDG `19` component).
  The Nix flake has no `pg_mentat-pg19` yet: its nixpkgs has no
  `postgresql_19` (nixos-unstable's is 19beta4).

### Known issue

- **A non-superuser still cannot `CREATE EXTENSION pg_mentat`**
  ([#331](https://codeberg.org/gregburd/mentat/issues/331), reopened). The
  1.13.0 change below ("Trusted install") never worked. PostgreSQL honours
  `trusted = true` only when `superuser = true`, so the install fails with
  `permission denied for language c`. This is unchanged since 1.13.0, and
  1.15.0 fails the same way. Install as a superuser. A fix needs `superuser =
  true` plus explicit grants on the `mentat` schema; that is a security-model
  change, tracked in #331.

### Changed

- **Build toolchain: Rust 1.96.0** (was 1.90.0), the minimum pgrx 0.19
  requires. It is set in `rust-toolchain.toml`, the CI and release workflows,
  `flake.nix` and the Dockerfiles. `pg_mentat` declares `rust-version =
  "1.96"`. The crates.io library crates keep MSRV 1.88. Building pg_mentat
  from source needs `cargo install cargo-pgrx --version 0.19.3`.
- pg_mentat no longer has the `pgrx_embed` helper binary (pgrx 0.18 removed
  the second schema build).
- Dependencies: duckdb / libduckdb-sys 1.10506.1. Their build script's `zip`
  moves 6.0 -> 9.0, fixing RUSTSEC-2026-0367/0368/0369. yoke-derive 0.8.3 was
  yanked and is now 0.8.4.

## [1.15.0] — transaction functions everywhere; DuckDB correctness fix and connection pool

**DuckDB users should upgrade.** In 1.11.0-1.14.0, queries could silently
return no rows after the database was opened by a plain `duckdb` CLI (see
Fixed). Opening a store with 1.15.0 repairs it. PostgreSQL: `ALTER EXTENSION
pg_mentat UPDATE` is a no-op edge (no schema change).

### Added

- **Transaction functions on the embedded SQLite store and the DuckDB
  extension (#333).** The `:db/fn` expander from 1.14.0 now lives in the shared
  `mentat_script::txfn` and runs on every backend that has the scripting
  interpreter:
  - pg_mentat (`script` builds);
  - the embedded store (`mino` feature): `Store::transact`, `with_speculative`,
    the SQLite extension's `edn_t`, and the CLI;
  - the DuckDB extension (`script`, on by default).

  Same semantics everywhere: `(fn [db & args] ...)` sees the database as of
  the start of the transaction and runs in the `edn_eval` sandbox. Its tx-data
  is spliced into the transaction. Recursion is bounded by
  `mentat.txfn_max_depth` on PostgreSQL and `MENTAT_TXFN_MAX_DEPTH` (default
  16) elsewhere. The embedded and DuckDB stores define `:db/fn` when a
  transaction first installs a function, so stores need no migration. New
  `MentatError::TransactionFunction`.

### Fixed

- **DuckDB: queries silently returned no rows after a WAL replay
  ([duckdb/duckdb#26828](https://github.com/duckdb/duckdb/issues/26828)).** The
  extension's connection keeps DuckDB from checkpointing, so a session leaves
  its writes in the WAL. In DuckDB 1.4.0-1.5.6, the checkpoint that follows a
  WAL replay drops rows from secondary ART indexes. After that, `WHERE a = X`
  found nothing, so every `[?e :attr _]` returned empty, and a DELETE failed
  with `FATAL ... Failed to delete all rows from index`. Stores no longer have
  secondary indexes (DuckDB 1.5.6 never planned an index scan on them, and they
  made inserts 8.5x slower). Opening a 1.11.0-1.14.0 store drops them, which
  also repairs a store that was already hit. The fix upstream is
  duckdb/duckdb#26814, not yet released.

### Changed

- **DuckDB: mentat calls run in parallel.** The extension opened one
  connection and ran every call under a global lock, so concurrent clients
  queued. It now opens a pool of connections when loaded
  (`MENTAT_DUCKDB_POOL`, default one per core up to 8) and each call borrows
  one. Writes to one store still take turns (a per-store lock held for the
  whole `edn_t`). Two DuckDB transactions updating one store's partition
  counters would conflict. Reads, and writes to other stores, don't wait.
- Quack's listen backlog of 5 is reported upstream as
  [duckdb/duckdb-quack#318](https://github.com/duckdb/duckdb-quack/issues/318).
- `docs/design/sparsemap-evaluation.md`: sparsemap 5.8.2 was measured against
  mentat's entid sets and not adopted (no large in-memory set on a hot path).

### Performance

- **DuckDB extension** (`benchmarks/results/duckdb-perf-2026-10-15T010700Z`,
  32 vCPU, Python client threads with their own cursors on one database):
  - Point lookups at 1/8/32 threads: 281/322/317 -> 285/1511/1574 ops/s
    (0.1M datoms) and 259/299/293 -> 258/1310/1262 ops/s (1M datoms).
  - A mixed read workload (point lookup, ref traversal, pull) went
    154/171/171 -> 160/980/1039 ops/s at 0.1M datoms.
  - Single-datom `edn_t` from 8 threads, one store per thread: 65 -> 291 tx/s.
    On one shared store it stays ~70 tx/s, because writes to a store
    serialize.
  - Single-client: `edn_t` does one generation read fewer and updates only the
    partitions that moved, 54 -> 58 tx/s. The store's few fixed bookkeeping
    statements stay prepared. Engine queries don't: on DuckDB 1.5.x a reused
    plan keeps stale statistics and can miss new rows
    ([duckdb/duckdb#24696](https://github.com/duckdb/duckdb/pull/24696)).
    Single-client read latency is unchanged (~3.5 ms point lookup).

## [1.14.0] — Datomic transaction functions, retractEntity semantics, honest EXPLAIN

The rest of the Datomic-team review (Codeberg #325–#332). Design notes and
trade-offs: `docs/design/datomic-review-issues.md`.

### Added

- **User-defined transaction functions (#325, PostgreSQL, `script` builds).**
  An ident carrying `:db/fn` — mino source for `(fn [db & args] ...)` that
  returns tx-data — is invoked as `[:my/fn arg ...]` inside `edn_t`. The
  returned tx-data (which may call other tx-functions, `:db.fn/cas`, or use
  lookup refs) is spliced into the same transaction. The function sees the
  database as of the start of the transaction, runs in the `edn_eval` sandbox
  under the `mentat.script_max_*` limits, and `mentat.txfn_max_depth`
  (default 16) bounds recursion. New bootstrap attribute `:db/fn` (entid 20).
- **`(bm25-match $ :attr "query" k)` and `(turbovec-near $ :attr "[...]" k
  [op])` Datalog where-fns (#332 follow-up)**, so queries rank with the pg_fts
  BM25 index and the pg_turbovec vector index directly, binding
  `[[?e ?score]]` / `[[?e ?dist]]` and joining back to the rest of the query.

### Changed (behavior)

- **`:db/retractEntity` retracts inbound references (#326), on all three
  backends**, as Datomic does: every live datom whose value is a ref to the
  retracted entity is retracted in the same transaction. The referring entity
  itself stays. (The `:db/isComponent` cascade is unchanged.)

### Fixed

- **Lookup refs in `:db.fn/cas` / `:db/retractEntity` on the embedded SQLite
  and DuckDB backends (#327)** — PostgreSQL already accepted them.
- **Scripting `q` against an as-of / since db (#328)** works on the embedded
  backend (with or without `:in` inputs); it errored, although the engine has
  had temporal Datalog since 1.8.0.
- **`mentat_explain`, `mentat_query_sql` and `query_view` honour collection,
  tuple and relation `:in` inputs (#330).** They silently dropped them, so the
  returned SQL and plan weren't what `edn_q` runs; a declared but missing input
  is now the same error `edn_q` gives.
- **PostgreSQL `:db/retractEntity` read the append-only log**, so after a
  value was replaced it also re-retracted the superseded value. It now reads
  the current-state projection (as `:db.fn/cas` does).
- **`mentat.attach_turbovec_attribute` (1.13.0) always failed**: it declared
  `turbovec.vector(N)`, but pg_turbovec's type takes no typmod. The dimension
  is now a `CHECK` constraint. Note pg_turbovec indexes need `dim % 8 == 0`.

### Upgrade

`ALTER EXTENSION pg_mentat UPDATE TO '1.14.0';` adds the `:db/fn` attribute
and replaces `attach_turbovec_attribute`. No data migration.

## [1.13.0] — PostgreSQL ergonomics: deprecation warnings, trusted install, pg_fts & pg_turbovec

PostgreSQL-side improvements from a Datomic-team evaluation (Codeberg issues
#327, #329, #331, #332). No engine, storage, or query-semantics change.

### Added

- **Optional pg_fts integration** (issue #332): `mentat.has_pg_fts()` and
  `mentat.create_fts_index(attr, regconfig)` build a BM25 index
  (`USING fts (to_ftsdoc(…))`) on a `:db.type/string` attribute when the
  first-party [pg_fts](https://codeberg.org/gregburd/pg_fts) extension
  (PostgreSQL 17+) is installed. A soft dependency: `:db/fulltext` still works
  via the built-in `tsvector`/GIN path when pg_fts is absent.
- **Optional pg_turbovec integration** (issue #332):
  `mentat.has_pg_turbovec()`, `mentat.attach_turbovec_attribute(attr, dim)`,
  and `mentat.create_turbovec_index(attr, ops)` manage a per-attribute
  `turbovec.vector` aux table and TurboQuant index, mirroring the existing
  pgvector helpers, when [pg_turbovec](https://codeberg.org/gregburd/pg_turbovec)
  is installed.

### Changed

- **Deprecation warnings** (issue #329): `mentat_transact`, `mentat_query`,
  `mentat_pull`, and (in `script` builds) `mentat_eval` now raise a
  one-time-per-session `WARNING` pointing at their canonical `edn_*`
  replacement, then delegate as before. Only these four names are deprecated;
  the other `mentat_*` functions have no `edn_*` equivalent and are unchanged.
- **Trusted install** (issue #331): the packaged `pg_mentat.control` now sets
  `trusted = true`, so a non-superuser can `CREATE EXTENSION pg_mentat`.
  *(Correction, 1.16.0: this does not work. See 1.16.0's Known issue and
  #331.)* pgrx
  0.17 rejects `trusted` in the source control file, so the release workflow
  and the Nix install phase inject it into the shipped artifact (PostgreSQL
  accepts it).

### Clarified

- Lookup refs in `:db.fn/cas` / `:db.fn/retractEntity` (issue #327) already
  work on the **PostgreSQL** backend (`resolve_entity_place` resolves
  `[:unique/attr value]`); a regression test now pins this. The gap remains
  only on the embedded SQLite backend.

### Upgrade

`ALTER EXTENSION pg_mentat UPDATE TO '1.13.0';` replaces the three deprecated
wrappers with warning-emitting versions and adds the pg_fts / pg_turbovec
helpers. No data migration.

## [1.12.0] — the embedded engine is published to crates.io

The SQLite engine's crates are published to crates.io for the first time. No
engine, storage, or SQL behaviour changed; this is a packaging release.

### Changed

- **The workspace crates were renamed to unused crates.io names.** The
  *library* names are unchanged, so `use mentat::…`, `use edn::…`, `use
  gc::…`, `use core_traits::…` and the rest keep compiling untouched. Only the
  package name (what you put in `[dependencies]`) changed:

  | Was | Now on crates.io | Library (unchanged) |
  |---|---|---|
  | `mentat` | `mentatdb` | `mentat` |
  | `edn` | `mentat_edn` | `edn` |
  | `gc` / `gc_derive` (vendored) | `mino_gc` / `mino_gc_derive` | `gc` / `gc_derive` |
  | `core_traits`, `db_traits`, `sql_traits`, `public_traits` | `mentat_core_traits`, … | unchanged |
  | `query_algebrizer_traits`, `query_pull_traits`, `query_projector_traits` | `mentat_query_algebrizer_traits`, … | unchanged |

  `mentat`, `edn`, `gc`, `gc_derive` were already taken on crates.io by
  unrelated crates; the four generic `*_traits` names were too generic to
  claim. The 22 embedded crates all share this release's version (the vendored
  `mino_gc` / `mino_gc_derive` keep their upstream `0.5.x`).

- **Depending on mentat from crates.io:** add `mentatdb = "1.12"`. The crate is
  still imported as `mentat`. A git dependency now needs
  `mentat = { package = "mentatdb", git = … }`.

### Not published

- `pg_mentat`, `mentatd`, the SQLite and DuckDB loadable extensions, the FFI
  library, and the benchmark runner stay unpublished (`publish = false`).
  pg_mentat continues to ship on PGXN and the DuckDB extension on the DuckDB
  Community registry.

### Upgrade

`ALTER EXTENSION pg_mentat UPDATE TO '1.12.0';` is a no-op (from 1.11.1).

### Docs

- README: projects that embed mentat should set `LIBSQLITE3_FLAGS` (drop
  `SQLITE_ENABLE_MEMORY_MANAGEMENT`) in their own `.cargo/config.toml`. This
  repo's setting doesn't apply to downstream builds, and without it concurrent
  readers share one page-cache lock.

## [1.11.1] — Nix derivations named after the real version

Packaging and docs only; no engine, storage or SQL change.

### Fixed

- **Nix: `pg_mentat-pg<N>` derivations were named after version 1.6.2**
  (`mentat-cli` / `mentatd` after 1.6.1) on every release since at least
  1.9.1. `flake.nix` hardcoded both versions and they were never bumped. The
  extension itself was correct (the control file drives `CREATE EXTENSION`),
  but store-path names, `nix path-info` and provenance/SBOM tooling reported
  the wrong version. The flake now reads the extension version from
  `pg_mentat.control`'s `default_version` and the cargo version from
  `Cargo.toml`. A `version-sync` flake check and a CI step fail if the two
  disagree or a derivation's version doesn't match the control file. Reported
  by the solnix.io infra team.
- **Release gate:** a tag is refused unless `Cargo.toml`, `pg_mentat.control`,
  `pg_mentat/Cargo.toml` and `META.json` all carry the tag's version.

### Docs

- The README, `crates/duckdb/README.md` and the DuckDB registry description
  (`crates/duckdb/community-extensions/description.yml`) now describe the
  DuckDB extension's storage as DuckDB tables, with examples that run against
  1.11.0. They still described the pre-1.11 SQLite file.
- README: building pg_mentat with Nix needs `--option sandbox relaxed` (the
  derivation fetches crates at build time, so it sets `__noChroot`), and the
  flake has no `pg13` output (nixpkgs dropped PostgreSQL 13).

### Upgrade

`ALTER EXTENSION pg_mentat UPDATE TO '1.11.1';` is a no-op (from 1.11.0).

## [1.11.0] — the DuckDB extension stores its datoms in DuckDB

### Changed (breaking for the DuckDB extension)

- **The DuckDB extension keeps its data in DuckDB.** `edn_t` / `edn_q` /
  `edn_pull` / `edn_eval` used to embed mentat's SQLite engine and write a
  separate SQLite file. They now store in tables of the DuckDB database the
  extension is loaded into:
  - **A store is a DuckDB schema.** `mentat` holds the `'default'` store; any
    other name maps to `mentat_<name>_<hash>`. Its `datoms`,
    `timelined_transactions` (+ the `transactions` view), `idents`, `schema`
    and `known_parts` are ordinary DuckDB tables. Plain SQL can read them, and
    they persist and checkpoint with the database.
  - **No SQLite file is ever opened.** SQLite isn't in the release binary
    either: the shared engine crates depend on rusqlite, but the linker drops
    it as unused (0 `sqlite3_*` symbols, vs 226 in 1.10.3; 7.0 MB vs 9.2 MB).
  - **Same SQL surface and JSON shapes.** The first argument is now a store
    name. A path such as `'/tmp/demo.mentat'` still works, but as a name: it
    becomes its own schema in the current database, not a file.
  - **Old data isn't migrated.** Stores written by 1.10.x are SQLite files and
    aren't read automatically. Re-transact their data, for example by dumping
    it with the mentat CLI.
- **Transactions:** every `edn_t` commits its own DuckDB transaction; it isn't
  part of a caller's `BEGIN … ROLLBACK`. Calls are serialized on one internal
  connection, which is opened when the extension loads.
- **`edn_eval`:** `(mentat.store/q ...)` on an as-of / since db value now runs
  temporal Datalog. `mentat.store/with` (speculative transact) isn't supported
  on DuckDB stores and returns an error.

### Internals

The extension reuses mentat's engine (transactor, algebrizer, projector,
pull) through a storage seam rather than a second engine. The design is in
`docs/duckdb-native-storage-plan.md`.
- **Storage seam:** `mentat_sql::SqlConn` / `SqlValue`, and `MentatStoring` as
  the transactor's whole storage interface. SQLite's SQL is unchanged.
- **New crate `mentat_duckdb_store`:** the DuckDB schema and the DuckDB SQL.
- **Value columns:** `v` is a `UNION(i BIGINT, d DOUBLE, s VARCHAR, b BLOB)`
  using SQLite's storage-class mapping, with plain typed copies (`v_i`, `v_d`,
  `v_s`) for filters, joins and comparisons.
- **Tests:** a differential test runs the same transactions and 60 queries
  (now, as-of and since every transaction) on the SQLite engine and on DuckDB
  and requires identical results. The shared scripting model suite also runs
  on DuckDB.

### Performance

Versus 1.10.3 on the same data, one client
(`benchmarks/results/duckdb-native-*/findings.md`).
- **Faster at 1M datoms:** aggregates 5.5x, as-of 3.5x, ref traversal 2.2x,
  since 1.9x and bulk load 2.8x. The store is 26% smaller.
- **Slower:** point lookups, pull and `:in` bindings take 3-8 ms instead of
  about 1 ms, and single-datom transactions run at about 55/s instead of
  180/s. These are per-statement DuckDB costs, and DuckDB has no index on
  values.

### Fixed

- **A store's schema type broke WAL replay.** On DuckDB 1.5.6, a type created
  in a non-`main` schema makes WAL replay fail ("Schema with name ... does not
  exist"). The value type is now written inline, and a test reopens a store
  from an un-checkpointed WAL.

### Known gaps

- **Fulltext:** `:db/fulltext` values are stored as plain strings, not
  tokenized. `(fulltext ...)` queries aren't supported on DuckDB stores.
- **One connection:** concurrent calls in one DuckDB process run one at a time.
- **Stores live in the loading database:** a store can't yet be placed in a
  different `ATTACH`ed database.

### Upgrade

`ALTER EXTENSION pg_mentat UPDATE TO '1.11.0';` is a no-op; pg_mentat didn't
change.

## [1.10.3] — DuckDB extension: DuckDB v1.5.6, macOS build

The DuckDB extension now targets **DuckDB v1.5.6** (duckdb-rs `~1.10506.0`),
the version the DuckDB Community Extensions registry builds and tests against.
It is built on the unstable C API, so a v1.5.6 binary loads only into DuckDB
v1.5.6. Earlier mentat DuckDB builds (v1.5.5) do not load into v1.5.6, and this
one does not load into v1.5.5. That is why the registry's Windows test failed
("built specifically for DuckDB version 'v1.5.5' ... this version of DuckDB is
'v1.5.6'").

### Fixed

- **DuckDB, macOS:** the extension build failed with `FileNotFoundError` on
  `./target/aarch64-apple-darwin/release/libmentat_duckdb.dylib`.
  `crates/duckdb/Makefile` *assigned* `TARGET_INFO=-p mentat_duckdb`, which
  replaced the `--target <triple>` that extension-ci-tools sets for the macOS
  cross builds, so cargo wrote to `./target/release/` while the copy step read
  `./target/<triple>/release/`. It now appends (`TARGET_INFO += ...`). 1.10.2's
  platform-specific library names were needed but did not fix this on their own.

### Upgrade

No pg_mentat change. `ALTER EXTENSION pg_mentat UPDATE TO '1.10.3';` from 1.10.1
is a no-op edge (`pg_mentat--1.10.1--1.10.3.sql`). There was no pg_mentat 1.10.2
release.

## [1.10.2] — DuckDB extension: fix Windows & macOS build

The DuckDB community-extension build failed on Windows and macOS while
succeeding on Linux. The Rust code compiled cleanly on every platform; the
failure was in the artifact-copy step of `crates/duckdb/Makefile`, which
hardcoded the Linux shared-library suffix:

```
FileNotFoundError: ... './target/release/libmentat_duckdb.so'
```

The crate's cdylib package is `mentat_duckdb`, so cargo emits
`libmentat_duckdb.dylib` on macOS and `mentat_duckdb.dll` on Windows (no `lib`
prefix), never a `.so` there. The Makefile overrode `RUST_LIBNAME` (the source
artifact cargo produces) to a fixed `libmentat_duckdb.so` and also overrode
`EXTENSION_LIB_FILENAME` (the copy destination), clobbering the per-platform
names the pinned `extension-ci-tools` makefiles already compute.

Fix: make the `RUST_LIBNAME` override platform-specific (`.so` / `.dylib` /
`.dll`, keyed on `OS` / `DUCKDB_PLATFORM`), and stop overriding
`EXTENSION_LIB_FILENAME` so `base.Makefile`'s correct per-platform destination
(`libmentat.so` / `libmentat.dylib` / `mentat.dll`) is used. Linux is
unaffected; Windows and macOS now find the artifact and build. No engine,
query, or storage behaviour changed — this is a build-tooling fix only.

### Upgrade

Not published as a release (its release run was cancelled), and it bumped only
the workspace crates, not pg_mentat, so there is no pg_mentat 1.10.2. The macOS
build still failed; see 1.10.3.

## [1.10.1] — re-release of 1.10.0

1.10.0's release build never published: the SQLite and DuckDB extension smoke
tests failed on Ubuntu CI runners in a check that counts the session's open
handles on the store file (it assumed bash runs `.system` commands; Ubuntu's
dash runs them differently). Only the test scripts changed. Everything in
1.10.0 below ships in 1.10.1.

### Upgrade

`ALTER EXTENSION pg_mentat UPDATE TO '1.10.1';` from 1.9.0, 1.9.1 or 1.10.0.
From 1.10.0 it changes nothing; from 1.9.x it is the 1.10.0 upgrade below.

## [1.10.0] — automatic indexes, faster count, stable at scale

The fixes for everything the 1.9.0 scale benchmark found
(`benchmarks/results/scale-2026-09-27T010840Z/`), with before/after runs in
`benchmarks/results/{pg-autoindex,embedded-fixes,ext-cache,duckdb-quack}-*`.

### Added

- **Automatic index management** on both engines. Mentat creates value indexes
  where queries need them and drops the ones it created once they go unused.
  - PostgreSQL: every `current_*` table gets an AVET index `(store_id, a, v, e)`.
    `mentat.auto_index` = `off` | `schema` (default) | `adaptive`; in `adaptive`
    mode, range-filtered history attributes get partial indexes, tracked in
    `mentat.managed_indexes` and dropped after `mentat.auto_index_idle_window`
    (7 days) without scans. `mentat_tune_indexes(dry_run)` reports or applies
    the changes. Tuning never blocks a transaction (`lock_timeout`, skip and log).
  - Embedded: `:db/unique` attributes and `:db/index` refs get a usable value
    index in the default mode (the schema's old partial AVET indexes never matched
    mentat's SQL). `AutoIndex::Adaptive` adds per-attribute indexes after repeated
    value-filtered queries, rejects unselective ones, and drops idle ones.
    `Store::tune_indexes`, `Store::set_auto_index`, `MENTAT_AUTO_INDEX`. Only
    indexes in the `mentat_managed_indexes` registry are ever dropped.
- **`edn_q_rows(query, inputs)`** (PostgreSQL): streams one JSONB array per row,
  for results too large for `edn_q`'s single JSONB value.
- **DuckDB as a server**: `crates/duckdb/server/serve.sh` runs mentat inside a
  long-lived DuckDB Quack server (`quack_serve`, token auth, localhost by
  default), so clients without mentat send `edn_q`/`edn_t` over `quack_query`.
  Measured: each call costs about 2.2 ms over in-process DuckDB (Quack opens three
  TCP connections per call), so in-process with the store cache is always faster;
  Quack's hard-coded listen backlog of 5 causes 1-5 s stalls from about 32
  clients. See the DuckDB README.
- **CLI**: `.q` takes the same options JSON as SQL `edn_q` (`inputs`, `asOf`,
  `since`), plus `.pull`, `.eval` (`--features mino`), `.tune` / `.tune!`, and
  a batch mode (`-e`, `--file`, piped stdin).
- **Scripting**: `(mentat.store/q db query arg1 …)` binds `:in` inputs, and the
  shared Datomic model suite now covers inputs, history patterns, `cas` and
  `retractEntity` on every backend.
- `mentat::options_from_json`: one parser for the options JSON, shared by the
  CLI and both extensions. `Store::q_explain_temporal`.

### Changed

- **Aggregates follow Datalog set semantics on PostgreSQL** (as Datomic and the
  embedded backend already did): `sum`, `avg` and `count` of a value variable
  aggregate the *set* of bindings. `(sum ?heads)` over heads 1, 1, 1, 3 is now 4
  (was 6); add `:with ?e` for the old result. `:with` is now honoured (it was
  ignored), `count-distinct` works (it was rejected), and `sum`/`avg` over doubles
  work.
- The embedded store's schema is version 3. Older stores upgrade once on open
  (about 20 s for 10M datoms): a covering history index, persisted partition
  high-water marks, and the value indexes above.
- Embedded SQLite connections use file-backed temp storage (`temp_store=1`,
  was 2): in-memory sorting made repeated large `GROUP BY`s on one connection
  slower every time. `MENTAT_TEMP_STORE=2` restores it (e.g. for Android).
- Builds in this repo compile the bundled SQLite without
  `SQLITE_ENABLE_MEMORY_MANAGEMENT` (`.cargo/config.toml`), which put every
  connection behind one global page-cache lock. Every connection also sets
  `mmap_size` (`MENTAT_MMAP_SIZE`, default 1 GiB), which helps downstream builds
  that don't use this repo's config.
- The `mentat.max_result_rows` and `mentat.temp_file_limit` errors now name the
  setting and suggest a value.

### Fixed

- **Embedded:** a transaction of 5,461 or more datoms panicked; an interrupted
  query panicked and left the Store's lock poisoned; as-of queries took over 20 s
  (no history index); `Store::open` scanned the whole transaction log (16 s at 10M
  datoms, now 50 ms); concurrent readers ran slower than one.
- **PostgreSQL:** `get-else` always returned the default, `missing?` matched
  everything, and the attribute pushdown never fired, because attribute idents
  were looked up as `::ns/attr`.
- **PostgreSQL:** a 5-place `[?e ?a ?v ?tx ?added]` pattern now reads the
  transaction log (it saw only current state unless the caller also passed
  `{"history": true}`); an integer `:in` input for a ref attribute's value now
  matches the entity (it was compared as a long and matched nothing); and a
  declared `:in` binding with no input value is an error instead of being
  silently ignored. `mentatd`'s `:q` path had been dropping query args because
  of that last one.
- **Embedded:** under constant readers the SQLite WAL grew without bound (442 MB
  after 120 s of 32 readers + 1 writer; reads slowed 20x on a 1.37 GB WAL). After
  a commit, a writer now restarts a WAL past `MENTAT_WAL_RESTART_BYTES` (default
  64 MiB).
- **SQLite and DuckDB extensions:** every call reopened the store, so bulk loads
  were quadratic and a point lookup took 466 ms at 1M datoms (5 s at 10M). Each
  thread now caches its open stores per path and reopens one when another
  connection has committed: 0.63 ms at 1M datoms, 1.1 ms at 10M.

### Performance (p50, v1.9.0 → 1.10.0, c7i.8xlarge)

| | s (1M datoms) | m (10M datoms) |
|---|---|---|
| PG point lookup | 0.43 → 0.19 ms | 1.65 → 0.19 ms |
| PG count by state (q3) | 112 → 9.2 ms | 1428 → 58 ms |
| PG read mix, 32 clients | 27.6K → 32.6K ops/s | 12.5K → 30.7K ops/s |
| Embedded point lookup | 0.070 → 0.019 ms | 0.515 → 0.019 ms |
| Embedded count (q3) | 102 → 31 ms | 1352 → 372 ms |
| Embedded as-of | 20.8 s → 88 ms | >20 s → 1.04 s |
| Embedded read mix, 32 clients | 6.8 → 2,095 ops/s | timed out → 157 ops/s |

Costs: the embedded store is about 28% larger and bulk loads about 27% slower,
from the new history and value indexes.

### Known gaps

- `:db/retractEntity` doesn't retract references to the entity (Datomic does),
  and `cas`/`retractEntity` don't take lookup refs, on either backend.
- The embedded scripting `q` still refuses an as-of/since db.
- PostgreSQL `mentat_explain` / `mentat_query_sql` ignore collection `:in`
  inputs, and a 5-place history pattern inside `not` or a rule body still reads
  current state.
- `edn_q_rows` builds the whole result within one call (it avoids the single
  JSONB value limit, but isn't row-at-a-time streaming).
- Quack's listen backlog (5) limits the DuckDB server under bursts; the SQLite
  and DuckDB extensions cache one store per thread, so a Quack server can hold up
  to ~128 connections per store.

### Upgrade

`ALTER EXTENSION pg_mentat UPDATE TO '1.10.0';` from 1.9.0 or 1.9.1 (1.9.0
goes through 1.9.1's pg_dump fix). It builds an AVET index on each
`current_<type>` table, so on a large store it takes a while and blocks writes
while it runs. The embedded store upgrades itself on first open (a one-time
index build; about 20 s at 10M datoms).

## [1.9.1] — pg_dump now includes mentat's data

### Fixed

- **PostgreSQL: a `pg_dump` of a database using pg_mentat restored every store
  EMPTY.** All mentat tables are extension members, and `pg_dump` dumps the data
  of an extension member only when the table is registered with
  `pg_extension_config_dump()`. None were, so a logical backup carried the schema
  and none of the datoms, transactions, attributes or idents. Found on a
  production database whose nightly `pg_dump` held data for 0 of 28 mentat
  tables. 1.9.1 registers every member table and sequence (install:
  `sql/27_dump_config.sql`; upgrade: `pg_mentat--1.9.0--1.9.1.sql`). The six
  tables `CREATE EXTENSION` seeds are registered with a filter that excludes the
  seed rows, so `pg_restore` into a fresh database does not collide with them.
  Tested: a store created on 1.9.0, upgraded in place to 1.9.1, dumped and
  restored into a new database answers the same queries and accepts new writes.
  Physical backups (`pg_basebackup`, WAL archiving) were never affected.

### Upgrade

`ALTER EXTENSION pg_mentat UPDATE TO '1.9.1';` — no schema or data change. Take
a fresh `pg_dump` afterwards; dumps made before the upgrade do not contain the
mentat data.

## [1.9.0] — one SQL surface (`edn_*`) on SQLite, PostgreSQL and DuckDB

### Changed — renamed functions

- The core SQL functions are now `edn_t` (transact), `edn_q` (query), `edn_pull`
  and `edn_eval` (mino scripting) on every backend.
- **PostgreSQL:** `mentat_transact`, `mentat_query`, `mentat_pull` and
  `mentat_eval` still work as deprecated SQL wrappers around the new names and
  will be removed in a future major release. `ALTER EXTENSION pg_mentat UPDATE TO
  '1.9.0'` adds the new names to a 1.8.0 install (tested both with and without
  the `script` feature). The `mentat.q` / `mentat.t` / `mentat.pull` aliases now
  call the new names, and `mentat_query`'s `inputs` argument now defaults to
  `'{}'`.
- **DuckDB (breaking):** `mentat_transact` and `mentat_query` are gone, replaced
  by `edn_t` and `edn_q` with no aliases (the extension hadn't been published yet).
  The placeholder `mentat_hello()` is removed.
- **DuckDB (breaking):** `edn_q` now returns strings as plain text (`Alice`).
  Before, it returned them with the quotes included (`"Alice"`), so joins against
  native `VARCHAR` columns found no matches. Keywords keep their leading colon.

### Added

- **SQLite loadable extension** (`crates/sqlite/ext`, `libmentat_sqlite.so`): the
  same four functions for any SQLite host (`.load` in the `sqlite3` CLI,
  `load_extension` in Python, and so on). `edn_q` returns pg_mentat's JSON shape,
  so `json_each(edn_q(...))` joins against native tables. The functions are
  `SQLITE_DIRECTONLY`, and host SQLite 3.30 or newer is required. The extension
  embeds its own copy of the engine and SQLite and exports only its init symbol.
- **DuckDB:** `edn_pull` (JSON in pg_mentat's shape) and `edn_eval` (sandboxed
  mino, on by default) are new. `edn_q`'s options argument now works; before, it
  was read and ignored.
- **Options JSON on every backend:** `{"inputs": [...]}` binds `:in` forms by
  position, `{"asOf": tx}` and `{"since": tx}` query the database as of or since a
  transaction. Inputs can mix scalars with collection, tuple and relation
  bindings (`:in ?age [?name ...]`) through the new `QueryInputs::merge`.
- `mentat::script::Interpreter::with_default_path(path)`: a sandboxed interpreter
  where `(mentat.store/open)` with no argument opens `path`.

### Fixed

- **PostgreSQL:** reactive subscription triggers called `mentat_query` with one
  argument, which no function accepted, so every subscription failed when its
  trigger fired. They now call `edn_q(query, '{}')`.
- **PostgreSQL:** `mentat_query_stats` and `mentat_slow_queries` now count calls
  to the new `edn_*` names.
- **mentatd** sends the new function names.

## [1.8.0] — 2026-09-26 — DuckDB backend + embedded feature parity

### Added

- **DuckDB extension (`crates/duckdb`, `mentat_duckdb`)** — a third way to use
  mentat, alongside the embedded SQLite library/CLI and the PostgreSQL
  extension. Load it into DuckDB (`LOAD mentat;`) and query the embedded mentat
  store from SQL: `mentat_transact(db_path, edn)` (scalar, returns a JSON
  tx-report) and `mentat_query(db_path, query, inputs)` (table function,
  returns rows), so Datalog results join against native DuckDB tables. Built
  with duckdb-rs against **DuckDB v1.5.5** (pinned via the unstable C API); the
  first cut embeds the SQLite store and a DuckDB-native storage backend is
  future work. See `docs/duckdb-extension-plan.md`.
- **Embedded (SQLite) temporal + input parity with the PostgreSQL backend**:
  - History patterns `[?e ?a ?v ?tx ?added]` in `:where`, over the transactions
    log (assertions and retractions).
  - Historical queries: `Store::q_once_as_of(tx, …)` / `Store::q_once_since(tx, …)`
    (and the `Conn` equivalents) evaluate a query against the database as of, or
    since, a transaction.
  - Non-scalar `:in` bindings — collection `[?x ...]`, tuple `[?a ?b]`, and
    relation `[[?a ?b]]` inputs (previously accepted by the parser but dropped).
- **`mentat-script` shared crate (`crates/script`)** — the mino `mentat.store/*`
  scripting layer, previously duplicated in the SQLite and PostgreSQL backends,
  is now one crate behind a `ScriptBackend` trait, exercised by a single model
  test suite that runs against both backends (and an in-memory fake). The
  sandboxed, resource-limited `mentat_eval` on the PostgreSQL side is unchanged.

### Changed

- The scripting `transact` tx-report now carries `:mentat.store/db-after` on
  both backends (previously PostgreSQL only) — the Datomic-faithful shape.

## [1.7.0] — 2026-09-26 — merged repository

### Changed

**One repository, two storage backends.** The `mentat` (embedded, SQLite) and
`pg_mentat` (PostgreSQL extension) projects, which already shared their EDN
front-end and Datalog query engine, are now one repository at
`codeberg.org/gregburd/mentat`. The tree is a single Cargo workspace under
`crates/`: the shared front-end (`edn`, `core-traits`, `core`), the mino
scripting interpreter (`mino`, maintained here now that upstream mino is
archived), the SQLite side (`crates/sqlite/*`), and the PostgreSQL side
(`crates/pg/pg_mentat`, `crates/pg/mentatd`). One toolchain, one lockfile, one
nix flake, and one CI gate (Forgejo on Codeberg; GitHub Actions on the mirror
publishes). `pg_mentat`'s full git history is preserved under `crates/pg/`.

Entries below this line and dated on/before 2026-09-24 are the `pg_mentat`
history; the condensed embedded-`mentat` (0.x) history follows at the end.

### Added

- **Embedded (SQLite) transaction functions `:db.fn/cas` and
  `:db/retractEntity`** (both `:db.fn/*` and `:db/*` spellings). `cas` reads the
  current value inside the write transaction and aborts the whole transaction
  with a typed `CasMismatch` error on mismatch; `retractEntity` retracts every
  datom with the entity as subject and recurses through `:db/isComponent`
  children. The PostgreSQL backend already had these.
- **Reconciled front-end grammar** shared by both backends: 5-place history
  patterns `[?e ?a ?v ?tx ?added]`, source variables in `:in` (`:in $ …`),
  plain (non-namespaced) keywords as pattern values (`[?e :status :done]`), and
  `:rules`/`:with [[…]]` rule definitions. The embedded algebrizer accepts the
  new shapes it can serve and returns a clear, typed error for the ones still
  PostgreSQL-only (history/as-of `q`, non-scalar `:in` bindings — planned for
  the embedded side in a later release).
- **mino refreshed to upstream's final release (`9c65bb50`)**, now maintained in
  this repository: `#uuid` reads to a real UUID value and round-trips, `#inst`
  prints as a reader literal, `read-string`, classed/keyword `catch`, regex
  lookahead, a distinct `delay` type, a pluggable store backend seam, and new
  `core.clj` helpers. BigDecimal literals remain deferred.

### Fixed

- **Deeply nested EDN no longer crashes the server.** The shared parser rejects
  input nested deeper than 256 levels before recursing, so a hostile or
  accidental deep value can no longer overflow the backend's stack (it returns a
  parse error). This shipped for the extension in 1.6.2 and is now in the merged
  front-end.
- **mino is stack-safe on adversarial data**: the reader, printer, structural
  equality, hashing, and comparison are bounded (depth caps, an iterative
  equality worklist, printer cycle detection) and the garbage collector marks
  iteratively, so deeply nested or self-referential values error cleanly instead
  of aborting the process. Interpreter recursion is trampolined (constant stack
  for `loop`/`recur` and mutual recursion).
- **Reachable `unimplemented!()` panics in the embedded query engine** (query
  algebrizer, projector, and the destination cache) are now typed errors or
  documented-unreachable arms, so an unsupported query shape returns an error
  rather than panicking.

### Security

**`mentat_eval` is now sandboxed and resource-limited.** The optional mino
scripting surface (`mentat_eval(TEXT)`, behind the `script` cargo feature, added
in 1.6.0) built its interpreter with `mino_rs::Interpreter::new()`, which
installs host-filesystem primitives (`slurp`, `spit`, `rm-rf`, `mkdir-p`,
`file-exists?`) and a file-backed store, and imposed no CPU, memory, or stack
limit. Because the extension issues no `REVOKE`, `EXECUTE` on `mentat_eval` is
granted to `PUBLIC`, so any role that could call it — in a build that enabled
`--features script` — could read or delete files as the server's OS user, pin a
backend forever with `(loop [] (recur))`, exhaust memory with `(range 1e11)`, or
crash the whole server into recovery with deep non-tail recursion.
**No shipped artifact was affected:** `script` is off by default and none of the
flake, Dockerfile, or release workflow in the 1.6.0–1.6.2 builds enabled it —
only someone who built with `--features script` themselves was exposed.

`mentat_eval` now builds a **sandboxed** interpreter
(`mino_rs::Interpreter::sandboxed()`): the language, regex, bignum, atoms and
the SPI-backed `mentat.store/*` surface remain, but every host-filesystem prim
and the file-backed store are absent (unbound). Three `PGC_SUSET` GUCs bound
each call — `mentat.script_max_steps` (10,000,000), `mentat.script_max_heap_bytes`
(64 MiB), `mentat.script_max_depth` (2000) — throwing an `:eval/limit` error
instead of hanging, exhausting memory, or overflowing the stack; being
`PGC_SUSET`, an ordinary role cannot raise them for its own session. An
interrupt check hook wires `statement_timeout` and `pg_cancel_backend()` into
the interpreter, and `stack_is_too_deep()` as a second line against runaway
recursion. `mentat_eval` remains intentionally callable by every role (no
`REVOKE`) and is deliberately **not** `SECURITY DEFINER`: a script runs through
SPI as the calling role, so it reaches only the stores that role can already
query with `mentat_query`/`mentat_transact`, gaining no privilege.

## [1.6.2] - 2026-09-24

### Security

**Deeply nested EDN crashed the server.** The EDN parser recursed once per
nesting level, so input nested a few thousand levels deep overflowed the
backend's stack. The backend died with SIGSEGV and the postmaster terminated
every server process and ran crash recovery, disconnecting all clients. Any role
that can call `mentat_query`, `mentat_transact`, `mentat_pull`,
`mentat_pull_many`, or cast text to `mentat.edn` could trigger it; in principle
that is every role (in practice only superusers before this release, because of
the `temp_file_limit` bug below). For example, a query whose `:where`
clause held a vector nested 3,000 deep. All earlier releases are affected.

The parser now rejects input nested deeper than 256 levels, before parsing,
with an ordinary error (`expected nesting depth at most 256`). The `mentat.edn`
type's existing 100-level limit is now also checked before parsing; it was
previously checked afterwards, too late to help. Real queries and
transactions are unaffected: the deepest one in the test suite nests 5 levels.
Regression tests cover each entry point above, and the fix is in the shared
`edn` crate, so the embedded `mentat` crate gets it too.

### Fixed

**`mentat_query` failed for every role that isn't a superuser.** Each query
sets a few transaction-local limits and planner hints first, including
`temp_file_limit`, which only superusers may set. Since 1.5.3 that was done in a
way that turned the refusal into an error, so any non-superuser got
`ERROR: permission denied to set parameter "temp_file_limit"` on every query.
On PostgreSQL 13 and 14 superusers got it too (15+ checks parameter ACLs, which
superusers pass), so on those versions the query path did not work at all. The
test suite runs as a superuser and CI tests only PostgreSQL 16, so neither
showed it. Each limit is now set with the caller's own privilege, like `SET
LOCAL`; one the caller may not set is skipped instead of failing the query.
`mentat.temp_file_limit` therefore only takes effect for superusers; for other
roles, set `temp_file_limit` itself (as a superuser, per role or database). New
test: an ordinary role runs `mentat_query`.

**Instants from `(max ?x)`, `(min ?x)` and other decoded values were off by the
server's UTC offset.** The value decoder formatted `timestamptz` in the
session `TimeZone` but appended a literal `Z`, so on a non-UTC server a stored
`2026-09-08T12:00:00Z` came back as `2026-09-08T08:00:00Z` (America/New_York).
Instants are now converted to UTC before formatting. Found because the 1.6.1
regression test fails on any non-UTC machine; a new test pins two non-UTC
session zones.

### Upgrade

`ALTER EXTENSION pg_mentat UPDATE TO '1.6.2';` — no schema changes.

## [1.6.1] - 2026-09-08

### Fixed

**`(min ?x)` / `(max ?x)` failed on every non-numeric value type.** The
aggregate SQL builder unconditionally cast the decoded value to `::NUMERIC`,
which is correct for `SUM`/`AVG` but wrong for `MIN`/`MAX` — those are defined
on any *ordered* type. As a result the two aggregates worked only on `long`- and
`ref`-valued attributes and raised a raw PostgreSQL cast error
(`invalid input syntax for type numeric: "..."`) on instants, strings,
keywords, booleans, doubles (hex-encoded behind a `d:` prefix), uuids, and
bytes. Reported against 1.6.0 by pg.ddx.io, where two API endpoints used
`(max ?at)` over an instant attribute (one returned HTTP 500; the other
silently fell back to the current clock, masking the error).

`MIN`/`MAX` now order without the numeric cast:

- **long/ref** keep the numeric comparison, so `(max ?n)` returns the numeric
  maximum (`61 > 9`), not the lexicographic one (`"9" > "61"`) — the declared
  `:db/valueType` is known at plan time and selects this arm.
- **every other type** orders on the decoded text, whose rendering is already
  order-preserving by design (instants fixed-width UTC, doubles hex-encoded for
  monotonic sort), so `(max ?at)` returns the newest instant, `(max ?t)` the
  lexicographic-max string, etc.

`SUM`/`AVG` (numeric by definition) are unchanged.

Added a regression test per value type in `aggregate_tests.rs`, including a
`"9" vs "61"` case that pins the long behaviour against future regression.
Qualified with the full `cargo pgrx test` suite (1870 tests) green on PG 16.

## [1.6.0] - 2026-08-29

### Added

**Optional Datomic-in-Clojure scripting surface (`mentat.store/*`), embedding
the pure-Rust [mino-rs](https://codeberg.org/gregburd/mino-rs) interpreter.**
Built with `--features script`, pg_mentat exposes a new `mentat_eval(script
TEXT) -> TEXT` SQL function that evaluates a mino (Clojure-dialect) script and
returns its result as EDN. This mirrors the scripting layer added to the
standalone `mentat` crate, adapted to a Postgres backend: the interpreter is a
plain Rust-heap value built, run, and dropped within one function call, and
every `mentat.store/*` primitive calls pg_mentat's existing engine functions
(`transact`, `query`, `pull`, `entity`) rather than owning any connection.

The `mentat.store/*` namespace implements the Datomic value-and-time model:

- `open` — a conn handle (there is exactly one database).
- `db` — an **immutable database value** (a map carrying `:basis-tx`,
  `:as-of`, `:since`), not a connection. All reads take a db value.
- `transact` — commits; returns a tx report (`:tx-id`, `:tempids`, `:db-after`).
- `with` — a pure **speculative** `db -> db'` that runs the full pipeline in a
  savepoint and rolls back (does not commit).
- `q` / `q-once` — arbitrary Datalog. Because pg_mentat's `mentat_query`
  accepts `asOf`/`since` inputs, **full `q` runs faithfully against a
  historical basis** — an advantage over the standalone Mentat crate, whose
  algebrizer has no as-of query rewrite.
- `pull`, `entity`, `read`, `entities`, `datoms` — reads over a db value.
- `as-of` / `since` — temporal db values.
- Eids resolve from integers, ident keywords, or `[:attr val]` lookup-refs.

JSON engine results are converted back to mino values recursively, restoring
keyword typing and preserving nested pull maps. The feature is **off by
default**: a default-built module pulls and costs nothing, and the
`1.5.7 -> 1.6.0` upgrade edge is a no-op for default installs.

Covered by 21 `#[pg_test]` integration tests (against a real PostgreSQL 16
backend) and 10 pure value-conversion unit tests.

## [1.5.7] - 2026-07-07

### Fixed

**The 1.5.6 upgrade migration was unsafe for stores whose sequences had
already overflowed their bands, and it could not remediate the resulting
entid collisions.** A production operator on 1.5.5 correctly held the 1.5.6
bump after finding their `partition_user_seq` (70M) and `partition_tx_seq`
(26.9M) long ago overflowed the old `[1e4,1e6)` / `[1e6,2e6)` bands (the
sequences were unbounded to bigint-max, so they never failed loud), with
1,568 realized entid collisions — entids used as BOTH a transaction and a
user/schema entity.

- **Unsafe migration.** The 1.5.5→1.5.6 migration did
  `ALTER SEQUENCE … MAXVALUE <fixed ceiling>`, which **errors and aborts the
  whole `ALTER EXTENSION`** when the sequence's `last_value` already exceeds
  that ceiling (`RESTART value (N) cannot be greater than MAXVALUE (m)`).
  1.5.7 ships a **direct `1.5.5→1.5.7` upgrade edge** (PostgreSQL picks the
  shortest path, bypassing the broken 1.5.6 step) and a `1.5.6→1.5.7` edge.
  Both bound each sequence to `GREATEST(intended_ceiling, current_head)` —
  **never below the live head** — so an overflowed store keeps an
  effectively-unbounded ceiling (no break) while in-band stores still get the
  fail-loud ceiling. A `NOTICE` flags any partition left unbounded.
- **Collision diagnostics + repair.** New `mentat.entid_collision_report()`,
  `mentat.entid_collision_count()`, and (opt-in, dry-run by default)
  `mentat.repair_entid_collisions(dry_run, store)`. The repair renumbers the
  colliding **non-tx** entities into fresh user-band ids — rewriting `e`,
  `a`, and incoming ref `v` across the nine log tables + nine current
  projection tables, and the schema/idents catalogs — while the transaction
  keeps its id (its id anchors the `tx` column and basis-t / `:as-of`
  monotonicity, so it must not move). Verify with `entid_collision_count() = 0`.
- **New-layout genesis overlap.** 1.5.6's new user band started at exactly
  `1000000`, the same value as the genesis-transaction sentinel, so the
  first user entity on a fresh store collided with the genesis tx. The user
  band now starts at `1000001`, leaving `1000000` as the lone genesis
  sentinel. (Fresh 1.5.7 installs report zero collisions; a store created
  fresh on 1.5.6 has this one benign collision, which `repair_entid_collisions`
  clears.)

### Upgrading

```sql
ALTER EXTENSION pg_mentat UPDATE TO '1.5.7';
```

Safe on any sequence position (never lowers a MAXVALUE below the live head).
After upgrading, check for pre-existing partition overlap and repair if
needed:

```sql
SELECT mentat.entid_collision_count();              -- 0 == healthy
SELECT * FROM mentat.entid_collision_report();      -- inspect collisions
SELECT mentat.repair_entid_collisions(true);        -- dry run (count only)
-- back up first, then, inside your own transaction:
SELECT mentat.repair_entid_collisions(false);       -- perform the repair
SELECT mentat.entid_collision_count();              -- confirm 0
```

## [1.5.6] - 2026-07-06

### Fixed

- **Entity-id partition sequences are now bounded, and the tx band is no
  longer a time bomb.** The three partition sequences
  (`partition_db_seq`, `partition_user_seq`, `partition_tx_seq`) shipped
  with only `START WITH` and no `MAXVALUE`, so an exhausted partition
  silently issued ids that collided with the next partition's space -- a
  latent entid-space-corruption hazard. Worse, the tx band was
  `[1000000, 2000000)`: one tx id is consumed per `mentat.t`, so a
  write-heavy store (e.g. ~33k tx/day) exhausted it in weeks and then
  `mentat.t` began issuing ids outside its band.

  Fresh installs use a new, disjoint, generous layout, and every partition
  sequence is bounded to its band with `MINVALUE`/`MAXVALUE` so exhaustion
  fails loud (`nextval: reached maximum value of sequence`) instead of
  colliding:
  | partition | band | sequence bound |
  |---|---|---|
  | `db.part/db`   | `[0, 1e6)`     | `MAXVALUE 999999` |
  | `db.part/user` | `[1e6, 1e12)`  | `MAXVALUE 999999999999` |
  | `db.part/tx`   | `[1e12, 2e12)` | `MAXVALUE 1999999999999` |

  This also fixes the intermittent `concurrency_tests` failures
  (`multi_partition_interleaved_allocation`,
  `allocate_entid_uniqueness_per_partition`): the bands are now disjoint by
  construction, and the concurrency test setup resets the sequences so the
  shared-instance / non-transactional-sequence drift between pgrx tests can
  no longer perturb the assertions.

### Upgrading

```sql
ALTER EXTENSION pg_mentat UPDATE TO '1.5.6';
```

Existing stores cannot be re-banded in place (their user ids already sit
directly below the old tx band), so the migration does the safe subset:
it bounds `db`/`user` at their existing band ceilings (fail-loud on
exhaustion) and raises the `tx` ceiling far upward (to 1e12), removing the
exhaustion time bomb without moving any live id. No id is relocated; data
is untouched. Fresh installs get the full new layout.

## [1.5.5] - 2026-07-06

### Fixed

- **VAET index on all value tables.** The transact / lookup-ref resolution
  probe `SELECT e ... WHERE store_id=? AND a=? AND v=?` (resolve an entity
  id from a known attribute+value) fires once per resolvable ref/upsert
  value inside `mentat.t`, on every value type. Only `datoms_ref_new` and
  `datoms_keyword_new` shipped a VAET index `(store_id, v, a, e, tx)`; the
  other seven value tables (`text`, `long`, `double`, `instant`, `uuid`,
  `bytes`, `boolean`) resolved this by scanning the AEVT index on
  `(store_id, a)` and filtering by `v`. On a high-fanout attribute (millions
  of rows per `(store_id, a)`) that scan is pathological. A production
  operator measured ~30x on a 1.1M-row attribute; the probe runs inside
  `mentat.t`, so it directly dominated write-path latency. All nine value
  tables now carry the VAET index. The value column is already part of each
  table's primary key, so there is no new index-row-width risk for text or
  bytes. (Reported with measurements by the agora / pg.ddx.io operator.)
- Added a `schema_introspection` regression test asserting every value table
  has its VAET index, so the gap cannot silently return.

### Upgrading

```sql
ALTER EXTENSION pg_mentat UPDATE TO '1.5.5';
```

The migration creates the seven missing VAET indexes with
`CREATE INDEX IF NOT EXISTS`. **`ALTER EXTENSION` runs in a transaction, so
these cannot be `CONCURRENTLY`** and a plain `CREATE INDEX` takes a write-
blocking `SHARE` lock for the build. On installs with large existing value
tables under heavy ingest, build the indexes `CONCURRENTLY` out-of-band
first (then the migration's `IF NOT EXISTS` builds are no-ops):

```sql
CREATE INDEX CONCURRENTLY IF NOT EXISTS idx_datoms_text_new_vaet
    ON mentat.datoms_text_new (store_id, v, a, e, tx) WHERE added;
-- repeat for long/double/instant/uuid/bytes/boolean as your data warrants
ALTER EXTENSION pg_mentat UPDATE TO '1.5.5';
```

## [1.5.4] - 2026-06-29

### Fixed

- `clippy::let_and_return` in `lookup_by_ident` (the 1.5.3 read-only-SPI
  conversion left a redundant `let result = ...; result`). The 1.5.3 tag's
  `clippy -D warnings` CI job failed on this; the test suites and builds
  passed. CI-only — the compiled module is functionally identical to 1.5.3.

### Upgrading

```sql
ALTER EXTENSION pg_mentat UPDATE TO '1.5.4';
```

No-op migration (no schema change).

## [1.5.3] - 2026-06-29

### Fixed

Completes and corrects the hot-standby read path begun in 1.5.2. No schema
or SQL-object change; compiled-module only.

- **Restored `mentat.q` / `mentat_query` on the primary.** 1.5.2 routed the
  query path through read-only SPI, which flips the transaction read-only
  before `apply_optimizer_hints` runs; its `SET LOCAL` resource hints
  (issued through SPI) were then rejected with "SET is not allowed in a
  non-volatile function", breaking every Datalog query. The resource-limit
  GUCs (`statement_timeout`, `temp_file_limit`, `enable_seqscan`,
  `work_mem`) are now set via `pg_sys::set_config_option` with
  `GUC_ACTION_LOCAL` instead of a SQL `SET`, which is permitted in a
  read-only / recovery transaction and reverts at transaction end.
- **Completed standby coverage of the read path.** The remaining read-side
  store-id / lookup resolutions now use read-only SPI, so they run on a
  hot-standby too: `mentat.pull`, `mentat.entity`, `:as-of` / `:since`
  time-travel queries, `mentat.lookup_by_ident`, and the `has_<ext>()`
  extension-detection helpers. Write paths (transactions, excision,
  entid allocation, cache-generation bump) keep mutable SPI; they cannot
  run on a standby regardless.

### Upgrading

```sql
ALTER EXTENSION pg_mentat UPDATE TO '1.5.3';
```

No-op migration (no schema change); it exists only so the `ALTER EXTENSION`
command succeeds and the recompiled module is picked up.

## [1.5.2] - 2026-06-29

### Changed

Makes the Datalog read query path (`mentat_query` / `mentat.q` / the view
helpers) run on a PostgreSQL hot-standby (read-only replica). The read path
previously used pgrx's mutable SPI (`Spi::connect_mut`), which assigns a
transaction id and fails on a standby with "cannot assign TransactionIds
during recovery". It now uses read-only SPI.

Compiled-module only: no schema or SQL-object change. (Note: 1.5.2's
resource-hint handling broke `mentat.q` on the primary; fixed in 1.5.3 —
prefer 1.5.3.)

### Upgrading

```sql
ALTER EXTENSION pg_mentat UPDATE TO '1.5.2';
```

## [1.5.1] - 2026-06-18

### CI / maintenance release

No schema, SQL-object, or query/transaction behavior changes relative to
1.5.0; the recompiled extension is functionally identical. This release
greens the CI pipeline and refreshes tooling.

### Changed

- CI Rust toolchain pinned to `1.90.0` (was `1.88.0`). pgrx 0.17 uses
  `NonNull::from_mut`, stable since 1.89, so 1.88 failed to compile pgrx.
- `cargo fmt --all` applied across the workspace (the CI format check had
  drifted on ~115 files).
- `tokio-postgres` → 0.7.18 and `postgres-protocol` → 0.6.12 in the
  `mentatd` client, closing RUSTSEC-2026-0178/0179/0180 (DoS). These are
  not in the PostgreSQL extension's runtime.
- Added per-crate `license = "Apache-2.0"` to `mentat_core` and
  `core_traits`.

### Fixed (CI)

- 1.90 clippy lints in production code (`doc_overindented_list_items`,
  `neg_cmp_op_on_partial_ord`; the latter keeps NaN rejection in the
  `geom-within` radius check).
- GitHub `docs` workflow: version-pinned the mdBook download URL; enabled
  GitHub Pages on the mirror.
- Container workflow: build `Dockerfile` (not the nonexistent
  `Containerfile`), added the `demo.sql` the image references, glob the
  versioned base SQL, and test by querying the running image (the lean
  runtime image has no Rust toolchain).
- `cargo pgrx test` jobs (GitHub and Nix): install into a writable
  pgrx-managed PostgreSQL rather than a root-owned system / read-only
  nix-store one, which had caused every test to abort.
- Security-audit job: added `deny.toml` (license allow-list + advisory
  triage) and `--ignore` for the four advisories with no clean fix
  (transitive via pgrx / prometheus).
- Optional-extension test suites (pgvector, rum, fuzzystrmatch, pg_trgm):
  route the speculative `CREATE EXTENSION` through a subtransaction helper
  so a missing third-party extension skips cleanly instead of poisoning
  the test transaction.
- Nix flake: `export -f` the dev-shell helpers; writable `CARGO_HOME` /
  `PGDATA`; provide `pg_config` via `postgresql.pg_config`; add
  readline/zlib/icu `.dev` outputs for from-source PG builds.

### Upgrading

```sql
ALTER EXTENSION pg_mentat UPDATE TO '1.5.1';
```

The migration is a no-op (no schema change); it exists only so the
`ALTER EXTENSION` command succeeds.


### The "Append-Only Datom Log" release

Makes the datom log a true immutable append-only log and adds the
Datomic-compatible `:db/noHistory` attribute class. Driven by the same
production feedback as 1.4.0: the instant-datom bloat was rooted in
(a) an in-place `added`-flip on retraction that violated the datom
model and (b) keeping full history of monotonic timestamps that change
every sync. Both are now fixed structurally.

This is a **storage-model change** with a required upgrade migration
(see Upgrading). Current-time query results are unchanged; the
internal representation of history is not.

### Changed — append-only datom log

- **Retraction no longer flips the prior assertion in place.** A
  retraction is now a new immutable `(e, a, v, tx, false)` datom; the
  original `(e, a, v, tx0, true)` row is preserved unchanged. This
  resolves the 1.4.0 "redundant retraction row" Known Issue at its
  root — the in-place flip *was* the bug; appending the retraction is
  the correct Datomic behavior.
- **Current-time queries read a maintained current-state projection**
  (nine `mentat.current_<type>` tables) instead of resolving
  latest-tx-wins over the full log. `:as-of` / `:since` / history
  queries continue to read the append-only log.
- **`fillfactor` 85/90 → 100** on the nine `datoms_*_new` log tables.
  Append-only tables never update in place, so the reserved
  HOT-update space the old flip required is pure waste.

### Added — current-state projection (the read path)

- Nine `mentat.current_<type>` tables holding only live datoms,
  maintained in lock-step with the log inside each transaction.
- `mentat.current_datoms` view (union over the nine, legacy
  `datoms`-shaped columns) for callers needing current state.
- `mentat.rebuild_current_projection(store)` — repopulate from the log
  (used by the upgrade and for recovery).
- `mentat.verify_current_projection(store)` — returns the count of
  rows where the projection disagrees with a fresh latest-tx-wins
  resolution of the log; `0` means consistent. Used as the cutover
  safety gate and in tests.

### Added — `:db/noHistory` attributes

- Datomic-compatible `:db/noHistory true` attribute flag. A noHistory
  attribute keeps **only the current value**: each assertion
  physically replaces the prior value in the log and projection
  instead of appending a retraction + assertion. The structural fix
  for monotonic-attribute bloat (`:last-seen` / `:observed-at`):
  10 updates leave 1 log row, not ~20.
- Per-attribute and per-cardinality (one and many). Current-time
  queries behave identically to a normal attribute; `:as-of` sees
  only the current value (the trade for zero bloat).

### Fixed (exposed by the conversion)

- `:db.fn/cas` read the current value via `datoms WHERE added=true`,
  which in the append-only model returns superseded historical
  assertions too. CAS now reads `mentat.current_datoms`.
- `batch_insert_datoms` dedups by full PK `(e,a,v,tx,added)`: CAS
  queues a retraction and the cardinality-one replace path
  independently queues the same one; a single `INSERT ... ON CONFLICT`
  cannot list a key twice.
- `is_duplicate_cardinality_many` reads the projection (presence ==
  live) rather than an `added=true` log scan.
- `pull`, `(fulltext)`, and the extension-search where-fns
  (`(fuzzy-match)`/pg_tre, `(similar-to)`/pg_trgm, `(rum-fulltext)`/rum,
  `(infer-near)`/pg_infer) read the current-state projection, so they
  no longer return values that were replaced or retracted. The
  extension index helpers (`create_trgm_index`, `create_rum_fulltext_index`,
  …) now build on `mentat.current_text` rather than the log table.
- Reverse-reference (`:ns/_attr`) and recursive-reference pull
  traversals read the projection instead of the append-only log.

### Fixed — query/transaction correctness (fail-loud)

- `(pull ?e [...])` inside a `:find` clause is now implemented; it
  previously produced a NULL column. The result nests as a JSON object.
- The `mentat.edn` type's text input parsed nothing (returned NULL for
  all valid EDN); it now round-trips raw EDN via an explicit I/O impl.
- A scalar supplied through `:in` and used only in a predicate (e.g.
  `[(>= ?age ?min)]`) was rejected as unbound; it now binds correctly.
- An unknown transaction op, a malformed assertion, an incomplete
  schema-attribute definition, an unbound `:find` variable, and an
  unknown attribute in a query now all fail loud with a
  `:db.error/*` message instead of silently returning wrong or empty
  results. A bare `:db/ident` (naming a non-attribute entity, e.g. an
  enum value) is no longer mis-flagged as an incomplete attribute.

### Tests

- `current_projection_tests` (8), `no_history_tests` (6) — all green.
- `history_tests::test_hi_many_retract_history` (failing on 1.4.0)
  now passes.
- **Full suite is green: 1829 passed, 0 failed.** The pre-existing
  test debt (108 failures across ~30 suites — obsolete `idx_datoms_*`
  introspection from the storage redesign plus scattered functional
  rot) has been cleared, partly by retargeting stale tests to the
  narrow-table / projection model and partly by the fail-loud fixes
  above (several failures were correct tests guarding real bugs).
- The `1.4.0 → 1.5.0` in-place upgrade is qualified end to end:
  install 1.4.0, load data, `ALTER EXTENSION … UPDATE TO '1.5.0'`,
  then `verify_current_projection(0) = 0` and current-time queries
  return results identical to pre-upgrade.

### Upgrading

```sql
ALTER EXTENSION pg_mentat UPDATE TO '1.5.0';
```

The migration creates the projection tables, retunes the log tables to
`fillfactor=100`, and — **required** — runs
`mentat.rebuild_current_projection(0)` to populate the projection from
the existing log. Without that population step, current-time queries
return nothing. The migration handles it automatically; if you build a
store by other means, call `rebuild_current_projection` yourself.

Pre-1.5.0 history was flip-based; those rows remain as-is. The
projection is rebuilt by latest-tx-wins resolution, which is correct
against both flip-era and append-only-era history. All retractions
going forward are appended, never flipped.

## [1.4.0] - 2026-06-16

### The "Production Throughput & Bloat" release

Driven by production feedback from an 82 GB store used as a
community-stats identity backbone. Focus: `mentat.t()` ingest
throughput, narrow-table autovacuum, and a cheap live-projection read
path. No new query surface; no breaking changes.

### Performance

- **Cardinality-one assertion fast path.** `mentat.t()` previously ran a
  9-way `UNION ALL` probe per cardinality-one datom to find the current
  value (to decide assert / replace / skip). Because the new value's
  type is always known and a cardinality-one attribute's type is fixed,
  the current value lives in exactly one narrow table. The probe is now
  a single indexed lookup on that table's `(store_id, e, a, tx DESC)
  WHERE added` covering index. Measured **~1.8x speedup** (6.2 s -> 3.4
  s) on a 2,000-call cardinality-one re-assertion microbenchmark. The
  residual per-call cost is fixed tx-allocation overhead, amortized by
  batching more facts per `t()`.

### Operations

- **Autovacuum retune on all narrow tables + `transactions`.** The
  previous `autovacuum_vacuum_scale_factor = 0.05` (and the PG default
  0.2) effectively stops triggering on large tables, so they bloat
  without bound — most visibly `datoms_instant_new`, where monotonic
  attributes (`:first-seen` / `:last-seen` / `:observed-at`) are
  re-asserted every sync. All nine `datoms_*_new` tables and
  `mentat.transactions` now ship with `scale_factor = 0` + a fixed
  `threshold = 50000`, so autovacuum fires on a constant dead-tuple
  count regardless of table size. Applied by `CREATE EXTENSION` and the
  1.3.0->1.4.0 upgrade.

### Added — operational + read-path accessors

- `mentat.attr_id(':ns/name')` — resolve an attribute keyword to its
  entid for use in SQL / views (STABLE), so generated viewdefs read
  `a = mentat.attr_id(':person/name')` instead of `a = 1308861`.
- `mentat.current(e, a)` and `mentat.current(e, ':ns/name')` —
  index-backed "current value of attribute A for entity E" as TEXT,
  dispatching on the declared value type so only one narrow table is
  touched. Replaces per-query `DISTINCT ON` / `LATERAL` fan-out in
  consumer views.
- `mentat.attribute_health()` — per-attribute live datom count plus the
  backing narrow table's dead-tuple %, so operators can alert on bloat
  before it bites.

### Documentation

- New `docs/src/operations.md`: throughput (batching strategy, the
  cardinality-one fast path, idempotent-reassert no-op), bloat (the
  default-scale-factor trap, the 1.4.0 autovacuum defaults, reclaiming
  existing bloat, monitoring with `attribute_health()`), and the live
  projection (`mentat.current` / `mentat.attr_id`, a maintained
  current-state partial-index pattern). Explicitly addresses the
  "is this an auto-indexing problem?" question: it is not — the indexes
  already exist; the costs are per-tx overhead, history resolution, and
  bloat.

### Fixed

- Removed a dead `insert_typed_datom` function (superseded by the
  batch-insert path) to restore the zero-warnings build.

### Known issue (reported, not yet changed — needs a semantics decision)

- A cardinality-one **replace** writes a redundant `(e, a, old_v, tx,
  false)` retraction datom *in addition to* flipping the original
  assertion row's `added` flag in place. This double-counts retraction
  churn (one extra dead row per replace) and contributes to the
  instant-datom bloat above. Fixing it changes history-replay semantics
  (whether the tx log carries an explicit retraction datom), so it is
  deliberately left for a maintainer decision rather than changed
  silently. Tracked for 1.5.0.

### Tests

- `operational_accessors_tests` (6 `#[pg_test]`): `attr_id` resolution,
  `current()` latest-value + NULL-absent + post-replace, the
  cardinality-one fast-path correctness (exactly one live datom after
  repeated replaces), idempotent-reassert no-churn, and
  `attribute_health()` counts.
- Regression: `comprehensive_upsert_tests` (17/17),
  `comprehensive_retract_tests` (22/22), `cross_entity_tests` (14/14)
  all green — the fast path preserves cardinality / upsert / retract
  semantics.

### Upgrading

```sql
ALTER EXTENSION pg_mentat UPDATE TO '1.4.0';
```

The upgrade retunes autovacuum and installs the new accessors. To
reclaim *existing* bloat (storage params only affect future
triggering), run `VACUUM FULL` or `pg_repack` on the affected tables —
see `docs/src/operations.md`.

## [1.3.0] - 2026-05-14

### The "Postgres Extension Family" release

This release lands ten extension integrations that turn pg_mentat into a
Datalog hub for the Postgres ecosystem. Every integration is a SOFT
dependency: nothing pg_mentat ships requires the upstream extension; each
integration gates on a `mentat.has_<ext>()` detection helper. Where-fns
generate SQL that calls the upstream extension's operators directly;
queries fail at execution (not compilation) when the extension isn't
loaded.

### Added — Datalog where-fns

Search and ranking:

- `(rum-fulltext $ :attr "term") [[?e ?val ?score]]` — BM25-style ranked
  fulltext via [rum](https://github.com/postgrespro/rum) (PostgreSQL
  license; the permissive alternative to ParadeDB's AGPL `pg_search`).
- `(similar-to $ :attr "needle" threshold) [[?e ?val ?score]]` —
  trigram similarity via [pg_trgm](https://www.postgresql.org/docs/current/pgtrgm.html).
- `(levenshtein ?a ?b) ?d`, `(soundex ?s) ?c`, `(metaphone ?s ?n) ?c`,
  `(daitch-mokotoff ?s) ?c` — phonetic and edit-distance functions
  via [fuzzystrmatch](https://www.postgresql.org/docs/current/fuzzystrmatch.html).

Vector & semantic:

- `(vector-near $ :attr "[v1,v2,...]" k [:cosine|:l2|:inner]) [[?e ?dist]]`
  — KNN via [pgvector](https://github.com/pgvector/pgvector). Side-table
  aux pattern (`mentat.attach_vector_attribute`, `set_vector`,
  `del_vector`, `create_hnsw_vector_index`).
- `(infer-near $ :attr "text" k [:model]) [[?e ?dist]]` — top-K KNN by
  model knowledge via [pg_infer](https://codeberg.org/gregburd/pg_infer)'s
  `<~>` operator.
- `(infer-similar a b) ?score`, `(infer-implies a b) ?bool` — scalar
  pg_infer model functions.
- `(infer-walk "prompt" top) [[?layer ?feature ?score ?concept]]`,
  `(infer-describe "entity") [[?relation ?target ?score ?layer]]`,
  `(infer-predict "prompt" top) [[?token ?prob ?rank]]` — set-returning
  pg_infer verbs.

Geospatial:

- `(geom-near $ :attr "WKT" k) [[?e ?dist]]` — KNN by `ST_Distance`.
- `(geom-within $ :attr "WKT" radius) [[?e ?dist]]` — within-distance
  via `ST_DWithin`.
- `(geom-contains $ :attr "WKT") [[?e]]` — `ST_Contains`.
- `(geom-intersects $ :attr "WKT") [[?e]]` — `ST_Intersects`.
  All via [PostGIS](https://postgis.net/), with side-table aux pattern
  (`attach_geometry_attribute`, `set_geometry`, `del_geometry`,
  `create_gist_geometry_index`) and automatic SRID detection from
  `geometry_columns`.

### Added — SQL helpers (no Datalog surface)

Eleven new SQL-helper modules (`pg_mentat/sql/12_*.sql` through
`pg_mentat/sql/22_*.sql`). Each declares a `mentat.has_<ext>()` detection
function plus extension-specific helpers (index management, side-table
attachment, etc.). The full helper inventory:

| Extension | Detection | Headline helpers |
|:---|:---|:---|
| pg_tre | `has_pg_tre` | (existing) |
| fuzzystrmatch | `has_fuzzystrmatch` | (where-fns only) |
| pg_trgm | `has_pg_trgm` | `create_trgm_index`, `drop_trgm_index` |
| rum | `has_rum` | `create_rum_fulltext_index`, `drop_rum_fulltext_index` |
| pgvector | `has_pgvector` | `attach_vector_attribute`, `set_vector`, `del_vector`, `create_hnsw_vector_index` |
| PgQue | `has_pgque` | `pgque_emit_tx`, `pgque_disable_tx`, `pgque_register_consumer` |
| pg_infer | `has_pg_infer` | `create_infer_index`, `drop_infer_index` |
| PostGIS | `has_postgis` | `attach_geometry_attribute`, `set_geometry`, `del_geometry`, `create_gist_geometry_index`, `detach_geometry_attribute` |
| PG19 SQL/PGQ | `has_pg19_graph` | `create_vertex_view`, `create_edge_view`, `drop_*_view`, `create_property_graph_ddl` |
| TimescaleDB | `has_timescaledb` | `timescale_attach_transactions`, `timescale_attach_instant_datoms`, `timescale_set_transaction_retention` |
| pg_partman | `has_pg_partman` | `partman_attach_transactions`, `partman_set_transaction_retention`, `partman_run_maintenance` |
| pg_cron | `has_pg_cron` | `cron_schedule`, `cron_unschedule`, `cron_schedule_partman_maintenance`, `cron_schedule_vacuum_datoms` |

### Added — transactional event stream

PgQue (NikolayS/PgQue) integration: `mentat.pgque_emit_tx('queue')`
attaches a deferred constraint trigger to `mentat.transactions` that
emits one `mentat.tx`-typed PgQue event per pg_mentat transaction. Event
payload is JSON: `tx`, `tx_instant`, `store_id`, `datom_count`, plus a
full `datoms[]` array with `(e, a, v, vt, tx, added)`. PgQue is
pure-PL/pgSQL — works on managed Postgres providers without
`shared_preload_libraries` or restarts.

### Added — documentation

Twelve new cookbook pages under `docs/src/`:

- `fuzzy-search.md` (pg_tre — pre-existing, polished)
- `fuzzystrmatch.md`, `pg-trgm.md`, `rum.md`, `pgvector.md`,
  `postgres-fdw.md`, `pgque.md`, `pg_infer.md`, `postgis.md`,
  `pg19_graph.md`, `timescaledb.md`, `pg_partman.md`, `pg_cron.md`

`docs/INTEGRATIONS.md` was the planning doc at the start of this work
and is now maintained as the integration tracker, with everything in
this release moved from the Tier 1 / Tier 2 / Tier 3 buckets to Done.

### Fixed

- **FtsJoin entity-binding bug.** The pre-existing FTS where-fns
  (`fulltext`, `fuzzy-match`) bound their entity variable into
  `extra_var_bindings` only, not `var_to_alias`. Subsequent EAV
  patterns referencing the same `?e` failed to JOIN; cartesian
  products were silently masked by `SELECT DISTINCT` whenever the
  projected columns happened to collapse identically. Verified on a
  query that returned 9 rows when 3 were correct; the fix returns 3.
  All five FTS-style builders (`fulltext`, `fuzzy-match`, `similar-to`,
  `rum-fulltext`, `vector-near`, `infer-near`, `geom-near`,
  `geom-within`, `geom-contains`, `geom-intersects`) now propagate
  their entity binding into `var_to_alias` via a new
  `FtsJoin.entity_alias` field, populated before pattern processing.

### Tests

| Integration | Tests | Result |
|:---|:---:|:---:|
| pg_tre (fuzzy-match) | 7 | 7/7 |
| fuzzystrmatch | 7 | 7/7 |
| pg_trgm | 7 | 7/7 |
| rum | 6 | 6/6 |
| pgvector | 9 | 9/9 |
| PgQue | 5 | 5/5 |
| pg_infer | 10 | 10/10 |
| PostGIS | 10 | 10/10 |
| Infra (pg19, ts, partman, cron) | 13 | 13/13 |
| **Total integration tests** | **74** | **74/74** |

Smoke (`scripts/smoke.sh`): 11/11 PASS throughout.

### Upgrading

`pg_mentat--1.2.1--1.3.0.sql` ships all eleven new helper-SQL modules
as a single forward-only migration. The where-fn additions live in the
loadable library and require no SQL upgrade.

```sql
ALTER EXTENSION pg_mentat UPDATE TO '1.3.0';
```

### License notes

- **rum**: PostgreSQL license. Use this instead of ParadeDB's AGPL
  `pg_search` for BM25-style ranking in commercial deployments.
- **PostGIS**: GPL-2.0+. Same as previous releases.
- **PgQue**: Apache 2.0.
- **pg_infer**: Apache 2.0. Experimental; PG18+; no managed-Postgres
  provider ships it yet.

## [1.2.1] - 2026-05-13

Storage redesign + pg_tre integration. Wide-row `mentat.datoms` is now
a VIEW over 9 narrow per-type tables with INSTEAD OF INSERT/DELETE
triggers; `store_id` widened to BIGINT. pg_tre integration shipped
with `(fuzzy-match)` where-fn for approximate-regex search.

See `git log v1.2.0..v1.2.1` for full detail.

## Earlier

For releases prior to 1.2.1, see `git log` and the migration scripts
in `crates/pg/pg_mentat/sql/`.

---

## Embedded mentat (0.x) — condensed history

The embedded SQLite store began at Mozilla as Project Mentat, a Datomic-like
persistent relational store in Rust on SQLite. Selected releases:

- **0.14.0** — last standalone `mentat` release before the merge; the
  `mino` scripting layer (`mentat.store/*`) and the shared EDN front-end used
  to build `pg_mentat`.
- **0.11.1** (2018-08-09) — Android/Swift SDK updates; wording of several
  `MentatError` variants changed (`ConflictingAttributeDefinitions`,
  `ExistingVocabularyTooNew`, `UnexpectedCoreSchema`).
- **0.11** (2018-07-31) — `Mentat()` constructor replaced by an `open` factory
  in the Android SDK.
- **0.10 / 0.9** (2018-07) — early Rust releases; SQLite storage, Datalog query
  engine, pull expressions, schema evolution, and the transaction log.

The full pre-merge history is in the git log (`git log -- crates/sqlite`).
