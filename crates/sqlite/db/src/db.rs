// Copyright 2016-2018 Mozilla
//
// Licensed under the Apache License, Version 2.0 (the "License"); you may not use
// this file except in compliance with the License. You may obtain a copy of the
// License at http://www.apache.org/licenses/LICENSE-2.0
// Unless required by applicable law or agreed to in writing, software distributed
// under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR
// CONDITIONS OF ANY KIND, either express or implied. See the License for the
// specific language governing permissions and limitations under the License.

#![allow(dead_code)]

use db_traits::errors::SqlResultExt;

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::Path;

use rusqlite;
use rusqlite::limits::Limit;
use rusqlite::params_from_iter;
use rusqlite::types::{ToSql, ToSqlOutput, ValueRef};
use rusqlite::{OptionalExtension, TransactionBehavior};

use crate::bootstrap;
use crate::repeat_values;
use mentat_sql::SqlValue;

use edn::{DateTime, Utc, Uuid, Value};

use crate::entids;

use core_traits::{attribute, Attribute, AttributeBitFlags, Entid, TypedValue, ValueType};

use mentat_core::{AttributeMap, FromMicros, HasSchema, IdentMap, SQLValueType, Schema, ToMicros};

use db_traits::errors::{DbErrorKind, Result};

use crate::metadata;
use crate::schema::SchemaBuilding;
use crate::tx::transact;
use crate::types::{AVMap, AVPair, Partition, PartitionMap, DB};

use crate::watcher::NullWatcher;

// In PRAGMA foo='bar', `'bar'` must be a constant string (it cannot be a
// bound parameter), so we need to escape manually. According to
// https://www.sqlite.org/faq.html, the only character that must be escaped is
// the single quote, which is escaped by placing two single quotes in a row.
fn escape_string_for_pragma(s: &str) -> String {
    s.replace("'", "''")
}

fn make_connection(
    uri: &Path,
    maybe_encryption_key: Option<&str>,
) -> rusqlite::Result<rusqlite::Connection> {
    let conn = match uri.to_string_lossy().len() {
        0 => rusqlite::Connection::open_in_memory()?,
        _ => rusqlite::Connection::open(uri)?,
    };

    let page_size = 32768;

    let initial_pragmas = if let Some(encryption_key) = maybe_encryption_key {
        if !cfg!(feature = "sqlcipher") {
            panic!("This function shouldn't be called with a key unless we have sqlcipher support");
        }
        // Important: The `cipher_page_size` cannot be changed without breaking
        // the ability to open databases that were written when using a
        // different `cipher_page_size`. Additionally, it (AFAICT) must be a
        // positive multiple of `page_size`. We use the same value for both here.
        format!(
            "
            PRAGMA key='{}';
            PRAGMA cipher_page_size={};
        ",
            escape_string_for_pragma(encryption_key),
            page_size
        )
    } else {
        String::new()
    };

    // temp_store: see `temp_store()`, and https://github.com/mozilla/mentat/issues/505
    // for how it interacts with consumers such as Firefox.
    conn.execute_batch(&format!(
        "
        {}
        PRAGMA wal_autocheckpoint=32;
        PRAGMA journal_size_limit=3145728;
        PRAGMA foreign_keys=ON;
        PRAGMA temp_store={};
        PRAGMA mmap_size={};
    ",
        initial_pragmas,
        temp_store(),
        mmap_size()
    ))?;

    // This changes the file, so not one that `ensure_current_version` will refuse.
    let wal = match why_not_a_store(&conn) {
        Ok(None) => use_wal(&conn),
        r => r.map(|_| ()),
    };
    wal.map_err(explain_read_only)?;
    Ok(conn)
}

/// SQLite says "attempt to write a readonly database" of a store that is only being read, when it
/// can't create the `-shm` file that WAL mode needs beside it.
fn explain_read_only(e: rusqlite::Error) -> rusqlite::Error {
    match e {
        rusqlite::Error::SqliteFailure(code, message)
            if code.code == rusqlite::ErrorCode::ReadOnly =>
        {
            let message = format!(
                "{}: a store can only be opened, even to read it, where files can be created \
                 beside it: make its directory writable, or copy the store to one that is",
                message.unwrap_or_else(|| code.to_string())
            );
            rusqlite::Error::SqliteFailure(code, Some(message))
        }
        e => e,
    }
}

/// Put the file in WAL mode. Two connections that switch a new file at once get "database is
/// locked" without waiting (SQLite sees a deadlock), so try again for as long as rusqlite's
/// default busy timeout.
fn use_wal(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    let give_up = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match conn.query_row("PRAGMA journal_mode=wal", [], |_| Ok(())) {
            Err(e)
                if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
                    && std::time::Instant::now() < give_up =>
            {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            r => return r,
        }
    }
}

/// Why this file can't be opened as a store, if it holds something else: another application's
/// database, or a store in a layout this version doesn't read. `None` for a store and for an
/// empty file, which is about to become one.
fn why_not_a_store(conn: &rusqlite::Connection) -> rusqlite::Result<Option<String>> {
    // One statement, so one snapshot: another connection may be creating the store right now.
    let mut version = 0;
    let mut application: i32 = 0;
    let mut tables: HashSet<String> = HashSet::new();
    let mut views: Vec<String> = vec![];
    let mut stmt = conn.prepare(
        "SELECT v.user_version, a.application_id, t.type = 'table', t.name
         FROM pragma_user_version AS v, pragma_application_id AS a LEFT JOIN sqlite_master AS t
         ON t.type IN ('table', 'view') AND t.name NOT GLOB 'sqlite_*'",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        version = row.get(0)?;
        application = row.get(1)?;
        match (row.get(2)?, row.get::<_, Option<String>>(3)?) {
            (Some(true), Some(name)) => {
                tables.insert(name);
            }
            (_, name) => views.extend(name),
        }
    }
    let has = |name: &str| tables.contains(name);
    let path = conn.path().unwrap_or_default();
    let has_names = has("datoms") && has("timelined_transactions");
    let has_store = has_names && has_store_columns(conn)?;
    Ok(if version == 0 && has_store {
        // SQLite's `.dump` leaves user_version out.
        Some(format!(
            "{path} has mentat's tables but no store version (PRAGMA user_version), as a store \
             restored from an SQL dump does: set it to the version of the store that was dumped"
        ))
    } else if version == 0 {
        let sign = if let Some(table) = tables.iter().min() {
            Some(format!("it has a table \"{table}\""))
        } else if let Some(view) = views.iter().min() {
            Some(format!("it has a view \"{view}\""))
        } else {
            (application != 0).then(|| format!("application_id {application}"))
        };
        sign.map(|sign| {
            format!(
                "{path} is another application's database ({sign}), and mentat \
                 doesn't add a store to one: give the store a file of its own"
            )
        })
    } else if !has("datoms") || (has_names && !has_store) {
        Some(format!(
            "{path} is another application's database (user_version {version}, no mentat tables)"
        ))
    } else if version < 0 {
        Some(format!(
            "{path} has user_version {version}, which no mentat store has"
        ))
    } else if version > CURRENT_VERSION {
        Some(format!(
            "{path} was written by a newer mentat (store version {version}; this one reads up to \
             {CURRENT_VERSION})"
        ))
    } else if !has_store {
        Some(format!(
            "{path} was written by Mozilla Mentat 0.10 or older, whose layout this version can't \
             read or upgrade"
        ))
    } else {
        None
    })
}

/// Whether the tables `datoms` and `timelined_transactions` have the columns of a store.  Every
/// `open` asks, and preparing a statement with the columns is much faster than `pragma_table_info`.
fn has_store_columns(conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
    let columns = conn.prepare(
        "SELECT d.e, d.a, d.v, d.tx, d.value_type_tag,
                t.e, t.a, t.v, t.tx, t.added, t.value_type_tag, t.timeline
         FROM datoms AS d, timelined_transactions AS t",
    );
    match columns {
        Ok(_) => Ok(true),
        // "no such column".  Other errors say that the file can't be read.
        Err(rusqlite::Error::SqlInputError { .. }) => Ok(false),
        Err(e) => Err(e),
    }
}

/// WAL size (bytes) past which a writer tries to restart the log after commit:
/// `MENTAT_WAL_RESTART_BYTES`, else 64 MiB; 0 disables it.
///
/// With readers always active, the passive `wal_autocheckpoint` copies frames
/// back but can never *restart* the WAL, because some reader always holds a
/// snapshot that pins its start. The file then grows without bound: 32 readers
/// plus one writer grew it ~3.7 MB/s, and a 10M-datom `ref_traversal` went
/// 0.50 s -> 11.4 s on a store left with a 1.37 GB WAL.
fn wal_restart_bytes() -> u64 {
    std::env::var("MENTAT_WAL_RESTART_BYTES")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(64 << 20)
}

/// Call after committing a write. If the WAL has grown past
/// `wal_restart_bytes()`, run `wal_checkpoint(RESTART)` so the next writer
/// starts the log from the beginning (and `journal_size_limit` truncates it).
/// RESTART waits for readers of the old log to finish; that wait is capped at
/// 100 ms here and the busy timeout is restored after. Best effort: a busy or
/// failed checkpoint is ignored (the commit already happened) and retried after
/// the next commit.
pub fn restart_wal_if_large(conn: &rusqlite::Connection) {
    let limit = wal_restart_bytes();
    if limit == 0 {
        return;
    }
    let Some(path) = conn.path().filter(|p| !p.is_empty()) else {
        return; // in-memory: no WAL file
    };
    let wal_len = std::fs::metadata(format!("{path}-wal"))
        .map(|m| m.len())
        .unwrap_or(0);
    if wal_len < limit {
        return;
    }
    let busy: i64 = conn
        .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
        .unwrap_or(0);
    let _ = conn.busy_timeout(std::time::Duration::from_millis(100));
    let _ = conn.query_row("PRAGMA wal_checkpoint(RESTART)", [], |_| Ok(()));
    let _ = conn.busy_timeout(std::time::Duration::from_millis(busy.max(0) as u64));
}

/// Per-connection `PRAGMA temp_store`: `MENTAT_TEMP_STORE` (0 default, 1
/// file, 2 memory), else 1. Memory (the old default, for platforms with no
/// writable temp directory, e.g. Android) makes a large sort get slower each
/// time one connection repeats it: the scale suite's `(count ?i)` GROUP BY
/// over 1.3M datoms went 0.6 -> 1.8 s over four runs, vs a flat 0.37 s on
/// file-backed temp storage, which the OS page cache keeps in RAM anyway.
fn temp_store() -> u8 {
    match std::env::var("MENTAT_TEMP_STORE").as_deref().map(str::trim) {
        Ok("0") => 0,
        Ok("2") => 2,
        _ => 1,
    }
}

/// Per-connection `PRAGMA mmap_size`: `MENTAT_MMAP_SIZE` bytes (0 turns it
/// off), else 1 GiB. SQLite maps only the file's current size, growing the map
/// up to this cap, so small stores pay nothing. Reads through the map skip the
/// page cache, whose process-wide LRU mutex serialized concurrent readers when
/// SQLite is built with SQLITE_ENABLE_MEMORY_MANAGEMENT (as the bundled one is
/// unless LIBSQLITE3_FLAGS undoes it; see .cargo/config.toml). SQLite caps
/// this at SQLITE_MAX_MMAP_SIZE (0x7fff0000, ~2 GB, by default): past that,
/// the rest of a larger store is read through the page cache.
fn mmap_size() -> i64 {
    std::env::var("MENTAT_MMAP_SIZE")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(1 << 30)
}

pub fn new_connection<T>(uri: T) -> rusqlite::Result<rusqlite::Connection>
where
    T: AsRef<Path>,
{
    make_connection(uri.as_ref(), None)
}

#[cfg(feature = "sqlcipher")]
pub fn new_connection_with_key<P, S>(
    uri: P,
    encryption_key: S,
) -> rusqlite::Result<rusqlite::Connection>
where
    P: AsRef<Path>,
    S: AsRef<str>,
{
    make_connection(uri.as_ref(), Some(encryption_key.as_ref()))
}

#[cfg(feature = "sqlcipher")]
pub fn change_encryption_key<S>(
    conn: &rusqlite::Connection,
    encryption_key: S,
) -> rusqlite::Result<()>
where
    S: AsRef<str>,
{
    let escaped = escape_string_for_pragma(encryption_key.as_ref());
    // `conn.execute` complains that this returns a result, and using a query
    // for it requires more boilerplate.
    conn.execute_batch(&format!("PRAGMA rekey = '{}';", escaped))
}

/// Version history:
///
/// 1: initial Rust Mentat schema.
/// 2: `idx_transactions_aevt`, a covering history index for as-of/since, and
///    persisted partition high-water marks (`known_parts.idx`), so opening a
///    store no longer scans the whole log. Version-1 stores are upgraded on open.
/// 3: `mentat_managed_indexes` with a `kind` column, and a usable value index
///    per `:db/index` / `:db/unique` attribute (`sync_schema_indexes`).
pub const CURRENT_VERSION: i32 = 3;

/// MIN_SQLITE_VERSION should be changed when there's a new minimum version of sqlite required
/// for the project to work.
const MIN_SQLITE_VERSION: i32 = 3_009_000;

const TRUE: &bool = &true;
const FALSE: &bool = &false;

/// Turn an owned bool into a static reference to a bool.
///
/// `rusqlite` is designed around references to values; this lets us use computed bools easily.
#[inline(always)]
fn to_bool_ref(x: bool) -> &'static bool {
    if x {
        TRUE
    } else {
        FALSE
    }
}

lazy_static! {
    /// SQL statements to be executed, in order, to create the Mentat SQL schema (version 1).
    #[cfg_attr(rustfmt, rustfmt_skip)]
    static ref V1_STATEMENTS: Vec<&'static str> = { vec![
        r#"CREATE TABLE datoms (e INTEGER NOT NULL, a SMALLINT NOT NULL, v BLOB NOT NULL, tx INTEGER NOT NULL,
                                value_type_tag SMALLINT NOT NULL,
                                index_avet TINYINT NOT NULL DEFAULT 0, index_vaet TINYINT NOT NULL DEFAULT 0,
                                index_fulltext TINYINT NOT NULL DEFAULT 0,
                                unique_value TINYINT NOT NULL DEFAULT 0)"#,
        r#"CREATE UNIQUE INDEX idx_datoms_eavt ON datoms (e, a, value_type_tag, v)"#,
        r#"CREATE UNIQUE INDEX idx_datoms_aevt ON datoms (a, e, value_type_tag, v)"#,

        // Opt-in index: only if a has :db/index true.
        r#"CREATE UNIQUE INDEX idx_datoms_avet ON datoms (a, value_type_tag, v, e) WHERE index_avet IS NOT 0"#,

        // Opt-in index: only if a has :db/valueType :db.type/ref.  No need for tag here since all
        // indexed elements are refs.
        r#"CREATE UNIQUE INDEX idx_datoms_vaet ON datoms (v, a, e) WHERE index_vaet IS NOT 0"#,

        // Opt-in index: only if a has :db/fulltext true; thus, it has :db/valueType :db.type/string,
        // which is not :db/valueType :db.type/ref.  That is, index_vaet and index_fulltext are mutually
        // exclusive.
        r#"CREATE INDEX idx_datoms_fulltext ON datoms (value_type_tag, v, a, e) WHERE index_fulltext IS NOT 0"#,

        // TODO: possibly remove this index.  :db.unique/{value,identity} should be asserted by the
        // transactor in all cases, but the index may speed up some of SQLite's query planning.  For now,
        // it serves to validate the transactor implementation.  Note that tag is needed here to
        // differentiate, e.g., keywords and strings.
        r#"CREATE UNIQUE INDEX idx_datoms_unique_value ON datoms (a, value_type_tag, v) WHERE unique_value IS NOT 0"#,

        r#"CREATE TABLE timelined_transactions (e INTEGER NOT NULL, a SMALLINT NOT NULL, v BLOB NOT NULL, tx INTEGER NOT NULL, added TINYINT NOT NULL DEFAULT 1, value_type_tag SMALLINT NOT NULL, timeline TINYINT NOT NULL DEFAULT 0)"#,
        r#"CREATE INDEX idx_timelined_transactions_timeline ON timelined_transactions (timeline)"#,
        r#"CREATE VIEW transactions AS SELECT e, a, v, value_type_tag, tx, added FROM timelined_transactions WHERE timeline IS 0"#,

        // Fulltext indexing.
        // A fulltext indexed value v is an integer rowid referencing fulltext_values.

        // Optional settings:
        // tokenize="porter"#,
        // prefix='2,3'
        // By default we use Unicode-aware tokenizing (particularly for case folding), but preserve
        // diacritics.
        r#"CREATE VIRTUAL TABLE fulltext_values
             USING FTS4 (text NOT NULL, searchid INT, tokenize=unicode61 "remove_diacritics=0")"#,

        // This combination of view and triggers allows you to transparently
        // update-or-insert into FTS. Just INSERT INTO fulltext_values_view (text, searchid).
        r#"CREATE VIEW fulltext_values_view AS SELECT * FROM fulltext_values"#,
        r#"CREATE TRIGGER replace_fulltext_searchid
             INSTEAD OF INSERT ON fulltext_values_view
             WHEN EXISTS (SELECT 1 FROM fulltext_values WHERE text = new.text)
             BEGIN
               UPDATE fulltext_values SET searchid = new.searchid WHERE text = new.text;
             END"#,
        r#"CREATE TRIGGER insert_fulltext_searchid
             INSTEAD OF INSERT ON fulltext_values_view
             WHEN NOT EXISTS (SELECT 1 FROM fulltext_values WHERE text = new.text)
             BEGIN
               INSERT INTO fulltext_values (text, searchid) VALUES (new.text, new.searchid);
             END"#,

        // A view transparently interpolating fulltext indexed values into the datom structure.
        r#"CREATE VIEW fulltext_datoms AS
             SELECT e, a, fulltext_values.text AS v, tx, value_type_tag, index_avet, index_vaet, index_fulltext, unique_value
               FROM datoms, fulltext_values
               WHERE datoms.index_fulltext IS NOT 0 AND datoms.v = fulltext_values.rowid"#,

        // A view transparently interpolating all entities (fulltext and non-fulltext) into the datom structure.
        r#"CREATE VIEW all_datoms AS
             SELECT e, a, v, tx, value_type_tag, index_avet, index_vaet, index_fulltext, unique_value
               FROM datoms
               WHERE index_fulltext IS 0
             UNION ALL
             SELECT e, a, v, tx, value_type_tag, index_avet, index_vaet, index_fulltext, unique_value
               FROM fulltext_datoms"#,

        // Materialized views of the metadata.
        r#"CREATE TABLE idents (e INTEGER NOT NULL, a SMALLINT NOT NULL, v BLOB NOT NULL, value_type_tag SMALLINT NOT NULL)"#,
        r#"CREATE INDEX idx_idents_unique ON idents (e, a, v, value_type_tag)"#,
        r#"CREATE TABLE schema (e INTEGER NOT NULL, a SMALLINT NOT NULL, v BLOB NOT NULL, value_type_tag SMALLINT NOT NULL)"#,
        r#"CREATE INDEX idx_schema_unique ON schema (e, a, v, value_type_tag)"#,

        // TODO: store entid instead of ident for partition name.
        r#"CREATE TABLE known_parts (part TEXT NOT NULL PRIMARY KEY, start INTEGER NOT NULL, end INTEGER NOT NULL, allow_excision SMALLINT NOT NULL)"#,
        ]
    };

    /// Version 1 -> 2. Also run, after `V1_STATEMENTS`, to create a new store.
    #[cfg_attr(rustfmt, rustfmt_skip)]
    static ref V2_STATEMENTS: Vec<&'static str> = { vec![
        // History lookups: as-of's per-row "no later retraction" NOT EXISTS
        // probes (a, e, tag, v, added, tx); since's `a = ? AND tx > ?` range.
        // Covering (incl. timeline), and partial like the `transactions` view,
        // so the plan is stable without ANALYZE.
        r#"CREATE INDEX idx_transactions_aevt ON timelined_transactions (a, e, value_type_tag, v, added, tx, timeline) WHERE timeline IS 0"#,
        // The next entid to allocate per partition, maintained by every
        // committed transaction (see `write_partition_map`).
        r#"ALTER TABLE known_parts ADD COLUMN idx INTEGER"#,
        ]
    };

    /// Version 3: the registry of indexes mentat creates on `datoms`. `kind`
    /// is `schema` (from `:db/index` / `:db/unique`) or `adaptive` (mentat's
    /// `AutoIndex::Adaptive`). See `create_v3_registry` for upgrades.
    #[cfg_attr(rustfmt, rustfmt_skip)]
    static ref V3_STATEMENTS: Vec<&'static str> = { vec![
        r#"CREATE TABLE mentat_managed_indexes (name TEXT PRIMARY KEY, a INTEGER NOT NULL, created INTEGER NOT NULL, last_used INTEGER NOT NULL, kind TEXT NOT NULL DEFAULT 'adaptive')"#,
        ]
    };
}

/// Set the SQLite user version.
///
/// Mentat manages its own SQL schema version using the user version.  See the [SQLite
/// documentation](https://www.sqlite.org/pragma.html#pragma_user_version).
fn set_user_version(conn: &rusqlite::Connection, version: i32) -> Result<()> {
    conn.execute(
        &format!("PRAGMA user_version = {}", version),
        rusqlite::params![],
    )
    .sql_context(DbErrorKind::CouldNotSetVersionPragma)?;
    Ok(())
}

/// Get the SQLite user version.
///
/// Mentat manages its own SQL schema version using the user version.  See the [SQLite
/// documentation](https://www.sqlite.org/pragma.html#pragma_user_version).
fn get_user_version(conn: &rusqlite::Connection) -> Result<i32> {
    let v = conn
        .query_row("PRAGMA user_version", rusqlite::params![], |row| row.get(0))
        .sql_context(DbErrorKind::CouldNotGetVersionPragma)?;
    Ok(v)
}

/// The tables of a new store, for `create_current_version` to populate.
fn create_tables(tx: &rusqlite::Transaction<'_>) -> Result<DB> {
    for statement in V1_STATEMENTS
        .iter()
        .chain(V2_STATEMENTS.iter())
        .chain(V3_STATEMENTS.iter())
        .chain(FULLTEXT_HASHES.iter())
    {
        tx.execute(statement, rusqlite::params![])?;
    }

    set_user_version(tx, CURRENT_VERSION)?;

    let bootstrap_schema = bootstrap::bootstrap_schema();
    let bootstrap_partition_map = bootstrap::bootstrap_partition_map();

    Ok(DB::new(bootstrap_partition_map, bootstrap_schema))
}

/// Do just enough work that either `create_current_version` or sync can populate the DB.
#[deprecated(
    since = "1.23.0",
    note = "use `create_current_version`, which also handles two connections creating a store at once"
)]
pub fn create_empty_current_version(
    conn: &mut rusqlite::Connection,
) -> Result<(rusqlite::Transaction<'_>, DB)> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Exclusive)?;
    let db = create_tables(&tx)?;
    Ok((tx, db))
}

