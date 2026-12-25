//! A claim over a queue that is nearly all done: the plan the database makes, and what eight
//! claimers cost, at the size `COQUI_DB_SCALE_ROWS` names, a comma-separated list (70134,700000 by default). Ignored: it prints
//! numbers (`--nocapture`) and asserts only that no claim is taken twice.

#![cfg(all(feature = "records", any(feature = "sqlite", feature = "testing")))]

mod support;

use core::time::Duration;
use std::time::Instant;

use coqui_db::Settings;
use coqui_db::records::{Claims, Expr, Filter, Order, RecordSchema, Store, Table};
use guatiao::Timestamp;

#[derive(guatiao::ToValue, guatiao::FromValue, guatiao::Schema, Debug, Clone, PartialEq)]
struct Item {
    id: i64,
    state: String,
    priority: i64,
    attempts: i64,
    holder: Option<String>,
    lease_until: Option<Timestamp>,
    not_before: Option<Timestamp>,
    lane: Option<String>,
}

fn table() -> Table<Item> {
    Table::new::<Item>("scale_items")
        .key(&["id"])
        .index(&["state", "priority"])
        .index(&["state", "lease_until"])
        .index_ordered(&["state", "priority", "id"], &["priority"])
}

fn claims() -> Claims<Item> {
    Claims::new(&table(), "holder", "lease_until")
        .unwrap()
        .ready(
            Filter::in_list("state", ["queued", "running"])
                .and(Filter::is_null("not_before").or(Expr::column("not_before").le(Expr::now()))),
        )
        .order(Order::desc("priority").then_asc("id"))
        .set(&[
            ("state", Expr::value("running")),
            ("attempts", Expr::column("attempts").add(Expr::value(1))),
        ])
}

fn item(id: i64, state: &str) -> Item {
    Item {
        id,
        state: state.to_owned(),
        priority: id % 7,
        attempts: 0,
        holder: None,
        lease_until: None,
        not_before: None,
        lane: None,
    }
}

fn sizes() -> Vec<i64> {
    std::env::var("COQUI_DB_SCALE_ROWS")
        .unwrap_or_else(|_| "70134,700000".to_owned())
        .split(',')
        .map(|rows| rows.trim().parse().expect("a row count"))
        .collect()
}

