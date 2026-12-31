//! The transactor's statements on one store's datom tables: one per value
//! type, whatever the number of rows. Values travel as array parameters, never
//! as SQL text.

use super::{BoxErr, TypedValue};
use crate::types::instant::{sql_instant_from_micros, sql_micros_from_instant};
use pgrx::datum::DatumWithOid;
use pgrx::prelude::*;
use pgrx::spi::{OwnedPreparedStatement, SpiHeapTupleData};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::num::NonZeroUsize;
use std::rc::Rc;

/// Kept plans: about 60 statements a store, so ten busy stores fit.
const MAX_PLANS: NonZeroUsize = NonZeroUsize::new(600).expect("not zero");

thread_local! {
    /// The plan of each statement, for the user it was prepared as while no role
    /// changed (see `cache::plan_cache_scope`).
    static PLANS: RefCell<lru::LruCache<((u32, u32), String), Rc<OwnedPreparedStatement>>> =
        RefCell::new(lru::LruCache::new(MAX_PLANS));
}

/// Run `sql`, whose plan is kept, calling `each` on every row it returns.
pub(super) fn run(
    sql: String,
    args: &[DatumWithOid<'_>],
    mut each: impl FnMut(&SpiHeapTupleData<'_>) -> Result<(), BoxErr>,
) -> Result<(), BoxErr> {
    Spi::connect_mut(|client| {
        let key = (crate::cache::plan_cache_scope(), sql);
        // The plan is shared, not borrowed: a trigger can run a transaction.
        let kept = PLANS.with(|p| p.borrow_mut().get(&key).cloned());
        let plan = match kept {
            Some(plan) => plan,
            None => {
                let types: Vec<PgOid> =
                    args.iter().map(|a| PgOid::from_untagged(a.oid())).collect();
                let plan = Rc::new(client.prepare_mut(key.1.as_str(), &types)?.keep());
                PLANS.with(|p| p.borrow_mut().put(key, plan.clone()));
                plan
            }
        };
        for row in client.update(&*plan, None, args)? {
            each(&row)?;
        }
        Ok(())
    })
}

/// An (e, a) pair.
pub(super) type Pair = (i64, i64);
/// An (e, a, v) datom.
pub(super) type Datom<'v> = (i64, i64, &'v TypedValue);

/// The suffixes of the tables, one per value type.
pub(super) const TYPES: [&str; 9] = [
    "ref", "boolean", "long", "double", "instant", "text", "keyword", "uuid", "bytes",
];

/// The store a transaction writes.
pub(super) struct Rows<'s> {
    /// The quoted PostgreSQL schema name.
    pub(super) qs: &'s str,
    pub(super) store_id: i64,
}

/// Rows of one value type, as the array parameters of a statement. `v` is the
/// value's text form, which `value_sql` converts back.
#[derive(Default)]
struct Columns {
    i: Vec<i64>,
    e: Vec<i64>,
    a: Vec<i64>,
    v: Vec<String>,
}

/// The suffix of the tables that hold a value type: `current_<suffix>` and
/// `datoms_<suffix>_new`.
fn suffix(value_type: &str) -> &str {
    match value_type {
        "string" => "text",
        other => other,
    }
}

impl TypedValue {
    fn suffix(&self) -> &'static str {
        match self {
            TypedValue::Ref(_) => "ref",
            TypedValue::Boolean(_) => "boolean",
            TypedValue::Long(_) => "long",
            TypedValue::Double(_) => "double",
            TypedValue::Instant(_) => "instant",
            TypedValue::Text(_) => "text",
            TypedValue::Keyword(_) => "keyword",
            TypedValue::Uuid(_) => "uuid",
            TypedValue::Bytes(_) => "bytes",
        }
    }

    fn to_text(&self) -> String {
        match self {
            TypedValue::Ref(n) | TypedValue::Long(n) | TypedValue::Instant(n) => n.to_string(),
            TypedValue::Boolean(b) => b.to_string(),
            // {:?} keeps every digit; PostgreSQL reads "inf", "-inf" and "NaN".
            TypedValue::Double(f) => format!("{f:?}"),
            TypedValue::Text(s) | TypedValue::Keyword(s) => s.clone(),
            TypedValue::Uuid(u) => u.to_string(),
            TypedValue::Bytes(b) => hex::encode(b),
        }
    }
}

