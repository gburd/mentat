//! Backend-independent mino `Value` builders and the `DbRef` shape shared by
//! both Mentat scripting backends (SQLite `Store` and pg_mentat's engine).
//!
//! Everything here is pure value construction/destructuring — no storage. The
//! db-value map shape, the tx-report projection, and the tagged inst/uuid
//! builders live here so the two backends stop drifting (§ 1.19).

use mino_rs::collections::map::{PMap, PSet};
use mino_rs::collections::vector::PVec;
use mino_rs::error::throw_str;
use mino_rs::instant::Instant;
use mino_rs::symbol::Symbol;
use mino_rs::{Gc, Interp, Throw, Value};

/// A destructured db value: which conn, its basis tx, and any temporal bound.
///
/// `conn` is the opaque handle from `mentat.store/open`. The SQLite backend
/// keys its store table by it; pg_mentat has exactly one database and uses `1`.
#[derive(Clone, Copy, Debug)]
pub struct DbRef {
    pub conn: i64,
    pub basis_tx: i64,
    pub as_of: Option<i64>,
    pub since: Option<i64>,
}

/// A backend-independent transaction report: the tx id, tempid resolutions, and how many
/// datoms the transaction asserted and retracted (#281; `None`, shown as nil: not counted).
///
/// Each backend converts its native report (mentat `TxReport`, pg engine JSON)
/// into this shape; the shared layer projects it to the `:mentat.store/*` map.
#[derive(Clone, Debug, Default)]
pub struct TxReport {
    pub tx_id: i64,
    pub tempids: Vec<(String, i64)>,
    pub datoms_asserted: Option<i64>,
    pub datoms_retracted: Option<i64>,
}

/// A namespaced keyword `Value`, e.g. `:mentat.store/conn`.
pub fn kw_ns(ns: &str, name: &str) -> Value {
    Value::Keyword(Symbol::namespaced(ns, name))
}

/// A string `Value`.
pub fn str_val(s: &str) -> Value {
    Value::Str(Gc::new(s.to_string()))
}

/// Build a db-value mino map:
/// `{:mentat.store/db true :mentat.store/conn N :mentat.store/basis-tx T
///   :mentat.store/as-of A :mentat.store/since S}`.
pub fn db_value(conn: i64, basis_tx: i64, as_of: Option<i64>, since: Option<i64>) -> Value {
    let opt = |o: Option<i64>| o.map(Value::Int).unwrap_or(Value::Nil);
    let m = PMap::empty()
        .assoc(kw_ns("mentat.store", "db"), Value::Bool(true))
        .assoc(kw_ns("mentat.store", "conn"), Value::Int(conn))
        .assoc(kw_ns("mentat.store", "basis-tx"), Value::Int(basis_tx))
        .assoc(kw_ns("mentat.store", "as-of"), opt(as_of))
        .assoc(kw_ns("mentat.store", "since"), opt(since));
    Value::Map(Gc::new(m))
}

/// Destructure a db value, accepting a bare conn `Int` (treated as the current
/// db: `basis_tx` left 0, as-of/since nil — backends re-read the live basis
/// when they need it). A db map carries its conn, basis, and temporal bound.
pub fn destructure_db(prim: &str, arg: Option<&Value>) -> Result<DbRef, Throw> {
    match arg {
        Some(Value::Int(n)) => Ok(DbRef {
            conn: *n,
            basis_tx: 0,
            as_of: None,
            since: None,
        }),
        Some(Value::Map(m)) => {
            let conn = match m.get(&kw_ns("mentat.store", "conn")) {
                Some(Value::Int(n)) => *n,
                _ => {
                    return Err(throw_str(&format!(
                        "{prim}: db value missing :mentat.store/conn"
                    )))
                }
            };
            let basis_tx = match m.get(&kw_ns("mentat.store", "basis-tx")) {
                Some(Value::Int(n)) => *n,
                _ => 0,
            };
            let opt = |k: &str| match m.get(&kw_ns("mentat.store", k)) {
                Some(Value::Int(n)) => Some(*n),
                _ => None,
            };
            Ok(DbRef {
                conn,
                basis_tx,
                as_of: opt("as-of"),
                since: opt("since"),
            })
        }
        _ => Err(throw_str(&format!(
            "{prim}: first arg must be a db value (from mentat.store/db) or a conn handle"
        ))),
    }
}

