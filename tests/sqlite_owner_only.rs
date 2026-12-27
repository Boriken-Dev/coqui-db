//! Who may reach the SQLite file a database makes, and the files SQLite keeps beside it.
//!
//! The umask belongs to a process, so a test of one runs this binary again, under a shell that sets
//! it, for the one test [`a_process_of_these_tests`].

#![cfg(feature = "sqlite")]

mod support;

use coqui_db::{Database, FileAccess, Location};
use support::sqlite;

#[test]
fn a_database_in_memory_has_no_file_to_reach() {
    let database = Database::builder(Location::memory()).open().unwrap();
    assert_eq!(database.file_access(), None);
}

#[test]
fn leaving_the_file_to_the_umask_is_reported_as_a_setting_that_differs() {
    let builder = Database::builder(sqlite().location).owner_only(false);
    let found = builder.non_defaults();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].setting, "owner_only");
}

#[cfg(windows)]
#[test]
fn a_system_without_permission_bits_says_it_does_not_know() {
    let database = Database::builder(sqlite().location).open().unwrap();
    assert_eq!(database.file_access(), Some(FileAccess::Unknown));
}

#[cfg(unix)]
mod unix {
    use std::fs::{Permissions, metadata, set_permissions};
    use std::os::unix::fs::{MetadataExt, PermissionsExt, chown, symlink};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicBool, Ordering};

    use coqui_db::ErrorKind;

    use super::*;

    const FILE: &str = "COQUI_DB_TEST_OWNER_FILE";
    const OWNER_ONLY: &str = "COQUI_DB_TEST_OWNER_ONLY";

    /// Sets the flag when dropped, by a failed assertion too: a thread that waits for it ends.
    struct Ends<'a>(&'a AtomicBool);

    impl Drop for Ends<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    fn mode(path: &Path) -> u32 {
        metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn beside(path: &Path, suffix: &str) -> PathBuf {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    }

    fn write_to(database: &Database) {
        database
            .write(|tx| {
                tx.batch("CREATE TABLE IF NOT EXISTS t (n INTEGER); INSERT INTO t VALUES (1);")
            })
            .unwrap();
    }

    /// What a process of these tests runs: opens the file it is told of, writes to it, and says the
    /// modes of the file, its log and its shared memory. Run with the others, it is done.
    #[test]
    fn a_process_of_these_tests() {
        let Some(path) = std::env::var_os(FILE).map(PathBuf::from) else {
            return;
        };
        let database = Database::builder(Location::file(&path))
            .owner_only(std::env::var(OWNER_ONLY).unwrap() == "true")
            .open()
            .unwrap();
        write_to(&database);
        let modes = [path.clone(), beside(&path, "-wal"), beside(&path, "-shm")]
            .map(|each| format!("{:o}", mode(&each)));
        println!("modes: {}", modes.join(" "));
    }

    /// The modes a process under `umask` finds on the three files after it wrote to `path`.
    fn modes_under(umask: &str, path: &Path, owner_only: bool) -> String {
        let output = Command::new("sh")
            .args(["-c", "umask \"$1\"; shift; exec \"$@\"", "sh", umask])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", "unix::a_process_of_these_tests", "--nocapture"])
            .env(FILE, path)
            .env(OWNER_ONLY, owner_only.to_string())
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(
            output.status.success(),
            "{said}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let modes = said.split("modes: ").nth(1).expect("the modes were said");
        modes.lines().next().unwrap().to_owned()
    }

    #[test]
    fn a_file_the_database_makes_is_its_owners_alone_and_so_is_what_sqlite_keeps_beside_it() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("made.db");
        assert_eq!(modes_under("000", &path, true), "600 600 600");
    }

    #[test]
    fn a_log_made_later_under_another_umask_is_its_owners_alone() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("made.db");
        assert_eq!(modes_under("022", &path, true), "600 600 600");
        assert!(!beside(&path, "-wal").exists(), "closing removed the log");
        assert_eq!(modes_under("000", &path, true), "600 600 600");
    }

    #[test]
    fn a_file_left_to_the_umask_has_what_the_umask_leaves() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("made.db");
        assert_eq!(modes_under("022", &path, false), "644 644 644");
    }

    /// A second thread looks at each file as fast as it can while it is made: a file made for
    /// everyone and narrowed after would be seen.
    #[test]
    fn at_no_moment_may_others_read_a_file_being_made() {
        let directory = tempfile::tempdir().unwrap();
        let paths: Vec<PathBuf> = (0..100)
            .map(|n| directory.path().join(format!("{n}.db")))
            .collect();
        let done = AtomicBool::new(false);
        let (looks, open_to_others) = std::thread::scope(|scope| {
            let watcher = scope.spawn(|| {
                let (mut looks, mut open_to_others) = (0_u32, 0_u32);
                for path in &paths {
                    while !done.load(Ordering::Relaxed) {
                        if let Ok(found) = metadata(path) {
                            looks += 1;
                            open_to_others += u32::from(found.mode() & 0o077 != 0);
                            if found.len() > 0 {
                                break;
                            }
                        }
                    }
                }
                (looks, open_to_others)
            });
            let ends = Ends(&done);
            for path in &paths {
                Database::builder(Location::file(path)).open().unwrap();
            }
            drop(ends);
            watcher.join().unwrap()
        });
        assert!(looks > 0, "the watcher saw no file");
        assert_eq!(open_to_others, 0, "of {looks} looks");
    }

    #[test]
    fn a_file_that_was_there_keeps_its_permissions_and_the_caller_is_told() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("found.db");
        std::fs::write(&path, "").unwrap();
        set_permissions(&path, Permissions::from_mode(0o640)).unwrap();
        let database = Database::builder(Location::file(&path)).open().unwrap();
        write_to(&database);
        assert_eq!(mode(&path), 0o640);
        assert_eq!(
            database.file_access(),
            Some(FileAccess::Others { mode: 0o640 })
        );
        // Narrowing the file does not narrow a log that is there: it is told of too.
        set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            database.file_access(),
            Some(FileAccess::Others { mode: 0o640 })
        );
        drop(database);
        let database = Database::builder(Location::file(&path)).open().unwrap();
        write_to(&database);
        assert_eq!(database.file_access(), Some(FileAccess::OwnerOnly));
    }

    #[test]
    fn a_link_to_a_file_opens_it_and_tells_who_may_reach_the_file() {
        let directory = tempfile::tempdir().unwrap();
        let (file, link) = (
            directory.path().join("file.db"),
            directory.path().join("link.db"),
        );
        std::fs::write(&file, "").unwrap();
        set_permissions(&file, Permissions::from_mode(0o644)).unwrap();
        symlink(&file, &link).unwrap();
        let database = Database::builder(Location::file(&link)).open().unwrap();
        write_to(&database);
        assert!(metadata(&file).unwrap().len() > 0);
        assert_eq!(
            database.file_access(),
            Some(FileAccess::Others { mode: 0o644 })
        );
    }

    #[test]
    fn a_link_to_nothing_is_refused_and_nothing_is_made_through_it() {
        let directory = tempfile::tempdir().unwrap();
        let (file, link) = (
            directory.path().join("elsewhere.db"),
            directory.path().join("link.db"),
        );
        symlink(&file, &link).unwrap();
        let refused = Database::builder(Location::file(&link)).open().unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::InvalidLocation, "{refused}");
        assert!(!file.exists());
        // The setting turns the refusal off with the rest.
        Database::builder(Location::file(&link))
            .owner_only(false)
            .open()
            .unwrap();
        assert!(file.exists());
    }

    /// Run by the superuser, the folder is another user's and so is the file; run by anyone else,
    /// both are the runner's.
    #[test]
    fn a_file_is_owned_by_whom_its_folder_is() {
        let directory = tempfile::tempdir().unwrap();
        let superuser = metadata(directory.path()).unwrap().uid() == 0;
        if superuser {
            chown(directory.path(), Some(12_345), Some(12_346)).unwrap();
        }
        let folder = metadata(directory.path()).unwrap();
        let path = directory.path().join("made.db");
        let database = Database::builder(Location::file(&path)).open().unwrap();
        write_to(&database);
        for each in [path.clone(), beside(&path, "-wal"), beside(&path, "-shm")] {
            let made = metadata(&each).unwrap();
            assert_eq!(made.uid(), folder.uid(), "{}", each.display());
            assert_eq!(made.mode() & 0o777, 0o600, "{}", each.display());
            if superuser {
                assert_eq!(made.gid(), folder.gid(), "{}", each.display());
            }
        }
    }
}
