//! What an open asks of a database: one question when it is as declared, all of it when the
//! declarations or the digest kept of them are others, and the check a caller asks for.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use coqui_db::records::{Bounds, TextSearch};
use coqui_db::{Database, Dialect};

use super::*;

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Entry {
    pub id: String,
    pub n: i64,
    pub words: String,
    pub x0: f64,
    pub x1: f64,
    pub y0: f64,
    pub y1: f64,
}

fn entry(id: &str, n: i64) -> Entry {
    Entry {
        id: id.to_owned(),
        n,
        words: "one two".to_owned(),
        x0: 0.0,
        x1: 1.0,
        y0: 0.0,
        y1: 1.0,
    }
}

/// A table with one of everything a table declares.
fn entries(name: &str) -> Table<Entry> {
    Table::new::<Entry>(name)
        .key(&["id"])
        .index(&["n"])
        .unique(&format!("{name}_once"), &["n", "x0"])
        .text_index("words", TextSearch::Words)
        .bounds_index(Bounds {
            min_x: "x0",
            max_x: "x1",
            min_y: "y0",
            max_y: "y1",
        })
}

/// A schema `name` of `count` tables.
fn many(name: &str, version: i64, count: usize) -> RecordSchema {
    let tables: Vec<Table<Entry>> = (0..count)
        .map(|number| entries(&format!("{name}_{number}")))
        .collect();
    named(name, version, &tables.iter().collect::<Vec<_>>())
}

/// What an open of `schema` on a handle of its own answers, and the statements it sent.
fn counted(maker: &dyn Maker, schema: &RecordSchema) -> (coqui_db::Result<Store>, u64) {
    let database = maker.database().unwrap();
    let before = database.stats().statements;
    assert_eq!(
        before, 0,
        "opening the database alone sends nothing counted"
    );
    match Store::with_database(database, schema) {
        Ok(store) => {
            let sent = sent(&store);
            (Ok(store), sent)
        }
        Err(error) => (Err(error), 0),
    }
}

fn sent(store: &Store) -> u64 {
    store.database().unwrap().stats().statements
}

/// Opens `schema`, which must be as declared, and answers the statements that took.
fn asked(maker: &dyn Maker, schema: &RecordSchema) -> u64 {
    let (store, sent) = counted(maker, schema);
    store.expect("the store opens");
    sent
}

/// The digest the database keeps of each schema.
fn digests(maker: &dyn Maker) -> Vec<(String, Option<String>)> {
    maker
        .database()
        .unwrap()
        .read_one(
            "SELECT name, digest FROM coqui_db_schema ORDER BY name",
            &[],
        )
        .unwrap()
        .iter()
        .map(|row| (row.text(0).unwrap(), row.opt_text(1).unwrap()))
        .collect()
}

fn run(maker: &dyn Maker, statement: &str) {
    maker
        .database()
        .unwrap()
        .write(|tx| tx.batch(statement))
        .unwrap();
}

pub fn an_open_with_everything_in_place_asks_one_question(maker: &dyn Maker) {
    for count in [1, 7, 28] {
        let schema = many(&format!("asks{count}"), 1, count);
        assert!(asked(maker, &schema) > 1, "the first open makes the tables");
        let database = maker.database().unwrap();
        let store = Store::with_database(database, &schema).unwrap();
        let stats = store.database().unwrap().stats();
        assert_eq!(
            (stats.statements, stats.transactions),
            (1, 0),
            "{count} tables"
        );
        store
            .write(|tx| tx.insert(&entries(&format!("asks{count}_0")), &entry("a", 1)))
            .expect("the store works");
    }
}

pub fn a_whole_check_costs_the_same_for_any_number_of_tables(maker: &dyn Maker) {
    let costs: Vec<u64> = [1, 7, 28]
        .into_iter()
        .map(|count| {
            let schema = many(&format!("whole{count}"), 1, count);
            asked(maker, &schema);
            without_digests(maker);
            asked(maker, &schema)
        })
        .collect();
    assert!(costs[0] > 1, "{costs:?}");
    assert_eq!(costs[0], costs[1], "{costs:?}");
    assert_eq!(costs[1], costs[2], "{costs:?}");
    assert!(costs[0] < 20, "{costs:?}");
}

