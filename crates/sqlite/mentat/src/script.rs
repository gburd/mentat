//! Datomic-in-Clojure-style scripting layer for Mentat, backed by the real
//! SQLite-backed [`mentat::Store`].
//!
//! This module implements the shared [`mentat_script::ScriptBackend`] trait
//! over live SQLite-backed [`Store`]s and wraps the embedded [`mino_rs`]
//! interpreter. The backend-independent `mentat.store/*` surface — the
//! db-value shape, argument parsing, the tx-report / inst / uuid value
//! builders, and the prim registration — lives in the `mentat_script` crate
//! (plan § 1.19). What stays here is (a) the [`Store`] storage impl and (b) the
//! `Binding`/`TypedValue`/`edn::Value` → mino `Value` conversion.
//!
//! # The Datomic-a-like model
//!
//! A *database value* is an immutable basis, not a mutable connection. A conn
//! handle is an opaque `Int` from `mentat.store/open`; a db value is an
//! immutable snapshot map carrying its conn, basis-tx, and any as-of/since
//! bound (see `mentat_script::db_value`). Reads take a db value.
//!
//! # Temporal reads
//!
//!   * `datoms`/`entity`/`read` on the **current** basis use the live `datoms`
//!     table; `since S` uses `debug::datoms_after`; `as-of T` (with or without
//!     `since S`) is reconstructed by replaying `transactions_after` up to and
//!     including T, keeping the live assertions made after S.
//!   * `q`, `pull` and `entities` run on any basis: the engine's temporal
//!     Datalog and the basis-aware pull read the transaction log.
//!
//! # inst/uuid representation
//!
//! A `#uuid` is a `Value::Uuid`, and an `#inst` is the marked component map
//! that `clojure.instant/read-instant-date` returns; the shared
//! `inst_value`/`uuid_value` builders make exactly those, so a value read from
//! the store equals the literal and prints as it.
//!
//! Gated behind the `mino` feature.

use std::cell::{Cell, Ref, RefCell};
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::marker::PhantomData;
use std::ptr::NonNull;
use std::rc::Rc;

use mino_rs::collections::map::{PMap, PSet};
use mino_rs::collections::vector::PVec;
use mino_rs::symbol::Symbol;
use mino_rs::{Gc, Value};

use core_traits::{Binding, StructuredMap, TypedValue};
use edn::entities::EntidOrIdent;
use mentat_core::{HasSchema, Keyword};
use mentat_db::debug;
use mentat_script::{lookup_ref_query, DbRef, ScriptBackend, TxReport};
use mentat_transaction::query::{QueryOutput, QueryResults};
use mentat_transaction::Queryable;

use crate::store::Store;

/// Per-eval resource limits for scripts. `depth` 1000 is safe on an 8 MB
/// (main-thread) stack even in a debug build.
const SCRIPT_LIMITS: mino_rs::Limits = mino_rs::Limits {
    steps: Some(10_000_000),
    heap_bytes: Some(64 * 1024 * 1024),
    depth: Some(1000),
};

/// The Mentat storage backend: a private table of live SQLite [`Store`]s keyed
/// by the integer handle the language holds. Interior mutability lets the
/// `&self` read methods and the mutating open/close/transact/with share it.
struct MentatBackend {
    stores: RefCell<HashMap<i64, Store>>,
    next_id: Cell<i64>,
    /// What a no-arg `(mentat.store/open)` opens, and the only file that a
    /// script can; `None` = in-memory (`""`).
    default_path: Option<String>,
    /// The store being transacted, for transaction functions: handle
    /// [`PINNED`], which a no-arg `(mentat.store/open)` returns. Set only
    /// through [`Pin`].
    pinned: Rc<Cell<Option<NonNull<Store>>>>,
}

/// The handle of the pinned store.
const PINNED: i64 = 0;

/// Lends a store to a backend. The backend is reachable from the interpreter's
/// garbage-collected heap, which can outlive this borrow, so dropping the pin
/// (also while unwinding) takes the store away from it.
struct Pin<'a> {
    slot: Rc<Cell<Option<NonNull<Store>>>>,
    _store: PhantomData<&'a Store>,
}

