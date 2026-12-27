//! Claims and leases on records: a holder and an end in the columns of a record, caps per group
//! and per set of groups, racing claimers in processes of their own, a claimer that dies holding,
//! and takers of one lapsed claim.
//!
//! A process is this test binary run again for the one test [`a_process_of_these_tests`], told by
//! environment variables what to do.

#![cfg(all(feature = "records", any(feature = "sqlite", feature = "testing")))]

mod support;

use core::time::Duration;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

use coqui_db::records::{
    Cap, Claims, Expr, Filter, LeaseRecord, Leases, Order, REVISION, RecordSchema, RecordTx, Store,
    Table,
};
use coqui_db::{ErrorKind, Settings, Value};
use guatiao::Timestamp;
use support::Fixture;

const LOCATION: &str = "COQUI_DB_TEST_CLAIMS_LOCATION";
const DO: &str = "COQUI_DB_TEST_CLAIMS_DO";
const GATE: &str = "COQUI_DB_TEST_CLAIMS_GATE";
const NATIVE: &str = "COQUI_DB_TEST_CLAIMS_NATIVE";

#[derive(guatiao::ToValue, guatiao::FromValue, guatiao::Schema, Debug, Clone, PartialEq)]
struct Job {
    id: i64,
    queue: String,
    state: String,
    priority: i64,
    attempts: i64,
    op: Option<String>,
    waiting: bool,
    holder: Option<String>,
    until: Option<Timestamp>,
}

fn job(id: i64, queue: &str) -> Job {
    Job {
        id,
        queue: queue.to_owned(),
        state: "queued".to_owned(),
        priority: 0,
        attempts: 0,
        op: None,
        waiting: false,
        holder: None,
        until: None,
    }
}

fn table(native: bool) -> Table<Job> {
    let jobs = Table::new::<Job>(if native { "jobs_stamp" } else { "jobs_spec" })
        .key(&["id"])
        .index(&["queue"]);
    if native {
        jobs.native_timestamp("until")
    } else {
        jobs
    }
}

fn leases(native: bool) -> Leases {
    Leases::new(if native {
        "leases_stamp"
    } else {
        "leases_spec"
    })
    .unwrap()
}

fn schema(native: bool, hold: bool) -> RecordSchema {
    let mut builder = RecordSchema::builder(
        if native {
            "claims_stamp"
        } else {
            "claims_spec"
        },
        1,
    )
    .table(&table(native))
    .table(leases(native).table());
    if hold {
        builder = builder.require_hold();
    }
    builder.build().unwrap()
}

fn claims(native: bool) -> Claims<Job> {
    Claims::new(&table(native), "holder", "until")
        .unwrap()
        .ready(Filter::eq("state", "queued"))
        .order(Order::asc("priority"))
        .set(&[
            ("state", Expr::value("running")),
            ("attempts", Expr::column("attempts").add(Expr::value(1))),
        ])
        .on_release(&[("state", Expr::value("queued"))])
        .on_take_over(&[("op", Expr::value("taken over"))])
}

fn open(fixture: &Fixture, native: bool) -> Store {
    Store::open(
        fixture.location.clone(),
        &schema(native, false),
        Settings::default(),
    )
    .unwrap()
}

fn seed(store: &Store, native: bool, rows: &[Job]) {
    store
        .write(|tx| {
            for row in rows {
                tx.insert(&table(native), row)?;
            }
            Ok::<_, coqui_db::Error>(())
        })
        .unwrap();
}

fn ids(taken: &coqui_db::records::Claimed<Job>) -> Vec<i64> {
    taken.rows.iter().map(|stored| stored.row.id).collect()
}

fn key(id: i64) -> [Value; 1] {
    [Value::from(id)]
}

const TTL: Duration = Duration::from_secs(30);

/// Claims `limit` rows for `holder` in a write of its own.
fn claim(
    store: &Store,
    native: bool,
    holder: &str,
    ttl: Duration,
    limit: usize,
) -> coqui_db::records::Claimed<Job> {
    let claims = claims(native);
    store
        .write(|tx| claims.claim(tx, holder, ttl, limit))
        .unwrap()
}

// ---------------------------------------------------------------------------------------------
// One process, one row at a time.

fn a_group_cap_takes_what_is_left_and_no_more(fixture: &Fixture, native: bool) {
    let store = open(fixture, native);
    let rows: Vec<Job> = (1..=5)
        .map(|id| job(id, "a"))
        .chain((6..=8).map(|id| job(id, "b")))
        .collect();
    seed(&store, native, &rows);
    let capped = claims(native).group("queue", 2).explaining();
    let first = store.write(|tx| capped.claim(tx, "one", TTL, 5)).unwrap();
    // Two of queue a, two of queue b, in the claim's order (priority, then key).
    assert_eq!(ids(&first), [1, 2, 6, 7]);
    for stored in &first.rows {
        assert_eq!(stored.row.state, "running");
        assert_eq!(stored.row.attempts, 1);
        assert_eq!(stored.row.holder.as_deref(), Some("one"));
        assert!(stored.row.until.is_some());
    }
    // The second claimer finds both groups full.
    let second = store.write(|tx| capped.claim(tx, "two", TTL, 5)).unwrap();
    assert!(second.rows.is_empty());
    assert_eq!(second.left, 4, "rows kept by the cap: 3 of a, 1 of b");
    // Each claim was one write of the table: its revision was stamped and its counter moved once.
    let (live, counter) = store
        .read(|tx| {
            Ok::<_, coqui_db::Error>((
                capped.live(tx, &Filter::all())?,
                tx.counter(&table(native))?,
            ))
        })
        .unwrap();
    assert_eq!(live, 4);
    assert_eq!(
        counter, 2,
        "the seed and the claim; the empty claim moved nothing"
    );
    assert!(first.rows.iter().all(|stored| stored.revision == 2));
}

fn a_full_group_does_not_use_up_the_rows_asked_for(fixture: &Fixture, native: bool) {
    let store = open(fixture, native);
    let mut rows: Vec<Job> = (1..=3).map(|id| job(id, "a")).collect();
    rows.push(job(4, "b"));
    // No operation: a row that belongs to no group is capped by nothing.
    rows.extend((5..=7).map(|id| job(id, "c")));
    seed(&store, native, &rows);
    let capped = claims(native).group("queue", 2);
    assert_eq!(
        ids(&store.write(|tx| capped.claim(tx, "one", TTL, 2)).unwrap()),
        [1, 2]
    );
    // Queue a is full; the next row in the order is 3, which the cap keeps back, and the one
    // asked for is 4.
    let next = store.write(|tx| capped.claim(tx, "two", TTL, 1)).unwrap();
    assert_eq!(ids(&next), [4]);
    let by_operation = claims(native).group("op", 1);
    let free = store
        .write(|tx| by_operation.claim(tx, "three", TTL, 5))
        .unwrap();
    assert_eq!(
        ids(&free),
        [3, 5, 6, 7],
        "rows with no operation have no cap"
    );
}

fn a_lapsed_claim_frees_its_slot_at_the_database_clock(fixture: &Fixture, native: bool) {
    let store = open(fixture, native);
    seed(
        &store,
        native,
        &(1..=6).map(|id| job(id, "a")).collect::<Vec<_>>(),
    );
    let capped = claims(native).group("queue", 2);
    let short = Duration::from_secs(1);
    let first = store.write(|tx| capped.claim(tx, "one", short, 2)).unwrap();
    assert_eq!(ids(&first), [1, 2]);
    let full = store.write(|tx| capped.claim(tx, "two", TTL, 2)).unwrap();
    assert!(full.rows.is_empty(), "the slots are held until the end");
    std::thread::sleep(Duration::from_millis(1400));
    let freed = store.write(|tx| capped.claim(tx, "two", TTL, 5)).unwrap();
    // Rows 1 and 2 are running (not ready), their claims lapsed: 3 and 4 take the two slots.
    assert_eq!(ids(&freed), [3, 4]);
}