pub fn each_schema_of_a_store_keeps_a_digest_of_its_own(maker: &dyn Maker) {
    let schemas: Vec<RecordSchema> = (0..10)
        .map(|number| many(&format!("part{number}"), 1, 2))
        .collect();
    let mut store = maker.store(&schemas[0]).unwrap();
    for schema in &schemas[1..] {
        store.attach(schema).unwrap();
    }
    drop(store);
    let mut store = maker.store(&schemas[0]).unwrap();
    for (attached, schema) in schemas[1..].iter().enumerate() {
        store.attach(schema).unwrap();
        assert_eq!(sent(&store), attached as u64 + 2, "one question each");
    }
    // Another version of one, and a schema the database has not seen, cost what they cost alone.
    let before = sent(&store);
    store
        .attach(
            &RecordSchema::builder("part3", 2)
                .table(&entries("part3_0"))
                .table(&entries("part3_1"))
                .build()
                .unwrap(),
        )
        .unwrap();
    store.attach(&many("later", 1, 1)).unwrap();
    assert!(sent(&store) > before + 2);
    drop(store);
    for schema in schemas.iter().filter(|schema| schema.name() != "part3") {
        assert_eq!(asked(maker, schema), 1, "{}", schema.name());
    }
    assert_eq!(asked(maker, &many("later", 1, 1)), 1);
}

/// The record of `Entry` with a column more.
#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Wider {
    pub id: String,
    pub n: i64,
    pub words: String,
    pub x0: f64,
    pub x1: f64,
    pub y0: f64,
    pub y1: f64,
    pub more: Option<String>,
}

/// The record of `Entry` with a column of another type.
#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Retyped {
    pub id: String,
    pub n: f64,
    pub words: String,
    pub x0: f64,
    pub x1: f64,
    pub y0: f64,
    pub y1: f64,
}

/// The record of `Entry` with a column that may be empty.
#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Emptier {
    pub id: String,
    pub n: Option<i64>,
    pub words: String,
    pub x0: f64,
    pub x1: f64,
    pub y0: f64,
    pub y1: f64,
}

pub fn a_changed_declaration_at_the_same_version_is_checked_and_refused(maker: &dyn Maker) {
    fn plain<T: Schema>(name: &str) -> Table<T> {
        Table::new::<T>(name).key(&["id"])
    }
    fn schema<T>(table: &Table<T>) -> RecordSchema {
        named("changed", 1, &[table])
    }
    let as_made = schema(&plain::<Entry>("changed"));
    asked(maker, &as_made);
    let kept = digests(maker);
    let changes: Vec<(&str, RecordSchema)> = vec![
        ("column more", schema(&plain::<Wider>("changed"))),
        ("column n", schema(&plain::<Retyped>("changed"))),
        ("column n", schema(&plain::<Emptier>("changed"))),
        (
            "index on n",
            schema(&plain::<Entry>("changed").index(&["n"])),
        ),
        (
            "index on n where",
            schema(&plain::<Entry>("changed").index_where(&["n"], &Filter::gt("n", 1))),
        ),
        (
            "unique constraint once",
            schema(&plain::<Entry>("changed").unique("once", &["n"])),
        ),
        // On SQLite, a virtual table with three triggers.
        (
            "text index on words",
            schema(&plain::<Entry>("changed").text_index("words", TextSearch::Words)),
        ),
        (
            "hash index on words",
            schema(&plain::<Entry>("changed").hash_index("words")),
        ),
        (
            "column serial",
            schema(&Table::new::<Entry>("changed").assigned_key("serial")),
        ),
        // A table more, whose counter is not there either.
        (
            "table another",
            named(
                "changed",
                1,
                &[&plain::<Entry>("changed"), &plain::<Entry>("another")],
            ),
        ),
    ];
    for (what, changed) in &changes {
        let refused = counted(maker, changed).0.expect_err(what);
        assert_eq!(refused.kind(), ErrorKind::SchemaLacking, "{refused}");
        assert!(refused.to_string().contains(what), "{what}: {refused}");
        // Refused, it changed nothing: what was made is still vouched for.
        assert_eq!(digests(maker), kept, "{what}");
    }
    assert_eq!(asked(maker, &as_made), 1);
    let owned = named("thief", 1, &[&plain::<Entry>("changed")]);
    let refused = counted(maker, &owned).0.expect_err("another schema's");
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
}

