//! User-defined transaction functions, shared by every backend (Codeberg #325,
//! #333).
//!
//! A transaction function is an ident carrying a `:db/fn` string: the mino
//! source of a `(fn [db & args] ...)` form that returns tx-data. A transaction
//! invokes it as `[:my/fn arg ...]`. Before a transactor processes the
//! transaction, [`expand`] replaces each such invocation with the tx-data the
//! function returns (recursively: a tx-fn may return calls to other tx-fns).
//! The output is ordinary tx-data, so the transactor itself is unchanged.
//!
//! The backend supplies two things:
//!  * `lookup(ident) -> Option<source>`: the live `:db/fn` of the entity whose
//!    `:db/ident` is `ident` (None when it has none, so the call is left for
//!    the transactor to accept or reject);
//!  * `call(source, args) -> tx-data`: run the function in the backend's
//!    sandboxed interpreter ([`call`] does it), where
//!    `(mentat.store/db (mentat.store/open))` is the transacting store at the
//!    basis before this transaction.
//!
//! The function's source is the only text the interpreter reads.  Arguments and
//! results cross as values, so nothing a caller passes can run as code.
//!
//! See docs/design/325-user-defined-transaction-functions.md.

/// The ident of the attribute that holds a transaction function's source.
pub const DB_FN_IDENT: &str = ":db/fn";

/// Default bound on tx-fns calling tx-fns (pg_mentat: `mentat.txfn_max_depth`;
/// embedded: `MENTAT_TXFN_MAX_DEPTH`).
pub const DEFAULT_MAX_DEPTH: usize = 16;

type Res<T> = Result<T, String>;

use std::fmt::Write;

use crate::values::{from_edn, to_edn};

/// Run the transaction function `source` on `args` in `it`, which has the
/// `mentat.store/*` prims installed, and return its result.
pub fn call(it: &mut mino_rs::Interpreter, source: &str, args: &[edn::Value]) -> Res<edn::Value> {
    let args = args.iter().map(from_edn).collect::<Res<Vec<_>>>()?;
    it.run(|it| {
        let db = it.eval_str("(mentat.store/db (mentat.store/open))")?;
        let f = it.eval_str(source)?;
        let args: Vec<_> = std::iter::once(db).chain(args).collect();
        let result = mino_rs::eval::func::apply(it, &f, &args)?;
        to_edn(it, &result)
    })
}

/// Expand every user tx-fn invocation in the top-level tx vector `value`.
/// Input that isn't a vector is returned unchanged (the transactor reports
/// it). `call` runs only for an ident that has a `:db/fn`.
pub fn expand<L, C>(value: edn::Value, max_depth: usize, lookup: L, call: C) -> Res<edn::Value>
where
    L: FnMut(&str) -> Res<Option<String>>,
    C: FnMut(&str, &[edn::Value]) -> Res<edn::Value>,
{
    let edn::Value::Vector(items) = value else {
        return Ok(value);
    };
    let mut x = Expander {
        max_depth: max_depth.max(1),
        lookup,
        call,
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        x.expand_into(item, 0, &mut out)?;
    }
    Ok(edn::Value::Vector(out))
}

/// [`expand`] for EDN text. Items that aren't invocations keep their original
/// text, and a transaction without any is returned as it is.
pub fn expand_str<L, C>(edn_tx: &str, max_depth: usize, lookup: L, call: C) -> Res<String>
where
    L: FnMut(&str) -> Res<Option<String>>,
    C: FnMut(&str, &[edn::Value]) -> Res<edn::Value>,
{
    if !may_invoke(edn_tx) {
        return Ok(edn_tx.to_string());
    }
    let parsed = edn::parse::value(edn_tx).map_err(|e| e.to_string())?;
    let edn::SpannedValue::Vector(items) = parsed.inner else {
        return Ok(edn_tx.to_string());
    };
    let mut x = Expander {
        max_depth: max_depth.max(1),
        lookup,
        call,
    };
    let mut out = String::from("[");
    let mut expanded = false;
    for item in items {
        let span = item.span;
        let item = item.without_spans();
        match x.source(&item)? {
            None => out.push_str(&edn_tx[span.0 as usize..span.1 as usize]),
            Some(source) => {
                expanded = true;
                let mut produced = Vec::new();
                x.invoke(&source, item, 0, &mut produced)?;
                for p in &produced {
                    let _ = write!(out, "{p} ");
                }
            }
        }
        out.push(' ');
    }
    out.push(']');
    Ok(if expanded { out } else { edn_tx.to_string() })
}

/// Whether some vector in `edn_tx` starts with a keyword. A cheap test that
/// spares most transactions a second parse; a string can fool it into a
/// needless one.
fn may_invoke(edn_tx: &str) -> bool {
    edn_tx.match_indices('[').any(|(i, _)| {
        edn_tx[i + 1..]
            .trim_start_matches([' ', '\t', '\r', '\n', ','])
            .starts_with([':', ';'])
    })
}

/// `Some(keyword)` if `v` looks like `[:ns/name ...]` and the keyword is not
/// one of the transactor's own list-form operations. Whether it actually names
/// a tx-fn is decided by looking for a `:db/fn` on it.
pub fn invocation_head(v: &edn::Value) -> Option<&edn::symbols::Keyword> {
    let edn::Value::Vector(vec) = v else {
        return None;
    };
    let edn::Value::Keyword(kw) = vec.first()? else {
        return None;
    };
    let reserved = matches!(
        (kw.namespace(), kw.name()),
        (Some("db"), "add")
            | (Some("db"), "retract")
            | (Some("db"), "cas")
            | (Some("db"), "retractEntity")
            | (Some("db.fn"), _)
            | (None, "retractEntity")
    );
    (!reserved && kw.namespace().is_some()).then_some(kw)
}

