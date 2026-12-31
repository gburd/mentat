//! Repair of history whose transaction ids are out of order (#412): before
//! 1.23.0, two sessions that took turns changing one datom could give the later
//! change the smaller id.
//!
//! Every logged change flips its datom, so the rows of a datom in tx order are
//! an assertion, a retraction, an assertion, and so on, and a cardinality-one
//! (e, a) goes from value to value. Where they don't, the ids are out of order,
//! or rows are missing or doubled. The repair looks for an order in which every
//! change starts from the state the one before it left, and which ends at the
//! current value, and hands the changes the same ids in that order.
//!
//! If the log makes sense as it is but ends at another state than the current one,
//! that proves nothing: either an id is out of order and a change was logged twice,
//! or the current state lost a row. Both look the same, so such a fact is only
//! listed, unless the caller says which of the two to trust.

use super::bootstrap_entids::{DB_CARDINALITY, DB_CARDINALITY_MANY as MANY};
use super::rows::{by_index, read_value, run, Datom, Pair, Rows, TYPES};
use super::{format_typed_value, BoxErr, TypedValue};
use crate::error::MentatError;
use crate::functions::excision::finish_excisions;
use crate::functions::store_management::{get_schema_for_store, quote_ident};
use crate::functions::subscriptions::fire_datoms_triggers;
use crate::functions::write_locks::{lock_store, StoreUse};
use pgrx::prelude::*;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

/// A state: the value that was live, or none.
type State = Option<TypedValue>;

/// What one transaction did to a cardinality-one (e, a), or to one value of a
/// cardinality-many attribute.
#[derive(Clone, Debug, PartialEq)]
struct Step {
    tx: i64,
    from: State,
    to: State,
}

/// The changes of one (e, a), or of one datom for a cardinality-many attribute.
struct History {
    pair: Pair,
    /// The value, for a cardinality-many attribute.
    value: State,
    /// (tx, value, added), in tx order.
    rows: Vec<(i64, TypedValue, bool)>,
}

/// Which side is right about a fact that the log and the current state contradict
/// each other on.
#[derive(Clone, Copy, PartialEq)]
enum Trust {
    None,
    Current,
    Log,
}

const REPAIRED: &str = "repaired";

/// Repair history whose transaction ids are out of order, by moving changes
/// between the transactions that changed the same fact. A dry run (the default)
/// changes nothing and lists what it would do. A real run holds off every write
/// to the store until its transaction ends.
///
/// A fact whose log and current state contradict each other with no sign of an id
/// out of order is listed as `ambiguous`, and stays as it is. `trust` settles those:
/// 'current' deletes the log rows that contradict the current state, 'log' sets the
/// current state to what the log says.
///
/// What an earlier `mentat_excise` left of an entity goes first, or stays out of the
/// current state (see `finish_excisions`).
///
/// Returns one row per (entity, attribute), or per value of a cardinality-many
/// attribute. See "Transaction ids out of order" in docs/src/operations.md.
///
/// # Example
/// ```sql
/// SELECT * FROM mentat.repair_tx_order('default');         -- dry run
/// SELECT * FROM mentat.repair_tx_order('default', false);
/// SELECT * FROM mentat.repair_tx_order('default', false, trust => 'log');
/// ```
#[pg_extern(schema = "mentat")]
#[allow(clippy::type_complexity)] // pgrx reads the columns off the type
fn repair_tx_order(
    store: default!(&str, "'default'"),
    dry_run: default!(bool, true),
    trust: default!(&str, "'none'"),
) -> Result<
    TableIterator<
        'static,
        (
            name!(entity, i64),
            name!(attribute, String),
            name!(value, Option<String>),
            name!(action, String),
        ),
    >,
    BoxErr,
