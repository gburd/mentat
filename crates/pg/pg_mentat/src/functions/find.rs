//! The `:find`, `:with`, `:order` and `:limit` of a query, over its compiled
//! `:where`:
//!
//! ```sql
//! SELECT <the :find> FROM (<the set of tuples>) AS q GROUP BY .. ORDER BY .. LIMIT ..
//! ```
//!
//! A tuple holds the variables of `:find`, `:with` and `:order` in their own
//! SQL types, so it is de-duplicated, sorted and aggregated as values, and a
//! result column says how to read it back ([`Column`]).

use crate::cache::SchemaCache;
use crate::functions::compile::{Body, Compiler, PG_EPOCH};
use crate::functions::term::{ColTy, Term};
use crate::functions::value::{Error, Scalar, Ty};
use edn::query::{
    Aggregate, Direction, Element, FindSpec, FnArg, ParsedQuery, Pattern, PatternNonValuePlace,
    PatternValuePlace, Pull, WhereClause,
};
use pgrx::datum::TimestampWithTimeZone;
use pgrx::spi::SpiHeapTupleData;
use std::collections::HashSet;

/// How a result column is read.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Column {
    /// A column of this type.
    Native(Ty),
    /// [`Scalar::decode`]'s text.
    Encoded,
    /// An array of [`Scalar::decode`]'s text.
    List,
    /// An entity to pull with this pattern.
    Pull(String),
}

/// A result value.
pub(crate) enum Cell {
    Null,
    One(Scalar),
    List(Vec<Scalar>),
}

impl Column {
    pub(crate) fn read(&self, row: &SpiHeapTupleData<'_>, i: usize) -> Result<Cell, Error> {
        let value = match self {
            Column::Encoded => match row.get::<String>(i)? {
                Some(s) => Some(Scalar::decode(&s)?),
                None => None,
            },
            Column::List => {
                let items = row.get::<Vec<Option<String>>>(i)?.unwrap_or_default();
                let items = items.iter().flatten().map(|s| Scalar::decode(s));
                return Ok(Cell::List(items.collect::<Result<_, _>>()?));
            }
            Column::Pull(_) | Column::Native(Ty::Ref) => row.get(i)?.map(Scalar::Ref),
            Column::Native(Ty::Long) => row.get(i)?.map(Scalar::Long),
            Column::Native(Ty::Bool) => row.get(i)?.map(Scalar::Bool),
            Column::Native(Ty::Double) => row.get(i)?.map(Scalar::Double),
            Column::Native(Ty::Instant) => row
                .get::<TimestampWithTimeZone>(i)?
                .map(|t| Scalar::Instant(t.into_inner().saturating_add(PG_EPOCH))),
            Column::Native(Ty::Str) => row.get(i)?.map(Scalar::Str),
            Column::Native(Ty::Kw) => row.get(i)?.map(Scalar::Kw),
            Column::Native(Ty::Uuid) => row
                .get::<pgrx::Uuid>(i)?
                .map(|u| Scalar::Uuid(uuid::Uuid::from_bytes(*u.as_bytes()))),
            Column::Native(Ty::Bytes) => row.get(i)?.map(Scalar::Bytes),
        };
        Ok(value.map_or(Cell::Null, Cell::One))
    }
}

/// What the query's `:limit` / `:offset`, or its options, ask for.
#[derive(Clone, Copy, Default)]
pub(crate) struct Window {
    pub(crate) limit: Option<i64>,
    pub(crate) offset: Option<i64>,
}

pub(crate) struct Found {
    pub(crate) sql: String,
    pub(crate) columns: Vec<Column>,
    /// The query itself says how many rows it wants.
    pub(crate) limited: bool,
}

/// An element of the `:find` as the user wrote it: its column's name.
pub(crate) fn element_name(e: &Element) -> String {
    match e {
        Element::Aggregate(a) => {
            let args: String = a.args.iter().map(|x| format!(" {x}")).collect();
            format!("({}{args})", a.func)
        }
        e => e.to_string(),
    }
}

pub(crate) fn has_aggregates(spec: &FindSpec) -> bool {
    spec.columns().any(|e| matches!(e, Element::Aggregate(_)))
}

/// The variables of a tuple, each once.
#[derive(Default)]
struct Tuple(Vec<String>);

impl Tuple {
    fn index(&mut self, var: &str) -> usize {
        self.0.iter().position(|v| v == var).unwrap_or_else(|| {
            self.0.push(var.to_string());
            self.0.len() - 1
        })
    }
}

