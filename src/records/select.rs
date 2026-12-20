// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The text of a checked [`Query`], per store: a read of one table, or a set operation whose
//! text depends on neither store's precedence. Pure: a query and a dialect in, a statement out.

use super::expr::{self, Lowered, Render};
use super::filter::column_kind;
use super::instant;
use super::order::Order;
use super::plan::{Param, Statement};
use super::query::{Body, Query, Select, SetOp};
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
    let condition = render::condition(def, &select.filter.0, dialect, &mut params);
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
            "SELECT {} FROM {} WHERE {condition} ORDER BY {by}{paged}",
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
            let columns = select_list(def, select, text);
            let condition = render::condition(def, &select.filter.0, text.dialect, text.params);
            let distinct = if select.distinct { "DISTINCT " } else { "" };
            let mut sql = format!(
                "SELECT {distinct}{} FROM {} WHERE {condition}",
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

/// One side of a set operation. A side that is compound, or ordered, limited or offset, is read
/// from a derived table, except the left side of a chain of one operation: so the text means
/// the tree on SQLite, which reads left to right and takes no parenthesized side, and on
/// PostgreSQL, where `INTERSECT` binds tighter than `UNION` and `EXCEPT`.
fn side(query: &Query, parent: SetOp, left: bool, text: &mut Text<'_>) -> String {
    let plain = query.order.is_none() && query.limit.is_none() && query.offset.is_none();
    match &query.body {
        Body::Select(_) if plain => body(query, text, false),
        Body::Set(op, ..) if plain && left && *op == parent => body(query, text, false),
        _ => {
            let alias = text.alias();
            format!("SELECT * FROM ({}) AS {alias}", body(query, text, false))
        }
    }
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
        if let super::order::By::Column(name) = &key.by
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
        for dialect in [Dialect::Sqlite, Dialect::Postgres] {
            // Written plainly, `a UNION b INTERSECT c` is a ∪ (b ∩ c) on PostgreSQL and
            // (a ∪ b) ∩ c on SQLite: each tree is spelled so both read it alike.
            assert_eq!(
                sql(&left, dialect),
                "SELECT * FROM (SELECT \"item\" FROM \"a\" WHERE 1 = 1 UNION SELECT \"item\" FROM \
                 \"b\" WHERE 1 = 1) AS s1 INTERSECT SELECT \"item\" FROM \"c\" WHERE 1 = 1"
            );
            assert_eq!(
                sql(&right, dialect),
                "SELECT \"item\" FROM \"a\" WHERE 1 = 1 UNION SELECT * FROM (SELECT \"item\" FROM \
                 \"b\" WHERE 1 = 1 INTERSECT SELECT \"item\" FROM \"c\" WHERE 1 = 1) AS s1"
            );
            assert_eq!(
                sql(&chain, dialect),
                "SELECT \"item\" FROM \"a\" WHERE 1 = 1 UNION SELECT \"item\" FROM \"b\" WHERE \
                 1 = 1 UNION SELECT \"item\" FROM \"c\" WHERE 1 = 1"
            );
        }
        let except = a.clone().except(b.clone().except(c.clone()));
        assert_eq!(
            sql(&except, Dialect::Sqlite),
            "SELECT \"item\" FROM \"a\" WHERE 1 = 1 EXCEPT SELECT * FROM (SELECT \"item\" FROM \
             \"b\" WHERE 1 = 1 EXCEPT SELECT \"item\" FROM \"c\" WHERE 1 = 1) AS s1"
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
            "SELECT * FROM (SELECT \"item\" FROM \"a\" WHERE 1 = 1 ORDER BY \"item\" DESC, \
             \"tag\" ASC LIMIT $1) AS s1 UNION SELECT \"item\" FROM \"b\" WHERE 1 = 1 ORDER BY 1 \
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
            "SELECT \"id\" FROM \"events\" WHERE (\"id\" IN (SELECT \"item\" FROM \"tags\" WHERE \
             1 = 1 LIMIT $1)) IS NOT TRUE ORDER BY \"id\" ASC"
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
            "SELECT \"id\" FROM \"events\" WHERE 1 = 1 ORDER BY \"at\" DESC, \"at_nsec\" DESC, \
             \"id\" DESC"
        );
        assert_eq!(
            sql(&query(Order::asc("score").empty_last()), Dialect::Sqlite),
            "SELECT \"id\" FROM \"events\" WHERE 1 = 1 ORDER BY \"score\" ASC NULLS LAST, \"id\" \
             ASC"
        );
        assert_eq!(
            sql(&query(Order::desc("score")), Dialect::Postgres),
            "SELECT \"id\" FROM \"events\" WHERE 1 = 1 ORDER BY \"score\" DESC NULLS LAST, \"id\" \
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
            "SELECT \"id\" FROM \"events\" WHERE 1 = 1 ORDER BY (COALESCE(\"score\", $1) + \"id\") \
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
            "SELECT DISTINCT \"item\" FROM \"tags\" WHERE 1 = 1 ORDER BY 1 ASC"
        );
        let both = Query::table(&tags("tags"))
            .distinct()
            .order(Order::desc("tag"));
        assert_eq!(
            sql(&both, Dialect::Postgres),
            "SELECT DISTINCT \"item\", \"tag\" FROM \"tags\" WHERE 1 = 1 ORDER BY 2 DESC, 1 ASC"
        );
        let counted = count_of(&items("tags").offset(2), Dialect::Sqlite);
        assert_eq!(
            counted.sql,
            "SELECT count(*) FROM (SELECT \"item\" FROM \"tags\" WHERE 1 = 1 LIMIT -1 OFFSET $1) \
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
            "SELECT (extract(epoch FROM \"at\") * 1000000)::int8 FROM \"stamped\" WHERE 1 = 1 \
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
             $4) AS REAL) FROM \"events\" WHERE 1 = 1 ORDER BY \"id\" ASC"
        );
        assert_eq!(
            select(&query, Dialect::Postgres).sql,
            "SELECT \"id\", (\"score\" / NULLIF($1::int8, 0)), (\"at\" + $2::int8 + (\"at_nsec\" \
             + $3::int8) / 1000000000), ((\"at_nsec\" + $3::int8) % 1000000000), \
             octet_length(\"kind\"), (\"id\" + $4::float8) FROM \"events\" WHERE 1 = 1 ORDER BY \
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
             $3::int8 FROM \"stamped\" WHERE 1 = 1 ORDER BY 3 DESC, 4 DESC, 1 ASC, 2 ASC"
        );
        let refused = |query: Query| query.check(Some(Dialect::Sqlite)).unwrap_err().to_string();
        assert!(refused(Query::table(&events()).select([Expr::null()])).contains("Expr::null"));
        assert!(refused(Query::table(&events()).select([])).contains("answers no column"));
        let twice =
            Query::table(&events()).select([Expr::column("id"), Expr::column("score").named("id")]);
        assert!(refused(twice).contains("column id twice"));
    }
}