impl<'a> Pin<'a> {
    fn new(backend: &MentatBackend, store: &'a Store) -> Self {
        backend.pinned.set(Some(NonNull::from(store)));
        Pin {
            slot: backend.pinned.clone(),
            _store: PhantomData,
        }
    }
}

impl Drop for Pin<'_> {
    fn drop(&mut self) {
        self.slot.set(None);
    }
}

/// A store a handle names: one of the backend's own, or the pinned one.
enum StoreRef<'a> {
    Own(Ref<'a, Store>),
    Pinned(&'a Store),
}

impl std::ops::Deref for StoreRef<'_> {
    type Target = Store;
    fn deref(&self) -> &Store {
        match self {
            StoreRef::Own(s) => s,
            StoreRef::Pinned(s) => s,
        }
    }
}

impl MentatBackend {
    fn new(default_path: Option<String>) -> Self {
        MentatBackend {
            stores: RefCell::new(HashMap::new()),
            next_id: Cell::new(1),
            default_path,
            pinned: Default::default(),
        }
    }

    fn store(&self, conn: i64) -> Result<StoreRef<'_>, String> {
        if let (PINNED, Some(store)) = (conn, self.pinned.get()) {
            // SAFETY: `Pin` borrows the store for as long as the slot is set,
            // and a `StoreRef` lives only within one call from the interpreter,
            // which runs while the pin is held.
            return Ok(StoreRef::Pinned(unsafe { store.as_ref() }));
        }
        Ref::filter_map(self.stores.borrow(), |stores| stores.get(&conn))
            .map(StoreRef::Own)
            .map_err(|_| no_open_store(conn))
    }
}

fn no_open_store(conn: i64) -> String {
    format!("no open store for handle {conn}")
}

/// Expand the user-defined transaction functions invoked in `edn_tx` against
/// `store`, the store about to be transacted. The interpreter is built when the
/// first invocation is found.
pub(crate) fn expand_tx_fns(store: &Store, edn_tx: &str) -> Result<String, String> {
    let max_depth = std::env::var("MENTAT_TXFN_MAX_DEPTH")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(mentat_script::txfn::DEFAULT_MAX_DEPTH);
    let mut interpreter = None;
    mentat_script::txfn::expand_str(
        edn_tx,
        max_depth,
        |ident| crate::store::db_fn_source(store, ident),
        |source, args| {
            let (it, _pin) = interpreter.get_or_insert_with(|| {
                let mut it = mino_rs::Interpreter::sandboxed();
                it.set_limits(SCRIPT_LIMITS);
                let backend = MentatBackend::new(None);
                let pin = Pin::new(&backend, store);
                mentat_script::install_for_tx_fn(&mut it, Rc::new(RefCell::new(backend)), &[]);
                (it, pin)
            });
            mentat_script::txfn::call(it, source, args)
        },
    )
}

/// A Mentat scripting interpreter: an embedded mino-rs interpreter whose
/// `mentat.store/*` namespace is bound (via [`mentat_script::install`]) to the
/// [`MentatBackend`] over real SQLite-backed [`Store`]s.
pub struct Interpreter {
    inner: mino_rs::Interpreter,
    // Kept alive for the interpreter's lifetime; the installed prims each hold
    // their own clone of this `Rc`.
    _backend: Rc<RefCell<MentatBackend>>,
}

impl Interpreter {
    /// A fresh scripting interpreter with the `mentat.store/*` prims registered
    /// over a private table of in-memory stores. Its scripts can't open a file:
    /// see [`Interpreter::with_default_path`].
    pub fn new() -> Self {
        Self::build(None)
    }

    /// Like [`Interpreter::new`], but a no-arg `(mentat.store/open)` opens the
    /// store at `path` instead of a fresh in-memory one, and creates it if it
    /// doesn't exist. This is the only file that a script can open. It may also
    /// name it, by exactly the text of `path`. The SQLite extension's
    /// `edn_eval(db_path, script)` works this way.
    pub fn with_default_path(path: &str) -> Self {
        Self::build(Some(path.to_string()))
    }

    fn build(default_path: Option<String>) -> Self {
        // Sandboxed: scripts get no host filesystem; every top-level eval is
        // bounded in steps, heap, and depth (see `SCRIPT_LIMITS`).
        let mut inner = mino_rs::Interpreter::sandboxed();
        inner.set_limits(SCRIPT_LIMITS);
        let backend = Rc::new(RefCell::new(MentatBackend::new(default_path)));
        mentat_script::install(&mut inner, backend.clone());
        Interpreter {
            inner,
            _backend: backend,
        }
    }

