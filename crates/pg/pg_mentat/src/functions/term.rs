//! SQL for the value a variable is bound to.
//!
//! A [`Term`] knows its type, or that it has none; everything that reads a
//! value (a join, a comparison, an aggregate, a result column) is built from
//! it, so no SQL text is ever searched for a variable's name.

use crate::functions::value::Ty;
use crate::types::instant::sql_micros_from_instant;

/// The type of a column that holds a variable's values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ColTy {
    One(Ty),
    /// Longs and doubles.
    Number,
    /// Values of any type.
    Any,
}

impl ColTy {
    /// The type of a variable that is `self` in one alternative (an `or` arm,
    /// a rule clause) and `other` in another.
    pub(crate) fn merge(self, other: ColTy) -> ColTy {
        let number = |t: ColTy| {
            matches!(
                t,
                ColTy::Number | ColTy::One(Ty::Long) | ColTy::One(Ty::Double)
            )
        };
        match (self, other) {
            (a, b) if a == b => a,
            (a, b) if number(a) && number(b) => ColTy::Number,
            _ => ColTy::Any,
        }
    }

    /// The SQL columns that hold it: the one of its type, or the type tag and
    /// one column per type.
    pub(crate) fn columns(self) -> Vec<&'static str> {
        match self {
            ColTy::One(t) => vec![t.col()],
            _ => std::iter::once(TAG)
                .chain(Ty::ALL.into_iter().map(Ty::col))
                .collect(),
        }
    }
}

/// The type tag column of a mixed value.
pub(crate) const TAG: &str = "value_type_tag";

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Term {
    /// An SQL expression of this type.
    One(String, Ty),
    /// A value of any type, or any number if `number`: the columns
    /// `<prefix>value_type_tag`, `<prefix>v_long`, ... The column of its type
    /// is set and the others are NULL.
    Mixed { prefix: String, number: bool },
}

impl Term {
    /// The term whose [`ColTy::columns`] are named `<prefix><column>`.
    pub(crate) fn at(prefix: &str, ty: ColTy) -> Term {
        match ty {
            ColTy::One(t) => Term::One(format!("{prefix}{}", t.col()), t),
            _ => Term::Mixed {
                prefix: prefix.to_string(),
                number: ty == ColTy::Number,
            },
        }
    }

    pub(crate) fn ty(&self) -> ColTy {
        match self {
            Term::One(_, t) => ColTy::One(*t),
            Term::Mixed { number: true, .. } => ColTy::Number,
            Term::Mixed { .. } => ColTy::Any,
        }
    }

    /// The value if it has type `ty`, else NULL.
    pub(crate) fn as_ty(&self, ty: Ty) -> String {
        match self {
            Term::One(x, t) if *t == ty => x.clone(),
            Term::One(..) => format!("NULL::{}", ty.sql()),
            Term::Mixed { prefix, .. } => format!("{prefix}{}", ty.col()),
        }
    }

    /// The value as the columns of a `ty` column ([`ColTy::columns`]).
    pub(crate) fn columns(&self, ty: ColTy) -> Vec<String> {
        if let ColTy::One(t) = ty {
            return vec![self.as_ty(t)];
        }
        let tag = match self {
            Term::One(_, t) => format!("{}::SMALLINT", t.tag()),
            Term::Mixed { prefix, .. } => format!("{prefix}{TAG}"),
        };
        std::iter::once(tag)
            .chain(Ty::ALL.into_iter().map(|t| self.as_ty(t)))
            .collect()
    }

    /// The columns of a `ty` column, all NULL.
    pub(crate) fn null_columns(ty: ColTy) -> Vec<String> {
        ty.columns()
            .into_iter()
            .map(|c| {
                let t = Ty::ALL.into_iter().find(|t| t.col() == c);
                format!("NULL::{}", t.map_or("SMALLINT", Ty::sql))
            })
            .collect()
    }

    /// The value as text that keeps its type: what [`Scalar::decode`] reads.
    ///
    /// [`Scalar::decode`]: crate::functions::value::Scalar::decode
    pub(crate) fn encoded(&self) -> String {
        match self {
            Term::One(x, t) => encode(x, *t),
            Term::Mixed { prefix, .. } => {
                let arms: String = Ty::ALL
                    .into_iter()
                    .map(|t| format!(" WHEN {} THEN {}", t.tag(), encode(&self.as_ty(t), t)))
                    .collect();
                format!("CASE {prefix}{TAG}{arms} END")
            }
        }
    }

    /// A long or a double, as a double. NULL for any other value.
    pub(crate) fn number(&self) -> String {
        match self {
            Term::One(x, t) if t.is_number() => format!("({x})::DOUBLE PRECISION"),
            _ => format!(
                "COALESCE({}::DOUBLE PRECISION, {})",
                self.as_ty(Ty::Long),
                self.as_ty(Ty::Double)
            ),
        }
    }

    /// The expressions to sort by. Values of several types sort by type,
    /// with longs and doubles as one.
    pub(crate) fn sort_keys(&self) -> Vec<String> {
        match self {
            Term::One(x, _) => vec![x.clone()],
            // Longs above 2^53 can be equal as doubles.
            Term::Mixed { number: true, .. } => vec![self.number(), self.as_ty(Ty::Long)],
            Term::Mixed { prefix, .. } => {
                let mut keys = vec![
                    format!(
                        "CASE WHEN {prefix}{TAG} IN ({}, {}) THEN -1 ELSE {prefix}{TAG} END",
                        Ty::Long.tag(),
                        Ty::Double.tag()
                    ),
                    self.number(),
                ];
                keys.extend(Ty::ALL.into_iter().map(|t| self.as_ty(t)));
                keys
            }
        }
    }

