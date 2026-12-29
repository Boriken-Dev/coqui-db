// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Which rows a query answers: typed conditions over a table's columns.

#![cfg_attr(
    not(any(feature = "sqlite", feature = "postgres")),
    allow(dead_code, reason = "only a store reads a filter")
)]

use super::clause;
use super::expr::{self, Term};
use super::order::{Order, nullable};
use super::query::Query;
use super::row;
use super::table::{Area, ColumnKind, Def, REVISION};
use super::words::Words;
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
    NotNull(String),
    Prefix(String, String),
    Contains(String, String),
    Suffix(String, String),
    InSelect(String, String, Vec<Value>),
    /// Columns compared with the rows a query answers, as a row when there are several.
    InQuery(Vec<String>, Box<Query>),
    /// Two expressions compared, as [`Expr::eq`](super::Expr::eq) and the others make them.
    Expr(Op, Term, Term),
    /// The rows after a cursor in an order.
    Past(Box<Cursor>),
    /// The rows whose text index on the column holds the words.
    Matches(String, Words),
    /// The rows whose bounds are inside the area, or meet it.
    Area(Spatial, Area),
    Not(Box<Node>),
    And(Box<Node>, Box<Node>),
    Or(Box<Node>, Box<Node>),
}

/// How an area filter compares a row's box with the area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Spatial {
    /// The box inside the area, edges included.
    Within,
    /// The box and the area share a point, an edge included.
    Intersects,
}

/// A position in an order: the values of a row's order columns, then its key columns the order
/// does not name.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Cursor {
    pub(crate) order: Order,
    pub(crate) values: Vec<Value>,
    /// Whether the row at the cursor is answered too.
    pub(crate) inclusive: bool,
}