    /// Eval a source string; the error is the printed exception.
    pub fn eval(&mut self, src: &str) -> Result<Value, String> {
        self.inner.eval(src)
    }

    /// Eval a source string and return `pr-str` of the result (EDN text).
    pub fn eval_to_string(&mut self, src: &str) -> Result<String, String> {
        self.inner.eval_to_string(src)
    }

    /// The underlying mino-rs interpreter, for host extensions.
    pub fn inner(&mut self) -> &mut mino_rs::Interpreter {
        &mut self.inner
    }
}

impl Default for Interpreter {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// ScriptBackend over SQLite Store
// ---------------------------------------------------------------------------

impl ScriptBackend for MentatBackend {
    fn open(&mut self, path: Option<&str>) -> Result<i64, String> {
        if self.pinned.get().is_some() {
            return Ok(PINNED);
        }
        let default = self.default_path.as_deref();
        // Compared as text: looking at the file would tell a script which files
        // exist.
        let path = match path {
            None => default.unwrap_or(""),
            Some("" | ":memory:") => "",
            Some(path) if Some(path) == default => path,
            Some(path) => {
                return Err(format!(
                    "a script can't open {path:?}: it can open the store it was started with, \
                     (mentat.store/open), and new in-memory ones, (mentat.store/open \"\")"
                ))
            }
        };
        let store = Store::open(path).map_err(|e| e.to_string())?;
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        self.stores.borrow_mut().insert(id, store);
        Ok(id)
    }

    fn close(&mut self, conn: i64) -> Result<(), String> {
        self.stores.borrow_mut().remove(&conn);
        Ok(())
    }

    fn basis_tx(&self, conn: i64) -> Result<i64, String> {
        Ok(self.store(conn)?.last_tx_id())
    }

    fn transact(&mut self, conn: i64, edn: &str) -> Result<TxReport, String> {
        let mut map = self.stores.borrow_mut();
        let store = map.get_mut(&conn).ok_or_else(|| no_open_store(conn))?;
        let report = store.transact(edn).map_err(|e| e.to_string())?;
        Ok(to_tx_report(&report))
    }

    fn with(&mut self, db: &DbRef, edn: &str) -> Result<(i64, TxReport), String> {
        let mut map = self.stores.borrow_mut();
        let store = map
            .get_mut(&db.conn)
            .ok_or_else(|| no_open_store(db.conn))?;
        let report = store.with_speculative(edn).map_err(|e| e.to_string())?;
        Ok((report.tx_id, to_tx_report(&report)))
    }

    fn q(&self, db: &DbRef, query_edn: &str) -> Result<Value, String> {
        self.q_with_inputs(db, query_edn, &[])
    }

    fn q_with_inputs(
        &self,
        db: &DbRef,
        query_edn: &str,
        inputs: &[serde_json::Value],
    ) -> Result<Value, String> {
        let store = self.store(db.conn)?;
        let query_inputs: Option<crate::QueryInputs> = if inputs.is_empty() {
            None
        } else {
            let opts = serde_json::json!({ "inputs": inputs });
            Some(
                crate::options_from_json(
                    &*store.current_schema().map_err(|e| e.to_string())?,
                    query_edn,
                    &opts,
                )
                .map_err(|e| e.to_string())?
                .0,
            )
        };
        // Issue #328: an as-of/since db runs the query as temporal Datalog.
        // The embedded engine has had a historical query rewrite since 1.8.0
        // (Store::q_once_as_of / q_once_since); the old refusal predated it.
        let basis = crate::TemporalBound::new(db.as_of, db.since);
        let out = store
            .q_once_temporal(query_edn, query_inputs, basis)
            .map_err(|e| e.to_string())?;
        Ok(query_output_value(out))
    }

    fn pull(&self, db: &DbRef, eid: i64, pattern_edn: &str) -> Result<Value, String> {
        let store = self.store(db.conn)?;
        // An as-of / since db pulls that basis (before 1.18.0 this refused).
        let basis = crate::TemporalBound::new(db.as_of, db.since);
        let sm = store
            .pull_temporal(eid, pattern_edn, basis)
            .map_err(|e| e.to_string())?;
        Ok(structured_map_value(&sm))
    }