/// Creates a partition map view for the main timeline based on partitions
/// defined in 'known_parts'.
fn create_current_partition_view(conn: &rusqlite::Connection) -> Result<()> {
    let mut stmt = conn.prepare("SELECT part, end FROM known_parts ORDER BY end ASC")?;
    let known_parts: Result<Vec<(String, i64)>> = stmt
        .query_and_then(rusqlite::params![], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect();

    let mut case = vec![];
    for (part, end) in known_parts?.iter() {
        case.push(format!(r#"WHEN e <= {} THEN "{}""#, end, part));
    }

    let view_stmt = format!(
        "CREATE VIEW parts AS
        SELECT
            CASE {} END AS part,
            min(e) AS start,
            max(e) + 1 AS idx
        FROM timelined_transactions WHERE timeline = {} GROUP BY part",
        case.join(" "),
        crate::TIMELINE_MAIN
    );

    conn.execute(&view_stmt, rusqlite::params![])?;
    Ok(())
}

// TODO: rename "SQL" functions to align with "datoms" functions.
pub fn create_current_version(conn: &mut rusqlite::Connection) -> Result<DB> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Exclusive)?;
    // Another connection may have created the store while this one waited for the lock.
    if get_user_version(&tx)? != 0 {
        return read_db(&tx);
    }
    let mut db = create_tables(&tx)?;

    // TODO: think more carefully about allocating new parts and bit-masking part ranges.
    // TODO: install these using bootstrap assertions.  It's tricky because the part ranges are implicit.
    // TODO: one insert, chunk into 999/3 sections, for safety.
    // This is necessary: `transact` will only UPDATE parts, not INSERT them if they're missing.
    for (part, partition) in db.partition_map.iter() {
        // TODO: Convert "keyword" part to SQL using Value conversion.
        tx.execute(
            "INSERT INTO known_parts (part, start, end, allow_excision, idx) VALUES (?, ?, ?, ?, ?)",
            rusqlite::params![
                part,
                partition.start,
                partition.end,
                partition.allow_excision as i8,
                partition.next_entid(),
            ],
        )?;
    }

    create_current_partition_view(&tx)?;

    // TODO: return to transact_internal to self-manage the encompassing SQLite transaction.
    let bootstrap_schema_for_mutation = Schema::default(); // The bootstrap transaction will populate this schema.

    let (_report, next_partition_map, next_schema, _watcher) = transact(
        &tx,
        db.partition_map,
        &bootstrap_schema_for_mutation,
        &db.schema,
        NullWatcher(),
        bootstrap::bootstrap_entities(),
    )?;

    // TODO: validate metadata mutations that aren't schema related, like additional partitions.
    if let Some(next_schema) = next_schema {
        if next_schema != db.schema {
            bail!(DbErrorKind::NotYetImplemented(
                "Initial bootstrap transaction did not produce expected bootstrap schema"
                    .to_string()
            ));
        }
    }

    // TODO: use the drop semantics to do this automagically?
    tx.commit()?;

    db.partition_map = next_partition_map;
    Ok(db)
}

pub fn ensure_current_version(conn: &mut rusqlite::Connection) -> Result<DB> {
    if rusqlite::version_number() < MIN_SQLITE_VERSION {
        panic!("Mentat requires at least sqlite {}", MIN_SQLITE_VERSION);
    }

    if let Some(why) = why_not_a_store(conn)? {
        bail!(DbErrorKind::NotAStore(why));
    }
    let user_version = get_user_version(conn)?;
    match user_version {
        0 => create_current_version(conn),
        1 | 2 => {
            upgrade(conn)?;
            read_db(conn)
        }
        // CURRENT_VERSION: `why_not_a_store` refuses a newer one.
        _ => {
            // Cheap when nothing is stale; best effort (a reader may lack the
            // write lock, e.g. while another connection is writing).
            if let Err(e) = refresh_value_index_stats(conn) {
                log::debug!("refresh_value_index_stats: {e}");
            }
            read_db(conn)
        }
    }
}

/// Upgrade a version-1 or -2 store to the current version (see
/// `CURRENT_VERSION`). One-time cost: v1 -> v2 builds the history index and
/// derives the partition marks from the log; v2 -> v3 builds the schema value
/// indexes.
fn upgrade(conn: &mut rusqlite::Connection) -> Result<()> {
    // Concurrent openers of the same v1 file queue behind the one upgrading.
    let busy: i64 = conn.query_row("PRAGMA busy_timeout", [], |r| r.get(0))?;
    conn.busy_timeout(std::time::Duration::from_secs(600))?;
    let r = (|| -> Result<()> {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Exclusive)?;
        // Re-read under the lock: a concurrent opener may have upgraded.
        let v = get_user_version(&tx)?;
        if v == 1 {
            for statement in V2_STATEMENTS.iter() {
                tx.execute(statement, rusqlite::params![])?;
            }
            let partition_map = read_partition_map_from_log(&tx)?;
            write_partition_map(&tx, &partition_map)?;
        }
        if (1..=2).contains(&v) {
            // A v2 store may already have the (4-column) registry, created by
            // AutoIndex::Adaptive before `kind` existed.
            if !has_table(&tx, "mentat_managed_indexes")? {
                for statement in V3_STATEMENTS.iter() {
                    tx.execute(statement, rusqlite::params![])?;
                }
            } else {
                let has_kind: i64 = tx.query_row(
                    "SELECT count(*) FROM pragma_table_info('mentat_managed_indexes') WHERE name = 'kind'",
                    [],
                    |r| r.get(0),
                )?;
                if has_kind == 0 {
                    tx.execute_batch(
                        "ALTER TABLE mentat_managed_indexes ADD COLUMN kind TEXT NOT NULL DEFAULT 'adaptive'",
                    )?;
                }
            }
            let schema = read_db(&tx)?.schema;
            sync_schema_indexes(&tx, &schema)?;
            refresh_value_index_stats(&tx)?;
            set_user_version(&tx, CURRENT_VERSION)?;
        }
        tx.commit()?;
        Ok(())
    })();
    conn.busy_timeout(std::time::Duration::from_millis(busy as u64))?;
    r
}

/// The name of mentat's usable value index for attribute `a`. Adaptive and
/// schema indexes share it: one index per attribute, whoever created it.
pub fn value_index_name(a: Entid) -> String {
    format!("idx_auto_avet_{a}")
}

/// Create a value index for `a` and register it as `kind`. The planner uses it
/// with no SQL change: the query already says `a = <a>`. (The schema's
/// `idx_datoms_avet ... WHERE index_avet IS NOT 0` never matches mentat's SQL,
/// which doesn't state that predicate.) ANALYZEs just this index, fully, so
/// the planner sees how selective it is, and drops its STAT4 samples: with
/// them, every later prepare costs ~12 us more for no plan change.
pub fn create_value_index(conn: &rusqlite::Connection, a: Entid, kind: &str) -> Result<()> {
    let index = value_index_name(a);
    let limit: i64 = conn.query_row("PRAGMA analysis_limit", [], |r| r.get(0))?;
    // `a` is an integer entid, so the DDL can't be injected into.
    conn.execute_batch(&format!(
        "CREATE INDEX IF NOT EXISTS {index} ON datoms (a, v, e) WHERE a = {a};
         PRAGMA analysis_limit = 0; ANALYZE {index}; PRAGMA analysis_limit = {limit};"
    ))?;
    if has_table(conn, "sqlite_stat4")? {
        conn.execute("DELETE FROM sqlite_stat4 WHERE idx = ?", [&index])?;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    conn.execute(
        "INSERT INTO mentat_managed_indexes (name, a, created, last_used, kind) VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(name) DO UPDATE SET kind = excluded.kind",
        rusqlite::params![index, a, now, now, kind],
    )?;
    Ok(())
}

/// Drop mentat's value index for `a`, its statistics and its registry row.
pub fn drop_value_index(conn: &rusqlite::Connection, a: Entid) -> Result<()> {
    let index = value_index_name(a);
    conn.execute_batch(&format!("DROP INDEX IF EXISTS {index}"))?;
    if has_table(conn, "sqlite_stat1")? {
        conn.execute("DELETE FROM sqlite_stat1 WHERE idx = ?", [&index])?;
    }
    conn.execute(
        "DELETE FROM mentat_managed_indexes WHERE name = ?",
        [&index],
    )?;
    Ok(())
}

pub fn has_table(conn: &rusqlite::Connection, name: &str) -> Result<bool> {
    let n: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?",
        [name],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

/// True if attribute `a` should have a schema value index: a user attribute
/// that is `:db/unique` (so a value picks at most one entity), or `:db/index
/// true` on a ref (entity joins, e.g. issues -> assignee), not fulltext (its
/// `v` is a rowid).
///
/// `:db/index` on a scalar (an enum, a priority) doesn't get one: with only a
/// few values per attribute, SQLite starts the join at that index and probes
/// the rest per row, which on the scale suite's `:issue/state` +
/// `:issue/priority >= 4` made q4 2x slower (28 -> 55 ms at 1M datoms) than
/// the AEVT scan it replaced. The adaptive mode decides those per workload.
// ponytail: a fixed rule, not per-attribute costing; widen once the planner
// is given better statistics (STAT4 samples, or an ANALYZE'd datoms table).
pub fn wants_schema_index(schema: &Schema, a: Entid) -> bool {
    a >= bootstrap::USER0
        && schema.attribute_for_entid(a).is_some_and(|attr| {
            !attr.fulltext
                && (attr.unique.is_some() || (attr.index && attr.value_type == ValueType::Ref))
        })
}

/// Make the registry's `schema`-kind indexes match the schema: create one for
/// every attribute that wants it (an existing adaptive index is adopted), drop
/// those whose attribute lost the flag. Runs when a transaction changes the
/// schema, on upgrade, and from `Store::tune_indexes`.
pub fn sync_schema_indexes(conn: &rusqlite::Connection, schema: &Schema) -> Result<()> {
    if !has_table(conn, "mentat_managed_indexes")? {
        return Ok(()); // Not yet upgraded (the upgrade calls this).
    }
    let registered: Vec<(Entid, String)> = conn
        .prepare("SELECT a, kind FROM mentat_managed_indexes")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (a, kind) in &registered {
        if kind == "schema" && !wants_schema_index(schema, *a) {
            drop_value_index(conn, *a)?;
        }
    }
    for &a in schema.attribute_map.keys() {
        let have = registered.iter().any(|(x, k)| *x == a && k == "schema");
        if !have && wants_schema_index(schema, a) {
            create_value_index(conn, a, "schema")?;
        }
    }
    Ok(())
}

/// Re-ANALYZE mentat's value indexes whose statistics say "empty" (a schema
/// index is usually created with its attribute, before any data) but that
/// now have rows. Stale `0 0 0 0` statistics make SQLite treat the index as
/// free and start joins there: the scale suite's 100-email `:in` collection
/// query went 0.39 -> 0.72 ms. O(managed indexes) when nothing is stale.
/// Runs on open and from `Store::tune_indexes`.
pub fn refresh_value_index_stats(conn: &rusqlite::Connection) -> Result<usize> {
    if !has_table(conn, "mentat_managed_indexes")? || !has_table(conn, "sqlite_stat1")? {
        return Ok(0);
    }
    let stale: Vec<Entid> = conn
        .prepare(
            "SELECT m.a FROM mentat_managed_indexes m
               LEFT JOIN sqlite_stat1 s ON s.idx = m.name
              WHERE (s.stat IS NULL OR s.stat LIKE '0 %')
                AND m.name = 'idx_auto_avet_' || m.a
                AND EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'index' AND name = m.name)
                AND EXISTS (SELECT 1 FROM datoms WHERE a = m.a)",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    if stale.is_empty() {
        return Ok(0);
    }
    let limit: i64 = conn.query_row("PRAGMA analysis_limit", [], |r| r.get(0))?;
    for a in &stale {
        let index = value_index_name(*a);
        conn.execute_batch(&format!(
            "PRAGMA analysis_limit = 0; ANALYZE {index}; PRAGMA analysis_limit = {limit};"
        ))?;
        if has_table(conn, "sqlite_stat4")? {
            conn.execute("DELETE FROM sqlite_stat4 WHERE idx = ?", [&index])?;
        }
    }
    // ANALYZE bumps the schema cookie: every connection reloads the stats.
    Ok(stale.len())
}

pub trait TypedSQLValue {
    fn from_sql_value_pair(
        value: rusqlite::types::Value,
        value_type_tag: i32,
    ) -> Result<TypedValue>;
    /// Engine-neutral decode: the one (tag, storage class) table both the
    /// SQLite and the DuckDB backends use.
    fn from_sql(value: SqlValue, value_type_tag: i32) -> Result<TypedValue>;
    fn to_sql_value_pair(&self) -> (ToSqlOutput<'_>, i32);
    /// Engine-neutral encode, the inverse of `from_sql`.
    fn to_sql(&self) -> (SqlValue, i32);
    fn from_edn_value(value: &Value) -> Option<TypedValue>;
    fn to_edn_value_pair(&self) -> (Value, ValueType);
}

impl TypedSQLValue for TypedValue {
    /// Given a SQLite `value` and a `value_type_tag`, return the corresponding `TypedValue`.
    fn from_sql_value_pair(
        value: rusqlite::types::Value,
        value_type_tag: i32,
    ) -> Result<TypedValue> {
        Self::from_sql(mentat_sql::from_rusqlite(value), value_type_tag)
    }

    fn from_sql(value: SqlValue, value_type_tag: i32) -> Result<TypedValue> {
        match (value_type_tag, value) {
            (0, SqlValue::Integer(x)) => Ok(TypedValue::Ref(x)),
            (1, SqlValue::Integer(x)) => Ok(TypedValue::Boolean(0 != x)),

            // Negative integers are simply times before 1970.
            (4, SqlValue::Integer(x)) => Ok(TypedValue::Instant(DateTime::<Utc>::from_micros(x))),

            // SQLite distinguishes integral from decimal types, allowing long and double to
            // share a tag.
            (5, SqlValue::Integer(x)) => Ok(TypedValue::Long(x)),
            (5, SqlValue::Real(x)) => Ok(TypedValue::Double(x.into())),
            (10, SqlValue::Text(x)) => Ok(x.into()),
            (11, SqlValue::Blob(x)) => {
                let u = match <[u8; 16]>::try_from(x.as_slice()) {
                    Ok(bytes) => Uuid::from_bytes(bytes),
                    Err(_) => bail!(DbErrorKind::BadSQLValuePair(
                        SqlValue::Blob(x),
                        value_type_tag
                    )),
                };
                Ok(TypedValue::Uuid(u))
            }
            (13, SqlValue::Text(x)) => crate::to_keyword(&x).map(|k| k.into()),
            (15, SqlValue::Blob(x)) => Ok(TypedValue::Bytes(x.into())),
            (_, value) => bail!(DbErrorKind::BadSQLValuePair(value, value_type_tag)),
        }
    }

    /// Given an EDN `value`, return a corresponding Mentat `TypedValue`.
    ///
    /// An EDN `Value` does not encode a unique Mentat `ValueType`, so the composition
    /// `from_edn_value(first(to_edn_value_pair(...)))` loses information.  Additionally, there are
    /// EDN values which are not Mentat typed values.
    ///
    /// This function is deterministic.
    fn from_edn_value(value: &Value) -> Option<TypedValue> {
        match value {
            Value::Boolean(x) => Some(TypedValue::Boolean(*x)),
            // Truncated to microseconds, as stored, so a term, the cache and storage agree.
            Value::Instant(x) => Some((*x).into()),
            Value::Integer(x) => Some(TypedValue::Long(*x)),
            Value::Uuid(x) => Some(TypedValue::Uuid(*x)),
            Value::Float(ref x) => Some(TypedValue::Double(*x)),
            Value::Text(ref x) => Some(x.clone().into()),
            Value::Keyword(ref x) => Some(x.clone().into()),
            Value::Bytes(b) => Some(TypedValue::Bytes(b.clone())),
            _ => None,
        }
    }

    /// Return the corresponding SQLite `value` and `value_type_tag` pair.
    fn to_sql_value_pair(&self) -> (ToSqlOutput<'_>, i32) {
        match self {
            TypedValue::Ref(x) => ((*x).into(), 0),
            TypedValue::Boolean(x) => ((if *x { 1 } else { 0 }).into(), 1),
            TypedValue::Instant(x) => (x.to_micros().into(), 4),
            // SQLite distinguishes integral from decimal types, allowing long and double to share a tag.
            TypedValue::Long(x) => ((*x).into(), 5),
            TypedValue::Double(x) => (x.into_inner().into(), 5),
            TypedValue::String(ref x) => (x.as_str().into(), 10),
            TypedValue::Uuid(ref u) => (u.as_bytes().to_vec().into(), 11),
            TypedValue::Keyword(ref x) => (x.to_string().into(), 13),
            TypedValue::Bytes(b) => (b.to_vec().into(), 15),
        }
    }

    fn to_sql(&self) -> (SqlValue, i32) {
        match self {
            TypedValue::Ref(x) => (SqlValue::Integer(*x), 0),
            TypedValue::Boolean(x) => (SqlValue::Integer(i64::from(*x)), 1),
            TypedValue::Instant(x) => (SqlValue::Integer(x.to_micros()), 4),
            TypedValue::Long(x) => (SqlValue::Integer(*x), 5),
            TypedValue::Double(x) => (SqlValue::Real(x.into_inner()), 5),
            TypedValue::String(ref x) => (SqlValue::Text(x.as_str().to_string()), 10),
            TypedValue::Uuid(ref u) => (SqlValue::Blob(u.as_bytes().to_vec()), 11),
            TypedValue::Keyword(ref x) => (SqlValue::Text(x.to_string()), 13),
            TypedValue::Bytes(b) => (SqlValue::Blob(b.to_vec()), 15),
        }
    }

    /// Return the corresponding EDN `value` and `value_type` pair.
    fn to_edn_value_pair(&self) -> (Value, ValueType) {
        match self {
            TypedValue::Ref(x) => (Value::Integer(*x), ValueType::Ref),
            TypedValue::Boolean(x) => (Value::Boolean(*x), ValueType::Boolean),
            TypedValue::Instant(x) => (Value::Instant(*x), ValueType::Instant),
            TypedValue::Long(x) => (Value::Integer(*x), ValueType::Long),
            TypedValue::Double(x) => (Value::Float(*x), ValueType::Double),
            TypedValue::String(ref x) => (Value::Text(x.as_ref().clone()), ValueType::String),
            TypedValue::Uuid(ref u) => (Value::Uuid(*u), ValueType::Uuid),
            TypedValue::Keyword(ref x) => (Value::Keyword(x.as_ref().clone()), ValueType::Keyword),
            TypedValue::Bytes(b) => (Value::Bytes(b.clone()), ValueType::Bytes),
        }
    }
}

/// Read an arbitrary [e a v value_type_tag] materialized view from the given table in the SQL
/// store.
pub(crate) fn read_materialized_view(
    conn: &rusqlite::Connection,
    table: &str,
) -> Result<Vec<(Entid, Entid, TypedValue)>> {
    let mut stmt: rusqlite::Statement =
        conn.prepare(format!("SELECT e, a, v, value_type_tag FROM {}", table).as_str())?;
    let m: Result<Vec<_>> = stmt
        .query_and_then(rusqlite::params![], row_to_datom_assertion)?
        .collect();
    m
}

/// Read the partition map, O(partitions): the high-water marks are kept in
/// `known_parts.idx` by every committed transaction.
pub fn read_partition_map(conn: &rusqlite::Connection) -> Result<PartitionMap> {
    conn.prepare("SELECT part, start, end, idx, allow_excision FROM known_parts")?
        .query_and_then(rusqlite::params![], |row| -> Result<(String, Partition)> {
            Ok((
                row.get(0)?,
                Partition::new(row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?),
            ))
        })?
        .collect()
}

/// Persist the partitions' high-water marks. Must run in the same SQLite
/// transaction as the writes that allocated them.
pub fn write_partition_map(
    conn: &rusqlite::Connection,
    partition_map: &PartitionMap,
) -> Result<()> {
    let mut stmt = conn.prepare_cached("UPDATE known_parts SET idx = ? WHERE part = ?")?;
    for (part, partition) in partition_map.iter() {
        stmt.execute(rusqlite::params![partition.next_entid(), part])?;
    }
    Ok(())
}

/// Derive the partition map from the main timeline's log (the `parts` view).
pub fn read_partition_map_from_log(conn: &rusqlite::Connection) -> Result<PartitionMap> {
    // An obviously expensive query, O(history); used only when upgrading a
    // version-1 store and while moving timelines.
    // First part of the union sprinkles 'allow_excision' into the 'parts' view.
    // Second part of the union takes care of partitions which are known
    // but don't have any transactions.
    conn.prepare(
        "
        SELECT
            known_parts.part,
            known_parts.start,
            known_parts.end,
            parts.idx,
            known_parts.allow_excision
        FROM
            parts
        INNER JOIN
            known_parts
        ON parts.part = known_parts.part

        UNION

        SELECT
            part,
            start,
            end,
            start,
            allow_excision
        FROM
            known_parts
        WHERE
            part NOT IN (SELECT part FROM parts)",
    )?
    .query_and_then(rusqlite::params![], |row| -> Result<(String, Partition)> {
        Ok((
            row.get(0)?,
            Partition::new(row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?),
        ))
    })?
    .collect()
}

/// Read the ident map materialized view from the given SQL store.
pub(crate) fn read_ident_map(conn: &rusqlite::Connection) -> Result<IdentMap> {
    let v = read_materialized_view(conn, "idents")?;
    v.into_iter().map(|(e, a, typed_value)| {
        if a != entids::DB_IDENT {
            bail!(DbErrorKind::NotYetImplemented(format!("bad idents materialized view: expected :db/ident but got {}", a)));
        }
        if let TypedValue::Keyword(keyword) = typed_value {
            Ok((keyword.as_ref().clone(), e))
        } else {
            bail!(DbErrorKind::NotYetImplemented(format!("bad idents materialized view: expected [entid :db/ident keyword] but got [entid :db/ident {:?}]", typed_value)));
        }
    }).collect()
}

/// Build the attribute map from the schema view's `[e a v]` rows, read by any
/// backend.
pub fn read_attribute_map_from(
    entid_triples: Vec<(Entid, Entid, TypedValue)>,
) -> Result<AttributeMap> {
    let mut attribute_map = AttributeMap::default();
    metadata::update_attribute_map_from_entid_triples(
        &mut attribute_map,
        entid_triples,
        vec![],
        &|e| format!("entid {}", e),
    )?;
    Ok(attribute_map)
}

/// Read the schema materialized view from the given SQL store.
pub(crate) fn read_attribute_map(conn: &rusqlite::Connection) -> Result<AttributeMap> {
    let entid_triples = read_materialized_view(conn, "schema")?;
    let mut attribute_map = AttributeMap::default();
    metadata::update_attribute_map_from_entid_triples(
        &mut attribute_map,
        entid_triples,
        vec![],
        &|e| format!("entid {}", e),
    )?;
    Ok(attribute_map)
}

/// Read the materialized views from the given SQL store and return a Mentat `DB` for querying and
/// applying transactions: what `Conn::connect` reads at open, and reads again
/// when another connection has committed since.
pub fn read_db(conn: &rusqlite::Connection) -> Result<DB> {
    let partition_map = read_partition_map(conn)?;
    let ident_map = read_ident_map(conn)?;
    let attribute_map = read_attribute_map(conn)?;
    let schema = Schema::from_ident_map_and_attribute_map(ident_map, attribute_map)?;
    Ok(DB::new(partition_map, schema))
}

/// Internal representation of an [e a v added] datom, ready to be transacted against the store.
pub type ReducedEntity<'a> = (Entid, Entid, &'a Attribute, TypedValue, bool);

#[derive(Clone, Debug, Eq, Hash, Ord, PartialOrd, PartialEq)]
pub enum SearchType {
    Exact,
    Inexact,
}

/// `MentatStoring` will be the trait that encapsulates the storage layer.  It is consumed by the
/// transaction processing layer.
///
/// Right now, the only implementation of `MentatStoring` is the SQLite-specific SQL schema.  In the
/// future, we might consider other SQL engines (perhaps with different fulltext indexing), or
/// entirely different data stores, say ones shaped like key-value stores.
pub trait MentatStoring {
    /// Given a slice of [a v] lookup-refs, look up the corresponding [e a v] triples.
    ///
    /// It is assumed that the attribute `a` in each lookup-ref is `:db/unique`, so that at most one
    /// matching [e a v] triple exists.  (If this is not true, some matching entid `e` will be
    /// chosen non-deterministically, if one exists.)
    ///
    /// Returns a map &(a, v) -> e, to avoid cloning potentially large values.  The keys of the map
    /// are exactly those (a, v) pairs that have an assertion [e a v] in the store.
    fn resolve_avs<'a>(&self, avs: &'a [&'a AVPair]) -> Result<AVMap<'a>>;

    /// Begin (or prepare) the underlying storage layer for a new Mentat transaction.
    ///
    /// Use this to create temporary tables, prepare indices, set pragmas, etc, before the initial
    /// `insert_non_fts_searches` invocation.
    fn begin_tx_application(&self) -> Result<()>;

    // TODO: this is not a reasonable abstraction, but I don't want to really consider non-SQL storage just yet.
    fn insert_non_fts_searches(
        &self,
        entities: &[ReducedEntity],
        search_type: SearchType,
    ) -> Result<()>;
    fn insert_fts_searches(
        &self,
        entities: &[ReducedEntity],
        search_type: SearchType,
    ) -> Result<()>;

    /// Prepare the underlying storage layer for finalization after a Mentat transaction.
    ///
    /// Use this to finalize temporary tables, complete indices, revert pragmas, etc, after the
    /// final `insert_non_fts_searches` invocation.
    fn materialize_mentat_transaction(&self, tx_id: Entid) -> Result<()>;

    /// Finalize the underlying storage layer after a Mentat transaction.
    ///
    /// This is a final step in performing a transaction.
    fn commit_mentat_transaction(&self, tx_id: Entid) -> Result<()>;

    /// Extract metadata-related [e a typed_value added] datoms resolved in the last
    /// materialized transaction.
    fn resolved_metadata_assertions(&self) -> Result<Vec<(Entid, Entid, TypedValue, bool)>>;

    /// Persist the partitions' high-water marks, in the same storage transaction
    /// as the writes that allocated them.
    fn write_partition_map(&self, partition_map: &PartitionMap) -> Result<()>;

    /// Not called since 1.23.0: the transactor reads `resolved_metadata_assertions`. Here so that
    /// a store that implements it still compiles.
    fn committed_metadata_assertions(
        &self,
        _tx_id: Entid,
    ) -> Result<Vec<(Entid, Entid, TypedValue, bool)>> {
        self.resolved_metadata_assertions()
    }

    /// Update the idents/schema materialized views (and per-attribute storage
    /// flags) after a transaction changed the schema.
    fn update_metadata(
        &self,
        old_schema: &Schema,
        new_schema: &Schema,
        metadata_report: &metadata::MetadataReport,
    ) -> Result<()>;

    /// The live values of `[e a]` (for `:db.fn/cas`).
    fn current_values(&self, e: Entid, a: Entid) -> Result<Vec<TypedValue>>;

    /// Every live `[a v]` with `e` in the entity position (for `:db/retractEntity`).
    fn entity_datoms(&self, e: Entid) -> Result<Vec<(Entid, TypedValue)>>;

    /// Every live `[referrer a]` whose value is a ref to `e` (for
    /// `:db/retractEntity`, which retracts inbound references; issue #326).
    fn referrers(&self, e: Entid) -> Result<Vec<(Entid, Entid)>>;

    /// After `materialize_mentat_transaction`: how many datoms transaction `tx_id` asserts and
    /// retracts, not counting its own `:db/txInstant` (see `TxReport::datoms_asserted`).
    ///
    /// The default (for a store written before 1.18.0) does not count: it reports `None`, so
    /// the report's counts are `None` and `TxReport::is_empty` is false rather than claiming
    /// a transaction changed nothing. The SQLite and DuckDB stores override it.
    fn transaction_datom_counts(&self, _tx_id: Entid) -> Result<Option<(usize, usize)>> {
        Ok(None)
    }

    /// After `materialize_mentat_transaction`: the datoms the last transaction asserted and
    /// retracted, as `(e, a, v, added)`, which the transactor tells the attribute caches and
    /// transaction observers.
    ///
    /// The default (for a store written before 1.23.0) reports `None`: they are then told every
    /// term of the transaction, whether it changed anything or not.
    #[allow(clippy::type_complexity)]
    fn changed_datoms(&self) -> Result<Option<Vec<(Entid, Entid, TypedValue, bool)>>> {
        Ok(None)
    }

    /// The retractions of the last materialized transaction that matched no datom.
    #[deprecated(
        since = "1.23.0",
        note = "use `changed_datoms`, which has what did change"
    )]
    fn unmatched_retractions(&self) -> Result<Vec<(Entid, Entid, TypedValue)>> {
        Ok(Vec::new())
    }
}

