// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The text of a checked [`Query`], per store: a read of one table, or a set operation written
//! so the store's precedence reads it as its method chain. Pure: a query and a dialect in, a
//! statement out.

use super::expr::{self, Aggregate, Kind, Lowered, Render, Term};
use super::filter::{Filter, column_kind};
use super::group::{self, Lifted};
use super::instant;
use super::order::{By, Order};
use super::plan::{Param, Statement};
use super::query::{Body, Output, Query, Select, SetOp};
use super::render::{self, Sorted, column_parts, quote};
use super::table::{ColumnKind, Def};
use crate::dialect::Dialect;
use crate::value::Value;

/// How a query's columns are read: as stored, to compare with, or as [`RecordTx::select`]
/// decodes them, PostgreSQL's `Timestamp` as its microseconds.
///
/// [`RecordTx::select`]: super::RecordTx::select
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Read {
    Stored,
    Decoded,
}

struct Text<'a> {
    dialect: Dialect,
    params: &'a mut Vec<Param>,
    read: Read,
    /// The derived tables named so far, each `s<n>`.
    named: usize,
}

impl Text<'_> {
    fn alias(&mut self) -> String {
        self.named += 1;
        format!("s{}", self.named)
    }

    fn push(&mut self, value: Value) -> String {
        self.params.push(Param::Value(value));
        format!("${}", self.params.len())
    }
}

/// A checked query as a subquery of a statement whose parameters are `params`: its columns as
/// stored.
pub(crate) fn subquery(query: &Query, dialect: Dialect, params: &mut Vec<Param>) -> String {
    let mut text = Text {
        dialect,
        params,
        read: Read::Stored,
        named: 0,
    };
    body(query, &mut text, false)
}

/// What [`RecordTx::select`](super::RecordTx::select) sends: the answers decoded, a read of one
/// table without an order in key order.
pub(crate) fn select(query: &Query, dialect: Dialect) -> Statement {
    let mut params = Vec::new();
    let mut text = Text {
        dialect,
        params: &mut params,
        read: Read::Decoded,
        named: 0,
    };
    let sql = body(query, &mut text, true);
    Statement::rows(sql, params)
}

/// How many rows a checked query answers.
pub(crate) fn count_of(query: &Query, dialect: Dialect) -> Statement {
    let mut params = Vec::new();
    let mut text = Text {
        dialect,
        params: &mut params,
        read: Read::Stored,
        named: 0,
    };
    let alias = text.alias();
    let inner = body(query, &mut text, false);
    Statement::rows(format!("SELECT count(*) FROM ({inner}) AS {alias}"), params)
}

/// Whether a checked query answers a row.
pub(crate) fn exists(query: &Query, dialect: Dialect) -> Statement {
    let mut params = Vec::new();
    let mut text = Text {
        dialect,
        params: &mut params,
        read: Read::Stored,
        named: 0,
    };
    let inner = body(query, &mut text, false);
    Statement::rows(format!("SELECT EXISTS ({inner})"), params)
}

/// The whole rows of `def` a checked plain query of it answers, as `find` reads them, by key
/// unless ordered.
pub(crate) fn rows(def: &Def, query: &Query, select: &Select, dialect: Dialect) -> Statement {
    let mut params = Vec::new();
    let condition = where_clause(def, &select.filter, dialect, &mut params);
    let order = query.order.clone().unwrap_or_default();
    let by = render::order_by(&render::sorted(def, &order, dialect, &mut params));
    let mut text = Text {
        dialect,
        params: &mut params,
        read: Read::Decoded,
        named: 0,
    };
    let paged = paging(query, &mut text);
    Statement::rows(
        format!(
            "SELECT {} FROM {}{condition} ORDER BY {by}{paged}",
            render::select_list(def, dialect),
            quote(&def.name),
        ),
        params,
    )
}

/// The text of `query`; `top` for the statement itself, where a read of one table with no
/// order is in key order.
fn body(query: &Query, text: &mut Text<'_>, top: bool) -> String {
    match &query.body {
        Body::Select(select) => {
            let Ok(def) = select.def() else {
                return "SELECT NULL WHERE 1 = 0".to_owned();
            };
            if group::is_windowed(select) {
                return windowed_body(query, select, def, text, top);
            }
            if group::is_grouped(select) {
                return grouped_body(query, select, def, text, top);
            }
            let columns = select_list(def, select, text);
            let condition = where_clause(def, &select.filter, text.dialect, text.params);
            let distinct = if select.distinct { "DISTINCT " } else { "" };
            let mut sql = format!(
                "SELECT {distinct}{} FROM {}{condition}",
                columns.join(", "),
                quote(&def.name)
            );
            let order = query.order.clone().or_else(|| top.then(Order::default));
            if let Some(order) = order {
                let terms = if select.distinct {
                    by_position(&order, &answer_of(select, def), true)
                } else {
                    render::sorted(def, &order, text.dialect, text.params)
                };
                sql.push_str(" ORDER BY ");
                sql.push_str(&render::order_by(&terms));
            }
            sql.push_str(&paging(query, text));
            sql
        }
        Body::Set(op, left, right) => {
            let left_text = side(left, *op, true, text);
            let right_text = side(right, *op, false, text);
            let mut sql = format!("{left_text} {} {right_text}", op.keyword());
            if let Some(order) = &query.order {
                let kinds = answer(left);
                sql.push_str(" ORDER BY ");
                sql.push_str(&render::order_by(&by_position(order, &kinds, false)));
            }
            sql.push_str(&paging(query, text));
            sql
        }
    }
}

/// One side of a set operation. A side that is ordered, limited or offset is read from a
/// derived table, since an `ORDER BY` or `LIMIT` written in place would apply to the whole, and so
/// is a compound side unless [`flat_on_the_left`] says the store reads it as written. Neither
/// store takes a parenthesized side.
fn side(query: &Query, parent: SetOp, left: bool, text: &mut Text<'_>) -> String {
    let plain = query.order.is_none() && query.limit.is_none() && query.offset.is_none();
    match &query.body {
        Body::Select(_) if plain => body(query, text, false),
        Body::Set(op, ..) if plain && left && flat_on_the_left(*op, parent, text.dialect) => {
            body(query, text, false)
        }
        _ => {
            let alias = text.alias();
            format!("SELECT * FROM ({}) AS {alias}", body(query, text, false))
        }
    }
}

/// Whether a compound left side of `op`, written in place under `parent`, is read as that side:
/// always on SQLite, which reads a compound left to right with one precedence; on PostgreSQL
/// unless a `UNION` or `EXCEPT` stands under an `INTERSECT`, which binds tighter there. SQLite
/// sorts a derived table in that place again before it merges it with the right side.
fn flat_on_the_left(op: SetOp, parent: SetOp, dialect: Dialect) -> bool {
    dialect != Dialect::Postgres || parent != SetOp::Intersect || op == SetOp::Intersect
}

/// A checked grouped read of `def`, in three levels: the rows the filter keeps, each with the
/// expressions the grouping computes; the groups, each key and aggregate a column named; and
/// the answer, filtered by `having` and ordered by those names.
fn grouped_body(
    query: &Query,
    select: &Select,
    def: &Def,
    text: &mut Text<'_>,
    top: bool,
) -> String {
    let dialect = text.dialect;
    let Ok(grouped) = group::grouped(select, def, query.order.as_ref(), Some(dialect)) else {
        return "SELECT NULL WHERE 1 = 0".to_owned();
    };
    let mut row_items = vec!["*".to_owned()];
    for (name, term) in &grouped.computed {
        if let Ok((lowered, _)) = expr::check_output(def, term) {
            let mut render = Render {
                dialect,
                params: text.params,
            };
            row_items.push(format!("{} AS {}", render.typed(&lowered), quote(name)));
        }
    }
    let condition = where_clause(def, &select.filter, dialect, text.params);
    let rows = format!(
        "SELECT {} FROM {}{condition}",
        row_items.join(", "),
        quote(&def.name)
    );
    let keys: Vec<String> = grouped
        .keys
        .iter()
        .flat_map(|key| column_parts(&grouped.rows, key))
        .collect();
    let mut group_items = keys.clone();
    for lift in &grouped.lifted {
        group_items.extend(lifted(lift, &grouped.rows, dialect, text.params));
    }
    let rows_alias = text.alias();
    let mut groups = format!(
        "SELECT {} FROM ({rows}) AS {rows_alias}",
        group_items.join(", ")
    );
    let order = grouped.order.clone().or_else(|| top.then(Order::default));
    if !keys.is_empty() {
        groups.push_str(" GROUP BY ");
        groups.push_str(&keys.join(", "));
        // An order of grouping keys alone is the groups' own too: SQLite then sorts once, for
        // the GROUP BY, and reads the groups in order, where the answer's order alone sorts
        // them again. The answer keeps its order, which is what decides the rows' order.
        if let Some(order) = order
            .as_ref()
            .filter(|order| by_grouping(order, &grouped.keys))
        {
            let terms = render::sorted(&grouped.answer, order, dialect, text.params);
            groups.push_str(" ORDER BY ");
            groups.push_str(&render::order_by(&terms));
        }
    }
    let groups_alias = text.alias();
    let outputs = answer_list(&grouped.answer, &grouped.items, text);
    let having = having_clause(
        &grouped.answer,
        grouped.having.as_ref(),
        text,
        &groups_alias,
    );
    let mut sql = format!(
        "SELECT {} FROM ({groups}) AS {groups_alias}{having}",
        outputs.join(", ")
    );
    if let Some(order) = order {
        let terms = render::sorted(&grouped.answer, &order, dialect, text.params);
        if !terms.is_empty() {
            sql.push_str(" ORDER BY ");
            sql.push_str(&render::order_by(&terms));
        }
    }
    sql.push_str(&paging(query, text));
    sql
}

