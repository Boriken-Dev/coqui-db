//! Index steps a store needs when its schema changes at run time: one that drops an index an
//! earlier version declared, and `replacing` on the steps that make an index or a unique.

use super::*;
use coqui_db::Dialect;

/// The names of the indexes of table `table`, other than those the database makes for a key.
fn index_names(database: &coqui_db::Database, table: &str) -> Vec<String> {
    let sql = if database.dialect() == Dialect::Postgres {
        "SELECT indexname::text FROM pg_indexes WHERE schemaname = current_schema() \
         AND tablename::text = $1 AND indexname::text NOT LIKE '%_pkey' ORDER BY 1"
    } else {
        "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = $1 \
         AND name NOT LIKE 'sqlite_autoindex%' ORDER BY 1"
    };
    database
        .read_one(sql, &[text(table)])
        .unwrap()
        .iter()
        .map(|row| row.text(0).unwrap())
        .collect()
}

fn count_made(names: &[String]) -> usize {
    names
        .iter()
        .filter(|name| name.starts_with("coqui_ix_"))
        .count()
}

pub fn a_dropped_index_is_gone_and_one_still_declared_is_usage(maker: &dyn Maker) {
    let v1 = schema_of(1, &[&items()]);
    drop(maker.store(&v1).expect("the store opens"));
    let database = maker.database().unwrap();
    assert_eq!(count_made(&index_names(&database, "items")), 2);

    let slim = Table::new::<Item>("items")
        .key(&["key"])
        .index(&["flag", "name"]);
    // An index the table still declares cannot be dropped.
    let still = RecordSchema::builder("test", 2)
        .table(&items())
        .step(2, Step::drop_index("items", &["n"]))
        .build()
        .unwrap_err();
    assert_eq!(still.kind(), ErrorKind::Usage, "{still}");
    assert!(still.to_string().contains("still declares"), "{still}");
    // One declared on other columns is no obstacle; a table the schema lacks is refused.
    let other = RecordSchema::builder("test", 2)
        .table(&slim)
        .step(2, Step::drop_index("items", &["n"]))
        .build();
    assert!(other.is_ok());
    let stranger = RecordSchema::builder("test", 2)
        .table(&slim)
        .step(2, Step::drop_index("strangers", &["n"]))
        .build()
        .unwrap_err();
    assert_eq!(stranger.kind(), ErrorKind::Usage, "{stranger}");

    let v2 = RecordSchema::builder("test", 2)
        .table(&slim)
        .step(2, Step::drop_index("items", &["n"]))
        .build()
        .unwrap();
    let before = index_names(&database, "items");
    drop(maker.store(&v2).expect("the store moves to version 2"));
    let after = index_names(&database, "items");
    assert_eq!(count_made(&after), 1, "{before:?} then {after:?}");
    assert!(
        before.iter().any(|name| !after.contains(name)),
        "{before:?} then {after:?}"
    );
    // Opened again, nothing is left to drop and nothing fails.
    drop(maker.store(&v2).expect("the store opens again"));
    assert_eq!(index_names(&database, "items"), after);
}

pub fn replacing_on_an_index_or_unique_step_drops_what_was_made_by_hand(maker: &dyn Maker) {
    let v1 = schema_of(1, &[&Table::new::<Item>("items").key(&["key"])]);
    drop(maker.store(&v1).expect("the store opens"));
    let database = maker.database().unwrap();
    database
        .write(|tx| {
            tx.batch(
                "CREATE INDEX hand_x ON items (x); \
                 CREATE INDEX hand_flag ON items (flag); \
                 CREATE INDEX hand_n ON items (n)",
            )
        })
        .unwrap();
    let declared = Table::new::<Item>("items")
        .key(&["key"])
        .index(&["flag"])
        .unique("items_name", &["name"]);
    let v2 = RecordSchema::builder("test", 2)
        .table(&declared)
        .step(
            2,
            Step::add_index("items", &["flag"]).replacing(&["hand_flag", "hand_missing"]),
        )
        .step(
            2,
            Step::add_unique("items", "items_name").replacing(&["hand_x"]),
        )
        .build()
        .unwrap();
    let before = index_names(&database, "items");
    assert!(before.iter().any(|name| name == "hand_x"), "{before:?}");
    drop(maker.store(&v2).expect("the store moves to version 2"));
    let after = index_names(&database, "items");
    assert!(!after.iter().any(|name| name == "hand_flag"), "{after:?}");
    assert!(!after.iter().any(|name| name == "hand_x"), "{after:?}");
    assert!(after.iter().any(|name| name == "hand_n"), "{after:?}");
    assert_eq!(count_made(&after), 1, "{after:?}");
    assert!(after.iter().any(|name| name == "items_name"), "{after:?}");

    // What the schema declares is never replaced, nor is the crate's own, and other steps take none.
    for (what, step) in [
        (
            "a table",
            Step::add_index("items", &["flag"]).replacing(&["items"]),
        ),
        (
            "a unique",
            Step::add_unique("items", "items_name").replacing(&["items_name"]),
        ),
        (
            "the crate's own",
            Step::add_index("items", &["flag"]).replacing(&["coqui_db_x"]),
        ),
        (
            "a table step",
            Step::add_table("items").replacing(&["hand_x"]),
        ),
        (
            "a column step",
            Step::add_column("items", "n").replacing(&["hand_x"]),
        ),
        (
            "a dropped index",
            Step::drop_index("items", &["n"]).replacing(&["hand_x"]),
        ),
    ] {
        let refused = RecordSchema::builder("test", 2)
            .table(&declared)
            .step(2, step)
            .build()
            .unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Usage, "{what}: {refused}");
    }
}
