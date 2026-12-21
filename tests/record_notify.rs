//! Notifications sent from a record transaction: delivered once, at commit, on PostgreSQL, and
//! refused on SQLite, which does not listen.

#![cfg(all(feature = "records", any(feature = "sqlite", feature = "testing")))]

mod support;

use coqui_db::records::{RecordSchema, Store, Table};
use coqui_db::{ErrorKind, Settings};
use guatiao::{FromValue, Schema, ToValue};

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
struct Note {
    id: i64,
    text: String,
}

fn notes() -> Table<Note> {
    Table::new::<Note>("notes").key(&["id"])
}

fn store(fixture: &support::Fixture, require_hold: bool) -> Store {
    let schema = RecordSchema::builder("notify_test", 1).table(&notes());
    let schema = if require_hold {
        schema.require_hold()
    } else {
        schema
    };
    Store::open(
        fixture.location.clone(),
        &schema.build().expect("the schema builds"),
        Settings::default(),
    )
    .expect("the store opens")
}

fn note(id: i64) -> Note {
    Note {
        id,
        text: format!("note {id}"),
    }
}

#[cfg(feature = "sqlite")]
#[test]
fn on_sqlite_a_store_does_not_listen_and_notify_is_unsupported() {
    let fixture = support::sqlite();
    let store = store(&fixture, false);
    assert!(!store.listens());
    assert!(!store.database().expect("a database").listens());
    let listen = store.listen(&["events"]).unwrap_err();
    assert_eq!(listen.kind(), ErrorKind::Unsupported, "{listen}");
    let notify = store
        .write(|tx| {
            tx.put(&notes(), &note(1))?;
            tx.notify("events", "hello")
        })
        .unwrap_err();
    assert_eq!(notify.kind(), ErrorKind::Unsupported, "{notify}");
    let kept = store
        .read(|tx| tx.get(&notes(), &[1.into()]))
        .expect("a read");
    assert!(
        kept.is_none(),
        "the refused notification rolled the write back"
    );
}

#[cfg(feature = "testing")]
mod postgres {
    use super::*;
    use core::time::Duration;

    use coqui_db::{Error, Event, Listener};

    /// A failure that rolls the work back, whatever the work did.
    #[derive(Debug)]
    enum Stop {
        Database(
            #[allow(dead_code, reason = "carried so the work's `?` converts into `Stop`")] Error,
        ),
        Rollback,
    }

    impl From<Error> for Stop {
        fn from(error: Error) -> Self {
            Self::Database(error)
        }
    }

    /// A channel of this test's own: channels belong to the whole database, whatever its schema.
    fn channel(fixture: &support::Fixture, name: &str) -> String {
        let text = fixture.location.as_str();
        let at = text.find("coqui_db_test_").expect("a test schema") + "coqui_db_test_".len();
        format!("{name}_{}", &text[at..at + 12])
    }

    fn payloads(listener: &Listener, wait: Duration) -> Vec<String> {
        let mut found = Vec::new();
        while let Some(event) = listener.recv(wait).expect("the listener reads") {
            match event {
                Event::Notification(notification) => found.push(notification.payload),
                other => panic!("expected a notification, got {other:?}"),
            }
        }
        found
    }

    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn a_record_notification_arrives_once_at_commit_and_never_after_a_rollback() {
        let fixture = support::postgres();
        let events = channel(&fixture, "notes");
        let store = store(&fixture, false);
        assert!(store.listens());
        assert!(store.database().expect("a database").listens());
        let listener = store.listen(&[&events]).expect("a listener");
        store
            .write(|tx| {
                tx.put(&notes(), &note(1))?;
                tx.notify(&events, "committed")
            })
            .expect("the write commits");
        assert_eq!(
            payloads(&listener, Duration::from_millis(500)),
            ["committed"]
        );
        let rolled_back = store.write(|tx| {
            tx.put(&notes(), &note(2))?;
            tx.notify(&events, "rolled back")?;
            Err::<(), Stop>(Stop::Rollback)
        });
        assert!(matches!(rolled_back, Err(Stop::Rollback)));
        assert!(
            payloads(&listener, Duration::from_millis(500)).is_empty(),
            "a rolled-back notification is never delivered"
        );
        let read = store.read(|tx| tx.notify(&events, "read")).unwrap_err();
        assert_eq!(read.kind(), ErrorKind::Usage, "{read}");
    }

    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn a_write_run_again_after_contention_delivers_only_the_committing_runs_notification() {
        let fixture = support::postgres();
        let events = channel(&fixture, "rerun");
        let store = store(&fixture, false);
        let listener = store.listen(&[&events]).expect("a listener");
        let mut runs = 0;
        store
            .write(|tx| {
                runs += 1;
                tx.put(&notes(), &note(runs))?;
                tx.notify(&events, &format!("run {runs}"))?;
                if runs == 1 {
                    // The server's own serialization failure, which `Store::write` runs again.
                    tx.sql(|sql| {
                        sql.batch(
                            "DO $$ BEGIN RAISE EXCEPTION 'forced' USING ERRCODE = '40001'; END $$",
                        )
                    })?;
                }
                Ok::<_, Error>(())
            })
            .expect("the second run commits");
        assert_eq!(runs, 2, "the contended run was run again");
        assert_eq!(payloads(&listener, Duration::from_millis(500)), ["run 2"]);
        let kept: Vec<i64> = store
            .read(|tx| {
                tx.find(
                    &notes(),
                    &coqui_db::records::Filter::all(),
                    &coqui_db::records::Order::by_key(),
                    10,
                )
            })
            .expect("a read")
            .into_iter()
            .map(|stored| stored.row.id)
            .collect();
        assert_eq!(kept, [2], "only the committing run's write is kept");
    }

    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn a_notification_is_no_record_write_for_require_hold() {
        let fixture = support::postgres();
        let events = channel(&fixture, "held");
        let store = store(&fixture, true);
        let listener = store.listen(&[&events]).expect("a listener");
        // Alone, with no hold, and before the hold that must be the first record write.
        store
            .write(|tx| tx.notify(&events, "alone"))
            .expect("a notification needs no hold");
        store
            .write(|tx| {
                tx.notify(&events, "before")?;
                tx.hold(&[&notes()])?;
                tx.put(&notes(), &note(1))?;
                tx.notify(&events, "after")
            })
            .expect("a notification before the hold leaves it the first record write");
        assert_eq!(
            payloads(&listener, Duration::from_millis(500)),
            ["alone", "before", "after"]
        );
        let unheld = store
            .write(|tx| {
                tx.notify(&events, "unheld")?;
                tx.put(&notes(), &note(2))
            })
            .unwrap_err();
        assert_eq!(unheld.kind(), ErrorKind::Usage, "{unheld}");
        assert!(payloads(&listener, Duration::from_millis(500)).is_empty());
    }
}