/// A SQLite transaction is a store too (it derefs to its connection).
impl MentatStoring for rusqlite::Transaction<'_> {
    fn resolve_avs<'a>(&self, avs: &'a [&'a AVPair]) -> Result<AVMap<'a>> {
        (**self).resolve_avs(avs)
    }
    fn begin_tx_application(&self) -> Result<()> {
        (**self).begin_tx_application()
    }
    fn insert_non_fts_searches(
        &self,
        entities: &[ReducedEntity],
        search_type: SearchType,
    ) -> Result<()> {
        (**self).insert_non_fts_searches(entities, search_type)
    }
    fn insert_fts_searches(
        &self,
        entities: &[ReducedEntity],
        search_type: SearchType,
    ) -> Result<()> {
        (**self).insert_fts_searches(entities, search_type)
    }
    fn materialize_mentat_transaction(&self, tx_id: Entid) -> Result<()> {
        (**self).materialize_mentat_transaction(tx_id)
    }
    fn commit_mentat_transaction(&self, tx_id: Entid) -> Result<()> {
        (**self).commit_mentat_transaction(tx_id)
    }
    fn resolved_metadata_assertions(&self) -> Result<Vec<(Entid, Entid, TypedValue, bool)>> {
        (**self).resolved_metadata_assertions()
    }
    fn write_partition_map(&self, partition_map: &PartitionMap) -> Result<()> {
        MentatStoring::write_partition_map(&**self, partition_map)
    }
    fn update_metadata(
        &self,
        old_schema: &Schema,
        new_schema: &Schema,
        metadata_report: &metadata::MetadataReport,
    ) -> Result<()> {
        MentatStoring::update_metadata(&**self, old_schema, new_schema, metadata_report)
    }
    fn current_values(&self, e: Entid, a: Entid) -> Result<Vec<TypedValue>> {
        (**self).current_values(e, a)
    }
    fn entity_datoms(&self, e: Entid) -> Result<Vec<(Entid, TypedValue)>> {
        (**self).entity_datoms(e)
    }
    fn referrers(&self, e: Entid) -> Result<Vec<(Entid, Entid)>> {
        (**self).referrers(e)
    }
    fn transaction_datom_counts(&self, tx_id: Entid) -> Result<Option<(usize, usize)>> {
        (**self).transaction_datom_counts(tx_id)
    }
    fn changed_datoms(&self) -> Result<Option<Vec<(Entid, Entid, TypedValue, bool)>>> {
        (**self).changed_datoms()
    }

    #[allow(deprecated)]
    fn unmatched_retractions(&self) -> Result<Vec<(Entid, Entid, TypedValue)>> {
        (**self).unmatched_retractions()
    }
}

/// Take search rows and complete `temp.search_results`.
///
/// See https://github.com/mozilla/mentat/wiki/Transacting:-entity-to-SQL-translation.
fn search(conn: &rusqlite::Connection) -> Result<()> {
    // First is fast, only one table walk: lookup by exact eav.
    // Second is slower, but still only one table walk: lookup old value by ea.
    let s = r#"
      INSERT INTO temp.search_results
      SELECT t.e0, t.a0, t.v0, t.value_type_tag0, t.added0, t.flags0, ':db.cardinality/many', d.rowid, d.v
      FROM temp.exact_searches AS t
      LEFT JOIN datoms AS d
      ON t.e0 = d.e AND
         t.a0 = d.a AND
         t.value_type_tag0 = d.value_type_tag AND
         t.v0 = d.v

      UNION ALL

      SELECT t.e0, t.a0, t.v0, t.value_type_tag0, t.added0, t.flags0, ':db.cardinality/one', d.rowid, d.v
      FROM temp.inexact_searches AS t
      LEFT JOIN datoms AS d
      ON t.e0 = d.e AND
         t.a0 = d.a"#;

    let mut stmt = conn.prepare_cached(s)?;
    stmt.execute(rusqlite::params![])
        .sql_context(DbErrorKind::CouldNotSearch)?;
    Ok(())
}

/// Insert the new transaction into the `transactions` table.
///
/// This turns the contents of `search_results` into a new transaction.
///
/// See https://github.com/mozilla/mentat/wiki/Transacting:-entity-to-SQL-translation.
fn insert_transaction(conn: &rusqlite::Connection, tx: Entid) -> Result<()> {
    // Mentat follows Datomic and treats its input as a set.  That means it is okay to transact the
    // same [e a v] twice in one transaction.  However, we don't want to represent the transacted
    // datom twice.  Therefore, the transactor unifies repeated datoms, and in addition we add
    // indices to the search inputs and search results to ensure that we don't see repeated datoms
    // at this point.

    let s = r#"
      INSERT INTO timelined_transactions (e, a, v, tx, added, value_type_tag)
      SELECT e0, a0, v0, ?, 1, value_type_tag0
      FROM temp.search_results
      WHERE added0 IS 1 AND ((rid IS NULL) OR ((rid IS NOT NULL) AND (v0 IS NOT v)))"#;

    let mut stmt = conn.prepare_cached(s)?;
    stmt.execute([&tx])
        .sql_context(DbErrorKind::TxInsertFailedToAddMissingDatoms)?;

    let s = r#"
      INSERT INTO timelined_transactions (e, a, v, tx, added, value_type_tag)
      SELECT DISTINCT e0, a0, v, ?, 0, value_type_tag0
      FROM temp.search_results
      WHERE rid IS NOT NULL AND
            ((added0 IS 0) OR
             (added0 IS 1 AND search_type IS ':db.cardinality/one' AND v0 IS NOT v))"#;

    let mut stmt = conn.prepare_cached(s)?;
    stmt.execute([&tx])
        .sql_context(DbErrorKind::TxInsertFailedToRetractDatoms)?;

    Ok(())
}

/// Update the contents of the `datoms` materialized view with the new transaction.
///
/// This applies the contents of `search_results` to the `datoms` table (in place).
///
/// See https://github.com/mozilla/mentat/wiki/Transacting:-entity-to-SQL-translation.
fn update_datoms(conn: &rusqlite::Connection, tx: Entid) -> Result<()> {
    // Delete datoms that were retracted, or those that were :db.cardinality/one and will be
    // replaced.
    let s = r#"
        WITH ids AS (SELECT rid
                     FROM temp.search_results
                     WHERE rid IS NOT NULL AND
                           ((added0 IS 0) OR
                            (added0 IS 1 AND search_type IS ':db.cardinality/one' AND v0 IS NOT v)))
        DELETE FROM datoms WHERE rowid IN ids"#;

    let mut stmt = conn.prepare_cached(s)?;
    stmt.execute(rusqlite::params![])
        .sql_context(DbErrorKind::DatomsUpdateFailedToRetract)?;

    // Insert datoms that were added and not already present. We also must expand our bitfield into
    // flags.  Since Mentat follows Datomic and treats its input as a set, it is okay to transact
    // the same [e a v] twice in one transaction, but we don't want to represent the transacted
    // datom twice in datoms.  The transactor unifies repeated datoms, and in addition we add
    // indices to the search inputs and search results to ensure that we don't see repeated datoms
    // at this point.
    let s = format!(
        r#"
      INSERT INTO datoms (e, a, v, tx, value_type_tag, index_avet, index_vaet, index_fulltext, unique_value)
      SELECT e0, a0, v0, ?, value_type_tag0,
             flags0 & {} IS NOT 0,
             flags0 & {} IS NOT 0,
             flags0 & {} IS NOT 0,
             flags0 & {} IS NOT 0
      FROM temp.search_results
      WHERE added0 IS 1 AND ((rid IS NULL) OR ((rid IS NOT NULL) AND (v0 IS NOT v)))"#,
        AttributeBitFlags::IndexAVET as u8,
        AttributeBitFlags::IndexVAET as u8,
        AttributeBitFlags::IndexFulltext as u8,
        AttributeBitFlags::UniqueValue as u8
    );

    let mut stmt = conn.prepare_cached(&s)?;
    stmt.execute([&tx])
        .sql_context(DbErrorKind::DatomsUpdateFailedToAdd)?;
    Ok(())
}

/// The statement `resolve_avs` runs for `count` pairs, bound as
/// (search_id, a, v, value_type_tag) per pair.
///
/// `v` is the value as `datoms` holds it: for a fulltext value, the docid of its text.  Through the
/// `all_datoms` view, and with many pairs, SQLite drove the join from datoms: O(store) per
/// statement.  CROSS JOIN fixes the order: one idx_datoms_avet (a, value_type_tag, v) seek per pair.
fn resolve_avs_sql(count: usize) -> String {
    format!(
        "WITH t(search_id, a, v, value_type_tag) AS (VALUES {values}) \
         SELECT t.search_id, d.e FROM t CROSS JOIN datoms AS d \
         WHERE d.index_avet IS NOT 0 \
           AND d.a = t.a AND d.value_type_tag = t.value_type_tag AND d.v = t.v",
        values = repeat_values(4, count)
    )
}

/// A fulltext value is stored once, and found by its text.  FTS4 can only look a text up by its
/// words, so this table has a hash of each: `docid` is the one in `fulltext_values`, and `hash` is
/// `text_hash`.  (An index on the text itself would be as large as the texts, and one on a part of
/// it would find too many where that part is the same, as in URLs.)
///
/// The table is only a shortcut, and `fulltext_docids` doesn't rely on it: a store that was made or
/// written by a version before 1.23.0 has texts without a hash, and someone can change or remove
/// texts by hand, whose docids an older version then gives to others.
///
/// Docids only grow, so the hashes are made in that order, and `extend_fulltext_hashes` goes on
/// after the highest one.  The index has a part for every 65,536 docids: hashes are in no order, so
/// in one large index the next few thousand would each go to another page, and a commit would write
/// most of it.
const FULLTEXT_HASHES: [&str; 2] = [
    "CREATE TABLE IF NOT EXISTS main.fulltext_hashes
         (docid INTEGER PRIMARY KEY, hash INTEGER NOT NULL)",
    "CREATE INDEX IF NOT EXISTS main.idx_fulltext_hashes ON fulltext_hashes (docid >> 16, hash)",
];

/// 64-bit FNV-1a.  Stores hold these, so it can't change.
fn text_hash(text: &[u8]) -> i64 {
    text.iter().fold(0xcbf2_9ce4_8422_2325_u64, |h, &byte| {
        (h ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    }) as i64
}

/// The text to hash for a row of `fulltext_values`.  Another program can have stored a NULL, a
/// number, or a blob there.  That equals no text, so any hash will do, but it needs one: there can't
/// be a gap.
fn text_to_hash(value: ValueRef<'_>) -> &[u8] {
    match value {
        ValueRef::Text(text) => text,
        _ => &[],
    }
}

/// The highest docid `fulltext_hashes` covers (`None` if there is no such table), and the highest
/// of any text.
fn fulltext_extent(conn: &rusqlite::Connection) -> rusqlite::Result<(Option<i64>, i64)> {
    let max = |table: &str| -> rusqlite::Result<i64> {
        conn.prepare_cached(&format!("SELECT ifnull(max(docid), 0) FROM main.{table}"))?
            .query_row([], |row| row.get(0))
    };
    // This also makes SQLite notice that another connection has created the other table.
    let last = max("fulltext_values_content")?;
    let covered = if conn.table_exists(Some("main"), "fulltext_hashes")? {
        Some(max("fulltext_hashes")?)
    } else {
        None
    };
    Ok((covered, last))
}

/// Whether the last hash is that of its text.  It isn't if someone has removed the last texts and
/// an older version has given their docids to others.
fn last_hash_is_right(conn: &rusqlite::Connection, covered: i64) -> rusqlite::Result<bool> {
    let right = conn
        .prepare_cached(
            "SELECT h.hash, f.c0text
             FROM main.fulltext_hashes AS h CROSS JOIN main.fulltext_values_content AS f
             WHERE h.docid = ? AND f.docid = h.docid",
        )?
        .query_row([covered], |row| {
            Ok(row.get::<_, i64>(0)? == text_hash(text_to_hash(row.get_ref(1)?)))
        })
        .optional()?;
    Ok(right == Some(true))
}

/// Spend up to 50 ms on covering more texts with `fulltext_hashes`, which is created if need be.
///
/// Call it before a write transaction, not in one: it commits on its own, so that running out of
/// disk space here doesn't cost the caller a transaction.  The time limit is for a store with
/// millions of texts, whose other writers wait meanwhile: the next transactions do the rest.
///
/// With `check`, the table is made anew if its last hash is wrong.  That is worth it once per
/// connection, but not before every transaction: the last text can be a long one.
pub fn extend_fulltext_hashes(conn: &rusqlite::Connection, check: bool) -> rusqlite::Result<()> {
    extend_hashes(conn, check, free_disk_space)
}

fn extend_hashes(
    conn: &rusqlite::Connection,
    check: bool,
    free_disk_space: fn(&str) -> Option<u64>,
) -> rusqlite::Result<()> {
    if !conn.is_autocommit() {
        return Ok(());
    }
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Deferred)?;
    let (covered, last) = fulltext_extent(&tx)?;
    let covered = match covered {
        Some(covered) if covered > 0 && (!check || last_hash_is_right(&tx, covered)?) => covered,
        _ => 0,
    };
    if covered >= last {
        return Ok(());
    }
    // Hashes for 50 ms take some 5 MiB (in the WAL, and then in the store), and the last space on
    // a disk belongs to the caller's data.
    if free_disk_space(conn.path().unwrap_or_default()).is_some_and(|free| free < 16 << 20) {
        let full = rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_FULL);
        return Err(rusqlite::Error::SqliteFailure(full, None));
    }
    // A transaction that has read doesn't wait for another connection's write to end: SQLite
    // says "busy" at once, and the next transaction can do this.
    match hash_more_texts(&tx, covered).and_then(|()| tx.commit()) {
        Err(e) if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy) => Ok(()),
        r => r,
    }
}

/// The bytes this process can still write where the file `path` is, if the system tells.
#[cfg(unix)]
fn free_disk_space(path: &str) -> Option<u64> {
    let path = std::ffi::CString::new(path).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // Safety: `path` ends in NUL, and statvfs fills in `stat` when it returns 0.
    let stat = unsafe {
        if libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) != 0 {
            return None;
        }
        stat.assume_init()
    };
    // The types of the fields differ between systems.
    #[allow(clippy::unnecessary_cast)]
    Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

#[cfg(not(unix))]
fn free_disk_space(_path: &str) -> Option<u64> {
    None
}

fn hash_more_texts(conn: &rusqlite::Connection, covered: i64) -> rusqlite::Result<()> {
    let start = std::time::Instant::now();
    for statement in FULLTEXT_HASHES {
        conn.execute(statement, [])?;
    }
    if covered == 0 {
        conn.execute("DELETE FROM main.fulltext_hashes", [])?;
    }
    let mut texts = conn.prepare(
        "SELECT docid, c0text FROM main.fulltext_values_content WHERE docid > ? ORDER BY docid",
    )?;
    let mut rows = texts.query([covered])?;
    while let Some(row) = rows.next()? {
        insert_fulltext_hash(conn, row.get(0)?, text_to_hash(row.get_ref(1)?))?;
        if start.elapsed() > std::time::Duration::from_millis(50) {
            break;
        }
    }
    Ok(())
}

fn insert_fulltext_hash(
    conn: &rusqlite::Connection,
    docid: i64,
    text: &[u8],
) -> rusqlite::Result<()> {
    conn.prepare_cached("INSERT OR REPLACE INTO main.fulltext_hashes (docid, hash) VALUES (?, ?)")?
        .execute([docid, text_hash(text)])?;
    Ok(())
}

/// The docids of those `texts` that `fulltext_values` has.
///
/// A text that is missing here gets stored, and the values of datoms are docids.  If it was there
/// after all, equal values would be different ones from then on, also for a unique attribute.  So
/// a text that has no hash is looked for among the texts themselves.
fn fulltext_docids<'a>(
    conn: &rusqlite::Connection,
    texts: impl Iterator<Item = &'a str>,
) -> rusqlite::Result<HashMap<&'a str, i64>> {
    let mut wanted: HashSet<&'a str> = texts.collect();
    let mut found = HashMap::with_capacity(wanted.len());
    if wanted.is_empty() {
        return Ok(found);
    }
    let (covered, last) = fulltext_extent(conn)?;
    let parts: Vec<i64> = match covered {
        None => vec![],
        Some(_) => conn
            .prepare_cached(
                "WITH RECURSIVE parts(part) AS (
                    SELECT min(docid >> 16) FROM main.fulltext_hashes
                    UNION ALL
                    SELECT (SELECT min(docid >> 16) FROM main.fulltext_hashes
                            WHERE docid >> 16 > part) FROM parts WHERE part IS NOT NULL)
                 SELECT part FROM parts WHERE part IS NOT NULL",
            )?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?,
    };
    // Looking a text up in a part of the index takes about as long as reading ten in order.
    if !parts.is_empty() && ((wanted.len() * parts.len()) as i64) < last / 10 {
        let mut stmt = conn.prepare_cached(
            "SELECT f.docid FROM main.fulltext_hashes AS h CROSS JOIN main.fulltext_values_content AS f
             WHERE h.docid >> 16 = ? AND h.hash = ? AND f.docid = h.docid AND f.c0text = ?",
        )?;
        for text in &wanted {
            let hash = text_hash(text.as_bytes());
            for part in &parts {
                let docid = stmt
                    .query_row(rusqlite::params![part, hash, text], |row| row.get(0))
                    .optional()?;
                if let Some(docid) = docid {
                    found.insert(*text, docid);
                    break;
                }
            }
        }
        wanted.retain(|text| !found.contains_key(text));
    }

    // Search for each until that has taken as long as reading all texts does.
    let start = std::time::Instant::now();
    let reading = std::time::Duration::from_nanos((last as u64).saturating_mul(50));
    let queries = wanted
        .iter()
        .map(|text| Some((*text, fulltext_query(text)?)));
    let queries: Option<Vec<(&str, String)>> = queries.collect();
    let mut stmt = conn
        .prepare_cached("SELECT rowid FROM main.fulltext_values WHERE text MATCH ? AND text = ?")?;
    for (text, query) in queries.unwrap_or_default() {
        if start.elapsed() > reading {
            break;
        }
        wanted.remove(text);
        if let Some(docid) = stmt
            .query_row([&query, text], |row| row.get(0))
            .optional()?
        {
            found.insert(text, docid);
        }
    }

    // Read all texts once, however many are wanted.
    if !wanted.is_empty() {
        let mut stmt =
            conn.prepare_cached("SELECT docid, c0text FROM main.fulltext_values_content")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let ValueRef::Text(text) = row.get_ref(1)? else {
                continue;
            };
            let text = std::str::from_utf8(text);
            if let Some(text) = text.ok().and_then(|text| wanted.take(text)) {
                found.insert(text, row.get(0)?);
            }
        }
    }
    Ok(found)
}

/// Letters and digits, apart from ASCII ones, that make a word for SQLite's unicode61 tokenizer:
/// those of the most used scripts.  It has its own table, of Unicode 6.1.
const WORD_CHARS: [std::ops::RangeInclusive<char>; 14] = [
    'À'..='Ö',
    'Ø'..='ö',
    'ø'..='ȳ',
    'Σ'..='ϵ',
    'Ѐ'..='ҁ',
    'Ҋ'..='ԣ',
    'א'..='ת',
    'ؠ'..='ي',
    'ऄ'..='ह',
    'ก'..='ะ',
    'ぁ'..='ゖ',
    'ァ'..='ヺ',
    '一'..='龥',
    '가'..='힣',
];

/// An FTS4 query that finds this text, or `None` if it may have no words.
fn fulltext_query(text: &str) -> Option<String> {
    // The tokenizer stops at a NUL.
    let text = text.split('\0').next().unwrap_or_default();
    // Another character may end a word too.  Then the part between two ASCII ones is a phrase.
    let is_word = |c: char| c.is_ascii_alphanumeric() || WORD_CHARS.iter().any(|r| r.contains(&c));
    // The start of a very long one, as in Chinese, is rare enough.
    let mut words: Vec<(&str, bool)> = text
        .split(|c: char| c.is_ascii() && !c.is_ascii_alphanumeric())
        .map(|word| match word.char_indices().nth(40) {
            Some((end, _)) => (&word[..end], true),
            None => (word, false),
        })
        .filter(|(word, _)| word.contains(is_word))
        .collect();
    // The longest ones are the rarest.
    words.sort_unstable_by_key(|(word, cut)| (std::cmp::Reverse(word.len()), *word, *cut));
    words.dedup();
    words.truncate(16);
    let phrases = words.iter().map(|(word, cut)| match cut {
        true => format!("\"{word}*\""),
        false => format!("\"{word}\""),
    });
    (!words.is_empty()).then(|| phrases.collect::<Vec<_>>().join(" "))
}

/// (e0, a0, v0, value_type_tag0, added0, flags0)
type SearchRow<'a> = (Entid, Entid, ToSqlOutput<'a>, i32, bool, u8);

