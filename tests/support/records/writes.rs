//! Writes without a global lock: `hold` and `require_hold`, the schema version a counter
//! checks, `update_where`, `increment`, `take`, counters, unique constraints outside the key,
//! and expressions over the clock.

use std::sync::Barrier;
use std::sync::atomic::{AtomicUsize, Ordering};

use coqui_db::records::{AnyTable, Expr, floor_microseconds};

use super::*;

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Tally {
    pub key: String,
    pub n: i64,
    pub note: Option<String>,
    pub blob: guatiao::Bytes,
}

fn tally(key: &str, n: i64) -> Tally {
    Tally {
        key: key.to_owned(),
        n,
        note: None,
        blob: guatiao::Bytes(vec![7; 64]),
    }
}

fn tallies(name: &str) -> Table<Tally> {
    Table::new::<Tally>(name).key(&["key"])
}

fn statements(store: &Store) -> u64 {
    store.database().unwrap().stats().statements
}

/// Three tables of one schema that requires `hold`, and one of a schema attached without it.
fn held_store(maker: &dyn Maker) -> (Store, [Table<Tally>; 3], Table<Tally>) {
    let tables = [tallies("held_a"), tallies("held_b"), tallies("held_c")];
    let strict = RecordSchema::builder("strict", 1)
        .table(&tables[0])
        .table(&tables[1])
        .table(&tables[2])
        .require_hold()
        .build()
        .unwrap();
    let loose_table = tallies("loose");
    let loose = named("loose", 1, &[&loose_table]);
    let mut store = maker.store(&strict).expect("the store opens");
    store.attach(&loose).expect("the loose schema attaches");
    (store, tables, loose_table)
}

pub fn hold_takes_every_table_in_one_statement(maker: &dyn Maker) {
    let (store, [a, b, c], loose) = held_store(maker);
    let sent = store
        .write(|tx| {
            let before = statements(&store);
            tx.hold(&[&c, &a, &b, &loose, &a])?;
            let sent = statements(&store) - before;
            tx.put(&a, &tally("x", 1))?;
            tx.put(&loose, &tally("x", 1))?;
            Ok::<_, Error>(sent)
        })
        .unwrap();
    assert_eq!(sent, 1, "one statement holds four tables");
    let revisions = store
        .read(|tx| Ok::<_, Error>((tx.counter(&a)?, tx.counter(&b)?, tx.counter(&loose)?)))
        .unwrap();
    assert_eq!(
        revisions,
        (1, 0, 1),
        "a hold moves no counter; a write does"
    );
}

