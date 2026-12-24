//! Text, bounds and hash indexes: kept in step by every write, answering alike on every store,
//! read by the statements that filter by them, adopted or replaced from objects made by hand, and
//! gone with a retired table.

use std::collections::BTreeSet;

use coqui_db::Dialect;
use coqui_db::records::{Area, Bounds, Query, TextSearch, Words};

use super::*;

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Report {
    pub id: String,
    pub scope: String,
    pub kind: String,
    pub words: String,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct ReportV2 {
    pub id: String,
    pub scope: String,
    pub kind: String,
    pub words: String,
    #[map(default = 0)]
    pub seen: i64,
}

/// Reports keyed by a text id, their words found by a text index, their kind and words by hash.
fn reports(name: &str) -> Table<Report> {
    Table::new::<Report>(name)
        .key(&["id"])
        .text_index("words", TextSearch::Words)
        .hash_index("kind")
        .hash_index("words")
}

/// A report whose words are `text` split by the one rule both the writer and a question use.
fn report(id: &str, scope: &str, kind: &str, text: &str) -> Report {
    Report {
        id: id.to_owned(),
        scope: scope.to_owned(),
        kind: kind.to_owned(),
        words: Words::split(text).collect::<Vec<_>>().join(" "),
    }
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Spot {
    pub id: String,
    pub x0: f64,
    pub x1: f64,
    pub y0: f64,
    pub y1: f64,
}

/// Boxes keyed by a text id, found by a bounds index.
fn spots(name: &str) -> Table<Spot> {
    Table::new::<Spot>(name).key(&["id"]).bounds_index(Bounds {
        min_x: "x0",
        max_x: "x1",
        min_y: "y0",
        max_y: "y1",
    })
}

fn spot(id: &str, x0: f64, x1: f64, y0: f64, y1: f64) -> Spot {
    Spot {
        id: id.to_owned(),
        x0,
        x1,
        y0,
        y1,
    }
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Val {
    pub item: String,
    pub facet: String,
    pub text: String,
    pub num: Option<f64>,
}

/// A media catalog's values: free text searched where the value is no number, and hashed by its
/// text, as a long one would not fit a B-tree entry.
fn vals(name: &str) -> Table<Val> {
    Table::new::<Val>(name)
        .assigned_key("id")
        .text_index_where("text", TextSearch::Simple, &Filter::is_null("num"))
        .hash_index("text")
}

fn val(item: &str, facet: &str, text: &str, num: Option<f64>) -> Val {
    Val {
        item: item.to_owned(),
        facet: facet.to_owned(),
        text: text.to_owned(),
        num,
    }
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct PlaceRow {
    pub item: String,
    pub source: String,
    pub min_lat: f64,
    pub max_lat: f64,
    pub min_lon: f64,
    pub max_lon: f64,
}

/// A catalog's places, each item's box found by a bounds index of longitude and latitude.
fn places(name: &str) -> Table<PlaceRow> {
    Table::new::<PlaceRow>(name)
        .assigned_key("id")
        .bounds_index(Bounds {
            min_x: "min_lon",
            max_x: "max_lon",
            min_y: "min_lat",
            max_y: "max_lat",
        })
}

fn place(item: &str, lat: (f64, f64), lon: (f64, f64)) -> PlaceRow {
    PlaceRow {
        item: item.to_owned(),
        source: "exif".to_owned(),
        min_lat: lat.0,
        max_lat: lat.1,
        min_lon: lon.0,
        max_lon: lon.1,
    }
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct CatalogItem {
    pub id: String,
    pub title: String,
}

fn catalog_items(name: &str) -> Table<CatalogItem> {
    Table::new::<CatalogItem>(name).key(&["id"])
}

fn area(min_x: f64, max_x: f64, min_y: f64, max_y: f64) -> Area {
    Area {
        min_x,
        max_x,
        min_y,
        max_y,
    }
}

/// The text ids `filter` answers of `table`, in order.
fn text_ids<T>(tx: &mut RecordTx<'_>, table: &Table<T>, filter: Filter) -> Vec<String> {
    tx.select::<(String,)>(
        &Query::table(table)
            .columns(&["id"])
            .filter(filter)
            .order(Order::asc("id")),
    )
    .unwrap()
    .into_iter()
    .map(|(id,)| id)
    .collect()
}

fn ids_of<T>(store: &Store, table: &Table<T>, filter: Filter) -> Vec<String> {
    store
        .read(|tx| Ok::<_, Error>(text_ids(tx, table, filter)))
        .unwrap()
}

/// The items `filter` answers of the values or places `table`, each once, in order.
fn items_of<T>(store: &Store, table: &Table<T>, filter: Filter) -> Vec<String> {
    store
        .read(|tx| {
            tx.select::<(String,)>(
                &Query::table(table)
                    .columns(&["item"])
                    .filter(filter)
                    .distinct()
                    .order(Order::asc("item")),
            )
        })
        .unwrap()
        .into_iter()
        .map(|(item,)| item)
        .collect()
}

fn any(terms: &[&str]) -> Words {
    Words::any(terms.iter().copied()).unwrap()
}

fn matches(terms: &[&str]) -> Filter {
    Filter::matches("words", any(terms))
}

/// Each name the database holds of the text and bounds indexes' own tables and triggers.
fn derived_names(database: &coqui_db::Database) -> Vec<String> {
    let sql = match database.dialect() {
        Dialect::Postgres => {
            "SELECT relname::text FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n \
             ON n.oid = c.relnamespace WHERE n.nspname = current_schema() AND (relname \
             LIKE 'coqui_db_text%' OR relname LIKE 'coqui_db_bounds%') ORDER BY 1"
        }
        _ => {
            "SELECT name FROM sqlite_master WHERE lower(name) LIKE 'coqui_db_text%' OR \
             lower(name) LIKE 'coqui_db_bounds%' ORDER BY 1"
        }
    };
    database
        .read_one(sql, &[])
        .unwrap()
        .iter()
        .map(|row| row.text(0).unwrap())
        .collect()
}

/// SQLite's virtual table of the text (`kind` "text") or bounds index on `table`, found by its
/// trigger.
fn sqlite_virtual(database: &coqui_db::Database, table: &str, kind: &str) -> String {
    let trigger = database
        .read_one(
            "SELECT name FROM sqlite_master WHERE type = 'trigger' AND tbl_name = $1 AND name \
             LIKE $2 ORDER BY 1",
            &[text(table), text(&format!("coqui_db_{kind}_%_i"))],
        )
        .unwrap()[0]
        .text(0)
        .unwrap();
    trigger[..trigger.len() - 2].to_owned()
}

/// PostgreSQL's indexes of `table` by the access method (`gin`, `gist`, `hash`): name and OID.
fn postgres_indexes(
    database: &coqui_db::Database,
    table: &str,
    method: &str,
) -> Vec<(String, i64)> {
    database
        .read_one(
            "SELECT i.relname::text, i.oid::int8 FROM pg_catalog.pg_index x \
             JOIN pg_catalog.pg_class i ON i.oid = x.indexrelid \
             JOIN pg_catalog.pg_class t ON t.oid = x.indrelid \
             JOIN pg_catalog.pg_am a ON a.oid = i.relam \
             JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace \
             WHERE n.nspname = current_schema() AND t.relname::text = $1 AND a.amname::text = $2 \
             ORDER BY 1",
            &[text(table), text(method)],
        )
        .unwrap()
        .iter()
        .map(|row| (row.text(0).unwrap(), row.int(1).unwrap()))
        .collect()
}

/// PostgreSQL's text of `Filter::within` on the `places` table, as the store writes it.
const POSTGRES_WITHIN: &str = "SELECT \"item\" FROM \"places\" WHERE (box(point(\"min_lon\", \
     \"min_lat\"), point(\"max_lon\", \"max_lat\")) && box(point($1, $3), point($2, $4)) AND \
     \"min_lon\" >= $5 AND \"max_lon\" <= $6 AND \"min_lat\" >= $7 AND \"max_lat\" <= $8 AND \
     (LEAST(\"min_lon\", \"max_lon\") <> \"max_lon\" OR \"min_lon\" = \"max_lon\") AND \
     (LEAST(\"min_lat\", \"max_lat\") <> \"max_lat\" OR \"min_lat\" = \"max_lat\"))";

/// PostgreSQL's text of `Filter::intersects` on the `places` table, as the store writes it.
const POSTGRES_INTERSECTS: &str = "SELECT \"item\" FROM \"places\" WHERE (box(point(\"min_lon\", \
     \"min_lat\"), point(\"max_lon\", \"max_lat\")) && box(point($1, $3), point($2, $4)) AND \
     \"min_lon\" <= $6 AND \"max_lon\" >= $5 AND \"min_lat\" <= $8 AND \"max_lat\" >= $7 AND \
     (LEAST(\"min_lon\", \"max_lon\") <> \"max_lon\" OR \"min_lon\" = \"max_lon\") AND \
     (LEAST(\"min_lat\", \"max_lat\") <> \"max_lat\" OR \"min_lat\" = \"max_lat\"))";

/// The plan of `query` with its parameters bound: PostgreSQL's with sequential scans priced
/// out when `forced`, SQLite's query plan.
fn plan_of(database: &coqui_db::Database, query: &str, params: &[Value], forced: bool) -> String {
    database
        .write(|tx| {
            let lines = match tx.dialect() {
                Dialect::Postgres => {
                    if forced {
                        tx.batch("SET LOCAL enable_seqscan = off")?;
                    }
                    tx.query(&format!("EXPLAIN {query}"), params)?
                        .iter()
                        .map(|row| row.text(0))
                        .collect::<coqui_db::Result<Vec<String>>>()?
                }
                _ => tx
                    .query(&format!("EXPLAIN QUERY PLAN {query}"), params)?
                    .iter()
                    .map(|row| row.text(3))
                    .collect::<coqui_db::Result<Vec<String>>>()?,
            };
            Ok::<_, Error>(lines.join("\n"))
        })
        .unwrap()
}

/// SQLite's text of a match on `table`'s text index as the store writes it, through the mapping
/// table when the key is text.
fn sqlite_match(database: &coqui_db::Database, table: &str, keyed: &str, at: &str) -> String {
    let fts = sqlite_virtual(database, table, "text");
    let select = format!("SELECT rowid FROM \"{fts}\" WHERE \"{fts}\" MATCH {at}");
    if keyed == "id" && table_names(database).contains(&fts.replacen("text_", "textkey_", 1)) {
        let map = fts.replacen("text_", "textkey_", 1);
        format!(
            "\"id\" IN (SELECT coqui_db_m.\"id\" FROM \"{map}\" AS coqui_db_m WHERE \
             coqui_db_m.\"coqui_db_rowid\" IN ({select}))"
        )
    } else {
        format!("\"{keyed}\" IN ({select})")
    }
}

/// Every write keeps the text and bounds indexes in step: insert, put over a text key (its
/// mapping id kept), update_if, update_where, delete, delete_where, take and insert_assigned;
/// within one transaction the next match sees a replace and a delete, and a rollback undoes them.
pub fn every_write_keeps_the_text_and_bounds_indexes_in_step(maker: &dyn Maker) {
    let (report_table, spot_table, val_table) = (reports("reports"), spots("spots"), vals("vals"));
    let schema = RecordSchema::builder("test", 1)
        .table(&report_table)
        .table(&spot_table)
        .table(&val_table)
        .build()
        .unwrap();
    let store = maker.store(&schema).expect("the store opens");
    let database = maker.database().unwrap();
    let sqlite = database.dialect() == Dialect::Sqlite;
    let found = |terms: &[&str]| ids_of(&store, &report_table, matches(terms));
    let inside = |a: Area| ids_of(&store, &spot_table, Filter::within(a));
    let whole = area(-10.0, 10.0, -10.0, 10.0);

    store
        .write(|tx| {
            tx.insert(&report_table, &report("r1", "s", "a", "alpha beta"))?;
            tx.insert(&report_table, &report("r2", "s", "a", "beta gamma"))?;
            tx.insert(&spot_table, &spot("p1", 0.0, 1.0, 0.0, 1.0))?;
            tx.insert(&spot_table, &spot("p2", 5.0, 6.0, 5.0, 6.0))
        })
        .unwrap();
    assert_eq!(found(&["beta"]), ["r1", "r2"]);
    assert_eq!(inside(area(0.0, 2.0, 0.0, 2.0)), ["p1"]);

    let mapping_id = |id: &str| -> Option<i64> {
        if !sqlite {
            return None;
        }
        let fts = sqlite_virtual(&database, "reports", "text");
        let map = fts.replacen("text_", "textkey_", 1);
        Some(number(
            &database,
            &format!("SELECT \"coqui_db_rowid\" FROM \"{map}\" WHERE \"id\" = $1"),
            &[text(id)],
        ))
    };
    let before = mapping_id("r1");
    store
        .write(|tx| {
            tx.put(&report_table, &report("r1", "s", "a", "delta"))?;
            tx.put(&spot_table, &spot("p1", 7.0, 8.0, 7.0, 8.0))
        })
        .unwrap();
    assert_eq!(found(&["beta"]), ["r2"]);
    assert_eq!(found(&["delta"]), ["r1"]);
    assert_eq!(
        mapping_id("r1"),
        before,
        "a put over a key keeps its mapping id"
    );
    assert_eq!(inside(area(0.0, 2.0, 0.0, 2.0)), Vec::<String>::new());
    assert_eq!(inside(area(6.5, 8.0, 6.5, 8.0)), ["p1"]);

    let revision = store
        .read(|tx| tx.get(&report_table, &[text("r2")]))
        .unwrap()
        .unwrap()
        .revision;
    store
        .write(|tx| {
            tx.update_if(
                &report_table,
                &[text("r2")],
                revision,
                &report("r2", "s", "a", "epsilon"),
            )
        })
        .unwrap();
    assert_eq!(found(&["gamma", "epsilon"]), ["r2"]);
    assert_eq!(found(&["beta"]), Vec::<String>::new());

    store
        .write(|tx| {
            tx.update_where(
                &report_table,
                &Filter::eq("id", "r2"),
                &[("words", coqui_db::records::Expr::value("zeta eta"))],
            )?;
            tx.update_where(
                &spot_table,
                &Filter::eq("id", "p2"),
                &[
                    ("x0", coqui_db::records::Expr::value(-1.0)),
                    ("x1", coqui_db::records::Expr::value(-0.5)),
                ],
            )
        })
        .unwrap();
    assert_eq!(found(&["eta"]), ["r2"]);
    assert_eq!(found(&["epsilon"]), Vec::<String>::new());
    assert_eq!(inside(area(-1.0, 0.0, 5.0, 6.0)), ["p2"]);

    store
        .write(|tx| {
            tx.insert(&report_table, &report("r3", "s", "b", "eta theta"))?;
            tx.insert(&report_table, &report("r4", "s", "b", "eta iota"))?;
            tx.delete(&report_table, &[text("r2")])?;
            tx.delete(&spot_table, &[text("p2")])
        })
        .unwrap();
    assert_eq!(found(&["eta"]), ["r3", "r4"]);
    assert_eq!(inside(whole), ["p1"]);
    store
        .write(|tx| tx.delete_where(&report_table, &Filter::eq("id", "r3")))
        .unwrap();
    assert_eq!(found(&["eta"]), ["r4"]);
    let taken = store
        .write(|tx| tx.take(&report_table, &matches(&["iota"]), &Order::asc("id"), 5))
        .unwrap();
    assert_eq!(taken.len(), 1);
    assert_eq!(found(&["eta", "iota"]), Vec::<String>::new());

    // A row the partial index leaves out is found once it is in, and lost once it leaves.
    let assigned = store
        .write(|tx| tx.insert_assigned(&val_table, &val("i1", "title", "kappa lambda", None)))
        .unwrap();
    let simple = |words: Words| items_of(&store, &val_table, Filter::matches("text", words));
    assert_eq!(simple(any(&["kappa"])), ["i1"]);
    store
        .write(|tx| {
            tx.update_where(
                &val_table,
                &Filter::eq("id", assigned.key),
                &[("num", coqui_db::records::Expr::value(1.0))],
            )
        })
        .unwrap();
    assert_eq!(simple(any(&["kappa"])), Vec::<String>::new());

    // Inside one transaction the next match sees a replace and a delete; a rollback undoes both.
    let seen = store
        .write(|tx| {
            tx.put(&report_table, &report("r1", "s", "a", "mu"))?;
            let replaced = (
                text_ids(tx, &report_table, matches(&["mu"])),
                text_ids(tx, &report_table, matches(&["delta"])),
            );
            tx.delete(&report_table, &[text("r1")])?;
            let deleted = text_ids(tx, &report_table, matches(&["mu"]));
            Ok::<_, Error>((replaced, deleted))
        })
        .unwrap();
    assert_eq!(seen, ((vec!["r1".to_owned()], vec![]), vec![]));
    assert_eq!(found(&["mu"]), Vec::<String>::new());
    store
        .write(|tx| tx.insert(&report_table, &report("r1", "s", "a", "nu")))
        .unwrap();
    // A failed statement rolls the whole transaction back, as an `Err` would.
    let rolled: Result<(), Error> = store.write(|tx| {
        tx.put(&report_table, &report("r1", "s", "a", "xi"))?;
        assert_eq!(text_ids(tx, &report_table, matches(&["xi"])), ["r1"]);
        tx.delete(&report_table, &[text("r1")])?;
        assert!(text_ids(tx, &report_table, matches(&["xi", "nu"])).is_empty());
        tx.sql(|sql| sql.batch("SELECT * FROM coqui_db_no_such_table"))
    });
    assert!(rolled.is_err());
    assert_eq!(found(&["nu"]), ["r1"]);
    assert_eq!(found(&["xi"]), Vec::<String>::new());
}

/// A copy into the same name and into another keeps the indexes, made again from the rows, and
/// leaves nothing of the old table's.
pub fn a_copy_into_the_same_name_or_another_keeps_the_indexes(maker: &dyn Maker) {
    let v1 = reports("reports");
    let store = maker.store(&schema_of(1, &[&v1])).expect("the store opens");
    store
        .write(|tx| {
            tx.insert(&v1, &report("r1", "s", "a", "one two"))?;
            tx.insert(&v1, &report("r2", "s", "b", "two three"))
        })
        .unwrap();
    drop(store);
    let database = maker.database().unwrap();
    let derived_before = derived_names(&database).len();

    let v2 = Table::new::<ReportV2>("reports")
        .key(&["id"])
        .text_index("words", TextSearch::Words)
        .hash_index("kind")
        .hash_index("words");
    let same = RecordSchema::builder("test", 2)
        .table(&v2)
        .step(2, Step::copy(&v1, "reports", Ok))
        .build()
        .unwrap();
    let store = maker.store(&same).expect("the copy runs");
    assert_eq!(ids_of(&store, &v2, matches(&["two"])), ["r1", "r2"]);
    store
        .write(|tx| {
            tx.insert(
                &v2,
                &ReportV2 {
                    id: "r3".to_owned(),
                    scope: "s".to_owned(),
                    kind: "a".to_owned(),
                    words: "three four".to_owned(),
                    seen: 1,
                },
            )
        })
        .unwrap();
    assert_eq!(ids_of(&store, &v2, matches(&["three"])), ["r2", "r3"]);
    assert_eq!(derived_names(&database).len(), derived_before);
    drop(store);

    let moved = reports("moved_reports");
    let other = RecordSchema::builder("test", 3)
        .table(&moved)
        .step(
            3,
            Step::copy(&v2, "moved_reports", |value| {
                let old = ReportV2::from_value(&value)?;
                Report {
                    id: old.id,
                    scope: old.scope,
                    kind: old.kind,
                    words: old.words,
                }
                .to_value()
                .map_err(|_| MapError::bad_value("a record"))
            }),
        )
        .build()
        .unwrap();
    let store = maker.store(&other).expect("the copy runs");
    assert_eq!(ids_of(&store, &moved, matches(&["three"])), ["r2", "r3"]);
    assert_eq!(
        ids_of(&store, &moved, Filter::eq("kind", "a")),
        ["r1", "r3"]
    );
    let names = derived_names(&database);
    assert_eq!(names.len(), derived_before, "{names:?}");
    if database.dialect() == Dialect::Sqlite {
        let fts = sqlite_virtual(&database, "moved_reports", "text");
        assert!(names.contains(&fts), "{names:?}");
    }
    assert!(!table_names(&database).contains("reports"));
}

/// SQLite's VACUUM renumbers no row the indexes name, and a mapping id is never handed out
/// twice.
#[cfg(feature = "sqlite")]
pub fn vacuum_changes_no_answer_and_no_mapping_id_is_reused(maker: &dyn Maker) {
    let table = reports("reports");
    let store = maker
        .store(&schema_of(1, &[&table]))
        .expect("the store opens");
    store
        .write(|tx| {
            tx.insert(&table, &report("a", "s", "k", "one"))?;
            tx.insert(&table, &report("b", "s", "k", "two"))
        })
        .unwrap();
    let database = maker.database().unwrap();
    let map = sqlite_virtual(&database, "reports", "text").replacen("text_", "textkey_", 1);
    let id_of = |key: &str| {
        number(
            &database,
            &format!("SELECT \"coqui_db_rowid\" FROM \"{map}\" WHERE \"id\" = $1"),
            &[text(key)],
        )
    };
    let gone = id_of("b");
    store.write(|tx| tx.delete(&table, &[text("b")])).unwrap();
    store
        .write(|tx| tx.insert(&table, &report("c", "s", "k", "three")))
        .unwrap();
    assert!(id_of("c") > gone, "a deleted row's mapping id came back");
    let path = maker
        .database()
        .unwrap()
        .location()
        .sqlite_path()
        .unwrap()
        .to_owned();
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch("VACUUM")
        .unwrap();
    let store = maker.store(&schema_of(1, &[&table])).unwrap();
    assert_eq!(
        ids_of(&store, &table, matches(&["one", "three"])),
        ["a", "c"]
    );
    assert_eq!(
        ids_of(&store, &table, matches(&["two"])),
        Vec::<String>::new()
    );
}

/// The rows the word questions are asked of: accents, letters whose case changes their length,
/// CJK, digits inside words, query keywords, punctuation, a script newer than SQLite's tables,
/// a word past the longest kept, and no words at all.
fn word_rows() -> Vec<Report> {
    let long = "x".repeat(3000);
    [
        ("r01", "s1", "a", "Café con leche".to_owned()),
        ("r02", "s1", "a", "cafe sin azucar".to_owned()),
        ("r03", "s2", "b", "El Niño ñandú".to_owned()),
        ("r04", "s2", "a", "Straße STRASSE ẞig".to_owned()),
        ("r05", "s1", "b", "東京タワー and 3.14 abc123".to_owned()),
        ("r06", "s1", "a", String::new()),
        ("r07", "s2", "b", "or NOT near".to_owned()),
        ("r08", "s3", "a", "a\"b* -c:d".to_owned()),
        (
            "r09",
            "s1",
            "a",
            "\u{1E900}\u{1E923}\u{1E924}\u{1E922}\u{1E925}".to_owned(),
        ),
        ("r10", "s3", "b", format!("{long} short")),
        ("r11", "s2", "a", "canción".to_owned()),
    ]
    .into_iter()
    .map(|(id, scope, kind, words)| report(id, scope, kind, &words))
    .collect()
}

/// Words split once, by one rule, answer alike on every store: accents and case kept as Rust
/// lowers them, no stemming, a keyword or a quote only a character, a long word nothing.
pub fn words_answer_alike_on_every_store(maker: &dyn Maker) {
    let table = reports("reports");
    let store = maker
        .store(&schema_of(1, &[&table]))
        .expect("the store opens");
    store
        .write(|tx| {
            for row in word_rows() {
                tx.insert(&table, &row)?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let found = |words: Words| ids_of(&store, &table, Filter::matches("words", words));
    let none: Vec<String> = Vec::new();
    let long = "x".repeat(3000);
    assert_eq!(found(any(&["café"])), ["r01"]);
    assert_eq!(found(any(&["cafe"])), ["r02"]);
    assert_eq!(found(any(&["CAFÉ"])), ["r01"]);
    assert_eq!(found(any(&["canción"])), ["r11"]);
    assert_eq!(found(any(&["cancion"])), none);
    assert_eq!(found(any(&["ñandú", "niño"])), ["r03"]);
    assert_eq!(found(any(&["nandu"])), none);
    assert_eq!(found(any(&["ßig"])), ["r04"]);
    assert_eq!(found(any(&["ẞIG"])), ["r04"]);
    assert_eq!(found(any(&["ssig"])), none);
    assert_eq!(found(Words::all("STRASSE straße").unwrap()), ["r04"]);
    assert_eq!(found(any(&["東京タワー"])), ["r05"]);
    assert_eq!(found(any(&["東京"])), none);
    assert_eq!(found(any(&["abc123"])), ["r05"]);
    assert_eq!(found(any(&["abc"])), none);
    assert_eq!(found(Words::phrase("3.14").unwrap()), ["r05"]);
    assert_eq!(found(any(&["or"])), ["r07"]);
    assert_eq!(found(any(&["and"])), ["r05"]);
    assert_eq!(found(any(&["near", "not"])), ["r07"]);
    assert_eq!(found(Words::all("or not").unwrap()), ["r07"]);
    assert_eq!(found(Words::phrase("not near").unwrap()), ["r07"]);
    assert_eq!(found(Words::phrase("near not").unwrap()), none);
    assert_eq!(found(Words::phrase("or near").unwrap()), none);
    assert_eq!(found(any(&["a\"b*", "-c:d"])), ["r08"]);
    assert_eq!(found(Words::phrase("a\"b").unwrap()), ["r08"]);
    assert_eq!(found(Words::all("\"b* d\"").unwrap()), ["r08"]);
    assert_eq!(
        found(any(&["\u{1E900}\u{1E923}\u{1E924}\u{1E922}\u{1E925}"])),
        ["r09"]
    );
    assert_eq!(found(any(&[long.as_str()])), none);
    assert_eq!(
        found(Words::phrase(&format!("{long} short")).unwrap()),
        none
    );
    assert_eq!(found(any(&[long.as_str(), "short"])), ["r10"]);
    assert_eq!(found(any(&["leche", "con", "sin"])), ["r01", "r02"]);
    assert_eq!(found(Words::all("con leche café").unwrap()), ["r01"]);
    assert_eq!(found(Words::all("con azucar").unwrap()), none);
    assert_eq!(found(Words::phrase("café con").unwrap()), ["r01"]);
    assert_eq!(found(Words::phrase("con café").unwrap()), none);
    // Rows of no words stay with their own filter beside the match.
    assert_eq!(
        ids_of(
            &store,
            &table,
            matches(&["leche", "niño"]).or(Filter::eq("words", ""))
        ),
        ["r01", "r03", "r06"]
    );
    assert_eq!(
        ids_of(
            &store,
            &table,
            matches(&["café", "straße", "near"])
                .and(Filter::in_list("scope", ["s1", "s2"]))
                .and(Filter::eq("kind", "a"))
        ),
        ["r01", "r04"]
    );
    for refused in [
        Words::any(Vec::<&str>::new()),
        Words::any(["--", " "]),
        Words::all(""),
        Words::phrase("\"\""),
    ] {
        assert_eq!(refused.unwrap_err().kind(), ErrorKind::Usage);
    }
    // Keyset pages over a match lose and repeat no row.
    let order = Order::asc("id");
    let asked = matches(&["café", "cafe", "niño", "or", "and", "short", "canción"]);
    let mut paged = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut filter = asked.clone();
        if let Some(after) = &cursor {
            filter = filter.and(Filter::past(&order, &[text(after)]));
        }
        let page = store
            .read(|tx| {
                tx.select::<(String,)>(
                    &Query::table(&table)
                        .columns(&["id"])
                        .filter(filter)
                        .order(order.clone())
                        .limit(2),
                )
            })
            .unwrap();
        let Some((last,)) = page.last().cloned() else {
            break;
        };
        cursor = Some(last);
        paged.extend(page.into_iter().map(|(id,)| id));
    }
    assert_eq!(paged, ["r01", "r02", "r03", "r05", "r07", "r10", "r11"]);
    let unindexed = store
        .read(|tx| {
            tx.select::<(String,)>(
                &Query::table(&table)
                    .columns(&["id"])
                    .filter(Filter::matches("scope", any(&["s1"]))),
            )
        })
        .unwrap_err();
    assert_eq!(unindexed.kind(), ErrorKind::Usage, "{unindexed}");
    assert!(unindexed.to_string().contains("text index"), "{unindexed}");
}

/// Free text (`Simple`) found through a partial index, as a media catalog searches its values:
/// accents kept, a row outside `only` never found, and a script newer than SQLite's tokenizer
/// tables found.
pub fn simple_text_skips_rows_outside_a_partial_index(maker: &dyn Maker) {
    let table = vals("vals");
    let store = maker
        .store(&schema_of(1, &[&table]))
        .expect("the store opens");
    store
        .write(|tx| {
            for row in [
                val("i1", "title", "La canción del verano", None),
                val("i2", "title", "cancion de cuna", None),
                val("i3", "year", "1999 canción", Some(1999.0)),
                val("i4", "title", "straße nach süden", None),
                val(
                    "i5",
                    "title",
                    "\u{1E922}\u{1E923}\u{1E924}\u{1E922}\u{1E925}",
                    None,
                ),
                val("i6", "title", "Blue Velvet", None),
            ] {
                tx.insert_assigned(&table, &row)?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let found = |words: Words| items_of(&store, &table, Filter::matches("text", words));
    assert_eq!(found(any(&["canción"])), ["i1"]);
    assert_eq!(found(any(&["cancion"])), ["i2"]);
    assert_eq!(found(any(&["blue", "süden"])), ["i4", "i6"]);
    assert_eq!(found(Words::all("velvet BLUE").unwrap()), ["i6"]);
    assert_eq!(found(Words::phrase("blue velvet").unwrap()), ["i6"]);
    assert_eq!(
        found(Words::phrase("velvet blue").unwrap()),
        Vec::<String>::new()
    );
    assert_eq!(found(Words::phrase("canción del verano").unwrap()), ["i1"]);
    assert_eq!(found(any(&["1999"])), Vec::<String>::new());
    // Adlam is newer than the Unicode tables SQLite's tokenizer is named for, and it still
    // keeps the letters together.
    assert_eq!(
        found(any(&["\u{1E922}\u{1E923}\u{1E924}\u{1E922}\u{1E925}"])),
        ["i5"]
    );
}

/// A box on the area's edge, or a point on its corner, is inside on every store; a box whose
/// least value exceeds its greatest is in no area; an area across the antimeridian is refused.
pub fn a_box_on_the_edge_of_an_area_is_inside(maker: &dyn Maker) {
    let table = spots("spots");
    let store = maker
        .store(&schema_of(1, &[&table]))
        .expect("the store opens");
    store
        .write(|tx| {
            for row in [
                spot("edge", 1.0, 2.0, 0.0, 1.0),
                spot("corner", 2.0, 2.0, 1.0, 1.0),
                spot("inside", 0.25, 0.75, 0.25, 0.75),
                spot("across", 1.5, 3.0, 0.5, 0.75),
                spot("outside", 2.0000001, 3.0, 0.0, 1.0),
                spot("inverted", 1.0, 0.0, 0.0, 1.0),
                spot("fine", 0.1, 0.1 + f64::EPSILON, 0.3, 0.3),
                spot("tenth", 0.0, 0.1, 0.0, 0.1),
            ] {
                tx.insert(&table, &row)?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let unit = area(0.0, 2.0, 0.0, 1.0);
    assert_eq!(
        ids_of(&store, &table, Filter::within(unit)),
        ["corner", "edge", "fine", "inside", "tenth"]
    );
    assert_eq!(
        ids_of(&store, &table, Filter::intersects(unit)),
        ["across", "corner", "edge", "fine", "inside", "tenth"]
    );
    assert_eq!(
        ids_of(&store, &table, Filter::intersects(area(2.0, 2.0, 1.0, 1.0))),
        ["corner", "edge"]
    );
    assert_eq!(
        ids_of(&store, &table, Filter::within(area(0.1, 0.1, 0.3, 0.3))),
        Vec::<String>::new(),
        "a box past the area by one ulp is not inside"
    );
    // SQLite's R*Tree keeps 0.1 as the next 32-bit float up: the narrowing still finds it.
    assert_eq!(
        ids_of(&store, &table, Filter::within(area(0.0, 0.1, 0.0, 0.1))),
        ["tenth"]
    );
    for refused in [
        area(170.0, -170.0, 0.0, 1.0),
        area(0.0, f64::NAN, 0.0, 1.0),
        area(0.0, 1.0, 0.0, f64::INFINITY),
    ] {
        let error = store
            .read(|tx| {
                tx.select::<(String,)>(
                    &Query::table(&table)
                        .columns(&["id"])
                        .filter(Filter::intersects(refused)),
                )
            })
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Usage, "{error}");
    }
}

/// A small deterministic generator, so a failure names the rows it saw.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    /// A coordinate on a grid of quarters, so boxes and areas often share an edge.
    fn quarter(&mut self) -> f64 {
        (self.below(41) as f64 - 20.0) / 4.0
    }
}

/// Random boxes and areas: within and intersects answer what Rust's comparisons do, edges
/// included and inverted boxes in none, through the integer-keyed index and the mapped one.
pub fn random_areas_answer_as_rust_does(maker: &dyn Maker) {
    let (by_text, by_number) = (spots("spots"), places("places"));
    let schema = RecordSchema::builder("test", 1)
        .table(&by_text)
        .table(&by_number)
        .build()
        .unwrap();
    let store = maker.store(&schema).expect("the store opens");
    let mut random = Lcg(7);
    let mut boxes = Vec::new();
    for n in 0..400 {
        let (a, b, c, d) = (
            random.quarter(),
            random.quarter(),
            random.quarter(),
            random.quarter(),
        );
        // One box in ten is left inverted.
        let (x0, x1) = if n % 10 == 0 {
            (a.max(b), a.min(b))
        } else {
            (a.min(b), a.max(b))
        };
        boxes.push((format!("b{n:03}"), x0, x1, c.min(d), c.max(d)));
    }
    store
        .write(|tx| {
            for (id, x0, x1, y0, y1) in &boxes {
                tx.insert(&by_text, &spot(id, *x0, *x1, *y0, *y1))?;
                tx.insert_assigned(&by_number, &place(id, (*y0, *y1), (*x0, *x1)))?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    for _ in 0..60 {
        let (a, b, c, d) = (
            random.quarter(),
            random.quarter(),
            random.quarter(),
            random.quarter(),
        );
        let asked = area(a.min(b), a.max(b), c.min(d), c.max(d));
        let upright = |b: &&(String, f64, f64, f64, f64)| b.1 <= b.2 && b.3 <= b.4;
        let within: Vec<String> = boxes
            .iter()
            .filter(upright)
            .filter(|b| {
                b.1 >= asked.min_x && b.2 <= asked.max_x && b.3 >= asked.min_y && b.4 <= asked.max_y
            })
            .map(|b| b.0.clone())
            .collect();
        let meeting: Vec<String> = boxes
            .iter()
            .filter(upright)
            .filter(|b| {
                b.1 <= asked.max_x && b.2 >= asked.min_x && b.3 <= asked.max_y && b.4 >= asked.min_y
            })
            .map(|b| b.0.clone())
            .collect();
        assert_eq!(
            ids_of(&store, &by_text, Filter::within(asked)),
            within,
            "{asked:?}"
        );
        assert_eq!(
            ids_of(&store, &by_text, Filter::intersects(asked)),
            meeting,
            "{asked:?}"
        );
        assert_eq!(
            items_of(&store, &by_number, Filter::within(asked)),
            within,
            "{asked:?}"
        );
        assert_eq!(
            items_of(&store, &by_number, Filter::intersects(asked)),
            meeting,
            "{asked:?}"
        );
    }
}

/// An area holding every row answers every row; on PostgreSQL, which prices a box operator at
/// a fixed share of the rows, the exact sides and the upright check keep the estimate near the
/// narrowing's own instead of multiplying it down to one row.
pub fn an_area_holding_every_row_is_estimated_as_its_narrowing(maker: &dyn Maker) {
    const PLACES: i64 = 10_000;
    let place_table = places("places");
    let store = maker
        .store(&schema_of(1, &[&place_table]))
        .expect("the store opens");
    let database = maker.database().unwrap();
    database
        .write(|tx| {
            tx.batch(&format!(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {PLACES}) \
                 INSERT INTO places (item, source, min_lat, max_lat, min_lon, max_lon) SELECT \
                 'm' || i, 'exif', (i % 179) - 89.5, (i % 179) - 89.5 + (i % 10) / 20.0, \
                 (i * 7 % 359) - 179.5, (i * 7 % 359) - 179.5 + (i % 10) / 20.0 FROM n"
            ))?;
            tx.batch("ANALYZE")
        })
        .unwrap();
    let world = area(-180.0, 180.0, -90.0, 90.0);
    for filter in [Filter::within(world), Filter::intersects(world)] {
        let counted = store.read(|tx| tx.count(&place_table, &filter)).unwrap();
        assert_eq!(counted, PLACES as u64);
    }
    if database.dialect() != Dialect::Postgres {
        return;
    }
    let estimate = |query: &str, params: &[Value]| {
        let plan = plan_of(&database, query, params, false);
        let rows = plan.split("rows=").nth(1).and_then(|rest| {
            rest.split(|c: char| !c.is_ascii_digit())
                .next()
                .and_then(|rows| rows.parse::<f64>().ok())
        });
        (
            rows.unwrap_or_else(|| panic!("no estimate in {plan}")),
            plan,
        )
    };
    let bounds = [-180.0, 180.0, -90.0, 90.0, -180.0, 180.0, -90.0, 90.0].map(Value::Real);
    let (narrowing, _) = estimate(
        "SELECT \"item\" FROM \"places\" WHERE box(point(\"min_lon\", \"min_lat\"), \
         point(\"max_lon\", \"max_lat\")) && box(point($1, $3), point($2, $4))",
        &bounds[..4],
    );
    let mut low = Vec::new();
    for statement in [POSTGRES_WITHIN, POSTGRES_INTERSECTS] {
        let (rows, plan) = estimate(statement, &bounds);
        println!("{statement}\n{plan}\nestimated {rows} of {PLACES}, the narrowing {narrowing}\n");
        if rows * 2.0 < narrowing {
            low.push(format!("{rows} by {statement}"));
        }
    }
    assert!(
        low.is_empty(),
        "estimated of {PLACES}, the narrowing alone {narrowing}: {low:#?}"
    );
}

/// Whether a row's word list answers a question, in Rust.
type Holds<'a> = Box<dyn Fn(&[String]) -> bool + 'a>;

/// Random texts and questions: any, all and phrase answer what Rust's word lists do, on the
/// exact column and on free text of plain words.
pub fn random_words_answer_as_rust_does(maker: &dyn Maker) {
    const WORDS: [&str; 12] = [
        "río", "rio", "año", "ano", "niño", "東京", "or", "not", "near", "a1", "größe", "zeta",
    ];
    let (exact, free) = (reports("reports"), vals("vals"));
    let schema = RecordSchema::builder("test", 1)
        .table(&exact)
        .table(&free)
        .build()
        .unwrap();
    let store = maker.store(&schema).expect("the store opens");
    let mut random = Lcg(11);
    let mut texts = Vec::new();
    for n in 0..300 {
        let length = random.below(6);
        let words: Vec<&str> = (0..length)
            .map(|_| WORDS[random.below(12) as usize])
            .collect();
        texts.push((format!("t{n:03}"), words.join(" ")));
    }
    store
        .write(|tx| {
            for (id, words) in &texts {
                tx.insert(&exact, &report(id, "s", "k", words))?;
                tx.insert_assigned(&free, &val(id, "title", words, None))?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let split = |text: &str| Words::split(text).collect::<Vec<String>>();
    for round in 0..90 {
        let count = 1 + random.below(3) as usize;
        let asked: Vec<&str> = (0..count)
            .map(|_| WORDS[random.below(12) as usize])
            .collect();
        let joined = asked.join(" ");
        let (words, held): (Words, Holds<'_>) = match round % 3 {
            0 => (
                any(&asked),
                Box::new(|row: &[String]| {
                    asked.iter().any(|word| row.iter().any(|held| held == word))
                }),
            ),
            1 => (
                Words::all(&joined).unwrap(),
                Box::new(|row: &[String]| {
                    asked.iter().all(|word| row.iter().any(|held| held == word))
                }),
            ),
            _ => (
                Words::phrase(&joined).unwrap(),
                Box::new(|row: &[String]| {
                    let asked: Vec<String> = asked.iter().map(|word| (*word).to_owned()).collect();
                    row.windows(asked.len())
                        .any(|window| window == asked.as_slice())
                }),
            ),
        };
        let wanted: Vec<String> = texts
            .iter()
            .filter(|(_, text)| held(&split(text)))
            .map(|(id, _)| id.clone())
            .collect();
        assert_eq!(
            ids_of(&store, &exact, Filter::matches("words", words.clone())),
            wanted,
            "{words:?}"
        );
        assert_eq!(
            items_of(&store, &free, Filter::matches("text", words.clone())),
            wanted,
            "{words:?} of free text"
        );
    }
}

/// The plans of the statements the store writes for a match, an area and an equality: SQLite's
/// FTS5 MATCH and R*Tree, PostgreSQL's GIN, GiST and hash index.
pub fn each_declared_index_serves_its_filter(maker: &dyn Maker) {
    // The words' table has no index of its own on scope or kind, so the plan shows the text
    // index serving the match beside them.
    let report_table = Table::new::<Report>("searched")
        .key(&["id"])
        .text_index("words", TextSearch::Words)
        .hash_index("words");
    let (val_table, place_table) = (vals("vals"), places("places"));
    let schema = RecordSchema::builder("test", 1)
        .table(&report_table)
        .table(&val_table)
        .table(&place_table)
        .build()
        .unwrap();
    let store = maker.store(&schema).expect("the store opens");
    store
        .write(|tx| {
            for row in word_rows() {
                tx.insert(&report_table, &row)?;
            }
            tx.insert_assigned(&val_table, &val("i1", "title", "blue velvet", None))?;
            tx.insert_assigned(&place_table, &place("i1", (18.0, 18.5), (-66.5, -66.0)))?;
            Ok::<_, Error>(())
        })
        .unwrap();
    let database = maker.database().unwrap();
    let mut shown = Vec::new();
    match database.dialect() {
        Dialect::Postgres => {
            let gin = postgres_indexes(&database, "searched", "gin");
            let hashes = postgres_indexes(&database, "searched", "hash");
            assert_eq!((gin.len(), hashes.len()), (1, 1), "{gin:?} {hashes:?}");
            let any_of = "SELECT \"id\" FROM \"searched\" WHERE string_to_array(\"words\", ' ') && \
                          string_to_array($1, ' ') AND \"scope\" IN ($2, $3) AND \"kind\" = $4";
            let plan = plan_of(
                &database,
                any_of,
                &[text("café straße"), text("s1"), text("s2"), text("a")],
                true,
            );
            assert!(
                plan.contains(&format!("Bitmap Index Scan on {}", gin[0].0)),
                "{plan}"
            );
            shown.push((any_of.to_owned(), plan));
            let or_empty = "SELECT \"id\" FROM \"searched\" WHERE (string_to_array(\"words\", ' ') \
                            && string_to_array($1, ' ') OR \"words\" = $2)";
            let plan = plan_of(&database, or_empty, &[text("leche"), text("")], true);
            assert!(
                plan.contains("BitmapOr") && plan.contains(&gin[0].0) && !plan.contains("Seq Scan"),
                "{plan}"
            );
            shown.push((or_empty.to_owned(), plan));
            let gin = postgres_indexes(&database, "vals", "gin");
            let partial = "SELECT \"item\" FROM \"vals\" WHERE (\"num\" IS NULL AND \
                           to_tsvector('simple'::regconfig, \"text\") @@ \
                           phraseto_tsquery('simple'::regconfig, $1))";
            let plan = plan_of(&database, partial, &[text("blue velvet")], true);
            assert!(plan.contains(&gin[0].0), "{plan}");
            shown.push((partial.to_owned(), plan));
            let hash = postgres_indexes(&database, "vals", "hash");
            let equal = "SELECT \"item\" FROM \"vals\" WHERE \"text\" = $1";
            let plan = plan_of(&database, equal, &[text("blue velvet")], true);
            assert!(plan.contains(&hash[0].0), "{plan}");
            shown.push((equal.to_owned(), plan));
            let gist = postgres_indexes(&database, "places", "gist");
            let bounds = [-67.0, -65.0, 17.0, 19.0, -67.0, -65.0, 17.0, 19.0].map(Value::Real);
            let plan = plan_of(&database, POSTGRES_WITHIN, &bounds, true);
            assert!(plan.contains(&gist[0].0), "{plan}");
            shown.push((POSTGRES_WITHIN.to_owned(), plan));
        }
        _ => {
            let fts = sqlite_virtual(&database, "searched", "text");
            let any_of = format!(
                "SELECT \"id\" FROM \"searched\" WHERE {} AND \"scope\" IN ($2, $3) AND \"kind\" = $4",
                sqlite_match(&database, "searched", "id", "$1")
            );
            let plan = plan_of(
                &database,
                &any_of,
                &[
                    text("\"café\" OR \"straße\""),
                    text("s1"),
                    text("s2"),
                    text("a"),
                ],
                false,
            );
            assert!(
                plan.contains(&format!("SCAN {fts} VIRTUAL TABLE INDEX 0:M")),
                "{plan}"
            );
            shown.push((any_of, plan));
            let or_empty = format!(
                "SELECT \"id\" FROM \"searched\" WHERE ({} OR \"words\" = $2)",
                sqlite_match(&database, "searched", "id", "$1")
            );
            let plan = plan_of(&database, &or_empty, &[text("\"leche\""), text("")], false);
            assert!(
                plan.contains(&format!("SCAN {fts} VIRTUAL TABLE INDEX 0:M")),
                "{plan}"
            );
            shown.push((or_empty, plan));
            let fts = sqlite_virtual(&database, "vals", "text");
            let partial = format!(
                "SELECT \"item\" FROM \"vals\" WHERE {}",
                sqlite_match(&database, "vals", "id", "$1")
            );
            let plan = plan_of(&database, &partial, &[text("\"blue velvet\"")], false);
            assert!(
                plan.contains(&format!("SCAN {fts} VIRTUAL TABLE INDEX 0:M")),
                "{plan}"
            );
            shown.push((partial, plan));
            let equal = "SELECT \"item\" FROM \"vals\" WHERE \"text\" = $1";
            let plan = plan_of(&database, equal, &[text("blue velvet")], false);
            assert!(plan.contains("USING INDEX coqui_ix_"), "{plan}");
            shown.push((equal.to_owned(), plan));
            let rtree = sqlite_virtual(&database, "places", "bounds");
            let within = format!(
                "SELECT \"item\" FROM \"places\" WHERE (\"id\" IN (SELECT id FROM \"{rtree}\" \
                 WHERE max_x >= $1 AND min_x <= $2 AND max_y >= $3 AND min_y <= $4) AND \
                 \"min_lon\" >= $5 AND \"max_lon\" <= $6 AND \"min_lat\" >= $7 AND \"max_lat\" \
                 <= $8 AND \"min_lon\" <= \"max_lon\" AND \"min_lat\" <= \"max_lat\")"
            );
            let bounds = [-67.0, -65.0, 17.0, 19.0, -67.0, -65.0, 17.0, 19.0].map(Value::Real);
            let plan = plan_of(&database, &within, &bounds, false);
            assert!(
                plan.contains(&format!("SCAN {rtree} VIRTUAL TABLE INDEX 2:")),
                "{plan}"
            );
            shown.push((within, plan));
        }
    }
    for (query, plan) in shown {
        println!("{query}\n{plan}\n");
    }
    // The store's own statements answer what the hand-written ones were planned for.
    assert_eq!(
        items_of(&store, &val_table, Filter::eq("text", "blue velvet")),
        ["i1"]
    );
    assert_eq!(
        items_of(
            &store,
            &place_table,
            Filter::within(area(-67.0, -65.0, 17.0, 19.0))
        ),
        ["i1"]
    );
}

/// A media catalog's searches as records: a phrase of one facet, terms all, any and not of
/// items, and the places within a box, each through a declared index.
pub fn a_catalogs_text_and_place_terms_run_on_declared_indexes(maker: &dyn Maker) {
    let (items, values, place_table) = (
        catalog_items("items"),
        vals("facet_values"),
        places("places"),
    );
    let schema = RecordSchema::builder("test", 1)
        .table(&items)
        .table(&values)
        .table(&place_table)
        .build()
        .unwrap();
    let store = maker.store(&schema).expect("the store opens");
    store
        .write(|tx| {
            for (id, title, description, lat, lon) in [
                (
                    "m1",
                    "Blue Velvet",
                    "a mystery in a small town",
                    39.1,
                    -84.5,
                ),
                ("m2", "Blue Hawaii", "songs on the beach", 21.3, -157.8),
                ("m3", "The Red Shoes", "a ballet in london", 51.5, -0.1),
                ("m4", "Velvet Goldmine", "glam rock in london", 51.5, -0.12),
                ("m5", "Rojo amanecer", "una película de méxico", 19.4, -99.1),
            ] {
                tx.insert(
                    &items,
                    &CatalogItem {
                        id: id.to_owned(),
                        title: title.to_owned(),
                    },
                )?;
                tx.insert_assigned(&values, &val(id, "title", title, None))?;
                tx.insert_assigned(&values, &val(id, "description", description, None))?;
                tx.insert_assigned(&values, &val(id, "year", "1986", Some(1986.0)))?;
                tx.insert_assigned(&place_table, &place(id, (lat, lat), (lon, lon)))?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let term = |facet: Option<&str>, words: Words| -> Query {
        let mut filter = Filter::matches("text", words);
        if let Some(facet) = facet {
            filter = filter.and(Filter::eq("facet", facet));
        }
        Query::table(&values).columns(&["item"]).filter(filter)
    };
    let ids = |query: Query| -> Vec<String> {
        store
            .read(|tx| tx.select::<(String,)>(&query.order(Order::asc("id"))))
            .unwrap()
            .into_iter()
            .map(|(id,)| id)
            .collect()
    };
    let all_items = || Query::table(&items).columns(&["id"]);
    // A phrase of one facet.
    assert_eq!(
        ids(all_items().intersect(term(Some("title"), Words::phrase("blue velvet").unwrap()))),
        ["m1"]
    );
    assert_eq!(
        ids(all_items().intersect(term(
            Some("description"),
            Words::phrase("blue velvet").unwrap()
        ))),
        Vec::<String>::new()
    );
    // all: "london" anywhere and "velvet" in the title; any: "rock" or "ballet"; not: "red".
    let every = all_items()
        .intersect(term(None, Words::all("london").unwrap()))
        .intersect(term(Some("title"), any(&["velvet", "shoes"])));
    assert_eq!(ids(every.clone()), ["m3", "m4"]);
    let either = term(None, any(&["rock"])).union(term(None, any(&["ballet", "beach"])));
    assert_eq!(ids(every.clone().intersect(either)), ["m3", "m4"]);
    assert_eq!(ids(every.except(term(None, any(&["red"])))), ["m4"]);
    // Accents are kept; a number's row is outside the index.
    assert_eq!(
        ids(all_items().intersect(term(None, any(&["película"])))),
        ["m5"]
    );
    assert_eq!(
        ids(all_items().intersect(term(None, any(&["pelicula"])))),
        Vec::<String>::new()
    );
    assert_eq!(
        ids(all_items().intersect(term(None, any(&["1986"])))),
        Vec::<String>::new()
    );
    // Places within a box, the term's items the ones with a value too.
    let london = area(-0.5, 0.5, 51.0, 52.0);
    let placed = Query::table(&place_table)
        .columns(&["item"])
        .filter(Filter::within(london).and(Filter::eq("source", "exif")));
    assert_eq!(ids(all_items().intersect(placed.clone())), ["m3", "m4"]);
    assert_eq!(
        ids(all_items()
            .intersect(placed)
            .intersect(term(None, any(&["glam"])))),
        ["m4"]
    );
    // The values hashed by text answer an equality, the items held in a subquery.
    let by_text = store
        .read(|tx| {
            tx.select::<(String,)>(
                &Query::table(&items)
                    .columns(&["id"])
                    .filter(Filter::in_query(
                        "id",
                        Query::table(&values)
                            .columns(&["item"])
                            .filter(Filter::eq("text", "Blue Hawaii")),
                    )),
            )
        })
        .unwrap();
    assert_eq!(by_text, [("m2".to_owned(),)]);
}

/// The objects a catalog made by hand for its search and map, beside those `catalog_objects`
/// declares: an FTS5 table with its row table and an R*Tree on SQLite, a GIN of the values,
/// and a report search kept by hand (FTS5 on SQLite, a generated `tsvector` column with a GIN
/// on PostgreSQL).
fn hand_made(database: &coqui_db::Database) {
    let sql = match database.dialect() {
        Dialect::Postgres => {
            "CREATE INDEX hand_values_words ON facet_values \
                 USING gin (to_tsvector('simple', text)) WHERE num IS NULL; \
             ALTER TABLE reports ADD COLUMN search tsvector \
                 GENERATED ALWAYS AS (to_tsvector('simple'::regconfig, words)) STORED; \
             CREATE INDEX hand_reports_search ON reports USING gin (search); \
             CREATE INDEX hand_reports_kind ON reports USING btree (kind)"
        }
        _ => {
            "CREATE VIRTUAL TABLE hand_texts USING fts5 (item UNINDEXED, facet UNINDEXED, body); \
             CREATE TABLE hand_text_rows (id INTEGER PRIMARY KEY, item TEXT NOT NULL); \
             INSERT INTO hand_text_rows (id, item) SELECT id, item FROM facet_values; \
             INSERT INTO hand_texts (rowid, item, facet, body) \
                 SELECT id, item, facet, text FROM facet_values; \
             CREATE VIRTUAL TABLE hand_place_index USING rtree (id, min_lon, max_lon, min_lat, max_lat); \
             INSERT INTO hand_place_index SELECT id, min_lon, max_lon, min_lat, max_lat FROM places; \
             CREATE INDEX hand_values_text ON facet_values (text); \
             CREATE VIRTUAL TABLE hand_reports_search USING fts5 (id UNINDEXED, words); \
             INSERT INTO hand_reports_search (id, words) SELECT id, words FROM reports"
        }
    };
    database.write(|tx| tx.batch(sql)).unwrap();
}

/// The GiST of the places' box and the hash of the values' text, as a catalog declared them in
/// SQL on PostgreSQL.
#[allow(deprecated, reason = "the objects a step takes over were declared so")]
fn with_catalog_objects(
    builder: coqui_db::records::RecordSchemaBuilder,
) -> coqui_db::records::RecordSchemaBuilder {
    builder.objects(Text::new().postgres(
        "CREATE INDEX IF NOT EXISTS hand_values_text ON facet_values USING hash (text); \
         CREATE INDEX IF NOT EXISTS hand_places_bounds ON places \
             USING gist (box(point(min_lon, min_lat), point(max_lon, max_lat)))",
    ))
}

/// A step adopts, on PostgreSQL, an index identical to the declared one as PostgreSQL writes it
/// (renamed, its OID kept), and drops what `replacing` names otherwise: a GIN of another
/// expression, a generated column, FTS5 and R*Tree tables with their shadow tables; then builds
/// the declared index from the rows. Two openers at once run the step once.
pub fn a_step_adopts_an_identical_index_and_replaces_hand_made_objects(maker: &dyn Maker) {
    let (values_v1, places_v1, reports_v1) = (
        Table::new::<Val>("facet_values").assigned_key("id"),
        Table::new::<PlaceRow>("places").assigned_key("id"),
        Table::new::<Report>("reports").key(&["id"]),
    );
    let v1 = with_catalog_objects(RecordSchema::builder("test", 1))
        .table(&values_v1)
        .table(&places_v1)
        .table(&reports_v1)
        .build()
        .unwrap();
    let store = maker.store(&v1).expect("the store opens");
    store
        .write(|tx| {
            tx.insert_assigned(&values_v1, &val("m1", "title", "Blue Velvet", None))?;
            tx.insert_assigned(&values_v1, &val("m2", "title", "Red Shoes", None))?;
            tx.insert_assigned(&values_v1, &val("m2", "year", "1948", Some(1948.0)))?;
            tx.insert_assigned(&places_v1, &place("m1", (39.0, 39.2), (-84.6, -84.4)))?;
            tx.insert(&reports_v1, &report("r1", "s", "a", "alpha beta"))?;
            tx.insert(&reports_v1, &report("r2", "s", "b", ""))
        })
        .unwrap();
    drop(store);
    let database = maker.database().unwrap();
    hand_made(&database);
    let postgres = database.dialect() == Dialect::Postgres;
    let oids_before = postgres.then(|| {
        (
            postgres_indexes(&database, "places", "gist"),
            postgres_indexes(&database, "facet_values", "hash"),
            postgres_indexes(&database, "facet_values", "gin"),
        )
    });

    let (values, place_table) = (vals("facet_values"), places("places"));
    let report_table = Table::new::<Report>("reports")
        .key(&["id"])
        .text_index("words", TextSearch::Words)
        .hash_index("kind");
    // Version 2 declares the indexes; an open at version 1 finds them missing.
    let declared_at_1 = RecordSchema::builder("test", 1)
        .table(&values)
        .table(&place_table)
        .table(&report_table)
        .build()
        .unwrap();
    let lacking = maker.store(&declared_at_1).unwrap_err();
    assert_eq!(lacking.kind(), ErrorKind::SchemaLacking, "{lacking}");
    assert!(lacking.to_string().contains("text index"), "{lacking}");
    let v2 = RecordSchema::builder("test", 2)
        .table(&values)
        .table(&place_table)
        .table(&report_table)
        .step(
            2,
            Step::add_text_index("facet_values", "text").replacing(&[
                "hand_texts",
                "hand_text_rows",
                "hand_values_words",
            ]),
        )
        .step(
            2,
            Step::add_hash_index("facet_values", "text").replacing(&["hand_values_text"]),
        )
        .step(
            2,
            Step::add_bounds_index("places").replacing(&["hand_place_index", "hand_places_bounds"]),
        )
        .step(
            2,
            Step::add_text_index("reports", "words").replacing(&["hand_reports_search", "search"]),
        )
        .step(2, Step::add_hash_index("reports", "kind"))
        .build()
        .unwrap();
    let location = database.location().clone();
    let open = || Store::open(location.clone(), &v2, Settings::default());
    let opened: Vec<coqui_db::Result<Store>> = std::thread::scope(|scope| {
        let both = [scope.spawn(open), scope.spawn(open)];
        both.map(|opener| opener.join().unwrap())
            .into_iter()
            .collect()
    });
    let store = opened
        .into_iter()
        .map(|store| store.expect("each opener opens"))
        .next()
        .unwrap();

    let tables = table_names(&database);
    let left: Vec<&String> = tables
        .iter()
        .filter(|name| name.starts_with("hand_"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    assert_eq!(
        items_of(
            &store,
            &values,
            Filter::matches("text", Words::phrase("blue velvet").unwrap())
        ),
        ["m1"]
    );
    assert_eq!(
        items_of(&store, &values, Filter::matches("text", any(&["1948"]))),
        Vec::<String>::new()
    );
    assert_eq!(
        items_of(&store, &values, Filter::eq("text", "Red Shoes")),
        ["m2"]
    );
    assert_eq!(
        items_of(
            &store,
            &place_table,
            Filter::within(area(-85.0, -84.0, 38.0, 40.0))
        ),
        ["m1"]
    );
    assert_eq!(ids_of(&store, &report_table, matches(&["beta"])), ["r1"]);
    let indexes: BTreeSet<String> = database
        .read_one(
            match database.dialect() {
                Dialect::Postgres => {
                    "SELECT indexname::text FROM pg_catalog.pg_indexes WHERE schemaname = current_schema()"
                }
                _ => "SELECT name FROM sqlite_master WHERE type = 'index'",
            },
            &[],
        )
        .unwrap()
        .iter()
        .map(|row| row.text(0).unwrap())
        .collect();
    assert!(
        !indexes
            .iter()
            .any(|name| name.starts_with("hand_") && name != "hand_reports_kind"),
        "{indexes:?}"
    );
    if let Some((gist, hash, gin)) = oids_before {
        // The GiST and hash index, alike but for their names, are the declared ones now.
        let after = postgres_indexes(&database, "places", "gist");
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].1, gist[0].1, "the GiST kept its OID");
        assert!(after[0].0.starts_with("coqui_ix_"), "{after:?}");
        let after = postgres_indexes(&database, "facet_values", "hash");
        assert_eq!((after.len(), after[0].1), (1, hash[0].1), "{after:?}");
        // The GIN written with no cast is still PostgreSQL's same index.
        let after = postgres_indexes(&database, "facet_values", "gin");
        assert_eq!((after.len(), after[0].1), (1, gin[0].1), "{after:?}");
        // The generated column went, with its GIN, and the declared GIN was built.
        let columns = database
            .read_one(
                "SELECT count(*) FROM information_schema.columns WHERE table_schema = \
                 current_schema() AND table_name = 'reports' AND column_name = 'search'",
                &[],
            )
            .unwrap()[0]
            .int(0)
            .unwrap();
        assert_eq!(columns, 0);
        let gin = postgres_indexes(&database, "reports", "gin");
        assert!(
            gin.len() == 1 && gin[0].0.starts_with("coqui_ix_"),
            "{gin:?}"
        );
        // A btree of the same column as a declared hash index is no hash index: both stay.
        assert!(indexes.contains("hand_reports_kind"), "{indexes:?}");
        // The digests `objects` kept of the indexes taken over are forgotten.
        assert_eq!(
            number(&database, "SELECT count(*) FROM coqui_db_objects", &[]),
            0
        );
    } else {
        assert!(
            !tables.iter().any(|name| name.starts_with("hand_texts")),
            "{tables:?}"
        );
    }
    // A later open changes nothing.
    drop(store);
    let again = maker.store(&v2).expect("the store opens again");
    assert_eq!(ids_of(&again, &report_table, matches(&["alpha"])), ["r1"]);
}

/// PostgreSQL's text of a declared index, read back past its name, is the text the adoption
/// compares: an index of the same definition made by hand under another name, at `existing`
/// adoption, is taken rather than built again.
pub fn adopting_a_database_takes_its_identical_indexes(maker: &dyn Maker) {
    let database = maker.database().unwrap();
    let int = if database.dialect() == Dialect::Postgres {
        "BIGINT"
    } else {
        "INTEGER"
    };
    let real = if database.dialect() == Dialect::Postgres {
        "DOUBLE PRECISION"
    } else {
        "REAL"
    };
    let text_type = bytewise_text(&database);
    database
        .write(|tx| {
            tx.batch(&format!(
                "CREATE TABLE places (id {int} PRIMARY KEY, item {text_type} NOT NULL, source \
                 {text_type} NOT NULL, min_lat {real} NOT NULL, max_lat {real} NOT NULL, min_lon {real} NOT NULL, \
                 max_lon {real} NOT NULL)"
            ))?;
            tx.batch(
                "INSERT INTO places VALUES (1, 'm1', 'exif', 39.0, 39.2, -84.6, -84.4), \
                 (2, 'm2', 'exif', 51.4, 51.6, -0.2, 0.0)",
            )?;
            if tx.dialect() == Dialect::Postgres {
                tx.batch(
                    "CREATE INDEX hand_box ON places USING gist \
                     (box(point(min_lon, min_lat), point(max_lon, max_lat)))",
                )?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let before = (database.dialect() == Dialect::Postgres)
        .then(|| postgres_indexes(&database, "places", "gist"));
    // The struct has no id field: the key column is the caller's.
    let table = Table::new::<PlaceRow>("places")
        .key_column("id", ColumnKind::Int)
        .bounds_index(Bounds {
            min_x: "min_lon",
            max_x: "max_lon",
            min_y: "min_lat",
            max_y: "max_lat",
        });
    let schema = RecordSchema::builder("test", 1)
        .table(&table)
        .existing(1, &["places"])
        .build()
        .unwrap();
    let store = maker.store(&schema).expect("the database is adopted");
    assert_eq!(
        items_of(&store, &table, Filter::within(area(-1.0, 1.0, 51.0, 52.0))),
        ["m2"]
    );
    if let Some(before) = before {
        let after = postgres_indexes(&database, "places", "gist");
        assert_eq!(after.len(), 1, "{after:?}");
        assert_eq!(
            after[0].1, before[0].1,
            "the hand-made GiST was taken, its OID kept"
        );
        assert!(after[0].0.starts_with("coqui_ix_"), "{after:?}");
    }
}

/// The integer ids `filter` answers of `table`, in order.
fn int_ids<T>(tx: &mut RecordTx<'_>, table: &Table<T>, filter: Filter) -> Vec<i64> {
    tx.select::<(i64,)>(
        &Query::table(table)
            .columns(&["id"])
            .filter(filter)
            .order(Order::asc("id")),
    )
    .unwrap()
    .into_iter()
    .map(|(id,)| id)
    .collect()
}

/// What the text and bounds indexes answer of the four tables: text-keyed reports and spots
/// (through mapping tables), integer-keyed values and places (by rowid).
#[derive(Debug, PartialEq)]
struct Found {
    reports: Vec<String>,
    spots: Vec<String>,
    values: Vec<i64>,
    places: Vec<i64>,
}

/// A key changed by SQL moves the row in the text and bounds indexes, whether a mapping table
/// names it (its id kept, the old key's entry gone) or the key is the rowid; a rollback undoes
/// the move, and the store's own writes find the row under its new key afterwards. The store
/// itself never changes a key.
pub fn a_key_changed_by_sql_moves_the_row_in_its_indexes(maker: &dyn Maker) {
    let (report_table, spot_table) = (reports("reports"), spots("spots"));
    let (value_table, place_table) = (vals("vals"), places("places"));
    let schema = RecordSchema::builder("test", 1)
        .table(&report_table)
        .table(&spot_table)
        .table(&value_table)
        .table(&place_table)
        .build()
        .unwrap();
    let store = maker.store(&schema).expect("the store opens");
    let database = maker.database().unwrap();
    let sqlite = database.dialect() == Dialect::Sqlite;
    store
        .write(|tx| {
            tx.insert(&report_table, &report("s", "x", "a", "alpha"))?;
            tx.insert(&report_table, &report("t", "x", "a", "beta"))?;
            tx.insert(&spot_table, &spot("s", 0.0, 1.0, 0.0, 1.0))?;
            tx.insert(&spot_table, &spot("t", 5.0, 6.0, 5.0, 6.0))?;
            tx.insert_assigned(&value_table, &val("i1", "title", "gamma", None))?;
            tx.insert_assigned(&place_table, &place("p1", (0.0, 1.0), (0.0, 1.0)))?;
            Ok::<_, Error>(())
        })
        .unwrap();
    let (first_value, first_place) = store
        .read(|tx| {
            Ok::<_, Error>((
                int_ids(tx, &value_table, Filter::all())[0],
                int_ids(tx, &place_table, Filter::all())[0],
            ))
        })
        .unwrap();
    let unit = area(0.0, 1.0, 0.0, 1.0);
    let found = |tx: &mut RecordTx<'_>| Found {
        reports: text_ids(tx, &report_table, matches(&["alpha"])),
        spots: text_ids(tx, &spot_table, Filter::within(unit)),
        values: int_ids(tx, &value_table, Filter::matches("text", any(&["gamma"]))),
        places: int_ids(tx, &place_table, Filter::within(unit)),
    };
    let moved = format!(
        "UPDATE \"reports\" SET \"id\" = 'k' WHERE \"id\" = 's'; \
         UPDATE \"spots\" SET \"id\" = 'k' WHERE \"id\" = 's'; \
         UPDATE \"vals\" SET \"id\" = 100 WHERE \"id\" = {first_value}; \
         UPDATE \"places\" SET \"id\" = 100 WHERE \"id\" = {first_place}"
    );
    let before = Found {
        reports: vec!["s".to_owned()],
        spots: vec!["s".to_owned()],
        values: vec![first_value],
        places: vec![first_place],
    };
    let after = Found {
        reports: vec!["k".to_owned()],
        spots: vec!["k".to_owned()],
        values: vec![100],
        places: vec![100],
    };
    let mapping_keys = |table: &str, kind: &str| -> Vec<String> {
        if !sqlite {
            return Vec::new();
        }
        let map = sqlite_virtual(&database, table, kind).replacen(
            &format!("{kind}_"),
            &format!("{kind}key_"),
            1,
        );
        database
            .read_one(&format!("SELECT \"id\" FROM \"{map}\" ORDER BY 1"), &[])
            .unwrap()
            .iter()
            .map(|row| row.text(0).unwrap())
            .collect()
    };
    let mapping_id = |table: &str, kind: &str, key: &str| -> Option<i64> {
        if !sqlite {
            return None;
        }
        let map = sqlite_virtual(&database, table, kind).replacen(
            &format!("{kind}_"),
            &format!("{kind}key_"),
            1,
        );
        Some(number(
            &database,
            &format!("SELECT \"coqui_db_rowid\" FROM \"{map}\" WHERE \"id\" = $1"),
            &[text(key)],
        ))
    };
    let held_id = mapping_id("reports", "text", "s");

    // Inside a transaction the move is seen at once; a rollback puts every index back.
    let rolled: Result<(), Error> = store.write(|tx| {
        tx.sql(|sql| sql.batch(&moved))?;
        assert_eq!(found(tx), after, "inside the transaction");
        tx.sql(|sql| sql.batch("SELECT * FROM coqui_db_no_such_table"))
    });
    assert!(rolled.is_err());
    assert_eq!(store.read(|tx| Ok::<_, Error>(found(tx))).unwrap(), before);

    store
        .write(|tx| {
            tx.sql(|sql| sql.batch(&moved))?;
            Ok::<_, Error>(())
        })
        .unwrap();
    assert_eq!(store.read(|tx| Ok::<_, Error>(found(tx))).unwrap(), after);
    if sqlite {
        assert_eq!(mapping_keys("reports", "text"), ["k", "t"]);
        assert_eq!(mapping_keys("spots", "bounds"), ["k", "t"]);
        assert_eq!(
            mapping_id("reports", "text", "k"),
            held_id,
            "the mapping id follows the key"
        );
    }

    // The key and the words changed in one statement.
    store
        .write(|tx| {
            tx.sql(|sql| {
                sql.batch(
                    "UPDATE \"reports\" SET \"id\" = 'm', \"words\" = 'zeta' WHERE \"id\" = 't'",
                )
            })
        })
        .unwrap();
    assert_eq!(ids_of(&store, &report_table, matches(&["zeta"])), ["m"]);
    assert_eq!(
        ids_of(&store, &report_table, matches(&["beta"])),
        Vec::<String>::new()
    );

    // The store's writes find each row under its new key; a new row of an old key is a new
    // mapping entry, its id never one handed out before.
    store
        .write(|tx| {
            tx.put(&report_table, &report("k", "x", "a", "delta"))?;
            tx.insert(&report_table, &report("s", "x", "a", "alpha"))?;
            tx.delete(&spot_table, &[text("k")])?;
            tx.delete_where(&value_table, &Filter::eq("id", 100))?;
            tx.delete_where(&place_table, &Filter::eq("id", 100))
        })
        .unwrap();
    assert_eq!(ids_of(&store, &report_table, matches(&["delta"])), ["k"]);
    assert_eq!(ids_of(&store, &report_table, matches(&["alpha"])), ["s"]);
    assert_eq!(
        store.read(|tx| Ok::<_, Error>(found(tx))).unwrap(),
        Found {
            reports: vec!["s".to_owned()],
            spots: Vec::new(),
            values: Vec::new(),
            places: Vec::new(),
        }
    );
    if sqlite {
        assert_eq!(mapping_keys("reports", "text"), ["k", "m", "s"]);
        assert_eq!(mapping_keys("spots", "bounds"), ["t"]);
        assert!(mapping_id("reports", "text", "s") > mapping_id("reports", "text", "m"));
    }

    // The store never changes a key itself.
    let refused = store
        .write(|tx| {
            tx.update_where(
                &report_table,
                &Filter::eq("id", "k"),
                &[("id", coqui_db::records::Expr::value("n"))],
            )
        })
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
}

/// Lower-casing can add a mark that is no letter (`İ` is `i` and U+0307), so a stored word fed
/// back through the rule is another question: split the asker's text, not the stored words.
pub fn a_stored_word_split_again_may_ask_another_question(maker: &dyn Maker) {
    let table = reports("reports");
    let store = maker
        .store(&schema_of(1, &[&table]))
        .expect("the store opens");
    store
        .write(|tx| tx.insert(&table, &report("r1", "s", "a", "İstanbul")))
        .unwrap();
    let stored = store
        .read(|tx| tx.get(&table, &[text("r1")]))
        .unwrap()
        .unwrap()
        .row
        .words;
    assert_eq!(stored, "i\u{307}stanbul");
    assert_eq!(Words::split(&stored).collect::<Vec<_>>(), ["i", "stanbul"]);
    assert_eq!(ids_of(&store, &table, matches(&["İstanbul"])), ["r1"]);
    assert_eq!(
        ids_of(&store, &table, matches(&[stored.as_str()])),
        Vec::<String>::new()
    );
    assert_eq!(
        ids_of(&store, &table, matches(&["istanbul"])),
        Vec::<String>::new()
    );
}

/// A missing piece of a declared index is `SchemaLacking` until a step makes it; a retired
/// schema leaves no table or trigger of its indexes.
pub fn a_missing_index_is_lacking_and_a_retired_table_leaves_nothing(maker: &dyn Maker) {
    let table = reports("reports");
    let store = maker
        .store(&schema_of(1, &[&table]))
        .expect("the store opens");
    store
        .write(|tx| tx.insert(&table, &report("r1", "s", "a", "one")))
        .unwrap();
    drop(store);
    let database = maker.database().unwrap();
    let dropped = match database.dialect() {
        Dialect::Postgres => postgres_indexes(&database, "reports", "gin")[0].0.clone(),
        _ => format!("{}_u", sqlite_virtual(&database, "reports", "text")),
    };
    let statement = match database.dialect() {
        Dialect::Postgres => format!("DROP INDEX \"{dropped}\""),
        _ => format!("DROP TRIGGER \"{dropped}\""),
    };
    database.write(|tx| tx.batch(&statement)).unwrap();
    without_digests(maker);
    let lacking = maker.store(&schema_of(1, &[&table])).unwrap_err();
    assert_eq!(lacking.kind(), ErrorKind::SchemaLacking, "{lacking}");
    assert!(
        lacking
            .to_string()
            .contains("text index on words of table reports"),
        "{lacking}"
    );
    let mended = RecordSchema::builder("test", 2)
        .table(&table)
        .step(2, Step::add_text_index("reports", "words"))
        .build()
        .unwrap();
    let store = maker.store(&mended).expect("the step makes it again");
    store
        .write(|tx| tx.put(&table, &report("r1", "s", "a", "two")))
        .unwrap();
    assert_eq!(ids_of(&store, &table, matches(&["two"])), ["r1"]);
    assert_eq!(
        ids_of(&store, &table, matches(&["one"])),
        Vec::<String>::new()
    );

    // A schema of its own, attached and retired, takes its indexes' tables and triggers along.
    let (provided, spotted) = (reports("prov_reports"), spots("prov_spots"));
    let prov = RecordSchema::builder("prov", 1)
        .table(&provided)
        .table(&spotted)
        .build()
        .unwrap();
    let mut store = store;
    store.attach(&prov).unwrap();
    store
        .write(|tx| {
            tx.insert(&provided, &report("p1", "s", "a", "x"))?;
            tx.insert(&spotted, &spot("p1", 0.0, 1.0, 0.0, 1.0))
        })
        .unwrap();
    let with_prov = derived_names(&database);
    drop(store);
    let store = maker.store(&mended).unwrap();
    store.retire("prov", Retire::EvenWithRows).unwrap();
    let after = derived_names(&database);
    if database.dialect() == Dialect::Sqlite {
        assert!(with_prov.len() > after.len(), "{with_prov:?}");
        let fts = sqlite_virtual(&database, "reports", "text");
        assert!(
            after
                .iter()
                .all(|name| name.contains(&fts["coqui_db_text_".len()..])),
            "only the kept table's remain: {after:?}"
        );
    }
    assert!(after.iter().all(|name| !name.contains("prov")), "{after:?}");
    let tables = table_names(&database);
    assert!(
        !tables.contains("prov_reports") && !tables.contains("prov_spots"),
        "{tables:?}"
    );
}

/// The step's names are checked when the schema is built: the crate's prefix, a declared
/// table, and `replacing` given to a step that makes no such index are refused.
pub fn a_replacing_step_is_checked_when_built(maker: &dyn Maker) {
    let _ = maker;
    let table = reports("reports");
    for (step, said) in [
        (
            Step::add_text_index("reports", "words").replacing(&["coqui_db_x"]),
            "schema's own",
        ),
        (
            Step::add_text_index("reports", "words").replacing(&["reports"]),
            "schema's own",
        ),
        (Step::add_table("reports").replacing(&["x"]), "replacing"),
        (Step::add_text_index("reports", "scope"), "does not declare"),
        (Step::add_bounds_index("reports"), "does not declare"),
    ] {
        let error = RecordSchema::builder("test", 2)
            .table(&table)
            .step(2, step)
            .build()
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Usage, "{error}");
        assert!(error.to_string().contains(said), "{error}");
    }
    for refused in [
        Table::new::<Report>("t")
            .key(&["id"])
            .text_index("missing", TextSearch::Words),
        Table::new::<Report>("t")
            .key(&["id"])
            .text_index("words", TextSearch::Words)
            .text_index("words", TextSearch::Simple),
        Table::new::<Report>("t").key(&["id"]).bounds_index(Bounds {
            min_x: "id",
            max_x: "scope",
            min_y: "kind",
            max_y: "words",
        }),
    ] {
        let error = RecordSchema::builder("test", 1)
            .table(&refused)
            .build()
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Usage, "{error}");
    }
    let partial_match = Table::new::<Report>("t")
        .key(&["id"])
        .text_index("words", TextSearch::Words)
        .index_where(&["kind"], &Filter::matches("words", any(&["a"])));
    let error = RecordSchema::builder("test", 1)
        .table(&partial_match)
        .build()
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Usage, "{error}");
}

/// At a media catalog's scale (45,809 values, 28,544 places, written by SQL so the triggers and
/// the planner see bulk), the searches answer what the rows hold and the planner, left to
/// itself, reads the indexes.
pub fn a_catalog_at_scale_searches_by_its_indexes(maker: &dyn Maker) {
    const VALUES: i64 = 45_809;
    const PLACES: i64 = 28_544;
    let (values, place_table) = (vals("facet_values"), places("places"));
    let schema = RecordSchema::builder("test", 1)
        .table(&values)
        .table(&place_table)
        .build()
        .unwrap();
    let store = maker.store(&schema).expect("the store opens");
    let database = maker.database().unwrap();
    let started = std::time::Instant::now();
    database
        .write(|tx| {
            tx.batch(&format!(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {VALUES}) \
                 INSERT INTO facet_values (item, facet, text, num) SELECT 'm' || (i % {PLACES}), \
                 'title', 'w' || (i % 997) || ' common words ' || i, NULL FROM n"
            ))?;
            tx.batch(&format!(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {PLACES}) \
                 INSERT INTO places (item, source, min_lat, max_lat, min_lon, max_lon) SELECT \
                 'm' || i, 'exif', (i % 170) - 85.0, (i % 170) - 85.0 + 0.5, (i % 350) - 175.0, \
                 (i % 350) - 175.0 + 0.5 FROM n"
            ))?;
            tx.batch("ANALYZE")
        })
        .unwrap();
    let filled = started.elapsed();
    let started = std::time::Instant::now();
    let found = store
        .read(|tx| tx.count(&values, &Filter::matches("text", any(&["w5"]))))
        .unwrap();
    assert_eq!(found, (1..=VALUES).filter(|i| i % 997 == 5).count() as u64);
    let phrase = store
        .read(|tx| {
            tx.count(
                &values,
                &Filter::matches("text", Words::phrase("w5 common words 5").unwrap()),
            )
        })
        .unwrap();
    assert_eq!(phrase, 1);
    let asked = area(10.0, 20.0, -5.0, 5.0);
    let inside = store
        .read(|tx| tx.count(&place_table, &Filter::within(asked)))
        .unwrap();
    let wanted = (1..=PLACES)
        .filter(|i| {
            let (lat, lon) = ((i % 170) as f64 - 85.0, (i % 350) as f64 - 175.0);
            lon >= asked.min_x
                && lon + 0.5 <= asked.max_x
                && lat >= asked.min_y
                && lat + 0.5 <= asked.max_y
        })
        .count() as u64;
    assert_eq!(inside, wanted);
    let asked_in = started.elapsed();
    let plans = match database.dialect() {
        Dialect::Postgres => [
            plan_of(
                &database,
                "SELECT \"item\" FROM \"facet_values\" WHERE (\"num\" IS NULL AND \
                 to_tsvector('simple'::regconfig, \"text\") @@ (plainto_tsquery('simple'::regconfig, $1)))",
                &[text("w5")],
                false,
            ),
            plan_of(
                &database,
                "SELECT \"item\" FROM \"places\" WHERE box(point(\"min_lon\", \"min_lat\"), \
                 point(\"max_lon\", \"max_lat\")) && box(point($1, $3), point($2, $4))",
                &[10.0, 20.0, -5.0, 5.0].map(Value::Real),
                false,
            ),
        ],
        _ => [
            plan_of(
                &database,
                &format!(
                    "SELECT \"item\" FROM \"facet_values\" WHERE {}",
                    sqlite_match(&database, "facet_values", "id", "$1")
                ),
                &[text("\"w5\"")],
                false,
            ),
            plan_of(
                &database,
                &format!(
                    "SELECT \"item\" FROM \"places\" WHERE \"id\" IN (SELECT id FROM \"{}\" WHERE \
                     max_x >= $1 AND min_x <= $2 AND max_y >= $3 AND min_y <= $4)",
                    sqlite_virtual(&database, "places", "bounds")
                ),
                &[10.0, 20.0, -5.0, 5.0].map(Value::Real),
                false,
            ),
        ],
    };
    for plan in &plans {
        println!("{plan}\n");
        assert!(
            plan.contains("coqui_ix_") || plan.contains("VIRTUAL TABLE INDEX"),
            "{plan}"
        );
        assert!(
            !plan.contains("Seq Scan on facet_values") && !plan.contains("Seq Scan on places"),
            "{plan}"
        );
    }
    println!("filled in {filled:?}, asked in {asked_in:?}");
}