fn insert_searches<'a>(
    conn: &rusqlite::Connection,
    rows: impl Iterator<Item = Result<SearchRow<'a>>>,
    search_type: SearchType,
    context: DbErrorKind,
) -> Result<()> {
    let bindings_per_statement = 6;
    let max_vars = conn
        .limit(Limit::SQLITE_LIMIT_VARIABLE_NUMBER)
        .expect("SQLITE_LIMIT_VARIABLE_NUMBER") as usize;
    let table = match search_type {
        SearchType::Exact => "exact_searches",
        // This will err for duplicates within the tx.
        SearchType::Inexact => "inexact_searches",
    };
    let rows: Vec<SearchRow> = rows.collect::<Result<_>>()?;
    for block in rows.chunks(max_vars / bindings_per_statement) {
        let mut params: Vec<&dyn ToSql> = Vec::with_capacity(block.len() * bindings_per_statement);
        for (e, a, value, value_type_tag, added, flags) in block {
            params.extend([e as &dyn ToSql, a, value, value_type_tag, added, flags]);
        }
        let values = repeat_values(bindings_per_statement, block.len());
        // TODO: consider ensuring we inserted the expected number of rows.
        conn.prepare_cached(&format!(
            "INSERT INTO temp.{table} (e0, a0, v0, value_type_tag0, added0, flags0) VALUES {values}"
        ))?
        .execute(params_from_iter(&params))
        .sql_context(context.clone())?;
    }
    Ok(())
}

impl MentatStoring for rusqlite::Connection {
    fn resolve_avs<'a>(&self, avs: &'a [&'a AVPair]) -> Result<AVMap<'a>> {
        // Resolve each distinct (a, v) once. AVMap keys compare by value, so the map is unchanged.
        let mut seen: HashSet<&AVPair> = HashSet::with_capacity(avs.len());
        let avs: Vec<&'a AVPair> = avs.iter().copied().filter(|av| seen.insert(av)).collect();

        // :db/fulltext is set when an attribute is installed and never altered.
        let mut fulltext: HashMap<Entid, bool> = HashMap::new();
        for (a, v) in &avs {
            if matches!(v, TypedValue::String(_)) && !fulltext.contains_key(a) {
                let is_fulltext = self
                    .prepare_cached(
                        "SELECT EXISTS (SELECT 1 FROM schema WHERE e = ? AND a = ? AND v = 1)",
                    )?
                    .query_row([*a, entids::DB_FULLTEXT], |row| row.get(0))?;
                fulltext.insert(*a, is_fulltext);
            }
        }
        let fulltext_value = |(a, v): &'a AVPair| match v {
            TypedValue::String(text) if fulltext[a] => Some(text.as_str()),
            _ => None,
        };
        let docids = fulltext_docids(self, avs.iter().filter_map(|av| fulltext_value(av)))?;

        // Search for (search_id, a, v, value_type_tag), where the search_id is the index in `avs`.
        let mut searches: Vec<(i64, Entid, ToSqlOutput<'a>, i32)> = Vec::with_capacity(avs.len());
        for (i, &av) in avs.iter().enumerate() {
            let (mut value, value_type_tag) = av.1.to_sql_value_pair();
            if let Some(text) = fulltext_value(av) {
                let Some(&docid) = docids.get(text) else {
                    continue;
                };
                value = docid.into();
            }
            searches.push((i as i64, av.0, value, value_type_tag));
        }

        let bindings_per_statement = 4;
        let max_vars = self
            .limit(Limit::SQLITE_LIMIT_VARIABLE_NUMBER)
            .expect("SQLITE_LIMIT_VARIABLE_NUMBER") as usize;
        let mut m: AVMap<'a> = HashMap::with_capacity(searches.len());
        for block in searches.chunks(max_vars / bindings_per_statement) {
            let params = block
                .iter()
                .flat_map(|(i, a, value, tag)| [i as &dyn ToSql, a, value, tag]);
            // Cached like the search inserts: callers batch at a steady size, and a
            // 500-pair statement costs more to prepare than to run. Not above 1000
            // pairs: rusqlite's cache holds 16 statements, and these reach ~4 MB each.
            let sql = resolve_avs_sql(block.len());
            let mut cached;
            let mut uncached;
            let stmt: &mut rusqlite::Statement = if block.len() <= 1000 {
                cached = self.prepare_cached(&sql)?;
                &mut cached
            } else {
                uncached = self.prepare(&sql)?;
                &mut uncached
            };
            let mut rows = stmt.query(params_from_iter(params))?;
            while let Some(row) = rows.next()? {
                m.insert(avs[row.get::<_, i64>(0)? as usize], row.get(1)?);
            }
        }
        Ok(m)
    }

    /// Create empty temporary tables for search parameters and search results.
    fn begin_tx_application(&self) -> Result<()> {
        // We can't do this in one shot, since we can't prepare a batch statement.
        let statements = [
            r#"DROP TABLE IF EXISTS temp.exact_searches"#,
            // Note that `flags0` is a bitfield of several flags compressed via
            // `AttributeBitFlags.flags()` in the temporary search tables, later
            // expanded in the `datoms` insertion.
            r#"CREATE TABLE temp.exact_searches (
               e0 INTEGER NOT NULL,
               a0 SMALLINT NOT NULL,
               v0 BLOB NOT NULL,
               value_type_tag0 SMALLINT NOT NULL,
               added0 TINYINT NOT NULL,
               flags0 TINYINT NOT NULL)"#,
            // There's no real need to split exact and inexact searches, so long as we keep things
            // in the correct place and performant.  Splitting has the advantage of being explicit
            // and slightly easier to read, so we'll do that to start.
            r#"DROP TABLE IF EXISTS temp.inexact_searches"#,
            r#"CREATE TABLE temp.inexact_searches (
               e0 INTEGER NOT NULL,
               a0 SMALLINT NOT NULL,
               v0 BLOB NOT NULL,
               value_type_tag0 SMALLINT NOT NULL,
               added0 TINYINT NOT NULL,
               flags0 TINYINT NOT NULL)"#,
            // It is fine to transact the same [e a v] twice in one transaction, but the transaction
            // processor should unify such repeated datoms.  This index will cause insertion to fail
            // if the transaction processor incorrectly tries to assert the same (cardinality one)
            // datom twice.  (Sadly, the failure is opaque.)
            r#"CREATE UNIQUE INDEX IF NOT EXISTS temp.inexact_searches_unique ON inexact_searches (e0, a0) WHERE added0 = 1"#,
            r#"DROP TABLE IF EXISTS temp.search_results"#,
            // TODO: don't encode search_type as a STRING.  This is explicit and much easier to read
            // than another flag, so we'll do it to start, and optimize later.
            r#"CREATE TABLE temp.search_results (
               e0 INTEGER NOT NULL,
               a0 SMALLINT NOT NULL,
               v0 BLOB NOT NULL,
               value_type_tag0 SMALLINT NOT NULL,
               added0 TINYINT NOT NULL,
               flags0 TINYINT NOT NULL,
               search_type STRING NOT NULL,
               rid INTEGER,
               v BLOB)"#,
            // It is fine to transact the same [e a v] twice in one transaction, but the transaction
            // processor should identify those datoms.  This index will cause insertion to fail if
            // the internals of the database searching code incorrectly find the same datom twice.
            // (Sadly, the failure is opaque.)
            //
            // N.b.: temp goes on index name, not table name.  See http://stackoverflow.com/a/22308016.
            r#"CREATE UNIQUE INDEX IF NOT EXISTS temp.search_results_unique ON search_results (e0, a0, v0, value_type_tag0)"#,
        ];

        for statement in &statements {
            let mut stmt = self.prepare_cached(statement)?;
            stmt.execute(rusqlite::params![])
                .sql_context(DbErrorKind::FailedToCreateTempTables)?;
        }

        Ok(())
    }

    /// Insert search rows into temporary search tables.
    ///
    /// Eventually, the details of this approach will be captured in
    /// https://github.com/mozilla/mentat/wiki/Transacting:-entity-to-SQL-translation.
    fn insert_non_fts_searches<'a>(
        &self,
        entities: &'a [ReducedEntity<'a>],
        search_type: SearchType,
    ) -> Result<()> {
        let rows = entities.iter().map(|(e, a, attribute, value, added)| {
            let (value, value_type_tag) = value.to_sql_value_pair();
            Ok((*e, *a, value, value_type_tag, *added, attribute.flags()))
        });
        insert_searches(
            self,
            rows,
            search_type,
            DbErrorKind::NonFtsInsertionIntoTempSearchTableFailed,
        )
    }

    /// The same for fulltext values, which datoms hold as the rowid of their text.
    fn insert_fts_searches<'a>(
        &self,
        entities: &'a [ReducedEntity<'a>],
        search_type: SearchType,
    ) -> Result<()> {
        let texts: Vec<&str> = entities
            .iter()
            .map(|(_, _, _, value, _)| match value {
                TypedValue::String(text) => Ok(text.as_str()),
                _ => bail!(DbErrorKind::WrongTypeValueForFtsAssertion),
            })
            .collect::<Result<_>>()?;
        let mut docids = fulltext_docids(self, texts.iter().copied())?;
        // `extend_fulltext_hashes` goes on after the last hash, so there can't be one after a gap.
        let (covered, last) = fulltext_extent(self)?;
        let no_gap = covered.is_some_and(|covered| covered >= last);
        for text in &texts {
            if !docids.contains_key(text) {
                self.prepare_cached("INSERT INTO fulltext_values (text) VALUES (?)")?
                    .execute([text])
                    .sql_context(DbErrorKind::FtsInsertionFailed)?;
                let docid = self.last_insert_rowid();
                if no_gap {
                    insert_fulltext_hash(self, docid, text.as_bytes())
                        .sql_context(DbErrorKind::FtsInsertionFailed)?;
                }
                docids.insert(text, docid);
            }
        }
        let rows = entities
            .iter()
            .zip(&texts)
            .map(|((e, a, attribute, _, added), text)| {
                let value_type_tag = ValueType::String.value_type_tag();
                Ok((
                    *e,
                    *a,
                    docids[text].into(),
                    value_type_tag,
                    *added,
                    attribute.flags(),
                ))
            });
        insert_searches(
            self,
            rows,
            search_type,
            DbErrorKind::FtsInsertionIntoTempSearchTableFailed,
        )
    }

    fn commit_mentat_transaction(&self, tx_id: Entid) -> Result<()> {
        insert_transaction(self, tx_id)?;
        Ok(())
    }

    fn materialize_mentat_transaction(&self, tx_id: Entid) -> Result<()> {
        search(self)?;
        update_datoms(self, tx_id)?;
        Ok(())
    }

    fn resolved_metadata_assertions(&self) -> Result<Vec<(Entid, Entid, TypedValue, bool)>> {
        let sql_stmt = format!(
            r#"
            SELECT e, a, v, value_type_tag, added FROM
            (
                SELECT e0 as e, a0 as a, v0 as v, value_type_tag0 as value_type_tag, 1 as added
                FROM temp.search_results
                WHERE a0 IN {} AND added0 IS 1 AND ((rid IS NULL) OR
                    ((rid IS NOT NULL) AND (v0 IS NOT v)))

                UNION

                SELECT e0 as e, a0 as a, v, value_type_tag0 as value_type_tag, 0 as added
                FROM temp.search_results
                WHERE a0 in {} AND rid IS NOT NULL AND
                ((added0 IS 0) OR
                    (added0 IS 1 AND search_type IS ':db.cardinality/one' AND v0 IS NOT v))

            ) ORDER BY e, a, v, value_type_tag, added"#,
            entids::METADATA_SQL_LIST.as_str(),
            entids::METADATA_SQL_LIST.as_str()
        );

        let mut stmt = self.prepare_cached(&sql_stmt)?;
        let m: Result<Vec<_>> = stmt
            .query_and_then(rusqlite::params![], row_to_transaction_assertion)?
            .collect();
        m
    }

    fn write_partition_map(&self, partition_map: &PartitionMap) -> Result<()> {
        write_partition_map(self, partition_map)
    }

    fn update_metadata(
        &self,
        old_schema: &Schema,
        new_schema: &Schema,
        metadata_report: &metadata::MetadataReport,
    ) -> Result<()> {
        update_metadata(self, old_schema, new_schema, metadata_report)
    }

    fn current_values(&self, e: Entid, a: Entid) -> Result<Vec<TypedValue>> {
        // all_datoms, as in `entity_datoms`.
        let mut stmt =
            self.prepare("SELECT v, value_type_tag FROM all_datoms WHERE e = ? AND a = ?")?;
        let rows: Result<Vec<TypedValue>> = stmt
            .query_and_then(rusqlite::params![e, a], |row| {
                TypedValue::from_sql_value_pair(row.get(0)?, row.get(1)?)
            })?
            .collect();
        rows
    }

    fn entity_datoms(&self, e: Entid) -> Result<Vec<(Entid, TypedValue)>> {
        // all_datoms: a fulltext value is a rowid in `datoms`, its text in the view.
        let mut stmt = self.prepare("SELECT a, v, value_type_tag FROM all_datoms WHERE e = ?")?;
        let rows: Result<Vec<(Entid, TypedValue)>> = stmt
            .query_and_then(rusqlite::params![e], |row| {
                let a: Entid = row.get(0)?;
                let v = TypedValue::from_sql_value_pair(row.get(1)?, row.get(2)?)?;
                Ok((a, v))
            })?
            .collect();
        rows
    }

    fn referrers(&self, e: Entid) -> Result<Vec<(Entid, Entid)>> {
        // Ref values are stored with value_type_tag 0 (and index_vaet set, so
        // idx_datoms_vaet (v, a, e) serves this).
        let mut stmt = self.prepare(
            "SELECT e, a FROM datoms WHERE v = ? AND value_type_tag = 0 AND index_vaet IS NOT 0",
        )?;
        let rows: Result<Vec<(Entid, Entid)>> = stmt
            .query_and_then(rusqlite::params![e], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect();
        rows
    }

    fn transaction_datom_counts(&self, _tx_id: Entid) -> Result<Option<(usize, usize)>> {
        // The same conditions `insert_transaction` uses to write the log.
        let s = format!(
            r#"
            SELECT
              (SELECT count(*) FROM temp.search_results
               WHERE a0 IS NOT {tx_instant} AND added0 IS 1 AND
                     ((rid IS NULL) OR ((rid IS NOT NULL) AND (v0 IS NOT v)))),
              (SELECT count(*) FROM (SELECT DISTINCT e0, a0, v FROM temp.search_results
               WHERE a0 IS NOT {tx_instant} AND rid IS NOT NULL AND
                     ((added0 IS 0) OR
                      (added0 IS 1 AND search_type IS ':db.cardinality/one' AND v0 IS NOT v))))"#,
            tx_instant = entids::DB_TX_INSTANT
        );
        let (a, r): (i64, i64) = self.query_row(&s, [], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(Some((a as usize, r as usize)))
    }

    fn changed_datoms(&self) -> Result<Option<Vec<(Entid, Entid, TypedValue, bool)>>> {
        // The same conditions `insert_transaction` uses to write the log.  A fulltext value is a
        // fulltext_values rowid; report the text.
        let ft = format!(
            "s.flags0 & {} IS NOT 0",
            AttributeBitFlags::IndexFulltext as u8
        );
        let s = format!(
            r#"
            SELECT s.e0, s.a0, CASE WHEN {ft} THEN f.text ELSE s.v0 END, s.value_type_tag0, 1
            FROM temp.search_results AS s LEFT JOIN fulltext_values AS f ON {ft} AND f.rowid = s.v0
            WHERE s.added0 IS 1 AND (s.rid IS NULL OR s.v0 IS NOT s.v)

            UNION ALL

            SELECT DISTINCT s.e0, s.a0, CASE WHEN {ft} THEN f.text ELSE s.v END,
                            s.value_type_tag0, 0
            FROM temp.search_results AS s LEFT JOIN fulltext_values AS f ON {ft} AND f.rowid = s.v
            WHERE s.rid IS NOT NULL AND
                  (s.added0 IS 0 OR (s.search_type IS ':db.cardinality/one' AND s.v0 IS NOT s.v))"#
        );
        self.prepare_cached(&s)?
            .query_and_then([], row_to_transaction_assertion)?
            .collect::<Result<_>>()
            .map(Some)
    }

    #[allow(deprecated)]
    fn unmatched_retractions(&self) -> Result<Vec<(Entid, Entid, TypedValue)>> {
        // A fulltext search value is a fulltext_values rowid; report the text.
        let s = format!(
            r#"
            SELECT s.e0, s.a0, CASE WHEN s.flags0 & {ft} IS NOT 0 THEN f.text ELSE s.v0 END,
                   s.value_type_tag0
            FROM temp.search_results AS s
            LEFT JOIN fulltext_values AS f ON s.flags0 & {ft} IS NOT 0 AND f.rowid = s.v0
            WHERE s.added0 IS 0 AND s.rid IS NULL"#,
            ft = AttributeBitFlags::IndexFulltext as u8
        );
        self.prepare_cached(&s)?
            .query_and_then([], row_to_datom_assertion)?
            .collect()
    }
}

/// Metadata-related [e a v added] datoms committed in transaction `tx_id`.
#[deprecated(
    since = "1.23.0",
    note = "use `MentatStoring::resolved_metadata_assertions`, or query the log"
)]
pub fn committed_metadata_assertions(
    conn: &rusqlite::Connection,
    tx_id: Entid,
) -> Result<Vec<(Entid, Entid, TypedValue, bool)>> {
    let sql_stmt = format!(
        r#"
        SELECT e, a, v, value_type_tag, added
        FROM transactions
        WHERE tx = ? AND a IN {}
        ORDER BY e, a, v, value_type_tag, added"#,
        entids::METADATA_SQL_LIST.as_str()
    );
    conn.prepare_cached(&sql_stmt)?
        .query_and_then([&tx_id as &dyn ToSql], row_to_transaction_assertion)?
        .collect()
}

/// Takes a row, produces a transaction quadruple.
fn row_to_transaction_assertion(row: &rusqlite::Row) -> Result<(Entid, Entid, TypedValue, bool)> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        TypedValue::from_sql_value_pair(row.get(2)?, row.get(3)?)?,
        row.get(4)?,
    ))
}

/// Takes a row, produces a datom quadruple.
fn row_to_datom_assertion(row: &rusqlite::Row) -> Result<(Entid, Entid, TypedValue)> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        TypedValue::from_sql_value_pair(row.get(2)?, row.get(3)?)?,
    ))
}

/// Update the metadata materialized views based on the given metadata report.
///
/// This updates the "entids", "idents", and "schema" materialized views, copying directly from the
/// "datoms" and "transactions" table as appropriate.
pub fn update_metadata(
    conn: &rusqlite::Connection,
    _old_schema: &Schema,
    new_schema: &Schema,
    metadata_report: &metadata::MetadataReport,
) -> Result<()> {
    use crate::metadata::AttributeAlteration::*;

    // Populate the materialized view directly from datoms (and, potentially in the future,
    // transactions).  This might generalize nicely as we expand the set of materialized views.
    // TODO: consider doing this in fewer SQLite execute() invocations.
    // TODO: use concat! to avoid creating String instances.
    // Idents is the materialized view of the [entid :db/ident ident] slice of datoms.
    for e in metadata_report.idents_altered.keys() {
        conn.prepare_cached("DELETE FROM idents WHERE e = ?")?
            .execute([e])?;
        conn.prepare_cached(
            "INSERT INTO idents SELECT e, a, v, value_type_tag FROM datoms WHERE e = ? AND a = ?",
        )?
        .execute([e, &entids::DB_IDENT])?;
    }

    // Populate the materialized view directly from datoms.
    // It's possible that an "ident" was removed, along with its attributes.
    // That's not counted as an "alteration" of attributes, so we explicitly check
    // for non-emptiness of 'idents_altered'.

    // TODO expand metadata report to allow for better signaling for the above.

    if !metadata_report.attributes_installed.is_empty()
        || !metadata_report.attributes_altered.is_empty()
        || !metadata_report.idents_altered.is_empty()
    {
        conn.execute(
            "DELETE FROM schema".to_string().as_str(),
            rusqlite::params![],
        )?;
        // NB: we're using :db/valueType as a placeholder for the entire schema-defining set.
        let s = format!(
            r#"
            WITH s(e) AS (SELECT e FROM datoms WHERE a = {})
            INSERT INTO schema
            SELECT s.e, a, v, value_type_tag
            FROM datoms, s
            WHERE s.e = datoms.e AND a IN {}
        "#,
            entids::DB_VALUE_TYPE,
            entids::SCHEMA_SQL_LIST.as_str()
        );
        conn.execute(&s, rusqlite::params![])?;
    }

    let mut index_stmt = conn.prepare("UPDATE datoms SET index_avet = ? WHERE a = ?")?;
    let mut unique_value_stmt = conn.prepare("UPDATE datoms SET unique_value = ? WHERE a = ?")?;
    let mut cardinality_stmt = conn.prepare(
        r#"
SELECT EXISTS
    (SELECT 1
        FROM datoms AS left, datoms AS right
        WHERE left.a = ? AND
        left.a = right.a AND
        left.e = right.e AND
        left.v <> right.v)"#,
    )?;

    for (&entid, alterations) in &metadata_report.attributes_altered {
        let attribute = new_schema.require_attribute_for_entid(entid)?;

        for alteration in alterations {
            match alteration {
                &Index => {
                    // This should always succeed.
                    index_stmt.execute([&attribute.index, &entid as &dyn ToSql])?;
                }
                &Unique => {
                    // TODO: This can fail if there are conflicting values; give a more helpful
                    // error message in this case.
                    if unique_value_stmt
                        .execute([
                            to_bool_ref(attribute.unique.is_some()),
                            &entid as &dyn ToSql,
                        ])
                        .is_err()
                    {
                        match attribute.unique {
                            Some(attribute::Unique::Value) => {
                                bail!(DbErrorKind::SchemaAlterationFailed(format!(
                                    "Cannot alter schema attribute {} to be :db.unique/value",
                                    entid
                                )))
                            }
                            Some(attribute::Unique::Identity) => {
                                bail!(DbErrorKind::SchemaAlterationFailed(format!(
                                    "Cannot alter schema attribute {} to be :db.unique/identity",
                                    entid
                                )))
                            }
                            None => unreachable!(), // This shouldn't happen, even after we support removing :db/unique.
                        }
                    }
                }
                &Cardinality => {
                    // We can always go from :db.cardinality/one to :db.cardinality many.  It's
                    // :db.cardinality/many to :db.cardinality/one that can fail.
                    //
                    // TODO: improve the failure message.  Perhaps try to mimic what Datomic says in
                    // this case?
                    if !attribute.multival {
                        // EXISTS always returns a row: read its value.
                        let violated: bool =
                            cardinality_stmt.query_row([&entid as &dyn ToSql], |r| r.get(0))?;
                        if violated {
                            bail!(DbErrorKind::SchemaAlterationFailed(format!(
                                "Cannot alter schema attribute {} to be :db.cardinality/one",
                                entid
                            )));
                        }
                    }
                }
                &NoHistory | &IsComponent => {
                    // There's no on disk change required for either of these.
                }
            }
        }
    }

    // Schema value indexes follow :db/index / :db/unique (installed or altered).
    if !metadata_report.attributes_installed.is_empty()
        || !metadata_report.attributes_altered.is_empty()
    {
        sync_schema_indexes(conn, new_schema)?;
    }

    Ok(())
}

impl PartitionMap {
    /// Allocate a single fresh entid in the given `partition`.
    pub(crate) fn allocate_entid(&mut self, partition: &str) -> i64 {
        self.allocate_entids(partition, 1).start
    }

    /// Allocate `n` fresh entids in the given `partition`.
    pub(crate) fn allocate_entids(&mut self, partition: &str, n: usize) -> Range<i64> {
        match self.get_mut(partition) {
            Some(partition) => partition.allocate_entids(n),
            None => panic!(
                "Cannot allocate entid from unknown partition: {}",
                partition
            ),
        }
    }

    pub(crate) fn contains_entid(&self, entid: Entid) -> bool {
        self.values()
            .any(|partition| partition.contains_entid(entid))
    }
}

#[cfg(test)]
mod tests {
    extern crate env_logger;

    use std::borrow::Borrow;

    use crate::to_namespaced_keyword;

    use super::*;
    use crate::debug::{tempids, TestConn};
    use crate::internal_types::Term;
    use core_traits::{attribute, KnownEntid};
    use db_traits::errors;
    use edn::entities::OpType;
    use edn::{self, InternSet};
    use mentat_core::util::Either::*;
    use mentat_core::{HasSchema, Keyword};
    use std::collections::BTreeMap;

