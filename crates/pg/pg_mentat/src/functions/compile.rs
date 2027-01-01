//! Datalog to SQL.
//!
//! One function, [`Compiler::body`], compiles every conjunction of clauses:
//! the query's own, a `not`'s and a rule clause's.  A [`Body`] maps each
//! variable to the [`Term`] it is bound to, and all bodies share one
//! parameter list and one alias counter, so SQL text is only ever put
//! together, never edited.  [`Compiler::alternatives`] takes most `or`s out
//! before that.

use crate::cache::{AttributeInfo, SchemaCache};
use crate::functions::limits::{Reads, StoreTable};
use crate::functions::query::TemporalOption;
use crate::functions::scope::{branch, shown, Joins};
use crate::functions::term::{ColTy, Term, FALSE, TAG};
use crate::functions::value::{Error, Lit, Scalar, Ty};
use crate::types::instant::sql_micros_from_instant;
use edn::query::{
    Binding, FnArg, NonIntegerConstant, NotJoin, OrJoin, ParsedQuery, Pattern,
    PatternNonValuePlace, PatternValuePlace, Predicate, Rule, RuleClause, RuleInvocation, SrcVar,
    TypeAnnotation, UnifyVars, Variable, VariableOrPlaceholder, WhereClause, WhereFn,
};
use pgrx::datum::{DatumWithOid, TimestampWithTimeZone};
use serde_json::Value as Json;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Microseconds from 1970 to PostgreSQL's epoch, 2000-01-01.
pub(crate) const PG_EPOCH: i64 = 946_684_800_000_000;

/// A rule's SQL is put in the place of its calls, until these copies have added
/// this many parts to the statement ([`Compiler::grow`]).
const MAX_INLINED: usize = 128;

/// A function's value is computed once if it would else be an expression of
/// more columns than this.
const MAX_EXPRESSION: usize = 64;

/// PostgreSQL's default join_collapse_limit: it puts no more tables than this in
/// the best order together.
const JOIN_COLLAPSE_LIMIT: usize = 8;

