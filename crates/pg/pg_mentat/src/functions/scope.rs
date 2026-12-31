//! Scopes and alternatives of a `:where`.
//!
//! [`Compiler::alternatives`] turns a clause list into the list of its
//! alternatives, each a conjunction: an `or` is distributed over the clauses
//! beside it.  A variable an `or-join` or `not-join` does not list is its own,
//! so it gets a fresh name here and can't meet an outer variable of the same
//! name later.
//!
//! PostgreSQL plans each alternative by itself, which gives the best plan for
//! a few and takes minutes for hundreds.  A query with many keeps an `or` as
//! one clause where that has the same meaning: a table of its variables
//! ([`Compiler::or_table`]), or a condition ([`Compiler::or_condition`]).

use crate::functions::compile::{all_mistyped, Body, Compiler};
use crate::functions::term::{ColTy, Term, FALSE};
use crate::functions::value::{Error, Lit, Ty};
use edn::query::{
    Binding, ContainsVariables, FnArg, NotJoin, OrJoin, OrWhereClause, ParsedQuery, Pattern,
    PatternNonValuePlace, PatternValuePlace, Predicate, RuleInvocation, TypeAnnotation, UnifyVars,
    Variable, VariableOrPlaceholder, WhereClause, WhereFn,
};
use std::collections::{BTreeSet, HashMap};

/// A query that distributing its `or`s expands to more alternatives than this,
/// or to more conjunctions with those inside its `not`s, is compiled compactly.
const MANY_ALTERNATIVES: usize = 16;
const MANY_CONJUNCTIONS: usize = 64;

/// The most alternatives that several `or`s of one clause list may combine to.
const MAX_ALTERNATIVES: usize = 256;

/// The deepest that `not`s may be inside each other: PostgreSQL's memory to plan
/// them grows with the square of this.
const MAX_NESTED_NOTS: usize = 50;

/// The most parts a query may expand to ([`Compiler::grow`]).
const MAX_PARTS: usize = 1000;

const ADVICE: &str = "An or is not expanded if each of its branches binds all of its variables \
                      with patterns. Write it so, or move it into a rule.";

type Renames = HashMap<Variable, Variable>;

/// A variable's name as the user wrote it. A fresh name is the user's, then
/// '#' (which EDN has in no symbol) and a number.
pub(crate) fn shown(var: &str) -> &str {
    var.split('#').next().unwrap_or(var)
}

/// The clauses of a branch of an `or`.
fn branch(arm: &OrWhereClause) -> &[WhereClause] {
    match arm {
        OrWhereClause::Clause(c) => std::slice::from_ref(c),
        OrWhereClause::And(cs) => cs,
    }
}

/// The conjunctions of a statement by the number of tables each joins, with
/// all from [`GEQO_THRESHOLD`] in the last place.
#[derive(Clone, Copy, Default)]
pub(crate) struct Joins([usize; GEQO_THRESHOLD + 1]);

/// PostgreSQL's default geqo_threshold: it tries every order of fewer tables,
/// and searches for a good order of as many or more.
const GEQO_THRESHOLD: usize = 12;

/// The planner memory, in MB, that a statement of several conjunctions may
/// take before its joins are ordered with less effort.
const MAX_PLAN_MB: f64 = 200.0;

impl Joins {
    pub(crate) fn add(&mut self, tables: usize) {
        self.0[tables.min(GEQO_THRESHOLD)] += 1;
    }

    pub(crate) fn add_all(&mut self, other: &Joins) {
        for (n, more) in self.0.iter_mut().zip(other.0) {
            *n = n.saturating_add(more);
        }
    }

    pub(crate) fn since(&self, before: &Joins) -> Joins {
        let mut left = *self;
        for (n, less) in left.0.iter_mut().zip(before.0) {
            *n = n.saturating_sub(less);
        }
        left
    }

    /// About how much memory planning takes, in MB: measured on patterns of one
    /// entity, which can be joined in any order. A table more takes 2.8 times
    /// as much, up to the threshold.
    fn plan_mb(&self, threshold: usize) -> f64 {
        let one = |n: usize| {
            if n < threshold {
                0.6 * 2.8f64.powi(n as i32 - 4)
            } else {
                3.0
            }
        };
        self.0
            .iter()
            .enumerate()
            .map(|(n, count)| *count as f64 * one(n))
            .sum()
    }