/// Whether `order` names grouping keys alone, so the groups can be sorted by it: its tie-break
/// adds only the keys it leaves out.
fn by_grouping(order: &Order, keys: &[String]) -> bool {
    order
        .keys
        .iter()
        .all(|key| matches!(&key.by, By::Column(name) if keys.contains(name)))
}

/// A checked read of `def` with running sums, in two levels: the rows the filter keeps, each
/// sum a column named, its frame written out so no store's default decides it; and the
/// answer, filtered by `having` and ordered by those names.
fn windowed_body(
    query: &Query,
    select: &Select,
    def: &Def,
    text: &mut Text<'_>,
    top: bool,
) -> String {
    let dialect = text.dialect;
    let Ok(windowed) = group::windowed(select, def, query.order.as_ref(), Some(dialect)) else {
        return "SELECT NULL WHERE 1 = 0".to_owned();
    };
    let mut row_items = vec!["*".to_owned()];
    for window in &windowed.windows {
        let terms = render::sorted(def, &window.order, dialect, text.params);
        let sum = format!(
            "sum({}) OVER (ORDER BY {} ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW)",
            quote(&window.column),
            render::order_by(&terms)
        );
        let sum = match (dialect, window.kind) {
            (Dialect::Postgres, ColumnKind::Int) => format!("({sum})::int8"),
            (Dialect::Sqlite, ColumnKind::Real) => format!("CAST({sum} AS REAL)"),
            _ => sum,
        };
        row_items.push(format!("{sum} AS {}", quote(&window.name)));
    }
    let condition = where_clause(def, &select.filter, dialect, text.params);
    let rows = format!(
        "SELECT {} FROM {}{condition}",
        row_items.join(", "),
        quote(&def.name)
    );
    let rows_alias = text.alias();
    let outputs = answer_list(&windowed.answer, &windowed.items, text);
    let having = having_clause(
        &windowed.answer,
        windowed.having.as_ref(),
        text,
        &rows_alias,
    );
    let mut sql = format!(
        "SELECT {} FROM ({rows}) AS {rows_alias}{having}",
        outputs.join(", ")
    );
    let order = windowed.order.clone().or_else(|| top.then(Order::default));
    if let Some(order) = order {
        let terms = render::sorted(&windowed.answer, &order, dialect, text.params);
        sql.push_str(" ORDER BY ");
        sql.push_str(&render::order_by(&terms));
    }
    sql.push_str(&paging(query, text));
    sql
}

/// ` WHERE` and `filter` of rows of `def`, or nothing when it keeps every row: SQLite reads
/// `c IN (SELECT k FROM t)` from t's index on `k` only when that subquery has no `WHERE` at all.
fn where_clause(def: &Def, filter: &Filter, dialect: Dialect, params: &mut Vec<Param>) -> String {
    if filter.is_all() {
        return String::new();
    }
    format!(
        " WHERE {}",
        render::condition(def, &filter.0, dialect, params)
    )
}

/// ` WHERE` and `having` of the rows of `answer`, read from the derived table `alias`, or
/// nothing when there is none or it keeps every row.
fn having_clause(
    answer: &Def,
    having: Option<&Filter>,
    text: &mut Text<'_>,
    alias: &str,
) -> String {
    match having {
        Some(having) if !having.is_all() => format!(
            " WHERE {}",
            render::condition_in(answer, &having.0, text.dialect, text.params, alias)
        ),
        _ => String::new(),
    }
}

/// What a grouped or windowed read answers, each item over the columns of `answer`, as `text`
/// reads them.
fn answer_list(answer: &Def, items: &[(String, Term)], text: &mut Text<'_>) -> Vec<String> {
    let mut columns = Vec::new();
    for (_, term) in items {
        let Ok((lowered, _)) = expr::check_output(answer, term) else {
            continue;
        };
        match &lowered {
            Lowered::Column(name, _) => {
                columns.extend(answered(answer, name, text.read, text.dialect));
            }
            _ => {
                let mut render = Render {
                    dialect: text.dialect,
                    params: text.params,
                };
                columns.extend(render.output(&lowered));
            }
        }
    }
    columns
}

/// Where a time spec's seconds start, so every instant from year 0 on is a whole number of at
/// most 12 digits and its text sorts as the number does.
const YEAR_0: i64 = 62_167_219_200;

/// An instant over a group's rows as one value whose order is the instant's, seconds and
/// nanoseconds together: their sum in nanoseconds since year 0, past what 64 bits hold, so a
/// `numeric` on PostgreSQL and fixed-width digits on SQLite.
fn instant_value(seconds: &str, nanoseconds: &str, dialect: Dialect) -> String {
    if dialect == Dialect::Postgres {
        format!("(({seconds} + {YEAR_0})::numeric * 1000000000 + {nanoseconds})")
    } else {
        // printf writes an empty value as 0, so an empty instant stays empty.
        format!(
            "(CASE WHEN {seconds} IS NOT NULL THEN printf('%012d%09d', {seconds} + {YEAR_0}, \
             {nanoseconds}) END)"
        )
    }
}

/// The seconds and nanoseconds of an instant [`instant_value`] made.
fn instant_parts(value: &str, dialect: Dialect) -> (String, String) {
    if dialect == Dialect::Postgres {
        (
            format!("(div({value}, 1000000000) - {YEAR_0})::int8"),
            format!("mod({value}, 1000000000)::int8"),
        )
    } else {
        (
            format!("(CAST(substr({value}, 1, 12) AS INTEGER) - {YEAR_0})"),
            format!("CAST(substr({value}, 13) AS INTEGER)"),
        )
    }
}

/// The SQL columns of the groups answering `lift`, each named, over the columns of `rows`.
fn lifted(lift: &Lifted, rows: &Def, dialect: Dialect, params: &mut Vec<Param>) -> Vec<String> {
    let postgres = dialect == Dialect::Postgres;
    let name = quote(&lift.name);
    let of = match &lift.of {
        Some(of) => match expr::check_output(rows, of) {
            Ok((lowered, _)) => Some(lowered),
            Err(_) => return vec![format!("NULL AS {name}")],
        },
        None => None,
    };
    let mut render = Render { dialect, params };
    let Some(of) = of else {
        return vec![format!("count(*) AS {name}")];
    };
    let instant = of.kind() == Kind::Instant;
    let native = matches!(of, Lowered::Column(_, ColumnKind::Timestamp));
    // An instant other than a native column is one ordered value of its two parts.
    let value = |render: &mut Render<'_>| {
        if instant && !native {
            let (seconds, nanoseconds) = render.pair(&of);
            instant_value(&seconds, &nanoseconds, dialect)
        } else {
            render.typed(&of)
        }
    };
    let real = lift.kind == ColumnKind::Real && !postgres;
    let sql = match lift.aggregate {
        Aggregate::Count => "count(*)".to_owned(),
        Aggregate::CountDistinct => format!("count(DISTINCT {})", value(&mut render)),
        Aggregate::CountValues => format!("count({})", value(&mut render)),
        Aggregate::Min | Aggregate::Max => {
            let function = lift.aggregate.name();
            let extreme = format!("{function}({})", value(&mut render));
            if lift.kind == ColumnKind::TimeSpec {
                let (seconds, nanoseconds) = instant_parts(&extreme, dialect);
                return vec![
                    format!("{seconds} AS {name}"),
                    format!(
                        "{nanoseconds} AS {}",
                        quote(&super::table::nanoseconds_column(&lift.name))
                    ),
                ];
            }
            if real {
                format!("CAST({extreme} AS REAL)")
            } else {
                extreme
            }
        }
        Aggregate::Avg if postgres => format!("avg({})::float8", value(&mut render)),
        Aggregate::Avg => format!("avg({})", value(&mut render)),
        // PostgreSQL sums integers as a numeric: back to 64 bits, an error past them, as
        // SQLite's integer sum is. SQLite also fails on a partial sum past them in the
        // order it reads the rows, though the total would fit.
        Aggregate::Sum if postgres && lift.kind == ColumnKind::Int => {
            format!("sum({})::int8", value(&mut render))
        }
        Aggregate::Sum if real => format!("CAST(sum({}) AS REAL)", value(&mut render)),
        Aggregate::Sum => format!("sum({})", value(&mut render)),
    };
    vec![format!("{sql} AS {name}")]
}

