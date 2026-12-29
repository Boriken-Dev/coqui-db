//! Test support with no database named: a scratch database on the server a variable names or,
//! without one, in memory or in a file; the layout of a database, equal for a store brought up
//! by steps and one made fresh; and a table's rows in key order.

#![cfg(feature = "testing")]

mod support;

use coqui_db::testing::{Alone, Scratch};
use coqui_db::{Database, Dialect, ErrorKind};

/// A variable no machine sets, so a scratch falls back to what it keeps alone.
const NO_SERVER: &str = "COQUI_DB_TEST_NO_SERVER_IS_NAMED_HERE";

/// The variable a test on `dialect` names: the test server's, required, or none.
fn variable(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::Postgres => {
            support::required(support::POSTGRES_URL);
            support::POSTGRES_URL
        }
        _ => NO_SERVER,
    }
}

#[test]
fn a_scratch_file_is_one_plain_name() {
    for name in ["", ".", "..", "a/b.db", "a\\b.db"] {
        let refused = Scratch::new(NO_SERVER, Alone::File(name)).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Usage, "{name:?}: {refused}");
    }
}

#[test]
fn without_a_server_a_scratch_is_in_memory_or_in_a_file_it_removes() {
    let memory = Scratch::new(NO_SERVER, Alone::Memory).unwrap();
    assert_eq!(memory.location().dialect(), Dialect::Sqlite);
    assert_eq!(memory.location().file_path(), None);
    assert_ne!(
        memory.location(),
        Scratch::new(NO_SERVER, Alone::Memory).unwrap().location(),
        "each scratch is a database of its own"
    );
    let file = Scratch::new(NO_SERVER, Alone::File("app.db")).unwrap();
    let path = file.location().file_path().expect("a file").to_owned();
    assert!(path.ends_with("app.db"), "{}", path.display());
    let folder = path.parent().expect("a folder").to_owned();
    assert!(folder.is_dir());
    #[cfg(feature = "sqlite")]
    {
        let database = Database::builder(file.location()).open().unwrap();
        database
            .write(|tx| tx.batch("CREATE TABLE t (n INTEGER); INSERT INTO t VALUES (1)"))
            .unwrap();
        drop(database);
        assert!(path.is_file());
        let again = Database::builder(file.location()).open().unwrap();
        assert_eq!(again.read_one("SELECT n FROM t", &[]).unwrap().len(), 1);
    }
    drop(file);
    assert!(!folder.exists(), "the file and its side files are removed");
}

#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
fn with_a_server_a_scratch_is_a_schema_it_drops() {
    let scratch = Scratch::new(variable(Dialect::Postgres), Alone::Memory).unwrap();
    let location = scratch.location();
    assert_eq!(location.dialect(), Dialect::Postgres);
    let text = location.as_str();
    let at = text.find("coqui_db_test_").expect("a schema of its own");
    let schema = text[at..].to_owned();
    let database = Database::builder(location).open().unwrap();
    database
        .write(|tx| tx.batch("CREATE TABLE t (n INTEGER)"))
        .unwrap();
    drop(database);
    drop(scratch);
    let server = Database::builder(
        coqui_db::Location::parse(&support::required(support::POSTGRES_URL)).unwrap(),
    )
    .open()
    .unwrap();
    let left = server
        .read_one(
            "SELECT count(*) FROM pg_catalog.pg_namespace WHERE nspname::text = $1",
            &[schema.as_str().into()],
        )
        .unwrap();
    assert_eq!(left[0].int(0).unwrap(), 0, "the schema is dropped");
}

#[cfg(feature = "records")]
mod records {
    use super::*;

    use coqui_db::records::{
        Bounds, ColumnKind, Distance, RecordSchema, Step, Store, Table, TextSearch, Vector, Words,
    };
    use coqui_db::testing::{IndexKind, layout, rows};
    use coqui_db::{Settings, Value};
    use guatiao::{FromValue, Schema, Timestamp, ToValue};

    #[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
    struct Item {
        id: i64,
        name: String,
        score: f64,
    }

