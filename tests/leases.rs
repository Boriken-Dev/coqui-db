//! Leases in a database: one holder at a time, on the database's clock, whoever asks.

#![cfg(any(feature = "sqlite", feature = "testing"))]

mod support;

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use coqui_db::{Database, Error, ErrorKind, Leases, Schema, Text};

fn leases() -> Leases {
    Leases::new("leases").expect("a table name")
}

fn schema() -> Schema {
    Schema::builder("test_schema", 1)
        .objects(
            Text::new()
                .shared("CREATE TABLE IF NOT EXISTS test_schema (version INTEGER NOT NULL);")
                .and(leases().schema()),
        )
        .build()
        .expect("the leases schema parses")
}

/// A handle of its own on the fixture's database.
fn open(fixture: &support::Fixture) -> Database {
    Database::builder(fixture.location.clone())
        .schema(schema())
        .open()
        .expect("the database opens")
}

fn acquire(
    database: &Database,
    name: &str,
    holder: &str,
    ttl: Duration,
) -> Option<coqui_db::Lease> {
    database
        .write(|tx| leases().acquire(tx, name, holder, ttl))
        .unwrap()
}

on_each_dialect!(
    two_holders_asking_every_third_of_a_ttl_never_both_hold_it,
    |fixture| {
        let ttl = Duration::from_secs(2);
        let first = open(&fixture);
        let second = open(&fixture);
        let watcher = open(&fixture);
        let started = Instant::now();
        let run_for = Duration::from_secs(10);
        let done = AtomicBool::new(false);
        let asking = |database: &Database, holder: &str| {
            let mut answers = Vec::new();
            while started.elapsed() < run_for {
                answers.push(acquire(database, "leader", holder, ttl).map(|lease| lease.term()));
                std::thread::sleep(ttl / 3);
            }
            answers
        };
        let (a, b, seen) = std::thread::scope(|scope| {
            let a = scope.spawn(|| asking(&first, "a"));
            let b = scope.spawn(|| asking(&second, "b"));
            let watching = scope.spawn(|| {
                let mut seen = Vec::new();
                while !done.load(Ordering::Relaxed) {
                    let now = watcher
                        .read(|tx| leases().current(tx, "leader"))
                        .unwrap()
                        .map(|lease| (lease.holder().to_owned(), lease.term()));
                    seen.push(now);
                    std::thread::sleep(Duration::from_millis(50));
                }
                seen
            });
            let a = a.join().unwrap();
            let b = b.join().unwrap();
            done.store(true, Ordering::Relaxed);
            (a, b, watching.join().unwrap())
        });
        let (winner, winner_answers, loser_answers) = if a.iter().all(Option::is_some) {
            ("a", a, b)
        } else {
            ("b", b, a)
        };
        assert!(
            winner_answers.iter().all(Option::is_some),
            "one holder is granted its lease every time it asks: {winner_answers:?}"
        );
        assert!(
            loser_answers.iter().all(Option::is_none),
            "the other is never granted it: {loser_answers:?}"
        );
        assert!(
            winner_answers.iter().all(|term| *term == Some(1)),
            "no one lapsed, so the term never moved"
        );
        let first_held = seen
            .iter()
            .position(Option::is_some)
            .expect("the watcher saw the lease held");
        for each in &seen[first_held..] {
            assert_eq!(
                each.as_ref(),
                Some(&(winner.to_owned(), 1)),
                "exactly one holder holds the lease at every read"
            );
        }
    }
);

on_each_dialect!(
    a_lease_is_judged_at_its_transaction_instant_and_lapses_ttl_after_it,
    |fixture| {
        let database = open(&fixture);
        let ttl = Duration::from_millis(200);
        let (taken, judged) = database
            .write(|tx| {
                let taken = leases().acquire(tx, "leader", "a", ttl)?;
                std::thread::sleep(ttl * 2);
                Ok::<_, Error>((taken, leases().current(tx, "leader")?))
            })
            .unwrap();
        let taken = taken.expect("a free lease is taken");
        assert_eq!(
            judged.as_ref(),
            Some(&taken),
            "within its transaction the lease is judged at one instant, so still live"
        );
        // It was written to lapse ttl after that instant, not after the commit.
        assert_eq!(
            database.read(|tx| leases().current(tx, "leader")).unwrap(),
            None
        );
        let next = acquire(&database, "leader", "b", ttl).expect("a lapsed lease is taken");
        assert_eq!((next.holder(), next.term()), ("b", 2));
    }
);

