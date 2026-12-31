// Copyright 2016-2018 Mozilla
//
// Licensed under the Apache License, Version 2.0 (the "License"); you may not use
// this file except in compliance with the License. You may obtain a copy of the
// License at http://www.apache.org/licenses/LICENSE-2.0
// Unless required by applicable law or agreed to in writing, software distributed
// under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR
// CONDITIONS OF ANY KIND, either express or implied. See the License for the
// specific language governing permissions and limitations under the License.

#[macro_use]
extern crate mentat_core;
extern crate core_traits;
extern crate edn;
extern crate mentat_query_algebrizer;
extern crate mentat_sql;
extern crate sql_traits;

use std::boxed::Box;

use core_traits::{Entid, TypedValue, ValueType};

use mentat_core::{SQLTypeAffinity, ToMicros};

use edn::query::{Direction, Limit, Variable};

use mentat_query_algebrizer::{
    Column, DatomsColumn, DatomsTable, FulltextColumn, OrderBy, QualifiedAlias, QueryValue,
    SourceAlias, StringMatchOp, TableAlias, TransactionsColumn, VariableColumn,
};

use sql_traits::errors::{BuildQueryResult, SQLError};

use mentat_sql::{Dialect, QueryBuilder, QueryFragment, SQLQuery, SQLiteQueryBuilder};

mod fts;
mod fts_unicode61;

//---------------------------------------------------------
// A Mentat-focused representation of a SQL query.

/// One of the things that can appear in a projection or a constraint. Note that we use
/// `TypedValue` here; it's not pure SQL, but it avoids us having to concern ourselves at this
/// point with the translation between a `TypedValue` and the storage-layer representation.
///
/// Eventually we might allow different translations by providing a different `QueryBuilder`
/// implementation for each storage backend. Passing `TypedValue`s here allows for that.
#[derive(Clone)]
pub enum ColumnOrExpression {
    Column(QualifiedAlias),
    ExistingColumn(Name),
    Entid(Entid), // Because it's so common.
    Integer(i32), // We use these for type codes etc.
    Long(i64),
    Value(TypedValue),
    // Some aggregates (`min`, `max`, `avg`) can be over 0 rows, and therefore can be `NULL`; that
    // needs special treatment.
    NullableAggregate(Box<Expression>, ValueType), // Track the return type.
    Expression(Box<Expression>, ValueType),        // Track the return type.
    /// A value's storage class, to key a set on with the value: SQLite compares a long and
    /// a double as numbers (5 = 5.0), so DISTINCT, GROUP BY and UNION would merge them,
    /// and Datomic keeps both (#391). DuckDB's `v` UNION compares by member already, so
    /// there it is a constant.
    TypeOf(Box<ColumnOrExpression>),
    /// A value of several types as one key, for `count(DISTINCT ...)`: the inner query's
    /// value column and, if the value can be of several type tags, its type tag column.
    /// SQLite: `tag || ':' || quote(value)` (quote keeps storage classes apart and prints
    /// a double exactly). DuckDB: the row `(value, tag)` (`v` is a UNION, which keeps a
    /// long and a double apart, but not a ref and a long).
    TypedKey(Name, Option<Name>),
}

#[derive(Clone)]
pub enum Expression {
    Unary {
        sql_op: &'static str,
        arg: ColumnOrExpression,
    },
}

/// `QueryValue` and `ColumnOrExpression` are almost identical… merge somehow?
impl From<QueryValue> for ColumnOrExpression {
    fn from(v: QueryValue) -> Self {
        match v {
            QueryValue::Column(c) => ColumnOrExpression::Column(c),
            QueryValue::Entid(e) => ColumnOrExpression::Entid(e),
            QueryValue::TypedValue(v) => ColumnOrExpression::Value(v),
        }
    }
}

pub type Name = String;

pub struct ProjectedColumn(pub ColumnOrExpression, pub Name);

pub enum Projection {
    Columns(Vec<ProjectedColumn>),
    Star,
    One,
}

#[derive(Debug, PartialEq, Eq)]
pub enum GroupBy {
    ProjectedColumn(Name),
    QueryColumn(QualifiedAlias),
    // TODO: non-projected expressions, etc.
}

impl QueryFragment for GroupBy {
    fn push_sql(&self, out: &mut dyn QueryBuilder) -> BuildQueryResult {
        match self {
            GroupBy::ProjectedColumn(ref name) => out.push_identifier(name.as_str()),
            GroupBy::QueryColumn(ref qa) => qualified_alias_push_sql(out, qa),
        }
    }
}