fn a_total_cap_spans_a_set_of_groups_and_names_the_first_full_one(fixture: &Fixture, native: bool) {
    let store = open(fixture, native);
    // Operations: r (root), r1 and r2 under it, r1a under r1.
    let mut rows = Vec::new();
    for (id, op) in [
        (1, "r1a"),
        (2, "r1"),
        (3, "r1"),
        (4, "r2"),
        (5, "r2"),
        (6, "r1a"),
    ] {
        let mut row = job(id, "q");
        row.op = Some(op.to_owned());
        rows.push(row);
    }
    // Job 6 waits for a person: it holds a claim that counts for nothing.
    rows[5].waiting = true;
    seed(&store, native, &rows);
    let claims = claims(native).explaining();
    let caps = |under: &[&str], max: u64, label: &str| {
        Cap::total(label, max, Filter::in_list("op", under.iter().copied()))
            .except(Filter::eq("waiting", true))
    };
    // The caps of a brief of r1: nearest first.
    let of_r1 = [
        caps(&["r1", "r1a"], 1, "r1"),
        caps(&["r", "r1", "r1a", "r2"], 2, "r"),
    ];
    let of_r2 = [
        caps(&["r2"], 5, "r2"),
        caps(&["r", "r1", "r1a", "r2"], 2, "r"),
    ];
    let take = |tx: &mut RecordTx<'_>, id: i64, caps: &[Cap]| {
        claims.claim_keys(tx, "station", TTL, &[&key(id)], caps)
    };
    // A waiting job's claim takes no place, whatever it is.
    let waiting = store.write(|tx| take(tx, 6, &of_r1)).unwrap();
    assert_eq!(ids(&waiting), [6]);
    let first = store.write(|tx| take(tx, 1, &of_r1)).unwrap();
    assert_eq!(ids(&first), [1], "the waiting claim did not count");
    // r1 is full now; the second brief of r1 is refused, and r1 is the cap named.
    let refused = store.write(|tx| take(tx, 2, &of_r1)).unwrap();
    assert!(refused.rows.is_empty());
    assert_eq!(refused.left, 1);
    assert_eq!(refused.full.len(), 1);
    assert_eq!(refused.full[0].cap, "r1");
    assert_eq!((refused.full[0].max, refused.full[0].live), (1, 1));
    // r2 still has room under the root: one more, then the root (2) is full and named.
    let second = store.write(|tx| take(tx, 4, &of_r2)).unwrap();
    assert_eq!(ids(&second), [4]);
    let refused = store.write(|tx| take(tx, 5, &of_r2)).unwrap();
    assert!(refused.rows.is_empty());
    assert_eq!(refused.full.len(), 1);
    assert_eq!(refused.full[0].cap, "r");
    assert_eq!((refused.full[0].max, refused.full[0].live), (2, 2));
    // Nothing queued under the keys: a key that names no claimable row takes nothing and says
    // nothing is left.
    let none = store.write(|tx| take(tx, 99, &of_r2)).unwrap();
    assert!(none.rows.is_empty());
    assert_eq!(none.left, 0);
}

fn claim_keys_takes_only_ready_rows_that_are_not_live(fixture: &Fixture, native: bool) {
    let store = open(fixture, native);
    seed(
        &store,
        native,
        &(1..=3).map(|id| job(id, "a")).collect::<Vec<_>>(),
    );
    let claims = claims(native);
    let both = store
        .write(|tx| claims.claim_keys(tx, "one", TTL, &[&key(3), &key(1)], &[]))
        .unwrap();
    assert_eq!(ids(&both), [1, 3], "in the claim's order");
    // Held, and so not claimable, whoever asks.
    let again = store
        .write(|tx| claims.claim_keys(tx, "two", TTL, &[&key(1), &key(2)], &[]))
        .unwrap();
    assert_eq!(ids(&again), [2]);
    let wrong = store.write(|tx| claims.claim_keys(tx, "two", TTL, &[&[]], &[]));
    assert_eq!(wrong.unwrap_err().kind(), ErrorKind::Usage);
}

fn renew_release_and_holds_go_by_the_holder(fixture: &Fixture, native: bool) {
    let store = open(fixture, native);
    seed(
        &store,
        native,
        &(1..=3).map(|id| job(id, "a")).collect::<Vec<_>>(),
    );
    let claims = claims(native);
    let short = Duration::from_millis(1200);
    store.write(|tx| claims.claim(tx, "one", short, 2)).unwrap();
    store
        .read(|tx| {
            assert!(claims.holds(tx, "one", &key(1))?);
            assert!(!claims.holds(tx, "two", &key(1))?);
            assert!(!claims.holds(tx, "one", &key(3))?);
            Ok::<_, coqui_db::Error>(())
        })
        .unwrap();
    // Another holder moves nothing; the holder moves both.
    let (other, mine) = store
        .write(|tx| {
            Ok::<_, coqui_db::Error>((
                claims.renew(tx, "two", &[&key(1), &key(2)], TTL)?,
                claims.renew(tx, "one", &[&key(1), &key(2), &key(3)], TTL)?,
            ))
        })
        .unwrap();
    assert_eq!((other, mine), (0, 2));
    // Released: holder and end empty, and on_release's column set; another may claim it.
    let released = store
        .write(|tx| claims.release(tx, "one", &[&key(1), &key(3)]))
        .unwrap();
    assert_eq!(released, 1);
    let row = store
        .read(|tx| tx.get(&table(native), &key(1)))
        .unwrap()
        .unwrap()
        .row;
    assert_eq!(
        (row.holder, row.until, row.state.as_str()),
        (None, None, "queued")
    );
    let taken = store.write(|tx| claims.claim(tx, "two", TTL, 5)).unwrap();
    assert_eq!(ids(&taken), [1, 3]);
}

fn a_renew_revives_a_lapsed_claim_nobody_took_and_holds_says_it_lapsed(
    fixture: &Fixture,
    native: bool,
) {
    let store = open(fixture, native);
    seed(&store, native, &[job(1, "a")]);
    let claims = claims(native);
    store
        .write(|tx| claims.claim(tx, "one", Duration::from_secs(1), 1))
        .unwrap();
    std::thread::sleep(Duration::from_millis(1400));
    store
        .read(|tx| {
            assert!(!claims.holds(tx, "one", &key(1))?, "lapsed");
            Ok::<_, coqui_db::Error>(())
        })
        .unwrap();
    let renewed = store
        .write(|tx| claims.renew(tx, "one", &[&key(1)], TTL))
        .unwrap();
    assert_eq!(renewed, 1, "renew checks the holder only");
    store
        .read(|tx| {
            assert!(claims.holds(tx, "one", &key(1))?);
            Ok::<_, coqui_db::Error>(())
        })
        .unwrap();
}

fn take_over_needs_the_lapsed_claim_as_read(fixture: &Fixture, native: bool) {
    let store = open(fixture, native);
    seed(&store, native, &[job(1, "a"), job(2, "a")]);
    let claims = claims(native);
    store
        .write(|tx| claims.claim(tx, "dead", Duration::from_secs(1), 2))
        .unwrap();
    let read = |id: i64| {
        let row = store
            .read(|tx| tx.get(&table(native), &key(id)))
            .unwrap()
            .unwrap()
            .row;
        (row.holder.unwrap(), Value::from(row.until.unwrap()))
    };
    let (holder, until) = read(1);
    // Not lapsed yet: nothing is taken.
    let early = store
        .write(|tx| claims.take_over(tx, "heir", &key(1), &holder, until.clone(), TTL))
        .unwrap();
    assert!(!early);
    std::thread::sleep(Duration::from_millis(1400));
    // A renewed claim is not the one that was read.
    store
        .write(|tx| claims.renew(tx, "dead", &[&key(2)], Duration::from_secs(1)))
        .unwrap();
    let (_, until_two) = read(2);
    std::thread::sleep(Duration::from_millis(1400));
    let renewed = store
        .write(|tx| claims.take_over(tx, "heir", &key(2), "dead", until.clone(), TTL))
        .unwrap();
    assert!(!renewed, "another end than the one that was read");
    let wrong_holder = store
        .write(|tx| claims.take_over(tx, "heir", &key(1), "someone", until.clone(), TTL))
        .unwrap();
    assert!(!wrong_holder);
    let taken = store
        .write(|tx| claims.take_over(tx, "heir", &key(1), &holder, until.clone(), TTL))
        .unwrap();
    assert!(taken);
    let row = store
        .read(|tx| tx.get(&table(native), &key(1)))
        .unwrap()
        .unwrap();
    assert_eq!(row.row.holder.as_deref(), Some("heir"));
    assert_eq!(
        row.row.op.as_deref(),
        Some("taken over"),
        "on_take_over ran"
    );
    assert_eq!(row.row.attempts, 1, "a take-over does not claim again");
    // The one that was taken cannot be taken again from the old reading.
    let twice = store
        .write(|tx| claims.take_over(tx, "third", &key(1), &holder, until.clone(), TTL))
        .unwrap();
    assert!(!twice);
    // Row 2 can be taken with its own reading.
    let again = store
        .write(|tx| claims.take_over(tx, "heir", &key(2), "dead", until_two.clone(), TTL))
        .unwrap();
    assert!(again);
}

