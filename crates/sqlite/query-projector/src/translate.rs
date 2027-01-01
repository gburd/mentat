// Copyright 2016-2018 Mozilla
//
// Licensed under the Apache License, Version 2.0 (the "License"); you may not use
// this file except in compliance with the License. You may obtain a copy of the
// License at http://www.apache.org/licenses/LICENSE-2.0
// Unless required by applicable law or agreed to in writing, software distributed
// under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR
// CONDITIONS OF ANY KIND, either express or implied. See the License for the
// specific language governing permissions and limitations under the License.

use core_traits::{ValueType, ValueTypeSet};

use mentat_core::{SQLTypeAffinity, SQLValueType, SQLValueTypeSet, Schema, ValueTypeTag};

use mentat_core::util::Either;

use edn::query::{Element, Limit, Variable};

use mentat_query_algebrizer::{
    AlgebraicQuery, Column, ColumnAlternation, ColumnConstraint, ColumnConstraintOrAlternation,
    ColumnIntersection, ColumnName, ComputedTable, ConjoiningClauses, DatomsColumn, DatomsTable,
    OrderBy, QualifiedAlias, QueryValue, SourceAlias, TableAlias, VariableColumn,
};

use mentat_core::HasSchema;
use query_projector_traits::aggregates::{SimpleAggregation, SimpleAggregationOp};

use crate::project::{holds_longs_and_doubles, storage_class_name};
use crate::{
    projected_column_for_var, query_projection, CombinedProjection, ConstantProjector, Projector,
};

use mentat_query_sql::{
    ColumnOrExpression, Constraint, Expression, FromClause, GroupBy, Op, ProjectedColumn,
    Projection, SelectQuery, TableList, TableOrSubquery, Values,
};

use std::collections::{BTreeMap, BTreeSet};

use query_projector_traits::errors::ProjectorError;

use super::Result;

trait ToConstraint {
    fn to_constraint(self) -> Result<Constraint>;
}

trait ToColumn {
    fn to_column(self) -> ColumnOrExpression;
}

impl ToColumn for QualifiedAlias {
    fn to_column(self) -> ColumnOrExpression {
        ColumnOrExpression::Column(self)
    }
}

impl ToConstraint for ColumnIntersection {
    fn to_constraint(self) -> Result<Constraint> {
        Ok(Constraint::And {
            constraints: self
                .into_iter()
                .map(|x| x.to_constraint())
                .collect::<Result<_>>()?,
        })
    }
}

impl ToConstraint for ColumnAlternation {
    fn to_constraint(self) -> Result<Constraint> {
        Ok(Constraint::Or {
            constraints: self
                .into_iter()
                .map(|x| x.to_constraint())
                .collect::<Result<_>>()?,
        })
    }
}

impl ToConstraint for ColumnConstraintOrAlternation {
    fn to_constraint(self) -> Result<Constraint> {
        use self::ColumnConstraintOrAlternation::*;
        match self {
            Alternation(alt) => alt.to_constraint(),
            Constraint(c) => c.to_constraint(),
        }
    }
}

fn affinity_count(tag: i32) -> usize {
    ValueTypeSet::any()
        .into_iter()
        .filter(|t| t.value_type_tag() == tag)
        .count()
}

fn type_constraint(
    value: &QualifiedAlias,
    type_tag: &QualifiedAlias,
    tag: i32,
    affinities: Vec<SQLTypeAffinity>,
) -> Constraint {
    let check_type_tag = Constraint::equal(
        type_tag.clone().to_column(),
        ColumnOrExpression::Integer(tag),
    );
    // The tag is enough, unless it also stands for a type that isn't wanted.
    if affinities.is_empty() || affinities.len() == affinity_count(tag) {
        return check_type_tag;
    }
    let check_affinities = Constraint::Or {
        constraints: affinities
            .into_iter()
            .map(|affinity| Constraint::TypeCheck {
                value: value.clone().to_column(),
                affinity,
            })
            .collect(),
    };
    Constraint::And {
        constraints: vec![check_type_tag, check_affinities],
    }
}