/// The SQL columns a checked read of one table answers, as `text` reads them.
fn select_list(def: &Def, select: &Select, text: &mut Text<'_>) -> Vec<String> {
    if select.exprs.is_none() {
        return select
            .names(def)
            .iter()
            .flat_map(|name| answered(def, name, text.read, text.dialect))
            .collect();
    }
    let mut columns = Vec::new();
    for (_, term) in select.items(def) {
        // Checked before: an expression that does not check answers nothing.
        let Ok((lowered, _)) = expr::check_output(def, &term) else {
            continue;
        };
        match &lowered {
            Lowered::Column(name, _) => {
                columns.extend(answered(def, name, text.read, text.dialect));
            }
            _ => {
                let mut render = Render {
                    dialect: text.dialect,
                    params: text.params,
                };
                columns.extend(render.output(&lowered));
            }
        }
    }
    columns
}

/// The names, kinds and emptiness of the columns a checked read of one table answers.
fn answer_of(select: &Select, def: &Def) -> Vec<(String, ColumnKind, bool)> {
    select
        .outputs(def)
        .unwrap_or_default()
        .into_iter()
        .map(|output| (output.name, output.kind, output.empty.is_some()))
        .collect()
}

/// The names, kinds and emptiness of the columns `query` answers: its leftmost read's.
fn answer(query: &Query) -> Vec<(String, ColumnKind, bool)> {
    match &query.body {
        Body::Select(select) => match select.def() {
            Ok(def) => answer_of(select, def),
            Err(_) => Vec::new(),
        },
        Body::Set(_, left, right) => {
            let mut columns = answer(left);
            for (column, (.., empty)) in columns.iter_mut().zip(answer(right)) {
                column.2 |= empty;
            }
            columns
        }
    }
}

/// A checked order of a query's answer by its columns' positions, which both stores read the
/// same in a compound or distinct query; with `tie`, then the columns the order does not name.
fn by_position(order: &Order, columns: &[(String, ColumnKind, bool)], tie: bool) -> Vec<Sorted> {
    let mut positions = Vec::with_capacity(columns.len());
    let mut at = 1;
    for (_, kind, _) in columns {
        positions.push(at);
        at += if *kind == ColumnKind::TimeSpec { 2 } else { 1 };
    }
    let mut terms = Vec::new();
    let mut add = |index: usize, descending: bool, empty_first: bool| {
        let (_, kind, empty) = &columns[index];
        let width = if *kind == ColumnKind::TimeSpec { 2 } else { 1 };
        for part in 0..width {
            terms.push(Sorted {
                sql: (positions[index] + part).to_string(),
                descending,
                empty_first: empty.then_some(empty_first),
            });
        }
    };
    let mut named = Vec::new();
    for key in &order.keys {
        if let By::Column(name) = &key.by
            && let Some(index) = columns.iter().position(|(column, ..)| column == name)
        {
            add(index, key.descending, key.empty_first());
            named.push(index);
        }
    }
    if tie {
        for index in (0..columns.len()).filter(|index| !named.contains(index)) {
            add(index, order.tie_descending, !order.tie_descending);
        }
    }
    terms
}

/// What a query reads the columns `outputs` of `def` with, as `cell::decode` takes them.
pub(crate) fn decoded(def: &Def, outputs: &[Output], dialect: Dialect) -> String {
    let parts: Vec<String> = outputs
        .iter()
        .flat_map(|output| answered(def, &output.name, Read::Decoded, dialect))
        .collect();
    parts.join(", ")
}

/// What a read of the column `name` of `def` answers: its SQL columns as stored, or decoded.
fn answered(def: &Def, name: &str, read: Read, dialect: Dialect) -> Vec<String> {
    let timestamp = matches!(column_kind(def, name), Ok(ColumnKind::Timestamp));
    if read == Read::Decoded && timestamp && dialect == Dialect::Postgres {
        return vec![instant::postgres_micros(&quote(name))];
    }
    column_parts(def, name)
}

/// `LIMIT` and `OFFSET`, as parameters; SQLite gives an offset a limit of none.
fn paging(query: &Query, text: &mut Text<'_>) -> String {
    let count = |rows: u64| Value::Int(i64::try_from(rows).unwrap_or(i64::MAX));
    let mut sql = String::new();
    match (query.limit, query.offset) {
        (None, None) => {}
        (Some(limit), offset) => {
            sql.push_str(&format!(" LIMIT {}", text.push(count(limit))));
            if let Some(offset) = offset {
                sql.push_str(&format!(" OFFSET {}", text.push(count(offset))));
            }
        }
        (None, Some(offset)) => {
            if text.dialect != Dialect::Postgres {
                sql.push_str(" LIMIT -1");
            }
            sql.push_str(&format!(" OFFSET {}", text.push(count(offset))));
        }
    }
    sql
}

#[cfg(test)]
mod tests {
    use guatiao::Timestamp;

    use super::*;
    use crate::records::{Expr, Filter, Table};

    #[derive(guatiao::ToValue, guatiao::FromValue, guatiao::Schema)]
    struct Event {
        id: i64,
        at: Timestamp,
        kind: String,
        score: Option<i64>,
    }

    #[derive(guatiao::ToValue, guatiao::FromValue, guatiao::Schema)]
    struct Tag {
        item: i64,
        tag: String,
    }

    fn events() -> Table<Event> {
        Table::new::<Event>("events").key(&["id"])
    }

    fn stamped() -> Table<Event> {
        Table::new::<Event>("stamped")
            .key(&["id"])
            .native_timestamp("at")
    }

    fn tags(name: &str) -> Table<Tag> {
        Table::new::<Tag>(name).key(&["item", "tag"])
    }

    fn items(name: &str) -> Query {
        Query::table(&tags(name)).columns(&["item"])
    }

    /// The text `select` sends for `query` on `dialect`, checked first.
    fn sent(query: &Query, dialect: Dialect) -> (String, Vec<Value>) {
        query.check(Some(dialect)).expect("the query checks");
        let statement = select(query, dialect);
        let values = statement
            .params
            .iter()
            .map(|param| match param {
                Param::Value(value) => value.clone(),
                other => panic!("not a value: {other:?}"),
            })
            .collect();
        (statement.sql, values)
    }

    fn sql(query: &Query, dialect: Dialect) -> String {
        sent(query, dialect).0
    }