fn a_claim_obeys_require_hold_and_stamps_the_revision(fixture: &Fixture, native: bool) {
    let store = Store::open(
        fixture.location.clone(),
        &schema(native, true),
        Settings::default(),
    )
    .unwrap();
    store
        .write(|tx| {
            tx.hold(&[&table(native)])?;
            tx.insert(&table(native), &job(1, "a"))?;
            Ok::<_, coqui_db::Error>(())
        })
        .unwrap();
    let claims = claims(native);
    let refused = store.write(|tx| claims.claim(tx, "one", TTL, 1));
    assert_eq!(refused.unwrap_err().kind(), ErrorKind::Usage);
    let taken = store
        .write(|tx| {
            tx.hold(&[&table(native)])?;
            claims.claim(tx, "one", TTL, 1)
        })
        .unwrap();
    assert_eq!(taken.rows.len(), 1);
    // The feed sees it: the row is at the revision after the seed's, and a read in revision
    // order finds it.
    let seen = store
        .read(|tx| {
            tx.find(
                &table(native),
                &Filter::gt(REVISION, 1),
                &Order::asc(REVISION),
                10,
            )
        })
        .unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].row.holder.as_deref(), Some("one"));
    // A read transaction writes nothing.
    let in_read = store.read(|tx| claims.claim(tx, "one", TTL, 1));
    assert_eq!(in_read.unwrap_err().kind(), ErrorKind::Usage);
}

fn a_claim_is_a_few_round_trips_whatever_it_takes(fixture: &Fixture, native: bool) {
    let store = open(fixture, native);
    seed(
        &store,
        native,
        &(1..=20).map(|id| job(id, "a")).collect::<Vec<_>>(),
    );
    let claims = claims(native).group("queue", 100);
    let statements = |work: &dyn Fn(&mut RecordTx<'_>)| {
        let database = store.database().unwrap();
        let before = database.stats().statements;
        store
            .write(|tx| {
                work(tx);
                Ok::<_, coqui_db::Error>(())
            })
            .unwrap();
        database.stats().statements - before
    };
    let one = statements(&|tx| {
        assert_eq!(claims.claim(tx, "one", TTL, 1).unwrap().rows.len(), 1);
    });
    let many = statements(&|tx| {
        assert_eq!(claims.claim(tx, "one", TTL, 10).unwrap().rows.len(), 10);
    });
    let capped = statements(&|tx| {
        let caps = [
            Cap::total("a", 100, Filter::eq("queue", "a")),
            Cap::total("b", 100, Filter::eq("queue", "a")),
            Cap::total("c", 100, Filter::eq("queue", "a")),
        ];
        let taken = claims.claim_within(tx, "one", TTL, 3, &caps).unwrap();
        assert_eq!(taken.rows.len(), 3);
    });
    assert_eq!(one, many, "the same for one row and for ten");
    assert_eq!(one, capped, "the same under any number of caps");
    // The counter, the clock, the claim and the bump: a claim of nothing has no bump to make,
    // and under caps the diagnostic read comes in its place.
    let nothing = statements(&|tx| {
        let limited = Claims::new(&table(native), "holder", "until")
            .unwrap()
            .ready(Filter::eq("state", "never"));
        assert!(limited.claim(tx, "one", TTL, 3).unwrap().rows.is_empty());
    });
    assert_eq!(
        nothing + 1,
        one,
        "a claim of nothing does not bump the counter"
    );
    let nothing_capped = statements(&|tx| {
        let limited = claims.clone().ready(Filter::eq("state", "never"));
        assert!(limited.claim(tx, "one", TTL, 3).unwrap().rows.is_empty());
    });
    assert_eq!(
        nothing_capped, nothing,
        "a short claim says nothing unless asked"
    );
    let explained = statements(&|tx| {
        let limited = claims
            .clone()
            .explaining()
            .ready(Filter::eq("state", "never"));
        assert!(limited.claim(tx, "one", TTL, 3).unwrap().rows.is_empty());
    });
    assert_eq!(explained, one, "and reads once to say why when asked");
}

fn a_cap_may_count_a_lapsed_claim_until_it_is_recovered(fixture: &Fixture, native: bool) {
    let store = open(fixture, native);
    seed(
        &store,
        native,
        &(1..=4).map(|id| job(id, "a")).collect::<Vec<_>>(),
    );
    let claims = claims(native);
    let short = Duration::from_secs(1);
    let counted = claims.clone().cap(Cap::per("queue", 1).counting_lapsed());
    let plain = claims.clone().cap(Cap::per("queue", 1));
    store
        .write(|tx| counted.claim(tx, "one", short, 1))
        .unwrap();
    std::thread::sleep(Duration::from_millis(1400));
    // Lapsed, nobody took it: it still has its place under the cap that counts it...
    let kept = store.write(|tx| counted.claim(tx, "two", TTL, 1)).unwrap();
    assert!(kept.rows.is_empty());
    // ...and none under the cap that counts live claims only.
    let freed = store.write(|tx| plain.claim(tx, "two", TTL, 1)).unwrap();
    assert_eq!(ids(&freed), [2]);
    store
        .write(|tx| claims.release(tx, "two", &[&key(2)]))
        .unwrap();
    // A recovery names the claim it read: a holder that renewed in between keeps it.
    let read = store
        .read(|tx| tx.get(&table(native), &key(1)))
        .unwrap()
        .unwrap()
        .row;
    let seen = Value::from(read.until.unwrap());
    store
        .write(|tx| claims.renew(tx, "one", &[&key(1)], TTL))
        .unwrap();
    let renewed = store
        .write(|tx| claims.release_lapsed(tx, &key(1), "one", seen.clone()))
        .unwrap();
    assert!(!renewed, "the claim was renewed after it was read");
    // Lapse again, read again, recover: queued once more, nobody holds it.
    store
        .write(|tx| claims.renew(tx, "one", &[&key(1)], Duration::from_secs(1)))
        .unwrap();
    std::thread::sleep(Duration::from_millis(1400));
    let read = store
        .read(|tx| tx.get(&table(native), &key(1)))
        .unwrap()
        .unwrap()
        .row;
    let seen = Value::from(read.until.unwrap());
    let wrong = store
        .write(|tx| claims.release_lapsed(tx, &key(1), "someone", seen.clone()))
        .unwrap();
    assert!(!wrong);
    let freed = store
        .write(|tx| claims.release_lapsed(tx, &key(1), "one", seen.clone()))
        .unwrap();
    assert!(freed);
    let row = store
        .read(|tx| tx.get(&table(native), &key(1)))
        .unwrap()
        .unwrap()
        .row;
    assert_eq!((row.holder, row.until), (None, None));
    assert_eq!(row.state, "queued", "on_release ran");
    let again = store
        .write(|tx| claims.release_lapsed(tx, &key(1), "one", seen.clone()))
        .unwrap();
    assert!(!again, "nothing is held now");
}

fn a_cap_exception_counts_rows_whose_column_is_empty(fixture: &Fixture, native: bool) {
    let store = open(fixture, native);
    let mut waiting = job(2, "q");
    waiting.op = Some("waits".to_owned());
    seed(
        &store,
        native,
        &[job(1, "q"), waiting, job(3, "q"), job(4, "q")],
    );
    let claims = claims(native).explaining();
    let cap = || Cap::total("q", 1, Filter::eq("queue", "q")).except(Filter::eq("op", "waits"));
    // A claim of the row that waits takes no place; one whose operation is empty takes one.
    let waits = store
        .write(|tx| claims.claim_keys(tx, "s", TTL, &[&key(2)], &[cap()]))
        .unwrap();
    assert_eq!(ids(&waits), [2]);
    let first = store
        .write(|tx| claims.claim_keys(tx, "s", TTL, &[&key(1)], &[cap()]))
        .unwrap();
    assert_eq!(ids(&first), [1]);
    let refused = store
        .write(|tx| claims.claim_keys(tx, "s", TTL, &[&key(3)], &[cap()]))
        .unwrap();
    assert!(refused.rows.is_empty());
    assert_eq!(refused.full.len(), 1);
    assert_eq!(
        refused.full[0].live, 1,
        "the empty operation counted, the waiting one did not"
    );
}