/// The aggregate's variable, and `n` of `(min n ?x)`.
fn aggregate_args(a: &Aggregate) -> Result<(Option<i64>, &str), Error> {
    match a.args.as_slice() {
        [FnArg::Variable(v)] => Ok((None, v.as_str())),
        [FnArg::EntidOrInteger(n), FnArg::Variable(v)] if *n > 0 => Ok((Some(*n), v.as_str())),
        // What the parser can't read as a pull pattern comes here.
        _ if a.func.0 .0 == "pull" => Err(":db.error/invalid-pull This pull pattern is not \
             supported in :find. It can have attributes, *, reverse attributes, {:ref [...]} and \
             :attr :as :name. For others, find the ids and give them to mentat_pull_many."
            .into()),
        _ => Err(format!(
            ":db.error/aggregate-args {} takes one variable, and min, max and sample a count \
             before it: ({} ?x) or (min 5 ?x).",
            element_name(&Element::Aggregate(a.clone())),
            a.func
        )
        .into()),
    }
}

/// Whether `a` is SQL's own min or max for a column of type `ty`.
fn is_extreme(a: &Aggregate, ty: ColTy) -> bool {
    let sql_has_it = match ty {
        ColTy::One(t) => !matches!(t, Ty::Uuid | Ty::Bytes),
        ColTy::Number => true,
        ColTy::Any => false,
    };
    matches!(a.func.0 .0.as_str(), "min" | "max") && sql_has_it
}