    /// The geqo_threshold to plan the statement with: None for the server's
    /// own, or an error if it is too large with any.
    pub(crate) fn threshold(&self) -> Result<Option<usize>, f64> {
        let large: usize = self.0[6..].iter().sum();
        if large < 2 || self.plan_mb(GEQO_THRESHOLD) <= MAX_PLAN_MB && large <= MANY_ALTERNATIVES {
            return Ok(None);
        }
        let fits = |threshold: &usize| self.plan_mb(*threshold) <= MAX_PLAN_MB;
        (6..=GEQO_THRESHOLD)
            .rev()
            .find(fits)
            .map(Some)
            .ok_or_else(|| self.plan_mb(6))
    }
}

/// What a clause list expands to with every `or` distributed.
#[derive(Clone, Copy)]
struct Expansion {
    /// Its alternatives.
    alternatives: usize,
    /// The conjunctions of the `not`s in all of them.
    inside: usize,
    /// Its parts as written ([`Compiler::grow`]).
    written: usize,
    /// How many `or`s there are, on this level and below.
    ors: usize,
    /// How many `not`s are inside each other.
    nots: usize,
}

fn expansion(clauses: &[WhereClause]) -> Expansion {
    let mut all = Expansion {
        alternatives: 1,
        inside: 0,
        written: 1,
        ors: 0,
        nots: 0,
    };
    for clause in clauses {
        let (alternatives, inside) = match clause {
            WhereClause::OrJoin(or) => {
                all.ors += 1;
                let arms = or.clauses.iter().map(|arm| expansion(branch(arm)));
                arms.fold((0usize, 0usize), |(n, inside), arm| {
                    all.written += arm.written;
                    // An or in an or multiplies like one beside it.
                    all.ors += arm.ors;
                    all.nots = all.nots.max(arm.nots);
                    (
                        n.saturating_add(arm.alternatives),
                        inside.saturating_add(arm.inside),
                    )
                })
            }
            WhereClause::NotJoin(not) => {
                let not = expansion(&not.clauses);
                all.written += not.written;
                all.ors += 2 * not.ors;
                all.nots = all.nots.max(not.nots + 1);
                (1, not.alternatives.saturating_add(not.inside))
            }
            WhereClause::Pattern(p) => {
                all.written += scans(p);
                (1, 0)
            }
            _ => (1, 0),
        };
        let inside = inside.saturating_mul(all.alternatives);
        all.inside = all
            .inside
            .saturating_mul(alternatives)
            .saturating_add(inside);
        all.alternatives = all.alternatives.saturating_mul(alternatives);
    }
    all
}

/// How many tables a pattern reads: one, or one for each type.
fn scans(p: &Pattern) -> usize {
    match p.attribute {
        PatternNonValuePlace::Ident(_) | PatternNonValuePlace::Entid(_) => 1,
        _ => Ty::ALL.len(),
    }
}

