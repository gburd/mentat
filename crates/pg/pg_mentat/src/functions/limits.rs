//! The limits and planner settings a Datalog query runs under.
//!
//! None of them outlives the query, and none touches a setting of the
//! caller's: mentat.query_timeout_ms has a timer of its own, beside
//! statement_timeout.

use crate::error::MentatError;
use crate::functions::value::Error;
use pgrx::pg_sys;
use pgrx::pg_sys::panic::{CaughtError, ErrorReport};
use pgrx::prelude::*;
use pgrx::PgSqlErrorCode;
use std::collections::BTreeMap;
use std::ffi::{c_int, CStr, CString};
use std::sync::atomic::{AtomicBool, Ordering};

/// Run `f`, all of a query or pull from its text to its result, within
/// mentat.query_timeout_ms and as [`run_for_view`] does.
pub(crate) fn run<R>(f: impl FnOnce() -> Result<R, Error>) -> Result<R, Error> {
    let mut f = Some(f);
    // The caught error is only described better and raised again.
    PgTryBuilder::new(std::panic::AssertUnwindSafe(|| {
        let timer = Timer::start();
        let result = run_for_view(f.take().expect("runs once"));
        timer.stop();
        result
    }))
    .catch_when(PgSqlErrorCode::ERRCODE_QUERY_CANCELED, |e| {
        if !FIRED.load(Ordering::Relaxed) {
            e.rethrow();
        }
        let timeout_ms = crate::planner::query_timeout_ms();
        ErrorReport::new(
            PgSqlErrorCode::ERRCODE_QUERY_CANCELED,
            MentatError::QueryTimeout { timeout_ms }.to_string(),
            "mentat",
        )
        .set_hint(format!(
            "SET LOCAL mentat.query_timeout_ms = {} (0 = no limit) allows this transaction's \
             queries more time.",
            i64::from(timeout_ms) * 10
        ))
        .report(PgLogLevel::ERROR);
        unreachable!("ERROR does not return")
    })
    .execute()
}

/// Run `f`, the query of an SQL view, without JIT, and describe the error of
/// mentat.temp_file_limit.  No timeout of ours applies: a write to the store may
/// refresh the view, and so does restoring a dump.
pub(crate) fn run_for_view<R>(f: impl FnOnce() -> Result<R, Error>) -> Result<R, Error> {
    let mut f = Some(f);
    PgTryBuilder::new(std::panic::AssertUnwindSafe(|| {
        let _settings = Settings::without_jit();
        (f.take().expect("runs once"))()
    }))
    .catch_when(PgSqlErrorCode::ERRCODE_CONFIGURATION_LIMIT_EXCEEDED, |e| {
        temp_file_error(e)
    })
    .execute()
}

/// Name the mentat setting behind a temp_file_limit error, and a value to try.
fn temp_file_error(e: CaughtError) -> ! {
    let msg = match &e {
        CaughtError::PostgresError(r) | CaughtError::ErrorReport(r) => r.message().to_string(),
        CaughtError::RustPanic { ereport, .. } => ereport.message().to_string(),
    };
    if !msg.contains("temp_file_limit") {
        e.rethrow();
    }
    let current = crate::planner::temp_file_limit();
    ErrorReport::new(
        PgSqlErrorCode::ERRCODE_CONFIGURATION_LIMIT_EXCEEDED,
        format!(
            ":db.error/temp-file-limit-exceeded {msg} (edn_q applies \
             temp_file_limit from mentat.temp_file_limit = {current})"
        ),
        "mentat",
    )
    .set_hint(format!(
        "As a superuser: SET LOCAL mentat.temp_file_limit = '{}' (or '-1' for no \
         limit), or narrow the query (more specific :where clauses, :limit) so it \
         sorts/hashes less. Large results: stream them with edn_q_rows.",
        suggest_size(&current)
    ))
    .report(PgLogLevel::ERROR);
    unreachable!("ERROR does not return")
}