/// The rows a query answers: conditions on columns, joined with [`and`](Self::and) and
/// [`or`](Self::or) and turned around with [`not`](Self::not).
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
/// what a write keeps. A nested or vector column takes [`is_null`](Self::is_null) and
/// [`not_null`](Self::not_null) only. Text and bytes compare by their bytes, the same on every
/// store. A condition on a column is false for a row where the column is empty, except
/// `is_null`; [`not`](Self::not) answers every row its filter does not, those included.
///
/// [`TimeSpec`]: super::ColumnKind::TimeSpec
/// [`Timestamp`]: super::ColumnKind::Timestamp
///
/// [`in_query`](Self::in_query) compares a column with what a [`Query`] answers, read by the
/// database, so a set of any size is never sent. [`past`](Self::past) and
/// [`at_or_past`](Self::at_or_past) are keyset cursors. [`Expr`](super::Expr)'s comparisons
/// compare expressions over a row, such as a column with [`Expr::now`](super::Expr::now).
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

    /// Rows whose `column` is not empty.
    pub fn not_null(column: &str) -> Self {
        Self(Node::NotNull(column.to_owned()))
    }

    /// Rows whose text `column` starts with `prefix`, compared by bytes, case and all.
    pub fn prefix(column: &str, prefix: &str) -> Self {
        Self(Node::Prefix(column.to_owned(), prefix.to_owned()))
    }

    /// Rows whose text `column` holds `needle` anywhere, compared by bytes, case and all.
    ///
    /// An empty `needle` answers every row whose `column` is not empty.
    pub fn contains(column: &str, needle: &str) -> Self {
        Self(Node::Contains(column.to_owned(), needle.to_owned()))
    }

    /// Rows whose text `column` ends with `suffix`, compared by bytes, case and all.
    ///
    /// An empty `suffix` answers every row whose `column` is not empty.
    pub fn suffix(column: &str, suffix: &str) -> Self {
        Self(Node::Suffix(column.to_owned(), suffix.to_owned()))
    }

    /// Rows whose `column` is one of the values `query` answers, read by the database in the
    /// same statement: no set is sent as parameters, whatever its size.
    ///
    /// `query` answers one column, of `column`'s kind (an instant column of the same kind, so a
    /// [`TimeSpec`](super::ColumnKind::TimeSpec) compares both of its columns). It may read any
    /// table the store has opened or attached, this one included, and may be ordered and
    /// limited ("the oldest 100") or compound. Its values join the statement's parameters.
    ///
    /// Negated with [`not`](Self::not), it answers the rows whose `column` is none of the
    /// values; a plain query of one table is then sent as a correlated `NOT EXISTS`. A negated
    /// `in_query` compares columns that may not be empty, `column` and the query's: `Usage`
    /// otherwise.
    pub fn in_query(column: &str, query: Query) -> Self {
        Self(Node::InQuery(vec![column.to_owned()], Box::new(query)))
    }

    /// Rows whose `columns`, as a row, are one of the rows `query` answers: SQL `(a, b) IN
    /// (query)`. `query` answers as many columns, each of the kind of the column at its
    /// position. As [`in_query`](Self::in_query) otherwise.
    pub fn tuple_in_query(columns: &[&str], query: Query) -> Self {
        Self(Node::InQuery(
            columns.iter().map(|&column| column.to_owned()).collect(),
            Box::new(query),
        ))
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
    ///
    /// Deprecated: [`in_query`](Self::in_query) takes a typed [`Query`], which needs no SQL.
    ///
    /// ```compile_fail
    /// #![deny(deprecated)]
    /// let _ = coqui_db::records::Filter::in_select("id", "SELECT 1", Vec::<coqui_db::Value>::new());
    /// ```
    #[deprecated(note = "use Filter::in_query, which takes a typed Query and needs no SQL")]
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

    /// The rows after `cursor` in `order`, a keyset page's next rows: strictly after, so the row
    /// at the cursor is not answered again.
    ///
    /// `cursor` holds a row's values of `order`'s columns, in order, then of the table's key
    /// columns `order` does not name (the tie-break the order adds), so a row is taken from the
    /// last page as it was answered. Each of these columns may not be empty, and an order by an
    /// expression has no cursor: `Usage` otherwise, as for a cursor of another length. When
    /// every column runs one way the filter is one row comparison, `(a, b) > ($1, $2)`, which
    /// an index on those columns in that order serves on both stores; with mixed directions it
    /// is the comparison expanded, `a > $1 OR (a = $1 AND b < $2)`. A `TimeSpec` column is its
    /// two columns, and a `Timestamp` value finer than a microsecond keeps its meaning against
    /// the floored values stored, as [`gt`](Self::gt) and [`lt`](Self::lt) do. The page before
    /// is `past` in [`Order::reversed`], read in that order and turned around.
    pub fn past(order: &Order, cursor: &[Value]) -> Self {
        Self::cursor(order, cursor, false)
    }

    /// The row at `cursor` and the rows after it in `order`: [`past`](Self::past) with the
    /// cursor's own row included.
    pub fn at_or_past(order: &Order, cursor: &[Value]) -> Self {
        Self::cursor(order, cursor, true)
    }

    fn cursor(order: &Order, cursor: &[Value], inclusive: bool) -> Self {
        Self(Node::Past(Box::new(Cursor {
            order: order.clone(),
            values: cursor.to_vec(),
            inclusive,
        })))
    }

    /// Rows whose text `column` holds `words`, by the column's text index
    /// ([`Table::text_index`](super::Table::text_index)): one of them, every one, or the phrase,
    /// as `words` was made. A row whose column is empty, or outside a partial index's rows,
    /// holds no word; `.or(Filter::eq(column, ""))` keeps the rows of no words as well, read by
    /// index too when the column has a [hash index](super::Table::hash_index). The
    /// words are parameters, so a quote or a keyword in one is only a character. A column with
    /// no text index is `Usage`.
    pub fn matches(column: &str, words: Words) -> Self {
        Self(Node::Matches(column.to_owned(), words))
    }

    /// Rows whose box, the four columns of the table's bounds index
    /// ([`Table::bounds_index`](super::Table::bounds_index)), lies inside `area`, its edges
    /// included. The index narrows the rows, and their own columns decide, so a box on the
    /// area's edge is inside on every store. `Usage` for a table with no bounds index, and for
    /// an area whose least value exceeds its greatest (one across the antimeridian) or that is
    /// not finite.
    pub fn within(area: Area) -> Self {
        Self(Node::Area(Spatial::Within, area))
    }

    /// Rows whose box shares a point with `area`, an edge or a corner included. As
    /// [`within`](Self::within) otherwise.
    pub fn intersects(area: Area) -> Self {
        Self(Node::Area(Spatial::Intersects, area))
    }

    /// Rows this filter and `other` both answer.
    pub fn and(self, other: Filter) -> Self {
        Self(Node::And(Box::new(self.0), Box::new(other.0)))
    }

    /// Rows this filter or `other` answers.
    pub fn or(self, other: Filter) -> Self {
        Self(Node::Or(Box::new(self.0), Box::new(other.0)))
    }

    /// Rows this filter does not answer: every one where it is false, a row whose column is
    /// empty included, so `Filter::eq("c", 1).not()` answers the rows whose `c` is empty too.
    /// The negation of [`Filter::all`] answers nothing and is `Usage`.
    #[expect(
        clippy::should_implement_trait,
        reason = "a filter is built, never computed: `!` would read as a Rust boolean"
    )]
    pub fn not(self) -> Self {
        Self(Node::Not(Box::new(self.0)))
    }

    /// Refuses a filter `def` cannot answer, before anything is sent to a store of `dialect`
    /// (`None` for a filter no store runs, such as a partial index's).
    pub(crate) fn check(&self, def: &Def, dialect: Option<Dialect>) -> Result<()> {
        check(&self.0, def, dialect, false)
    }

    /// Whether the filter has no criteria: [`all`](Self::all), alone or joined only with
    /// itself, or `or`-ed with anything.
    pub(crate) fn is_all(&self) -> bool {
        is_all(&self.0)
    }

    /// The queries the filter compares columns with, each once, outermost first.
    pub(crate) fn queries(&self) -> Vec<&Query> {
        fn gather<'f>(node: &'f Node, found: &mut Vec<&'f Query>) {
            match node {
                Node::InQuery(_, query) => found.push(query),
                Node::Not(inner) => gather(inner, found),
                Node::And(left, right) | Node::Or(left, right) => {
                    gather(left, found);
                    gather(right, found);
                }
                _ => {}
            }
        }
        let mut found = Vec::new();
        gather(&self.0, &mut found);
        found
    }
}

