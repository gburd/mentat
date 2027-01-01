//! Datomic-in-Clojure-style scripting layer for pg_mentat, backed by the live
//! Postgres-resident store.
//!
//! This module implements the shared [`mentat_script::ScriptBackend`] trait
//! over the extension's own `#[pg_extern]` engine functions (`transact`,
//! `query`, `pull`, `entity`) reached through SPI, and builds the sandboxed
//! [`mino_rs`] interpreter for `edn_eval`. The backend-independent
//! `mentat.store/*` surface — the db-value shape, argument parsing, the
//! tx-report / inst / uuid value builders, and the prim registration — lives in
//! the `mentat_script` crate (plan § 1.19). What stays here is (a) the engine
//! storage impl, (b) the `serde_json::Value` → mino `Value` conversion, and
//! (c) the Task-1c sandboxing (`sandboxed()` + GUC limits + check hook).
//!
//! # Temporal reads
//!
//! pg_mentat's `edn_q` and `edn_pull` accept `{"asOf": T}` / `{"since": T}`
//! options, so `q`, `pull`, `entity`, `read`, `entities` and `datoms` all run
//! against a historical basis: an as-of/since db forwards its bound into the
//! options.
//!
//! Gated behind the `script` feature; nothing here compiles for a default build.

use mino_rs::collections::map::PSet;
use mino_rs::collections::vector::PVec;
use mino_rs::symbol::Symbol;
use mino_rs::{Gc, Value};

use pgrx::prelude::*;

use serde_json::Value as J;

use super::value::Style;
use mentat_script::{lookup_ref_query, lookup_ref_requires_unique, DbRef, ScriptBackend, TxReport};

/// A fresh sandboxed scripting interpreter with the `mentat.store/*` prims
/// registered over the [`PgBackend`].
///
/// Built per `edn_eval` call. Uses [`Interpreter::sandboxed`](mino_rs::Interpreter::sandboxed):
/// the language, regex, bignum, atoms and the in-memory store are installed,
/// but every host-filesystem prim (`slurp`, `spit`, `rm-rf`, `mkdir-p`,
/// `file-exists?`) and the file-backed store are *absent* (unbound) — so a
/// hostile `edn_eval` caller cannot touch the server's disk. The
/// `mentat.store/*` prims are SPI-backed and run as the calling role, exactly
/// like `edn_q`/`edn_t`; sandboxing only removes host access,
/// not the store surface.
///
/// Three `PGC_SUSET` GUCs bound CPU, memory and stack; the check hook wires
/// mino's step counter to `check_for_interrupts!` (so `statement_timeout` and
/// `pg_cancel_backend` work) and to `stack_is_too_deep()` as a second line
/// against runaway recursion. See `register_script_gucs`. (Task 1c — MUST be
/// preserved: the shared `install()` only adds the store surface; the sandbox
/// and limits stay here.)
pub fn build_interpreter() -> mino_rs::Interpreter {
    build_interpreter_for("default", false)
}

/// [`build_interpreter`] where a no-argument `(mentat.store/open)` opens
/// `store` (a name in `mentat.stores`). `pinned` is for a transaction
/// function: it runs its author's code with the invoker's privileges, so it
/// may open only `store`, the store being transacted, and can't transact.
pub fn build_interpreter_for(store: &str, pinned: bool) -> mino_rs::Interpreter {
    use crate::functions::script_gucs::{
        SCRIPT_MAX_DEPTH, SCRIPT_MAX_HEAP_BYTES, SCRIPT_MAX_STEPS,
    };
    let mut it = mino_rs::Interpreter::sandboxed();
    let backend: std::rc::Rc<std::cell::RefCell<dyn ScriptBackend>> =
        std::rc::Rc::new(std::cell::RefCell::new(PgBackend {
            stores: vec![store.to_string()],
        }));
    if pinned {
        mentat_script::install_for_tx_fn(&mut it, backend, &["", store]);
    } else {
        mentat_script::install(&mut it, backend);
    }
    it.set_limits(mino_rs::Limits {
        steps: Some(SCRIPT_MAX_STEPS.get() as u64),
        heap_bytes: Some(SCRIPT_MAX_HEAP_BYTES.get() as u64),
        depth: Some(SCRIPT_MAX_DEPTH.get() as u32),
    });
    it.set_check_hook(Box::new(|| {
        pgrx::check_for_interrupts!();
        if unsafe { pgrx::pg_sys::stack_is_too_deep() } {
            return Err(mino_rs::error::throw_str("edn_eval: stack depth limit"));
        }
        Ok(())
    }));
    it
}