    #[test]
    fn a_set_operation_means_its_method_chain_on_both_stores() {
        let (a, b, c) = (items("a"), items("b"), items("c"));
        let left = a.clone().union(b.clone()).intersect(c.clone());
        let right = a.clone().union(b.clone().intersect(c.clone()));
        let chain = a.clone().union(b.clone()).union(c.clone());
        // Written plainly, `a UNION b INTERSECT c` is a ∪ (b ∩ c) on PostgreSQL and (a ∪ b) ∩ c
        // on SQLite, which reads left to right: only PostgreSQL needs the left side apart.
        assert_eq!(
            sql(&left, Dialect::Postgres),
            "SELECT * FROM (SELECT \"item\" FROM \"a\" UNION SELECT \"item\" FROM \"b\") AS s1 \
             INTERSECT SELECT \"item\" FROM \"c\""
        );
        assert_eq!(
            sql(&left, Dialect::Sqlite),
            "SELECT \"item\" FROM \"a\" UNION SELECT \"item\" FROM \"b\" INTERSECT SELECT \
             \"item\" FROM \"c\""
        );
        let differs = a.clone().except(b.clone()).intersect(c.clone());
        assert_eq!(
            sql(&differs, Dialect::Postgres),
            "SELECT * FROM (SELECT \"item\" FROM \"a\" EXCEPT SELECT \"item\" FROM \"b\") AS s1 \
             INTERSECT SELECT \"item\" FROM \"c\""
        );
        assert_eq!(
            sql(&differs, Dialect::Sqlite),
            "SELECT \"item\" FROM \"a\" EXCEPT SELECT \"item\" FROM \"b\" INTERSECT SELECT \
             \"item\" FROM \"c\""
        );
        // An intersection binds tighter on PostgreSQL and reads first on SQLite, so on the
        // left of any operation it is read as written on both.
        let both = a.clone().intersect(b.clone()).except(c.clone());
        let then = a
            .clone()
            .intersect(b.clone())
            .union(c.clone())
            .except(items("d"));
        for dialect in [Dialect::Sqlite, Dialect::Postgres] {
            assert_eq!(
                sql(&both, dialect),
                "SELECT \"item\" FROM \"a\" INTERSECT SELECT \"item\" FROM \"b\" EXCEPT SELECT \
                 \"item\" FROM \"c\""
            );
            assert_eq!(
                sql(&then, dialect),
                "SELECT \"item\" FROM \"a\" INTERSECT SELECT \"item\" FROM \"b\" UNION SELECT \
                 \"item\" FROM \"c\" EXCEPT SELECT \"item\" FROM \"d\""
            );
            assert_eq!(
                sql(&right, dialect),
                "SELECT \"item\" FROM \"a\" UNION SELECT * FROM (SELECT \"item\" FROM \
                 \"b\" INTERSECT SELECT \"item\" FROM \"c\") AS s1"
            );
            assert_eq!(
                sql(&chain, dialect),
                "SELECT \"item\" FROM \"a\" UNION SELECT \"item\" FROM \"b\" UNION SELECT \
                 \"item\" FROM \"c\""
            );
        }
        let deeper = a
            .clone()
            .union(b.clone())
            .intersect(c.clone())
            .intersect(items("d"));
        assert_eq!(
            sql(&deeper, Dialect::Postgres),
            "SELECT * FROM (SELECT \"item\" FROM \"a\" UNION SELECT \"item\" FROM \"b\") AS s1 \
             INTERSECT SELECT \"item\" FROM \"c\" INTERSECT SELECT \"item\" FROM \"d\""
        );
        // A limited compound on the left is apart on both: its LIMIT is its own.
        let limited = a.clone().intersect(b.clone()).limit(1).except(c.clone());
        for dialect in [Dialect::Sqlite, Dialect::Postgres] {
            assert_eq!(
                sql(&limited, dialect),
                "SELECT * FROM (SELECT \"item\" FROM \"a\" INTERSECT SELECT \"item\" FROM \"b\" \
                 LIMIT $1) AS s1 EXCEPT SELECT \"item\" FROM \"c\""
            );
        }
        let except = a.clone().except(b.clone().except(c.clone()));
        assert_eq!(
            sql(&except, Dialect::Sqlite),
            "SELECT \"item\" FROM \"a\" EXCEPT SELECT * FROM (SELECT \"item\" FROM \
             \"b\" EXCEPT SELECT \"item\" FROM \"c\") AS s1"
        );
        let paged = a
            .clone()
            .order(Order::desc("item"))
            .limit(2)
            .union(b.clone())
            .order(Order::asc("item"))
            .limit(3)
            .offset(1);
        let (text, values) = sent(&paged, Dialect::Sqlite);
        assert_eq!(
            text,
            "SELECT * FROM (SELECT \"item\" FROM \"a\" ORDER BY \"item\" DESC, \
             \"tag\" ASC LIMIT $1) AS s1 UNION SELECT \"item\" FROM \"b\" ORDER BY 1 \
             ASC LIMIT $2 OFFSET $3"
        );
        assert_eq!(values, [Value::Int(2), Value::Int(3), Value::Int(1)]);
    }

    #[test]
    fn a_query_is_refused_before_it_is_sent() {
        let refused = |query: Query| query.check(Some(Dialect::Sqlite)).unwrap_err().to_string();
        assert!(refused(items("a").union(Query::table(&tags("b")))).contains("1 and 2 columns"));
        let kinds = items("a").union(Query::table(&tags("b")).columns(&["tag"]));
        assert!(refused(kinds).contains("as column 1"));
        assert!(refused(items("a").columns(&["nope"])).contains("no column nope"));
        assert!(refused(items("a").union(items("b")).filter(Filter::all())).contains("sides"));
        assert!(refused(items("a").union(items("b")).order(Order::asc("tag"))).contains("tag"));
        let by_expr = items("a")
            .distinct()
            .order(Order::asc_by(Expr::column("item").add(Expr::value(1))));
        assert!(refused(by_expr).contains("never an expression"));
        let cursor = Filter::past(&Order::asc("score"), &[Value::Int(1), Value::Int(1)]);
        let nullable = Query::table(&events()).filter(cursor);
        assert!(refused(nullable).contains("score may be"));
        let short =
            Query::table(&events()).filter(Filter::past(&Order::asc("kind"), &["k".into()]));
        assert!(refused(short).contains("2 values"));
        let negated = Query::table(&events())
            .filter(Filter::in_query("score", Query::table(&events()).columns(&["score"])).not());
        assert!(refused(negated).contains("may not be empty"));
        let wide = Query::table(&events()).filter(Filter::in_query("id", Query::table(&tags("t"))));
        assert!(refused(wide).contains("1 columns are compared with a query of 2"));
        let wrong = Query::table(&events()).filter(Filter::in_query("kind", items("t")));
        assert!(refused(wrong).contains("holds Text"));
        assert!(refused(items("a").filter(Filter::all().not())).contains("no criteria"));
        // A compound answers under its left side's names: the refusal names the side's column
        // that may be empty.
        let sides = Query::table(&events())
            .columns(&["id"])
            .union(Query::table(&events()).columns(&["score"]));
        let either = refused(Query::table(&events()).filter(Filter::in_query("id", sides).not()));
        assert!(either.contains("score"), "{either}");
    }

    #[test]
    fn a_filter_compares_with_a_query_and_turns_around() {
        let query = Query::table(&events())
            .filter(Filter::in_query(
                "id",
                items("tags")
                    .filter(Filter::eq("tag", "x"))
                    .union(items("more").filter(Filter::eq("tag", "y"))),
            ))
            .filter(Filter::eq("kind", "k").not());
        let (text, values) = sent(&query, Dialect::Postgres);
        assert_eq!(
            text,
            "SELECT \"id\" FROM \"events\" WHERE (\"id\" IN (SELECT \"item\" FROM \"tags\" WHERE \
             \"tag\" = $1 UNION SELECT \"item\" FROM \"more\" WHERE \"tag\" = $2) AND (\"kind\" = \
             $3) IS NOT TRUE) ORDER BY \"id\" ASC"
        );
        assert_eq!(
            values,
            [Value::from("x"), Value::from("y"), Value::from("k")]
        );
        let pairs = Query::table(&tags("a")).filter(Filter::tuple_in_query(
            &["item", "tag"],
            Query::table(&tags("b")).filter(Filter::gt("item", 1)),
        ));
        assert_eq!(
            sql(&pairs, Dialect::Sqlite),
            "SELECT \"item\", \"tag\" FROM \"a\" WHERE (\"item\", \"tag\") IN (SELECT \"item\", \
             \"tag\" FROM \"b\" WHERE \"item\" > $1) ORDER BY \"item\" ASC, \"tag\" ASC"
        );
        let instants = Query::table(&events()).filter(Filter::in_query(
            "at",
            Query::table(&events())
                .columns(&["at"])
                .filter(Filter::eq("kind", "k")),
        ));
        assert_eq!(
            sql(&instants, Dialect::Sqlite),
            "SELECT \"id\" FROM \"events\" WHERE (\"at\", \"at_nsec\") IN (SELECT \"at\", \
             \"at_nsec\" FROM \"events\" WHERE \"kind\" = $1) ORDER BY \"id\" ASC"
        );
    }

