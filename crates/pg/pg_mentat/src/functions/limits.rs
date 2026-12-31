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
use std::ffi::{c_int, CString};
use std::sync::atomic::{AtomicBool, Ordering};

/// Run `f`, all of a query or pull from its text to its result, within
/// mentat.query_timeout_ms and without JIT, and describe the errors of the
/// limits.
pub(crate) fn run<R>(f: impl FnOnce() -> Result<R, Error>) -> Result<R, Error> {
    let mut f = Some(f);
    // Caught errors are only described better and raised again.
    PgTryBuilder::new(std::panic::AssertUnwindSafe(|| {
        let timer = Timer::start();
        let _settings = Settings::without_jit();
        let result = (f.take().expect("runs once"))();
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
    pub(crate) tables: Vec<String>,
    /// With a limit on tx.
    pub(crate) as_of: bool,
    /// It joins patterns without a constant or given value in any of them.
    pub(crate) unanchored: bool,
}

/// Without statistics, PostgreSQL expects this share of a table's rows for a
/// condition `column = value`, and that share for one like `tx <= value`.
const EQUAL: f64 = 0.005;
const BELOW: f64 = 1.0 / 3.0;

/// Reading whole tables of up to this many rows takes tens of milliseconds.
const SMALL_TABLE: f64 = 200_000.0;

impl Reads {
    /// Whether PostgreSQL would join these tables by guesswork.
    ///
    /// Until the first ANALYZE after an import it expects one row for a whole
    /// attribute of a table that is not large. All join orders then cost the
    /// same, and nested loops over whole attributes, which take minutes, look as
    /// good as an index lookup for each row. In larger tables it finds the
    /// lookups, if there is a constant to start from.
    fn estimates_are_blind(&self) -> bool {
        let Some(sizes) = self.sizes_without_statistics() else {
            return false;
        };
        let smallest = sizes.iter().copied().fold(f64::INFINITY, f64::min);
        let largest = sizes.iter().copied().fold(0.0, f64::max);
        let share = EQUAL * EQUAL * if self.as_of { BELOW } else { 1.0 };
        let one_row = smallest * share < 1.5;
        self.unanchored || (one_row && largest < SMALL_TABLE)
    }

    /// The rows PostgreSQL expects in each table, leaving out empty ones, or
    /// None if one of them has statistics of its attributes.
    fn sizes_without_statistics(&self) -> Option<Vec<f64>> {
        let schema = CString::new(self.schema.as_str()).ok()?;
        let mut sizes = Vec::new();
        // SAFETY: C strings outlive the calls. The tables are those the query
        // is about to lock in the same mode. The syscache notices an ANALYZE by
        // itself.
        unsafe {
            let schema = pg_sys::LookupExplicitNamespace(schema.as_ptr(), true);
            for table in &self.tables {
                let name = CString::new(table.as_str()).ok()?;
                let id = pg_sys::get_relname_relid(name.as_ptr(), schema);
                if id == pg_sys::InvalidOid {
                    return None;
                }
                let attribute = pg_sys::get_attnum(id, c"a".as_ptr());
                let analyzed = pg_sys::SearchSysCacheExists(
                    pg_sys::SysCacheIdentifier::STATRELATTINH as _,
                    id.into(),
                    pg_sys::Datum::from(attribute),
                    pg_sys::Datum::from(false),
                    pg_sys::Datum::from(0),
                );
                if analyzed {
                    return None;
                }
                let table = pg_sys::table_open(id, pg_sys::AccessShareLock as _);
                let main = pg_sys::ForkNumber::MAIN_FORKNUM;
                if pg_sys::RelationGetNumberOfBlocksInFork(table, main) > 0 {
                    let (mut pages, mut rows, mut visible) = (0, 0.0, 0.0);
                    pg_sys::estimate_rel_size(
                        table,
                        std::ptr::null_mut(),
                        &mut pages,
                        &mut rows,
                        &mut visible,
                    );
                    sizes.push(rows);
                }
                pg_sys::table_close(table, pg_sys::NoLock as _);
            }
        }
        (!sizes.is_empty()).then_some(sizes)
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
