// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Which rows a query answers, and in what order: typed conditions over a table's columns.

#![cfg_attr(
    not(any(feature = "sqlite", feature = "postgres")),
    allow(dead_code, reason = "only a store reads a filter")
)]

use super::clause;
use super::expr::{self, Term};
use super::row;
use super::table::{ColumnKind, Def, REVISION};
use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::value::Value;

/// A comparison of a column with a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Op {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Node {
    All,
    Compare(String, Op, Value),
    In(String, Vec<Value>),
    IsNull(String),
    Prefix(String, String),
    InSelect(String, String, Vec<Value>),
    /// Two expressions compared, as [`Expr::eq`](super::Expr::eq) and the others make them.
    Expr(Op, Term, Term),
    And(Box<Node>, Box<Node>),
    Or(Box<Node>, Box<Node>),
}

/// The rows a query answers: conditions on columns, joined with [`and`](Self::and) and
/// [`or`](Self::or).
///
/// A column is named as the table has it, or [`REVISION`](super::REVISION) for the revision of a
/// row's last write.
/// A value is the column's own kind: [`Value::Int`] for an integer, [`Value::Real`] (or an
/// integer) for a number, [`Value::Text`], [`Value::Bytes`], `true`/`false` as
/// [`Value::from`] makes them for a boolean. An instant column ([`TimeSpec`] or [`Timestamp`])
/// takes an instant: a guatiao `Timestamp` (`Value::from(at)` is its RFC 3339 text) or any
/// RFC 3339 date-time as [`Value::Text`]; an integer or a real number is refused, since neither
/// says its unit. A `TimeSpec` compares to the nanosecond, as the row (seconds, nanoseconds).
/// A `Timestamp` keeps microseconds, and a value finer than that keeps its meaning against
/// the values stored: with `f` the value floored to its microsecond, `lt` and `le` are `<= f`,
/// `gt` and `ge` are `> f`, `eq` matches no row, `ne` every row whose column is not empty, and
/// `in_list` leaves such a value out. [`floor_microseconds`](super::floor_microseconds) is
/// what a write keeps. A nested column takes [`is_null`](Self::is_null) only. Text and bytes
/// compare by their bytes, the same on every store. A condition on a column is false for a row
/// where the column is empty, except `is_null`.
///
/// [`TimeSpec`]: super::ColumnKind::TimeSpec
/// [`Timestamp`]: super::ColumnKind::Timestamp
///
/// [`in_select`](Self::in_select) asks SQL which values a column may hold; a `TimeSpec`, kept
/// in two columns, is refused there. [`Expr`](super::Expr)'s comparisons compare expressions
/// over a row, such as a column with [`Expr::now`](super::Expr::now).
///
/// What a filter names is checked against the table before anything is sent: an unknown
/// column, a value of another kind and `NULL` as a value are `Usage`.
#[derive(Debug, Clone, PartialEq)]
#[must_use]
pub struct Filter(pub(crate) Node);

impl Default for Filter {
    fn default() -> Self {
        Self::all()
    }
}

impl Filter {
    /// Every row.
    pub fn all() -> Self {
        Self(Node::All)
    }

    fn compare(column: &str, op: Op, value: Value) -> Self {
        Self(Node::Compare(column.to_owned(), op, value))
    }

    /// Rows whose `column` equals `value`.
    pub fn eq(column: &str, value: impl Into<Value>) -> Self {
        Self::compare(column, Op::Eq, value.into())
    }

    /// Rows whose `column` differs from `value`.
    pub fn ne(column: &str, value: impl Into<Value>) -> Self {
        Self::compare(column, Op::Ne, value.into())
    }

    /// Rows whose `column` is less than `value`.
    pub fn lt(column: &str, value: impl Into<Value>) -> Self {
        Self::compare(column, Op::Lt, value.into())
    }

    /// Rows whose `column` is at most `value`.
    pub fn le(column: &str, value: impl Into<Value>) -> Self {
        Self::compare(column, Op::Le, value.into())
    }

    /// Rows whose `column` is greater than `value`.
    pub fn gt(column: &str, value: impl Into<Value>) -> Self {
        Self::compare(column, Op::Gt, value.into())
    }

    /// Rows whose `column` is at least `value`.
    pub fn ge(column: &str, value: impl Into<Value>) -> Self {
        Self::compare(column, Op::Ge, value.into())
    }

    /// Rows whose `column` is one of `values`; none when `values` is empty.
    pub fn in_list<V: Into<Value>>(column: &str, values: impl IntoIterator<Item = V>) -> Self {
        Self(Node::In(
            column.to_owned(),
            values.into_iter().map(Into::into).collect(),
        ))
    }

