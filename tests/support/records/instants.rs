//! Instants in records: a `TimeSpec`, the default, kept as whole Unix seconds and the
//! nanoseconds after them, and a `Timestamp`, the store's own type, kept to the microsecond.

use coqui_db::records::floor_microseconds;

use super::*;

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Stamp {
    pub key: i64,
    pub at: Timestamp,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Moment {
    pub at: Timestamp,
    pub note: String,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Seen {
    pub key: i64,
    pub at: Timestamp,
    pub maybe: Option<Timestamp>,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Clash {
    pub key: i64,
    pub at: Timestamp,
    pub at_nsec: i64,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Stamps {
    pub key: i64,
    pub list: Vec<Timestamp>,
    pub named: BTreeMap<String, Timestamp>,
    pub part: Option<Part>,
    pub when: When,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
#[map(tag = "kind")]
pub enum When {
    Never,
    At { at: Timestamp },
}

/// The first instant a record keeps, 0000-01-01T00:00:00Z.
fn first_instant() -> Timestamp {
    at(-62_167_219_200, 0)
}

/// The last instant a record keeps, 9999-12-31T23:59:59.999999999Z.
fn last_instant() -> Timestamp {
    at(253_402_300_799, 999_999_999)
}

/// 1600-01-01T00:00:00Z.
fn year_1600() -> Timestamp {
    at(-11_676_096_000, 0)
}

/// 2300-01-01T00:00:00Z, past what 64 bits of nanoseconds since 1970 hold.
fn year_2300() -> Timestamp {
    at(10_413_792_000, 0)
}

/// `at` moved by `micros` microseconds.
fn plus_micros(at: Timestamp, micros: i64) -> Timestamp {
    let whole = i128::from(at.seconds()) * 1_000_000_000
        + i128::from(at.nanoseconds())
        + i128::from(micros) * 1_000;
    let seconds = whole.div_euclid(1_000_000_000);
    let nanoseconds = whole.rem_euclid(1_000_000_000);
    self::at(
        i64::try_from(seconds).unwrap(),
        u32::try_from(nanoseconds).unwrap(),
    )
}

/// The nanoseconds since 1970 an earlier layout kept for `at`.
fn nanos(at: Timestamp) -> i64 {
    let whole = i128::from(at.seconds()) * 1_000_000_000 + i128::from(at.nanoseconds());
    i64::try_from(whole).expect("an instant 64 bits of nanoseconds hold")
}

fn timespec_table(name: &str) -> Table<Seen> {
    Table::new::<Seen>(name).key(&["key"])
}

fn timestamp_table(name: &str) -> Table<Seen> {
    Table::new::<Seen>(name)
        .key(&["key"])
        .native_timestamp("at")
        .native_timestamp("maybe")
}

/// The first row `sql` reads, as values.
fn first_row(database: &coqui_db::Database, sql: &str, params: &[Value]) -> Vec<Value> {
    database.read_one(sql, params).unwrap()[0]
        .clone()
        .into_values()
}

fn is_postgres(database: &coqui_db::Database) -> bool {
    database.dialect() == coqui_db::Dialect::Postgres
}

/// The indexes this crate made on table `table`.
fn made_indexes(database: &coqui_db::Database, table: &str) -> Vec<String> {
    let sql = if is_postgres(database) {
        "SELECT indexname::text FROM pg_indexes WHERE schemaname = current_schema() \
         AND tablename::text = $1 AND indexname::text LIKE 'coqui_ix_%' ORDER BY 1"
    } else {
        "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = $1 \
         AND name LIKE 'coqui_ix_%' ORDER BY 1"
    };
    database
        .read_one(sql, &[text(table)])
        .unwrap()
        .iter()
        .map(|row| row.text(0).unwrap())
        .collect()
}

fn seen_keys(rows: Vec<Stored<Seen>>) -> Vec<i64> {
    rows.into_iter().map(|row| row.row.key).collect()
}

fn assert_refused(refused: &Error, kind: ErrorKind, parts: &[&str]) {
    assert_eq!(refused.kind(), kind, "{refused}");
    let said = refused.to_string();
    for part in parts {
        assert!(said.contains(part), "{part} in {said}");
    }
}

/// A `TimeSpec` reads back exactly, to the nanosecond, from 0000 to 9999 and on each side of
/// 1970: in its column, as a key field of the record, and as a key column beside it.
pub fn a_time_spec_is_kept_to_the_nanosecond_in_two_columns_and_a_key(maker: &dyn Maker) {
    let stamps = Table::new::<Stamp>("stamps").key(&["key"]);
    let moments = Table::new::<Moment>("moments").key(&["at"]);
    let beside = Table::new::<Stamp>("stamps_by_instant").key_column("seen", ColumnKind::TimeSpec);
    let schema = RecordSchema::builder("instants", 1)
        .table(&stamps)
        .table(&moments)
        .table(&beside)
        .build()
        .expect("an instant may key a table");
    let store = maker.store(&schema).unwrap();
    let cases = [
        at(1_766_000_000, 123_456_789),
        at(1_766_000_000, 999_999_999),
        at(1_766_000_000, 1),
        at(-1, 999_999_999),
        at(-2, 500_000_000),
        at(0, 0),
        at(year_1600().seconds(), 1),
        at(year_2300().seconds(), 999_999_999),
        first_instant(),
        last_instant(),
    ];
    store
        .write(|tx| {
            for (key, written) in (0..).zip(cases) {
                let stamp = Stamp { key, at: written };
                tx.insert(&stamps, &stamp)?;
                tx.insert(
                    &moments,
                    &Moment {
                        at: written,
                        note: format!("{key}"),
                    },
                )?;
                tx.insert_at(&beside, &[Value::from(written)], &stamp)?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    store
        .read(|tx| {
            for (key, written) in (0..).zip(cases) {
                let read = tx.get(&stamps, &[Value::Int(key)])?.unwrap();
                assert_eq!(read.row.at, written, "column");
                let read = tx.get(&moments, &[Value::from(written)])?.unwrap();
                assert_eq!(read.row.at, written, "key field");
                assert_eq!(read.key, [Value::from(written)]);
                let read = tx.get(&beside, &[Value::from(written)])?.unwrap();
                assert_eq!(read.row, Stamp { key, at: written }, "key column");
                assert_eq!(read.key, [Value::from(written)]);
            }
            // One instant is one key, however its offset is spelled.
            let read = tx.get(&moments, &[text("1969-12-31T19:59:59.999999999-04:00")])?;
            assert_eq!(read.map(|read| read.row.at), Some(at(-1, 999_999_999)));
            Ok::<_, Error>(())
        })
        .unwrap();
    let database = store.database().unwrap();
    // -1.5 s is the second before, and half a second after it.
    assert_eq!(
        first_row(
            database,
            "SELECT \"at\", \"at_nsec\" FROM stamps WHERE \"key\" = 4",
            &[]
        ),
        [Value::Int(-2), Value::Int(500_000_000)]
    );
    for (table, column) in [
        ("stamps", "at"),
        ("moments", "at"),
        ("stamps_by_instant", "seen"),
    ] {
        let kind = stored_type(&store, table, column);
        assert!(
            ["integer", "bigint"].contains(&kind.as_str()),
            "{table}.{column} is {kind}"
        );
        let kind = stored_type(&store, table, &format!("{column}_nsec"));
        assert_eq!(kind, "integer", "{table}.{column}_nsec");
    }
    for nanoseconds in [-1, 1_000_000_000] {
        let refused = database.write(|tx| {
            tx.execute(
                "UPDATE stamps SET \"at_nsec\" = $1 WHERE \"key\" = 0",
                &[Value::Int(nanoseconds)],
            )
        });
        assert!(refused.is_err(), "{nanoseconds} nanoseconds: {refused:?}");
    }
    let refused = store
        .read(|tx| tx.get(&moments, &[Value::Int(1_766_000_000)]))
        .unwrap_err();
    assert_refused(&refused, ErrorKind::Usage, &["RFC 3339"]);
}

/// A `TimeSpec` compares and sorts as its seconds, then its nanoseconds, across second
/// boundaries and before 1970, given a guatiao `Timestamp` or RFC 3339 text; a number says no
/// unit and is refused.
#[allow(deprecated, reason = "in_select is kept working until it is removed")]
pub fn a_time_spec_compares_and_orders_as_its_seconds_then_nanoseconds(maker: &dyn Maker) {
    let table = Table::new::<Stamp>("close_stamps").key(&["key"]);
    let store = maker.store(&named("close", 1, &[&table])).unwrap();
    let base = 1_766_000_000;
    let rows = [
        (1, at(base, 3)),
        (2, at(base, 1)),
        (3, at(base, 2)),
        (4, at(base - 1, 999_999_999)),
        (5, at(base, 1_000)),
        (6, at(-1, 999_999_999)),
        (7, at(-2, 500_000_000)),
        (8, at(-1, 0)),
    ];
    store
        .write(|tx| {
            for (key, at) in rows {
                tx.insert(&table, &Stamp { key, at })?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let as_text = |at: Timestamp| Value::from(at.to_string());
    let cases: Vec<(&str, Filter, &[i64])> = vec![
        ("eq", Filter::eq("at", at(base, 1)), &[2]),
        ("gt", Filter::gt("at", at(base, 1)), &[1, 3, 5]),
        ("ge", Filter::ge("at", at(base, 1)), &[1, 2, 3, 5]),
        (
            "lt as text",
            Filter::lt("at", as_text(at(base, 2))),
            &[2, 4, 6, 7, 8],
        ),
        (
            "le as text",
            Filter::le("at", as_text(at(base, 0))),
            &[4, 6, 7, 8],
        ),
        (
            "le with an offset",
            Filter::le("at", "1969-12-31T23:00:00.5-01:00"),
            &[6, 7, 8],
        ),
        ("lt before 1970", Filter::lt("at", at(-1, 0)), &[7]),
        (
            "gt before 1970",
            Filter::gt("at", at(-1, 0)),
            &[1, 2, 3, 4, 5, 6],
        ),
        (
            "in_list",
            Filter::in_list("at", [at(base, 3), at(base, 1_000)]),
            &[1, 5],
        ),
        (
            "in_list as text",
            Filter::in_list("at", [as_text(at(base, 2)), as_text(at(-2, 500_000_000))]),
            &[3, 7],
        ),
        (
            "in_list empty",
            Filter::in_list("at", Vec::<Timestamp>::new()),
            &[],
        ),
        (
            "ne",
            Filter::ne("at", as_text(at(base, 3))),
            &[2, 3, 4, 5, 6, 7, 8],
        ),
    ];
    let keys =
        |rows: Vec<Stored<Stamp>>| rows.into_iter().map(|row| row.row.key).collect::<Vec<_>>();
    store
        .read(|tx| {
            for (name, filter, expected) in &cases {
                let found = tx.find(&table, filter, &Order::by_key(), 9)?;
                assert_eq!(keys(found), *expected, "{name}");
                assert_eq!(tx.count(&table, filter)?, expected.len() as u64, "{name}");
            }
            let asc = tx.find(&table, &Filter::all(), &Order::asc("at"), 9)?;
            assert_eq!(keys(asc), [7, 8, 6, 4, 2, 3, 1, 5]);
            let desc = tx.find(&table, &Filter::all(), &Order::desc("at"), 9)?;
            assert_eq!(keys(desc), [5, 1, 3, 2, 4, 6, 8, 7]);
            Ok::<_, Error>(())
        })
        .unwrap();
    for refused in [
        Filter::eq("at", 1_766_000_000),
        Filter::lt("at", 1.5),
        Filter::in_list("at", [1, 2]),
        Filter::gt("at", "yesterday"),
    ] {
        let refused = store.read(|tx| tx.count(&table, &refused)).unwrap_err();
        assert_refused(&refused, ErrorKind::Usage, &["at cannot be compared"]);
    }
    let refused = store
        .read(|tx| tx.count(&table, &Filter::eq("at", 1)))
        .unwrap_err();
    assert_refused(
        &refused,
        ErrorKind::Usage,
        &["give a Timestamp or RFC 3339 text"],
    );
    let refused = store
        .read(|tx| {
            tx.count(
                &table,
                &Filter::in_select("at", "SELECT 1", Vec::<Value>::new()),
            )
        })
        .unwrap_err();
    assert_refused(&refused, ErrorKind::Usage, &["in_select", "at"]);
}

/// An index on a `TimeSpec` is on its two columns, in order, and each store uses it for the row
/// comparison, the equality of both columns and the order a filter writes; an index on a
/// `Timestamp` is on its one column. Plain SQL compares a `TimeSpec` the same way.
pub fn an_index_on_an_instant_serves_its_comparisons(maker: &dyn Maker) {
    let spans = timespec_table("spans").index(&["at"]);
    let natives = timestamp_table("natives").index(&["at"]);
    let store = maker
        .store(&named("indexed", 1, &[&spans, &natives]))
        .unwrap();
    let rows = [
        (1, at(5, 6)),
        (2, at(5, 7)),
        (3, at(6, 0)),
        (4, at(4, 999_999_999)),
    ];
    store
        .write(|tx| {
            for (key, at) in rows {
                let seen = Seen {
                    key,
                    at,
                    maybe: None,
                };
                tx.insert(&spans, &seen)?;
                tx.insert(&natives, &seen)?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let database = store.database().unwrap();
    let [on_spans] = <[String; 1]>::try_from(made_indexes(database, "spans")).unwrap();
    assert_eq!(index_columns(database, &on_spans), ["at", "at_nsec"]);
    let [on_natives] = <[String; 1]>::try_from(made_indexes(database, "natives")).unwrap();
    assert_eq!(index_columns(database, &on_natives), ["at"]);
    let literal = if is_postgres(database) {
        "'1970-01-01 00:00:05.000006+00'::timestamptz"
    } else {
        "5000006"
    };
    for (index, query) in [
        (
            &on_spans,
            "SELECT \"key\" FROM spans WHERE (\"at\", \"at_nsec\") > (5, 6)".to_owned(),
        ),
        (
            &on_spans,
            "SELECT \"key\" FROM spans WHERE (\"at\" = 5 AND \"at_nsec\" = 6)".to_owned(),
        ),
        (
            &on_spans,
            "SELECT \"key\" FROM spans ORDER BY \"at\", \"at_nsec\"".to_owned(),
        ),
        (
            &on_natives,
            format!("SELECT \"key\" FROM natives WHERE \"at\" > {literal}"),
        ),
    ] {
        let plan = plan(database, &query);
        assert!(
            plan.contains(index.as_str()),
            "{query} uses {index}: {plan}"
        );
    }
    // The row comparison from plain SQL, with parameters.
    let after: Vec<Value> = database
        .read_one(
            "SELECT \"key\" FROM spans WHERE (\"at\", \"at_nsec\") > ($1, $2) ORDER BY \"key\"",
            &[Value::Int(5), Value::Int(6)],
        )
        .unwrap()
        .iter()
        .map(|row| row.get(0).cloned().unwrap())
        .collect();
    assert_eq!(after, [Value::Int(2), Value::Int(3)]);
    let found = store
        .read(|tx| tx.find(&spans, &Filter::gt("at", at(5, 6)), &Order::asc("at"), 9))
        .unwrap();
    assert_eq!(seen_keys(found), [2, 3]);
}

/// A `Timestamp` is the store's own type, to the microsecond on both: PostgreSQL's
/// `timestamptz`, SQLite's integer of microseconds since 1970. It keeps 0000 to 9999, a finer
/// instant is floored toward the past, and a key names the row its write made.
pub fn a_timestamp_keeps_microseconds_in_the_store_own_type(maker: &dyn Maker) {
    let table = timestamp_table("natives");
    let moments = Table::new::<Moment>("native_moments")
        .key(&["at"])
        .native_timestamp("at");
    assert_eq!(table.columns()[1].kind(), ColumnKind::Timestamp);
    let schema = RecordSchema::builder("natives", 1)
        .table(&table)
        .table(&moments)
        .build()
        .unwrap();
    let store = maker.store(&schema).unwrap();
    let fine = at(1_766_000_000, 123_456_789);
    let rows = [
        (1, plus_micros(year_1600(), 1), Some(year_1600())),
        (2, last_instant(), None),
        (3, first_instant(), Some(at(-1, 999_999_999))),
        (4, at(-2, 500_000_000), None),
        (5, fine, Some(plus_micros(last_instant(), -1))),
    ];
    store
        .write(|tx| {
            for (key, at, maybe) in rows {
                tx.insert(&table, &Seen { key, at, maybe })?;
            }
            tx.insert(
                &moments,
                &Moment {
                    at: fine,
                    note: "fine".to_owned(),
                },
            )?;
            Ok::<_, Error>(())
        })
        .unwrap();
    store
        .read(|tx| {
            for (key, at, maybe) in rows {
                let read = tx.get(&table, &[Value::Int(key)])?.unwrap().row;
                let floored = Seen {
                    key,
                    at: floor_microseconds(at),
                    maybe: maybe.map(floor_microseconds),
                };
                assert_eq!(read, floored, "row {key}");
            }
            // The key a finer instant gives finds the row its write made, and reads floored.
            let read = tx.get(&moments, &[Value::from(fine)])?.unwrap();
            assert_eq!(read.row.at, at(1_766_000_000, 123_456_000));
            assert_eq!(read.key, [Value::from(at(1_766_000_000, 123_456_000))]);
            let read = tx.get(&moments, &[text("2025-12-17T20:33:20.123456+01:00")])?;
            assert!(read.is_some(), "an offset names the same key");
            Ok::<_, Error>(())
        })
        .unwrap();
    assert_eq!(
        floor_microseconds(last_instant()),
        at(253_402_300_799, 999_999_000)
    );
    assert_eq!(floor_microseconds(at(-1, 999_999_999)), at(-1, 999_999_000));
    let database = store.database().unwrap();
    if is_postgres(database) {
        assert_eq!(
            stored_type(&store, "natives", "at"),
            "timestamp with time zone"
        );
        let utc = |key: i64| {
            first_row(
                database,
                "SELECT (\"at\" AT TIME ZONE 'UTC')::text, \
                 to_char(\"at\" AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') \
                 FROM natives WHERE \"key\" = $1",
                &[Value::Int(key)],
            )
        };
        assert_eq!(
            utc(1),
            [
                text("1600-01-01 00:00:00.000001"),
                text("1600-01-01T00:00:00.000001Z")
            ]
        );
        assert_eq!(utc(3)[0], text("0001-01-01 00:00:00 BC"), "year 0");
        assert_eq!(utc(5)[1], text("2025-12-17T19:33:20.123456Z"));
    } else {
        assert_eq!(stored_type(&store, "natives", "at"), "integer");
        let row = first_row(
            database,
            "SELECT \"at\", strftime('%Y-%m-%dT%H:%M:%fZ', \"at\" / 1e6, 'unixepoch'), \
             datetime(\"at\" / 1e6, 'unixepoch') FROM natives WHERE \"key\" = 5",
            &[],
        );
        assert_eq!(
            row,
            [
                Value::Int(1_766_000_000_123_456),
                text("2025-12-17T19:33:20.123Z"),
                text("2025-12-17 19:33:20")
            ]
        );
        assert_eq!(
            first_row(
                database,
                "SELECT \"at\" FROM natives WHERE \"key\" = 4",
                &[]
            ),
            [Value::Int(-1_500_000)]
        );
    }
}

/// An instant past 9999 is refused: as a filter's value or a key, given by SQL into a
/// `TimeSpec`, and given by SQL into a `Timestamp` (which SQLite's CHECK refuses and
/// PostgreSQL's `timestamptz` holds, so reading it is `InvalidData` naming the row).
pub fn an_instant_past_9999_is_refused(maker: &dyn Maker) {
    let natives = timestamp_table("natives");
    let spans = timespec_table("spans");
    let moments = Table::new::<Moment>("native_moments")
        .key(&["at"])
        .native_timestamp("at");
    let schema = RecordSchema::builder("past", 1)
        .table(&natives)
        .table(&spans)
        .table(&moments)
        .build()
        .unwrap();
    let store = maker.store(&schema).unwrap();
    let past = "10000-01-01T00:00:00Z";
    let refused = store
        .read(|tx| tx.count(&natives, &Filter::lt("at", past)))
        .unwrap_err();
    assert_refused(&refused, ErrorKind::Usage, &["at cannot be compared"]);
    let refused = store
        .read(|tx| tx.count(&spans, &Filter::lt("at", past)))
        .unwrap_err();
    assert_refused(&refused, ErrorKind::Usage, &["at cannot be compared"]);
    let refused = store
        .read(|tx| tx.get(&moments, &[text(past)]))
        .unwrap_err();
    assert_refused(&refused, ErrorKind::Usage, &["RFC 3339"]);

    let database = store.database().unwrap();
    database
        .write(|tx| {
            tx.execute(
                "INSERT INTO spans (\"key\", \"at\", \"at_nsec\") VALUES (9, 253402300800, 0)",
                &[],
            )
        })
        .unwrap();
    let refused = store
        .read(|tx| tx.get(&spans, &[Value::Int(9)]))
        .unwrap_err();
    assert_refused(
        &refused,
        ErrorKind::InvalidData,
        &[
            "table spans",
            "row keyed 9",
            "column at",
            "0000-01-01T00:00:00Z to 9999-12-31T23:59:59.999999999Z",
        ],
    );
    if is_postgres(database) {
        database
            .write(|tx| {
                tx.execute(
                    "INSERT INTO natives (\"key\", \"at\") VALUES \
                     (9, '9999-12-31 23:59:59.999999+00'::timestamptz + interval '1 microsecond')",
                    &[],
                )
            })
            .unwrap();
        let got = store
            .read(|tx| tx.get(&natives, &[Value::Int(9)]))
            .unwrap_err();
        let found = store
            .read(|tx| tx.find(&natives, &Filter::all(), &Order::by_key(), 9))
            .unwrap_err();
        for refused in [got, found] {
            assert_refused(
                &refused,
                ErrorKind::InvalidData,
                &["table natives", "row keyed 9", "column at"],
            );
        }
    } else {
        let refused = database.write(|tx| {
            tx.execute(
                "INSERT INTO natives (\"key\", \"at\") VALUES (9, 253402300800000000)",
                &[],
            )
        });
        assert!(refused.is_err(), "the CHECK refuses it: {refused:?}");
    }
}

/// On a `Timestamp`, a filter's value finer than the microseconds the column keeps keeps its
/// meaning against the values stored, which a write floored: with `f` the value floored, `lt`
/// and `le` are `<= f`, `gt` and `ge` are `> f`, `eq` matches none, `ne` every row with a value,
/// and `in_list` leaves it out. A value of whole microseconds compares as given.
pub fn a_filter_finer_than_a_timestamp_keeps_its_meaning(maker: &dyn Maker) {
    let floor = at(1_766_000_000, 123_456_000);
    let fine = at(1_766_000_000, 123_456_500);
    let (below, above) = (plus_micros(floor, -1), plus_micros(floor, 1));
    let table = timestamp_table("fine").index_where(&["at"], &Filter::lt("maybe", fine));
    let store = maker.store(&named("fine", 1, &[&table])).unwrap();
    let database = store.database().unwrap();
    assert_eq!(partial_indexes(database, "fine").len(), 1);
    store
        .write(|tx| {
            for (key, maybe) in [
                (1, Some(below)),
                (2, Some(floor)),
                (3, Some(above)),
                (4, None),
            ] {
                tx.insert(
                    &table,
                    &Seen {
                        key,
                        at: floor,
                        maybe,
                    },
                )?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let as_text = |at: Timestamp| Value::from(at.to_string());
    let cases: Vec<(&str, Filter, &[i64])> = vec![
        ("lt finer", Filter::lt("maybe", fine), &[1, 2]),
        ("le finer", Filter::le("maybe", fine), &[1, 2]),
        ("gt finer", Filter::gt("maybe", fine), &[3]),
        ("ge finer", Filter::ge("maybe", fine), &[3]),
        ("eq finer", Filter::eq("maybe", fine), &[]),
        ("ne finer", Filter::ne("maybe", fine), &[1, 2, 3]),
        (
            "lt finer as text",
            Filter::lt("maybe", as_text(fine)),
            &[1, 2],
        ),
        ("ge finer as text", Filter::ge("maybe", as_text(fine)), &[3]),
        (
            "in_list mixed",
            Filter::in_list("maybe", [fine, above]),
            &[3],
        ),
        ("in_list finer only", Filter::in_list("maybe", [fine]), &[]),
        (
            "in_list finer as text",
            Filter::in_list("maybe", [as_text(fine)]),
            &[],
        ),
        ("eq whole", Filter::eq("maybe", floor), &[2]),
        ("ne whole", Filter::ne("maybe", floor), &[1, 3]),
        ("lt whole", Filter::lt("maybe", floor), &[1]),
        ("le whole", Filter::le("maybe", floor), &[1, 2]),
        ("gt whole", Filter::gt("maybe", floor), &[3]),
        ("ge whole", Filter::ge("maybe", floor), &[2, 3]),
        (
            "in_list whole",
            Filter::in_list("maybe", [floor, below]),
            &[1, 2],
        ),
        (
            "not empty",
            Filter::ne("maybe", fine).or(Filter::is_null("maybe")),
            &[1, 2, 3, 4],
        ),
    ];
    store
        .read(|tx| {
            for (name, filter, expected) in &cases {
                let found = tx.find(&table, filter, &Order::by_key(), 9)?;
                assert_eq!(seen_keys(found), *expected, "{name}");
                assert_eq!(tx.count(&table, filter)?, expected.len() as u64, "{name}");
            }
            let asc = tx.find(&table, &Filter::all(), &Order::asc("maybe"), 9)?;
            let ordered = seen_keys(asc);
            assert_eq!(ordered[ordered.len() - 3..], [1, 2, 3]);
            Ok::<_, Error>(())
        })
        .unwrap();
    for refused in [Filter::eq("maybe", 1), Filter::lt("maybe", 0.5)] {
        let refused = store.read(|tx| tx.count(&table, &refused)).unwrap_err();
        assert_refused(
            &refused,
            ErrorKind::Usage,
            &[
                "maybe cannot be compared",
                "give a Timestamp or RFC 3339 text",
            ],
        );
    }
}

/// The store's clock is the database's, an instant both kinds keep as it is: a write of it
/// compares equal to it in either.
pub fn the_store_clock_is_an_instant_both_kinds_keep(maker: &dyn Maker) {
    let spans = timespec_table("clock_spans");
    let natives = timestamp_table("clock_natives");
    let store = maker
        .store(&named("clock", 1, &[&spans, &natives]))
        .unwrap();
    let wall = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64()
    };
    let before = wall();
    let now = store.read(|tx| tx.now()).unwrap();
    let after = wall();
    let seconds = now.seconds() as f64 + f64::from(now.nanoseconds()) / 1e9;
    assert!(
        (before - 10.0..=after + 10.0).contains(&seconds),
        "the database's clock says {now}, the wall {before} to {after}"
    );
    assert_eq!(floor_microseconds(now), now, "the clock keeps microseconds");
    let seen = Seen {
        key: 1,
        at: now,
        maybe: Some(now),
    };
    store
        .write(|tx| {
            tx.insert(&spans, &seen)?;
            tx.insert(&natives, &seen)
        })
        .unwrap();
    let counted = store
        .read(|tx| {
            Ok::<_, Error>([
                tx.count(&spans, &Filter::eq("at", now))?,
                tx.count(&spans, &Filter::gt("at", now))?,
                tx.count(&natives, &Filter::eq("at", now))?,
                tx.count(&natives, &Filter::gt("maybe", now))?,
            ])
        })
        .unwrap();
    assert_eq!(counted, [1, 0, 1, 0]);
}

/// The store's clock is one instant per transaction, the core transaction's own, and a later
/// transaction reads a later one.
pub fn the_store_clock_is_one_instant_per_transaction(maker: &dyn Maker) {
    let table = Table::new::<Stamp>("instant_stamps").key(&["key"]);
    let store = maker.store(&named("instant", 1, &[&table])).unwrap();
    for write in [false, true] {
        let work = |tx: &mut RecordTx<'_>| {
            let first = tx.now()?;
            std::thread::sleep(std::time::Duration::from_millis(20));
            let second = tx.now()?;
            let core = tx.sql(|tx| tx.now())?;
            Ok::<_, Error>((first, second, core))
        };
        let (first, second, core) = if write {
            store.write(work).unwrap()
        } else {
            store.read(work).unwrap()
        };
        assert_eq!(first, second, "two reads 20 ms apart in one transaction");
        let seconds = first.seconds() as f64 + f64::from(first.nanoseconds()) / 1e9;
        assert!((core - seconds).abs() < 1e-6, "{core} against {seconds}");
        std::thread::sleep(std::time::Duration::from_millis(20));
        let later = store.read(|tx| tx.now()).unwrap();
        assert!(nanos(later) > nanos(first), "{later} after {first}");
    }
}

/// A `TimeSpec` is both its columns empty or neither: an empty one is both, and a stored row
/// with only one of them empty is `InvalidData` naming the row.
pub fn an_instant_with_one_of_its_two_columns_empty_is_refused(maker: &dyn Maker) {
    let table = timespec_table("seen_half");
    let store = maker.store(&named("half", 1, &[&table])).unwrap();
    store
        .write(|tx| {
            tx.insert(
                &table,
                &Seen {
                    key: 7,
                    at: at(5, 6),
                    maybe: Some(at(-2, 500_000_000)),
                },
            )?;
            tx.insert(
                &table,
                &Seen {
                    key: 8,
                    at: at(5, 6),
                    maybe: None,
                },
            )
        })
        .unwrap();
    let database = store.database().unwrap();
    assert_eq!(
        first_row(
            database,
            "SELECT \"maybe\", \"maybe_nsec\" FROM seen_half WHERE \"key\" = 8",
            &[]
        ),
        [Value::Null, Value::Null]
    );
    for (emptied, kept) in [
        ("\"maybe_nsec\" = NULL", "\"maybe_nsec\" = 500000000"),
        ("\"maybe\" = NULL", "\"maybe\" = -2"),
    ] {
        database
            .write(|tx| {
                tx.execute(
                    &format!("UPDATE seen_half SET {emptied} WHERE \"key\" = 7"),
                    &[],
                )
            })
            .unwrap();
        let got = store
            .read(|tx| tx.get(&table, &[Value::Int(7)]))
            .unwrap_err();
        let found = store
            .read(|tx| tx.find(&table, &Filter::all(), &Order::by_key(), 9))
            .unwrap_err();
        for refused in [got, found] {
            assert_refused(
                &refused,
                ErrorKind::InvalidData,
                &[
                    "table seen_half",
                    "row keyed 7",
                    "column maybe",
                    "one of its two columns empty",
                ],
            );
        }
        database
            .write(|tx| {
                tx.execute(
                    &format!("UPDATE seen_half SET {kept} WHERE \"key\" = 7"),
                    &[],
                )
            })
            .unwrap();
    }
    let read = store
        .read(|tx| tx.get(&table, &[Value::Int(7)]))
        .unwrap()
        .unwrap();
    assert_eq!(read.row.maybe, Some(at(-2, 500_000_000)));
}

/// `<column>_nsec` is reserved beside every instant column, of either kind: a column of that
/// name, in any letter case, or a name too long to have one, is refused when the table builds.
pub fn a_column_named_as_an_instant_nanoseconds_is_refused(_maker: &dyn Maker) {
    let refused_at_build = |table: &Table<Clash>| {
        RecordSchema::builder("clash", 1)
            .table(table)
            .build()
            .unwrap_err()
    };
    for table in [
        Table::new::<Clash>("clash").key(&["key"]),
        Table::new::<Clash>("clash")
            .key(&["key"])
            .native_timestamp("at"),
    ] {
        assert_refused(
            &refused_at_build(&table),
            ErrorKind::Usage,
            &[
                "table clash",
                "column at keeps its nanoseconds in column at_nsec",
                "at_nsec",
            ],
        );
    }
    let stamps = |table: Table<Stamp>| {
        RecordSchema::builder("clash", 1)
            .table(&table)
            .build()
            .unwrap_err()
    };
    let refused = stamps(Table::new::<Stamp>("clash").key_column("AT_NSEC", ColumnKind::Int));
    assert_refused(&refused, ErrorKind::Usage, &["column at", "AT_NSEC"]);
    let long = "k".repeat(60);
    let refused = stamps(Table::new::<Stamp>("clash").key_column(&long, ColumnKind::TimeSpec));
    assert_refused(&refused, ErrorKind::Usage, &["_nsec"]);
    for (column, said) in [("key", "not an instant"), ("nope", "nope")] {
        let refused = stamps(
            Table::new::<Stamp>("clash")
                .key(&["key"])
                .native_timestamp(column),
        );
        assert_refused(&refused, ErrorKind::Usage, &[said]);
    }
}

/// How an earlier build kept an instant in one column.
#[derive(Clone, Copy, Debug)]
enum Old {
    /// An integer of nanoseconds since 1970-01-01T00:00:00Z.
    Nanos,
    /// A double of Unix seconds.
    Seconds,
}

impl Old {
    fn value(self, at: Timestamp) -> Value {
        match self {
            Old::Nanos => Value::Int(nanos(at)),
            Old::Seconds => {
                Value::Real(at.seconds() as f64 + f64::from(at.nanoseconds() / 1_000) / 1e6)
            }
        }
    }
}

/// The table `table` declares, at version 1 of the schema `schema`, as an earlier build left
/// it: each instant in one column as `old` kept it, holding `rows`.
fn old_table(
    maker: &dyn Maker,
    schema: &str,
    table: &Table<Seen>,
    old: Old,
    rows: &[(i64, Value, Value)],
) {
    drop(maker.store(&named(schema, 1, &[table])).unwrap());
    let database = maker.database().unwrap();
    let name = table_name(table);
    let (int, instant, strict) = match (database.dialect(), old) {
        (coqui_db::Dialect::Postgres, Old::Nanos) => ("BIGINT", "BIGINT", ""),
        (coqui_db::Dialect::Postgres, Old::Seconds) => ("BIGINT", "DOUBLE PRECISION", ""),
        (_, Old::Nanos) => ("INTEGER", "INTEGER", " STRICT"),
        (_, Old::Seconds) => ("INTEGER", "REAL", " STRICT"),
    };
    database
        .write(|tx| {
            tx.batch(&format!("DROP TABLE {name}"))?;
            tx.batch(&format!(
                "CREATE TABLE {name} (\"key\" {int} NOT NULL, \"at\" {instant} NOT NULL, \
                 \"maybe\" {instant}, coqui_db_revision {int} NOT NULL DEFAULT 0, \
                 PRIMARY KEY (\"key\")){strict}"
            ))?;
            for (key, at, maybe) in rows {
                tx.execute(
                    &format!("INSERT INTO {name} (\"key\", \"at\", \"maybe\") VALUES ($1, $2, $3)"),
                    &[Value::Int(*key), at.clone(), maybe.clone()],
                )?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    without_digests(maker);
}

/// The name of the table `table` declares.
fn table_name(table: &Table<Seen>) -> String {
    table.name().to_owned()
}

/// A copy of `table` into its own name, at version 2 of the schema `schema`.
fn copied(schema: &str, from: &Table<Seen>, table: &Table<Seen>) -> RecordSchema {
    RecordSchema::builder(schema, 2)
        .table(table)
        .step(2, Step::copy(from, &table_name(table), Ok))
        .build()
        .unwrap()
}

fn rows_of_seen(store: &Store, table: &Table<Seen>) -> Vec<Seen> {
    store
        .read(|tx| tx.find(table, &Filter::all(), &Order::by_key(), 99))
        .unwrap()
        .into_iter()
        .map(|stored| stored.row)
        .collect()
}

/// A table keeping its instants as an earlier build did, in one column, is not read as either
/// kind: the store refuses it, naming each column, until a copy converts it. On SQLite an
/// integer is refused as a `Timestamp` too, since nothing in its type tells microseconds from
/// nanoseconds.
pub fn an_old_instant_layout_is_schema_lacking_until_a_copy(maker: &dyn Maker) {
    for (old, native) in [
        (Old::Nanos, false),
        (Old::Nanos, true),
        (Old::Seconds, false),
        (Old::Seconds, true),
    ] {
        let name = format!("old_{old:?}_{native}").to_ascii_lowercase();
        let table = if native {
            timestamp_table(&name)
        } else {
            timespec_table(&name)
        };
        let rows = [(1, old.value(at(1_766_000_000, 123_456_000)), Value::Null)];
        old_table(maker, &name, &table, old, &rows);
        let refused = maker.store(&named(&name, 1, &[&table])).unwrap_err();
        assert_refused(
            &refused,
            ErrorKind::SchemaLacking,
            &[
                &format!("column at of table {name}"),
                &format!("column maybe of table {name}"),
                "a copy converts it",
            ],
        );
        let store = maker.store(&copied(&name, &table, &table)).unwrap();
        assert_eq!(
            rows_of_seen(&store, &table),
            [Seen {
                key: 1,
                at: at(1_766_000_000, 123_456_000),
                maybe: None,
            }]
        );
    }
}

/// A copy reads the nanoseconds since 1970 an earlier build kept: exactly into a `TimeSpec`,
/// floored to the microsecond into a `Timestamp` (toward the past, before 1970 too).
pub fn a_copy_converts_nanoseconds_since_1970_into_either_kind(maker: &dyn Maker) {
    let rows = [
        (1, at(1_766_000_000, 123_456_789), None),
        (2, at(-2, 500_000_000), Some(at(-1, 999_999_999))),
        (3, at(0, 1), Some(at(-9_223_372_037, 145_224_192))),
        (4, at(9_223_372_036, 854_775_807), Some(at(0, 0))),
    ];
    let old: Vec<(i64, Value, Value)> = rows
        .iter()
        .map(|(key, at, maybe)| {
            (
                *key,
                Old::Nanos.value(*at),
                maybe.map_or(Value::Null, |maybe| Old::Nanos.value(maybe)),
            )
        })
        .collect();
    for native in [false, true] {
        let name = if native { "ns_natives" } else { "ns_spans" };
        let table = if native {
            timestamp_table(name)
        } else {
            timespec_table(name)
        };
        old_table(maker, name, &table, Old::Nanos, &old);
        let store = maker.store(&copied(name, &table, &table)).unwrap();
        let expected: Vec<Seen> = rows
            .iter()
            .map(|(key, at, maybe)| {
                let kept = |at: Timestamp| if native { floor_microseconds(at) } else { at };
                Seen {
                    key: *key,
                    at: kept(*at),
                    maybe: maybe.map(kept),
                }
            })
            .collect();
        assert_eq!(rows_of_seen(&store, &table), expected, "{name}");
        let database = store.database().unwrap();
        if native {
            assert_eq!(expected[1].maybe, Some(at(-1, 999_999_000)));
        } else {
            assert_eq!(
                first_row(
                    database,
                    "SELECT \"at\", \"at_nsec\", \"maybe\", \"maybe_nsec\" FROM ns_spans \
                     WHERE \"key\" = 2",
                    &[]
                ),
                [
                    Value::Int(-2),
                    Value::Int(500_000_000),
                    Value::Int(-1),
                    Value::Int(999_999_999)
                ]
            );
            assert_eq!(
                first_row(
                    database,
                    "SELECT \"maybe\", \"maybe_nsec\" FROM ns_spans WHERE \"key\" = 1",
                    &[]
                ),
                [Value::Null, Value::Null]
            );
        }
    }
}

/// A copy reads the double of Unix seconds an earlier build kept to its nearest microsecond,
/// the second floored (-1.5 is 1969-12-31T23:59:58.5Z), into either kind; an empty one is
/// empty in both columns of a `TimeSpec`.
pub fn a_copy_converts_unix_seconds_into_either_kind(maker: &dyn Maker) {
    let rows = [
        (1, Value::Real(-1.5), Value::Null, at(-2, 500_000_000), None),
        (
            2,
            Value::Real(10_413_792_000.5),
            Value::Real(-11_676_096_000.0),
            at(year_2300().seconds(), 500_000_000),
            Some(year_1600()),
        ),
        (
            3,
            Value::Real(1_766_000_000.123_456),
            Value::Real(0.000_001),
            at(1_766_000_000, 123_456_000),
            Some(at(0, 1_000)),
        ),
    ];
    let old: Vec<(i64, Value, Value)> = rows
        .iter()
        .map(|(key, at, maybe, _, _)| (*key, at.clone(), maybe.clone()))
        .collect();
    let expected: Vec<Seen> = rows
        .iter()
        .map(|(key, _, _, at, maybe)| Seen {
            key: *key,
            at: *at,
            maybe: *maybe,
        })
        .collect();
    for native in [false, true] {
        let name = if native { "s_natives" } else { "s_spans" };
        let table = if native {
            timestamp_table(name)
        } else {
            timespec_table(name)
        };
        old_table(maker, name, &table, Old::Seconds, &old);
        let store = maker.store(&copied(name, &table, &table)).unwrap();
        assert_eq!(rows_of_seen(&store, &table), expected, "{name}");
        if !native {
            assert_eq!(
                first_row(
                    store.database().unwrap(),
                    "SELECT \"at\", \"at_nsec\", \"maybe\", \"maybe_nsec\" FROM s_spans \
                     WHERE \"key\" = 1",
                    &[]
                ),
                [
                    Value::Int(-2),
                    Value::Int(500_000_000),
                    Value::Null,
                    Value::Null
                ]
            );
        }
    }
}

/// A copy converts a table between the two kinds, each index on an instant carried: into a
/// `Timestamp` floored to the microsecond, and back exactly.
pub fn a_copy_converts_between_the_two_kinds(maker: &dyn Maker) {
    let spans = timespec_table("kinds").index(&["at"]);
    let natives = timestamp_table("kinds").index(&["at"]);
    let rows = [
        Seen {
            key: 1,
            at: at(1_766_000_000, 123_456_789),
            maybe: Some(at(-1, 999_999_999)),
        },
        Seen {
            key: 2,
            at: at(-2, 500_000_000),
            maybe: None,
        },
    ];
    let store = maker.store(&named("kinds", 1, &[&spans])).unwrap();
    store
        .write(|tx| {
            for row in &rows {
                tx.insert(&spans, row)?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    drop(store);
    let floored: Vec<Seen> = rows
        .iter()
        .map(|row| Seen {
            at: floor_microseconds(row.at),
            maybe: row.maybe.map(floor_microseconds),
            ..row.clone()
        })
        .collect();
    let store = maker.store(&copied("kinds", &spans, &natives)).unwrap();
    assert_eq!(rows_of_seen(&store, &natives), floored);
    let database = maker.database().unwrap();
    let [index] = <[String; 1]>::try_from(made_indexes(&database, "kinds")).unwrap();
    assert_eq!(index_columns(&database, &index), ["at"]);
    drop(store);
    let back = RecordSchema::builder("kinds", 3)
        .table(&spans)
        .step(2, Step::copy(&spans, "kinds", Ok))
        .step(3, Step::copy(&natives, "kinds", Ok))
        .build()
        .unwrap();
    let store = maker.store(&back).unwrap();
    assert_eq!(rows_of_seen(&store, &spans), floored);
    let [index] = <[String; 1]>::try_from(made_indexes(&database, "kinds")).unwrap();
    assert_eq!(index_columns(&database, &index), ["at", "at_nsec"]);
}

/// An instant a copy cannot convert is refused naming the table, the row's key, the column and
/// the value, every row kept: a double that is no instant, and one past 9999.
pub fn a_copy_refusing_an_instant_names_its_row_and_value(maker: &dyn Maker) {
    for (native, (key, value, said)) in [false, true].into_iter().zip([
        (5, Value::Real(f64::INFINITY), "inf Unix seconds"),
        (
            6,
            Value::Real(253_402_300_800.0),
            "outside the instants a record keeps",
        ),
    ]) {
        let name = format!("refused_{key}");
        let table = if native {
            timestamp_table(&name)
        } else {
            timespec_table(&name)
        };
        let rows = [
            (1, Value::Real(1_766_000_000.0), Value::Null),
            (key, value, Value::Null),
        ];
        old_table(maker, &name, &table, Old::Seconds, &rows);
        let refused = maker.store(&copied(&name, &table, &table)).unwrap_err();
        assert_refused(
            &refused,
            ErrorKind::InvalidData,
            &[
                &format!("table {name}"),
                &format!("row keyed {key}"),
                "column at",
                said,
            ],
        );
        let database = maker.database().unwrap();
        assert_eq!(
            first_row(&database, &format!("SELECT count(*) FROM {name}"), &[]),
            [Value::Int(2)]
        );
    }
}

fn stamps(nanoseconds: u32) -> Stamps {
    let at = |seconds| at(seconds, nanoseconds);
    Stamps {
        key: 1,
        list: vec![at(1_766_000_001), at(-2)],
        named: [("a".to_owned(), at(1_766_000_003))].into(),
        part: Some(Part {
            layer: "l".to_owned(),
            key: "k".to_owned(),
            at: Some(at(1_766_000_004)),
        }),
        when: When::At {
            at: at(1_766_000_006),
        },
    }
}

/// A nested instant is kept whole, to the nanosecond from 0000 to 9999; flattened, it is a
/// `TimeSpec` of its own.
pub fn a_nested_instant_is_kept_whole_flattened_or_not(maker: &dyn Maker) {
    let table = Table::new::<Stamps>("stamps").key(&["key"]);
    let store = maker.store(&named("stamps", 1, &[&table])).unwrap();
    let mut ends = stamps(123_456_789);
    ends.list
        .extend([first_instant(), last_instant(), year_2300()]);
    ends.named.insert("first".to_owned(), first_instant());
    store.write(|tx| tx.insert(&table, &ends)).unwrap();
    let read = store
        .read(|tx| tx.get(&table, &[Value::Int(1)]))
        .unwrap()
        .unwrap()
        .row;
    assert_eq!(read, ends);

    let mut fine = thing("b", "stream", Some(1), Some("enricher"));
    if let Some(part) = &mut fine.part_of {
        part.at = Some(at(1_766_000_005, 123_456_789));
    }
    let nested = Table::new::<Thing>("nested_things").key(&["id"]);
    let flat = Table::new::<Thing>("flat_things")
        .key(&["id"])
        .flatten("form")
        .flatten("form_live")
        .flatten("part_of");
    let store = maker.store(&named("things", 1, &[&nested, &flat])).unwrap();
    store
        .write(|tx| {
            tx.insert(&nested, &fine)?;
            tx.insert(&flat, &fine)
        })
        .unwrap();
    let read = |table: &Table<Thing>| {
        store
            .read(|tx| tx.get(table, &[text("b")]))
            .unwrap()
            .unwrap()
            .row
    };
    assert_eq!(read(&nested), fine);
    assert_eq!(read(&flat), fine);
    assert_eq!(
        first_row(
            store.database().unwrap(),
            "SELECT part_of_at, part_of_at_nsec FROM flat_things WHERE id = 'b'",
            &[]
        ),
        [Value::Int(1_766_000_005), Value::Int(123_456_789)]
    );
}

/// Plain SQL writes each kind from the database's clock and from parameters, as the API header
/// shows, and the store reads what it wrote.
pub fn plain_sql_writes_both_kinds_from_the_clock_and_from_parameters(maker: &dyn Maker) {
    let spans = timespec_table("plain_spans");
    let natives = timestamp_table("plain_natives");
    let store = maker
        .store(&named("plain", 1, &[&spans, &natives]))
        .unwrap();
    let given = at(-2, 500_000_000);
    let database = store.database().unwrap();
    let (spans_now, natives_now, natives_given) = if is_postgres(database) {
        (
            "floor(extract(epoch FROM statement_timestamp()))::int8, \
             (extract(microseconds FROM statement_timestamp())::int8 % 1000000 * 1000)::int4",
            "statement_timestamp()",
            ("$1::text::timestamptz", text("1969-12-31T23:59:58.5Z")),
        )
    } else {
        (
            "unixepoch(), CAST(round((unixepoch('subsec') - unixepoch()) * 1000) AS INTEGER) \
             * 1000000",
            "CAST(unixepoch('subsec') * 1000000 AS INTEGER)",
            ("$1", Value::Int(-1_500_000)),
        )
    };
    database
        .write(|tx| {
            tx.execute(
                &format!(
                    "INSERT INTO plain_spans (\"key\", \"at\", \"at_nsec\", \"maybe\", \
                     \"maybe_nsec\") VALUES (1, {spans_now}, $1, $2)"
                ),
                &[Value::Int(given.seconds()), Value::Int(500_000_000)],
            )?;
            tx.execute(
                &format!(
                    "INSERT INTO plain_natives (\"key\", \"at\", \"maybe\") \
                     VALUES (1, {natives_now}, {})",
                    natives_given.0
                ),
                std::slice::from_ref(&natives_given.1),
            )
        })
        .unwrap();
    let now = store.read(|tx| tx.now()).unwrap();
    let close = |at: Timestamp| (at.seconds() - now.seconds()).abs() <= 10;
    for table in [&spans, &natives] {
        let read = store
            .read(|tx| tx.get(table, &[Value::Int(1)]))
            .unwrap()
            .unwrap()
            .row;
        assert!(close(read.at), "{} against {now}", read.at);
        assert_eq!(read.maybe, Some(given));
    }
}

/// A table that is not STRICT takes a real number from SQL into an INTEGER column. The store
/// reads it as nothing: not as seconds, which would mix two units in one column.
pub fn a_real_in_an_instant_column_is_refused_outside_a_copy(maker: &dyn Maker) {
    let spans = timespec_table("mixed_spans");
    let natives = timestamp_table("mixed_natives");
    let store = maker
        .store(&named("mixed", 1, &[&spans, &natives]))
        .unwrap();
    maker
        .database()
        .unwrap()
        .write(|tx| {
            tx.batch("DROP TABLE mixed_spans")?;
            tx.batch(
                "CREATE TABLE mixed_spans (\"key\" INTEGER NOT NULL, \"at\" INTEGER NOT NULL, \
                 \"at_nsec\" INTEGER NOT NULL, \"maybe\" INTEGER, \"maybe_nsec\" INTEGER, \
                 coqui_db_revision INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (\"key\"))",
            )?;
            tx.execute(
                "INSERT INTO mixed_spans (\"key\", \"at\", \"at_nsec\", \"maybe\", \"maybe_nsec\") \
                 VALUES (7, 1766000000, 5, 2.25, 0)",
                &[],
            )?;
            tx.batch("DROP TABLE mixed_natives")?;
            tx.batch(
                "CREATE TABLE mixed_natives (\"key\" INTEGER NOT NULL, \"at\" INTEGER NOT NULL, \
                 \"maybe\" INTEGER, coqui_db_revision INTEGER NOT NULL DEFAULT 0, \
                 PRIMARY KEY (\"key\"))",
            )?;
            tx.execute(
                "INSERT INTO mixed_natives (\"key\", \"at\", \"maybe\") VALUES (7, 1, 2.25)",
                &[],
            )?;
            Ok::<_, Error>(())
        })
        .unwrap();
    for table in [&spans, &natives] {
        let got = store
            .read(|tx| tx.get(table, &[Value::Int(7)]))
            .unwrap_err();
        let found = store
            .read(|tx| tx.find(table, &Filter::all(), &Order::by_key(), 10))
            .unwrap_err();
        for refused in [got, found] {
            assert_refused(
                &refused,
                ErrorKind::InvalidData,
                &[
                    &format!("table {}", table_name(table)),
                    "row keyed 7",
                    "column maybe",
                    "2.25",
                ],
            );
        }
    }
}

/// On SQLite a table holding an instant column must be STRICT: an adopted one that is not is
/// SchemaLacking, naming it, until a copy into its own name remakes it, after which SQL can no
/// longer write a real number there.
pub fn a_table_not_strict_holding_an_instant_is_schema_lacking_until_a_copy(maker: &dyn Maker) {
    let table = timespec_table("seen_loose");
    let database = maker.database().unwrap();
    database
        .write(|tx| {
            tx.batch(
                "CREATE TABLE seen_loose (\"key\" INTEGER NOT NULL, \"at\" INTEGER NOT NULL, \
                 \"maybe\" INTEGER, PRIMARY KEY (\"key\"))",
            )?;
            tx.execute(
                "INSERT INTO seen_loose (\"key\", \"at\") VALUES (1, 1766000000123456789)",
                &[],
            )?;
            // What plain SQL can still do to such a table: a real number in an INTEGER column.
            tx.execute(
                "INSERT INTO seen_loose (\"key\", \"at\") VALUES (2, 2.25)",
                &[],
            )?;
            Ok::<_, Error>(())
        })
        .unwrap();
    let adopted = RecordSchema::builder("loose", 1)
        .table(&table)
        .existing(1, &["seen_loose"])
        .build()
        .unwrap();
    let refused = maker.store(&adopted).unwrap_err();
    assert_refused(
        &refused,
        ErrorKind::SchemaLacking,
        &[
            "table seen_loose is not STRICT",
            "(at, maybe)",
            "a copy converts it",
        ],
    );

    let copied = RecordSchema::builder("loose", 2)
        .table(&table)
        .existing(1, &["seen_loose"])
        .step(2, Step::copy(&table, "seen_loose", Ok))
        .build()
        .unwrap();
    let store = maker.store(&copied).unwrap();
    assert_eq!(
        rows_of_seen(&store, &table),
        [
            Seen {
                key: 1,
                at: at(1_766_000_000, 123_456_789),
                maybe: None,
            },
            // The copy reads a real number as the Unix seconds an older layout kept.
            Seen {
                key: 2,
                at: at(2, 250_000_000),
                maybe: None,
            },
        ]
    );
    let probe = store
        .database()
        .unwrap()
        .write(|tx| tx.execute("UPDATE seen_loose SET \"at\" = 2.25 WHERE \"key\" = 1", &[]));
    assert!(
        probe.is_err(),
        "a STRICT table takes no real number: {probe:?}"
    );
    drop(store);
    drop(maker.store(&copied).unwrap());
}

/// SQLite keeps a `Timestamp` as an INTEGER, as an earlier build kept nanoseconds, so the type
/// alone cannot tell them apart: an INTEGER is adopted as microseconds only with the range check
/// this crate declares on one, and a copy reads one without it as nanoseconds.
pub fn an_integer_is_read_as_microseconds_only_with_its_range_check(maker: &dyn Maker) {
    let plain = timestamp_table("seen_plain");
    let checked = timestamp_table("seen_checked");
    let database = maker.database().unwrap();
    let check = |column: &str| {
        format!("CHECK (\"{column}\" BETWEEN -62167219200000000 AND 253402300799999999)")
    };
    database
        .write(|tx| {
            tx.batch(
                "CREATE TABLE seen_plain (\"key\" INTEGER NOT NULL, \"at\" INTEGER NOT NULL, \
                 \"maybe\" INTEGER, coqui_db_revision INTEGER NOT NULL DEFAULT 0, \
                 PRIMARY KEY (\"key\")) STRICT",
            )?;
            tx.execute(
                "INSERT INTO seen_plain (\"key\", \"at\") VALUES (1, 1766000000123456789)",
                &[],
            )?;
            tx.batch(&format!(
                "CREATE TABLE seen_checked (\"key\" INTEGER NOT NULL, \"at\" INTEGER NOT NULL {}, \
                 \"maybe\" INTEGER {}, coqui_db_revision INTEGER NOT NULL DEFAULT 0, \
                 PRIMARY KEY (\"key\")) STRICT",
                check("at"),
                check("maybe")
            ))?;
            tx.execute(
                "INSERT INTO seen_checked (\"key\", \"at\") VALUES (1, 1766000000123456)",
                &[],
            )?;
            Ok::<_, Error>(())
        })
        .unwrap();
    let adopted = |table: &Table<Seen>, version: i64| {
        let name = table_name(table);
        let schema = RecordSchema::builder(&name, version)
            .table(table)
            .existing(1, &[&name]);
        if version == 1 {
            schema.build().unwrap()
        } else {
            schema
                .step(2, Step::copy(table, &name, Ok))
                .build()
                .unwrap()
        }
    };
    let refused = maker.store(&adopted(&plain, 1)).unwrap_err();
    assert_refused(
        &refused,
        ErrorKind::SchemaLacking,
        &[
            "column at of table seen_plain",
            "may be the nanoseconds since 1970",
            "a copy converts it",
        ],
    );
    let store = maker.store(&adopted(&plain, 2)).unwrap();
    assert_eq!(
        rows_of_seen(&store, &plain),
        [Seen {
            key: 1,
            at: at(1_766_000_000, 123_456_000),
            maybe: None,
        }]
    );
    drop(store);
    let store = maker.store(&adopted(&checked, 1)).unwrap();
    assert_eq!(
        rows_of_seen(&store, &checked),
        [Seen {
            key: 1,
            at: at(1_766_000_000, 123_456_000),
            maybe: None,
        }]
    );
}

/// `add_column` of an instant adds a `TimeSpec`'s two columns, or a `Timestamp`'s one of the
/// store's type, the rows already there empty in each.
pub fn add_column_adds_each_column_of_an_instant(maker: &dyn Maker) {
    for native in [false, true] {
        let name = if native {
            "added_natives"
        } else {
            "added_spans"
        };
        let before = Table::new::<Stamp>(name).key(&["key"]);
        let before = if native {
            before.native_timestamp("at")
        } else {
            before
        };
        let store = maker.store(&named(name, 1, &[&before])).unwrap();
        store
            .write(|tx| {
                tx.insert(
                    &before,
                    &Stamp {
                        key: 1,
                        at: at(-2, 500_000_000),
                    },
                )
            })
            .unwrap();
        drop(store);
        let after = if native {
            timestamp_table(name)
        } else {
            timespec_table(name)
        };
        let schema = RecordSchema::builder(name, 2)
            .table(&after)
            .step(2, Step::add_column(name, "maybe"))
            .build()
            .unwrap();
        let store = maker.store(&schema).unwrap();
        store
            .write(|tx| {
                tx.insert(
                    &after,
                    &Seen {
                        key: 2,
                        at: at(0, 0),
                        maybe: Some(at(-1, 999_999_000)),
                    },
                )
            })
            .unwrap();
        assert_eq!(
            rows_of_seen(&store, &after),
            [
                Seen {
                    key: 1,
                    at: at(-2, 500_000_000),
                    maybe: None,
                },
                Seen {
                    key: 2,
                    at: at(0, 0),
                    maybe: Some(at(-1, 999_999_000)),
                },
            ]
        );
        let database = store.database().unwrap();
        if native {
            let kind = stored_type(&store, name, "maybe");
            assert!(
                ["integer", "timestamp with time zone"].contains(&kind.as_str()),
                "maybe is {kind}"
            );
        } else {
            assert_eq!(
                first_row(
                    database,
                    "SELECT \"maybe\", \"maybe_nsec\" FROM added_spans WHERE \"key\" = 2",
                    &[]
                ),
                [Value::Int(-1), Value::Int(999_999_000)]
            );
        }
        drop(store);
        // The store opens the stepped table again as made.
        drop(maker.store(&schema).unwrap());
    }
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Held {
    pub key: String,
    pub at: Timestamp,
    pub maybe: Option<Timestamp>,
    pub tags: Vec<String>,
}

/// A text key that must not reach a log: a refusal shows it by its length only.
const SECRET_KEY: &str = "tok-0123456789-secret";

/// `refused` is `InvalidData` naming its row by the length of [`SECRET_KEY`], whose whole text
/// `Error::row_key` gives and neither `Display` nor `Debug` shows.
fn assert_names_the_secret_row(refused: &Error, parts: &[&str]) {
    let shown = format!("row keyed <text of {} bytes>", SECRET_KEY.len());
    let mut parts = parts.to_vec();
    parts.push(&shown);
    assert_refused(refused, ErrorKind::InvalidData, &parts);
    assert_eq!(
        refused.row_key(),
        Some(&[text(SECRET_KEY)][..]),
        "{refused}"
    );
    for said in [refused.to_string(), format!("{refused:?}")] {
        assert!(!said.contains(SECRET_KEY), "{said}");
    }
}

fn held(maker: &dyn Maker, schema: &str, table: &Table<Held>) -> Store {
    let store = maker.store(&named(schema, 1, &[table])).unwrap();
    store
        .write(|tx| {
            tx.insert(
                table,
                &Held {
                    key: SECRET_KEY.to_owned(),
                    at: at(5, 6),
                    maybe: Some(at(-2, 500_000_000)),
                    tags: vec!["a".to_owned()],
                },
            )
        })
        .unwrap();
    store
}

/// A refusal that names a stored row carries the row's whole key, which `Error::row_key` gives:
/// a stored row that does not read (an instant out of range, a `TimeSpec` half empty, a nested
/// field that is no value) and a row a copy refuses (an instant it cannot convert, a converter's
/// refusal, a converted record the new table cannot hold). The message shows a text key by its
/// length only, and `Debug` does not show it either.
pub fn a_refusal_naming_a_row_carries_its_whole_key(maker: &dyn Maker) {
    let spans = Table::new::<Held>("held_spans").key(&["key"]);
    let store = held(maker, "held", &spans);
    let database = maker.database().unwrap();
    for (broken, kept, said) in [
        (
            "\"at\" = 253402300800",
            "\"at\" = 5",
            "outside the instants a record keeps",
        ),
        (
            "\"maybe_nsec\" = NULL",
            "\"maybe_nsec\" = 500000000",
            "one of its two columns empty",
        ),
    ] {
        database
            .write(|tx| tx.execute(&format!("UPDATE held_spans SET {broken}"), &[]))
            .unwrap();
        let got = store
            .read(|tx| tx.get(&spans, &[text(SECRET_KEY)]))
            .unwrap_err();
        let found = store
            .read(|tx| tx.find(&spans, &Filter::all(), &Order::by_key(), 9))
            .unwrap_err();
        for refused in [got, found] {
            assert_names_the_secret_row(&refused, &["table held_spans", said]);
        }
        database
            .write(|tx| tx.execute(&format!("UPDATE held_spans SET {kept}"), &[]))
            .unwrap();
    }
    database
        .write(|tx| {
            tx.execute(
                "UPDATE held_spans SET \"tags\" = $1",
                &[Value::Bytes(vec![0xff, 0xff, 0xff])],
            )
        })
        .unwrap();
    let refused = store
        .read(|tx| tx.get(&spans, &[text(SECRET_KEY)]))
        .unwrap_err();
    assert_names_the_secret_row(&refused, &["table held_spans"]);
    drop(store);

    if is_postgres(&database) {
        let natives = Table::new::<Held>("held_natives")
            .key(&["key"])
            .native_timestamp("at")
            .native_timestamp("maybe");
        let store = held(maker, "held_native", &natives);
        database
            .write(|tx| {
                tx.execute(
                    "UPDATE held_natives SET \"at\" = \
                     '9999-12-31 23:59:59.999999+00'::timestamptz + interval '1 microsecond'",
                    &[],
                )
            })
            .unwrap();
        let refused = store
            .read(|tx| tx.get(&natives, &[text(SECRET_KEY)]))
            .unwrap_err();
        assert_names_the_secret_row(&refused, &["table held_natives", "column at"]);
    }

    for (name, said) in [
        ("held_refused", "a record"),
        ("held_unfit", "a record is a map of its fields"),
    ] {
        let copies = Table::new::<Held>(name).key(&["key"]);
        drop(held(maker, name, &copies));
        let step = if name == "held_refused" {
            Step::copy(&copies, name, |_| Err(MapError::bad_value("a record")))
        } else {
            Step::copy(&copies, name, |_| Ok(guatiao::Value::null()))
        };
        let schema = RecordSchema::builder(name, 2)
            .table(&copies)
            .step(2, step)
            .build()
            .unwrap();
        let refused = maker.store(&schema).unwrap_err();
        assert_names_the_secret_row(&refused, &[&format!("copying table {name}"), said]);
    }

    // An earlier layout: Unix seconds in one column, which a copy reads.
    let old = Table::new::<Held>("held_old").key(&["key"]);
    drop(maker.store(&named("held_old", 1, &[&old])).unwrap());
    let (real, strict) = if is_postgres(&database) {
        ("DOUBLE PRECISION", "")
    } else {
        ("REAL", " STRICT")
    };
    let bytes = if is_postgres(&database) {
        "BYTEA"
    } else {
        "BLOB"
    };
    database
        .write(|tx| {
            tx.batch("DROP TABLE held_old")?;
            tx.batch(&format!(
                "CREATE TABLE held_old (\"key\" TEXT NOT NULL, \"at\" {real} NOT NULL, \
                 \"maybe\" {real}, \"tags\" {bytes} NOT NULL, \
                 coqui_db_revision INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (\"key\")){strict}"
            ))?;
            tx.execute(
                "INSERT INTO held_old (\"key\", \"at\", \"tags\") VALUES ($1, $2, $3)",
                &[
                    text(SECRET_KEY),
                    Value::Real(f64::INFINITY),
                    Value::Bytes(vec![0xff]),
                ],
            )
        })
        .unwrap();
    let refused = maker
        .store(
            &RecordSchema::builder("held_old", 2)
                .table(&old)
                .step(2, Step::copy(&old, "held_old", Ok))
                .build()
                .unwrap(),
        )
        .unwrap_err();
    assert_names_the_secret_row(&refused, &["table held_old", "column at", "inf"]);
}