/// The typed claims and the SQL-fragment ones, on the same rows in the same steps, answer the
/// same ids.
fn the_typed_and_the_sql_claims_answer_the_same_rows(fixture: &Fixture, native: bool) {
    let store = open(fixture, native);
    let database = coqui_db::Database::builder(fixture.location.clone())
        .schema(
            coqui_db::Schema::builder("sql_twin", 1)
                .objects(coqui_db::Text::new().shared(
                    "CREATE TABLE IF NOT EXISTS sql_twin (version INTEGER NOT NULL);
                     CREATE TABLE IF NOT EXISTS sql_jobs (
                         id INTEGER PRIMARY KEY,
                         priority BIGINT NOT NULL,
                         claimed_by TEXT,
                         claimed_until DOUBLE PRECISION
                     );",
                ))
                .build()
                .unwrap(),
        )
        .open()
        .unwrap();
    let priorities = [3, 1, 2, 3, 1, 0, 2, 3, 1, 0];
    let rows: Vec<Job> = priorities
        .iter()
        .enumerate()
        .map(|(at, priority)| {
            let mut row = job(i64::try_from(at).unwrap() + 1, "a");
            row.priority = *priority;
            row
        })
        .collect();
    seed(&store, native, &rows);
    database
        .write(|tx| {
            tx.execute("DELETE FROM sql_jobs", &[])?;
            for row in &rows {
                tx.execute(
                    "INSERT INTO sql_jobs (id, priority) VALUES ($1, $2)",
                    &[Value::Int(row.id), Value::Int(row.priority)],
                )?;
            }
            Ok::<_, coqui_db::Error>(())
        })
        .unwrap();
    let typed = Claims::new(&table(native), "holder", "until")
        .unwrap()
        .order(Order::desc("priority"))
        .ready(Filter::ge("priority", 1));
    let sql = coqui_db::Claims::new("sql_jobs")
        .key("id")
        .holder("claimed_by")
        .until("claimed_until")
        .ready("priority >= 1")
        .order("priority DESC, id");
    let said = |holder: &str, limit: usize, ttl: Duration| {
        let by_type = ids(&store
            .write(|tx| typed.claim(tx, holder, ttl, limit))
            .unwrap());
        // The SQL form answers in the order the database returns the rows; the rows are the same.
        let mut by_sql: Vec<i64> = database
            .write(|tx| sql.claim(tx, holder, ttl, limit))
            .unwrap()
            .iter()
            .map(|row| row.int(0).unwrap())
            .collect();
        by_sql.sort_unstable();
        let mut sorted = by_type.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, by_sql, "{holder} asking for {limit}");
        by_type
    };
    assert_eq!(said("a", 3, Duration::from_secs(1)), [1, 4, 8]);
    assert_eq!(said("b", 3, TTL), [3, 7, 2]);
    assert_eq!(said("c", 9, TTL), [5, 9]);
    assert!(said("d", 2, TTL).is_empty());
    std::thread::sleep(Duration::from_millis(1400));
    assert_eq!(
        said("e", 2, TTL),
        [1, 4],
        "a lapsed claim is claimable again, in order"
    );
    let by_type = store
        .write(|tx| typed.release(tx, "b", &[&key(3), &key(5)]))
        .unwrap();
    let by_sql = database
        .write(|tx| sql.release(tx, "b", &[Value::Int(3), Value::Int(5)]))
        .unwrap();
    assert_eq!(by_type, by_sql);
    assert_eq!(
        said("f", 5, TTL),
        [8, 3],
        "a released row is claimable, one held is not"
    );
}

on_each_dialect!(lapsed_caps_and_recovery, |fixture| {
    for native in [false, true] {
        a_cap_may_count_a_lapsed_claim_until_it_is_recovered(&fixture, native);
    }
});
on_each_dialect!(exception_counts_empty, |fixture| {
    for native in [false, true] {
        a_cap_exception_counts_rows_whose_column_is_empty(&fixture, native);
    }
});
on_each_dialect!(typed_and_sql_agree, |fixture| {
    for native in [false, true] {
        the_typed_and_the_sql_claims_answer_the_same_rows(&fixture, native);
    }
});

// ---------------------------------------------------------------------------------------------
// Leases in records.

fn leases_follow_the_rule_through_the_store(fixture: &Fixture, native: bool) {
    let store = open(fixture, native);
    let leases = leases(native);
    let ask = |name: &str, holder: &str, ttl: Duration| {
        store
            .write(|tx| leases.acquire(tx, name, holder, ttl))
            .unwrap()
    };
    let first = ask("leader", "one", Duration::from_secs(1)).unwrap();
    assert_eq!((first.holder(), first.term()), ("one", 1));
    // Another holder is refused while it is live; the holder asking again keeps its term.
    assert!(ask("leader", "two", TTL).is_none());
    let renewed = ask("leader", "one", Duration::from_secs(1)).unwrap();
    assert_eq!(renewed.term(), 1);
    assert!(renewed.expires() >= first.expires());
    let current = store
        .read(|tx| leases.current(tx, "leader"))
        .unwrap()
        .unwrap();
    assert_eq!((current.holder(), current.term()), ("one", 1));
    // renew never takes: another holder's is refused, and a lapsed one is not taken either.
    let refused = store
        .write(|tx| leases.renew(tx, "leader", "two", TTL))
        .unwrap();
    assert!(refused.is_none());
    std::thread::sleep(Duration::from_millis(1400));
    assert!(
        store
            .read(|tx| leases.current(tx, "leader"))
            .unwrap()
            .is_none()
    );
    let refused = store
        .write(|tx| leases.renew(tx, "leader", "two", TTL))
        .unwrap();
    assert!(refused.is_none(), "a lapsed lease is taken by acquire only");
    // A lapsed lease goes to the next asker with the next term.
    let taken = ask("leader", "two", TTL).unwrap();
    assert_eq!((taken.holder(), taken.term()), ("two", 2));
    // Released: the term is kept, and the releasing holder gets the one after it.
    let released = store
        .write(|tx| leases.release(tx, "leader", "two"))
        .unwrap();
    assert!(released);
    assert!(
        !store
            .write(|tx| leases.release(tx, "leader", "one"))
            .unwrap()
    );
    assert!(
        store
            .read(|tx| leases.current(tx, "leader"))
            .unwrap()
            .is_none()
    );
    let again = ask("leader", "two", TTL).unwrap();
    assert_eq!(again.term(), 3);
    // Names are independent.
    assert_eq!(ask("other", "one", TTL).unwrap().term(), 1);
    // The table is the schema's own: rows read as records.
    let row: Vec<_> = store
        .read(|tx| tx.find(leases.table(), &Filter::all(), &Order::by_key(), 10))
        .unwrap();
    let names: Vec<&str> = row.iter().map(|stored| stored.row.name.as_str()).collect();
    assert_eq!(names, ["leader", "other"]);
    let _: &LeaseRecord = &row[0].row;
    assert_eq!(
        store
            .write(|tx| leases.acquire(tx, "", "one", TTL))
            .unwrap_err()
            .kind(),
        ErrorKind::Usage
    );
}

on_each_dialect!(group_cap, |fixture| {
    for native in [false, true] {
        a_group_cap_takes_what_is_left_and_no_more(&fixture, native);
    }
});
on_each_dialect!(full_group_keeps_the_limit, |fixture| {
    for native in [false, true] {
        a_full_group_does_not_use_up_the_rows_asked_for(&fixture, native);
    }
});
on_each_dialect!(lapse_frees_slot, |fixture| {
    for native in [false, true] {
        a_lapsed_claim_frees_its_slot_at_the_database_clock(&fixture, native);
    }
});
on_each_dialect!(total_cap, |fixture| {
    for native in [false, true] {
        a_total_cap_spans_a_set_of_groups_and_names_the_first_full_one(&fixture, native);
    }
});
on_each_dialect!(claim_keys, |fixture| {
    for native in [false, true] {
        claim_keys_takes_only_ready_rows_that_are_not_live(&fixture, native);
    }
});
on_each_dialect!(by_the_holder, |fixture| {
    for native in [false, true] {
        renew_release_and_holds_go_by_the_holder(&fixture, native);
    }
});
on_each_dialect!(renew_revives, |fixture| {
    a_renew_revives_a_lapsed_claim_nobody_took_and_holds_says_it_lapsed(&fixture, false);
    a_renew_revives_a_lapsed_claim_nobody_took_and_holds_says_it_lapsed(&fixture, true);
});
on_each_dialect!(take_over, |fixture| {
    for native in [false, true] {
        take_over_needs_the_lapsed_claim_as_read(&fixture, native);
    }
});
on_each_dialect!(require_hold, |fixture| {
    // One kind: the schema names its tables, and a second kind would need a second schema.
    a_claim_obeys_require_hold_and_stamps_the_revision(&fixture, false);
});
on_each_dialect!(round_trips, |fixture| {
    a_claim_is_a_few_round_trips_whatever_it_takes(&fixture, false);
});
on_each_dialect!(lease_rule, |fixture| {
    leases_follow_the_rule_through_the_store(&fixture, false);
});

