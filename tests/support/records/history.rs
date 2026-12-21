//! What a store whose tables are known only at run time asks of the records: text filters of
//! the middle and the end of a value, a count of values, and rows of run-time width.

use super::*;
use coqui_db::records::{Expr, Query};

fn stored(maker: &dyn Maker, table: &Table<Item>, rows: &[Item]) -> Store {
    let store = maker
        .store(&schema_of(1, &[table]))
        .expect("the store opens");
    store
        .write(|tx| {
            for row in rows {
                tx.insert(table, row)?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    store
}

fn found(store: &Store, table: &Table<Item>, filter: &Filter) -> Vec<String> {
    keys(
        &store
            .read(|tx| tx.find(table, filter, &Order::by_key(), 99))
            .unwrap(),
    )
}

pub fn contains_and_suffix_filter_text_by_bytes(maker: &dyn Maker) {
    let table = items();
    let store = stored(
        maker,
        &table,
        &[
            item("a", 1, None, "apple", true, &[1]),
            item("b", 2, None, "Apricot", false, &[2]),
            item("c", 3, None, "banana", true, &[3]),
            item("d", 4, None, "ap", false, &[4]),
            item("e", 5, None, "100%_x", true, &[5]),
            item("f", 6, None, "caf\u{e9}", true, &[6]),
            item("g", 7, None, "it's", true, &[7]),
        ],
    );
    let every: &[&str] = &["a", "b", "c", "d", "e", "f", "g"];
    let cases: Vec<(&str, Filter, &[&str])> = vec![
        ("contains", Filter::contains("name", "an"), &["c"]),
        (
            "contains keeps case",
            Filter::contains("name", "ap"),
            &["a", "d"],
        ),
        (
            "contains in the middle",
            Filter::contains("name", "pr"),
            &["b"],
        ),
        (
            "contains the whole value",
            Filter::contains("name", "banana"),
            &["c"],
        ),
        (
            "contains longer than the value",
            Filter::contains("name", "bananas"),
            &[],
        ),
        ("contains empty", Filter::contains("name", ""), every),
        (
            "contains is literal at % and _",
            Filter::contains("name", "0%_"),
            &["e"],
        ),
        (
            "contains an underscore",
            Filter::contains("name", "_"),
            &["e"],
        ),
        ("contains a percent", Filter::contains("name", "%"), &["e"]),
        ("contains a quote", Filter::contains("name", "'"), &["g"]),
        (
            "contains a letter past ASCII",
            Filter::contains("name", "f\u{e9}"),
            &["f"],
        ),
        ("suffix", Filter::suffix("name", "le"), &["a"]),
        ("suffix keeps case", Filter::suffix("name", "AP"), &[]),
        (
            "suffix is the whole value",
            Filter::suffix("name", "ap"),
            &["d"],
        ),
        (
            "suffix longer than the value",
            Filter::suffix("name", "bananas"),
            &[],
        ),
        ("suffix empty", Filter::suffix("name", ""), every),
        (
            "suffix is literal at % and _",
            Filter::suffix("name", "%_x"),
            &["e"],
        ),
        (
            "suffix of a letter past ASCII",
            Filter::suffix("name", "\u{e9}"),
            &["f"],
        ),
        (
            "suffix of one character",
            Filter::suffix("name", "a"),
            &["c"],
        ),
        (
            "not contains",
            Filter::contains("name", "an").not(),
            &["a", "b", "d", "e", "f", "g"],
        ),
        (
            "contains and suffix",
            Filter::contains("name", "p").and(Filter::suffix("name", "e")),
            &["a"],
        ),
    ];
    for (name, filter, expected) in cases {
        assert_eq!(found(&store, &table, &filter), expected, "{name}");
    }
    for filter in [Filter::contains("n", "1"), Filter::suffix("n", "1")] {
        let refused = store
            .read(|tx| tx.find(&table, &filter, &Order::by_key(), 9))
            .unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
        assert!(refused.to_string().contains("text column"), "{refused}");
    }
    let deleted = store
        .write(|tx| tx.delete_where(&table, &Filter::suffix("name", "ap")))
        .unwrap();
    assert_eq!(deleted, 1);
}

pub fn count_values_counts_the_rows_that_have_a_value(maker: &dyn Maker) {
    let table = items();
    let store = stored(
        maker,
        &table,
        &[
            item("a", 1, Some(0.5), "apple", true, &[1]),
            item("b", 2, None, "Apricot", false, &[2]),
            item("c", 3, None, "banana", true, &[3]),
            item("d", 4, Some(2.5), "ap", false, &[4]),
        ],
    );
    let col = Expr::column;
    let counts: Vec<(i64, i64, i64)> = store
        .read(|tx| {
            tx.select(&Query::table(&table).select([
                Expr::count(),
                Expr::count_values(col("x")),
                Expr::count_values(col("n")),
            ]))
        })
        .unwrap();
    assert_eq!(counts, [(4, 2, 4)]);
    let by_flag: Vec<(bool, i64, i64)> = store
        .read(|tx| {
            tx.select(
                &Query::table(&table)
                    .select([col("flag"), Expr::count(), Expr::count_values(col("x"))])
                    .group_by(&["flag"])
                    .order(Order::asc("flag")),
            )
        })
        .unwrap();
    assert_eq!(by_flag, [(false, 2, 1), (true, 2, 1)]);
    // Over no row it is zero, never empty.
    let none: Vec<(i64,)> = store
        .read(|tx| {
            tx.select(
                &Query::table(&table)
                    .select([Expr::count_values(col("x"))])
                    .filter(Filter::eq("n", 99)),
            )
        })
        .unwrap();
    assert_eq!(none, [(0,)]);
    // An expression that is empty where one of its columns is.
    let sums: Vec<(i64,)> = store
        .read(|tx| {
            tx.select(&Query::table(&table).select([Expr::count_values(col("x").add(col("n")))]))
        })
        .unwrap();
    assert_eq!(sums, [(2,)]);
}

pub fn rows_of_run_time_width_read_as_values(maker: &dyn Maker) {
    let table = items();
    let store = stored(
        maker,
        &table,
        &[
            item("a", 1, Some(0.5), "apple", true, &[1]),
            item("b", 2, None, "Apricot", false, &[2]),
        ],
    );
    let wide: Vec<Vec<Value>> = store
        .read(|tx| {
            tx.select(
                &Query::table(&table)
                    .columns(&["key", "n", "x", "flag", "at", "blob"])
                    .order(Order::by_key()),
            )
        })
        .unwrap();
    assert_eq!(wide.len(), 2);
    assert_eq!(wide[0].len(), 6);
    assert_eq!(wide[0][0], Value::from("a"));
    assert_eq!(wide[0][1], Value::Int(1));
    assert_eq!(wide[0][2], Value::Real(0.5));
    assert_eq!(wide[0][3], Value::Int(1));
    assert_eq!(wide[0][4], Value::from(at(1_010, 0).to_string()));
    assert_eq!(wide[0][5], Value::Bytes(vec![1]));
    assert_eq!(wide[1][2], Value::Null, "an empty column is a null");
    // Any width, the one the query answers.
    let one: Vec<Vec<Value>> = store
        .read(|tx| tx.select(&Query::table(&table).columns(&["n"]).order(Order::by_key())))
        .unwrap();
    assert_eq!(one, [vec![Value::Int(1)], vec![Value::Int(2)]]);
    let figures: Vec<Vec<Value>> = store
        .read(|tx| {
            tx.select(&Query::table(&table).select([
                Expr::count(),
                Expr::count_values(Expr::column("x")),
                Expr::sum(Expr::column("n")),
            ]))
        })
        .unwrap();
    assert_eq!(figures, [vec![Value::Int(2), Value::Int(1), Value::Int(3)]]);
    // The same rows as a tuple reads them.
    let query = Query::table(&table)
        .columns(&["key", "n"])
        .order(Order::by_key());
    let typed: Vec<(String, i64)> = store.read(|tx| tx.select(&query)).unwrap();
    let values: Vec<Vec<Value>> = store.read(|tx| tx.select(&query)).unwrap();
    let rebuilt: Vec<(String, i64)> = values
        .iter()
        .map(|row| match (&row[0], &row[1]) {
            (Value::Text(key), Value::Int(n)) => (key.clone(), *n),
            other => panic!("unexpected cells {other:?}"),
        })
        .collect();
    assert_eq!(typed, rebuilt);
    // A tuple still checks its width against the query.
    let narrow = store.read(|tx| tx.select::<(String,)>(&query)).unwrap_err();
    assert_eq!(narrow.kind(), ErrorKind::Usage, "{narrow}");
}