/// The digest vouches for one declaration: a build that declares the same version otherwise,
/// where a whole open takes that, is checked whole, and the first build after it.
pub fn two_declarations_of_one_version_are_each_checked_after_the_other(maker: &dyn Maker) {
    let table = || Table::new::<Entry>("twice").key(&["id"]);
    let one = named("twice", 1, &[&table().unique("one", &["n"])]);
    let other = named("twice", 1, &[&table().unique("other", &["n"])]);
    asked(maker, &one);
    assert_eq!(asked(maker, &one), 1);
    // A unique of the same columns under another name is renamed.
    assert!(asked(maker, &other) > 1);
    assert_eq!(asked(maker, &other), 1);
    assert!(asked(maker, &one) > 1);
    let store = maker.store(&one).unwrap();
    store.check().expect("the name is the first one's again");
}

pub fn a_changed_declaration_with_its_step_opens_and_is_then_one_question(maker: &dyn Maker) {
    let name = "stepped";
    let v1 = named(
        name,
        1,
        &[&Table::new::<Entry>(name).key(&["id"]).index(&["n"])],
    );
    asked(maker, &v1);
    let v2 = RecordSchema::builder(name, 2)
        .table(&Table::new::<Wider>(name).key(&["id"]).index(&["words"]))
        .step(2, Step::add_column(name, "more"))
        .step(2, Step::add_index(name, &["words"]))
        .step(2, Step::drop_index(name, &["n"]))
        .build()
        .unwrap();
    assert!(asked(maker, &v2) > 1);
    assert_eq!(asked(maker, &v2), 1);
    let refused = counted(maker, &v1).0.unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::SchemaNewer, "{refused}");
    // Steps a store no longer needs are no part of what it is.
    let slim = named(
        name,
        2,
        &[&Table::new::<Wider>(name).key(&["id"]).index(&["words"])],
    );
    assert_eq!(asked(maker, &slim), 1);
}

pub fn a_newer_version_is_refused_by_the_one_question(maker: &dyn Maker) {
    asked(maker, &many("ahead", 2, 3));
    let database = maker.database().unwrap();
    let mut store = Store::with_database(database, &many("beside", 1, 1)).unwrap();
    let before = sent(&store);
    let refused = store.attach(&many("ahead", 1, 3)).unwrap_err();
    assert_eq!(sent(&store), before + 1);
    assert_eq!(refused.kind(), ErrorKind::SchemaNewer);
    assert_eq!(
        refused.to_string(),
        "the records of schema ahead are at version 2; this build knows versions up to 1"
    );
}

/// A digest kept of an older version vouches for nothing, and neither does a schema's row made
/// again by hand with none.
pub fn a_digest_left_at_another_version_vouches_for_nothing(maker: &dyn Maker) {
    let name = "behind";
    let v1 = named(name, 1, &[&Table::new::<Entry>(name).key(&["id"])]);
    asked(maker, &v1);
    let left = digests(maker);
    run(
        maker,
        "UPDATE coqui_db_schema SET version = 2 WHERE name = 'behind'",
    );
    let v2 = |table: &Table<Wider>| named(name, 2, &[table]);
    let wider = Table::new::<Wider>(name).key(&["id"]);
    assert_eq!(digests(maker), left);
    // The step was not run here, so the whole check has something to find.
    let refused = counted(maker, &v2(&wider)).0.unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::SchemaLacking, "{refused}");
    run(maker, "ALTER TABLE behind ADD COLUMN more TEXT");
    if maker.database().unwrap().dialect() == Dialect::Postgres {
        run(
            maker,
            "ALTER TABLE behind ALTER COLUMN more TYPE TEXT COLLATE \"C\"",
        );
    }
    assert!(asked(maker, &v2(&wider)) > 1);
    assert_eq!(asked(maker, &v2(&wider)), 1);
    // Retired and made again at the same version, of a table that lacks a column.
    run(
        maker,
        "DELETE FROM coqui_db_schema WHERE name = 'behind'; \
         INSERT INTO coqui_db_schema (name, version) VALUES ('behind', 2); \
         ALTER TABLE behind DROP COLUMN more",
    );
    let refused = counted(maker, &v2(&wider)).0.unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::SchemaLacking, "{refused}");
}