/// The SQL of a query with these alternatives of its `:where`.
pub(crate) fn find(
    c: &mut Compiler<'_>,
    parsed: &ParsedQuery,
    alternatives: &[(Vec<WhereClause>, Body)],
    window: Window,
) -> Result<Found, Error> {
    let spec = &parsed.find_spec;
    let aggregated = has_aggregates(spec);
    let mut tuple = Tuple::default();
    for e in spec.columns() {
        match e {
            Element::Variable(v) => tuple.index(v.as_str()),
            Element::Pull(p) => tuple.index(p.var.as_str()),
            Element::Aggregate(a) => tuple.index(aggregate_args(a)?.1),
            Element::Corresponding(v) => {
                return Err(format!(
                    ":db.error/unsupported-find (the {v}) is not supported in PostgreSQL. Order \
                     by the variable instead and take the first row: :order (desc {v}) :limit 1."
                )
                .into())
            }
        };
    }
    let found = tuple.0.len();
    for v in &parsed.with {
        tuple.index(v.as_str());
    }
    let order = parsed.order.as_deref().unwrap_or_default();
    for o in order {
        let v = o.1.as_str();
        let plain = |e: &Element| matches!(e, Element::Variable(f) if f.as_str() == v);
        if aggregated && !spec.columns().any(plain) {
            return Err(format!(
                ":db.error/invalid-order :order variable {v} is not in :find. A query with \
                 aggregates can be ordered by its plain :find variables."
            )
            .into());
        }
        tuple.index(v);
    }

    // The tuples of each alternative, then one type for each column.
    let mut tuples = Vec::with_capacity(alternatives.len());
    for (_, body) in alternatives {
        let mut terms = Vec::with_capacity(tuple.0.len());
        for (i, v) in tuple.0.iter().enumerate() {
            let term = c.term(body, v)?.ok_or_else(|| -> Error {
                let place = if i < found {
                    ":find"
                } else {
                    ":with or :order"
                };
                format!(
                    ":db.error/unbound-variable {place} variable {v} is not bound by any :where \
                     clause or :in input. In an or, every branch has to bind it."
                )
                .into()
            })?;
            terms.push(term);
        }
        tuples.push(terms);
    }
    for (i, v) in tuple.0.iter().enumerate() {
        if let Some(term) = c.given_term(v, alternatives)? {
            for terms in &mut tuples {
                terms[i] = term.clone();
            }
        }
    }
    let types: Vec<ColTy> = (0..tuple.0.len())
        .map(|i| {
            tuples
                .iter()
                .map(|terms| terms[i].ty())
                .reduce(ColTy::merge)
                .unwrap_or(ColTy::Any)
        })
        .collect();

    // A single value or tuple is the first row, repeated or not.
    let first_only = spec.is_unit_limited() && !aggregated;
    // Repeated tuples change neither a group nor its smallest and largest
    // value, and without a DISTINCT below it a min ends at the first entry of
    // an index. (A count-distinct over a join that repeats its values often is
    // faster with one.)
    let extremes_only = aggregated
        && spec.columns().all(|e| match e {
            Element::Aggregate(a) => match aggregate_args(a) {
                Ok((None, var)) => is_extreme(a, types[tuple.index(var)]),
                _ => false,
            },
            _ => true,
        });
    let set = match alternatives {
        _ if first_only && window.offset.is_none() => true,
        _ if extremes_only => true,
        [(clauses, body)] => is_key(c, clauses, body, &tuple.0),
        _ => false,
    };
    let select = if set { "SELECT" } else { "SELECT DISTINCT" };
    let arms: Vec<String> = tuples
        .iter()
        .zip(alternatives)
        .map(|(terms, (_, body))| {
            let columns: Vec<String> = terms
                .iter()
                .zip(&types)
                .enumerate()
                .flat_map(|(i, (term, ty))| {
                    let names = ty.columns().into_iter();
                    let values = term.columns(*ty).into_iter();
                    names
                        .zip(values)
                        .map(move |(n, x)| format!("{x} AS c{i}_{n}"))
                })
                .collect();
            format!("{select} {}{}", columns.join(", "), body.tail())
        })
        .collect();
    let arms = arms.join(if set { " UNION ALL " } else { " UNION " });

    let at = |var: &str| {
        let i = tuple.0.iter().position(|v| v == var).unwrap_or(0);
        (i, Term::at(&format!("q.c{i}_"), types[i]))
    };
    let mut outputs = Vec::new();
    let mut columns = Vec::new();
    let mut groups = Vec::new();
    let mut nullable = false;
    for e in spec.columns() {
        let (sql, column, group) = match e {
            Element::Aggregate(a) => {
                let (n, var) = aggregate_args(a)?;
                let x = at(var).1;
                let possible = alternatives.iter().any(|(_, body)| !body.is_empty());
                if let (true, Some(error)) = (possible, not_numbers(a, var, &x)) {
                    return Err(error);
                }
                let (sql, column) = aggregate(a, n, &x)?;
                nullable |= !matches!(a.func.0 .0.as_str(), "count" | "count-distinct");
                (sql, column, None)
            }
            Element::Pull(p) => {
                let (i, term) = at(p.var.as_str());
                let entity = match &term {
                    Term::One(x, Ty::Ref | Ty::Long) => x.clone(),
                    Term::One(_, t) => {
                        return Err(format!(
                            ":db.error/fn-arg pull takes an entity; {} is a {}.",
                            p.var,
                            t.name()
                        )
                        .into())
                    }
                    term => term.as_ty(Ty::Ref),
                };
                (entity, Column::Pull(pull_pattern(p)), Some(i))
            }
            e => {
                let var = element_name(e);
                let (i, term) = at(&var);
                match &term {
                    Term::One(x, t) => (x.clone(), Column::Native(*t), Some(i)),
                    term => (term.encoded(), Column::Encoded, Some(i)),
                }
            }
        };
        outputs.push(sql);
        columns.push(column);
        groups.extend(group);
    }
    let mut sql = format!(
        "{}SELECT {} FROM ({arms}) AS q",
        c.with_clause(),
        outputs.join(", ")
    );
    if aggregated {
        let mut seen = HashSet::new();
        let groups: Vec<String> = groups
            .into_iter()
            .filter(|i| seen.insert(*i))
            .flat_map(|i| {
                let names = types[i].columns().into_iter();
                names.map(move |n| format!("q.c{i}_{n}"))
            })
            .collect();
        if !groups.is_empty() {
            sql.push_str(&format!(" GROUP BY {}", groups.join(", ")));
        } else if nullable {
            // SQL has one row for no input. The aggregate of nothing is nil,
            // so the :find has none; a count of nothing is 0.
            sql.push_str(&if extremes_only {
                // With a COUNT, PostgreSQL would not read a min from an index.
                format!(" HAVING {} IS NOT NULL", outputs[0])
            } else {
                " HAVING pg_catalog.count(*) > 0".to_string()
            });
        }
    }

    let mut keys: Vec<String> = Vec::new();
    for o in order {
        let direction = match o.0 {
            Direction::Ascending => "ASC",
            Direction::Descending => "DESC",
        };
        let terms = at(o.1.as_str()).1.sort_keys();
        keys.extend(terms.into_iter().map(|k| format!("{k} {direction}")));
    }
    if order.is_empty() && !aggregated {
        if let Some((var, direction)) = best_first(spec, alternatives) {
            let terms = at(var).1.sort_keys();
            keys.extend(terms.into_iter().map(|k| format!("{k} {direction}")));
        }
    }
    if !keys.is_empty() {
        sql.push_str(&format!(" ORDER BY {}", keys.join(", ")));
    }
    let limit = match (spec.is_unit_limited(), window.limit) {
        (true, Some(n)) => Some(n.min(1)),
        (true, None) => Some(1),
        (false, n) => n,
    };
    if let Some(n) = limit {
        sql.push_str(&format!(" LIMIT {n}"));
    }
    if let Some(n) = window.offset {
        sql.push_str(&format!(" OFFSET {n}"));
    }
    Ok(Found {
        sql,
        columns,
        limited: limit.is_some(),
    })
}