    #[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
    struct ItemV2 {
        id: i64,
        name: String,
        score: f64,
        note: Option<String>,
        #[map(default)]
        words: String,
        #[map(default)]
        x0: f64,
        #[map(default)]
        x1: f64,
        #[map(default)]
        y0: f64,
        #[map(default)]
        y1: f64,
        seen: Option<Timestamp>,
        near: Option<Vec<f32>>,
    }

    fn v1() -> Table<Item> {
        Table::new::<Item>("items").key(&["id"]).index(&["name"])
    }

    fn v2() -> Table<ItemV2> {
        Table::new::<ItemV2>("items")
            .key(&["id"])
            .native_timestamp("seen")
            .index(&["name"])
            .index(&["score"])
            .unique("items_name_score", &["name", "score"])
            .text_index("words", TextSearch::Words)
            .bounds_index(Bounds {
                min_x: "x0",
                max_x: "x1",
                min_y: "y0",
                max_y: "y1",
            })
            .hash_index("name")
            .vector("near", Vector::new(3, Distance::Cosine))
    }

    fn schema_v2() -> RecordSchema {
        let mut schema = RecordSchema::builder("layout_test", 2).table(&v2());
        for column in ["note", "words", "x0", "x1", "y0", "y1", "seen", "near"] {
            schema = schema.step(2, Step::add_column("items", column));
        }
        schema
            .step(2, Step::add_index("items", &["score"]))
            .step(2, Step::add_unique("items", "items_name_score"))
            .step(2, Step::add_text_index("items", "words"))
            .step(2, Step::add_bounds_index("items"))
            .step(2, Step::add_hash_index("items", "name"))
            .build()
            .expect("the schema builds")
    }

    fn open(scratch: &Scratch, schema: &RecordSchema) -> Store {
        Store::open(scratch.location(), schema, Settings::default()).expect("the store opens")
    }

    fn upgraded_and_fresh_layouts_are_equal(dialect: Dialect) {
        let upgraded = Scratch::new(variable(dialect), Alone::File("upgraded.db")).unwrap();
        let fresh = Scratch::new(variable(dialect), Alone::File("fresh.db")).unwrap();
        let first = RecordSchema::builder("layout_test", 1)
            .table(&v1())
            .build()
            .unwrap();
        let store = open(&upgraded, &first);
        store
            .write(|tx| {
                tx.put(
                    &v1(),
                    &Item {
                        id: 1,
                        name: "one".to_owned(),
                        score: 1.0,
                    },
                )
            })
            .unwrap();
        drop(store);
        let upgraded_store = open(&upgraded, &schema_v2());
        let fresh_store = open(&fresh, &schema_v2());
        let upgraded_layout = layout(upgraded_store.database().unwrap()).unwrap();
        let fresh_layout = layout(fresh_store.database().unwrap()).unwrap();
        assert_eq!(upgraded_layout, fresh_layout);

        assert_eq!(
            fresh_layout.tables.keys().collect::<Vec<_>>(),
            ["items"],
            "the store's own tables are left out"
        );
        let items = &fresh_layout.tables["items"];
        assert_eq!(items.key, ["id"]);
        let column = |name: &str| {
            items
                .columns
                .iter()
                .find(|column| column.name == name)
                .unwrap_or_else(|| panic!("a column {name}: {items:?}"))
        };
        assert_eq!(
            (
                column("coqui_db_revision").kind,
                column("coqui_db_revision").nullable
            ),
            (Some(ColumnKind::Int), false)
        );
        assert_eq!(
            (column("note").kind, column("note").nullable),
            (Some(ColumnKind::Text), true)
        );
        assert_eq!(column("score").kind, Some(ColumnKind::Real));
        assert_eq!(column("seen").kind, Some(ColumnKind::Timestamp));
        assert_eq!(
            (column("near").kind, column("near").length),
            (Some(ColumnKind::Vector), Some(3))
        );
        assert_eq!(column("name").length, None);
        let names: Vec<&str> = items
            .columns
            .iter()
            .map(|column| column.name.as_str())
            .collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert_eq!(names, sorted, "columns come sorted by name");
        let kinds: Vec<(IndexKind, Vec<&str>)> = items
            .indexes
            .iter()
            .map(|index| {
                (
                    index.kind,
                    index.columns.iter().map(String::as_str).collect(),
                )
            })
            .collect();
        let hash = match dialect {
            Dialect::Postgres => IndexKind::Hash,
            _ => IndexKind::Plain,
        };
        let mut expected = vec![
            (IndexKind::Plain, vec!["name"]),
            (IndexKind::Plain, vec!["score"]),
            (IndexKind::Unique, vec!["name", "score"]),
            (IndexKind::Text, vec!["words"]),
            (IndexKind::Bounds, vec!["x0", "x1", "y0", "y1"]),
            (hash, vec!["name"]),
        ];
        expected.sort();
        assert_eq!(kinds, expected);

        // An index made by hand shows: the two are no longer alike.
        upgraded_store
            .database()
            .unwrap()
            .write(|tx| tx.batch("CREATE INDEX hand_made ON items (note)"))
            .unwrap();
        assert_ne!(
            layout(upgraded_store.database().unwrap()).unwrap(),
            fresh_layout
        );
    }

