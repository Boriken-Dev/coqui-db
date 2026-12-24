//! Stores opened by processes of their own: several at one moment on a new store and on an older
//! one, one started again and again, and one that dies before its open ends.
//!
//! A process is this test binary run again for the one test [`a_process_of_these_tests`], told by
//! environment variables what to open.

#![cfg(all(feature = "records", any(feature = "sqlite", feature = "testing")))]

mod support;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use coqui_db::records::{Filter, RecordSchema, Step, Store, Table};
use coqui_db::{Database, Location, Settings};
use support::Fixture;

const LOCATION: &str = "COQUI_DB_TEST_PROCESS_LOCATION";
const OPENS: &str = "COQUI_DB_TEST_PROCESS_OPENS";
const GATE: &str = "COQUI_DB_TEST_PROCESS_GATE";

const ROWS: i64 = 40;

#[derive(guatiao::ToValue, guatiao::FromValue, guatiao::Schema, Debug, Clone, PartialEq)]
struct Line {
    id: i64,
    text: String,
}

fn first() -> Table<Line> {
    Table::new::<Line>("first").key(&["id"]).index(&["text"])
}

fn second() -> Table<Line> {
    Table::new::<Line>("second").key(&["id"])
}

fn version_1() -> RecordSchema {
    RecordSchema::builder("lines", 1)
        .table(&first())
        .table(&second())
        .build()
        .unwrap()
}

/// Version 2: every row of both tables copied, `first` before `second`. `at_row` is told of each
/// row, counted over both.
fn version_2(at_row: impl Fn(usize) + Send + Sync + 'static) -> RecordSchema {
    let rows = Arc::new(AtomicUsize::new(0));
    let at_row = Arc::new(at_row);
    let step = |table: &Table<Line>, name: &str| {
        let (rows, at_row) = (rows.clone(), at_row.clone());
        Step::copy(table, name, move |row| {
            at_row(rows.fetch_add(1, Ordering::SeqCst) + 1);
            Ok(row)
        })
    };
    RecordSchema::builder("lines", 2)
        .table(&first())
        .table(&second())
        .step(2, step(&first(), "first"))
        .step(2, step(&second(), "second"))
        .build()
        .unwrap()
}

/// What a process of these tests runs; run with the others, with nothing to open, it is done.
#[test]
fn a_process_of_these_tests() {
    let Ok(opens) = std::env::var(OPENS) else {
        return;
    };
    let location = Location::parse(&std::env::var(LOCATION).unwrap()).unwrap();
    if let Ok(gate) = std::env::var(GATE) {
        while !Path::new(&gate).exists() {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    let copied = Arc::new(AtomicUsize::new(0));
    let schema = match opens.as_str() {
        "version 1" => version_1(),
        "version 2" => {
            let copied = copied.clone();
            version_2(move |_| {
                copied.fetch_add(1, Ordering::SeqCst);
            })
        }
        // The last row of the last table: every table is made and `first` whole by then.
        "version 2 and dies" => version_2(|row| {
            if row == 2 * ROWS as usize {
                std::process::abort();
            }
        }),
        other => panic!("nothing opens {other}"),
    };
    let store = Store::open(location, &schema, Settings::default()).expect("the store opens");
    let statements = store.database().unwrap().stats().statements;
    let kept = store
        .read(|tx| {
            Ok::<_, coqui_db::Error>((
                tx.count(&first(), &Filter::all())?,
                tx.count(&second(), &Filter::all())?,
            ))
        })
        .expect("the store reads");
    println!(
        "\nopened: {statements} {} {} {}",
        copied.load(Ordering::SeqCst),
        kept.0,
        kept.1
    );
}

fn start(fixture: &Fixture, opens: &str, gate: Option<&Path>) -> Child {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "a_process_of_these_tests", "--nocapture"])
        .env(LOCATION, fixture.location.as_str())
        .env(OPENS, opens)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(gate) = gate {
        command.env(GATE, gate);
    }
    command.spawn().expect("the test binary runs again")
}