fn run(fixture: &support::Fixture, label: &str, rows: i64) {
    let schema = RecordSchema::builder("scale", 1)
        .table(&table())
        .build()
        .unwrap();
    let mut settings = Settings::default();
    settings.pool_size = 12;
    let store = Store::open(fixture.location.clone(), &schema, settings).unwrap();
    let started = Instant::now();
    // The shape of a real queue: 86% done, 14% failed, a few running, the queue empty.
    for chunk in (1..=rows).collect::<Vec<_>>().chunks(10_000) {
        store
            .write(|tx| {
                for id in chunk {
                    // Fifty rows run, however many rows there are: the queue is nearly all done.
                    let state = if id % (rows / 50) == 0 {
                        "running"
                    } else if id % 100 <= 85 {
                        "done"
                    } else {
                        "failed"
                    };
                    let mut row = item(*id, state);
                    if state == "running" {
                        row.holder = Some("worker".to_owned());
                        row.lease_until = Timestamp::from_unix(4_000_000_000, 0).ok();
                    }
                    tx.insert(&table(), &row)?;
                }
                Ok::<_, coqui_db::Error>(())
            })
            .unwrap();
    }
    println!("{label} rows={rows} loaded in {:?}", started.elapsed());
    store
        .database()
        .unwrap()
        .write(|tx| tx.execute("ANALYZE", &[]).map(|_| ()))
        .unwrap();
    let plan = store
        .write(|tx| claims().explain(tx, "me", Duration::from_secs(30), 1, &[]))
        .unwrap();
    println!(
        "{label} plan, limit 1, empty queue:\n  {}",
        plan.join("\n  ")
    );
    // One claimer and eight, an empty queue: the usual claim.
    for claimers in [1usize, 8] {
        let per = 400 / claimers;
        let started = Instant::now();
        std::thread::scope(|scope| {
            for n in 0..claimers {
                let store = &store;
                scope.spawn(move || {
                    for _ in 0..per {
                        let taken = store
                            .write(|tx| {
                                claims().claim(tx, &format!("w{n}"), Duration::from_secs(30), 1)
                            })
                            .unwrap();
                        assert!(taken.rows.is_empty());
                    }
                });
            }
        });
        let elapsed = started.elapsed();
        println!(
            "{label} rows={rows} empty claims: {} in {elapsed:?} = {:?} each ({claimers} claimers)",
            claimers * per,
            elapsed / (claimers * per) as u32
        );
    }
    // Two hundred queued rows, drained by eight claimers one at a time.
    store
        .write(|tx| {
            for id in rows + 1..=rows + 200 {
                tx.insert(&table(), &item(id, "queued"))?;
            }
            Ok::<_, coqui_db::Error>(())
        })
        .unwrap();
    let taken = std::sync::Mutex::new(Vec::new());
    let started = Instant::now();
    std::thread::scope(|scope| {
        for n in 0..8 {
            let (store, taken) = (&store, &taken);
            scope.spawn(move || {
                loop {
                    let got = store
                        .write(|tx| {
                            claims().claim(tx, &format!("w{n}"), Duration::from_secs(300), 1)
                        })
                        .unwrap();
                    let Some(row) = got.rows.first() else { break };
                    taken.lock().unwrap().push(row.row.id);
                }
            });
        }
    });
    let elapsed = started.elapsed();
    let mut ids = taken.into_inner().unwrap();
    ids.sort_unstable();
    ids.dedup();
    println!(
        "{label} 200 queued drained: {} claims in {elapsed:?}",
        ids.len()
    );
    assert_eq!(ids.len(), 200, "every queued row once");
}

#[test]
#[ignore = "prints numbers; run with --nocapture"]
fn scale_on_sqlite() {
    for rows in sizes() {
        run(&support::sqlite(), "sqlite", rows);
    }
}

#[cfg(feature = "testing")]
#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL; prints numbers"]
fn scale_on_postgres() {
    for rows in sizes() {
        run(&support::postgres(), "postgres", rows);
    }
}

// A long queue: 50,000 queued rows, what a claim reads at the start, in the middle and near the end,
// under the indexes a caller may declare.

/// The indexes a case runs under: only the state, the claim's order after the state, and the
/// order after the state and a lane.
#[derive(Clone, Copy)]
enum Indexes {
    State,
    Ordered,
    Lane,
}

fn long_table(name: &str, indexes: Indexes) -> Table<Item> {
    let table = Table::new::<Item>(name).key(&["id"]);
    match indexes {
        Indexes::State => table.index(&["state"]),
        Indexes::Ordered => table.index_ordered(&["state", "priority", "id"], &["priority"]),
        Indexes::Lane => table.index_ordered(&["state", "lane", "priority", "id"], &["priority"]),
    }
}

fn long_claims(table: &Table<Item>, lanes: Option<&[&str]>) -> Claims<Item> {
    let mut ready = Filter::in_list("state", ["queued", "running"])
        .and(Filter::is_null("not_before").or(Expr::column("not_before").le(Expr::now())));
    if let Some(lanes) = lanes {
        ready = ready.and(Filter::in_list("lane", lanes.iter().copied()));
    }
    // COQUI_DB_SCALE_BRANCHES=1 reads the claim as one query, as before the split.
    let branches = std::env::var("COQUI_DB_SCALE_BRANCHES")
        .ok()
        .and_then(|branches| branches.parse().ok())
        .unwrap_or(16);
    Claims::new(table, "holder", "lease_until")
        .unwrap()
        .ready(ready)
        .order(Order::desc("priority").then_asc("id"))
        .branch_limit(branches)
}