fn a_result_is_written_only_while_the_claimant_holds_the_row(fixture: &Fixture, native: bool) {
    let store = open(fixture, native);
    seed(&store, native, &[job(1, "a"), job(2, "a")]);
    let claims = claims(native);
    store
        .write(|tx| claims.claim_keys(tx, "w", Duration::from_secs(1), &[&key(1), &key(2)], &[]))
        .unwrap();
    let done = [("state", Expr::value("done"))];
    // Another holder writes nothing.
    assert!(
        !store
            .write(|tx| claims.update_held(tx, "x", &key(1), &done, false))
            .unwrap()
    );
    // The holder writes other columns in the statement that checks it, and keeps the claim...
    assert!(
        store
            .write(|tx| claims.update_held(
                tx,
                "w",
                &key(1),
                &[("state", Expr::value("half")), ("priority", Expr::value(7))],
                false
            ))
            .unwrap()
    );
    let row = store
        .read(|tx| tx.get(&table(native), &key(1)))
        .unwrap()
        .unwrap();
    assert_eq!((row.row.state.as_str(), row.row.priority), ("half", 7));
    assert_eq!(row.row.holder.as_deref(), Some("w"));
    // ...or finishes: the holder and the end are emptied and on_release runs, in the same one.
    assert!(
        store
            .write(|tx| claims.update_held(tx, "w", &key(1), &[("priority", Expr::value(8))], true))
            .unwrap()
    );
    let row = store
        .read(|tx| tx.get(&table(native), &key(1)))
        .unwrap()
        .unwrap()
        .row;
    assert_eq!((row.holder, row.until), (None, None));
    assert_eq!(
        row.state, "queued",
        "on_release came after the given columns"
    );
    // A lapsed claim is not held: the late claimant writes nothing.
    std::thread::sleep(Duration::from_millis(1400));
    assert!(
        !store
            .write(|tx| claims.update_held(tx, "w", &key(2), &[("priority", Expr::value(3))], true))
            .unwrap()
    );
    let row = store
        .read(|tx| tx.get(&table(native), &key(2)))
        .unwrap()
        .unwrap()
        .row;
    assert_eq!(row.state, "running", "nothing was written");
}

fn one_claim_takes_queued_rows_and_lapsed_running_ones(fixture: &Fixture, native: bool) {
    let store = open(fixture, native);
    let mut rows = Vec::new();
    for (id, state, priority) in [
        (1, "queued", 1),
        (2, "running", 5),
        (3, "running", 9),
        (4, "done", 9),
        (5, "queued", 5),
        (6, "running", 7),
    ] {
        let mut row = job(id, "a");
        row.state = state.to_owned();
        row.priority = priority;
        if id == 6 {
            // Held by a claimant whose end has passed: the claim takes it over as it takes the rest.
            row.holder = Some("gone".to_owned());
            row.until = Timestamp::from_unix(1, 0).ok();
        }
        rows.push(row);
    }
    seed(&store, native, &rows);
    // Row 3 runs under a live claim, row 2 under none (a null end): one statement takes the
    // queued rows and the running one nobody holds, by priority and then id.
    let claims = Claims::new(&table(native), "holder", "until")
        .unwrap()
        .ready(Filter::in_list("state", ["queued", "running"]))
        .order(Order::desc("priority").then_asc("id"))
        .set(&[
            ("state", Expr::value("running")),
            ("attempts", Expr::column("attempts").add(Expr::value(1))),
        ]);
    store
        .write(|tx| claims.claim_keys(tx, "other", TTL, &[&key(3)], &[]))
        .unwrap();
    let taken = store.write(|tx| claims.claim(tx, "me", TTL, 5)).unwrap();
    assert_eq!(ids(&taken), [6, 2, 5, 1]);
    assert!(taken.rows.iter().all(|stored| stored.row.attempts == 1));
    let again = store.write(|tx| claims.claim(tx, "me", TTL, 5)).unwrap();
    assert!(again.rows.is_empty(), "every claim is live");
}

/// A renewal of a lease waits for the transactions that fenced their writes with it still open.
fn a_renewal_waits_for_the_fenced_transactions_of_its_lease(fixture: &Fixture, native: bool) {
    let mut settings = Settings::default();
    settings.pool_size = 4;
    let store = Store::open(fixture.location.clone(), &schema(native, false), settings).unwrap();
    let leases = leases(native);
    let term = store
        .write(|tx| leases.acquire(tx, "leader", "boss", TTL))
        .unwrap()
        .unwrap()
        .term();
    let (opened, wait) = std::sync::mpsc::channel();
    let waited = std::thread::scope(|scope| {
        scope.spawn(|| {
            store
                .write(|tx| {
                    assert!(leases.fence(tx, "leader", "boss", term)?);
                    opened.send(()).unwrap();
                    std::thread::sleep(Duration::from_millis(1200));
                    Ok::<_, coqui_db::Error>(())
                })
                .unwrap();
        });
        wait.recv().unwrap();
        let started = std::time::Instant::now();
        let renewed = store
            .write(|tx| leases.renew(tx, "leader", "boss", TTL))
            .unwrap();
        assert!(renewed.is_some());
        started.elapsed()
    });
    assert!(
        waited >= Duration::from_millis(800),
        "the renewal went past a fenced transaction: {waited:?}"
    );
}

fn a_fence_holds_for_the_holder_and_the_term_it_was_given(fixture: &Fixture, native: bool) {
    let store = open(fixture, native);
    let leases = leases(native);
    let first = store
        .write(|tx| leases.acquire(tx, "leader", "one", Duration::from_secs(1)))
        .unwrap()
        .unwrap();
    let fenced = |holder: &str, term: u64| {
        store
            .write(|tx| leases.fence(tx, "leader", holder, term))
            .unwrap()
    };
    assert!(fenced("one", first.term()));
    assert!(!fenced("two", first.term()));
    assert!(!fenced("one", first.term() + 1));
    std::thread::sleep(Duration::from_millis(1400));
    assert!(
        !fenced("one", first.term()),
        "a lapsed lease fences nothing"
    );
    let second = store
        .write(|tx| leases.acquire(tx, "leader", "two", TTL))
        .unwrap()
        .unwrap();
    assert_eq!(second.term(), first.term() + 1);
    assert!(!fenced("one", first.term()), "a stale leader is refused");
    assert!(fenced("two", second.term()));
    assert_eq!(
        store
            .read(|tx| leases.fence(tx, "leader", "two", second.term()))
            .unwrap_err()
            .kind(),
        ErrorKind::Usage
    );
}

/// Eight fenced writers of one lease and a renewer of it finish, and a fenced transaction of one
/// lease does not make a fenced transaction of another wait (PostgreSQL: SQLite holds the file).
fn fenced_writers_wait_for_their_lease_alone(fixture: &Fixture, native: bool) {
    let mut settings = Settings::default();
    settings.pool_size = 12;
    let store = Store::open(fixture.location.clone(), &schema(native, false), settings).unwrap();
    let leases = leases(native);
    let term_of = |name: &str| {
        store
            .write(|tx| leases.acquire(tx, name, "boss", TTL))
            .unwrap()
            .unwrap()
            .term()
    };
    let (a, b) = (term_of("a"), term_of("b"));
    let renewed = std::sync::atomic::AtomicU64::new(0);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                for _ in 0..5 {
                    let fenced = store.write(|tx| leases.fence(tx, "a", "boss", a)).unwrap();
                    assert!(fenced, "a renewal keeps the term");
                }
            });
        }
        scope.spawn(|| {
            for _ in 0..20 {
                let kept = store
                    .write(|tx| leases.renew(tx, "a", "boss", TTL))
                    .unwrap();
                assert_eq!(kept.map(|lease| lease.term()), Some(a));
                renewed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        });
    });
    assert_eq!(renewed.load(std::sync::atomic::Ordering::Relaxed), 20);
    if fixture.location.dialect() != coqui_db::Dialect::Postgres {
        return;
    }
    // A fenced transaction of "a" stays open for a while; "b" is fenced and written meanwhile.
    let opened = std::sync::atomic::AtomicBool::new(false);
    let quick = std::thread::scope(|scope| {
        scope.spawn(|| {
            store
                .write(|tx| {
                    assert!(leases.fence(tx, "a", "boss", a)?);
                    opened.store(true, std::sync::atomic::Ordering::Relaxed);
                    std::thread::sleep(Duration::from_millis(1500));
                    Ok::<_, coqui_db::Error>(())
                })
                .unwrap();
        });
        while !opened.load(std::sync::atomic::Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(5));
        }
        let started = std::time::Instant::now();
        let fenced = store.write(|tx| leases.fence(tx, "b", "boss", b)).unwrap();
        assert!(fenced);
        started.elapsed()
    });
    assert!(
        quick < Duration::from_millis(1000),
        "the fence of another lease waited {quick:?}"
    );
}

on_each_dialect!(update_held, |fixture| {
    for native in [false, true] {
        a_result_is_written_only_while_the_claimant_holds_the_row(&fixture, native);
    }
});
on_each_dialect!(lapsed_running_in_one_claim, |fixture| {
    for native in [false, true] {
        one_claim_takes_queued_rows_and_lapsed_running_ones(&fixture, native);
    }
});
on_each_dialect!(fence_blocks_renew, |fixture| {
    for native in [false, true] {
        a_renewal_waits_for_the_fenced_transactions_of_its_lease(&fixture, native);
    }
});
on_each_dialect!(fence_term, |fixture| {
    for native in [false, true] {
        a_fence_holds_for_the_holder_and_the_term_it_was_given(&fixture, native);
    }
});
on_each_dialect!(fence_waits, |fixture| {
    fenced_writers_wait_for_their_lease_alone(&fixture, false);
});