> {
    let trust = match trust {
        "none" => Trust::None,
        "current" => Trust::Current,
        "log" => Trust::Log,
        other => {
            return Err(MentatError::InvalidTransaction {
                message: format!("trust must be 'none', 'current', or 'log', not '{other}'"),
            }
            .into())
        }
    };
    let qs = quote_ident(&get_schema_for_store(store));
    let store_id = super::get_store_id_from_schema(&qs)?;
    if !dry_run {
        // An older snapshot would miss what the writers it waits for wrote.
        let isolation =
            Spi::get_one::<String>("SELECT pg_catalog.current_setting('transaction_isolation')")?;
        if isolation.as_deref() != Some("read committed") {
            return Err(MentatError::InvalidTransaction {
                message: "a real run of repair_tx_order must run under READ COMMITTED".to_string(),
            }
            .into());
        }
        lock_store(store_id, StoreUse::Whole);
    }
    let excised = finish_excisions(store, store_id, &qs, dry_run)?;
    let rows = Rows { qs: &qs, store_id };
    let cache = crate::cache::get_cache_for_store(store);
    let mut out = Vec::new();
    for ty in TYPES {
        for h in out_of_order(ty, &rows)? {
            // Only in a dry run: a real one has deleted its rows.
            if excised.old.contains(&h.pair.0) {
                continue;
            }
            let current = current_state(&h, ty, &rows)?;
            let steps = match fit(&h, &current) {
                Some(f) if !f.guess || trust == Trust::Current => Ok(f.steps),
                // Rows are missing (a log written before 1.5.0 flipped rows instead
                // of adding them), which is harmless while the ids give the current
                // state.
                _ if current != Current::Several && current == latest(&h) => continue,
                _ if excised.unclear.contains(&h.pair.0) => {
                    Err("excised: the WARNING says what to do".to_string())
                }
                _ => match (fit(&h, &log_end(&h)), trust) {
                    (Some(f), Trust::Log) => Ok(f.steps),
                    (Some(f), Trust::None) => Err(contradiction(&h, &f.steps, &current)),
                    _ => Err(
                        "skipped: the log has no history that ends at the current value"
                            .to_string(),
                    ),
                },
            };
            let action = match steps {
                Ok(_) if dry_run => "would repair".to_string(),
                Ok(steps) => {
                    by_index(|| rewrite(&h, &steps, &rows))?;
                    REPAIRED.to_string()
                }
                Err(why) => why,
            };
            let (e, a) = h.pair;
            out.push((
                e,
                cache.get_ident(a).unwrap_or_else(|| a.to_string()),
                h.value.as_ref().map(format_typed_value),
                action,
            ));
        }
    }
    if !dry_run && (!excised.old.is_empty() || out.iter().any(|row| row.3 == REPAIRED)) {
        fire_datoms_triggers(&qs)?;
    }
    Ok(TableIterator::new(out))
}

/// The histories of one value type that can't have happened in tx order: a
/// datom asserted while live or retracted while not, a cardinality-one (e, a)
/// with two values, or a last row that disagrees with the current state.
///
/// An attribute that was ever cardinality-many could have several values then, and
/// the ids don't say reliably when it was altered: its values are looked at one by
/// one, like those of an attribute that is cardinality-many now.
fn out_of_order(ty: &str, rows: &Rows<'_>) -> Result<Vec<History>, BoxErr> {
    let v = match ty {
        "instant" => crate::types::instant::sql_micros_from_instant("v"),
        _ => "v".to_string(),
    };
    let sql = format!(
        "SELECT e, a, many, tx, added, {v} FROM ( \
           SELECT l.*, pg_catalog.bool_or(bad) OVER (PARTITION BY e, a, CASE WHEN many THEN v END) AS any_bad \
             FROM (SELECT d.*, s.many, \
                          d.added = coalesce(pg_catalog.lag(d.added) OVER (PARTITION BY d.e, d.a, d.v \
                                                                ORDER BY d.tx), false) \
                       OR (pg_catalog.lead(d.added) OVER (PARTITION BY d.e, d.a, d.v ORDER BY d.tx) IS NULL \
                           AND d.added <> (c.e IS NOT NULL)) \
                       OR (NOT s.many \
                           AND pg_catalog.sum(CASE WHEN d.added THEN 1 ELSE -1 END) \
                                 OVER (PARTITION BY d.e, d.a ORDER BY d.tx) > 1) AS bad \
                     FROM {qs}.datoms_{ty}_new d \
                     JOIN (SELECT entid, cardinality::text = 'many' OR EXISTS ( \
                                    SELECT 1 FROM {qs}.datoms_ref_new c \
                                     WHERE c.store_id = $1 AND c.e = entid \
                                       AND c.a = {DB_CARDINALITY} AND c.v = {MANY}) AS many \
                             FROM {qs}.schema) s ON s.entid = d.a \
                     LEFT JOIN {qs}.current_{ty} c \
                       ON (c.store_id, c.e, c.a, c.v) = (d.store_id, d.e, d.a, d.v) \
                    WHERE d.store_id = $1) l) x \
          WHERE any_bad ORDER BY e, a, tx",
        qs = rows.qs
    );
    let mut index: HashMap<(Pair, State), usize> = HashMap::new();
    let mut out: Vec<History> = Vec::new();
    run(sql, &[rows.store_id.into()], |row| {
        let (Some(e), Some(a), Some(many), Some(tx), Some(added)) = (
            row.get::<i64>(1)?,
            row.get::<i64>(2)?,
            row.get::<bool>(3)?,
            row.get::<i64>(4)?,
            row.get::<bool>(5)?,
        ) else {
            return Ok(());
        };
        let v = read_value(row, 6, ty)?;
        let value = many.then(|| v.clone());
        let i = *index
            .entry(((e, a), value.clone()))
            .or_insert_with(|| out.len());
        if i == out.len() {
            out.push(History {
                pair: (e, a),
                value,
                rows: Vec::new(),
            });
        }
        out[i].rows.push((tx, v, added));
        Ok(())
    })?;
    Ok(out)
}

