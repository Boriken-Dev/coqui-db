//! The record suite, written once over a [`Maker`] of stores and run on every store kind.

use std::collections::BTreeMap;

use coqui_db::records::{
    Assigned, ColumnKind, Filter, Order, REVISION, RecordSchema, RecordTx, Retire, Step, Store,
    Stored, Table,
};
use coqui_db::{Error, ErrorKind, Settings, Text, Value};
use guatiao::schema::SchemaRef;
use guatiao::{FromValue, List, Map, MapError, Schema, Timestamp, ToValue};

/// What opens a store, again and again, at one place: each instance of the suite has one.
pub trait Maker {
    /// The store at this maker's place, brought up to `schema`.
    fn store(&self, schema: &RecordSchema) -> coqui_db::Result<Store>;
    /// The database at this maker's place, for SQL beside the store.
    fn database(&self) -> coqui_db::Result<coqui_db::Database>;
}

impl Maker for super::Fixture {
    fn store(&self, schema: &RecordSchema) -> coqui_db::Result<Store> {
        Store::open(self.location.clone(), schema, Settings::default())
    }
    fn database(&self) -> coqui_db::Result<coqui_db::Database> {
        coqui_db::Database::builder(self.location.clone()).open()
    }
}

fn schema_of<T>(version: i64, tables: &[&Table<T>]) -> RecordSchema {
    tables
        .iter()
        .fold(RecordSchema::builder("test", version), |schema, table| {
            schema.table(*table)
        })
        .build()
        .expect("the record schema builds")
}

fn text(value: &str) -> Value {
    Value::from(value)
}

fn at(seconds: i64, nanoseconds: u32) -> Timestamp {
    Timestamp::from_unix(seconds, nanoseconds).expect("an instant")
}

/// A record with a field of every column kind, and each again as optional.
#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Every {
    pub key: String,
    pub int: i64,
    pub real: f64,
    pub text: String,
    pub bytes: guatiao::Bytes,
    pub flag: bool,
    pub at: Timestamp,
    pub maybe_int: Option<i64>,
    pub maybe_real: Option<f64>,
    pub maybe_text: Option<String>,
    pub maybe_bytes: Option<guatiao::Bytes>,
    pub maybe_flag: Option<bool>,
    pub maybe_at: Option<Timestamp>,
}

fn every_table() -> Table<Every> {
    Table::new::<Every>("every").key(&["key"])
}