/// `text`, an SQL expression of a value's text form, as the type of the
/// `suffix` tables' `v` column.
fn value_sql(suffix: &str, text: &str) -> String {
    match suffix {
        "ref" | "long" => format!("{text}::bigint"),
        "boolean" => format!("{text}::boolean"),
        "double" => format!("{text}::double precision"),
        "instant" => sql_instant_from_micros(text),
        "uuid" => format!("{text}::uuid"),
        "bytes" => format!("decode({text}, 'hex')"),
        _ => text.to_string(),
    }
}

/// Read column `col`, a `v` of the `suffix` tables (an instant as its Unix
/// microseconds).
pub(super) fn read_value(
    row: &SpiHeapTupleData<'_>,
    col: usize,
    suffix: &str,
) -> Result<TypedValue, BoxErr> {
    let missing = || format!("no value in a current_{suffix} row");
    Ok(match suffix {
        "ref" => TypedValue::Ref(row.get(col)?.ok_or_else(missing)?),
        "boolean" => TypedValue::Boolean(row.get(col)?.ok_or_else(missing)?),
        "long" => TypedValue::Long(row.get(col)?.ok_or_else(missing)?),
        "double" => TypedValue::Double(row.get(col)?.ok_or_else(missing)?),
        "instant" => TypedValue::Instant(row.get(col)?.ok_or_else(missing)?),
        "text" => TypedValue::Text(row.get(col)?.ok_or_else(missing)?),
        "keyword" => TypedValue::Keyword(row.get(col)?.ok_or_else(missing)?),
        "uuid" => {
            let u: pgrx::Uuid = row.get(col)?.ok_or_else(missing)?;
            TypedValue::Uuid(uuid::Uuid::from_bytes(*u.as_bytes()))
        }
        "bytes" => TypedValue::Bytes(row.get(col)?.ok_or_else(missing)?),
        other => return Err(format!("unknown value type {other}").into()),
    })
}

/// Group rows by value type, in a fixed order of types.
fn by_type<'v>(rows: impl IntoIterator<Item = Datom<'v>>) -> BTreeMap<&'static str, Columns> {
    let mut out: BTreeMap<&'static str, Columns> = BTreeMap::new();
    for (i, (e, a, v)) in rows.into_iter().enumerate() {
        let c = out.entry(v.suffix()).or_default();
        c.i.push(i as i64);
        c.e.push(e);
        c.a.push(a);
        c.v.push(v.to_text());
    }
    out
}

/// Run `f` with sequential scans off and one plan per statement: every
/// statement here looks rows up by key, and on a table that has grown a lot
/// since its last ANALYZE the planner would otherwise scan it once per key.
pub(super) fn by_index<R>(f: impl FnOnce() -> R) -> R {
    // SAFETY: a GUC nest level opened and closed here; if `f` raises an ERROR,
    // the (sub)transaction's abort closes it.
    unsafe {
        let level = pg_sys::NewGUCNestLevel();
        for (name, value) in [
            (c"enable_seqscan", c"off"),
            (c"plan_cache_mode", c"force_generic_plan"),
            // A scan with no index to use (the schema cache's load) costs 1e10
            // with sequential scans off, enough for JIT to compile it.
            (c"jit", c"off"),
        ] {
            pg_sys::set_config_option(
                name.as_ptr(),
                value.as_ptr(),
                pg_sys::GucContext::PGC_USERSET,
                pg_sys::GucSource::PGC_S_SESSION,
                pg_sys::GucAction::GUC_ACTION_SAVE,
                true,
                0,
                false,
            );
        }
        let result = f();
        pg_sys::AtEOXact_GUC(true, level);
        result
    }
}