struct Expander<L, C> {
    max_depth: usize,
    lookup: L,
    call: C,
}

impl<L, C> Expander<L, C>
where
    L: FnMut(&str) -> Res<Option<String>>,
    C: FnMut(&str, &[edn::Value]) -> Res<edn::Value>,
{
    /// The function's source, if `item` invokes one. Anything else is left for
    /// the transactor to accept or reject.
    fn source(&mut self, item: &edn::Value) -> Res<Option<String>> {
        let Some(ident) = invocation_head(item).map(|kw| kw.to_string()) else {
            return Ok(None);
        };
        (self.lookup)(&ident).map_err(|e| format!(":db.error/txfn-lookup {ident}: {e}"))
    }

    fn expand_into(
        &mut self,
        item: edn::Value,
        depth: usize,
        out: &mut Vec<edn::Value>,
    ) -> Res<()> {
        match self.source(&item)? {
            None => out.push(item),
            Some(source) => self.invoke(&source, item, depth, out)?,
        }
        Ok(())
    }

    /// Replace the invocation `item` of `source` with the tx-data it returns.
    fn invoke(
        &mut self,
        source: &str,
        item: edn::Value,
        depth: usize,
        out: &mut Vec<edn::Value>,
    ) -> Res<()> {
        let edn::Value::Vector(items) = item else {
            unreachable!("invocation_head only matches vectors")
        };
        let ident = &items[0];
        if depth >= self.max_depth {
            return Err(format!(
                ":db.error/txfn-depth transaction function {ident} exceeded the tx-fn \
                 depth limit ({}; mentat.txfn_max_depth on PostgreSQL, \
                 MENTAT_TXFN_MAX_DEPTH embedded). A tx-fn that returns calls to itself \
                 (directly or indirectly) must terminate.",
                self.max_depth
            ));
        }
        let produced = (self.call)(source, &items[1..]).map_err(|e| {
            format!(":db.error/txfn-error transaction function {ident} failed: {e}")
        })?;
        // The fn returns tx-data: a vector (or list) of entities.
        let entities = match normalize(produced) {
            edn::Value::Vector(entities) => entities,
            other => {
                return Err(format!(
                    ":db.error/txfn-result transaction function {ident} must return a vector \
                     of tx-data (e.g. [[:db/add e a v]]), got {other}"
                ))
            }
        };
        for e in entities {
            self.expand_into(e, depth + 1, out)?;
        }
        Ok(())
    }
}

/// A script's `(list ...)`/seq results are lists; accept a list of entities
/// (and list-form entities) wherever a vector is expected.
fn normalize(v: edn::Value) -> edn::Value {
    match v {
        edn::Value::List(l) => edn::Value::Vector(l.into_iter().map(normalize).collect()),
        edn::Value::Vector(vs) => edn::Value::Vector(vs.into_iter().map(normalize).collect()),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup_none(_: &str) -> Res<Option<String>> {
        Ok(None)
    }

    fn parsed(s: &str) -> edn::Value {
        edn::parse::value(s).unwrap().without_spans()
    }

    #[test]
    fn untouched_without_invocations() {
        let s = "[{:a/b 1} [:db/add 1 :a/b 2] [:a/ident 3]]";
        let out = expand_str(s, 4, lookup_none, |_, _| unreachable!("no call")).unwrap();
        assert_eq!(out, s);
    }

    #[test]
    fn other_items_keep_their_text() {
        let tx = "[ {:a/b 5.0 ; note \"]\n :a/s \"x\\\\\\\"y\"}, [ ,:t/f] [:db/add 1 :a/b 007]]";
        let out = expand_str(
            tx,
            4,
            |id| Ok((id == ":t/f").then(|| "F".into())),
            |_, _| Ok(parsed("[{:x/y 5.0}]")),
        )
        .unwrap();
        assert!(
            out.contains("{:a/b 5.0 ; note \"]\n :a/s \"x\\\\\\\"y\"}"),
            "{out}"
        );
        assert!(out.contains("[:db/add 1 :a/b 007]"), "{out}");
        assert_eq!(
            parsed(&out),
            parsed(&tx.replace("[ ,:t/f]", "{:x/y 5.0}")),
            "{out}"
        );
    }

    #[test]
    fn expands_recursively_and_bounds_depth() {
        let lookup = |id: &str| -> Res<Option<String>> {
            Ok(match id {
                ":t/outer" => Some("OUTER".into()),
                ":t/inner" => Some("INNER".into()),
                ":t/loop" => Some("LOOP".into()),
                _ => None,
            })
        };
        let call = |source: &str, _: &[edn::Value]| {
            Ok(parsed(match source {
                "OUTER" => "[[:t/inner] {:x/y 1}]",
                "INNER" => "([:db/add 1 :x/y 2])", // a list result is accepted
                _ => "[[:t/loop]]",
            }))
        };
        let out = expand_str("[[:t/outer] [:t/none 1]]", 4, lookup, call).unwrap();
        assert_eq!(
            parsed(&out),
            parsed("[[:db/add 1 :x/y 2] {:x/y 1} [:t/none 1]]")
        );
        let err = expand_str("[[:t/loop]]", 3, lookup, call).unwrap_err();
        assert!(err.contains("txfn-depth"), "{err}");
    }

    #[test]
    fn rejects_non_vector_results() {
        let err = expand_str(
            "[[:t/f]]",
            4,
            |_| Ok(Some("F".into())),
            |_, _| Ok(edn::Value::Integer(42)),
        )
        .unwrap_err();
        assert!(err.contains("txfn-result"), "{err}");
    }
}