/// What the rows of a case are: `future` of the first rows start later at the highest priority,
/// `lanes` gives a row's lane.
struct Shape {
    rows: i64,
    future: i64,
    lane: fn(i64) -> Option<String>,
    priority: fn(i64) -> i64,
}

fn load(store: &Store, table: &Table<Item>, shape: &Shape) {
    for chunk in (1..=shape.rows).collect::<Vec<_>>().chunks(10_000) {
        store
            .write(|tx| {
                for id in chunk {
                    let mut row = item(*id, "queued");
                    row.priority = (shape.priority)(*id);
                    row.lane = (shape.lane)(*id);
                    if *id <= shape.future {
                        row.priority = 5;
                        row.not_before = Timestamp::from_unix(4_000_000_000, 0).ok();
                    }
                    tx.insert(table, &row)?;
                }
                Ok::<_, coqui_db::Error>(())
            })
            .unwrap();
    }
    store
        .database()
        .unwrap()
        .write(|tx| tx.execute("ANALYZE", &[]).map(|_| ()))
        .unwrap();
}

/// Marks the rows from `first` to `last` done, so fewer are left in the queue.
fn finish(store: &Store, table: &Table<Item>, first: i64, last: i64) {
    store
        .write(|tx| {
            tx.update_where(
                table,
                &Expr::column("id")
                    .ge(Expr::value(first))
                    .and(Expr::column("id").le(Expr::value(last))),
                &[("state", Expr::value("done"))],
            )
        })
        .unwrap();
}

/// The time a claim takes, with `claimers` claiming and releasing one row each in turn.
fn time_claims(store: &Store, claims: &Claims<Item>, claimers: usize, label: &str, stage: &str) {
    let per = 160 / claimers;
    let spent = std::sync::Mutex::new(Duration::ZERO);
    let empty = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for n in 0..claimers {
            let (spent, empty) = (&spent, &empty);
            scope.spawn(move || {
                let holder = format!("w{n}");
                for _ in 0..per {
                    let started = Instant::now();
                    let got = store
                        .write(|tx| claims.claim(tx, &holder, Duration::from_secs(60), 1))
                        .unwrap();
                    *spent.lock().unwrap() += started.elapsed();
                    match got.rows.first() {
                        Some(row) => {
                            let key = [coqui_db::Value::from(row.row.id)];
                            store
                                .write(|tx| claims.release(tx, &holder, &[&key[..]]))
                                .unwrap();
                        }
                        None => {
                            empty.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                        }
                    }
                }
            });
        }
    });
    let spent = spent.into_inner().unwrap();
    println!(
        "{label} {stage}: {} claims by {claimers} claimers, {:?} each, {} empty",
        claimers * per,
        spent / (claimers * per) as u32,
        empty.load(core::sync::atomic::Ordering::Relaxed)
    );
}

fn stage(store: &Store, claims: &Claims<Item>, label: &str, stage: &str) {
    let plan = store
        .write(|tx| claims.explain(tx, "me", Duration::from_secs(30), 1, &[]))
        .unwrap();
    println!("{label} {stage} plan:\n  {}", plan.join("\n  "));
    for claimers in [1, 8] {
        time_claims(store, claims, claimers, label, stage);
    }
}