impl Rows<'_> {
    /// The entity that holds each (a, v) now, if any.
    pub(super) fn holders(&self, keys: &[(i64, &TypedValue)]) -> Result<Vec<Option<i64>>, BoxErr> {
        let mut out = vec![None; keys.len()];
        for (ty, c) in by_type(keys.iter().map(|&(a, v)| (0, a, v))) {
            let sql = format!(
                "SELECT t.i, h.e FROM unnest($2::bigint[], $3::bigint[], $4::text[]) AS t(i, a, v), \
                 LATERAL (SELECT c.e FROM {}.current_{ty} c \
                           WHERE c.store_id = $1 AND c.a = t.a AND c.v = {} LIMIT 1) h",
                self.qs,
                value_sql(ty, "t.v")
            );
            let args = [self.store_id.into(), c.i.into(), c.a.into(), c.v.into()];
            run(sql, &args, |row| {
                if let (Some(i), Some(e)) = (row.get::<i64>(1)?, row.get::<i64>(2)?) {
                    out[i as usize] = Some(e);
                }
                Ok(())
            })?;
        }
        Ok(out)
    }

    /// Which of the datoms are live now.
    pub(super) fn live(&self, datoms: &[Datom<'_>]) -> Result<Vec<bool>, BoxErr> {
        let mut out = vec![false; datoms.len()];
        for (ty, c) in by_type(datoms.iter().copied()) {
            let sql = format!(
                "SELECT t.i FROM unnest($2::bigint[], $3::bigint[], $4::bigint[], $5::text[]) \
                   AS t(i, e, a, v), \
                 LATERAL (SELECT 1 FROM {}.current_{ty} c \
                           WHERE c.store_id = $1 AND c.e = t.e AND c.a = t.a AND c.v = {} LIMIT 1) l",
                self.qs,
                value_sql(ty, "t.v")
            );
            let args = [
                self.store_id.into(),
                c.i.into(),
                c.e.into(),
                c.a.into(),
                c.v.into(),
            ];
            run(sql, &args, |row| {
                if let Some(i) = row.get::<i64>(1)? {
                    out[i as usize] = true;
                }
                Ok(())
            })?;
        }
        Ok(out)
    }

    /// The current values of each (e, a), given with the attribute's value
    /// type (as in `<schema>.schema`).
    pub(super) fn values(
        &self,
        pairs: &BTreeMap<Pair, String>,
    ) -> Result<HashMap<Pair, Vec<TypedValue>>, BoxErr> {
        let mut by_type: BTreeMap<&str, (Vec<i64>, Vec<i64>)> = BTreeMap::new();
        for (&(e, a), value_type) in pairs {
            let (es, as_) = by_type.entry(suffix(value_type)).or_default();
            es.push(e);
            as_.push(a);
        }
        let mut out: HashMap<Pair, Vec<TypedValue>> = HashMap::new();
        for (ty, (es, as_)) in by_type {
            let v = match ty {
                "instant" => sql_micros_from_instant("c.v"),
                _ => "c.v".to_string(),
            };
            // OFFSET 0 keeps the subquery, so each pair is one index probe.
            let sql = format!(
                "SELECT t.e, t.a, c.v FROM unnest($2::bigint[], $3::bigint[]) AS t(e, a), \
                 LATERAL (SELECT {v} AS v FROM {}.current_{ty} c \
                           WHERE c.store_id = $1 AND c.e = t.e AND c.a = t.a OFFSET 0) c",
                self.qs
            );
            let args = [self.store_id.into(), es.into(), as_.into()];
            run(sql, &args, |row| {
                if let (Some(e), Some(a)) = (row.get::<i64>(1)?, row.get::<i64>(2)?) {
                    let v = read_value(row, 3, ty)?;
                    out.entry((e, a)).or_default().push(v);
                }
                Ok(())
            })?;
        }
        Ok(out)
    }

    /// The current datoms of `entities`, then the current refs to them.
    pub(super) fn of_entities(
        &self,
        entities: &[i64],
    ) -> Result<Vec<(i64, i64, TypedValue)>, BoxErr> {
        let mut out = Vec::new();
        for ty in TYPES {
            let v = match ty {
                "instant" => sql_micros_from_instant("v"),
                _ => "v".to_string(),
            };
            let sql = format!(
                "SELECT e, a, {v} FROM {}.current_{ty} WHERE store_id = $1 AND e = ANY($2) \
                 ORDER BY e, a",
                self.qs
            );
            let args = [self.store_id.into(), entities.to_vec().into()];
            run(sql, &args, |row| {
                if let (Some(e), Some(a)) = (row.get(1)?, row.get(2)?) {
                    out.push((e, a, read_value(row, 3, ty)?));
                }
                Ok(())
            })?;
        }
        let sql = format!(
            "SELECT e, a, v FROM {}.current_ref WHERE store_id = $1 AND v = ANY($2) ORDER BY e, a",
            self.qs
        );
        let args = [self.store_id.into(), entities.to_vec().into()];
        run(sql, &args, |row| {
            if let (Some(e), Some(a)) = (row.get(1)?, row.get(2)?) {
                out.push((e, a, read_value(row, 3, "ref")?));
            }
            Ok(())
        })?;
        Ok(out)
    }

    /// Append `(e, a, v, tx, added)` rows to the log.
    pub(super) fn append(&self, rows: &[(Datom<'_>, bool)], tx: i64) -> Result<(), BoxErr> {
        for (ty, c) in by_type(rows.iter().map(|(d, _)| *d)) {
            let added: Vec<bool> = c.i.iter().map(|&i| rows[i as usize].1).collect();
            let sql = format!(
                "INSERT INTO {}.datoms_{ty}_new (store_id, e, a, v, tx, added) \
                 SELECT $1, t.e, t.a, {}, $2, t.added \
                   FROM unnest($3::bigint[], $4::bigint[], $5::text[], $6::boolean[]) \
                     AS t(e, a, v, added) \
                 ON CONFLICT (store_id, e, a, v, tx) DO UPDATE SET added = EXCLUDED.added",
                self.qs,
                value_sql(ty, "t.v")
            );
            let args = [
                self.store_id.into(),
                tx.into(),
                c.e.into(),
                c.a.into(),
                c.v.into(),
                added.into(),
            ];
            run(sql, &args, |_| Ok(()))?;
        }
        Ok(())
    }

    /// Make the datoms current, since `tx`.
    pub(super) fn add_current(&self, datoms: &[Datom<'_>], tx: i64) -> Result<(), BoxErr> {
        for (ty, c) in by_type(datoms.iter().copied()) {
            let sql = format!(
                "INSERT INTO {}.current_{ty} (store_id, e, a, v, tx) \
                 SELECT $1, t.e, t.a, {}, $2 \
                   FROM unnest($3::bigint[], $4::bigint[], $5::text[]) AS t(e, a, v) \
                 ON CONFLICT (store_id, e, a, v) DO UPDATE SET tx = EXCLUDED.tx",
                self.qs,
                value_sql(ty, "t.v")
            );
            let args = [
                self.store_id.into(),
                tx.into(),
                c.e.into(),
                c.a.into(),
                c.v.into(),
            ];
            run(sql, &args, |_| Ok(()))?;
        }
        Ok(())
    }

    /// The datoms are no longer current.
    pub(super) fn delete_current(&self, datoms: &[Datom<'_>]) -> Result<(), BoxErr> {
        self.delete(datoms, "current_", "")
    }

    /// Delete the datoms' log rows, whatever their transaction.
    pub(super) fn delete_log(&self, datoms: &[Datom<'_>]) -> Result<(), BoxErr> {
        self.delete(datoms, "datoms_", "_new")
    }

    fn delete(&self, datoms: &[Datom<'_>], prefix: &str, postfix: &str) -> Result<(), BoxErr> {
        for (ty, c) in by_type(datoms.iter().copied()) {
            let sql = format!(
                "DELETE FROM {}.{prefix}{ty}{postfix} c \
                  USING unnest($2::bigint[], $3::bigint[], $4::text[]) AS t(e, a, v) \
                  WHERE c.store_id = $1 AND c.e = t.e AND c.a = t.a AND c.v = {}",
                self.qs,
                value_sql(ty, "t.v")
            );
            let args = [self.store_id.into(), c.e.into(), c.a.into(), c.v.into()];
            run(sql, &args, |_| Ok(()))?;
        }
        Ok(())
    }

    /// Delete the log rows of each (e, a), whose attributes have this value type.
    pub(super) fn forget(&self, value_type: &str, pairs: &[Pair]) -> Result<(), BoxErr> {
        let (es, as_): (Vec<i64>, Vec<i64>) = pairs.iter().copied().unzip();
        let sql = format!(
            "DELETE FROM {}.datoms_{}_new d USING unnest($2::bigint[], $3::bigint[]) AS t(e, a) \
             WHERE d.store_id = $1 AND d.e = t.e AND d.a = t.a",
            self.qs,
            suffix(value_type)
        );
        run(sql, &[self.store_id.into(), es.into(), as_.into()], |_| {
            Ok(())
        })
    }
}
