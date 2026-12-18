//! LISTEN and NOTIFY: events between handles on PostgreSQL, and a plain refusal on SQLite.

#![cfg(any(feature = "sqlite", feature = "testing"))]

mod support;

#[cfg(feature = "sqlite")]
#[test]
fn on_sqlite_listen_and_notify_are_unsupported() {
    use coqui_sql::ErrorKind;

    let fixture = support::sqlite();
    let database = support::open(&fixture);
    let listen = database.listen(&["events"]).unwrap_err();
    assert_eq!(listen.kind(), ErrorKind::Unsupported, "{listen}");
    assert!(
        listen.to_string().contains("one process"),
        "the message says why: {listen}"
    );
    let notify = database
        .write(|tx| tx.notify("events", "hello"))
        .unwrap_err();
    assert_eq!(notify.kind(), ErrorKind::Unsupported, "{notify}");
}

#[cfg(feature = "testing")]
mod postgres {
    use super::*;
    use std::time::Duration;

    use coqui_sql::{Database, Error, ErrorKind, Event, Listener};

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

    /// A channel of this test's own: channels belong to the whole database, whatever its schema,
    /// so tests running side by side on one server would hear each other on a shared name.
    fn channel(fixture: &support::Fixture, name: &str) -> String {
        let text = fixture.location.as_str();
        let at = text.find("coqui_sql_test_").expect("a test schema") + "coqui_sql_test_".len();
        format!("{name}_{}", &text[at..at + 12])
    }

    fn notification(event: Option<Event>) -> (String, String) {
        match event {
            Some(Event::Notification(notification)) => (notification.channel, notification.payload),
            other => panic!("expected a notification, got {other:?}"),
        }
    }

    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn a_committed_notification_reaches_a_listener_and_a_rolled_back_one_never_does() {
        let fixture = support::postgres();
        let events = channel(&fixture, "events");
        let other = channel(&fixture, "other");
        let listening = support::open(&fixture);
        let sending = support::open(&fixture);
        let listener = listening.listen(&[&events, &other]).unwrap();
        sending.write(|tx| tx.notify(&events, "hello")).unwrap();
        assert_eq!(
            notification(listener.recv(Duration::from_secs(5)).unwrap()),
            (events.clone(), "hello".to_owned())
        );
        let rolled_back = sending.write(|tx| {
            tx.notify(&events, "never")?;
            Err::<(), Stop>(Stop::Rollback)
        });
        assert!(matches!(rolled_back, Err(Stop::Rollback)));
        assert!(
            listener.recv(Duration::from_millis(500)).unwrap().is_none(),
            "a rolled-back notification is never delivered"
        );
        assert!(listener.try_recv().unwrap().is_none());
        // Two notifications of one commit arrive in order, on their channels.
        sending
            .write(|tx| {
                tx.notify(&other, "one")?;
                tx.notify(&events, "two")
            })
            .unwrap();
        assert_eq!(
            notification(listener.recv(Duration::from_secs(5)).unwrap()),
            (other.clone(), "one".to_owned())
        );
        assert_eq!(
            notification(listener.recv(Duration::from_secs(5)).unwrap()),
            (events.clone(), "two".to_owned())
        );
    }

    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn a_listener_has_a_connection_of_its_own_so_a_pool_of_one_still_works() {
        let fixture = support::postgres();
        let events = channel(&fixture, "events");
        let database = support::open(&fixture);
        let listener = database.listen(&[&events]).unwrap();
        database.write(|tx| tx.notify(&events, "same")).unwrap();
        assert_eq!(
            notification(listener.recv(Duration::from_secs(5)).unwrap()),
            (events.clone(), "same".to_owned())
        );
        drop(listener);
        database.read(|_| Ok::<_, Error>(())).unwrap();
    }

    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn a_lost_listener_connection_is_made_again_with_a_reconnected_event_then_later_notifications()
    {
        let fixture = support::postgres();
        let events = channel(&fixture, "events");
        let name = format!("coqui-sql-listen-{}", std::process::id());
        let listening = Database::builder(fixture.location.clone())
            .session_setting("application_name", &name)
            .listen_retry(Duration::from_millis(100))
            .open()
            .unwrap();
        let sending = support::open(&fixture);
        let listener = listening.listen(&[&events]).unwrap();
        sending.write(|tx| tx.notify(&events, "before")).unwrap();
        assert_eq!(
            notification(listener.recv(Duration::from_secs(5)).unwrap()).1,
            "before"
        );
        coqui_sql::testing::admin(
            &fixture.location,
            &format!(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
                 WHERE application_name = '{name}'"
            ),
        )
        .unwrap();
        assert_eq!(
            listener.recv(Duration::from_secs(10)).unwrap(),
            Some(Event::Reconnected)
        );
        sending.write(|tx| tx.notify(&events, "after")).unwrap();
        assert_eq!(
            notification(listener.recv(Duration::from_secs(5)).unwrap()).1,
            "after",
            "LISTEN was issued again"
        );
    }

    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn a_payload_of_8000_bytes_is_a_usage_error_before_anything_is_sent() {
        let fixture = support::postgres();
        let events = channel(&fixture, "events");
        let database = support::open(&fixture);
        let before = database.stats().statements;
        let refused = database
            .write(|tx| tx.notify(&events, &"x".repeat(8000)))
            .unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
        assert_eq!(
            database.stats().statements,
            before,
            "nothing was sent to the database"
        );
        database
            .write(|tx| tx.notify(&events, &"x".repeat(7999)))
            .unwrap();
    }

    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn a_channel_that_is_not_an_identifier_and_a_notify_outside_a_write_are_usage_errors() {
        let fixture = support::postgres();
        let events = channel(&fixture, "events");
        let database = support::open(&fixture);
        let long = "c".repeat(64);
        for channel in ["", "a b", "x\"; DROP TABLE y; --", "1a", long.as_str()] {
            let listen = database.listen(&[channel]).unwrap_err();
            assert_eq!(listen.kind(), ErrorKind::Usage, "{channel:?}");
            let notify = database.write(|tx| tx.notify(channel, "")).unwrap_err();
            assert_eq!(notify.kind(), ErrorKind::Usage, "{channel:?}");
        }
        let none = database.listen(&[]).unwrap_err();
        assert_eq!(none.kind(), ErrorKind::Usage, "{none}");
        let read = database.read(|tx| tx.notify(&events, "x")).unwrap_err();
        assert_eq!(read.kind(), ErrorKind::Usage, "{read}");
    }

    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn a_channel_keeps_its_case() {
        let fixture = support::postgres();
        let events = channel(&fixture, "events");
        let upper = channel(&fixture, "Events");
        let database = support::open(&fixture);
        let listener = database.listen(&[&upper]).unwrap();
        database.write(|tx| tx.notify(&events, "lower")).unwrap();
        assert!(listener.recv(Duration::from_millis(300)).unwrap().is_none());
        database.write(|tx| tx.notify(&upper, "upper")).unwrap();
        assert_eq!(
            notification(listener.recv(Duration::from_secs(5)).unwrap()),
            (upper.clone(), "upper".to_owned())
        );
    }