impl Compiler<'_> {
    /// Decide how the query's `or`s are compiled, and how large it may get.
    pub(crate) fn plan_size(&mut self, parsed: &ParsedQuery) -> Result<(), Error> {
        let rules = parsed.rules.iter().flat_map(|r| &r.clauses);
        let lists = std::iter::once(&parsed.where_clauses).chain(rules.map(|c| &c.body));
        let sizes: Vec<Expansion> = lists.map(|clauses| expansion(clauses)).collect();
        if sizes.iter().any(|x| x.nots > MAX_NESTED_NOTS) {
            return Err(format!(
                ":db.error/query-too-large This query has more than {MAX_NESTED_NOTS} nots inside \
                 each other."
            )
            .into());
        }
        self.compact = sizes.iter().any(|x| {
            let conjunctions = x.alternatives.saturating_add(x.inside);
            x.ors > 0 && (x.alternatives > MANY_ALTERNATIVES || conjunctions > MANY_CONJUNCTIONS)
        });
        // One or beside other clauses makes the query as many times larger as
        // it has branches, and no more, however many those are.
        let ors: usize = sizes.iter().map(|x| x.ors).sum();
        self.max_parts = if ors > 1 {
            MAX_PARTS.max(sizes.iter().map(|x| x.written).sum())
        } else {
            usize::MAX
        };
        Ok(())
    }

    /// Count `parts` more parts of the statement: a conjunction or the scan of
    /// a table each. The memory and time that PostgreSQL takes to plan it grow
    /// with them.
    pub(crate) fn grow(&mut self, parts: usize) -> Result<(), Error> {
        pgrx::check_for_interrupts!();
        self.parts = self.parts.saturating_add(parts);
        self.check_size(self.parts)
    }

    /// The geqo_threshold to plan the finished statement with.
    pub(crate) fn geqo_threshold(&self) -> Result<Option<usize>, Error> {
        match self.joins.threshold() {
            Ok(threshold) => Ok(threshold),
            Err(_) if self.max_parts == usize::MAX => Ok(Some(6)),
            Err(mb) => Err(format!(
                ":db.error/query-too-large The or clauses of this query expand to more than can \
                 be planned (it would take about {mb:.0} MB of memory). {ADVICE}"
            )
            .into()),
        }
    }

    fn check_size(&self, parts: usize) -> Result<(), Error> {
        if parts <= self.max_parts {
            return Ok(());
        }
        Err(format!(
            ":db.error/query-too-large The or clauses of this query, and those in its not \
             clauses, expand to more than {} parts. {ADVICE}",
            self.max_parts
        )
        .into())
    }

    /// The alternatives of `clauses`, given the values `lits`.  A `not` in them
    /// may still hold an `or`; an `or` among them is one that
    /// [`Compiler::body`] can compile as it is.
    pub(crate) fn alternatives(
        &mut self,
        clauses: &[WhereClause],
        lits: &HashMap<String, Lit>,
    ) -> Result<Vec<Vec<WhereClause>>, Error> {
        let mut out: Vec<Vec<WhereClause>> = vec![Vec::new()];
        for clause in clauses {
            let arms = match clause {
                WhereClause::OrJoin(or) => {
                    let mut arms = Vec::new();
                    for arm in &or.clauses {
                        let arm = own_names(branch(arm), &or.unify_vars, &mut self.fresh);
                        arms.extend(self.alternatives(&arm, lits)?);
                        self.check_size(arms.len())?;
                    }
                    self.as_one_clause(or, arms, lits)
                }
                WhereClause::NotJoin(not) => vec![vec![WhereClause::NotJoin(NotJoin::new(
                    not.unify_vars.clone(),
                    own_names(&not.clauses, &not.unify_vars, &mut self.fresh),
                ))]],
                c => vec![vec![c.clone()]],
            };
            if out.len() > 1 && arms.len() > 1 && out.len() * arms.len() > MAX_ALTERNATIVES {
                return Err(format!(
                    ":db.error/query-too-large The or clauses of this query combine to more than \
                     {MAX_ALTERNATIVES} alternatives. {ADVICE}"
                )
                .into());
            }
            out = out
                .iter()
                .flat_map(|head| arms.iter().map(move |arm| [head.as_slice(), arm].concat()))
                .collect();
        }
        Ok(out)
    }

    /// `arms`, the alternatives of `or`, as a single one if the query is
    /// compiled compactly and it can stay one clause.
    fn as_one_clause(
        &self,
        or: &OrJoin,
        arms: Vec<Vec<WhereClause>>,
        lits: &HashMap<String, Lit>,
    ) -> Vec<Vec<WhereClause>> {
        if !self.compact || arms.len() < 2 {
            return arms;
        }
        let vars = if arms.iter().all(|arm| is_condition(arm)) {
            Some(BTreeSet::new())
        } else {
            self.table_variables(or, &arms, lits)
        };
        let Some(vars) = vars else { return arms };
        let arms = arms.into_iter().map(OrWhereClause::And).collect();
        let or = OrJoin::new(UnifyVars::Explicit(vars), arms);
        vec![vec![WhereClause::OrJoin(or)]]
    }

    /// The columns of `or` as a table, or None if it can't be one.  Its
    /// branches need nothing of the clauses beside it if each binds all of its
    /// variables, and it means the same if they give a variable one type: what
    /// a value compares with depends on whether its type is known.
    fn table_variables(
        &self,
        or: &OrJoin,
        arms: &[Vec<WhereClause>],
        lits: &HashMap<String, Lit>,
    ) -> Option<BTreeSet<Variable>> {
        let mut vars = match &or.unify_vars {
            UnifyVars::Explicit(vars) => vars.clone(),
            UnifyVars::Implicit => shared(or.clauses.iter().flat_map(branch)),
        };
        let types = |v: &Variable| -> Vec<Option<ColTy>> {
            arms.iter().map(|arm| self.bound_type(v, arm)).collect()
        };
        // Each branch knows a given value by itself.
        vars.retain(|v| !lits.contains_key(v.as_str()) || types(v).iter().any(Option::is_some));
        let only_binds =
            |c: &WhereClause| matches!(c, WhereClause::Pattern(_) | WhereClause::RuleExpr(_));
        let only_bind = arms.iter().flatten().all(only_binds);
        let one_type = |v: &Variable| {
            let types = types(v);
            let known = match types[0] {
                Some(ColTy::One(_)) => true,
                Some(_) => only_bind,
                None => false,
            };
            known && types.iter().all(|t| *t == types[0])
        };
        let retyped = |c: &WhereClause| matches!(c, WhereClause::TypeAnnotation(_));
        let usable = !arms.iter().flatten().any(retyped)
            && !arms.iter().any(|arm| self.calls_rule_in_progress(arm))
            && vars.iter().all(one_type);
        usable.then_some(vars)
    }

    /// The type that the patterns and rules among `clauses` give `var`, if they
    /// bind it.
    fn bound_type(&self, var: &Variable, clauses: &[WhereClause]) -> Option<ColTy> {
        let types = clauses.iter().filter_map(|clause| match clause {
            WhereClause::Pattern(p) => p.collect_mentioned_variables().contains(var).then(|| {
                let ty = self.place_type(var.as_str(), std::slice::from_ref(clause));
                ty.map_or(ColTy::Any, ColTy::One)
            }),
            WhereClause::RuleExpr(r) => {
                let place = r.args.iter().position(|a| a.as_variable() == Some(var))?;
                self.rule_types(&r.name.0)?.get(place).copied()
            }
            WhereClause::OrJoin(o) => self.bound_type(var, branch(o.clauses.first()?)),
            _ => None,
        });
        types.reduce(|a, b| match a {
            ColTy::One(_) => a,
            _ => b,
        })
    }

    /// Add an `or` that [`Compiler::alternatives`] kept to the conjunction `b`.
    pub(crate) fn or(&mut self, b: &mut Body, or: &OrJoin) -> Result<(), Error> {
        let UnifyVars::Explicit(vars) = &or.unify_vars else {
            return Err(":db.error/internal an or was not expanded".into());
        };
        if or.clauses.iter().all(|arm| is_condition(branch(arm))) {
            let condition = self.or_condition(b, or)?;
            b.conds.push(condition);
            return Ok(());
        }
        let vars: Vec<&str> = vars.iter().map(Variable::as_str).collect();
        let (table, names, types) = self.or_table(b, &vars, or)?;
        let alias = self.alias('o');
        let columns: Vec<Term> = (0..vars.len())
            .map(|i| Term::at(&format!("{alias}.c{i}_"), types[i]))
            .collect();
        let table = format!("({table}) AS {alias}{names}");
        // Its rows repeat where several branches match. If the clauses beside
        // it bind its variables, it only has to have a row. (PostgreSQL can't
        // turn such a condition on a variable from outside of a not into a
        // join, so that is one from the start.)
        let bound: Option<Vec<&Term>> = vars
            .iter()
            .map(|v| b.env.get(*v).filter(|_| !b.foreign.contains(*v)))
            .collect();
        if let Some(bound) = bound {
            let same: Vec<String> = bound.iter().zip(&columns).map(|(x, c)| x.same(c)).collect();
            let on = if same.is_empty() {
                String::new()
            } else {
                format!(" WHERE {}", same.join(" AND "))
            };
            b.conds.push(format!("EXISTS (SELECT 1 FROM {table}{on})"));
            return Ok(());
        }
        b.from.push(table);
        b.multiplies = true;
        for (v, column) in vars.into_iter().zip(columns) {
            self.unify(b, v, column)?;
        }
        Ok(())
    }

    /// The branches of an `or` as a UNION ALL, the names of its columns and the
    /// types of `vars` in it.
    fn or_table(
        &mut self,
        b: &mut Body,
        vars: &[&str],
        or: &OrJoin,
    ) -> Result<(String, String, Vec<ColTy>), Error> {
        let given = b.given_only();
        let mut rows: Vec<(Vec<Term>, Body)> = Vec::new();
        for arm in &or.clauses {
            let body = self.body(branch(arm), &given, &[])?;
            let mut terms = Vec::new();
            for v in vars {
                let term = self.term(&body, v)?;
                terms.push(term.ok_or(":db.error/internal an or branch binds too little")?);
            }
            rows.push((terms, body));
        }
        if let Some(error) = all_mistyped(rows.iter().map(|(_, body)| body)) {
            b.mistyped(error);
        } else if rows.iter().all(|(_, body)| body.is_empty()) {
            b.conds.push(FALSE.to_string());
        }
        let types: Vec<ColTy> = (0..vars.len())
            .map(|i| {
                let types = rows.iter().map(|(terms, _)| terms[i].ty());
                types.reduce(ColTy::merge).unwrap_or(ColTy::Any)
            })
            .collect();
        let selects: Vec<String> = rows
            .iter()
            .map(|(terms, body)| {
                let columns = terms.iter().zip(&types).flat_map(|(t, ty)| t.columns(*ty));
                let columns: Vec<String> = columns.collect();
                format!("SELECT {}{}", columns.join(", "), body.tail())
            })
            .collect();
        let names: Vec<String> = types
            .iter()
            .enumerate()
            .flat_map(|(i, ty)| {
                let columns = ty.columns().into_iter();
                columns.map(move |c| format!("c{i}_{c}"))
            })
            .collect();
        let names = if names.is_empty() {
            String::new()
        } else {
            format!("({})", names.join(", "))
        };
        Ok((selects.join(" UNION ALL "), names, types))
    }

    /// An `or` of predicates as an SQL condition.
    fn or_condition(&mut self, b: &Body, or: &OrJoin) -> Result<String, Error> {
        let mut any = Vec::new();
        for arm in &or.clauses {
            let mut all = Vec::new();
            for clause in branch(arm) {
                match clause {
                    WhereClause::Pred(p) => all.push(self.predicate(b, p)?),
                    WhereClause::OrJoin(or) => all.push(self.or_condition(b, or)?),
                    _ => {}
                }
            }
            any.push(format!("({})", all.join(" AND ")));
        }
        Ok(format!("({})", any.join(" OR ")))
    }
}

