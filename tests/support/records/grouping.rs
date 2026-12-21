//! Arithmetic in expressions, typed selects of expressions, grouping and aggregates, each
//! answering the same on every store.

use core::time::Duration;

use coqui_db::records::{Expr, Query, RecordSchema, floor_microseconds};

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

/// A small deterministic generator, so a brute-force comparison sees the same rows each run.
pub(super) struct Rng(pub(super) u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    pub(super) fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn range(&mut self, low: i64, high: i64) -> i64 {
        low + i64::try_from(self.below(u64::try_from(high - low + 1).unwrap())).unwrap()
    }
}

/// The table of readings with its instant kept natively.
fn stamped_readings() -> Table<Reading> {
    Table::new::<Reading>("stamped_readings")
        .key(&["id"])
        .native_timestamp("at")
}

type Summed = (String, i64, Option<i64>, Option<f64>);
type Maybes = (String, i64, Option<i64>, Option<i64>, Option<f64>, i64);
type Nothing = (i64, Option<i64>, Option<f64>, Option<String>);

fn summed(store: &Store, query: &Query) -> Vec<Summed> {
    store.read(|tx| tx.select(query)).unwrap()
}

pub fn grouped_counts_sums_and_averages_answer_alike(maker: &dyn Maker) {
    let (store, table) = four_readings(maker);
    put_all(
        &store,
        &table,
        &[
            reading(5, "a", 1, 0.25, Some(4), "B"),
            reading(6, "c", 2, -1.5, None, "a"),
        ],
    );
    let col = Expr::column;
    // a: n -7, 7, 1; x -3.5, 3.5, 0.25. b: n -8, 0; x -0.5, 2.0. c: n 2; x -1.5.
    let by_kind = Query::table(&table)
        .select([
            col("kind"),
            Expr::count(),
            Expr::sum(col("n")),
            Expr::avg(col("x")),
        ])
        .group_by(&["kind"]);
    let before = statements(&store);
    assert_eq!(
        summed(&store, &by_kind),
        [
            ("a".to_owned(), 3, Some(1), Some(0.25 / 3.0)),
            ("b".to_owned(), 2, Some(-8), Some(0.75)),
            ("c".to_owned(), 1, Some(2), Some(-1.5)),
        ]
    );
    assert_eq!(statements(&store) - before, 1, "one statement");
    let reals: Vec<(String, f64, f64, f64, f64)> = store
        .read(|tx| {
            tx.select(
                &Query::table(&table)
                    .select([
                        col("kind"),
                        Expr::sum(col("x")),
                        Expr::avg(col("n")),
                        Expr::min(col("x")),
                        Expr::max(col("n").add(col("x"))),
                    ])
                    .group_by(&["kind"]),
            )
        })
        .unwrap();
    assert_eq!(
        reals,
        [
            ("a".to_owned(), 0.25, 1.0 / 3.0, -3.5, 10.5),
            ("b".to_owned(), 1.5, -4.0, -0.5, 2.0),
            ("c".to_owned(), -1.5, 2.0, -1.5, 0.5),
        ]
    );
    // Empty values are left out of an aggregate; a group of only empty values answers empty.
    let maybe: Vec<Maybes> = store
        .read(|tx| {
            tx.select(
                &Query::table(&table)
                    .select([
                        col("kind"),
                        Expr::count(),
                        Expr::sum(col("maybe")),
                        Expr::min(col("maybe")),
                        Expr::avg(col("maybe")),
                        Expr::count_distinct(col("maybe")),
                    ])
                    .group_by(&["kind"]),
            )
        })
        .unwrap();
    assert_eq!(
        maybe,
        [
            ("a".to_owned(), 3, Some(6), Some(2), Some(3.0), 2),
            ("b".to_owned(), 2, Some(-3), Some(-3), Some(-1.5), 2),
            ("c".to_owned(), 1, None, None, None, 0),
        ]
    );
    // Over no row, one group of every row answers once: a count of 0, the others empty.
    let none: Vec<Nothing> = store
        .read(|tx| {
            tx.select(
                &Query::table(&table)
                    .filter(Filter::eq("kind", "z"))
                    .select([
                        Expr::count(),
                        Expr::sum(col("n")),
                        Expr::avg(col("n")),
                        Expr::max(col("label")),
                    ]),
            )
        })
        .unwrap();
    assert_eq!(none, [(0, None, None, None)]);
    // A grouping by name filters no group away when nothing matches: no row at all.
    let grouped_none = by_kind.clone().filter(Filter::eq("kind", "z"));
    assert!(summed(&store, &grouped_none).is_empty());
    // Floor of negatives, a division by zero and an integer division, grouped by their names:
    // each key worked out per row with its values, then grouped.
    let buckets: Vec<(i64, Option<i64>, i64)> = store
        .read(|tx| {
            tx.select(
                &Query::table(&table)
                    .select([
                        col("x").div(Expr::value(2.0)).floor().named("half"),
                        col("n").div(col("maybe")).named("ratio"),
                        Expr::count(),
                    ])
                    .group_by(&["half", "ratio"])
                    .order(Order::asc("half").then_desc("ratio")),
            )
        })
        .unwrap();
    // x / 2: -1.75, 1.75, -0.25, 1.0, 0.125, -0.75 floor to -2, 1, -1, 1, 0, -1.
    // n / maybe: -7/2 = -3, empty, -8/0 empty, 0/-3 = 0, 1/4 = 0, empty.
    assert_eq!(
        buckets,
        [
            (-2, Some(-3), 1),
            (-1, None, 2),
            (0, Some(0), 1),
            (1, Some(0), 1),
            (1, None, 1)
        ]
    );
    // having keeps the groups it answers, by an aggregate or the grouping.
    let busy = by_kind
        .clone()
        .having(Expr::count().gt(Expr::value(1)))
        .having(Filter::ne("kind", "b"));
    assert_eq!(
        summed(&store, &busy),
        [("a".to_owned(), 3, Some(1), Some(0.25 / 3.0))]
    );
    // An order by an aggregate, then by the grouping it does not name.
    let by_sum = by_kind.clone().order(Order::desc_by(Expr::sum(col("n"))));
    let kinds: Vec<String> = summed(&store, &by_sum)
        .into_iter()
        .map(|row| row.0)
        .collect();
    assert_eq!(kinds, ["c", "a", "b"]);
    // Bytes, never characters, over a group too.
    let lengths: Vec<(String, i64)> = store
        .read(|tx| {
            tx.select(
                &Query::table(&table)
                    .select([col("kind"), Expr::max(col("label").byte_length())])
                    .group_by(&["kind"])
                    .filter(Filter::in_list("id", [1, 3])),
            )
        })
        .unwrap();
    assert_eq!(lengths, [("a".to_owned(), 2), ("b".to_owned(), 3)]);
    let usage = |query: Query| {
        let refused = store.read(|tx| tx.select::<(i64,)>(&query)).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
        refused.to_string()
    };
    assert!(
        usage(Query::table(&table).filter(Expr::count().gt(Expr::value(0)))).contains("aggregate")
    );
    assert!(usage(Query::table(&table).select([Expr::avg(col("at"))])).contains("avg"));
    assert!(
        usage(
            Query::table(&table)
                .select([col("n"), Expr::count()])
                .group_by(&["kind"])
        )
        .contains("column n is neither grouped nor inside an aggregate")
    );
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Flagged {
    pub id: i64,
    pub flag: bool,
}

pub fn min_of_a_boolean_is_usage(maker: &dyn Maker) {
    let table = Table::new::<Flagged>("flagged").key(&["id"]);
    let store = maker.store(&schema_of(1, &[&table])).unwrap();
    let refused = store
        .read(|tx| {
            tx.select::<(bool,)>(&Query::table(&table).select([Expr::min(Expr::column("flag"))]))
        })
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage);
    assert!(
        refused
            .to_string()
            .contains("min takes a value with an order"),
        "{refused}"
    );
    // A boolean is grouped by and counted.
    put_all(
        &store,
        &table,
        &[
            Flagged { id: 1, flag: true },
            Flagged { id: 2, flag: false },
            Flagged { id: 3, flag: true },
        ],
    );
    let counted: Vec<(bool, i64)> = store
        .read(|tx| {
            tx.select(
                &Query::table(&table)
                    .select([Expr::column("flag"), Expr::count()])
                    .group_by(&["flag"]),
            )
        })
        .unwrap();
    assert_eq!(counted, [(false, 1), (true, 2)]);
}