/// What a process that opened its store said: the statements its open sent, the rows it copied,
/// and the rows of each table it then counted.
fn said(output: &Output) -> [u64; 4] {
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{text}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix("opened: "))
        .unwrap_or_else(|| panic!("no answer in {text}"));
    let numbers: Vec<u64> = line
        .split_whitespace()
        .map(|number| number.parse().unwrap())
        .collect();
    numbers.try_into().unwrap()
}

fn open_once(fixture: &Fixture, opens: &str) -> [u64; 4] {
    said(&start(fixture, opens, None).wait_with_output().unwrap())
}

/// Starts a process per entry of `opens`, lets them all go at one moment, and answers what each
/// said.
fn at_once(fixture: &Fixture, opens: &[&str]) -> Vec<[u64; 4]> {
    let directory = tempfile::tempdir().unwrap();
    let gate: PathBuf = directory.path().join("go");
    let children: Vec<Child> = opens
        .iter()
        .map(|opens| start(fixture, opens, Some(&gate)))
        .collect();
    std::thread::sleep(Duration::from_millis(300));
    std::fs::write(&gate, "").unwrap();
    children
        .into_iter()
        .map(|child| said(&child.wait_with_output().unwrap()))
        .collect()
}

/// A store at version 1 with rows in both tables.
fn older_store(fixture: &Fixture) {
    let store = Store::open(fixture.location.clone(), &version_1(), Settings::default()).unwrap();
    store
        .write(|tx| {
            for id in 1..=ROWS {
                let line = Line {
                    id,
                    text: format!("line {id}"),
                };
                tx.insert(&first(), &line)?;
                tx.insert(&second(), &line)?;
            }
            Ok::<_, coqui_db::Error>(())
        })
        .unwrap();
}

/// The version kept and whether a digest is.
fn kept(fixture: &Fixture) -> (i64, Option<String>) {
    let database = Database::builder(fixture.location.clone()).open().unwrap();
    let rows = database
        .read_one("SELECT version, digest FROM coqui_db_schema", &[])
        .unwrap();
    (rows[0].int(0).unwrap(), rows[0].opt_text(1).unwrap())
}

on_each_dialect!(
    processes_that_open_a_new_store_at_once_all_open_it,
    |fixture| {
        for answer in at_once(&fixture, &["version 1"; 6]) {
            assert_eq!(answer[2..], [0, 0]);
        }
        let [statements, ..] = open_once(&fixture, "version 1");
        assert_eq!(statements, 1);
    }
);

on_each_dialect!(
    processes_that_open_an_older_store_at_once_bring_it_up_once,
    |fixture| {
        older_store(&fixture);
        let rows = ROWS as u64;
        let answers = at_once(&fixture, &["version 2"; 8]);
        for answer in &answers {
            assert_eq!(answer[2..], [rows, rows]);
        }
        let mut copied: Vec<u64> = answers.iter().map(|answer| answer[1]).collect();
        copied.sort_unstable();
        assert_eq!(
            copied,
            [0, 0, 0, 0, 0, 0, 0, 2 * rows],
            "one process copied"
        );
        assert_eq!(open_once(&fixture, "version 2")[0], 1);
    }
);

on_each_dialect!(
    a_program_that_starts_again_asks_one_question_from_the_second_start_on,
    |fixture| {
        assert!(open_once(&fixture, "version 1")[0] > 1);
        for _ in 0..3 {
            assert_eq!(open_once(&fixture, "version 1")[0], 1);
        }
    }
);

on_each_dialect!(
    a_process_that_dies_before_its_open_ends_leaves_no_digest_of_it,
    |fixture| {
        older_store(&fixture);
        let before = kept(&fixture);
        assert!(before.1.is_some());
        let died = start(&fixture, "version 2 and dies", None)
            .wait_with_output()
            .unwrap();
        assert!(!died.status.success());
        assert_eq!(kept(&fixture), before, "the open left nothing");
        let rows = ROWS as u64;
        let [_, copied, one, other] = open_once(&fixture, "version 2");
        assert_eq!([copied, one, other], [2 * rows, rows, rows]);
        assert_eq!(kept(&fixture).0, 2);
        assert_eq!(open_once(&fixture, "version 2")[0], 1);
    }
);