/// Whether a branch of an `or` only tests variables that other clauses bind.
fn is_condition(arm: &[WhereClause]) -> bool {
    let tests = |clause: &WhereClause| match clause {
        WhereClause::Pred(_) => true,
        WhereClause::OrJoin(or) => or.clauses.iter().all(|arm| is_condition(branch(arm))),
        _ => false,
    };
    !arm.is_empty() && arm.iter().all(tests)
}

/// The variables of `clauses` that are not a join's own.
fn shared<'c>(clauses: impl Iterator<Item = &'c WhereClause>) -> BTreeSet<Variable> {
    clauses
        .flat_map(|clause| match clause {
            WhereClause::OrJoin(OrJoin {
                unify_vars: UnifyVars::Explicit(vars),
                ..
            })
            | WhereClause::NotJoin(NotJoin {
                unify_vars: UnifyVars::Explicit(vars),
                ..
            }) => vars.clone(),
            WhereClause::OrJoin(or) => shared(or.clauses.iter().flat_map(branch)),
            WhereClause::NotJoin(not) => shared(not.clauses.iter()),
            clause => clause.collect_mentioned_variables(),
        })
        .collect()
}

/// `clauses` with a fresh name for each variable that `listed` leaves out.
fn own_names(clauses: &[WhereClause], listed: &UnifyVars, fresh: &mut usize) -> Vec<WhereClause> {
    let UnifyVars::Explicit(listed) = listed else {
        return clauses.to_vec();
    };
    let mut names = Renames::new();
    for var in shared(clauses.iter()) {
        if !listed.contains(&var) {
            *fresh += 1;
            let name = Variable::from_valid_name(&format!("{}#{fresh}", shown(var.as_str())));
            names.insert(var, name);
        }
    }
    clauses.iter().map(|c| rename(c, &names)).collect()
}