type Brute = (
    String,
    i64,
    i64,
    i64,
    i64,
    i64,
    f64,
    f64,
    String,
    String,
    i64,
    f64,
);
type BruteMore = (
    String,
    Timestamp,
    Timestamp,
    f64,
    Option<f64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    f64,
    i64,
);

/// `rows` grouped by kind in Rust, as `map` reads each group.
fn by_kind<R>(rows: &[Reading], map: impl Fn(&str, &[&Reading]) -> R) -> Vec<R> {
    let mut kinds: Vec<&str> = rows.iter().map(|row| row.kind.as_str()).collect();
    kinds.sort_unstable();
    kinds.dedup();
    kinds
        .into_iter()
        .map(|kind| {
            let group: Vec<&Reading> = rows.iter().filter(|row| row.kind == kind).collect();
            map(kind, &group)
        })
        .collect()
}

fn distinct<T: Ord + Clone>(values: impl Iterator<Item = T>) -> i64 {
    let set: std::collections::BTreeSet<T> = values.collect();
    i64::try_from(set.len()).unwrap()
}

fn close(left: f64, right: f64) -> bool {
    (left - right).abs() <= 1e-12 * left.abs().max(1.0)
}

pub fn aggregates_match_a_brute_force_over_random_rows(maker: &dyn Maker) {
    let (spec, native) = (readings(), stamped_readings());
    let schema = RecordSchema::builder("test", 1)
        .table(&spec)
        .table(&native)
        .build()
        .unwrap();
    let store = maker.store(&schema).unwrap();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let labels = ["", "B", "a", "ab", "é", "Z", "aa", "\u{1f600}"];
    // Seconds from a few shared ones (so instants tie on their seconds) and from the whole range.
    let shared = [-62_167_219_200, -1, 0, 1_700_000_000, 253_402_300_799];
    let rows: Vec<Reading> = (0..400)
        .map(|id| {
            let seconds = if rng.below(3) == 0 {
                shared[usize::try_from(rng.below(5)).unwrap()]
            } else {
                rng.range(-62_167_219_200, 253_402_300_799)
            };
            let nanoseconds = u32::try_from(rng.below(1_000_000_000)).unwrap();
            let mut row = reading(
                id,
                ["a", "b", "c", "d", "e"][usize::try_from(rng.below(5)).unwrap()],
                rng.range(-50, 50),
                f64::from(i32::try_from(rng.range(-400, 400)).unwrap()) * 0.25,
                (rng.below(10) >= 3).then(|| rng.range(-20, 20)),
                labels[usize::try_from(rng.below(8)).unwrap()],
            );
            row.at = at(seconds, nanoseconds);
            row
        })
        .collect();
    put_all(&store, &spec, &rows);
    put_all(&store, &native, &rows);
    let col = Expr::column;
    let first: Vec<Brute> = store
        .read(|tx| {
            tx.select(
                &Query::table(&spec)
                    .select([
                        col("kind"),
                        Expr::count(),
                        Expr::count_distinct(col("n")),
                        Expr::count_distinct(col("maybe")),
                        Expr::min(col("n")),
                        Expr::max(col("n")),
                        Expr::min(col("x")),
                        Expr::max(col("x")),
                        Expr::min(col("label")),
                        Expr::max(col("label")),
                        Expr::sum(col("n")),
                        Expr::sum(col("x")),
                    ])
                    .group_by(&["kind"]),
            )
        })
        .unwrap();
    let expected: Vec<Brute> = by_kind(&rows, |kind, group| {
        let n = || group.iter().map(|row| row.n);
        let x = || group.iter().map(|row| row.x);
        let label = || group.iter().map(|row| row.label.as_bytes());
        let text = |bytes: &[u8]| String::from_utf8(bytes.to_vec()).unwrap();
        (
            kind.to_owned(),
            i64::try_from(group.len()).unwrap(),
            distinct(n()),
            distinct(group.iter().filter_map(|row| row.maybe)),
            n().min().unwrap(),
            n().max().unwrap(),
            x().fold(f64::INFINITY, f64::min),
            x().fold(f64::NEG_INFINITY, f64::max),
            text(label().min().unwrap()),
            text(label().max().unwrap()),
            n().sum(),
            x().sum(),
        )
    });
    assert_eq!(first, expected);
    let second: Vec<BruteMore> = store
        .read(|tx| {
            tx.select(
                &Query::table(&spec)
                    .select([
                        col("kind"),
                        Expr::min(col("at")),
                        Expr::max(col("at")),
                        Expr::avg(col("n")),
                        Expr::avg(col("maybe")),
                        Expr::sum(col("maybe")),
                        Expr::min(col("maybe")),
                        Expr::max(col("maybe")),
                        Expr::avg(col("x")),
                        Expr::count_distinct(col("at")),
                    ])
                    .group_by(&["kind"]),
            )
        })
        .unwrap();
    let expected: Vec<BruteMore> = by_kind(&rows, |kind, group| {
        let count = group.len() as f64;
        let maybe: Vec<i64> = group.iter().filter_map(|row| row.maybe).collect();
        let at = || group.iter().map(|row| row.at);
        (
            kind.to_owned(),
            at().min().unwrap(),
            at().max().unwrap(),
            group.iter().map(|row| row.n).sum::<i64>() as f64 / count,
            (!maybe.is_empty()).then(|| maybe.iter().sum::<i64>() as f64 / maybe.len() as f64),
            (!maybe.is_empty()).then(|| maybe.iter().sum::<i64>()),
            maybe.iter().copied().min(),
            maybe.iter().copied().max(),
            group.iter().map(|row| row.x).sum::<f64>() / count,
            distinct(at()),
        )
    });
    assert_eq!(second.len(), expected.len());
    for (got, want) in second.iter().zip(&expected) {
        // An average of integers is a quotient each store rounds once; PostgreSQL divides a
        // numeric first, so the two agree to the last bits, not always to the last one.
        assert!(close(got.3, want.3), "{got:?} {want:?}");
        assert!(
            match (got.4, want.4) {
                (Some(left), Some(right)) => close(left, right),
                (left, right) => left == right,
            },
            "{got:?} {want:?}"
        );
        let exact = |row: &BruteMore| {
            (
                row.0.clone(),
                row.1,
                row.2,
                row.5,
                row.6,
                row.7,
                row.8,
                row.9,
            )
        };
        assert_eq!(exact(got), exact(want));
    }
    // The native kind keeps microseconds: its extremes are the floored instants'.
    let stamped: Vec<(String, Timestamp, Timestamp, i64)> = store
        .read(|tx| {
            tx.select(
                &Query::table(&native)
                    .select([
                        col("kind"),
                        Expr::min(col("at")),
                        Expr::max(col("at")),
                        Expr::count_distinct(col("at")),
                    ])
                    .group_by(&["kind"]),
            )
        })
        .unwrap();
    let expected: Vec<(String, Timestamp, Timestamp, i64)> = by_kind(&rows, |kind, group| {
        let at = || group.iter().map(|row| floor_microseconds(row.at));
        (
            kind.to_owned(),
            at().min().unwrap(),
            at().max().unwrap(),
            distinct(at()),
        )
    });
    assert_eq!(stamped, expected);
    // Keys worked out per row: floor of a quotient of numbers, and an integer quotient.
    let keyed: Vec<(i64, i64, i64, i64)> = store
        .read(|tx| {
            tx.select(
                &Query::table(&spec)
                    .select([
                        col("x").div(Expr::value(3.0)).floor().named("bucket"),
                        col("n").div(Expr::value(4)).named("quarter"),
                        Expr::count(),
                        Expr::sum(col("n")),
                    ])
                    .group_by(&["bucket", "quarter"])
                    .having(Expr::count().gt(Expr::value(1))),
            )
        })
        .unwrap();
    let mut groups: BTreeMap<(i64, i64), (i64, i64)> = BTreeMap::new();
    for row in &rows {
        // Truncation toward zero, as both stores divide integers.
        let key = ((row.x / 3.0).floor() as i64, row.n / 4);
        let entry = groups.entry(key).or_default();
        entry.0 += 1;
        entry.1 += row.n;
    }
    let expected: Vec<(i64, i64, i64, i64)> = groups
        .into_iter()
        .filter(|(_, (count, _))| *count > 1)
        .map(|((bucket, quarter), (count, sum))| (bucket, quarter, count, sum))
        .collect();
    assert_eq!(keyed, expected);
}