// ---------------------------------------------------------------------------------------------
// Processes of their own.

/// What a process of these tests does; run with the others, with nothing to do, it is done.
///
/// `DO` is `claim HOLDER LIMIT TTL_MS`, `claim_and_die HOLDER LIMIT TTL_MS`,
/// `take_over HOLDER KEY SEEN_HOLDER SEEN_UNTIL` or `acquire NAME HOLDER TTL_MS`.
#[test]
fn a_process_of_these_tests() {
    let Ok(task) = std::env::var(DO) else {
        return;
    };
    let location = coqui_db::Location::parse(&std::env::var(LOCATION).unwrap()).unwrap();
    let native = std::env::var(NATIVE).is_ok_and(|native| native == "1");
    let store = Store::open(location, &schema(native, false), Settings::default()).unwrap();
    // Open first, wait at the gate after: every process then asks at one moment.
    if let Ok(gate) = std::env::var(GATE) {
        while !Path::new(&gate).exists() {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    let words: Vec<&str> = task.split(' ').collect();
    match words[0] {
        "claim" | "claim_and_die" | "claim_capped" => {
            let ttl = Duration::from_millis(words[3].parse().unwrap());
            let mut claims = claims(native);
            if words[0] == "claim_capped" {
                claims = claims.group("queue", 2);
            }
            let taken = store
                .write(|tx| claims.claim(tx, words[1], ttl, words[2].parse().unwrap()))
                .unwrap();
            let ids: Vec<String> = ids(&taken).iter().map(i64::to_string).collect();
            println!("\nclaimed: {}", ids.join(","));
            if words[0] == "claim_and_die" {
                use std::io::Write;
                std::io::stdout().flush().unwrap();
                std::process::abort();
            }
        }
        "take_over" => {
            let claims = claims(native);
            let took = store
                .write(|tx| {
                    claims.take_over(
                        tx,
                        words[1],
                        &key(words[2].parse().unwrap()),
                        words[3],
                        words[4],
                        TTL,
                    )
                })
                .unwrap();
            println!("\ntook: {took}");
        }
        "acquire" => {
            let leases = leases(native);
            let ttl = Duration::from_millis(words[3].parse().unwrap());
            let got = store
                .write(|tx| leases.acquire(tx, words[1], words[2], ttl))
                .unwrap();
            println!("\nlease: {}", got.map_or(0, |lease| lease.term()));
        }
        other => panic!("nothing does {other}"),
    }
}

fn start(fixture: &Fixture, native: bool, task: &str, gate: Option<&Path>) -> Child {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "a_process_of_these_tests", "--nocapture"])
        .env(LOCATION, fixture.location.as_str())
        .env(DO, task)
        .env(NATIVE, if native { "1" } else { "0" })
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(gate) = gate {
        command.env(GATE, gate);
    }
    command.spawn().expect("the test binary runs again")
}

fn said(output: &Output, prefix: &str) -> String {
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .find_map(|line| line.strip_prefix(prefix))
        .unwrap_or_else(|| {
            panic!(
                "no {prefix:?} in {text} ({})",
                String::from_utf8_lossy(&output.stderr)
            )
        })
        .trim()
        .to_owned()
}

/// Starts a process per task, lets them all go at one moment, and answers what each said after
/// `prefix`, in the order of the tasks.
fn at_once(fixture: &Fixture, native: bool, tasks: &[String], prefix: &str) -> Vec<String> {
    let directory = tempfile::tempdir().unwrap();
    let gate: PathBuf = directory.path().join("go");
    let children: Vec<Child> = tasks
        .iter()
        .map(|task| start(fixture, native, task, Some(&gate)))
        .collect();
    std::thread::sleep(Duration::from_millis(1500));
    std::fs::write(&gate, "").unwrap();
    children
        .into_iter()
        .map(|child| {
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            said(&output, prefix)
        })
        .collect()
}

fn claimed_ids(answers: &[String]) -> Vec<i64> {
    let mut all: Vec<i64> = answers
        .iter()
        .flat_map(|answer| answer.split(',').filter(|id| !id.is_empty()))
        .map(|id| id.parse().unwrap())
        .collect();
    all.sort_unstable();
    all
}

fn eight_claimers_on_a_group_with_a_cap_hold_two_between_them(fixture: &Fixture, native: bool) {
    let store = open(fixture, native);
    seed(
        &store,
        native,
        &(1..=20).map(|id| job(id, "a")).collect::<Vec<_>>(),
    );
    let tasks: Vec<String> = (0..8)
        .map(|n| format!("claim_capped worker{n} 5 60000"))
        .collect();
    let answers = at_once(fixture, native, &tasks, "claimed:");
    let all = claimed_ids(&answers);
    assert_eq!(all.len(), 2, "two slots between eight: {answers:?}");
    assert_eq!(all, [1, 2], "the first rows in the claim's order");
    let live = store
        .read(|tx| claims(native).live(tx, &Filter::all()))
        .unwrap();
    assert_eq!(live, 2);
}

fn eight_claimers_never_take_one_row_twice(fixture: &Fixture, native: bool) {
    let store = open(fixture, native);
    seed(
        &store,
        native,
        &(1..=20).map(|id| job(id, "a")).collect::<Vec<_>>(),
    );
    let tasks: Vec<String> = (0..8).map(|n| format!("claim worker{n} 3 60000")).collect();
    let answers = at_once(fixture, native, &tasks, "claimed:");
    let all = claimed_ids(&answers);
    assert_eq!(
        all,
        (1..=20).collect::<Vec<_>>(),
        "every row once, none twice"
    );
}

