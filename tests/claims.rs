//! Claims: ready rows taken by one claimer at a time, on both databases.

#![cfg(any(feature = "sqlite", feature = "testing"))]

mod support;

use std::collections::BTreeSet;
use std::time::Duration;

use coqui_sql::{Claims, Database, Error, ErrorKind, Row, Schema, Text, Value};

const TTL: Duration = Duration::from_secs(60);

fn claims() -> Claims {
    Claims::new("jobs")
        .key("id")
        .holder("claimed_by")
        .until("claimed_until")
        .ready("ready = 1")
        .order("id")
        .set("attempts = attempts + 1")
        .returning(&["id", "attempts"])
}

fn schema() -> Schema {
    Schema::builder("test_schema", 1)
        .objects(Text::new().shared(
            "CREATE TABLE IF NOT EXISTS test_schema (version INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS jobs (
                 id INTEGER PRIMARY KEY,
                 ready INTEGER NOT NULL,
                 attempts INTEGER NOT NULL DEFAULT 0,
                 needs TEXT,
                 claimed_by TEXT,
                 claimed_until DOUBLE PRECISION
             );",
        ))
        .build()
        .expect("the jobs schema parses")
}

fn open(fixture: &support::Fixture) -> Database {
    Database::builder(fixture.location.clone())
        .schema(schema())
        .open()
        .expect("the database opens")
}