// Returns a map of tags to a vector of all the possible affinities that those tags can represent
// given the types in `value_types`.
fn possible_affinities(value_types: ValueTypeSet) -> BTreeMap<ValueTypeTag, Vec<SQLTypeAffinity>> {
    let mut result = BTreeMap::new();
    for ty in value_types {
        let (tag, affinity_to_check) = ty.sql_representation();
        let affinities = result.entry(tag).or_insert_with(Vec::new);
        if let Some(affinity) = affinity_to_check {
            affinities.push(affinity);
        }
    }
    result
}

impl ToConstraint for ColumnConstraint {
    fn to_constraint(self) -> Result<Constraint> {
        use self::ColumnConstraint::*;
        Ok(match self {
            Equals(qa, QueryValue::Entid(entid)) => {
                Constraint::equal(qa.to_column(), ColumnOrExpression::Entid(entid))
            }

            Equals(qa, QueryValue::TypedValue(tv)) => {
                Constraint::equal(qa.to_column(), ColumnOrExpression::Value(tv))
            }

            #[allow(deprecated)]
            Equals(qa, QueryValue::PrimitiveLong(value)) => {
                let mut value_types = ValueTypeSet::of_numeric_and_instant_types();
                value_types.insert(ValueType::Ref);
                Constraint::And {
                    constraints: vec![
                        Constraint::equal(qa.clone().to_column(), ColumnOrExpression::Long(value)),
                        HasTypes {
                            value: qa,
                            value_types,
                        }
                        .to_constraint()?,
                    ],
                }
            }

            Equals(left, QueryValue::Column(right)) => {
                Constraint::equal(left.to_column(), right.to_column())
            }

            Inequality {
                operator,
                left,
                right,
            } => Constraint::Infix {
                op: Op(operator.to_sql_operator()),
                left: left.into(),
                right: right.into(),
            },

            StringMatch {
                op,
                value,
                keyword,
                pattern,
            } => Constraint::StringMatch {
                op,
                value: value.into(),
                keyword,
                pattern: pattern.into(),
            },

            Matches { text, value, query } => Constraint::Matches {
                text: text.to_column(),
                value: value.to_column(),
                query: query.into(),
            },
            HasTypes { value, value_types } => {
                let tag = value
                    .type_tag()
                    .ok_or_else(|| ProjectorError::NoTypeAvailable(format!("{value:?}")))?;
                Constraint::Or {
                    constraints: possible_affinities(value_types)
                        .into_iter()
                        .map(|(t, affinities)| type_constraint(&value, &tag, t, affinities))
                        .collect(),
                }
            }

            SameStorageClass(left, right) => {
                Constraint::SameStorageClass(left.to_column(), right.to_column())
            }

            NotExists(computed_table) => {
                let subquery = table_for_computed(computed_table, TableAlias::new())?;
                Constraint::NotExists { subquery }
            }
        })
    }
}

pub enum ProjectedSelect {
    Constant(ConstantProjector),
    Query {
        query: Box<SelectQuery>,
        projector: Box<dyn Projector>,
    },
}

// Nasty little hack to let us move out of indexed context.
struct ConsumableVec<T> {
    inner: Vec<Option<T>>,
}

impl<T> From<Vec<T>> for ConsumableVec<T> {
    fn from(vec: Vec<T>) -> ConsumableVec<T> {
        ConsumableVec {
            inner: vec.into_iter().map(Some).collect(),
        }
    }
}

impl<T> ConsumableVec<T> {
    fn take_dangerously(&mut self, i: usize) -> T {
        self.inner[i]
            .take()
            .expect("each value to only be fetched once")
    }
}