pub fn require_hold_refuses_every_record_write_without_a_hold(maker: &dyn Maker) {
    let (store, [a, _, _], loose) = held_store(maker);
    let assigned = Table::new::<Queued>("held_queue").assigned_key("id");
    let mut store = store;
    store
        .attach(
            &RecordSchema::builder("strict_queue", 1)
                .table(&assigned)
                .require_hold()
                .build()
                .unwrap(),
        )
        .unwrap();
    store
        .write(|tx| {
            tx.hold(&[&a])?;
            tx.put(&a, &tally("k", 1))
        })
        .unwrap();
    type Write<'w> = Box<dyn Fn(&mut RecordTx<'_>) -> coqui_db::Result<()> + 'w>;
    let key = [text("k")];
    let writes: Vec<(&str, Write<'_>)> = vec![
        (
            "insert",
            Box::new(|tx: &mut RecordTx<'_>| tx.insert(&a, &tally("n", 1)).map(drop)),
        ),
        (
            "insert_at",
            Box::new(|tx: &mut RecordTx<'_>| {
                tx.insert_at(&a, &[text("n")], &tally("n", 1)).map(drop)
            }),
        ),
        (
            "insert_assigned",
            Box::new(|tx: &mut RecordTx<'_>| tx.insert_assigned(&assigned, &queued("q")).map(drop)),
        ),
        (
            "put",
            Box::new(|tx: &mut RecordTx<'_>| tx.put(&a, &tally("k", 2)).map(drop)),
        ),
        (
            "put_at",
            Box::new(|tx: &mut RecordTx<'_>| tx.put_at(&a, &key, &tally("k", 2)).map(drop)),
        ),
        (
            "update_if",
            Box::new(|tx: &mut RecordTx<'_>| tx.update_if(&a, &key, 1, &tally("k", 2)).map(drop)),
        ),
        (
            "delete",
            Box::new(|tx: &mut RecordTx<'_>| tx.delete(&a, &key).map(drop)),
        ),
        (
            "delete_where",
            Box::new(|tx: &mut RecordTx<'_>| tx.delete_where(&a, &Filter::eq("n", 1)).map(drop)),
        ),
        (
            "delete_all",
            Box::new(|tx: &mut RecordTx<'_>| tx.delete_all(&a).map(drop)),
        ),
        (
            "update_where",
            Box::new(|tx: &mut RecordTx<'_>| {
                tx.update_where(&a, &Filter::all(), &[("n", Expr::value(3))])
                    .map(drop)
            }),
        ),
        (
            "increment",
            Box::new(|tx: &mut RecordTx<'_>| tx.increment(&a, &tally("k", 1), "n", 1).map(drop)),
        ),
        (
            "take",
            Box::new(|tx: &mut RecordTx<'_>| {
                tx.take::<Tally>(&a, &Filter::all(), &Order::by_key(), 1)
                    .map(drop)
            }),
        ),
    ];
    assert_eq!(writes.len(), 12);
    for (name, write) in &writes {
        let refused = store
            .write(|tx| {
                let before = statements(&store);
                let refused = write(tx).unwrap_err();
                assert_eq!(statements(&store), before, "{name}: nothing is sent");
                Ok::<_, Error>(refused)
            })
            .unwrap();
        assert_eq!(refused.kind(), ErrorKind::Usage, "{name}: {refused}");
        assert!(
            refused
                .to_string()
                .contains("is written, and this transaction holds []"),
            "{name}: {refused}"
        );
    }
    // A schema attached without the setting keeps first-write order.
    store.write(|tx| tx.put(&loose, &tally("k", 1))).unwrap();
    assert_eq!(store.read(|tx| tx.count(&a, &Filter::all())).unwrap(), 1);
}

pub fn hold_comes_first_once_and_covers_every_write(maker: &dyn Maker) {
    let (store, [a, b, c], loose) = held_store(maker);
    let unheld = store
        .write(|tx| {
            tx.hold(&[&b, &a])?;
            tx.put(&c, &tally("x", 1))
        })
        .unwrap_err();
    assert_eq!(unheld.kind(), ErrorKind::Usage);
    assert!(
        unheld
            .to_string()
            .contains("table held_c is written, and this transaction holds [held_a, held_b]"),
        "{unheld}"
    );
    let unheld_loose = store
        .write(|tx| {
            tx.hold(&[&a])?;
            tx.put(&loose, &tally("x", 1))
        })
        .unwrap_err();
    assert_eq!(unheld_loose.kind(), ErrorKind::Usage, "{unheld_loose}");
    let twice = store
        .write(|tx| {
            tx.hold(&[&a])?;
            tx.hold(&[&b])
        })
        .unwrap_err();
    assert_eq!(twice.kind(), ErrorKind::Usage, "{twice}");
    let late = store
        .write(|tx| {
            tx.put(&loose, &tally("x", 1))?;
            tx.hold(&[&a])
        })
        .unwrap_err();
    assert_eq!(late.kind(), ErrorKind::Usage, "{late}");
    let read = store.read(|tx| tx.hold(&[&a])).unwrap_err();
    assert_eq!(read.kind(), ErrorKind::Usage, "{read}");
    // SQL beside the records runs before and after a hold, and never counts as a write.
    store
        .write(|tx| {
            tx.sql(|sql| sql.batch("CREATE TABLE plain_notes (id INTEGER PRIMARY KEY)"))?;
            tx.sql(|sql| sql.execute("INSERT INTO plain_notes (id) VALUES (1)", &[]))?;
            tx.hold(&[&a, &b])?;
            tx.sql(|sql| sql.execute("INSERT INTO plain_notes (id) VALUES (2)", &[]))?;
            tx.put(&a, &tally("x", 1))?;
            tx.put(&b, &tally("x", 1))
        })
        .unwrap();
    assert_eq!(
        number(
            store.database().unwrap(),
            "SELECT count(*) FROM plain_notes",
            &[]
        ),
        2
    );
}

pub fn a_counter_refuses_a_schema_a_newer_build_migrated(maker: &dyn Maker) {
    let old = tallies("versioned");
    let v1 = named("versioned", 1, &[&old]);
    let a = maker.store(&v1).expect("version 1 opens");
    a.write(|tx| tx.put(&old, &tally("x", 1))).unwrap();
    let new = Table::new::<TallyV2>("versioned").key(&["key"]);
    let v2 = RecordSchema::builder("versioned", 2)
        .table(&new)
        .step(2, Step::add_column("versioned", "extra"))
        .build()
        .unwrap();
    let b = maker.store(&v2).expect("version 2 migrates the database");
    let held = a
        .write(|tx| {
            tx.hold(&[&old])?;
            tx.put(&old, &tally("y", 1))
        })
        .unwrap_err();
    assert_eq!(held.kind(), ErrorKind::SchemaNewer, "{held}");
    let unheld = a.write(|tx| tx.put(&old, &tally("z", 1))).unwrap_err();
    assert_eq!(unheld.kind(), ErrorKind::SchemaNewer, "{unheld}");
    let removed = a
        .write(|tx| tx.delete_where(&old, &Filter::eq("key", "x")))
        .unwrap_err();
    assert_eq!(removed.kind(), ErrorKind::SchemaNewer, "{removed}");
    assert_eq!(
        b.read(|tx| tx.count(&new, &Filter::all())).unwrap(),
        1,
        "nothing was written"
    );
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct TallyV2 {
    pub key: String,
    pub n: i64,
    pub note: Option<String>,
    pub blob: guatiao::Bytes,
    #[map(default = 0)]
    pub extra: i64,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Lease {
    pub key: String,
    pub holder: String,
    pub expires: Timestamp,
    pub until: Option<Timestamp>,
    pub size: f64,
    pub done: bool,
    pub parts: Vec<i64>,
}

fn leases_table(native: bool) -> Table<Lease> {
    let table = Table::new::<Lease>("expiring")
        .key(&["key"])
        .index(&["expires"]);
    if native {
        table.native_timestamp("expires").native_timestamp("until")
    } else {
        table
    }
}

fn lease(key: &str, expires: Timestamp) -> Lease {
    Lease {
        key: key.to_owned(),
        holder: "a".to_owned(),
        expires,
        until: None,
        size: 1.5,
        done: false,
        parts: vec![1],
    }
}

pub fn update_where_refuses_what_it_cannot_set(maker: &dyn Maker) {
    let table = leases_table(false);
    let store = maker.store(&named("refusals", 1, &[&table])).unwrap();
    let refused: Vec<(&str, Vec<(&str, Expr)>)> = vec![
        ("a key column", vec![("key", Expr::value("b"))]),
        ("the revision", vec![(REVISION, Expr::value(1))]),
        ("a nested column", vec![("parts", Expr::null())]),
        (
            "a real into an instant",
            vec![("expires", Expr::value(1.5))],
        ),
        (
            "a real added to an instant",
            vec![("expires", Expr::column("expires").add(Expr::value(1.5)))],
        ),
        (
            "an integer into an instant",
            vec![("expires", Expr::value(5))],
        ),
        (
            "null into a column that may not be empty",
            vec![("holder", Expr::null())],
        ),
        (
            "a column that may be empty into one that may not",
            vec![("expires", Expr::column("until"))],
        ),
        ("text into a number", vec![("size", Expr::value("x"))]),
        (
            "a column set twice",
            vec![("size", Expr::value(1)), ("size", Expr::value(2))],
        ),
        ("no column", vec![]),
        ("an unknown column", vec![("nope", Expr::value(1))]),
        (
            "text that is no instant",
            vec![("expires", Expr::value("soon"))],
        ),
    ];
    for (name, set) in refused {
        let before = statements(&store);
        let error = store
            .write(|tx| tx.update_where(&table, &Filter::all(), &set))
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Usage, "{name}: {error}");
        assert_eq!(statements(&store), before, "{name}: nothing sent");
    }
    let compared = store
        .read(|tx| tx.count(&table, &Expr::column("expires").lt(Expr::column("size"))))
        .unwrap_err();
    assert_eq!(compared.kind(), ErrorKind::Usage, "{compared}");
}

pub fn update_where_sets_columns_from_expressions_and_stamps_the_rows(maker: &dyn Maker) {
    let table = tallies("tally_rows");
    let store = maker.store(&named("tally_rows", 1, &[&table])).unwrap();
    store
        .write(|tx| {
            for (key, n) in [("a", 1), ("b", 2), ("c", 3)] {
                tx.put(&table, &tally(key, n))?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let database = store.database().unwrap();
    let none = store
        .write(|tx| tx.update_where(&table, &Filter::gt("n", 10), &[("n", Expr::value(0))]))
        .unwrap();
    assert_eq!(none, 0);
    assert_eq!(
        counter(database, "tally_rows"),
        1,
        "no row written, the counter stays"
    );
    let written = store
        .write(|tx| {
            tx.update_where(
                &table,
                &Filter::ge("n", 2),
                &[
                    ("n", Expr::column("n").add(Expr::value(10))),
                    ("note", Expr::column("note").coalesce(Expr::value("set"))),
                ],
            )
        })
        .unwrap();
    assert_eq!(written, 2, "the same count on both databases");
    assert_eq!(counter(database, "tally_rows"), 2);
    let rows = store
        .read(|tx| tx.find(&table, &Filter::all(), &Order::by_key(), 10))
        .unwrap();
    let seen: Vec<(i64, Option<&str>, i64, usize)> = rows
        .iter()
        .map(|row| {
            (
                row.row.n,
                row.row.note.as_deref(),
                row.revision,
                row.row.blob.0.len(),
            )
        })
        .collect();
    assert_eq!(
        seen,
        [
            (1, None, 1, 64),
            (12, Some("set"), 2, 64),
            (13, Some("set"), 2, 64)
        ]
    );
    let emptied = store
        .write(|tx| tx.update_where(&table, &Filter::eq("key", "b"), &[("note", Expr::null())]))
        .unwrap();
    assert_eq!(emptied, 1);
    if database.dialect() == coqui_db::Dialect::Postgres {
        assert_eq!(
            number(
                database,
                "SELECT sum(octet_length(blob))::int8 FROM tally_rows",
                &[]
            ),
            3 * 64,
            "a column not set is untouched"
        );
    }
    // A filter compares expressions too.
    let doubled = store
        .read(|tx| {
            tx.count(
                &table,
                &Expr::column("n").gt(Expr::column(REVISION).add(Expr::value(9))),
            )
        })
        .unwrap();
    assert_eq!(doubled, 1, "only c: 13 > 2 + 9");
}

pub fn increment_inserts_then_adds(maker: &dyn Maker) {
    let table = tallies("tally_counts");
    let store = maker.store(&named("tally_counts", 1, &[&table])).unwrap();
    let first = store
        .write(|tx| tx.increment(&table, &tally("hits", 5), "n", 2))
        .unwrap();
    assert_eq!(first, 5, "a missing row is inserted from start");
    let second = store
        .write(|tx| tx.increment(&table, &tally("hits", 5), "n", 2))
        .unwrap();
    assert_eq!(second, 7);
    let stranger = tallies("strangers");
    let rolled_back = store.write(|tx| {
        tx.increment(&table, &tally("hits", 5), "n", 1)?;
        tx.count(&stranger, &Filter::all())
    });
    assert!(rolled_back.is_err());
    let third = store
        .write(|tx| tx.increment(&table, &tally("hits", 5), "n", 1))
        .unwrap();
    assert_eq!(third, 8, "a rollback gives the number back");
    for column in ["key", "note", "blob", "nope"] {
        let refused = store
            .write(|tx| tx.increment(&table, &tally("hits", 5), column, 1))
            .unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Usage, "{column}: {refused}");
    }
}

pub fn take_removes_and_answers_the_rows_it_took(maker: &dyn Maker) {
    let table = tallies("mail");
    let store = maker.store(&named("mail", 1, &[&table])).unwrap();
    store
        .write(|tx| {
            for n in 1..=5 {
                tx.put(&table, &tally(&format!("m{n}"), 10 - n))?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let database = store.database().unwrap();
    let none = store
        .write(|tx| tx.take::<Tally>(&table, &Filter::gt("n", 100), &Order::by_key(), 3))
        .unwrap();
    assert!(none.is_empty());
    assert_eq!(
        counter(database, "mail"),
        1,
        "nothing went, the counter stays"
    );
    let mut taken = store
        .write(|tx| tx.take::<Tally>(&table, &Filter::all(), &Order::asc("n"), 2))
        .unwrap();
    taken.sort_by_key(|row| row.row.n);
    let seen: Vec<(Vec<Value>, i64)> = taken
        .iter()
        .map(|row| (row.key.clone(), row.row.n))
        .collect();
    assert_eq!(seen, [(vec![text("m5")], 5), (vec![text("m4")], 6)]);
    assert_eq!(counter(database, "mail"), 2);
    assert_eq!(
        store.read(|tx| tx.count(&table, &Filter::all())).unwrap(),
        3
    );
}

pub fn counter_of_moves_when_any_table_is_written(maker: &dyn Maker) {
    let tables = [
        tallies("family_a"),
        tallies("family_b"),
        tallies("family_c"),
    ];
    let store = maker
        .store(&named("family", 1, &[&tables[0], &tables[1], &tables[2]]))
        .unwrap();
    let family: Vec<&dyn AnyTable> = tables.iter().map(|table| table as &dyn AnyTable).collect();
    let sum = |store: &Store| store.read(|tx| tx.counter_of(&family)).unwrap();
    assert_eq!(sum(&store), 0);
    store
        .write(|tx| tx.put(&tables[1], &tally("x", 1)))
        .unwrap();
    assert_eq!(sum(&store), 1);
    store
        .read(|tx| tx.count(&tables[2], &Filter::all()))
        .unwrap();
    assert_eq!(sum(&store), 1, "a read moves nothing");
    store
        .write(|tx| {
            tx.put(&tables[2], &tally("x", 1))?;
            tx.put(&tables[2], &tally("y", 1))
        })
        .unwrap();
    assert_eq!(sum(&store), 2, "one transaction moves a table once");
    let own = store
        .write(|tx| {
            tx.put(&tables[0], &tally("x", 1))?;
            Ok::<_, Error>((tx.counter(&tables[0])?, tx.counter_of(&family)?))
        })
        .unwrap();
    assert_eq!(own, (1, 3), "a transaction sees its own counter");
    let stranger = tallies("strangers");
    let refused = store.read(|tx| tx.counter(&stranger)).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Token {
    pub id: i64,
    pub digest: String,
    pub entry: Option<String>,
    pub sender: String,
    pub idem: String,
    pub uses: i64,
}

fn token(id: i64, digest: &str, entry: Option<&str>, sender: &str, idem: &str) -> Token {
    Token {
        id,
        digest: digest.to_owned(),
        entry: entry.map(str::to_owned),
        sender: sender.to_owned(),
        idem: idem.to_owned(),
        uses: 0,
    }
}

fn tokens() -> Table<Token> {
    Table::new::<Token>("tokens")
        .key(&["id"])
        .unique("tokens_entry_key", &["entry"])
        .unique("tokens_digest_key", &["digest"])
        .unique("tokens_sender_idem_key", &["sender", "idem"])
}

pub fn a_unique_refuses_a_duplicate_and_the_transaction_goes_on(maker: &dyn Maker) {
    let table = tokens();
    let other = tallies("beside_tokens");
    let store = maker
        .store(
            &RecordSchema::builder("tokens", 1)
                .table(&table)
                .table(&other)
                .build()
                .unwrap(),
        )
        .unwrap();
    store
        .write(|tx| {
            tx.insert(&table, &token(1, "d1", Some("e1"), "s", "i1"))?;
            // Empty values never collide.
            tx.insert(&table, &token(2, "d2", None, "s", "i2"))?;
            tx.insert(&table, &token(3, "d3", None, "s", "i3"))
        })
        .unwrap();
    type Attempt<'w> = Box<dyn Fn(&mut RecordTx<'_>) -> coqui_db::Result<()> + 'w>;
    let cases: Vec<(&str, &str, Attempt<'_>)> = vec![
        (
            "insert",
            "tokens_digest_key",
            Box::new(|tx: &mut RecordTx<'_>| {
                tx.insert(&table, &token(9, "d1", None, "t", "x")).map(drop)
            }),
        ),
        (
            "insert, the key",
            "",
            Box::new(|tx: &mut RecordTx<'_>| {
                tx.insert(&table, &token(1, "d9", None, "t", "x")).map(drop)
            }),
        ),
        (
            "put",
            "tokens_entry_key",
            Box::new(|tx: &mut RecordTx<'_>| {
                tx.put(&table, &token(2, "d2", Some("e1"), "s", "i2"))
                    .map(drop)
            }),
        ),
        (
            "put of a new row",
            "tokens_sender_idem_key",
            Box::new(|tx: &mut RecordTx<'_>| {
                tx.put(&table, &token(9, "d9", None, "s", "i1")).map(drop)
            }),
        ),
        (
            "update_if",
            "tokens_digest_key",
            Box::new(|tx: &mut RecordTx<'_>| {
                tx.update_if(
                    &table,
                    &[Value::Int(3)],
                    1,
                    &token(3, "d2", None, "s", "i3"),
                )
                .map(drop)
            }),
        ),
        (
            "update_where",
            "tokens_sender_idem_key",
            Box::new(|tx: &mut RecordTx<'_>| {
                tx.update_where(&table, &Filter::eq("id", 3), &[("idem", Expr::value("i2"))])
                    .map(drop)
            }),
        ),
        (
            "increment",
            "tokens_digest_key",
            Box::new(|tx: &mut RecordTx<'_>| {
                tx.increment(&table, &token(9, "d1", None, "t", "x"), "uses", 1)
                    .map(drop)
            }),
        ),
    ];
    for (name, constraint, attempt) in &cases {
        let kept = store
            .write(|tx| {
                let refused = attempt(tx).unwrap_err();
                // The transaction is still usable: other work commits.
                tx.put(&other, &tally(name, 1))?;
                Ok::<_, Error>(refused)
            })
            .unwrap();
        assert_eq!(kept.kind(), ErrorKind::Conflict, "{name}: {kept}");
        let named = (!constraint.is_empty()).then_some(*constraint);
        assert_eq!(kept.constraint(), named, "{name}: {kept}");
        assert!(
            store
                .read(|tx| tx.get(&other, &[text(name)]))
                .unwrap()
                .is_some(),
            "{name}: the other work committed"
        );
    }
    let rows = store
        .read(|tx| tx.find(&table, &Filter::all(), &Order::by_key(), 10))
        .unwrap();
    assert_eq!(rows.len(), 3, "no refused row was written");
    let revisions: Vec<i64> = rows.iter().map(|row| row.revision).collect();
    assert_eq!(revisions, [1, 1, 1]);
    // A transaction that met a refusal moves the counter once with its later writes.
    store
        .write(|tx| {
            assert!(
                tx.put(&table, &token(2, "d2", Some("e1"), "s", "i2"))
                    .is_err()
            );
            tx.put(&table, &token(4, "d4", None, "s", "i4"))
        })
        .unwrap();
    let database = store.database().unwrap();
    assert_eq!(
        number(database, "SELECT max(coqui_db_revision) FROM tokens", &[]),
        counter(database, "tokens"),
        "the row written after a refusal carries the counter"
    );
}

pub fn a_write_to_a_table_without_a_unique_pays_no_savepoint(maker: &dyn Maker) {
    let table = tokens();
    let plain = tallies("plain_rows");
    let store = maker
        .store(
            &RecordSchema::builder("savepoints", 1)
                .table(&table)
                .table(&plain)
                .build()
                .unwrap(),
        )
        .unwrap();
    let postgres = store.database().unwrap().dialect() == coqui_db::Dialect::Postgres;
    let sent = |work: &dyn Fn(&mut RecordTx<'_>) -> coqui_db::Result<()>| {
        store
            .write(|tx| {
                tx.put(&plain, &tally("warm", 1))?;
                tx.put(&table, &token(100, "warm", None, "w", "w"))?;
                let before = statements(&store);
                work(tx)?;
                Ok::<_, Error>(statements(&store) - before)
            })
            .unwrap()
    };
    assert_eq!(
        sent(&|tx: &mut RecordTx<'_>| tx.put(&plain, &tally("x", 1)).map(drop)),
        1
    );
    assert_eq!(
        sent(&|tx: &mut RecordTx<'_>| tx
            .insert(&table, &token(1, "d1", None, "s", "i1"))
            .map(drop)),
        1,
        "an insert asks which constraint only when it wrote nothing"
    );
    assert_eq!(
        sent(&|tx: &mut RecordTx<'_>| tx.put(&table, &token(2, "d2", None, "s", "i2")).map(drop)),
        if postgres { 3 } else { 1 },
        "a put to a table with a unique runs under a savepoint on PostgreSQL"
    );
    assert_eq!(
        sent(&|tx: &mut RecordTx<'_>| tx
            .find::<Token>(&table, &Filter::all(), &Order::by_key(), 5)
            .map(drop)),
        1,
        "a read never pays it"
    );
    assert_eq!(
        sent(&|tx: &mut RecordTx<'_>| tx
            .take::<Token>(&table, &Filter::eq("id", 100), &Order::by_key(), 5)
            .map(drop)),
        1,
        "nor does a removal"
    );
    assert_eq!(
        sent(&|tx: &mut RecordTx<'_>| tx.count(&table, &Filter::all()).map(drop)),
        1
    );
}

pub fn a_unique_serves_lookups_on_its_columns(maker: &dyn Maker) {
    let table = tokens();
    let store = maker.store(&named("lookups", 1, &[&table])).unwrap();
    let database = store.database().unwrap();
    let found = plan(database, "SELECT id FROM tokens WHERE digest = 'd1'");
    assert!(found.contains("tokens_digest_key"), "{found}");
    let leading = plan(database, "SELECT id FROM tokens WHERE sender = 's'");
    assert!(leading.contains("tokens_sender_idem_key"), "{leading}");
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Member {
    pub id: i64,
    pub email: String,
}

fn members(unique: Option<&str>) -> Table<Member> {
    let table = Table::new::<Member>("members").key(&["id"]);
    match unique {
        Some(name) => table.unique(name, &["email"]),
        None => table,
    }
}

fn member(id: i64, email: &str) -> Member {
    Member {
        id,
        email: email.to_owned(),
    }
}

pub fn add_unique_makes_the_constraint_or_refuses_colliding_rows(maker: &dyn Maker) {
    let v1 = members(None);
    let store = maker.store(&named("members", 1, &[&v1])).unwrap();
    store
        .write(|tx| {
            tx.put(&v1, &member(1, "secret@a"))?;
            tx.put(&v1, &member(2, "secret@a"))
        })
        .unwrap();
    drop(store);
    let v2 = members(Some("members_email_key"));
    let lacking = maker.store(&named("members", 2, &[&v2])).unwrap_err();
    assert_eq!(lacking.kind(), ErrorKind::SchemaLacking, "{lacking}");
    assert!(
        lacking.to_string().contains("members_email_key"),
        "{lacking}"
    );
    let with_step = || {
        RecordSchema::builder("members", 2)
            .table(&v2)
            .step(2, Step::add_unique("members", "members_email_key"))
            .build()
            .unwrap()
    };
    let colliding = maker.store(&with_step()).unwrap_err();
    assert_eq!(colliding.kind(), ErrorKind::InvalidData, "{colliding}");
    let message = colliding.to_string();
    assert!(
        message.contains("members") && message.contains("members_email_key"),
        "{message}"
    );
    assert!(!message.contains("secret"), "no value is quoted: {message}");
    let database = maker.database().unwrap();
    database
        .write(|tx| tx.execute("UPDATE members SET email = 'b@b' WHERE id = 2", &[]))
        .unwrap();
    let store = maker
        .store(&with_step())
        .expect("the step makes the constraint");
    let refused = store
        .write(|tx| tx.put(&v2, &member(3, "b@b")))
        .unwrap_err();
    assert_eq!(refused.constraint(), Some("members_email_key"), "{refused}");
    let refused_step = RecordSchema::builder("members", 3)
        .table(&v2)
        .step(3, Step::add_unique("members", "nope"))
        .build()
        .unwrap_err();
    assert_eq!(refused_step.kind(), ErrorKind::Usage, "{refused_step}");
}

/// Each unique constraint and unique index of `table`, by name, with the PostgreSQL index's
/// identity (0 on SQLite).
fn unique_names(database: &coqui_db::Database, table: &str) -> Vec<(String, i64)> {
    let sql = match database.dialect() {
        coqui_db::Dialect::Postgres => {
            "SELECT i.relname::text, i.oid::int8 FROM pg_catalog.pg_index x \
             JOIN pg_catalog.pg_class t ON t.oid = x.indrelid \
             JOIN pg_catalog.pg_class i ON i.oid = x.indexrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace \
             WHERE n.nspname = current_schema() AND t.relname::text = $1 \
             AND x.indisunique AND NOT x.indisprimary ORDER BY 1"
        }
        _ => {
            "SELECT name, 0 FROM pragma_index_list($1) WHERE \"unique\" = 1 AND origin <> 'pk' \
             ORDER BY 1"
        }
    };
    database
        .read_one(sql, &[text(table)])
        .unwrap()
        .iter()
        .map(|row| (row.text(0).unwrap(), row.int(1).unwrap()))
        .collect()
}

pub fn an_identical_unique_is_adopted_and_renamed(maker: &dyn Maker) {
    let database = maker.database().unwrap();
    database
        .write(|tx| {
            tx.batch(
                "CREATE TABLE members (id BIGINT NOT NULL PRIMARY KEY, email TEXT NOT NULL, \
                 CONSTRAINT members_email_key UNIQUE (email))",
            )
        })
        .unwrap();
    if database.dialect() == coqui_db::Dialect::Postgres {
        database
            .write(|tx| tx.batch("ALTER TABLE members ALTER COLUMN email TYPE TEXT COLLATE \"C\""))
            .unwrap();
    }
    let before = unique_names(&database, "members");
    let same = members(Some("members_email_key"));
    let adopting = |version: i64, table: &Table<Member>| {
        RecordSchema::builder("members", version)
            .table(table)
            .existing(0, &["members"])
            .build()
            .unwrap()
    };
    let store = maker
        .store(&adopting(1, &same))
        .expect("the table is adopted");
    let after = unique_names(&database, "members");
    if database.dialect() == coqui_db::Dialect::Postgres {
        assert_eq!(after, before, "the same constraint, its identity kept");
    } else {
        // SQLite keeps the UNIQUE of the table's statement, which it cannot rename, and makes
        // the declared index beside it.
        assert!(
            after.iter().any(|(name, _)| name == "members_email_key"),
            "{after:?}"
        );
    }
    let refused = store
        .write(|tx| {
            tx.put(&same, &member(1, "a"))?;
            tx.put(&same, &member(2, "a"))
        })
        .unwrap_err();
    assert_eq!(refused.constraint(), Some("members_email_key"), "{refused}");
    drop(store);
    if database.dialect() == coqui_db::Dialect::Postgres {
        let renamed = members(Some("members_mail_unique"));
        let store = maker
            .store(&named("members", 1, &[&renamed]))
            .expect("one of the same columns is renamed");
        let after = unique_names(&database, "members");
        assert_eq!(after.len(), 1, "{after:?}");
        assert_eq!(after[0].0, "members_mail_unique");
        assert_eq!(after[0].1, before[0].1, "renamed, not made again");
        let refused = store
            .write(|tx| {
                tx.put(&renamed, &member(1, "a"))?;
                tx.put(&renamed, &member(2, "a"))
            })
            .unwrap_err();
        assert_eq!(
            refused.constraint(),
            Some("members_mail_unique"),
            "{refused}"
        );
    }
}

pub fn a_copy_carries_a_unique_the_new_table_declares(maker: &dyn Maker) {
    let database = maker.database().unwrap();
    // A UNIQUE in the table's own statement: SQLite's sqlite_autoindex_*.
    let collate = if database.dialect() == coqui_db::Dialect::Postgres {
        " COLLATE \"C\""
    } else {
        ""
    };
    database
        .write(|tx| {
            tx.batch(&format!(
                "CREATE TABLE members (id BIGINT NOT NULL PRIMARY KEY, email TEXT{collate} NOT \
                 NULL UNIQUE)"
            ))
        })
        .unwrap();
    let plain = members(None);
    let v1 = RecordSchema::builder("members", 1)
        .table(&plain)
        .existing(1, &["members"])
        .build()
        .unwrap();
    let carried = members(Some("members_email_unique"));
    let v2 = RecordSchema::builder("members", 2)
        .table(&carried)
        .step(2, Step::copy(&plain, "members", Ok))
        .build()
        .unwrap();
    // The schema without a unique opens the table it adopts as it is.
    maker.store(&v1).expect("version 1 adopts the table");
    database
        .write(|tx| tx.execute("INSERT INTO members (id, email) VALUES (1, 'a')", &[]))
        .unwrap();
    let store = maker
        .store(&v2)
        .expect("the copy carries the unique, with no dropping named");
    let names: Vec<String> = unique_names(&database, "members")
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(names, ["members_email_unique"]);
    let refused = store
        .write(|tx| tx.put(&carried, &member(2, "a")))
        .unwrap_err();
    assert_eq!(
        refused.constraint(),
        Some("members_email_unique"),
        "{refused}"
    );
}

pub fn a_copy_whose_rows_collide_on_a_unique_refuses(maker: &dyn Maker) {
    let plain = members(None);
    let store = maker.store(&named("members", 1, &[&plain])).unwrap();
    store
        .write(|tx| {
            tx.put(&plain, &member(1, "a"))?;
            tx.put(&plain, &member(2, "a"))
        })
        .unwrap();
    drop(store);
    let unique = members(Some("members_email_key"));
    let v2 = RecordSchema::builder("members", 2)
        .table(&unique)
        .step(2, Step::copy(&plain, "members", Ok))
        .build()
        .unwrap();
    let refused = maker.store(&v2).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::InvalidData, "{refused}");
    assert!(
        refused.to_string().contains("members_email_key"),
        "{refused}"
    );
    let database = maker.database().unwrap();
    assert_eq!(rows_of(&database, "members"), 2, "every row kept");
}

pub fn unique_build_refusals() {
    #[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
    struct Shapes {
        id: i64,
        a: Option<String>,
        b: String,
        c: String,
        nested: Vec<i64>,
    }
    let base = || Table::new::<Shapes>("shapes").key(&["id"]);
    let refused: Vec<(&str, Table<Shapes>)> = vec![
        (
            "a nullable column among several",
            base().unique("u", &["a", "b"]),
        ),
        ("a nested column", base().unique("u", &["nested"])),
        ("the whole key", base().unique("u", &["id", "b"])),
        ("an unknown column", base().unique("u", &["nope"])),
        ("no column", base().unique("u", &[])),
        ("a reserved name", base().unique("coqui_db_u", &["b"])),
        (
            "a name twice",
            base().unique("u", &["b"]).unique("U", &["a"]),
        ),
        ("a column twice", base().unique("u", &["b", "b"])),
    ];
    for (name, table) in refused {
        let error = RecordSchema::builder("shapes", 1)
            .table(&table)
            .build()
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Usage, "{name}: {error}");
    }
    let other = Table::new::<Shapes>("others")
        .key(&["id"])
        .unique("u", &["b"]);
    let twice = RecordSchema::builder("shapes", 1)
        .table(&base().unique("u", &["b"]))
        .table(&other)
        .build()
        .unwrap_err();
    assert_eq!(twice.kind(), ErrorKind::Usage, "{twice}");
    let as_table = RecordSchema::builder("shapes", 1)
        .table(&base().unique("others", &["b"]))
        .table(&Table::new::<Shapes>("others").key(&["id"]))
        .build()
        .unwrap_err();
    assert_eq!(as_table.kind(), ErrorKind::Usage, "{as_table}");
    for (name, table) in [
        ("one nullable column", base().unique("u", &["a"])),
        ("one column", base().unique("u", &["b"])),
        ("several columns", base().unique("u", &["b", "c"])),
    ] {
        RecordSchema::builder("shapes", 1)
            .table(&table)
            .build()
            .unwrap_or_else(|error| panic!("{name}: {error}"));
    }
}

fn due_store(maker: &dyn Maker, native: bool) -> (Store, Table<Lease>) {
    let table = leases_table(native);
    let store = maker.store(&named("expiring", 1, &[&table])).unwrap();
    (store, table)
}

fn moved(at: Timestamp, nanoseconds: i128) -> Timestamp {
    let total =
        i128::from(at.seconds()) * 1_000_000_000 + i128::from(at.nanoseconds()) + nanoseconds;
    Timestamp::from_unix(
        i64::try_from(total.div_euclid(1_000_000_000)).unwrap(),
        u32::try_from(total.rem_euclid(1_000_000_000)).unwrap(),
    )
    .unwrap()
}

pub fn an_expr_now_sweep_removes_only_what_is_due(maker: &dyn Maker) {
    for native in [false, true] {
        let (store, table) = due_store(maker, native);
        store
            .write(|tx| {
                let now = tx.now()?;
                tx.put(&table, &lease("due", moved(now, -1_000_000)))?;
                tx.put(&table, &lease("later", moved(now, 60_000_000_000)))
            })
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let swept = store
            .write(|tx| tx.delete_where(&table, &Expr::column("expires").lt(Expr::now())))
            .unwrap();
        assert_eq!(swept, 1, "native {native}");
        let left = store
            .read(|tx| tx.find(&table, &Filter::all(), &Order::by_key(), 5))
            .unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].row.key, "later");
        // Due within the next minute and a second, from the clock: the one left.
        let soon = store
            .read(|tx| {
                tx.count(
                    &table,
                    &Expr::column("expires")
                        .le(Expr::now().add(Expr::duration(std::time::Duration::from_secs(61)))),
                )
            })
            .unwrap();
        assert_eq!(soon, 1, "native {native}");
        store.write(|tx| tx.delete_all(&table)).unwrap();
        drop(store);
        maker
            .database()
            .unwrap()
            .write(|tx| {
                tx.batch("DROP TABLE expiring")?;
                tx.execute("DELETE FROM coqui_db_revisions WHERE tbl = 'expiring'", &[])?;
                tx.execute("DELETE FROM coqui_db_schema WHERE name = 'expiring'", &[])
            })
            .unwrap();
    }
}

pub fn expr_now_is_the_transaction_clock_for_every_row(maker: &dyn Maker) {
    for native in [false, true] {
        let (store, table) = due_store(maker, native);
        let start = at(1_000, 0);
        store
            .write(|tx| {
                for n in 0..1000 {
                    tx.put(&table, &lease(&format!("k{n:04}"), start))?;
                }
                Ok::<_, Error>(())
            })
            .unwrap();
        let now = store
            .write(|tx| {
                let written = tx.update_where(
                    &table,
                    &Filter::all(),
                    &[
                        ("expires", Expr::now()),
                        (
                            "until",
                            Expr::column("expires")
                                .add(Expr::duration(std::time::Duration::from_nanos(1_500))),
                        ),
                    ],
                )?;
                assert_eq!(written, 1000);
                tx.now()
            })
            .unwrap();
        let rows = store
            .read(|tx| tx.find(&table, &Filter::all(), &Order::by_key(), 2000))
            .unwrap();
        let stamped: std::collections::BTreeSet<Timestamp> =
            rows.iter().map(|row| row.row.expires).collect();
        assert_eq!(stamped.len(), 1, "one value for every row");
        assert_eq!(
            stamped.into_iter().next(),
            Some(now),
            "the clock tx.now answers"
        );
        let until = rows[0].row.until.expect("until is set");
        let want = moved(start, 1_500);
        let want = if native {
            floor_microseconds(want)
        } else {
            want
        };
        assert_eq!(
            until, want,
            "native {native}: the row as stored before the update"
        );
        let same = store
            .read(|tx| {
                tx.count(
                    &table,
                    &Expr::column("expires").eq(Expr::value(Value::from(now))),
                )
            })
            .unwrap();
        assert_eq!(same, 1000);
        drop(store);
        maker
            .database()
            .unwrap()
            .write(|tx| {
                tx.batch("DROP TABLE expiring")?;
                tx.execute("DELETE FROM coqui_db_revisions WHERE tbl = 'expiring'", &[])?;
                tx.execute("DELETE FROM coqui_db_schema WHERE name = 'expiring'", &[])
            })
            .unwrap();
    }
}

pub fn instant_arithmetic_keeps_nanoseconds_and_refuses_reals(maker: &dyn Maker) {
    let (store, table) = due_store(maker, false);
    let exact = at(1_700_000_000, 123_456_789);
    store
        .write(|tx| tx.put(&table, &lease("a", exact)))
        .unwrap();
    let found = store
        .read(|tx| {
            tx.count(
                &table,
                &Expr::column("expires").eq(Expr::value(Value::from(exact))),
            )
        })
        .unwrap();
    assert_eq!(found, 1, "a nanosecond instant is found by eq");
    let finer = store
        .read(|tx| {
            tx.count(
                &table,
                &Expr::column("expires")
                    .sub(Expr::duration(std::time::Duration::from_nanos(123_456_790)))
                    .lt(Expr::value("2023-11-14T22:13:20Z")),
            )
        })
        .unwrap();
    assert_eq!(finer, 1, "a borrow below the second");
    let carried = store
        .read(|tx| {
            tx.count(
                &table,
                &Expr::column("expires")
                    .add(Expr::duration(std::time::Duration::from_millis(900)))
                    .gt(Expr::value("2023-11-14T22:13:21Z")),
            )
        })
        .unwrap();
    assert_eq!(
        carried, 1,
        "nanoseconds past a second carry into the seconds"
    );
    let span = store
        .read(|tx| {
            tx.count(
                &table,
                &Expr::column("expires")
                    .sub(Expr::value(Value::from(at(1_700_000_000, 0))))
                    .eq(Expr::value(123_456_789)),
            )
        })
        .unwrap();
    assert_eq!(span, 1, "an instant minus an instant is nanoseconds");
    let real = store
        .read(|tx| {
            tx.count(
                &table,
                &Expr::column("expires")
                    .add(Expr::value(0.5))
                    .lt(Expr::now()),
            )
        })
        .unwrap_err();
    assert_eq!(real.kind(), ErrorKind::Usage, "{real}");
}

/// PostgreSQL's plan for `query` once prepared with one text parameter, `value`.
fn prepared_plan(database: &coqui_db::Database, query: &str, values: &str) -> String {
    database
        .write(|tx| {
            tx.batch("SET LOCAL enable_seqscan = off")?;
            tx.batch(&format!("PREPARE swept AS {query}"))?;
            let lines = tx
                .query(&format!("EXPLAIN EXECUTE swept({values})"), &[])?
                .iter()
                .map(|row| row.text(0))
                .collect::<coqui_db::Result<Vec<String>>>()?;
            tx.batch("DEALLOCATE swept")?;
            Ok::<_, Error>(lines.join("\n"))
        })
        .unwrap()
}

pub fn an_expr_now_comparison_uses_the_column_index(maker: &dyn Maker) {
    let (store, _table) = due_store(maker, true);
    let database = store.database().unwrap();
    // The forms the store renders for `expires < now()`: a Timestamp against its text, and a
    // TimeSpec as the row of its two columns.
    let native = prepared_plan(
        database,
        "SELECT key FROM expiring WHERE \"expires\" < $1::text::timestamptz",
        "'2026-01-01 00:00:00+00'",
    );
    assert!(native.contains("Index"), "{native}");
    drop(store);
    maker
        .database()
        .unwrap()
        .write(|tx| {
            tx.batch("DROP TABLE expiring")?;
            tx.execute("DELETE FROM coqui_db_revisions WHERE tbl = 'expiring'", &[])?;
            tx.execute("DELETE FROM coqui_db_schema WHERE name = 'expiring'", &[])
        })
        .unwrap();
    let (store, _table) = due_store(maker, false);
    let database = store.database().unwrap();
    let spec = prepared_plan(
        database,
        "SELECT key FROM expiring WHERE (\"expires\", \"expires_nsec\") < ($1::int8, $2::int8)",
        "1700000000, 5",
    );
    assert!(spec.contains("Index"), "{spec}");
}

pub fn two_increments_answer_every_number_once(maker: &dyn Maker) {
    let table = tallies("raced_counts");
    let schema = named("raced_counts", 1, &[&table]);
    let stores = [maker.store(&schema).unwrap(), maker.store(&schema).unwrap()];
    let rounds = 200;
    let answers: Vec<i64> = std::thread::scope(|scope| {
        let workers: Vec<_> = stores
            .iter()
            .map(|store| {
                let table = &table;
                scope.spawn(move || {
                    (0..rounds)
                        .map(|_| {
                            store
                                .write(|tx| tx.increment(table, &tally("n", 1), "n", 1))
                                .unwrap()
                        })
                        .collect::<Vec<i64>>()
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap())
            .collect()
    });
    let mut sorted = answers;
    sorted.sort_unstable();
    assert_eq!(
        sorted,
        (1..=2 * rounds).collect::<Vec<i64>>(),
        "no gap, no repeat"
    );
}

pub fn two_takes_share_the_mail_and_never_take_one_twice(maker: &dyn Maker) {
    let table = tallies("raced_mail");
    let schema = named("raced_mail", 1, &[&table]);
    let stores = [maker.store(&schema).unwrap(), maker.store(&schema).unwrap()];
    stores[0]
        .write(|tx| {
            for n in 0..50 {
                tx.put(&table, &tally(&format!("m{n:02}"), n))?;
            }
            Ok::<_, Error>(())
        })
        .unwrap();
    let taken: Vec<String> = std::thread::scope(|scope| {
        let workers: Vec<_> = stores
            .iter()
            .map(|store| {
                let table = &table;
                scope.spawn(move || {
                    let mut mine = Vec::new();
                    loop {
                        let took = store
                            .write(|tx| {
                                tx.take::<Tally>(table, &Filter::all(), &Order::asc("n"), 1)
                            })
                            .unwrap();
                        if took.is_empty() {
                            let left = store.read(|tx| tx.count(table, &Filter::all())).unwrap();
                            assert_eq!(left, 0, "a taker stops only when nothing is left");
                            break;
                        }
                        mine.extend(took.into_iter().map(|row| row.row.key));
                    }
                    mine
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap())
            .collect()
    });
    let distinct: std::collections::BTreeSet<&String> = taken.iter().collect();
    assert_eq!(taken.len(), 50, "every mail taken once");
    assert_eq!(distinct.len(), 50);
    assert_eq!(
        stores[0]
            .read(|tx| tx.count(&table, &Filter::all()))
            .unwrap(),
        0
    );
}

pub fn a_held_count_then_insert_keeps_its_cap(maker: &dyn Maker) {
    let table = tallies("capped");
    let schema = RecordSchema::builder("capped", 1)
        .table(&table)
        .require_hold()
        .build()
        .unwrap();
    let stores = [maker.store(&schema).unwrap(), maker.store(&schema).unwrap()];
    let added = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for (side, store) in stores.iter().enumerate() {
            let (table, added) = (&table, &added);
            scope.spawn(move || {
                for n in 0..100 {
                    let wrote = store
                        .write(|tx| {
                            tx.hold(&[table])?;
                            if tx.count(table, &Filter::all())? >= 10 {
                                return Ok::<_, Error>(false);
                            }
                            tx.insert(table, &tally(&format!("{side}-{n}"), 1))?;
                            Ok(true)
                        })
                        .unwrap();
                    if wrote {
                        added.fetch_add(1, Ordering::SeqCst);
                    }
                }
            });
        }
    });
    assert_eq!(added.load(Ordering::SeqCst), 10);
    assert_eq!(
        stores[0]
            .read(|tx| tx.count(&table, &Filter::all()))
            .unwrap(),
        10
    );
}

pub fn two_held_elections_have_one_winner(maker: &dyn Maker) {
    let table = tallies("elected");
    let schema = named("elected", 1, &[&table]);
    let stores = [maker.store(&schema).unwrap(), maker.store(&schema).unwrap()];
    for round in 0..200 {
        let meet = Barrier::new(2);
        let won: Vec<bool> = std::thread::scope(|scope| {
            let voters: Vec<_> = stores
                .iter()
                .enumerate()
                .map(|(side, store)| {
                    let (table, meet) = (&table, &meet);
                    scope.spawn(move || {
                        meet.wait();
                        store
                            .write(|tx| {
                                tx.hold(&[table])?;
                                let key = format!("round{round}");
                                if tx.get(table, &[text(&key)])?.is_some() {
                                    return Ok::<_, Error>(false);
                                }
                                tx.put(table, &tally(&key, i64::try_from(side).unwrap()))?;
                                Ok(true)
                            })
                            .unwrap()
                    })
                })
                .collect();
            voters
                .into_iter()
                .map(|voter| voter.join().unwrap())
                .collect()
        });
        assert_eq!(
            won.iter().filter(|won| **won).count(),
            1,
            "round {round}: {won:?}"
        );
    }
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct Brief {
    pub id: String,
    pub state: String,
}

#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
pub struct BriefLease {
    pub brief: String,
    pub holder: String,
    pub expires: Timestamp,
}

/// The counterexample a hold closes: B's recover reads an expired lease, C's hand-over commits
/// a new one, and B's unconditional requeue would wipe it, running the brief twice.
pub fn a_held_recover_never_wipes_a_lease_handed_over(maker: &dyn Maker) {
    let briefs = Table::new::<Brief>("briefs").key(&["id"]);
    let leases = Table::new::<BriefLease>("brief_leases").key(&["brief"]);
    let schema = RecordSchema::builder("briefs", 1)
        .table(&briefs)
        .table(&leases)
        .require_hold()
        .build()
        .unwrap();
    let recoverer = maker.store(&schema).unwrap();
    let handler = maker.store(&schema).unwrap();
    let forgotten = recoverer
        .write(|tx| tx.update_where(&briefs, &Filter::all(), &[("state", Expr::value("new"))]))
        .unwrap_err();
    assert_eq!(
        forgotten.kind(),
        ErrorKind::Usage,
        "a recover without a hold is refused"
    );
    for round in 0..200 {
        recoverer
            .write(|tx| {
                tx.hold(&[&briefs, &leases])?;
                let expired = moved(tx.now()?, -1_000_000_000);
                tx.put(
                    &briefs,
                    &Brief {
                        id: "b".into(),
                        state: "leased".into(),
                    },
                )?;
                tx.put(
                    &leases,
                    &BriefLease {
                        brief: "b".into(),
                        holder: "old".into(),
                        expires: expired,
                    },
                )?;
                Ok::<_, Error>(())
            })
            .unwrap();
        let read = Barrier::new(2);
        std::thread::scope(|scope| {
            let (briefs, leases, read) = (&briefs, &leases, &read);
            scope.spawn(|| {
                recoverer
                    .write(|tx| {
                        tx.hold(&[briefs, leases])?;
                        let now = tx.now()?;
                        let lease = tx.get(leases, &[text("b")])?;
                        if round % 2 == 0 {
                            read.wait();
                            std::thread::sleep(std::time::Duration::from_millis(2));
                        }
                        if lease.is_some_and(|lease| lease.row.expires < now) {
                            tx.update_where(
                                briefs,
                                &Filter::eq("id", "b"),
                                &[("state", Expr::value("new"))],
                            )?;
                            tx.delete(leases, &[text("b")])?;
                        }
                        Ok::<_, Error>(())
                    })
                    .unwrap();
                if round % 2 != 0 {
                    read.wait();
                }
            });
            scope.spawn(|| {
                read.wait();
                handler
                    .write(|tx| {
                        tx.hold(&[briefs, leases])?;
                        let expires = moved(tx.now()?, 60_000_000_000);
                        tx.put(
                            leases,
                            &BriefLease {
                                brief: "b".into(),
                                holder: "C".into(),
                                expires,
                            },
                        )?;
                        tx.update_where(
                            briefs,
                            &Filter::eq("id", "b"),
                            &[("state", Expr::value("leased"))],
                        )
                    })
                    .unwrap();
            });
        });
        let (brief, lease) = recoverer
            .read(|tx| {
                Ok::<_, Error>((
                    tx.get(&briefs, &[text("b")])?,
                    tx.get(&leases, &[text("b")])?,
                ))
            })
            .unwrap();
        let brief = brief.expect("the brief stays").row;
        let lease = lease.expect("round {round}: C's lease is never wiped").row;
        assert_eq!(lease.holder, "C", "round {round}");
        assert_eq!(
            brief.state, "leased",
            "round {round}: never both requeued and leased"
        );
    }
}

fn purge_tables() -> Vec<Table<Tally>> {
    (0..14)
        .map(|n| tallies(&format!("purged_{n:02}")))
        .collect()
}

/// A purge writing 14 tables against claims writing 2 of them in the other order.
fn purge_against_claims(maker: &dyn Maker, held: bool) -> usize {
    let tables = purge_tables();
    let schema = tables
        .iter()
        .fold(RecordSchema::builder("purged", 1), |schema, table| {
            schema.table(table)
        })
        .build()
        .unwrap();
    let purger = maker.store(&schema).unwrap();
    let claimer = maker.store(&schema).unwrap();
    let all: Vec<&dyn AnyTable> = tables.iter().map(|table| table as &dyn AnyTable).collect();
    let attempts = AtomicUsize::new(0);
    let rounds = if held { 50 } else { 3 };
    for round in 0..rounds {
        let meet = Barrier::new(2);
        std::thread::scope(|scope| {
            let (tables, all, attempts, meet) = (&tables, &all, &attempts, &meet);
            let (purger, claimer) = (&purger, &claimer);
            scope.spawn(move || {
                let mut tries = 0;
                purger
                    .write(|tx| {
                        tries += 1;
                        attempts.fetch_add(1, Ordering::SeqCst);
                        if held {
                            tx.hold(all)?;
                        }
                        for (n, table) in tables.iter().enumerate() {
                            if n == 9 && !held && tries == 1 {
                                meet.wait();
                            }
                            tx.put(table, &tally(&format!("r{round}"), 1))?;
                        }
                        Ok::<_, Error>(())
                    })
                    .unwrap();
            });
            scope.spawn(move || {
                let mut tries = 0;
                claimer
                    .write(|tx| {
                        tries += 1;
                        attempts.fetch_add(1, Ordering::SeqCst);
                        if held {
                            tx.hold(&[&tables[3], &tables[9]])?;
                        }
                        tx.put(&tables[9], &tally(&format!("c{round}"), 1))?;
                        if !held && tries == 1 {
                            meet.wait();
                        }
                        tx.put(&tables[3], &tally(&format!("c{round}"), 1))
                    })
                    .unwrap();
            });
        });
    }
    attempts.load(Ordering::SeqCst) - 2 * rounds
}

pub fn writers_that_hold_what_they_write_never_deadlock(maker: &dyn Maker) {
    let retried = purge_against_claims(maker, false);
    assert!(
        retried > 0,
        "without hold the probe deadlocks and one writer runs again"
    );
    let database = maker.database().unwrap();
    database
        .write(|tx| {
            for table in purge_tables() {
                tx.batch(&format!("DROP TABLE {}", table.name()))?;
            }
            tx.execute("DELETE FROM coqui_db_revisions WHERE owner = 'purged'", &[])?;
            tx.execute("DELETE FROM coqui_db_schema WHERE name = 'purged'", &[])
        })
        .unwrap();
    assert_eq!(purge_against_claims(maker, true), 0, "no writer runs again");
}