    #[test]
    fn a_negated_in_query_of_one_table_is_an_anti_join() {
        let query = Query::table(&events())
            .filter(Filter::in_query("id", items("tags").filter(Filter::eq("tag", "x"))).not());
        for dialect in [Dialect::Sqlite, Dialect::Postgres] {
            assert_eq!(
                sql(&query, dialect),
                "SELECT \"id\" FROM \"events\" WHERE NOT EXISTS (SELECT 1 FROM \"tags\" AS s1 \
                 WHERE \"tag\" = $1 AND s1.\"item\" = \"events\".\"id\") ORDER BY \"id\" ASC"
            );
        }
        let own = Query::table(&tags("s1"))
            .filter(Filter::tuple_in_query(&["item", "tag"], Query::table(&tags("other"))).not());
        assert_eq!(
            sql(&own, Dialect::Sqlite),
            "SELECT \"item\", \"tag\" FROM \"s1\" WHERE NOT EXISTS (SELECT 1 FROM \"other\" AS s2 \
             WHERE 1 = 1 AND s2.\"item\" = \"s1\".\"item\" AND s2.\"tag\" = \"s1\".\"tag\") ORDER \
             BY \"item\" ASC, \"tag\" ASC"
        );
        let limited =
            Query::table(&events()).filter(Filter::in_query("id", items("tags").limit(5)).not());
        assert_eq!(
            sql(&limited, Dialect::Sqlite),
            "SELECT \"id\" FROM \"events\" WHERE (\"id\" IN (SELECT \"item\" FROM \"tags\" LIMIT \
             $1)) IS NOT TRUE ORDER BY \"id\" ASC"
        );
    }

    #[test]
    fn a_cursor_is_one_row_comparison_when_its_columns_run_one_way() {
        let at = "2026-01-02T03:04:05.123456789Z";
        let up = Order::asc("at");
        let query = |filter: Filter| Query::table(&events()).filter(filter);
        let (text, values) = sent(
            &query(Filter::past(&up, &[at.into(), Value::Int(7)])),
            Dialect::Sqlite,
        );
        assert_eq!(
            text,
            "SELECT \"id\" FROM \"events\" WHERE (\"at\", \"at_nsec\", \"id\") > ($1, $2, $3) \
             ORDER BY \"id\" ASC"
        );
        assert_eq!(
            values,
            [
                Value::Int(1_767_323_045),
                Value::Int(123_456_789),
                Value::Int(7)
            ]
        );
        let down = Order::desc("at").then_desc("id");
        assert_eq!(
            sql(
                &query(Filter::at_or_past(&down, &[at.into(), Value::Int(7)])),
                Dialect::Postgres
            ),
            "SELECT \"id\" FROM \"events\" WHERE (\"at\", \"at_nsec\", \"id\") <= ($1, $2, $3) \
             ORDER BY \"id\" ASC"
        );
        let mixed = Order::desc("kind").then_asc("at");
        assert_eq!(
            sql(
                &query(Filter::past(
                    &mixed,
                    &["k".into(), at.into(), Value::Int(7)]
                )),
                Dialect::Sqlite
            ),
            "SELECT \"id\" FROM \"events\" WHERE (\"kind\" < $1 OR (\"kind\" = $1 AND (\"at\" > \
             $2 OR (\"at\" = $2 AND (\"at_nsec\" > $3 OR (\"at_nsec\" = $3 AND \"id\" > $4)))))) \
             ORDER BY \"id\" ASC"
        );
        // The page a keyset cursor reads, as the index evidence of the record suite sends it.
        let paged = Query::table(&events())
            .filter(Filter::past(&up, &[at.into(), Value::Int(5)]))
            .order(up.clone())
            .limit(10);
        assert_eq!(
            sql(&paged, Dialect::Sqlite),
            "SELECT \"id\" FROM \"events\" WHERE (\"at\", \"at_nsec\", \"id\") > ($1, $2, $3) \
             ORDER BY \"at\" ASC, \"at_nsec\" ASC, \"id\" ASC LIMIT $4"
        );
        // A feed by revision for one value: the statement whose plan the record suite checks
        // reads an index naming the revision.
        let by_revision = Order::asc(crate::records::REVISION);
        let feed = Query::table(&events())
            .filter(
                Filter::eq("kind", "a")
                    .and(Filter::past(&by_revision, &[Value::Int(3), Value::Int(5)])),
            )
            .order(by_revision)
            .limit(10);
        assert_eq!(
            sql(&feed, Dialect::Postgres),
            "SELECT \"id\" FROM \"events\" WHERE (\"kind\" = $1 AND (\"coqui_db_revision\", \"id\") \
             > ($2, $3)) ORDER BY \"coqui_db_revision\" ASC, \"id\" ASC LIMIT $4"
        );
        let back = up.reversed();
        assert_eq!(
            sql(
                &query(Filter::past(&back, &[at.into(), Value::Int(7)])),
                Dialect::Sqlite
            ),
            "SELECT \"id\" FROM \"events\" WHERE (\"at\", \"at_nsec\", \"id\") < ($1, $2, $3) \
             ORDER BY \"id\" ASC"
        );
    }

    #[test]
    fn a_cursor_on_a_native_instant_keeps_a_finer_value_exact() {
        let fine = "2026-01-02T03:04:05.123456789Z";
        let whole = "2026-01-02T03:04:05.123456Z";
        let query = |order: &Order, at: &str| {
            Query::table(&stamped()).filter(Filter::past(order, &[at.into(), Value::Int(7)]))
        };
        let up = Order::asc("at");
        let (text, values) = sent(&query(&up, whole), Dialect::Postgres);
        assert_eq!(
            text,
            "SELECT \"id\" FROM \"stamped\" WHERE (\"at\", \"id\") > ($1::text::timestamptz, $2) \
             ORDER BY \"id\" ASC"
        );
        assert_eq!(
            values,
            [Value::from("2026-01-02 03:04:05.123456+00"), Value::Int(7)]
        );
        let paged = query(&up, whole).order(up.clone()).limit(10);
        assert_eq!(
            sql(&paged, Dialect::Postgres),
            "SELECT \"id\" FROM \"stamped\" WHERE (\"at\", \"id\") > ($1::text::timestamptz, \
             $2) ORDER BY \"at\" ASC, \"id\" ASC LIMIT $3"
        );
        // No stored value equals a finer one: past it ascending is past its floor, whatever
        // the key; descending, at or before its floor.
        let (text, values) = sent(&query(&up, fine), Dialect::Sqlite);
        assert_eq!(
            text,
            "SELECT \"id\" FROM \"stamped\" WHERE \"at\" > $1 ORDER BY \"id\" ASC"
        );
        assert_eq!(values, [Value::Int(1_767_323_045_123_456)]);
        assert_eq!(
            sql(&query(&up.reversed(), fine), Dialect::Sqlite),
            "SELECT \"id\" FROM \"stamped\" WHERE \"at\" <= $1 ORDER BY \"id\" ASC"
        );
    }

    #[test]
    fn an_order_names_empty_values_only_for_a_column_that_may_be_empty() {
        let query = |order: Order| Query::table(&events()).order(order);
        assert_eq!(
            sql(&query(Order::desc("at").then_desc("id")), Dialect::Postgres),
            "SELECT \"id\" FROM \"events\" ORDER BY \"at\" DESC, \"at_nsec\" DESC, \
             \"id\" DESC"
        );
        assert_eq!(
            sql(&query(Order::asc("score").empty_last()), Dialect::Sqlite),
            "SELECT \"id\" FROM \"events\" ORDER BY \"score\" ASC NULLS LAST, \"id\" \
             ASC"
        );
        assert_eq!(
            sql(&query(Order::desc("score")), Dialect::Postgres),
            "SELECT \"id\" FROM \"events\" ORDER BY \"score\" DESC NULLS LAST, \"id\" \
             ASC"
        );
        let by_expr = query(Order::desc_by(
            Expr::column("score")
                .coalesce(Expr::value(0))
                .add(Expr::column("id")),
        ));
        by_expr
            .check(Some(Dialect::Sqlite))
            .expect("the query checks");
        let statement = select(&by_expr, Dialect::Sqlite);
        assert_eq!(
            statement.sql,
            "SELECT \"id\" FROM \"events\" ORDER BY (COALESCE(\"score\", $1) + \"id\") \
             DESC, \"id\" ASC"
        );
        assert_eq!(
            statement.params,
            [Param::Const(
                super::super::plan::Const::Int(0),
                super::super::plan::Part::Whole
            )]
        );
        assert!(
            Query::table(&events())
                .order(Order::asc_by(Expr::value(1)))
                .check(None)
                .unwrap_err()
                .to_string()
                .contains("constant")
        );
    }