fn a_claimer_killed_while_it_holds_keeps_its_slots_until_they_lapse(
    fixture: &Fixture,
    native: bool,
) {
    let store = open(fixture, native);
    seed(
        &store,
        native,
        &(1..=6).map(|id| job(id, "a")).collect::<Vec<_>>(),
    );
    // Longer than a loaded machine takes to end an aborted process.
    let died = start(fixture, native, "claim_and_die ghost 2 10000", None)
        .wait_with_output()
        .unwrap();
    assert!(!died.status.success(), "the process aborted");
    assert_eq!(said(&died, "claimed:"), "1,2");
    let capped = claims(native).group("queue", 2);
    // Its claims are committed and nobody releases them: the slots stay held...
    let blocked = store
        .write(|tx| capped.claim(tx, "survivor", TTL, 2))
        .unwrap();
    assert!(blocked.rows.is_empty());
    // ...until the end, by the database's clock; then the survivor has them.
    let waited = std::time::Instant::now();
    let freed = loop {
        let freed = store
            .write(|tx| capped.claim(tx, "survivor", TTL, 2))
            .unwrap();
        if !freed.rows.is_empty() || waited.elapsed() > Duration::from_secs(30) {
            break freed;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(ids(&freed), [3, 4]);
    // And the dead claimer's rows are the survivor's to take over, as read.
    let row = store
        .read(|tx| tx.get(&table(native), &key(1)))
        .unwrap()
        .unwrap()
        .row;
    let until = Value::from(row.until.unwrap());
    let took = store
        .write(|tx| capped.take_over(tx, "survivor", &key(1), "ghost", until.clone(), TTL))
        .unwrap();
    assert!(took);
}

fn two_takers_of_one_lapsed_claim_are_one_winner(fixture: &Fixture, native: bool) {
    let store = open(fixture, native);
    seed(&store, native, &[job(1, "a")]);
    claim(&store, native, "dead", Duration::from_secs(1), 1);
    std::thread::sleep(Duration::from_millis(1400));
    let row = store
        .read(|tx| tx.get(&table(native), &key(1)))
        .unwrap()
        .unwrap()
        .row;
    let Value::Text(until) = Value::from(row.until.unwrap()) else {
        panic!("an instant is its text")
    };
    let tasks: Vec<String> = (0..2)
        .map(|n| format!("take_over heir{n} 1 dead {until}"))
        .collect();
    let answers = at_once(fixture, native, &tasks, "took:");
    let winners = answers.iter().filter(|answer| *answer == "true").count();
    assert_eq!(winners, 1, "{answers:?}");
    let holder = store
        .read(|tx| tx.get(&table(native), &key(1)))
        .unwrap()
        .unwrap()
        .row
        .holder
        .unwrap();
    let winner = answers.iter().position(|answer| answer == "true").unwrap();
    assert_eq!(holder, format!("heir{winner}"));
}

fn eight_askers_of_one_lease_have_one_holder(fixture: &Fixture, native: bool) {
    let _ = open(fixture, native);
    let tasks: Vec<String> = (0..8)
        .map(|n| format!("acquire leader holder{n} 60000"))
        .collect();
    let answers = at_once(fixture, native, &tasks, "lease:");
    let winners = answers.iter().filter(|answer| *answer == "1").count();
    assert_eq!(winners, 1, "{answers:?}");
    assert_eq!(answers.iter().filter(|answer| *answer == "0").count(), 7);
}

on_each_dialect!(eight_capped, |fixture| {
    for native in [false, true] {
        eight_claimers_on_a_group_with_a_cap_hold_two_between_them(&fixture, native);
    }
});
on_each_dialect!(eight_uncapped, |fixture| {
    eight_claimers_never_take_one_row_twice(&fixture, false);
});
on_each_dialect!(killed_claimer, |fixture| {
    a_claimer_killed_while_it_holds_keeps_its_slots_until_they_lapse(&fixture, false);
});
on_each_dialect!(two_takers, |fixture| {
    two_takers_of_one_lapsed_claim_are_one_winner(&fixture, false);
    two_takers_of_one_lapsed_claim_are_one_winner(&fixture, true);
});
on_each_dialect!(eight_lease_askers, |fixture| {
    eight_askers_of_one_lease_have_one_holder(&fixture, false);
});

/// The database's plan of a claim comes back as text, and asking for it takes nothing.
fn explain_shows_the_plan_and_claims_nothing(fixture: &Fixture, native: bool) {
    let store = open(fixture, native);
    seed(&store, native, &[job(1, "a"), job(2, "a")]);
    let claims = claims(native);
    let plan = store
        .write(|tx| claims.explain(tx, "me", TTL, 1, &[]))
        .unwrap();
    assert!(!plan.is_empty() && plan.iter().all(|line| !line.is_empty()));
    let taken = store.write(|tx| claims.claim(tx, "me", TTL, 5)).unwrap();
    assert_eq!(taken.rows.len(), 2);
}
on_each_dialect!(explain_plan, |fixture| {
    for native in [false, true] {
        explain_shows_the_plan_and_claims_nothing(&fixture, native);
    }
});

/// A claim split into one branch per combination of the lists in `ready` takes the rows, in the
/// order, that the same claim read as one query takes, over a random table.
fn a_split_claim_takes_what_one_query_takes(fixture: &Fixture, native: bool) {
    let store = open(fixture, native);
    let mut state = 12_345u64;
    let mut next = move |n: u64| {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 33) % n
    };
    let mut rows = Vec::new();
    for id in 1..=150 {
        let mut row = job(id, ["a", "b", "c", "d"][next(4) as usize]);
        row.state = ["queued", "running", "done"][next(3) as usize].to_owned();
        row.priority = next(4) as i64;
        if row.state == "running" {
            match next(3) {
                0 => {}
                1 => {
                    row.holder = Some("x".to_owned());
                    row.until = Timestamp::from_unix(1, 0).ok();
                }
                _ => {
                    row.holder = Some("x".to_owned());
                    row.until = Timestamp::from_unix(4_000_000_000, 0).ok();
                }
            }
        }
        rows.push(row);
    }
    seed(&store, native, &rows);
    let split = Claims::new(&table(native), "holder", "until")
        .unwrap()
        .ready(
            Filter::in_list("state", ["queued", "running"])
                .and(Filter::in_list("queue", ["a", "b", "c"])),
        )
        .order(Order::desc("priority"));
    let whole = split.clone().branch_limit(1);
    let (split_plan, whole_plan) = store
        .write(|tx| {
            Ok::<_, coqui_db::Error>((
                split.explain(tx, "w", TTL, 1, &[])?,
                whole.explain(tx, "w", TTL, 1, &[])?,
            ))
        })
        .unwrap();
    assert_ne!(
        split_plan[1..],
        whole_plan[1..],
        "the split reads as branches"
    );
    assert!(
        split_plan[0].starts_with("claim branches: 6"),
        "{split_plan:?}"
    );
    assert!(
        whole_plan[0].contains("6 combinations")
            && whole_plan[0].contains("the 1 branches allowed"),
        "{whole_plan:?}"
    );
    let mut taken = 0;
    for round in 0..80 {
        let limit = 1 + round % 3;
        let one = store.write(|tx| whole.claim(tx, "w", TTL, limit)).unwrap();
        let wanted = ids(&one);
        let keys: Vec<[Value; 1]> = wanted.iter().map(|id| key(*id)).collect();
        let refs: Vec<&[Value]> = keys.iter().map(|k| k.as_slice()).collect();
        store.write(|tx| whole.release(tx, "w", &refs)).unwrap();
        let many = store.write(|tx| split.claim(tx, "w", TTL, limit)).unwrap();
        assert_eq!(ids(&many), wanted, "round {round}");
        store.write(|tx| whole.release(tx, "w", &refs)).unwrap();
        if wanted.is_empty() {
            break;
        }
        taken += wanted.len();
        store
            .write(|tx| {
                tx.update_where(
                    &table(native),
                    &Filter::in_list("id", wanted.iter().copied()),
                    &[("state", Expr::value("done"))],
                )
            })
            .unwrap();
    }
    assert!(taken > 20, "the table gave rows to compare: {taken}");
}
on_each_dialect!(split_claim_order, |fixture| {
    for native in [false, true] {
        a_split_claim_takes_what_one_query_takes(&fixture, native);
    }
});

/// A value named twice in a list is one value: the claim takes as many rows as there are, in the
/// unsplit order, and `lanes` bounds the distinct values, not the branches.
fn a_value_named_twice_is_one_value(fixture: &Fixture, native: bool) {
    let store = open(fixture, native);
    let rows: Vec<Job> = (1..=100)
        .map(|id| job(id, ["a", "b", "c"][(id % 3) as usize]))
        .collect();
    seed(&store, native, &rows);
    let named = |lanes: [&'static str; 4]| {
        Claims::new(&table(native), "holder", "until")
            .unwrap()
            .ready(Filter::in_list("queue", lanes))
            .order(Order::asc("id"))
    };
    let twice = named(["a", "a", "b", "b"]);
    let whole = twice.clone().branch_limit(1);
    let plan = store
        .write(|tx| twice.explain(tx, "w", TTL, 10, &[]))
        .unwrap();
    assert!(plan[0].starts_with("claim branches: 2"), "{plan:?}");
    let wanted = ids(&store.write(|tx| whole.claim(tx, "w", TTL, 10)).unwrap());
    assert_eq!(wanted.len(), 10);
    let keys: Vec<[Value; 1]> = wanted.iter().map(|id| key(*id)).collect();
    let refs: Vec<&[Value]> = keys.iter().map(|k| k.as_slice()).collect();
    store.write(|tx| whole.release(tx, "w", &refs)).unwrap();
    let taken = store.write(|tx| twice.claim(tx, "w", TTL, 10)).unwrap();
    assert_eq!(ids(&taken), wanted, "ten rows, in the unsplit order");
    store.write(|tx| whole.release(tx, "w", &refs)).unwrap();
    let one = named(["a", "a", "a", "a"]);
    let plan = store
        .write(|tx| one.explain(tx, "w", TTL, 10, &[]))
        .unwrap();
    assert!(plan[0].starts_with("claim branches: none"), "{plan:?}");
    let lanes = |max: usize| store.read(|tx| twice.lanes(tx, "queue", max)).unwrap();
    assert_eq!(lanes(1).values, ["a"]);
    assert!(lanes(1).more);
    assert_eq!(lanes(2).values, ["a", "b"]);
    assert!(!lanes(2).more);
}
on_each_dialect!(duplicate_list_values, |fixture| {
    for native in [false, true] {
        a_value_named_twice_is_one_value(&fixture, native);
    }
});

/// The empty text is a value of a list and a lane like any other; NULL is none.
fn the_empty_text_is_an_ordinary_value(fixture: &Fixture, native: bool) {
    let store = open(fixture, native);
    let rows: Vec<Job> = [(1, ""), (2, "a"), (3, ""), (4, "b")]
        .into_iter()
        .map(|(id, queue)| job(id, queue))
        .collect();
    seed(&store, native, &rows);
    let claims = Claims::new(&table(native), "holder", "until")
        .unwrap()
        .ready(Filter::in_list("queue", ["", "a"]))
        .order(Order::asc("id"));
    let lanes = store.read(|tx| claims.lanes(tx, "queue", 5)).unwrap();
    assert_eq!(lanes.values, ["", "a"]);
    assert!(!lanes.more);
    let taken = store.write(|tx| claims.claim(tx, "w", TTL, 10)).unwrap();
    assert_eq!(ids(&taken), [1, 2, 3]);
}
on_each_dialect!(empty_text_value, |fixture| {
    for native in [false, true] {
        the_empty_text_is_an_ordinary_value(&fixture, native);
    }
});

/// More combinations than a statement can hold (SQLite takes 500 terms) read as one query, with
/// any branch limit, and answer the same.
fn more_combinations_than_a_statement_holds_still_claim(fixture: &Fixture, native: bool) {
    let store = open(fixture, native);
    let rows: Vec<Job> = (1..=30)
        .map(|id| {
            job(
                id,
                ["lane-3", "lane-250", "lane-499", "lane-500"][(id % 4) as usize],
            )
        })
        .collect();
    seed(&store, native, &rows);
    let names: Vec<String> = (0..=500).map(|n| format!("lane-{n}")).collect();
    let claims = Claims::new(&table(native), "holder", "until")
        .unwrap()
        .ready(Filter::in_list("queue", names))
        .order(Order::asc("id"))
        .branch_limit(1000);
    let lanes = store.read(|tx| claims.lanes(tx, "queue", 10)).unwrap();
    assert_eq!(lanes.values, ["lane-250", "lane-3", "lane-499", "lane-500"]);
    let taken = store.write(|tx| claims.claim(tx, "w", TTL, 7)).unwrap();
    assert_eq!(ids(&taken), [1, 2, 3, 4, 5, 6, 7]);
}
on_each_dialect!(five_hundred_and_one_combinations, |fixture| {
    for native in [false, true] {
        more_combinations_than_a_statement_holds_still_claim(&fixture, native);
    }
});

/// After a claim lapsed: its holder's `renew` makes it live again and `update_held` writes; once
/// another holder has taken it over, both say no.
fn renew_then_update_held_after_a_lapse(fixture: &Fixture, native: bool) {
    let store = open(fixture, native);
    seed(&store, native, &[job(1, "a"), job(2, "a")]);
    let claims = claims(native);
    store
        .write(|tx| claims.claim(tx, "w", Duration::from_secs(1), 2))
        .unwrap();
    std::thread::sleep(Duration::from_millis(1400));
    let (renewed, written) = store
        .write(|tx| {
            let renewed = claims.renew(tx, "w", &[&key(1)], TTL)?;
            let written =
                claims.update_held(tx, "w", &key(1), &[("op", Expr::value("done"))], false)?;
            Ok::<_, coqui_db::Error>((renewed, written))
        })
        .unwrap();
    assert_eq!((renewed, written), (1, true), "nobody took it");
    let row = store
        .read(|tx| tx.get(&table(native), &key(2)))
        .unwrap()
        .unwrap()
        .row;
    let (holder, until) = (row.holder.unwrap(), Value::from(row.until.unwrap()));
    assert!(
        store
            .write(|tx| claims.take_over(tx, "heir", &key(2), &holder, until.clone(), TTL))
            .unwrap()
    );
    let (renewed, written) = store
        .write(|tx| {
            let renewed = claims.renew(tx, &holder, &[&key(2)], TTL)?;
            let written =
                claims.update_held(tx, &holder, &key(2), &[("op", Expr::value("done"))], false)?;
            Ok::<_, coqui_db::Error>((renewed, written))
        })
        .unwrap();
    assert_eq!((renewed, written), (0, false), "somebody took it");
}
on_each_dialect!(renew_then_hold, |fixture| {
    for native in [false, true] {
        renew_then_update_held_after_a_lapse(&fixture, native);
    }
});

/// With a cap kept on the claims, a claim over lists takes what the same claim read as one query
/// takes, one row at a time while the groups fill.
fn lists_and_caps_take_what_one_query_takes(fixture: &Fixture, native: bool) {
    let store = open(fixture, native);
    let rows: Vec<Job> = (1..=30)
        .map(|id| job(id, ["a", "b", "c", "d"][(id % 4) as usize]))
        .collect();
    seed(&store, native, &rows);
    let split = Claims::new(&table(native), "holder", "until")
        .unwrap()
        .ready(Filter::in_list("queue", ["a", "b", "c"]))
        .order(Order::asc("id"))
        .group("queue", 2);
    let whole = split.clone().branch_limit(1);
    let mut taken = 0;
    for round in 0..10 {
        let one = store.write(|tx| whole.claim(tx, "w", TTL, 1)).unwrap();
        let wanted = ids(&one);
        let keys: Vec<[Value; 1]> = wanted.iter().map(|id| key(*id)).collect();
        let refs: Vec<&[Value]> = keys.iter().map(|k| k.as_slice()).collect();
        store.write(|tx| whole.release(tx, "w", &refs)).unwrap();
        let many = store.write(|tx| split.claim(tx, "w", TTL, 1)).unwrap();
        assert_eq!(ids(&many), wanted, "round {round}");
        taken += wanted.len();
    }
    assert_eq!(taken, 6, "two for each of three groups, and no more");
    let one = store
        .write(|tx| split.explain(tx, "w", TTL, 1, &[]))
        .unwrap();
    assert!(one[0].starts_with("claim branches: 3"), "{one:?}");
    let many = store
        .write(|tx| split.explain(tx, "w", TTL, 3, &[]))
        .unwrap();
    assert!(
        many[0].contains("a cap per value of queue") && many[0].contains("reads every ready row"),
        "{many:?}"
    );
}
on_each_dialect!(lists_with_caps, |fixture| {
    for native in [false, true] {
        lists_and_caps_take_what_one_query_takes(&fixture, native);
    }
});

/// The values of a column among the rows a claim could take now, bounded, in order.
fn lanes_are_the_values_of_the_rows_a_claim_could_take(fixture: &Fixture, native: bool) {
    let store = open(fixture, native);
    let mut rows = Vec::new();
    for (id, queue, state) in [
        (1, "a", "queued"),
        (2, "a", "queued"),
        (3, "a", "queued"),
        (4, "b", "queued"),
        (5, "b", "queued"),
        (6, "c", "done"),
        (7, "d", "queued"),
        (8, "e", "queued"),
    ] {
        let mut row = job(id, queue);
        row.state = state.to_owned();
        if id == 7 {
            row.holder = Some("z".to_owned());
            row.until = Timestamp::from_unix(4_000_000_000, 0).ok();
        }
        rows.push(row);
    }
    seed(&store, native, &rows);
    let claims = claims(native);
    let all = store.read(|tx| claims.lanes(tx, "queue", 10)).unwrap();
    assert_eq!(
        all.values,
        ["a", "b", "e"],
        "done and live rows have no lane"
    );
    assert!(!all.more);
    let some = store.read(|tx| claims.lanes(tx, "queue", 2)).unwrap();
    assert_eq!(some.values, ["a", "b"]);
    assert!(some.more);
    let err = store
        .read(|tx| claims.lanes(tx, "priority", 2))
        .unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Usage);
}
on_each_dialect!(lanes_present, |fixture| {
    for native in [false, true] {
        lanes_are_the_values_of_the_rows_a_claim_could_take(&fixture, native);
    }
});