/// A [`TxReport`] as a mino map
/// `{:mentat.store/tx-id N :mentat.store/tempids {...}}`, optionally carrying a
/// `:mentat.store/db-after`.
pub fn tx_report_value(report: &TxReport, db_after: Option<Value>) -> Value {
    let mut tempids = PMap::empty();
    for (k, v) in &report.tempids {
        tempids = tempids.assoc(str_val(k), Value::Int(*v));
    }
    let mut m = PMap::empty()
        .assoc(kw_ns("mentat.store", "tx-id"), Value::Int(report.tx_id))
        .assoc(
            kw_ns("mentat.store", "tempids"),
            Value::Map(Gc::new(tempids)),
        )
        .assoc(
            kw_ns("mentat.store", "datoms-asserted"),
            report.datoms_asserted.map_or(Value::Nil, Value::Int),
        )
        .assoc(
            kw_ns("mentat.store", "datoms-retracted"),
            report.datoms_retracted.map_or(Value::Nil, Value::Int),
        );
    if let Some(db) = db_after {
        m = m.assoc(kw_ns("mentat.store", "db-after"), db);
    }
    Value::Map(Gc::new(m))
}

/// An instant `Value`: what the literal `#inst "..."` evaluates to, so it
/// equals one a script writes, and prints back as `#inst`.
pub fn inst_value(t: &edn::DateTime<edn::Utc>) -> Value {
    let text = t.format("%Y %m %d %H %M %S %f").to_string();
    let mut parts = text
        .split(' ')
        .map(|n| n.parse().expect("chrono prints numbers"));
    let mut next = || parts.next().expect("seven components");
    Instant {
        years: next(),
        months: next(),
        days: next(),
        hours: next(),
        minutes: next(),
        seconds: next(),
        nanoseconds: next(),
        offset_sign: 1,
        offset_hours: 0,
        offset_minutes: 0,
    }
    .value()
}

/// `v` as an interpreter value.  The result is data: nothing in it can be read
/// as code, whatever its strings and names contain.  Bytes have no mino type.
pub fn from_edn(v: &edn::Value) -> Result<Value, String> {
    use edn::Value as E;
    let all = |items: &mut dyn DoubleEndedIterator<Item = &E>| {
        items.map(from_edn).collect::<Result<Vec<_>, _>>()
    };
    Ok(match v {
        E::Nil => Value::Nil,
        E::Boolean(b) => Value::Bool(*b),
        E::Integer(n) => Value::Int(*n),
        E::BigInteger(n) => Value::BigInt(Gc::new(mino_rs::value::BigIntVal(n.clone()))),
        E::Float(f) => Value::Float(f.into_inner()),
        E::Instant(t) => inst_value(t),
        E::Text(s) => str_val(s),
        E::Uuid(u) => Value::Uuid(Gc::new(mino_rs::value::UuidVal(*u.as_bytes()))),
        E::PlainSymbol(s) => Value::Sym(Symbol::plain(&s.to_string())),
        E::NamespacedSymbol(s) => Value::Sym(Symbol::namespaced(s.namespace(), s.name())),
        E::Keyword(k) => Value::Keyword(match k.namespace() {
            Some(ns) => Symbol::namespaced(ns, k.name()),
            None => Symbol::plain(k.name()),
        }),
        E::Vector(items) => Value::Vector(Gc::new(PVec::from_vec(all(&mut items.iter())?))),
        E::List(items) => all(&mut items.iter())?
            .into_iter()
            .rev()
            .fold(Value::EmptyList, |tail, x| Value::Cons(Gc::new((x, tail)))),
        E::Set(items) => Value::Set(Gc::new(PSet::from_items(all(&mut items.iter())?))),
        E::Map(entries) => {
            let entry = |(k, v)| Ok((from_edn(k)?, from_edn(v)?));
            let entries = entries.iter().map(entry).collect::<Result<_, String>>()?;
            Value::Map(Gc::new(PMap::from_entries(entries)))
        }
        E::Bytes(_) => return Err(format!("{v}: scripts have no bytes type")),
    })
}