/// What is live now.
#[derive(PartialEq)]
enum Current {
    State(State),
    /// Several values of a cardinality-one attribute. No history ends there: an
    /// out-of-order log does, and up to 1.22.0 rebuild_current_projection made such a
    /// state of it.
    Several,
}

fn current_state(h: &History, ty: &str, rows: &Rows<'_>) -> Result<Current, BoxErr> {
    if let Some(v) = &h.value {
        let live = by_index(|| rows.live(&[(h.pair.0, h.pair.1, v)]))?[0];
        return Ok(Current::State(live.then(|| v.clone())));
    }
    let values = by_index(|| rows.values(&BTreeMap::from([(h.pair, ty.to_string())])))?;
    let mut values = values.into_values().flatten();
    let first = values.next();
    Ok(match values.next() {
        None => Current::State(first),
        Some(_) => Current::Several,
    })
}

/// What the ids say is live: the state the last transaction left.
fn latest(h: &History) -> Current {
    let mut last: HashMap<&TypedValue, bool> = HashMap::new();
    for (_, v, added) in &h.rows {
        last.insert(v, *added);
    }
    let mut live = last.into_iter().filter(|(_, added)| *added);
    match (live.next(), live.next()) {
        (Some(_), Some(_)) => Current::Several,
        (live, _) => Current::State(live.map(|(v, _)| v.clone())),
    }
}

/// One step per transaction, or None if one changed more than a step can.
fn steps(h: &History) -> Option<Vec<Step>> {
    let mut out: Vec<Step> = Vec::new();
    for (tx, v, added) in &h.rows {
        if out.last().is_none_or(|s| s.tx != *tx) {
            out.push(Step {
                tx: *tx,
                from: None,
                to: None,
            });
        }
        let step = out.last_mut()?;
        let side = if *added { &mut step.to } else { &mut step.from };
        if side.replace(v.clone()).is_some() {
            return None;
        }
    }
    Some(out)
}

/// A history that can have happened.
struct Fit {
    steps: Vec<Step>,
    /// It leaves out a row that did change something, by the ids.
    guess: bool,
}

/// What the log says is live, whatever the current state.
fn log_end(h: &History) -> Current {
    match h.value {
        Some(_) => latest(h),
        // The changes of a cardinality-one attribute have only one possible end.
        None => Current::Several,
    }
}

/// The history that ends at `end`, if the log's rows allow one.
fn fit(h: &History, end: &Current) -> Option<Fit> {
    match &h.value {
        Some(v) => alternate(h, v, end),
        None => Some(Fit {
            steps: in_order(steps(h)?, end)?,
            guess: false,
        }),
    }
}

/// The two readings of a fact, for the caller to choose one.
fn contradiction(h: &History, by_log: &[Step], current: &Current) -> String {
    let log = by_log.last().and_then(|s| s.to.as_ref());
    let now = match current {
        Current::State(now) => now.as_ref(),
        Current::Several => None,
    };
    let text = |state: Option<&TypedValue>| match (state, &h.value) {
        (Some(_), Some(_)) => "it is live".to_string(),
        (None, Some(_)) => "it is not live".to_string(),
        (Some(v), None) => format!("the value is {}", format_typed_value(v)),
        (None, None) => "there is no value".to_string(),
    };
    format!(
        "ambiguous: by the log {}, by the current state {}",
        text(log),
        text(now)
    )
}

