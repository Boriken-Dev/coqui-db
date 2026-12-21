//! Locations made without a scheme: a file, a database in memory, and a path read from a base
//! folder, each read back from its text.

use std::path::{Path, PathBuf};

use coqui_db::{Dialect, Location};

fn round_trips(location: &Location) {
    let again = Location::parse(location.as_str()).expect("the text parses");
    assert_eq!(&again, location);
    assert_eq!(again.file_path(), location.file_path());
    assert_eq!(location.redacted(), location.as_str(), "nothing to hide");
}

#[test]
fn a_file_location_names_the_path_and_reads_back_from_its_text() {
    for path in [
        "app.db",
        "data/app.db",
        "/var/db/app.db",
        "//server/share/app.db",
        "C:\\data\\app.db",
        "with space/and?query.db",
    ] {
        let location = Location::file(Path::new(path));
        assert_eq!(location.dialect(), Dialect::Sqlite, "{path}");
        assert_eq!(location.file_path(), Some(Path::new(path)), "{path}");
        assert_eq!(location.sqlite_path(), Some(path), "{path}");
        round_trips(&location);
    }
}

#[test]
fn a_file_path_sqlite_would_misread_is_kept_a_file() {
    for (path, kept) in [
        (":memory:", "./:memory:"),
        ("file:app.db", "./file:app.db"),
        ("", "./"),
    ] {
        let location = Location::file(Path::new(path));
        assert_eq!(location.file_path(), Some(Path::new(kept)), "{path:?}");
        round_trips(&location);
    }
}

#[test]
fn memory_is_a_new_private_database_each_time_and_no_file() {
    let one = Location::memory();
    let two = Location::memory();
    assert_ne!(one, two, "each call names another database");
    for location in [&one, &two] {
        assert_eq!(location.dialect(), Dialect::Sqlite);
        assert_eq!(location.file_path(), None);
        round_trips(location);
    }
    for text in ["sqlite::memory:", "sqlite:file:x?mode=memory"] {
        assert_eq!(Location::parse(text).unwrap().file_path(), None, "{text}");
    }
}

#[test]
fn file_path_names_a_files_directory_and_nothing_for_a_server() {
    let files = Location::parse("files:records").unwrap();
    assert_eq!(files.file_path(), Some(Path::new("records")));
    let server = Location::parse("postgres://u:secret@db/app").unwrap();
    assert_eq!(server.file_path(), None);
}

#[test]
fn relative_to_joins_a_relative_file_and_leaves_the_rest() {
    let base = Path::new("/etc/app");
    let joined = Location::parse("sqlite:data/app.db")
        .unwrap()
        .relative_to(base);
    assert_eq!(
        joined.file_path(),
        Some(base.join("data/app.db").as_path()),
        "a relative file is read from the base"
    );
    round_trips(&joined);
    let files = Location::parse("files:records").unwrap().relative_to(base);
    assert_eq!(files.dialect(), Dialect::Files);
    assert_eq!(files.file_path(), Some(base.join("records").as_path()));
    round_trips(&files);
    let absolute: PathBuf = std::env::temp_dir().join("app.db");
    let kept = Location::file(&absolute);
    assert_eq!(kept.relative_to(base), kept, "an absolute file is kept");
    let rooted = Location::parse("sqlite:/var/db/app.db").unwrap();
    assert_eq!(rooted.relative_to(base), rooted, "a rooted file is kept");
    let server = Location::parse("postgres://u:secret@db/app?sslmode=disable").unwrap();
    let same = server.relative_to(base);
    assert_eq!(same, server);
    assert_eq!(same.redacted(), "postgres://u:***@db/app?sslmode=disable");
    let memory = Location::memory();
    assert_eq!(memory.relative_to(base), memory);
}

#[cfg(feature = "sqlite")]
mod opened {
    use super::*;

    #[test]
    fn a_memory_database_is_shared_by_its_handles_and_gone_with_the_last() {
        let location = Location::memory();
        let first = coqui_db::Database::builder(location.clone())
            .pool_size(2)
            .open()
            .expect("a database in memory opens");
        first
            .write(|tx| tx.batch("CREATE TABLE t (n INTEGER); INSERT INTO t VALUES (7)"))
            .unwrap();
        let second = coqui_db::Database::builder(location.clone())
            .open()
            .expect("a second handle opens");
        let rows = second.read_one("SELECT n FROM t", &[]).unwrap();
        assert_eq!(
            rows[0].int(0).unwrap(),
            7,
            "a second handle sees the tables"
        );
        // Two connections of one pool see one database too.
        first
            .read(|a| {
                let rows = first.read_one("SELECT count(*) FROM t", &[])?;
                assert_eq!(rows[0].int(0)?, 1);
                a.query("SELECT n FROM t", &[])
            })
            .unwrap();
        let other = coqui_db::Database::builder(Location::memory())
            .open()
            .unwrap();
        assert!(
            other.read_one("SELECT n FROM t", &[]).is_err(),
            "another memory location is another database"
        );
        drop(first);
        drop(second);
        let again = coqui_db::Database::builder(location).open().unwrap();
        assert!(
            again.read_one("SELECT n FROM t", &[]).is_err(),
            "the database went with its last handle"
        );
    }

    #[test]
    fn a_file_location_opens_and_its_relative_form_reads_from_the_base() {
        let directory = tempfile::tempdir().expect("a directory");
        let location = Location::parse("sqlite:app.db")
            .unwrap()
            .relative_to(directory.path());
        let database = coqui_db::Database::builder(location).open().unwrap();
        database
            .write(|tx| tx.batch("CREATE TABLE t (n INTEGER)"))
            .unwrap();
        drop(database);
        assert!(directory.path().join("app.db").is_file());
    }
}