/// `v` as EDN, for the engine: transaction data, a query, a pull pattern.
///
/// A script can build a keyword or symbol from any string (`(keyword "a 1} {")`),
/// and the engine may be handed the printed value, so a name that wouldn't read
/// back as itself is an error.
pub fn to_edn(it: &mut Interp, v: &Value) -> Result<edn::Value, Throw> {
    let converted = to_edn_at(it, v, 0)?;
    // Out of budget, a map lookup finds nothing: don't send half of the data.
    mino_rs::work::afford(0, 0)?;
    Ok(converted)
}

fn to_edn_at(it: &mut Interp, v: &Value, depth: usize) -> Result<edn::Value, Throw> {
    use edn::Value as E;
    // A few cells can print as exponentially many values, by sharing.
    it.charge_values(1)?;
    if depth > edn::MAX_NESTING {
        return Err(throw_str("data nested too deeply to send to the store"));
    }
    let mut all = |items: &mut dyn Iterator<Item = &Value>| -> Result<Vec<E>, Throw> {
        items.map(|x| to_edn_at(it, x, depth + 1)).collect()
    };
    Ok(match v {
        Value::Nil => E::Nil,
        Value::Bool(b) => E::Boolean(*b),
        Value::Int(n) => E::Integer(*n),
        Value::BigInt(n) => {
            // The engine prints it and reads it again. A bit is 0.30103 digits, and the
            // text has a sign and an `N`.
            if n.0.bits() * 30_103 / 100_000 + 3 > edn::MAX_NUMBER_LEN as u64 {
                return Err(throw_str(&format!(
                    "a number of more than {} characters can't be sent to the store",
                    edn::MAX_NUMBER_LEN
                )));
            }
            E::BigInteger(n.0.clone())
        }
        Value::Float(f) => E::from_float(*f),
        // By way of the shortest decimal: (float 0.1) is 0.1, not 0.10000000149.
        Value::Float32(f) => E::from_float(f.to_string().parse().unwrap_or(f64::from(*f))),
        Value::Str(s) => {
            it.charge(0, s.len() as u64)?;
            E::Text(s.to_string())
        }
        Value::Uuid(u) => E::Uuid(edn::Uuid::from_bytes(u.0)),
        Value::Sym(s) => name_to_edn(&s.to_string())?,
        Value::Keyword(s) => name_to_edn(&format!(":{s}"))?,
        Value::EmptyList => E::List(Default::default()),
        Value::Cons(_) => match quoted_instant(v) {
            Some(text) => literal_to_edn(&format!("#inst {}", E::Text(text)))?,
            None => {
                let mut items = Vec::new();
                let mut cur = v;
                while let Value::Cons(cell) = cur {
                    items.append(&mut all(&mut std::iter::once(&cell.0))?);
                    cur = &cell.1;
                }
                E::List(items.into_iter().collect())
            }
        },
        Value::Vector(items) => E::Vector(all(&mut items.iter())?),
        Value::Set(items) => E::Set(all(&mut items.iter())?.into_iter().collect()),
        Value::Map(m) if Instant::of(m).is_some() => {
            literal_to_edn(&mino_rs::printer::print_str(v))?
        }
        Value::Map(m) => {
            // In one pass: NaN isn't equal to itself, so a NaN key has no value
            // to be looked up, and the other values would move to other keys.
            let mut entries = all(&mut m.entries().flat_map(|(k, v)| [k, v]))?.into_iter();
            let entries = std::iter::from_fn(|| Some((entries.next()?, entries.next()?)));
            E::Map(entries.collect())
        }
        other => {
            return Err(throw_str(&format!(
                "a {} can't be sent to the store: {}",
                mino_rs::eval::type_tag_of(other),
                mino_rs::printer::print_str(other)
            )))
        }
    })
}

