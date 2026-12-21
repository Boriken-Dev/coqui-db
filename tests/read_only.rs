//! A database opened read-only, one read-only statement with its column names, and compacting,
//! on both dialects.

#![cfg(any(feature = "sqlite", feature = "testing"))]

mod support;

use coqui_db::{Database, ErrorKind, Value};
use support::{Fixture, open};

fn read_only(fixture: &Fixture) -> Database {
    Database::builder(fixture.location.clone())
        .read_only(true)
        .open()
        .expect("the database opens read-only")
}

fn count(database: &Database) -> i64 {
    database
        .read_one("SELECT count(*) FROM items", &[])
        .unwrap()[0]
        .int(0)
        .unwrap()
}

fn fill(database: &Database, rows: core::ops::Range<i64>, name_length: usize) {
    database
        .write(|tx| {
            for n in rows.clone() {
                tx.execute(
                    "INSERT INTO items (id, name, n) VALUES ($1, $2, $3)",
                    &[
                        Value::Int(n + 1),
                        Value::Text(format!("{n:04}{}", "x".repeat(name_length))),
                        Value::Int(n),
                    ],
                )?;
            }
            Ok::<_, coqui_db::Error>(())
        })
        .unwrap();
}

on_each_dialect!(
    a_read_only_database_reads_and_refuses_every_write,
    |fixture| {
        let writer = open(&fixture);
        fill(&writer, 0..3, 0);
        let database = read_only(&fixture);
        assert!(database.settings().read_only);
        assert!(
            database
                .non_defaults()
                .iter()
                .any(|each| each.setting == "read_only")
        );
        assert_eq!(count(&database), 3);
        // A schema is a write: it is refused where a store only checks.
        let with_schema = Database::builder(fixture.location.clone())
            .read_only(true)
            .schema(support::items_schema())
            .open()
            .unwrap_err();
        assert_eq!(
            with_schema.kind(),
            ErrorKind::PermissionDenied,
            "{with_schema}"
        );
        let insert = "INSERT INTO items (id, name, n) VALUES (900, 'late', 9)";
        let refused = [
            database.write(|tx| tx.execute(insert, &[])).unwrap_err(),
            database.read(|tx| tx.execute(insert, &[])).unwrap_err(),
            database.read_one(insert, &[]).unwrap_err(),
            database.compact().unwrap_err(),
        ];
        for error in refused {
            assert_eq!(error.kind(), ErrorKind::PermissionDenied, "{error}");
        }
        assert_eq!(count(&database), 3, "a refused write changed nothing");
        // The database still serves reads, and another handle still writes.
        fill(&writer, 3..4, 0);
        assert_eq!(count(&database), 4);
    }
);

on_each_dialect!(
    read_statement_answers_the_columns_and_rows_of_one_query,
    |fixture| {
        let database = open(&fixture);
        fill(&database, 0..3, 0);
        let answer = database
            .read_statement(
                "SELECT n AS number, upper(substr(name, 1, 4)) AS prefix FROM items \
             WHERE n >= $1 ORDER BY n",
                &[Value::Int(1)],
            )
            .unwrap();
        assert_eq!(answer.columns, ["number", "prefix"]);
        assert_eq!(answer.rows.len(), 2);
        assert_eq!(answer.rows[0].int(0).unwrap(), 1);
        assert_eq!(answer.rows[1].text(1).unwrap(), "0002");
        // A statement that finds nothing still names its columns; a closing `;` and a comment after
        // it are no second statement.
        let none = database
            .read_statement("SELECT n, name FROM items WHERE n > 100; -- done", &[])
            .unwrap();
        assert_eq!(none.columns, ["n", "name"]);
        assert!(none.rows.is_empty());
        // A `;` inside a string is text.
        let text = database.read_statement("SELECT ';' AS semi", &[]).unwrap();
        assert_eq!(text.rows[0].text(0).unwrap(), ";");
    }
);

on_each_dialect!(
    read_statement_refuses_a_second_statement_and_whatever_writes,
    |fixture| {
        let database = open(&fixture);
        fill(&database, 0..3, 0);
        for sql in [
            "SELECT 1; SELECT 2",
            "SELECT 1; DELETE FROM items",
            "INSERT INTO items (id, name, n) VALUES (901, 'c', 1)",
            "DELETE FROM items",
            "UPDATE items SET n = 0",
            "CREATE TABLE more (a INTEGER)",
            "WITH one AS (SELECT 1) DELETE FROM items",
            "WITH one AS (SELECT 1) INSERT INTO items (id, name, n) SELECT 902, 'd', 1 FROM one",
            "BEGIN",
            "COMMIT",
            "ROLLBACK",
            "SAVEPOINT s",
            "PRAGMA user_version = 3",
        ] {
            let error = database.read_statement(sql, &[]).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Usage, "{sql}: {error}");
        }
        assert_eq!(count(&database), 3, "nothing changed");
        // The connection is as it was: a write goes through and reads follow it.
        fill(&database, 3..4, 0);
        assert_eq!(
            database
                .read_statement("SELECT count(*) FROM items", &[])
                .unwrap()
                .rows[0]
                .int(0)
                .unwrap(),
            4
        );
    }
);

on_each_dialect!(compact_keeps_the_rows_and_works_after_a_delete, |fixture| {
    let database = open(&fixture);
    fill(&database, 0..200, 2000);
    let size = |fixture: &Fixture| {
        fixture.location.sqlite_path().map(|path| {
            let of = |path: String| std::fs::metadata(path).map_or(0, |meta| meta.len());
            of(path.to_owned()) + of(format!("{path}-wal"))
        })
    };
    let before = size(&fixture);
    database
        .write(|tx| tx.execute("DELETE FROM items WHERE n >= 10", &[]))
        .unwrap();
    database.compact().unwrap();
    if let (Some(before), Some(after)) = (before, size(&fixture)) {
        assert!(
            after * 5 < before,
            "the file held {before} bytes with its log and holds {after} after a compact"
        );
    }
    assert_eq!(count(&database), 10);
    fill(&database, 200..201, 0);
    assert_eq!(count(&database), 11);
});