/// The pattern of a find-pull as EDN.
fn pull_pattern(p: &Pull) -> String {
    let specs: Vec<String> = p.patterns.iter().map(ToString::to_string).collect();
    format!("[{}]", specs.join(" "))
}

/// Without an `:order`, a search's results come best match first, if the
/// `:find` has the score.
fn best_first<'b>(
    spec: &FindSpec,
    alternatives: &'b [(Vec<WhereClause>, Body)],
) -> Option<(&'b str, &'static str)> {
    let (first, rest) = alternatives.split_first()?;
    let (var, direction) = first.1.score.as_ref()?;
    let wanted = |e: &Element| matches!(e, Element::Variable(v) if v.as_str() == var);
    let same = rest.iter().all(|(_, b)| b.score == first.1.score);
    (same && spec.columns().any(wanted)).then_some((var.as_str(), *direction))
}

/// The error of a sum or avg of `x`, the value of `var`, if it is no number.
fn not_numbers(a: &Aggregate, var: &str, x: &Term) -> Option<Error> {
    let name = a.func.0 .0.as_str();
    match x {
        Term::One(_, t) if matches!(name, "sum" | "avg") && !t.is_number() => Some(
            format!(
                ":db.error/aggregate-type {name} takes numbers; {var} is a {}.",
                t.name()
            )
            .into(),
        ),
        _ => None,
    }
}

/// An aggregate over the tuples of a group, whose rows are all different.
fn aggregate(a: &Aggregate, n: Option<i64>, x: &Term) -> Result<(String, Column), Error> {
    let name = a.func.0 .0.as_str();
    let double = |sql: String| (sql, Column::Native(Ty::Double));
    let sorted = |direction: &str| {
        let keys: Vec<String> = x
            .sort_keys()
            .into_iter()
            .map(|k| format!("{k} {direction}"))
            .collect();
        format!(
            "pg_catalog.array_agg({} ORDER BY {})",
            x.encoded(),
            keys.join(", ")
        )
    };
    Ok(match (name, n, x) {
        ("count", None, _) => ("pg_catalog.count(*)".to_string(), Column::Native(Ty::Long)),
        ("count-distinct", None, Term::One(x, _)) => {
            (format!("pg_catalog.count(DISTINCT {x})"), Column::Native(Ty::Long))
        }
        ("count-distinct", None, x) => (
            format!("pg_catalog.count(DISTINCT {})", x.encoded()),
            Column::Native(Ty::Long),
        ),
        ("distinct", None, x) => (format!("pg_catalog.array_agg(DISTINCT {})", x.encoded()), Column::List),
        // A sum of longs can be too large for one: 'n' is read as either.
        ("sum", None, Term::One(x, Ty::Long | Ty::Ref)) => {
            (format!("'n' || pg_catalog.sum({x})::pg_catalog.text"), Column::Encoded)
        }
        ("avg", None, Term::One(x, Ty::Long | Ty::Ref)) => {
            double(format!("pg_catalog.avg({x})::DOUBLE PRECISION"))
        }
        // The sum of values of any type adds up the numbers. It is a long
        // unless a double is among them.
        ("sum", None, Term::Mixed { number: false, .. }) => {
            let total = Term::One(format!("pg_catalog.sum({})", x.number()), Ty::Double);
            (
                format!(
                    "CASE WHEN pg_catalog.bool_or({} IS NOT NULL) THEN {} ELSE 'n' || pg_catalog.sum({})::pg_catalog.text END",
                    x.as_ty(Ty::Double),
                    total.encoded(),
                    x.as_ty(Ty::Long)
                ),
                Column::Encoded,
            )
        }
        ("sum" | "avg", None, x) => double(format!("pg_catalog.{name}({})", x.number())),
        ("min" | "max", None, Term::Mixed { number: true, .. }) => {
            double(format!("pg_catalog.{name}({})", x.number()))
        }
        ("min", None, Term::One(x, Ty::Bool)) => {
            (format!("pg_catalog.bool_and({x})"), Column::Native(Ty::Bool))
        }
        ("max", None, Term::One(x, Ty::Bool)) => {
            (format!("pg_catalog.bool_or({x})"), Column::Native(Ty::Bool))
        }
        // PostgreSQL has no min and max of these two in every version.
        ("min" | "max", None, Term::One(x, t)) if !matches!(t, Ty::Uuid | Ty::Bytes) => {
            (format!("pg_catalog.{name}({x})"), Column::Native(*t))
        }
        ("min", None, _) => (format!("({})[1]", sorted("ASC")), Column::Encoded),
        ("max", None, _) => (format!("({})[1]", sorted("DESC")), Column::Encoded),
        ("min", Some(n), _) => (format!("({})[1:{n}]", sorted("ASC")), Column::List),
        ("max", Some(n), _) => (format!("({})[1:{n}]", sorted("DESC")), Column::List),
        ("sample", Some(n), x) => (
            format!(
                "ARRAY(SELECT s FROM pg_catalog.unnest(pg_catalog.array_agg(DISTINCT {})) AS s ORDER BY pg_catalog.random() \
                 LIMIT {n})",
                x.encoded()
            ),
            Column::List,
        ),
        _ => {
            return Err(format!(
                ":db.error/unsupported-aggregate Unsupported aggregate {}. Supported \
                 aggregates: (count ?x), (count-distinct ?x), (distinct ?x), (sum ?x), \
                 (avg ?x), (min ?x), (max ?x), (min n ?x), (max n ?x), (sample n ?x).",
                element_name(&Element::Aggregate(a.clone()))
            )
            .into())
        }
    })
}

