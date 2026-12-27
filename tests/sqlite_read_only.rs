//! SQLite files opened read-only, and what SQLite's own errors become.

#![cfg(feature = "sqlite")]

mod support;

use std::path::Path;

use coqui_db::{Database, ErrorKind, Location, Value};
use support::{Fixture, open, sqlite};

fn path_of(fixture: &Fixture) -> String {
    fixture.location.sqlite_path().unwrap().to_owned()
}

fn read_only_at(path: &str) -> coqui_db::Result<Database> {
    Database::builder(Location::parse(&format!("sqlite:{path}")).unwrap())
        .read_only(true)
        .open()
}

fn insert(database: &Database, name: &str, n: i64) {
    database
        .write(|tx| {
            tx.execute(
                "INSERT INTO items (name, n) VALUES ($1, $2)",
                &[Value::from(name), Value::Int(n)],
            )
        })
        .unwrap();
}

fn count(database: &Database) -> i64 {
    database
        .read_one("SELECT count(*) FROM items", &[])
        .unwrap()[0]
        .int(0)
        .unwrap()
}

/// A database kept without a write-ahead log, closed: a file a read-only open needs nothing
/// beside.
fn rollback_journal_file(fixture: &Fixture) {
    let database = Database::builder(fixture.location.clone())
        .sqlite_pragma("journal_mode", "DELETE")
        .schema(support::items_schema())
        .open()
        .unwrap();
    insert(&database, "kept", 1);
}

fn set_readonly(path: &Path, readonly: bool) {
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(readonly);
    std::fs::set_permissions(path, permissions).unwrap();
}

#[test]
fn a_file_that_cannot_be_written_opens_and_reads() {
    let fixture = sqlite();
    rollback_journal_file(&fixture);
    let path = path_of(&fixture);
    set_readonly(Path::new(&path), true);
    let opened = read_only_at(&path);
    let outcome = opened.map(|database| {
        let write = database
            .write(|tx| tx.execute("DELETE FROM items", &[]))
            .unwrap_err();
        (count(&database), write.kind())
    });
    set_readonly(Path::new(&path), false);
    assert_eq!(outcome.unwrap(), (1, ErrorKind::PermissionDenied));
}

#[cfg(unix)]
#[test]
fn a_file_in_a_directory_that_cannot_be_written_opens_and_reads() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = sqlite();
    rollback_journal_file(&fixture);
    let path = path_of(&fixture);
    let directory = Path::new(&path).parent().unwrap().to_owned();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o555)).unwrap();
    let outcome = read_only_at(&path).map(|database| count(&database));
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(outcome.unwrap(), 1);
}

/// Files in WAL mode in a folder SQLite can make no `-shm` in. The superuser may write to any
/// folder, so SQLite makes one for it: a test says what each of the two sees.
#[cfg(unix)]
mod in_a_folder_that_cannot_be_written {
    use std::fs::{Permissions, set_permissions};
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use super::*;

    /// A folder that may be written again when this is dropped, so it can be removed.
    struct Folder(tempfile::TempDir);

    impl Folder {
        fn new() -> Self {
            Self(tempfile::tempdir().unwrap())
        }

        /// A name with what a URI gives a meaning to.
        fn file(&self) -> PathBuf {
            self.0.path().join("a %41?mode=x#.db")
        }

        fn writable(&self, yes: bool) {
            let mode = if yes { 0o755 } else { 0o555 };
            set_permissions(self.0.path(), Permissions::from_mode(mode)).unwrap();
        }

        /// Shut, and whether this process may write to it all the same.
        fn shut(&self) -> bool {
            self.writable(false);
            let probe = self.0.path().join("probe");
            let open = std::fs::write(&probe, "").is_ok();
            let _ = std::fs::remove_file(probe);
            open
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            self.writable(true);
        }
    }

    fn writer(path: &Path) -> Database {
        Database::builder(Location::file(path))
            .schema(support::items_schema())
            .open()
            .unwrap()
    }

    fn reader(path: &Path) -> coqui_db::Result<Database> {
        Database::builder(Location::file(path))
            .read_only(true)
            .open()
    }

    #[test]
    fn a_file_whose_log_holds_nothing_opens_and_reads() {
        let folder = Folder::new();
        let path = folder.file();
        insert(&writer(&path), "kept", 1);
        assert_eq!(std::fs::read(&path).unwrap()[19], 2, "the file keeps a log");
        folder.shut();
        let database = reader(&path).unwrap();
        assert_eq!(count(&database), 1);
        let write = database
            .write(|tx| tx.execute("DELETE FROM items", &[]))
            .unwrap_err();
        assert_eq!(write.kind(), ErrorKind::PermissionDenied);
    }

