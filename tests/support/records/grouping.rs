//! Arithmetic in expressions, typed selects of expressions, grouping and aggregates, each
//! answering the same on every store.

use core::time::Duration;

use coqui_db::records::{Expr, Query};

use super::*;

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Reading {
    pub id: i64,
    pub kind: String,
    pub n: i64,
    pub x: f64,
    pub maybe: Option<i64>,
    pub label: String,
    pub data: guatiao::Bytes,
    pub at: Timestamp,
}

fn readings() -> Table<Reading> {
    Table::new::<Reading>("readings").key(&["id"])
}

fn reading(id: i64, kind: &str, n: i64, x: f64, maybe: Option<i64>, label: &str) -> Reading {
    Reading {
        id,
        kind: kind.to_owned(),
        n,
        x,
        maybe,
        label: label.to_owned(),
        data: guatiao::Bytes(label.as_bytes().to_vec()),
        at: at(1_700_000_000 + id * 10, 0),
    }
}

fn put_all<T: guatiao::Walk>(store: &Store, table: &Table<T>, rows: &[T]) {
    store
        .write(|tx| {
            for row in rows {
                tx.put(table, row)?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
}

/// The ids of the readings `filter` answers, in key order.
fn ids_where(store: &Store, table: &Table<Reading>, filter: Filter) -> Vec<i64> {
    store
        .read(|tx| tx.find(table, &filter, &Order::by_key(), usize::MAX))
        .unwrap()
        .into_iter()
        .map(|stored| stored.row.id)
        .collect()
}

fn four_readings(maker: &dyn Maker) -> (Store, Table<Reading>) {
    let table = readings();
    let store = maker.store(&schema_of(1, &[&table])).unwrap();
    put_all(
        &store,
        &table,
        &[
            reading(1, "a", -7, -3.5, Some(2), "é"),
            reading(2, "a", 7, 3.5, None, "ab"),
            reading(3, "b", -8, -0.5, Some(0), "abc"),
            reading(4, "b", 0, 2.0, Some(-3), ""),
        ],
    );
    (store, table)
}

pub fn products_floor_least_and_byte_length_answer_alike(maker: &dyn Maker) {
    let (store, table) = four_readings(maker);
    let ids = |filter: Filter| ids_where(&store, &table, filter);
    let n = || Expr::column("n");
    let x = || Expr::column("x");
    // Two integers divide truncating toward zero; floor goes toward the past.
    assert_eq!(ids(n().div(Expr::value(2)).eq(Expr::value(-3))), [1]);
    assert_eq!(ids(n().div(Expr::value(2)).eq(Expr::value(-4))), [3]);
    assert_eq!(ids(x().floor().eq(Expr::value(-4))), [1]);
    assert_eq!(ids(x().floor().eq(Expr::value(-1))), [3]);
    assert_eq!(ids(x().floor().eq(Expr::value(3))), [2]);
    // An integer beside a number divides as numbers.
    assert_eq!(ids(n().div(Expr::value(2.0)).eq(Expr::value(-3.5))), [1]);
    assert_eq!(ids(n().mul(x()).eq(Expr::value(24.5))), [1, 2]);
    // A division by zero is empty: no comparison with it holds, and set into a column it empties
    // it.
    assert_eq!(
        ids(n().div(Expr::column("maybe")).eq(Expr::value(0))),
        [4],
        "-7 / 2 is -3, 0 / -3 is 0, and -8 / 0 is empty"
    );
    assert_eq!(ids(n().div(Expr::column("maybe")).lt(Expr::value(0))), [1]);
    store
        .write(|tx| {
            tx.update_where(
                &table,
                &Filter::eq("id", 1),
                &[("maybe", n().div(Expr::value(0)))],
            )
        })
        .unwrap();
    let emptied = store.read(|tx| tx.get(&table, &[Value::Int(1)])).unwrap();
    assert_eq!(emptied.unwrap().row.maybe, None);
    assert_eq!(ids(n().least(Expr::value(0)).eq(Expr::value(0))), [2, 4]);
    assert_eq!(ids(n().least(x()).eq(Expr::value(-8))), [3]);
    // Bytes, never characters: "é" is two of them on every store.
    assert_eq!(
        ids(Expr::column("label").byte_length().eq(Expr::value(2))),
        [1, 2]
    );
    let refused = store
        .read(|tx| {
            tx.find(
                &table,
                &n().least(Expr::column("maybe")).gt(Expr::value(0)),
                &Order::by_key(),
                10,
            )
        })
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage);
    assert!(
        refused.to_string().contains("may not be empty"),
        "{refused}"
    );
}

fn statements(store: &Store) -> u64 {
    store.database().unwrap().stats().statements
}

type Typed = (i64, i64, Option<i64>, i64, i64, f64, i64, Timestamp);

pub fn a_select_answers_typed_expressions(maker: &dyn Maker) {
    let (store, table) = four_readings(maker);
    let col = Expr::column;
    let query = Query::table(&table).select([
        col("id"),
        col("n").div(Expr::value(2)),
        col("n").div(col("maybe")),
        col("x").floor(),
        col("label").byte_length(),
        col("n").add(col("x")),
        col("data").byte_length(),
        col("at").add(Expr::duration(Duration::from_nanos(1_500))),
    ]);
    let before = statements(&store);
    let rows: Vec<Typed> = store.read(|tx| tx.select(&query)).unwrap();
    assert_eq!(statements(&store) - before, 1, "one statement");
    let later = |id: i64| at(1_700_000_000 + id * 10, 1_500);
    assert_eq!(
        rows,
        [
            (1, -3, Some(-3), -4, 2, -10.5, 2, later(1)),
            (2, 3, None, 3, 2, 10.5, 2, later(2)),
            (3, -4, None, -1, 3, -8.5, 3, later(3)),
            (4, 0, Some(0), 2, 0, 2.0, 0, later(4)),
        ]
    );
    // An expression of the clock answers the transaction's instant.
    let (now, clock) = store
        .read(|tx| {
            let answered: Vec<(Timestamp,)> =
                tx.select(&Query::table(&table).select([Expr::now()]).limit(1))?;
            Ok::<_, Error>((answered[0].0, tx.now()?))
        })
        .unwrap();
    assert_eq!(now, clock);
    // An expression query is compared with, and ordered and paged, like any other.
    let negated = Query::table(&table)
        .select([col("n").mul(Expr::value(-1)).named("minus")])
        .order(Order::desc("n"))
        .limit(2);
    let found = ids_where(&store, &table, Filter::in_query("n", negated));
    assert_eq!(
        found,
        [1, 4],
        "the two greatest n, 7 and 0, negated: -7 and 0"
    );
    let usage = |result: coqui_db::Result<Vec<(f64,)>>| {
        let refused = result.unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
        refused.to_string()
    };
    let floored = Query::table(&table).select([col("x").floor()]);
    assert!(usage(store.read(|tx| tx.select(&floored))).contains("Int"));
    let empty = Query::table(&table).select([col("n").div(col("maybe"))]);
    let wrong = store.read(|tx| tx.select::<(i64,)>(&empty)).unwrap_err();
    assert_eq!(
        wrong.kind(),
        ErrorKind::InvalidData,
        "an empty value into an i64"
    );
}
