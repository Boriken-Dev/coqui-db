//! What a statement costs in round trips on PostgreSQL, counted at the socket by a relay in
//! between: a bound that holds without a clock, and (with `COQUI_RELAY_DELAY_MS`) the time a
//! far server would take.

#![cfg(all(feature = "records", feature = "testing"))]

mod support;

use core::time::Duration;
use std::time::Instant;

use coqui_db::records::{Claims, Distance, Nearest, RecordSchema, Store, Table, Vector};
use coqui_db::testing::TestSchema;
use coqui_db::{Database, Location, Settings, Value};
use guatiao::{FromValue, Schema, Timestamp, ToValue};
use support::relay::{Relay, server_of};

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
struct Note {
    id: i64,
    text: String,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
struct Job {
    id: i64,
    state: String,
    holder: Option<String>,
    until: Option<Timestamp>,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
struct Spot {
    id: i64,
    near: Vec<f32>,
}

fn notes() -> Table<Note> {
    Table::new::<Note>("notes").key(&["id"])
}

fn jobs() -> Table<Job> {
    Table::new::<Job>("jobs").key(&["id"])
}

fn spots() -> Table<Spot> {
    Table::new::<Spot>("spots")
        .key(&["id"])
        .vector("near", Vector::new(2, Distance::Cosine))
}

fn note(id: i64) -> Note {
    Note {
        id,
        text: format!("note {id}"),
    }
}

/// Seven schemas of one table each, as a Station has.
fn seven() -> Vec<RecordSchema> {
    ["a", "b", "c", "d", "e", "f", "g"]
        .iter()
        .map(|name| {
            let table = Table::new::<Note>(&format!("seven_{name}")).key(&["id"]);
            RecordSchema::builder(&format!("seven_{name}"), 1)
                .table(&table)
                .build()
                .unwrap()
        })
        .collect()
}

fn one() -> RecordSchema {
    RecordSchema::builder("rt_one", 1)
        .table(&notes())
        .table(&jobs())
        .table(&spots())
        .build()
        .unwrap()
}

/// A schema of its own on the server, and a relay in front of it.
struct Rig {
    schema: TestSchema,
    relay: Relay,
}

impl Rig {
    fn new(delay: Duration) -> Rig {
        let server = support::required(support::POSTGRES_URL);
        let schema = TestSchema::create(&server).expect("a schema on the test server");
        let relay = Relay::start(&server_of(&server), delay);
        Rig { schema, relay }
    }

    /// The schema's location, through the relay.
    fn far(&self) -> Location {
        Location::parse(&self.relay.through(self.schema.location().as_str())).unwrap()
    }

    /// The schema's location, straight to the server.
    fn near(&self) -> Location {
        self.schema.location()
    }

