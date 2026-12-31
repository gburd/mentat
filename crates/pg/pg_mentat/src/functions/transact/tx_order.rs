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

use super::bootstrap_entids::{DB_CARDINALITY, DB_CARDINALITY_MANY as MANY};
use super::rows::{by_index, read_value, run, Datom, Pair, Rows, TYPES};
use super::{format_typed_value, BoxErr, TypedValue};
use crate::error::MentatError;
use crate::functions::store_management::{get_schema_for_store, quote_ident};
use crate::functions::write_locks::{lock_store, StoreUse};
use pgrx::prelude::*;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

/// Hold off every write to the store until the transaction ends, once the open
/// ones have ended. For `mentat.rebuild_current_projection`.
#[pg_extern(schema = "mentat", name = "_lock_store")]
fn lock_whole_store(store_id: i64) {
    lock_store(store_id, StoreUse::Whole);
}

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
    /// The attribute is :db/noHistory: the log keeps only what is live.
    no_history: bool,
    /// (tx, value, added), in tx order.
    rows: Vec<(i64, TypedValue, bool)>,
}

/// Repair history whose transaction ids are out of order, by moving changes
/// between the transactions that changed the same fact. A dry run (the default)
/// changes nothing and lists what it would do. A real run holds off every write
/// to the store until its transaction ends.
///
/// Returns one row per (entity, attribute), or per value of a cardinality-many
/// attribute. See "Transaction ids out of order" in docs/src/operations.md.
///
/// # Example
/// ```sql
/// SELECT * FROM mentat.repair_tx_order('default');         -- dry run
/// SELECT * FROM mentat.repair_tx_order('default', false);
/// ```
#[pg_extern(schema = "mentat")]
#[allow(clippy::type_complexity)] // pgrx reads the columns off the type
fn repair_tx_order(
    store: default!(&str, "'default'"),
    dry_run: default!(bool, true),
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
    let rows = Rows { qs: &qs, store_id };
    let cache = crate::cache::get_cache_for_store(store);
    let mut out = Vec::new();
    for ty in TYPES {
        for h in out_of_order(ty, &rows)? {
            let current = current_state(&h, ty, &rows)?;
            let steps = match &h.value {
                Some(v) => alternate(&h, v, &current),
                None => steps(&h).and_then(|s| in_order(s, &current)),
            };
            let action = match &steps {
                Some(_) if dry_run => "would repair",
                Some(steps) => {
                    by_index(|| rewrite(&h, steps, &rows))?;
                    "repaired"
                }
                // No order explains the current value, so rows are missing (a
                // log written before 1.5.0 flipped rows instead of adding
                // them). That is harmless while the ids give the current value.
                None if current == Current::State(latest(&h)) => continue,
                None => "skipped: the log has no history that ends at the current value",
            };
            let (e, a) = h.pair;
            out.push((
                e,
                cache.get_ident(a).unwrap_or_else(|| a.to_string()),
                h.value.as_ref().map(format_typed_value),
                action.to_string(),
            ));
        }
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
        "SELECT e, a, many, tx, added, {v}, no_history FROM ( \
           SELECT l.*, pg_catalog.bool_or(bad) OVER (PARTITION BY e, a, CASE WHEN many THEN v END) AS any_bad \
             FROM (SELECT d.*, s.many, s.no_history, \
                          d.added = coalesce(pg_catalog.lag(d.added) OVER (PARTITION BY d.e, d.a, d.v \
                                                                ORDER BY d.tx), false) \
                       OR (pg_catalog.lead(d.added) OVER (PARTITION BY d.e, d.a, d.v ORDER BY d.tx) IS NULL \
                           AND d.added <> (c.e IS NOT NULL)) \
                       OR (NOT s.many \
                           AND pg_catalog.sum(CASE WHEN d.added THEN 1 ELSE -1 END) \
                                 OVER (PARTITION BY d.e, d.a ORDER BY d.tx) > 1) AS bad \
                     FROM {qs}.datoms_{ty}_new d \
                     JOIN (SELECT entid, no_history, cardinality::text = 'many' OR EXISTS ( \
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
                no_history: row.get::<bool>(7)? == Some(true),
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
    /// Several values of a cardinality-one attribute. No history ends there: up
    /// to 1.22.0, rebuild_current_projection made such a state of an
    /// out-of-order log.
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
fn latest(h: &History) -> State {
    let mut last: HashMap<&TypedValue, bool> = HashMap::new();
    for (_, v, added) in &h.rows {
        last.insert(v, *added);
    }
    let mut live = last.into_iter().filter(|(_, added)| *added);
    match (live.next(), live.next()) {
        (Some((v, _)), None) => Some(v.clone()),
        _ => None,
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

/// The history of one value `v` of a cardinality-many attribute, whose changes
/// can only alternate. Before 1.23.0, two sessions could log one change twice
/// (both saw the value live, and both retracted it): the spare rows go, those
/// that follow a row like themselves first, and the last of those before others.
fn alternate(h: &History, v: &TypedValue, current: &Current) -> Option<Vec<Step>> {
    let live = *current != Current::State(None);
    let count = |added: bool| h.rows.iter().filter(|r| r.2 == added).count();
    let (asserted, retracted) = (count(true), count(false));
    // Asserted before its only retraction, and yet live: more likely the current
    // state is wrong than the log. Changing the log would lose what happened.
    let last = h.rows.last().is_some_and(|r| r.2);
    let doubtful = live && asserted == 1 && !last && !h.no_history;
    if asserted == 0 || (!live && retracted == 0) || doubtful {
        return None;
    }
    let pairs = if live && h.no_history {
        0
    } else {
        retracted.min(asserted - usize::from(live))
    };
    let mut spare = [retracted - pairs, asserted - pairs - usize::from(live)];
    let mut dropped = vec![false; h.rows.len()];
    for repeats_only in [true, false] {
        for i in (0..h.rows.len()).rev() {
            let added = h.rows[i].2;
            let repeats = i > 0 && h.rows[i - 1].2 == added;
            if !dropped[i] && spare[usize::from(added)] > 0 && (repeats || !repeats_only) {
                spare[usize::from(added)] -= 1;
                dropped[i] = true;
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
    Some(steps.collect())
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
        let repair = |log: &str, live: bool, no_history: bool| -> Option<Vec<(i64, bool)>> {
            let rows = log
                .bytes()
                .zip(1..)
                .map(|(c, tx)| (tx, v.clone(), c == b'+'));
            let h = History {
                pair: (1, 2),
                value: Some(v.clone()),
                no_history,
                rows: rows.collect(),
            };
            let current = Current::State(live.then(|| v.clone()));
            let steps = alternate(&h, &v, &current)?;
            Some(steps.iter().map(|s| (s.tx, s.to.is_some())).collect())
        };
        let fixed = |log: &str, live: bool| repair(log, live, false);
        // Only out of order.
        assert_eq!(
            fixed("++-", true),
            Some(vec![(1, true), (2, false), (3, true)])
        );
        assert_eq!(fixed("-+", false), Some(vec![(1, true), (2, false)]));
        // Changes logged twice: the repeats go.
        assert_eq!(fixed("++-", false), Some(vec![(1, true), (3, false)]));
        assert_eq!(
            fixed("+--+", false),
            Some(
                vec![(1, true), (2, false)]
                    .into_iter()
                    .chain([(3, true), (4, false)])
                    .collect()
            )
        );
        assert_eq!(
            fixed("+--+-", true),
            Some(vec![(1, true), (2, false), (4, true)])
        );
        // :db/noHistory keeps no trail behind a live value.
        assert_eq!(repair("+-", true, true), Some(vec![(1, true)]));
        // The log is right, and the current state isn't.
        assert_eq!(fixed("--", true), None);
        assert_eq!(fixed("+", false), None);
        assert_eq!(fixed("+-", true), None);
    }
}