/// Evaluate a mino script and return its result as EDN (`pr-str`) text.
///
/// Mirrors `edn_t`/`edn_q`: EDN/text in, EDN text out. A mino
/// exception surfaces as a clean Postgres ERROR carrying the mino message.
#[pg_extern(name = "edn_eval")]
pub fn mentat_eval(script: &str) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let mut it = build_interpreter();
    it.eval_to_string(script)
        .map_err(|e| Box::<dyn std::error::Error + Send + Sync>::from(format!("edn_eval: {e}")))
}

// Deprecated pre-1.9.0 name, emitted only in `script` builds (this module is
// cfg-gated). Matches the plpgsql wrappers in sql/26_deprecated_names.sql:
// a one-time-per-session WARNING, then delegate to edn_eval.
pgrx::extension_sql!(
    r"
CREATE FUNCTION public.mentat_eval(script TEXT)
RETURNS TEXT
LANGUAGE plpgsql VOLATILE STRICT
AS $$
BEGIN
    IF pg_catalog.current_setting('mentat.warned_eval', true) IS DISTINCT FROM 'on' THEN
        RAISE WARNING 'mentat_eval is deprecated since 1.9.0; use edn_eval instead';
        PERFORM pg_catalog.set_config('mentat.warned_eval', 'on', false);
    END IF;
    RETURN @extschema@.edn_eval(script);
END;
$$;
COMMENT ON FUNCTION public.mentat_eval(TEXT) IS 'Deprecated since 1.9.0: use edn_eval';
",
    name = "deprecated_mentat_eval",
    requires = [mentat_eval],
);

// ---------------------------------------------------------------------------
// ScriptBackend over the pg_mentat engine
// ---------------------------------------------------------------------------

/// The pg_mentat storage backend, reached through the extension's engine
/// functions over SPI as the calling role. Conn handle `n` names the store
/// `stores[n - 1]`; conn 1 is the store a no-argument `open` returns.
struct PgBackend {
    stores: Vec<String>,
}

impl PgBackend {
    /// The store name behind a conn handle.
    fn store(&self, conn: i64) -> Result<&str, String> {
        usize::try_from(conn)
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|i| self.stores.get(i))
            .map(String::as_str)
            .ok_or_else(|| format!("no open store for handle {conn}"))
    }
}

impl ScriptBackend for PgBackend {
    fn open(&mut self, path: Option<&str>) -> Result<i64, String> {
        use super::store_management::{store_exists, validate_store_name};
        let name = match path {
            None | Some("") => return Ok(1),
            Some(name) => name,
        };
        if let Some(i) = self.stores.iter().position(|s| s == name) {
            return Ok(i as i64 + 1);
        }
        if name != "default" {
            validate_store_name(name).map_err(|e| e.to_string())?;
            if !store_exists(name).map_err(|e| e.to_string())? {
                return Err(crate::error::MentatError::StoreNotFound {
                    store_name: name.to_string(),
                }
                .to_string());
            }
            // Fail here, not at first use, when the role can't reach it.
            current_basis_tx(name)?;
        }
        self.stores.push(name.to_string());
        Ok(self.stores.len() as i64)
    }

    fn close(&mut self, _conn: i64) -> Result<(), String> {
        // No owned connection to close; no-op keeps API parity with Mentat.
        Ok(())
    }

    fn basis_tx(&self, conn: i64) -> Result<i64, String> {
        current_basis_tx(self.store(conn)?)
    }

    fn transact(&mut self, conn: i64, edn: &str) -> Result<TxReport, String> {
        let report = super::transact::t(self.store(conn)?, edn).map_err(|e| e.to_string())?;
        json_to_tx_report(&report)
    }

    fn with(&mut self, db: &DbRef, edn: &str) -> Result<(i64, TxReport), String> {
        let report = super::transact::mentat_with_store(self.store(db.conn)?, edn)
            .map_err(|e| e.to_string())?;
        let j: J = serde_json::from_str(&report).map_err(|e| format!("bad engine JSON: {e}"))?;
        let basis_after = j
            .get("db-after")
            .and_then(|d| d.get("basis-t"))
            .and_then(J::as_i64)
            .unwrap_or(db.basis_tx);
        Ok((basis_after, json_to_tx_report(&report)?))
    }

    fn q(&self, db: &DbRef, query_edn: &str) -> Result<Value, String> {
        run_q(self.store(db.conn)?, query_edn, query_options(db))
            .map(|out| query_result_value(&out))
    }

