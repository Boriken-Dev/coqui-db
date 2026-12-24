//! Record stores of PostgreSQL opened where the digest of a schema cannot be kept: by a role that
//! may not write it, and while others read the table it is a new column of.

#![cfg(all(feature = "records", feature = "testing"))]

mod support;

use std::time::{Duration, Instant};

use coqui_db::records::{RecordSchema, Store, Table};
use coqui_db::testing::{TestSchema, admin};
use coqui_db::{Error, ErrorKind, Location, Settings};
use support::{POSTGRES_URL, Role, required};

#[derive(guatiao::ToValue, guatiao::FromValue, guatiao::Schema, Debug, Clone, PartialEq)]
struct Note {
    id: String,
    n: i64,
}

fn schema(name: &str) -> RecordSchema {
    RecordSchema::builder(name, 1)
        .table(&Table::new::<Note>(name).key(&["id"]).index(&["n"]))
        .build()
        .unwrap()
}

/// Opens `schema` at `location` and answers the statements it took.
fn asked(location: &Location, schema: &RecordSchema) -> coqui_db::Result<u64> {
    let store = Store::open(location.clone(), schema, Settings::default())?;
    Ok(store.database().unwrap().stats().statements)
}

/// Leaves the version table as a build that keeps no digest made it.
fn before_digests(location: &Location) {
    admin(location, "ALTER TABLE coqui_db_schema DROP COLUMN digest").unwrap();
}

#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
fn a_role_that_may_not_write_the_version_table_opens_the_store_every_time() {
    let server = required(POSTGRES_URL);
    let place = TestSchema::create(&server).unwrap();
    let notes = schema("notes");
    asked(&place.location(), &notes).unwrap();
    let role = Role::new(&server, place.name());
    role.grant("SELECT");
    assert_eq!(asked(&role.location(), &notes).unwrap(), 1);
    // With no digest kept, or no column for it, the store is checked whole by every open.
    admin(
        &place.location(),
        "UPDATE coqui_db_schema SET digest = NULL",
    )
    .unwrap();
    for _ in 0..2 {
        assert!(asked(&role.location(), &notes).unwrap() > 1);
    }
    before_digests(&place.location());
    for _ in 0..2 {
        assert!(asked(&role.location(), &notes).unwrap() > 1);
    }
    // What the role would have to make is still refused, as it is.
    let refused = asked(&role.location(), &schema("others")).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::PermissionDenied, "{refused}");
    // The owner's open keeps it, for the role too.
    assert!(asked(&place.location(), &notes).unwrap() > 1);
    assert_eq!(asked(&role.location(), &notes).unwrap(), 1);
}

#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
fn an_open_does_not_wait_for_readers_of_the_version_table() {
    let server = required(POSTGRES_URL);
    let place = TestSchema::create(&server).unwrap();
    let location = place.location();
    let notes = schema("notes");
    asked(&location, &notes).unwrap();
    before_digests(&location);
    let reader = coqui_db::Database::builder(location.clone())
        .open()
        .unwrap();
    reader
        .read(|tx| {
            tx.query("SELECT version FROM coqui_db_schema", &[])?;
            let started = Instant::now();
            assert!(asked(&location, &notes)? > 1);
            assert!(started.elapsed() < Duration::from_secs(5));
            Ok::<_, Error>(())
        })
        .unwrap();
    assert!(asked(&location, &notes).unwrap() > 1, "it was not kept");
    assert_eq!(asked(&location, &notes).unwrap(), 1);
}

/// A dump brings the digest along; the table it is restored to is another, so the first open
/// after it checks whole what the restore made.
#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
fn a_digest_copied_to_another_table_vouches_for_nothing() {
    let place = TestSchema::create(&required(POSTGRES_URL)).unwrap();
    let location = place.location();
    let notes = schema("notes");
    asked(&location, &notes).unwrap();
    admin(
        &location,
        "ALTER TABLE coqui_db_schema RENAME TO dumped; \
         CREATE TABLE coqui_db_schema (LIKE dumped INCLUDING ALL); \
         INSERT INTO coqui_db_schema SELECT * FROM dumped; DROP TABLE dumped",
    )
    .unwrap();
    assert!(asked(&location, &notes).unwrap() > 1);
    assert_eq!(asked(&location, &notes).unwrap(), 1);
}

/// A version table the search path finds past the schema objects are made in is another store's.
#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
fn a_digest_further_down_the_search_path_is_not_this_store_s() {
    let server = required(POSTGRES_URL);
    let (here, there) = (
        TestSchema::create(&server).unwrap(),
        TestSchema::create(&server).unwrap(),
    );
    let notes = schema("notes");
    asked(&there.location(), &notes).unwrap();
    let both = Location::parse(
        &here
            .location()
            .as_str()
            .replace(here.name(), &format!("{}%2C{}", here.name(), there.name())),
    )
    .unwrap();
    assert!(asked(&both, &notes).unwrap() > 1);
    assert_eq!(asked(&here.location(), &notes).unwrap(), 1);
}
