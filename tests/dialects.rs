//! One schema with each dialect's own DDL: full-text and spatial search that both databases
//! answer the same way.

#![cfg(any(feature = "sqlite", feature = "testing"))]

mod support;

use coqui_sql::{Database, Dialect, Schema, Text};

fn schema() -> Schema {
    Schema::builder("dialect_schema", 1)
        .label("tests/dialects.rs")
        .objects(
            Text::new()
                .shared(
                    "CREATE TABLE IF NOT EXISTS dialect_schema (version INTEGER NOT NULL);
                     CREATE TABLE IF NOT EXISTS places (id INTEGER PRIMARY KEY, name TEXT NOT NULL);",
                )
                .sqlite(
                    "CREATE TABLE IF NOT EXISTS dialect_schema (version INTEGER NOT NULL);
                     CREATE TABLE IF NOT EXISTS places (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
                     CREATE VIEW IF NOT EXISTS place_names AS SELECT id, name FROM places;
                     CREATE VIRTUAL TABLE IF NOT EXISTS docs USING fts5(body);
                     CREATE VIRTUAL TABLE IF NOT EXISTS spots USING rtree(id, min_x, max_x, min_y, max_y);",
                )
                .postgres(
                    "CREATE TABLE IF NOT EXISTS dialect_schema (version INTEGER NOT NULL);
                     CREATE TABLE IF NOT EXISTS places (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
                     CREATE OR REPLACE VIEW place_names AS SELECT id, name FROM places;
                     CREATE TABLE IF NOT EXISTS docs (
                         id SERIAL PRIMARY KEY,
                         body TEXT NOT NULL,
                         body_tsv tsvector GENERATED ALWAYS AS (to_tsvector('simple'::regconfig, body)) STORED
                     );
                     CREATE INDEX IF NOT EXISTS docs_tsv ON docs USING GIN (body_tsv);
                     CREATE TABLE IF NOT EXISTS spots (id INTEGER PRIMARY KEY, area box NOT NULL);
                     CREATE INDEX IF NOT EXISTS spots_area ON spots USING GIST (area);",
                ),
        )
        .build()
        .unwrap()
}

fn open(fixture: &support::Fixture) -> Database {
    Database::builder(fixture.location.clone())
        .schema(schema())
        .open()
        .unwrap()
}

on_each_dialect!(
    a_schema_with_each_dialects_own_ddl_opens_twice_with_no_change,
    |fixture| {
        let first = open(&fixture);
        let schema = schema();
        let before = first.read(|tx| schema.objects_present(tx)).unwrap();
        let second = open(&fixture);
        let after = second.read(|tx| schema.objects_present(tx)).unwrap();
        assert_eq!(before, after);
        for name in ["places", "place_names", "docs", "spots"] {
            assert!(after.contains(name), "{name} in {after:?}");
        }
    }
);

on_each_dialect!(
    full_text_search_finds_the_same_row_through_each_dialects_own_query,
    |fixture| {
        let database = open(&fixture);
        database
            .write(|tx| {
                tx.execute(
                    "INSERT INTO docs (body) VALUES ($1)",
                    &["the quick brown fox".into()],
                )?;
                tx.execute(
                    "INSERT INTO docs (body) VALUES ($1)",
                    &["a lazy dog".into()],
                )
            })
            .unwrap();
        let query = match database.dialect() {
            Dialect::Postgres => {
                "SELECT body FROM docs WHERE body_tsv @@ websearch_to_tsquery('simple', $1)"
            }
            _ => "SELECT body FROM docs WHERE docs MATCH $1",
        };
        let found = database
            .read(|tx| tx.query(query, &["brown".into()]))
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].text(0).unwrap(), "the quick brown fox");
    }
);

on_each_dialect!(
    a_range_search_finds_the_same_place_through_each_dialects_own_query,
    |fixture| {
        let database = open(&fixture);
        database
            .write(|tx| match tx.dialect() {
                Dialect::Postgres => tx.execute(
                    "INSERT INTO spots (id, area) VALUES (1, box(point(0, 0), point(10, 10)))",
                    &[],
                ),
                _ => tx.execute("INSERT INTO spots VALUES (1, 0, 10, 0, 10)", &[]),
            })
            .unwrap();
        let ids = |x: f64, y: f64| -> Vec<i64> {
            database
            .read(|tx| match tx.dialect() {
                Dialect::Postgres => tx.query(
                    "SELECT id FROM spots WHERE area && box(point($1::float8, $2::float8), point($1::float8, $2::float8))",
                    &[x.into(), y.into()],
                ),
                _ => tx.query(
                    "SELECT id FROM spots WHERE min_x <= $1 AND max_x >= $1 AND min_y <= $2 AND max_y >= $2",
                    &[x.into(), y.into()],
                ),
            })
            .unwrap()
            .iter()
            .map(|row| row.int(0).unwrap())
            .collect()
        };
        assert_eq!(ids(5.0, 5.0), vec![1]);
        assert!(ids(50.0, 50.0).is_empty());
    }
);

on_each_dialect!(a_view_is_made_and_answers, |fixture| {
    let database = open(&fixture);
    database
        .write(|tx| tx.execute("INSERT INTO places (id, name) VALUES (1, 'home')", &[]))
        .unwrap();
    let name = database
        .read(|tx| tx.query_opt("SELECT name FROM place_names WHERE id = 1", &[]))
        .unwrap()
        .unwrap()
        .text(0)
        .unwrap();
    assert_eq!(name, "home");
});