#[derive(Copy, Clone)]
pub struct Op(pub &'static str); // TODO: we can do better than this!

pub enum Constraint {
    Infix {
        op: Op,
        left: ColumnOrExpression,
        right: ColumnOrExpression,
    },
    Or {
        constraints: Vec<Constraint>,
    },
    And {
        constraints: Vec<Constraint>,
    },
    In {
        left: ColumnOrExpression,
        list: Vec<ColumnOrExpression>,
    },
    IsNull {
        value: ColumnOrExpression,
    },
    IsNotNull {
        value: ColumnOrExpression,
    },
    NotExists {
        subquery: TableOrSubquery,
    },
    /// `text MATCH query`, where `value` holds the rowid of `text` in `fulltext_values`.
    Matches {
        text: ColumnOrExpression,
        value: ColumnOrExpression,
        query: ColumnOrExpression,
    },
    /// Both values are longs or both are doubles, given that they compare equal.
    SameStorageClass(ColumnOrExpression, ColumnOrExpression),
    TypeCheck {
        value: ColumnOrExpression,
        affinity: SQLTypeAffinity,
    },
    /// A string predicate (#267), rendered per dialect. `keyword`: `value` is a keyword
    /// column, matched on its text without the leading `:`.
    StringMatch {
        op: StringMatchOp,
        value: ColumnOrExpression,
        keyword: bool,
        pattern: ColumnOrExpression,
    },
}

impl Constraint {
    pub fn not_equal(left: ColumnOrExpression, right: ColumnOrExpression) -> Constraint {
        Constraint::Infix {
            op: Op("<>"), // ANSI SQL for future-proofing!
            left,
            right,
        }
    }

    pub fn equal(left: ColumnOrExpression, right: ColumnOrExpression) -> Constraint {
        Constraint::Infix {
            op: Op("="),
            left,
            right,
        }
    }

    pub fn fulltext_match(left: ColumnOrExpression, right: ColumnOrExpression) -> Constraint {
        Constraint::Infix {
            op: Op("MATCH"), // SQLite specific!
            left,
            right,
        }
    }
}

#[allow(dead_code)]
enum JoinOp {
    Inner,
}

// Short-hand for a list of tables all inner-joined.
pub struct TableList(pub Vec<TableOrSubquery>);

impl TableList {
    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

pub struct Join {
    left: TableOrSubquery,
    op: JoinOp,
    right: TableOrSubquery,
    // TODO: constraints (ON, USING).
}

#[allow(dead_code)]
pub enum TableOrSubquery {
    Table(SourceAlias),
    Union(Vec<SelectQuery>, TableAlias),
    Subquery(Box<SelectQuery>),
    Values(Values, TableAlias),
}

pub enum Values {
    /// Like "VALUES (0, 1), (2, 3), ...".
    /// The vector must be of a length that is a multiple of the given size.
    Unnamed(usize, Vec<TypedValue>),

    /// Like "SELECT 0 AS x, SELECT 0 AS y WHERE 0 UNION ALL VALUES (0, 1), (2, 3), ...".
    /// The vector of values must be of a length that is a multiple of the length
    /// of the vector of names.
    Named(Vec<Variable>, Vec<TypedValue>),
}

pub enum FromClause {
    TableList(TableList), // Short-hand for a pile of inner joins.
    Join(Join),
    Nothing,
}

pub struct SelectQuery {
    pub distinct: bool,
    pub projection: Projection,
    pub from: FromClause,
    pub constraints: Vec<Constraint>,
    pub group_by: Vec<GroupBy>,
    pub order: Vec<OrderBy>,
    pub limit: Limit,
}

fn push_variable_column(qb: &mut dyn QueryBuilder, vc: &VariableColumn) -> BuildQueryResult {
    match vc {
        VariableColumn::Variable(ref v) => qb.push_identifier(v.as_str()),
        VariableColumn::VariableTypeTag(ref v) => {
            qb.push_identifier(format!("{}_value_type_tag", v.name()).as_str())
        }
    }
}

fn push_column(qb: &mut dyn QueryBuilder, col: &Column) -> BuildQueryResult {
    match col {
        Column::Fixed(ref d) => {
            qb.push_sql(d.as_str());
            Ok(())
        }
        Column::Fulltext(ref d) => {
            qb.push_sql(d.as_str());
            Ok(())
        }
        Column::Variable(ref vc) => push_variable_column(qb, vc),
        Column::Transactions(ref d) => {
            qb.push_sql(d.as_str());
            Ok(())
        }
    }
}

//---------------------------------------------------------
// Turn that representation into SQL.

impl QueryFragment for ColumnOrExpression {
    fn push_sql(&self, out: &mut dyn QueryBuilder) -> BuildQueryResult {
        use self::ColumnOrExpression::*;
        match self {
            Column(ref qa) => qualified_alias_push_sql(out, qa),
            ExistingColumn(ref alias) => out.push_identifier(alias.as_str()),
            Entid(entid) => {
                out.push_sql(entid.to_string().as_str());
                Ok(())
            }
            Integer(integer) => {
                out.push_sql(integer.to_string().as_str());
                Ok(())
            }
            Long(long) => {
                out.push_sql(long.to_string().as_str());
                Ok(())
            }
            Value(ref v) => out.push_typed_value(v),
            TypeOf(ref c) => {
                if out.dialect() == Dialect::DuckDb {
                    out.push_sql("0");
                    return Ok(());
                }
                out.push_sql("typeof(");
                c.push_sql(out)?;
                out.push_sql(")");
                Ok(())
            }
            TypedKey(ref value, ref tag) => {
                let duck = out.dialect() == Dialect::DuckDb;
                out.push_sql(if duck { "(" } else { "" });
                if !duck {
                    if let Some(tag) = tag {
                        out.push_identifier(tag)?;
                        out.push_sql(" || ':' || ");
                    }
                    out.push_sql("quote(");
                }
                out.push_identifier(value)?;
                if let (true, Some(tag)) = (duck, tag) {
                    out.push_sql(", ");
                    out.push_identifier(tag)?;
                }
                out.push_sql(")");
                Ok(())
            }
            NullableAggregate(ref e, ref t) | &Expression(ref e, ref t) => {
                if out.dialect() == Dialect::DuckDb {
                    push_duckdb_aggregate(out, e, *t)
                } else {
                    e.push_sql(out)
                }
            }
        }
    }
}

impl QueryFragment for Expression {
    fn push_sql(&self, out: &mut dyn QueryBuilder) -> BuildQueryResult {
        match self {
            Expression::Unary { sql_op, ref arg } => {
                out.push_sql(sql_op); // No need to escape built-ins.
                out.push_sql("(");
                arg.push_sql(out)?;
                out.push_sql(")");
                Ok(())
            }
        }
    }
}

/// The type of `v` in a DuckDB store.
const DUCKDB_VALUE: &str = "UNION(i BIGINT, d DOUBLE, s VARCHAR, b BLOB)";

/// An aggregate on DuckDB. Its argument names a projected column that holds a
/// `v` (a UNION), which DuckDB's aggregates don't accept, so unwrap it to the
/// member the result type implies (SQLite's aggregates work on its storage
/// classes directly):
/// - doubles, and `avg` of anything: long or double, as DOUBLE;
/// - longs, instants, booleans, refs: the `i` member; strings, keywords: `s`;
/// - `count`, and anything else: the value as is.
///
/// `count(DISTINCT(x))` (the projector's rewrite of `(count ?x)`) is `count`
/// over a `DISTINCT` expression. That DISTINCT is typed as count's Long, so
/// it must not be unwrapped: its `i` member is NULL for a double, a string or
/// a keyword, which `count` skips (#392).
fn push_duckdb_aggregate(
    out: &mut dyn QueryBuilder,
    e: &Expression,
    t: ValueType,
) -> BuildQueryResult {
    let Expression::Unary { sql_op, ref arg } = e;
    // The argument is an inner query's column (`"?x"`), whose type is the
    // store's UNION; a constant is cast to it first.
    out.push_sql(sql_op);
    out.push_sql("(");
    let member = match (*sql_op, t) {
        ("count" | "DISTINCT", _) => None,
        ("avg", _) | (_, ValueType::Double) => Some("num"),
        (_, ValueType::Long | ValueType::Instant | ValueType::Boolean | ValueType::Ref) => {
            Some("i")
        }
        (_, ValueType::String | ValueType::Keyword) => Some("s"),
        _ => None,
    };
    match member {
        None => arg.push_sql(out)?,
        Some("num") => {
            out.push_sql("mentat_num(CAST(");
            arg.push_sql(out)?;
            out.push_sql(&format!(" AS {DUCKDB_VALUE}))"));
        }
        Some(m) => {
            out.push_sql("union_extract(CAST(");
            arg.push_sql(out)?;
            out.push_sql(&format!(" AS {DUCKDB_VALUE}), '{m}')"));
        }
    }
    out.push_sql(")");
    Ok(())
}

impl QueryFragment for Projection {
    fn push_sql(&self, out: &mut dyn QueryBuilder) -> BuildQueryResult {
        use self::Projection::*;
        match self {
            One => out.push_sql("1"),
            Star => out.push_sql("*"),
            Columns(ref cols) => {
                let ProjectedColumn(col, alias) = &cols[0];
                col.push_sql(out)?;
                out.push_sql(" AS ");
                out.push_identifier(alias.as_str())?;

                for ProjectedColumn(col, alias) in &cols[1..] {
                    out.push_sql(", ");
                    col.push_sql(out)?;
                    out.push_sql(" AS ");
                    out.push_identifier(alias.as_str())?;
                }
            }
        };
        Ok(())
    }
}

impl QueryFragment for Op {
    fn push_sql(&self, out: &mut dyn QueryBuilder) -> BuildQueryResult {
        // No escaping needed.
        out.push_sql(self.0);
        Ok(())
    }
}

impl QueryFragment for Constraint {
    fn push_sql(&self, out: &mut dyn QueryBuilder) -> BuildQueryResult {
        use self::Constraint::*;
        match self {
            Infix {
                ref op,
                ref left,
                ref right,
            } => {
                // DuckDB stores `v` as a UNION, whose values are ordered, and
                // equal, within one member only. SQLite compares INTEGER and
                // REAL as numbers (5 < 9.5 < 10), and mentat's numeric
                // predicates rely on it: `push_duckdb_number_comparison`.
                //
                // And a join of an entity/tx column (BIGINT) with `v` (a ref
                // value) would cast `e` to the UNION, which DuckDB can't use as
                // a join key early: it builds every other side first (q2 at
                // 100k datoms: 12 ms). Compare against `v`'s integer member
                // instead -- NULL for a non-integer value, so no match, as on
                // SQLite.
                let duck = out.dialect() == Dialect::DuckDb;
                let integers = is_integer_column(left) || is_integer_column(right);
                if duck && op.0 != "=" && !integers {
                    return push_duckdb_number_comparison(out, op.0, left, right);
                }
                let int_join = duck && integers && is_value_column(left) != is_value_column(right);
                // `v = <constant>`: compare the constant's own typed column
                // (a plain column DuckDB filters in the scan).
                let typed_eq = |c: &ColumnOrExpression| match c {
                    ColumnOrExpression::Value(tv) => duck_member(tv),
                    ColumnOrExpression::Entid(_) | ColumnOrExpression::Long(_) => Some("v_i"),
                    _ => None,
                };
                let eq_member = if duck && op.0 == "=" {
                    if is_value_column(left) {
                        typed_eq(right)
                    } else if is_value_column(right) {
                        typed_eq(left)
                    } else {
                        None
                    }
                } else {
                    None
                };
                // A fulltext value joins its text (DuckDB's `fulltext_values`
                // view keys each text by itself).
                let fts_join =
                    duck && op.0 == "=" && (is_fulltext_rowid(left) || is_fulltext_rowid(right));
                let mode = if fts_join {
                    Comparand::Member("v_s")
                } else if int_join {
                    Comparand::Member("v_i")
                } else if let Some(m) = eq_member {
                    Comparand::Member(m)
                } else {
                    Comparand::AsIs
                };
                push_comparand(out, left, mode)?;
                out.push_sql(" ");
                op.push_sql(out)?;
                out.push_sql(" ");
                push_comparand(out, right, mode)?;
                if fts_join {
                    // And the same attribute, so DuckDB reads only its texts.
                    if let (
                        ColumnOrExpression::Column(QualifiedAlias(l, _)),
                        ColumnOrExpression::Column(QualifiedAlias(r, _)),
                    ) = (left, right)
                    {
                        out.push_sql(" AND ");
                        out.push_identifier(l.as_str())?;
                        out.push_sql(".a = ");
                        out.push_identifier(r.as_str())?;
                        out.push_sql(".a");
                    }
                }
                Ok(())
            }

            IsNull { ref value } => {
                value.push_sql(out)?;
                out.push_sql(" IS NULL");
                Ok(())
            }

            IsNotNull { ref value } => {
                value.push_sql(out)?;
                out.push_sql(" IS NOT NULL");
                Ok(())
            }

            And { ref constraints } => {
                // An empty intersection is true.
                if constraints.is_empty() {
                    out.push_sql("1");
                    return Ok(());
                }
                out.push_sql("(");
                interpose!(constraint, constraints, { constraint.push_sql(out)? }, {
                    out.push_sql(" AND ")
                });
                out.push_sql(")");
                Ok(())
            }

            Or { ref constraints } => {
                // An empty alternation is false.
                if constraints.is_empty() {
                    out.push_sql("0");
                    return Ok(());
                }
                out.push_sql("(");
                interpose!(constraint, constraints, { constraint.push_sql(out)? }, {
                    out.push_sql(" OR ")
                });
                out.push_sql(")");
                Ok(())
            }

            In { ref left, ref list } => {
                left.push_sql(out)?;
                out.push_sql(" IN (");
                interpose!(item, list, { item.push_sql(out)? }, { out.push_sql(", ") });
                out.push_sql(")");
                Ok(())
            }
            NotExists { ref subquery } => {
                out.push_sql("NOT EXISTS ");
                subquery.push_sql(out)
            }
            TypeCheck {
                ref value,
                ref affinity,
            } => {
                if out.dialect() == Dialect::DuckDb {
                    return push_duckdb_type_check(out, value, *affinity);
                }
                out.push_sql("typeof(");
                value.push_sql(out)?;
                out.push_sql(") = ");
                out.push_sql(match *affinity {
                    SQLTypeAffinity::Null => "'null'",
                    SQLTypeAffinity::Integer => "'integer'",
                    SQLTypeAffinity::Real => "'real'",
                    SQLTypeAffinity::Text => "'text'",
                    SQLTypeAffinity::Blob => "'blob'",
                });
                Ok(())
            }
            Matches {
                ref text,
                ref value,
                ref query,
            } => {
                if out.dialect() == Dialect::DuckDb {
                    return fts::push_duckdb_match(out, text, query);
                }
                // Search once and look the datoms up in the result. SQLite would otherwise join
                // from the datoms, and search again for each.
                if let ColumnOrExpression::Value(_) = query {
                    value.push_sql(out)?;
                    out.push_sql(" IN (SELECT rowid FROM fulltext_values WHERE text MATCH ");
                    query.push_sql(out)?;
                    out.push_sql(")");
                    return Ok(());
                }
                text.push_sql(out)?;
                out.push_sql(" MATCH ");
                query.push_sql(out)
            }
            SameStorageClass(ref left, ref right) => {
                // DuckDB's UNION values are equal only within one member.
                if out.dialect() == Dialect::DuckDb {
                    out.push_sql("true");
                    return Ok(());
                }
                out.push_sql("typeof(");
                left.push_sql(out)?;
                out.push_sql(") = typeof(");
                right.push_sql(out)?;
                out.push_sql(")");
                Ok(())
            }
            StringMatch {
                op,
                ref value,
                keyword,
                ref pattern,
            } => push_string_match(out, *op, value, *keyword, pattern),
        }
    }
}

/// The member of the DuckDB store's UNION that holds values of `affinity`.
fn push_duckdb_type_check(
    out: &mut dyn QueryBuilder,
    value: &ColumnOrExpression,
    affinity: SQLTypeAffinity,
) -> BuildQueryResult {
    out.push_sql("union_tag(CAST(");
    value.push_sql(out)?;
    out.push_sql(&format!(" AS {DUCKDB_VALUE}))"));
    out.push_sql(match affinity {
        SQLTypeAffinity::Null => " IS NULL",
        SQLTypeAffinity::Integer => " = 'i'",
        SQLTypeAffinity::Real => " = 'd'",
        SQLTypeAffinity::Text => " = 's'",
        SQLTypeAffinity::Blob => " = 'b'",
    });
    Ok(())
}

/// Translate a `like` pattern (`%`, `_`, `\` escapes, as in PostgreSQL) to a SQLite GLOB
/// pattern, which matches case-sensitively, as `like` must.
fn like_to_glob(pattern: &str) -> String {
    fn literal(out: &mut String, c: char) {
        match c {
            '*' => out.push_str("[*]"),
            '?' => out.push_str("[?]"),
            '[' => out.push_str("[[]"),
            c => out.push(c),
        }
    }
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        match c {
            // The algebrizer rejects a trailing escape.
            '\\' => {
                if let Some(n) = chars.next() {
                    literal(&mut out, n)
                }
            }
            '%' => out.push('*'),
            '_' => out.push('?'),
            c => literal(&mut out, c),
        }
    }
    out
}

/// A string operand: on DuckDB, a `v` column is read through its VARCHAR copy `v_s` (NULL for
/// non-strings), and any other column is cast to VARCHAR.
fn push_string_operand(out: &mut dyn QueryBuilder, c: &ColumnOrExpression) -> BuildQueryResult {
    if out.dialect() == Dialect::DuckDb {
        if is_value_column(c) {
            return push_comparand(out, c, Comparand::Member("v_s"));
        }
        if let ColumnOrExpression::Column(_) | ColumnOrExpression::ExistingColumn(_) = c {
            out.push_sql("CAST(");
            c.push_sql(out)?;
            out.push_sql(" AS VARCHAR)");
            return Ok(());
        }
    }
    c.push_sql(out)
}

fn push_string_match(
    out: &mut dyn QueryBuilder,
    op: StringMatchOp,
    value: &ColumnOrExpression,
    keyword: bool,
    pattern: &ColumnOrExpression,
) -> BuildQueryResult {
    use StringMatchOp::*;
    let duck = out.dialect() == Dialect::DuckDb;
    // A keyword is stored as `:ns/name`; match on `ns/name`, as pg_mentat does.
    let push_value = |out: &mut dyn QueryBuilder| -> BuildQueryResult {
        if keyword {
            out.push_sql("substr(");
            push_string_operand(out, value)?;
            out.push_sql(", 2)");
            Ok(())
        } else {
            push_string_operand(out, value)
        }
    };
    // `pre value mid pattern post`.
    let (pre, mid, post) = match (op, duck) {
        (Like, true) => ("(", " LIKE ", " ESCAPE '\\')"),
        (ILike, true) => ("(", " ILIKE ", " ESCAPE '\\')"),
        (StartsWith, true) => ("starts_with(", ", ", ")"),
        (EndsWith, true) => ("ends_with(", ", ", ")"),
        (Includes, true) => ("contains(", ", ", ")"),
        (Like, false) => {
            if let ColumnOrExpression::Value(TypedValue::String(p)) = pattern {
                out.push_sql("(");
                push_value(out)?;
                out.push_sql(" GLOB ");
                out.push_typed_value(&TypedValue::typed_string(like_to_glob(p)))?;
                out.push_sql(")");
                return Ok(());
            }
            // Unreachable: the algebrizer only accepts a constant pattern. Fall back to
            // SQLite's LIKE, which ignores ASCII case.
            ("(", " LIKE ", " ESCAPE '\\')")
        }
        // shortcut: SQLite's LIKE folds ASCII letters only (no Unicode case folding without
        // ICU), so `ilike` on SQLite is ASCII-case-insensitive; PostgreSQL and DuckDB fold all
        // of Unicode. Register a Unicode lower() if users need it.
        (ILike, false) => ("(", " LIKE ", " ESCAPE '\\')"),
        (StartsWith, false) => {
            out.push_sql("(substr(");
            push_value(out)?;
            out.push_sql(", 1, length(");
            pattern.push_sql(out)?;
            out.push_sql(")) = ");
            return push_then(out, pattern, ")");
        }
        (EndsWith, false) => {
            // substr(v, -0) is all of v, so test the empty suffix separately.
            out.push_sql("(length(");
            pattern.push_sql(out)?;
            out.push_sql(") = 0 OR substr(");
            push_value(out)?;
            out.push_sql(", -length(");
            pattern.push_sql(out)?;
            out.push_sql(")) = ");
            return push_then(out, pattern, ")");
        }
        (Includes, false) => ("(instr(", ", ", ") > 0)"),
    };
    out.push_sql(pre);
    push_value(out)?;
    out.push_sql(mid);
    push_string_operand(out, pattern)?;
    out.push_sql(post);
    Ok(())
}

fn push_then(out: &mut dyn QueryBuilder, c: &ColumnOrExpression, tail: &str) -> BuildQueryResult {
    c.push_sql(out)?;
    out.push_sql(tail);
    Ok(())
}

/// True if `c` is a `v` column (datoms, transactions, or fulltext).
fn is_value_column(c: &ColumnOrExpression) -> bool {
    match c {
        ColumnOrExpression::Column(QualifiedAlias(_, col)) => matches!(
            col,
            Column::Fixed(DatomsColumn::Value) | Column::Transactions(TransactionsColumn::Value)
        ),
        _ => false,
    }
}

fn is_fulltext_rowid(c: &ColumnOrExpression) -> bool {
    matches!(
        c,
        ColumnOrExpression::Column(QualifiedAlias(_, Column::Fulltext(FulltextColumn::Rowid)))
    )
}

/// True if `c` is one of the BIGINT columns: entity, attribute, tx or `added` (which
/// `qualified_alias_push_sql` casts).
fn is_integer_column(c: &ColumnOrExpression) -> bool {
    match c {
        ColumnOrExpression::Column(QualifiedAlias(_, col)) => matches!(
            col,
            Column::Fixed(DatomsColumn::Entity | DatomsColumn::Attribute | DatomsColumn::Tx)
                | Column::Transactions(
                    TransactionsColumn::Entity
                        | TransactionsColumn::Attribute
                        | TransactionsColumn::Tx
                        | TransactionsColumn::Added
                )
        ),
        _ => false,
    }
}

/// True for a constant that no long but itself rounds to as a DOUBLE.
fn is_exact_as_double(c: &ColumnOrExpression) -> bool {
    let number = match c {
        ColumnOrExpression::Entid(x) | ColumnOrExpression::Long(x) => *x as f64,
        ColumnOrExpression::Value(TypedValue::Long(x) | TypedValue::Ref(x)) => *x as f64,
        ColumnOrExpression::Value(TypedValue::Double(x)) => x.0,
        ColumnOrExpression::Value(TypedValue::Instant(x)) => x.to_micros() as f64,
        _ => return false,
    };
    number.is_infinite() || number.abs() < (1i64 << 53) as f64
}

/// `left op right` on DuckDB for the numbers that two values hold, where `op` isn't `=`.
///
/// They are compared as DOUBLEs. That rounds a long past 2^53, which can make two numbers equal
/// but never swaps them, so for equal DOUBLEs the exact integers decide. (A double that large is
/// an integer; one past HUGEINT is NULL as an integer, and equals no long.) The first condition
/// stays outside the `OR`, where DuckDB can use it to join.
fn push_duckdb_number_comparison(
    out: &mut dyn QueryBuilder,
    op: &str,
    left: &ColumnOrExpression,
    right: &ColumnOrExpression,
) -> BuildQueryResult {
    let compare = |out: &mut dyn QueryBuilder, op: &str, exact: bool| -> BuildQueryResult {
        push_duckdb_number(out, left, exact)?;
        out.push_sql(&format!(" {op} "));
        push_duckdb_number(out, right, exact)
    };
    if is_exact_as_double(left) || is_exact_as_double(right) {
        return compare(out, op, false);
    }
    out.push_sql("(");
    if op != "<>" {
        compare(out, if op.starts_with('<') { "<=" } else { ">=" }, false)?;
        out.push_sql(" AND (");
    }
    compare(out, op.trim_end_matches('='), false)?;
    out.push_sql(" OR coalesce(");
    compare(out, op, true)?;
    // Equal DOUBLEs that aren't both integers in range are equal.
    out.push_sql(if op.ends_with('=') {
        ", true)"
    } else {
        ", false)"
    });
    out.push_sql(if op == "<>" { ")" } else { "))" });
    Ok(())
}

/// The number in a value on DuckDB, as a DOUBLE or as an `exact` HUGEINT.
fn push_duckdb_number(
    out: &mut dyn QueryBuilder,
    c: &ColumnOrExpression,
    exact: bool,
) -> BuildQueryResult {
    let part = |out: &mut dyn QueryBuilder, member: &str| -> BuildQueryResult {
        match c {
            ColumnOrExpression::Column(QualifiedAlias(alias, _)) if is_value_column(c) => {
                out.push_identifier(alias.as_str())?;
                out.push_sql(&format!(".v_{member}"));
            }
            _ => {
                out.push_sql("union_extract(CAST(");
                c.push_sql(out)?;
                out.push_sql(&format!(" AS {DUCKDB_VALUE}), '{member}')"));
            }
        }
        Ok(())
    };
    if matches!(c, ColumnOrExpression::Value(_)) && !exact {
        return c.push_sql(out);
    }
    out.push_sql("coalesce(");
    part(out, "i")?;
    out.push_sql(if exact {
        "::HUGEINT, TRY_CAST("
    } else {
        "::DOUBLE, "
    });
    part(out, "d")?;
    out.push_sql(if exact { " AS HUGEINT))" } else { ")" });
    Ok(())
}

#[derive(Clone, Copy)]
enum Comparand {
    AsIs,
    /// One of `v`'s plain typed copies (`v_i`, `v_d`, `v_s`; DuckDB).
    Member(&'static str),
}

/// The DuckDB store's plain column holding a value of `tv`'s storage class,
/// or None for blobs (uuid, bytes), which are compared on `v` itself.
fn duck_member(tv: &TypedValue) -> Option<&'static str> {
    use TypedValue::*;
    match tv {
        Ref(_) | Boolean(_) | Long(_) | Instant(_) => Some("v_i"),
        Double(_) => Some("v_d"),
        String(_) | Keyword(_) => Some("v_s"),
        Uuid(_) | Bytes(_) => None,
    }
}

fn push_comparand(
    out: &mut dyn QueryBuilder,
    c: &ColumnOrExpression,
    mode: Comparand,
) -> BuildQueryResult {
    if let ColumnOrExpression::Column(QualifiedAlias(alias, _)) = c {
        if is_value_column(c) {
            match mode {
                Comparand::Member(m) => {
                    out.push_identifier(alias.as_str())?;
                    out.push_sql(".");
                    out.push_sql(m);
                    return Ok(());
                }
                Comparand::AsIs => {}
            }
        }
    }
    c.push_sql(out)
}

impl QueryFragment for JoinOp {
    fn push_sql(&self, out: &mut dyn QueryBuilder) -> BuildQueryResult {
        out.push_sql(" JOIN ");
        Ok(())
    }
}

// We don't own QualifiedAlias or QueryFragment, so we can't implement the trait.
fn qualified_alias_push_sql(out: &mut dyn QueryBuilder, qa: &QualifiedAlias) -> BuildQueryResult {
    out.push_identifier(qa.0.as_str())?;
    out.push_sql(".");
    push_column(out, &qa.1)?;
    // `added` is a BOOLEAN in the DuckDB store, which can't become a member of the UNION that
    // holds values, as when one variable is both. Values hold a boolean as an integer.
    if out.dialect() == Dialect::DuckDb
        && matches!(qa.1, Column::Transactions(TransactionsColumn::Added))
    {
        out.push_sql("::BIGINT");
    }
    Ok(())
}

// We don't own SourceAlias or QueryFragment, so we can't implement the trait.
fn source_alias_push_sql(out: &mut dyn QueryBuilder, sa: &SourceAlias) -> BuildQueryResult {
    let SourceAlias(table, alias) = sa;
    let texts = match table {
        DatomsTable::FulltextValues => "datoms WHERE index_fulltext",
        DatomsTable::FulltextHistory => "transactions WHERE value_type_tag = 10",
        _ => "",
    };
    if out.dialect() == Dialect::DuckDb && !texts.is_empty() {
        // A DuckDB store keeps fulltext values as plain strings in `datoms`:
        // each distinct text is keyed by itself. Read from `datoms` here, not
        // the store's `fulltext_values` view, so a store from before 1.18
        // (an empty table of that name) matches too, even read-only.
        out.push_sql(&format!(
            "(SELECT DISTINCT a, v_s AS rowid, v_s AS text FROM {texts})"
        ));
        out.push_sql(" AS ");
        return out.push_identifier(alias.as_str());
    }
    if *table == DatomsTable::AllTransactions {
        // The log holds a fulltext string as the rowid of its text; DuckDB's holds the text.
        out.push_sql(match out.dialect() {
            Dialect::DuckDb => "(SELECT *, v AS raw_v FROM transactions)",
            Dialect::Sqlite => {
                "(SELECT e, a, CASE WHEN value_type_tag = 10 AND typeof(v) = 'integer' \
                 THEN (SELECT text FROM fulltext_values WHERE rowid = transactions.v) \
                 ELSE v END AS v, v AS raw_v, value_type_tag, tx, added FROM transactions)"
            }
        });
    } else {
        out.push_identifier(table.name())?;
    }
    out.push_sql(" AS ");
    out.push_identifier(alias.as_str())
}

impl QueryFragment for TableList {
    fn push_sql(&self, out: &mut dyn QueryBuilder) -> BuildQueryResult {
        if self.0.is_empty() {
            return Ok(());
        }

        interpose!(t, self.0, { t.push_sql(out)? }, { out.push_sql(", ") });
        Ok(())
    }
}

impl QueryFragment for Join {
    fn push_sql(&self, out: &mut dyn QueryBuilder) -> BuildQueryResult {
        self.left.push_sql(out)?;
        self.op.push_sql(out)?;
        self.right.push_sql(out)
    }
}

impl QueryFragment for TableOrSubquery {
    fn push_sql(&self, out: &mut dyn QueryBuilder) -> BuildQueryResult {
        use self::TableOrSubquery::*;
        match *self {
            Table(ref sa) => source_alias_push_sql(out, sa),
            Union(ref subqueries, ref table_alias) => {
                out.push_sql("(");
                interpose!(subquery, subqueries, { subquery.push_sql(out)? }, {
                    out.push_sql(" UNION ")
                });
                out.push_sql(") AS ");
                out.push_identifier(table_alias.as_str())
            }
            Subquery(ref subquery) => {
                out.push_sql("(");
                subquery.push_sql(out)?;
                out.push_sql(")");
                Ok(())
            }
            Values(ref values, ref table_alias) => {
                // XXX: does this work for Values::Unnamed?
                out.push_sql("(");
                values.push_sql(out)?;
                out.push_sql(") AS ");
                out.push_identifier(table_alias.as_str())
            }
        }
    }
}

impl QueryFragment for Values {
    fn push_sql(&self, out: &mut dyn QueryBuilder) -> BuildQueryResult {
        // There are at least 3 ways to name the columns of a VALUES table:
        // 1) the columns are named "", ":1", ":2", ... -- but this is undocumented.  See
        //    http://stackoverflow.com/a/40921724.
        // 2) A CTE ("WITH" statement) can declare the shape of the table, like "WITH
        //    table_name(column_name, ...) AS (VALUES ...)".
        // 3) We can "UNION ALL" a dummy "SELECT" statement in place.
        //
        // We don't want to use an undocumented SQLite quirk, and we're a little concerned that some
        // SQL systems will not optimize WITH statements well.  It's also convenient to have an in
        // place table to query, so for now we implement option 3.
        if let Values::Named(ref names, _) = *self {
            out.push_sql("SELECT ");
            interpose!(
                alias,
                names,
                {
                    out.push_sql("0 AS ");
                    out.push_identifier(alias.as_str())?
                },
                { out.push_sql(", ") }
            );

            out.push_sql(" WHERE 0 UNION ALL ");
        }

        let values = match *self {
            Values::Named(ref names, ref values) => values.chunks(names.len()),
            Values::Unnamed(ref size, ref values) => values.chunks(*size),
        };

        out.push_sql("VALUES ");

        interpose_iter!(
            outer,
            values,
            {
                out.push_sql("(");
                interpose!(inner, outer, { out.push_typed_value(inner)? }, {
                    out.push_sql(", ")
                });
                out.push_sql(")");
            },
            { out.push_sql(", ") }
        );
        Ok(())
    }
}

impl QueryFragment for FromClause {
    fn push_sql(&self, out: &mut dyn QueryBuilder) -> BuildQueryResult {
        use self::FromClause::*;
        match *self {
            TableList(ref table_list) => {
                if table_list.is_empty() {
                    Ok(())
                } else {
                    out.push_sql(" FROM ");
                    table_list.push_sql(out)
                }
            }
            Join(ref join) => {
                out.push_sql(" FROM ");
                join.push_sql(out)
            }
            Nothing => Ok(()),
        }
    }
}

/// `var` is something like `?foo99-people`.
/// Trim the `?` and escape the rest. Prepend `i` to distinguish from
/// the inline value space `v`.
fn format_select_var(var: &str) -> String {
    use std::iter::once;
    let without_question = var.split_at(1).1;
    let replaced_iter =
        without_question
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' });
    // Prefix with `i` (Avoiding this copy is probably not worth the trouble but whatever).
    once('i').chain(replaced_iter).collect()
}

impl SelectQuery {
    fn push_variable_param(&self, var: &Variable, out: &mut dyn QueryBuilder) -> BuildQueryResult {
        let bind_param = format_select_var(var.as_str());
        out.push_bind_param(bind_param.as_str())
    }
}

impl QueryFragment for SelectQuery {
    fn push_sql(&self, out: &mut dyn QueryBuilder) -> BuildQueryResult {
        if self.distinct {
            out.push_sql("SELECT DISTINCT ");
        } else {
            out.push_sql("SELECT ");
        }
        self.projection.push_sql(out)?;
        self.from.push_sql(out)?;

        if !self.constraints.is_empty() {
            out.push_sql(" WHERE ");
            interpose!(
                constraint,
                self.constraints,
                { constraint.push_sql(out)? },
                { out.push_sql(" AND ") }
            );
        }

        match &self.group_by {
            group_by if !group_by.is_empty() => {
                out.push_sql(" GROUP BY ");
                interpose!(group, group_by, { group.push_sql(out)? }, {
                    out.push_sql(", ")
                });
            }
            _ => {}
        }

        if !self.order.is_empty() {
            out.push_sql(" ORDER BY ");
            interpose!(
                OrderBy(dir, var),
                self.order,
                {
                    push_variable_column(out, var)?;
                    match *dir {
                        Direction::Ascending => {
                            out.push_sql(" ASC");
                        }
                        Direction::Descending => {
                            out.push_sql(" DESC");
                        }
                    };
                },
                { out.push_sql(", ") }
            );
        }

        match self.limit {
            Limit::Unlimited => (),
            Limit::Fixed(limit) => {
                // Guaranteed to be non-negative: u64.
                out.push_sql(" LIMIT ");
                out.push_sql(limit.to_string().as_str());
            }
            Limit::Variable(ref var) => {
                // Guess this wasn't bound yet. Produce an argument.
                out.push_sql(" LIMIT ");
                self.push_variable_param(var, out)?;
            }
        }

        Ok(())
    }
}

impl SelectQuery {
    pub fn to_sql_query(&self) -> Result<SQLQuery, SQLError> {
        let mut builder = SQLiteQueryBuilder::new();
        self.push_sql(&mut builder).map(|_| builder.finish())
    }

    /// The SQL for `dialect`: SQLite's, or DuckDB's (`"..."` identifiers).
    pub fn to_sql_query_for(&self, dialect: Dialect) -> Result<SQLQuery, SQLError> {
        let mut builder = SQLiteQueryBuilder::new();
        builder.set_dialect(dialect);
        self.push_sql(&mut builder).map(|_| builder.finish())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    fn build_query(c: &dyn QueryFragment) -> SQLQuery {
        let mut builder = SQLiteQueryBuilder::new();
        c.push_sql(&mut builder)
            .map(|_| builder.finish())
            .expect("to produce a query for the given constraint")
    }

    fn build(c: &dyn QueryFragment) -> String {
        build_query(c).sql
    }

    #[test]
    fn test_in_constraint() {
        let none = Constraint::In {
            left: ColumnOrExpression::Column(QualifiedAlias::new(
                "datoms01".to_string(),
                Column::Fixed(DatomsColumn::Value),
            )),
            list: vec![],
        };

        let one = Constraint::In {
            left: ColumnOrExpression::Column(QualifiedAlias::new(
                "datoms01".to_string(),
                DatomsColumn::Value,
            )),
            list: vec![ColumnOrExpression::Entid(123)],
        };

        let three = Constraint::In {
            left: ColumnOrExpression::Column(QualifiedAlias::new(
                "datoms01".to_string(),
                DatomsColumn::Value,
            )),
            list: vec![
                ColumnOrExpression::Entid(123),
                ColumnOrExpression::Entid(456),
                ColumnOrExpression::Entid(789),
            ],
        };

        assert_eq!("`datoms01`.v IN ()", build(&none));
        assert_eq!("`datoms01`.v IN (123)", build(&one));
        assert_eq!("`datoms01`.v IN (123, 456, 789)", build(&three));
    }

    #[test]
    fn test_and_constraint() {
        let c = Constraint::And {
            constraints: vec![Constraint::And {
                constraints: vec![
                    Constraint::Infix {
                        op: Op("="),
                        left: ColumnOrExpression::Entid(123),
                        right: ColumnOrExpression::Entid(456),
                    },
                    Constraint::Infix {
                        op: Op("="),
                        left: ColumnOrExpression::Entid(789),
                        right: ColumnOrExpression::Entid(246),
                    },
                ],
            }],
        };

        // Two sets of parens: the outermost AND only has one child,
        // but still contributes parens.
        assert_eq!("((123 = 456 AND 789 = 246))", build(&c));
    }

    #[test]
    fn test_unnamed_values() {
        let build = |len, values| build(&Values::Unnamed(len, values));

        assert_eq!(build(1, vec![TypedValue::Long(1)]), "VALUES (1)");

        assert_eq!(
            build(2, vec![TypedValue::Boolean(false), TypedValue::Long(1)]),
            "VALUES (0, 1)"
        );

        assert_eq!(
            build(
                2,
                vec![
                    TypedValue::Boolean(false),
                    TypedValue::Long(1),
                    TypedValue::Boolean(true),
                    TypedValue::Long(2)
                ]
            ),
            "VALUES (0, 1), (1, 2)"
        );
    }

    #[test]
    fn test_named_values() {
        let build = |names: Vec<_>, values| {
            build(&Values::Named(
                names.into_iter().map(Variable::from_valid_name).collect(),
                values,
            ))
        };
        assert_eq!(
            build(vec!["?a"], vec![TypedValue::Long(1)]),
            "SELECT 0 AS `?a` WHERE 0 UNION ALL VALUES (1)"
        );

        assert_eq!(
            build(
                vec!["?a", "?b"],
                vec![TypedValue::Boolean(false), TypedValue::Long(1)]
            ),
            "SELECT 0 AS `?a`, 0 AS `?b` WHERE 0 UNION ALL VALUES (0, 1)"
        );

        assert_eq!(
            build(
                vec!["?a", "?b"],
                vec![
                    TypedValue::Boolean(false),
                    TypedValue::Long(1),
                    TypedValue::Boolean(true),
                    TypedValue::Long(2)
                ]
            ),
            "SELECT 0 AS `?a`, 0 AS `?b` WHERE 0 UNION ALL VALUES (0, 1), (1, 2)"
        );
    }

    #[test]
    fn test_matches_constraint() {
        let c = Constraint::Infix {
            op: Op("MATCHES"),
            left: ColumnOrExpression::Column(QualifiedAlias(
                "fulltext01".to_string(),
                Column::Fulltext(FulltextColumn::Text),
            )),
            right: ColumnOrExpression::Value("needle".into()),
        };
        let q = build_query(&c);
        assert_eq!("`fulltext01`.text MATCHES $v0", q.sql);
        assert_eq!(
            vec![(
                "$v0".to_string(),
                Rc::new(rusqlite::types::Value::Text("needle".to_string()))
            )],
            q.args
        );

        let c = Constraint::Infix {
            op: Op("="),
            left: ColumnOrExpression::Column(QualifiedAlias(
                "fulltext01".to_string(),
                Column::Fulltext(FulltextColumn::Rowid),
            )),
            right: ColumnOrExpression::Column(QualifiedAlias(
                "datoms02".to_string(),
                Column::Fixed(DatomsColumn::Value),
            )),
        };
        assert_eq!("`fulltext01`.rowid = `datoms02`.v", build(&c));
    }

    #[test]
    fn test_end_to_end() {
        // [:find ?x :where [?x 65537 ?v] [?x 65536 ?v]]
        let datoms00 = "datoms00".to_string();
        let datoms01 = "datoms01".to_string();
        let eq = Op("=");
        let source_aliases = vec![
            TableOrSubquery::Table(SourceAlias(DatomsTable::Datoms, datoms00.clone())),
            TableOrSubquery::Table(SourceAlias(DatomsTable::Datoms, datoms01.clone())),
        ];

        let mut query = SelectQuery {
            distinct: true,
            projection: Projection::Columns(vec![ProjectedColumn(
                ColumnOrExpression::Column(QualifiedAlias::new(
                    datoms00.clone(),
                    DatomsColumn::Entity,
                )),
                "x".to_string(),
            )]),
            from: FromClause::TableList(TableList(source_aliases)),
            constraints: vec![
                Constraint::Infix {
                    op: eq,
                    left: ColumnOrExpression::Column(QualifiedAlias::new(
                        datoms01.clone(),
                        DatomsColumn::Value,
                    )),
                    right: ColumnOrExpression::Column(QualifiedAlias::new(
                        datoms00.clone(),
                        DatomsColumn::Value,
                    )),
                },
                Constraint::Infix {
                    op: eq,
                    left: ColumnOrExpression::Column(QualifiedAlias::new(
                        datoms00,
                        DatomsColumn::Attribute,
                    )),
                    right: ColumnOrExpression::Entid(65537),
                },
                Constraint::Infix {
                    op: eq,
                    left: ColumnOrExpression::Column(QualifiedAlias::new(
                        datoms01,
                        DatomsColumn::Attribute,
                    )),
                    right: ColumnOrExpression::Entid(65536),
                },
            ],
            group_by: vec![],
            order: vec![],
            limit: Limit::Unlimited,
        };

        let SQLQuery { sql, args } = query.to_sql_query().unwrap();
        println!("{}", sql);
        assert_eq!("SELECT DISTINCT `datoms00`.e AS `x` FROM `datoms` AS `datoms00`, `datoms` AS `datoms01` WHERE `datoms01`.v = `datoms00`.v AND `datoms00`.a = 65537 AND `datoms01`.a = 65536", sql);
        assert!(args.is_empty());

        // And without distinct…
        query.distinct = false;
        let SQLQuery { sql, args } = query.to_sql_query().unwrap();
        println!("{}", sql);
        assert_eq!("SELECT `datoms00`.e AS `x` FROM `datoms` AS `datoms00`, `datoms` AS `datoms01` WHERE `datoms01`.v = `datoms00`.v AND `datoms00`.a = 65537 AND `datoms01`.a = 65536", sql);
        assert!(args.is_empty());
    }

    #[test]
    fn test_format_select_var() {
        assert_eq!(format_select_var("?foo99-people"), "ifoo99_people");
        assert_eq!(format_select_var("?FOO99-pëople.123"), "iFOO99_p_ople_123");
        assert_eq!(format_select_var("?foo①bar越"), "ifoo_bar_");
    }
}