    fn q_with_inputs(&self, db: &DbRef, query_edn: &str, inputs: &[J]) -> Result<Value, String> {
        check_input_lookup_refs(self.store(db.conn)?, query_edn, inputs)?;
        // edn_q's own options shape: the temporal bound plus positional inputs.
        let mut opts = query_options(db);
        if let J::Object(ref mut o) = opts {
            o.insert("inputs".to_string(), J::Array(inputs.to_vec()));
        }
        run_q(self.store(db.conn)?, query_edn, opts).map(|out| query_result_value(&out))
    }

    fn pull(&self, db: &DbRef, eid: i64, pattern_edn: &str) -> Result<Value, String> {
        // The db's as-of / since bound (before 1.18.0 pull ignored it).
        let opts = pgrx::JsonB(query_options(db));
        let out = super::pull::pull_with_options(self.store(db.conn)?, pattern_edn, eid, opts)
            .map_err(|e| e.to_string())?;
        Ok(json_to_mino(&out.0))
    }

    fn entity(&self, db: &DbRef, eid: i64) -> Result<Value, String> {
        // edn's entity view reads current state only; a historical db pulls
        // `[*]` on its basis instead (the trait default does exactly that).
        if db.as_of.is_some() || db.since.is_some() {
            let pulled = self.pull(db, eid, "[*]")?;
            let mut m = mino_rs::collections::map::PMap::empty()
                .assoc(mentat_script::kw_ns("db", "id"), Value::Int(eid));
            if let Value::Map(ref pm) = pulled {
                for (k, v) in pm.entries() {
                    m = m.assoc(k.clone(), v.clone());
                }
            }
            return Ok(Value::Map(Gc::new(m)));
        }
        let out = super::entity::entity_json(self.store(db.conn)?, eid, Style::Tagged)
            .map_err(|e| e.to_string())?;
        Ok(json_to_mino(&out))
    }

    fn read(&self, db: &DbRef, eid: i64, attr: &str) -> Result<Value, String> {
        // A collection query -- the value(s) of that attr on that eid.
        let query = format!("[:find [?v ...] :where [{eid} {attr} ?v]]");
        let out = run_q(self.store(db.conn)?, &query, query_options(db))?;
        // FindColl envelope: {"result": [..]}. Cardinality-one collapses to the
        // scalar; many stays a set; absent -> nil.
        let vals = out
            .get("result")
            .and_then(J::as_array)
            .cloned()
            .unwrap_or_default();
        match vals.len() {
            0 => Ok(Value::Nil),
            1 => Ok(json_to_mino(&vals[0])),
            _ => {
                let mut set = PSet::empty();
                for v in &vals {
                    set = set.conj(json_to_mino(v));
                }
                Ok(Value::Set(Gc::new(set)))
            }
        }
    }

    fn entities(&self, db: &DbRef, attr: &str) -> Result<Value, String> {
        let query = format!("[:find [?e ...] :where [?e {attr} _]]");
        let out = run_q(self.store(db.conn)?, &query, query_options(db))?;
        let eids = out
            .get("result")
            .and_then(J::as_array)
            .cloned()
            .unwrap_or_default();
        let mut set = PSet::empty();
        for e in &eids {
            set = set.conj(json_to_mino(e));
        }
        Ok(Value::Set(Gc::new(set)))
    }

    fn datoms(&self, db: &DbRef) -> Result<Value, String> {
        // Full EAVT scan; the engine applies the temporal bound from inputs.
        // A 5-place pattern reads the datom log (retractions too): the raw log
        // for a current / since window. As-of wants the live set at T, which a
        // 4-place pattern reconstructs; each of those datoms is an assertion.
        let as_of = db.as_of.is_some();
        let query = if as_of {
            "[:find ?e ?a ?v ?tx :where [?e ?a ?v ?tx]]"
        } else {
            "[:find ?e ?a ?v ?tx ?added :where [?e ?a ?v ?tx ?added]]"
        };
        let out = run_q(self.store(db.conn)?, query, query_options(db))?;
        // FindRel envelope: {"results": [[e,a,v,tx(,added)], ...]}.
        let rows = out
            .get("results")
            .and_then(J::as_array)
            .cloned()
            .unwrap_or_default();
        let tuples: Vec<Value> = rows
            .into_iter()
            .map(|mut r| {
                if let (true, J::Array(ref mut a)) = (as_of, &mut r) {
                    a.push(J::Bool(true));
                }
                json_to_mino(&r)
            })
            .collect();
        Ok(Value::Vector(Gc::new(PVec::from_vec(tuples))))
    }

