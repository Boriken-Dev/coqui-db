//! Schemas: what is made, what is refused, and what two openers at once make.

#![cfg(any(feature = "sqlite", feature = "testing"))]

mod support;

use std::sync::{Arc, Barrier};

use coqui_sql::{Database, ErrorKind, Schema, Text};

fn schema_of(version: i64, objects: &str) -> Schema {
    Schema::builder("vt", version)
        .label("tests/schema.sql")
        .objects(Text::new().shared(objects))
        .build()
        .unwrap()
}

const BASE: &str = "CREATE TABLE IF NOT EXISTS vt (version INTEGER NOT NULL);";

fn versions(database: &Database) -> Vec<i64> {
    database
        .read(|tx| tx.query("SELECT version FROM vt ORDER BY version", &[]))
        .unwrap()
        .iter()
        .map(|row| row.int(0).unwrap())
        .collect()
}

// Opening needs one.

on_each_dialect!(
    what_is_missing_is_made_and_nothing_else_is_touched,
    |fixture| {
        let first = Database::builder(fixture.location.clone())
            .schema(schema_of(
                1,
                &format!("{BASE} CREATE TABLE IF NOT EXISTS a (x INTEGER);"),
            ))
            .open()
            .unwrap();
        first
            .write(|tx| {
                tx.batch("CREATE TABLE stranger (q INTEGER)")?;
                tx.execute("INSERT INTO a (x) VALUES (1)", &[])
            })
            .unwrap();
        let schema = schema_of(
            1,
            &format!(
                "{BASE} CREATE TABLE IF NOT EXISTS a (x INTEGER);
             CREATE TABLE IF NOT EXISTS b (y INTEGER);
             CREATE INDEX IF NOT EXISTS ia ON a (x);"
            ),
        );
        let second = Database::builder(fixture.location.clone())
            .schema(schema.clone())
            .open()
            .unwrap();
        let present = second.read(|tx| schema.objects_present(tx)).unwrap();
        for name in ["vt", "a", "b", "ia", "stranger"] {
            assert!(present.contains(name), "{name} in {present:?}");
        }
        assert_eq!(
            second
                .read(|tx| tx.query_opt("SELECT count(*) FROM a", &[]))
                .unwrap()
                .unwrap()
                .int(0)
                .unwrap(),
            1,
            "the rows a table held are kept"
        );
        assert_eq!(second.read(|tx| schema.stored_version(tx)).unwrap(), 1);
        assert_eq!(versions(&second), vec![1], "the version is recorded once");
    }
);

on_each_dialect!(
    a_table_without_a_column_the_schema_gives_it_is_refused_by_name,
    |fixture| {
        Database::builder(fixture.location.clone())
            .schema(schema_of(
                1,
                &format!("{BASE} CREATE TABLE IF NOT EXISTS t (id INTEGER);"),
            ))
            .open()
            .unwrap();
        let failure = Database::builder(fixture.location.clone())
            .schema(schema_of(
                1,
                &format!("{BASE} CREATE TABLE IF NOT EXISTS t (id INTEGER, name TEXT);"),
            ))
            .open()
            .unwrap_err();
        assert_eq!(failure.kind(), ErrorKind::SchemaLacking);
        let message = failure.to_string();
        assert!(message.contains("table t lacks column name"), "{message}");
        assert!(
            message.contains("tests/schema.sql"),
            "the label names the source: {message}"
        );
    }
);

on_each_dialect!(a_newer_database_is_refused_at_open, |fixture| {
    Database::builder(fixture.location.clone())
        .schema(schema_of(3, BASE))
        .open()
        .unwrap();
    let failure = Database::builder(fixture.location.clone())
        .schema(schema_of(2, BASE))
        .open()
        .unwrap_err();
    assert_eq!(failure.kind(), ErrorKind::SchemaNewer);
    assert!(failure.to_string().contains("version 3"), "{failure}");
});

on_each_dialect!(two_openers_at_once_each_find_the_schema_whole, |fixture| {
    let objects = format!(
        "{BASE} CREATE TABLE IF NOT EXISTS a (x INTEGER);
         CREATE TABLE IF NOT EXISTS b (y INTEGER);
         CREATE INDEX IF NOT EXISTS ia ON a (x);"
    );
    let start = Arc::new(Barrier::new(6));
    let openers: Vec<_> = (0..6)
        .map(|_| {
            let location = fixture.location.clone();
            let objects = objects.clone();
            let start = start.clone();
            std::thread::spawn(move || {
                let schema = schema_of(1, &objects);
                start.wait();
                let database = Database::builder(location)
                    .schema(schema.clone())
                    .open()
                    .unwrap();
                let present = database.read(|tx| schema.objects_present(tx)).unwrap();
                ["vt", "a", "b", "ia"]
                    .iter()
                    .all(|name| present.contains(*name))
            })
        })
        .collect();
    for opener in openers {
        assert!(opener.join().unwrap());
    }
});

