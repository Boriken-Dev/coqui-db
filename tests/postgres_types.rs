//! The types a parameter may be on PostgreSQL, and the cast that reaches the others.

#![cfg(feature = "testing")]

mod support;

use coqui_db::{Database, ErrorKind, Schema, Text, Value};

fn open(fixture: &support::Fixture) -> Database {
    let schema = Schema::builder("types_schema", 1)
        .objects(Text::new().shared(
            "CREATE TABLE IF NOT EXISTS types_schema (version INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS shapes (
                 id INTEGER PRIMARY KEY,
                 area box,
                 meta jsonb,
                 at timestamptz,
                 weight real
             );",
        ))
        .build()
        .unwrap();
    Database::builder(fixture.location.clone())
        .schema(schema)
        .open()
        .unwrap()
}

#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
fn a_parameter_the_server_types_as_box_jsonb_timestamptz_or_float4_reads_the_values_text() {
    let fixture = support::postgres();
    let database = open(&fixture);
    for (column, value) in [
        ("area", Value::from("(1,1),(2,2)")),
        ("meta", Value::from("{\"a\": 1}")),
        ("at", Value::from("2026-01-02T03:04:05Z")),
        ("weight", Value::Real(1.5)),
    ] {
        database
            .write(|tx| {
                tx.execute(
                    &format!("INSERT INTO shapes (id, {column}) VALUES (1, $1)"),
                    std::slice::from_ref(&value),
                )?;
                tx.execute("DELETE FROM shapes", &[])
            })
            .unwrap_or_else(|refused| panic!("{column}: {refused}"));
    }
    // A text the type does not read is the server's refusal, with nothing written.
    let refused = database
        .write(|tx| {
            tx.execute(
                "INSERT INTO shapes (id, meta) VALUES (1, $1)",
                &[Value::from("{not json")],
            )
        })
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Other, "{refused}");
    // A number that does not fit the type is refused too, an integer beyond `int2` for one.
    let refused = database
        .write(|tx| tx.execute("SELECT $1::int2", &[Value::Int(70_000)]))
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Other, "{refused}");
}

#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
fn a_cast_from_text_or_float8_in_the_sql_binds_the_other_types() {
    let fixture = support::postgres();
    let database = open(&fixture);
    database
        .write(|tx| {
            tx.execute(
                "INSERT INTO shapes (id, area, meta, at, weight) VALUES \
                 ($1, $2::text::box, $3::text::jsonb, $4::text::timestamptz, $5::float8::real)",
                &[
                    Value::Int(1),
                    Value::from("(1,1),(2,2)"),
                    Value::from("{\"a\": 1}"),
                    Value::from("2026-01-02T03:04:05Z"),
                    Value::Real(1.5),
                ],
            )
        })
        .unwrap();
    // A value of those types is read back as text, or as a type the values hold, by the SQL.
    let row = database
        .read_one(
            "SELECT area::text, meta ->> 'a', \
             to_char(at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS'), weight::float8 \
             FROM shapes WHERE id = 1",
            &[],
        )
        .unwrap();
    assert_eq!(row[0].text(0).unwrap(), "(2,2),(1,1)");
    assert_eq!(row[0].text(1).unwrap(), "1");
    assert_eq!(row[0].text(2).unwrap(), "2026-01-02T03:04:05");
    assert!((row[0].real(3).unwrap() - 1.5).abs() < f64::EPSILON);
    // And a comparison binds the same way.
    let found = database
        .read_one(
            "SELECT id FROM shapes WHERE area ~= $1::text::box AND weight = $2::float8::real",
            &[Value::from("(2,2),(1,1)"), Value::Real(1.5)],
        )
        .unwrap();
    assert_eq!(found[0].int(0).unwrap(), 1);
}

#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
fn the_types_a_parameter_may_be_bind_without_a_cast() {
    let fixture = support::postgres();
    let database = open(&fixture);
    let row = database
        .read_one(
            "SELECT $1::bool, $2::int2, $3::int4, $4::int8, $5::float8, $6::text, $7::varchar, \
             $8::bytea",
            &[
                Value::Int(1),
                Value::Int(2),
                Value::Int(3),
                Value::Int(4),
                Value::Real(5.5),
                Value::from("six"),
                Value::from("seven"),
                Value::Bytes(vec![8]),
            ],
        )
        .unwrap();
    assert_eq!(row[0].int(0).unwrap(), 1);
    assert_eq!(row[0].int(3).unwrap(), 4);
    assert_eq!(row[0].text(5).unwrap(), "six");
    assert_eq!(row[0].text(6).unwrap(), "seven");
}