    fn resolve_eid(&self, db: &DbRef, arg: &edn::Value) -> Result<i64, String> {
        match arg {
            edn::Value::Integer(n) => Ok(*n),
            edn::Value::Keyword(kw) => crate::cache::get_cache_for_store(self.store(db.conn)?)
                .resolve_ident(&kw.to_string())
                .ok_or_else(|| format!("unknown ident {kw}")),
            edn::Value::Vector(v) if v.len() == 2 => {
                let store = self.store(db.conn)?;
                let query = lookup_ref_query(v, |attr| is_unique(store, &attr.to_string()))?;
                let out = run_q(store, &query, query_options(db))?;
                out.get("result")
                    .and_then(J::as_i64)
                    .ok_or_else(|| format!("lookup-ref {arg} resolved to no entity"))
            }
            _ => Err(format!(
                "eid must be an integer, ident keyword, or [:attr val] lookup-ref, got {arg}"
            )),
        }
    }
}

// ---------------------------------------------------------------------------
// Engine access over SPI
// ---------------------------------------------------------------------------

/// The store's current basis: its max committed transaction id, via SPI.
fn current_basis_tx(store: &str) -> Result<i64, String> {
    use super::store_management::{get_schema_for_store, quote_ident};
    let qs = quote_ident(&get_schema_for_store(store));
    Spi::get_one::<i64>(&format!(
        "SELECT COALESCE(pg_catalog.max(tx), 0) FROM {qs}.transactions"
    ))
    .map(|o| o.unwrap_or(0))
    .map_err(|e| format!("current basis tx: {e}"))
}

/// `q(store, query, inputs)`: the store's `edn_q`, as its JSON envelope.
fn run_q(store: &str, query_edn: &str, inputs: J) -> Result<J, String> {
    super::query::q(store, query_edn, pgrx::JsonB(inputs))
        .map(|out| out.0)
        .map_err(|e| e.to_string())
}

/// Whether the attribute `ident` (with its colon) of `store` is `:db/unique`.
fn is_unique(store: &str, ident: &str) -> bool {
    crate::cache::get_cache_for_store(store)
        .get_attribute_by_ident(ident)
        .is_some_and(|attr| attr.unique_constraint.is_some())
}

/// Refuse the `:in` values of a query that name an entity by an attribute that
/// isn't unique, for the reason that [`lookup_ref_query`] does. A lookup ref is
/// an array where the query takes one value.
fn check_input_lookup_refs(store: &str, query_edn: &str, inputs: &[J]) -> Result<(), String> {
    use edn::query::Binding;
    if !inputs.iter().any(J::is_array) {
        return Ok(());
    }
    let parsed = edn::parse::parse_query(query_edn).map_err(|e| e.to_string())?;
    let check = |value: &J| match value.as_array().map(Vec::as_slice) {
        Some([J::String(attr), _]) if attr.starts_with(':') && !is_unique(store, attr) => {
            Err(lookup_ref_requires_unique(attr))
        }
        _ => Ok(()),
    };
    for (binding, input) in parsed.in_bindings.iter().zip(inputs) {
        let mut items = input.as_array().into_iter().flatten();
        match binding {
            Binding::BindScalar(_) => check(input)?,
            Binding::BindColl(_) | Binding::BindTuple(_) => items.try_for_each(check)?,
            Binding::BindRel(_) => items
                .filter_map(J::as_array)
                .flatten()
                .try_for_each(check)?,
        }
    }
    Ok(())
}

/// The options for `edn_q` and `edn_pull` that read a db value: its temporal
/// bound, if it has one, and `tagged`, so that every value keeps its type.
fn query_options(db: &DbRef) -> J {
    let mut obj = serde_json::Map::new();
    obj.insert("tagged".to_string(), J::Bool(true));
    if let Some(t) = db.as_of {
        obj.insert("asOf".to_string(), J::from(t));
    }
    if let Some(t) = db.since {
        obj.insert("since".to_string(), J::from(t));
    }
    J::Object(obj)
}

// ---------------------------------------------------------------------------
// Value conversions: engine JSON -> mino Value / shared TxReport
// ---------------------------------------------------------------------------