pub fn min_and_max_of_a_time_spec_compare_seconds_and_nanoseconds_together(maker: &dyn Maker) {
    let (spec, native) = (readings(), stamped_readings());
    let schema = RecordSchema::builder("test", 1)
        .table(&spec)
        .table(&native)
        .build()
        .unwrap();
    let store = maker.store(&schema).unwrap();
    let with_at = |id: i64, kind: &str, at: Timestamp| {
        let mut row = reading(id, kind, 0, 0.0, None, "");
        row.at = at;
        row
    };
    // Two rows in one second; and two in different seconds whose nanoseconds run the other
    // way, so a maximum of each half alone would make an instant no row holds.
    let rows = [
        with_at(1, "same", at(100, 5_000)),
        with_at(2, "same", at(100, 900_000)),
        with_at(3, "apart", at(100, 900_000)),
        with_at(4, "apart", at(101, 1_000)),
        with_at(5, "early", at(-2, 999_999_000)),
        with_at(6, "early", at(-1, 0)),
    ];
    put_all(&store, &spec, &rows);
    put_all(&store, &native, &rows);
    for table in [&spec, &native] {
        let extremes: Vec<(String, Timestamp, Timestamp)> = store
            .read(|tx| {
                tx.select(
                    &Query::table(table)
                        .select([
                            Expr::column("kind"),
                            Expr::min(Expr::column("at")),
                            Expr::max(Expr::column("at")),
                        ])
                        .group_by(&["kind"]),
                )
            })
            .unwrap();
        assert_eq!(
            extremes,
            [
                ("apart".to_owned(), at(100, 900_000), at(101, 1_000)),
                ("early".to_owned(), at(-2, 999_999_000), at(-1, 0)),
                ("same".to_owned(), at(100, 5_000), at(100, 900_000)),
            ],
            "{}",
            table.name()
        );
        // having compares the instant whole: (101, 1 µs) is after (100, 900 µs).
        let before: Vec<(String,)> = store
            .read(|tx| {
                tx.select(
                    &Query::table(table)
                        .columns(&["kind"])
                        .group_by(&["kind"])
                        .having(Expr::max(Expr::column("at")).lt(Expr::value(at(100, 950_000)))),
                )
            })
            .unwrap();
        assert_eq!(
            before,
            [("early".to_owned(),), ("same".to_owned(),)],
            "{}",
            table.name()
        );
    }
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct FacetValue {
    pub id: i64,
    pub item: String,
    pub facet: String,
    pub text: String,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Place {
    pub id: i64,
    pub item: String,
    pub min_lat: f64,
    pub max_lat: f64,
    pub min_lon: f64,
    pub max_lon: f64,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Thing {
    pub id: String,
    pub hash: Option<String>,
}

type Cluster = (i64, i64, i64, f64, f64);
type Cell = (std::collections::BTreeSet<String>, f64, f64, f64);

/// A catalog's three grouped reads, each one statement: how many items hold each facet value,
/// items counted on a grid of cells, and the items whose content hash another item shares.
pub fn facet_counts_clusters_and_duplicates_are_each_one_statement(maker: &dyn Maker) {
    let values = Table::new::<FacetValue>("facet_values").key(&["id"]);
    let places = Table::new::<Place>("places").key(&["id"]);
    let things = Table::new::<Thing>("things").key(&["id"]);
    let schema = RecordSchema::builder("test", 1)
        .table(&values)
        .table(&places)
        .table(&things)
        .build()
        .unwrap();
    let store = maker.store(&schema).unwrap();
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);
    let facets = ["genre", "year", "tag"];
    let texts = ["a", "b", "B", "é"];
    let rows: Vec<FacetValue> = (0..200)
        .map(|id| FacetValue {
            id,
            item: format!("i{}", rng.below(30)),
            facet: facets[usize::try_from(rng.below(3)).unwrap()].to_owned(),
            text: texts[usize::try_from(rng.below(4)).unwrap()].to_owned(),
        })
        .collect();
    put_all(&store, &values, &rows);
    let col = Expr::column;
    let chosen = Query::table(&things)
        .columns(&["id"])
        .filter(Filter::ne("id", "i3"));
    things_put(&store, &things, &mut rng);
    let before = statements(&store);
    let counts: Vec<(String, String, i64)> = store
        .read(|tx| {
            tx.select(
                &Query::table(&values)
                    .filter(Filter::in_query("item", chosen.clone()))
                    .select([col("facet"), col("text"), Expr::count_distinct(col("item"))])
                    .group_by(&["facet", "text"])
                    .order(Order::asc("facet").then_asc("text")),
            )
        })
        .unwrap();
    assert_eq!(statements(&store) - before, 1, "one statement");
    let mut expected: BTreeMap<(String, String), std::collections::BTreeSet<String>> =
        BTreeMap::new();
    for row in rows
        .iter()
        .filter(|row| row.item != "i3" && thing_ids().contains(&row.item))
    {
        expected
            .entry((row.facet.clone(), row.text.clone()))
            .or_default()
            .insert(row.item.clone());
    }
    // Text orders by its bytes on every store: "B" before "a" before "é".
    let expected: Vec<(String, String, i64)> = expected
        .into_iter()
        .map(|((facet, text), items)| (facet, text, i64::try_from(items.len()).unwrap()))
        .collect();
    assert_eq!(counts, expected);
    // Map clusters: each place's middle on a grid, its cell's index held to the last one.
    let spots: Vec<Place> = (0..300)
        .map(|id| {
            let lat = f64::from(i32::try_from(rng.range(-360, 360)).unwrap()) * 0.25;
            let lon = f64::from(i32::try_from(rng.range(-720, 720)).unwrap()) * 0.25;
            let (dlat, dlon) = (
                f64::from(i32::try_from(rng.range(0, 8)).unwrap()) * 0.125,
                f64::from(i32::try_from(rng.range(0, 8)).unwrap()) * 0.125,
            );
            Place {
                id,
                item: format!("i{}", rng.below(60)),
                min_lat: (lat - dlat).max(-90.0),
                max_lat: (lat + dlat).min(90.0),
                min_lon: (lon - dlon).max(-180.0),
                max_lon: (lon + dlon).min(180.0),
            }
        })
        .collect();
    put_all(&store, &places, &spots);
    let zoom = 3;
    let (w, h) = (
        360.0 / f64::from(1u32 << zoom),
        180.0 / f64::from(1u32 << zoom),
    );
    let last = i64::from((1u32 << zoom) - 1);
    let mid = |lo: &str, hi: &str| col(lo).add(col(hi)).div(Expr::value(2.0));
    let (lat, lon) = (mid("min_lat", "max_lat"), mid("min_lon", "max_lon"));
    let x = lon
        .clone()
        .add(Expr::value(180.0))
        .div(Expr::value(w))
        .floor()
        .least(Expr::value(last))
        .named("x");
    let y = lat
        .clone()
        .add(Expr::value(90.0))
        .div(Expr::value(h))
        .floor()
        .least(Expr::value(last))
        .named("y");
    let before = statements(&store);
    let clusters: Vec<Cluster> = store
        .read(|tx| {
            tx.select(
                &Query::table(&places)
                    .filter(Filter::in_query("item", chosen.clone()))
                    .select([
                        x,
                        y,
                        Expr::count_distinct(col("item")),
                        Expr::avg(lat),
                        Expr::avg(lon),
                    ])
                    .group_by(&["x", "y"])
                    .order(Order::asc("x").then_asc("y")),
            )
        })
        .unwrap();
    assert_eq!(statements(&store) - before, 1, "one statement");
    // Per cell: its items, its places, and the sums of their latitudes and longitudes.
    let mut cells: BTreeMap<(i64, i64), Cell> = BTreeMap::new();
    for spot in spots
        .iter()
        .filter(|spot| spot.item != "i3" && thing_ids().contains(&spot.item))
    {
        let (lat, lon) = (
            (spot.min_lat + spot.max_lat) / 2.0,
            (spot.min_lon + spot.max_lon) / 2.0,
        );
        let cell = (
            (((lon + 180.0) / w).floor() as i64).min(last),
            (((lat + 90.0) / h).floor() as i64).min(last),
        );
        let entry = cells.entry(cell).or_default();
        entry.0.insert(spot.item.clone());
        entry.1 += 1.0;
        entry.2 += lat;
        entry.3 += lon;
    }
    let expected: Vec<Cluster> = cells
        .into_iter()
        .map(|((x, y), (items, n, lat, lon))| {
            (x, y, i64::try_from(items.len()).unwrap(), lat / n, lon / n)
        })
        .collect();
    // Quarters and eighths: every sum and mean here is exact in binary.
    assert_eq!(clusters, expected);
    assert!(
        clusters
            .iter()
            .any(|cluster| cluster.0 == last || cluster.1 == last)
    );
    // Duplicates: the items whose hash another item has, by a grouping compared with.
    let repeated = Query::table(&things)
        .columns(&["hash"])
        .filter(Filter::not_null("hash"))
        .group_by(&["hash"])
        .having(Expr::count().gt(Expr::value(1)));
    let before = statements(&store);
    let dups: Vec<(String, String)> = store
        .read(|tx| {
            tx.select(
                &Query::table(&things)
                    .columns(&["hash", "id"])
                    .filter(Filter::in_query("hash", repeated))
                    .order(Order::asc("hash").then_asc("id")),
            )
        })
        .unwrap();
    assert_eq!(statements(&store) - before, 1, "one statement");
    let all: Vec<Thing> = store
        .read(|tx| tx.find(&things, &Filter::all(), &Order::by_key(), usize::MAX))
        .unwrap()
        .into_iter()
        .map(|stored| stored.row)
        .collect();
    let mut expected: Vec<(String, String)> = all
        .iter()
        .filter_map(|thing| {
            let hash = thing.hash.as_ref()?;
            let shared = all
                .iter()
                .filter(|other| other.hash.as_ref() == Some(hash))
                .count();
            (shared > 1).then(|| (hash.clone(), thing.id.clone()))
        })
        .collect();
    expected.sort();
    assert_eq!(dups, expected);
    assert!(!dups.is_empty());
}

fn thing_ids() -> Vec<String> {
    (0..40).map(|n| format!("i{n}")).collect()
}

fn things_put(store: &Store, things: &Table<Thing>, rng: &mut Rng) {
    let hashes = ["h1", "h2", "h3", "h4", "h5", "h6", "h7", "h8"];
    let rows: Vec<Thing> = thing_ids()
        .into_iter()
        .map(|id| Thing {
            id,
            hash: (rng.below(4) != 0)
                .then(|| hashes[usize::try_from(rng.below(8)).unwrap()].to_owned()),
        })
        .collect();
    put_all(store, things, &rows);
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Logged {
    pub id: i64,
    pub conversation: String,
    pub person: String,
    pub at: Timestamp,
    pub bytes: i64,
}

type Summary = (String, String, Timestamp, Timestamp, i64, i64);

fn logged(id: i64, conversation: &str, person: &str, at: Timestamp, bytes: i64) -> Logged {
    Logged {
        id,
        conversation: conversation.to_owned(),
        person: person.to_owned(),
        at,
        bytes,
    }
}

/// One row per conversation, the latest first, the conversation breaking a tie: who spoke
/// first by name, when it started and ended, how many lines and bytes.
pub fn a_group_summary_orders_by_an_aggregate_then_its_grouping(maker: &dyn Maker) {
    let log = Table::new::<Logged>("log").key(&["id"]);
    let store = maker.store(&schema_of(1, &[&log])).unwrap();
    let rows = [
        logged(1, "c", "bea", at(100, 5), 10),
        logged(2, "c", "Al", at(200, 7), 20),
        logged(3, "a", "zoe", at(150, 0), 1),
        logged(4, "a", "al", at(200, 7), 2),
        logged(5, "b", "al", at(200, 6), 4),
        logged(6, "d", "é", at(-5, 999_999_999), 8),
        logged(7, "b", "bea", at(50, 0), 16),
    ];
    put_all(&store, &log, &rows);
    let col = Expr::column;
    let summary = |person: Option<&str>| {
        let query = Query::table(&log)
            .select([
                col("conversation"),
                Expr::min(col("person")),
                Expr::min(col("at")),
                Expr::max(col("at")),
                Expr::count(),
                Expr::sum(col("bytes")),
            ])
            .group_by(&["conversation"])
            .order(Order::desc_by(Expr::max(col("at"))).then_asc("conversation"));
        match person {
            Some(person) => query.filter(Filter::eq("person", person)),
            None => query,
        }
    };
    let read = |query: &Query| -> Vec<Summary> { store.read(|tx| tx.select(query)).unwrap() };
    let before = statements(&store);
    // a and c end at the same instant, so the conversation orders them.
    assert_eq!(
        read(&summary(None)),
        [
            (
                "a".to_owned(),
                "al".to_owned(),
                at(150, 0),
                at(200, 7),
                2,
                3
            ),
            (
                "c".to_owned(),
                "Al".to_owned(),
                at(100, 5),
                at(200, 7),
                2,
                30
            ),
            (
                "b".to_owned(),
                "al".to_owned(),
                at(50, 0),
                at(200, 6),
                2,
                20
            ),
            (
                "d".to_owned(),
                "é".to_owned(),
                at(-5, 999_999_999),
                at(-5, 999_999_999),
                1,
                8
            ),
        ]
    );
    assert_eq!(statements(&store) - before, 1, "one statement");
    assert_eq!(
        read(&summary(Some("al"))),
        [
            (
                "a".to_owned(),
                "al".to_owned(),
                at(200, 7),
                at(200, 7),
                1,
                2
            ),
            (
                "b".to_owned(),
                "al".to_owned(),
                at(200, 6),
                at(200, 6),
                1,
                4
            ),
        ]
    );
    // An order the other way keeps the grouping's tie-break ascending.
    let oldest_end: Vec<Summary> =
        read(&summary(None).order(Order::asc_by(Expr::max(col("at"))).then_desc("conversation")));
    let order: Vec<&str> = oldest_end.iter().map(|row| row.0.as_str()).collect();
    assert_eq!(order, ["d", "b", "c", "a"]);
    // An order of the aggregate alone is tie-broken by the grouping, turned around with it.
    for (order, expected) in [
        (Order::desc_by(Expr::max(col("at"))), ["a", "c", "b", "d"]),
        (
            Order::asc_by(Expr::max(col("at"))).reversed(),
            ["c", "a", "b", "d"],
        ),
    ] {
        let rows: Vec<Summary> = read(&summary(None).order(order));
        let kinds: Vec<&str> = rows.iter().map(|row| row.0.as_str()).collect();
        assert_eq!(kinds, expected);
    }
    // A sum of integers past 64 bits is an error on every store, never a wrapped or real sum.
    put_all(
        &store,
        &log,
        &[
            logged(8, "e", "x", at(1, 0), i64::MAX),
            logged(9, "e", "x", at(2, 0), 1),
        ],
    );
    let past = store.read(|tx| tx.select::<Summary>(&summary(Some("x"))));
    let failed = past.expect_err("a sum past 64 bits fails");
    assert_ne!(failed.kind(), ErrorKind::Usage, "{failed}");
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Frame {
    pub id: i64,
    pub stream: String,
    pub at: Timestamp,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Factor {
    pub id: i64,
    pub doc_key: String,
    pub family: String,
}

/// Deletes the streams whose latest frame is before an instant, but for those a family still
/// names: a grouping filtered by its maximum, and a query of another table negated, in one
/// statement.
pub fn a_sweep_deletes_old_groups_but_those_held_elsewhere(maker: &dyn Maker) {
    let spec = Table::new::<Frame>("frames").key(&["id"]);
    let native = Table::new::<Frame>("native_frames")
        .key(&["id"])
        .native_timestamp("at");
    let factors = Table::new::<Factor>("factors").key(&["id"]);
    let schema = RecordSchema::builder("test", 1)
        .table(&spec)
        .table(&native)
        .table(&factors)
        .build()
        .unwrap();
    let store = maker.store(&schema).unwrap();
    put_all(
        &store,
        &factors,
        &[
            Factor {
                id: 1,
                doc_key: "s3".to_owned(),
                family: "kept".to_owned(),
            },
            Factor {
                id: 2,
                doc_key: "s5".to_owned(),
                family: "other".to_owned(),
            },
        ],
    );
    for frames in [&spec, &native] {
        let name = frames.name();
        let frame = |id: i64, stream: &str, at: Timestamp| Frame {
            id,
            stream: stream.to_owned(),
            at,
        };
        put_all(
            &store,
            frames,
            &[
                // Two frames in one second.
                frame(1, "s1", at(100, 5_000)),
                frame(2, "s1", at(100, 900_000)),
                // Seconds and nanoseconds in reverse order: the latest is (101, 1 µs).
                frame(3, "s2", at(100, 900_000)),
                frame(4, "s2", at(101, 1_000)),
                frame(5, "s3", at(50, 0)),
                frame(6, "s4", at(99, 999_999_000)),
                frame(7, "s5", at(-1, 0)),
                frame(8, "s5", at(-2, 999_999_000)),
            ],
        );
        let sweep = |before: Timestamp| {
            let stale = Query::table(frames)
                .columns(&["stream"])
                .group_by(&["stream"])
                .having(Expr::max(Expr::column("at")).lt(Expr::value(before)));
            let held = Query::table(&factors)
                .columns(&["doc_key"])
                .filter(Filter::eq("family", "kept"));
            Filter::in_query("stream", stale).and(Filter::in_query("stream", held).not())
        };
        let left = |store: &Store| -> Vec<i64> {
            store
                .read(|tx| tx.find(frames, &Filter::all(), &Order::by_key(), usize::MAX))
                .unwrap()
                .into_iter()
                .map(|stored| stored.row.id)
                .collect()
        };
        // At (100, 900 µs) exactly, s1's latest is not before it.
        let (gone, sent) = store
            .write(|tx| {
                let before = statements(&store);
                let gone = tx.delete_where(frames, &sweep(at(100, 900_000)))?;
                Ok::<_, Error>((gone, statements(&store) - before))
            })
            .unwrap();
        // The table's counter taken, one delete, the counter moved.
        assert_eq!(sent, 3, "one delete");
        assert_eq!((gone, left(&store)), (3, vec![1, 2, 3, 4, 5]), "{name}");
        // A microsecond later, it is; s2 ends past both, and s3 is held.
        let gone = store
            .write(|tx| tx.delete_where(frames, &sweep(at(100, 901_000))))
            .unwrap();
        assert_eq!((gone, left(&store)), (2, vec![3, 4, 5]), "{name}");
    }
}

/// Totals of different tables, read one after another in one read transaction, are of one
/// moment: a write committed between them is not seen by the second.
pub fn separate_reads_in_one_read_transaction_see_one_snapshot(maker: &dyn Maker) {
    let (store, table) = four_readings(maker);
    let other = maker.store(&schema_of(1, &[&table])).unwrap();
    let total = |tx: &mut RecordTx<'_>| -> coqui_db::Result<(i64, Option<i64>)> {
        let rows: Vec<(i64, Option<i64>)> =
            tx.select(&Query::table(&table).select([Expr::count(), Expr::sum(Expr::column("n"))]))?;
        Ok(rows[0])
    };
    let (first, second) = store
        .read(|tx| {
            let first = total(tx)?;
            other
                .write(|tx| tx.put(&table, &reading(9, "z", 100, 0.0, None, "")))
                .unwrap();
            let second = total(tx)?;
            Ok::<_, Error>((first, second))
        })
        .unwrap();
    assert_eq!(first, (4, Some(-8)));
    assert_eq!(second, first);
    assert_eq!(store.read(total).unwrap(), (5, Some(92)));
}

/// A grouped query is a side of a set operation, counted, asked whether it answers anything,
/// and paged by a cursor over its order.
pub fn a_grouped_query_composes_like_any_query(maker: &dyn Maker) {
    let (store, table) = four_readings(maker);
    put_all(
        &store,
        &table,
        &[
            reading(5, "c", 1, 0.0, None, "x"),
            reading(6, "d", 2, 0.0, None, "y"),
            reading(7, "d", 3, 0.0, None, "y"),
        ],
    );
    let col = Expr::column;
    let busy = || {
        Query::table(&table)
            .columns(&["kind"])
            .group_by(&["kind"])
            .having(Expr::count().gt(Expr::value(1)))
    };
    let named = |kinds: &[&str]| {
        Query::table(&table)
            .columns(&["kind"])
            .filter(Filter::in_list("kind", kinds.iter().copied()))
    };
    let kinds = |query: &Query| -> Vec<String> {
        store
            .read(|tx| tx.select::<(String,)>(query))
            .unwrap()
            .into_iter()
            .map(|row| row.0)
            .collect()
    };
    assert_eq!(
        kinds(&busy().union(named(&["c"])).order(Order::asc("kind"))),
        ["a", "b", "c", "d"]
    );
    assert_eq!(kinds(&busy().intersect(named(&["b", "c"]))), ["b"]);
    assert_eq!(
        kinds(&busy().except(named(&["a"])).order(Order::desc("kind"))),
        ["d", "b"]
    );
    let (counted, any, none) = store
        .read(|tx| {
            Ok::<_, Error>((
                tx.count_of(&busy())?,
                tx.exists(&busy())?,
                tx.exists(&busy().having(Expr::count().gt(Expr::value(5))))?,
            ))
        })
        .unwrap();
    assert_eq!((counted, any, none), (3, true, false));
    // Pages of groups, by their size then their kind, a cursor after the last one read.
    let sized = || {
        Query::table(&table)
            .select([col("kind"), Expr::count().named("size")])
            .group_by(&["kind"])
    };
    let order = Order::desc("size");
    let page = |cursor: Option<(i64, &str)>| -> Vec<(String, i64)> {
        let mut query = sized().order(order.clone()).limit(2);
        if let Some((size, kind)) = cursor {
            query = query.having(Filter::past(
                &order.clone().then_asc("kind"),
                &[Value::Int(size), text(kind)],
            ));
        }
        store.read(|tx| tx.select(&query)).unwrap()
    };
    let first = page(None);
    assert_eq!(first, [("a".to_owned(), 2), ("b".to_owned(), 2)]);
    let second = page(Some((2, "b")));
    assert_eq!(second, [("d".to_owned(), 2), ("c".to_owned(), 1)]);
    assert!(page(Some((1, "c"))).is_empty());
}

/// The lines of `conversation` in `rows` that fit in `budget` bytes counted from the newest,
/// newest first by instant then by `id` (descending when `id_descending`), as Rust works it
/// out: a line fits when the bytes of the lines after it, without its own, are below the budget.
fn fitting(rows: &[Logged], conversation: &str, budget: i64, id_descending: bool) -> Vec<i64> {
    let mut lines: Vec<&Logged> = rows
        .iter()
        .filter(|row| row.conversation == conversation)
        .collect();
    lines.sort_by(|a, b| {
        b.at.cmp(&a.at).then(if id_descending {
            b.id.cmp(&a.id)
        } else {
            a.id.cmp(&b.id)
        })
    });
    let mut total = 0;
    let mut kept = Vec::new();
    for line in lines {
        total += line.bytes;
        if total - line.bytes < budget {
            kept.push(line.id);
        }
    }
    kept
}

/// The latest lines of a conversation within a budget of bytes, read and pruned by a running
/// sum, against Rust over random rows whose instants tie.
pub fn a_running_sum_reads_and_prunes_within_a_budget(maker: &dyn Maker) {
    let log = Table::new::<Logged>("log").key(&["id"]);
    let table = readings();
    let schema = RecordSchema::builder("test", 1)
        .table(&log)
        .table(&table)
        .build()
        .unwrap();
    let store = maker.store(&schema).unwrap();
    let mut rng = Rng(0xd1b5_4a32_d192_ed03);
    // Few instants, so many lines share one; some share its second but not its nanoseconds.
    let instants = [
        at(100, 0),
        at(100, 1),
        at(100, 999_999_999),
        at(101, 0),
        at(-1, 500),
        at(5, 0),
    ];
    let rows: Vec<Logged> = (1..=120)
        .map(|id| {
            logged(
                id,
                ["c1", "c2"][usize::try_from(rng.below(2)).unwrap()],
                "p",
                instants[usize::try_from(rng.below(6)).unwrap()],
                rng.range(1, 60),
            )
        })
        .collect();
    put_all(&store, &log, &rows);
    let col = Expr::column;
    // Newest first, and whether ties go to the greater id: named, added ascending, or added
    // descending by turning an order around.
    let newest = |variant: usize| match variant {
        0 => (Order::desc("at").then_desc("id"), true),
        1 => (Order::desc("at"), false),
        _ => (Order::asc("at").reversed(), true),
    };
    let window = |conversation: &str, budget: i64, variant: usize, fits: bool| {
        let before = Expr::running_sum("bytes", &newest(variant).0).sub(col("bytes"));
        let budget = Expr::value(budget);
        Query::table(&log)
            .columns(&["id"])
            .filter(Filter::eq("conversation", conversation))
            .having(if fits {
                before.lt(budget)
            } else {
                before.ge(budget)
            })
    };
    let ids = |query: Query| -> Vec<i64> {
        store
            .read(|tx| tx.select::<(i64,)>(&query))
            .unwrap()
            .into_iter()
            .map(|row| row.0)
            .collect()
    };
    let mut cut_between_ties = false;
    for budget in [0, 1, 30, 100, 250, 400, 777, 1_000, 5_000] {
        for variant in 0..3 {
            let id_descending = newest(variant).1;
            for conversation in ["c1", "c2"] {
                let mut expected = fitting(&rows, conversation, budget, id_descending);
                let kept: std::collections::BTreeSet<i64> = expected.iter().copied().collect();
                let dropped: Vec<&Logged> = rows
                    .iter()
                    .filter(|row| row.conversation == conversation && !kept.contains(&row.id))
                    .collect();
                cut_between_ties |= dropped.iter().any(|row| {
                    rows.iter()
                        .any(|other| kept.contains(&other.id) && other.at == row.at)
                });
                // Oldest first: by instant, then by id.
                expected.sort_by_key(|id| {
                    let row = rows.iter().find(|row| row.id == *id).unwrap();
                    (row.at, row.id)
                });
                let before = statements(&store);
                let read = ids(window(conversation, budget, variant, true).order(Order::asc("at")));
                assert_eq!(statements(&store) - before, 1, "one statement");
                assert_eq!(
                    read, expected,
                    "{conversation} within {budget}, order {variant}"
                );
            }
        }
    }
    assert!(
        cut_between_ties,
        "a budget falls between lines of one instant"
    );
    // The sums themselves, answered: the running total in the order of the sum.
    let totals: Vec<(i64, i64)> = store
        .read(|tx| {
            tx.select(
                &Query::table(&log)
                    .select([
                        col("id"),
                        Expr::running_sum("bytes", &newest(0).0).named("total"),
                    ])
                    .filter(Filter::eq("conversation", "c1"))
                    .order(Order::desc("total")),
            )
        })
        .unwrap();
    let mut lines: Vec<&Logged> = rows.iter().filter(|row| row.conversation == "c1").collect();
    lines.sort_by(|a, b| b.at.cmp(&a.at).then(b.id.cmp(&a.id)));
    let mut total = 0;
    let mut expected: Vec<(i64, i64)> = lines
        .into_iter()
        .map(|line| {
            total += line.bytes;
            (line.id, total)
        })
        .collect();
    expected.reverse();
    assert_eq!(totals, expected);
    // Pruning: removes what is past the budget, by the key of each line.
    for (budget, variant) in [(300, 0), (120, 1), (200, 2), (0, 0)] {
        let id_descending = newest(variant).1;
        let gone = store
            .write(|tx| {
                tx.delete_where(
                    &log,
                    &Filter::in_query("id", window("c2", budget, variant, false)),
                )
            })
            .unwrap();
        let mut kept = fitting(&rows, "c2", budget, id_descending);
        kept.sort_unstable();
        let left = ids(Query::table(&log)
            .columns(&["id"])
            .filter(Filter::eq("conversation", "c2")));
        let all = rows.iter().filter(|row| row.conversation == "c2").count();
        assert_eq!(left, kept, "c2 pruned to {budget}, order {variant}");
        assert_eq!(usize::try_from(gone).unwrap(), all - kept.len());
        // c1 is untouched; the rows return for the next budget.
        assert_eq!(
            ids(Query::table(&log)
                .columns(&["id"])
                .filter(Filter::eq("conversation", "c1")))
            .len(),
            rows.iter().filter(|row| row.conversation == "c1").count()
        );
        put_all(&store, &log, &rows);
    }
    // A running sum of numbers is a number on every store.
    put_all(
        &store,
        &table,
        &[
            reading(1, "a", 0, -3.5, None, ""),
            reading(2, "a", 0, 3.5, None, ""),
            reading(3, "a", 0, -0.5, None, ""),
            reading(4, "a", 0, 2.0, None, ""),
        ],
    );
    let quarters: Vec<(i64, f64)> = store
        .read(|tx| {
            tx.select(
                &Query::table(&table)
                    .select([col("id"), Expr::running_sum("x", &Order::asc("id"))]),
            )
        })
        .unwrap();
    assert_eq!(quarters, [(1, -3.5), (2, 0.0), (3, -0.5), (4, 1.5)]);
}

/// A store over `readings` and `stamped_readings`, holding four readings in each.
fn both_readings(maker: &dyn Maker) -> (Store, Table<Reading>, Table<Reading>) {
    let (spec, native) = (readings(), stamped_readings());
    let schema = RecordSchema::builder("test", 1)
        .table(&spec)
        .table(&native)
        .build()
        .unwrap();
    let store = maker.store(&schema).unwrap();
    let rows = [
        reading(1, "a", 0, 0.5, None, "x"),
        reading(2, "a", 1, 1.5, None, "y"),
        reading(3, "b", 1, 2.5, None, "z"),
        reading(4, "b", 2, 3.5, None, "w"),
    ];
    put_all(&store, &spec, &rows);
    put_all(&store, &native, &rows);
    (store, spec, native)
}

/// `query` refused with `Usage` before anything is sent, its message.
fn refused_unsent(store: &Store, query: &Query) -> String {
    let before = statements(store);
    let refused = store.read(|tx| tx.select::<(i64,)>(query)).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
    assert_eq!(statements(store), before, "nothing is sent: {refused}");
    refused.to_string()
}

/// A name `named` gives that a store would take for a column of the table, letter case aside,
/// a time spec's nanoseconds and the revision included, is refused wherever the name is used.
pub fn a_name_a_store_takes_for_a_column_is_usage(maker: &dyn Maker) {
    let (store, spec, native) = both_readings(maker);
    let col = Expr::column;
    let tens = || col("n").mul(Expr::value(10));
    let cases: [(&Table<Reading>, &[&str]); 2] = [
        (
            &spec,
            &[
                "ID",
                "N",
                "Kind",
                "AT",
                "at_nsec",
                "AT_NSEC",
                "Coqui_DB_Revision",
            ],
        ),
        (&native, &["At", "at_nsec", "At_Nsec"]),
    ];
    for (table, names) in cases {
        for &name in names {
            let shapes = [
                Query::table(table)
                    .select([tens().named(name), Expr::count()])
                    .group_by(&[name]),
                Query::table(table)
                    .select([col("kind"), Expr::sum(col("n")).named(name)])
                    .group_by(&["kind"]),
                Query::table(table).select([
                    col("id"),
                    Expr::running_sum("n", &Order::asc("id")).named(name),
                ]),
                Query::table(table).select([tens().named(name)]),
            ];
            for query in &shapes {
                let message = refused_unsent(&store, query);
                assert!(
                    message.contains("which a store takes for"),
                    "{name}: {message}"
                );
            }
        }
    }
    // Two names alike but for letter case, and a name of the crate's own.
    let twice = Query::table(&spec)
        .select([tens().named("t"), Expr::count().named("T")])
        .group_by(&["t"]);
    assert!(refused_unsent(&store, &twice).contains("two selected expressions are named t and T"));
    let own = Query::table(&spec).select([Expr::count(), Expr::sum(col("n")).named("coqui_db_a2")]);
    assert!(refused_unsent(&store, &own).contains("is this crate's own"));
    // A name of its own groups by the expression.
    let grouped: Vec<(i64, i64)> = store
        .read(|tx| {
            tx.select(
                &Query::table(&spec)
                    .select([tens().named("n_tens"), Expr::count()])
                    .group_by(&["n_tens"]),
            )
        })
        .unwrap();
    assert_eq!(grouped, [(0, 1), (10, 2), (20, 1)]);
}

/// A name `named` gives is checked as a column's name is: 1 to 63 bytes, no control character.
pub fn a_name_given_is_checked_as_a_column_name_is(maker: &dyn Maker) {
    let (store, spec, _) = both_readings(maker);
    let tens = || Expr::column("n").mul(Expr::value(10));
    let long = "a".repeat(64);
    for name in ["", "a\0b", "tab\there", long.as_str()] {
        let query = Query::table(&spec)
            .select([tens().named(name), Expr::count()])
            .group_by(&[name]);
        let message = refused_unsent(&store, &query);
        assert!(message.contains("1 to 63 bytes"), "{name:?}: {message}");
        let plain = Query::table(&spec).select([tens().named(name)]);
        assert!(refused_unsent(&store, &plain).contains("1 to 63 bytes"));
    }
    let longest = "b".repeat(63);
    let grouped: Vec<(i64, i64)> = store
        .read(|tx| {
            tx.select(
                &Query::table(&spec)
                    .select([tens().named(&longest), Expr::count()])
                    .group_by(&[longest.as_str()])
                    .order(Order::desc(&longest)),
            )
        })
        .unwrap();
    assert_eq!(grouped, [(20, 1), (10, 2), (0, 1)]);
}

/// A floor or a quotient past 64 bits is an error on every store, never a clamped integer or a
/// real; one just inside answers.
pub fn floor_and_division_past_64_bits_are_errors_on_every_store(maker: &dyn Maker) {
    let table = readings();
    let store = maker.store(&schema_of(1, &[&table])).unwrap();
    let two_63 = 9_223_372_036_854_775_808.0;
    put_all(
        &store,
        &table,
        &[
            reading(1, "a", i64::MIN, 1e19, None, ""),
            reading(2, "a", i64::MAX, -1e19, None, ""),
            reading(3, "a", -7, two_63, None, ""),
            reading(4, "a", 7, -two_63, None, ""),
            reading(5, "a", 0, 9.2e18, None, ""),
            reading(6, "a", 0, -9.2e18 - 0.5, None, ""),
        ],
    );
    let col = Expr::column;
    let one = |id: i64, expr: Expr| {
        store.read(|tx| {
            tx.select::<(i64,)>(
                &Query::table(&table)
                    .select([expr])
                    .filter(Filter::eq("id", id)),
            )
        })
    };
    let fails = |id: i64, expr: Expr, what: &str| {
        let failed = one(id, expr).expect_err(what);
        assert_ne!(failed.kind(), ErrorKind::Usage, "{what}: {failed}");
    };
    let answers = |id: i64, expr: Expr| one(id, expr).unwrap()[0].0;
    // Compared in a filter, a quotient or floor past 64 bits never reaches a reader that would
    // refuse a real in place of an integer: the store itself must fail.
    let fails_where = |id: i64, filter: Filter, what: &str| {
        let failed = store
            .read(|tx| tx.count_of(&Query::table(&table).filter(Filter::eq("id", id).and(filter))))
            .expect_err(what);
        assert_ne!(failed.kind(), ErrorKind::Usage, "{what}: {failed}");
    };
    let zero = || Expr::value(0);
    fails_where(1, col("x").floor().gt(zero()), "floor of 1e19, compared");
    fails_where(2, col("x").floor().lt(zero()), "floor of -1e19, compared");
    fails_where(
        1,
        col("n").div(Expr::value(-1)).gt(zero()),
        "the least over -1, compared",
    );
    fails_where(
        1,
        Expr::value(i64::MIN).div(Expr::value(-1)).gt(col("n")),
        "a value over -1, compared",
    );
    fails(1, col("x").floor(), "floor of 1e19");
    fails(2, col("x").floor(), "floor of -1e19");
    fails(3, col("x").floor(), "floor of 2^63");
    assert_eq!(answers(4, col("x").floor()), i64::MIN);
    assert_eq!(answers(5, col("x").floor()), 9_200_000_000_000_000_000);
    assert_eq!(answers(6, col("x").floor()), -9_200_000_000_000_000_000);
    fails(
        1,
        col("n").div(Expr::value(-1)),
        "the least integer over -1",
    );
    fails(
        1,
        col("n").div(col("n").div(col("n")).sub(Expr::value(2))),
        "over -1 as a column",
    );
    assert_eq!(answers(1, col("n").div(Expr::value(1))), i64::MIN);
    assert_eq!(answers(1, col("n").div(Expr::value(2))), i64::MIN / 2);
    assert_eq!(answers(2, col("n").div(Expr::value(-1))), -i64::MAX);
    assert_eq!(answers(3, col("n").div(Expr::value(-1))), 7);
    // Values alone, which a store could work out once for the statement.
    fails(1, Expr::value(-1e19).floor(), "floor of a value of -1e19");
    fails(
        1,
        Expr::value(i64::MIN).div(Expr::value(-1)),
        "a value over -1",
    );
    assert_eq!(answers(1, Expr::value(-2.5).floor()), -3);
    assert_eq!(
        answers(1, Expr::value(i64::MIN).div(Expr::value(2))),
        i64::MIN / 2
    );
    assert_eq!(
        answers(1, Expr::value(i64::MIN).div(Expr::value(1))),
        i64::MIN
    );
}