fn rename_var(v: &Variable, names: &Renames) -> Variable {
    names.get(v).unwrap_or(v).clone()
}

fn rename_place(p: &PatternNonValuePlace, names: &Renames) -> PatternNonValuePlace {
    match p {
        PatternNonValuePlace::Variable(v) => PatternNonValuePlace::Variable(rename_var(v, names)),
        p => p.clone(),
    }
}

fn rename_args(args: &[FnArg], names: &Renames) -> Vec<FnArg> {
    args.iter()
        .map(|a| match a {
            FnArg::Variable(v) => FnArg::Variable(rename_var(v, names)),
            FnArg::Vector(items) => FnArg::Vector(rename_args(items, names)),
            a => a.clone(),
        })
        .collect()
}

fn rename_binding(b: &Binding, names: &Renames) -> Binding {
    let all = |vars: &[VariableOrPlaceholder]| {
        vars.iter()
            .map(|v| match v {
                VariableOrPlaceholder::Variable(v) => {
                    VariableOrPlaceholder::Variable(rename_var(v, names))
                }
                VariableOrPlaceholder::Placeholder => VariableOrPlaceholder::Placeholder,
            })
            .collect()
    };
    match b {
        Binding::BindScalar(v) => Binding::BindScalar(rename_var(v, names)),
        Binding::BindColl(v) => Binding::BindColl(rename_var(v, names)),
        Binding::BindTuple(vars) => Binding::BindTuple(all(vars)),
        Binding::BindRel(vars) => Binding::BindRel(all(vars)),
    }
}