/// The statement's parameters.
#[derive(Default)]
pub(crate) struct Params(pub(crate) Vec<DatumWithOid<'static>>);

impl Params {
    /// Add a parameter; returns its placeholder.
    pub(crate) fn bind(&mut self, value: impl Into<DatumWithOid<'static>>) -> String {
        self.0.push(value.into());
        format!("${}", self.0.len())
    }

    /// `value` as a parameter of its own SQL type.
    pub(crate) fn scalar(&mut self, value: Scalar) -> String {
        match value {
            Scalar::Ref(n) | Scalar::Long(n) => self.bind(n),
            Scalar::Bool(b) => self.bind(b),
            Scalar::Double(f) => self.bind(f),
            Scalar::Instant(us) => self.bind(timestamp(us)),
            Scalar::Str(s) | Scalar::Kw(s) => self.bind(s),
            Scalar::Uuid(u) => self.bind(pgrx::Uuid::from_bytes(*u.as_bytes())),
            Scalar::Bytes(b) => self.bind(b),
        }
    }

    /// An array parameter of type `ty`[]; None is a NULL element.
    fn array(&mut self, ty: Ty, values: Vec<Option<Scalar>>) -> String {
        macro_rules! all {
            ($($variant:ident)|+ => $x:ident, $e:expr) => {
                values
                    .into_iter()
                    .map(|v| match v {
                        $(Some(Scalar::$variant($x)) => $e,)+
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            };
        }
        match ty {
            Ty::Ref | Ty::Long => self.bind(all!(Ref | Long => n, Some(n))),
            Ty::Bool => self.bind(all!(Bool => b, Some(b))),
            Ty::Double => self.bind(all!(Double => f, Some(f))),
            Ty::Instant => self.bind(all!(Instant => us, timestamp(us))),
            Ty::Str | Ty::Kw => self.bind(all!(Str | Kw => s, Some(s))),
            Ty::Uuid => self.bind(all!(Uuid => u, Some(pgrx::Uuid::from_bytes(*u.as_bytes())))),
            Ty::Bytes => self.bind(all!(Bytes => b, Some(b))),
        }
    }
}

/// None (NULL) for an instant PostgreSQL can't hold: no datom has it.
fn timestamp(us: i64) -> Option<TimestampWithTimeZone> {
    TimestampWithTimeZone::try_from(us.checked_sub(PG_EPOCH)?).ok()
}

/// Rows a query is given: a collection, tuple or relation of `:in` or
/// `ground`.  None is a `_`.
#[derive(Clone, Debug)]
pub(crate) struct Rows {
    pub(crate) vars: Vec<Option<String>>,
    pub(crate) rows: Vec<Vec<Lit>>,
}

/// The values of the query's `:in`.
#[derive(Default)]
pub(crate) struct Inputs {
    pub(crate) lits: HashMap<String, Lit>,
    pub(crate) rows: Vec<Rows>,
}

/// A value that the query or its inputs spell out, and the type it has in a place
/// that can hold values of any type.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Given {
    pub(crate) lit: Lit,
    ty: Ty,
}

impl From<Lit> for Given {
    fn from(lit: Lit) -> Given {
        let ty = lit.natural_type().unwrap_or(Ty::Str);
        Given { lit, ty }
    }
}

impl Inputs {
    /// Give `var` the value `lit`.
    pub(crate) fn give(&mut self, var: Option<String>, lit: Lit) {
        match var {
            Some(v) if !self.lits.contains_key(&v) => {
                self.lits.insert(v, lit);
            }
            // A second value: a row the first has to be equal to.
            Some(v) => self.rows.push(Rows {
                vars: vec![Some(v)],
                rows: vec![vec![lit]],
            }),
            None => {}
        }
    }
}

/// A compiled conjunction.
#[derive(Clone, Default)]
pub(crate) struct Body {
    pub(crate) from: Vec<String>,
    pub(crate) conds: Vec<String>,
    /// The SQL value of each bound variable.
    pub(crate) env: HashMap<String, Term>,
    /// The variables of `env` that only the query around this `not` has bound
    /// so far.
    pub(crate) foreign: HashSet<String>,
    /// Variables with one given value.  Each place such a variable is used in
    /// takes the value in its own type, so a variable may be here and in
    /// `env`.
    lits: HashMap<String, Given>,
    /// Some FROM item can repeat a combination of bindings.
    pub(crate) multiplies: bool,
    /// The variable bound to a search's score, and the order that puts the
    /// best match first.
    pub(crate) score: Option<(String, &'static str)>,
    /// Value variables read from a log table: attribute and table, for
    /// auto-index evidence.
    log_vars: HashMap<String, (i64, &'static str)>,
    /// A pattern has a constant or a given value, from which a join can start.
    anchored: bool,
    /// The error of a function that does not take the type of its argument.
    /// This body has no rows then; whether that is an error depends on the
    /// alternatives beside it ([`all_mistyped`]).
    pub(crate) mistyped: Option<String>,
}

impl Body {
    /// A conjunction that knows the given values of this one, and nothing else.
    pub(crate) fn given_only(&self) -> Body {
        Body {
            lits: self.lits.clone(),
            ..Body::default()
        }
    }

    /// Whether `var` has one given value.
    pub(crate) fn is_given(&self, var: &str) -> bool {
        self.lits.contains_key(var)
    }

    /// A function does not take the type of its argument.
    pub(crate) fn mistyped(&mut self, error: String) {
        self.conds.push(FALSE.to_string());
        self.mistyped.get_or_insert(error);
    }

    /// Whether it is known now that this has no rows.
    pub(crate) fn is_empty(&self) -> bool {
        self.conds.iter().any(|c| c == FALSE)
    }

    /// ` FROM .. WHERE ..`, or whichever of the two there is.
    pub(crate) fn tail(&self) -> String {
        let mut sql = String::new();
        if !self.from.is_empty() {
            sql.push_str(&format!(" FROM {}", self.from.join(", ")));
        }
        if !self.conds.is_empty() {
            sql.push_str(&format!(" WHERE {}", self.conds.join(" AND ")));
        }
        sql
    }
}

/// The error of the first of `bodies`, the alternatives of a clause list, if
/// each has one.  In one of several a variable may have a type that a function
/// does not take, as when an `or` binds it to a string or a long: there is no
/// match in that one.
pub(crate) fn all_mistyped<'b>(bodies: impl IntoIterator<Item = &'b Body>) -> Option<String> {
    let errors: Option<Vec<&String>> = bodies.into_iter().map(|b| b.mistyped.as_ref()).collect();
    errors?.first().map(|e| (*e).clone())
}

/// An argument of a predicate or function.
pub(crate) enum Operand {
    Term(Term),
    Lit(Given),
}

/// A rule's CTE and the types of its columns.
#[derive(Clone)]
struct RuleTable {
    cte: String,
    types: Vec<ColTy>,
    /// What one call adds to the statement ([`Compiler::grow`]).
    parts: usize,
    joins: Joins,
}

/// The rule whose clause is being compiled, for its call of itself.
struct SelfCall {
    name: String,
    alias: String,
    types: Vec<ColTy>,
}

pub(crate) struct Attr {
    pub(crate) entid: i64,
    pub(crate) ty: Ty,
    pub(crate) info: AttributeInfo,
}

/// Where a compilation can be taken back to.
struct Mark(usize, usize, usize, usize, usize, Joins);

pub(crate) struct Compiler<'q> {
    pub(crate) params: Params,
    pub(crate) temporal: &'q TemporalOption,
    /// The store's quoted schema and a dot.
    pub(crate) prefix: String,
    pub(crate) store_id: i64,
    pub(crate) store_name: String,
    /// The placeholders of the store id and of the query's basis.
    sid: String,
    as_of: Option<String>,
    since: Option<String>,
    cache: &'static SchemaCache,
    rules: &'q [Rule],
    /// The database sources that the query's `:in` declares.
    sources: BTreeSet<SrcVar>,
    /// The query's `:where`.
    clauses: &'q [WhereClause],
    tables: HashMap<String, RuleTable>,
    /// Rules being compiled, outermost first.
    stack: Vec<String>,
    self_call: Option<SelfCall>,
    ctes: Vec<String>,
    recursive: bool,
    aliases: usize,
    /// Numbers the names that `or-join` and `not-join` give to variables of
    /// their own.
    pub(crate) fresh: usize,
    /// Keep an `or` as one clause where possible.
    pub(crate) compact: bool,
    /// The size of the statement so far, and its limit ([`Compiler::grow`]).
    pub(crate) parts: usize,
    pub(crate) max_parts: usize,
    pub(crate) joins: Joins,
    /// The parts that copies of rules have added.
    inlined: usize,
    /// How many columns PostgreSQL reads for the value of a function, by its
    /// alias, once the expressions it is made of are put in.
    sizes: HashMap<String, usize>,
    range_uses: Vec<(i64, &'static str)>,
    typed_scans: usize,
    union_scans: usize,
    /// The tables of datoms the statement reads, without the schema, and how often.
    tables_read: std::cell::RefCell<BTreeMap<String, usize>>,
    /// For a table and a condition on it, whether PostgreSQL would expect far
    /// too few rows ([`StoreTable`]).
    unknown: std::cell::RefCell<HashMap<String, bool>>,
    /// Some alternative joins patterns none of which is anchored.
    unanchored: bool,
}

impl<'q> Compiler<'q> {
    pub(crate) fn new(
        prefix: &str,
        store_name: &str,
        store_id: i64,
        temporal: &'q TemporalOption,
        rules: &'q [Rule],
    ) -> Self {
        let mut params = Params::default();
        let sid = params.bind(store_id);
        let as_of = temporal.as_of.map(|t| params.bind(t));
        let since = temporal.since.map(|t| params.bind(t));
        Compiler {
            params,
            temporal,
            prefix: prefix.to_string(),
            store_id,
            store_name: store_name.to_string(),
            sid,
            as_of,
            since,
            cache: crate::cache::get_cache_for_store(store_name),
            rules,
            sources: BTreeSet::new(),
            clauses: &[],
            tables: HashMap::new(),
            stack: Vec::new(),
            self_call: None,
            ctes: Vec::new(),
            recursive: false,
            aliases: 0,
            fresh: 0,
            compact: false,
            parts: 0,
            max_parts: usize::MAX,
            joins: Joins::default(),
            inlined: 0,
            sizes: HashMap::new(),
            range_uses: Vec::new(),
            typed_scans: 0,
            union_scans: 0,
            tables_read: std::cell::RefCell::default(),
            unknown: std::cell::RefCell::default(),
            unanchored: false,
        }
    }

    /// The alternatives of the query's `:where`.  The rules come first: a
    /// rule does not see the query's inputs.
    pub(crate) fn query(
        &mut self,
        parsed: &'q ParsedQuery,
        inputs: Inputs,
    ) -> Result<Vec<(Vec<WhereClause>, Body)>, Error> {
        let clauses = &parsed.where_clauses;
        self.clauses = clauses;
        self.sources.clone_from(&parsed.in_sources);
        self.plan_size(parsed)?;
        for call in rule_calls(clauses) {
            self.rule(call)?;
        }
        let given = inputs.lits.into_iter();
        let start = Body {
            lits: given.map(|(var, lit)| (var, lit.into())).collect(),
            ..Body::default()
        };
        let mut out = Vec::new();
        for clauses in self.alternatives(clauses, &start.lits)? {
            let body = self.body(&clauses, &start, &inputs.rows)?;
            self.unanchored |= body.from.len() > 1 && !body.anchored;
            out.push((clauses, body));
        }
        match all_mistyped(out.iter().map(|(_, body)| body)) {
            Some(error) => Err(error.into()),
            None => Ok(out),
        }
    }

    /// `WITH ..`, if the query uses rules.
    pub(crate) fn with_clause(&self) -> String {
        match (self.ctes.is_empty(), self.recursive) {
            (true, _) => String::new(),
            (false, true) => format!("WITH RECURSIVE {} ", self.ctes.join(", ")),
            (false, false) => format!("WITH {} ", self.ctes.join(", ")),
        }
    }

    /// Whether `clauses` call a rule that is being compiled.
    pub(crate) fn calls_rule_in_progress(&self, clauses: &[WhereClause]) -> bool {
        rule_calls(clauses)
            .iter()
            .any(|r| self.stack.contains(&r.name.0))
    }

    /// The query's `:where`, which a rule does not see.
    fn clauses_in_scope(&self) -> &'q [WhereClause] {
        if self.stack.is_empty() {
            self.clauses
        } else {
            &[]
        }
    }

    /// The types of the columns of a rule that is compiled already.
    pub(crate) fn rule_types(&self, name: &str) -> Option<&[ColTy]> {
        self.tables.get(name).map(|t| t.types.as_slice())
    }

    pub(crate) fn cache(&self) -> &'static SchemaCache {
        self.cache
    }

    /// What the finished query reads, for [`Settings::apply`].
    ///
    /// [`Settings::apply`]: crate::functions::limits::Settings::apply
    pub(crate) fn reads(&self) -> Reads {
        Reads {
            schema: self
                .prefix
                .trim_end_matches('.')
                .trim_matches('"')
                .to_string(),
            tables: self.tables_read.borrow().clone(),
            as_of: self.as_of.is_some(),
            unanchored: self.unanchored,
            wide: self.joins.largest() > JOIN_COLLAPSE_LIMIT,
        }
    }

    /// Count what the finished query reads.
    pub(crate) fn record_statistics(&self) {
        for _ in 0..self.typed_scans {
            crate::monitoring::record_schema_aware_hit();
        }
        for _ in 0..self.union_scans {
            crate::monitoring::record_union_all_fallback();
        }
        if crate::auto_index::collecting() {
            for (attr, table) in &self.range_uses {
                crate::auto_index::record_range_use(self.store_id, *attr, table);
            }
        }
    }

    pub(crate) fn alias(&mut self, letter: char) -> String {
        self.aliases += 1;
        format!("{letter}{}", self.aliases)
    }

    fn mark(&self) -> Mark {
        Mark(
            self.params.0.len(),
            self.range_uses.len(),
            self.typed_scans,
            self.union_scans,
            self.parts,
            self.joins,
        )
    }

    fn reset(&mut self, mark: &Mark) {
        self.params.0.truncate(mark.0);
        self.range_uses.truncate(mark.1);
        self.typed_scans = mark.2;
        self.union_scans = mark.3;
        self.parts = mark.4;
        self.joins = mark.5;
    }

    // ------------------------------------------------------------------
    // The store
    // ------------------------------------------------------------------

    /// The attribute `ident` names; an error if there is none, wherever in
    /// the query it stands.
    pub(crate) fn attr(&self, ident: &str) -> Result<Attr, Error> {
        self.cache
            .resolve_ident(ident)
            .and_then(|entid| self.attr_by_id(entid))
            .ok_or_else(|| {
                format!(
                    ":db.error/unknown-attribute Attribute {ident} is not registered in the \
                     schema. Define it with a :db/ident schema assertion before querying it."
                )
                .into()
            })
    }

    fn attr_by_id(&self, entid: i64) -> Option<Attr> {
        let info = self.cache.get_attribute(entid)?;
        let ty = Ty::from_name(&info.value_type)?;
        Some(Attr { entid, ty, info })
    }

    /// The entity `lit` names: an entid, an ident or a lookup ref.
    fn entity(&self, lit: &Lit) -> Result<Option<i64>, Error> {
        let ident = |k: &str| self.cache.resolve_ident(k);
        Ok(match lit {
            Lit::Exact(Scalar::Ref(n) | Scalar::Long(n)) => Some(*n),
            Lit::Exact(Scalar::Kw(k)) => ident(&format!(":{k}")),
            Lit::Plain(Json::Number(n)) => n.as_i64(),
            Lit::Plain(Json::String(s)) if s.starts_with(':') => ident(s),
            Lit::Plain(Json::Array(pair)) => self.lookup_ref(pair)?,
            _ => None,
        })
    }

    /// The entity a lookup ref `[":person/email", "a@x"]` names on the
    /// query's basis.  Only a unique attribute names one.
    fn lookup_ref(&self, pair: &[Json]) -> Result<Option<i64>, Error> {
        let [Json::String(ident), value] = pair else {
            return Err(format!(
                ":db.error/invalid-lookup-ref {} is not a lookup ref. Expected \
                 [\":attribute\", value].",
                Json::Array(pair.to_vec())
            )
            .into());
        };
        let attr = self.attr(ident)?;
        if attr.info.unique_constraint.is_none() {
            return Err(format!(
                ":db.error/lookup-ref-attr-not-unique Attribute {ident} is not :db/unique, so \
                 [{ident} {value}] does not name one entity."
            )
            .into());
        }
        let Some(value) = self.lit_as(&Lit::from_json(value)?, attr.ty)? else {
            return Ok(None);
        };
        let mut c = Compiler::new(
            &self.prefix,
            &self.store_name,
            self.store_id,
            self.temporal,
            &[],
        );
        let v = c.params.scalar(value);
        // What is known of the attribute holds for the next lookup ref too.
        c.unknown.swap(&self.unknown);
        let datoms = c.datoms(attr.ty, Some(attr.entid), false);
        c.unknown.swap(&self.unknown);
        let sql = format!("SELECT e FROM ({datoms}) AS t WHERE v = {v} LIMIT 1");
        Ok(crate::functions::query::select_one_i64_ro(
            &sql,
            &c.params.0,
        ))
    }

    /// `lit` as a value of type `ty`, or None if it is no such value.
    pub(crate) fn lit_as(&self, lit: &Lit, ty: Ty) -> Result<Option<Scalar>, Error> {
        match ty {
            Ty::Ref => Ok(self.entity(lit)?.map(Scalar::Ref)),
            _ => Ok(lit.as_type(ty)),
        }
    }

    /// `given` in its own type.
    fn lit_term(&mut self, given: &Given) -> Result<Term, Error> {
        let ty = given.ty;
        Ok(match self.lit_as(&given.lit, ty)? {
            Some(v) => Term::One(self.params.scalar(v), ty),
            None => Term::One(format!("NULL::{}", ty.sql()), ty),
        })
    }

    /// `SELECT e, a, v, tx, added` of the datoms of type `ty`, as the query's
    /// basis has them: the current-state tables, or the log with Datomic's
    /// as-of and since meaning.  `history` reads the log itself, assertions
    /// and retractions.
    pub(crate) fn datoms(&self, ty: Ty, attr: Option<i64>, history: bool) -> String {
        self.scan(ty, attr, history, "g.v")
    }

    /// The datoms of every type: `e`, `a`, `tx`, `added` and a mixed value.
    fn all_datoms(&self, attr: Option<i64>, history: bool) -> String {
        let arms: Vec<String> = Ty::ALL
            .into_iter()
            .enumerate()
            .map(|(i, ty)| {
                let mut columns = Term::One("g.v".to_string(), ty).columns(ColTy::Any);
                // The first arm of a UNION names its columns.
                if i == 0 {
                    for (x, name) in columns.iter_mut().zip(ColTy::Any.columns()) {
                        x.push_str(&format!(" AS {name}"));
                    }
                }
                self.scan(ty, attr, history, &columns.join(", "))
            })
            .collect();
        arms.join(" UNION ALL ")
    }

    /// [`Compiler::datoms`] with `value` for the value's columns.
    fn scan(&self, ty: Ty, attr: Option<i64>, history: bool, value: &str) -> String {
        let (prefix, sid, table) = (&self.prefix, &self.sid, ty.table());
        let current = self.as_of.is_none() && !history;
        let read = if current {
            format!("current_{table}")
        } else {
            format!("datoms_{table}_new")
        };
        // PostgreSQL does not look into a SELECT when it plans. Where it has no
        // statistics for a value and would expect one row, this makes it expect
        // those of an average attribute, or a third of the transactions.
        let average = |unknown: bool, x: &str| match unknown {
            true => format!("(SELECT {x}::bigint)"),
            false => x.to_string(),
        };
        let stored = StoreTable {
            prefix,
            name: &read,
            store_id: self.store_id,
        };
        let once = |condition: String, ask: &dyn Fn() -> bool| {
            let mut unknown = self.unknown.borrow_mut();
            *unknown.entry(condition).or_insert_with(ask)
        };
        let a = attr.map(|a| {
            let unknown = once(format!("{read} {a}"), &|| stored.attribute_is_unknown(a));
            format!(" AND a = {}", average(unknown, &a.to_string()))
        });
        let since = self.since.as_ref().zip(self.temporal.since);
        let since = since.map(|(p, tx)| {
            let unknown = once(read.clone(), &|| stored.later_is_unknown(tx));
            format!(" AND g.tx > {}", average(unknown, p))
        });
        let (a, since) = (a.unwrap_or_default(), since.unwrap_or_default());
        *self.tables_read.borrow_mut().entry(read).or_default() += 1;
        if current {
            return format!(
                "SELECT g.e, g.a, {value}, g.tx, true AS added FROM {prefix}current_{table} AS g \
                 WHERE g.store_id = {sid}{since}{a}"
            );
        }
        let log = format!("{prefix}datoms_{table}_new");
        let as_of = self.as_of.as_ref().map(|t| format!(" AND g.tx <= {t}"));
        let rows = format!(
            "SELECT g.e, g.a, {value}, g.tx, g.added FROM {log} AS g \
             WHERE g.store_id = {sid}{since}{}{a}",
            as_of.unwrap_or_default()
        );
        if history {
            return rows;
        }
        format!("{rows} AND {}", self.holds(ty, "g"))
    }

    /// The condition that row `x` of the log of type `ty` still holds at the
    /// basis: it asserts, and no later row up to the basis retracts it.
    fn holds(&self, ty: Ty, x: &str) -> String {
        let (prefix, sid, table) = (&self.prefix, &self.sid, ty.table());
        let as_of = self.as_of.as_ref().map(|t| format!(" AND r.tx <= {t}"));
        format!(
            "{x}.added AND NOT EXISTS (SELECT 1 FROM {prefix}datoms_{table}_new AS r \
             WHERE r.store_id = {sid} AND r.e = {x}.e AND r.a = {x}.a AND r.v = {x}.v \
             AND NOT r.added AND r.tx > {x}.tx{})",
            as_of.unwrap_or_default()
        )
    }

    // ------------------------------------------------------------------
    // A conjunction
    // ------------------------------------------------------------------

    /// Compile one of the alternatives of a clause list, given the bindings of
    /// `outer` (a `not` sees those of the query around it).  The order of the
    /// clauses does not matter: what binds variables goes first.
    pub(crate) fn body(
        &mut self,
        clauses: &[WhereClause],
        outer: &Body,
        inputs: &[Rows],
    ) -> Result<Body, Error> {
        self.grow(1)?;
        let mut b = Body {
            env: outer.env.clone(),
            foreign: outer.env.keys().cloned().collect(),
            lits: outer.lits.clone(),
            log_vars: outer.log_vars.clone(),
            ..Body::default()
        };
        let mut rows = inputs.to_vec();
        let mut patterns = Vec::new();
        let mut calls = Vec::new();
        let mut functions = Vec::new();
        let mut annotations = Vec::new();
        let mut predicates = Vec::new();
        let mut nots = Vec::new();
        let mut ors = Vec::new();
        for clause in clauses {
            if let WhereClause::Pred(Predicate { args, .. })
            | WhereClause::WhereFn(WhereFn { args, .. }) = clause
            {
                for arg in args {
                    if let FnArg::SrcVar(source) = arg {
                        self.source(source)?;
                    }
                }
            }
            match clause {
                WhereClause::Pattern(p) => patterns.push(p),
                WhereClause::RuleExpr(r) => calls.push(r),
                WhereClause::WhereFn(f) if f.operator.0 == "ground" => {
                    self.ground(&mut b, f, &mut rows)?;
                }
                WhereClause::WhereFn(f) => functions.push(f),
                WhereClause::TypeAnnotation(t) => annotations.push(t),
                WhereClause::Pred(p) => predicates.push(p),
                WhereClause::NotJoin(n) => nots.push(n),
                WhereClause::OrJoin(o) => ors.push(o),
            }
        }
        // A value read through a variable attribute can have any type, so
        // those patterns wait until the others have typed what they can.
        let (typed, untyped): (Vec<&Pattern>, Vec<&Pattern>) =
            patterns.into_iter().partition(|p| match &p.attribute {
                PatternNonValuePlace::Variable(v) => b.lits.contains_key(v.as_str()),
                PatternNonValuePlace::Placeholder => false,
                _ => true,
            });
        for p in typed {
            self.pattern(&mut b, p)?;
        }
        self.type_given(&mut b, clauses)?;
        for call in calls {
            self.call(&mut b, call)?;
        }
        // One without variables is a condition on those bound below.
        let (tables, conditions): (Vec<&OrJoin>, Vec<&OrJoin>) = ors
            .into_iter()
            .partition(|o| matches!(&o.unify_vars, UnifyVars::Explicit(vars) if !vars.is_empty()));
        for or in tables {
            self.or(&mut b, or)?;
        }
        for p in untyped {
            self.pattern(&mut b, p)?;
        }
        for r in &rows {
            self.rows(&mut b, r, clauses)?;
        }
        self.functions(&mut b, functions)?;
        for t in annotations {
            self.type_annotation(&mut b, t)?;
        }
        for p in predicates {
            let cond = self.predicate(&b, p)?;
            b.conds.push(cond);
        }
        for or in conditions {
            self.or(&mut b, or)?;
        }
        if !nots.is_empty() {
            // A not in a not looks up the values of the query around both. With
            // those of the one around it, PostgreSQL may join the two in full,
            // and again on each level.
            let mut around = b.clone();
            for (v, term) in &outer.env {
                if b.env.get(v).map(Term::ty) == Some(term.ty()) {
                    around.env.insert(v.clone(), term.clone());
                }
            }
            for n in nots {
                self.not(&mut b, &around, n)?;
            }
        }
        // PostgreSQL makes a join of an EXISTS too, and orders those together
        // with the others up to its join_collapse_limit.
        let tables = b.from.len();
        let subqueries = b.conds.iter().filter(|c| c.contains("EXISTS (")).count();
        self.joins
            .add(tables.max((tables + subqueries).min(JOIN_COLLAPSE_LIMIT)));
        Ok(b)
    }

    /// Check that `source` is the query's database.  It can have a name of its
    /// own, `:in $people`, if it is the only one.
    fn source(&self, source: &SrcVar) -> Result<(), Error> {
        let SrcVar::NamedSrc(name) = source else {
            return Ok(());
        };
        let declared: Vec<String> = self
            .sources
            .iter()
            .map(|s| match s {
                SrcVar::DefaultSrc => "$".to_string(),
                SrcVar::NamedSrc(name) => format!("${name}"),
            })
            .collect();
        let problem = match declared.as_slice() {
            [_] if self.sources.contains(source) => return Ok(()),
            [_, _, ..] => format!(":in declares {}", declared.join(" and ")),
            _ => format!(":in does not declare ${name}"),
        };
        Err(format!(
            ":db.error/unsupported-source A query reads one database, and {problem}. Leave the \
             source out, or declare only that one. To combine two stores, query each and join \
             the results in SQL."
        )
        .into())
    }

    /// Give the given values the types that the typed places among `clauses` have
    /// for them. JSON writes an entity as a number and an instant as a string,
    /// which is not what they are where a value can have any type.
    fn type_given(&self, b: &mut Body, clauses: &[WhereClause]) -> Result<(), Error> {
        for (var, given) in &mut b.lits {
            let named = named_type(var, clauses).map(ColTy::One);
            let here = self.bound_type(&Variable::from_valid_name(var), clauses);
            let around = b.env.get(var).map(Term::ty);
            for place in [named, around, here].into_iter().flatten() {
                let ColTy::One(ty) = place else { continue };
                if ty != given.ty && self.lit_as(&given.lit, ty)?.is_some() {
                    given.ty = ty;
                }
            }
        }
        Ok(())
    }

    /// Functions wait for their arguments, which other functions may bind.
    fn functions(&mut self, b: &mut Body, mut waiting: Vec<&WhereFn>) -> Result<(), Error> {
        while !waiting.is_empty() {
            let (ready, rest): (Vec<&WhereFn>, Vec<&WhereFn>) =
                waiting.into_iter().partition(|f| {
                    f.args.iter().all(|a| match a {
                        FnArg::Variable(v) => {
                            b.env.contains_key(v.as_str()) || b.lits.contains_key(v.as_str())
                        }
                        _ => true,
                    })
                });
            // With none ready, the first one reports what it misses.
            let stuck = ready.is_empty();
            for f in if stuck { &rest } else { &ready } {
                self.function(b, f)?;
            }
            waiting = if stuck { Vec::new() } else { rest };
        }
        Ok(())
    }

    /// Bind `var` to `place`, or require that both hold one value.
    pub(crate) fn unify(&mut self, b: &mut Body, var: &str, place: Term) -> Result<(), Error> {
        if let Some(given) = b.lits.get(var).cloned() {
            let place = self.equal_lit(b, place, &given)?;
            b.env.entry(var.to_string()).or_insert(place);
            return Ok(());
        }
        match b.env.get(var) {
            None => {
                b.env.insert(var.to_string(), place);
            }
            Some(bound) => {
                b.conds.push(bound.same(&place));
                // What follows in a not joins with the place in it. Joined with
                // the query around it only, its clauses would be a cross product.
                let first_here = b.foreign.contains(var) && bound.ty() == place.ty();
                let narrower = matches!((bound, &place), (Term::Mixed { .. }, Term::One(..)));
                if first_here || narrower {
                    b.foreign.remove(var);
                    b.env.insert(var.to_string(), place);
                }
            }
        }
        Ok(())
    }

    /// Require that `place` holds the value `given`; returns the place in the
    /// type the value has there.
    fn equal_lit(&mut self, b: &mut Body, place: Term, given: &Given) -> Result<Term, Error> {
        let ty = match place.ty() {
            ColTy::One(t) => t,
            _ => given.ty,
        };
        let place = Term::One(place.as_ty(ty), ty);
        match self.lit_as(&given.lit, ty)? {
            Some(v) => {
                let v = Term::One(self.params.scalar(v), ty);
                b.conds.push(place.same(&v));
                b.anchored = true;
            }
            None => b.conds.push(FALSE.to_string()),
        }
        Ok(place)
    }

    fn pattern(&mut self, b: &mut Body, p: &Pattern) -> Result<(), Error> {
        if let Some(source) = &p.source {
            self.source(source)?;
        }
        // The attribute, if it is known now: a constant or a given value.
        let given = match &p.attribute {
            PatternNonValuePlace::Ident(k) => Some(Some(self.attr(&k.to_string())?.entid)),
            PatternNonValuePlace::Entid(n) => Some(Some(*n)),
            PatternNonValuePlace::Variable(v) => match b.lits.get(v.as_str()) {
                Some(given) => Some(self.entity(&given.lit)?),
                None => None,
            },
            PatternNonValuePlace::Placeholder => None,
        };
        let attr = given.flatten();
        let constant: Option<Given> = match &p.value {
            PatternValuePlace::EntidOrInteger(n) => Some(Lit::Exact(Scalar::Long(*n)).into()),
            PatternValuePlace::IdentOrKeyword(k) => Some(keyword(k).into()),
            PatternValuePlace::Constant(c) => Some(constant(c)?.into()),
            PatternValuePlace::Variable(_) | PatternValuePlace::Placeholder => None,
        };
        // The one type the value can have: the attribute's, or else what the
        // rest of the query says.
        let ty = match (attr.and_then(|a| self.attr_by_id(a)), &p.value) {
            (Some(a), _) => Some(a.ty),
            (None, PatternValuePlace::Variable(v)) => {
                match (b.lits.get(v.as_str()), b.env.get(v.as_str()).map(Term::ty)) {
                    (Some(given), _) => Some(given.ty),
                    (None, Some(ColTy::One(t))) => Some(t),
                    _ => None,
                }
            }
            (None, _) => constant.as_ref().map(|c| c.ty),
        };
        self.grow(if ty.is_some() { 1 } else { Ty::ALL.len() })?;
        let history = self.temporal.history || p.added != PatternNonValuePlace::Placeholder;
        let d = self.alias('d');
        let value = match ty {
            Some(ty) => {
                // As of a transaction, the check for retractions goes beside
                // the joins of the body, not in the subquery. There it would
                // count as a relation to join, and the planner orders only
                // join_collapse_limit (8) of those together.
                let as_of = self.as_of.is_some() && !history;
                let datoms = self.datoms(ty, attr, history || as_of);
                b.from.push(format!("({datoms}) AS {d}"));
                if as_of {
                    b.conds.push(self.holds(ty, &d));
                }
                self.typed_scans += 1;
                Term::One(format!("{d}.v"), ty)
            }
            None => {
                let datoms = self.all_datoms(attr, history);
                b.from.push(format!("({datoms}) AS {d}"));
                self.union_scans += 1;
                Term::at(&format!("{d}."), ColTy::Any)
            }
        };
        let reads_log = history || self.temporal.as_of.is_some();
        if let (Some(ty), Some(a), PatternValuePlace::Variable(v), true) =
            (ty, attr, &p.value, reads_log)
        {
            let evidence = (a, ty.log_table());
            b.log_vars.entry(v.to_string()).or_insert(evidence);
        }
        for (place, col) in [(&p.entity, "e"), (&p.attribute, "a"), (&p.tx, "tx")] {
            let here = Term::One(format!("{d}.{col}"), Ty::Ref);
            match place {
                // The datoms are read for this attribute only. A second
                // condition on it would make the planner expect fewer rows.
                PatternNonValuePlace::Variable(v) if col == "a" && attr.is_some() => {
                    b.env.entry(v.to_string()).or_insert(here);
                }
                _ if col == "a" && attr.is_some() => {}
                PatternNonValuePlace::Variable(v) => self.unify(b, v.as_str(), here)?,
                PatternNonValuePlace::Entid(n) => {
                    self.equal_lit(b, here, &Lit::Exact(Scalar::Ref(*n)).into())?;
                }
                PatternNonValuePlace::Ident(k) => {
                    self.equal_lit(b, here, &keyword(k).into())?;
                }
                PatternNonValuePlace::Placeholder => {}
            }
        }
        match (&p.value, constant) {
            (_, Some(lit)) => {
                self.equal_lit(b, value, &lit)?;
            }
            (PatternValuePlace::Variable(v), None) => self.unify(b, v.as_str(), value)?,
            (_, None) => {}
        }
        match &p.added {
            PatternNonValuePlace::Variable(v) => {
                self.unify(b, v.as_str(), Term::One(format!("{d}.added"), Ty::Bool))
            }
            PatternNonValuePlace::Placeholder => Ok(()),
            _ => Err(
                ":db.error/invalid-pattern The fifth place of a pattern, added, is a \
                      variable or _."
                    .into(),
            ),
        }
    }

    /// Join given rows.  A column takes the type its variable has in the
    /// query, so a uuid or an instant can be given as text.
    fn rows(&mut self, b: &mut Body, r: &Rows, clauses: &[WhereClause]) -> Result<(), Error> {
        let named: Vec<(usize, &String)> = r
            .vars
            .iter()
            .enumerate()
            .filter_map(|(i, v)| v.as_ref().map(|v| (i, v)))
            .collect();
        b.anchored = true;
        let mut columns = Vec::new();
        for (i, var) in &named {
            // A bound variable's column has its type, and a value that has no
            // such type matches nothing. Otherwise a value takes the type of
            // the place it is used in, if it can, and else keeps its own.
            let bound = match b.env.get(var.as_str()).map(Term::ty) {
                Some(ColTy::One(t)) => Some(t),
                _ => None,
            };
            // One that is used in another branch of an or only has that type.
            let used = if b.env.contains_key(var.as_str()) {
                None
            } else {
                self.used_type(var, clauses)
                    .or_else(|| self.used_type(var, self.clauses_in_scope()))
            };
            let mut cells = Vec::new();
            for row in &r.rows {
                let Some(lit) = row.get(*i) else {
                    cells.push(None);
                    continue;
                };
                let mut cell = match bound.or(used).or_else(|| named_type(var, clauses)) {
                    Some(t) => self.lit_as(lit, t)?,
                    None => None,
                };
                if let (None, None, Some(t)) = (&cell, bound, lit.natural_type()) {
                    cell = self.lit_as(lit, t)?;
                }
                cells.push(cell);
            }
            let ty = bound.map(ColTy::One).unwrap_or_else(|| {
                let types = cells.iter().flatten().map(|c| ColTy::One(c.ty()));
                types.reduce(ColTy::merge).unwrap_or(ColTy::Any)
            });
            columns.push((var.as_str(), ty, cells));
        }
        // One column of a bound variable: a set to be in.
        if let [(var, ColTy::One(t), cells)] = columns.as_slice() {
            if let (Some(Term::One(x, _)), false) = (b.env.get(*var), b.lits.contains_key(*var)) {
                let set = self.params.array(*t, cells.clone());
                b.conds.push(format!("{x} = ANY({set})"));
                return Ok(());
            }
        }
        let alias = self.alias('i');
        let mut arrays = Vec::new();
        let mut names = Vec::new();
        for (k, (_, ty, cells)) in columns.iter().enumerate() {
            for name in ty.columns() {
                names.push(format!("c{k}_{name}"));
                let array = if name == TAG {
                    let tags = cells.iter().map(|c| c.as_ref().map(|c| c.ty().tag()));
                    self.params.bind(tags.collect::<Vec<_>>())
                } else {
                    let t = Ty::ALL.into_iter().find(|t| t.col() == name);
                    let t = t.unwrap_or(Ty::Str);
                    let of_type = |c: &Option<Scalar>| c.clone().filter(|c| c.ty() == t);
                    self.params.array(t, cells.iter().map(of_type).collect())
                };
                arrays.push(format!("pg_catalog.unnest({array})"));
            }
        }
        if arrays.is_empty() {
            // Only placeholders: the rows matter by being there.
            if r.rows.is_empty() {
                b.conds.push(FALSE.to_string());
            }
            return Ok(());
        }
        b.from.push(format!(
            "ROWS FROM ({}) AS {alias}({})",
            arrays.join(", "),
            names.join(", ")
        ));
        b.multiplies = true;
        for (k, (var, ty, _)) in columns.iter().enumerate() {
            self.unify(b, var, Term::at(&format!("{alias}.c{k}_"), *ty))?;
        }
        Ok(())
    }

    /// The type of the first place that uses `var`, in `clauses` or in a
    /// `not` in them; else that of a variable it is compared with.
    fn used_type(&self, var: &str, clauses: &[WhereClause]) -> Option<Ty> {
        fn predicates<'c>(c: &'c WhereClause, out: &mut Vec<&'c Predicate>) {
            match c {
                WhereClause::Pred(p) => out.push(p),
                // One that is kept as a condition has the names of the query around it.
                WhereClause::OrJoin(o) if matches!(&o.unify_vars, UnifyVars::Explicit(vars) if vars.is_empty()) =>
                {
                    let inner = o.clauses.iter().flat_map(branch);
                    inner.for_each(|c| predicates(c, out));
                }
                _ => {}
            }
        }
        let compared = |p: &Predicate| {
            let vars: Vec<&str> = p
                .args
                .iter()
                .filter_map(|a| a.as_variable().map(|v| v.as_str()))
                .collect();
            let other = vars.iter().find(|v| **v != var)?;
            vars.contains(&var)
                .then(|| self.place_type(other, clauses))
                .flatten()
        };
        // Numbers compare whatever their types, so one keeps its own.
        self.place_type(var, clauses).or_else(|| {
            let mut all = Vec::new();
            clauses.iter().for_each(|c| predicates(c, &mut all));
            let mut types = all.into_iter().filter_map(compared);
            types.find(|t| !matches!(t, Ty::Long | Ty::Double))
        })
    }

    pub(crate) fn place_type(&self, var: &str, clauses: &[WhereClause]) -> Option<Ty> {
        let is = |p: &PatternNonValuePlace| matches!(p, PatternNonValuePlace::Variable(v) if v.as_str() == var);
        // A variable that a join doesn't list is another one in it.
        let in_scope = |vars: &UnifyVars| match vars {
            UnifyVars::Implicit => true,
            UnifyVars::Explicit(vars) => vars.iter().any(|v| v.as_str() == var),
        };
        clauses.iter().find_map(|c| match c {
            WhereClause::Pattern(p) if is(&p.entity) || is(&p.attribute) || is(&p.tx) => {
                Some(Ty::Ref)
            }
            WhereClause::Pattern(p) if is(&p.added) => Some(Ty::Bool),
            WhereClause::Pattern(p) => match (&p.value, &p.attribute) {
                (PatternValuePlace::Variable(v), PatternNonValuePlace::Ident(k))
                    if v.as_str() == var =>
                {
                    self.attr(&k.to_string()).ok().map(|a| a.ty)
                }
                (PatternValuePlace::Variable(v), PatternNonValuePlace::Entid(n))
                    if v.as_str() == var =>
                {
                    self.attr_by_id(*n).map(|a| a.ty)
                }
                _ => None,
            },
            WhereClause::NotJoin(n) if in_scope(&n.unify_vars) => self.place_type(var, &n.clauses),
            WhereClause::OrJoin(o) if in_scope(&o.unify_vars) => {
                o.clauses.iter().find_map(|arm| match arm {
                    edn::query::OrWhereClause::Clause(c) => {
                        self.place_type(var, std::slice::from_ref(c))
                    }
                    edn::query::OrWhereClause::And(cs) => self.place_type(var, cs),
                })
            }
            _ => None,
        })
    }

    /// Add the not `n` to `b`.  `around`: the bindings it sees.
    fn not(&mut self, b: &mut Body, around: &Body, n: &NotJoin) -> Result<(), Error> {
        if let UnifyVars::Explicit(vars) = &n.unify_vars {
            for v in vars {
                if !around.env.contains_key(v.as_str()) && !around.lits.contains_key(v.as_str()) {
                    return Err(format!(
                        ":db.error/unbound-variable-in-not Variable {} of (not-join ...) is not \
                         bound outside it.",
                        shown(v.as_str())
                    )
                    .into());
                }
            }
        }
        let mut inner = Vec::new();
        for clauses in self.alternatives(&n.clauses, &around.lits)? {
            inner.push(self.body(&clauses, around, &[])?);
        }
        for body in &inner {
            b.conds
                .push(format!("NOT EXISTS (SELECT 1{})", body.tail()));
        }
        b.mistyped = b.mistyped.take().or_else(|| all_mistyped(&inner));
        Ok(())
    }

    // ------------------------------------------------------------------
    // Rules
    // ------------------------------------------------------------------

    /// Compile the rule `call` invokes, and the rules that one uses, to CTEs.
    fn rule(&mut self, call: &RuleInvocation) -> Result<(), Error> {
        let name = call.name.0.as_str();
        let rules = self.rules;
        let Some(rule) = rules.iter().find(|r| r.name.0 == name) else {
            let known: Vec<&str> = rules.iter().map(|r| r.name.0.as_str()).collect();
            return Err(format!(
                ":db.error/rule-not-found No rule definition found for '{name}'. Available \
                 rules: [{}]. Rules are defined in the :rules section of the query.",
                known.join(", ")
            )
            .into());
        };
        let arity = rule.clauses.first().map_or(0, |c| c.head.args.len());
        if call.args.len() != arity {
            let args: Vec<String> = call.args.iter().map(ToString::to_string).collect();
            return Err(format!(
                ":db.error/rule-arity Rule '{name}' takes {arity} argument{}, but is invoked \
                 with {}: ({name} {}).",
                if arity == 1 { "" } else { "s" },
                args.len(),
                args.join(" ")
            )
            .into());
        }
        if self.tables.contains_key(name) {
            return Ok(());
        }
        if self.stack.iter().any(|r| r == name) {
            return Err(format!(
                ":db.error/unsupported-recursion Rules {} call each other. Only a rule that \
                 calls itself can be recursive: write them as one rule.",
                self.stack.join(", ")
            )
            .into());
        }
        self.stack.push(name.to_string());
        let mut bodies = Vec::new();
        for clause in &rule.clauses {
            check_head(name, clause, arity)?;
            for inner in rule_calls(&clause.body) {
                if inner.name.0 == name {
                    if inner.args.len() != arity {
                        self.rule(inner)?;
                    }
                } else {
                    self.rule(inner)?;
                }
            }
            for body in self.alternatives(&clause.body, &HashMap::new())? {
                bodies.push((&clause.head.args, body));
            }
        }
        let table = self.rule_table(name, arity, &bodies)?;
        self.stack.pop();
        self.tables.insert(name.to_string(), table);
        Ok(())
    }

    /// The CTE of a rule with the given clause bodies.
    fn rule_table(
        &mut self,
        name: &str,
        arity: usize,
        bodies: &[(&Vec<FnArg>, Vec<WhereClause>)],
    ) -> Result<RuleTable, Error> {
        let calls_itself = |body: &[WhereClause]| {
            body.iter()
                .filter(|c| matches!(c, WhereClause::RuleExpr(r) if r.name.0 == name))
                .count()
        };
        for (_, body) in bodies {
            let all = rule_calls(body).iter().filter(|r| r.name.0 == name).count();
            let direct = calls_itself(body);
            if direct < all {
                return Err(format!(
                    ":db.error/unsupported-recursion Rule '{name}' calls itself inside a not."
                )
                .into());
            }
            if direct > 1 {
                return Err(format!(
                    ":db.error/unsupported-recursion A clause of rule '{name}' calls the rule \
                     {direct} times. A recursive clause can call its rule once: \
                     [({name} ?x ?z) [?x :attr ?y] ({name} ?y ?z)]."
                )
                .into());
            }
        }
        let alias = self.alias('s');
        let mark = self.mark();
        let mut types: Option<Vec<ColTy>> = None;
        // The clauses that don't call the rule give its first column types;
        // the others can widen them, which can widen those in turn.
        let (base, recursive) = loop {
            self.reset(&mark);
            let before = types.clone();
            let (mut base, mut recursive) = (Vec::new(), Vec::new());
            for wants_self in [false, true] {
                for (head, body) in bodies {
                    if (calls_itself(body) > 0) != wants_self {
                        continue;
                    }
                    self.self_call = wants_self.then(|| SelfCall {
                        name: name.to_string(),
                        alias: alias.clone(),
                        types: types.clone().unwrap_or_else(|| vec![ColTy::Any; arity]),
                    });
                    let body = self.body(body, &Body::default(), &[]);
                    self.self_call = None;
                    let body = body?;
                    let terms = self.head_terms(name, head, &body)?;
                    let found = terms.iter().map(Term::ty);
                    types = Some(match types {
                        Some(ts) => ts.into_iter().zip(found).map(|(a, b)| a.merge(b)).collect(),
                        None => found.collect(),
                    });
                    if wants_self {
                        recursive.push((terms, body));
                    } else {
                        base.push((terms, body));
                    }
                }
            }
            if recursive.is_empty() || before == types {
                break (base, recursive);
            }
        };
        if let Some(error) = all_mistyped(base.iter().chain(&recursive).map(|(_, body)| body)) {
            return Err(error.into());
        }
        let types = types.unwrap_or_default();
        let cte = format!("rule{}_{}", self.tables.len(), sql_word(name));
        let arm = |(terms, body): &(Vec<Term>, Body)| {
            let columns: Vec<String> = terms
                .iter()
                .zip(&types)
                .flat_map(|(t, ty)| t.columns(*ty))
                .collect();
            format!("SELECT {}{}", columns.join(", "), body.tail())
        };
        let mut parts: Vec<String> = base.iter().map(arm).collect();
        if parts.is_empty() {
            // Every clause needs a row of the rule to start from.
            let nulls: Vec<String> = types
                .iter()
                .flat_map(|ty| Term::null_columns(*ty))
                .collect();
            parts.push(format!("SELECT {} WHERE FALSE", nulls.join(", ")));
        }
        match recursive.as_slice() {
            [] => {}
            [(terms, body)] => {
                let mut body = body.clone();
                body.from.insert(0, format!("{cte} AS {alias}"));
                parts.push(arm(&(terms.clone(), body)));
            }
            // PostgreSQL allows one reference to the CTE.
            arms => parts.push(format!(
                "SELECT l.* FROM {cte} AS {alias}, LATERAL ({}) AS l",
                arms.iter().map(arm).collect::<Vec<_>>().join(" UNION ALL ")
            )),
        }
        let columns: Vec<String> = types
            .iter()
            .enumerate()
            .flat_map(|(i, ty)| ty.columns().into_iter().map(move |c| format!("col{i}_{c}")))
            .collect();
        // Inlined, so that the query's own conditions reach its datoms.  A
        // recursive CTE can't be, and rules that each call the next one twice
        // would double with every one.
        let size = self.parts - mark.4;
        let clauses = self.rules.iter().flat_map(|r| &r.clauses);
        let calls = clauses
            .flat_map(|c| rule_calls(&c.body))
            .chain(rule_calls(self.clauses))
            .filter(|call| call.name.0 == name)
            .count();
        let copies = size.saturating_mul(calls.saturating_sub(1));
        let inlined = recursive.is_empty() && self.inlined.saturating_add(copies) <= MAX_INLINED;
        if inlined {
            self.inlined += copies;
        }
        self.recursive |= !recursive.is_empty();
        let how = if inlined { "NOT MATERIALIZED " } else { "" };
        self.ctes.push(format!(
            "{cte}({}) AS {how}({})",
            columns.join(", "),
            parts.join(" UNION ")
        ));
        let (parts, joins) = if inlined {
            (size, self.joins.since(&mark.5))
        } else {
            (1, Joins::default())
        };
        Ok(RuleTable {
            cte,
            types,
            parts,
            joins,
        })
    }

    fn head_terms(&mut self, name: &str, head: &[FnArg], b: &Body) -> Result<Vec<Term>, Error> {
        head.iter()
            .map(|arg| {
                let var = arg.as_variable().map_or("", |v| v.as_str());
                self.term(b, var)?.ok_or_else(|| {
                    format!(
                        ":db.error/unbound-variable Variable {var} in the head of rule '{name}' \
                         is not bound by its body. Bind it there with a pattern."
                    )
                    .into()
                })
            })
            .collect()
    }

    fn call(&mut self, b: &mut Body, call: &RuleInvocation) -> Result<(), Error> {
        let name = call.name.0.as_str();
        let (alias, types) = match &self.self_call {
            Some(s) if s.name == name => (s.alias.clone(), s.types.clone()),
            _ => {
                let table = self
                    .tables
                    .get(name)
                    .cloned()
                    .ok_or(":db.error/internal a rule was not compiled")?;
                self.grow(table.parts)?;
                self.joins.add_all(&table.joins);
                let alias = self.alias('r');
                b.from.push(format!("{} AS {alias}", table.cte));
                (alias, table.types)
            }
        };
        b.multiplies = true;
        for (i, (arg, ty)) in call.args.iter().zip(types).enumerate() {
            let place = Term::at(&format!("{alias}.col{i}_"), ty);
            match arg {
                FnArg::Variable(v) => self.unify(b, v.as_str(), place)?,
                FnArg::Vector(_) | FnArg::SrcVar(_) => {
                    return Err(
                        ":db.error/unsupported-rule-arg A rule invocation argument must \
                         be a variable (?x) or a constant: a number, string, keyword (an ident, \
                         for an entity), boolean, instant or uuid. A lookup ref [:attr value] is \
                         not supported: bind the entity in the query and pass the variable, \
                         [?x :attr value] (rule ?e ?x)."
                            .into(),
                    )
                }
                arg => {
                    self.equal_lit(b, place, &literal(arg)?.into())?;
                }
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // Predicates
    // ------------------------------------------------------------------

    /// The value of `var`, or None if nothing binds it.
    pub(crate) fn term(&mut self, b: &Body, var: &str) -> Result<Option<Term>, Error> {
        match (b.env.get(var), b.lits.get(var)) {
            (Some(t), _) => Ok(Some(t.clone())),
            (None, Some(lit)) => self.lit_term(&lit.clone()).map(Some),
            (None, None) => Ok(None),
        }
    }

    /// The term of `var` in every one of `alternatives`, if it has the same
    /// given value in all, but not the same type: one reads it as an entity,
    /// say, and another only passes it on.  It is one value, so it has one
    /// type: that of the first place that uses it, or else its own.
    pub(crate) fn given_term(
        &mut self,
        var: &str,
        alternatives: &[(Vec<WhereClause>, Body)],
    ) -> Result<Option<Term>, Error> {
        let mut given = alternatives
            .iter()
            .map(|(_, b)| b.lits.get(var).map(|given| &given.lit));
        let Some(Some(lit)) = given.next() else {
            return Ok(None);
        };
        let mut types = alternatives
            .iter()
            .map(|(_, b)| b.env.get(var).map(Term::ty));
        let first = types.next();
        if types.all(|t| Some(t) == first) || !given.all(|l| l == Some(lit)) {
            return Ok(None);
        }
        let value = match self.used_type(var, self.clauses) {
            Some(ty) => self.lit_as(lit, ty)?,
            None => None,
        };
        Ok(Some(match value {
            Some(v) => {
                let ty = v.ty();
                Term::One(self.params.scalar(v), ty)
            }
            None => self.lit_term(&lit.clone().into())?,
        }))
    }

    pub(crate) fn operand(&self, b: &Body, arg: &FnArg) -> Result<Operand, Error> {
        let FnArg::Variable(v) = arg else {
            return Ok(Operand::Lit(literal(arg)?.into()));
        };
        match (b.lits.get(v.as_str()), b.env.get(v.as_str())) {
            (Some(given), _) => Ok(Operand::Lit(given.clone())),
            (None, Some(t)) => Ok(Operand::Term(t.clone())),
            (None, None) => Err(format!(
                ":db.error/unbound-var Unbound variable '{0}' in predicate or function. Every \
                 variable used in one must be bound by a :where clause or by :in. Add a pattern \
                 like [?e :some-attr {0}] to bind it.",
                shown(v.as_str())
            )
            .into()),
        }
    }

    fn compare(&mut self, a: Operand, op: &str, b: Operand) -> Result<String, Error> {
        let (a, b) = match (a, b) {
            (Operand::Term(a), Operand::Term(b)) => (a, b),
            (Operand::Lit(a), Operand::Lit(b)) => (self.lit_term(&a)?, self.lit_term(&b)?),
            (Operand::Term(a), Operand::Lit(b)) => {
                let b = self.lit_beside(&b, &a)?;
                (a, b)
            }
            (Operand::Lit(a), Operand::Term(b)) => (self.lit_beside(&a, &b)?, b),
        };
        Ok(a.compare(op, &b))
    }

    /// `given` in the type of the value it is compared with, if it has a value
    /// of that type.
    fn lit_beside(&mut self, given: &Given, other: &Term) -> Result<Term, Error> {
        if let ColTy::One(t) = other.ty() {
            if let Some(v) = self.lit_as(&given.lit, t)? {
                return Ok(Term::One(self.params.scalar(v), t));
            }
        }
        self.lit_term(given)
    }

    pub(crate) fn predicate(&mut self, b: &Body, p: &Predicate) -> Result<String, Error> {
        let op = p.operator.0.as_str();
        if op == "missing?" {
            return self.missing(b, &p.args);
        }
        let known = matches!(
            op,
            "<" | ">"
                | "<="
                | ">="
                | "="
                | "!="
                | "like"
                | "ilike"
                | "starts-with?"
                | "ends-with?"
                | "includes?"
        );
        if !known {
            return Err(format!(
                ":db.error/unsupported-predicate Unsupported predicate operator '{op}'. \
                 Supported operators: <, >, <=, >=, =, !=, like, ilike, starts-with?, \
                 ends-with?, includes?, missing?. Example: [(< ?age 30)]"
            )
            .into());
        }
        let [x, y] = p.args.as_slice() else {
            return Err(format!(
                ":db.error/predicate-arity Predicate '{op}' requires exactly 2 arguments, got \
                 {}. Example: [({op} ?var value)]",
                p.args.len()
            )
            .into());
        };
        if matches!(op, "<" | ">" | "<=" | ">=") {
            for v in p.args.iter().filter_map(FnArg::as_variable) {
                self.range_uses.extend(b.log_vars.get(v.as_str()));
            }
        }
        if matches!(op, "<" | ">" | "<=" | ">=" | "=" | "!=") {
            let (x, y) = (self.operand(b, x)?, self.operand(b, y)?);
            return self.compare(x, op, y);
        }
        let (x, y) = (self.operand(b, x)?, self.operand(b, y)?);
        let (Some(s), Some(t)) = (self.string(x), self.string(y)) else {
            return Ok(FALSE.to_string());
        };
        Ok(match op {
            "like" => format!("({s} LIKE {t})"),
            "ilike" => format!("({s} ILIKE {t})"),
            "starts-with?" => format!("(pg_catalog.left({s}, pg_catalog.length({t})) = {t})"),
            "ends-with?" => format!("(pg_catalog.right({s}, pg_catalog.length({t})) = {t})"),
            _ => format!("(pg_catalog.strpos({s}, {t}) > 0)"),
        })
    }

    /// A string or a keyword's text; None for a value that is neither.
    pub(crate) fn string(&mut self, x: Operand) -> Option<String> {
        match x {
            Operand::Term(Term::One(x, Ty::Str | Ty::Kw)) => Some(x),
            Operand::Term(Term::One(..)) => None,
            Operand::Term(t) => Some(t.as_ty(Ty::Str)),
            Operand::Lit(given) => given.lit.as_text().map(|s| self.params.bind(s)),
        }
    }

    /// `[(type ?v :db.type/long)]`.
    fn type_annotation(&mut self, b: &mut Body, t: &TypeAnnotation) -> Result<(), Error> {
        let ty = annotated_type(t)?;
        let var = t.variable.as_str();
        let Some(term) = self.term(b, var)? else {
            return Err(format!(
                ":db.error/unbound-var Unbound variable '{}' in (type ...).",
                shown(var)
            )
            .into());
        };
        match &term {
            Term::One(_, have) if *have == ty => {}
            Term::One(..) => b.conds.push(FALSE.to_string()),
            Term::Mixed { prefix, .. } => {
                b.conds.push(format!("{prefix}{TAG} = {}", ty.tag()));
                b.env.insert(var.to_string(), Term::One(term.as_ty(ty), ty));
            }
        }
        Ok(())
    }

    /// The entity and attribute of `(missing? $ ?e :a)` / `(get-else $ ?e :a d)`.
    fn entity_attr(&self, b: &Body, f: &str, args: &[FnArg]) -> Result<(String, Attr), Error> {
        let (FnArg::Variable(_), FnArg::IdentOrKeyword(k)) = (&args[1], &args[2]) else {
            let which = match args[1] {
                FnArg::Variable(_) => "third argument must be an attribute keyword",
                _ => "second argument must be an entity variable",
            };
            return Err(format!(
                ":db.error/fn-arg {f} {which}. Example: [({f} $ ?e :person/email ...)]"
            )
            .into());
        };
        let attr = self.attr(&k.to_string())?;
        let entity = match self.operand(b, &args[1])? {
            Operand::Term(Term::One(x, Ty::Ref | Ty::Long)) => x,
            Operand::Term(t) => t.as_ty(Ty::Ref),
            Operand::Lit(given) => match self.entity(&given.lit)? {
                Some(e) => e.to_string(),
                None => "NULL::BIGINT".to_string(),
            },
        };
        Ok((entity, attr))
    }

    fn missing(&mut self, b: &Body, args: &[FnArg]) -> Result<String, Error> {
        if args.len() != 3 {
            return Err(format!(
                ":db.error/fn-arity missing? requires exactly 3 arguments ($ entity-var \
                 attr-keyword), got {}. Example: [(missing? $ ?e :person/email)]",
                args.len()
            )
            .into());
        }
        let (entity, attr) = self.entity_attr(b, "missing?", args)?;
        let datoms = self.datoms(attr.ty, Some(attr.entid), false);
        Ok(format!(
            "NOT EXISTS (SELECT 1 FROM ({datoms}) AS g WHERE g.e = {entity})"
        ))
    }

    // ------------------------------------------------------------------
    // Functions
    // ------------------------------------------------------------------

    fn function(&mut self, b: &mut Body, f: &WhereFn) -> Result<(), Error> {
        match f.operator.0.as_str() {
            "+" | "-" | "*" | "/" => self.arithmetic(b, f),
            "get-else" => self.get_else(b, f),
            "missing?" => Err(
                ":db.error/fn-binding missing? is a predicate and binds nothing: \
                               [(missing? $ ?e :person/email)]"
                    .into(),
            ),
            _ => self.search_or_scalar(b, f),
        }
    }

    /// Bind a function's result.  A variable that is bound already must be
    /// equal to it, and numbers are equal by value: `[(+ 5 0) ?k]` meets 5.0.
    pub(crate) fn bind_result(
        &mut self,
        b: &mut Body,
        f: &WhereFn,
        result: Term,
    ) -> Result<(), Error> {
        let v = scalar_binding(f)?;
        let var = v.as_str();
        if b.env.contains_key(var) || b.lits.contains_key(var) {
            let bound = self.operand(b, &FnArg::Variable(v.clone()))?;
            let cond = self.compare(bound, "=", Operand::Term(result))?;
            b.conds.push(cond);
        } else {
            b.env.insert(var.to_string(), result);
        }
        Ok(())
    }

    /// Name `columns` so an expression used twice is written once.
    pub(crate) fn lateral(&mut self, b: &mut Body, columns: &[(String, &str)]) -> String {
        let alias = self.alias('f');
        // PostgreSQL puts the expression in the place of each use, so a chain
        // of `[(+ ?x ?x) ?y] [(+ ?y ?y) ?z]` would double with each link.
        let size = |x: &str| -> usize {
            let uses = self
                .sizes
                .iter()
                .map(|(f, n)| x.matches(&format!("{f}.")).count() * n);
            uses.sum::<usize>().max(1)
        };
        let size = columns.iter().map(|(x, _)| size(x)).max().unwrap_or(1);
        let (size, fence) = if size > MAX_EXPRESSION {
            (1, " OFFSET 0")
        } else {
            (size, "")
        };
        self.sizes.insert(alias.clone(), size);
        let columns: Vec<String> = columns
            .iter()
            .map(|(x, name)| format!("{x} AS {name}"))
            .collect();
        b.from.push(format!(
            "LATERAL (SELECT {}{fence}) AS {alias}",
            columns.join(", ")
        ));
        alias
    }

    fn arithmetic(&mut self, b: &mut Body, f: &WhereFn) -> Result<(), Error> {
        let op = f.operator.0.as_str();
        let [x, y] = f.args.as_slice() else {
            return Err(format!(
                ":db.error/fn-arity Arithmetic function '{op}' requires exactly 2 arguments, got \
                 {}. Example: [({op} ?x 2) ?result]",
                f.args.len()
            )
            .into());
        };
        let (x, xt) = self.number(b, op, x)?;
        let (y, yt) = self.number(b, op, y)?;
        let (x, y, ty) = match (xt, yt) {
            (Ty::Double, Ty::Double) | (Ty::Long, Ty::Long) => (x, y, xt),
            _ => (
                format!("({x})::DOUBLE PRECISION"),
                format!("({y})::DOUBLE PRECISION"),
                Ty::Double,
            ),
        };
        let alias = self.lateral(b, &[(format!("{x} {op} {y}"), "v")]);
        self.bind_result(b, f, Term::One(format!("{alias}.v"), ty))
    }

    /// An arithmetic argument, as a long or a double.  An instant is its
    /// microseconds.
    fn number(&mut self, b: &mut Body, op: &str, arg: &FnArg) -> Result<(String, Ty), Error> {
        let term = match self.operand(b, arg)? {
            Operand::Term(t) => t,
            Operand::Lit(given) => self.lit_term(&given)?,
        };
        match &term {
            Term::One(x, Ty::Double) => Ok((x.clone(), Ty::Double)),
            Term::One(x, Ty::Long | Ty::Ref) => Ok((x.clone(), Ty::Long)),
            Term::One(x, Ty::Instant) => Ok((sql_micros_from_instant(x), Ty::Long)),
            Term::One(_, t) => {
                let what = arg
                    .as_variable()
                    .map_or("A constant", |v| shown(v.as_str()));
                let error = format!(
                    ":db.error/fn-arg Arithmetic function '{op}' takes numbers; {what} is a {}.",
                    t.name()
                );
                b.mistyped(error);
                Ok(("NULL::BIGINT".to_string(), Ty::Long))
            }
            Term::Mixed { .. } => {
                let x = term.number();
                b.conds.push(format!("{x} IS NOT NULL"));
                Ok((x, Ty::Double))
            }
        }
    }

    fn get_else(&mut self, b: &mut Body, f: &WhereFn) -> Result<(), Error> {
        if f.args.len() != 4 {
            return Err(format!(
                ":db.error/fn-arity get-else requires exactly 4 arguments ($ entity-var \
                 attr-keyword default-value), got {}. \
                 Example: [(get-else $ ?e :person/name \"Unknown\") ?name]",
                f.args.len()
            )
            .into());
        }
        // A stored value, or one like it: it meets a bound variable as the
        // value of a pattern does, so 5 is not 5.0.
        let var = scalar_binding(f)?.as_str();
        let (entity, attr) = self.entity_attr(b, "get-else", &f.args)?;
        if attr.info.cardinality == "many" {
            let ident = f.args[2].to_string();
            return Err(format!(
                ":db.error/fn-arg get-else is not supported for cardinality-many attribute \
                 {ident}. Bind it with a pattern instead, e.g. [?e {ident} ?v]."
            )
            .into());
        }
        let default = match &f.args[3] {
            FnArg::Variable(_) | FnArg::SrcVar(_) | FnArg::Vector(_) => {
                return Err(
                    ":db.error/fn-arg get-else default value must be a constant \
                            (integer, string, float, boolean, keyword, instant or uuid)."
                        .into(),
                )
            }
            arg => match literal(arg)? {
                Lit::Exact(Scalar::Long(n)) if attr.ty == Ty::Ref => Scalar::Ref(n),
                Lit::Exact(v) => v,
                Lit::Plain(_) => return Err(":db.error/internal a constant has no type".into()),
            },
        };
        let datoms = self.datoms(attr.ty, Some(attr.entid), false);
        let value = format!("(SELECT g.v FROM ({datoms}) AS g WHERE g.e = {entity} LIMIT 1)");
        let default_ty = default.ty();
        let default = self.params.scalar(default);
        if default_ty == attr.ty {
            let alias = self.lateral(b, &[(format!("COALESCE({value}, {default})"), "v")]);
            return self.unify(b, var, Term::One(format!("{alias}.v"), attr.ty));
        }
        // The value or a default of another type: a value of mixed type.
        let v = self.lateral(b, &[(value, "v")]);
        let columns: Vec<(String, &str)> = std::iter::once((
            format!(
                "CASE WHEN {v}.v IS NULL THEN {} ELSE {} END::SMALLINT",
                default_ty.tag(),
                attr.ty.tag()
            ),
            TAG,
        ))
        .chain(Ty::ALL.into_iter().map(|t| {
            let x = if t == attr.ty {
                format!("{v}.v")
            } else if t == default_ty {
                format!("CASE WHEN {v}.v IS NULL THEN {default} END")
            } else {
                format!("NULL::{}", t.sql())
            };
            (x, t.col())
        }))
        .collect();
        let alias = self.lateral(b, &columns);
        let ty = ColTy::One(attr.ty).merge(ColTy::One(default_ty));
        self.unify(b, var, Term::at(&format!("{alias}."), ty))
    }

    /// `ground`: a given value, or given rows, as in `:in`.
    fn ground(&mut self, b: &mut Body, f: &WhereFn, rows: &mut Vec<Rows>) -> Result<(), Error> {
        let [arg] = f.args.as_slice() else {
            return Err(format!(
                ":db.error/fn-arity ground requires exactly 1 argument, got {}. \
                 Example: [(ground 42) ?x] or [(ground [1 2 3]) [?x ...]]",
                f.args.len()
            )
            .into());
        };
        let items = |arg: &FnArg, form: &str, example: &str| -> Result<Vec<FnArg>, Error> {
            match arg {
                FnArg::Vector(items) => Ok(items.clone()),
                _ => Err(format!(
                    ":db.error/fn-arg ground {form} binding requires a vector value. \
                     Example: {example}"
                )
                .into()),
            }
        };
        let width = |form: &str, want: usize, got: usize| -> Result<(), Error> {
            if want == got {
                return Ok(());
            }
            Err(format!(
                ":db.error/fn-arg ground {form} binding requires {want}-tuples, got {got} elements."
            )
            .into())
        };
        let row = |items: &[FnArg]| {
            items
                .iter()
                .map(ground_value)
                .collect::<Result<Vec<_>, _>>()
        };
        let new = match &f.binding {
            Binding::BindScalar(v) => {
                let value = ground_value(arg)?;
                if !b.lits.contains_key(v.as_str()) && !b.env.contains_key(v.as_str()) {
                    b.lits.insert(v.to_string(), value.into());
                    return Ok(());
                }
                Rows {
                    vars: vec![Some(v.to_string())],
                    rows: vec![vec![value]],
                }
            }
            Binding::BindColl(v) => {
                let values = row(&items(arg, "collection", "[(ground [v1 v2 v3]) [?x ...]]")?)?;
                let kinds: HashSet<Option<Ty>> = values.iter().map(Lit::natural_type).collect();
                if kinds.len() > 1 {
                    return Err(
                        ":db.error/fn-arg ground does not support mixed-type collections. \
                                Use a single value type (all integers, all strings, all \
                                keywords, all floats, or all booleans)."
                            .into(),
                    );
                }
                Rows {
                    vars: vec![Some(v.to_string())],
                    rows: values.into_iter().map(|v| vec![v]).collect(),
                }
            }
            Binding::BindTuple(vars) => {
                let values = row(&items(arg, "tuple", "[(ground [v1 v2 v3]) [?x ?y ?z]]")?)?;
                width("tuple", vars.len(), values.len())?;
                Rows {
                    vars: var_names(vars),
                    rows: vec![values],
                }
            }
            Binding::BindRel(vars) => {
                let example = "[(ground [[v1 v2] [v3 v4]]) [[?x ?y]]]";
                let mut rows = Vec::new();
                for r in items(arg, "relation", example)? {
                    let values = row(&items(&r, "relation", example)?)?;
                    width("relation", vars.len(), values.len())?;
                    rows.push(values);
                }
                Rows {
                    vars: var_names(vars),
                    rows,
                }
            }
        };
        rows.push(new);
        Ok(())
    }
}

/// The type that a type clause among `clauses` gives `var`.
fn named_type(var: &str, clauses: &[WhereClause]) -> Option<Ty> {
    clauses.iter().find_map(|c| match c {
        WhereClause::TypeAnnotation(t) if t.variable.as_str() == var => annotated_type(t).ok(),
        _ => None,
    })
}

fn annotated_type(t: &TypeAnnotation) -> Result<Ty, Error> {
    let name = t.value_type.to_string();
    name.strip_prefix(":db.type/")
        .and_then(Ty::from_name)
        .ok_or_else(|| format!(":db.error/unknown-type {name} is not a value type.").into())
}

/// The one variable that a function's result is bound to.
fn scalar_binding(f: &WhereFn) -> Result<&Variable, Error> {
    match &f.binding {
        Binding::BindScalar(v) => Ok(v),
        _ => Err(format!(
            ":db.error/fn-binding Function '{0}' requires a scalar binding, one variable. \
             Example: [({0} ...) ?result]",
            f.operator.0
        )
        .into()),
    }
}

/// Every rule invocation in `clauses`, also in a `not` or an `or`.
fn rule_calls(clauses: &[WhereClause]) -> Vec<&RuleInvocation> {
    clauses
        .iter()
        .flat_map(|c| match c {
            WhereClause::RuleExpr(r) => vec![r],
            WhereClause::NotJoin(n) => rule_calls(&n.clauses),
            WhereClause::OrJoin(o) => o
                .clauses
                .iter()
                .flat_map(|arm| match arm {
                    edn::query::OrWhereClause::Clause(c) => rule_calls(std::slice::from_ref(c)),
                    edn::query::OrWhereClause::And(cs) => rule_calls(cs),
                })
                .collect(),
            _ => Vec::new(),
        })
        .collect()
}

/// A rule head takes variables only, as in Datomic, and every clause of a
/// rule takes as many.
fn check_head(name: &str, clause: &RuleClause, arity: usize) -> Result<(), Error> {
    let args = &clause.head.args;
    if args.len() != arity {
        return Err(format!(
            ":db.error/invalid-rule The clauses of rule '{name}' have different numbers of \
             arguments: {arity} and {}.",
            args.len()
        )
        .into());
    }
    let Some(arg) = args.iter().find(|a| a.as_variable().is_none()) else {
        return Ok(());
    };
    let arg = match arg {
        FnArg::Constant(NonIntegerConstant::Text(s)) => format!("{:?}", s.as_str()),
        FnArg::Constant(NonIntegerConstant::Boolean(b)) => b.to_string(),
        FnArg::Constant(NonIntegerConstant::Float(f)) => f.to_string(),
        a => a.to_string(),
    };
    Err(format!(
        ":db.error/invalid-rule The head of rule '{name}' has the argument {arg}; a rule head \
         takes variables only. To match a constant, bind a variable in the body, \
         [({name} ?e ?x) [?e :attr ?x]], and invoke ({name} ?e {arg})."
    )
    .into())
}

/// `name` as part of an SQL identifier that needs no quotes.
fn sql_word(name: &str) -> String {
    name.chars()
        .take(40)
        .map(|c| match c.to_ascii_lowercase() {
            c if c.is_ascii_alphanumeric() => c,
            _ => '_',
        })
        .collect()
}

pub(crate) fn var_names(vars: &[VariableOrPlaceholder]) -> Vec<Option<String>> {
    vars.iter()
        .map(|v| v.var().map(ToString::to_string))
        .collect()
}

fn keyword(k: &edn::Keyword) -> Lit {
    let ident = k.to_string();
    Lit::Exact(Scalar::Kw(ident.trim_start_matches(':').to_string()))
}

fn constant(c: &NonIntegerConstant) -> Result<Lit, Error> {
    Ok(Lit::Exact(match c {
        NonIntegerConstant::Boolean(b) => Scalar::Bool(*b),
        NonIntegerConstant::Float(f) => Scalar::Double(f.into_inner()),
        NonIntegerConstant::Text(s) => Scalar::Str(s.as_ref().clone()),
        NonIntegerConstant::Instant(t) => Scalar::Instant(t.timestamp_micros()),
        NonIntegerConstant::Uuid(u) => Scalar::Uuid(*u),
        NonIntegerConstant::BigInteger(_) => {
            return Err(
                ":db.error/unsupported-constant BigInteger constants are not supported in \
                 queries. Use a regular integer (long) value instead."
                    .into(),
            )
        }
    }))
}

/// A constant argument of a predicate, function or rule.
pub(crate) fn literal(arg: &FnArg) -> Result<Lit, Error> {
    match arg {
        FnArg::EntidOrInteger(n) => Ok(Lit::Exact(Scalar::Long(*n))),
        FnArg::IdentOrKeyword(k) => Ok(keyword(k)),
        FnArg::Constant(c) => constant(c),
        FnArg::Variable(_) | FnArg::SrcVar(_) | FnArg::Vector(_) => Err(format!(
            ":db.error/unsupported-pred-arg Unsupported argument {arg}. Supported: variables \
             (?x), numbers, strings, keywords, booleans, instants and uuids."
        )
        .into()),
    }
}

fn ground_value(arg: &FnArg) -> Result<Lit, Error> {
    match arg {
        FnArg::Vector(_) => Err(
            ":db.error/fn-arg ground does not accept nested vectors except in the relation form \
             [(ground [[v1 v2] [v3 v4]]) [[?x ?y]]]."
                .into(),
        ),
        FnArg::Variable(_) | FnArg::SrcVar(_) => Err(
            ":db.error/fn-arg ground arguments must be constants, not variables or source vars."
                .into(),
        ),
        arg => literal(arg),
    }
}