on_each_dialect!(
    when_the_holder_stops_the_other_takes_the_lease_within_a_ttl_with_the_next_term,
    |fixture| {
        let ttl = Duration::from_secs(1);
        let first = open(&fixture);
        let second = open(&fixture);
        let held = acquire(&first, "leader", "a", ttl).unwrap();
        let from = Instant::now();
        assert_eq!(held.term(), 1);
        assert!(acquire(&second, "leader", "b", ttl).is_none());
        let taken = loop {
            if let Some(lease) = acquire(&second, "leader", "b", ttl) {
                break lease;
            }
            assert!(
                from.elapsed() < ttl + Duration::from_secs(2),
                "the lease was not taken within a ttl"
            );
            std::thread::sleep(Duration::from_millis(100));
        };
        let waited = from.elapsed();
        assert!(
            waited >= ttl - Duration::from_millis(500),
            "taken after {waited:?}, before the first holder's lease lapsed"
        );
        assert_eq!((taken.holder(), taken.term()), ("b", 2));
        assert!(
            acquire(&first, "leader", "a", ttl).is_none(),
            "the first holder, back, finds another holding it"
        );
    }
);

on_each_dialect!(
    releasing_lets_the_next_holder_in_at_once_with_the_next_term,
    |fixture| {
        let ttl = Duration::from_secs(60);
        let first = open(&fixture);
        let second = open(&fixture);
        assert_eq!(acquire(&first, "leader", "a", ttl).unwrap().term(), 1);
        assert!(acquire(&second, "leader", "b", ttl).is_none());
        assert!(
            !first
                .write(|tx| leases().release(tx, "leader", "b"))
                .unwrap(),
            "only the holder releases"
        );
        assert!(
            first
                .write(|tx| leases().release(tx, "leader", "a"))
                .unwrap()
        );
        assert!(
            first
                .read(|tx| leases().current(tx, "leader"))
                .unwrap()
                .is_none(),
            "a released lease is held by no one"
        );
        let taken = acquire(&second, "leader", "b", ttl).expect("the lease is free at once");
        assert_eq!((taken.holder(), taken.term()), ("b", 2));
        assert!(
            !first
                .write(|tx| leases().release(tx, "leader", "a"))
                .unwrap(),
            "the old holder has nothing to release"
        );
        // The same holder, back after releasing, is a new term too.
        first
            .write(|tx| leases().release(tx, "leader", "b"))
            .unwrap();
        assert_eq!(acquire(&first, "leader", "b", ttl).unwrap().term(), 3);
    }
);

on_each_dialect!(renewing_keeps_the_term_and_moves_the_expiry, |fixture| {
    let ttl = Duration::from_secs(30);
    let database = open(&fixture);
    let first = acquire(&database, "leader", "a", ttl).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let renewed = acquire(&database, "leader", "a", ttl).unwrap();
    assert_eq!(renewed.term(), first.term());
    assert!(renewed.expires() > first.expires());
    let current = database
        .read(|tx| leases().current(tx, "leader"))
        .unwrap()
        .expect("held");
    assert_eq!(current, renewed);
    // A lease is per name.
    assert_eq!(acquire(&database, "other", "b", ttl).unwrap().term(), 1);
});

on_each_dialect!(
    a_lease_is_taken_and_released_only_in_a_write_transaction,
    |fixture| {
        let database = open(&fixture);
        let ttl = Duration::from_secs(5);
        let read = database
            .read(|tx| leases().acquire(tx, "leader", "a", ttl))
            .unwrap_err();
        assert_eq!(read.kind(), ErrorKind::Usage, "{read}");
        let read = database
            .read_lone(|tx| leases().release(tx, "leader", "a"))
            .unwrap_err();
        assert_eq!(read.kind(), ErrorKind::Usage, "{read}");
        for (name, holder, ttl) in [
            ("leader", "", ttl),
            ("", "a", ttl),
            ("leader", "a", Duration::ZERO),
        ] {
            let refused = database
                .write(|tx| leases().acquire(tx, name, holder, ttl))
                .unwrap_err();
            assert_eq!(
                refused.kind(),
                ErrorKind::Usage,
                "{name:?} {holder:?} {ttl:?}"
            );
        }
    }
);

#[test]
fn a_table_name_that_is_not_an_identifier_is_refused() {
    for name in ["", "a b", "x; DROP TABLE y", "1leases", "a-b", "leases\""] {
        let refused: Error = Leases::new(name).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Usage, "{name:?}");
    }
    assert!(Leases::new("_ok_1").is_ok());
}