/// The renames that reach inside a nested join, and its renamed variable
/// list: the names it doesn't list are its own, so they stay.
fn inner_scope(vars: &UnifyVars, names: &Renames) -> (UnifyVars, Renames) {
    let UnifyVars::Explicit(listed) = vars else {
        return (UnifyVars::Implicit, names.clone());
    };
    let inner: Renames = names
        .iter()
        .filter(|(from, _)| listed.contains(from))
        .map(|(from, to)| (from.clone(), to.clone()))
        .collect();
    let listed: BTreeSet<Variable> = listed.iter().map(|v| rename_var(v, names)).collect();
    (UnifyVars::Explicit(listed), inner)
}

fn rename(clause: &WhereClause, names: &Renames) -> WhereClause {
    let all = |cs: &[WhereClause], names: &Renames| cs.iter().map(|c| rename(c, names)).collect();
    match clause {
        WhereClause::Pattern(p) => WhereClause::Pattern(Pattern {
            source: p.source.clone(),
            entity: rename_place(&p.entity, names),
            attribute: rename_place(&p.attribute, names),
            value: match &p.value {
                PatternValuePlace::Variable(v) => PatternValuePlace::Variable(rename_var(v, names)),
                v => v.clone(),
            },
            tx: rename_place(&p.tx, names),
            added: rename_place(&p.added, names),
        }),
        WhereClause::Pred(p) => WhereClause::Pred(Predicate {
            operator: p.operator.clone(),
            args: rename_args(&p.args, names),
        }),
        WhereClause::WhereFn(f) => WhereClause::WhereFn(WhereFn {
            operator: f.operator.clone(),
            args: rename_args(&f.args, names),
            binding: rename_binding(&f.binding, names),
        }),
        WhereClause::RuleExpr(r) => WhereClause::RuleExpr(RuleInvocation {
            name: r.name.clone(),
            args: rename_args(&r.args, names),
        }),
        WhereClause::TypeAnnotation(t) => WhereClause::TypeAnnotation(TypeAnnotation {
            value_type: t.value_type.clone(),
            variable: rename_var(&t.variable, names),
        }),
        WhereClause::NotJoin(n) => {
            let (vars, inner) = inner_scope(&n.unify_vars, names);
            WhereClause::NotJoin(NotJoin::new(vars, all(&n.clauses, &inner)))
        }
        WhereClause::OrJoin(o) => {
            let (vars, inner) = inner_scope(&o.unify_vars, names);
            let arms = o
                .clauses
                .iter()
                .map(|arm| match arm {
                    OrWhereClause::Clause(c) => OrWhereClause::Clause(rename(c, &inner)),
                    OrWhereClause::And(cs) => OrWhereClause::And(all(cs, &inner)),
                })
                .collect();
            WhereClause::OrJoin(OrJoin::new(vars, arms))
        }
    }
}