/// The text of `(clojure.instant/read-instant-date "...")`, which is what an
/// `#inst` literal inside a quoted form reads as.
fn quoted_instant(v: &Value) -> Option<String> {
    let Value::Cons(call) = v else { return None };
    match (&call.0, &call.1) {
        (Value::Sym(f), Value::Cons(args))
            if f.ns.as_deref() == Some("clojure.instant") && &*f.name == "read-instant-date" =>
        {
            match (&args.0, &args.1) {
                (Value::Str(text), Value::EmptyList) => Some(text.to_string()),
                _ => None,
            }
        }
        _ => None,
    }
}

/// A symbol or keyword, if `text` reads as exactly that name.
fn name_to_edn(text: &str) -> Result<edn::Value, Throw> {
    use edn::Value as E;
    match edn::parse::value(text).map(|v| v.without_spans()) {
        Ok(v @ (E::PlainSymbol(_) | E::NamespacedSymbol(_) | E::Keyword(_)))
            if v.to_string() == text =>
        {
            Ok(v)
        }
        _ => Err(throw_str(&format!(
            "not a valid EDN name: {}",
            E::Text(text.to_string())
        ))),
    }
}

fn literal_to_edn(text: &str) -> Result<edn::Value, Throw> {
    edn::parse::value(text)
        .map(|v| v.without_spans())
        .map_err(|e| throw_str(&format!("{text}: {e}")))
}

/// A real UUID `Value` — the same value `read_one("#uuid \"…\"")` yields since
/// the mino refresh (Task 8), so it prints back as `#uuid "…"` and round-trips.
/// An unparseable string falls back to the `parse-uuid` reader form so callers
/// still get a value that re-reads to the intended UUID.
pub fn uuid_value(uuid: &str) -> Value {
    match parse_uuid_bytes(uuid) {
        Some(bytes) => Value::Uuid(Gc::new(mino_rs::value::UuidVal(bytes))),
        None => cons_call(Symbol::plain("parse-uuid"), str_val(uuid)),
    }
}

/// Parse a canonical `8-4-4-4-12` hyphenated UUID string to its 16 bytes.
/// Rejects non-canonical forms (the mino `#uuid` reader is equally strict).
fn parse_uuid_bytes(s: &str) -> Option<[u8; 16]> {
    if s.len() != 36 || s.as_bytes().iter().filter(|&&b| b == b'-').count() != 4 {
        return None;
    }
    let hex: String = s.chars().filter(|&c| c != '-').collect();
    if hex.len() != 32 {
        return None;
    }
    let mut bytes = [0u8; 16];
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(bytes)
}

