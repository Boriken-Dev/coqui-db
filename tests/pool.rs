//! The pool: how many connections run at once, and what a caller waits for.

#![cfg(any(feature = "sqlite", feature = "testing"))]

mod support;

use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use coqui_sql::{Database, Error, ErrorKind};

on_each_dialect!(
    a_checkout_that_waits_past_its_limit_is_timed_out,
    |fixture| {
        let database = Database::builder(fixture.location.clone())
            .schema(support::items_schema())
            .checkout_timeout(Duration::from_millis(100))
            .open()
            .unwrap();
        let held = Arc::new(Barrier::new(2));
        std::thread::scope(|scope| {
            let holder = scope.spawn(|| {
                database
                    .read(|_| {
                        held.wait();
                        held.wait();
                        Ok::<_, Error>(())
                    })
                    .unwrap();
            });
            held.wait();
            let started = Instant::now();
            let refused = database.read(|_| Ok::<_, Error>(())).unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::TimedOut, "{refused}");
            assert!(started.elapsed() < Duration::from_secs(2));
            held.wait();
            holder.join().unwrap();
        });
        database.read(|_| Ok::<_, Error>(())).unwrap();
    }
);

on_each_dialect!(
    a_checkout_with_no_limit_waits_until_a_connection_is_free,
    |fixture| {
        let database = support::open(&fixture);
        let started = Instant::now();
        std::thread::scope(|scope| {
            let holder = scope.spawn(|| {
                database
                    .read(|_| {
                        std::thread::sleep(Duration::from_millis(300));
                        Ok::<_, Error>(())
                    })
                    .unwrap();
            });
            std::thread::sleep(Duration::from_millis(50));
            database.read(|_| Ok::<_, Error>(())).unwrap();
            holder.join().unwrap();
        });
        assert!(started.elapsed() >= Duration::from_millis(300));
    }
);

#[cfg(feature = "testing")]
#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
fn two_slots_run_two_reads_at_once() {
    let fixture = support::postgres();
    let database = Database::builder(fixture.location.clone())
        .pool_size(2)
        .open()
        .unwrap();
    let started = Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                database
                    .read(|tx| tx.query("SELECT 1 FROM pg_sleep(0.5)", &[]))
                    .unwrap();
            });
        }
    });
    let took = started.elapsed();
    assert!(took >= Duration::from_millis(500), "{took:?}");
    assert!(took < Duration::from_millis(900), "{took:?}");
}

#[cfg(feature = "testing")]
#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
fn one_slot_runs_them_one_after_the_other() {
    let fixture = support::postgres();
    let database = Database::builder(fixture.location.clone()).open().unwrap();
    let started = Instant::now();
    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                database
                    .read(|tx| tx.query("SELECT 1 FROM pg_sleep(0.3)", &[]))
                    .unwrap();
            });
        }
    });
    assert!(started.elapsed() >= Duration::from_millis(600));
}