fn table_for_computed(computed: ComputedTable, alias: TableAlias) -> Result<TableOrSubquery> {
    Ok(match computed {
        ComputedTable::Union {
            projection,
            type_extraction,
            arms,
        } => {
            // The projection list for each CC must have the same shape and the same names.
            // The values we project might be fixed or they might be columns.
            // A variable the arms bind to longs or doubles also projects its storage class, so
            // the UNION keeps 5 and 5.0 apart (#391).  One of them is enough: an arm's column can
            // hold values that the variable can't, and only the enclosing query drops those.
            let mixed: Vec<Variable> = projection
                .iter()
                .filter(|var| {
                    let types = arms.iter().fold(ValueTypeSet::none(), |t, cc| {
                        t.union(cc.known_type_set(var))
                    });
                    type_extraction.contains(var)
                        && (types.contains(ValueType::Long) || types.contains(ValueType::Double))
                })
                .cloned()
                .collect();
            TableOrSubquery::Union(
                arms.into_iter()
                    .map(|cc| {
                        // We're going to end up with the variables being projected and also some
                        // type tag columns.
                        let mut columns: Vec<ProjectedColumn> =
                            Vec::with_capacity(projection.len() + type_extraction.len());

                        // For each variable, find out which column it maps to within this arm, and
                        // project it as the variable name.
                        // E.g., SELECT datoms03.v AS `?x`.
                        for var in projection.iter() {
                            let (projected_column, type_set) = projected_column_for_var(var, &cc)?;
                            let class = mixed.contains(var).then(|| {
                                ProjectedColumn(
                                    ColumnOrExpression::TypeOf(Box::new(
                                        projected_column.0.clone(),
                                    )),
                                    storage_class_name(var),
                                )
                            });
                            columns.push(projected_column);

                            // Similarly, project type tags if they're not known conclusively in the
                            // outer query.
                            // Assumption: we'll never need to project a tag without projecting the value of a variable.
                            if type_extraction.contains(var) {
                                // If we have a type binding, project it. This'll be either a
                                // datoms table or, recursively, a subquery:
                                // SELECT datoms03.v AS `?x`,
                                //        datoms03.value_type_tag AS `?x_value_type_tag`
                                // Not a constant, even if all types the variable can have share a
                                // tag, as long and double do: only for a single type does the
                                // arm check that its values are of it. Then, just project
                                // SELECT datoms03.v AS `?x`, 10 AS `?x_value_type_tag`
                                let extract = cc.extracted_types.get(var);
                                let expression = match (extract, type_set.unique_type_tag()) {
                                    (Some(extract), _) if !type_set.is_unit() => {
                                        ColumnOrExpression::Column(extract.clone())
                                    }
                                    (_, Some(tag)) => ColumnOrExpression::Integer(tag),
                                    _ => bail!(ProjectorError::NoTypeAvailableForVariable(
                                        var.name()
                                    )),
                                };
                                let type_column = VariableColumn::VariableTypeTag(var.clone());
                                let proj = ProjectedColumn(expression, type_column.column_name());
                                columns.push(proj);
                            }
                            columns.extend(class);
                        }

                        // Each arm simply turns into a subquery.
                        // The SQL translation will stuff "UNION" between each arm.
                        // Arms that share no variable with the query only have to match something.
                        let projection = if columns.is_empty() {
                            Projection::One
                        } else {
                            Projection::Columns(columns)
                        };
                        cc_to_select_query(projection, cc, false, vec![], None, Limit::Unlimited)
                    })
                    .collect::<Result<_>>()?,
                alias,
            )
        }
        ComputedTable::Subquery(subquery) => {
            TableOrSubquery::Subquery(Box::new(cc_to_exists(*subquery)?))
        }
        ComputedTable::NamedValues { names, values } => {
            // We assume column homogeneity, so we won't have any type tag columns.
            TableOrSubquery::Values(Values::Named(names, values), alias)
        }
    })
}