/// The digest of another build's making, at the version this one declares: the database is
/// checked whole, opens, and keeps this build's digest from then on.
pub fn a_digest_of_another_builds_making_is_checked_whole_and_written_anew(maker: &dyn Maker) {
    let schema = many("theirs", 1, 2);
    asked(maker, &schema);
    let ours = digests(maker);
    run(
        maker,
        "UPDATE coqui_db_schema SET digest = 'c1bfa4e2f784786c960c05cc409e7868'",
    );
    let reader = maker
        .read_only_store(&schema)
        .expect("a reader checks it whole");
    assert!(sent(&reader) > 1);
    assert!(asked(maker, &schema) > 1);
    assert_eq!(digests(maker), ours);
    assert_eq!(asked(maker, &schema), 1);
}

/// A table no schema declares is left where it lies: an open, a whole check, a read-only open, a
/// copy and a retire all pass it by.
pub fn a_table_the_store_does_not_know_is_left_alone(maker: &dyn Maker) {
    let table = Table::new::<Entry>("known").key(&["id"]);
    let v1 = named("known", 1, &[&table]);
    asked(maker, &v1);
    asked(maker, &many("spare", 1, 1));
    run(
        maker,
        "CREATE TABLE ledger (name TEXT PRIMARY KEY, note TEXT NOT NULL); \
         INSERT INTO ledger (name, note) VALUES ('a', 'b')",
    );
    without_digests(maker);
    let store = maker.store(&v1).expect("an open that looks at everything");
    store.check().expect("a whole check");
    drop(store);
    without_digests(maker);
    maker.read_only_store(&v1).expect("a read-only open");
    let v2 = RecordSchema::builder("known", 2)
        .table(&table)
        .step(2, Step::copy(&table, "known", Ok))
        .build()
        .unwrap();
    let store = maker.store(&v2).expect("a copy");
    store.check().unwrap();
    store
        .retire("spare", Retire::EvenWithRows)
        .expect("a retire");
    let database = maker.database().unwrap();
    assert_eq!(number(&database, "SELECT count(*) FROM ledger", &[]), 1);
}

pub fn a_read_only_open_takes_the_digest_and_never_writes_one(maker: &dyn Maker) {
    let schema = many("read", 1, 3);
    asked(maker, &schema);
    let reader = maker.read_only_store(&schema).unwrap();
    assert_eq!(sent(&reader), 1);
    reader
        .check()
        .expect("a reader may ask for the whole check");
    without_digests(maker);
    let reader = maker.read_only_store(&schema).expect("checked whole");
    assert!(sent(&reader) > 1);
    assert_eq!(digests(maker), [("read".to_owned(), None)]);
    // What a writer would have made is still lacking to a reader.
    let refused = maker.read_only_store(&many("read", 2, 3)).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::SchemaLacking, "{refused}");
}

pub fn a_table_changed_by_hand_is_found_by_the_check_and_not_by_an_open(maker: &dyn Maker) {
    let schema = many("hand", 1, 2);
    asked(maker, &schema);
    let mut store = maker.store(&many("beside", 1, 1)).unwrap();
    store.attach(&schema).unwrap();
    store.check().expect("nothing was changed");
    let kept = digests(maker);
    run(maker, "ALTER TABLE hand_1 ADD COLUMN mine INTEGER");
    store.check().expect("a column nobody declares is no fault");
    run(maker, "ALTER TABLE hand_1 RENAME COLUMN x1 TO x9");
    assert_eq!(asked(maker, &schema), 1, "an open does not see it");
    let found = store.check().unwrap_err();
    assert_eq!(found.kind(), ErrorKind::SchemaLacking);
    assert!(
        found.to_string().contains("column x1 of table hand_1"),
        "{found}"
    );
    assert_eq!(digests(maker), kept, "a check writes nothing");
    // With its digest gone, the next open looks as well.
    without_digests(maker);
    let refused = counted(maker, &schema).0.unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::SchemaLacking, "{refused}");
    run(maker, "ALTER TABLE hand_1 RENAME COLUMN x9 TO x1");
    store.check().expect("put back");
}