/// The history of one value `v` of a cardinality-many attribute, whose changes
/// can only alternate. Before 1.23.0, two sessions could log one change twice
/// (both saw the value live, and both retracted it): the spare rows go. First those
/// that change nothing when the rows are read in tx order (an assertion of a live
/// value, a retraction of one that isn't), and the last of those before others.
fn alternate(h: &History, v: &TypedValue, current: &Current) -> Option<Fit> {
    let live = *current != Current::State(None);
    let count = |added: bool| h.rows.iter().filter(|r| r.2 == added).count();
    let (asserted, retracted) = (count(true), count(false));
    if asserted == 0 || (!live && retracted == 0) {
        return None;
    }
    let pairs = retracted.min(asserted - usize::from(live));
    let mut spare = [retracted - pairs, asserted - pairs - usize::from(live)];
    let mut dropped = vec![false; h.rows.len()];
    let mut guess = false;
    for no_change_only in [true, false] {
        for i in (0..h.rows.len()).rev() {
            let added = h.rows[i].2;
            let before = i > 0 && h.rows[i - 1].2;
            if !dropped[i] && spare[usize::from(added)] > 0 && (added == before || !no_change_only)
            {
                spare[usize::from(added)] -= 1;
                dropped[i] = true;
                guess |= added != before;
            }
        }
    }
    let kept = h.rows.iter().zip(&dropped).filter(|(_, &d)| !d);
    let steps = kept.enumerate().map(|(i, ((tx, _, _), _))| {
        let (from, to) = if i % 2 == 0 {
            (None, Some(v.clone()))
        } else {
            (Some(v.clone()), None)
        };
        Step { tx: *tx, from, to }
    });
    Some(Fit {
        steps: steps.collect(),
        guess,
    })
}

/// The steps in an order that starts at no value, starts each step where the
/// one before it ended, and ends at `end`, with their ids in ascending order.
/// None if there is no such order. (An Eulerian path over the values: each step
/// is an edge. Hierholzer's algorithm, taking the smallest id first.)
fn in_order(steps: Vec<Step>, end: &Current) -> Option<Vec<Step>> {
    let mut from: HashMap<State, VecDeque<usize>> = HashMap::new();
    for (i, s) in steps.iter().enumerate() {
        from.entry(s.from.clone()).or_default().push_back(i);
    }
    let mut path = Vec::with_capacity(steps.len());
    let mut stack: Vec<Option<usize>> = vec![None];
    while let Some(&top) = stack.last() {
        let state = top.map_or(&None, |i| &steps[i].to);
        match from.get_mut(state).and_then(VecDeque::pop_front) {
            Some(next) => stack.push(Some(next)),
            None => {
                path.extend(top);
                stack.pop();
            }
        }
    }
    path.reverse();
    let mut state: &State = &None;
    for &i in &path {
        if steps[i].from != *state {
            return None;
        }
        state = &steps[i].to;
    }
    let ends = match end {
        Current::State(end) => state == end,
        Current::Several => true,
    };
    if path.len() != steps.len() || !ends {
        return None;
    }
    // `steps` is in tx order.
    let ids = steps.iter().map(|s| s.tx);
    Some(
        ids.zip(&path)
            .map(|(tx, &i)| Step {
                tx,
                ..steps[i].clone()
            })
            .collect(),
    )
}