/// Returns a `SelectQuery` that queries for the provided `cc`. Note that this _always_ returns a
/// query that runs SQL. The next level up the call stack can check for known-empty queries if
/// needed.
fn cc_to_select_query(
    projection: Projection,
    cc: ConjoiningClauses,
    distinct: bool,
    group_by: Vec<GroupBy>,
    order: Option<Vec<OrderBy>>,
    limit: Limit,
) -> Result<SelectQuery> {
    let from = if cc.from.is_empty() {
        FromClause::Nothing
    } else {
        // Move these out of the CC.
        let from = cc.from;
        let mut computed: ConsumableVec<_> = cc.computed_tables.into();

        // Why do we put computed tables directly into the `FROM` clause? The alternative is to use
        // a CTE (`WITH`). They're typically equivalent, but some SQL systems (notably Postgres)
        // treat CTEs as optimization barriers, so a `WITH` can be significantly slower. Given that
        // this is easy enough to change later, we'll opt for using direct inclusion in `FROM`.
        let tables = from.into_iter().map(|source_alias| match source_alias {
            SourceAlias(DatomsTable::Computed(i), alias) => {
                let comp = computed.take_dangerously(i);
                table_for_computed(comp, alias)
            }
            _ => Ok(TableOrSubquery::Table(source_alias)),
        });

        FromClause::TableList(TableList(tables.collect::<Result<_>>()?))
    };

    let order = order.map_or(vec![], |vec| vec.into_iter().collect());
    let limit = if cc.empty_because.is_some() {
        Limit::Fixed(0)
    } else {
        limit
    };
    Ok(SelectQuery {
        distinct,
        projection,
        from,
        group_by,
        constraints: cc
            .wheres
            .into_iter()
            .map(|c| c.to_constraint())
            .collect::<Result<_>>()?,
        order,
        limit,
    })
}

/// Return a query that projects `1` if the `cc` matches the store, and returns no results
/// if it doesn't.
pub fn cc_to_exists(cc: ConjoiningClauses) -> Result<SelectQuery> {
    cc_to_select_query(Projection::One, cc, false, vec![], None, Limit::Unlimited)
}

/// Take a query and wrap it as a subquery of a new query with the provided projection list.
/// All limits, ordering, and grouping move to the outer query. The inner query is marked as
/// distinct.
fn re_project(mut inner: SelectQuery, projection: Projection, inner_distinct: bool) -> SelectQuery {
    let outer_distinct = inner.distinct;
    inner.distinct = inner_distinct;
    let group_by = inner.group_by;
    inner.group_by = vec![];
    let order_by = inner.order;
    inner.order = vec![];
    let limit = inner.limit;
    inner.limit = Limit::Unlimited;

    use self::Projection::*;

    // An aggregate other than count over no rows is nil, as in Datomic (#237): SQL returns
    // one row with NULL for it, which we filter out. A count over no rows is 0.
    let nullable = match projection {
        Columns(ref columns) => columns
            .iter()
            .filter_map(|pc| match *pc {
                ProjectedColumn(ColumnOrExpression::NullableAggregate(_, _), ref name) => {
                    Some(Constraint::IsNotNull {
                        value: ColumnOrExpression::ExistingColumn(name.clone()),
                    })
                }
                _ => None,
            })
            .collect(),
        Star => vec![],
        One => vec![],
    };

    if nullable.is_empty() {
        return SelectQuery {
            distinct: outer_distinct,
            projection,
            from: FromClause::TableList(TableList(vec![TableOrSubquery::Subquery(Box::new(
                inner,
            ))])),
            constraints: vec![],
            group_by,
            order: order_by,
            limit,
        };
    }

    // Our pattern is `SELECT * FROM (SELECT ...) WHERE (nullable aggregate) IS NOT NULL`.  If
    // there's an `ORDER BY` in the subselect, SQL does not guarantee that the outer select will
    // respect that order.  But `ORDER BY` is relevant to the subselect when we have a `LIMIT`.
    // Thus we lift the `ORDER BY` if there’s no `LIMIT` in the subselect, and repeat the `ORDER BY`
    // if there is.
    let subselect = SelectQuery {
        distinct: outer_distinct,
        projection,
        from: FromClause::TableList(TableList(vec![TableOrSubquery::Subquery(Box::new(inner))])),
        constraints: vec![],
        group_by,
        order: match &limit {
            &Limit::Unlimited => vec![],
            &Limit::Fixed(_) | &Limit::Variable(_) => order_by.clone(),
        },
        limit,
    };

    SelectQuery {
        distinct: false,
        projection: Projection::Star,
        from: FromClause::TableList(TableList(vec![TableOrSubquery::Subquery(Box::new(
            subselect,
        ))])),
        constraints: nullable,
        group_by: vec![],
        order: order_by,
        limit: Limit::Unlimited, // Any limiting comes from the internal query.
    }
}