pub fn a_check_finds_a_unique_under_another_name_and_a_missing_index(maker: &dyn Maker) {
    let table = Table::new::<Entry>("found")
        .key(&["id"])
        .index(&["words"])
        .unique("found_once", &["n"]);
    let schema = named("found", 1, &[&table]);
    let store = maker.store(&schema).unwrap();
    store.check().unwrap();
    let database = maker.database().unwrap();
    let postgres = database.dialect() == Dialect::Postgres;
    let index = database
        .read_one(
            if postgres {
                "SELECT indexname::text FROM pg_catalog.pg_indexes WHERE schemaname = \
                 current_schema() AND tablename = 'found' AND starts_with(indexname, 'coqui_ix_')"
            } else {
                "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = 'found' \
                 AND instr(name, 'coqui_ix_') = 1"
            },
            &[],
        )
        .unwrap()[0]
        .text(0)
        .unwrap();
    run(maker, &format!("DROP INDEX {index}"));
    let lacking = store.check().unwrap_err();
    assert_eq!(lacking.kind(), ErrorKind::SchemaLacking);
    assert!(lacking.to_string().contains("index on words"), "{lacking}");
    run(maker, &format!("CREATE INDEX {index} ON found (words)"));
    store.check().expect("put back");
    let rename = if postgres {
        "ALTER TABLE found RENAME CONSTRAINT found_once TO found_twice"
    } else {
        "DROP INDEX found_once; CREATE UNIQUE INDEX found_twice ON found (n)"
    };
    run(maker, rename);
    let lacking = store.check().unwrap_err();
    assert_eq!(lacking.kind(), ErrorKind::SchemaLacking);
    assert!(lacking.to_string().contains("found_once"), "{lacking}");
}

/// A step that drops what it names may drop another schema's: the next open of each other
/// schema looks for itself.
pub fn a_step_that_drops_by_name_has_every_other_schema_checked(maker: &dyn Maker) {
    let kept = many("kept", 1, 1);
    asked(maker, &kept);
    let v1 = named("drops", 1, &[&Table::new::<Entry>("drops").key(&["id"])]);
    asked(maker, &v1);
    run(maker, "CREATE INDEX by_hand ON drops (n)");
    let v2 = RecordSchema::builder("drops", 2)
        .table(&Table::new::<Entry>("drops").key(&["id"]).index(&["n"]))
        .step(2, Step::add_index("drops", &["n"]).replacing(&["by_hand"]))
        .build()
        .unwrap();
    asked(maker, &v2);
    assert_eq!(asked(maker, &v2), 1);
    assert!(asked(maker, &kept) > 1);
    assert_eq!(asked(maker, &kept), 1);
}

/// A retire drops only its own schema's tables, so every other schema stays vouched for.
pub fn a_retire_leaves_every_other_schema_vouched_for(maker: &dyn Maker) {
    let gone = many("gone", 1, 1);
    asked(maker, &gone);
    let apart = many("apart", 1, 1);
    let store = maker.store(&apart).unwrap();
    assert!(
        store
            .retire("unknown", Retire::EvenWithRows)
            .unwrap()
            .is_empty()
    );
    store.retire("gone", Retire::EvenWithRows).unwrap();
    drop(store);
    assert_eq!(asked(maker, &apart), 1);
    assert!(asked(maker, &gone) > 1, "retired, it is made anew");
}