/// Why a transaction of the next test is rolled back.
#[derive(Debug)]
enum Lost {
    Db(#[allow(dead_code)] coqui_db::Error),
    Claim,
}

impl From<coqui_db::Error> for Lost {
    fn from(error: coqui_db::Error) -> Self {
        Self::Db(error)
    }
}

/// A result written with `update_held` in a transaction with other rows commits with them, and
/// goes with them when the transaction is rolled back because the claim was lost.
fn finishing_commits_and_rolls_back_with_its_other_rows(fixture: &Fixture, native: bool) {
    let store = open(fixture, native);
    seed(&store, native, &[job(1, "a")]);
    let claims = claims(native);
    let leases = leases(native);
    store.write(|tx| claims.claim(tx, "w", TTL, 1)).unwrap();
    let lost: Result<(), Lost> = store.write(|tx| {
        leases.acquire(tx, "audit", "w", TTL)?;
        let held =
            claims.update_held(tx, "other", &key(1), &[("op", Expr::value("done"))], true)?;
        if !held {
            return Err(Lost::Claim);
        }
        Ok(())
    });
    assert!(lost.is_err());
    assert!(
        store
            .read(|tx| leases.current(tx, "audit"))
            .unwrap()
            .is_none(),
        "the other table's row went with the rollback"
    );
    let row = store
        .read(|tx| tx.get(&table(native), &key(1)))
        .unwrap()
        .unwrap()
        .row;
    assert_eq!(row.state, "running");
    store
        .write(|tx| {
            leases.acquire(tx, "audit", "w", TTL)?;
            let held =
                claims.update_held(tx, "w", &key(1), &[("op", Expr::value("done"))], true)?;
            assert!(held);
            Ok::<_, coqui_db::Error>(())
        })
        .unwrap();
    assert!(
        store
            .read(|tx| leases.current(tx, "audit"))
            .unwrap()
            .is_some()
    );
    let row = store
        .read(|tx| tx.get(&table(native), &key(1)))
        .unwrap()
        .unwrap()
        .row;
    assert_eq!(row.op.as_deref(), Some("done"));
}
on_each_dialect!(finish_rolls_back, |fixture| {
    for native in [false, true] {
        finishing_commits_and_rolls_back_with_its_other_rows(&fixture, native);
    }
});