    #[test]
    fn distinct_count_and_exists_read_the_answer() {
        let distinct = items("tags").distinct();
        assert_eq!(
            sql(&distinct, Dialect::Sqlite),
            "SELECT DISTINCT \"item\" FROM \"tags\" ORDER BY 1 ASC"
        );
        let both = Query::table(&tags("tags"))
            .distinct()
            .order(Order::desc("tag"));
        assert_eq!(
            sql(&both, Dialect::Postgres),
            "SELECT DISTINCT \"item\", \"tag\" FROM \"tags\" ORDER BY 2 DESC, 1 ASC"
        );
        let counted = count_of(&items("tags").offset(2), Dialect::Sqlite);
        assert_eq!(
            counted.sql,
            "SELECT count(*) FROM (SELECT \"item\" FROM \"tags\" LIMIT -1 OFFSET $1) \
             AS s1"
        );
        // However many rows the query compared with answers, the statement sends its one value.
        let compared = Query::table(&events()).filter(Filter::in_query(
            "id",
            items("tags").filter(Filter::eq("tag", "even")),
        ));
        assert_eq!(count_of(&compared, Dialect::Postgres).params.len(), 1);
        let found = exists(
            &items("tags").filter(Filter::eq("tag", "x")),
            Dialect::Postgres,
        );
        assert_eq!(
            found.sql,
            "SELECT EXISTS (SELECT \"item\" FROM \"tags\" WHERE \"tag\" = $1)"
        );
        let decoded = select(
            &Query::table(&stamped()).columns(&["at"]),
            Dialect::Postgres,
        );
        assert_eq!(
            decoded.sql,
            "SELECT (extract(epoch FROM \"at\") * 1000000)::int8 FROM \"stamped\" \
             ORDER BY \"id\" ASC"
        );
    }

    #[test]
    fn an_expression_select_answers_each_expression_by_its_kind() {
        let second = core::time::Duration::from_secs(1);
        let query = Query::table(&events()).select([
            Expr::column("id"),
            Expr::column("score").div(Expr::value(2)).named("half"),
            Expr::column("at").add(Expr::duration(second)),
            Expr::column("kind").byte_length(),
            Expr::column("id").add(Expr::value(0.5)),
        ]);
        let outputs = query
            .check(Some(Dialect::Sqlite))
            .expect("the query checks");
        let shown: Vec<(&str, ColumnKind, bool)> = outputs
            .iter()
            .map(|output| (output.name.as_str(), output.kind, output.empty.is_some()))
            .collect();
        assert_eq!(
            shown,
            [
                ("id", ColumnKind::Int, false),
                ("half", ColumnKind::Int, true),
                ("expression 3", ColumnKind::TimeSpec, false),
                ("expression 4", ColumnKind::Int, false),
                ("expression 5", ColumnKind::Real, false),
            ]
        );
        assert_eq!(
            select(&query, Dialect::Sqlite).sql,
            "SELECT \"id\", (\"score\" / $1), (\"at\" + $2 + (\"at_nsec\" + $3) / 1000000000), \
             ((\"at_nsec\" + $3) % 1000000000), length(CAST(\"kind\" AS BLOB)), CAST((\"id\" + \
             $4) AS REAL) FROM \"events\" ORDER BY \"id\" ASC"
        );
        assert_eq!(
            select(&query, Dialect::Postgres).sql,
            "SELECT \"id\", (\"score\" / NULLIF($1::int8, 0)), (\"at\" + $2::int8 + (\"at_nsec\" \
             + $3::int8) / 1000000000), ((\"at_nsec\" + $3::int8) % 1000000000), \
             octet_length(\"kind\"), (\"id\" + $4::float8) FROM \"events\" ORDER BY \
             \"id\" ASC"
        );
        // A native instant is read as its microseconds, a text value with its type said.
        let native = Query::table(&stamped())
            .select([
                Expr::column("at"),
                Expr::value("x"),
                Expr::now().named("now"),
            ])
            .distinct()
            .order(Order::desc("now"));
        native
            .check(Some(Dialect::Postgres))
            .expect("the query checks");
        assert_eq!(
            select(&native, Dialect::Postgres).sql,
            "SELECT DISTINCT (extract(epoch FROM \"at\") * 1000000)::int8, $1::text, $2::int8, \
             $3::int8 FROM \"stamped\" ORDER BY 3 DESC, 4 DESC, 1 ASC, 2 ASC"
        );
        let refused = |query: Query| query.check(Some(Dialect::Sqlite)).unwrap_err().to_string();
        assert!(refused(Query::table(&events()).select([Expr::null()])).contains("Expr::null"));
        assert!(refused(Query::table(&events()).select([])).contains("answers no column"));
        let twice = Query::table(&events()).select([Expr::column("id"), Expr::column("id")]);
        assert!(refused(twice).contains("column id twice"));
    }

