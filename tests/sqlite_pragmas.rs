//! PRAGMAs applied to every connection a SQLite database makes.

#![cfg(feature = "sqlite")]

mod support;

use std::sync::{Arc, Barrier};

use coqui_sql::{Database, ErrorKind, Schema, Text};

fn schema() -> Schema {
    Schema::builder("pragma_schema", 1)
        .objects(Text::new().shared(
            "CREATE TABLE IF NOT EXISTS pragma_schema (version INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS parents (id INTEGER PRIMARY KEY);
             CREATE TABLE IF NOT EXISTS children (
                 id INTEGER PRIMARY KEY,
                 parent INTEGER NOT NULL REFERENCES parents (id)
             );",
        ))
        .build()
        .unwrap()
}

/// What `PRAGMA name` says on `connections` connections open at once.
fn pragma_on_each_connection(database: &Database, name: &str, connections: usize) -> Vec<i64> {
    let barrier = Arc::new(Barrier::new(connections));
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..connections)
            .map(|_| {
                let barrier = barrier.clone();
                scope.spawn(move || {
                    database
                        .read(|tx| {
                            // Every thread holds its connection until all have one.
                            barrier.wait();
                            tx.query(&format!("PRAGMA {name}"), &[])
                        })
                        .unwrap()[0]
                        .int(0)
                        .unwrap()
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|each| each.join().unwrap())
            .collect()
    })
}

#[test]
fn without_a_pragma_a_connection_keeps_sqlites_defaults() {
    let fixture = support::sqlite();
    let database = Database::builder(fixture.location.clone())
        .pool_size(3)
        .schema(schema())
        .open()
        .unwrap();
    assert_eq!(
        pragma_on_each_connection(&database, "foreign_keys", 3),
        [1, 1, 1]
    );
    assert_eq!(
        pragma_on_each_connection(&database, "synchronous", 3),
        [2, 2, 2]
    );
    // The bundled SQLite is built with foreign keys on, so an orphan is refused.
    let refused = database
        .write(|tx| tx.execute("INSERT INTO children (id, parent) VALUES (1, 99)", &[]))
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Conflict, "{refused}");
}

#[test]
fn a_pragma_is_applied_to_every_connection_the_pool_makes() {
    let fixture = support::sqlite();
    let database = Database::builder(fixture.location.clone())
        .pool_size(3)
        .sqlite_pragma("foreign_keys", "OFF")
        .sqlite_pragma("synchronous", "NORMAL")
        .schema(schema())
        .open()
        .unwrap();
    assert_eq!(
        pragma_on_each_connection(&database, "foreign_keys", 3),
        [0, 0, 0]
    );
    assert_eq!(
        pragma_on_each_connection(&database, "synchronous", 3),
        [1, 1, 1]
    );
    // `foreign_keys` is off: a child without a parent is accepted.
    database
        .write(|tx| tx.execute("INSERT INTO children (id, parent) VALUES (1, 99)", &[]))
        .unwrap();
}

#[test]
fn a_name_or_value_that_is_not_a_pragma_is_refused_before_anything_runs() {
    let fixture = support::sqlite();
    for (name, value) in [
        ("foreign_keys; DROP TABLE parents", "ON"),
        ("foreign keys", "ON"),
        ("", "ON"),
        ("foreign_keys", "ON; DROP TABLE parents"),
        ("foreign_keys", ""),
        ("cache_size", "'x'"),
    ] {
        let refused = Database::builder(fixture.location.clone())
            .sqlite_pragma(name, value)
            .open()
            .unwrap_err();
        assert_eq!(
            refused.kind(),
            ErrorKind::Usage,
            "{name}={value}: {refused}"
        );
    }
}

#[test]
fn a_negative_number_is_a_value() {
    let fixture = support::sqlite();
    let database = Database::builder(fixture.location.clone())
        .sqlite_pragma("cache_size", "-2000")
        .open()
        .unwrap();
    assert_eq!(
        pragma_on_each_connection(&database, "cache_size", 1),
        [-2000]
    );
}

/// The pragmas of a PostgreSQL database are not read: a session setting is that database's own.
#[test]
fn a_session_setting_is_not_a_pragma() {
    let fixture = support::sqlite();
    let database = Database::builder(fixture.location.clone())
        .session_setting("statement_timeout", "1s")
        .open()
        .unwrap();
    assert_eq!(pragma_on_each_connection(&database, "foreign_keys", 1), [1]);
}