/// Build `(sym arg)` as a proper one-arg cons list.
fn cons_call(sym: Symbol, arg: Value) -> Value {
    Value::Cons(Gc::new((
        Value::Sym(sym),
        Value::Cons(Gc::new((arg, Value::EmptyList))),
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mino_rs::printer::print_str;
    use mino_rs::reader::read_one;

    #[test]
    fn uuid_builder_round_trips_through_the_reader() {
        // The builder emits the same value the #uuid literal reads to.
        let lit = "12345678-1234-5678-1234-567812345678";
        let built = uuid_value(lit);
        assert_eq!(print_str(&built), format!("#uuid \"{lit}\""));
        let (from_lit, _) = read_one(&format!("#uuid \"{lit}\"")).unwrap();
        assert_eq!(print_str(&from_lit), print_str(&built));
    }

    fn edn(text: &str) -> edn::Value {
        edn::parse::value(text).unwrap().without_spans()
    }

    #[test]
    fn instants_equal_the_evaluated_literal() {
        let mut it = mino_rs::Interpreter::sandboxed();
        for (text, printed) in [
            ("2017-01-01T00:00:00Z", "2017-01-01T00:00:00.000+00:00"),
            (
                "1969-12-31T23:59:59.999999Z",
                "1969-12-31T23:59:59.999999+00:00",
            ),
        ] {
            let built = from_edn(&edn(&format!("#inst \"{text}\""))).unwrap();
            assert_eq!(print_str(&built), format!("#inst \"{printed}\""));
            it.def_global("built", built);
            let same = it.eval_to_string(&format!("(= built #inst \"{text}\")"));
            assert_eq!(same.unwrap(), "true");
        }
    }

    #[test]
    fn edn_values_survive_the_interpreter() {
        let v = edn(
            r##"[nil true -5 12345678901234567890N 5.0 #f NaN "a\"b\\c)" sym n/s :k :n/s-1
                 #uuid "12345678-1234-5678-1234-567812345678" (1 [2] ()) #{1 2} {:a {"b" [nil]}}
                 #inst "2020-01-01T00:00:00.000001Z" #inst "1969-12-31T23:59:59.5Z"]"##,
        );
        let mut it = mino_rs::Interpreter::sandboxed();
        let back = it.run(|it| to_edn(it, &from_edn(&v).unwrap())).unwrap();
        assert_eq!(back, v);
        assert!(from_edn(&edn("#bytes 01")).is_err());
    }

    /// A map with a key that can't be looked up keeps its other entries.
    #[test]
    fn a_nan_key_does_not_move_the_values() {
        let mut it = mino_rs::Interpreter::sandboxed();
        let v = it.run(|it| {
            let v = it.eval_str("(hash-map :a 1 ##NaN 2 :b 3)")?;
            to_edn(it, &v)
        });
        assert_eq!(v.unwrap(), edn("{:a 1 :b 3}"));
    }

    #[test]
    fn what_isnt_edn_is_an_error() {
        let mut it = mino_rs::Interpreter::sandboxed();
        let mut check = |src: &str| {
            it.run(|it| {
                let v = it.eval_str(src)?;
                to_edn(it, &v)
            })
        };
        for src in [
            r#"(keyword "a 1} {:s/admin true")"#,
            r#"(keyword "a ;")"#,
            r#"(keyword " a")"#,
            r#"(keyword "")"#,
            r#"(keyword "a/b/c")"#,
            r#"(symbol "nil")"#,
            r#"(symbol "7")"#,
            r#"(symbol "a] [b")"#,
            "1/3",
            "inc",
            "(atom 1)",
            // 31,269 digits.
            "(reduce (fn [a _] (*' a a)) 3N (range 16))",
            "\\a",
            "(assoc #inst \"2020-01-01\" :months 13)",
            "(assoc #inst \"2020-01-01\" :hours -1)",
        ] {
            assert!(check(src).is_err(), "{src}: {:?}", check(src));
        }
        assert_eq!(
            check("'[#inst \"2020-01-01T00:00:00.000001Z\"]").unwrap(),
            edn("[#inst \"2020-01-01T00:00:00.000001Z\"]")
        );
        assert_eq!(check("(float 0.1)").unwrap(), edn("0.1"));
    }

    #[test]
    fn db_value_round_trips_through_destructure() {
        let v = db_value(1, 42, Some(7), None);
        let d = destructure_db("t", Some(&v)).unwrap();
        assert_eq!(
            (d.conn, d.basis_tx, d.as_of, d.since),
            (1, 42, Some(7), None)
        );
        // A bare conn int is the current db.
        let d2 = destructure_db("t", Some(&Value::Int(3))).unwrap();
        assert_eq!((d2.conn, d2.as_of, d2.since), (3, None, None));
    }

    #[test]
    fn tx_report_projects_tx_id_and_tempids() {
        let r = TxReport {
            tx_id: 268435458,
            tempids: vec![("t".to_string(), 268435460)],
            datoms_asserted: Some(2),
            datoms_retracted: Some(1),
        };
        let s = print_str(&tx_report_value(&r, None));
        assert!(s.contains(":mentat.store/tx-id 268435458"), "{s}");
        assert!(s.contains(":mentat.store/datoms-asserted 2"), "{s}");
        assert!(s.contains(":mentat.store/datoms-retracted 1"), "{s}");
        assert!(s.contains("\"t\" 268435460"), "{s}");
        // Not counted: nil.
        let r = TxReport {
            datoms_asserted: None,
            datoms_retracted: None,
            ..r
        };
        let s = print_str(&tx_report_value(&r, None));
        assert!(s.contains(":mentat.store/datoms-asserted nil"), "{s}");
        assert!(s.contains(":mentat.store/datoms-retracted nil"), "{s}");
    }

    #[test]
    fn bad_uuid_falls_back_to_the_reader_call_form() {
        let s = print_str(&uuid_value("not-a-uuid"));
        assert_eq!(s, "(parse-uuid \"not-a-uuid\")");
    }
}
