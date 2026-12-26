//! What the integration tests share: a database on each dialect, made fresh for a test.
#![allow(dead_code, reason = "each test binary uses some of these")]

use coqui_db::Location;

/// The variable naming a plaintext PostgreSQL server the tests may create schemas on.
pub const POSTGRES_URL: &str = "COQUI_SQL_TEST_POSTGRES_URL";
/// The variable naming a PostgreSQL server that takes TLS only.
pub const POSTGRES_TLS_URL: &str = "COQUI_SQL_TEST_POSTGRES_TLS_URL";

/// A location, and what keeps it alive: a directory for SQLite, a schema for PostgreSQL.
#[derive(Debug)]
pub struct Fixture {
    pub location: Location,
    _guard: Guard,
}

#[derive(Debug)]
enum Guard {
    Directory(tempfile::TempDir),
    #[cfg(feature = "testing")]
    Schema(coqui_db::testing::TestSchema),
}

/// The value of `name`, or a failure that says what to set: a PostgreSQL test run without its
/// server is a failure, never a pass.
pub fn required(name: &str) -> String {
    match std::env::var(name) {
        Ok(value) if !value.is_empty() => value,
        _ => panic!("{name} is not set: start the servers with tools/test-postgres.sh"),
    }
}

/// A SQLite file in a directory of its own.
pub fn sqlite() -> Fixture {
    let directory = tempfile::tempdir().expect("a temporary directory");
    let path = directory.path().join("test.db");
    let location = Location::parse(&format!("sqlite:{}", path.display())).expect("a location");
    Fixture {
        location,
        _guard: Guard::Directory(directory),
    }
}

/// A schema of its own on the PostgreSQL server `COQUI_SQL_TEST_POSTGRES_URL` names.
#[cfg(feature = "testing")]
pub fn postgres() -> Fixture {
    let schema = coqui_db::testing::TestSchema::create(&required(POSTGRES_URL))
        .expect("a schema on the test server");
    let location = schema.location();
    Fixture {
        location,
        _guard: Guard::Schema(schema),
    }
}

/// A role that may use the test schema and not create in it, dropped with this.
#[cfg(feature = "testing")]
pub struct Role {
    pub name: String,
    server: String,
    schema: String,
}

#[cfg(feature = "testing")]
impl Role {
    pub fn new(server: &str, schema: &str) -> Self {
        let name = format!("coqui_db_ro_{}", &schema[schema.len() - 12..]);
        coqui_db::testing::admin(
            &Location::parse(server).unwrap(),
            &format!(
                "CREATE ROLE {name} LOGIN PASSWORD 'ro-pass'; \
                 GRANT USAGE ON SCHEMA {schema} TO {name}"
            ),
        )
        .unwrap();
        Self {
            name,
            server: server.to_owned(),
            schema: schema.to_owned(),
        }
    }

    /// Gives it `rights` on every table the schema holds now.
    pub fn grant(&self, rights: &str) {
        coqui_db::testing::admin(
            &Location::parse(&self.server).unwrap(),
            &format!(
                "GRANT {rights} ON ALL TABLES IN SCHEMA {} TO {}",
                self.schema, self.name
            ),
        )
        .unwrap();
    }

    pub fn location(&self) -> Location {
        let (scheme, rest) = self.server.split_once("://").unwrap();
        let (_, host) = rest.split_once('@').unwrap();
        let (host, query) = host.split_once('?').unwrap_or((host, ""));
        let separator = if query.is_empty() { "" } else { "&" };
        Location::parse(&format!(
            "{scheme}://{}:ro-pass@{host}?{query}{separator}options=-c%20search_path%3D{}",
            self.name, self.schema
        ))
        .unwrap()
    }
}

#[cfg(feature = "testing")]
impl Drop for Role {
    fn drop(&mut self) {
        let _ = coqui_db::testing::admin(
            &Location::parse(&self.server).unwrap(),
            &format!(
                "DROP OWNED BY {name}; DROP ROLE IF EXISTS {name}",
                name = self.name
            ),
        );
    }
}

/// Runs `$body` with `$fixture` bound to a fresh database, once for each dialect: a test of the
/// name on SQLite, and an ignored one on PostgreSQL that fails when its server is not set.
#[macro_export]
macro_rules! on_each_dialect {
    ($name:ident, |$fixture:ident| $body:block) => {
        mod $name {
            #[allow(unused_imports)]
            use super::*;

            #[cfg(feature = "sqlite")]
            #[test]
            fn on_sqlite() {
                let $fixture = $crate::support::sqlite();
                $body
            }

            #[cfg(feature = "testing")]
            #[test]
            #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
            fn on_postgres() {
                let $fixture = $crate::support::postgres();
                $body
            }
        }
    };
}

/// A schema of one version table and one table of items, the same text on both dialects.
pub fn items_schema() -> coqui_db::Schema {
    coqui_db::Schema::builder("test_schema", 1)
        .label("the tests' items schema")
        .objects(coqui_db::Text::new().shared(
            "CREATE TABLE IF NOT EXISTS test_schema (version INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS items (
                 id INTEGER PRIMARY KEY,
                 name TEXT NOT NULL UNIQUE,
                 n INTEGER,
                 score DOUBLE PRECISION
             );
             CREATE TABLE IF NOT EXISTS counter (id INTEGER PRIMARY KEY, n INTEGER NOT NULL);",
        ))
        .build()
        .expect("the items schema parses")
}

/// A database on `fixture` with the items schema in place.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub fn open(fixture: &Fixture) -> coqui_db::Database {
    coqui_db::Database::builder(fixture.location.clone())
        .schema(items_schema())
        .open()
        .expect("the database opens")
}

/// `fixture`'s location with `option` (percent-encoded, as `name%3Dvalue`) added to the
/// `options` parameter of a PostgreSQL location.
pub fn with_server_option(fixture: &Fixture, option: &str) -> Location {
    Location::parse(&format!("{}%20-c%20{option}", fixture.location.as_str())).expect("a location")
}

/// The record suite, run on each store kind by `tests/records.rs`.
#[cfg(all(feature = "records", any(feature = "sqlite", feature = "postgres")))]
pub mod records;

/// A relay that counts a client's round trips to a server and may delay them.
pub mod relay;
