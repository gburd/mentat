//! Scopes and alternatives of a `:where`, before any SQL.
//!
//! [`disjuncts`] turns a clause list into the list of its alternatives, each
//! a plain conjunction: an `or` is distributed over the clauses beside it.
//! A variable an `or-join` or `not-join` does not list is its own, so it gets
//! a fresh name here and can't meet an outer variable of the same name later.

use crate::functions::value::Error;
use edn::query::{
    Binding, ContainsVariables, FnArg, NotJoin, OrJoin, OrWhereClause, Pattern,
    PatternNonValuePlace, PatternValuePlace, Predicate, RuleInvocation, TypeAnnotation, UnifyVars,
    Variable, VariableOrPlaceholder, WhereClause, WhereFn,
};
use std::collections::{BTreeSet, HashMap};

/// The most alternatives one clause list may have: each is a query of its own.
const MAX_DISJUNCTS: usize = 256;

type Renames = HashMap<Variable, Variable>;

/// A variable's name as the user wrote it. A fresh name is the user's, then
/// '#' (which EDN has in no symbol) and a number.
pub(crate) fn shown(var: &str) -> &str {
    var.split('#').next().unwrap_or(var)
}

/// The alternatives of `clauses`. None of them contains an `or`; a `not` in
/// them may still hold one. `fresh` numbers the fresh names.
pub(crate) fn disjuncts(
    clauses: &[WhereClause],
    fresh: &mut usize,
) -> Result<Vec<Vec<WhereClause>>, Error> {
    let mut out: Vec<Vec<WhereClause>> = vec![Vec::new()];
    for clause in clauses {
        let arms = match clause {
            WhereClause::OrJoin(or) => {
                let mut arms = Vec::new();
                for arm in &or.clauses {
                    let arm = match arm {
                        OrWhereClause::Clause(c) => std::slice::from_ref(c),
                        OrWhereClause::And(cs) => cs.as_slice(),
                    };
                    arms.extend(disjuncts(&own_names(arm, &or.unify_vars, fresh), fresh)?);
                }
                arms
            }
            WhereClause::NotJoin(not) => vec![vec![WhereClause::NotJoin(NotJoin::new(
                not.unify_vars.clone(),
                own_names(&not.clauses, &not.unify_vars, fresh),
            ))]],
            c => vec![vec![c.clone()]],
        };
        if out.len() * arms.len() > MAX_DISJUNCTS {
            return Err(format!(
                ":db.error/query-too-large The or clauses of this query combine to more than \
                 {MAX_DISJUNCTS} alternatives. Move some of them into a rule."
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

/// `clauses` with a fresh name for each variable that `listed` leaves out.
fn own_names(clauses: &[WhereClause], listed: &UnifyVars, fresh: &mut usize) -> Vec<WhereClause> {
    let UnifyVars::Explicit(listed) = listed else {
        return clauses.to_vec();
    };
    let mut names = Renames::new();
    for var in clauses.iter().flat_map(|c| c.collect_mentioned_variables()) {
        if !listed.contains(&var) && !names.contains_key(&var) {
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