/// Convert an engine tx-report (JSON text) to the shared [`TxReport`] shape.
fn json_to_tx_report(report: &str) -> Result<TxReport, String> {
    let j: J = serde_json::from_str(report).map_err(|e| format!("bad engine JSON: {e}"))?;
    let tx_id = j
        .get("db-after")
        .and_then(|d| d.get("basis-t"))
        .and_then(J::as_i64)
        .unwrap_or(0);
    let mut tempids = Vec::new();
    if let Some(obj) = j.get("tempids").and_then(J::as_object) {
        for (k, v) in obj {
            if let Some(n) = v.as_i64() {
                tempids.push((k.clone(), n));
            }
        }
    }
    let count = |k: &str| j.get(k).and_then(J::as_i64);
    Ok(TxReport {
        tx_id,
        tempids,
        datoms_asserted: count("datoms_asserted"),
        datoms_retracted: count("datoms_retracted"),
    })
}

/// A `edn_q` JSON envelope as a mino value in Datomic result shape:
/// scalar find -> the value; coll `[?x ...]` -> a vector; tuple `[?a ?b]` -> a
/// vector; relation `?a ?b` -> a set of tuple-vectors.
fn query_result_value(env: &J) -> Value {
    // Relation: has "results" (and "columns"); a set of tuple vectors.
    if let Some(rows) = env.get("results").and_then(J::as_array) {
        let mut set = PSet::empty();
        for row in rows {
            set = set.conj(json_to_mino(row));
        }
        return Value::Set(Gc::new(set));
    }
    // Scalar / coll / tuple: a single "result" value.
    match env.get("result") {
        Some(v) => json_to_mino(v),
        None => Value::Nil,
    }
}

/// A `serde_json::Value` as a mino `Value`, RECURSIVELY. Restores the types
/// that plain JSON lacks (a string starting with `:` is a keyword, the others
/// are tagged, see [`Style::Tagged`]) and maps object keys the
/// same way, so pull/entity maps keyed by `:person/name` become keyword-keyed
/// mino maps. Nested arrays/objects recurse (pull results are not collapsed).
fn json_to_mino(v: &J) -> Value {
    match v {
        J::Null => Value::Nil,
        J::Bool(b) => Value::Bool(*b),
        J::Number(n) => {
            if let Some(i) = n.as_i64() {
                Value::Int(i)
            } else {
                Value::Float(n.as_f64().unwrap_or(0.0))
            }
        }
        J::String(s) => str_to_mino(s),
        J::Array(items) => Value::Vector(Gc::new(PVec::from_vec(
            items.iter().map(json_to_mino).collect(),
        ))),
        J::Object(entries) => {
            if let Some(value) = tagged_to_mino(entries) {
                return value;
            }
            let mut m = mino_rs::collections::map::PMap::empty();
            for (k, val) in entries {
                m = m.assoc(str_to_mino(k), json_to_mino(val));
            }
            Value::Map(Gc::new(m))
        }
    }
}

/// The value of `{"_t": type, "v": value}`, as the other engines show it to a
/// script. None for any other map: the keys of those start with a colon.
fn tagged_to_mino(entries: &serde_json::Map<String, J>) -> Option<Value> {
    let (tag, v) = (entries.get("_t")?.as_str()?, entries.get("v")?);
    let text = v.as_str();
    match tag {
        // NaN and the infinities are strings: JSON has no numbers for them.
        "double" => v.as_f64().or_else(|| text?.parse().ok()).map(Value::Float),
        "inst" => chrono::DateTime::from_timestamp_micros(v.as_i64()?)
            .map(|t| mentat_script::inst_value(&t)),
        "uuid" => text.map(mentat_script::values::uuid_value),
        "bytes" => {
            let bytes = edn::Value::Bytes(hex::decode(text?).ok()?.into());
            let bytes = bytes.as_bytes()?;
            Some(mentat_script::str_val(&format!("{bytes:?}")))
        }
        "string" => text.map(mentat_script::str_val),
        _ => None,
    }
}

/// A JSON string as a mino value: a leading `:` makes it a keyword. Otherwise a
/// plain string.
fn str_to_mino(s: &str) -> Value {
    if let Some(rest) = s.strip_prefix(':') {
        if !rest.is_empty() {
            return Value::Keyword(kw_from_str(rest));
        }
    }
    Value::Str(Gc::new(s.to_string()))
}

/// Build a mino keyword symbol from `ns/name` or `name`.
fn kw_from_str(s: &str) -> Symbol {
    match s.split_once('/') {
        Some((ns, name)) if !ns.is_empty() && !name.is_empty() => Symbol::namespaced(ns, name),
        _ => Symbol::plain(s),
    }
}