    fn datoms(&self, db: &DbRef) -> Result<Value, String> {
        let store = self.store(db.conn)?;
        let rows = basis_datoms(db, &store)?;
        let tuples: Vec<Value> = rows
            .into_iter()
            .map(|(e, a, v)| {
                Value::Vector(Gc::new(PVec::from_vec(vec![
                    Value::Int(e),
                    Value::Keyword(keyword_to_sym(&a)),
                    edn_value(&v),
                ])))
            })
            .collect();
        Ok(Value::Vector(Gc::new(PVec::from_vec(tuples))))
    }

    fn entity(&self, db: &DbRef, eid: i64) -> Result<Value, String> {
        let store = self.store(db.conn)?;
        let rows = basis_datoms(db, &store)?;
        // Group values by attribute for this eid, preserving first-seen order.
        let mut by_attr: Vec<(Keyword, Vec<edn::Value>)> = Vec::new();
        for (e, a, v) in rows {
            if e != eid {
                continue;
            }
            match by_attr.iter_mut().find(|(k, _)| *k == a) {
                Some((_, vals)) => vals.push(v),
                None => by_attr.push((a, vec![v])),
            }
        }
        let schema = store.current_schema().map_err(|e| e.to_string())?;
        let mut m = PMap::empty().assoc(mentat_script::kw_ns("db", "id"), Value::Int(eid));
        for (a, vals) in by_attr {
            let many = schema
                .attribute_for_ident(&a)
                .map(|(attr, _)| attr.multival)
                .unwrap_or(false);
            let key = Value::Keyword(keyword_to_sym(&a));
            if many {
                let mut set = PSet::empty();
                for v in &vals {
                    set = set.conj(edn_value(v));
                }
                m = m.assoc(key, Value::Set(Gc::new(set)));
            } else if let Some(v) = vals.first() {
                m = m.assoc(key, edn_value(v));
            }
        }
        Ok(Value::Map(Gc::new(m)))
    }

    fn read(&self, db: &DbRef, eid: i64, attr: &str) -> Result<Value, String> {
        let kw = parse_kw(attr);
        let store = self.store(db.conn)?;
        let schema = store.current_schema().map_err(|e| e.to_string())?;
        let many = schema
            .attribute_for_ident(&kw)
            .map(|(a, _)| a.multival)
            .unwrap_or(false);

        // Current basis: live lookup fns. Otherwise: filter basis datoms.
        if db.as_of.is_none() && db.since.is_none() {
            if many {
                let vals = store
                    .lookup_values_for_attribute(eid, &kw)
                    .map_err(|e| e.to_string())?;
                let mut set = PSet::empty();
                for tv in vals {
                    set = set.conj(typed_value(tv));
                }
                Ok(Value::Set(Gc::new(set)))
            } else {
                let v = store
                    .lookup_value_for_attribute(eid, &kw)
                    .map_err(|e| e.to_string())?;
                Ok(v.map(typed_value).unwrap_or(Value::Nil))
            }
        } else {
            let rows = basis_datoms(db, &store)?;
            let target = kw.to_string();
            let vals: Vec<edn::Value> = rows
                .into_iter()
                .filter(|(e, a, _)| *e == eid && a.to_string() == target)
                .map(|(_, _, v)| v)
                .collect();
            if many {
                let mut set = PSet::empty();
                for v in &vals {
                    set = set.conj(edn_value(v));
                }
                Ok(Value::Set(Gc::new(set)))
            } else {
                Ok(vals.first().map(edn_value).unwrap_or(Value::Nil))
            }
        }
    }

    fn entities(&self, db: &DbRef, attr: &str) -> Result<Value, String> {
        // `q` runs as temporal Datalog on an as-of / since db.
        let mut set = PSet::empty();
        let eids = self.q(db, &format!("[:find [?e ...] :where [?e {attr} _]]"))?;
        if let Value::Vector(ref v) = eids {
            for e in v.iter() {
                set = set.conj(e.clone());
            }
        }
        Ok(Value::Set(Gc::new(set)))
    }