/// Replace the history's log rows with `steps`, and its current rows with the
/// state they end at.
fn rewrite(h: &History, steps: &[Step], rows: &Rows<'_>) -> Result<(), BoxErr> {
    let (e, a) = h.pair;
    let values: HashSet<&TypedValue> = h.rows.iter().map(|(_, v, _)| v).collect();
    let datoms: Vec<Datom<'_>> = values.into_iter().map(|v| (e, a, v)).collect();
    rows.delete_log(&datoms)?;
    rows.delete_current(&datoms)?;
    for s in steps {
        let retracted = s.from.iter().map(|v| ((e, a, v), false));
        let asserted = s.to.iter().map(|v| ((e, a, v), true));
        let changes: Vec<(Datom<'_>, bool)> = retracted.chain(asserted).collect();
        rows.append(&changes, s.tx)?;
    }
    match steps.last() {
        Some(Step {
            tx, to: Some(v), ..
        }) => rows.add_current(&[(e, a, v)], *tx),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod unit_tests {
    use super::*;

    fn state(v: i64) -> State {
        (v != 0).then_some(TypedValue::Long(v))
    }

    fn step((tx, from, to): (i64, i64, i64)) -> Step {
        Step {
            tx,
            from: state(from),
            to: state(to),
        }
    }

    fn order(steps: &[(i64, i64, i64)], end: Current) -> Option<Vec<Step>> {
        in_order(steps.iter().copied().map(step).collect(), &end)
    }

    #[test]
    fn puts_steps_in_an_order_that_could_have_happened() {
        let five = || Current::State(state(5));
        // 1, 2, 3, 4, 5 by two sessions, which got 902, 1001, 903, 1002, 904.
        let logged = [
            (902, 0, 1),
            (903, 2, 3),
            (904, 4, 5),
            (1001, 1, 2),
            (1002, 3, 4),
        ];
        let want = [
            (902, 0, 1),
            (903, 1, 2),
            (904, 2, 3),
            (1001, 3, 4),
            (1002, 4, 5),
        ];
        let want: Vec<Step> = want.into_iter().map(step).collect();
        assert_eq!(order(&logged, five()).as_ref(), Some(&want));
        // The end follows from the steps when several values are current.
        assert_eq!(order(&logged, Current::Several), Some(want));
        // A value that comes back, and a gap with no value.
        let logged = [(1, 2, 0), (2, 1, 2), (3, 0, 1), (4, 0, 1), (5, 1, 5)];
        let fixed = order(&logged, five()).expect("an order");
        assert!(fixed.windows(2).all(|w| w[0].to == w[1].from));
        assert_eq!(
            (fixed[0].from.clone(), fixed[4].to.clone()),
            (None, state(5))
        );
        // A missing row, and a current value the log doesn't explain.
        assert_eq!(order(&[(1, 0, 1), (2, 3, 5)], five()), None);
        assert_eq!(order(&[(1, 0, 1)], five()), None);
    }

    #[test]
    fn alternates_the_changes_of_one_value() {
        let v = TypedValue::Long(7);
        // The rows that stay, and whether that is a guess.
        let repair = |log: &str, live: bool| -> Option<(String, bool)> {
            let rows = log
                .bytes()
                .zip(1..)
                .map(|(c, tx)| (tx, v.clone(), c == b'+'));
            let h = History {
                pair: (1, 2),
                value: Some(v.clone()),
                rows: rows.collect(),
            };
            let fit = fit(&h, &Current::State(live.then(|| v.clone())))?;
            let row = |s: &Step| format!("{}{}", if s.to.is_some() { '+' } else { '-' }, s.tx);
            let rows: Vec<String> = fit.steps.iter().map(row).collect();
            Some((rows.join(" "), fit.guess))
        };
        let sure = |rows: &str| Some((rows.to_string(), false));
        let guess = |rows: &str| Some((rows.to_string(), true));
        // Only out of order.
        assert_eq!(repair("++-", true), sure("+1 -2 +3"));
        assert_eq!(repair("-+", false), sure("+1 -2"));
        assert_eq!(repair("+--+", false), sure("+1 -2 +3 -4"));
        // Changes logged twice: the rows that changed nothing go.
        assert_eq!(repair("++-", false), sure("+1 -3"));
        assert_eq!(repair("-+-", false), sure("+2 -3"));
        assert_eq!(repair("-++", false), sure("+1 -2"));
        assert_eq!(repair("+--+", true), sure("+1 -2 +4"));
        // In order by the ids, but not what is live: that takes a change away.
        assert_eq!(repair("+-+", false), guess("+1 -2"));
        assert_eq!(repair("+-", true), guess("+1"));
        assert_eq!(repair("+--+-", true), guess("+1 -2 +4"));
        // A row is missing.
        assert_eq!(repair("--", true), None);
        assert_eq!(repair("+", false), None);
    }
}