/// The variables an aggregate query's inner (pre-aggregate) query projects.
fn inner_vars(query: &AlgebraicQuery) -> BTreeSet<Variable> {
    let mut vars: BTreeSet<Variable> = query
        .find_spec
        .columns()
        .filter_map(|e| match e {
            Element::Variable(v) | Element::Corresponding(v) => Some(v.clone()),
            Element::Pull(p) => Some(p.var.clone()),
            Element::Aggregate(a) => a.to_simple().map(|s| s.var),
        })
        .collect();
    vars.extend(query.with.iter().cloned());
    vars.extend(query.named_projection.iter().cloned());
    vars
}

/// True if no two rows of the query's join can project the same `vars`, so the
/// inner `SELECT DISTINCT` of an aggregate query is a no-op. Proven only for
/// joins of plain `datoms` patterns with a constant attribute: a
/// `:db.cardinality/one` datom is unique on (e, a), a cardinality-many one on
/// (e, a, v) (the attribute fixes the type tag), so each alias needs e (and v
/// if many) to be a projected variable or a constant.
fn projected_vars_are_a_key(
    schema: &Schema,
    cc: &ConjoiningClauses,
    vars: &BTreeSet<Variable>,
) -> bool {
    let constant = |alias: &TableAlias, col: DatomsColumn| {
        cc.wheres.0.iter().find_map(|c| match c {
            ColumnConstraintOrAlternation::Constraint(ColumnConstraint::Equals(
                QualifiedAlias(a, Column::Fixed(ref c)),
                ref v,
            )) if a == alias && *c == col && !matches!(v, QueryValue::Column(_)) => Some(v),
            _ => None,
        })
    };
    let determined = |alias: &TableAlias, col: DatomsColumn| {
        let qa = QualifiedAlias(alias.clone(), Column::Fixed(col.clone()));
        constant(alias, col).is_some()
            || vars.iter().any(|v| {
                cc.column_bindings
                    .get(v)
                    .is_some_and(|cols| cols.contains(&qa))
            })
    };
    !cc.from.is_empty()
        && cc.from.iter().all(|SourceAlias(table, alias)| {
            let attribute = match (table, constant(alias, DatomsColumn::Attribute)) {
                (DatomsTable::Datoms, Some(QueryValue::Entid(a))) => schema.attribute_for_entid(*a),
                _ => None,
            };
            attribute.is_some_and(|attr| {
                determined(alias, DatomsColumn::Entity)
                    && (!attr.multival || determined(alias, DatomsColumn::Value))
            })
        })
}