/// A counter of another version refuses the store's writers and an open does not see it: the
/// check names it, and an open that looks repairs it.
pub fn a_check_names_a_counter_of_another_version(maker: &dyn Maker) {
    let schema = many("tallied", 1, 2);
    asked(maker, &schema);
    let table = entries("tallied_1");
    let store = maker.store(&schema).unwrap();
    for version in [2, 0] {
        run(
            maker,
            &format!("UPDATE coqui_db_revisions SET version = {version} WHERE tbl = 'tallied_1'"),
        );
        let written = store.write(|tx| tx.put(&table, &entry("a", 1)));
        let refused = if version == 2 {
            ErrorKind::SchemaNewer
        } else {
            ErrorKind::SchemaLacking
        };
        assert_eq!(written.unwrap_err().kind(), refused);
        assert_eq!(asked(maker, &schema), 1, "an open does not see it");
        let found = store.check().unwrap_err();
        assert_eq!(found.kind(), ErrorKind::SchemaLacking, "{found}");
        assert!(
            found.to_string().contains(&format!(
                "the counter of table tallied_1 is of version {version}"
            )),
            "{found}"
        );
        assert!(!found.to_string().contains("tallied_0"), "{found}");
        without_digests(maker);
        maker
            .read_only_store(&schema)
            .expect("a reader takes no counter");
        assert!(asked(maker, &schema) > 1);
        store.check().expect("an open that looks repairs it");
        store
            .write(|tx| tx.put(&table, &entry("a", version)))
            .unwrap();
    }
}

/// Everything the database holds: its catalog, and the rows of the store's three tables.
fn content(maker: &dyn Maker) -> Vec<coqui_db::Answer> {
    let database = maker.database().unwrap();
    let catalog = if database.dialect() == Dialect::Postgres {
        "SELECT c.relname::text, c.relkind::text, a.attname::text, \
         pg_catalog.format_type(a.atttypid, a.atttypmod), a.attnotnull \
         FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         LEFT JOIN pg_catalog.pg_attribute a \
         ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
         WHERE n.nspname = current_schema() ORDER BY 1, 3"
    } else {
        "SELECT type, name, sql FROM sqlite_master ORDER BY type, name"
    };
    [
        catalog,
        "SELECT * FROM coqui_db_schema ORDER BY 1",
        "SELECT * FROM coqui_db_revisions ORDER BY 1",
        "SELECT * FROM old_rows ORDER BY 1",
    ]
    .map(|sql| database.read_statement(sql, &[]).unwrap())
    .to_vec()
}

/// A database whose bookkeeping lacks a column the store writes is refused by every open and
/// check, naming the column, and nothing in it changes.
pub fn a_database_of_an_old_form_is_refused_and_left_as_it_is(maker: &dyn Maker) {
    let rows = Table::new::<Entry>("old_rows").key(&["id"]);
    let v1 = named("old", 1, &[&rows]);
    let store = maker.store(&v1).unwrap();
    store.write(|tx| tx.insert(&rows, &entry("a", 1))).unwrap();
    // A version with a step and a new table, so an open that went on would change something.
    let wider = Table::new::<Wider>("old_rows").key(&["id"]);
    let added = Table::new::<Entry>("old_added").key(&["id"]);
    let v2 = RecordSchema::builder("old", 2)
        .table(&wider)
        .table(&added)
        .step(2, Step::add_column("old_rows", "more"))
        .build()
        .unwrap();
    let int = if maker.database().unwrap().dialect() == Dialect::Postgres {
        "BIGINT"
    } else {
        "INTEGER"
    };
    let no_version = "table coqui_db_revisions lacks column version";
    let no_digest = "table coqui_db_schema lacks column digest";
    for (versioned, digested) in [(false, true), (true, false), (false, false)] {
        let digest = if digested { ", digest TEXT" } else { "" };
        let version = if versioned {
            format!(", version {int}")
        } else {
            String::new()
        };
        run(
            maker,
            &format!(
                "DROP TABLE coqui_db_schema; DROP TABLE coqui_db_revisions; \
                 CREATE TABLE coqui_db_schema \
                 (name TEXT PRIMARY KEY, version {int} NOT NULL{digest}); \
                 CREATE TABLE coqui_db_revisions \
                 (tbl TEXT PRIMARY KEY, owner TEXT NOT NULL, revision {int} NOT NULL{version}); \
                 INSERT INTO coqui_db_schema (name, version) VALUES ('old', 1); \
                 INSERT INTO coqui_db_revisions (tbl, owner, revision) \
                 VALUES ('old_rows', 'old', 1)"
            ),
        );
        if versioned {
            run(maker, "UPDATE coqui_db_revisions SET version = 1");
        }
        let lacking: Vec<&str> = [(!digested, no_digest), (!versioned, no_version)]
            .into_iter()
            .filter_map(|(lacks, column)| lacks.then_some(column.trim_start_matches("table ")))
            .collect();
        let before = content(maker);
        let refusals = [
            store.check().unwrap_err(),
            maker.store(&v1).unwrap_err(),
            maker.store(&v2).unwrap_err(),
            maker.read_only_store(&v1).unwrap_err(),
        ];
        for refused in refusals {
            assert_eq!(refused.kind(), ErrorKind::SchemaLacking, "{refused}");
            let said = refused.to_string();
            let parts = [
                "made by an earlier build of coqui-db",
                "a build at coqui-db 8fb9006 brings it up",
            ];
            for part in lacking.iter().copied().chain(parts) {
                assert!(said.contains(part), "{said}");
            }
        }
        assert_eq!(content(maker), before);
    }
}

