//! What a copy drops with its old table: every index the old table's declaration makes, under the
//! name the store gives it, and nothing made by hand unless the step names it; and the oldest
//! version a schema brings a store up from.

use coqui_db::Dialect;
use coqui_db::records::{Bounds, TextSearch};

use super::*;

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Shelf {
    pub id: String,
    pub kind: String,
    pub n: i64,
    pub words: String,
    pub x0: f64,
    pub x1: f64,
    pub y0: f64,
    pub y1: f64,
}

/// Shelves with one index of every kind a table declares.
fn shelves(name: &str) -> Table<Shelf> {
    Table::new::<Shelf>(name)
        .key(&["id"])
        .index(&["n"])
        .index_where(&["kind"], &Filter::eq("n", 1))
        .unique(&format!("{name}_kind_n"), &["kind", "n"])
        .text_index("words", TextSearch::Words)
        .bounds_index(Bounds {
            min_x: "x0",
            max_x: "x1",
            min_y: "y0",
            max_y: "y1",
        })
        .hash_index("kind")
}

/// The same shelves with no index at all.
fn bare(name: &str) -> Table<Shelf> {
    Table::new::<Shelf>(name).key(&["id"])
}

fn shelf(id: &str, n: i64) -> Shelf {
    Shelf {
        id: id.to_owned(),
        kind: "oak".to_owned(),
        n,
        words: "two words".to_owned(),
        x0: 0.0,
        x1: 1.0,
        y0: 0.0,
        y1: 1.0,
    }
}

fn filled(maker: &dyn Maker, schema: &str, table: &Table<Shelf>) {
    let store = maker
        .store(&named(schema, 1, &[table]))
        .expect("the store opens");
    store
        .write(|tx| {
            tx.insert(table, &shelf("a", 1))?;
            tx.insert(table, &shelf("b", 2))
        })
        .unwrap();
}

/// Everything the database holds beside the tables `tables` but their keys: indexes, and on
/// SQLite the virtual and mapping tables of text and bounds indexes and their triggers.
fn beside(database: &coqui_db::Database, tables: &[&str]) -> Vec<String> {
    let mut found = Vec::new();
    for table in tables {
        let sql = match database.dialect() {
            Dialect::Postgres => {
                "SELECT indexname::text FROM pg_catalog.pg_indexes \
                 WHERE schemaname = current_schema() AND tablename::text = $1 \
                 AND indexname::text <> $1::text || '_pkey' ORDER BY 1"
            }
            _ => {
                "SELECT name FROM sqlite_master WHERE tbl_name = $1 \
                 AND type IN ('index', 'trigger') AND name NOT LIKE 'sqlite_autoindex_%' \
                 ORDER BY 1"
            }
        };
        for row in database.read_one(sql, &[text(table)]).unwrap() {
            found.push(row.text(0).unwrap());
        }
    }
    if database.dialect() == Dialect::Sqlite {
        for row in database
            .read_one(
                "SELECT name FROM sqlite_master WHERE name LIKE 'coqui_db_text%' \
                 OR name LIKE 'coqui_db_bounds%' ORDER BY 1",
                &[],
            )
            .unwrap()
        {
            found.push(row.text(0).unwrap());
        }
    }
    found
}

fn ids(store: &Store, table: &Table<Shelf>) -> Vec<String> {
    store
        .read(|tx| tx.find(table, &Filter::all(), &Order::by_key(), 10))
        .unwrap()
        .into_iter()
        .map(|stored| stored.row.id)
        .collect()
}

pub fn a_copy_drops_every_index_its_from_declares(maker: &dyn Maker) {
    let database = maker.database().unwrap();
    filled(maker, "same", &shelves("shelves"));
    assert!(!beside(&database, &["shelves"]).is_empty());
    let same = RecordSchema::builder("same", 2)
        .table(&bare("shelves"))
        .step(2, Step::copy(&shelves("shelves"), "shelves", Ok))
        .build()
        .unwrap();
    let store = maker
        .store(&same)
        .expect("the indexes the old table declared go with it");
    assert_eq!(ids(&store, &bare("shelves")), ["a", "b"]);
    assert_eq!(beside(&database, &["shelves"]), Vec::<String>::new());
    drop(store);

    // Into another name, the old table and all it declared are gone.
    filled(maker, "moved", &shelves("old_shelves"));
    let moved = RecordSchema::builder("moved", 2)
        .table(&bare("new_shelves"))
        .step(2, Step::copy(&shelves("old_shelves"), "new_shelves", Ok))
        .build()
        .unwrap();
    let store = maker.store(&moved).expect("the copy runs");
    assert_eq!(ids(&store, &bare("new_shelves")), ["a", "b"]);
    assert_eq!(
        beside(&database, &["old_shelves", "new_shelves"]),
        Vec::<String>::new()
    );
    let tables: Vec<String> = database
        .read_one(
            match database.dialect() {
                Dialect::Postgres => {
                    "SELECT tablename::text FROM pg_catalog.pg_tables \
                     WHERE schemaname = current_schema() AND tablename = 'old_shelves'"
                }
                _ => "SELECT name FROM sqlite_master WHERE name = 'old_shelves'",
            },
            &[],
        )
        .unwrap()
        .iter()
        .map(|row| row.text(0).unwrap())
        .collect();
    assert!(tables.is_empty(), "{tables:?}");
    drop(store);

    // A copy into a table declaring indexes of its own makes those, and only those.
    filled(maker, "remade", &shelves("remade"));
    let indexed = bare("remade").index(&["words"]);
    let remade = RecordSchema::builder("remade", 2)
        .table(&indexed)
        .step(2, Step::copy(&shelves("remade"), "remade", Ok))
        .build()
        .unwrap();
    let store = maker.store(&remade).expect("the copy runs");
    assert_eq!(ids(&store, &indexed), ["a", "b"]);
    let left = beside(&database, &["remade"]);
    assert_eq!(left.len(), 1, "{left:?}");
    assert!(left[0].starts_with("coqui_ix_"), "{left:?}");
}