// ---------------------------------------------------------------------------
// Pure-value-conversion unit tests (no Postgres/SPI). These exercise the JSON
// -> mino bridge, which is the non-trivial logic that stays in this module.
// Run under plain `cargo test -p pg_mentat --features script`.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod value_tests {
    use super::*;
    use mino_rs::printer::print_str;
    use serde_json::json;

    fn edn(v: &Value) -> String {
        print_str(v)
    }

    #[test]
    fn scalar_and_keyword_restore() {
        assert_eq!(edn(&json_to_mino(&json!(42))), "42");
        assert_eq!(edn(&json_to_mino(&json!(true))), "true");
        assert_eq!(edn(&json_to_mino(&json!("Alice"))), "\"Alice\"");
        assert_eq!(edn(&json_to_mino(&json!(":person/name"))), ":person/name");
        assert_eq!(edn(&json_to_mino(&json!(":db.type/ref"))), ":db.type/ref");
        assert_eq!(edn(&json_to_mino(&json!(":name"))), ":name");
        assert_eq!(edn(&json_to_mino(&json!(":"))), "\":\"");
    }

    #[test]
    fn nested_map_is_not_collapsed() {
        let j = json!({":person/name": "Alice", ":person/friend": {":person/name": "Bob"}});
        let s = edn(&json_to_mino(&j));
        assert!(s.contains(":person/name \"Alice\""), "{s}");
        assert!(s.contains(":person/friend {"), "nested map preserved: {s}");
        assert!(
            s.contains(":person/name \"Bob\""),
            "nested value preserved: {s}"
        );
    }

    #[test]
    fn query_shapes_map_to_datomic() {
        let rel = json!({"columns": ["?n"], "results": [["Alice"], ["Bob"]], "result": [["Alice"], ["Bob"]]});
        let s = edn(&query_result_value(&rel));
        assert!(s.starts_with("#{"), "relation -> set: {s}");
        assert!(s.contains("[\"Alice\"]") && s.contains("[\"Bob\"]"), "{s}");

        let scalar = json!({"result": "Alice"});
        assert_eq!(edn(&query_result_value(&scalar)), "\"Alice\"");

        let coll = json!({"result": ["Alice", "Bob"]});
        assert_eq!(edn(&query_result_value(&coll)), "[\"Alice\" \"Bob\"]");

        assert_eq!(edn(&query_result_value(&json!({"result": null}))), "nil");
    }

    #[test]
    fn query_options_carry_the_bound() {
        let current = query_options(&DbRef {
            conn: 1,
            basis_tx: 9,
            as_of: None,
            since: None,
        });
        assert_eq!(current, json!({"tagged": true}));
        let as_of = query_options(&DbRef {
            conn: 1,
            basis_tx: 9,
            as_of: Some(7),
            since: None,
        });
        assert_eq!(as_of, json!({"tagged": true, "asOf": 7}));
        let since = query_options(&DbRef {
            conn: 1,
            basis_tx: 9,
            as_of: None,
            since: Some(3),
        });
        assert_eq!(since, json!({"tagged": true, "since": 3}));
    }

    #[test]
    fn tx_report_projects_the_report() {
        let report = r#"{"db-before":{"basis-t":1},"db-after":{"basis-t":268435458},"tx-data":[],"tempids":{"t":268435460},"schema_changed":false}"#;
        let r = json_to_tx_report(report).unwrap();
        assert_eq!(r.tx_id, 268435458);
        assert_eq!(r.tempids, vec![("t".to_string(), 268435460)]);
    }

    #[test]
    fn float_and_null_and_nested_vec() {
        assert_eq!(edn(&json_to_mino(&json!(3.5))), "3.5");
        assert_eq!(edn(&json_to_mino(&json!(null))), "nil");
        let j = json!([{":a": 1}, {":a": 2}]);
        let s = edn(&json_to_mino(&j));
        assert!(s.starts_with('['), "{s}");
        assert!(s.contains(":a 1") && s.contains(":a 2"), "{s}");
    }

    #[test]
    fn keyword_round_trips_json_to_mino_and_back() {
        for ident in [":db.type/ref", ":person/name", ":done"] {
            let v = json_to_mino(&json!(ident));
            assert_eq!(edn(&v), ident, "round-trip for {ident}");
        }
    }

    #[test]
    fn empty_relation_is_the_empty_set() {
        let rel = json!({"columns": ["?n"], "results": [], "result": []});
        assert_eq!(edn(&query_result_value(&rel)), "#{}");
    }
}
