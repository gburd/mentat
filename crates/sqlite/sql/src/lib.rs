// Copyright 2016-2018 Mozilla
//
// Licensed under the Apache License, Version 2.0 (the "License"); you may not use
// this file except in compliance with the License. You may obtain a copy of the
// License at http://www.apache.org/licenses/LICENSE-2.0
// Unless required by applicable law or agreed to in writing, software distributed
// under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR
// CONDITIONS OF ANY KIND, either express or implied. See the License for the
// specific language governing permissions and limitations under the License.

extern crate ordered_float;
extern crate rusqlite;

extern crate core_traits;
extern crate mentat_core;
extern crate sql_traits;

use std::rc::Rc;

use std::collections::HashMap;

use ordered_float::OrderedFloat;

use core_traits::TypedValue;

use sql_traits::errors::{BuildQueryResult, SQLError};

use mentat_core::{ToMicros, ValueRc};

mod conn;
pub use conn::{from_rusqlite, sql_error, sqlite, to_rusqlite, Param, RusqliteRow, SqliteConn};
pub use sql_traits::conn::{Dialect, SqlConn, SqlConnExt, SqlError, SqlRow, SqlValue};

/// We want to accumulate values that will later be substituted into a SQL statement execution.
/// This struct encapsulates the generated string and the _initial_ argument list.
/// Additional user-supplied argument bindings, with their placeholders accumulated via
/// `push_bind_param`, will be appended to this argument list.
pub struct SQLQuery {
    pub sql: String,

    /// These will eventually perhaps be rusqlite `ToSql` instances.
    pub args: Vec<(String, Rc<rusqlite::types::Value>)>,
}

/// Gratefully based on Diesel's QueryBuilder trait:
/// https://github.com/diesel-rs/diesel/blob/4885f61b8205f7f3c2cfa03837ed6714831abe6b/diesel/src/query_builder/mod.rs#L56
pub trait QueryBuilder {
    /// The SQL dialect being generated. SQLite unless the builder was told
    /// otherwise; fragments branch on it only where DuckDB differs.
    fn dialect(&self) -> Dialect {
        Dialect::Sqlite
    }
    fn push_sql(&mut self, sql: &str);
    fn push_identifier(&mut self, identifier: &str) -> BuildQueryResult;
    fn push_typed_value(&mut self, value: &TypedValue) -> BuildQueryResult;
    fn push_bind_param(&mut self, name: &str) -> BuildQueryResult;
    fn finish(self) -> SQLQuery;
}

pub trait QueryFragment {
    fn push_sql(&self, out: &mut dyn QueryBuilder) -> BuildQueryResult;
}

impl QueryFragment for Box<dyn QueryFragment> {
    fn push_sql(&self, out: &mut dyn QueryBuilder) -> BuildQueryResult {
        QueryFragment::push_sql(&**self, out)
    }
}

impl QueryFragment for &dyn QueryFragment {
    fn push_sql(&self, out: &mut dyn QueryBuilder) -> BuildQueryResult {
        QueryFragment::push_sql(&**self, out)
    }
}

impl QueryFragment for () {
    fn push_sql(&self, _out: &mut dyn QueryBuilder) -> BuildQueryResult {
        Ok(())
    }
}

/// A QueryBuilder that implements SQLite's specific escaping rules.
#[derive(Default)]
pub struct SQLiteQueryBuilder {
    pub sql: String,

    arg_prefix: String,
    arg_counter: i64,

    // We can't just use an InternSet on the rusqlite::types::Value instances, because that
    // includes f64, so it's not Hash or Eq.
    // Instead, we track the byte and String arguments separately, mapping them to their argument name,
    // in order to dedupe. We'll add these to the regular argument vector later.
    byte_args: HashMap<Vec<u8>, String>, // From value to argument name.
    string_args: HashMap<ValueRc<String>, String>, // From value to argument name.
    args: Vec<(String, Rc<rusqlite::types::Value>)>, // (arg, value).

    dialect: Option<Dialect>,
}

impl SQLiteQueryBuilder {
    pub fn new() -> Self {
        SQLiteQueryBuilder::with_prefix("$v".to_string())
    }

    pub fn with_prefix(prefix: String) -> Self {
        SQLiteQueryBuilder {
            sql: String::new(),
            arg_prefix: prefix,
            arg_counter: 0,

            byte_args: HashMap::default(),
            string_args: HashMap::default(),
            args: vec![],
            dialect: None,
        }
    }