on_each_dialect!(
    steps_run_once_each_in_order_and_record_their_version,
    |fixture| {
        let table =
            format!("{BASE} CREATE TABLE IF NOT EXISTS items (id INTEGER, a INTEGER, b INTEGER);");
        Database::builder(fixture.location.clone())
            .schema(schema_of(
                1,
                &format!("{BASE} CREATE TABLE IF NOT EXISTS items (id INTEGER);"),
            ))
            .open()
            .unwrap();
        let upgraded = Schema::builder("vt", 3)
            .objects(Text::new().shared(table.as_str()))
            .step(
                2,
                Text::new().shared("ALTER TABLE items ADD COLUMN a INTEGER"),
            )
            .step(
                3,
                Text::new().shared("ALTER TABLE items ADD COLUMN b INTEGER"),
            )
            .build()
            .unwrap();
        let database = Database::builder(fixture.location.clone())
            .schema(upgraded.clone())
            .open()
            .unwrap();
        assert_eq!(versions(&database), vec![1, 2, 3]);
        assert_eq!(database.read(|tx| upgraded.stored_version(tx)).unwrap(), 3);
        // A second open runs no step again: the ALTER would fail on a column that exists.
        let again = Database::builder(fixture.location.clone())
            .schema(upgraded.clone())
            .open()
            .unwrap();
        assert_eq!(versions(&again), vec![1, 2, 3]);
    }
);

on_each_dialect!(
    a_fresh_database_takes_the_latest_shape_and_runs_no_step,
    |fixture| {
        let upgraded = Schema::builder("vt", 3)
            .objects(Text::new().shared(format!(
                "{BASE} CREATE TABLE IF NOT EXISTS items (id INTEGER, a INTEGER, b INTEGER);"
            )))
            .step(
                2,
                Text::new().shared("ALTER TABLE items ADD COLUMN a INTEGER"),
            )
            .step(
                3,
                Text::new().shared("ALTER TABLE items ADD COLUMN b INTEGER"),
            )
            .build()
            .unwrap();
        let database = Database::builder(fixture.location.clone())
            .schema(upgraded)
            .open()
            .unwrap();
        assert_eq!(versions(&database), vec![3]);
    }
);

on_each_dialect!(
    a_seed_runs_only_while_its_count_is_below_the_bound,
    |fixture| {
        let schema = Schema::builder("vt", 1)
            .objects(Text::new().shared(format!(
                "{BASE} CREATE TABLE IF NOT EXISTS seeds (name TEXT PRIMARY KEY);"
            )))
            .seed(
                Text::new().shared(
                    "INSERT INTO seeds (name) VALUES ('a'), ('b') ON CONFLICT (name) DO NOTHING",
                ),
                "SELECT count(*) FROM seeds",
                2,
            )
            .build()
            .unwrap();
        let open = || {
            Database::builder(fixture.location.clone())
                .schema(schema.clone())
                .open()
                .unwrap()
        };
        let names = |database: &Database| -> Vec<String> {
            database
                .read(|tx| tx.query("SELECT name FROM seeds ORDER BY name", &[]))
                .unwrap()
                .iter()
                .map(|row| row.text(0).unwrap())
                .collect()
        };
        let database = open();
        assert_eq!(names(&database), ["a", "b"]);
        database
            .write(|tx| {
                tx.execute("DELETE FROM seeds WHERE name = 'a'", &[])?;
                tx.execute("INSERT INTO seeds (name) VALUES ('c')", &[])
            })
            .unwrap();
        // Two rows remain, which is not fewer than two: the seed does not run, and 'a' stays gone.
        assert_eq!(names(&open()), ["b", "c"]);
        database
            .write(|tx| tx.execute("DELETE FROM seeds WHERE name = 'c'", &[]))
            .unwrap();
        assert_eq!(names(&open()), ["a", "b"], "one row is fewer than two");
    }
);

#[cfg(feature = "testing")]
mod without_the_right_to_create {
    use super::*;
    use coqui_sql::Location;
    use coqui_sql::testing;

    /// A role that may read and write the test schema but not create in it, dropped with this.
    struct Role {
        name: String,
        server: String,
        schema: String,
    }