    fn run_test_add(mut conn: TestConn) {
        // Test inserting :db.cardinality/one elements.
        assert_transact!(
            conn,
            "[[:db/add 100 :db.schema/version 1]
                                 [:db/add 101 :db.schema/version 2]]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[100 :db.schema/version 1 ?tx true]
                          [101 :db.schema/version 2 ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(
            conn.datoms(),
            "[[100 :db.schema/version 1]
                         [101 :db.schema/version 2]]"
        );

        // Test inserting :db.cardinality/many elements.
        assert_transact!(
            conn,
            "[[:db/add 200 :db.schema/attribute 100]
                                 [:db/add 200 :db.schema/attribute 101]]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[200 :db.schema/attribute 100 ?tx true]
                          [200 :db.schema/attribute 101 ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(
            conn.datoms(),
            "[[100 :db.schema/version 1]
                          [101 :db.schema/version 2]
                          [200 :db.schema/attribute 100]
                          [200 :db.schema/attribute 101]]"
        );

        // Test replacing existing :db.cardinality/one elements.
        assert_transact!(
            conn,
            "[[:db/add 100 :db.schema/version 11]
                                 [:db/add 101 :db.schema/version 22]]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[100 :db.schema/version 1 ?tx false]
                          [100 :db.schema/version 11 ?tx true]
                          [101 :db.schema/version 2 ?tx false]
                          [101 :db.schema/version 22 ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(
            conn.datoms(),
            "[[100 :db.schema/version 11]
                          [101 :db.schema/version 22]
                          [200 :db.schema/attribute 100]
                          [200 :db.schema/attribute 101]]"
        );

        // Test that asserting existing :db.cardinality/one elements doesn't change the store.
        assert_transact!(
            conn,
            "[[:db/add 100 :db.schema/version 11]
                                 [:db/add 101 :db.schema/version 22]]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(
            conn.datoms(),
            "[[100 :db.schema/version 11]
                          [101 :db.schema/version 22]
                          [200 :db.schema/attribute 100]
                          [200 :db.schema/attribute 101]]"
        );