/// Whether every row of the join is a different tuple already, so that
/// nothing has to be de-duplicated.
///
/// The current state has one row per (entity, attribute, value).  Starting
/// from the tuple's variables, a pattern's row is determined, and with it all
/// of the pattern's variables, when its entity is known and its attribute
/// has cardinality one, when its value is known and its attribute is unique,
/// or when entity, attribute and value are known.  The tuple is a key if this
/// reaches every pattern.
fn is_key(c: &Compiler<'_>, clauses: &[WhereClause], body: &Body, tuple: &[String]) -> bool {
    let patterns: Vec<&Pattern> = clauses
        .iter()
        .filter_map(|c| match c {
            WhereClause::Pattern(p) => Some(p),
            _ => None,
        })
        .collect();
    let reads_log = c.temporal.as_of.is_some()
        || c.temporal.history
        || patterns
            .iter()
            .any(|p| p.added != PatternNonValuePlace::Placeholder);
    if reads_log || body.multiplies {
        return false;
    }
    let cache: &SchemaCache = c.cache();
    let mut known: HashSet<&str> = tuple.iter().map(String::as_str).collect();
    let mut open = patterns;
    loop {
        let before = open.len();
        let mut rest = Vec::new();
        for p in open {
            let place = |x: &PatternNonValuePlace| match x {
                PatternNonValuePlace::Variable(v) => {
                    known.contains(v.as_str()) || body.is_given(v.as_str())
                }
                PatternNonValuePlace::Placeholder => false,
                _ => true,
            };
            let info = match &p.attribute {
                PatternNonValuePlace::Ident(k) => cache.get_attribute_by_ident(&k.to_string()),
                PatternNonValuePlace::Entid(n) => cache.get_attribute(*n),
                _ => None,
            };
            let (e, a) = (place(&p.entity), place(&p.attribute));
            let v = match &p.value {
                PatternValuePlace::Variable(v) => {
                    known.contains(v.as_str()) || body.is_given(v.as_str())
                }
                PatternValuePlace::Placeholder => false,
                _ => true,
            };
            let one = info.as_ref().is_some_and(|i| i.cardinality == "one");
            let unique = info.as_ref().is_some_and(|i| i.unique_constraint.is_some());
            if (e && one) || (v && unique) || (e && a && v) {
                for x in [&p.entity, &p.attribute, &p.tx] {
                    if let PatternNonValuePlace::Variable(v) = x {
                        known.insert(v.as_str());
                    }
                }
                if let PatternValuePlace::Variable(v) = &p.value {
                    known.insert(v.as_str());
                }
            } else {
                rest.push(p);
            }
        }
        if rest.is_empty() {
            return true;
        }
        if rest.len() == before {
            return false;
        }
        open = rest;
    }
}