    #[test]
    fn a_grouped_query_is_rows_then_groups_then_the_answer() {
        let col = Expr::column;
        let summary = Query::table(&events())
            .select([
                col("kind"),
                Expr::count(),
                Expr::max(col("at")).named("last"),
                Expr::sum(col("score")),
            ])
            .group_by(&["kind"])
            .order(Order::desc("last"));
        let outputs = summary
            .check(Some(Dialect::Sqlite))
            .expect("the query checks");
        let shown: Vec<(&str, ColumnKind, bool)> = outputs
            .iter()
            .map(|output| (output.name.as_str(), output.kind, output.empty.is_some()))
            .collect();
        assert_eq!(
            shown,
            [
                ("kind", ColumnKind::Text, false),
                ("expression 2", ColumnKind::Int, false),
                ("last", ColumnKind::TimeSpec, false),
                ("expression 4", ColumnKind::Int, true),
            ]
        );
        // The greatest instant is of its seconds and nanoseconds together: one value per row,
        // its order the instant's, split again after.
        let sqlite_last = "max((CASE WHEN \"at\" IS NOT NULL THEN printf('%012d%09d', \"at\" + \
                           62167219200, \"at_nsec\") END))";
        assert_eq!(
            select(&summary, Dialect::Sqlite).sql,
            format!(
                "SELECT \"kind\", \"coqui_db_a1\", \"last\", \"last_nsec\", \"coqui_db_a3\" FROM \
                 (SELECT \"kind\", count(*) AS \"coqui_db_a1\", (CAST(substr({sqlite_last}, 1, \
                 12) AS INTEGER) - 62167219200) AS \"last\", CAST(substr({sqlite_last}, 13) AS \
                 INTEGER) AS \"last_nsec\", sum(\"score\") AS \"coqui_db_a3\" FROM (SELECT * FROM \
                 \"events\") AS s1 GROUP BY \"kind\") AS s2 ORDER BY \
                 \"last\" DESC, \"last_nsec\" DESC, \"kind\" ASC"
            )
        );
        let postgres_last = "max(((\"at\" + 62167219200)::numeric * 1000000000 + \"at_nsec\"))";
        assert_eq!(
            select(&summary, Dialect::Postgres).sql,
            format!(
                "SELECT \"kind\", \"coqui_db_a1\", \"last\", \"last_nsec\", \"coqui_db_a3\" FROM \
                 (SELECT \"kind\", count(*) AS \"coqui_db_a1\", (div({postgres_last}, \
                 1000000000) - 62167219200)::int8 AS \"last\", mod({postgres_last}, \
                 1000000000)::int8 AS \"last_nsec\", sum(\"score\")::int8 AS \"coqui_db_a3\" FROM \
                 (SELECT * FROM \"events\") AS s1 GROUP BY \"kind\") AS s2 ORDER BY \"last\" \
                 DESC, \"last_nsec\" DESC, \"kind\" ASC"
            )
        );
        // A group key holding a value is worked out per row and grouped by its name, never
        // written again: PostgreSQL would take `$1` and `$2` for two expressions.
        let bucketed = Query::table(&events())
            .select([
                col("id").div(Expr::value(10)).named("bucket"),
                Expr::count(),
            ])
            .group_by(&["bucket"]);
        bucketed
            .check(Some(Dialect::Postgres))
            .expect("the query checks");
        let statement = select(&bucketed, Dialect::Postgres);
        assert_eq!(
            statement.sql,
            "SELECT \"bucket\", \"coqui_db_a1\" FROM (SELECT \"bucket\", count(*) AS \
             \"coqui_db_a1\" FROM (SELECT *, (\"id\" / NULLIF($1::int8, 0)) AS \"bucket\" FROM \
             \"events\") AS s1 GROUP BY \"bucket\" ORDER BY \"bucket\" ASC) AS s2 ORDER BY \
             \"bucket\" ASC"
        );
        assert_eq!(statement.params.len(), 1);
        // An order of grouping keys alone, with a having, sorts the groups too; one naming an
        // aggregate sorts only the answer.
        let by_keys = Query::table(&events())
            .select([col("kind"), col("score"), Expr::count()])
            .group_by(&["kind", "score"])
            .having(Expr::count().gt(Expr::value(1)))
            .order(Order::desc("score"))
            .limit(3);
        let groups = "SELECT \"kind\", \"score\", count(*) AS \"coqui_db_a1\" FROM (SELECT * FROM \
                      \"events\") AS s1 GROUP BY \"kind\", \"score\"";
        let sorted = "ORDER BY \"score\" DESC NULLS LAST, \"kind\" ASC";
        for (dialect, one) in [(Dialect::Sqlite, "$1"), (Dialect::Postgres, "$1::int8")] {
            assert_eq!(
                select(&by_keys, dialect).sql,
                format!(
                    "SELECT \"kind\", \"score\", \"coqui_db_a1\" FROM ({groups} {sorted}) AS s2 \
                     WHERE \"coqui_db_a1\" > {one} {sorted} LIMIT $2"
                )
            );
        }
        let by_count = Query::table(&events())
            .select([col("kind"), col("score"), Expr::count()])
            .group_by(&["kind", "score"])
            .order(Order::desc_by(Expr::count()));
        assert_eq!(
            select(&by_count, Dialect::Sqlite).sql,
            format!(
                "SELECT \"kind\", \"score\", \"coqui_db_a1\" FROM ({groups}) AS s2 ORDER BY \
                 \"coqui_db_a1\" DESC, \"kind\" ASC, \"score\" ASC NULLS FIRST"
            )
        );
        // A grouped query compared with: the groups having more than one row.
        let repeated = Query::table(&events())
            .columns(&["kind"])
            .group_by(&["kind"])
            .having(Expr::count().gt(Expr::value(1)));
        let dups = Query::table(&events())
            .columns(&["kind", "id"])
            .filter(Filter::in_query("kind", repeated));
        assert_eq!(
            select(&dups, Dialect::Sqlite).sql,
            "SELECT \"kind\", \"id\" FROM \"events\" WHERE \"kind\" IN (SELECT \"kind\" FROM \
             (SELECT \"kind\", count(*) AS \"coqui_db_a1\" FROM (SELECT * FROM \"events\") AS s1 \
             GROUP BY \"kind\") AS s2 WHERE \"coqui_db_a1\" > $1) ORDER BY \"id\" ASC"
        );
        // A native instant's extreme is the store's own; one group of every row has no order.
        let native = Query::table(&stamped()).select([Expr::max(col("at")), Expr::avg(col("id"))]);
        assert_eq!(
            sql(&native, Dialect::Postgres),
            "SELECT (extract(epoch FROM \"coqui_db_a1\") * 1000000)::int8, \"coqui_db_a2\" FROM \
             (SELECT max(\"at\") AS \"coqui_db_a1\", avg(\"id\")::float8 AS \"coqui_db_a2\" FROM \
             (SELECT * FROM \"stamped\") AS s1) AS s2"
        );
        assert_eq!(
            sql(&native, Dialect::Sqlite),
            "SELECT \"coqui_db_a1\", \"coqui_db_a2\" FROM (SELECT max(\"at\") AS \"coqui_db_a1\", \
             avg(\"id\") AS \"coqui_db_a2\" FROM (SELECT * FROM \"stamped\") AS s1) AS \
             s2"
        );
    }

    #[test]
    fn a_grouped_query_is_refused_where_an_aggregate_has_no_group() {
        let col = Expr::column;
        let refused = |query: Query| query.check(Some(Dialect::Sqlite)).unwrap_err().to_string();
        let grouped = || Query::table(&events()).group_by(&["kind"]);
        assert!(
            refused(grouped().select([col("kind"), col("score")]))
                .contains("column score is neither grouped nor inside an aggregate")
        );
        assert!(
            refused(grouped().columns(&["kind"]).order(Order::asc("id")))
                .contains("column id is neither grouped")
        );
        assert!(
            refused(
                Query::table(&events())
                    .select([col("id")])
                    .having(Filter::eq("id", 1))
            )
            .contains("having filters groups")
        );
        assert!(
            refused(Query::table(&events()).filter(Expr::count().gt(Expr::value(1))))
                .contains("count is an aggregate")
        );
        assert!(
            refused(Query::table(&events()).select([Expr::max(Expr::count())]))
                .contains("never inside an aggregate")
        );
        assert!(
            refused(Query::table(&events()).select([Expr::avg(col("at"))]))
                .contains("avg takes numbers")
        );
        assert!(
            refused(Query::table(&events()).select([Expr::sum(col("kind"))]))
                .contains("sum takes numbers")
        );
        assert!(refused(grouped().columns(&["kind"]).distinct()).contains("no distinct"));
        assert!(
            refused(
                Query::table(&events())
                    .group_by(&["nope"])
                    .select([Expr::count()])
            )
            .contains("group_by names nope")
        );
        assert!(
            refused(
                Query::table(&events())
                    .select([col("at").named("day"), Expr::count()])
                    .group_by(&["day"])
            )
            .contains("an instant expression")
        );
        assert!(
            refused(
                Query::table(&events())
                    .select([col("score").named("kind"), Expr::count()])
                    .group_by(&["kind"])
            )
            .contains("named kind, which a store takes for the table's column kind")
        );
        assert!(
            refused(Query::table(&events()).order(Order::desc_by(Expr::count())))
                .contains("count is an aggregate")
        );
        let unrevised = grouped().select([col(crate::records::REVISION), Expr::count()]);
        assert!(refused(unrevised).contains("coqui_db_revision is neither grouped"));
        assert!(refused(items("a").union(items("b")).group_by(&["item"])).contains("sides"));
    }