        // Test that asserting existing :db.cardinality/many elements doesn't change the store.
        assert_transact!(
            conn,
            "[[:db/add 200 :db.schema/attribute 100]
                                 [:db/add 200 :db.schema/attribute 101]]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(
            conn.datoms(),
            "[[100 :db.schema/version 11]
                          [101 :db.schema/version 22]
                          [200 :db.schema/attribute 100]
                          [200 :db.schema/attribute 101]]"
        );
    }

    #[test]
    fn test_add() {
        run_test_add(TestConn::default());
    }

    #[test]
    fn test_tx_assertions() {
        let mut conn = TestConn::default();

        // Test that txInstant can be asserted.
        assert_transact!(
            conn,
            "[[:db/add (transaction-tx) :db/txInstant #inst \"2017-06-16T00:56:41.257Z\"]
                                 [:db/add 100 :db/ident :name/Ivan]
                                 [:db/add 101 :db/ident :name/Petr]]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[100 :db/ident :name/Ivan ?tx true]
                          [101 :db/ident :name/Petr ?tx true]
                          [?tx :db/txInstant #inst \"2017-06-16T00:56:41.257Z\" ?tx true]]"
        );

        // Test multiple txInstant with different values should fail.
        assert_transact!(conn, "[[:db/add (transaction-tx) :db/txInstant #inst \"2017-06-16T00:59:11.257Z\"]
                                 [:db/add (transaction-tx) :db/txInstant #inst \"2017-06-16T00:59:11.752Z\"]
                                 [:db/add 102 :db/ident :name/Vlad]]",
                         Err("schema constraint violation: cardinality conflicts:\n  CardinalityOneAddConflict { e: 268435458, a: 3, vs: {Instant(2017-06-16T00:59:11.257Z), Instant(2017-06-16T00:59:11.752Z)} }\n"));

        // Test multiple txInstants with the same value.
        assert_transact!(conn, "[[:db/add (transaction-tx) :db/txInstant #inst \"2017-06-16T00:59:11.257Z\"]
                                 [:db/add (transaction-tx) :db/txInstant #inst \"2017-06-16T00:59:11.257Z\"]
                                 [:db/add 103 :db/ident :name/Dimitri]
                                 [:db/add 104 :db/ident :name/Anton]]");
        assert_matches!(
            conn.last_transaction(),
            "[[103 :db/ident :name/Dimitri ?tx true]
                          [104 :db/ident :name/Anton ?tx true]
                          [?tx :db/txInstant #inst \"2017-06-16T00:59:11.257Z\" ?tx true]]"
        );

        // We need a few attributes to work with.
        assert_transact!(
            conn,
            "[[:db/add 111 :db/ident :test/str]
                                 [:db/add 111 :db/valueType :db.type/string]
                                 [:db/add 111 :db/cardinality :db.cardinality/one]
                                 [:db/add 222 :db/ident :test/ref]
                                 [:db/add 222 :db/valueType :db.type/ref]
                                 [:db/add 222 :db/cardinality :db.cardinality/one]]"
        );

        // Test that we can assert metadata about the current transaction.
        assert_transact!(
            conn,
            "[[:db/add (transaction-tx) :test/str \"We want metadata!\"]]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[?tx :db/txInstant ?ms ?tx true]
                          [?tx :test/str \"We want metadata!\" ?tx true]]"
        );

        // Test that we can use (transaction-tx) as a value.
        assert_transact!(conn, "[[:db/add 333 :test/ref (transaction-tx)]]");
        assert_matches!(
            conn.last_transaction(),
            "[[333 :test/ref ?tx ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );

        // Test that we type-check properly.  In the value position, (transaction-tx) yields a ref;
        // :db/ident expects a keyword.
        assert_transact!(conn, "[[:db/add 444 :db/ident (transaction-tx)]]",
                         Err("not yet implemented: Transaction function transaction-tx produced value of type :db.type/ref but expected type :db.type/keyword"));

        // Test that we can assert metadata about the current transaction.
        assert_transact!(
            conn,
            "[[:db/add (transaction-tx) :test/ref (transaction-tx)]]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[?tx :db/txInstant ?ms ?tx true]
                          [?tx :test/ref ?tx ?tx true]]"
        );
    }

    #[test]
    fn test_retract() {
        let mut conn = TestConn::default();

        // Insert a few :db.cardinality/one elements.
        assert_transact!(
            conn,
            "[[:db/add 100 :db.schema/version 1]
                                 [:db/add 101 :db.schema/version 2]]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[100 :db.schema/version 1 ?tx true]
                          [101 :db.schema/version 2 ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(
            conn.datoms(),
            "[[100 :db.schema/version 1]
                          [101 :db.schema/version 2]]"
        );

        // And a few :db.cardinality/many elements.
        assert_transact!(
            conn,
            "[[:db/add 200 :db.schema/attribute 100]
                                 [:db/add 200 :db.schema/attribute 101]]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[200 :db.schema/attribute 100 ?tx true]
                          [200 :db.schema/attribute 101 ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(
            conn.datoms(),
            "[[100 :db.schema/version 1]
                          [101 :db.schema/version 2]
                          [200 :db.schema/attribute 100]
                          [200 :db.schema/attribute 101]]"
        );

        // Test that we can retract :db.cardinality/one elements.
        assert_transact!(conn, "[[:db/retract 100 :db.schema/version 1]]");
        assert_matches!(
            conn.last_transaction(),
            "[[100 :db.schema/version 1 ?tx false]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(
            conn.datoms(),
            "[[101 :db.schema/version 2]
                          [200 :db.schema/attribute 100]
                          [200 :db.schema/attribute 101]]"
        );

        // Test that we can retract :db.cardinality/many elements.
        assert_transact!(conn, "[[:db/retract 200 :db.schema/attribute 100]]");
        assert_matches!(
            conn.last_transaction(),
            "[[200 :db.schema/attribute 100 ?tx false]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(
            conn.datoms(),
            "[[101 :db.schema/version 2]
                          [200 :db.schema/attribute 101]]"
        );

        // Verify that retracting :db.cardinality/{one,many} elements that are not present doesn't
        // change the store.
        assert_transact!(
            conn,
            "[[:db/retract 100 :db.schema/version 1]
                                 [:db/retract 200 :db.schema/attribute 100]]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(
            conn.datoms(),
            "[[101 :db.schema/version 2]
                          [200 :db.schema/attribute 101]]"
        );
    }

    #[test]
    fn test_db_doc_is_not_schema() {
        let mut conn = TestConn::default();

        // Neither transaction below is defining a new attribute.  That is, it's fine to use :db/doc
        // to describe any entity in the system, not just attributes.  And in particular, including
        // :db/doc shouldn't make the transactor consider the entity a schema attribute.
        assert_transact!(
            conn,
            r#"
            [{:db/doc "test"}]
        "#
        );

        assert_transact!(
            conn,
            r#"
            [{:db/ident :test/id :db/doc "test"}]
        "#
        );
    }

    // #253: validation errors name the attribute being installed, not its entid.
    #[test]
    fn test_attribute_validation_names_the_ident() {
        let mut conn = TestConn::default();
        assert_transact!(
            conn,
            "
            [{:db/ident :t/ft
              :db/valueType :db.type/string
              :db/cardinality :db.cardinality/one
              :db/fulltext true
              :db/index false}]",
            Err("bad schema assertion: :db/fulltext true without :db/index true for :t/ft")
        );
    }

    // Unique is required!
    #[test]
    fn test_upsert_issue_538() {
        let mut conn = TestConn::default();
        assert_transact!(conn, "
            [{:db/ident :person/name
              :db/valueType :db.type/string
              :db/cardinality :db.cardinality/many}
             {:db/ident :person/age
              :db/valueType :db.type/long
              :db/cardinality :db.cardinality/one}
             {:db/ident :person/email
              :db/valueType :db.type/string
              :db/unique :db.unique/identity
              :db/cardinality :db.cardinality/many}]",
              Err("bad schema assertion: :db/unique :db/unique_identity without :db/index true for :person/email"));
    }

    // TODO: don't use :db/ident to test upserts!
    #[test]
    fn test_upsert_vector() {
        let mut conn = TestConn::default();

        // Insert some :db.unique/identity elements.
        assert_transact!(
            conn,
            "[[:db/add 100 :db/ident :name/Ivan]
                                 [:db/add 101 :db/ident :name/Petr]]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[100 :db/ident :name/Ivan ?tx true]
                          [101 :db/ident :name/Petr ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(
            conn.datoms(),
            "[[100 :db/ident :name/Ivan]
                          [101 :db/ident :name/Petr]]"
        );

        // Upserting two tempids to the same entid works.
        let report = assert_transact!(
            conn,
            "[[:db/add \"t1\" :db/ident :name/Ivan]
                                              [:db/add \"t1\" :db.schema/attribute 100]
                                              [:db/add \"t2\" :db/ident :name/Petr]
                                              [:db/add \"t2\" :db.schema/attribute 101]]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[100 :db.schema/attribute :name/Ivan ?tx true]
                          [101 :db.schema/attribute :name/Petr ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(
            conn.datoms(),
            "[[100 :db/ident :name/Ivan]
                          [100 :db.schema/attribute :name/Ivan]
                          [101 :db/ident :name/Petr]
                          [101 :db.schema/attribute :name/Petr]]"
        );
        assert_matches!(
            tempids(&report),
            "{\"t1\" 100
                          \"t2\" 101}"
        );

        // Upserting a tempid works.  The ref doesn't have to exist (at this time), but we can't
        // reuse an existing ref due to :db/unique :db.unique/value.
        let report = assert_transact!(
            conn,
            "[[:db/add \"t1\" :db/ident :name/Ivan]
                                              [:db/add \"t1\" :db.schema/attribute 102]]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[100 :db.schema/attribute 102 ?tx true]
                          [?true :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(
            conn.datoms(),
            "[[100 :db/ident :name/Ivan]
                          [100 :db.schema/attribute :name/Ivan]
                          [100 :db.schema/attribute 102]
                          [101 :db/ident :name/Petr]
                          [101 :db.schema/attribute :name/Petr]]"
        );
        assert_matches!(tempids(&report), "{\"t1\" 100}");

        // A tempid used only as a value is an error (#384), as in Datomic.
        assert_transact!(
            conn,
            "[[:db/add \"t1\" :db.schema/attribute \"t2\"]]",
            Err(":db.error/tempid-not-an-entity tempid \"t2\" used only as value in transaction")
        );

        // A single complex upsert allocates a new entid.
        let report = assert_transact!(
            conn,
            "[[:db/add \"t1\" :db.schema/attribute \"t2\"]
                                              [:db/add \"t2\" :db/doc \"t2\"]]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[65536 :db.schema/attribute 65537 ?tx true]
                          [65537 :db/doc \"t2\" ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(
            tempids(&report),
            "{\"t1\" 65536
                          \"t2\" 65537}"
        );

        // Conflicting upserts fail.
        assert_transact!(conn, "[[:db/add \"t1\" :db/ident :name/Ivan]
                                 [:db/add \"t1\" :db/ident :name/Petr]]",
                         Err("schema constraint violation: conflicting upserts:\n  tempid External(\"t1\") upserts to {KnownEntid(100), KnownEntid(101)}\n"));

        // The error messages of conflicting upserts gives information about all failing upserts (in a particular generation).
        assert_transact!(conn, "[[:db/add \"t2\" :db/ident :name/Grigory]
                                 [:db/add \"t2\" :db/ident :name/Petr]
                                 [:db/add \"t2\" :db/ident :name/Ivan]
                                 [:db/add \"t1\" :db/ident :name/Ivan]
                                 [:db/add \"t1\" :db/ident :name/Petr]]",
                         Err("schema constraint violation: conflicting upserts:\n  tempid External(\"t1\") upserts to {KnownEntid(100), KnownEntid(101)}\n  tempid External(\"t2\") upserts to {KnownEntid(100), KnownEntid(101)}\n"));

        // tempids in :db/retract that don't upsert fail.
        assert_transact!(conn, "[[:db/retract \"t1\" :db/ident :name/Anonymous]]",
                         Err("not yet implemented: [:db/retract ...] entity referenced tempid that did not upsert: t1"));

        // tempids in :db/retract that do upsert are retracted.  The ref given doesn't exist, so the
        // assertion will be ignored.
        let report = assert_transact!(
            conn,
            "[[:db/add \"t1\" :db/ident :name/Ivan]
                                              [:db/retract \"t1\" :db.schema/attribute 103]]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(tempids(&report), "{\"t1\" 100}");

        // A multistep upsert.  The upsert algorithm will first try to resolve "t1", fail, and then
        // allocate both "t1" and "t2".
        let report = assert_transact!(
            conn,
            "[[:db/add \"t1\" :db/ident :name/Josef]
                                              [:db/add \"t2\" :db.schema/attribute \"t1\"]]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[65538 :db/ident :name/Josef ?tx true]
                          [65539 :db.schema/attribute :name/Josef ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(
            tempids(&report),
            "{\"t1\" 65538
                          \"t2\" 65539}"
        );

        // A multistep insert.  This time, we can resolve both, but we have to try "t1", succeed,
        // and then resolve "t2".
        // TODO: We can't quite test this without more schema elements.
        // conn.transact("[[:db/add \"t1\" :db/ident :name/Josef]
        //                 [:db/add \"t2\" :db/ident \"t1\"]]");
        // assert_matches!(conn.last_transaction(),
        //                 "[[65538 :db/ident :name/Josef]
        //                   [65538 :db/ident :name/Karl]
        //                   [?tx :db/txInstant ?ms ?tx true]]");
    }

    #[test]
    fn test_resolved_upserts() {
        let mut conn = TestConn::default();
        assert_transact!(
            conn,
            "[
            {:db/ident :test/id
             :db/valueType :db.type/string
             :db/unique :db.unique/identity
             :db/index true
             :db/cardinality :db.cardinality/one}
            {:db/ident :test/ref
             :db/valueType :db.type/ref
             :db/unique :db.unique/identity
             :db/index true
             :db/cardinality :db.cardinality/one}
        ]"
        );

        // Partial data for :test/id, links via :test/ref.
        assert_transact!(
            conn,
            r#"[
            [:db/add 100 :test/id "0"]
            [:db/add 101 :test/ref 100]
            [:db/add 102 :test/ref 101]
            [:db/add 103 :test/ref 102]
        ]"#
        );

        // Fill in the rest of the data for :test/id, using the links of :test/ref.
        let report = assert_transact!(
            conn,
            r#"[
            {:db/id "a" :test/id "0"}
            {:db/id "b" :test/id "1" :test/ref "a"}
            {:db/id "c" :test/id "2" :test/ref "b"}
            {:db/id "d" :test/id "3" :test/ref "c"}
        ]"#
        );

        assert_matches!(
            tempids(&report),
            r#"{
            "a" 100
            "b" 101
            "c" 102
            "d" 103
        }"#
        );

        assert_matches!(
            conn.last_transaction(),
            r#"[
            [101 :test/id "1" ?tx true]
            [102 :test/id "2" ?tx true]
            [103 :test/id "3" ?tx true]
            [?tx :db/txInstant ?ms ?tx true]
        ]"#
        );
    }

    /// `resolve_avs` must stay O(pairs x log store): it seeks a datom by its value for each pair.
    /// Checked at 100k datoms for 1 and 500 pairs, with and without statistics.
    #[test]
    fn test_resolve_avs_plan() {
        let mut conn = TestConn::default();
        assert_transact!(
            conn,
            r#"[{:db/ident :test/key :db/valueType :db.type/string :db/cardinality :db.cardinality/one
                  :db/unique :db.unique/identity :db/index true}
                 {:db/ident :test/title :db/valueType :db.type/string :db/cardinality :db.cardinality/one
                  :db/unique :db.unique/identity :db/index true :db/fulltext true}]"#
        );
        let key = conn
            .schema
            .require_entid(&to_namespaced_keyword(":test/key").unwrap())
            .unwrap()
            .0;
        conn.sqlite
            .execute_batch(&format!(
                "WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 99999)
                 INSERT INTO datoms (e, a, v, tx, value_type_tag, index_avet, unique_value)
                 SELECT 100000 + i, {key}, 'k' || i, 268435457, 10, 1, 1 FROM n;"
            ))
            .unwrap();
        // Without statistics (a fresh store) and with them.
        for (analyze, count) in [(false, 1), (false, 500), (true, 1), (true, 500)] {
            if analyze {
                conn.sqlite.execute_batch("ANALYZE").unwrap();
            }
            let plan: Vec<String> = conn
                .sqlite
                .prepare(&format!("EXPLAIN QUERY PLAN {}", resolve_avs_sql(count)))
                .unwrap()
                .query_map(
                    params_from_iter(std::iter::repeat_n(0i64, 4 * count)),
                    |r| r.get(3),
                )
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            let plan = plan.join("\n");
            let lines: Vec<&str> = plan.lines().collect();
            let d: Vec<&&str> = lines.iter().filter(|l| l.contains(" d ")).collect();
            assert_eq!(
                d,
                [&"SEARCH d USING INDEX idx_datoms_avet (a=? AND value_type_tag=? AND v=?)"],
                "{count} pairs:\n{plan}"
            );
            // Only the pairs themselves are scanned.
            assert!(
                lines
                    .iter()
                    .filter(|l| l.starts_with("SCAN "))
                    .all(|l| *l == "SCAN t" || l.contains("CONSTANT ROW")),
                "{count} pairs:\n{plan}"
            );
        }
    }

    #[test]
    fn test_sqlite_limit() {
        let conn = new_connection("").expect("Couldn't open in-memory db");
        let initial = conn.limit(Limit::SQLITE_LIMIT_VARIABLE_NUMBER).unwrap();
        // Sanity check.
        assert!(initial > 500);

        // Make sure setting works.
        conn.set_limit(Limit::SQLITE_LIMIT_VARIABLE_NUMBER, 222)
            .unwrap();
        assert_eq!(
            222,
            conn.limit(Limit::SQLITE_LIMIT_VARIABLE_NUMBER).unwrap()
        );
    }

    #[test]
    fn test_db_install() {
        let mut conn = TestConn::default();

        // We're missing some tests here, since our implementation is incomplete.
        // See https://github.com/mozilla/mentat/issues/797

        // We can assert a new schema attribute.
        assert_transact!(
            conn,
            "[[:db/add 100 :db/ident :test/ident]
                                 [:db/add 100 :db/valueType :db.type/long]
                                 [:db/add 100 :db/cardinality :db.cardinality/many]]"
        );

        assert_eq!(
            conn.schema.entid_map.get(&100).cloned().unwrap(),
            to_namespaced_keyword(":test/ident").unwrap()
        );
        assert_eq!(
            conn.schema
                .ident_map
                .get(&to_namespaced_keyword(":test/ident").unwrap())
                .cloned()
                .unwrap(),
            100
        );
        let attribute = conn.schema.attribute_for_entid(100).unwrap().clone();
        assert_eq!(attribute.value_type, ValueType::Long);
        assert!(attribute.multival);
        assert!(!attribute.fulltext);

        assert_matches!(
            conn.last_transaction(),
            "[[100 :db/ident :test/ident ?tx true]
                          [100 :db/valueType :db.type/long ?tx true]
                          [100 :db/cardinality :db.cardinality/many ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(
            conn.datoms(),
            "[[100 :db/ident :test/ident]
                          [100 :db/valueType :db.type/long]
                          [100 :db/cardinality :db.cardinality/many]]"
        );

        // Let's check we actually have the schema characteristics we expect.
        let attribute = conn.schema.attribute_for_entid(100).unwrap().clone();
        assert_eq!(attribute.value_type, ValueType::Long);
        assert!(attribute.multival);
        assert!(!attribute.fulltext);

        // Let's check that we can use the freshly installed attribute.
        assert_transact!(
            conn,
            "[[:db/add 101 100 -10]
                                 [:db/add 101 :test/ident -9]]"
        );

        assert_matches!(
            conn.last_transaction(),
            "[[101 :test/ident -10 ?tx true]
                          [101 :test/ident -9 ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );

        // Cannot retract a single characteristic of an installed attribute.
        assert_transact!(
            conn,
            "[[:db/retract 100 :db/cardinality :db.cardinality/many]]",
            Err("bad schema assertion: Retracting attribute 8 for entity 100 not permitted.")
        );

        // Cannot retract a single characteristic of an installed attribute.
        assert_transact!(
            conn,
            "[[:db/retract 100 :db/valueType :db.type/long]]",
            Err("bad schema assertion: Retracting attribute 7 for entity 100 not permitted.")
        );

        // Cannot retract a non-defining set of characteristics of an installed attribute.
        assert_transact!(conn,
                         "[[:db/retract 100 :db/valueType :db.type/long]
                         [:db/retract 100 :db/cardinality :db.cardinality/many]]",
                         Err("bad schema assertion: Retracting defining attributes of a schema without retracting its :db/ident is not permitted."));

        // See https://github.com/mozilla/mentat/issues/796.
        // assert_transact!(conn,
        //                 "[[:db/retract 100 :db/ident :test/ident]]",
        //                 Err("bad schema assertion: Retracting :db/ident of a schema without retracting its defining attributes is not permitted."));

        // Can retract all of characterists of an installed attribute in one go.
        assert_transact!(
            conn,
            "[[:db/retract 100 :db/cardinality :db.cardinality/many]
                         [:db/retract 100 :db/valueType :db.type/long]
                         [:db/retract 100 :db/ident :test/ident]]"
        );

        // Installing an attribute without a :db/ident is not allowed (#286).
        assert_transact!(
            conn,
            "[[:db/add 101 :db/valueType :db.type/long]
                                 [:db/add 101 :db/cardinality :db.cardinality/many]]",
            Err("bad schema assertion: incomplete schema attribute definition (entity 101): missing :db/ident. A schema attribute requires :db/ident, :db/valueType, and :db/cardinality.")
        );
    }

    /// What 1.23.0 deprecated still works.
    #[test]
    #[allow(deprecated)]
    fn test_deprecated_functions() {
        let mut conn = new_connection("").unwrap();
        {
            let (tx, db) = create_empty_current_version(&mut conn).unwrap();
            assert_eq!(get_user_version(&tx).unwrap(), CURRENT_VERSION);
            assert!(has_table(&tx, "datoms").unwrap());
            assert!(db.partition_map.contains_key(":db.part/tx"));
        }
        assert_eq!(get_user_version(&conn).unwrap(), 0);

        let mut conn = TestConn::default();
        assert_transact!(
            conn,
            "[{:db/id 100 :db/ident :test/n :db/valueType :db.type/long
               :db/cardinality :db.cardinality/one}]"
        );
        let committed = committed_metadata_assertions(&conn.sqlite, conn.last_tx_id()).unwrap();
        assert_eq!(committed.len(), 3);
        assert!(committed.iter().all(|&(e, _, _, added)| e == 100 && added));
        assert_transact!(conn, "[[:db/add 101 :test/n 1]]");
        assert_transact!(
            conn,
            "[[:db/retract 101 :test/n 1] [:db/retract 101 :test/n 2]]"
        );
        assert_eq!(
            conn.sqlite.unmatched_retractions().unwrap(),
            [(101, 100, TypedValue::Long(2))]
        );
    }

    // #281: a store that implements only the pre-1.18.0 MentatStoring methods still
    // transacts; its reports say they were not counted.
    #[test]
    fn test_store_without_datom_counts() {
        struct Old<'c>(&'c rusqlite::Connection);
        impl MentatStoring for Old<'_> {
            fn resolve_avs<'a>(&self, avs: &'a [&'a AVPair]) -> Result<AVMap<'a>> {
                self.0.resolve_avs(avs)
            }
            fn begin_tx_application(&self) -> Result<()> {
                self.0.begin_tx_application()
            }
            fn insert_non_fts_searches(&self, e: &[ReducedEntity], t: SearchType) -> Result<()> {
                self.0.insert_non_fts_searches(e, t)
            }
            fn insert_fts_searches(&self, e: &[ReducedEntity], t: SearchType) -> Result<()> {
                self.0.insert_fts_searches(e, t)
            }
            fn materialize_mentat_transaction(&self, tx_id: Entid) -> Result<()> {
                self.0.materialize_mentat_transaction(tx_id)
            }
            fn commit_mentat_transaction(&self, tx_id: Entid) -> Result<()> {
                self.0.commit_mentat_transaction(tx_id)
            }
            fn resolved_metadata_assertions(
                &self,
            ) -> Result<Vec<(Entid, Entid, TypedValue, bool)>> {
                self.0.resolved_metadata_assertions()
            }
            fn write_partition_map(&self, partition_map: &PartitionMap) -> Result<()> {
                MentatStoring::write_partition_map(self.0, partition_map)
            }
            fn committed_metadata_assertions(
                &self,
                tx_id: Entid,
            ) -> Result<Vec<(Entid, Entid, TypedValue, bool)>> {
                MentatStoring::committed_metadata_assertions(self.0, tx_id)
            }
            fn update_metadata(
                &self,
                old: &Schema,
                new: &Schema,
                report: &metadata::MetadataReport,
            ) -> Result<()> {
                MentatStoring::update_metadata(self.0, old, new, report)
            }
            fn current_values(&self, e: Entid, a: Entid) -> Result<Vec<TypedValue>> {
                self.0.current_values(e, a)
            }
            fn entity_datoms(&self, e: Entid) -> Result<Vec<(Entid, TypedValue)>> {
                self.0.entity_datoms(e)
            }
            fn referrers(&self, e: Entid) -> Result<Vec<(Entid, Entid)>> {
                self.0.referrers(e)
            }
        }
        let conn = TestConn::default();
        let tx = "[[:db/add \"a\" :db/doc \"x\"]]";
        let (report, ..) = crate::transact(
            &Old(&conn.sqlite),
            conn.partition_map.clone(),
            &conn.schema,
            &conn.schema,
            crate::NullWatcher(),
            edn::parse::entities(tx).unwrap(),
        )
        .expect("transacts");
        assert_eq!(
            (report.datoms_asserted, report.datoms_retracted),
            (None, None)
        );
        assert!(!report.is_empty());
    }

    // #286: a new attribute needs :db/ident, :db/valueType and :db/cardinality.
    #[test]
    fn test_new_attribute_needs_minimal_set() {
        let mut conn = TestConn::default();
        assert_transact!(conn,
            "[[:db/add \"p\" :db/ident :test/prop] [:db/add \"p\" :db/valueType :db.type/string]]",
            Err("bad schema assertion: incomplete schema attribute definition for ':test/prop': missing :db/cardinality. A schema attribute requires :db/ident, :db/valueType, and :db/cardinality."));
        assert_transact!(conn,
            "[[:db/add \"p\" :db/ident :test/prop] [:db/add \"p\" :db/cardinality :db.cardinality/one]]",
            Err("bad schema assertion: incomplete schema attribute definition for ':test/prop': missing :db/valueType. A schema attribute requires :db/ident, :db/valueType, and :db/cardinality."));
        assert_transact!(conn,
            "[[:db/add \"p\" :db/valueType :db.type/string] [:db/add \"p\" :db/cardinality :db.cardinality/one]]",
            Err("bad schema assertion: incomplete schema attribute definition (entity 65536): missing :db/ident. A schema attribute requires :db/ident, :db/valueType, and :db/cardinality."));

        // A bare ident is fine (it names an entity, not an attribute).
        assert_transact!(conn, "[[:db/add \"p\" :db/ident :test/prop]]");
        // The full set is fine, also when the ident came in an earlier transaction.
        assert_transact!(conn,
            "[[:db/add :test/prop :db/valueType :db.type/string] [:db/add :test/prop :db/cardinality :db.cardinality/one]]");
        // Altering an existing attribute needs only the changed piece.
        assert_transact!(conn, "[[:db/add :test/prop :db/index true]]");
        assert_transact!(
            conn,
            "[[:db/add :test/prop :db/cardinality :db.cardinality/many]]"
        );
    }

    // #286: a store whose attribute predates the rule (no :db/ident) still opens and alters.
    #[test]
    fn test_existing_half_defined_attribute_still_reads() {
        let mut conn = TestConn::default();
        conn.sqlite
            .execute_batch(
                "INSERT INTO datoms (e, a, v, value_type_tag, tx, index_avet, index_vaet, index_fulltext, unique_value)
                 VALUES (101, 7, 25, 0, 268435457, 0, 1, 0, 0), (101, 8, 33, 0, 268435457, 0, 1, 0, 0);
                 INSERT INTO schema (e, a, v, value_type_tag) VALUES (101, 7, 25, 0), (101, 8, 33, 0);",
            )
            .expect("insert a half-defined attribute");
        let db = read_db(&conn.sqlite).expect("store opens");
        assert!(db.schema.attribute_for_entid(101).is_some());
        conn.schema = db.schema;
        assert_transact!(conn, "[[:db/add 101 :db/index true]]");
    }

    #[test]
    fn test_db_alter() {
        let mut conn = TestConn::default();

        // Start by installing a :db.cardinality/one attribute.
        assert_transact!(
            conn,
            "[[:db/add 100 :db/ident :test/ident]
                                 [:db/add 100 :db/valueType :db.type/keyword]
                                 [:db/add 100 :db/cardinality :db.cardinality/one]]"
        );

        // Trying to alter the :db/valueType will fail.
        assert_transact!(conn, "[[:db/add 100 :db/valueType :db.type/long]]",
                         Err("bad schema assertion: Schema alteration for existing attribute :test/ident is not valid"));

        // But we can alter the cardinality.
        assert_transact!(conn, "[[:db/add 100 :db/cardinality :db.cardinality/many]]");

        assert_matches!(
            conn.last_transaction(),
            "[[100 :db/cardinality :db.cardinality/one ?tx false]
                          [100 :db/cardinality :db.cardinality/many ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(
            conn.datoms(),
            "[[100 :db/ident :test/ident]
                          [100 :db/valueType :db.type/keyword]
                          [100 :db/cardinality :db.cardinality/many]]"
        );

        // Let's check we actually have the schema characteristics we expect.
        let attribute = conn.schema.attribute_for_entid(100).unwrap().clone();
        assert_eq!(attribute.value_type, ValueType::Keyword);
        assert!(attribute.multival);
        assert!(!attribute.fulltext);

        // Let's check that we can use the freshly altered attribute's new characteristic.
        assert_transact!(
            conn,
            "[[:db/add 101 100 :test/value1]
                                 [:db/add 101 :test/ident :test/value2]]"
        );

        assert_matches!(
            conn.last_transaction(),
            "[[101 :test/ident :test/value1 ?tx true]
                          [101 :test/ident :test/value2 ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
    }

    #[test]
    fn test_db_ident() {
        let mut conn = TestConn::default();

        // We can assert a new :db/ident.
        assert_transact!(conn, "[[:db/add 100 :db/ident :name/Ivan]]");
        assert_matches!(
            conn.last_transaction(),
            "[[100 :db/ident :name/Ivan ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(conn.datoms(), "[[100 :db/ident :name/Ivan]]");
        assert_eq!(
            conn.schema.entid_map.get(&100).cloned().unwrap(),
            to_namespaced_keyword(":name/Ivan").unwrap()
        );
        assert_eq!(
            conn.schema
                .ident_map
                .get(&to_namespaced_keyword(":name/Ivan").unwrap())
                .cloned()
                .unwrap(),
            100
        );

        // We can re-assert an existing :db/ident.
        assert_transact!(conn, "[[:db/add 100 :db/ident :name/Ivan]]");
        assert_matches!(
            conn.last_transaction(),
            "[[?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(conn.datoms(), "[[100 :db/ident :name/Ivan]]");
        assert_eq!(
            conn.schema.entid_map.get(&100).cloned().unwrap(),
            to_namespaced_keyword(":name/Ivan").unwrap()
        );
        assert_eq!(
            conn.schema
                .ident_map
                .get(&to_namespaced_keyword(":name/Ivan").unwrap())
                .cloned()
                .unwrap(),
            100
        );

        // We can alter an existing :db/ident to have a new keyword.
        assert_transact!(conn, "[[:db/add :name/Ivan :db/ident :name/Petr]]");
        assert_matches!(
            conn.last_transaction(),
            "[[100 :db/ident :name/Ivan ?tx false]
                          [100 :db/ident :name/Petr ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(conn.datoms(), "[[100 :db/ident :name/Petr]]");
        // Entid map is updated.
        assert_eq!(
            conn.schema.entid_map.get(&100).cloned().unwrap(),
            to_namespaced_keyword(":name/Petr").unwrap()
        );
        // Ident map contains the new ident.
        assert_eq!(
            conn.schema
                .ident_map
                .get(&to_namespaced_keyword(":name/Petr").unwrap())
                .cloned()
                .unwrap(),
            100
        );
        // Ident map no longer contains the old ident.
        assert!(!conn
            .schema
            .ident_map
            .contains_key(&to_namespaced_keyword(":name/Ivan").unwrap()));

        // We can re-purpose an old ident.
        assert_transact!(conn, "[[:db/add 101 :db/ident :name/Ivan]]");
        assert_matches!(
            conn.last_transaction(),
            "[[101 :db/ident :name/Ivan ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(
            conn.datoms(),
            "[[100 :db/ident :name/Petr]
                          [101 :db/ident :name/Ivan]]"
        );
        // Entid map contains both entids.
        assert_eq!(
            conn.schema.entid_map.get(&100).cloned().unwrap(),
            to_namespaced_keyword(":name/Petr").unwrap()
        );
        assert_eq!(
            conn.schema.entid_map.get(&101).cloned().unwrap(),
            to_namespaced_keyword(":name/Ivan").unwrap()
        );
        // Ident map contains the new ident.
        assert_eq!(
            conn.schema
                .ident_map
                .get(&to_namespaced_keyword(":name/Petr").unwrap())
                .cloned()
                .unwrap(),
            100
        );
        // Ident map contains the old ident, but re-purposed to the new entid.
        assert_eq!(
            conn.schema
                .ident_map
                .get(&to_namespaced_keyword(":name/Ivan").unwrap())
                .cloned()
                .unwrap(),
            101
        );

        // We can retract an existing :db/ident.
        assert_transact!(conn, "[[:db/retract :name/Petr :db/ident :name/Petr]]");
        // It's really gone.
        assert!(!conn.schema.entid_map.contains_key(&100));
        assert!(!conn
            .schema
            .ident_map
            .contains_key(&to_namespaced_keyword(":name/Petr").unwrap()));
    }

    #[test]
    fn test_db_alter_cardinality() {
        let mut conn = TestConn::default();

        // Start by installing a :db.cardinality/one attribute.
        assert_transact!(
            conn,
            "[[:db/add 100 :db/ident :test/ident]
                                 [:db/add 100 :db/valueType :db.type/long]
                                 [:db/add 100 :db/cardinality :db.cardinality/one]]"
        );

        assert_transact!(conn, "[[:db/add 200 :test/ident 1]]");

        // We can always go from :db.cardinality/one to :db.cardinality/many.
        assert_transact!(conn, "[[:db/add 100 :db/cardinality :db.cardinality/many]]");

        assert_transact!(conn, "[[:db/add 200 :test/ident 2]]");

        assert_matches!(
            conn.datoms(),
            "[[100 :db/ident :test/ident]
                          [100 :db/valueType :db.type/long]
                          [100 :db/cardinality :db.cardinality/many]
                          [200 :test/ident 1]
                          [200 :test/ident 2]]"
        );

        // We can't always go from :db.cardinality/many to :db.cardinality/one.
        assert_transact!(conn, "[[:db/add 100 :db/cardinality :db.cardinality/one]]",
                         // TODO: give more helpful error details.
                         Err("schema alteration failed: Cannot alter schema attribute 100 to be :db.cardinality/one"));

        // But we can when no entity has two values (#286): with one value each, or no data.
        assert_transact!(
            conn,
            "[[:db/retract 200 :test/ident 2] [:db/add 201 :test/ident 3]]"
        );
        assert_transact!(conn, "[[:db/add 100 :db/cardinality :db.cardinality/one]]");
        assert_transact!(
            conn,
            "[[:db/add 101 :db/ident :test/empty]
              [:db/add 101 :db/valueType :db.type/long]
              [:db/add 101 :db/cardinality :db.cardinality/many]]"
        );
        assert_transact!(conn, "[[:db/add 101 :db/cardinality :db.cardinality/one]]");
    }

    #[test]
    fn test_db_alter_unique_value() {
        let mut conn = TestConn::default();

        // Start by installing a :db.cardinality/one attribute.
        assert_transact!(
            conn,
            "[[:db/add 100 :db/ident :test/ident]
                                 [:db/add 100 :db/valueType :db.type/long]
                                 [:db/add 100 :db/cardinality :db.cardinality/one]]"
        );

        assert_transact!(
            conn,
            "[[:db/add 200 :test/ident 1]
                                 [:db/add 201 :test/ident 1]]"
        );

        // We can't always migrate to be :db.unique/value.
        assert_transact!(conn, "[[:db/add :test/ident :db/unique :db.unique/value]]",
                         // TODO: give more helpful error details.
                         Err("schema alteration failed: Cannot alter schema attribute 100 to be :db.unique/value"));

        // Not even indirectly!
        assert_transact!(conn, "[[:db/add :test/ident :db/unique :db.unique/identity]]",
                         // TODO: give more helpful error details.
                         Err("schema alteration failed: Cannot alter schema attribute 100 to be :db.unique/identity"));

        // But we can if we make sure there's no repeated [a v] pair.
        assert_transact!(conn, "[[:db/add 201 :test/ident 2]]");

        assert_transact!(
            conn,
            "[[:db/add :test/ident :db/index true]
                                 [:db/add :test/ident :db/unique :db.unique/value]
                                 [:db/add :db.part/db :db.alter/attribute 100]]"
        );

        // We can also retract the uniqueness constraint altogether.
        assert_transact!(
            conn,
            "[[:db/retract :test/ident :db/unique :db.unique/value]]"
        );

        // Once we've done so, the schema shows it's not unique…
        {
            let attr = conn
                .schema
                .attribute_for_ident(&Keyword::namespaced("test", "ident"))
                .unwrap()
                .0;
            assert_eq!(None, attr.unique);
        }

        // … and we can add more assertions with duplicate values.
        assert_transact!(
            conn,
            "[[:db/add 121 :test/ident 1]
                                 [:db/add 221 :test/ident 2]]"
        );
    }

    /// Issue #119: each datom's index_avet, index_vaet, index_fulltext and unique_value flags
    /// follow its attribute's :db/index, ref type, :db/fulltext and :db/unique, when written and
    /// when the attribute is altered.
    #[test]
    fn test_datom_flags_follow_the_attribute() {
        let mut conn = TestConn::default();
        assert_transact!(
            conn,
            "[{:db/id 100 :db/ident :f/plain :db/valueType :db.type/long :db/cardinality :db.cardinality/one}
              {:db/id 101 :db/ident :f/indexed :db/valueType :db.type/long :db/cardinality :db.cardinality/one :db/index true}
              {:db/id 102 :db/ident :f/ref :db/valueType :db.type/ref :db/cardinality :db.cardinality/one}
              {:db/id 103 :db/ident :f/text :db/valueType :db.type/string :db/cardinality :db.cardinality/one :db/fulltext true :db/index true}
              {:db/id 104 :db/ident :f/unique :db/valueType :db.type/string :db/cardinality :db.cardinality/one :db/unique :db.unique/value :db/index true}
              {:db/id 105 :db/ident :f/identity :db/valueType :db.type/string :db/cardinality :db.cardinality/one :db/unique :db.unique/identity :db/index true}]"
        );
        assert_transact!(
            conn,
            "[{:db/id 200 :f/plain 1 :f/indexed 2 :f/ref 200 :f/text \"t\" :f/unique \"u\" :f/identity \"i\"}]"
        );
        let flags = |conn: &TestConn| -> Vec<(i64, [bool; 4])> {
            conn.sqlite
                .prepare(
                    "SELECT a, index_avet, index_vaet, index_fulltext, unique_value \
                     FROM datoms WHERE e = 200 ORDER BY a",
                )
                .unwrap()
                .query_map([], |r| {
                    Ok((r.get(0)?, [r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?]))
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        //            avet   vaet   fulltext unique
        assert_eq!(
            flags(&conn),
            vec![
                (100, [false, false, false, false]),
                (101, [true, false, false, false]),
                (102, [false, true, false, false]),
                (103, [true, false, true, false]),
                (104, [true, false, false, true]),
                (105, [true, false, false, true]),
            ]
        );

        // Altering :db/index and :db/unique updates the existing datoms.
        assert_transact!(
            conn,
            "[[:db/add 100 :db/index true] [:db/add 100 :db/unique :db.unique/value]
              [:db/add 101 :db/index false] [:db/retract 104 :db/unique :db.unique/value]]"
        );
        let altered = flags(&conn);
        assert_eq!(
            [altered[0], altered[1], altered[4]],
            [
                (100, [true, false, false, true]),
                (101, [false, false, false, false]),
                (104, [true, false, false, false]),
            ]
        );
    }

    #[test]
    fn test_db_double_retraction_issue_818() {
        let mut conn = TestConn::default();

        // Start by installing a :db.cardinality/one attribute.
        assert_transact!(
            conn,
            "[[:db/add 100 :db/ident :test/ident]
                                 [:db/add 100 :db/valueType :db.type/string]
                                 [:db/add 100 :db/cardinality :db.cardinality/one]
                                 [:db/add 100 :db/unique :db.unique/identity]
                                 [:db/add 100 :db/index true]]"
        );

        assert_transact!(conn, "[[:db/add 200 :test/ident \"Oi\"]]");

        assert_transact!(
            conn,
            "[[:db/add 200 :test/ident \"Ai!\"]
                                 [:db/retract 200 :test/ident \"Oi\"]]"
        );

        assert_matches!(
            conn.last_transaction(),
            "[[200 :test/ident \"Ai!\" ?tx true]
                          [200 :test/ident \"Oi\" ?tx false]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );

        assert_matches!(
            conn.datoms(),
            "[[100 :db/ident :test/ident]
                          [100 :db/valueType :db.type/string]
                          [100 :db/cardinality :db.cardinality/one]
                          [100 :db/unique :db.unique/identity]
                          [100 :db/index true]
                          [200 :test/ident \"Ai!\"]]"
        );
    }

    /// Verify that we can't alter :db/fulltext schema characteristics at all.
    #[test]
    fn test_db_alter_fulltext() {
        let mut conn = TestConn::default();

        // Start by installing a :db/fulltext true and a :db/fulltext unset attribute.
        assert_transact!(
            conn,
            "[[:db/add 111 :db/ident :test/fulltext]
                                 [:db/add 111 :db/valueType :db.type/string]
                                 [:db/add 111 :db/cardinality :db.cardinality/one]
                                 [:db/add 111 :db/unique :db.unique/identity]
                                 [:db/add 111 :db/index true]
                                 [:db/add 111 :db/fulltext true]
                                 [:db/add 222 :db/ident :test/string]
                                 [:db/add 222 :db/cardinality :db.cardinality/one]
                                 [:db/add 222 :db/valueType :db.type/string]
                                 [:db/add 222 :db/index true]]"
        );

        assert_transact!(
            conn,
            "[[:db/retract 111 :db/fulltext true]]",
            Err("bad schema assertion: Retracting attribute 12 for entity 111 not permitted.")
        );

        assert_transact!(conn,
                         "[[:db/add 222 :db/fulltext true]]",
                         Err("bad schema assertion: Schema alteration for existing attribute :test/string is not valid"));
    }

    #[test]
    fn test_db_fulltext() {
        let mut conn = TestConn::default();

        // Start by installing a few :db/fulltext true attributes.
        assert_transact!(
            conn,
            "[[:db/add 111 :db/ident :test/fulltext]
                                 [:db/add 111 :db/valueType :db.type/string]
                                 [:db/add 111 :db/cardinality :db.cardinality/one]
                                 [:db/add 111 :db/unique :db.unique/identity]
                                 [:db/add 111 :db/index true]
                                 [:db/add 111 :db/fulltext true]
                                 [:db/add 222 :db/ident :test/other]
                                 [:db/add 222 :db/cardinality :db.cardinality/one]
                                 [:db/add 222 :db/valueType :db.type/string]
                                 [:db/add 222 :db/index true]
                                 [:db/add 222 :db/fulltext true]]"
        );

        // Let's check we actually have the schema characteristics we expect.
        let fulltext = conn
            .schema
            .attribute_for_entid(111)
            .cloned()
            .expect(":test/fulltext");
        assert_eq!(fulltext.value_type, ValueType::String);
        assert!(fulltext.fulltext);
        assert!(!fulltext.multival);
        assert_eq!(fulltext.unique, Some(attribute::Unique::Identity));

        let other = conn
            .schema
            .attribute_for_entid(222)
            .cloned()
            .expect(":test/other");
        assert_eq!(other.value_type, ValueType::String);
        assert!(other.fulltext);
        assert!(!other.multival);
        assert_eq!(other.unique, None);

        // We can add fulltext indexed datoms.
        assert_transact!(conn, "[[:db/add 301 :test/fulltext \"test this\"]]");
        // value column is rowid into fulltext table.
        assert_matches!(conn.fulltext_values(), "[[1 \"test this\"]]");
        assert_matches!(
            conn.last_transaction(),
            "[[301 :test/fulltext 1 ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(
            conn.datoms(),
            "[[111 :db/ident :test/fulltext]
                          [111 :db/valueType :db.type/string]
                          [111 :db/cardinality :db.cardinality/one]
                          [111 :db/unique :db.unique/identity]
                          [111 :db/index true]
                          [111 :db/fulltext true]
                          [222 :db/ident :test/other]
                          [222 :db/valueType :db.type/string]
                          [222 :db/cardinality :db.cardinality/one]
                          [222 :db/index true]
                          [222 :db/fulltext true]
                          [301 :test/fulltext 1]]"
        );

        // We can replace existing fulltext indexed datoms.
        assert_transact!(conn, "[[:db/add 301 :test/fulltext \"alternate thing\"]]");
        // value column is rowid into fulltext table.
        assert_matches!(
            conn.fulltext_values(),
            "[[1 \"test this\"]
                          [2 \"alternate thing\"]]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[301 :test/fulltext 1 ?tx false]
                          [301 :test/fulltext 2 ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(
            conn.datoms(),
            "[[111 :db/ident :test/fulltext]
                          [111 :db/valueType :db.type/string]
                          [111 :db/cardinality :db.cardinality/one]
                          [111 :db/unique :db.unique/identity]
                          [111 :db/index true]
                          [111 :db/fulltext true]
                          [222 :db/ident :test/other]
                          [222 :db/valueType :db.type/string]
                          [222 :db/cardinality :db.cardinality/one]
                          [222 :db/index true]
                          [222 :db/fulltext true]
                          [301 :test/fulltext 2]]"
        );

        // We can upsert keyed by fulltext indexed datoms.
        assert_transact!(
            conn,
            "[[:db/add \"t\" :test/fulltext \"alternate thing\"]
                                 [:db/add \"t\" :test/other \"other\"]]"
        );
        // value column is rowid into fulltext table.
        assert_matches!(
            conn.fulltext_values(),
            "[[1 \"test this\"]
                          [2 \"alternate thing\"]
                          [3 \"other\"]]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[301 :test/other 3 ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(
            conn.datoms(),
            "[[111 :db/ident :test/fulltext]
                          [111 :db/valueType :db.type/string]
                          [111 :db/cardinality :db.cardinality/one]
                          [111 :db/unique :db.unique/identity]
                          [111 :db/index true]
                          [111 :db/fulltext true]
                          [222 :db/ident :test/other]
                          [222 :db/valueType :db.type/string]
                          [222 :db/cardinality :db.cardinality/one]
                          [222 :db/index true]
                          [222 :db/fulltext true]
                          [301 :test/fulltext 2]
                          [301 :test/other 3]]"
        );

        // We can re-use fulltext values; they won't be added to the fulltext values table twice.
        assert_transact!(conn, "[[:db/add 302 :test/other \"alternate thing\"]]");
        // value column is rowid into fulltext table.
        assert_matches!(
            conn.fulltext_values(),
            "[[1 \"test this\"]
                          [2 \"alternate thing\"]
                          [3 \"other\"]]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[302 :test/other 2 ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(
            conn.datoms(),
            "[[111 :db/ident :test/fulltext]
                          [111 :db/valueType :db.type/string]
                          [111 :db/cardinality :db.cardinality/one]
                          [111 :db/unique :db.unique/identity]
                          [111 :db/index true]
                          [111 :db/fulltext true]
                          [222 :db/ident :test/other]
                          [222 :db/valueType :db.type/string]
                          [222 :db/cardinality :db.cardinality/one]
                          [222 :db/index true]
                          [222 :db/fulltext true]
                          [301 :test/fulltext 2]
                          [301 :test/other 3]
                          [302 :test/other 2]]"
        );

        // We can retract fulltext indexed datoms.  The underlying fulltext value remains -- indeed,
        // it might still be in use.
        assert_transact!(conn, "[[:db/retract 302 :test/other \"alternate thing\"]]");
        // value column is rowid into fulltext table.
        assert_matches!(
            conn.fulltext_values(),
            "[[1 \"test this\"]
                          [2 \"alternate thing\"]
                          [3 \"other\"]]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[302 :test/other 2 ?tx false]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(
            conn.datoms(),
            "[[111 :db/ident :test/fulltext]
                          [111 :db/valueType :db.type/string]
                          [111 :db/cardinality :db.cardinality/one]
                          [111 :db/unique :db.unique/identity]
                          [111 :db/index true]
                          [111 :db/fulltext true]
                          [222 :db/ident :test/other]
                          [222 :db/valueType :db.type/string]
                          [222 :db/cardinality :db.cardinality/one]
                          [222 :db/index true]
                          [222 :db/fulltext true]
                          [301 :test/fulltext 2]
                          [301 :test/other 3]]"
        );
    }

    #[test]
    fn test_lookup_refs_entity_column() {
        let mut conn = TestConn::default();

        // Start by installing a few attributes.
        assert_transact!(
            conn,
            "[[:db/add 111 :db/ident :test/unique_value]
                                 [:db/add 111 :db/valueType :db.type/string]
                                 [:db/add 111 :db/cardinality :db.cardinality/one]
                                 [:db/add 111 :db/unique :db.unique/value]
                                 [:db/add 111 :db/index true]
                                 [:db/add 222 :db/ident :test/unique_identity]
                                 [:db/add 222 :db/valueType :db.type/long]
                                 [:db/add 222 :db/cardinality :db.cardinality/one]
                                 [:db/add 222 :db/unique :db.unique/identity]
                                 [:db/add 222 :db/index true]
                                 [:db/add 333 :db/ident :test/not_unique]
                                 [:db/add 333 :db/cardinality :db.cardinality/one]
                                 [:db/add 333 :db/valueType :db.type/keyword]
                                 [:db/add 333 :db/index true]]"
        );

        // And a few datoms to match against.
        assert_transact!(
            conn,
            "[[:db/add 501 :test/unique_value \"test this\"]
                                 [:db/add 502 :test/unique_value \"other\"]
                                 [:db/add 503 :test/unique_identity -10]
                                 [:db/add 504 :test/unique_identity -20]
                                 [:db/add 505 :test/not_unique :test/keyword]
                                 [:db/add 506 :test/not_unique :test/keyword]]"
        );

        // We can resolve lookup refs in the entity column, referring to the attribute as an entid or an ident.
        assert_transact!(conn, "[[:db/add (lookup-ref :test/unique_value \"test this\") :test/not_unique :test/keyword]
                                 [:db/add (lookup-ref 111 \"other\") :test/not_unique :test/keyword]
                                 [:db/add (lookup-ref :test/unique_identity -10) :test/not_unique :test/keyword]
                                 [:db/add (lookup-ref 222 -20) :test/not_unique :test/keyword]]");
        assert_matches!(
            conn.last_transaction(),
            "[[501 :test/not_unique :test/keyword ?tx true]
                          [502 :test/not_unique :test/keyword ?tx true]
                          [503 :test/not_unique :test/keyword ?tx true]
                          [504 :test/not_unique :test/keyword ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );

        // We cannot resolve lookup refs that aren't :db/unique.
        assert_transact!(conn,
                         "[[:db/add (lookup-ref :test/not_unique :test/keyword) :test/not_unique :test/keyword]]",
                         Err("not yet implemented: Cannot resolve (lookup-ref 333 Keyword(Keyword(NamespaceableName { namespace: Some(\"test\"), name: \"keyword\" }))) with attribute that is not :db/unique"));

        // We type check the lookup ref's value against the lookup ref's attribute.
        assert_transact!(conn,
                         "[[:db/add (lookup-ref :test/unique_value :test/not_a_string) :test/not_unique :test/keyword]]",
                         Err("value \':test/not_a_string\' is not the expected Mentat value type String"));

        // Each lookup ref in the entity column must resolve
        assert_transact!(conn,
                         "[[:db/add (lookup-ref :test/unique_value \"unmatched string value\") :test/not_unique :test/keyword]]",
                         Err("no entid found for ident: couldn\'t lookup [a v]: (111, String(\"unmatched string value\"))"));
    }

    #[test]
    fn test_lookup_refs_value_column() {
        let mut conn = TestConn::default();

        // Start by installing a few attributes.
        assert_transact!(
            conn,
            "[[:db/add 111 :db/ident :test/unique_value]
                                 [:db/add 111 :db/valueType :db.type/string]
                                 [:db/add 111 :db/cardinality :db.cardinality/one]
                                 [:db/add 111 :db/unique :db.unique/value]
                                 [:db/add 111 :db/index true]
                                 [:db/add 222 :db/ident :test/unique_identity]
                                 [:db/add 222 :db/valueType :db.type/long]
                                 [:db/add 222 :db/cardinality :db.cardinality/one]
                                 [:db/add 222 :db/unique :db.unique/identity]
                                 [:db/add 222 :db/index true]
                                 [:db/add 333 :db/ident :test/not_unique]
                                 [:db/add 333 :db/cardinality :db.cardinality/one]
                                 [:db/add 333 :db/valueType :db.type/keyword]
                                 [:db/add 333 :db/index true]
                                 [:db/add 444 :db/ident :test/ref]
                                 [:db/add 444 :db/valueType :db.type/ref]
                                 [:db/add 444 :db/cardinality :db.cardinality/one]
                                 [:db/add 444 :db/unique :db.unique/identity]
                                 [:db/add 444 :db/index true]]"
        );

        // And a few datoms to match against.
        assert_transact!(
            conn,
            "[[:db/add 501 :test/unique_value \"test this\"]
                                 [:db/add 502 :test/unique_value \"other\"]
                                 [:db/add 503 :test/unique_identity -10]
                                 [:db/add 504 :test/unique_identity -20]
                                 [:db/add 505 :test/not_unique :test/keyword]
                                 [:db/add 506 :test/not_unique :test/keyword]]"
        );

        // We can resolve lookup refs in the entity column, referring to the attribute as an entid or an ident.
        assert_transact!(
            conn,
            "[[:db/add 601 :test/ref (lookup-ref :test/unique_value \"test this\")]
                                 [:db/add 602 :test/ref (lookup-ref 111 \"other\")]
                                 [:db/add 603 :test/ref (lookup-ref :test/unique_identity -10)]
                                 [:db/add 604 :test/ref (lookup-ref 222 -20)]]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[601 :test/ref 501 ?tx true]
                          [602 :test/ref 502 ?tx true]
                          [603 :test/ref 503 ?tx true]
                          [604 :test/ref 504 ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );

        // We cannot resolve lookup refs for attributes that aren't :db/ref.
        assert_transact!(conn,
                         "[[:db/add \"t\" :test/not_unique (lookup-ref :test/unique_value \"test this\")]]",
                         Err("not yet implemented: Cannot resolve value lookup ref for attribute 333 that is not :db/valueType :db.type/ref"));

        // If a value column lookup ref resolves, we can upsert against it.  Here, the lookup ref
        // resolves to 501, which upserts "t" to 601.
        assert_transact!(
            conn,
            "[[:db/add \"t\" :test/ref (lookup-ref :test/unique_value \"test this\")]
                                 [:db/add \"t\" :test/not_unique :test/keyword]]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[601 :test/not_unique :test/keyword ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );

        // Each lookup ref in the value column must resolve
        assert_transact!(conn,
                         "[[:db/add \"t\" :test/ref (lookup-ref :test/unique_value \"unmatched string value\")]]",
                         Err("no entid found for ident: couldn\'t lookup [a v]: (111, String(\"unmatched string value\"))"));
    }

    #[test]
    fn test_explode_value_lists() {
        let mut conn = TestConn::default();

        // Start by installing a few attributes.
        assert_transact!(
            conn,
            "[[:db/add 111 :db/ident :test/many]
                                 [:db/add 111 :db/valueType :db.type/long]
                                 [:db/add 111 :db/cardinality :db.cardinality/many]
                                 [:db/add 222 :db/ident :test/one]
                                 [:db/add 222 :db/valueType :db.type/long]
                                 [:db/add 222 :db/cardinality :db.cardinality/one]]"
        );

        // Check that we can explode vectors for :db.cardinality/many attributes.
        assert_transact!(
            conn,
            "[[:db/add 501 :test/many [1]]
                                 [:db/add 502 :test/many [2 3]]
                                 [:db/add 503 :test/many [4 5 6]]]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[501 :test/many 1 ?tx true]
                          [502 :test/many 2 ?tx true]
                          [502 :test/many 3 ?tx true]
                          [503 :test/many 4 ?tx true]
                          [503 :test/many 5 ?tx true]
                          [503 :test/many 6 ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );

        // Check that we can explode nested vectors for :db.cardinality/many attributes.
        assert_transact!(conn, "[[:db/add 600 :test/many [1 [2] [[3] [4]] []]]]");
        assert_matches!(
            conn.last_transaction(),
            "[[600 :test/many 1 ?tx true]
                          [600 :test/many 2 ?tx true]
                          [600 :test/many 3 ?tx true]
                          [600 :test/many 4 ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );

        // Check that we cannot explode vectors for :db.cardinality/one attributes.
        assert_transact!(conn,
                         "[[:db/add 501 :test/one [1]]]",
                         Err("not yet implemented: Cannot explode vector value for attribute 222 that is not :db.cardinality :db.cardinality/many"));
        assert_transact!(conn,
                         "[[:db/add 501 :test/one [2 3]]]",
                         Err("not yet implemented: Cannot explode vector value for attribute 222 that is not :db.cardinality :db.cardinality/many"));
    }

    #[test]
    fn test_explode_map_notation() {
        let mut conn = TestConn::default();

        // Start by installing a few attributes.
        assert_transact!(
            conn,
            "[[:db/add 111 :db/ident :test/many]
                                 [:db/add 111 :db/valueType :db.type/long]
                                 [:db/add 111 :db/cardinality :db.cardinality/many]
                                 [:db/add 222 :db/ident :test/component]
                                 [:db/add 222 :db/isComponent true]
                                 [:db/add 222 :db/valueType :db.type/ref]
                                 [:db/add 222 :db/cardinality :db.cardinality/one]
                                 [:db/add 333 :db/ident :test/unique]
                                 [:db/add 333 :db/unique :db.unique/identity]
                                 [:db/add 333 :db/index true]
                                 [:db/add 333 :db/valueType :db.type/long]
                                 [:db/add 333 :db/cardinality :db.cardinality/one]
                                 [:db/add 444 :db/ident :test/dangling]
                                 [:db/add 444 :db/valueType :db.type/ref]
                                 [:db/add 444 :db/cardinality :db.cardinality/one]]"
        );

        // Check that we can explode map notation without :db/id.
        let report = assert_transact!(conn, "[{:test/many 1}]");
        assert_matches!(
            conn.last_transaction(),
            "[[?e :test/many 1 ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(tempids(&report), "{}");

        // Check that we can explode map notation with :db/id, as an entid, ident, and tempid.
        let report = assert_transact!(
            conn,
            "[{:db/id :db/ident :test/many 1}
                                              {:db/id 500 :test/many 2}
                                              {:db/id \"t\" :test/many 3}]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[1 :test/many 1 ?tx true]
                          [500 :test/many 2 ?tx true]
                          [?e :test/many 3 ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(tempids(&report), "{\"t\" 65537}");

        // Check that we can explode map notation with :db/id as a lookup-ref or tx-function.
        let report = assert_transact!(
            conn,
            "[{:db/id (lookup-ref :db/ident :db/ident) :test/many 4}
                                              {:db/id (transaction-tx) :test/many 5}]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[1 :test/many 4 ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]
                          [?tx :test/many 5 ?tx true]]"
        );
        assert_matches!(tempids(&report), "{}");

        // Check that we can explode map notation with nested vector values.
        let report = assert_transact!(conn, "[{:test/many [1 2]}]");
        assert_matches!(
            conn.last_transaction(),
            "[[?e :test/many 1 ?tx true]
                          [?e :test/many 2 ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(tempids(&report), "{}");

        // Check that we can explode map notation with nested maps if the attribute is
        // :db/isComponent true.
        let report = assert_transact!(conn, "[{:test/component {:test/many 1}}]");
        assert_matches!(
            conn.last_transaction(),
            "[[?e :test/component ?f ?tx true]
                          [?f :test/many 1 ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(tempids(&report), "{}");

        // Check that we can explode map notation with nested maps if the inner map contains a
        // :db/unique :db.unique/identity attribute.
        let report = assert_transact!(conn, "[{:test/dangling {:test/unique 10}}]");
        assert_matches!(
            conn.last_transaction(),
            "[[?e :test/dangling ?f ?tx true]
                          [?f :test/unique 10 ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(tempids(&report), "{}");

        // Verify that we can't explode map notation with nested maps if the inner map would be
        // dangling.
        assert_transact!(conn,
                         "[{:test/dangling {:test/many 11}}]",
                         Err("not yet implemented: Cannot explode nested map value that would lead to dangling entity for attribute 444"));

        // An empty nested map has no datoms of its own (#384).
        assert_transact!(conn, "[{:test/component {}}]", Err(":db.error/tempid-not-an-entity an entity map without :db/id asserts nothing about its own entity, which is used only as value in transaction"));

        // Verify that we can explode map notation with nested maps, even if the inner map would be
        // dangling, if we give a :db/id explicitly.
        assert_transact!(conn, "[{:test/dangling {:db/id \"t\" :test/many 12}}]");
    }

    #[test]
    fn test_explode_reversed_notation() {
        let mut conn = TestConn::default();

        // Start by installing a few attributes.
        assert_transact!(
            conn,
            "[[:db/add 111 :db/ident :test/many]
                                 [:db/add 111 :db/valueType :db.type/long]
                                 [:db/add 111 :db/cardinality :db.cardinality/many]
                                 [:db/add 222 :db/ident :test/component]
                                 [:db/add 222 :db/isComponent true]
                                 [:db/add 222 :db/valueType :db.type/ref]
                                 [:db/add 222 :db/cardinality :db.cardinality/one]
                                 [:db/add 333 :db/ident :test/unique]
                                 [:db/add 333 :db/unique :db.unique/identity]
                                 [:db/add 333 :db/index true]
                                 [:db/add 333 :db/valueType :db.type/long]
                                 [:db/add 333 :db/cardinality :db.cardinality/one]
                                 [:db/add 444 :db/ident :test/dangling]
                                 [:db/add 444 :db/valueType :db.type/ref]
                                 [:db/add 444 :db/cardinality :db.cardinality/one]]"
        );

        // Check that we can explode direct reversed notation, entids.
        let report = assert_transact!(conn, "[[:db/add 100 :test/_dangling 200]]");
        assert_matches!(
            conn.last_transaction(),
            "[[200 :test/dangling 100 ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(tempids(&report), "{}");

        // Check that we can explode direct reversed notation, idents.
        let report = assert_transact!(conn, "[[:db/add :test/many :test/_dangling :test/unique]]");
        assert_matches!(
            conn.last_transaction(),
            "[[333 :test/dangling :test/many ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(tempids(&report), "{}");

        // Check that we can explode direct reversed notation, tempids.  "s" is then only a value,
        // so it needs a datom of its own (#384).
        assert_transact!(
            conn,
            "[[:db/add \"s\" :test/_dangling \"t\"]]",
            Err(":db.error/tempid-not-an-entity tempid \"s\" used only as value in transaction")
        );
        let report = assert_transact!(
            conn,
            "[[:db/add \"s\" :test/_dangling \"t\"]
                                              [:db/add \"s\" :test/many 1]]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[65536 :test/many 1 ?tx true]
                          [65537 :test/dangling 65536 ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        // This is implementation specific, but it should be deterministic.
        assert_matches!(
            tempids(&report),
            "{\"s\" 65536
                          \"t\" 65537}"
        );

        // Check that we can explode reversed notation in map notation without :db/id.  The map's
        // entity is then only a value, so it needs a datom of its own (#384).
        assert_transact!(
            conn,
            "[{:test/_dangling 501}]",
            Err(":db.error/tempid-not-an-entity an entity map without :db/id asserts nothing about its own entity, which is used only as value in transaction")
        );
        let report = assert_transact!(
            conn,
            "[{:test/_dangling 501 :test/many 1}
                                              {:test/_dangling :test/many :test/many 2}
                                              {:test/_dangling \"t\" :test/many 3}]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[111 :test/dangling ?e2 ?tx true]
                          [501 :test/dangling ?e1 ?tx true]
                          [65538 :test/dangling ?e3 ?tx true]
                          [?e1 :test/many 1 ?tx true]
                          [?e2 :test/many 2 ?tx true]
                          [?e3 :test/many 3 ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(tempids(&report), "{\"t\" 65538}");

        // Check that we can explode reversed notation in map notation with :db/id, entid.
        let report = assert_transact!(conn, "[{:db/id 600 :test/_dangling 601}]");
        assert_matches!(
            conn.last_transaction(),
            "[[601 :test/dangling 600 ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(tempids(&report), "{}");

        // Check that we can explode reversed notation in map notation with :db/id, ident.
        let report = assert_transact!(
            conn,
            "[{:db/id :test/component :test/_dangling :test/component}]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[222 :test/dangling :test/component ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(tempids(&report), "{}");

        // Check that we can explode reversed notation in map notation with :db/id, tempid.
        let report = assert_transact!(conn, "[{:db/id \"s\" :test/_dangling \"t\" :test/many 4}]");
        assert_matches!(
            conn.last_transaction(),
            "[[65542 :test/many 4 ?tx true]
                          [65543 :test/dangling 65542 ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        // This is implementation specific, but it should be deterministic.
        assert_matches!(
            tempids(&report),
            "{\"s\" 65542
                          \"t\" 65543}"
        );

        // Check that we can use the same attribute in both forward and backward form in the same
        // transaction.
        let report = assert_transact!(
            conn,
            "[[:db/add 888 :test/dangling 889]
                                              [:db/add 888 :test/_dangling 889]]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[888 :test/dangling 889 ?tx true]
                          [889 :test/dangling 888 ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(tempids(&report), "{}");

        // Check that we can use the same attribute in both forward and backward form in the same
        // transaction in map notation.
        let report = assert_transact!(
            conn,
            "[{:db/id 998 :test/dangling 999 :test/_dangling 999}]"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[998 :test/dangling 999 ?tx true]
                          [999 :test/dangling 998 ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );
        assert_matches!(tempids(&report), "{}");
    }

    #[test]
    fn test_explode_reversed_notation_errors() {
        let mut conn = TestConn::default();

        // Start by installing a few attributes.
        assert_transact!(
            conn,
            "[[:db/add 111 :db/ident :test/many]
                                 [:db/add 111 :db/valueType :db.type/long]
                                 [:db/add 111 :db/cardinality :db.cardinality/many]
                                 [:db/add 222 :db/ident :test/component]
                                 [:db/add 222 :db/isComponent true]
                                 [:db/add 222 :db/valueType :db.type/ref]
                                 [:db/add 222 :db/cardinality :db.cardinality/one]
                                 [:db/add 333 :db/ident :test/unique]
                                 [:db/add 333 :db/unique :db.unique/identity]
                                 [:db/add 333 :db/index true]
                                 [:db/add 333 :db/valueType :db.type/long]
                                 [:db/add 333 :db/cardinality :db.cardinality/one]
                                 [:db/add 444 :db/ident :test/dangling]
                                 [:db/add 444 :db/valueType :db.type/ref]
                                 [:db/add 444 :db/cardinality :db.cardinality/one]]"
        );

        // `tx-parser` should fail to parse direct reverse notation with nested value maps and
        // nested value vectors, so we only test things that "get through" to the map notation
        // dynamic processor here.

        // Verify that we can't explode reverse notation in map notation with nested value maps.
        assert_transact!(conn,
                         "[{:test/_dangling {:test/many 14}}]",
                         Err("not yet implemented: Cannot explode map notation value in :attr/_reversed notation for attribute 444"));

        // Verify that we can't explode reverse notation in map notation with nested value vectors.
        assert_transact!(conn,
                         "[{:test/_dangling [:test/many]}]",
                         Err("not yet implemented: Cannot explode vector value in :attr/_reversed notation for attribute 444"));

        // Verify that we can't use reverse notation with non-:db.type/ref attributes.
        assert_transact!(conn,
                         "[{:test/_unique 500}]",
                         Err("not yet implemented: Cannot use :attr/_reversed notation for attribute 333 that is not :db/valueType :db.type/ref"));

        // Verify that we can't use reverse notation with unrecognized attributes.
        assert_transact!(
            conn,
            "[{:test/_unknown 500}]",
            Err("no entid found for ident: :test/unknown")
        ); // TODO: make this error reference the original :test/_unknown.

        // Verify that we can't use reverse notation with bad value types: here, an unknown keyword
        // that can't be coerced to a ref.
        assert_transact!(
            conn,
            "[{:test/_dangling :test/unknown}]",
            Err("no entid found for ident: :test/unknown")
        );
        // And here, a float.
        assert_transact!(
            conn,
            "[{:test/_dangling 1.23}]",
            Err("value \'1.23\' is not the expected Mentat value type Ref")
        );
    }

    #[test]
    fn test_cardinality_one_violation_existing_entity() {
        let mut conn = TestConn::default();

        // Start by installing a few attributes.
        assert_transact!(
            conn,
            r#"[
            [:db/add 111 :db/ident :test/one]
            [:db/add 111 :db/valueType :db.type/long]
            [:db/add 111 :db/cardinality :db.cardinality/one]
            [:db/add 112 :db/ident :test/unique]
            [:db/add 112 :db/index true]
            [:db/add 112 :db/valueType :db.type/string]
            [:db/add 112 :db/cardinality :db.cardinality/one]
            [:db/add 112 :db/unique :db.unique/identity]
        ]"#
        );

        assert_transact!(
            conn,
            r#"[
            [:db/add "foo" :test/unique "x"]
        ]"#
        );

        // You can try to assert two values for the same entity and attribute,
        // but you'll get an error.
        assert_transact!(conn, r#"[
            [:db/add "foo" :test/unique "x"]
            [:db/add "foo" :test/one 123]
            [:db/add "bar" :test/unique "x"]
            [:db/add "bar" :test/one 124]
        ]"#,
        // This is implementation specific (due to the allocated entid), but it should be deterministic.
        Err("schema constraint violation: cardinality conflicts:\n  CardinalityOneAddConflict { e: 65536, a: 111, vs: {Long(123), Long(124)} }\n"));

        // It also fails for map notation.
        assert_transact!(conn, r#"[
            {:test/unique "x", :test/one 123}
            {:test/unique "x", :test/one 124}
        ]"#,
        // This is implementation specific (due to the allocated entid), but it should be deterministic.
        Err("schema constraint violation: cardinality conflicts:\n  CardinalityOneAddConflict { e: 65536, a: 111, vs: {Long(123), Long(124)} }\n"));
    }

    #[test]
    fn test_conflicting_upserts() {
        let mut conn = TestConn::default();

        assert_transact!(
            conn,
            r#"[
            {:db/ident :page/id :db/valueType :db.type/string :db/index true :db/unique :db.unique/identity :db/cardinality :db.cardinality/one}
            {:db/ident :page/ref :db/valueType :db.type/ref :db/index true :db/unique :db.unique/identity :db/cardinality :db.cardinality/one}
            {:db/ident :page/title :db/valueType :db.type/string :db/cardinality :db.cardinality/many}
        ]"#
        );

        // Let's test some conflicting upserts.  First, valid data to work with -- note self references.
        assert_transact!(
            conn,
            r#"[
            [:db/add 111 :page/id "1"]
            [:db/add 111 :page/ref 111]
            [:db/add 222 :page/id "2"]
            [:db/add 222 :page/ref 222]
        ]"#
        );

        // Now valid upserts.  Note the references are valid.
        let report = assert_transact!(
            conn,
            r#"[
            [:db/add "a" :page/id "1"]
            [:db/add "a" :page/ref "a"]
            [:db/add "b" :page/id "2"]
            [:db/add "b" :page/ref "b"]
        ]"#
        );
        assert_matches!(
            tempids(&report),
            "{\"a\" 111
                          \"b\" 222}"
        );

        // Now conflicting upserts.  Note the references are reversed.  This example is interesting
        // because the first round `UpsertE` instances upsert, and this resolves all of the tempids
        // in the `UpsertEV` instances.  However, those `UpsertEV` instances lead to conflicting
        // upserts!  This tests that we don't resolve too far, giving a chance for those upserts to
        // fail.  This error message is crossing generations, although it's not reflected in the
        // error data structure.
        assert_transact!(conn, r#"[
            [:db/add "a" :page/id "1"]
            [:db/add "a" :page/ref "b"]
            [:db/add "b" :page/id "2"]
            [:db/add "b" :page/ref "a"]
        ]"#,
        Err("schema constraint violation: conflicting upserts:\n  tempid External(\"a\") upserts to {KnownEntid(111), KnownEntid(222)}\n  tempid External(\"b\") upserts to {KnownEntid(111), KnownEntid(222)}\n"));

        // Here's a case where the upsert is not resolved, just allocated, but leads to conflicting
        // cardinality one datoms.
        assert_transact!(conn, r#"[
            [:db/add "x" :page/ref 333]
            [:db/add "x" :page/ref 444]
        ]"#,
        Err("schema constraint violation: cardinality conflicts:\n  CardinalityOneAddConflict { e: 65539, a: 65537, vs: {Ref(333), Ref(444)} }\n"));
    }

    #[test]
    fn test_upsert_issue_532() {
        let mut conn = TestConn::default();

        assert_transact!(
            conn,
            r#"[
            {:db/ident :page/id :db/valueType :db.type/string :db/index true :db/unique :db.unique/identity :db/cardinality :db.cardinality/one}
            {:db/ident :page/ref :db/valueType :db.type/ref :db/index true :db/unique :db.unique/identity :db/cardinality :db.cardinality/one}
            {:db/ident :page/title :db/valueType :db.type/string :db/cardinality :db.cardinality/many}
        ]"#
        );

        // Observe that "foo" and "zot" upsert to the same entid, and that doesn't cause a
        // cardinality conflict, because we treat the input with set semantics and accept
        // duplicate datoms.
        let report = assert_transact!(
            conn,
            r#"[
            [:db/add "bar" :page/id "z"]
            [:db/add "foo" :page/ref "bar"]
            [:db/add "foo" :page/title "x"]
            [:db/add "zot" :page/ref "bar"]
            [:db/add "zot" :db/ident :other/ident]
        ]"#
        );
        assert_matches!(
            tempids(&report),
            "{\"bar\" ?b
                          \"foo\" ?f
                          \"zot\" ?f}"
        );
        assert_matches!(
            conn.last_transaction(),
            "[[?b :page/id \"z\" ?tx true]
                          [?f :db/ident :other/ident ?tx true]
                          [?f :page/ref ?b ?tx true]
                          [?f :page/title \"x\" ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );

        let report = assert_transact!(
            conn,
            r#"[
            [:db/add "foo" :page/id "x"]
            [:db/add "foo" :page/title "x"]
            [:db/add "bar" :page/id "x"]
            [:db/add "bar" :page/title "y"]
        ]"#
        );
        assert_matches!(
            tempids(&report),
            "{\"foo\" ?e
                          \"bar\" ?e}"
        );

        // One entity, two page titles.
        assert_matches!(
            conn.last_transaction(),
            "[[?e :page/id \"x\" ?tx true]
                          [?e :page/title \"x\" ?tx true]
                          [?e :page/title \"y\" ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );

        // Here, "foo", "bar", and "baz", all refer to the same reference, but none of them actually
        // upsert to existing entities.
        let report = assert_transact!(
            conn,
            r#"[
            [:db/add "foo" :page/id "id"]
            [:db/add "bar" :db/ident :bar/bar]
            {:db/id "baz" :page/id "id" :db/ident :bar/bar}
        ]"#
        );
        assert_matches!(
            tempids(&report),
            "{\"foo\" ?e
                          \"bar\" ?e
                          \"baz\" ?e}"
        );

        assert_matches!(
            conn.last_transaction(),
            "[[?e :db/ident :bar/bar ?tx true]
                          [?e :page/id \"id\" ?tx true]
                          [?tx :db/txInstant ?ms ?tx true]]"
        );

        // If we do it again, everything resolves to the same IDs.
        let report = assert_transact!(
            conn,
            r#"[
            [:db/add "foo" :page/id "id"]
            [:db/add "bar" :db/ident :bar/bar]
            {:db/id "baz" :page/id "id" :db/ident :bar/bar}
        ]"#
        );
        assert_matches!(
            tempids(&report),
            "{\"foo\" ?e
                          \"bar\" ?e
                          \"baz\" ?e}"
        );

        assert_matches!(
            conn.last_transaction(),
            "[[?tx :db/txInstant ?ms ?tx true]]"
        );
    }

    #[test]
    fn test_term_typechecking_issue_663() {
        // The builder interfaces provide untrusted `Term` instances to the transactor, bypassing
        // the typechecking layers invoked in the schema-aware coercion from `edn::Value` into
        // `TypedValue`.  Typechecking now happens lower in the stack (as well as higher in the
        // stack) so we shouldn't be able to insert bad data into the store.

        let mut conn = TestConn::default();

        let mut terms = vec![Term::AddOrRetract(
            OpType::Add,
            Left(KnownEntid(200)),
            entids::DB_IDENT,
            Left(TypedValue::typed_string("test")),
        )];
        terms.push(Term::AddOrRetract(
            OpType::Retract,
            Left(KnownEntid(100)),
            entids::DB_TX_INSTANT,
            Left(TypedValue::Long(-1)),
        ));

        let report = conn.transact_simple_terms(terms, InternSet::new());

        match report.err().map(|e| e.kind()) {
            Some(DbErrorKind::SchemaConstraintViolation(
                errors::SchemaConstraintViolation::TypeDisagreements {
                    ref conflicting_datoms,
                },
            )) => {
                let mut map = BTreeMap::default();
                map.insert(
                    (100, entids::DB_TX_INSTANT, TypedValue::Long(-1)),
                    ValueType::Instant,
                );
                map.insert(
                    (200, entids::DB_IDENT, TypedValue::typed_string("test")),
                    ValueType::Keyword,
                );

                assert_eq!(conflicting_datoms, &map);
            }
            x => panic!("expected schema constraint violation, got {:?}", x),
        }
    }

    #[test]
    fn test_cardinality_constraints() {
        let mut conn = TestConn::default();

        assert_transact!(
            conn,
            r#"[
            {:db/id 200 :db/ident :test/one :db/valueType :db.type/long :db/cardinality :db.cardinality/one}
            {:db/id 201 :db/ident :test/many :db/valueType :db.type/long :db/cardinality :db.cardinality/many}
        ]"#
        );

        // Can add the same datom multiple times for an attribute, regardless of cardinality.
        assert_transact!(
            conn,
            r#"[
            [:db/add 100 :test/one 1]
            [:db/add 100 :test/one 1]
            [:db/add 100 :test/many 2]
            [:db/add 100 :test/many 2]
        ]"#
        );

        // Can retract the same datom multiple times for an attribute, regardless of cardinality.
        assert_transact!(
            conn,
            r#"[
            [:db/retract 100 :test/one 1]
            [:db/retract 100 :test/one 1]
            [:db/retract 100 :test/many 2]
            [:db/retract 100 :test/many 2]
        ]"#
        );

        // Can't transact multiple datoms for a cardinality one attribute.
        assert_transact!(conn, r#"[
            [:db/add 100 :test/one 3]
            [:db/add 100 :test/one 4]
        ]"#,
        Err("schema constraint violation: cardinality conflicts:\n  CardinalityOneAddConflict { e: 100, a: 200, vs: {Long(3), Long(4)} }\n"));

        // Can transact multiple datoms for a cardinality many attribute.
        assert_transact!(
            conn,
            r#"[
            [:db/add 100 :test/many 5]
            [:db/add 100 :test/many 6]
        ]"#
        );

        // Can't add and retract the same datom for an attribute, regardless of cardinality.
        assert_transact!(conn, r#"[
            [:db/add     100 :test/one 7]
            [:db/retract 100 :test/one 7]
            [:db/add     100 :test/many 8]
            [:db/retract 100 :test/many 8]
        ]"#,
        Err("schema constraint violation: cardinality conflicts:\n  AddRetractConflict { e: 100, a: 200, vs: {Long(7)} }\n  AddRetractConflict { e: 100, a: 201, vs: {Long(8)} }\n"));
    }

    #[test]
    #[cfg(feature = "sqlcipher")]
    fn test_sqlcipher_openable() {
        let secret_key = "key";
        let sqlite = new_connection_with_key("../fixtures/v1encrypted.db", secret_key)
            .expect("Failed to find test DB");
        sqlite
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master",
                rusqlite::params![],
                |row| row.get::<_, i64>(0),
            )
            .expect("Failed to execute sql query on encrypted DB");
    }

    #[cfg(feature = "sqlcipher")]
    fn test_open_fail<F>(opener: F)
    where
        F: FnOnce() -> rusqlite::Result<rusqlite::Connection>,
    {
        let err = opener().expect_err("Should fail to open encrypted DB");
        match err {
            rusqlite::Error::SqliteFailure(err, ..) => {
                assert_eq!(
                    err.extended_code, 26,
                    "Should get error code 26 (not a database)."
                );
            }
            err => {
                panic!("Wrong error type! {}", err);
            }
        }
    }

    #[test]
    #[cfg(feature = "sqlcipher")]
    fn test_sqlcipher_requires_key() {
        // Don't use a key.
        test_open_fail(|| new_connection("../fixtures/v1encrypted.db"));
    }

    #[test]
    #[cfg(feature = "sqlcipher")]
    fn test_sqlcipher_requires_correct_key() {
        // Use a key, but the wrong one.
        test_open_fail(|| new_connection_with_key("../fixtures/v1encrypted.db", "wrong key"));
    }

    #[test]
    #[cfg(feature = "sqlcipher")]
    fn test_sqlcipher_some_transactions() {
        let sqlite =
            new_connection_with_key("", "hunter2").expect("Failed to create encrypted connection");
        // Run a basic test as a sanity check.
        run_test_add(TestConn::with_sqlite(sqlite));
    }

    /// A store with a fulltext attribute, :t/id, that is unique, and a :t/n, and these texts, which
    /// have hashes only if `hashed`.
    fn store_with_texts(texts: &[&str], hashed: bool) -> TestConn {
        let mut conn = TestConn::default();
        assert_transact!(
            conn,
            "[{:db/ident :t/id :db/valueType :db.type/string :db/cardinality :db.cardinality/one
               :db/unique :db.unique/identity :db/index true :db/fulltext true}
              {:db/ident :t/n :db/valueType :db.type/long :db/cardinality :db.cardinality/one}]"
        );
        let entities: String = texts
            .iter()
            .map(|t| format!("{{:t/id {t:?} :t/n 1}}"))
            .collect();
        conn.transact(format!("[{entities}]")).expect("texts");
        if !hashed {
            let drop = "DROP TABLE fulltext_hashes";
            conn.sqlite.execute_batch(drop).expect("a 1.22.0 store");
        }
        conn
    }

    fn one<T: rusqlite::types::FromSql>(conn: &TestConn, sql: &str) -> T {
        conn.sqlite.query_row(sql, [], |row| row.get(0)).expect(sql)
    }

    /// Stores hold hashes, so these can't change.
    #[test]
    fn text_hash_values() {
        for (text, hash) in [
            ("", -3_750_763_034_362_895_579),
            ("a", -5_808_556_873_153_909_620),
            ("foobar", -8_821_353_812_377_114_648),
            ("é", 775_207_407_765_167_617),
            ("日本語", -1_252_314_375_984_451_705),
            ("x\0y", -4_728_866_360_655_976_172),
            (&"a".repeat(1000), 4_360_425_977_657_714_541),
        ] {
            assert_eq!(text_hash(text.as_bytes()), hash, "{text:?}");
        }
    }

    /// Two texts with one hash are two values.
    #[test]
    fn texts_with_the_same_hash() {
        let (a, b) = ("2th34d5kdllrl", "ogdpsperz3uzg");
        assert_eq!(text_hash(a.as_bytes()), text_hash(b.as_bytes()));
        // There are enough texts for a look at the hashes to pay.
        let others: Vec<String> = (0..50).map(|i| format!("other {i}")).collect();
        let mut texts: Vec<&str> = others.iter().map(String::as_str).collect();
        texts.push(a);
        let mut conn = store_with_texts(&texts, true);
        for _ in 0..2 {
            conn.transact(format!("[{{:t/id {b:?} :t/n 2}}]")).unwrap();
        }
        let docids = fulltext_docids(&conn.sqlite, [a, b].into_iter()).unwrap();
        assert_eq!((docids[a], docids[b]), (51, 52));
        let entities =
            "SELECT count(DISTINCT e) FROM datoms WHERE v IN (51, 52) AND index_fulltext";
        assert_eq!(one::<i64>(&conn, entities), 2);
    }

    /// Whatever is wrong with the hashes, a text is stored once and an identity value has one
    /// entity: someone changed texts by hand, and an older version wrote the store.
    #[test]
    fn wrong_hashes_do_no_harm() {
        let texts: Vec<String> = (0..50).map(|i| format!("text {i}")).collect();
        let texts: Vec<&str> = texts.iter().map(String::as_str).chain(["-", "é"]).collect();
        let again: String = texts
            .iter()
            .chain(&["new"])
            .map(|t| format!("{{:t/id {t:?} :t/n 2}}"))
            .collect();
        let last = "(SELECT max(docid) FROM fulltext_hashes)";
        for (what, sql) in [
            ("as they are", String::new()),
            ("no table", "DROP TABLE fulltext_hashes".to_string()),
            ("no rows", "DELETE FROM fulltext_hashes".to_string()),
            (
                "only the last is right",
                format!("UPDATE fulltext_hashes SET hash = docid WHERE docid < {last}"),
            ),
            (
                "only the last is there",
                format!("DELETE FROM fulltext_hashes WHERE docid < {last}"),
            ),
            (
                "the last is wrong",
                format!("UPDATE fulltext_hashes SET hash = 1 WHERE docid = {last}"),
            ),
            (
                "of texts that are gone",
                format!(
                    "INSERT INTO fulltext_hashes VALUES (1000000, 1), ({}, 2)",
                    1_i64 << 40
                ),
            ),
            (
                "the texts of two have changed places",
                "UPDATE fulltext_values SET text = 'x' WHERE rowid = 7;
                 UPDATE fulltext_values SET text = 'text 6' WHERE rowid = 9;
                 UPDATE fulltext_values SET text = 'text 8' WHERE rowid = 7"
                    .to_string(),
            ),
        ] {
            let mut conn = store_with_texts(&texts, true);
            conn.sqlite.execute_batch(&sql).expect(what);
            // One at a time, so that reading all texts doesn't pay, and all of them in one.
            for text in &texts {
                conn.transact(format!("[{{:t/id {text:?} :t/n 3}}]"))
                    .unwrap();
            }
            conn.transact(format!("[{again}]")).expect(what);
            let stored: i64 = one(&conn, "SELECT count(*) FROM fulltext_values");
            assert_eq!(stored, texts.len() as i64 + 1, "{what}");
            let entities = "SELECT count(DISTINCT e) FROM datoms WHERE index_fulltext";
            assert_eq!(one::<i64>(&conn, entities), stored, "{what}");
        }
    }

    /// The table is made anew if its last row is wrong, as after an older version has given the
    /// docids of removed texts to others: a lookup would find none of those.  A row without a text
    /// would keep new texts from getting a hash.
    #[test]
    fn stale_hashes_are_replaced() {
        let conn = store_with_texts(&["a", "b", "c", "d", "e"], true);
        conn.sqlite
            .execute_batch(
                "DELETE FROM fulltext_values WHERE rowid > 2;
                 INSERT INTO fulltext_values (text) VALUES ('x'), ('y');",
            )
            .unwrap();
        extend_fulltext_hashes(&conn.sqlite, true).unwrap();
        let mut stmt = conn
            .sqlite
            .prepare("SELECT hash FROM fulltext_hashes ORDER BY docid")
            .unwrap();
        let hashes = stmt.query_map([], |row| row.get(0)).unwrap();
        let hashes: Vec<i64> = hashes.collect::<rusqlite::Result<_>>().unwrap();
        assert_eq!(
            hashes,
            ["a", "b", "x", "y"].map(|t| text_hash(t.as_bytes()))
        );
    }

    /// A text that is stored while others before it have no hash gets none either, or those would
    /// never get one.
    #[test]
    fn hashes_have_no_gap() {
        let mut conn = store_with_texts(&["a", "b", "c"], true);
        let hashes = "SELECT count(*) FROM fulltext_hashes";
        conn.sqlite
            .execute_batch("INSERT INTO fulltext_values (text) VALUES ('from 1.22.0')")
            .unwrap();
        assert_transact!(conn, "[{:t/id \"d\"}]");
        assert_eq!(one::<i64>(&conn, hashes), 3);
        extend_fulltext_hashes(&conn.sqlite, true).unwrap();
        assert_eq!(one::<i64>(&conn, hashes), 5);
        // Without a gap it does.
        assert_transact!(conn, "[{:t/id \"e\"}]");
        assert_eq!(one::<i64>(&conn, hashes), 6);
    }

    /// A row that isn't a text, from another program, is none of the texts that are looked for, and
    /// doesn't keep others from being stored or from getting a hash.
    #[test]
    fn rows_that_are_not_texts() {
        for row in ["NULL", "42", "x'2d'"] {
            let mut conn = store_with_texts(&["a", "b"], true);
            conn.sqlite
                .execute_batch(&format!(
                    "INSERT INTO fulltext_values (text) VALUES ({row})"
                ))
                .unwrap();
            // The first time makes a hash for it, and the second time checks that one.
            for _ in 0..2 {
                extend_fulltext_hashes(&conn.sqlite, true).expect(row);
            }
            // "-", which is the blob, has no words, so all texts are read for it.
            for text in ["42", "-", "c", "a"] {
                conn.transact(format!("[{{:t/id {text:?} :t/n 2}}]"))
                    .expect(row);
            }
            let texts = "SELECT group_concat(quote(text), ' ') FROM fulltext_values";
            let all = one::<String>(&conn, texts).to_lowercase();
            assert_eq!(all, format!("'a' 'b' {} '42' '-' 'c'", row.to_lowercase()));
            let hashes = "SELECT count(*) FROM fulltext_hashes";
            assert_eq!(one::<i64>(&conn, hashes), 6, "{row}");
            let used = "SELECT group_concat(v, ' ') FROM (SELECT DISTINCT v FROM datoms
                        WHERE index_fulltext ORDER BY v)";
            assert_eq!(one::<String>(&conn, used), "1 2 4 5 6", "{row}");
        }
    }

    /// The last 16 MiB on a disk are for the caller's data.
    #[test]
    fn hashing_needs_free_space() {
        let conn = store_with_texts(&["a", "b"], false);
        let tables = "SELECT count(*) FROM sqlite_master WHERE name = 'fulltext_hashes'";
        let e = extend_hashes(&conn.sqlite, false, |_| Some((16 << 20) - 1)).unwrap_err();
        assert_eq!(e.sqlite_error_code(), Some(rusqlite::ErrorCode::DiskFull));
        assert_eq!(one::<i64>(&conn, tables), 0);
        extend_hashes(&conn.sqlite, false, |_| Some(16 << 20)).unwrap();
        assert_eq!(one::<i64>(&conn, tables), 1);
        #[cfg(unix)]
        assert!(free_disk_space(".").is_some_and(|free| free > 0));
        assert_eq!(free_disk_space("no/such/file"), None);
    }

    /// Every text is found by its query, or has none.
    #[test]
    fn fulltext_queries_find_their_text() {
        let conn = TestConn::default();
        let texts = [
            "a",
            "A b",
            "é",
            "e\u{301}",
            "straße",
            "ΣΑΣ",
            "слово",
            "עברית",
            "عربي",
            "हिन्दी",
            "ภาษาไทย",
            "ひらがな",
            "カタカナ",
            "日本語",
            "한국어",
            "a\0b",
            "x\"y",
            "NOT",
            "a OR b",
            "near/2",
            "a*",
            "-a",
            "text:x",
            "a…b",
            "…a…",
            "ⓐ x",
            "1",
            "https://example.org/a?b=c",
            "a\u{fffe}b",
            "https://example.org/a_word_that_is_longer_than_forty_characters_is_searched_by_its_start",
            "averylongwordwithoutanyseparatorinitthatislongerthanfortycharacters1",
            "これは四十文字より長い日本語の文章で、句読点はＡＳＣＩＩではないので、一つの句として検索されます。終わり",
        ];
        let long = "word ".repeat(1000) + "end";
        let late = "…".repeat(45) + "a b";
        let store = "INSERT INTO fulltext_values (text) VALUES (?)";
        let find = "SELECT text FROM fulltext_values WHERE text MATCH ? AND text = ?";
        for text in texts.into_iter().chain([long.as_str(), late.as_str()]) {
            conn.sqlite.execute(store, [text]).unwrap();
            let query = fulltext_query(text).unwrap_or_else(|| panic!("{text:?} has words"));
            let found: String = conn
                .sqlite
                .query_row(find, [query.as_str(), text], |row| row.get(0))
                .unwrap_or_else(|e| panic!("{text:?} by {query}: {e}"));
            assert_eq!(found, text);
        }
        for text in ["", " ", "-", "…", "🎉", "\0a", "ⓐ", "١"] {
            assert_eq!(fulltext_query(text), None, "{text:?}");
        }
        // Looking for a phrase of thousands of words would take longer than reading all texts.
        let query = fulltext_query(&"字".repeat(10_000)).expect("a query");
        assert!(query.len() < 200, "{} bytes", query.len());
        // Each of these characters makes a word on its own.
        let words = "CREATE VIRTUAL TABLE temp.words USING
                     fts3tokenize('unicode61', 'remove_diacritics=0')";
        conn.sqlite.execute_batch(words).unwrap();
        let count = "SELECT count(*) FROM temp.words WHERE input = ?";
        let mut count = conn.sqlite.prepare(count).unwrap();
        for c in WORD_CHARS.into_iter().flatten().step_by(7) {
            let n: i64 = count.query_row([c.to_string()], |row| row.get(0)).unwrap();
            assert_eq!(n, 1, "{c:?}");
        }
    }
}