    impl Role {
        fn new(server: &str, schema: &str) -> Self {
            let name = format!("coqui_sql_ro_{}", &schema[schema.len() - 12..]);
            testing::admin(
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

        fn grant_on_tables(&self) {
            testing::admin(
                &Location::parse(&self.server).unwrap(),
                &format!(
                    "GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA {} TO {}",
                    self.schema, self.name
                ),
            )
            .unwrap();
        }

        fn location(&self) -> Location {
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

    impl Drop for Role {
        fn drop(&mut self) {
            let _ = testing::admin(
                &Location::parse(&self.server).unwrap(),
                &format!(
                    "DROP OWNED BY {name}; DROP ROLE IF EXISTS {name}",
                    name = self.name
                ),
            );
        }
    }

    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn a_role_that_may_not_create_opens_a_whole_database_and_is_refused_a_lacking_one() {
        let server = support::required(support::POSTGRES_URL);
        let schema = testing::TestSchema::create(&server).unwrap();
        let name = schema.name().to_owned();
        let whole = schema_of(
            1,
            &format!("{BASE} CREATE TABLE IF NOT EXISTS a (x INTEGER);"),
        );
        Database::builder(schema.location())
            .schema(whole.clone())
            .open()
            .unwrap();
        let role = Role::new(&server, &name);
        role.grant_on_tables();

        // Nothing is missing, so nothing is run, and a role without CREATE is not refused.
        let database = Database::builder(role.location())
            .schema(whole)
            .open()
            .unwrap();
        database
            .write(|tx| tx.execute("INSERT INTO a (x) VALUES (1)", &[]))
            .unwrap();

        // Something is missing: the refusal names it, the role and the schema.
        let lacking = schema_of(
            1,
            &format!(
                "{BASE} CREATE TABLE IF NOT EXISTS a (x INTEGER);
                 CREATE TABLE IF NOT EXISTS b (y INTEGER);
                 CREATE INDEX IF NOT EXISTS ib ON b (y);"
            ),
        );
        let failure = Database::builder(role.location())
            .schema(lacking)
            .open()
            .unwrap_err();
        assert_eq!(failure.kind(), ErrorKind::PermissionDenied, "{failure}");
        let message = failure.to_string();
        for needed in ["b", "ib", role.name.as_str(), name.as_str()] {
            assert!(message.contains(needed), "{needed} in {message}");
        }
    }
}

// Columns the check reads out of the text of a table.

#[cfg(feature = "sqlite")]
#[test]
fn an_fts5_table_with_unindexed_columns_and_spaced_options_opens_again() {
    let fixture = support::sqlite();
    let objects = format!(
        "{BASE} CREATE VIRTUAL TABLE IF NOT EXISTS docs USING fts5(
             title,
             item UNINDEXED,
             \"note\" UNINDEXED,
             tokenize = 'porter unicode61',
             prefix = '2 3'
         );"
    );
    let first = Database::builder(fixture.location.clone())
        .schema(schema_of(1, &objects))
        .open()
        .unwrap();
    first
        .write(|tx| {
            tx.execute(
                "INSERT INTO docs (title, item, note) VALUES ('running fast', 'a-1', 'n')",
                &[],
            )
        })
        .unwrap();
    // The second open runs the check for the columns the text names: `UNINDEXED`, `tokenize` and
    // `prefix` are no columns of the table.
    let second = Database::builder(fixture.location.clone())
        .schema(schema_of(1, &objects))
        .open()
        .expect("every column the text names is there, and only those");
    let found = second
        .read(|tx| tx.query("SELECT item FROM docs WHERE docs MATCH 'run'", &[]))
        .unwrap();
    assert_eq!(found[0].text(0).unwrap(), "a-1");
}

#[cfg(feature = "sqlite")]
#[test]
fn a_column_the_text_names_that_the_table_lacks_is_refused_even_in_an_fts5_table() {
    let fixture = support::sqlite();
    let old = format!(
        "{BASE} CREATE VIRTUAL TABLE IF NOT EXISTS docs USING fts5(title, tokenize = 'porter');"
    );
    let new = format!(
        "{BASE} CREATE VIRTUAL TABLE IF NOT EXISTS docs USING fts5(title, item UNINDEXED, \
         tokenize = 'porter');"
    );
    Database::builder(fixture.location.clone())
        .schema(schema_of(1, &old))
        .open()
        .unwrap();
    let refused = Database::builder(fixture.location.clone())
        .schema(schema_of(1, &new))
        .open()
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::SchemaLacking, "{refused}");
    assert!(refused.to_string().contains("item"), "{refused}");
    assert!(
        !refused.to_string().contains("tokenize") && !refused.to_string().contains("unindexed"),
        "{refused}"
    );
}

#[cfg(feature = "testing")]
#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
fn a_postgres_generated_column_parses_opens_and_is_filled_by_the_server() {
    let fixture = support::postgres();
    let objects = format!(
        "{BASE} CREATE TABLE IF NOT EXISTS articles (
             id INTEGER PRIMARY KEY,
             title TEXT NOT NULL,
             search tsvector GENERATED ALWAYS AS (to_tsvector('simple', title)) STORED,
             CONSTRAINT titled CHECK (title <> '')
         );
         CREATE INDEX IF NOT EXISTS articles_search ON articles USING gin (search);"
    );
    let first = Database::builder(fixture.location.clone())
        .schema(schema_of(1, &objects))
        .open()
        .unwrap();
    first
        .write(|tx| {
            tx.execute(
                "INSERT INTO articles (id, title) VALUES (1, 'Quick brown fox')",
                &[],
            )
        })
        .unwrap();
    // Opened again, the check finds `search` among the table's columns.
    let second = Database::builder(fixture.location.clone())
        .schema(schema_of(1, &objects))
        .open()
        .unwrap();
    let found = second
        .read(|tx| {
            tx.query(
                "SELECT id FROM articles WHERE search @@ to_tsquery('simple', 'fox')",
                &[],
            )
        })
        .unwrap();
    assert_eq!(found[0].int(0).unwrap(), 1);
}