/// `count` rows with ids from `first`, each `ready` or not.
fn add_jobs(database: &Database, first: i64, count: i64, ready: bool) {
    database
        .write(|tx| {
            for id in first..first + count {
                tx.execute(
                    "INSERT INTO jobs (id, ready) VALUES ($1, $2)",
                    &[Value::Int(id), Value::Int(i64::from(ready))],
                )?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
}

fn ids(rows: &[Row]) -> Vec<i64> {
    rows.iter().map(|row| row.int(0).unwrap()).collect()
}

fn claim(database: &Database, holder: &str, limit: usize) -> Vec<Row> {
    database
        .write(|tx| claims().claim(tx, holder, TTL, limit))
        .unwrap()
}

/// Claims batches of 5 until none is left; the ids taken.
fn drain(database: &Database, holder: &str) -> Vec<i64> {
    let mut mine = Vec::new();
    loop {
        let rows = claim(database, holder, 5);
        if rows.is_empty() {
            return mine;
        }
        assert!(rows.len() <= 5);
        mine.extend(ids(&rows));
    }
}

on_each_dialect!(two_claimers_take_every_row_exactly_once, |fixture| {
    let first = open(&fixture);
    let second = open(&fixture);
    add_jobs(&first, 1, 50, true);
    let taken = std::thread::scope(|scope| {
        let a = scope.spawn(|| drain(&first, "a"));
        let b = scope.spawn(|| drain(&second, "b"));
        let mut all = a.join().unwrap();
        all.extend(b.join().unwrap());
        all
    });
    assert_eq!(taken.len(), 50, "no row is taken twice: {taken:?}");
    assert_eq!(
        taken.iter().copied().collect::<BTreeSet<_>>(),
        (1..=50).collect::<BTreeSet<_>>(),
        "every row is taken"
    );
});

on_each_dialect!(a_row_that_is_not_ready_is_never_taken, |fixture| {
    let database = open(&fixture);
    add_jobs(&database, 1, 10, false);
    add_jobs(&database, 11, 10, true);
    let taken = ids(&claim(&database, "a", 100));
    assert_eq!(
        taken.iter().copied().collect::<BTreeSet<_>>(),
        (11..=20).collect::<BTreeSet<_>>()
    );
    assert!(claim(&database, "b", 100).is_empty(), "nothing is left");
});

on_each_dialect!(
    a_lapsed_claim_is_taken_again_and_its_set_clause_runs,
    |fixture| {
        let database = open(&fixture);
        add_jobs(&database, 1, 2, true);
        database
            .write(|tx| {
                tx.execute(
                    "UPDATE jobs SET claimed_by = 'gone', claimed_until = 1.0 WHERE id = 1",
                    &[],
                )?;
                tx.execute(
                "UPDATE jobs SET claimed_by = 'alive', claimed_until = 9999999999.0 WHERE id = 2",
                &[],
            )
            })
            .unwrap();
        let rows = claim(&database, "new", 10);
        assert_eq!(ids(&rows), vec![1], "a live claim is left alone");
        assert_eq!(
            rows[0].int(1).unwrap(),
            1,
            "the set clause ran: attempts is 1"
        );
        let holder = database
            .read_one("SELECT claimed_by FROM jobs WHERE id = 1", &[])
            .unwrap()[0]
            .text(0)
            .unwrap();
        assert_eq!(holder, "new");
    }
);

on_each_dialect!(renewing_and_releasing_belong_to_the_holder, |fixture| {
    let database = open(&fixture);
    add_jobs(&database, 1, 4, true);
    let mine = ids(&claim(&database, "a", 2));
    assert_eq!(mine.len(), 2);
    let keys: Vec<Value> = mine.iter().copied().map(Value::Int).collect();
    let until = |id: i64| {
        database
            .read_one(
                "SELECT claimed_until FROM jobs WHERE id = $1",
                &[Value::Int(id)],
            )
            .unwrap()[0]
            .real(0)
            .unwrap()
    };
    let before = until(mine[0]);
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(
        database
            .write(|tx| claims().renew(tx, "a", &keys, Duration::from_secs(600)))
            .unwrap(),
        2
    );
    assert!(until(mine[0]) > before + 100.0);
    assert_eq!(
        database
            .write(|tx| claims().renew(tx, "b", &keys, TTL))
            .unwrap(),
        0,
        "another holder renews nothing"
    );
    assert_eq!(
        database
            .write(|tx| claims().release(tx, "b", &keys))
            .unwrap(),
        0
    );
    assert_eq!(
        database
            .write(|tx| claims().release(tx, "a", &keys))
            .unwrap(),
        2
    );
    assert_eq!(
        database.write(|tx| claims().release(tx, "a", &[])).unwrap(),
        0,
        "no keys, nothing to do"
    );
    let again = ids(&claim(&database, "b", 100));
    assert_eq!(again.len(), 4, "released rows are claimable again");
});

on_each_dialect!(a_claim_in_a_read_transaction_is_a_usage_error, |fixture| {
    let database = open(&fixture);
    add_jobs(&database, 1, 2, true);
    for failure in [
        database
            .read(|tx| claims().claim(tx, "a", TTL, 1))
            .map(|_| ())
            .unwrap_err(),
        database
            .read(|tx| claims().renew(tx, "a", &[Value::Int(1)], TTL))
            .map(|_| ())
            .unwrap_err(),
        database
            .read(|tx| claims().release(tx, "a", &[Value::Int(1)]))
            .map(|_| ())
            .unwrap_err(),
    ] {
        assert_eq!(failure.kind(), ErrorKind::Usage, "{failure}");
    }
    assert_eq!(
        database
            .read_one(
                "SELECT count(*) FROM jobs WHERE claimed_by IS NOT NULL",
                &[]
            )
            .unwrap()[0]
            .int(0)
            .unwrap(),
        0
    );
});

on_each_dialect!(
    names_that_are_not_identifiers_are_refused_before_any_sql_runs,
    |fixture| {
        let database = open(&fixture);
        add_jobs(&database, 1, 1, true);
        let bad = [
            Claims::new("jobs; DROP TABLE jobs"),
            claims().key("id) OR (1=1"),
            claims().holder("claimed by"),
            claims().until("until\""),
            claims().returning(&["id", "x, y"]),
        ];
        for each in bad {
            let refused = database
                .write(|tx| each.claim(tx, "a", TTL, 5))
                .unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
        }
        assert_eq!(
            database.read_one("SELECT count(*) FROM jobs", &[]).unwrap()[0]
                .int(0)
                .unwrap(),
            1
        );
    }
);

#[cfg(feature = "testing")]
#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
fn a_second_claimer_skips_rows_another_transaction_holds_without_waiting() {
    use std::sync::Barrier;
    use std::time::Instant;

    let fixture = support::postgres();
    let first = open(&fixture);
    let second = Database::builder(fixture.location.clone())
        .schema(schema())
        .lock_timeout(Duration::from_secs(5))
        .open()
        .unwrap();
    add_jobs(&first, 1, 20, true);
    let held = Barrier::new(2);
    let (mine, theirs, waited) = std::thread::scope(|scope| {
        let holder = scope.spawn(|| {
            first
                .write(|tx| {
                    let rows = claims().claim(tx, "a", TTL, 5)?;
                    held.wait();
                    // The transaction stays open, its rows locked, until the other has claimed.
                    held.wait();
                    Ok::<_, Error>(ids(&rows))
                })
                .unwrap()
        });
        held.wait();
        let started = Instant::now();
        let outcome: Result<Vec<Row>, Error> = second.write(|tx| claims().claim(tx, "b", TTL, 5));
        let waited = started.elapsed();
        held.wait();
        let mine = holder.join().unwrap();
        (mine, ids(&outcome.expect("the second claim")), waited)
    });
    assert_eq!(theirs.len(), 5);
    assert!(
        mine.iter().all(|id| !theirs.contains(id)),
        "the rows are other rows: {mine:?} {theirs:?}"
    );
    assert!(
        waited < Duration::from_secs(1),
        "the second claim waited {waited:?} for locks it should have skipped"
    );
}

/// Sets what each job in `ids` needs.
fn need(database: &Database, ids: &[i64], needs: &str) {
    database
        .write(|tx| {
            for id in ids {
                tx.execute(
                    "UPDATE jobs SET needs = $1 WHERE id = $2",
                    &[Value::from(needs), Value::Int(*id)],
                )?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
}

on_each_dialect!(
    a_ready_condition_takes_parameters_after_the_claims_own,
    |fixture| {
        let database = open(&fixture);
        add_jobs(&database, 1, 6, true);
        need(&database, &[1, 2], "gpu");
        need(&database, &[3], "tape");
        need(&database, &[4], "it's a trap'); DROP TABLE jobs; --");
        // Rows 5 and 6 need nothing. The node offers `gpu` and a name that would break the SQL
        // if it were pasted into it.
        let ready = claims().ready("ready = 1 AND (needs IS NULL OR needs IN ($5, $6))");
        let offered = [
            Value::from("gpu"),
            Value::from("it's a trap'); DROP TABLE jobs; --"),
        ];
        let rows = database
            .write(|tx| ready.claim_with(tx, "a", TTL, 100, &offered))
            .unwrap();
        assert_eq!(
            ids(&rows).into_iter().collect::<BTreeSet<_>>(),
            [1, 2, 4, 5, 6].into_iter().collect::<BTreeSet<_>>(),
            "the row that needs `tape` is not taken, the one that needs the odd name is"
        );
        assert_eq!(
            database.read_one("SELECT count(*) FROM jobs", &[]).unwrap()[0]
                .int(0)
                .unwrap(),
            6,
            "the table is still there"
        );
        let rest = database
            .write(|tx| ready.claim_with(tx, "b", TTL, 100, &[Value::from("tape"), Value::Null]))
            .unwrap();
        assert_eq!(ids(&rest), vec![3]);
    }
);

on_each_dialect!(an_order_and_a_set_clause_take_parameters_too, |fixture| {
    let database = open(&fixture);
    add_jobs(&database, 1, 3, true);
    let by_distance = claims()
        .order("abs(id - $5), id")
        .set("needs = $6")
        .returning(&["id", "needs"]);
    let rows = database
        .write(|tx| by_distance.claim_with(tx, "a", TTL, 2, &[Value::Int(3), Value::from("seen")]))
        .unwrap();
    // The two nearest to 3 are taken (RETURNING has no order of its own), and 1 is left.
    assert_eq!(
        ids(&rows).into_iter().collect::<BTreeSet<_>>(),
        [2, 3].into_iter().collect::<BTreeSet<_>>()
    );
    assert!(rows.iter().all(|row| row.text(1).unwrap() == "seen"));
});

on_each_dialect!(claim_is_claim_with_no_parameters, |fixture| {
    let database = open(&fixture);
    add_jobs(&database, 1, 3, true);
    let rows = database
        .write(|tx| claims().claim_with(tx, "a", TTL, 2, &[]))
        .unwrap();
    assert_eq!(ids(&rows), vec![1, 2]);
});

on_each_dialect!(
    holds_is_true_only_for_a_live_claim_of_that_holder,
    |fixture| {
        let database = open(&fixture);
        add_jobs(&database, 1, 3, true);
        let holds =
            |holder: &str, id: i64| database.read(|tx| claims().holds(tx, holder, id)).unwrap();
        assert!(!holds("a", 1), "nothing is claimed yet");
        let mine = ids(&claim(&database, "a", 1));
        assert_eq!(mine, vec![1]);
        assert!(holds("a", 1));
        assert!(!holds("b", 1), "another holder does not hold it");
        assert!(!holds("a", 2), "a row that was not claimed is not held");
        assert!(!holds("a", 99), "a row that is not there is not held");
        // The claim lapses on the database's clock, whatever this process's.
        database
            .write(|tx| {
                claims().claim(tx, "short", Duration::from_millis(400), 1)?;
                Ok::<_, Error>(())
            })
            .unwrap();
        assert!(holds("short", 2));
        std::thread::sleep(Duration::from_millis(900));
        assert!(!holds("short", 2), "a lapsed claim is not held");
        assert!(holds("a", 1), "a claim of a long ttl still is");
        database
            .write(|tx| claims().release(tx, "a", &[Value::Int(1)]))
            .unwrap();
        assert!(!holds("a", 1), "a released claim is not held");
    }
);

on_each_dialect!(holds_needs_a_holder_and_works_in_a_read, |fixture| {
    let database = open(&fixture);
    add_jobs(&database, 1, 1, true);
    let refused = database.read(|tx| claims().holds(tx, "", 1)).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
    let bad = database
        .read(|tx| Claims::new("jobs; DROP TABLE jobs").holds(tx, "a", 1))
        .unwrap_err();
    assert_eq!(bad.kind(), ErrorKind::Usage, "{bad}");
});

on_each_dialect!(
    renew_revives_a_lapsed_claim_nobody_took_and_holds_says_so,
    |fixture| {
        let database = open(&fixture);
        add_jobs(&database, 1, 2, true);
        database
            .write(|tx| claims().claim(tx, "a", Duration::from_millis(300), 1))
            .unwrap();
        std::thread::sleep(Duration::from_millis(800));
        let holds = |holder: &str| database.read(|tx| claims().holds(tx, holder, 1)).unwrap();
        assert!(!holds("a"), "the claim lapsed");
        // Nobody took it, so the old holder's renew puts it back: renew checks the holder only.
        let renewed = database
            .write(|tx| claims().renew(tx, "a", &[Value::Int(1)], TTL))
            .unwrap();
        assert_eq!(renewed, 1);
        assert!(holds("a"), "the lapsed claim is live again");
        // Once another holder has taken the row, it is theirs: renew is 0 and holds is false.
        database
            .write(|tx| {
                tx.execute("UPDATE jobs SET claimed_until = 1.0 WHERE id = 1", &[])?;
                claims().claim(tx, "b", TTL, 1)
            })
            .unwrap();
        assert!(!holds("a"));
        assert!(holds("b"));
        assert_eq!(
            database
                .write(|tx| claims().renew(tx, "a", &[Value::Int(1)], TTL))
                .unwrap(),
            0
        );
    }
);
