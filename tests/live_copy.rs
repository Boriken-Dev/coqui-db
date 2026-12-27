//! A copy of a database made while it is written to.
//!
//! What belongs to a process (its umask, the size its files may reach, its end) is tested in one of
//! its own: this binary run again for the one test [`a_process_of_these_tests`].

#![cfg(any(feature = "sqlite", feature = "testing"))]

mod support;

#[cfg(feature = "testing")]
#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
fn postgres_says_it_makes_no_copy_and_leaves_nothing() {
    let database = support::open(&support::postgres());
    let directory = tempfile::tempdir().unwrap();
    let to = directory.path().join("copy.db");
    let refused = database.copy_to(&to).unwrap_err();
    assert_eq!(refused.kind(), coqui_db::ErrorKind::Unsupported);
    assert!(!to.exists());
}

#[cfg(feature = "sqlite")]
mod sqlite {
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
    use std::time::Duration;

    use coqui_db::{Database, ErrorKind, Location, Value};

    const FROM: &str = "COQUI_DB_TEST_COPY_FROM";
    const TO: &str = "COQUI_DB_TEST_COPY_TO";

    /// Sets the flag when dropped, by a failed assertion too: a thread that waits for it ends.
    struct Ends<'a>(&'a AtomicBool);

    impl Drop for Ends<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// A database of two tables that every write adds one row to each of.
    fn pairs(location: Location) -> Database {
        let database = Database::builder(location)
            .sqlite_pragma("synchronous", "OFF")
            .checkout_timeout(Duration::from_secs(5))
            .open()
            .unwrap();
        database
            .write(|tx| {
                tx.batch(
                    "CREATE TABLE IF NOT EXISTS a (n INTEGER PRIMARY KEY, body BLOB);
                     CREATE TABLE IF NOT EXISTS b (n INTEGER PRIMARY KEY);",
                )
            })
            .unwrap();
        database
    }

    fn add(database: &Database, bytes: i64) {
        database
            .write(|tx| {
                tx.execute(
                    "INSERT INTO a (body) VALUES (randomblob($1))",
                    &[Value::Int(bytes)],
                )?;
                tx.execute("INSERT INTO b DEFAULT VALUES", &[])
            })
            .unwrap();
    }

    /// Rows of 1 MiB each.
    fn fill(database: &Database, rows: usize) {
        for _ in 0..rows {
            add(database, 1 << 20);
        }
    }

    /// The pairs in the copy at `path`, which is whole and of one moment.
    fn pairs_in(path: &Path) -> i64 {
        let copy = Database::builder(Location::file(path))
            .read_only(true)
            .open()
            .unwrap();
        let checked = copy
            .read_one("SELECT * FROM pragma_integrity_check", &[])
            .unwrap();
        assert_eq!(checked[0].text(0).unwrap(), "ok");
        let counts = copy
            .read_one(
                "SELECT (SELECT count(*) FROM a), (SELECT count(*) FROM b)",
                &[],
            )
            .unwrap();
        assert_eq!(counts[0].int(0).unwrap(), counts[0].int(1).unwrap());
        counts[0].int(0).unwrap()
    }

    fn names_in(directory: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// What a process of these tests runs: one copy, whose kind of failure it says. Run with the
    /// others, with nothing to copy, it is done.
    #[test]
    fn a_process_of_these_tests() {
        let Some(from) = std::env::var_os(FROM).map(PathBuf::from) else {
            return;
        };
        let database = Database::builder(Location::file(&from))
            .read_only(true)
            .open()
            .unwrap();
        let to = PathBuf::from(std::env::var_os(TO).unwrap());
        match database.copy_to(&to) {
            Ok(()) => println!("copied"),
            Err(failure) => println!("failed: {failure}"),
        }
    }

    /// A process that copies `from` to `to`, with `before` run by the shell that becomes it.
    #[cfg(unix)]
    fn under_a_shell(before: &str, from: &Path, to: &Path) -> String {
        let output = Command::new("sh")
            .args(["-c", &format!("{before}; exec \"$@\""), "sh"])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", "sqlite::a_process_of_these_tests", "--nocapture"])
            .env(FROM, from)
            .env(TO, to)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(output.status.success(), "{said}");
        said
    }

    #[test]
    fn a_copy_beside_a_busy_writer_ends_is_of_one_moment_and_holds_nobody_up() {
        let directory = tempfile::tempdir().unwrap();
        let copies = tempfile::tempdir().unwrap();
        let database = pairs(Location::file(&directory.path().join("live.db")));
        fill(&database, 24);
        let (written, done) = (AtomicI64::new(24), AtomicBool::new(false));
        let meanwhile = std::thread::scope(|scope| {
            let _ends = Ends(&done);
            scope.spawn(|| {
                while !done.load(Ordering::SeqCst) {
                    add(&database, 100);
                    written.fetch_add(1, Ordering::SeqCst);
                }
            });
            let mut meanwhile = Vec::new();
            for n in 0..3 {
                let path = copies.path().join(format!("{n}.db"));
                let before = written.load(Ordering::SeqCst);
                database.copy_to(&path).unwrap();
                let after = written.load(Ordering::SeqCst);
                meanwhile.push(after - before);
                let held = pairs_in(&path);
                // One more may be committed and not yet counted.
                assert!(
                    (before..=after + 1).contains(&held),
                    "{before} {held} {after}"
                );
            }
            meanwhile
        });
        // A writer that waited for a copy would commit once or twice beside each.
        assert!(
            meanwhile.iter().all(|commits| *commits > 4),
            "commits during each copy: {meanwhile:?}"
        );
    }

    #[test]
    fn a_copy_leaves_out_what_is_not_committed_and_takes_no_connection_of_the_pool() {
        let directory = tempfile::tempdir().unwrap();
        let database = pairs(Location::file(&directory.path().join("live.db")));
        add(&database, 1);
        let path = directory.path().join("copy.db");
        database
            .write(|tx| {
                tx.execute("INSERT INTO b DEFAULT VALUES", &[])?;
                database.copy_to(&path)
            })
            .unwrap();
        assert_eq!(pairs_in(&path), 1);
    }

    #[test]
    fn a_copy_is_one_file_that_opens_and_is_written_to_as_its_source_was() {
        let directory = tempfile::tempdir().unwrap();
        let database = pairs(Location::file(&directory.path().join("live.db")));
        add(&database, 10);
        let copies = tempfile::tempdir().unwrap();
        let path = copies.path().join("copy.db");
        database.copy_to(&path).unwrap();
        assert_eq!(names_in(copies.path()), ["copy.db"]);
        let copy = pairs(Location::file(&path));
        add(&copy, 10);
        drop(copy);
        assert_eq!(pairs_in(&path), 2);
        assert_eq!(pairs_in(&directory.path().join("live.db")), 1);
    }

    #[test]
    fn a_database_in_memory_and_one_opened_read_only_are_copied() {
        let directory = tempfile::tempdir().unwrap();
        for (n, location) in [
            Location::memory(),
            Location::parse("sqlite::memory:").unwrap(),
        ]
        .into_iter()
        .enumerate()
        {
            let database = pairs(location);
            add(&database, 10);
            let path = directory.path().join(format!("{n}.db"));
            database.copy_to(&path).unwrap();
            assert_eq!(pairs_in(&path), 1);
        }
        let read_only = Database::builder(Location::file(&directory.path().join("0.db")))
            .read_only(true)
            .open()
            .unwrap();
        let path = directory.path().join("again.db");
        read_only.copy_to(&path).unwrap();
        assert_eq!(pairs_in(&path), 1);
    }

    #[test]
    fn a_path_where_there_is_something_is_refused_and_left_as_it_is() {
        let directory = tempfile::tempdir().unwrap();
        let database = pairs(Location::memory());
        let file = directory.path().join("file.db");
        std::fs::write(&file, "theirs").unwrap();
        #[allow(unused_mut, reason = "a link is made on Unix")]
        let mut there = vec![file.clone(), directory.path().to_owned()];
        #[cfg(unix)]
        {
            let link = directory.path().join("link.db");
            std::os::unix::fs::symlink(directory.path().join("nothing"), &link).unwrap();
            there.push(link);
        }
        let before = names_in(directory.path());
        for path in there {
            let refused = database.copy_to(&path).unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::Conflict, "{refused}");
        }
        assert_eq!(std::fs::read(&file).unwrap(), b"theirs");
        assert_eq!(names_in(directory.path()), before);
    }

    #[test]
    fn a_folder_that_does_not_exist_is_a_location_that_cannot_work() {
        let directory = tempfile::tempdir().unwrap();
        let refused = pairs(Location::memory())
            .copy_to(&directory.path().join("none").join("copy.db"))
            .unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::InvalidLocation, "{refused}");
    }

    /// The process may write files of up to some 100 KiB, so the copy fails with a part of it
    /// written, as on a disk that fills.
    #[cfg(unix)]
    #[test]
    fn a_copy_that_fails_half_way_leaves_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let from = directory.path().join("live.db");
        fill(&pairs(Location::file(&from)), 4);
        let copies = tempfile::tempdir().unwrap();
        let to = copies.path().join("copy.db");
        // 25 is SIGXFSZ: ignored, a write past the limit fails in place of ending the process.
        let said = under_a_shell("trap '' 25; ulimit -f 200", &from, &to);
        assert!(said.contains("failed: SQLite"), "{said}");
        assert_eq!(names_in(copies.path()), [""; 0]);
    }

    #[test]
    fn a_process_killed_half_way_leaves_no_half_copy_under_the_name() {
        let directory = tempfile::tempdir().unwrap();
        let from = directory.path().join("live.db");
        fill(&pairs(Location::file(&from)), 24);
        let copies = tempfile::tempdir().unwrap();
        let to = copies.path().join("copy.db");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "sqlite::a_process_of_these_tests"])
            .env(FROM, &from)
            .env(TO, &to)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        // Ended as soon as a part of the copy is written.
        while child.try_wait().unwrap().is_none() {
            let begun = std::fs::read_dir(copies.path())
                .unwrap()
                .flatten()
                .any(|entry| entry.metadata().is_ok_and(|found| found.len() > 0));
            if begun {
                let _ = child.kill();
            }
        }
        assert!(!names_in(copies.path()).is_empty(), "the copy had begun");
        if to.exists() {
            assert_eq!(
                pairs_in(&to),
                24,
                "the copy was whole before the process ended"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_copy_is_its_owners_alone_and_belongs_to_whom_its_folder_does() {
        use std::os::unix::fs::{MetadataExt, chown};
        let directory = tempfile::tempdir().unwrap();
        let from = directory.path().join("live.db");
        add(&pairs(Location::file(&from)), 10);
        let copies = tempfile::tempdir().unwrap();
        // Run by the superuser, the folder is made another user's.
        if std::fs::metadata(copies.path()).unwrap().uid() == 0 {
            chown(copies.path(), Some(12_345), Some(12_346)).unwrap();
        }
        let to = copies.path().join("copy.db");
        let said = under_a_shell("umask 000", &from, &to);
        assert!(said.contains("copied"), "{said}");
        let made = std::fs::metadata(&to).unwrap();
        assert_eq!(made.mode() & 0o777, 0o600);
        assert_eq!(made.uid(), std::fs::metadata(copies.path()).unwrap().uid());
    }
}