    /// Generate SQL for `dialect` (identifiers, and the few fragments that
    /// differ). The default is SQLite.
    pub fn set_dialect(&mut self, dialect: Dialect) {
        self.dialect = Some(dialect);
    }

    fn next_argument_name(&mut self) -> String {
        let arg = format!("{}{}", self.arg_prefix, self.arg_counter);
        self.arg_counter += 1;
        arg
    }

    fn push_static_arg(&mut self, val: Rc<rusqlite::types::Value>) {
        // TODO: intern these, too.
        let arg = self.next_argument_name();
        self.push_named_arg(arg.as_str());
        self.args.push((arg, val));
    }

    fn push_named_arg(&mut self, arg: &str) {
        self.push_sql(arg);
    }
}

impl QueryBuilder for SQLiteQueryBuilder {
    fn dialect(&self) -> Dialect {
        self.dialect.unwrap_or(Dialect::Sqlite)
    }

    fn push_sql(&mut self, sql: &str) {
        self.sql.push_str(sql);
    }

    fn push_identifier(&mut self, identifier: &str) -> BuildQueryResult {
        if self.dialect() == Dialect::DuckDb {
            // DuckDB rejects backticks; standard double quotes.
            self.push_sql("\"");
            self.push_sql(&identifier.replace('"', "\"\""));
            self.push_sql("\"");
            return Ok(());
        }
        self.push_sql("`");
        self.push_sql(&identifier.replace("`", "``"));
        self.push_sql("`");
        Ok(())
    }

    fn push_typed_value(&mut self, value: &TypedValue) -> BuildQueryResult {
        use crate::TypedValue::*;
        match value {
            Ref(entid) => self.push_sql(entid.to_string().as_str()),
            Boolean(v) => self.push_sql(if *v { "1" } else { "0" }),
            Long(v) => self.push_sql(v.to_string().as_str()),
            // Rust prints these as `inf` and `NaN`, which SQL reads as column names.
            Double(OrderedFloat(v)) if v.is_infinite() => {
                let sign = if *v < 0.0 { "-" } else { "" };
                let infinity = match self.dialect() {
                    Dialect::Sqlite => "9e999",
                    Dialect::DuckDb => "'infinity'::DOUBLE",
                };
                self.push_sql(&format!("({sign}{infinity})"));
            }
            // The transactor refuses NaN, so it matches nothing, as NULL does.
            Double(OrderedFloat(v)) if v.is_nan() => self.push_sql("NULL"),
            Double(OrderedFloat(v)) => {
                // Rust's floats print without a trailing '.' in some cases.
                // https://github.com/rust-lang/rust/issues/30967
                // We format with 'e' -- scientific notation -- so that SQLite treats them as
                // floats and not integers. This is most noticeable for fulltext scores, which
                // will currently (2017-06) always be 0, and need to round-trip as doubles.
                self.push_sql(format!("{:e}", v).as_str());
            }
            Instant(dt) => {
                self.push_sql(format!("{}", dt.to_micros()).as_str()); // TODO: argument instead?
            }
            Uuid(ref u) => {
                let bytes = u.as_bytes();
                if let Some(arg) = self.byte_args.get(bytes.as_ref()).cloned() {
                    // Why, borrow checker, why?!
                    self.push_named_arg(arg.as_str());
                } else {
                    let arg = self.next_argument_name();
                    self.push_named_arg(arg.as_str());
                    self.byte_args.insert(bytes.clone().to_vec(), arg);
                }
            }
            // These are both `Rc`. Unfortunately, we can't use that fact when
            // turning these into rusqlite Values.
            // However, we can check to see whether there's an existing var that matches…
            String(ref s) => {
                if let Some(arg) = self.string_args.get(s).cloned() {
                    self.push_named_arg(arg.as_str());
                } else {
                    let arg = self.next_argument_name();
                    self.push_named_arg(arg.as_str());
                    self.string_args.insert(s.clone(), arg);
                }
            }
            Keyword(ref s) => {
                // TODO: intern.
                let v = Rc::new(rusqlite::types::Value::Text(s.as_ref().to_string()));
                self.push_static_arg(v);
            }
            Bytes(b) => {
                let bytes = b.to_vec();
                if let Some(arg) = self.byte_args.get(&bytes).cloned() {
                    // Why, borrow checker, why?!
                    self.push_named_arg(arg.as_str());
                } else {
                    let arg = self.next_argument_name();
                    self.push_named_arg(arg.as_str());
                    self.byte_args.insert(bytes, arg);
                }
            }
        }
        Ok(())
    }