pub fn every_column_type_round_trips(maker: &dyn Maker) {
    let table = every_table();
    let kinds: Vec<(ColumnKind, bool)> = table
        .columns()
        .iter()
        .map(|column| (column.kind(), column.is_nullable()))
        .collect();
    use ColumnKind::*;
    assert_eq!(
        kinds,
        vec![
            (Text, false),
            (Int, false),
            (Real, false),
            (Text, false),
            (Bytes, false),
            (Bool, false),
            (Timestamp, false),
            (Int, true),
            (Real, true),
            (Text, true),
            (Bytes, true),
            (Bool, true),
            (Timestamp, true),
        ]
    );
    let store = maker
        .store(&schema_of(1, &[&table]))
        .expect("the store opens");
    let full = Every {
        key: "full".to_owned(),
        int: i64::MIN,
        real: -1.5e300,
        text: "it's \"quoted\" and ünïcode".to_owned(),
        bytes: guatiao::Bytes(vec![0, 1, 254, 255]),
        flag: true,
        at: at(1_766_000_000, 250_000_000),
        maybe_int: Some(i64::MAX),
        maybe_real: Some(0.125),
        maybe_text: Some(String::new()),
        maybe_bytes: Some(guatiao::Bytes(Vec::new())),
        maybe_flag: Some(false),
        maybe_at: Some(at(-86_400, 1_000)),
    };
    let empty = Every {
        key: "empty".to_owned(),
        int: 0,
        real: 0.5,
        text: String::new(),
        bytes: guatiao::Bytes(vec![7]),
        flag: false,
        at: at(0, 0),
        maybe_int: None,
        maybe_real: None,
        maybe_text: None,
        maybe_bytes: None,
        maybe_flag: None,
        maybe_at: None,
    };
    let first = store
        .write(|tx| {
            let revision = tx.insert(&table, &full)?;
            assert_eq!(
                tx.insert(&table, &empty)?,
                revision,
                "one revision a transaction"
            );
            Ok::<_, Error>(revision)
        })
        .unwrap();
    let read = |key: &str| {
        store
            .read(|tx| tx.get(&table, &[text(key)]))
            .unwrap()
            .expect("the row is there")
    };
    let got = read("full");
    assert_eq!(got.row, full);
    assert_eq!(got.key, vec![text("full")]);
    assert_eq!(got.revision, first);
    assert_eq!(read("empty").row, empty);
    // A timestamp is a whole number of nanoseconds since 1970 in its column, so the database
    // compares it exactly.
    let raw = store
        .database()
        .unwrap()
        .read_one(
            "SELECT \"at\", \"maybe_at\", \"flag\" FROM every WHERE \"key\" = 'full'",
            &[],
        )
        .unwrap();
    assert_eq!(raw[0].get(0), Some(&Value::Int(1_766_000_000_250_000_000)));
    assert_eq!(raw[0].get(1), Some(&Value::Int(-86_399_999_999_000)));
    assert_eq!(raw[0].get(2), Some(&Value::Int(1)));
    for (column, kinds) in [
        ("at", ["integer", "bigint"]),
        ("int", ["integer", "bigint"]),
        ("bytes", ["blob", "bytea"]),
    ] {
        let kind = stored_type(&store, "every", column);
        assert!(kinds.contains(&kind.as_str()), "{column} is {kind}");
    }

    let changed = Every {
        int: 42,
        maybe_text: None,
        maybe_at: Some(at(1_766_000_001, 999_999_000)),
        ..full.clone()
    };
    let second = store.write(|tx| tx.put(&table, &changed)).unwrap();
    assert!(second > first);
    let got = read("full");
    assert_eq!(got.row, changed);
    assert_eq!(got.revision, second);

    let conflict = store.write(|tx| tx.insert(&table, &changed)).unwrap_err();
    assert_eq!(conflict.kind(), ErrorKind::Conflict);

    assert!(
        store
            .write(|tx| tx.delete(&table, &[text("full")]))
            .unwrap()
    );
    assert!(
        !store
            .write(|tx| tx.delete(&table, &[text("full")]))
            .unwrap()
    );
    assert_eq!(
        store.read(|tx| tx.get(&table, &[text("full")])).unwrap(),
        None
    );
    let refused = store.read(|tx| tx.put(&table, &changed)).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Stamp {
    pub key: i64,
    pub at: Timestamp,
}

/// The first instant a timestamp column holds: `i64::MIN` nanoseconds since 1970.
fn first_instant() -> Timestamp {
    at(-9_223_372_037, 145_224_192)
}

/// The last instant a timestamp column holds: `i64::MAX` nanoseconds since 1970.
fn last_instant() -> Timestamp {
    at(9_223_372_036, 854_775_807)
}

/// The nanoseconds since 1970 a timestamp column holds for `at`.
fn nanos(at: Timestamp) -> i64 {
    let whole = i128::from(at.seconds()) * 1_000_000_000 + i128::from(at.nanoseconds());
    i64::try_from(whole).expect("an instant a timestamp column holds")
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Moment {
    pub at: Timestamp,
    pub note: String,
}

/// An instant reads back exactly, to the nanosecond, the same on every store: in its column, as
/// a key field of the record, and as a key column beside it.
pub fn a_timestamp_is_kept_to_the_nanosecond_in_a_column_and_a_key(maker: &dyn Maker) {
    let stamps = Table::new::<Stamp>("stamps").key(&["key"]);
    let moments = Table::new::<Moment>("moments").key(&["at"]);
    let beside = Table::new::<Stamp>("stamps_by_instant").key_column("seen", ColumnKind::Timestamp);
    let schema = RecordSchema::builder("instants", 1)
        .table(&stamps)
        .table(&moments)
        .table(&beside)
        .build()
        .expect("a timestamp may key a table");
    let store = maker.store(&schema).unwrap();
    let cases = [
        at(1_766_000_000, 123_456_789),
        at(1_766_000_000, 999_999_999),
        at(1_766_000_000, 1),
        at(-1, 999_999_999),
        at(0, 0),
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
                tx.insert_at(&beside, &[Value::Int(nanos(written))], &stamp)?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    store
        .read(|tx| {
            for (key, written) in (0..).zip(cases) {
                let read = tx.get(&stamps, &[Value::Int(key)])?.unwrap();
                assert_eq!(read.row.at, written, "column");
                let read = tx.get(&moments, &[Value::Int(nanos(written))])?.unwrap();
                assert_eq!(read.row.at, written, "key field");
                assert_eq!(read.key, [Value::Int(nanos(written))]);
                let read = tx.get(&beside, &[Value::Int(nanos(written))])?.unwrap();
                assert_eq!(read.row, Stamp { key, at: written }, "key column");
                assert_eq!(read.key, [Value::Int(nanos(written))]);
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let raw = store
        .database()
        .unwrap()
        .read_one("SELECT \"at\" FROM stamps WHERE \"key\" = 0", &[])
        .unwrap();
    assert_eq!(raw[0].get(0), Some(&Value::Int(1_766_000_000_123_456_789)));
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
    }
    let refused = store
        .read(|tx| tx.get(&moments, &[text("2026-12-20T00:00:00Z")]))
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
    assert!(refused.to_string().contains("nanoseconds"), "{refused}");
}

/// Instants that differ by nanoseconds compare and sort by them, given as nanoseconds or as an
/// RFC 3339 date-time.
pub fn filters_and_orders_compare_instants_by_their_nanoseconds(maker: &dyn Maker) {
    let table = Table::new::<Stamp>("close_stamps").key(&["key"]);
    let store = maker.store(&named("close", 1, &[&table])).unwrap();
    let base = 1_766_000_000;
    let rows = [
        (1, at(base, 3)),
        (2, at(base, 1)),
        (3, at(base, 2)),
        (4, at(base - 1, 999_999_999)),
        (5, at(base, 1_000)),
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
        ("eq", Filter::eq("at", nanos(at(base, 1))), &[2]),
        ("gt", Filter::gt("at", nanos(at(base, 1))), &[1, 3, 5]),
        (
            "lt as text",
            Filter::lt("at", as_text(at(base, 2))),
            &[2, 4],
        ),
        ("le as text", Filter::le("at", as_text(at(base, 0))), &[4]),
        (
            "in_list",
            Filter::in_list("at", [nanos(at(base, 3)), nanos(at(base, 1_000))]),
            &[1, 5],
        ),
        (
            "in_list as text",
            Filter::in_list(
                "at",
                [as_text(at(base, 2)), as_text(at(base - 1, 999_999_999))],
            ),
            &[3, 4],
        ),
        ("ne", Filter::ne("at", as_text(at(base, 3))), &[2, 3, 4, 5]),
    ];
    let keys =
        |rows: Vec<Stored<Stamp>>| rows.into_iter().map(|row| row.row.key).collect::<Vec<_>>();
    store
        .read(|tx| {
            for (name, filter, expected) in &cases {
                let found = tx.find(&table, filter, &Order::by_key(), 9)?;
                assert_eq!(keys(found), *expected, "{name}");
            }
            let asc = tx.find(&table, &Filter::all(), &Order::asc("at"), 9)?;
            assert_eq!(keys(asc), [4, 2, 3, 1, 5]);
            let desc = tx.find(&table, &Filter::all(), &Order::desc("at"), 9)?;
            assert_eq!(keys(desc), [5, 1, 3, 2, 4]);
            Ok::<_, Error>(())
        })
        .unwrap();
}

/// The store's clock is the database's, in the nanoseconds a timestamp column holds.
pub fn the_store_clock_is_nanoseconds_since_1970(maker: &dyn Maker) {
    let table = Table::new::<Stamp>("clock_stamps").key(&["key"]);
    let store = maker.store(&named("clock", 1, &[&table])).unwrap();
    let wall = || {
        let since = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap();
        i64::try_from(since.as_nanos()).unwrap()
    };
    let before = wall();
    let instant = store.read(|tx| tx.now()).unwrap();
    let after = wall();
    let now = instant.seconds() * 1_000_000_000 + i64::from(instant.nanoseconds());
    let leeway = 10_000_000_000;
    assert!(
        (before - leeway..=after + leeway).contains(&now),
        "the database's clock says {now}, the wall {before} to {after}"
    );
    store
        .write(|tx| {
            tx.insert(
                &table,
                &Stamp {
                    key: 1,
                    at: instant,
                },
            )
        })
        .unwrap();
    let counted = store
        .read(|tx| {
            Ok::<_, Error>((
                tx.count(&table, &Filter::eq("at", now))?,
                tx.count(&table, &Filter::gt("at", now))?,
            ))
        })
        .unwrap();
    assert_eq!(counted, (1, 0));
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

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Seen {
    pub key: i64,
    pub at: Timestamp,
    pub maybe: Option<Timestamp>,
}

/// Unix seconds as a double, as a build that kept a timestamp so wrote it: truncated to its
/// microsecond.
fn unix_seconds(at: Timestamp) -> f64 {
    at.seconds() as f64 + f64::from(at.nanoseconds() / 1000) / 1e6
}

/// The table `name` of `Seen` as a build that kept a timestamp as Unix seconds in a double left
/// it, at version 1 of the schema `schema`, holding `rows`.
fn seconds_table(
    maker: &dyn Maker,
    schema: &str,
    name: &str,
    rows: &[(i64, Timestamp, Option<Timestamp>)],
) -> Table<Seen> {
    let table = Table::new::<Seen>(name).key(&["key"]);
    drop(maker.store(&named(schema, 1, &[&table])).unwrap());
    let database = maker.database().unwrap();
    let (int, real, strict) = match database.dialect() {
        coqui_db::Dialect::Postgres => ("BIGINT", "DOUBLE PRECISION", ""),
        _ => ("INTEGER", "REAL", " STRICT"),
    };
    database
        .write(|tx| {
            tx.batch(&format!("DROP TABLE {name}"))?;
            tx.batch(&format!(
                "CREATE TABLE {name} (\"key\" {int} NOT NULL, \"at\" {real} NOT NULL, \
                 \"maybe\" {real}, coqui_db_revision {int} NOT NULL DEFAULT 0, \
                 PRIMARY KEY (\"key\")){strict}"
            ))?;
            for (key, at, maybe) in rows {
                tx.execute(
                    &format!("INSERT INTO {name} (\"key\", \"at\", \"maybe\") VALUES ($1, $2, $3)"),
                    &[
                        Value::Int(*key),
                        Value::Real(unix_seconds(*at)),
                        Value::from(maybe.map(unix_seconds)),
                    ],
                )?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    table
}

/// A table whose timestamp column holds Unix seconds is not read as nanoseconds: the store
/// refuses it, naming the column, until a copy converts it.
pub fn a_timestamp_column_of_unix_seconds_is_schema_lacking_without_a_copy(maker: &dyn Maker) {
    let table = seconds_table(
        maker,
        "seconds_kept",
        "seen_seconds",
        &[(1, at(1_766_000_000, 123_456_000), None)],
    );
    let refused = maker
        .store(&named("seconds_kept", 1, &[&table]))
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::SchemaLacking, "{refused}");
    let said = refused.to_string();
    assert!(said.contains("column at of table seen_seconds"), "{said}");
    assert!(
        said.contains("column maybe of table seen_seconds"),
        "{said}"
    );
}

/// A copy from a table whose timestamp columns hold Unix seconds, declared as the table is now,
/// converts each to the microsecond it held; one the new column cannot hold refuses the copy,
/// every row kept.
pub fn a_copy_converts_a_timestamp_column_of_unix_seconds_to_its_microsecond(maker: &dyn Maker) {
    let largest = (1_i64 << 33) - 1;
    let rows = [
        (1, at(1_766_000_000, 123_456_000), None),
        (2, at(-2, 999_999_000), Some(at(0, 1_000))),
        (3, at(largest, 999_999_000), Some(at(-largest, 1_000))),
        (4, at(0, 0), Some(at(1_766_000_000, 999_999_000))),
    ];
    let table = seconds_table(maker, "seconds_copied", "seen_copied", &rows);
    let schema = RecordSchema::builder("seconds_copied", 2)
        .table(&table)
        .step(2, Step::copy(&table, "seen_copied", Ok))
        .build()
        .unwrap();
    let store = maker.store(&schema).unwrap();
    store
        .read(|tx| {
            for (key, at, maybe) in rows {
                let read = tx.get(&table, &[Value::Int(key)])?.unwrap().row;
                assert_eq!(read, Seen { key, at, maybe });
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let raw = store
        .database()
        .unwrap()
        .read_one("SELECT \"at\" FROM seen_copied WHERE \"key\" = 1", &[])
        .unwrap();
    assert_eq!(raw[0].get(0), Some(&Value::Int(1_766_000_000_123_456_000)));
    let kind = stored_type(&store, "seen_copied", "at");
    assert!(
        ["integer", "bigint"].contains(&kind.as_str()),
        "at is {kind}"
    );
    drop(store);

    // The year 2300, which a double of seconds held and nanoseconds of 64 bits do not.
    let late = seconds_table(
        maker,
        "seconds_late",
        "seen_late",
        &[
            (1, at(0, 0), None),
            (2, at(10_413_792_000, 500_000_000), None),
        ],
    );
    let schema = RecordSchema::builder("seconds_late", 2)
        .table(&late)
        .step(2, Step::copy(&late, "seen_late", Ok))
        .build()
        .unwrap();
    let refused = maker.store(&schema).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::InvalidData, "{refused}");
    assert!(
        refused
            .to_string()
            .contains("1677-09-21T00:12:43.145224192Z"),
        "{refused}"
    );
    let database = maker.database().unwrap();
    let kept = database
        .read_one("SELECT count(*) FROM seen_late", &[])
        .unwrap();
    assert_eq!(kept[0].get(0), Some(&Value::Int(2)));
    let kind = database
        .read_one(
            match database.dialect() {
                coqui_db::Dialect::Postgres => {
                    "SELECT data_type::text FROM information_schema.columns \
                     WHERE table_schema = current_schema() AND table_name = 'seen_late' \
                     AND column_name = 'at'"
                }
                _ => "SELECT type FROM pragma_table_info('seen_late') WHERE name = 'at'",
            },
            &[],
        )
        .unwrap()[0]
        .text(0)
        .unwrap()
        .to_ascii_lowercase();
    assert!(
        ["real", "double precision"].contains(&kind.as_str()),
        "at is {kind}"
    );
}

/// A table that is not STRICT takes a real number from SQL into its INTEGER timestamp column.
/// Outside a copy the store reads it as nothing: not as seconds, which would mix two units in
/// one column.
pub fn a_real_in_a_timestamp_column_is_refused_outside_a_copy(maker: &dyn Maker) {
    let table = Table::new::<Seen>("seen_mixed").key(&["key"]);
    let store = maker.store(&named("mixed", 1, &[&table])).unwrap();
    maker
        .database()
        .unwrap()
        .write(|tx| {
            tx.batch("DROP TABLE seen_mixed")?;
            tx.batch(
                "CREATE TABLE seen_mixed (\"key\" INTEGER NOT NULL, \"at\" INTEGER NOT NULL, \
                 \"maybe\" INTEGER, coqui_db_revision INTEGER NOT NULL DEFAULT 0, \
                 PRIMARY KEY (\"key\"))",
            )?;
            tx.execute(
                "INSERT INTO seen_mixed (\"key\", \"at\") VALUES (7, 1766000000123456000)",
                &[],
            )?;
            tx.execute(
                "UPDATE seen_mixed SET \"maybe\" = 2.25 WHERE \"key\" = 7",
                &[],
            )?;
            Ok::<_, Error>(())
        })
        .unwrap();
    let got = store
        .read(|tx| tx.get(&table, &[Value::Int(7)]))
        .unwrap_err();
    let found = store
        .read(|tx| tx.find(&table, &Filter::all(), &Order::by_key(), 10))
        .unwrap_err();
    for refused in [got, found] {
        assert_eq!(refused.kind(), ErrorKind::InvalidData, "{refused}");
        let said = refused.to_string();
        for part in ["table seen_mixed", "row keyed 7", "column maybe", "2.25"] {
            assert!(said.contains(part), "{part} in {said}");
        }
    }
}

/// On SQLite a table holding a timestamp column must be STRICT: an adopted one that is not is
/// SchemaLacking, naming it, until a copy into its own name remakes it, after which SQL can no
/// longer write a real number there.
pub fn a_table_not_strict_holding_a_timestamp_is_schema_lacking_until_a_copy(maker: &dyn Maker) {
    let table = Table::new::<Seen>("seen_loose").key(&["key"]);
    let database = maker.database().unwrap();
    database
        .write(|tx| {
            tx.batch(
                "CREATE TABLE seen_loose (\"key\" INTEGER NOT NULL, \"at\" INTEGER NOT NULL, \
                 \"maybe\" INTEGER, PRIMARY KEY (\"key\"))",
            )?;
            tx.execute(
                "INSERT INTO seen_loose (\"key\", \"at\") VALUES (1, 1766000000123456000)",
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
    assert_eq!(refused.kind(), ErrorKind::SchemaLacking, "{refused}");
    let said = refused.to_string();
    assert!(said.contains("table seen_loose is not STRICT"), "{said}");
    assert!(said.contains("(at, maybe)"), "{said}");

    let copied = RecordSchema::builder("loose", 2)
        .table(&table)
        .existing(1, &["seen_loose"])
        .step(2, Step::copy(&table, "seen_loose", Ok))
        .build()
        .unwrap();
    let store = maker.store(&copied).unwrap();
    let rows = store
        .read(|tx| tx.find(&table, &Filter::all(), &Order::by_key(), 10))
        .unwrap();
    let read: Vec<Seen> = rows.into_iter().map(|stored| stored.row).collect();
    assert_eq!(
        read,
        vec![
            Seen {
                key: 1,
                at: at(1_766_000_000, 123_456_000),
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

/// A timestamp a copy cannot convert is refused naming the table, the row's key, the column
/// and the value, whether the old column holds no instant at all or one past 2262.
pub fn a_copy_refusing_an_instant_names_its_row_and_value(maker: &dyn Maker) {
    let infinite = seconds_table(
        maker,
        "seconds_infinite",
        "seen_infinite",
        &[(1, at(1_766_000_000, 0), None)],
    );
    maker
        .database()
        .unwrap()
        .write(|tx| {
            tx.execute(
                "INSERT INTO seen_infinite (\"key\", \"at\") VALUES (5, $1)",
                &[Value::Real(f64::INFINITY)],
            )
        })
        .unwrap();
    let schema = RecordSchema::builder("seconds_infinite", 2)
        .table(&infinite)
        .step(2, Step::copy(&infinite, "seen_infinite", Ok))
        .build()
        .unwrap();
    let refused = maker.store(&schema).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::InvalidData, "{refused}");
    let said = refused.to_string();
    for part in [
        "table seen_infinite",
        "row keyed 5",
        "column at",
        "inf Unix seconds",
    ] {
        assert!(said.contains(part), "{part} in {said}");
    }

    let late = seconds_table(
        maker,
        "seconds_past",
        "seen_past",
        &[
            (1, at(0, 0), None),
            (2, at(10_413_792_000, 500_000_000), None),
        ],
    );
    let schema = RecordSchema::builder("seconds_past", 2)
        .table(&late)
        .step(2, Step::copy(&late, "seen_past", Ok))
        .build()
        .unwrap();
    let refused = maker.store(&schema).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::InvalidData, "{refused}");
    let said = refused.to_string();
    for part in [
        "copying table seen_past, row keyed 2,",
        "field at holds 2300-01-01T00:00:00.5Z",
    ] {
        assert!(said.contains(part), "{part} in {said}");
    }
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Inner {
    pub name: String,
    pub weights: Vec<f64>,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
#[map(tag = "kind")]
pub enum Shape {
    Dot,
    Line { length: i64 },
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub enum Level {
    Low,
    High,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Nest {
    pub key: i64,
    pub level: Level,
    pub inner: Inner,
    pub tags: Vec<String>,
    pub scores: BTreeMap<String, i64>,
    pub shape: Shape,
    pub maybe: Option<Vec<i64>>,
}

/// The type the database gives column `column` of table `table`, in lower case.
fn stored_type(store: &Store, table: &str, column: &str) -> String {
    let database = store.database().expect("a store over a database");
    let sql = match database.dialect() {
        coqui_db::Dialect::Postgres => {
            "SELECT data_type::text FROM information_schema.columns \
             WHERE table_schema = current_schema() AND table_name::text = $1 AND column_name::text = $2"
        }
        _ => "SELECT type FROM pragma_table_info($1) WHERE name = $2",
    };
    database
        .read_one(sql, &[text(table), text(column)])
        .unwrap()[0]
        .text(0)
        .unwrap()
        .to_ascii_lowercase()
}

pub fn a_nested_field_is_one_bytes_column(maker: &dyn Maker) {
    let table = Table::new::<Nest>("nest").key(&["key"]);
    let kinds: Vec<ColumnKind> = table.columns().iter().map(|c| c.kind()).collect();
    use ColumnKind::*;
    assert_eq!(
        kinds,
        vec![Int, Text, Nested, Nested, Nested, Nested, Nested]
    );
    let store = maker
        .store(&schema_of(1, &[&table]))
        .expect("the store opens");
    let nest = Nest {
        key: 1,
        level: Level::High,
        inner: Inner {
            name: "inner".to_owned(),
            weights: vec![0.5, -2.25],
        },
        tags: vec!["a".to_owned(), "b'c".to_owned()],
        scores: BTreeMap::from([("x".to_owned(), 1), ("y".to_owned(), -2)]),
        shape: Shape::Line { length: 9 },
        maybe: None,
    };
    let other = Nest {
        key: 2,
        level: Level::Low,
        shape: Shape::Dot,
        maybe: Some(vec![]),
        ..nest.clone()
    };
    store
        .write(|tx| {
            tx.insert(&table, &nest)?;
            tx.insert(&table, &other)
        })
        .unwrap();
    for record in [&nest, &other] {
        let got = store
            .read(|tx| tx.get(&table, &[Value::Int(record.key)]))
            .unwrap()
            .unwrap();
        assert_eq!(&got.row, record);
    }
    for column in ["inner", "tags", "scores", "shape", "maybe"] {
        let kind = stored_type(&store, "nest", column);
        assert!(kind == "blob" || kind == "bytea", "{column} is {kind}");
    }
    assert_eq!(stored_type(&store, "nest", "level"), "text");
    let database = store.database().unwrap();
    let raw = database
        .read_one(
            "SELECT \"inner\", \"maybe\" FROM nest WHERE \"key\" = 1",
            &[],
        )
        .unwrap();
    let bytes = raw[0].bytes(0).unwrap();
    assert_eq!(
        guatiao::value::wire::decode(&bytes).unwrap(),
        nest.inner.to_value().unwrap(),
        "the column holds the field's wire encoding"
    );
    assert_eq!(raw[0].get(1), Some(&Value::Null), "None is an empty column");
}

pub fn update_if_with_a_stale_revision_is_a_conflict(maker: &dyn Maker) {
    let table = every_table();
    let store = maker
        .store(&schema_of(1, &[&table]))
        .expect("the store opens");
    let row = Every {
        key: "k".to_owned(),
        int: 1,
        real: 1.0,
        text: "one".to_owned(),
        bytes: guatiao::Bytes(vec![1]),
        flag: false,
        at: at(10, 0),
        maybe_int: None,
        maybe_real: None,
        maybe_text: None,
        maybe_bytes: None,
        maybe_flag: None,
        maybe_at: None,
    };
    let first = store.write(|tx| tx.insert(&table, &row)).unwrap();
    let two = Every {
        int: 2,
        ..row.clone()
    };
    let second = store
        .write(|tx| tx.update_if(&table, &[text("k")], first, &two))
        .unwrap();
    assert!(second > first);
    let three = Every {
        int: 3,
        ..row.clone()
    };
    store
        .write(|tx| {
            let stale = tx
                .update_if(&table, &[text("k")], first, &three)
                .unwrap_err();
            assert_eq!(stale.kind(), ErrorKind::Conflict, "{stale}");
            // The transaction goes on after the refusal.
            let elsewhere = Every {
                key: "none".to_owned(),
                ..three.clone()
            };
            let gone = tx
                .update_if(&table, &[text("none")], second, &elsewhere)
                .unwrap_err();
            assert_eq!(gone.kind(), ErrorKind::Conflict, "{gone}");
            assert_eq!(tx.get(&table, &[text("k")])?.unwrap().row, two);
            Ok::<_, Error>(())
        })
        .unwrap();
    let mismatched = store
        .write(|tx| tx.update_if(&table, &[text("other")], second, &three))
        .unwrap_err();
    assert_eq!(mismatched.kind(), ErrorKind::Usage, "{mismatched}");
    let got = store
        .read(|tx| tx.get(&table, &[text("k")]))
        .unwrap()
        .unwrap();
    assert_eq!((got.row, got.revision), (two, second));
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Item {
    pub key: String,
    pub n: i64,
    pub x: Option<f64>,
    pub name: String,
    pub flag: bool,
    pub at: Timestamp,
    pub blob: guatiao::Bytes,
    pub extra: Vec<i64>,
}

fn items() -> Table<Item> {
    Table::new::<Item>("items")
        .key(&["key"])
        .index(&["n"])
        .index(&["flag", "name"])
}

fn item(key: &str, n: i64, x: Option<f64>, name: &str, flag: bool, blob: &[u8]) -> Item {
    Item {
        key: key.to_owned(),
        n,
        x,
        name: name.to_owned(),
        flag,
        at: at(1_000 + 10 * n, 0),
        blob: guatiao::Bytes(blob.to_vec()),
        extra: vec![n],
    }
}

fn keys(rows: &[Stored<Item>]) -> Vec<String> {
    rows.iter().map(|row| row.row.key.clone()).collect()
}

pub fn every_filter_operator_answers_the_same_rows(maker: &dyn Maker) {
    let table = items();
    let store = maker
        .store(&schema_of(1, &[&table]))
        .expect("the store opens");
    store
        .write(|tx| {
            for row in [
                item("a", 1, Some(0.5), "apple", true, &[1]),
                item("b", 2, None, "Apricot", false, &[2]),
                item("c", 3, Some(-1.0), "banana", true, &[1, 2]),
                item("d", 4, Some(2.5), "ap", false, &[]),
                item("e", 5, Some(0.5), "cherry 'q'", true, &[255]),
            ] {
                tx.insert(&table, &row)?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let cases: Vec<(&str, Filter, &[&str])> = vec![
        ("eq", Filter::eq("n", 3), &["c"]),
        ("ne", Filter::ne("n", 3), &["a", "b", "d", "e"]),
        ("lt", Filter::lt("n", 3), &["a", "b"]),
        ("le", Filter::le("n", 3), &["a", "b", "c"]),
        ("gt", Filter::gt("n", 3), &["d", "e"]),
        ("ge", Filter::ge("n", 3), &["c", "d", "e"]),
        ("eq real", Filter::eq("x", 0.5), &["a", "e"]),
        ("ne real skips empty", Filter::ne("x", 0.5), &["c", "d"]),
        ("lt real by an integer", Filter::lt("x", 0), &["c"]),
        ("in_list", Filter::in_list("n", [1, 4, 9]), &["a", "d"]),
        (
            "in_list empty",
            Filter::in_list("n", Vec::<i64>::new()),
            &[],
        ),
        (
            "in_list text",
            Filter::in_list("name", ["ap", "banana"]),
            &["c", "d"],
        ),
        ("is_null", Filter::is_null("x"), &["b"]),
        (
            "prefix keeps case",
            Filter::prefix("name", "ap"),
            &["a", "d"],
        ),
        (
            "prefix empty",
            Filter::prefix("name", ""),
            &["a", "b", "c", "d", "e"],
        ),
        (
            "prefix with a quote",
            Filter::prefix("name", "cherry '"),
            &["e"],
        ),
        ("eq bool", Filter::eq("flag", true), &["a", "c", "e"]),
        (
            "ge bool",
            Filter::ge("flag", false),
            &["a", "b", "c", "d", "e"],
        ),
        (
            "gt timestamp",
            Filter::gt("at", 1_025_000_000_000_i64),
            &["c", "d", "e"],
        ),
        (
            "le timestamp as text",
            Filter::le("at", "1970-01-01T00:17:00Z"),
            &["a", "b"],
        ),
        (
            "lt text by bytes",
            Filter::lt("name", "b"),
            &["a", "b", "d"],
        ),
        ("eq bytes", Filter::eq("blob", &[1u8][..]), &["a"]),
        ("lt bytes", Filter::lt("blob", &[2u8][..]), &["a", "c", "d"]),
        (
            "and",
            Filter::ge("n", 2).and(Filter::eq("flag", true)),
            &["c", "e"],
        ),
        (
            "or",
            Filter::eq("n", 1).or(Filter::is_null("x")),
            &["a", "b"],
        ),
        (
            "and of or",
            Filter::eq("n", 1)
                .or(Filter::is_null("x"))
                .and(Filter::ne("name", "apple")),
            &["b"],
        ),
        (
            "revision",
            Filter::ge(REVISION, 1),
            &["a", "b", "c", "d", "e"],
        ),
        ("all", Filter::all(), &["a", "b", "c", "d", "e"]),
    ];
    store
        .read(|tx| {
            for (name, filter, expected) in &cases {
                let found = tx.find(&table, filter, &Order::by_key(), usize::MAX)?;
                assert_eq!(keys(&found), *expected, "{name}");
                assert_eq!(tx.count(&table, filter)?, expected.len() as u64, "{name}");
            }
            let order = |tx: &mut RecordTx<'_>, order: Order, limit: usize| {
                tx.find(&table, &Filter::all(), &order, limit)
                    .map(|rows| keys(&rows))
            };
            assert_eq!(order(tx, Order::desc("x"), 9)?, ["d", "a", "e", "c", "b"]);
            assert_eq!(order(tx, Order::asc("x"), 9)?, ["b", "c", "a", "e", "d"]);
            assert_eq!(order(tx, Order::asc("x"), 2)?, ["b", "c"]);
            assert_eq!(
                order(tx, Order::asc("flag").then_desc("n"), 9)?,
                ["d", "b", "e", "c", "a"]
            );
            assert_eq!(order(tx, Order::asc("name"), 9)?, ["b", "d", "a", "c", "e"]);
            Ok::<_, Error>(())
        })
        .unwrap();
}

pub fn a_filter_naming_an_unknown_column_is_usage_before_anything_is_sent(maker: &dyn Maker) {
    let table = items();
    let store = maker
        .store(&schema_of(1, &[&table]))
        .expect("the store opens");
    let database = store.database().expect("a store over a database");
    let refused: Vec<(&str, Filter, Order)> = vec![
        ("unknown column", Filter::eq("nope", 1), Order::by_key()),
        (
            "unknown inside an and",
            Filter::eq("n", 1).and(Filter::is_null("nope")),
            Order::by_key(),
        ),
        ("another kind", Filter::eq("n", "one"), Order::by_key()),
        (
            "null as a value",
            Filter::eq("n", Value::Null),
            Order::by_key(),
        ),
        (
            "a nested column compared",
            Filter::eq("extra", 1),
            Order::by_key(),
        ),
        (
            "a prefix of an integer",
            Filter::prefix("n", "1"),
            Order::by_key(),
        ),
        ("a bool as 2", Filter::eq("flag", 2), Order::by_key()),
        ("unknown order", Filter::all(), Order::asc("nope")),
        ("nested order", Filter::all(), Order::desc("extra")),
    ];
    for (name, filter, order) in refused {
        let before = database.stats().statements;
        let found = store
            .read(|tx| tx.find(&table, &filter, &order, 10))
            .unwrap_err();
        assert_eq!(found.kind(), ErrorKind::Usage, "{name}: {found}");
        assert_eq!(database.stats().statements, before, "{name}: nothing sent");
    }
    let before = database.stats().statements;
    let counted = store
        .read(|tx| tx.count(&table, &Filter::lt("nope", 1)))
        .unwrap_err();
    assert_eq!(counted.kind(), ErrorKind::Usage);
    let stranger = Table::new::<Item>("strangers").key(&["key"]);
    let strange = store
        .read(|tx| tx.find(&stranger, &Filter::all(), &Order::by_key(), 1))
        .unwrap_err();
    assert_eq!(strange.kind(), ErrorKind::Usage);
    let wrong_key = store
        .read(|tx| tx.get(&table, &[Value::Int(1)]))
        .unwrap_err();
    assert_eq!(wrong_key.kind(), ErrorKind::Usage);
    assert_eq!(database.stats().statements, before);
}

/// A record a plug-in describes: the store sees only its schema.
#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Note {
    pub id: i64,
    pub title: String,
    pub score: f64,
    pub tags: Vec<String>,
    pub due: Option<Timestamp>,
}

fn note_schema() -> guatiao::Value {
    Note::schema().expect("a schema")
}

fn map(entries: Vec<(&str, guatiao::Value)>) -> guatiao::Value {
    let mut map = Map::new();
    for (key, value) in entries {
        map.set(key, value);
    }
    map.into()
}

fn list(items: &[&str]) -> guatiao::Value {
    items.iter().copied().collect::<List>().into()
}

pub fn a_table_from_a_run_time_schema_round_trips_values(maker: &dyn Maker) {
    let schema = note_schema();
    let table = Table::from_schema("notes", SchemaRef::new(&schema).unwrap()).key(&["id"]);
    let store = maker
        .store(&schema_of(1, &[&table]))
        .expect("the store opens");
    let full = map(vec![
        ("id", 7.into()),
        ("title", "seven".into()),
        ("score", guatiao::Value::try_from(1.5).unwrap()),
        ("tags", list(&["x", "y"])),
        ("due", "2026-12-19T12:30:00.25Z".into()),
    ]);
    let short = map(vec![
        ("id", 8.into()),
        ("title", "eight".into()),
        ("score", guatiao::Value::try_from(-0.25).unwrap()),
        ("tags", list(&[])),
    ]);
    store
        .write(|tx| {
            tx.insert(&table, &full)?;
            tx.insert(&table, &short)
        })
        .unwrap();
    let got = store
        .read(|tx| tx.get(&table, &[Value::Int(7)]))
        .unwrap()
        .unwrap();
    assert_eq!(got.row, full);
    assert_eq!(
        Note::from_value(&got.row).unwrap().due,
        Some("2026-12-19T12:30:00.25Z".parse().unwrap())
    );
    let found = store
        .read(|tx| tx.find(&table, &Filter::prefix("title", "e"), &Order::by_key(), 9))
        .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].row, short);
    assert_eq!(found[0].key, vec![Value::Int(8)]);

    let unknown = map(vec![
        ("id", 9.into()),
        ("title", "nine".into()),
        ("score", 1.into()),
        ("tags", list(&[])),
        ("colour", "red".into()),
    ]);
    let refused = store.write(|tx| tx.insert(&table, &unknown)).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::InvalidData, "{refused}");
    assert!(refused.to_string().contains("colour"), "{refused}");
    let lacking = map(vec![("id", 9.into()), ("tags", list(&[]))]);
    let refused = store.write(|tx| tx.insert(&table, &lacking)).unwrap_err();
    assert!(refused.to_string().contains("title"), "{refused}");
    let wrong = map(vec![
        ("id", 9.into()),
        ("title", 3.into()),
        ("score", 1.into()),
        ("tags", list(&[])),
    ]);
    let refused = store.write(|tx| tx.insert(&table, &wrong)).unwrap_err();
    assert!(refused.to_string().contains("title"), "{refused}");
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Layer {
    pub title: String,
    pub size: i64,
}

fn layer(title: &str, size: i64) -> guatiao::Value {
    map(vec![("title", title.into()), ("size", size.into())])
}

pub fn key_columns_the_caller_names_outside_the_record(maker: &dyn Maker) {
    let schema = Layer::schema().unwrap();
    let table = Table::from_schema("layers", SchemaRef::new(&schema).unwrap())
        .key_column("item", ColumnKind::Text)
        .key_column("layer", ColumnKind::Text);
    let names: Vec<&str> = table.key_columns().map(|c| c.name()).collect();
    assert_eq!(names, ["item", "layer"]);
    let typed = Table::new::<Layer>("numbered")
        .key_column("number", ColumnKind::Int)
        .index(&["size"]);
    let schema = RecordSchema::builder("test", 1)
        .table(&table)
        .table(&typed)
        .build()
        .unwrap();
    let store = maker.store(&schema).expect("the store opens");
    store
        .write(|tx| {
            tx.put_at(&table, &[text("i1"), text("front")], &layer("cover", 3))?;
            tx.put_at(&table, &[text("i1"), text("back")], &layer("back", 2))?;
            tx.put_at(&table, &[text("i2"), text("front")], &layer("other", 1))?;
            tx.insert_at(
                &typed,
                &[Value::Int(5)],
                &Layer {
                    title: "five".to_owned(),
                    size: 5,
                },
            )?;
            Ok::<_, Error>(())
        })
        .unwrap();
    let got = store
        .read(|tx| tx.get(&table, &[text("i1"), text("back")]))
        .unwrap()
        .unwrap();
    assert_eq!(got.row, layer("back", 2));
    assert_eq!(got.key, vec![text("i1"), text("back")]);
    let found = store
        .read(|tx| tx.find(&table, &Filter::eq("item", "i1"), &Order::by_key(), 9))
        .unwrap();
    let found: Vec<Vec<Value>> = found.into_iter().map(|row| row.key).collect();
    assert_eq!(
        found,
        vec![
            vec![text("i1"), text("back")],
            vec![text("i1"), text("front")]
        ]
    );
    store
        .write(|tx| tx.put_at(&table, &[text("i1"), text("back")], &layer("back", 4)))
        .unwrap();
    let typed_row = store
        .read(|tx| tx.get(&typed, &[Value::Int(5)]))
        .unwrap()
        .unwrap();
    assert_eq!(typed_row.row.title, "five");
    assert_eq!(
        store
            .read(|tx| tx.count(&table, &Filter::eq("size", 4)))
            .unwrap(),
        1
    );
    let unkeyed = store
        .write(|tx| tx.insert(&table, &layer("x", 1)))
        .unwrap_err();
    assert_eq!(unkeyed.kind(), ErrorKind::Usage, "{unkeyed}");
    let short = store
        .write(|tx| tx.put_at(&table, &[text("i1")], &layer("x", 1)))
        .unwrap_err();
    assert_eq!(short.kind(), ErrorKind::Usage, "{short}");
    let wrong_kind = store
        .write(|tx| {
            tx.put_at(
                &typed,
                &[text("5")],
                &Layer {
                    title: "x".to_owned(),
                    size: 1,
                },
            )
        })
        .unwrap_err();
    assert_eq!(wrong_kind.kind(), ErrorKind::Usage, "{wrong_kind}");
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct JobV1 {
    pub key: String,
    pub n: i64,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct JobV2 {
    pub key: String,
    pub n: i64,
    #[map(default = 7)]
    pub m: i64,
    pub note: Option<String>,
}

pub fn add_column_fills_the_rows_already_there_with_the_default(maker: &dyn Maker) {
    let v1 = Table::new::<JobV1>("jobs").key(&["key"]);
    let store = maker.store(&schema_of(1, &[&v1])).expect("version 1 opens");
    store
        .write(|tx| {
            tx.insert(
                &v1,
                &JobV1 {
                    key: "a".to_owned(),
                    n: 1,
                },
            )?;
            tx.insert(
                &v1,
                &JobV1 {
                    key: "b".to_owned(),
                    n: 2,
                },
            )
        })
        .unwrap();
    drop(store);

    let v2 = Table::new::<JobV2>("jobs").key(&["key"]).index(&["m"]);
    let no_steps = maker.store(&schema_of(2, &[&v2])).unwrap_err();
    assert_eq!(no_steps.kind(), ErrorKind::SchemaLacking, "{no_steps}");
    assert!(no_steps.to_string().contains("column m"), "{no_steps}");

    let schema = RecordSchema::builder("test", 2)
        .table(&v2)
        .step(2, Step::add_column("jobs", "m"))
        .step(2, Step::add_column("jobs", "note"))
        .step(2, Step::add_index("jobs", &["m"]))
        .build()
        .unwrap();
    let store = maker.store(&schema).expect("version 2 opens");
    assert_eq!(
        store.read(|tx| tx.count(&v2, &Filter::eq("m", 7))).unwrap(),
        2
    );
    let a = store
        .read(|tx| tx.get(&v2, &[text("a")]))
        .unwrap()
        .unwrap()
        .row;
    assert_eq!(
        a,
        JobV2 {
            key: "a".to_owned(),
            n: 1,
            m: 7,
            note: None
        }
    );
    store
        .write(|tx| {
            tx.insert(
                &v2,
                &JobV2 {
                    key: "c".to_owned(),
                    n: 3,
                    m: 3,
                    note: Some("new".to_owned()),
                },
            )
        })
        .unwrap();
    drop(store);
    let again = maker.store(&schema).expect("version 2 opens again");
    assert_eq!(again.read(|tx| tx.count(&v2, &Filter::all())).unwrap(), 3);
    drop(again);
    let older = maker.store(&schema_of(1, &[&v1])).unwrap_err();
    assert_eq!(older.kind(), ErrorKind::SchemaNewer, "{older}");

    let refused = RecordSchema::builder("test", 3)
        .table(&Table::new::<JobV1>("jobs").key(&["key"]))
        .step(3, Step::add_column("jobs", "n"))
        .build()
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct TaskV1 {
    pub key: String,
    pub n: String,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct TaskV2 {
    pub key: String,
    pub n: i64,
}

fn tasks_v1() -> Table<TaskV1> {
    Table::new::<TaskV1>("tasks").key(&["key"])
}

fn parse_task(old: guatiao::Value) -> Result<guatiao::Value, MapError> {
    let old = TaskV1::from_value(&old)?;
    let n = old
        .n
        .trim()
        .parse()
        .map_err(|_| MapError::bad_value("a whole number as text").under("n"))?;
    TaskV2 { key: old.key, n }
        .to_value()
        .map_err(|_| MapError::bad_value("a record"))
}

fn tasks_v2(convert: fn(guatiao::Value) -> Result<guatiao::Value, MapError>) -> RecordSchema {
    RecordSchema::builder("test", 2)
        .table(&Table::new::<TaskV2>("tasks").key(&["key"]).index(&["n"]))
        .step(2, Step::copy(&tasks_v1(), "tasks", convert))
        .build()
        .unwrap()
}

fn put_tasks(maker: &dyn Maker, rows: &[(&str, &str)]) {
    let table = tasks_v1();
    let store = maker
        .store(&schema_of(1, &[&table]))
        .expect("version 1 opens");
    store
        .write(|tx| {
            for (key, n) in rows {
                tx.insert(
                    &table,
                    &TaskV1 {
                        key: (*key).to_owned(),
                        n: (*n).to_owned(),
                    },
                )?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
}

pub fn a_copy_step_converts_every_row(maker: &dyn Maker) {
    put_tasks(maker, &[("a", "12"), ("b", " -3")]);
    let store = maker.store(&tasks_v2(parse_task)).expect("version 2 opens");
    let table = Table::new::<TaskV2>("tasks").key(&["key"]).index(&["n"]);
    let rows = store
        .read(|tx| tx.find(&table, &Filter::all(), &Order::asc("n"), 9))
        .unwrap();
    let rows: Vec<(String, i64)> = rows.into_iter().map(|r| (r.row.key, r.row.n)).collect();
    assert_eq!(rows, [("b".to_owned(), -3), ("a".to_owned(), 12)]);
    store
        .write(|tx| {
            tx.insert(
                &table,
                &TaskV2 {
                    key: "c".to_owned(),
                    n: 1,
                },
            )
        })
        .unwrap();
    drop(store);
    let again = maker
        .store(&tasks_v2(parse_task))
        .expect("the copy ran once");
    assert_eq!(
        again.read(|tx| tx.count(&table, &Filter::all())).unwrap(),
        3
    );
}

pub fn a_copy_step_that_cannot_convert_a_row_refuses_and_keeps_it(maker: &dyn Maker) {
    put_tasks(maker, &[("a", "12"), ("b", "abc")]);
    let refused = maker.store(&tasks_v2(parse_task)).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::InvalidData, "{refused}");
    let said = refused.to_string();
    assert!(said.contains("tasks") && said.contains("'n'"), "{said}");

    let refused = maker.store(&tasks_v2(Ok)).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::InvalidData, "{refused}");
    let said = refused.to_string();
    assert!(said.contains("tasks") && said.contains("field n"), "{said}");

    let table = tasks_v1();
    let store = maker
        .store(&schema_of(1, &[&table]))
        .expect("version 1 still opens");
    let rows = store
        .read(|tx| tx.find(&table, &Filter::all(), &Order::by_key(), 9))
        .unwrap();
    let rows: Vec<(String, String)> = rows.into_iter().map(|r| (r.row.key, r.row.n)).collect();
    assert_eq!(
        rows,
        [
            ("a".to_owned(), "12".to_owned()),
            ("b".to_owned(), "abc".to_owned())
        ]
    );
}

pub fn a_table_made_by_someone_else_is_checked_and_left_alone(maker: &dyn Maker) {
    let database = maker.database().expect("the database opens");
    database
        .write(|tx| tx.batch("CREATE TABLE outsider (\"key\" TEXT PRIMARY KEY)"))
        .unwrap();
    let table = Table::new::<JobV1>("outsider").key(&["key"]).index(&["n"]);
    let refused = maker.store(&schema_of(1, &[&table])).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::SchemaLacking, "{refused}");
    assert!(
        refused.to_string().contains("column n of table outsider"),
        "{refused}"
    );
    let columns = database
        .read_one("SELECT * FROM outsider", &[])
        .expect("the table is still there");
    assert!(columns.is_empty());
    let other = Table::new::<JobV1>("insider").key(&["key"]);
    let store = maker
        .store(&schema_of(1, &[&other]))
        .expect("a schema that does not name it opens");
    assert_eq!(
        store.read(|tx| tx.count(&other, &Filter::all())).unwrap(),
        0
    );
}

/// The SQL type of a text column that compares bytewise on `database`: SQLite's always does.
fn bytewise_text(database: &coqui_db::Database) -> &'static str {
    match database.dialect() {
        coqui_db::Dialect::Postgres => "TEXT COLLATE \"C\"",
        _ => "TEXT",
    }
}

/// A record with a field of the name a store might have kept for itself.
#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Versioned {
    pub key: String,
    pub revision: i64,
    pub title: String,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Reserved {
    pub key: String,
    pub coqui_db_note: i64,
}

pub fn a_field_named_revision_is_the_record_own(maker: &dyn Maker) {
    let table = Table::new::<Versioned>("versioned")
        .key(&["key"])
        .index(&["revision"]);
    let store = maker
        .store(&schema_of(1, &[&table]))
        .expect("the store opens");
    let first = Versioned {
        key: "a".to_owned(),
        revision: 41,
        title: "first".to_owned(),
    };
    let written = store.write(|tx| tx.insert(&table, &first)).unwrap();
    let got = store
        .read(|tx| tx.get(&table, &[text("a")]))
        .unwrap()
        .unwrap();
    assert_eq!(got.row, first);
    assert_eq!(got.revision, written);
    let next = Versioned {
        revision: 42,
        ..first.clone()
    };
    let rewritten = store
        .write(|tx| tx.update_if(&table, &[text("a")], written, &next))
        .unwrap();
    store
        .read(|tx| {
            let by_field = tx.find(&table, &Filter::eq("revision", 42), &Order::by_key(), 9)?;
            assert_eq!(by_field.len(), 1);
            assert_eq!(by_field[0].row, next);
            assert_eq!(by_field[0].revision, rewritten);
            assert_eq!(tx.count(&table, &Filter::eq("revision", rewritten))?, 0);
            let by_store = tx.find(
                &table,
                &Filter::ge(REVISION, rewritten),
                &Order::desc(REVISION).then_asc("revision"),
                9,
            )?;
            assert_eq!(by_store.len(), 1);
            Ok::<_, Error>(())
        })
        .unwrap();
    let refused = RecordSchema::builder("test", 1)
        .table(&Table::new::<Reserved>("reserved").key(&["key"]))
        .build()
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
    assert!(refused.to_string().contains("coqui_db_"), "{refused}");
}

pub fn two_schemas_share_a_database_and_step_on_their_own(maker: &dyn Maker) {
    let schema = |name: &str, table: &str, version: i64| {
        let v1 = Table::new::<JobV1>(table).key(&["key"]);
        let v2 = Table::new::<JobV2>(table).key(&["key"]).index(&["m"]);
        let builder = RecordSchema::builder(name, version);
        if version == 1 {
            return builder.table(&v1).build().unwrap();
        }
        builder
            .table(&v2)
            .step(2, Step::add_column(table, "m"))
            .step(2, Step::add_column(table, "note"))
            .step(2, Step::add_index(table, &["m"]))
            .build()
            .unwrap()
    };
    let job = |key: &str| JobV1 {
        key: key.to_owned(),
        n: 1,
    };
    let alpha = maker
        .store(&schema("alpha", "alpha_jobs", 1))
        .expect("alpha opens");
    let beta = maker
        .store(&schema("beta", "beta_jobs", 1))
        .expect("beta opens beside it");
    let alpha_v1 = Table::new::<JobV1>("alpha_jobs").key(&["key"]);
    let beta_v1 = Table::new::<JobV1>("beta_jobs").key(&["key"]);
    alpha.write(|tx| tx.insert(&alpha_v1, &job("a"))).unwrap();
    beta.write(|tx| tx.insert(&beta_v1, &job("b"))).unwrap();
    drop((alpha, beta));

    let alpha = maker
        .store(&schema("alpha", "alpha_jobs", 2))
        .expect("alpha steps to 2");
    let beta = maker
        .store(&schema("beta", "beta_jobs", 1))
        .expect("beta stays at 1");
    let alpha_v2 = Table::new::<JobV2>("alpha_jobs")
        .key(&["key"])
        .index(&["m"]);
    let got = alpha
        .read(|tx| tx.get(&alpha_v2, &[text("a")]))
        .unwrap()
        .unwrap();
    assert_eq!(got.row.m, 7);
    assert_eq!(
        beta.read(|tx| tx.count(&beta_v1, &Filter::all())).unwrap(),
        1
    );
    drop((alpha, beta));

    let beta = maker
        .store(&schema("beta", "beta_jobs", 2))
        .expect("beta steps to 2");
    let beta_v2 = Table::new::<JobV2>("beta_jobs").key(&["key"]).index(&["m"]);
    let got = beta
        .read(|tx| tx.get(&beta_v2, &[text("b")]))
        .unwrap()
        .unwrap();
    assert_eq!(got.row.m, 7);
    drop(beta);
    maker
        .store(&schema("alpha", "alpha_jobs", 2))
        .expect("alpha opens again at 2");

    let older = maker.store(&schema("alpha", "alpha_jobs", 1)).unwrap_err();
    assert_eq!(older.kind(), ErrorKind::SchemaNewer, "{older}");
    assert!(older.to_string().contains("alpha"), "{older}");
    let taken = maker.store(&schema("gamma", "alpha_jobs", 1)).unwrap_err();
    assert_eq!(taken.kind(), ErrorKind::Usage, "{taken}");
    assert!(
        taken.to_string().contains("alpha_jobs") && taken.to_string().contains("alpha"),
        "{taken}"
    );
}

fn legacy_schema(existing: bool) -> RecordSchema {
    let builder = RecordSchema::builder("legacy", 2)
        .table(
            &Table::new::<JobV2>("legacy_jobs")
                .key(&["key"])
                .index(&["m"]),
        )
        .table(&Table::new::<TaskV2>("tasks").key(&["key"]))
        .step(2, Step::add_column("legacy_jobs", "m"))
        .step(2, Step::add_column("legacy_jobs", "note"))
        .step(2, Step::add_index("legacy_jobs", &["m"]))
        .step(
            2,
            Step::copy(
                &Table::new::<TaskV1>("legacy_tasks").key(&["key"]),
                "tasks",
                parse_task,
            ),
        );
    let builder = if existing {
        builder.existing(1, &["legacy_jobs", "legacy_tasks"])
    } else {
        builder
    };
    builder.build().unwrap()
}

pub fn an_existing_database_is_adopted_and_steps_on(maker: &dyn Maker) {
    let database = maker.database().expect("the database opens");
    let text_type = bytewise_text(&database);
    database
        .write(|tx| {
            tx.batch(&format!(
                "CREATE TABLE legacy_jobs (\"key\" {text_type} PRIMARY KEY, \"n\" BIGINT NOT NULL); \
                 CREATE TABLE legacy_tasks (\"key\" TEXT PRIMARY KEY, \"n\" TEXT NOT NULL)"
            ))?;
            for (key, n) in [("a", 1), ("b", 2)] {
                tx.execute(
                    "INSERT INTO legacy_jobs (\"key\", \"n\") VALUES ($1, $2)",
                    &[text(key), Value::Int(n)],
                )?;
            }
            for (key, n) in [("x", "12"), ("y", " -3")] {
                tx.execute(
                    "INSERT INTO legacy_tasks (\"key\", \"n\") VALUES ($1, $2)",
                    &[text(key), text(n)],
                )?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let not_said = maker.store(&legacy_schema(false)).unwrap_err();
    assert_eq!(not_said.kind(), ErrorKind::SchemaLacking, "{not_said}");

    let store = maker
        .store(&legacy_schema(true))
        .expect("the database is adopted");
    let jobs = Table::new::<JobV2>("legacy_jobs")
        .key(&["key"])
        .index(&["m"]);
    let tasks = Table::new::<TaskV2>("tasks").key(&["key"]);
    let rows = store
        .read(|tx| tx.find(&jobs, &Filter::all(), &Order::by_key(), 9))
        .unwrap();
    let rows: Vec<(String, i64, i64, i64)> = rows
        .into_iter()
        .map(|r| (r.row.key, r.row.n, r.row.m, r.revision))
        .collect();
    assert_eq!(
        rows,
        [("a".to_owned(), 1, 7, 0), ("b".to_owned(), 2, 7, 0)],
        "the rows are there, at revision 0"
    );
    let converted = store
        .read(|tx| tx.find(&tasks, &Filter::all(), &Order::asc("n"), 9))
        .unwrap();
    let converted: Vec<(String, i64)> = converted
        .into_iter()
        .map(|r| (r.row.key, r.row.n))
        .collect();
    assert_eq!(converted, [("y".to_owned(), -3), ("x".to_owned(), 12)]);
    let written = store
        .write(|tx| {
            tx.put(
                &jobs,
                &JobV2 {
                    key: "a".to_owned(),
                    n: 5,
                    m: 1,
                    note: None,
                },
            )
        })
        .unwrap();
    assert!(written > 0);
    drop(store);
    let again = maker.store(&legacy_schema(true)).expect("it opens again");
    assert_eq!(again.read(|tx| tx.count(&jobs, &Filter::all())).unwrap(), 2);
    assert_eq!(
        again.read(|tx| tx.count(&tasks, &Filter::all())).unwrap(),
        2
    );
}

pub fn an_adopted_table_of_other_column_types_is_refused(maker: &dyn Maker) {
    let database = maker.database().expect("the database opens");
    let text_type = bytewise_text(&database);
    let postgres = database.dialect() == coqui_db::Dialect::Postgres;
    let mut cases = vec![
        (
            "odd_jobs",
            format!("\"key\" {text_type} PRIMARY KEY, \"n\" TEXT NOT NULL"),
            "column n of table odd_jobs",
        ),
        (
            "loose_jobs",
            format!("\"key\" {text_type} PRIMARY KEY, \"n\" BIGINT"),
            "column n of table loose_jobs",
        ),
    ];
    if postgres {
        cases.push((
            "plain_jobs",
            "\"key\" TEXT PRIMARY KEY, \"n\" BIGINT NOT NULL".to_owned(),
            "column key of table plain_jobs",
        ));
    }
    for (name, columns, said) in cases {
        database
            .write(|tx| tx.batch(&format!("CREATE TABLE {name} ({columns})")))
            .unwrap();
        let schema = RecordSchema::builder(name, 1)
            .table(&Table::new::<JobV1>(name).key(&["key"]))
            .existing(1, &[name])
            .build()
            .unwrap();
        let refused = maker.store(&schema).unwrap_err();
        assert_eq!(
            refused.kind(),
            ErrorKind::SchemaLacking,
            "{name}: {refused}"
        );
        assert!(refused.to_string().contains(said), "{name}: {refused}");
        let kept = database
            .read_one(&format!("SELECT * FROM {name}"), &[])
            .expect("the table is left as it was");
        assert!(kept.is_empty());
    }
}

/// Two writers that take two tables in opposite orders: each waits on the other at the second
/// table, which PostgreSQL breaks by failing one; the store runs that one again.
pub fn writers_crossing_two_tables_both_finish(maker: &dyn Maker) {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let left = Table::new::<JobV1>("left_jobs").key(&["key"]);
    let right = Table::new::<JobV1>("right_jobs").key(&["key"]);
    let schema = RecordSchema::builder("crossing", 1)
        .table(&left)
        .table(&right)
        .build()
        .unwrap();
    let one = maker.store(&schema).expect("the first store opens");
    let two = maker.store(&schema).expect("the second store opens");
    let rounds = 3;
    let attempts = AtomicUsize::new(0);
    // Each round has threads of its own, so a writer that fails never leaves the other waiting
    // at the barrier.
    for round in 0..rounds {
        let meet = Barrier::new(2);
        let results: Vec<coqui_db::Result<i64>> = std::thread::scope(|scope| {
            let writers: Vec<_> = [(&one, &left, &right), (&two, &right, &left)]
                .into_iter()
                .map(|(store, first, second)| {
                    let (attempts, meet) = (&attempts, &meet);
                    scope.spawn(move || {
                        let mut tries = 0;
                        store.write(|tx| {
                            tries += 1;
                            attempts.fetch_add(1, Ordering::SeqCst);
                            tx.put(
                                first,
                                &JobV1 {
                                    key: round.to_string(),
                                    n: 1,
                                },
                            )?;
                            if tries == 1 {
                                meet.wait();
                            }
                            tx.put(
                                second,
                                &JobV1 {
                                    key: round.to_string(),
                                    n: 2,
                                },
                            )
                        })
                    })
                })
                .collect();
            writers
                .into_iter()
                .map(|writer| writer.join().expect("the writer does not panic"))
                .collect()
        });
        for result in results {
            result.expect("each write finishes");
        }
    }
    assert!(
        attempts.load(Ordering::SeqCst) > 2 * rounds,
        "the writers met and one ran again"
    );
    assert_eq!(one.read(|tx| tx.count(&left, &Filter::all())).unwrap(), 3);
    assert_eq!(one.read(|tx| tx.count(&right, &Filter::all())).unwrap(), 3);
}

pub fn a_files_location_is_not_opened_as_a_database(maker: &dyn Maker) {
    let _ = maker;
    let location = coqui_db::Location::parse("files:/nowhere/records").unwrap();
    let schema = schema_of(1, &[&every_table()]);
    let refused = Store::open(location, &schema, Settings::default()).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Unsupported, "{refused}");
}

fn job(key: &str, n: i64) -> JobV1 {
    JobV1 {
        key: key.to_owned(),
        n,
    }
}

fn jobs_table(name: &str) -> Table<JobV1> {
    Table::new::<JobV1>(name).key(&["key"])
}

fn named<T>(name: &str, version: i64, tables: &[&Table<T>]) -> RecordSchema {
    tables
        .iter()
        .fold(RecordSchema::builder(name, version), |schema, table| {
            schema.table(*table)
        })
        .build()
        .expect("the record schema builds")
}

fn core_schema() -> RecordSchema {
    named("core", 1, &[&jobs_table("core_jobs")])
}

/// The tables of the database, by their names in lower case.
fn table_names(database: &coqui_db::Database) -> std::collections::BTreeSet<String> {
    let sql = match database.dialect() {
        coqui_db::Dialect::Postgres => {
            "SELECT tablename::text FROM pg_catalog.pg_tables WHERE schemaname = current_schema()"
        }
        _ => "SELECT name FROM sqlite_master WHERE type = 'table'",
    };
    database
        .read_one(sql, &[])
        .unwrap()
        .iter()
        .map(|row| row.text(0).unwrap().to_ascii_lowercase())
        .collect()
}

/// One number SQL answers.
fn number(database: &coqui_db::Database, sql: &str, params: &[Value]) -> i64 {
    database.read_one(sql, params).unwrap()[0].int(0).unwrap()
}

/// The revision counter of `table`.
fn counter(database: &coqui_db::Database, table: &str) -> i64 {
    number(
        database,
        "SELECT revision FROM coqui_db_revisions WHERE tbl = $1",
        &[text(table)],
    )
}

pub fn a_write_spans_attached_schemas_atomically(maker: &dyn Maker) {
    let core_jobs = jobs_table("core_jobs");
    let prov_jobs = jobs_table("prov_jobs");
    let mut store = maker.store(&core_schema()).expect("core opens");
    store
        .attach(&named("prov", 1, &[&prov_jobs]))
        .expect("the provider's schema attaches");
    store
        .write(|tx| {
            tx.insert(&core_jobs, &job("a", 1))?;
            tx.insert(&prov_jobs, &job("a", 1))
        })
        .expect("one write changes both schemas' tables");
    let failed = store
        .write(|tx| {
            tx.insert(&core_jobs, &job("b", 2))?;
            tx.insert(&prov_jobs, &job("a", 2))
        })
        .unwrap_err();
    assert_eq!(failed.kind(), ErrorKind::Conflict, "{failed}");
    let counts = store
        .read(|tx| {
            Ok::<_, Error>((
                tx.count(&core_jobs, &Filter::all())?,
                tx.count(&prov_jobs, &Filter::all())?,
            ))
        })
        .unwrap();
    assert_eq!(
        counts,
        (1, 1),
        "the second schema's failure rolled the first schema's write back"
    );
    let mut other = maker.store(&core_schema()).expect("core opens again");
    other.attach(&named("prov", 1, &[&prov_jobs])).unwrap();
    let got = other
        .read(|tx| tx.get(&prov_jobs, &[text("a")]))
        .unwrap()
        .expect("the provider's row was committed");
    assert_eq!(got.row, job("a", 1));
}

pub fn attach_brings_a_newer_version_up_and_leaves_the_same_one(maker: &dyn Maker) {
    let v1 = jobs_table("prov_jobs");
    let v2 = Table::new::<JobV2>("prov_jobs").key(&["key"]).index(&["m"]);
    let prov_v2 = RecordSchema::builder("prov", 2)
        .table(&v2)
        .step(2, Step::add_column("prov_jobs", "m"))
        .step(2, Step::add_column("prov_jobs", "note"))
        .step(2, Step::add_index("prov_jobs", &["m"]))
        .build()
        .unwrap();
    let mut store = maker.store(&core_schema()).expect("core opens");
    store.attach(&named("prov", 1, &[&v1])).unwrap();
    store.write(|tx| tx.insert(&v1, &job("a", 3))).unwrap();
    let begun = store.database().unwrap().stats();
    store.attach(&named("prov", 1, &[&v1])).unwrap();
    assert_eq!(
        store.database().unwrap().stats(),
        begun,
        "attaching a schema the store has at that version sends nothing"
    );

    store.attach(&prov_v2).expect("version 2 attaches");
    let got = store
        .read(|tx| tx.get(&v2, &[text("a")]))
        .unwrap()
        .expect("the row stays");
    assert_eq!((got.row.n, got.row.m, got.row.note), (3, 7, None));
    let stale = store.read(|tx| tx.count(&v1, &Filter::all())).unwrap_err();
    assert_eq!(stale.kind(), ErrorKind::Usage, "{stale}");
    let older = store.attach(&named("prov", 1, &[&v1])).unwrap_err();
    assert_eq!(older.kind(), ErrorKind::SchemaNewer, "{older}");
    assert_eq!(
        number(
            store.database().unwrap(),
            "SELECT version FROM coqui_db_schema WHERE name = $1",
            &[text("prov")]
        ),
        2
    );

    let mut again = maker.store(&core_schema()).expect("core opens again");
    again
        .attach(&prov_v2)
        .expect("version 2 attaches with no step left");
    assert_eq!(again.read(|tx| tx.count(&v2, &Filter::all())).unwrap(), 1);
}

pub fn a_table_of_a_schema_not_attached_is_refused(maker: &dyn Maker) {
    let prov_jobs = jobs_table("prov_jobs");
    let prov = named("prov", 1, &[&prov_jobs]);
    drop(maker.store(&prov).expect("the provider's tables are made"));
    let mut store = maker.store(&core_schema()).expect("core opens");
    let before = store.database().unwrap().stats().statements;
    let refused = store
        .read(|tx| tx.count(&prov_jobs, &Filter::all()))
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
    assert!(refused.to_string().contains("prov_jobs"), "{refused}");
    assert_eq!(
        store.database().unwrap().stats().statements,
        before,
        "nothing sent"
    );
    let refused = store
        .write(|tx| tx.insert(&prov_jobs, &job("a", 1)))
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");

    store.attach(&prov).unwrap();
    store
        .write(|tx| tx.insert(&prov_jobs, &job("a", 1)))
        .expect("once attached, its tables are written");
}

pub fn attach_keeps_each_table_with_its_schema(maker: &dyn Maker) {
    let core_jobs = jobs_table("core_jobs");
    let mut store = maker.store(&core_schema()).expect("core opens");
    store
        .write(|tx| tx.insert(&core_jobs, &job("a", 1)))
        .unwrap();

    let thief = named("thief", 1, &[&core_jobs]);
    let refused = store.attach(&thief).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
    let said = refused.to_string();
    assert!(
        said.contains("core_jobs") && said.contains("core"),
        "{said}"
    );
    let mut bystander = maker
        .store(&named("bystander", 1, &[&jobs_table("bystander_jobs")]))
        .unwrap();
    let refused = bystander.attach(&thief).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");

    let own = jobs_table("thief_jobs");
    store.attach(&named("thief", 1, &[&own])).unwrap();
    let stealing = RecordSchema::builder("thief", 2)
        .table(&own)
        .step(2, Step::copy(&core_jobs, "thief_jobs", Ok))
        .build()
        .unwrap();
    let refused = store.attach(&stealing).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
    assert!(refused.to_string().contains("core_jobs"), "{refused}");
    let counts = store
        .read(|tx| {
            Ok::<_, Error>((
                tx.count(&core_jobs, &Filter::all())?,
                tx.count(&own, &Filter::all())?,
            ))
        })
        .unwrap();
    assert_eq!(counts, (1, 0), "the other schema's table is untouched");
}

pub fn sql_runs_in_the_records_transaction(maker: &dyn Maker) {
    let jobs = jobs_table("jobs");
    let store = maker.store(&schema_of(1, &[&jobs])).unwrap();
    let database = maker.database().unwrap();
    database
        .write(|tx| tx.batch("CREATE TABLE texts (\"key\" TEXT PRIMARY KEY, body TEXT NOT NULL)"))
        .unwrap();
    let insert_text = "INSERT INTO texts (\"key\", body) VALUES ($1, $2)";
    let seen = store
        .write(|tx| {
            tx.put(&jobs, &job("a", 1))?;
            tx.sql(|sql| sql.execute(insert_text, &[text("a"), text("first")]))?;
            tx.sql(|sql| sql.query_opt("SELECT n FROM jobs WHERE \"key\" = $1", &[text("a")]))?
                .expect("the SQL sees the record written before it")
                .int(0)
        })
        .expect("a record and a row of SQL commit together");
    assert_eq!(seen, 1);

    let failed = store
        .write(|tx| {
            tx.put(&jobs, &job("b", 2))?;
            tx.sql(|sql| sql.execute(insert_text, &[text("a"), text("again")]))
        })
        .unwrap_err();
    assert_eq!(failed.kind(), ErrorKind::Conflict, "{failed}");
    let failed = store
        .write(|tx| {
            tx.sql(|sql| {
                sql.batch("CREATE TABLE scratch_notes (note TEXT)")?;
                sql.execute(insert_text, &[text("c"), text("third")])
            })?;
            tx.put(&jobs, &job("c", 3))?;
            tx.insert(&jobs, &job("a", 4))
        })
        .unwrap_err();
    assert_eq!(failed.kind(), ErrorKind::Conflict, "{failed}");

    let texts: Vec<(String, String)> = database
        .read_one("SELECT \"key\", body FROM texts ORDER BY \"key\"", &[])
        .unwrap()
        .iter()
        .map(|row| (row.text(0).unwrap(), row.text(1).unwrap()))
        .collect();
    assert_eq!(
        texts,
        [("a".to_owned(), "first".to_owned())],
        "the SQL rolled back with the records"
    );
    assert!(!table_names(&database).contains("scratch_notes"));
    let jobs_left = store
        .read(|tx| tx.find(&jobs, &Filter::all(), &Order::by_key(), 9))
        .unwrap();
    let jobs_left: Vec<JobV1> = jobs_left.into_iter().map(|stored| stored.row).collect();
    assert_eq!(
        jobs_left,
        [job("a", 1)],
        "the records rolled back with the SQL"
    );
    let bodies = store
        .read(|tx| tx.sql(|sql| sql.query("SELECT body FROM texts", &[])))
        .unwrap();
    assert_eq!(bodies.len(), 1, "a read transaction runs SQL too");
}

pub fn a_record_tx_runs_within_a_database_transaction(maker: &dyn Maker) {
    let jobs = jobs_table("jobs");
    let store = maker.store(&schema_of(1, &[&jobs])).unwrap();
    let database = store.database().unwrap();
    database
        .write(|tx| tx.batch("CREATE TABLE texts (\"key\" TEXT PRIMARY KEY, body TEXT NOT NULL)"))
        .unwrap();
    let insert_text = "INSERT INTO texts (\"key\", body) VALUES ($1, $2)";
    database
        .write(|tx| {
            RecordTx::within(tx, &store)?.put(&jobs, &job("a", 1))?;
            tx.execute(insert_text, &[text("a"), text("first")])
        })
        .expect("a record and a row of SQL commit together");
    let failed = database
        .write(|tx| {
            RecordTx::within(tx, &store)?.put(&jobs, &job("b", 2))?;
            tx.execute(insert_text, &[text("b"), text("second")])?;
            RecordTx::within(tx, &store)?.insert(&jobs, &job("a", 3))
        })
        .unwrap_err();
    assert_eq!(failed.kind(), ErrorKind::Conflict, "{failed}");
    assert_eq!(number(database, "SELECT count(*) FROM texts", &[]), 1);
    let counted = database
        .read(|tx| RecordTx::within(tx, &store)?.count(&jobs, &Filter::all()))
        .unwrap();
    assert_eq!(counted, 1, "both rolled back together");

    let other = maker.database().unwrap();
    let refused = other
        .read(|tx| RecordTx::within(tx, &store).map(|_| ()))
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
}

/// Two writers that cross two tables, each adding a row of SQL first: the one PostgreSQL fails
/// runs again, its first SQL rolled back, so each write's SQL row is there once.
pub fn a_retried_write_leaves_its_sql_done_once(maker: &dyn Maker) {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let left = jobs_table("left_jobs");
    let right = jobs_table("right_jobs");
    let schema = named("crossing", 1, &[&left, &right]);
    let one = maker.store(&schema).expect("the first store opens");
    let two = maker.store(&schema).expect("the second store opens");
    one.database()
        .unwrap()
        .write(|tx| tx.batch("CREATE TABLE side_log (who TEXT NOT NULL, round BIGINT NOT NULL)"))
        .unwrap();
    let rounds = 3;
    let attempts = AtomicUsize::new(0);
    for round in 0..rounds {
        let meet = Barrier::new(2);
        let results: Vec<coqui_db::Result<i64>> = std::thread::scope(|scope| {
            let writers: Vec<_> = [("one", &one, &left, &right), ("two", &two, &right, &left)]
                .into_iter()
                .map(|(who, store, first, second)| {
                    let (attempts, meet) = (&attempts, &meet);
                    scope.spawn(move || {
                        let mut tries = 0;
                        store.write(|tx| {
                            tries += 1;
                            attempts.fetch_add(1, Ordering::SeqCst);
                            tx.sql(|sql| {
                                sql.execute(
                                    "INSERT INTO side_log (who, round) VALUES ($1, $2)",
                                    &[text(who), Value::Int(round)],
                                )
                            })?;
                            tx.put(first, &job(&round.to_string(), 1))?;
                            if tries == 1 {
                                meet.wait();
                            }
                            tx.put(second, &job(&round.to_string(), 2))
                        })
                    })
                })
                .collect();
            writers
                .into_iter()
                .map(|writer| writer.join().expect("the writer does not panic"))
                .collect()
        });
        for result in results {
            result.expect("each write finishes");
        }
    }
    assert!(
        attempts.load(Ordering::SeqCst) > 2 * rounds as usize,
        "the writers met and one ran again"
    );
    let database = one.database().unwrap();
    assert_eq!(
        number(database, "SELECT count(*) FROM side_log", &[]),
        2 * rounds,
        "each write's SQL row once, however many times it ran"
    );
    assert_eq!(
        number(
            database,
            "SELECT count(*) FROM (SELECT DISTINCT who, round FROM side_log) AS once",
            &[]
        ),
        2 * rounds
    );
}

fn provider_tables() -> (Table<JobV1>, Table<JobV1>, RecordSchema) {
    let prov_a = jobs_table("prov_a");
    let prov_b = jobs_table("prov_b");
    let prov = named("prov", 1, &[&prov_a, &prov_b]);
    (prov_a, prov_b, prov)
}

pub fn retire_refuses_tables_holding_rows_unless_told(maker: &dyn Maker) {
    let (prov_a, _, prov) = provider_tables();
    let mut writer = maker.store(&core_schema()).unwrap();
    writer.attach(&prov).unwrap();
    writer.write(|tx| tx.insert(&prov_a, &job("a", 1))).unwrap();
    drop(writer);

    let store = maker.store(&core_schema()).unwrap();
    let database = store.database().unwrap();
    let refused = store.retire("prov", Retire::IfEmpty).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
    assert!(refused.to_string().contains("prov_a"), "{refused}");
    let tables = table_names(database);
    assert!(
        tables.contains("prov_a") && tables.contains("prov_b"),
        "{tables:?}"
    );
    assert_eq!(number(database, "SELECT count(*) FROM prov_a", &[]), 1);

    let retired = store.retire("prov", Retire::EvenWithRows).unwrap();
    let retired: Vec<(&str, u64)> = retired
        .iter()
        .map(|table| (table.table.as_str(), table.rows))
        .collect();
    assert_eq!(retired, [("prov_a", 1), ("prov_b", 0)]);
    let tables = table_names(database);
    assert!(
        !tables.contains("prov_a") && !tables.contains("prov_b"),
        "{tables:?}"
    );
}

pub fn retire_drops_tables_bookkeeping_and_counters(maker: &dyn Maker) {
    let (prov_a, _, prov) = provider_tables();
    let core_jobs = jobs_table("core_jobs");
    let mut writer = maker.store(&core_schema()).unwrap();
    writer.attach(&prov).unwrap();
    writer
        .write(|tx| {
            tx.insert(&core_jobs, &job("a", 1))?;
            tx.insert(&prov_a, &job("a", 1))?;
            tx.delete(&prov_a, &[text("a")])
        })
        .unwrap();
    drop(writer);

    let store = maker.store(&core_schema()).unwrap();
    let database = store.database().unwrap();
    let retired = store.retire("prov", Retire::IfEmpty).unwrap();
    let retired: Vec<(&str, u64)> = retired
        .iter()
        .map(|table| (table.table.as_str(), table.rows))
        .collect();
    assert_eq!(retired, [("prov_a", 0), ("prov_b", 0)]);
    let tables = table_names(database);
    assert!(
        !tables.contains("prov_a") && !tables.contains("prov_b") && tables.contains("core_jobs"),
        "{tables:?}"
    );
    let count = |sql: &str| number(database, sql, &[text("prov")]);
    assert_eq!(
        count("SELECT count(*) FROM coqui_db_schema WHERE name = $1"),
        0
    );
    assert_eq!(
        count("SELECT count(*) FROM coqui_db_revisions WHERE owner = $1"),
        0
    );
    assert_eq!(
        number(
            database,
            "SELECT count(*) FROM coqui_db_schema WHERE name = 'core'",
            &[]
        ),
        1
    );
    assert!(
        store.retire("prov", Retire::IfEmpty).unwrap().is_empty(),
        "a schema retired is no longer known"
    );

    let mut again = maker.store(&core_schema()).unwrap();
    again.attach(&prov).expect("a retired schema is made anew");
    assert_eq!(counter(again.database().unwrap(), "prov_a"), 0);
    assert_eq!(
        again
            .read(|tx| tx.count(&core_jobs, &Filter::all()))
            .unwrap(),
        1
    );
}

pub fn retire_refuses_a_schema_open_in_this_store(maker: &dyn Maker) {
    let (prov_a, _, prov) = provider_tables();
    let mut store = maker.store(&core_schema()).unwrap();
    store.attach(&prov).unwrap();
    for name in ["prov", "core"] {
        let refused = store.retire(name, Retire::EvenWithRows).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Usage, "{name}: {refused}");
        assert!(refused.to_string().contains(name), "{refused}");
    }
    store.write(|tx| tx.insert(&prov_a, &job("a", 1))).unwrap();
    let tables = table_names(store.database().unwrap());
    assert!(
        tables.contains("prov_a") && tables.contains("core_jobs"),
        "{tables:?}"
    );
}

pub fn retire_leaves_other_schemas_tables_alone(maker: &dyn Maker) {
    let items = jobs_table("prov_items");
    let items_v2 = jobs_table("prov_items_v2");
    let core_jobs = jobs_table("core_jobs");
    let mut store = maker.store(&core_schema()).unwrap();
    store.attach(&named("prov", 1, &[&items])).unwrap();
    store.attach(&named("prov_v2", 1, &[&items_v2])).unwrap();
    store
        .write(|tx| {
            tx.insert(&core_jobs, &job("a", 1))?;
            tx.insert(&items, &job("a", 1))?;
            tx.insert(&items_v2, &job("a", 1))
        })
        .unwrap();
    let database = maker.database().unwrap();
    database
        .write(|tx| {
            tx.batch("CREATE TABLE prov_items_old (\"key\" TEXT PRIMARY KEY)")?;
            tx.execute("INSERT INTO prov_items_old (\"key\") VALUES ('a')", &[])
        })
        .unwrap();
    drop(store);

    let mut store = maker.store(&core_schema()).unwrap();
    store.attach(&named("prov_v2", 1, &[&items_v2])).unwrap();
    let before = (
        counter(&database, "prov_items_v2"),
        counter(&database, "core_jobs"),
    );
    let retired = store.retire("prov", Retire::EvenWithRows).unwrap();
    let retired: Vec<(&str, u64)> = retired
        .iter()
        .map(|table| (table.table.as_str(), table.rows))
        .collect();
    assert_eq!(retired, [("prov_items", 1)]);
    let tables = table_names(&database);
    assert!(!tables.contains("prov_items"), "{tables:?}");
    for table in ["prov_items_v2", "prov_items_old", "core_jobs"] {
        assert!(tables.contains(table), "{table}: {tables:?}");
        assert_eq!(
            number(&database, &format!("SELECT count(*) FROM {table}"), &[]),
            1,
            "{table} keeps its row"
        );
    }
    assert_eq!(
        (
            counter(&database, "prov_items_v2"),
            counter(&database, "core_jobs")
        ),
        before,
        "the other schemas' counters stay"
    );
    store
        .write(|tx| tx.insert(&items_v2, &job("b", 1)))
        .expect("the other schema goes on");
}

pub fn delete_where_counts_and_moves_the_revision_once(maker: &dyn Maker) {
    let table = items();
    let store = maker.store(&schema_of(1, &[&table])).unwrap();
    let database = store.database().unwrap();
    store
        .write(|tx| {
            for n in 1..=5 {
                tx.insert(&table, &item(&format!("k{n}"), n, None, "x", false, b""))?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let before = counter(database, "items");
    let removed = store
        .write(|tx| {
            Ok::<_, Error>((
                tx.delete_where(&table, &Filter::le("n", 2))?,
                tx.delete_where(&table, &Filter::eq("n", 5))?,
            ))
        })
        .unwrap();
    assert_eq!(removed, (2, 1));
    assert_eq!(
        counter(database, "items"),
        before + 1,
        "one move for the transaction"
    );
    let left = store
        .read(|tx| tx.find(&table, &Filter::all(), &Order::by_key(), 9))
        .unwrap();
    assert_eq!(keys(&left), ["k3", "k4"]);

    let none = store
        .write(|tx| tx.delete_where(&table, &Filter::eq("n", 99)))
        .unwrap();
    assert_eq!(none, 0);
    assert_eq!(
        counter(database, "items"),
        before + 1,
        "nothing deleted, nothing moved"
    );

    let before = database.stats().statements;
    let unknown = store
        .read(|tx| tx.delete_where(&table, &Filter::eq("nope", 1)))
        .unwrap_err();
    assert_eq!(unknown.kind(), ErrorKind::Usage, "{unknown}");
    assert_eq!(database.stats().statements, before, "nothing sent");
    let read_only = store
        .read(|tx| tx.delete_where(&table, &Filter::eq("n", 3)))
        .unwrap_err();
    assert_eq!(read_only.kind(), ErrorKind::Usage, "{read_only}");
    assert_eq!(
        store.read(|tx| tx.count(&table, &Filter::all())).unwrap(),
        2
    );
}

/// What makes a record table's state: its key's name with the table's own replaced by `<t>`,
/// and the default of its revision column.
fn table_state(database: &coqui_db::Database, table: &str) -> (String, Option<String>) {
    let (key, default) = match database.dialect() {
        coqui_db::Dialect::Postgres => (
            "SELECT con.conname::text FROM pg_catalog.pg_constraint con \
             JOIN pg_catalog.pg_class c ON c.oid = con.conrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = current_schema() AND c.relname::text = $1 AND con.contype = 'p'",
            "SELECT column_default::text FROM information_schema.columns \
             WHERE table_schema = current_schema() AND table_name::text = $1 \
             AND column_name::text = 'coqui_db_revision'",
        ),
        _ => (
            "SELECT name FROM pragma_index_list($1) WHERE origin = 'pk'",
            "SELECT dflt_value FROM pragma_table_info($1) WHERE name = 'coqui_db_revision'",
        ),
    };
    let key = database.read_one(key, &[text(table)]).unwrap()[0]
        .text(0)
        .unwrap()
        .replace(table, "<t>");
    let default = database.read_one(default, &[text(table)]).unwrap()[0]
        .opt_text(0)
        .unwrap();
    (key, default)
}

pub fn a_copied_table_ends_as_a_made_and_an_adopted_one(maker: &dyn Maker) {
    let database = maker.database().unwrap();
    drop(
        maker
            .store(&named(
                "made",
                1,
                &[&Table::new::<TaskV2>("made_tasks").key(&["key"])],
            ))
            .unwrap(),
    );
    put_tasks(maker, &[("a", "1")]);
    drop(maker.store(&tasks_v2(parse_task)).expect("the copy runs"));
    let text_type = bytewise_text(&database);
    database
        .write(|tx| {
            tx.batch(&format!(
                "CREATE TABLE adopted_tasks (\"key\" {text_type} PRIMARY KEY, \"n\" BIGINT NOT NULL)"
            ))
        })
        .unwrap();
    let adopted = RecordSchema::builder("adopted", 1)
        .table(&Table::new::<TaskV2>("adopted_tasks").key(&["key"]))
        .existing(1, &["adopted_tasks"])
        .build()
        .unwrap();
    drop(maker.store(&adopted).expect("the table is adopted"));

    let made = table_state(&database, "made_tasks");
    let expected_key = match database.dialect() {
        coqui_db::Dialect::Postgres => "<t>_pkey",
        _ => "sqlite_autoindex_<t>_1",
    };
    assert_eq!(made, (expected_key.to_owned(), Some("0".to_owned())));
    for table in ["tasks", "adopted_tasks"] {
        assert_eq!(table_state(&database, table), made, "{table}");
    }
    for table in ["made_tasks", "tasks", "adopted_tasks"] {
        database
            .write(|tx| {
                tx.execute(
                    &format!("INSERT INTO {table} (\"key\", \"n\") VALUES ('sql', 5)"),
                    &[],
                )
            })
            .unwrap_or_else(|error| panic!("{table}: {error}"));
        assert_eq!(
            number(
                &database,
                &format!("SELECT coqui_db_revision FROM {table} WHERE \"key\" = 'sql'"),
                &[]
            ),
            0,
            "{table}: a row SQL writes without the revision is at revision 0"
        );
    }
}

/// A table made without this crate whose rows a copy into the same name converts.
fn odd_tasks(name: &str, index: bool, dropping: &[&str]) -> RecordSchema {
    let into = Table::new::<TaskV2>(name).key(&["key"]);
    let into = if index { into.index(&["n"]) } else { into };
    let copy = Step::copy(&Table::new::<TaskV1>(name).key(&["key"]), name, parse_task);
    let copy = if dropping.is_empty() {
        copy
    } else {
        copy.dropping(dropping)
    };
    RecordSchema::builder(name, 2)
        .table(&into)
        .step(2, copy)
        .existing(1, &[name])
        .build()
        .unwrap()
}

pub fn a_copy_refuses_to_drop_what_the_old_table_held(maker: &dyn Maker) {
    let database = maker.database().unwrap();
    let postgres = database.dialect() == coqui_db::Dialect::Postgres;
    let unique_name = if postgres {
        "odd_unique_n_key"
    } else {
        "sqlite_autoindex_odd_unique_2"
    };
    let cases = [
        (
            "odd_index",
            "\"key\" TEXT PRIMARY KEY, \"n\" TEXT NOT NULL",
            Some("CREATE INDEX odd_index_n ON odd_index (\"n\")"),
            "index odd_index_n",
            "odd_index_n",
        ),
        (
            "odd_unique",
            "\"key\" TEXT PRIMARY KEY, \"n\" TEXT NOT NULL, \
             CONSTRAINT odd_unique_n_key UNIQUE (\"n\")",
            None,
            "UNIQUE constraint",
            unique_name,
        ),
        (
            "odd_generated",
            "\"key\" TEXT PRIMARY KEY, \"n\" TEXT NOT NULL, \
             \"len\" INTEGER GENERATED ALWAYS AS (length(\"n\")) STORED",
            None,
            "generated column len",
            "len",
        ),
    ];
    for (name, columns, extra, said, dropped) in cases {
        database
            .write(|tx| {
                tx.batch(&format!("CREATE TABLE {name} ({columns})"))?;
                if let Some(extra) = extra {
                    tx.batch(extra)?;
                }
                tx.execute(
                    &format!("INSERT INTO {name} (\"key\", \"n\") VALUES ('a', '12')"),
                    &[],
                )
            })
            .unwrap();
        let refused = maker.store(&odd_tasks(name, false, &[])).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Usage, "{name}: {refused}");
        let message = refused.to_string();
        assert!(
            message.contains(said) && message.contains(dropped),
            "{name}: {message}"
        );
        assert_eq!(
            number(&database, &format!("SELECT count(*) FROM {name}"), &[]),
            1,
            "{name}: the table is left as it was"
        );
        assert!(
            !table_names(&database)
                .iter()
                .any(|t| t.starts_with("coqui_db_copy_")),
            "{name}: nothing of the copy is left"
        );

        let store = maker
            .store(&odd_tasks(name, false, &[dropped]))
            .unwrap_or_else(|error| panic!("{name}: dropping {dropped}: {error}"));
        let table = Table::new::<TaskV2>(name).key(&["key"]);
        let row = store
            .read(|tx| tx.get(&table, &[text("a")]))
            .unwrap()
            .expect("the row is copied");
        assert_eq!(row.row.n, 12);
    }

    database
        .write(|tx| {
            tx.batch(
                "CREATE TABLE odd_carried (\"key\" TEXT PRIMARY KEY, \"n\" TEXT NOT NULL); \
                 CREATE INDEX odd_carried_n ON odd_carried (\"n\")",
            )
        })
        .unwrap();
    maker
        .store(&odd_tasks("odd_carried", true, &[]))
        .expect("an index the new table declares is carried over");

    let refused = RecordSchema::builder("test", 2)
        .table(&tasks_v1())
        .step(2, Step::add_table("tasks").dropping(&["x"]))
        .build()
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
}

/// The rows of `table`, counted by SQL.
fn rows_of(database: &coqui_db::Database, table: &str) -> i64 {
    number(database, &format!("SELECT count(*) FROM \"{table}\""), &[])
}

pub fn a_name_in_other_case_is_not_another_table(maker: &dyn Maker) {
    let core_jobs = jobs_table("Jobs");
    let store = maker
        .store(&named("core", 1, &[&core_jobs]))
        .expect("core opens");
    store
        .write(|tx| tx.insert(&core_jobs, &job("a", 1)))
        .unwrap();
    let database = store.database().unwrap();

    let prov = named("prov", 1, &[&jobs_table("jobs")]);
    let refused = maker.store(&prov).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
    assert!(refused.to_string().contains("Jobs"), "{refused}");
    let mut bystander = maker
        .store(&named("bystander", 1, &[&jobs_table("bystander_jobs")]))
        .unwrap();
    let refused = bystander.attach(&prov).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");

    assert_eq!(
        number(
            database,
            "SELECT count(*) FROM coqui_db_revisions WHERE owner = 'prov'",
            &[]
        ),
        0,
        "prov counts no table"
    );
    assert_eq!(
        store
            .read(|tx| tx.count(&core_jobs, &Filter::all()))
            .unwrap(),
        1,
        "core keeps its row"
    );
}

pub fn retire_never_drops_a_table_counted_for_another_schema_in_other_case(maker: &dyn Maker) {
    let core_jobs = jobs_table("Jobs");
    let store = maker
        .store(&named("core", 1, &[&core_jobs]))
        .expect("core opens");
    store
        .write(|tx| tx.insert(&core_jobs, &job("a", 1)))
        .unwrap();
    let database = store.database().unwrap();
    // What an earlier release let a second schema record beside core's table.
    database
        .write(|tx| {
            tx.execute(
                "INSERT INTO coqui_db_revisions (tbl, owner, revision) VALUES ('jobs', 'prov', 0)",
                &[],
            )?;
            tx.execute(
                "INSERT INTO coqui_db_schema (name, version) VALUES ('prov', 1)",
                &[],
            )
        })
        .unwrap();

    for rows in [Retire::IfEmpty, Retire::EvenWithRows] {
        let refused = store.retire("prov", rows).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
    }
    assert!(table_names(database).contains("jobs"));
    assert_eq!(rows_of(database, "Jobs"), 1, "core's table keeps its row");
    assert_eq!(
        store
            .read(|tx| tx.count(&core_jobs, &Filter::all()))
            .unwrap(),
        1
    );
}

pub fn a_copy_from_a_name_in_other_case_is_refused(maker: &dyn Maker) {
    let core_tasks = jobs_table("core_tasks");
    let store = maker
        .store(&named("core", 1, &[&core_tasks]))
        .expect("core opens");
    store
        .write(|tx| tx.insert(&core_tasks, &job("a", 1)))
        .unwrap();
    let database = store.database().unwrap();

    let thief = RecordSchema::builder("thief", 2)
        .existing(1, &["CORE_TASKS"])
        .table(&jobs_table("thief_tasks"))
        .step(2, Step::copy(&jobs_table("CORE_TASKS"), "thief_tasks", Ok))
        .build()
        .unwrap();
    let refused = maker.store(&thief).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");

    let tables = table_names(database);
    assert!(tables.contains("core_tasks"), "{tables:?}");
    assert!(!tables.contains("thief_tasks"), "{tables:?}");
    assert_eq!(rows_of(database, "core_tasks"), 1, "core keeps its row");
    assert_eq!(
        number(
            database,
            "SELECT count(*) FROM coqui_db_schema WHERE name = 'thief'",
            &[]
        ),
        0
    );
}

pub fn a_copy_in_place_can_change_the_letter_case_of_its_own_table(maker: &dyn Maker) {
    let shift = jobs_table("Shift");
    let store = maker
        .store(&named("core", 1, &[&shift]))
        .expect("core opens");
    store.write(|tx| tx.insert(&shift, &job("a", 1))).unwrap();
    drop(store);

    let lower = jobs_table("shift");
    let renamed = RecordSchema::builder("core", 2)
        .table(&lower)
        .step(2, Step::copy(&jobs_table("Shift"), "shift", Ok))
        .build()
        .unwrap();
    let store = maker.store(&renamed).expect("the copy renames the table");
    store
        .write(|tx| tx.insert(&lower, &job("b", 2)))
        .expect("the counter follows the new spelling");
    assert_eq!(
        store.read(|tx| tx.count(&lower, &Filter::all())).unwrap(),
        2
    );
}

pub fn a_write_whose_statement_failed_does_not_answer_ok(maker: &dyn Maker) {
    let jobs = jobs_table("jobs");
    let store = maker.store(&schema_of(1, &[&jobs])).unwrap();
    let database = store.database().unwrap();
    database
        .write(|tx| tx.batch("CREATE TABLE side (n BIGINT NOT NULL)"))
        .unwrap();

    let swallowed = store.write(|tx| {
        tx.put(&jobs, &job("a", 1))?;
        let _ = tx.sql(|sql| sql.execute("INSERT INTO nowhere (n) VALUES (1)", &[]));
        Ok::<_, Error>("work said Ok")
    });
    let failed = swallowed.unwrap_err();
    assert!(failed.to_string().contains("rolled back"), "{failed}");
    assert_eq!(
        store.read(|tx| tx.count(&jobs, &Filter::all())).unwrap(),
        0,
        "the record went with the transaction"
    );

    let within = database.write(|tx| {
        RecordTx::within(tx, &store)?.put(&jobs, &job("b", 1))?;
        tx.execute("INSERT INTO side (n) VALUES (1)", &[])?;
        let _ = tx.query("SELECT n FROM nowhere", &[]);
        Ok::<_, Error>(())
    });
    within.unwrap_err();
    assert_eq!(rows_of(database, "side"), 0);
    assert_eq!(rows_of(database, "jobs"), 0);

    // A read that let a failure go answers what it read.
    let read = database.read(|tx| {
        let _ = tx.query("SELECT n FROM nowhere", &[]);
        Ok::<_, Error>(7)
    });
    assert_eq!(read.unwrap(), 7);
}

/// Two writers update two rows of plain SQL in opposite orders through `RecordTx::sql` and let
/// every failure go: the one PostgreSQL fails for the deadlock still runs again.
pub fn a_contended_statement_let_go_still_runs_the_write_again(maker: &dyn Maker) {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let jobs = jobs_table("jobs");
    let one = maker.store(&schema_of(1, &[&jobs])).unwrap();
    let two = maker.store(&schema_of(1, &[&jobs])).unwrap();
    let database = one.database().unwrap();
    database
        .write(|tx| {
            tx.batch("CREATE TABLE tally (\"key\" TEXT PRIMARY KEY, n BIGINT NOT NULL)")?;
            tx.execute(
                "INSERT INTO tally (\"key\", n) VALUES ('a', 0), ('b', 0)",
                &[],
            )
        })
        .unwrap();
    let bump = "UPDATE tally SET n = n + 1 WHERE \"key\" = $1";
    let rounds: i64 = 3;
    let attempts = AtomicUsize::new(0);
    for _ in 0..rounds {
        let meet = Barrier::new(2);
        let results: Vec<coqui_db::Result<()>> = std::thread::scope(|scope| {
            let writers: Vec<_> = [(&one, "a", "b"), (&two, "b", "a")]
                .into_iter()
                .map(|(store, first, second)| {
                    let (attempts, meet) = (&attempts, &meet);
                    scope.spawn(move || {
                        let mut tries = 0;
                        store.write(|tx| {
                            tries += 1;
                            attempts.fetch_add(1, Ordering::SeqCst);
                            tx.sql(|sql| {
                                let _ = sql.execute(bump, &[text(first)]);
                                Ok(())
                            })?;
                            if tries == 1 {
                                meet.wait();
                            }
                            tx.sql(|sql| {
                                let _ = sql.execute(bump, &[text(second)]);
                                Ok(())
                            })
                        })
                    })
                })
                .collect();
            writers
                .into_iter()
                .map(|writer| writer.join().expect("the writer does not panic"))
                .collect()
        });
        for result in results {
            result.expect("each write finishes");
        }
    }
    assert!(
        attempts.load(Ordering::SeqCst) > 2 * rounds as usize,
        "the writers met and one ran again"
    );
    assert_eq!(
        number(database, "SELECT CAST(sum(n) AS BIGINT) FROM tally", &[]),
        4 * rounds,
        "every write's updates once"
    );
}

/// A removal and a write of one table, crossing on a row: neither waits on the other in a
/// circle, so neither fails and neither runs again.
pub fn a_removal_and_a_write_of_one_table_never_deadlock(maker: &dyn Maker) {
    use std::sync::Barrier;
    use std::time::Duration;

    let jobs = jobs_table("jobs");
    let one = maker.store(&schema_of(1, &[&jobs])).unwrap();
    let two = maker.store(&schema_of(1, &[&jobs])).unwrap();
    for removal_within in [false, true] {
        one.write(|tx| {
            tx.delete(&jobs, &[text("a")])?;
            tx.put(&jobs, &job("r", 0))
        })
        .unwrap();
        let meet = Barrier::new(2);
        let (written, removed) = std::thread::scope(|scope| {
            let meet = &meet;
            let (jobs, one, two) = (&jobs, &one, &two);
            // The writer takes the table's counter, waits for the remover to start, then
            // writes the row the remover removes.
            let writer = scope.spawn(move || {
                let mut runs = 0;
                let put_both = |tx: &mut RecordTx<'_>, runs: &mut i32| -> coqui_db::Result<i64> {
                    *runs += 1;
                    tx.put(jobs, &job("a", 1))?;
                    if *runs == 1 {
                        meet.wait();
                        std::thread::sleep(Duration::from_millis(300));
                    }
                    tx.put(jobs, &job("r", 1))
                };
                let result = if removal_within {
                    one.write(|tx| put_both(tx, &mut runs))
                } else {
                    let database = one.database().unwrap();
                    database.write(|tx| put_both(&mut RecordTx::within(tx, one)?, &mut runs))
                };
                (result, runs)
            });
            let remover = scope.spawn(move || {
                let mut runs = 0;
                let remove = |tx: &mut RecordTx<'_>, runs: &mut i32| -> coqui_db::Result<u64> {
                    *runs += 1;
                    if *runs == 1 {
                        meet.wait();
                    }
                    tx.delete_where(jobs, &Filter::eq("key", "r"))
                };
                let result = if removal_within {
                    let database = two.database().unwrap();
                    database.write(|tx| remove(&mut RecordTx::within(tx, two)?, &mut runs))
                } else {
                    two.write(|tx| remove(tx, &mut runs))
                };
                (result, runs)
            });
            (
                writer.join().expect("the writer does not panic"),
                remover.join().expect("the remover does not panic"),
            )
        });
        let (written, written_runs) = written;
        let (removed, removed_runs) = removed;
        written.expect("the write finishes");
        removed.expect("the removal finishes");
        assert_eq!(
            (written_runs, removed_runs),
            (1, 1),
            "neither ran again (removal within: {removal_within})"
        );
    }
}

pub fn retire_refuses_while_a_table_outside_refers_to_one(maker: &dyn Maker) {
    let (prov_a, _, prov) = provider_tables();
    let mut writer = maker.store(&core_schema()).unwrap();
    writer.attach(&prov).unwrap();
    writer.write(|tx| tx.insert(&prov_a, &job("a", 1))).unwrap();
    drop(writer);
    let store = maker.store(&core_schema()).unwrap();
    let database = store.database().unwrap();
    database
        .write(|tx| {
            tx.batch(
                "CREATE TABLE child (\"key\" TEXT PRIMARY KEY \
                 REFERENCES prov_a (\"key\") ON DELETE CASCADE)",
            )?;
            tx.execute("INSERT INTO child (\"key\") VALUES ('a')", &[])
        })
        .unwrap();

    let refused = store.retire("prov", Retire::EvenWithRows).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
    assert!(refused.to_string().contains("child"), "{refused}");
    let tables = table_names(database);
    assert!(
        tables.contains("prov_a") && tables.contains("prov_b"),
        "{tables:?}"
    );
    assert_eq!(rows_of(database, "child"), 1, "the child keeps its row");
    assert_eq!(rows_of(database, "prov_a"), 1);
}

pub fn delete_where_refuses_no_criteria_and_delete_all_empties(maker: &dyn Maker) {
    let table = items();
    let store = maker.store(&schema_of(1, &[&table])).unwrap();
    let database = store.database().unwrap();
    store
        .write(|tx| {
            for n in 1..=3 {
                tx.insert(&table, &item(&format!("k{n}"), n, None, "x", false, b""))?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let before = counter(database, "items");
    for empty in [
        Filter::all(),
        Filter::default(),
        Filter::all().and(Filter::all()),
        Filter::eq("n", 1).or(Filter::all()),
    ] {
        let refused = store
            .write(|tx| tx.delete_where(&table, &empty))
            .unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
        assert!(refused.to_string().contains("delete_all"), "{refused}");
    }
    assert_eq!(rows_of(database, "items"), 3, "no filter removed a row");
    assert_eq!(counter(database, "items"), before);

    let read_only = store.read(|tx| tx.delete_all(&table)).unwrap_err();
    assert_eq!(read_only.kind(), ErrorKind::Usage, "{read_only}");
    assert_eq!(store.write(|tx| tx.delete_all(&table)).unwrap(), 3);
    assert_eq!(rows_of(database, "items"), 0);
    assert_eq!(counter(database, "items"), before + 1);
    assert_eq!(store.write(|tx| tx.delete_all(&table)).unwrap(), 0);
    assert_eq!(
        counter(database, "items"),
        before + 1,
        "nothing removed, nothing moved"
    );
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Queued {
    pub what: String,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct QueuedV2 {
    pub what: String,
    #[map(default = 0)]
    pub tries: i64,
}

fn queued(what: &str) -> Queued {
    Queued {
        what: what.to_owned(),
    }
}

fn queue(name: &str) -> Table<Queued> {
    Table::new::<Queued>(name).assigned_key("id")
}

fn whats(rows: &[Stored<Queued>]) -> Vec<&str> {
    rows.iter().map(|row| row.row.what.as_str()).collect()
}

pub fn an_assigned_key_follows_insertion_and_is_never_reused(maker: &dyn Maker) {
    let table = queue("queue");
    let keyed = jobs_table("jobs");
    assert!(table.key_columns().all(|column| column.is_assigned()));
    let schema = RecordSchema::builder("test", 1)
        .table(&table)
        .table(&keyed)
        .build()
        .unwrap();
    let store = maker.store(&schema).expect("the store opens");
    let first: Vec<Assigned> = store
        .write(|tx| {
            ["a", "b", "c"]
                .into_iter()
                .map(|what| tx.insert_assigned(&table, &queued(what)))
                .collect::<coqui_db::Result<Vec<_>>>()
        })
        .unwrap();
    assert!(
        first.windows(2).all(|pair| pair[0].key < pair[1].key),
        "{first:?}"
    );
    assert!(
        first
            .iter()
            .all(|added| added.revision == first[0].revision)
    );
    let d = store
        .write(|tx| tx.insert_assigned(&table, &queued("d")))
        .unwrap();
    assert!(d.key > first[2].key && d.revision > first[0].revision);
    let all = store
        .read(|tx| tx.find(&table, &Filter::all(), &Order::by_key(), 99))
        .unwrap();
    assert_eq!(
        whats(&all),
        ["a", "b", "c", "d"],
        "keys in the order rows came"
    );
    assert_eq!(all[3].key, vec![Value::Int(d.key)]);
    assert_eq!(
        store
            .read(|tx| tx.count(&table, &Filter::ge("id", d.key)))
            .unwrap(),
        1,
        "the key is a column filters name"
    );

    assert!(
        store
            .write(|tx| tx.delete(&table, &[Value::Int(d.key)]))
            .unwrap()
    );
    let e = store
        .write(|tx| tx.insert_assigned(&table, &queued("e")))
        .unwrap();
    assert!(e.key > d.key, "a deleted row's key is not assigned again");

    let given = e.key + 100;
    store
        .write(|tx| tx.put_at(&table, &[Value::Int(given)], &queued("given")))
        .unwrap();
    store
        .write(|tx| tx.insert_at(&table, &[Value::Int(given + 1)], &queued("given too")))
        .unwrap();
    let f = store
        .write(|tx| tx.insert_assigned(&table, &queued("f")))
        .unwrap();
    assert!(f.key > given + 1, "{} follows the keys given", f.key);
    let taken = store
        .write(|tx| tx.insert_at(&table, &[Value::Int(given)], &queued("again")))
        .unwrap_err();
    assert_eq!(taken.kind(), ErrorKind::Conflict, "{taken}");

    let unkeyed = store
        .write(|tx| tx.insert(&table, &queued("x")))
        .unwrap_err();
    assert_eq!(unkeyed.kind(), ErrorKind::Usage, "{unkeyed}");
    assert!(unkeyed.to_string().contains("insert_assigned"), "{unkeyed}");
    let not_assigned = store
        .write(|tx| tx.insert_assigned(&keyed, &job("a", 1)))
        .unwrap_err();
    assert_eq!(not_assigned.kind(), ErrorKind::Usage, "{not_assigned}");
    let read_only = store
        .read(|tx| tx.insert_assigned(&table, &queued("x")))
        .unwrap_err();
    assert_eq!(read_only.kind(), ErrorKind::Usage, "{read_only}");
    drop(store);

    let store = maker.store(&schema).expect("the store opens again");
    let g = store
        .write(|tx| tx.insert_assigned(&table, &queued("g")))
        .unwrap();
    assert!(g.key > f.key);
    let got = store
        .read(|tx| tx.get(&table, &[Value::Int(g.key)]))
        .unwrap()
        .unwrap();
    assert_eq!(got.row, queued("g"));

    // An assigned insert whose statement fails fails the write, though the work let it go.
    store
        .database()
        .unwrap()
        .write(|tx| tx.batch("CREATE UNIQUE INDEX queue_what ON queue (what)"))
        .unwrap();
    let failed = store
        .write(|tx| {
            tx.insert_assigned(&table, &queued("h"))?;
            assert!(tx.insert_assigned(&table, &queued("h")).is_err());
            Ok::<_, Error>(())
        })
        .unwrap_err();
    assert_eq!(failed.kind(), ErrorKind::Conflict, "{failed}");
    assert_eq!(
        store
            .read(|tx| tx.count(&table, &Filter::eq("what", "h")))
            .unwrap(),
        0,
        "the write rolled back"
    );

    let refused = RecordSchema::builder("test", 1)
        .table(&queue("other").key(&["what"]))
        .build()
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
}

pub fn a_copy_keeps_assigned_keys_and_assigns_past_them(maker: &dyn Maker) {
    let v1 = queue("queue");
    let plain = Table::new::<Queued>("plain").key_column("id", ColumnKind::Int);
    let schema = RecordSchema::builder("test", 1)
        .table(&v1)
        .table(&plain)
        .build()
        .unwrap();
    let store = maker.store(&schema).unwrap();
    let added: Vec<Assigned> = store
        .write(|tx| {
            tx.put_at(&plain, &[Value::Int(5)], &queued("five"))?;
            ["a", "b", "c"]
                .into_iter()
                .map(|what| tx.insert_assigned(&v1, &queued(what)))
                .collect::<coqui_db::Result<Vec<_>>>()
        })
        .unwrap();
    store
        .write(|tx| tx.delete(&v1, &[Value::Int(added[2].key)]))
        .unwrap();
    drop(store);

    let v2 = Table::new::<QueuedV2>("queue").assigned_key("id");
    let plain_v2 = queue("plain");
    let copy_queue = Step::copy(&v1, "queue", Ok);
    let lacking = RecordSchema::builder("test", 2)
        .table(&v2)
        .table(&plain_v2)
        .step(2, copy_queue.clone())
        .build()
        .unwrap();
    let refused = maker.store(&lacking).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::SchemaLacking, "{refused}");
    assert!(
        refused.to_string().contains("not assigned by the database"),
        "{refused}"
    );

    let schema = RecordSchema::builder("test", 2)
        .table(&v2)
        .table(&plain_v2)
        .step(2, copy_queue)
        .step(2, Step::copy(&plain, "plain", Ok))
        .build()
        .unwrap();
    let store = maker.store(&schema).expect("the copies run");
    let kept = store
        .read(|tx| tx.find(&v2, &Filter::all(), &Order::by_key(), 9))
        .unwrap();
    let kept: Vec<(Vec<Value>, String, i64)> = kept
        .into_iter()
        .map(|row| (row.key, row.row.what, row.row.tries))
        .collect();
    assert_eq!(
        kept,
        [
            (vec![Value::Int(added[0].key)], "a".to_owned(), 0),
            (vec![Value::Int(added[1].key)], "b".to_owned(), 0),
        ]
    );
    let next = store
        .write(|tx| {
            tx.insert_assigned(
                &v2,
                &QueuedV2 {
                    what: "d".to_owned(),
                    tries: 1,
                },
            )
        })
        .unwrap();
    assert!(
        next.key > added[2].key,
        "the copy keeps what the old table assigned taken"
    );
    let after_five = store
        .write(|tx| tx.insert_assigned(&plain_v2, &queued("six")))
        .unwrap();
    assert!(after_five.key > 5, "{}", after_five.key);
    let database = store.database().unwrap();
    if database.dialect() == coqui_db::Dialect::Postgres {
        let sequence = database
            .read_one("SELECT pg_get_serial_sequence('queue', 'id')", &[])
            .unwrap()[0]
            .text(0)
            .unwrap();
        assert!(sequence.ends_with(".queue_id_seq"), "{sequence}");
    }
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Live {
    pub latency: i64,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Form {
    pub temporality: String,
    pub structure: String,
    pub live: Option<Live>,
    #[map(default)]
    pub toc: Vec<String>,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Part {
    pub layer: String,
    pub key: String,
    pub at: Option<Timestamp>,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Thing {
    pub id: String,
    pub form: Form,
    pub part_of: Option<Part>,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Loose {
    pub note: Option<String>,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Holder {
    pub id: String,
    pub loose: Option<Loose>,
    pub list: Vec<Loose>,
}

fn things(flat: bool) -> Table<Thing> {
    let table = Table::new::<Thing>("things").key(&["id"]);
    if flat {
        table
            .flatten("form")
            .flatten("form_live")
            .flatten("part_of")
            .index(&["form_structure"])
    } else {
        table
    }
}

fn thing(id: &str, structure: &str, latency: Option<i64>, layer: Option<&str>) -> Thing {
    Thing {
        id: id.to_owned(),
        form: Form {
            temporality: "static".to_owned(),
            structure: structure.to_owned(),
            live: latency.map(|latency| Live { latency }),
            toc: vec![format!("{id} toc")],
        },
        part_of: layer.map(|layer| Part {
            layer: layer.to_owned(),
            key: format!("{id} key"),
            at: (id == "b").then(|| at(1_766_000_000, 0)),
        }),
    }
}

fn thing_ids(rows: &[Stored<Thing>]) -> Vec<&str> {
    rows.iter().map(|row| row.row.id.as_str()).collect()
}

pub fn a_flattened_field_is_a_column_per_field(maker: &dyn Maker) {
    let table = things(true);
    let columns: Vec<(&str, ColumnKind, bool)> = table
        .columns()
        .iter()
        .map(|column| (column.name(), column.kind(), column.is_nullable()))
        .collect();
    use ColumnKind::*;
    assert_eq!(
        columns,
        [
            ("id", Text, false),
            ("form_temporality", Text, false),
            ("form_structure", Text, false),
            ("form_live_latency", Int, true),
            ("form_toc", Nested, false),
            ("part_of_layer", Text, true),
            ("part_of_key", Text, true),
            ("part_of_at", Timestamp, true),
        ]
    );
    let store = maker.store(&schema_of(1, &[&table])).unwrap();
    let rows = [
        thing("a", "sequence", Some(40), None),
        thing("b", "stream", None, Some("enricher")),
        thing("c", "sequence", Some(10), Some("person")),
    ];
    store
        .write(|tx| {
            for row in &rows {
                tx.insert(&table, row)?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    for row in &rows {
        let got = store
            .read(|tx| tx.get(&table, &[text(&row.id)]))
            .unwrap()
            .unwrap();
        assert_eq!(&got.row, row);
    }
    let find = |filter: Filter, order: Order| {
        store
            .read(|tx| tx.find(&table, &filter, &order, 9))
            .unwrap()
    };
    assert_eq!(
        thing_ids(&find(
            Filter::eq("form_structure", "sequence"),
            Order::by_key()
        )),
        ["a", "c"]
    );
    assert_eq!(
        thing_ids(&find(Filter::is_null("part_of_layer"), Order::by_key())),
        ["a"]
    );
    assert_eq!(
        thing_ids(&find(
            Filter::eq("part_of_layer", "person").or(Filter::is_null("form_live_latency")),
            Order::by_key()
        )),
        ["b", "c"]
    );
    assert_eq!(
        thing_ids(&find(Filter::all(), Order::desc("form_live_latency"))),
        ["a", "c", "b"]
    );
    assert_eq!(
        thing_ids(&find(Filter::gt("part_of_at", 0), Order::by_key())),
        ["b"]
    );

    let raw = store
        .database()
        .unwrap()
        .read_one(
            "SELECT form_structure, form_live_latency, part_of_key FROM things WHERE id = 'c'",
            &[],
        )
        .unwrap();
    assert_eq!(
        raw[0].clone().into_values(),
        [text("sequence"), Value::Int(10), text("c key")],
        "SQL reads the columns by their names"
    );
    assert!(stored_type(&store, "things", "form_live_latency").contains("int"));

    let schema = Thing::schema().unwrap();
    let loose = Table::from_schema("things", SchemaRef::new(&schema).unwrap())
        .key(&["id"])
        .flatten("form")
        .flatten("form_live")
        .flatten("part_of")
        .index(&["form_structure"]);
    let form = thing("d", "sequence", None, None).form.to_value().unwrap();
    let value = map(vec![
        ("id", "d".into()),
        ("form", form),
        ("part_of", map(vec![("key", "k".into())])),
    ]);
    let refused = store.write(|tx| tx.insert(&loose, &value)).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::InvalidData, "{refused}");
    assert!(refused.to_string().contains("part_of_layer"), "{refused}");

    for (built, said) in [
        (
            Table::new::<Holder>("holders").key(&["id"]).flatten("list"),
            "list",
        ),
        (
            Table::new::<Holder>("holders")
                .key(&["id"])
                .flatten("loose"),
            "loose",
        ),
        (
            Table::new::<Holder>("holders").key(&["id"]).flatten("nope"),
            "nope",
        ),
    ] {
        let refused = RecordSchema::builder("test", 1)
            .table(&built)
            .build()
            .unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
        assert!(refused.to_string().contains(said), "{said}: {refused}");
    }
    let text_field = Table::new::<Thing>("things")
        .key(&["id"])
        .flatten("form")
        .flatten("form_temporality");
    let refused = RecordSchema::builder("test", 1)
        .table(&text_field)
        .build()
        .unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("form_temporality is not a map"),
        "{refused}"
    );
}

pub fn turning_flatten_on_and_off_is_a_copy_step(maker: &dyn Maker) {
    let nested = things(false);
    let flat = things(true);
    let rows = [
        thing("a", "sequence", Some(40), None),
        thing("b", "stream", None, Some("enricher")),
    ];
    let store = maker.store(&schema_of(1, &[&nested])).unwrap();
    store
        .write(|tx| {
            for row in &rows {
                tx.insert(&nested, row)?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    drop(store);

    let refused = maker.store(&schema_of(2, &[&flat])).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::SchemaLacking, "{refused}");
    assert!(refused.to_string().contains("form_structure"), "{refused}");

    let on = RecordSchema::builder("test", 2)
        .table(&flat)
        .step(2, Step::copy(&nested, "things", Ok))
        .build()
        .unwrap();
    let store = maker.store(&on).expect("the copy flattens");
    let read = store
        .read(|tx| tx.find(&flat, &Filter::all(), &Order::by_key(), 9))
        .unwrap();
    let read: Vec<Thing> = read.into_iter().map(|row| row.row).collect();
    assert_eq!(read, rows);
    assert_eq!(
        store
            .read(|tx| tx.count(&flat, &Filter::eq("part_of_layer", "enricher")))
            .unwrap(),
        1
    );
    drop(store);

    let refused = maker.store(&schema_of(3, &[&nested])).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::SchemaLacking, "{refused}");
    let off = RecordSchema::builder("test", 3)
        .table(&nested)
        .step(3, Step::copy(&flat, "things", Ok))
        .build()
        .unwrap();
    let refused = maker.store(&off).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
    assert!(refused.to_string().contains("index"), "{refused}");
    let off = RecordSchema::builder("test", 3)
        .table(&nested)
        .step(
            3,
            Step::copy(&flat, "things", Ok).dropping(&[&flat_index_name(maker)]),
        )
        .build()
        .unwrap();
    let store = maker.store(&off).expect("the copy nests again");
    let read = store
        .read(|tx| tx.find(&nested, &Filter::all(), &Order::by_key(), 9))
        .unwrap();
    let read: Vec<Thing> = read.into_iter().map(|row| row.row).collect();
    assert_eq!(read, rows);
}

/// The name of the one index of the flattened things table, as the database calls it.
fn flat_index_name(maker: &dyn Maker) -> String {
    let database = maker.database().unwrap();
    let sql = match database.dialect() {
        coqui_db::Dialect::Postgres => {
            "SELECT indexname::text FROM pg_catalog.pg_indexes \
             WHERE schemaname = current_schema() AND tablename = 'things' \
             AND indexname::text LIKE 'coqui_ix_%'"
        }
        _ => {
            "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = 'things' \
              AND name LIKE 'coqui_ix_%'"
        }
    };
    database.read_one(sql, &[]).unwrap()[0].text(0).unwrap()
}

fn job_keys(rows: &[Stored<JobV1>]) -> Vec<&str> {
    rows.iter().map(|row| row.row.key.as_str()).collect()
}

/// A table of 75,000 keys made by SQL, more than either store takes as parameters.
fn wanted_sql(database: &coqui_db::Database) -> &'static str {
    match database.dialect() {
        coqui_db::Dialect::Postgres => {
            "CREATE TABLE wanted AS SELECT 'k' || g AS k, g AS w FROM generate_series(0, 74999) g"
        }
        _ => {
            "CREATE TABLE wanted AS WITH RECURSIVE s(g) AS \
             (SELECT 0 UNION ALL SELECT g + 1 FROM s WHERE g < 74999) \
             SELECT 'k' || g AS k, g AS w FROM s"
        }
    }
}

pub fn in_select_asks_sql_for_the_values_and_composes(maker: &dyn Maker) {
    let jobs = jobs_table("jobs");
    let store = maker.store(&schema_of(1, &[&jobs])).unwrap();
    let database = maker.database().unwrap();
    database
        .write(|tx| tx.batch(wanted_sql(&database)))
        .unwrap();
    store
        .write(|tx| {
            for (key, n) in [
                ("k3", 3),
                ("k12", 3),
                ("k70000", 3),
                ("k74999", 4),
                ("x", 3),
            ] {
                tx.insert(&jobs, &job(key, n))?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let find = |filter: &Filter| {
        store
            .read(|tx| tx.find(&jobs, filter, &Order::by_key(), usize::MAX))
            .unwrap()
    };

    let every = Filter::in_select("key", "SELECT k FROM wanted", Vec::<Value>::new());
    assert_eq!(job_keys(&find(&every)), ["k12", "k3", "k70000", "k74999"]);
    assert_eq!(store.read(|tx| tx.count(&jobs, &every)).unwrap(), 4);

    // The filter's own value is $1 when sent; the query's $1 and $2 follow it.
    let composed = Filter::eq("n", 3)
        .and(Filter::in_select(
            "key",
            "SELECT k FROM wanted WHERE w >= $1 AND k <> $2 AND k <> '$1'",
            [Value::Int(5), text("k12")],
        ))
        .or(Filter::in_list("key", ["x"]));
    assert_eq!(job_keys(&find(&composed)), ["k70000", "x"]);
    let twice = Filter::in_select(
        "n",
        "SELECT w FROM wanted WHERE w = $1 OR w = $1 + 1",
        [Value::Int(3)],
    )
    .and(Filter::in_select(
        "key",
        "SELECT k FROM wanted WHERE w < $1",
        [Value::Int(50_000)],
    ));
    assert_eq!(job_keys(&find(&twice)), ["k12", "k3"]);

    let removed = store
        .write(|tx| {
            tx.delete_where(
                &jobs,
                &Filter::in_select("key", "SELECT k FROM wanted WHERE w > $1", [70_000]),
            )
        })
        .unwrap();
    assert_eq!(removed, 1);
    assert_eq!(job_keys(&find(&every)), ["k12", "k3", "k70000"]);

    for (filter, said) in [
        (
            Filter::in_select("key", "SELECT k FROM wanted WHERE w = $2", [1]),
            "names $2",
        ),
        (
            Filter::in_select(
                "key",
                "SELECT k FROM wanted WHERE w = $0",
                Vec::<Value>::new(),
            ),
            "names $0",
        ),
        (
            Filter::in_select("key", "SELECT k FROM wanted WHERE k = '$1'", [1]),
            "never names $1",
        ),
        (
            Filter::in_select("nope", "SELECT k FROM wanted", Vec::<Value>::new()),
            "no column nope",
        ),
    ] {
        let refused = store.read(|tx| tx.find(&jobs, &filter, &Order::by_key(), 9));
        let refused = refused.unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Usage, "{said}: {refused}");
        assert!(refused.to_string().contains(said), "{said}: {refused}");
    }
    let nest = Table::new::<Nest>("nests").key(&["key"]);
    let store = maker.store(&named("nests", 1, &[&nest])).unwrap();
    let refused = store
        .read(|tx| {
            tx.count(
                &nest,
                &Filter::in_select("inner", "SELECT 1", Vec::<Value>::new()),
            )
        })
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
}

/// The indexes of `table` that hold some rows only, as `(name, definition)`.
fn partial_indexes(database: &coqui_db::Database, table: &str) -> Vec<(String, String)> {
    let sql = match database.dialect() {
        coqui_db::Dialect::Postgres => {
            // pg_get_indexdef only of this schema's rows: another test's table may be going.
            "SELECT i.relname::text, pg_get_indexdef(i.oid) FROM pg_catalog.pg_index x \
             JOIN pg_catalog.pg_class i ON i.oid = x.indexrelid \
             JOIN pg_catalog.pg_class t ON t.oid = x.indrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace \
             WHERE n.nspname = current_schema() AND t.relname::text = $1 \
             AND x.indpred IS NOT NULL ORDER BY 1"
        }
        _ => {
            "SELECT name, sql FROM sqlite_master WHERE type = 'index' AND tbl_name = $1 \
             AND sql LIKE '% WHERE %' ORDER BY 1"
        }
    };
    database
        .read_one(sql, &[text(table)])
        .unwrap()
        .iter()
        .map(|row| (row.text(0).unwrap(), row.text(1).unwrap()))
        .collect()
}

/// The plan the database makes for `query`, as one text; PostgreSQL is told to avoid reading a
/// whole table, which a table this small would otherwise be.
fn plan(database: &coqui_db::Database, query: &str) -> String {
    database
        .write(|tx| {
            let lines = match tx.dialect() {
                coqui_db::Dialect::Postgres => {
                    tx.batch("SET LOCAL enable_seqscan = off")?;
                    tx.query(&format!("EXPLAIN {query}"), &[])?
                        .iter()
                        .map(|row| row.text(0))
                        .collect::<coqui_db::Result<Vec<String>>>()?
                }
                _ => tx
                    .query(&format!("EXPLAIN QUERY PLAN {query}"), &[])?
                    .iter()
                    .map(|row| row.text(3))
                    .collect::<coqui_db::Result<Vec<String>>>()?,
            };
            Ok::<_, Error>(lines.join("\n"))
        })
        .unwrap()
}

fn partial_items(only: &Filter) -> Table<Item> {
    Table::new::<Item>("items")
        .key(&["key"])
        .index_where(&["n"], only)
        .index_where(
            &["name"],
            &Filter::prefix("name", "it's")
                .and(Filter::gt("x", 1))
                .or(Filter::eq("blob", &[1u8, 0xff][..]).and(Filter::lt("at", -2_500_000_000_i64))),
        )
}

pub fn a_partial_index_holds_the_rows_its_filter_answers(maker: &dyn Maker) {
    let table = partial_items(&Filter::eq("flag", false));
    let store = maker.store(&schema_of(1, &[&table])).unwrap();
    let database = maker.database().unwrap();
    let partial = partial_indexes(&database, "items");
    assert_eq!(partial.len(), 2, "{partial:?}");
    let (on_n, definition) = partial
        .iter()
        .find(|(_, definition)| definition.contains("flag"))
        .cloned()
        .expect("the index on n");
    assert!(definition.contains("WHERE"), "{definition}");
    store
        .write(|tx| {
            for (key, n, flag) in [("a", 1, false), ("b", 7, false), ("c", 9, true)] {
                tx.insert(&table, &item(key, n, Some(2.0), "it's", flag, &[1]))?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let found = store
        .read(|tx| {
            tx.find(
                &table,
                &Filter::eq("flag", false).and(Filter::gt("n", 5)),
                &Order::by_key(),
                9,
            )
        })
        .unwrap();
    assert_eq!(keys(&found), ["b"]);
    let flag = match database.dialect() {
        coqui_db::Dialect::Postgres => "FALSE",
        _ => "0",
    };
    let plan = plan(
        &database,
        &format!("SELECT \"key\" FROM items WHERE \"flag\" = {flag} AND \"n\" > 5"),
    );
    assert!(plan.contains(&on_n), "the plan uses {on_n}: {plan}");
    drop(store);
    maker
        .store(&schema_of(1, &[&table]))
        .expect("the same schema opens again");

    let other = partial_items(&Filter::eq("flag", true));
    let refused = maker.store(&schema_of(2, &[&other])).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::SchemaLacking, "{refused}");
    assert!(refused.to_string().contains("where"), "{refused}");
    let added = RecordSchema::builder("test", 2)
        .table(&other)
        .step(2, Step::add_index("items", &["n"]))
        .build()
        .unwrap();
    maker.store(&added).expect("a step adds the changed index");
    assert_eq!(partial_indexes(&database, "items").len(), 3);

    // A copy carries the indexes both tables declare, and refuses to lose the one only the
    // old table had.
    let carried = RecordSchema::builder("test", 3)
        .table(&other)
        .step(3, Step::copy(&other, "items", Ok))
        .build()
        .unwrap();
    let refused = maker.store(&carried).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
    assert!(refused.to_string().contains(&on_n), "{refused}");
    let carried = RecordSchema::builder("test", 3)
        .table(&other)
        .step(3, Step::copy(&other, "items", Ok).dropping(&[&on_n]))
        .build()
        .unwrap();
    let store = maker
        .store(&carried)
        .expect("the copy carries the declared indexes");
    assert_eq!(partial_indexes(&database, "items").len(), 2);
    assert_eq!(
        store
            .read(|tx| tx.count(&other, &Filter::eq("flag", true)))
            .unwrap(),
        1
    );

    for (only, said) in [
        (
            Filter::in_select("n", "SELECT 1", Vec::<Value>::new()),
            "in_select",
        ),
        (Filter::gt("x", f64::NAN), "NaN"),
        (Filter::eq("nope", 1), "nope"),
        (Filter::eq("name", "a\0b"), "NUL"),
    ] {
        let refused = RecordSchema::builder("test", 1)
            .table(&Table::new::<Item>("items").index_where(&["n"], &only))
            .build()
            .unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Usage, "{said}: {refused}");
        assert!(refused.to_string().contains(said), "{said}: {refused}");
    }
}

fn job_objects() -> Text {
    Text::new()
        .sqlite(
            "CREATE VIEW IF NOT EXISTS big_jobs AS SELECT \"key\", n FROM jobs WHERE n > 1; \
             CREATE VIEW IF NOT EXISTS big_job_keys AS SELECT \"key\" FROM big_jobs",
        )
        .postgres(
            "CREATE OR REPLACE VIEW big_jobs AS SELECT \"key\", n FROM jobs WHERE n > 1; \
             CREATE OR REPLACE VIEW big_job_keys AS SELECT \"key\" FROM big_jobs; \
             CREATE INDEX IF NOT EXISTS jobs_key_words ON jobs \
             USING gin (to_tsvector('simple', \"key\"))",
        )
}

fn big_job_keys(database: &coqui_db::Database) -> Vec<String> {
    database
        .read_one("SELECT \"key\" FROM big_job_keys ORDER BY 1", &[])
        .unwrap()
        .iter()
        .map(|row| row.text(0).unwrap())
        .collect()
}

/// Whether the GIN index on the jobs' words is there and a search of them uses it.
fn words_index_used(database: &coqui_db::Database) -> bool {
    let plan = plan(
        database,
        "SELECT \"key\" FROM jobs WHERE to_tsvector('simple', \"key\") @@ to_tsquery('simple', 'b')",
    );
    plan.contains("jobs_key_words")
}

pub fn declared_objects_are_made_at_open_and_outlive_a_copy(maker: &dyn Maker) {
    let database = maker.database().unwrap();
    let postgres = database.dialect() == coqui_db::Dialect::Postgres;
    let v1 = jobs_table("jobs");
    let schema = RecordSchema::builder("test", 1)
        .table(&v1)
        .objects(job_objects())
        .build()
        .unwrap();
    let store = maker
        .store(&schema)
        .expect("the objects are made with the tables");
    store
        .write(|tx| {
            for (key, n) in [("a", 1), ("b", 2), ("c", 3)] {
                tx.insert(&v1, &job(key, n))?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    assert_eq!(big_job_keys(&database), ["b", "c"]);
    if postgres {
        assert!(words_index_used(&database), "the GIN index serves a search");
    }
    drop(store);

    // A copy remakes the table under the views and its index; the store makes them again.
    let v2 = Table::new::<JobV2>("jobs").key(&["key"]);
    let schema = RecordSchema::builder("test", 2)
        .table(&v2)
        .objects(job_objects())
        .step(2, Step::copy(&v1, "jobs", Ok))
        .build()
        .unwrap();
    let store = maker.store(&schema).expect("the copy outlives the objects");
    assert_eq!(big_job_keys(&database), ["b", "c"]);
    if postgres {
        assert!(words_index_used(&database), "the GIN index is made again");
    }
    store
        .write(|tx| {
            tx.insert(
                &v2,
                &JobV2 {
                    key: "d".to_owned(),
                    n: 4,
                    m: 0,
                    note: None,
                },
            )
        })
        .unwrap();
    assert_eq!(big_job_keys(&database), ["b", "c", "d"]);
    drop(store);

    // A view the schema does not declare stops a copy until the step lets it go.
    database
        .write(|tx| tx.batch("CREATE VIEW stray AS SELECT \"key\" FROM jobs"))
        .unwrap();
    let again = |dropping: &[&str]| {
        RecordSchema::builder("test", 3)
            .table(&v2)
            .objects(job_objects())
            .step(3, Step::copy(&v2, "jobs", Ok).dropping(dropping))
            .build()
            .unwrap()
    };
    let refused = maker.store(&again(&[])).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
    assert!(refused.to_string().contains("view stray"), "{refused}");
    assert!(!refused.to_string().contains("big_jobs"), "{refused}");
    maker
        .store(&again(&["stray"]))
        .expect("the copy drops the view it names");
    let views = database
        .read_one(
            match database.dialect() {
                coqui_db::Dialect::Postgres => {
                    "SELECT c.relname::text FROM pg_catalog.pg_class c \
                     JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                     WHERE n.nspname = current_schema() AND c.relkind = 'v' ORDER BY 1"
                }
                _ => "SELECT name FROM sqlite_master WHERE type = 'view' ORDER BY 1",
            },
            &[],
        )
        .unwrap()
        .iter()
        .map(|row| row.text(0).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(views, ["big_job_keys", "big_jobs"]);
    assert_eq!(big_job_keys(&database), ["b", "c", "d"]);

    for (objects, said) in [
        (
            Text::new().shared("CREATE TABLE IF NOT EXISTS side (a INTEGER)"),
            "is a table",
        ),
        (Text::new().shared("DROP VIEW stray"), "repeatable"),
        (
            Text::new().shared(
                "CREATE INDEX IF NOT EXISTS twice ON jobs (n); \
                 CREATE INDEX IF NOT EXISTS twice ON jobs (n)",
            ),
            "twice",
        ),
        (
            Text::new().shared("CREATE VIEW IF NOT EXISTS jobs AS SELECT 1"),
            "as a table",
        ),
    ] {
        let refused = RecordSchema::builder("test", 1)
            .table(&v1)
            .objects(objects)
            .build()
            .unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Usage, "{said}: {refused}");
        assert!(refused.to_string().contains(said), "{said}: {refused}");
    }
}

fn job_objects_as(index: &str, view: &str) -> Text {
    Text::new()
        .sqlite(format!(
            "CREATE INDEX IF NOT EXISTS jobs_n ON jobs ({index}); \
             CREATE VIEW IF NOT EXISTS job_keys AS {view}"
        ))
        .postgres(format!(
            "CREATE INDEX IF NOT EXISTS jobs_n ON jobs ({index}); \
             CREATE OR REPLACE VIEW job_keys AS {view}"
        ))
}

fn jobs_with(version: i64, objects: &[Text]) -> RecordSchema {
    objects
        .iter()
        .fold(
            RecordSchema::builder("test", version).table(&jobs_table("jobs")),
            |schema, objects| schema.objects(objects.clone()),
        )
        .build()
        .unwrap()
}

/// The columns the index `name` holds, in name order.
fn index_columns(database: &coqui_db::Database, name: &str) -> Vec<String> {
    let sql = match database.dialect() {
        coqui_db::Dialect::Postgres => {
            "SELECT a.attname::text FROM pg_catalog.pg_index x \
             JOIN pg_catalog.pg_class i ON i.oid = x.indexrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = i.relnamespace \
             JOIN pg_catalog.pg_attribute a ON a.attrelid = x.indrelid AND a.attnum = ANY (x.indkey) \
             WHERE n.nspname = current_schema() AND i.relname::text = $1 ORDER BY 1"
        }
        _ => "SELECT name FROM pragma_index_info($1) ORDER BY 1",
    };
    database
        .read_one(sql, &[text(name)])
        .unwrap()
        .iter()
        .map(|row| row.text(0).unwrap())
        .collect()
}

pub fn a_declared_object_changes_only_with_the_version(maker: &dyn Maker) {
    let database = maker.database().unwrap();
    let keys = "SELECT \"key\" FROM jobs";
    let both = "SELECT \"key\", n FROM jobs";
    let store = maker
        .store(&jobs_with(1, &[job_objects_as("n", keys)]))
        .unwrap();
    store
        .write(|tx| tx.insert(&jobs_table("jobs"), &job("a", 1)))
        .unwrap();
    drop(store);
    assert_eq!(index_columns(&database, "jobs_n"), ["n"]);

    // At the version that made them, a changed object is refused, never kept as it was.
    for (changed, named) in [
        (job_objects_as("n, \"key\"", keys), "jobs_n"),
        (job_objects_as("n", both), "job_keys"),
    ] {
        let refused = maker.store(&jobs_with(1, &[changed])).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::SchemaLacking, "{refused}");
        assert!(refused.to_string().contains(named), "{named}: {refused}");
    }
    maker
        .store(&jobs_with(
            1,
            &[job_objects_as("n", "SELECT  \"key\"\n  FROM jobs")],
        ))
        .expect("spacing alone changes nothing");

    // A new version makes the changed ones again, as declared.
    let changed = [job_objects_as("n, \"key\"", both)];
    maker
        .store(&jobs_with(2, &changed))
        .expect("a new version remakes what changed");
    assert_eq!(index_columns(&database, "jobs_n"), ["key", "n"]);
    let rows = database
        .read_one("SELECT \"key\", n FROM job_keys", &[])
        .unwrap();
    assert_eq!(rows.len(), 1);
    maker
        .store(&jobs_with(2, &changed))
        .expect("the same objects open again");

    // A name the database holds that the schema did not make is refused, not skipped.
    database
        .write(|tx| tx.batch("CREATE TABLE side (a INTEGER); CREATE INDEX taken_ix ON side (a)"))
        .unwrap();
    let taken = Text::new().shared("CREATE INDEX IF NOT EXISTS taken_ix ON jobs (n)");
    let refused = maker
        .store(&jobs_with(3, &[job_objects_as("n, \"key\"", both), taken]))
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::SchemaLacking, "{refused}");
    assert!(refused.to_string().contains("taken_ix"), "{refused}");

    // A form one database lacks is refused when the schema is built.
    for (objects, said) in [
        (
            Text::new().shared("CREATE OR REPLACE VIEW v AS SELECT 1"),
            "SQLite",
        ),
        (
            Text::new().shared("CREATE VIEW IF NOT EXISTS v AS SELECT 1"),
            "PostgreSQL",
        ),
    ] {
        let refused = RecordSchema::builder("test", 1)
            .table(&jobs_table("jobs"))
            .objects(objects)
            .build()
            .unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Usage, "{said}: {refused}");
        assert!(refused.to_string().contains(said), "{said}: {refused}");
    }
}

pub fn in_select_text_stays_inside_its_parentheses(maker: &dyn Maker) {
    let jobs = jobs_table("jobs");
    let store = maker.store(&schema_of(1, &[&jobs])).unwrap();
    store
        .write(|tx| {
            for (key, n) in [("a", 1), ("b", 2), ("c", 3)] {
                tx.insert(&jobs, &job(key, n))?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let none = Vec::<Value>::new;
    let all = |store: &Store| store.read(|tx| tx.count(&jobs, &Filter::all())).unwrap();

    // Text that closes the IN ( it is put in would turn a narrow filter into one of every row.
    let escaped = Filter::eq("key", "nope").and(Filter::in_select(
        "key",
        "SELECT \"key\" FROM jobs WHERE 1 = 0) OR (1 = 1",
        none(),
    ));
    let refused = store
        .read(|tx| tx.find(&jobs, &escaped, &Order::by_key(), 9))
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
    assert!(refused.to_string().contains("parenthes"), "{refused}");
    let refused = store
        .write(|tx| tx.delete_where(&jobs, &escaped))
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
    assert_eq!(all(&store), 3, "no row removed");

    for (select, said) in [
        ("SELECT \"key\" FROM jobs WHERE (n > 1", "parenthes"),
        ("SELECT \"key\" FROM jobs WHERE n > 1)", "parenthes"),
        ("SELECT \"key\" FROM jobs; DELETE FROM jobs", ";"),
        ("SELECT \"key\" FROM jobs WHERE \"key\" = 'a", "ends inside"),
        ("SELECT \"key\" FROM jobs /* open", "comment"),
        ("SELECT \"key\" FROM jobs -- to the end", "comment"),
        // `\'` inside E'' and a nested comment would hide a `)` from a plain reading.
        (
            "SELECT \"key\" FROM jobs WHERE \"key\" = E'\\' ' ) OR (1 = 1 --'\n",
            "E''",
        ),
        (
            "SELECT \"key\" FROM jobs /* /* */ '*/ ) OR (1 = 1 --'\n",
            "comment",
        ),
    ] {
        let filter = Filter::in_select("key", select, none());
        let refused = store
            .read(|tx| tx.find(&jobs, &filter, &Order::by_key(), 9))
            .unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Usage, "{select}: {refused}");
        assert!(refused.to_string().contains(said), "{select}: {refused}");
    }
    assert_eq!(all(&store), 3, "no row removed");

    // Parentheses that close, and a `)`, `;` or `--` in a string or a quoted name, are kept.
    let kept = Filter::in_select(
        "key",
        "SELECT \"key\" AS \")\"\"(\" FROM jobs WHERE (n > 1) AND \"key\" <> ')' AND \"key\" <> ';'\n\
         \tAND \"key\" <> '-- /*' AND \"key\" <> 'it''s'",
        none(),
    );
    let found = store
        .read(|tx| tx.find(&jobs, &kept, &Order::by_key(), 9))
        .unwrap();
    assert_eq!(job_keys(&found), ["b", "c"]);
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

pub fn a_nested_timestamp_is_kept_whole_flattened_or_not(maker: &dyn Maker) {
    let table = Table::new::<Stamps>("stamps").key(&["key"]);
    let store = maker.store(&named("stamps", 1, &[&table])).unwrap();
    store
        .write(|tx| tx.insert(&table, &stamps(123_456_789)))
        .unwrap();
    let read = store
        .read(|tx| tx.get(&table, &[Value::Int(1)]))
        .unwrap()
        .unwrap()
        .row;
    assert_eq!(read, stamps(123_456_789));

    // Flattened or not, a field keeps the same instant.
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
    let raw = store
        .database()
        .unwrap()
        .read_one("SELECT part_of_at FROM flat_things WHERE id = 'b'", &[])
        .unwrap();
    assert_eq!(raw[0].get(0), Some(&Value::Int(1_766_000_005_123_456_789)));
}

/// The ends of the range a timestamp column holds are kept, and an instant one nanosecond past
/// either is `InvalidData` naming the range, in a column, nested and in a filter.
pub fn an_instant_outside_64_bit_nanoseconds_is_refused(maker: &dyn Maker) {
    let (first, last) = (first_instant(), last_instant());
    let before = at(first.seconds(), first.nanoseconds() - 1);
    let after = at(last.seconds(), last.nanoseconds() + 1);
    let range = "1677-09-21T00:12:43.145224192Z to 2262-04-11T23:47:16.854775807Z";
    let refused_as_out_of_range = |refused: Error, what: &str| {
        assert_eq!(refused.kind(), ErrorKind::InvalidData, "{what}: {refused}");
        assert!(refused.to_string().contains(range), "{what}: {refused}");
    };

    let table = Table::new::<Stamp>("stamp_edges").key(&["key"]);
    let store = maker.store(&named("edges", 1, &[&table])).unwrap();
    for (key, outside) in [(1, before), (2, after)] {
        let refused = store
            .write(|tx| tx.insert(&table, &Stamp { key, at: outside }))
            .unwrap_err();
        refused_as_out_of_range(refused, &format!("column {outside}"));
    }
    for (key, end) in [(3, first), (4, last)] {
        store
            .write(|tx| tx.insert(&table, &Stamp { key, at: end }))
            .unwrap();
        let got = store
            .read(|tx| tx.get(&table, &[Value::Int(key)]))
            .unwrap()
            .unwrap();
        assert_eq!(got.row.at, end);
    }
    assert_eq!(
        store.read(|tx| tx.count(&table, &Filter::all())).unwrap(),
        2
    );
    for outside in [before, after] {
        let refused = store
            .read(|tx| tx.count(&table, &Filter::lt("at", outside.to_string())))
            .unwrap_err();
        refused_as_out_of_range(refused, &format!("filter {outside}"));
    }
    let refused = store
        .read(|tx| tx.count(&table, &Filter::lt("at", 1.5)))
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");

    // Nested, the same instants are refused, so flattening never meets one it cannot keep.
    let nested = Table::new::<Stamps>("stamps").key(&["key"]);
    let store = maker.store(&named("stamps", 1, &[&nested])).unwrap();
    for outside in [before, after] {
        let mut stamp = stamps(0);
        stamp.list.push(outside);
        let refused = store.write(|tx| tx.insert(&nested, &stamp)).unwrap_err();
        assert!(refused.to_string().contains("field list"), "{refused}");
        refused_as_out_of_range(refused, &format!("nested {outside}"));
    }
    let mut ends = stamps(0);
    ends.list.extend([first, last]);
    ends.named.insert("first".to_owned(), first);
    store.write(|tx| tx.insert(&nested, &ends)).unwrap();
    let read = store
        .read(|tx| tx.get(&nested, &[Value::Int(1)]))
        .unwrap()
        .unwrap()
        .row;
    assert_eq!(read, ends);
}

pub fn in_select_text_is_held_to_what_its_store_reads_one_way(maker: &dyn Maker) {
    let postgres = maker.database().unwrap().dialect() == coqui_db::Dialect::Postgres;
    let jobs = jobs_table("jobs");
    let store = maker.store(&schema_of(1, &[&jobs])).unwrap();
    store
        .write(|tx| {
            for (key, n) in [("a", 1), ("b", 2), ("c", 3)] {
                tx.insert(&jobs, &job(key, n))?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let all = || store.read(|tx| tx.count(&jobs, &Filter::all())).unwrap();
    let found = |filter: &Filter| {
        store
            .read(|tx| tx.find(&jobs, filter, &Order::by_key(), 9))
            .map(|found| {
                job_keys(&found)
                    .into_iter()
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
    };
    let refused = |select: &str, params: Vec<Value>, said: &str| {
        let filter = Filter::eq("key", "a").and(Filter::in_select("key", select, params));
        let error = found(&filter).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Usage, "{select}: {error}");
        assert!(error.to_string().contains("in_select"), "{select}: {error}");
        assert!(error.to_string().contains(said), "{select}: {error}");
        let error = store
            .write(|tx| tx.delete_where(&jobs, &filter))
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Usage, "{select}: {error}");
        assert_eq!(all(), 3, "{select}: no row removed");
    };

    // Texts that end their IN ( under one store's reading of a corner, refused on both.
    refused(
        "SELECT \"key\" FROM jobs WHERE 1 = 0 --\r) OR (1 = 1 --\n",
        vec![],
        "comment",
    );
    refused(
        "SELECT \"key\" FROM jobs WHERE \"key\" = $\u{e9}$($\u{e9}$) OR (1 = 1 OR \"key\" = $\u{e9}$)$\u{e9}$",
        vec![],
        "$",
    );
    refused(
        "SELECT \"key\" FROM jobs WHERE \"key\" = :a($1')) OR ((1 = 1 --'\n)",
        vec![text("x")],
        ":",
    );
    refused(
        "SELECT \"key\" FROM jobs WHERE \"key\" = @a($1')) OR ((1 = 1 --'\n)",
        vec![text("x")],
        "@",
    );
    // SQLite reads `::` inside a variable's name, so the `(` after it is still the variable's.
    refused(
        "SELECT \"key\" FROM jobs WHERE \"key\" = :n::a($1')) OR ((1 = 1 --'\n)",
        vec![text("x")],
        ":",
    );
    refused("SELECT CASE WHEN 1 = 1 THEN$1 END", vec![], "$");
    for (select, said) in [
        ("SELECT \"key\" FROM jobs WHERE \"key\" = E'a'", "E''"),
        ("SELECT \"key\" FROM jobs WHERE \"key\" = U&'a'", "E''"),
        ("SELECT \"key\" FROM jobs WHERE \"key\" = $$a$$", "$"),
        ("SELECT \"key\" FROM jobs WHERE \"key\" = '\u{e9}'", "ASCII"),
        ("SELECT \"key\" FROM jobs WHERE \"key\" = 'a'\r", "control"),
        ("SELECT \"key\" FROM jobs WHERE \"key\" = ?", "?"),
        ("SELECT \"key\" FROM jobs WHERE \"key\" = `a`", "`"),
    ] {
        refused(select, vec![], said);
    }

    // What both read alike is kept: compound queries, strings, quoted names, parameters.
    let compound = Filter::in_select(
        "key",
        "SELECT \"key\" FROM jobs WHERE n > $1 UNION SELECT 'a' EXCEPT SELECT \"key\" FROM jobs \
         WHERE \"key\" = $2",
        [Value::Int(1), text("c")],
    );
    assert_eq!(found(&compound).unwrap(), ["a", "b"]);
    let both = Filter::in_select(
        "key",
        "SELECT \"key\" AS \"a \"\"b\"\"\" FROM jobs WHERE \"key\" <> 'it''s' \
         INTERSECT SELECT \"key\" FROM jobs WHERE n < $1",
        [Value::Int(3)],
    );
    assert_eq!(found(&both).unwrap(), ["a", "b"]);

    // Each store's own operators, where only that store reads them.
    let search = Filter::in_select(
        "key",
        "SELECT \"key\" FROM jobs WHERE to_tsvector('simple', \"key\") @@ plainto_tsquery('simple', $1)",
        [text("b")],
    );
    let cast = Filter::in_select(
        "key",
        "SELECT \"key\"::text FROM jobs WHERE n::bigint > $1::bigint",
        [Value::Int(1)],
    );
    let contained = Filter::in_select(
        "key",
        "SELECT \"key\" FROM jobs WHERE ARRAY[n] <@ ARRAY[1, 3]::bigint[] AND ARRAY[1, 2, 3]::bigint[] @> ARRAY[n]",
        Vec::<Value>::new(),
    );
    if postgres {
        assert_eq!(found(&search).unwrap(), ["b"]);
        assert_eq!(found(&cast).unwrap(), ["b", "c"]);
        assert_eq!(found(&contained).unwrap(), ["a", "c"]);
        refused("SELECT \"key\" FROM jobs WHERE \"key\" = :a", vec![], ":");
        refused("SELECT \"key\" FROM jobs WHERE \"key\" ? 'a'", vec![], "?");
    } else {
        for filter in [&search, &cast, &contained] {
            let error = found(filter).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Usage, "{error}");
        }
        refused(
            "SELECT \"key\" FROM jobs WHERE \"key\" = n::a($1')) OR ((1 = 1 --'\n)",
            vec![text("x")],
            ":",
        );
        refused("SELECT \"key\" FROM jobs WHERE \"key\" = [a]", vec![], "[");
    }
    assert_eq!(all(), 3);
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Ticket {
    pub id: i64,
    pub what: String,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct TicketV2 {
    pub id: i64,
    pub what: String,
    #[map(default = 0)]
    pub tries: i64,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Serials {
    pub serial: i64,
    pub note: String,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Boxed {
    pub id: i64,
    pub inner: Serials,
}

fn ticket(id: i64, what: &str) -> Ticket {
    Ticket {
        id,
        what: what.to_owned(),
    }
}

fn tickets(name: &str) -> Table<Ticket> {
    Table::new::<Ticket>(name).assigned_key_field("id")
}

fn ticket_rows<T: Clone>(rows: &[Stored<T>]) -> Vec<(Vec<Value>, T)> {
    rows.iter()
        .map(|row| (row.key.clone(), row.row.clone()))
        .collect()
}

pub fn an_assigned_key_field_round_trips_the_record_whole(maker: &dyn Maker) {
    let table = tickets("tickets");
    let columns: Vec<(&str, bool, bool)> = table
        .columns()
        .iter()
        .map(|column| (column.name(), column.is_field(), column.is_assigned()))
        .collect();
    assert_eq!(
        columns,
        [("id", true, true), ("what", true, false)],
        "the field is the key column, and no column is added"
    );
    let key: Vec<&str> = table.key_columns().map(|column| column.name()).collect();
    assert_eq!(key, ["id"]);
    let store = maker.store(&schema_of(1, &[&table])).unwrap();
    let added = store
        .write(|tx| tx.insert_assigned(&table, &ticket(0, "a")))
        .unwrap();
    let got = store
        .read(|tx| tx.get(&table, &[Value::Int(added.key)]))
        .unwrap()
        .expect("the row added");
    assert_eq!(
        got.row,
        ticket(added.key, "a"),
        "the field reads the key the database gave"
    );
    assert_eq!(got.key, vec![Value::Int(added.key)]);
    assert_eq!(got.revision, added.revision);
    let found = store
        .read(|tx| tx.find(&table, &Filter::eq("id", added.key), &Order::by_key(), 9))
        .unwrap();
    assert_eq!(
        ticket_rows(&found),
        [(vec![Value::Int(added.key)], ticket(added.key, "a"))]
    );
    let stored = store
        .database()
        .unwrap()
        .read_one("SELECT * FROM tickets", &[])
        .unwrap();
    assert_eq!(
        stored[0].len(),
        3,
        "id, what and the revision: the key is kept once"
    );

    let given = store
        .write(|tx| tx.insert_assigned(&table, &ticket(7, "b")))
        .unwrap_err();
    assert_eq!(given.kind(), ErrorKind::Usage, "{given}");
    assert!(given.to_string().contains("field id"), "{given}");
    assert_eq!(
        store.read(|tx| tx.count(&table, &Filter::all())).unwrap(),
        1
    );
}

pub fn an_assigned_key_field_follows_insertion_and_is_never_reused(maker: &dyn Maker) {
    let table = tickets("tickets");
    let schema = schema_of(1, &[&table]);
    let store = maker.store(&schema).unwrap();
    let first: Vec<Assigned> = store
        .write(|tx| {
            ["a", "b", "c"]
                .into_iter()
                .map(|what| tx.insert_assigned(&table, &ticket(0, what)))
                .collect::<coqui_db::Result<Vec<_>>>()
        })
        .unwrap();
    assert!(
        first.windows(2).all(|pair| pair[0].key < pair[1].key),
        "{first:?}"
    );
    let all = store
        .read(|tx| tx.find(&table, &Filter::all(), &Order::by_key(), 9))
        .unwrap();
    let all: Vec<Ticket> = all.into_iter().map(|row| row.row).collect();
    assert_eq!(
        all,
        [
            ticket(first[0].key, "a"),
            ticket(first[1].key, "b"),
            ticket(first[2].key, "c")
        ]
    );

    assert!(
        store
            .write(|tx| tx.delete(&table, &[Value::Int(first[2].key)]))
            .unwrap()
    );
    let d = store
        .write(|tx| tx.insert_assigned(&table, &ticket(0, "d")))
        .unwrap();
    assert!(
        d.key > first[2].key,
        "the largest key, deleted, is not assigned again: {} after {}",
        d.key,
        first[2].key
    );
    drop(store);

    let store = maker.store(&schema).unwrap();
    assert!(
        store
            .write(|tx| tx.delete(&table, &[Value::Int(d.key)]))
            .unwrap()
    );
    let e = store
        .write(|tx| tx.insert_assigned(&table, &ticket(0, "e")))
        .unwrap();
    assert!(e.key > d.key, "{} after {}", e.key, d.key);
    let newest = store
        .read(|tx| tx.find(&table, &Filter::all(), &Order::desc("id"), 1))
        .unwrap();
    assert_eq!(newest[0].row, ticket(e.key, "e"));
}

pub fn a_key_given_in_the_field_is_kept_and_assigned_past(maker: &dyn Maker) {
    let table = tickets("tickets");
    let store = maker.store(&schema_of(1, &[&table])).unwrap();
    let a = store
        .write(|tx| tx.insert_assigned(&table, &ticket(0, "a")))
        .unwrap();
    let given = a.key + 100;
    store
        .write(|tx| {
            tx.put(&table, &ticket(given, "put"))?;
            tx.insert(&table, &ticket(given + 1, "inserted"))?;
            tx.insert_at(
                &table,
                &[Value::Int(given + 2)],
                &ticket(given + 2, "inserted at"),
            )?;
            tx.put_at(
                &table,
                &[Value::Int(given + 3)],
                &ticket(given + 3, "put at"),
            )
        })
        .unwrap();
    let next = store
        .write(|tx| tx.insert_assigned(&table, &ticket(0, "next")))
        .unwrap();
    assert!(next.key > given + 3, "{} follows the keys given", next.key);
    let rows = store
        .read(|tx| tx.find(&table, &Filter::ge("id", given), &Order::by_key(), 9))
        .unwrap();
    let rows: Vec<Ticket> = rows.into_iter().map(|row| row.row).collect();
    assert_eq!(
        rows,
        [
            ticket(given, "put"),
            ticket(given + 1, "inserted"),
            ticket(given + 2, "inserted at"),
            ticket(given + 3, "put at"),
            ticket(next.key, "next"),
        ]
    );

    store
        .write(|tx| tx.put(&table, &ticket(given, "replaced")))
        .unwrap();
    let got = store
        .read(|tx| tx.get(&table, &[Value::Int(given)]))
        .unwrap()
        .unwrap();
    assert_eq!(
        got.row,
        ticket(given, "replaced"),
        "a put by record replaces"
    );
    let taken = store
        .write(|tx| tx.insert(&table, &ticket(given, "again")))
        .unwrap_err();
    assert_eq!(taken.kind(), ErrorKind::Conflict, "{taken}");
    for zero in [
        store.write(|tx| tx.put(&table, &ticket(0, "zero"))),
        store.write(|tx| tx.insert(&table, &ticket(0, "zero"))),
        store.write(|tx| tx.put_at(&table, &[Value::Int(0)], &ticket(0, "zero"))),
    ] {
        let zero = zero.unwrap_err();
        assert_eq!(zero.kind(), ErrorKind::Usage, "{zero}");
        assert!(zero.to_string().contains("insert_assigned"), "{zero}");
    }
    let other = store
        .write(|tx| tx.insert_at(&table, &[Value::Int(given + 10)], &ticket(given + 11, "x")))
        .unwrap_err();
    assert_eq!(other.kind(), ErrorKind::Usage, "{other}");
    assert_eq!(
        store.read(|tx| tx.count(&table, &Filter::all())).unwrap(),
        6
    );
}

fn refused_at_build<T>(table: &Table<T>) -> String {
    let refused = RecordSchema::builder("test", 1)
        .table(table)
        .build()
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
    refused.to_string()
}

pub fn an_assigned_key_field_is_a_whole_integer_field_of_the_record(maker: &dyn Maker) {
    let cases: Vec<(String, &str)> = vec![
        (
            refused_at_build(&Table::new::<Every>("every").assigned_key_field("text")),
            "not an integer",
        ),
        (
            refused_at_build(&Table::new::<Every>("every").assigned_key_field("maybe_int")),
            "may be empty",
        ),
        (
            refused_at_build(&Table::new::<Every>("every").assigned_key_field("nope")),
            "no field nope",
        ),
        (
            refused_at_build(&Table::new::<Boxed>("boxed").assigned_key_field("inner")),
            "not an integer",
        ),
        (
            refused_at_build(
                &Table::new::<Boxed>("boxed")
                    .flatten("inner")
                    .assigned_key_field("inner_serial"),
            ),
            "inside a flattened field",
        ),
        (
            refused_at_build(
                &Table::new::<Boxed>("boxed")
                    .flatten("inner")
                    .assigned_key_field("inner"),
            ),
            "flattened",
        ),
        (
            refused_at_build(&tickets("tickets").key(&["what"])),
            "whole key",
        ),
        (
            refused_at_build(&tickets("tickets").key_column("part", ColumnKind::Int)),
            "whole key",
        ),
        (
            refused_at_build(&tickets("tickets").assigned_key("serial")),
            "whole key",
        ),
        (
            refused_at_build(&Table::new::<Ticket>("tickets").assigned_key("id")),
            "assigned_key_field",
        ),
    ];
    for (said, wanted) in &cases {
        assert!(said.contains(wanted), "{said:?} names {wanted:?}");
    }
    let boxed = Table::new::<Boxed>("boxed")
        .flatten("inner")
        .assigned_key_field("id");
    let store = maker
        .store(&schema_of(1, &[&boxed]))
        .expect("a flattened table takes a field key beside it");
    let row = Boxed {
        id: 0,
        inner: Serials {
            serial: 4,
            note: "n".to_owned(),
        },
    };
    let added = store.write(|tx| tx.insert_assigned(&boxed, &row)).unwrap();
    let got = store
        .read(|tx| tx.get(&boxed, &[Value::Int(added.key)]))
        .unwrap()
        .unwrap();
    assert_eq!(
        got.row,
        Boxed {
            id: added.key,
            ..row
        }
    );
}

fn renumbered(old: guatiao::Value) -> Result<guatiao::Value, MapError> {
    let old = Ticket::from_value(&old)?;
    TicketV2 {
        id: old.id + 1000,
        what: old.what,
        tries: 0,
    }
    .to_value()
    .map_err(|_| MapError::bad_value("a record"))
}

fn without_id(old: guatiao::Value) -> Result<guatiao::Value, MapError> {
    let old = TicketV2::from_value(&old)?;
    Queued { what: old.what }
        .to_value()
        .map_err(|_| MapError::bad_value("a record"))
}

pub fn a_copy_keeps_an_assigned_key_field_and_its_position(maker: &dyn Maker) {
    let tickets_v1 = tickets("tickets");
    let queue_v1 = queue("queue");
    let ledger_v1 = Table::new::<Ticket>("ledger").key(&["id"]);
    let schema = RecordSchema::builder("test", 1)
        .table(&tickets_v1)
        .table(&queue_v1)
        .table(&ledger_v1)
        .build()
        .unwrap();
    let store = maker.store(&schema).unwrap();
    let (added, queued_keys) = store
        .write(|tx| {
            let added = ["a", "b", "c"]
                .into_iter()
                .map(|what| tx.insert_assigned(&tickets_v1, &ticket(0, what)))
                .collect::<coqui_db::Result<Vec<_>>>()?;
            let queued_keys = ["x", "y"]
                .into_iter()
                .map(|what| tx.insert_assigned(&queue_v1, &queued(what)))
                .collect::<coqui_db::Result<Vec<_>>>()?;
            for (id, what) in [(1, "one"), (2, "two"), (40, "forty")] {
                tx.insert(&ledger_v1, &ticket(id, what))?;
            }
            Ok::<_, Error>((added, queued_keys))
        })
        .unwrap();
    store
        .write(|tx| {
            tx.delete(&tickets_v1, &[Value::Int(added[2].key)])?;
            tx.delete(&queue_v1, &[Value::Int(queued_keys[1].key)])
        })
        .unwrap();
    drop(store);

    let tickets_v2 = Table::new::<TicketV2>("tickets").assigned_key_field("id");
    let queue_v2 = tickets("queue");
    let ledger_v2 = tickets("ledger");
    let v2 = |convert: fn(guatiao::Value) -> Result<guatiao::Value, MapError>| {
        RecordSchema::builder("test", 2)
            .table(&tickets_v2)
            .table(&queue_v2)
            .table(&ledger_v2)
            .step(2, Step::copy(&tickets_v1, "tickets", convert))
            .step(2, Step::copy(&queue_v1, "queue", Ok))
            .step(2, Step::copy(&ledger_v1, "ledger", Ok))
            .build()
            .expect("an assigned key moves between the record and beside it by a copy")
    };
    let refused = maker.store(&v2(renumbered)).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::InvalidData, "{refused}");
    assert!(refused.to_string().contains("field id"), "{refused}");

    let store = maker.store(&v2(Ok)).expect("the copies run");
    let kept = store
        .read(|tx| tx.find(&tickets_v2, &Filter::all(), &Order::by_key(), 9))
        .unwrap();
    let kept: Vec<TicketV2> = kept.into_iter().map(|row| row.row).collect();
    let v2_row = |id: i64, what: &str| TicketV2 {
        id,
        what: what.to_owned(),
        tries: 0,
    };
    assert_eq!(kept, [v2_row(added[0].key, "a"), v2_row(added[1].key, "b")]);
    let queue_rows = store
        .read(|tx| tx.find(&queue_v2, &Filter::all(), &Order::by_key(), 9))
        .unwrap();
    assert_eq!(
        ticket_rows(&queue_rows),
        [(
            vec![Value::Int(queued_keys[0].key)],
            ticket(queued_keys[0].key, "x")
        )],
        "the key beside the record fills its field"
    );
    let ledger_rows = store
        .read(|tx| tx.find(&ledger_v2, &Filter::all(), &Order::by_key(), 9))
        .unwrap();
    let ledger_rows: Vec<Ticket> = ledger_rows.into_iter().map(|row| row.row).collect();
    assert_eq!(
        ledger_rows,
        [ticket(1, "one"), ticket(2, "two"), ticket(40, "forty")]
    );
    let (next, next_queued, next_ledger) = store
        .write(|tx| {
            Ok::<_, Error>((
                tx.insert_assigned(&tickets_v2, &v2_row(0, "d"))?,
                tx.insert_assigned(&queue_v2, &ticket(0, "z"))?,
                tx.insert_assigned(&ledger_v2, &ticket(0, "next"))?,
            ))
        })
        .unwrap();
    assert!(
        next.key > added[2].key,
        "the copy keeps what the old table assigned taken"
    );
    assert!(next_queued.key > queued_keys[1].key);
    assert!(next_ledger.key > 40, "{}", next_ledger.key);
    let database = store.database().unwrap();
    if database.dialect() == coqui_db::Dialect::Postgres {
        let sequence = database
            .read_one("SELECT pg_get_serial_sequence('tickets', 'id')", &[])
            .unwrap()[0]
            .text(0)
            .unwrap();
        assert!(sequence.ends_with(".tickets_id_seq"), "{sequence}");
    }
    drop(store);

    let tickets_v3 = queue("tickets");
    let v3 = RecordSchema::builder("test", 3)
        .table(&tickets_v3)
        .table(&queue_v2)
        .table(&ledger_v2)
        .step(3, Step::copy(&tickets_v2, "tickets", without_id))
        .build()
        .unwrap();
    let store = maker
        .store(&v3)
        .expect("the key moves back beside the record");
    let back = store
        .read(|tx| tx.find(&tickets_v3, &Filter::all(), &Order::by_key(), 9))
        .unwrap();
    assert_eq!(
        ticket_rows(&back),
        [
            (vec![Value::Int(added[0].key)], queued("a")),
            (vec![Value::Int(added[1].key)], queued("b")),
            (vec![Value::Int(next.key)], queued("d")),
        ]
    );
    let after = store
        .write(|tx| tx.insert_assigned(&tickets_v3, &queued("e")))
        .unwrap();
    assert!(after.key > next.key);
}

/// A copy into a table whose assigned key is a field of the record refuses a row keyed 0, which
/// marks a record the database has not given its key, as a write does; every row stays.
pub fn a_copy_into_an_assigned_key_field_refuses_a_row_keyed_0(maker: &dyn Maker) {
    let plain = Table::new::<Ticket>("zero_ledger").key(&["id"]);
    let store = maker.store(&named("zero", 1, &[&plain])).unwrap();
    store
        .write(|tx| {
            tx.insert(&plain, &ticket(5, "five"))?;
            tx.insert(&plain, &ticket(0, "zero"))
        })
        .unwrap();
    drop(store);
    let assigned = tickets("zero_ledger");
    let schema = RecordSchema::builder("zero", 2)
        .table(&assigned)
        .step(2, Step::copy(&plain, "zero_ledger", Ok))
        .build()
        .unwrap();
    let refused = maker.store(&schema).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::InvalidData, "{refused}");
    assert!(refused.to_string().contains("keyed 0"), "{refused}");
    let kept = maker
        .database()
        .unwrap()
        .read_one("SELECT count(*) FROM zero_ledger", &[])
        .unwrap();
    assert_eq!(kept[0].get(0), Some(&Value::Int(2)));
}