    #[test]
    fn a_running_sum_writes_its_frame_and_breaks_ties_by_the_key() {
        let col = Expr::column;
        let newest = Order::desc("at");
        let before = Expr::running_sum("score", &newest).sub(col("score"));
        let fitting = Query::table(&events())
            .columns(&["id", "kind"])
            .filter(Filter::eq("kind", "talk"))
            .having(before.lt(Expr::value(100)))
            .order(Order::asc("at"));
        let outputs = fitting
            .check(Some(Dialect::Postgres))
            .expect("the query checks");
        assert_eq!(outputs.len(), 2);
        // The frame is written out, and the order of the sum ends with the key it does not
        // name, so tied instants are summed in one order on every store.
        assert_eq!(
            select(&fitting, Dialect::Sqlite).sql,
            "SELECT \"id\", \"kind\" FROM (SELECT *, sum(\"score\") OVER (ORDER BY \"at\" DESC, \
             \"at_nsec\" DESC, \"id\" ASC ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS \
             \"coqui_db_w1\" FROM \"events\" WHERE \"kind\" = $1) AS s1 WHERE (\"coqui_db_w1\" - \
             \"score\") < $2 ORDER BY \"at\" ASC, \"at_nsec\" ASC, \"id\" ASC"
        );
        assert_eq!(
            select(&fitting, Dialect::Postgres).sql,
            "SELECT \"id\", \"kind\" FROM (SELECT *, (sum(\"score\") OVER (ORDER BY \"at\" DESC, \
             \"at_nsec\" DESC, \"id\" ASC ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT \
             ROW))::int8 AS \"coqui_db_w1\" FROM \"events\" WHERE \"kind\" = $1) AS s1 WHERE \
             (\"coqui_db_w1\" - \"score\") < $2::int8 ORDER BY \"at\" ASC, \"at_nsec\" ASC, \
             \"id\" ASC"
        );
        // Answered under its name, the key named descending in the order of the sum.
        let shown = Query::table(&events()).select([
            col("id"),
            Expr::running_sum("id", &Order::desc("at").then_desc("id")).named("total"),
        ]);
        let outputs = shown
            .check(Some(Dialect::Sqlite))
            .expect("the query checks");
        assert_eq!(
            (
                outputs[1].name.as_str(),
                outputs[1].kind,
                outputs[1].empty.is_some()
            ),
            ("total", ColumnKind::Int, false)
        );
        assert_eq!(
            sent(&shown, Dialect::Sqlite).0,
            "SELECT \"id\", \"total\" FROM (SELECT *, sum(\"id\") OVER (ORDER BY \"at\" DESC, \
             \"at_nsec\" DESC, \"id\" DESC ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS \
             \"total\" FROM \"events\") AS s1 ORDER BY \"id\" ASC"
        );
        let refused = |query: Query| query.check(Some(Dialect::Sqlite)).unwrap_err().to_string();
        let sum = || Expr::running_sum("id", &Order::desc("at"));
        assert!(
            refused(Query::table(&events()).filter(sum().gt(Expr::value(1))))
                .contains("running_sum stands only")
        );
        assert!(
            refused(
                Query::table(&events())
                    .select([col("kind"), sum()])
                    .group_by(&["kind"])
            )
            .contains("grouped or sums over an order, never both")
        );
        assert!(
            refused(Query::table(&events()).select([sum(), Expr::count()])).contains("never both")
        );
        assert!(refused(Query::table(&events()).select([sum()]).distinct()).contains("distinct"));
        assert!(
            refused(Query::table(&events()).select([Expr::running_sum("kind", &newest)]))
                .contains("running_sum takes a number column")
        );
        assert!(
            refused(
                Query::table(&events()).select([Expr::running_sum("id", &Order::asc("score"))])
            )
            .contains("a cursor's columns may not be empty")
        );
        assert!(
            refused(Query::table(&events()).select([Expr::running_sum(
                "id",
                &Order::asc_by(col("id").add(Expr::value(1)))
            )]))
            .contains("sorts by an expression")
        );
        assert!(
            refused(Query::table(&events()).select([sum().named("kind")]))
                .contains("named kind, which a store takes for the table's column kind")
        );
    }

    /// The plans SQLite makes for the text sent: shapes its planner reads well or badly.
    #[cfg(feature = "sqlite")]
    mod plans {
        use super::*;
        use crate::records::{RecordSchema, Store};
        use crate::{Location, Settings};

        #[derive(guatiao::ToValue, guatiao::FromValue, guatiao::Schema)]
        struct Item {
            id: String,
            kind: String,
        }

        #[derive(guatiao::ToValue, guatiao::FromValue, guatiao::Schema)]
        struct Relation {
            item: String,
            other: String,
        }

        struct Catalog {
            _directory: tempfile::TempDir,
            store: Store,
            items: Table<Item>,
            relations: Table<Relation>,
        }

        /// Items keyed by text, and relations keyed by (item, other), a few rows in each.
        fn catalog() -> Catalog {
            let directory = tempfile::tempdir().expect("a temporary directory");
            let path = directory.path().join("plans.db");
            let location = Location::parse(&format!("sqlite:{}", path.display())).unwrap();
            let items = Table::new::<Item>("items").key(&["id"]);
            let relations = Table::new::<Relation>("relations").key(&["item", "other"]);
            let schema = RecordSchema::builder("plans", 1)
                .table(&items)
                .table(&relations)
                .build()
                .unwrap();
            let store = Store::open(location, &schema, Settings::default()).unwrap();
            store
                .write(|tx| {
                    for n in 0..50 {
                        let id = format!("i{n:03}");
                        let kind = ["a", "b", "c"][n % 3].to_owned();
                        tx.put(
                            &items,
                            &Item {
                                id: id.clone(),
                                kind,
                            },
                        )?;
                        if n % 2 == 0 {
                            let other = format!("o{n}");
                            tx.put(&relations, &Relation { item: id, other })?;
                        }
                    }
                    Ok::<_, crate::Error>(())
                })
                .unwrap();
            Catalog {
                _directory: directory,
                store,
                items,
                relations,
            }
        }

        /// SQLite's plan for `statement`, its parameters bound, one line per step.
        fn plan(catalog: &Catalog, statement: &Statement) -> String {
            let values: Vec<Value> = statement
                .params
                .iter()
                .map(|param| match param {
                    Param::Value(value) => value.clone(),
                    other => panic!("not a value: {other:?}"),
                })
                .collect();
            let lines = catalog
                .store
                .database()
                .unwrap()
                .read(|tx| {
                    tx.query(&format!("EXPLAIN QUERY PLAN {}", statement.sql), &values)?
                        .iter()
                        .map(|row| row.text(3))
                        .collect::<crate::Result<Vec<String>>>()
                })
                .unwrap();
            format!("{}\n{}", statement.sql, lines.join("\n"))
        }

        #[test]
        fn a_subquery_of_every_row_is_read_from_its_index() {
            let catalog = catalog();
            let every = Query::table(&catalog.items);
            let related = Query::table(&catalog.relations)
                .columns(&["item"])
                .filter(Filter::in_query("item", every.clone()));
            related.check(Some(Dialect::Sqlite)).unwrap();
            let shown = plan(&catalog, &exists(&related, Dialect::Sqlite));
            assert!(shown.contains("FOR IN-OPERATOR"), "{shown}");
            assert!(!shown.contains("LIST SUBQUERY"), "{shown}");
            // A subquery with a filter is read into a list first, as SQLite does for any WHERE.
            let some = every.filter(Filter::eq("kind", "a"));
            let related = Query::table(&catalog.relations)
                .columns(&["item"])
                .filter(Filter::in_query("item", some));
            related.check(Some(Dialect::Sqlite)).unwrap();
            let shown = plan(&catalog, &exists(&related, Dialect::Sqlite));
            assert!(shown.contains("LIST SUBQUERY"), "{shown}");
        }

        #[test]
        fn an_intersection_then_a_difference_is_merged_without_a_sort() {
            let catalog = catalog();
            let of_kind =
                |kind: &str| Query::table(&catalog.items).filter(Filter::eq("kind", kind));
            let related = Query::table(&catalog.relations).columns(&["item"]);
            let ids = of_kind("a")
                .intersect(Query::table(&catalog.items))
                .except(related)
                .order(Order::asc("id"));
            ids.check(Some(Dialect::Sqlite)).unwrap();
            let shown = plan(&catalog, &select(&ids, Dialect::Sqlite));
            assert!(shown.contains("MERGE (EXCEPT)"), "{shown}");
            assert!(shown.contains("MERGE (INTERSECT)"), "{shown}");
            assert!(!shown.contains("TEMP B-TREE"), "{shown}");
            // A side that is limited stays a derived table, which SQLite sorts to merge it.
            let limited = of_kind("a")
                .intersect(of_kind("b").union(of_kind("a")))
                .limit(5)
                .except(Query::table(&catalog.relations).columns(&["item"]))
                .order(Order::asc("id"));
            limited.check(Some(Dialect::Sqlite)).unwrap();
            let shown = plan(&catalog, &select(&limited, Dialect::Sqlite));
            assert!(shown.contains("USE TEMP B-TREE FOR ORDER BY"), "{shown}");
        }

        #[test]
        fn groups_ordered_by_their_keys_are_sorted_once() {
            let catalog = catalog();
            let counts = Query::table(&catalog.items)
                .select([Expr::column("kind"), Expr::count()])
                .group_by(&["kind"]);
            for query in [counts.clone(), counts.clone().order(Order::desc("kind"))] {
                query.check(Some(Dialect::Sqlite)).unwrap();
                let shown = plan(&catalog, &select(&query, Dialect::Sqlite));
                assert!(shown.contains("USE TEMP B-TREE FOR GROUP BY"), "{shown}");
                assert!(!shown.contains("FOR ORDER BY"), "{shown}");
            }
            // Ordered by its count, the answer is sorted after the groups are made.
            let by_count = counts.order(Order::desc_by(Expr::count()));
            by_count.check(Some(Dialect::Sqlite)).unwrap();
            let shown = plan(&catalog, &select(&by_count, Dialect::Sqlite));
            assert!(shown.contains("USE TEMP B-TREE FOR ORDER BY"), "{shown}");
        }
    }
}