    /// What a process that was killed leaves: a log that holds changes, and its `-shm` lost.
    #[test]
    fn a_file_whose_log_holds_something_says_so_and_shows_no_older_state() {
        let made = Folder::new();
        insert(&writer(&made.file()), "in the file", 1);
        let database = writer(&made.file());
        insert(&database, "in the log", 2);
        let folder = Folder::new();
        let path = folder.file();
        for suffix in ["", "-wal"] {
            let with = |path: &Path| format!("{}{suffix}", path.display());
            std::fs::copy(with(&made.file()), with(&path)).unwrap();
        }
        let superuser = folder.shut();
        let opened = reader(&path);
        if superuser {
            assert_eq!(count(&opened.unwrap()), 2);
        } else {
            let refused = opened.unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::LogWaiting, "{refused}");
            assert!(refused.to_string().contains("changes wait"), "{refused}");
        }
    }

    /// SQLite follows the link and keeps its log beside the file, not beside the link.
    #[test]
    fn a_link_to_a_file_whose_log_holds_something_says_so_too() {
        let made = Folder::new();
        insert(&writer(&made.file()), "in the file", 1);
        let database = writer(&made.file());
        insert(&database, "in the log", 2);
        let folder = Folder::new();
        let path = folder.file();
        for suffix in ["", "-wal"] {
            let with = |path: &Path| format!("{}{suffix}", path.display());
            std::fs::copy(with(&made.file()), with(&path)).unwrap();
        }
        let links = tempfile::tempdir().unwrap();
        let link = links.path().join("link.db");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let superuser = folder.shut();
        match reader(&link) {
            Ok(database) => assert_eq!((count(&database), superuser), (2, true)),
            Err(refused) => assert_eq!(refused.kind(), ErrorKind::LogWaiting, "{refused}"),
        }
    }

    #[test]
    fn an_empty_log_is_no_log() {
        let folder = Folder::new();
        let path = folder.file();
        insert(&writer(&path), "kept", 1);
        std::fs::write(format!("{}-wal", path.display()), "").unwrap();
        folder.shut();
        assert_eq!(count(&reader(&path).unwrap()), 1);
    }

    /// Only a caller that asked to read is given the file as immutable.
    #[test]
    fn an_open_that_may_write_is_refused_there() {
        let folder = Folder::new();
        let path = folder.file();
        insert(&writer(&path), "kept", 1);
        let superuser = folder.shut();
        let opened = Database::builder(Location::file(&path)).open();
        assert_eq!(opened.is_ok(), superuser);
    }

    #[test]
    fn a_file_written_to_between_two_reads_is_read_as_it_is_then() {
        let folder = Folder::new();
        let path = folder.file();
        insert(&writer(&path), "first", 1);
        folder.shut();
        let database = reader(&path).unwrap();
        assert_eq!(count(&database), 1);
        folder.writable(true);
        insert(&writer(&path), "second", 2);
        folder.shut();
        assert_eq!(count(&database), 2);
    }

    #[test]
    fn a_file_written_to_during_a_read_does_not_answer_it() {
        let folder = Folder::new();
        let path = folder.file();
        insert(&writer(&path), "first", 1);
        let superuser = folder.shut();
        let database = reader(&path).unwrap();
        let read = database.read(|tx| {
            let rows = tx.query("SELECT count(*) FROM items", &[])?;
            folder.writable(true);
            insert(&writer(&path), "second", 2);
            folder.shut();
            rows[0].int(0)
        });
        if superuser {
            assert_eq!(read.unwrap(), 1, "a snapshot, as SQLite's locks give it");
        } else {
            assert_eq!(read.unwrap_err().kind(), ErrorKind::Contended);
        }
        assert_eq!(count(&database), 2);
    }

    #[cfg(feature = "records")]
    #[test]
    fn a_store_a_full_disk_left_with_nothing_in_it_is_no_store_yet() {
        let folder = Folder::new();
        for (name, header) in [("nothing.db", false), ("no tables.db", true)] {
            let path = folder.0.path().join(name);
            if header {
                drop(Database::builder(Location::file(&path)).open().unwrap());
                assert!(std::fs::metadata(&path).unwrap().len() > 0);
            } else {
                std::fs::write(&path, "").unwrap();
            }
            folder.shut();
            let refused = store_at(&Location::file(&path)).unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::NoStore, "{name}: {refused}");
            folder.writable(true);
        }
    }
}

/// A store of one table, opened read-only.
#[cfg(feature = "records")]
fn store_at(location: &Location) -> coqui_db::Result<coqui_db::records::Store> {
    use coqui_db::records::{RecordSchema, Store, Table};
    #[derive(guatiao::ToValue, guatiao::FromValue, guatiao::Schema)]
    struct Kept {
        name: String,
    }
    let schema = RecordSchema::builder("kept", 1)
        .table(&Table::new::<Kept>("kept").key(&["name"]))
        .build()
        .unwrap();
    let mut settings = coqui_db::Settings::default();
    settings.read_only = true;
    Store::open(location.clone(), &schema, settings)
}