/// If the only aggregate is `(count ?x)`, on a column of one type tag, and the
/// inner query projects nothing but `?x` and the grouping variables (no
/// `:with`, no extra ordering variables), rewrite it to `count(DISTINCT ?x)`
/// and return true: the inner DISTINCT is then unnecessary.
fn count_distinct(
    query: &AlgebraicQuery,
    vars: &BTreeSet<Variable>,
    outer: &mut Projection,
) -> bool {
    let mut aggs = query.find_spec.columns().filter_map(|e| match e {
        Element::Aggregate(a) => Some(a.to_simple()),
        _ => None,
    });
    let x = match (aggs.next(), aggs.next()) {
        (Some(Some(s)), None) if s.op == SimpleAggregationOp::Count => s.var,
        _ => return false,
    };
    let grouped = query
        .find_spec
        .columns()
        .any(|e| matches!(e, Element::Variable(v) if *v == x));
    let others: BTreeSet<Variable> = query
        .find_spec
        .columns()
        .filter_map(|e| match e {
            Element::Variable(v) => Some(v.clone()),
            _ => None,
        })
        .collect();
    if grouped
        || !query.cc.known_type_set(&x).has_unique_type_tag()
        || holds_longs_and_doubles(query.cc.known_type_set(&x))
        || vars.len() != others.len() + 1
    {
        return false;
    }
    let name = VariableColumn::Variable(x).column_name();
    let Projection::Columns(cols) = outer else {
        return false;
    };
    for ProjectedColumn(c, _) in cols.iter_mut() {
        if let ColumnOrExpression::Expression(e, _) = c {
            if let Expression::Unary {
                sql_op: "count",
                arg,
            } = e.as_mut()
            {
                if matches!(arg, ColumnOrExpression::ExistingColumn(n) if *n == name) {
                    // Renders `count(DISTINCT(`?x`))`.
                    *arg = ColumnOrExpression::Expression(
                        Box::new(Expression::Unary {
                            sql_op: "DISTINCT",
                            arg: ColumnOrExpression::ExistingColumn(name),
                        }),
                        ValueType::Long,
                    );
                    return true;
                }
            }
        }
    }
    false
}

/// Consume a provided `AlgebraicQuery` to yield a new
/// `ProjectedSelect`.
pub fn query_to_select(schema: &Schema, query: AlgebraicQuery) -> Result<ProjectedSelect> {
    // TODO: we can't pass `query.limit` here if we aggregate during projection.
    // SQL-based aggregation -- `SELECT SUM(datoms00.e)` -- is fine.
    Ok(match query_projection(schema, &query)? {
        Either::Left(constant) => ProjectedSelect::Constant(constant),
        Either::Right(CombinedProjection {
            sql_projection,
            pre_aggregate_projection,
            datalog_projector,
            distinct,
            group_by_cols,
        }) => {
            ProjectedSelect::Query {
                query: match pre_aggregate_projection {
                    // If we know we need a nested query for aggregation, build that first.
                    Some(pre_aggregate) => {
                        // Datalog aggregates a *set*, hence the inner DISTINCT. Skip it
                        // when the projected variables are provably a key of the join
                        // (e.g. `(count ?i)` grouped by a card-one `?state`). Otherwise
                        // a lone `(count ?x)` grouped by the other projected variables
                        // becomes `count(DISTINCT ?x)` over the plain join: the same
                        // set count, and cheaper in SQLite (one temp b-tree, no
                        // materialized DISTINCT subquery).
                        let vars = inner_vars(&query);
                        let mut sql_projection = sql_projection;
                        let inner_distinct = !projected_vars_are_a_key(schema, &query.cc, &vars)
                            && !count_distinct(&query, &vars, &mut sql_projection);
                        let inner = cc_to_select_query(
                            pre_aggregate,
                            query.cc,
                            distinct,
                            group_by_cols,
                            query.order,
                            query.limit,
                        )?;
                        Box::new(re_project(inner, sql_projection, inner_distinct))
                        // outer
                    }
                    None => Box::new(cc_to_select_query(
                        sql_projection,
                        query.cc,
                        distinct,
                        group_by_cols,
                        query.order,
                        query.limit,
                    )?),
                },
                projector: datalog_projector,
            }
        }
    })
}