/// While another connection holds the write lock openers take turns on, an open with nothing to
/// do succeeds, and one with something to do ends at its own limit.
pub fn a_held_lock_stops_only_an_open_that_has_something_to_do(maker: &dyn Maker) {
    let schema = many("waits", 1, 7);
    asked(maker, &schema);
    let holder = maker.database().unwrap();
    let location = holder.location().clone();
    let limited = || {
        Database::builder(location.clone())
            .lock_timeout(Duration::from_millis(300))
            .busy_timeout(Duration::from_millis(300))
            .open()
            .unwrap()
    };
    holder
        .write(|tx| {
            if tx.dialect() == Dialect::Postgres {
                tx.query(
                    "SELECT pg_advisory_xact_lock(hashtext('coqui_db_schema'), \
                     hashtext(current_schema()))::text",
                    &[],
                )?;
            }
            let mut store = Store::with_database(limited(), &schema)
                .expect("an open with nothing to do takes no lock");
            store.attach(&schema).unwrap();
            let waited = Instant::now();
            let refused = store.attach(&many("made", 1, 1)).unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::TimedOut, "{refused}");
            assert!(waited.elapsed() >= Duration::from_millis(250));
            Ok::<_, Error>(())
        })
        .unwrap();
}

/// Two opens of an older store at once: the second waits for the first, looks again, and finds
/// nothing left to do.
pub fn an_open_that_waited_for_another_looks_again(maker: &dyn Maker) {
    let table = Table::new::<Entry>("again").key(&["id"]);
    let store = maker.store(&named("again", 1, &[&table])).unwrap();
    store.write(|tx| tx.insert(&table, &entry("a", 1))).unwrap();
    drop(store);
    let runs = Arc::new(AtomicUsize::new(0));
    let v2 = |started: Option<mpsc::Sender<()>>| {
        let runs = runs.clone();
        RecordSchema::builder("again", 2)
            .table(&table)
            .step(
                2,
                Step::copy(&table, "again", move |row| {
                    runs.fetch_add(1, Ordering::SeqCst);
                    if let Some(started) = &started {
                        started.send(()).unwrap();
                        std::thread::sleep(Duration::from_millis(500));
                    }
                    Ok(row)
                }),
            )
            .build()
            .unwrap()
    };
    let (started, copying) = mpsc::channel();
    let (first, second) = (v2(Some(started)), v2(None));
    let (one, other) = (maker.database().unwrap(), maker.database().unwrap());
    let sent = std::thread::scope(|scope| {
        let first = scope.spawn(|| Store::with_database(one, &first).unwrap());
        copying
            .recv_timeout(Duration::from_secs(20))
            .expect("the first open copies the row");
        let store = Store::with_database(other, &second).unwrap();
        drop(first.join().unwrap());
        sent(&store)
    });
    assert_eq!(runs.load(Ordering::SeqCst), 1, "the rows were copied once");
    assert!(sent < 7, "{sent} statements after the wait");
}