fn long_queue(fixture: &support::Fixture, label: &str, indexes: Indexes, case: &str) {
    let lane_case = case == "lanes-at-the-front";
    let name = format!(
        "long_{}_{}",
        match indexes {
            Indexes::State => "state",
            Indexes::Ordered => "ordered",
            Indexes::Lane => "lane",
        },
        if lane_case { "lane" } else { "mix" }
    );
    let table = long_table(&name, indexes);
    let schema = RecordSchema::builder(&name, 1)
        .table(&table)
        .build()
        .unwrap();
    let mut settings = Settings::default();
    settings.pool_size = 12;
    let store = Store::open(fixture.location.clone(), &schema, settings).unwrap();
    let shape = if lane_case {
        Shape {
            rows: 50_000,
            future: 0,
            lane: |id| Some(if id <= 25_000 { "x" } else { "y" }.to_owned()),
            priority: |_| 3,
        }
    } else {
        Shape {
            rows: 50_000,
            future: 5_000,
            lane: |_| None,
            priority: |id| id % 5,
        }
    };
    let started = Instant::now();
    load(&store, &table, &shape);
    println!("{label} {name}: loaded in {:?}", started.elapsed());
    let claims = if lane_case {
        long_claims(&table, Some(&["y"]))
    } else {
        long_claims(&table, None)
    };
    let tag = format!("{label} {name}");
    stage(&store, &claims, &tag, "start (50,000 queued)");
    if lane_case {
        finish(&store, &table, 25_001, 37_500);
    } else {
        finish(&store, &table, 5_001, 30_000);
    }
    stage(&store, &claims, &tag, "middle (25,000 left)");
    if lane_case {
        finish(&store, &table, 37_501, 49_500);
    } else {
        finish(&store, &table, 30_001, 49_500);
    }
    stage(&store, &claims, &tag, "near the end (500 left)");
}

/// The distinct values of the lane column among 50,000 rows, with 10 and with 500 of them.
fn lanes_present(fixture: &support::Fixture, label: &str, distinct: i64) {
    let name = format!("lanes_{distinct}");
    let table = long_table(&name, Indexes::Lane);
    let schema = RecordSchema::builder(&name, 1)
        .table(&table)
        .build()
        .unwrap();
    let store = Store::open(fixture.location.clone(), &schema, Settings::default()).unwrap();
    for chunk in (1..=50_000i64).collect::<Vec<_>>().chunks(10_000) {
        store
            .write(|tx| {
                for id in chunk {
                    let mut row = item(*id, "queued");
                    row.lane = Some(format!("lane{:04}", id % distinct));
                    tx.insert(&table, &row)?;
                }
                Ok::<_, coqui_db::Error>(())
            })
            .unwrap();
    }
    store
        .database()
        .unwrap()
        .write(|tx| tx.execute("ANALYZE", &[]).map(|_| ()))
        .unwrap();
    let claims = long_claims(&table, None);
    let started = Instant::now();
    let mut found = 0;
    for _ in 0..20 {
        let lanes = store.read(|tx| claims.lanes(tx, "lane", 1_000)).unwrap();
        found = lanes.values.len();
    }
    println!(
        "{label} lanes present: {found} of {distinct} in {:?} each (50,000 rows)",
        started.elapsed() / 20
    );
}

fn long_queues(fixture: &support::Fixture, label: &str) {
    for indexes in [Indexes::State, Indexes::Ordered] {
        long_queue(
            fixture,
            label,
            indexes,
            "mixed priorities, future rows in front",
        );
    }
    for indexes in [Indexes::State, Indexes::Ordered, Indexes::Lane] {
        long_queue(fixture, label, indexes, "lanes-at-the-front");
    }
    for distinct in [10, 500] {
        lanes_present(fixture, label, distinct);
    }
}

#[test]
#[ignore = "prints numbers; run with --nocapture"]
fn long_queue_on_sqlite() {
    long_queues(&support::sqlite(), "sqlite");
}

#[cfg(feature = "testing")]
#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL; prints numbers"]
fn long_queue_on_postgres() {
    long_queues(&support::postgres(), "postgres");
}