    fn rows_come_in_key_order(dialect: Dialect) {
        let scratch = Scratch::new(variable(dialect), Alone::Memory).unwrap();
        let store = open(&scratch, &schema_v2());
        let seen = Timestamp::from_unix(1_766_000_000, 0).unwrap();
        store
            .write(|tx| {
                for id in [3, 1, 2] {
                    tx.put(
                        &v2(),
                        &ItemV2 {
                            id,
                            name: format!("item {id}"),
                            score: id as f64 / 2.0,
                            note: (id == 2).then(|| "noted".to_owned()),
                            words: Words::split("a b").collect::<Vec<_>>().join(" "),
                            x0: 0.0,
                            x1: 1.0,
                            y0: 0.0,
                            y1: 1.0,
                            seen: Some(seen),
                            near: None,
                        },
                    )?;
                }
                Ok::<_, coqui_db::Error>(())
            })
            .unwrap();
        let database = store.database().unwrap();
        let read = rows(database, "items", &["name", "id", "note", "score"]).unwrap();
        let read: Vec<Vec<Value>> = read.into_iter().map(|row| row.into_values()).collect();
        assert_eq!(
            read,
            [
                vec![
                    Value::from("item 1"),
                    Value::Int(1),
                    Value::Null,
                    Value::Real(0.5)
                ],
                vec![
                    Value::from("item 2"),
                    Value::Int(2),
                    Value::from("noted"),
                    Value::Real(1.0)
                ],
                vec![
                    Value::from("item 3"),
                    Value::Int(3),
                    Value::Null,
                    Value::Real(1.5)
                ],
            ]
        );
        let stamped = rows(database, "items", &["seen"]).unwrap();
        match (dialect, stamped[0].get(0)) {
            // A type with no `Value` form reads as its text.
            (Dialect::Postgres, Some(Value::Text(text))) => {
                assert!(text.starts_with("2025-12-17"), "{text}");
            }
            (Dialect::Sqlite, Some(value)) => {
                assert_eq!(value, &Value::Int(1_766_000_000_000_000));
            }
            other => panic!("{other:?}"),
        }
        for (table, columns) in [
            ("missing", &["id"][..]),
            ("items", &["missing"][..]),
            ("items", &[][..]),
        ] {
            let refused = rows(database, table, columns).unwrap_err();
            assert_eq!(
                refused.kind(),
                ErrorKind::Usage,
                "{table} {columns:?}: {refused}"
            );
        }
    }

    #[cfg(feature = "sqlite")]
    mod on_sqlite {
        use super::*;

        #[test]
        fn upgraded_and_fresh_layouts_are_equal() {
            super::upgraded_and_fresh_layouts_are_equal(Dialect::Sqlite);
        }

        #[test]
        fn rows_come_in_key_order() {
            super::rows_come_in_key_order(Dialect::Sqlite);
        }
    }

    mod on_postgres {
        use super::*;

        #[test]
        #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
        fn upgraded_and_fresh_layouts_are_equal() {
            super::upgraded_and_fresh_layouts_are_equal(Dialect::Postgres);
        }

        #[test]
        #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
        fn rows_come_in_key_order() {
            super::rows_come_in_key_order(Dialect::Postgres);
        }
    }
}