    /// Rows whose `column` is empty.
    pub fn is_null(column: &str) -> Self {
        Self(Node::IsNull(column.to_owned()))
    }

    /// Rows whose text `column` starts with `prefix`, compared by bytes, case and all.
    pub fn prefix(column: &str, prefix: &str) -> Self {
        Self(Node::Prefix(column.to_owned(), prefix.to_owned()))
    }

    /// Rows whose `column` is one of the values the query `select` answers: SQL `column IN
    /// (select)`, so a set of any size is never sent as parameters.
    ///
    /// `select` is a query of one column, in the SQL of the store the filter runs on, with
    /// `$1`, `$2` and on for `params`, each named at least once and none beyond. The store
    /// numbers them after the filter's own, so the filter combines with any other. It runs as
    /// given, in the transaction the filter runs in: it may read any table, a record table
    /// included, and a mistake in it is the database's error. A nested column is `Usage`.
    ///
    /// The text sits inside the store's own `IN ( )`, so it is held to a plain subset of SQL
    /// that the store reads one way only, checked against the store each time the filter runs;
    /// anything outside it is `Usage`. On both stores: ASCII, with no control character but a
    /// tab and a line break; strings `'…'` and quoted names `"…"`, a doubled quote their only
    /// escape; no comments, no backslash, no `` ` ``, no `;`; a `$` only as a `$n` parameter
    /// between other words (not `a$1`); parentheses that balance. So `E'\''`, `U&'…'`, `$$…$$`
    /// and `-- note` are refused by design. On SQLite, no `?`, `:`, `@`, `#` or `[ ]`, each of
    /// which starts a parameter or a quoted name there. On PostgreSQL, `::` casts, `[ ]` and the
    /// operators `@@`, `@>` and `<@`, and no other `:` or `@`, no `?` and no `#`.
    pub fn in_select<V: Into<Value>>(
        column: &str,
        select: &str,
        params: impl IntoIterator<Item = V>,
    ) -> Self {
        Self(Node::InSelect(
            column.to_owned(),
            select.to_owned(),
            params.into_iter().map(Into::into).collect(),
        ))
    }

    /// Rows this filter and `other` both answer.
    pub fn and(self, other: Filter) -> Self {
        Self(Node::And(Box::new(self.0), Box::new(other.0)))
    }

    /// Rows this filter or `other` answers.
    pub fn or(self, other: Filter) -> Self {
        Self(Node::Or(Box::new(self.0), Box::new(other.0)))
    }

    /// Refuses a filter `def` cannot answer, before anything is sent to a store of `dialect`
    /// (`None` for a filter no store runs, such as a partial index's).
    pub(crate) fn check(&self, def: &Def, dialect: Option<Dialect>) -> Result<()> {
        check(&self.0, def, dialect)
    }

    /// Whether the filter has no criteria: [`all`](Self::all), alone or joined only with
    /// itself, or `or`-ed with anything.
    pub(crate) fn is_all(&self) -> bool {
        fn all(node: &Node) -> bool {
            match node {
                Node::All => true,
                Node::And(left, right) => all(left) && all(right),
                Node::Or(left, right) => all(left) || all(right),
                _ => false,
            }
        }
        all(&self.0)
    }
}

/// The kind of the column `name` of `def`, the revision included.
pub(crate) fn column_kind(def: &Def, name: &str) -> Result<ColumnKind> {
    if name == REVISION {
        return Ok(ColumnKind::Int);
    }
    def.position(name)
        .map(|index| def.columns[index].kind())
        .ok_or_else(|| Error::usage(format!("table {} has no column {name}", def.name)))
}