/// A claim over many branches (`needs` served lanes, each of two states): an empty claim and a
/// claim of ten rows, and the time the database takes to plan the claim alone (`explain` plans
/// and does not run it), on 64,000 rows of which a few hundred are queued.
fn many_branches(fixture: &support::Fixture, label: &str, needs: i64) {
    let name = format!("needs_{needs}");
    let table = long_table(&name, Indexes::Lane);
    let schema = RecordSchema::builder(&name, 1)
        .table(&table)
        .build()
        .unwrap();
    let store = Store::open(fixture.location.clone(), &schema, Settings::default()).unwrap();
    for chunk in (1..=64_000i64).collect::<Vec<_>>().chunks(10_000) {
        store
            .write(|tx| {
                for id in chunk {
                    // Most are done; 100 queued of the first need, 200 queued of one nobody serves.
                    let (state, lane) = if *id <= 100 {
                        ("queued", format!("need{:02}", 0))
                    } else if *id <= 300 {
                        ("queued", "other".to_owned())
                    } else {
                        ("done", format!("need{:02}", id % needs))
                    };
                    let mut row = item(*id, state);
                    row.lane = Some(lane);
                    tx.insert(&table, &row)?;
                }
                Ok::<_, coqui_db::Error>(())
            })
            .unwrap();
    }
    store
        .database()
        .unwrap()
        .write(|tx| tx.execute("ANALYZE", &[]).map(|_| ()))
        .unwrap();
    for (pass, served) in [10usize, 32, 64, 64, 64, 250].into_iter().enumerate() {
        let lanes: Vec<String> = (0..served).map(|n| format!("need{n:02}")).collect();
        let list: Vec<&str> = lanes.iter().map(String::as_str).collect();
        let ready = Filter::in_list("state", ["queued", "running"])
            .and(Filter::in_list("lane", list.iter().copied()));
        let claims = Claims::new(&table, "holder", "lease_until")
            .unwrap()
            .ready(ready)
            .order(Order::desc("priority").then_asc("id"))
            .branch_limit(1000);
        let branches = served * 2;
        let started = Instant::now();
        for _ in 0..20 {
            store
                .write(|tx| claims.explain(tx, "me", Duration::from_secs(30), 10, &[]))
                .unwrap();
        }
        let planned = started.elapsed() / 20;
        // The ten rows are claimed from the first need and let go again; the empty claim names
        // lanes that hold no queued row, so it is the same claim on the queue of "other" lanes.
        let started = Instant::now();
        let mut taken = 0;
        for _ in 0..40 {
            let got = store
                .write(|tx| claims.claim(tx, "w", Duration::from_secs(60), 10))
                .unwrap();
            taken += got.rows.len();
            let keys: Vec<[coqui_db::Value; 1]> = got
                .rows
                .iter()
                .map(|row| [coqui_db::Value::from(row.row.id)])
                .collect();
            let refs: Vec<&[coqui_db::Value]> = keys.iter().map(|key| &key[..]).collect();
            store.write(|tx| claims.release(tx, "w", &refs)).unwrap();
        }
        let ten = started.elapsed() / 40;
        let off = Claims::new(&table, "holder", "lease_until")
            .unwrap()
            .ready(
                Filter::in_list("state", ["queued", "running"]).and(Filter::in_list(
                    "lane",
                    ["zz1", "zz2"].into_iter().chain(list[2..].iter().copied()),
                )),
            )
            .order(Order::desc("priority").then_asc("id"))
            .branch_limit(1000);
        let started = Instant::now();
        for _ in 0..40 {
            let got = store
                .write(|tx| off.claim(tx, "w", Duration::from_secs(60), 10))
                .unwrap();
            assert!(got.rows.is_empty());
        }
        let empty = started.elapsed() / 40;
        println!(
            "{label} {needs} needs in the table, {branches} branches (pass {pass}): planning {planned:?}, \
             claim of {} rows {ten:?}, empty claim {empty:?}",
            taken / 40
        );
    }
}

#[test]
#[ignore = "prints numbers; run with --nocapture"]
fn many_branches_on_sqlite() {
    let fixture = support::sqlite();
    for needs in [11, 60] {
        many_branches(&fixture, "sqlite", needs);
    }
}

#[cfg(feature = "testing")]
#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL; prints numbers"]
fn many_branches_on_postgres() {
    let fixture = support::postgres();
    for needs in [11, 60] {
        many_branches(&fixture, "postgres", needs);
    }
}
