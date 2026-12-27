//! A store opened read-only only checks: it makes nothing, runs no step, and refuses a write.

use super::*;

fn table_names(database: &coqui_db::Database) -> Vec<String> {
    let sql = if database.dialect() == coqui_db::Dialect::Postgres {
        "SELECT c.relname::text FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = current_schema() AND c.relkind = 'r' ORDER BY 1"
    } else {
        "SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY 1"
    };
    database
        .read_one(sql, &[])
        .unwrap()
        .iter()
        .map(|row| row.text(0).unwrap())
        .collect()
}

pub fn a_read_only_store_only_checks(maker: &dyn Maker) {
    let table = items();
    let v1 = schema_of(1, &[&table]);
    // A database with no table holds no store yet; one with another program's lacks the schema.
    // Neither open makes anything.
    let database = maker.database().unwrap();
    let nothing = maker.read_only_store(&v1).unwrap_err();
    assert_eq!(nothing.kind(), ErrorKind::NoStore, "{nothing}");
    assert_eq!(table_names(&database), [""; 0], "a check makes no table");
    database
        .write(|tx| tx.batch("CREATE TABLE theirs (a INTEGER)"))
        .unwrap();
    let lacking = maker.read_only_store(&v1).unwrap_err();
    assert_eq!(lacking.kind(), ErrorKind::SchemaLacking, "{lacking}");
    assert_eq!(table_names(&database), ["theirs"]);

    let writer = maker.store(&v1).expect("the writer makes the schema");
    let one = item("a", 1, None, "one", true, b"x");
    writer.write(|tx| tx.insert(&table, &one)).unwrap();

    let reader = maker.read_only_store(&v1).expect("the reader checks it");
    let got = reader
        .read(|tx| tx.get(&table, &[text("a")]))
        .unwrap()
        .expect("the row is there");
    assert_eq!(got.row, one);
    let refused = reader
        .write(|tx| tx.insert(&table, &item("b", 2, None, "two", false, b"y")))
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::PermissionDenied, "{refused}");
    assert_eq!(
        reader.read(|tx| tx.count(&table, &Filter::all())).unwrap(),
        1
    );

    // A schema above what the database holds needs a writer's steps; one below it is newer.
    let made = table_names(&database);
    let v2 = RecordSchema::builder("test", 2)
        .table(&table)
        .build()
        .unwrap();
    let ahead = maker.read_only_store(&v2).unwrap_err();
    assert_eq!(ahead.kind(), ErrorKind::SchemaLacking, "{ahead}");
    assert_eq!(table_names(&database), made);
    drop(maker.store(&v2).expect("a writer takes it to version 2"));
    let behind = maker.read_only_store(&v1).unwrap_err();
    assert_eq!(behind.kind(), ErrorKind::SchemaNewer, "{behind}");
    maker
        .read_only_store(&v2)
        .expect("the reader checks version 2");
}