fn check(node: &Node, def: &Def, dialect: Option<Dialect>) -> Result<()> {
    match node {
        Node::All => Ok(()),
        Node::Compare(column, _, value) => check_value(def, column, value),
        Node::In(column, values) => {
            column_kind(def, column)?;
            values
                .iter()
                .try_for_each(|value| check_value(def, column, value))
        }
        Node::IsNull(column) => column_kind(def, column).map(|_| ()),
        Node::Prefix(column, _) => match column_kind(def, column)? {
            ColumnKind::Text => Ok(()),
            _ => Err(Error::usage(format!(
                "table {}: a prefix is of a text column, and {column} is not one",
                def.name
            ))),
        },
        Node::InSelect(column, select, params) => {
            match column_kind(def, column)? {
                ColumnKind::Nested => {
                    return Err(Error::usage(format!(
                        "table {}: a nested column takes is_null only, and {column} is one",
                        def.name
                    )));
                }
                ColumnKind::TimeSpec => {
                    return Err(Error::usage(format!(
                        "table {}: in_select compares one column, and time spec {column} is kept \
                         in two, its seconds and its nanoseconds",
                        def.name
                    )));
                }
                _ => {}
            }
            // The text sits inside the store's own SQL: it is read as that store reads it. With
            // no store (a partial index), it is refused elsewhere.
            if let Some(dialect) = dialect {
                let found = clause::parameters(select, dialect).map_err(|why| {
                    Error::usage(format!(
                        "table {}: an in_select query is refused on {dialect}: {why}",
                        def.name
                    ))
                })?;
                check_parameters(def, &found, params.len())?;
            }
            Ok(())
        }
        Node::Expr(_, left, right) => expr::check_compare(def, left, right).map(|_| ()),
        Node::And(left, right) | Node::Or(left, right) => {
            check(left, def, dialect)?;
            check(right, def, dialect)
        }
    }
}

fn check_parameters(def: &Def, found: &[clause::Parameter], given: usize) -> Result<()> {
    let named: Vec<u64> = found.iter().map(|parameter| parameter.number).collect();
    let given = u64::try_from(given).unwrap_or(u64::MAX);
    if let Some(number) = named
        .iter()
        .find(|number| **number == 0 || **number > given)
    {
        return Err(Error::usage(format!(
            "table {}: an in_select query names ${number}, and {given} parameters are given",
            def.name
        )));
    }
    if let Some(unnamed) = (1..=given).find(|number| !named.contains(number)) {
        return Err(Error::usage(format!(
            "table {}: an in_select query never names ${unnamed}, which is given",
            def.name
        )));
    }
    Ok(())
}

fn check_value(def: &Def, column: &str, value: &Value) -> Result<()> {
    let kind = column_kind(def, column)?;
    let fits = match (kind, value) {
        (_, Value::Null) => {
            return Err(Error::usage(format!(
                "table {}: compare {column} with a value; an empty column is is_null",
                def.name
            )));
        }
        (ColumnKind::Timestamp | ColumnKind::TimeSpec, Value::Text(text)) => {
            row::instant_text(text, kind).is_some()
        }
        (ColumnKind::Int, Value::Int(_))
        | (ColumnKind::Real, Value::Int(_) | Value::Real(_))
        | (ColumnKind::Text, Value::Text(_))
        | (ColumnKind::Bytes, Value::Bytes(_)) => true,
        (ColumnKind::Bool, Value::Int(flag)) => *flag == 0 || *flag == 1,
        _ => false,
    };
    if fits {
        Ok(())
    } else {
        Err(Error::usage(format!(
            "table {}: {column} cannot be compared with that value: {}",
            def.name,
            match kind {
                ColumnKind::Nested => "a nested column takes is_null only",
                ColumnKind::Timestamp | ColumnKind::TimeSpec => {
                    "give a Timestamp or RFC 3339 text: an instant column takes an instant, never \
                     a number"
                }
                _ => "it is of another kind",
            }
        )))
    }
}

/// The order of the rows a query answers: columns, each ascending or descending, then the key
/// ascending, so the order is the same every time. An empty column comes first ascending and
/// last descending.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[must_use]
pub struct Order(pub(crate) Vec<(String, bool)>);

impl Order {
    /// By key, ascending.
    pub fn by_key() -> Self {
        Self(Vec::new())
    }

    /// By `column`, ascending.
    pub fn asc(column: &str) -> Self {
        Self::by_key().then_asc(column)
    }

    /// By `column`, descending.
    pub fn desc(column: &str) -> Self {
        Self::by_key().then_desc(column)
    }

    /// Then by `column`, ascending.
    pub fn then_asc(mut self, column: &str) -> Self {
        self.0.push((column.to_owned(), false));
        self
    }

    /// Then by `column`, descending.
    pub fn then_desc(mut self, column: &str) -> Self {
        self.0.push((column.to_owned(), true));
        self
    }

    /// Refuses an order `def` cannot sort by, before anything is sent.
    pub(crate) fn check(&self, def: &Def) -> Result<()> {
        for (column, _) in &self.0 {
            if column_kind(def, column)? == ColumnKind::Nested {
                return Err(Error::usage(format!(
                    "table {}: nested column {column} has no order",
                    def.name
                )));
            }
        }
        Ok(())
    }
}