    /// Our bind parameters will be interleaved with pushed `TypedValue` instances. That means we
    /// need to use named parameters, not positional parameters.
    /// The `name` argument to this method is expected to be alphanumeric. If not, this method
    /// returns an `InvalidParameterName` error result.
    /// Callers should make sure that the name doesn't overlap with generated parameter names. If
    /// it does, `BindParamCouldBeGenerated` is the error.
    fn push_bind_param(&mut self, name: &str) -> BuildQueryResult {
        // Do some validation first.
        // This is not free, but it's probably worth it for now.
        if !name.chars().all(|c| char::is_alphanumeric(c) || c == '_') {
            return Err(SQLError::InvalidParameterName(name.to_string()));
        }

        if name.starts_with(self.arg_prefix.as_str())
            && name
                .chars()
                .skip(self.arg_prefix.len())
                .all(char::is_numeric)
        {
            return Err(SQLError::BindParamCouldBeGenerated(name.to_string()));
        }

        self.push_sql("$");
        self.push_sql(name);
        Ok(())
    }

    fn finish(self) -> SQLQuery {
        // We collected string and byte arguments into separate maps so that we could
        // dedupe them. Now we need to turn them into rusqlite Values.
        let mut args = self.args;
        let string_args = self.string_args.into_iter().map(|(val, arg)| {
            (
                arg,
                Rc::new(rusqlite::types::Value::Text(val.as_ref().clone())),
            )
        });
        let byte_args = self
            .byte_args
            .into_iter()
            .map(|(val, arg)| (arg, Rc::new(rusqlite::types::Value::Blob(val))));

        args.extend(string_args);
        args.extend(byte_args);

        // They are bound by position, so $v10 has to come after $v9, not after $v1.
        args.sort_by(|(k1, _), (k2, _)| (k1.len(), k1).cmp(&(k2.len(), k2)));
        SQLQuery {
            sql: self.sql,
            args,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn string_arg(s: &str) -> Rc<rusqlite::types::Value> {
        Rc::new(rusqlite::types::Value::Text(s.to_string()))
    }

    /// SQLite numbers the names in the order in which they first occur in the SQL, and the args are
    /// bound by that number.
    #[test]
    fn args_are_in_the_order_of_the_sql() {
        let mut s = SQLiteQueryBuilder::new();
        let mut want = vec![];
        for i in 0..25 {
            let text = TypedValue::typed_string(&format!("text {i}"));
            let keyword = TypedValue::typed_ns_keyword("a", format!("k{i}"));
            // The first text again: it keeps its name.
            for v in [&text, &keyword, &TypedValue::typed_string("text 0")] {
                s.push_typed_value(v).unwrap();
                s.push_sql(" ");
            }
            want.extend([
                string_arg(&format!("text {i}")),
                string_arg(&format!(":a/k{i}")),
            ]);
        }
        let q = s.finish();
        let mut names: Vec<&str> = vec![];
        for name in q.sql.split_whitespace() {
            if !names.contains(&name) {
                names.push(name);
            }
        }
        let (args, values): (Vec<_>, Vec<_>) = q.args.into_iter().unzip();
        assert_eq!(args, names);
        assert_eq!(values, want);
    }

    #[test]
    fn test_sql() {
        let mut s = SQLiteQueryBuilder::new();
        s.push_sql("SELECT ");
        s.push_identifier("foo").unwrap();
        s.push_sql(" WHERE ");
        s.push_identifier("bar").unwrap();
        s.push_sql(" = ");
        s.push_static_arg(string_arg("frobnicate"));
        s.push_sql(" OR ");
        s.push_static_arg(string_arg("swoogle"));
        s.push_sql(" OR ");
        s.push_identifier("bar").unwrap();
        s.push_sql(" = ");
        s.push_typed_value(&TypedValue::Double(1.0.into())).unwrap();
        let q = s.finish();

        assert_eq!(
            q.sql.as_str(),
            "SELECT `foo` WHERE `bar` = $v0 OR $v1 OR `bar` = 1e0"
        );
        assert_eq!(
            q.args,
            vec![
                ("$v0".to_string(), string_arg("frobnicate")),
                ("$v1".to_string(), string_arg("swoogle"))
            ]
        );
    }
}