/// The columns a filter of columns and values names (a partial index's), each once.
pub(crate) fn named_columns(node: &Node) -> Vec<String> {
    fn gather(node: &Node, found: &mut Vec<String>) {
        match node {
            Node::Compare(column, ..)
            | Node::In(column, _)
            | Node::IsNull(column)
            | Node::NotNull(column)
            | Node::Prefix(column, _)
            | Node::Contains(column, _)
            | Node::Suffix(column, _) => {
                if !found.contains(column) {
                    found.push(column.clone());
                }
            }
            Node::Not(inner) => gather(inner, found),
            Node::And(left, right) | Node::Or(left, right) => {
                gather(left, found);
                gather(right, found);
            }
            _ => {}
        }
    }
    let mut found = Vec::new();
    gather(node, &mut found);
    found
}

fn is_all(node: &Node) -> bool {
    match node {
        Node::All => true,
        Node::And(left, right) => is_all(left) && is_all(right),
        Node::Or(left, right) => is_all(left) || is_all(right),
        _ => false,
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

/// `node` checked against `def`; `negated` when an odd number of `not`s stand over it.
fn check(node: &Node, def: &Def, dialect: Option<Dialect>, negated: bool) -> Result<()> {
    match node {
        Node::All => Ok(()),
        Node::Compare(column, _, value) => check_value(def, column, value),
        Node::In(column, values) => {
            let kind = column_kind(def, column)?;
            if kind == ColumnKind::Vector {
                return Err(whole_refused(def, column, kind));
            }
            values
                .iter()
                .try_for_each(|value| check_value(def, column, value))
        }
        Node::IsNull(column) | Node::NotNull(column) => column_kind(def, column).map(|_| ()),
        Node::Prefix(column, _) | Node::Contains(column, _) | Node::Suffix(column, _) => {
            let what = match node {
                Node::Prefix(..) => "a prefix",
                Node::Contains(..) => "contains",
                _ => "a suffix",
            };
            match column_kind(def, column)? {
                ColumnKind::Text => Ok(()),
                _ => Err(Error::usage(format!(
                    "table {}: {what} is of a text column, and {column} is not one",
                    def.name
                ))),
            }
        }
        Node::InSelect(column, select, params) => {
            match column_kind(def, column)? {
                kind @ (ColumnKind::Nested | ColumnKind::Vector) => {
                    return Err(whole_refused(def, column, kind));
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
        Node::InQuery(columns, query) => check_in_query(def, columns, query, dialect, negated),
        Node::Expr(_, left, right) => expr::check_compare(def, left, right).map(|_| ()),
        Node::Past(cursor) => cursor.check(def),
        Node::Matches(column, _) => match def.text_index(column) {
            Some(_) => Ok(()),
            None => Err(Error::usage(format!(
                "table {}: a text match reads a text index, and column {column} has none",
                def.name
            ))),
        },
        Node::Area(_, area) => {
            if def.bounds().is_none() {
                return Err(Error::usage(format!(
                    "table {}: an area filter reads the bounds index, and the table has none",
                    def.name
                )));
            }
            let finite = [area.min_x, area.max_x, area.min_y, area.max_y]
                .iter()
                .all(|value| value.is_finite());
            if !finite || area.min_x > area.max_x || area.min_y > area.max_y {
                return Err(Error::usage(format!(
                    "table {}: an area is finite, each least value at most its greatest (one \
                     across the antimeridian is two areas)",
                    def.name
                )));
            }
            Ok(())
        }
        Node::Not(inner) => {
            if is_all(inner) {
                return Err(Error::usage(format!(
                    "a filter on table {} negates one of no criteria, which answers no row",
                    def.name
                )));
            }
            check(inner, def, dialect, !negated)
        }
        Node::And(left, right) | Node::Or(left, right) => {
            check(left, def, dialect, negated)?;
            check(right, def, dialect, negated)
        }
    }
}

/// Refuses `columns` of `def` compared with what `query` answers, unless they match one for
/// one; negated, none of them may be empty.
fn check_in_query(
    def: &Def,
    columns: &[String],
    query: &Query,
    dialect: Option<Dialect>,
    negated: bool,
) -> Result<()> {
    if columns.is_empty() {
        return Err(Error::usage(format!(
            "table {}: a tuple_in_query names no column",
            def.name
        )));
    }
    let outputs = query.check(dialect)?;
    if outputs.len() != columns.len() {
        return Err(Error::usage(format!(
            "table {}: {} columns are compared with a query of {}",
            def.name,
            columns.len(),
            outputs.len()
        )));
    }
    for (column, output) in columns.iter().zip(&outputs) {
        let kind = column_kind(def, column)?;
        if kind.whole().is_some() {
            return Err(whole_refused(def, column, kind));
        }
        if kind != output.kind {
            return Err(Error::usage(format!(
                "table {}: column {column} holds {kind:?}, and the query's column {} holds {:?}",
                def.name, output.name, output.kind
            )));
        }
        if negated && nullable(def, column) {
            return Err(Error::usage(format!(
                "table {}: a negated in_query compares columns that may not be empty, and \
                 {column} may be",
                def.name
            )));
        }
        if let (true, Some(empty)) = (negated, &output.empty) {
            return Err(Error::usage(format!(
                "table {}: a negated in_query compares columns that may not be empty, and the \
                 query's column {empty} may be",
                def.name
            )));
        }
    }
    Ok(())
}

impl Cursor {
    /// Refuses a cursor `def`'s rows cannot be placed against.
    fn check(&self, def: &Def) -> Result<()> {
        let keys = self.order.cursor_keys(def)?;
        if keys.len() != self.values.len() {
            return Err(Error::usage(format!(
                "table {}: a cursor over this order holds {} values, the order's columns then \
                 the key columns it does not name, and {} are given",
                def.name,
                keys.len(),
                self.values.len()
            )));
        }
        keys.iter()
            .zip(&self.values)
            .try_for_each(|(key, value)| check_value(def, &key.column, value))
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

/// `Usage` for `column`, of a `kind` read and written whole, in a comparison.
fn whole_refused(def: &Def, column: &str, kind: ColumnKind) -> Error {
    Error::usage(format!(
        "table {}: a {} column takes is_null and not_null only, and {column} is one",
        def.name,
        kind.whole().unwrap_or("nested")
    ))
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
                ColumnKind::Nested => "a nested column takes is_null and not_null only",
                ColumnKind::Vector => "a vector column takes is_null and not_null only",
                ColumnKind::Timestamp | ColumnKind::TimeSpec => {
                    "give a Timestamp or RFC 3339 text: an instant column takes an instant, never \
                     a number"
                }
                _ => "it is of another kind",
            }
        )))
    }
}