/// Four times a memory-size GUC value like "1GB" / "512MB" (or "4GB").
fn suggest_size(current: &str) -> String {
    let digits: String = current.chars().take_while(|c| c.is_ascii_digit()).collect();
    let unit = &current[digits.len()..];
    match digits.parse::<i64>() {
        Ok(n) if n > 0 => format!("{}{}", n * 4, unit.trim()),
        _ => "4GB".to_string(),
    }
}

// ---------------------------------------------------------------------------
// The timeout
// ---------------------------------------------------------------------------

// utils/timeout.h, which pgrx has no bindings for.  The same in PostgreSQL 13
// to 19.
extern "C-unwind" {
    fn RegisterTimeout(id: c_int, handler: extern "C-unwind" fn()) -> c_int;
    fn enable_timeout_after(id: c_int, delay_ms: c_int);
    fn disable_timeout(id: c_int, keep_indicator: bool);
}

/// The timer of the running query has gone off.
static FIRED: AtomicBool = AtomicBool::new(false);

thread_local! {
    static TIMEOUT_ID: std::cell::Cell<Option<c_int>> = const { std::cell::Cell::new(None) };
    static ARMED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs in PostgreSQL's SIGALRM handler, so it only sets flags: those that a
/// cancel request sets.  The query stops at its next interrupt check.
extern "C-unwind" fn timed_out() {
    FIRED.store(true, Ordering::Relaxed);
    // SAFETY: volatile sig_atomic_t flags that signal handlers may set.
    unsafe {
        pg_sys::QueryCancelPending = 1;
        pg_sys::InterruptPending = 1;
    }
}

/// The running query's timer: disarmed when dropped, so also when the query
/// fails.
struct Timer {
    /// False for a query inside another one, whose timer covers it.
    owner: bool,
}

impl Timer {
    fn start() -> Timer {
        if ARMED.with(std::cell::Cell::get) {
            return Timer { owner: false };
        }
        FIRED.store(false, Ordering::Relaxed);
        let timeout_ms = crate::planner::query_timeout_ms();
        if timeout_ms <= 0 {
            return Timer { owner: false };
        }
        let id = TIMEOUT_ID.with(|cell| {
            cell.get().unwrap_or_else(|| {
                // SAFETY: the handler only sets flags.  Any id from
                // USER_TIMEOUT, whose number differs between versions, asks
                // for a free one.
                let id = unsafe { RegisterTimeout(c_int::MAX, timed_out) };
                cell.set(Some(id));
                id
            })
        });
        ARMED.with(|a| a.set(true));
        let timer = Timer { owner: true };
        // SAFETY: a registered timeout.
        unsafe { enable_timeout_after(id, timeout_ms) };
        timer
    }

    /// Disarm the timer.  If it went off after the query's last interrupt
    /// check, raise the timeout here: left pending, it would cancel whatever
    /// the session does next.
    fn stop(self) {
        let owner = self.owner;
        drop(self);
        if owner && FIRED.load(Ordering::Relaxed) {
            pgrx::check_for_interrupts!();
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        if !self.owner {
            return;
        }
        if let Some(id) = TIMEOUT_ID.with(std::cell::Cell::get) {
            // SAFETY: a registered timeout.
            unsafe { disable_timeout(id, false) };
        }
        ARMED.with(|a| a.set(false));
        // The query failed for another reason just before its time was up.
        // The cancel must not hit the caller's exception handler.
        if std::thread::panicking() && FIRED.load(Ordering::Relaxed) {
            // SAFETY: a volatile sig_atomic_t flag.
            unsafe { pg_sys::QueryCancelPending = 0 };
        }
    }
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

/// The tables a query reads and what its joins can start from.
pub(crate) struct Reads {
    pub(crate) schema: String,
    /// How often it reads each.
    pub(crate) tables: BTreeMap<String, usize>,
    /// With a limit on tx.
    pub(crate) as_of: bool,
    /// It joins patterns without a constant or given value in any of them.
    pub(crate) unanchored: bool,
    /// It joins more tables than PostgreSQL tries all orders of.
    pub(crate) wide: bool,
}

/// Without statistics, PostgreSQL expects this share of a table's rows for a
/// condition `column = value`, and that share for one like `tx <= value`.
const EQUAL: f64 = 0.005;
const BELOW: f64 = 1.0 / 3.0;

/// Reading whole tables of up to this many rows takes tens of milliseconds.
const SMALL_TABLE: f64 = 200_000.0;

/// Reading a table of fewer pages again for each row beside it costs little.
/// Not rows: PostgreSQL goes on expecting none in a table that was empty at the
/// last VACUUM.
const TINY_TABLE: pg_sys::BlockNumber = 4;

impl Reads {
    /// Whether PostgreSQL would join these tables by guesswork.
    ///
    /// Until the first ANALYZE after an import it expects one row for a whole
    /// attribute of a table that is not large. All join orders then cost the
    /// same, and nested loops over whole attributes, which take minutes, look as
    /// good as an index lookup for each row. In larger tables it finds the
    /// lookups, if there is a constant to start from and it tries all orders.
    ///
    /// A table can lack statistics beside ones that have them: it has too few rows
    /// for autovacuum, or is new. PostgreSQL finds the lookups then too, unless the
    /// query joins two such tables, or one with itself.
    fn estimates_are_blind(&self) -> bool {
        let (mut smallest, mut largest) = (f64::INFINITY, 0.0f64);
        let mut some_known = false;
        let mut unknown_reads = 0;
        for (table, reads) in &self.tables {
            let Some(table) = Table::find(&self.schema, table) else {
                return false;
            };
            let Some((pages, rows)) = table.size() else {
                continue;
            };
            largest = largest.max(rows);
            if table.statistics(c"a").is_some() {
                some_known = true;
            } else if pages >= TINY_TABLE {
                unknown_reads += reads;
                smallest = smallest.min(rows);
            }
        }
        if smallest.is_infinite() || (some_known && unknown_reads < 2) {
            return false;
        }
        let share = EQUAL * EQUAL * if self.as_of { BELOW } else { 1.0 };
        let one_row = smallest * share < 1.5;
        (self.unanchored && !some_known) || (one_row && (self.wide || largest < SMALL_TABLE))
    }
}

/// A table of datoms that a query is about to lock for reading.
struct Table(pg_sys::Oid);

/// What ANALYZE found in a column of numbers.
struct Statistics {
    /// How many there are; if negative, as a share of the rows.
    distinct: f64,
    /// Those it lists, and whether these are all.
    listed: Vec<i64>,
    complete: bool,
}

impl Table {
    fn find(schema: &str, table: &str) -> Option<Table> {
        let schema = CString::new(schema).ok()?;
        let table = CString::new(table).ok()?;
        // SAFETY: C strings outlive the calls.
        let id = unsafe {
            let schema = pg_sys::LookupExplicitNamespace(schema.as_ptr(), true);
            pg_sys::get_relname_relid(table.as_ptr(), schema)
        };
        (id != pg_sys::InvalidOid).then_some(Table(id))
    }

    /// Its pages and the rows PostgreSQL expects in them, or None if it has none.
    fn size(&self) -> Option<(pg_sys::BlockNumber, f64)> {
        // SAFETY: the query locks the table in the same mode.
        unsafe {
            let table = pg_sys::table_open(self.0, pg_sys::AccessShareLock as _);
            let main = pg_sys::ForkNumber::MAIN_FORKNUM;
            // PostgreSQL plans a small new table as if it had 10 pages.
            let (mut assumed, mut rows, mut visible) = (0, 0.0, 0.0);
            let pages = pg_sys::RelationGetNumberOfBlocksInFork(table, main);
            if pages > 0 {
                pg_sys::estimate_rel_size(
                    table,
                    std::ptr::null_mut(),
                    &mut assumed,
                    &mut rows,
                    &mut visible,
                );
            }
            pg_sys::table_close(table, pg_sys::NoLock as _);
            (pages > 0).then_some((pages, rows))
        }
    }

    /// None if the table was never analyzed, or empty then.
    fn statistics(&self, column: &CStr) -> Option<Statistics> {
        // SAFETY: the tuple is released after the last use of what is in it.
        // The syscache notices an ANALYZE by itself.
        unsafe {
            let tuple = pg_sys::SearchSysCache3(
                pg_sys::SysCacheIdentifier::STATRELATTINH as _,
                self.0.into(),
                pg_sys::Datum::from(pg_sys::get_attnum(self.0, column.as_ptr())),
                pg_sys::Datum::from(false),
            );
            if tuple.is_null() {
                return None;
            }
            let row = pg_sys::GETSTRUCT(tuple).cast::<pg_sys::FormData_pg_statistic>();
            let mut found = Statistics {
                distinct: f64::from((*row).stadistinct),
                listed: Vec::new(),
                complete: false,
            };
            // A histogram has no shares, and asking for them is an error.
            let values = pg_sys::ATTSTATSSLOT_VALUES;
            for (kind, parts) in [
                (
                    pg_sys::STATISTIC_KIND_MCV,
                    values | pg_sys::ATTSTATSSLOT_NUMBERS,
                ),
                (pg_sys::STATISTIC_KIND_HISTOGRAM, values),
            ] {
                let mut slot = std::mem::zeroed::<pg_sys::AttStatsSlot>();
                if !pg_sys::get_attstatsslot(
                    &mut slot,
                    tuple,
                    kind as _,
                    pg_sys::InvalidOid,
                    parts as _,
                ) {
                    continue;
                }
                let values = std::slice::from_raw_parts(slot.values, slot.nvalues as usize);
                let values = values.iter().filter_map(|v| i64::from_datum(*v, false));
                found.listed.extend(values);
                if slot.nnumbers > 0 {
                    let shares = std::slice::from_raw_parts(slot.numbers, slot.nnumbers as usize);
                    found.complete = shares.iter().sum::<f32>() > 0.999;
                }
                pg_sys::free_attstatsslot(&mut slot);
            }
            pg_sys::ReleaseSysCache(tuple);
            Some(found)
        }
    }
}

/// The rows of a store in one of its tables of datoms.
pub(crate) struct StoreTable<'s> {
    /// The store's quoted schema and a dot.
    pub(crate) prefix: &'s str,
    pub(crate) name: &'s str,
    pub(crate) store_id: i64,
}

impl StoreTable<'_> {
    fn table(&self) -> Option<Table> {
        let schema = self.prefix.trim_end_matches('.').trim_matches('"');
        Table::find(schema, self.name)
    }

    /// Whether so many rows meet `condition` that PostgreSQL plans better if it
    /// expects `average` of them than if it expects one.
    fn has_many(&self, condition: &str, average: f64) -> bool {
        let many = (average / 100.0).max(100.0) as i64;
        let (prefix, name, sid) = (self.prefix, self.name, self.store_id);
        // The indexes of the log are on its assertions.
        let added = if name.starts_with("current_") {
            ""
        } else {
            " AND added"
        };
        let sql = format!(
            "SELECT pg_catalog.count(*) FROM (SELECT 1 FROM {prefix}{name} \
             WHERE store_id = {sid} AND {condition}{added} LIMIT {many}) AS t"
        );
        crate::functions::query::select_one_i64_ro(&sql, &[]) == Some(many)
    }

    /// Whether `attr` has many rows that the statistics know nothing of, because
    /// the attribute is newer.  PostgreSQL then expects one row.
    ///
    /// ANALYZE reads a sample, so in a large table it also misses attributes that
    /// have few rows.  For those, one row is a good guess.
    pub(crate) fn attribute_is_unknown(&self, attr: i64) -> bool {
        let average = || {
            let table = self.table()?;
            let known = table.statistics(c"a")?;
            if !known.complete || known.listed.contains(&attr) {
                return None;
            }
            let (_, rows) = table.size()?;
            let distinct = match known.distinct {
                share if share < 0.0 => -share * rows,
                n => n,
            };
            Some(rows / distinct.max(1.0))
        };
        average().is_some_and(|average| self.has_many(&format!("a = {attr}"), average))
    }

    /// Whether there are many rows of later transactions than `tx`, but the
    /// statistics know of none.  PostgreSQL then expects one.
    pub(crate) fn later_is_unknown(&self, tx: i64) -> bool {
        let average = || {
            let table = self.table()?;
            let known = table.statistics(c"tx")?;
            let later = known.listed.iter().any(|known| *known > tx);
            (!later)
                .then(|| table.size())
                .flatten()
                .map(|(_, n)| n * BELOW)
        };
        average().is_some_and(|average| self.has_many(&format!("tx > {tx}"), average))
    }
}

/// PostgreSQL settings for planning and running a query's SQL, as a function's
/// SET clause makes them: until this is dropped.
pub(crate) struct Settings {
    nest_level: c_int,
}

impl Settings {
    /// Turn JIT off.  Compiling a large statement can take minutes, in which
    /// PostgreSQL checks for no cancel or timeout, and it saves next to nothing
    /// on the index scans and joins that queries consist of.
    fn without_jit() -> Settings {
        // SAFETY: opens a level that drop() or the transaction's abort closes.
        let nest_level = unsafe { pg_sys::NewGUCNestLevel() };
        let settings = Settings { nest_level };
        set("jit", "off");
        settings
    }

    /// `complex`: the query has joins, aggregates or rules that a larger
    /// work_mem helps.  `geqo_threshold`: see [`Joins::threshold`].
    ///
    /// [`Joins::threshold`]: crate::functions::scope::Joins::threshold
    pub(crate) fn apply(complex: bool, geqo_threshold: Option<usize>, reads: &Reads) -> Settings {
        // SAFETY: opens a level that drop() or the transaction's abort closes.
        let nest_level = unsafe { pg_sys::NewGUCNestLevel() };
        let settings = Settings { nest_level };
        // Against disk exhaustion from large sorts and hash joins.
        set("temp_file_limit", &crate::planner::temp_file_limit());
        // SAFETY: the server's setting, an int that only this backend changes.
        let own = unsafe { pg_sys::geqo_threshold };
        if let Some(threshold) = geqo_threshold {
            let threshold = threshold.min(usize::try_from(own).unwrap_or(threshold));
            set("geqo_threshold", &threshold.to_string());
            set("geqo_effort", "1");
        }
        if reads.estimates_are_blind() {
            set("enable_nestloop", "off");
        }
        if crate::planner::optimizer_hints_enabled() {
            // Prefer the covering indexes (EAVT, AEVT, AVET, VAET).
            set("enable_seqscan", "off");
            if complex {
                set("work_mem", &crate::planner::default_work_mem());
            }
        }
        settings
    }
}

impl Drop for Settings {
    fn drop(&mut self) {
        // After an error the abort restores the settings.
        if !std::thread::panicking() {
            // SAFETY: closes the level that apply() opened.
            unsafe { pg_sys::AtEOXact_GUC(true, self.nest_level) };
        }
    }
}

/// Set a parameter until the current nest level ends.
///
/// In C, not with an SQL SET: that is refused in read-only SPI, which queries
/// use so that they run on a hot standby.  With the caller's own rights: one
/// that they may not set (temp_file_limit takes a superuser) keeps its value,
/// as does one given a value that isn't valid.
fn set(name: &str, value: &str) {
    let (Ok(name), Ok(value)) = (CString::new(name), CString::new(value)) else {
        return;
    };
    // SAFETY: both strings outlive the call.  An elevel below ERROR makes a
    // refusal return instead of raise.
    unsafe {
        let context = if pg_sys::superuser() {
            pg_sys::GucContext::PGC_SUSET
        } else {
            pg_sys::GucContext::PGC_USERSET
        };
        pg_sys::set_config_option(
            name.as_ptr(),
            value.as_ptr(),
            context,
            pg_sys::GucSource::PGC_S_SESSION,
            pg_sys::GucAction::GUC_ACTION_SAVE,
            true,
            pg_sys::DEBUG1 as c_int,
            false,
        );
    }
}