    /// A listener held across an `.await` on a spawned task: the future is `Send` only if
    /// `Listener` is.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    async fn a_listener_is_held_across_an_await() {
        let fixture = support::postgres();
        let events = channel(&fixture, "events");
        let database = std::sync::Arc::new(support::open(&fixture));
        let listener: Listener = database.listen(&[&events]).unwrap();
        let received = tokio::spawn(async move {
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            tokio::task::spawn_blocking(move || listener.recv(Duration::from_secs(5)))
                .await
                .unwrap()
        });
        let sender = database.clone();
        let sent_on = events.clone();
        tokio::task::spawn_blocking(move || sender.write(|tx| tx.notify(&sent_on, "later")))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            notification(received.await.unwrap().unwrap()),
            (events.clone(), "later".to_owned())
        );
    }

    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn dropping_the_database_ends_a_listener_with_an_error_not_a_hang() {
        let fixture = support::postgres();
        let events = channel(&fixture, "events");
        let database = support::open(&fixture);
        let listener = database.listen(&[&events]).unwrap();
        drop(database);
        let ended = listener.recv(Duration::from_secs(10));
        assert!(
            matches!(&ended, Err(failure) if failure.kind() == ErrorKind::ConnectionLost),
            "{ended:?}"
        );
    }

    fn open_with_queue(fixture: &support::Fixture, queue: usize) -> Database {
        Database::builder(fixture.location.clone())
            .listen_queue(queue)
            .open()
            .expect("the database opens")
    }

    /// Every event waiting, reading until none is.
    fn waiting(listener: &Listener) -> Vec<Event> {
        let mut events = Vec::new();
        while let Some(event) = listener.recv(Duration::from_millis(700)).unwrap() {
            events.push(event);
        }
        events
    }

    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn a_listener_that_is_not_read_keeps_at_most_its_queue_and_then_says_lagged() {
        let fixture = support::postgres();
        let events = channel(&fixture, "events");
        let listening = open_with_queue(&fixture, 3);
        let sending = support::open(&fixture);
        let listener = listening.listen(&[&events]).unwrap();
        for number in 0..10 {
            sending
                .write(|tx| tx.notify(&events, &number.to_string()))
                .unwrap();
        }
        // Nothing was read meanwhile, so the queue overflowed.
        std::thread::sleep(Duration::from_millis(500));
        let waiting_now = waiting(&listener);
        assert!(
            waiting_now.len() <= 3,
            "no more than the queue is kept: {waiting_now:?}"
        );
        assert_eq!(
            waiting_now.first(),
            Some(&Event::Lagged),
            "the queue was dropped and says so first: {waiting_now:?}"
        );
        assert!(
            waiting_now[1..]
                .iter()
                .all(|event| matches!(event, Event::Notification(_))),
            "after Lagged only events that came later: {waiting_now:?}"
        );
        // The listener goes on as before.
        sending.write(|tx| tx.notify(&events, "after")).unwrap();
        assert_eq!(
            notification(listener.recv(Duration::from_secs(5)).unwrap()),
            (events.clone(), "after".to_owned())
        );
    }

    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn a_listener_that_keeps_up_never_lags() {
        let fixture = support::postgres();
        let events = channel(&fixture, "events");
        let listening = open_with_queue(&fixture, 3);
        let sending = support::open(&fixture);
        let listener = listening.listen(&[&events]).unwrap();
        for number in 0..12 {
            sending
                .write(|tx| tx.notify(&events, &number.to_string()))
                .unwrap();
            assert_eq!(
                notification(listener.recv(Duration::from_secs(5)).unwrap()).1,
                number.to_string()
            );
        }
    }

    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn a_queue_of_no_events_is_a_usage_error() {
        let fixture = support::postgres();
        let events = channel(&fixture, "events");
        let database = open_with_queue(&fixture, 0);
        let refused = database.listen(&[&events]).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
    }
}