#[test]
fn a_file_of_no_bytes_whose_log_holds_something_says_so_and_keeps_the_log() {
    let (made, fixture) = (sqlite(), sqlite());
    let database = open(&made);
    insert(&database, "in the log", 1);
    let (from, to) = (path_of(&made), path_of(&fixture));
    std::fs::write(&to, "").unwrap();
    let held = std::fs::copy(format!("{from}-wal"), format!("{to}-wal")).unwrap();
    assert!(held > 0);
    let refused = read_only_at(&to).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::LogWaiting, "{refused}");
    assert_eq!(std::fs::metadata(format!("{to}-wal")).unwrap().len(), held);
}

#[cfg(feature = "records")]
#[test]
fn no_store_yet_is_told_from_a_damaged_file_and_from_another_programs() {
    let fixture = sqlite();
    let path = path_of(&fixture);
    let refused = || store_at(&fixture.location).unwrap_err();
    // 0 bytes, then a header and no table.
    std::fs::write(&path, "").unwrap();
    assert_eq!(refused().kind(), ErrorKind::NoStore, "{}", refused());
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
    drop(Database::builder(fixture.location.clone()).open().unwrap());
    assert!(std::fs::metadata(&path).unwrap().len() > 0);
    assert_eq!(refused().kind(), ErrorKind::NoStore, "{}", refused());
    let other = Database::builder(fixture.location.clone()).open().unwrap();
    other
        .write(|tx| tx.batch("CREATE TABLE theirs (a INTEGER)"))
        .unwrap();
    drop(other);
    assert_eq!(refused().kind(), ErrorKind::SchemaLacking, "{}", refused());
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[..100].fill(0xA7);
    std::fs::write(&path, bytes).unwrap();
    assert_eq!(refused().kind(), ErrorKind::InvalidData, "{}", refused());
}

#[test]
fn a_read_only_open_neither_makes_a_file_nor_switches_to_the_log() {
    let fixture = sqlite();
    let path = path_of(&fixture);
    let missing = read_only_at(&path).unwrap_err();
    assert!(!Path::new(&path).exists(), "no file was made: {missing}");

    rollback_journal_file(&fixture);
    let database = read_only_at(&path).unwrap();
    let mode = database.read_one("PRAGMA journal_mode", &[]).unwrap()[0]
        .text(0)
        .unwrap();
    assert_eq!(mode, "delete");
    assert!(!Path::new(&format!("{path}-wal")).exists());
}

#[test]
fn a_read_only_handle_sees_what_another_writes_meanwhile() {
    let fixture = sqlite();
    let writer = open(&fixture);
    insert(&writer, "first", 1);
    let reader = read_only_at(&path_of(&fixture)).unwrap();
    assert_eq!(count(&reader), 1);
    insert(&writer, "second", 2);
    assert_eq!(count(&reader), 2);
}

#[test]
fn read_statement_takes_question_mark_parameters() {
    let fixture = sqlite();
    let database = open(&fixture);
    insert(&database, "one", 1);
    insert(&database, "two", 2);
    let answer = database
        .read_statement("SELECT name FROM items WHERE n = ?", &[Value::Int(2)])
        .unwrap();
    assert_eq!(answer.rows[0].text(0).unwrap(), "two");
}

#[test]
fn a_file_that_is_not_a_database_is_invalid_data() {
    let fixture = sqlite();
    let path = path_of(&fixture);
    std::fs::write(&path, "this is plain text, and no database ".repeat(200)).unwrap();
    let writable = Database::builder(fixture.location.clone())
        .open()
        .unwrap_err();
    assert_eq!(writable.kind(), ErrorKind::InvalidData, "{writable}");
    let read_only = read_only_at(&path).unwrap_err();
    assert_eq!(read_only.kind(), ErrorKind::InvalidData, "{read_only}");
}

#[test]
fn a_damaged_database_is_invalid_data() {
    let fixture = sqlite();
    let database = open(&fixture);
    for n in 0..60 {
        insert(&database, &format!("{n}{}", "y".repeat(500)), n);
    }
    drop(database);
    let path = path_of(&fixture);
    let mut bytes = std::fs::read(&path).unwrap();
    assert!(bytes.len() > 8192, "the file spans several pages");
    // The header and the schema page stay; the pages of rows are overwritten.
    for byte in &mut bytes[4096..] {
        *byte = 0xA7;
    }
    std::fs::write(&path, bytes).unwrap();
    let failure = read_only_at(&path)
        .and_then(|database| {
            database.read_one("SELECT count(*), sum(length(name)) FROM items", &[])
        })
        .unwrap_err();
    assert_eq!(failure.kind(), ErrorKind::InvalidData, "{failure}");
}

#[test]
fn a_connection_that_may_not_write_answers_permission_denied() {
    let fixture = sqlite();
    drop(open(&fixture));
    let database = Database::builder(fixture.location.clone())
        .sqlite_pragma("query_only", "ON")
        .open()
        .unwrap();
    let error = database
        .write(|tx| tx.execute("INSERT INTO items (name, n) VALUES ('a', 1)", &[]))
        .unwrap_err();
    assert_eq!(error.kind(), ErrorKind::PermissionDenied, "{error}");
}