    /// The round trips and the time of `work`.
    fn count<T>(&self, work: impl FnOnce() -> T) -> (u64, Duration) {
        self.relay.reset();
        let began = Instant::now();
        drop(work());
        let took = began.elapsed();
        (self.relay.trips(), took)
    }
}

/// Every case: its name, the round trips it took on the wire (a rollback no one waits for
/// included) and how long.
fn cases(delay: Duration) -> Vec<(&'static str, u64, Duration)> {
    let rig = Rig::new(delay);
    let mut found = Vec::new();

    // A connection.
    let (trips, took) = rig.count(|| Database::builder(rig.far()).open().unwrap());
    found.push(("a connection", trips, took));

    // Reads and a write of plain SQL.
    let database = Database::builder(rig.far())
        .schema(support::items_schema())
        .open()
        .unwrap();
    database
        .write(|tx| {
            tx.execute(
                "INSERT INTO items (id, name, n) VALUES ($1, $2, $3)",
                &[Value::Int(1), Value::from("one"), Value::Int(1)],
            )
        })
        .unwrap();
    let ask = "SELECT name FROM items WHERE id = $1";
    let (trips, took) = rig.count(|| database.read_one(ask, &[Value::Int(1)]).unwrap());
    found.push(("a lone read", trips, took));
    let (trips, took) = rig.count(|| database.read(|tx| tx.query(ask, &[Value::Int(1)])).unwrap());
    found.push(("a read in a transaction", trips, took));
    let (trips, took) = rig.count(|| database.read_statement(ask, &[Value::Int(1)]).unwrap());
    found.push(("a read_statement", trips, took));
    let (trips, took) = rig.count(|| {
        database
            .write(|tx| {
                tx.execute(
                    "UPDATE items SET n = $1 WHERE id = $2",
                    &[Value::Int(2), Value::Int(1)],
                )
            })
            .unwrap()
    });
    found.push(("a write of one statement", trips, took));
    drop(database);

    // The record layer.
    let store = Store::open(rig.far(), &one(), Settings::default()).unwrap();
    store.write(|tx| tx.put(&notes(), &note(1))).unwrap();
    let (trips, took) = rig.count(|| store.write(|tx| tx.put(&notes(), &note(2))).unwrap());
    found.push(("a record put", trips, took));
    let (trips, took) = rig.count(|| {
        store
            .write(|tx| {
                tx.hold(&[&notes()])?;
                tx.put(&notes(), &note(3))
            })
            .unwrap()
    });
    found.push(("a hold and a record put", trips, took));
    let (trips, took) = rig.count(|| store.read(|tx| tx.get(&notes(), &[Value::Int(1)])).unwrap());
    found.push(("a record get", trips, took));
    // Made by the server: a put of each row would cross the relay as often.
    store
        .write(|tx| {
            tx.sql(|tx| {
                tx.batch(
                    "INSERT INTO spots (\"id\", \"near\") \
                     SELECT n, '\\x0000803f0000803f'::bytea FROM generate_series(1, 3000) AS n",
                )
            })
        })
        .unwrap();
    let nearest = Nearest::to("near", &[1.0, 0.0]).limit(10);
    let (trips, took) = rig.count(|| store.read(|tx| tx.nearest(&spots(), &nearest)).unwrap());
    found.push(("the nearest of 3,000 rows", trips, took));
    for id in 1..=2 {
        store
            .write(|tx| {
                tx.put(
                    &jobs(),
                    &Job {
                        id,
                        state: "queued".to_owned(),
                        holder: None,
                        until: None,
                    },
                )
            })
            .unwrap();
    }
    let claims = Claims::new(&jobs(), "holder", "until").unwrap();
    let (trips, took) = rig.count(|| {
        store
            .write(|tx| claims.claim(tx, "me", Duration::from_secs(60), 1))
            .unwrap()
    });
    found.push(("a claim", trips, took));
    drop(store);

    // Opening a store of seven schemas, and checking them, on a database that has them.
    let schemas = seven();
    let mut made = Store::open(rig.near(), &schemas[0], Settings::default()).unwrap();
    for schema in &schemas[1..] {
        made.attach(schema).unwrap();
    }
    drop(made);
    let refs: Vec<&RecordSchema> = schemas.iter().collect();
    // One by one, as a store opens with `with_database` and `attach`.
    let (trips, took) = rig.count(|| {
        let database = Database::builder(rig.far()).open().unwrap();
        let mut store = Store::with_database(database, &schemas[0]).unwrap();
        for schema in &schemas[1..] {
            store.attach(schema).unwrap();
        }
        store
    });
    found.push(("opening seven schemas one by one", trips, took));
    // As a list.
    let began = Instant::now();
    rig.relay.reset();
    let database = Database::builder(rig.far()).open().unwrap();
    let store = Store::with_schemas(database, &refs).unwrap();
    let took = began.elapsed();
    found.push(("opening seven schemas as a list", rig.relay.trips(), took));
    let (trips, took) = rig.count(|| store.check().unwrap());
    found.push(("checking a store of seven schemas", trips, took));
    found
}

/// The round trips each case costs, without delay: what the code is held to.
#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
fn each_case_costs_the_round_trips_it_is_held_to() {
    let found = cases(Duration::from_millis(5));
    let names: Vec<&str> = found.iter().map(|(name, ..)| *name).collect();
    let held: Vec<&str> = HELD_TO.iter().map(|(name, _)| *name).collect();
    assert_eq!(names, held);
    for ((name, trips, _), (_, bound)) in found.iter().zip(HELD_TO) {
        assert!(
            *trips <= bound,
            "{name}: {trips} round trips, held to {bound}"
        );
    }
}

/// The most round trips each case may take, on the wire: a rollback no one waits for is one.
const HELD_TO: [(&str, u64); 13] = [
    ("a connection", 2),
    ("a lone read", 1),
    ("a read in a transaction", 2),
    ("a read_statement", 2),
    ("a write of one statement", 2),
    ("a record put", 3),
    ("a hold and a record put", 4),
    ("a record get", 2),
    ("the nearest of 3,000 rows", 3),
    ("a claim", 5),
    ("opening seven schemas one by one", 9),
    ("opening seven schemas as a list", 3),
    ("checking a store of seven schemas", 5),
];

/// Prints every case with the delay `COQUI_RELAY_DELAY_MS` names on each direction.
#[test]
#[ignore = "a measurement: needs COQUI_SQL_TEST_POSTGRES_URL"]
fn round_trip_numbers() {
    let delay = std::env::var("COQUI_RELAY_DELAY_MS")
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or(0);
    for (name, trips, took) in cases(Duration::from_millis(delay)) {
        println!(
            "NUMBERS {name}: {trips} round trips, {} ms",
            took.as_millis()
        );
    }
}

#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
fn a_server_that_refuses_startup_options_is_asked_again_and_gets_its_timeouts_by_set() {
    let server = support::required(support::POSTGRES_URL);
    let relay = Relay::start(&server_of(&server), Duration::ZERO);
    relay.refuse_startup_options();
    let location = Location::parse(&relay.through(&server)).unwrap();
    let database = Database::builder(location)
        .statement_timeout(Duration::from_millis(1500))
        .pool_size(2)
        .open()
        .expect("opens although the options are refused");
    let shown = |database: &Database| {
        database
            .read_one("SHOW statement_timeout", &[])
            .unwrap()
            .remove(0)
            .text(0)
            .unwrap()
    };
    assert_eq!(shown(&database), "1500ms");
    assert_eq!(relay.connections(), 2, "one refused, one asked again");
    // A second connection of the pool does not try the options again.
    std::thread::scope(|scope| {
        database
            .read(|_| {
                let other = scope.spawn(|| shown(&database)).join().unwrap();
                assert_eq!(other, "1500ms");
                Ok::<_, coqui_db::Error>(())
            })
            .unwrap();
    });
    assert_eq!(relay.connections(), 3, "the refusal is remembered");
}