    fn resolve_eid(&self, db: &DbRef, arg: &edn::Value) -> Result<i64, String> {
        let store = self.store(db.conn)?;
        match arg {
            edn::Value::Integer(n) => Ok(*n),
            edn::Value::Keyword(kw) => store
                .current_schema()
                .map_err(|e| e.to_string())?
                .get_entid(kw)
                .map(|k| k.0)
                .ok_or_else(|| format!("unknown ident {kw}")),
            edn::Value::Vector(v) if v.len() == 2 => {
                let schema = store.current_schema().map_err(|e| e.to_string())?;
                let query = lookup_ref_query(v, |attr| {
                    schema
                        .attribute_for_ident(attr)
                        .is_some_and(|(attr, _)| attr.unique.is_some())
                })?;
                let out = store.q_once(&query, None).map_err(|e| e.to_string())?;
                match out.results {
                    QueryResults::Scalar(Some(Binding::Scalar(TypedValue::Ref(e)))) => Ok(e),
                    QueryResults::Scalar(Some(Binding::Scalar(TypedValue::Long(e)))) => Ok(e),
                    _ => Err(format!("lookup-ref {arg} resolved to no entity")),
                }
            }
            _ => Err(format!(
                "eid must be an integer, ident keyword, or [:attr val] lookup-ref, got {arg}"
            )),
        }
    }
}

// ---------------------------------------------------------------------------
// Basis reconstruction (current / as-of / since)
// ---------------------------------------------------------------------------

/// The datom set backing a db value's reads, as `(e, keyword-a, edn-v)` rows.
fn basis_datoms(db: &DbRef, store: &Store) -> Result<Vec<(i64, Keyword, edn::Value)>, String> {
    let sqlite = store.sqlite_ref();
    let schema = store.current_schema().map_err(|e| e.to_string())?;

    let to_kw = |a: &EntidOrIdent| -> Keyword {
        match a {
            EntidOrIdent::Ident(k) => k.clone(),
            EntidOrIdent::Entid(e) => Keyword::plain(format!("db/entid-{e}")),
        }
    };
    let eid = |e: &EntidOrIdent| -> i64 {
        match e {
            EntidOrIdent::Entid(n) => *n,
            EntidOrIdent::Ident(_) => 0,
        }
    };

    if let Some(t) = db.as_of {
        const TX0: i64 = 0x1000_0000;
        let txns = debug::transactions_after(sqlite, &*schema, TX0 - 1)
            .map_err(|e| format!("transactions_after: {e}"))?;
        // (e, a, printed v) -> (e, a, v, tx of the live assertion)
        type Live = BTreeMap<(i64, String, String), (i64, Keyword, edn::Value, i64)>;
        let mut live = Live::new();
        for group in &txns.0 {
            for d in &group.0 {
                if d.tx > t {
                    continue;
                }
                let e = eid(&d.e);
                let a = to_kw(&d.a);
                let key = (e, a.to_string(), d.v.to_string());
                match d.added {
                    Some(false) => {
                        live.remove(&key);
                    }
                    _ => {
                        live.insert(key, (e, a, d.v.clone(), d.tx));
                    }
                }
            }
        }
        // `(since (as-of db T) S)`: only the live assertions made after S.
        let since = db.since.unwrap_or(i64::MIN);
        Ok(live
            .into_values()
            .filter(|(_, _, _, tx)| *tx > since)
            .map(|(e, a, v, _)| (e, a, v))
            .collect())
    } else if let Some(s) = db.since {
        let ds =
            debug::datoms_after(sqlite, &*schema, s).map_err(|e| format!("datoms_after: {e}"))?;
        Ok(ds
            .0
            .into_iter()
            .map(|d| (eid(&d.e), to_kw(&d.a), d.v))
            .collect())
    } else {
        let ds = debug::datoms(sqlite, &*schema).map_err(|e| format!("datoms: {e}"))?;
        Ok(ds
            .0
            .into_iter()
            .map(|d| (eid(&d.e), to_kw(&d.a), d.v))
            .collect())
    }
}

// ---------------------------------------------------------------------------
// Result conversion: Binding / TypedValue / edn::Value -> mino Value
// ---------------------------------------------------------------------------

/// Convert a mentat `TxReport` to the backend-independent shared shape.
fn to_tx_report(report: &crate::TxReport) -> TxReport {
    TxReport {
        tx_id: report.tx_id,
        tempids: report
            .tempids
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect(),
        datoms_asserted: report.datoms_asserted.map(|n| n as i64),
        datoms_retracted: report.datoms_retracted.map(|n| n as i64),
    }
}

/// A `QueryOutput` as a mino value: Scalar -> the value (nil if empty),
/// Coll -> a vector, Tuple -> a vector, Rel -> a set of tuple-vectors.
fn query_output_value(out: QueryOutput) -> Value {
    match out.results {
        QueryResults::Scalar(opt) => opt.map(binding_value).unwrap_or(Value::Nil),
        QueryResults::Coll(bs) => Value::Vector(Gc::new(PVec::from_vec(
            bs.into_iter().map(binding_value).collect(),
        ))),
        QueryResults::Tuple(opt) => match opt {
            Some(bs) => Value::Vector(Gc::new(PVec::from_vec(
                bs.into_iter().map(binding_value).collect(),
            ))),
            None => Value::Nil,
        },
        QueryResults::Rel(rel) => {
            let mut set = PSet::empty();
            for row in rel.rows() {
                let tuple: Vec<Value> = row.iter().cloned().map(binding_value).collect();
                set = set.conj(Value::Vector(Gc::new(PVec::from_vec(tuple))));
            }
            Value::Set(Gc::new(set))
        }
    }
}

/// A single query `Binding` as a mino `Value`, recursively.
fn binding_value(b: Binding) -> Value {
    match b {
        Binding::Scalar(tv) => typed_value(tv),
        Binding::Vec(v) => Value::Vector(Gc::new(PVec::from_vec(
            v.iter().cloned().map(binding_value).collect(),
        ))),
        Binding::Map(sm) => structured_map_value(&sm),
    }
}

/// A pull `StructuredMap` as a mino map `{:attr value, ...}` (recursive).
fn structured_map_value(sm: &StructuredMap) -> Value {
    let mut m = PMap::empty();
    for (k, v) in sm.0.iter() {
        m = m.assoc(Value::Keyword(keyword_to_sym(k)), binding_value(v.clone()));
    }
    Value::Map(Gc::new(m))
}

/// A Mentat `TypedValue` as a mino `Value`.
fn typed_value(tv: TypedValue) -> Value {
    match tv {
        TypedValue::Ref(e) => Value::Int(e),
        TypedValue::Long(n) => Value::Int(n),
        TypedValue::Boolean(b) => Value::Bool(b),
        TypedValue::Double(d) => Value::Float(d.into_inner()),
        TypedValue::String(s) => mentat_script::str_val(s.as_str()),
        TypedValue::Keyword(k) => Value::Keyword(keyword_to_sym(&k)),
        TypedValue::Uuid(u) => mentat_script::values::uuid_value(&u.to_string()),
        TypedValue::Instant(t) => mentat_script::inst_value(&t),
        TypedValue::Bytes(b) => mentat_script::str_val(&format!("{b:?}")),
    }
}

/// An `edn::Value` (as carried by a `Datom`) as a mino `Value`. Bytes, which
/// mino lacks, show as [`typed_value`] shows them.
fn edn_value(v: &edn::Value) -> Value {
    match v {
        edn::Value::Bytes(b) => mentat_script::str_val(&format!("{b:?}")),
        _ => mentat_script::from_edn(v).expect("a datom's value is a scalar"),
    }
}

// ---------------------------------------------------------------------------
// Keyword helpers
// ---------------------------------------------------------------------------

fn keyword_to_sym(k: &Keyword) -> Symbol {
    match k.namespace() {
        Some(ns) => Symbol::namespaced(ns, k.name()),
        None => Symbol::plain(k.name()),
    }
}

/// Parse `:ns/name` / `:name` text (the keyword ABI the shared layer feeds to
/// `read`/`entities`) back to a Mentat `Keyword`.
fn parse_kw(text: &str) -> Keyword {
    let rest = text.strip_prefix(':').unwrap_or(text);
    match rest.split_once('/') {
        Some((ns, name)) if !ns.is_empty() && !name.is_empty() => Keyword::namespaced(ns, name),
        _ => Keyword::plain(rest),
    }
}