    /// The condition that two places hold the same value: of one type, and
    /// equal. 5 and 5.0 are two values.
    pub(crate) fn same(&self, other: &Term) -> String {
        match (self, other) {
            (Term::One(x, s), Term::One(y, t)) if s == t => format!("{x} = {y}"),
            (Term::One(..), Term::One(..)) => FALSE.to_string(),
            (Term::One(x, t), m) | (m, Term::One(x, t)) => format!("{} = {x}", m.as_ty(*t)),
            (Term::Mixed { prefix: p, .. }, Term::Mixed { prefix: q, .. }) => {
                let columns: String = Ty::ALL
                    .into_iter()
                    .map(|t| format!(" AND {p}{c} IS NOT DISTINCT FROM {q}{c}", c = t.col()))
                    .collect();
                format!("{p}{TAG} = {q}{TAG}{columns}")
            }
        }
    }

    /// The comparison `self op other` of a predicate. Numbers compare by
    /// value whatever their types; values of kinds that don't compare satisfy
    /// no predicate, `!=` included.
    pub(crate) fn compare(&self, op: &str, other: &Term) -> String {
        match (self, other) {
            (Term::One(x, s), Term::One(y, t)) => {
                let text = |t: &Ty| matches!(t, Ty::Str | Ty::Kw);
                if s == t || (text(s) && text(t)) {
                    format!("({x} {op} {y})")
                } else if s.is_number() && t.is_number() {
                    // PostgreSQL has no operator for a long with a double.
                    // Without the casts, one that anyone made in a schema on
                    // the search path would be used.
                    match (s, t) {
                        (Ty::Double, _) => format!("({x} {op} ({y})::DOUBLE PRECISION)"),
                        (_, Ty::Double) => format!("(({x})::DOUBLE PRECISION {op} {y})"),
                        _ => format!("({x} {op} {y})"),
                    }
                } else {
                    FALSE.to_string()
                }
            }
            (m, Term::One(y, t)) => m.compare_mixed(*t, y, &|l, r| format!("{l} {op} {r}"), op),
            (Term::One(x, t), m) => m.compare_mixed(*t, x, &|l, r| format!("{r} {op} {l}"), op),
            (a, b) => {
                let (la, lb) = (a.as_ty(Ty::Long), b.as_ty(Ty::Long));
                let numbers = format!("{la} {op} {lb}, {} {op} {}", a.number(), b.number());
                if a.ty() == ColTy::Number && b.ty() == ColTy::Number {
                    return format!("COALESCE({numbers})");
                }
                let texts = format!("{} {op} {}", a.text(), b.text());
                let others: String = Ty::ALL
                    .into_iter()
                    .filter(|t| !matches!(t, Ty::Long | Ty::Double | Ty::Str | Ty::Kw))
                    .map(|t| format!(", {} {op} {}", a.as_ty(t), b.as_ty(t)))
                    .collect();
                format!("COALESCE({numbers}, {texts}{others})")
            }
        }
    }

    /// The text of a string or a keyword. NULL for any other value.
    fn text(&self) -> String {
        format!("COALESCE({}, {})", self.as_ty(Ty::Str), self.as_ty(Ty::Kw))
    }

    /// A mixed value compared with `x` of type `t`. A long compares with a
    /// long as one, so no bits are lost above 2^53.
    fn compare_mixed(
        &self,
        t: Ty,
        x: &str,
        cmp: &dyn Fn(&str, &str) -> String,
        op: &str,
    ) -> String {
        let longs = |t: Ty| t == Ty::Long || (t == Ty::Ref && !matches!(op, "=" | "!="));
        match t {
            t if longs(t) => format!(
                "COALESCE({}, {})",
                cmp(&self.as_ty(Ty::Long), x),
                cmp(&self.as_ty(Ty::Double), &format!("({x})::DOUBLE PRECISION"))
            ),
            Ty::Double => format!("({})", cmp(&self.number(), x)),
            Ty::Str | Ty::Kw => format!("({})", cmp(&self.text(), x)),
            _ => format!("({})", cmp(&self.as_ty(t), x)),
        }
    }
}

/// The condition nothing satisfies.
pub(crate) const FALSE: &str = "FALSE";

/// `x` of type `t` as its type's letter and its value. A double is written as
/// its bits, so it is exact whatever extra_float_digits is.
fn encode(x: &str, t: Ty) -> String {
    let body = match t {
        Ty::Str | Ty::Kw => x.to_string(),
        Ty::Double => format!("('x' || pg_catalog.encode(pg_catalog.float8send({x}), 'hex'))::bit(64)::bigint::pg_catalog.text"),
        Ty::Instant => format!("{}::pg_catalog.text", sql_micros_from_instant(x)),
        Ty::Bytes => format!("pg_catalog.encode({x}, 'hex')"),
        _ => format!("({x})::pg_catalog.text"),
    };
    format!("'{}' || {body}", t.letter())
}