pub fn a_copy_still_refuses_an_index_made_by_hand(maker: &dyn Maker) {
    let database = maker.database().unwrap();
    filled(maker, "hand", &shelves("hand_shelves"));
    database
        .write(|tx| tx.batch("CREATE INDEX hand_shelves_words ON hand_shelves (words)"))
        .unwrap();
    let copy = |dropping: &[&str]| {
        RecordSchema::builder("hand", 2)
            .table(&bare("hand_shelves"))
            .step(
                2,
                Step::copy(&shelves("hand_shelves"), "hand_shelves", Ok).dropping(dropping),
            )
            .build()
            .unwrap()
    };
    let before = beside(&database, &["hand_shelves"]);
    let refused = maker.store(&copy(&[])).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
    let said = refused.to_string();
    assert!(said.contains("index hand_shelves_words"), "{said}");
    assert!(
        !said.contains("coqui_ix_") && !said.contains("hand_shelves_kind_n"),
        "what the old table declared is not in the way: {said}"
    );
    assert_eq!(
        beside(&database, &["hand_shelves"]),
        before,
        "a refused copy changes nothing"
    );
    let store = maker
        .store(&copy(&["hand_shelves_words"]))
        .expect("the step names what was made by hand");
    assert_eq!(ids(&store, &bare("hand_shelves")), ["a", "b"]);
    assert_eq!(beside(&database, &["hand_shelves"]), Vec::<String>::new());
}

pub fn a_unique_held_on_other_columns_under_a_declared_name_is_refused(maker: &dyn Maker) {
    let database = maker.database().unwrap();
    let declared = Table::new::<Shelf>("odd_shelves")
        .key(&["id"])
        .unique("odd_shelves_tag", &["kind"]);
    // The database holds a unique of the declared name on other columns, made by hand.
    let made = match database.dialect() {
        Dialect::Postgres => {
            "CREATE TABLE odd_shelves (\"id\" TEXT COLLATE \"C\" PRIMARY KEY, \
             \"kind\" TEXT COLLATE \"C\" NOT NULL, \"n\" BIGINT NOT NULL, \
             \"words\" TEXT COLLATE \"C\" NOT NULL, \"x0\" DOUBLE PRECISION NOT NULL, \
             \"x1\" DOUBLE PRECISION NOT NULL, \"y0\" DOUBLE PRECISION NOT NULL, \
             \"y1\" DOUBLE PRECISION NOT NULL); \
             CREATE UNIQUE INDEX odd_shelves_tag ON odd_shelves (\"words\")"
        }
        _ => {
            "CREATE TABLE odd_shelves (\"id\" TEXT PRIMARY KEY, \"kind\" TEXT NOT NULL, \
             \"n\" INTEGER NOT NULL, \"words\" TEXT NOT NULL, \"x0\" REAL NOT NULL, \
             \"x1\" REAL NOT NULL, \"y0\" REAL NOT NULL, \"y1\" REAL NOT NULL) STRICT; \
             CREATE UNIQUE INDEX odd_shelves_tag ON odd_shelves (\"words\")"
        }
    };
    database.write(|tx| tx.batch(made)).unwrap();
    let copy = RecordSchema::builder("odd", 2)
        .table(&bare("odd_shelves"))
        .step(2, Step::copy(&declared, "odd_shelves", Ok))
        .existing(1, &["odd_shelves"])
        .build()
        .unwrap();
    let refused = maker.store(&copy).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
    assert!(refused.to_string().contains("odd_shelves_tag"), "{refused}");
}

pub fn oldest_refuses_a_store_kept_below_it(maker: &dyn Maker) {
    let v1 = Table::new::<Shelf>("aged").key(&["id"]);
    filled(maker, "aged", &v1);
    let v3 = |oldest: i64| {
        RecordSchema::builder("aged", 3)
            .table(&v1)
            .oldest(oldest)
            .build()
            .unwrap()
    };
    let refused = maker.store(&v3(2)).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Unsupported, "{refused}");
    let said = refused.to_string();
    assert!(
        said.contains("version 2") && said.contains("version 1"),
        "{said}"
    );
    let store = maker
        .store(&named("aged", 1, &[&v1]))
        .expect("the refusal changed nothing");
    assert_eq!(ids(&store, &v1), ["a", "b"]);
    drop(store);
    maker
        .store(&v3(1))
        .expect("a store at the oldest version is brought up");
    maker
        .store(&v3(3))
        .expect("a store at the schema's version opens");
    let fresh = RecordSchema::builder("fresh", 3)
        .table(&bare("fresh_shelves"))
        .oldest(3)
        .build()
        .unwrap();
    maker
        .store(&fresh)
        .expect("a database the schema never opened is made");
    for oldest in [0, 4] {
        let refused = RecordSchema::builder("bad", 3)
            .table(&v1)
            .oldest(oldest)
            .build()
            .unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
    }
}
