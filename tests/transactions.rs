//! Transactions: their isolation, rollback, lone reads, counts and the errors they raise.

#![cfg(any(feature = "sqlite", feature = "testing"))]

mod support;

use std::sync::{Arc, Barrier};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use coqui_db::{Access, Database, Dialect, Error, ErrorKind, Isolation, Value};

/// A failure a caller's own error type holds, as the plan's callers have.
#[derive(Debug)]
enum Failure {
    Sql(Error),
    Mine,
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        Self::Sql(error)
    }
}

fn count(database: &Database, table: &str) -> i64 {
    database
        .read(|tx| tx.query_opt(&format!("SELECT count(*) FROM {table}"), &[]))
        .unwrap()
        .unwrap()
        .int(0)
        .unwrap()
}

on_each_dialect!(a_write_commits_and_a_read_sees_it, |fixture| {
    let database = support::open(&fixture);
    let changed = database
        .write(|tx| {
            tx.execute(
                "INSERT INTO items (id, name, n, score) VALUES ($1, $2, $3, $4)",
                &[1.into(), "first".into(), Some(5_i64).into(), 2.5.into()],
            )
        })
        .unwrap();
    assert_eq!(changed, 1);
    let rows = database
        .read(|tx| {
            tx.query(
                "SELECT id, name, n, score FROM items WHERE id = $1",
                &[1.into()],
            )
        })
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].int(0).unwrap(), 1);
    assert_eq!(rows[0].text(1).unwrap(), "first");
    assert_eq!(rows[0].opt_int(2).unwrap(), Some(5));
    assert_eq!(rows[0].real(3).unwrap(), 2.5);
});

on_each_dialect!(a_failed_write_rolls_everything_back, |fixture| {
    let database = support::open(&fixture);
    let outcome: Result<(), Failure> = database.write(|tx| {
        tx.execute("INSERT INTO items (id, name) VALUES (1, 'gone')", &[])?;
        Err(Failure::Mine)
    });
    assert!(matches!(outcome, Err(Failure::Mine)));
    assert_eq!(count(&database, "items"), 0);

    let outcome: Result<(), Failure> = database.write(|tx| {
        tx.execute("INSERT INTO items (id, name) VALUES (1, 'a')", &[])?;
        tx.execute("INSERT INTO items (id, name) VALUES (2, 'a')", &[])?;
        Ok(())
    });
    assert!(matches!(outcome, Err(Failure::Sql(error)) if error.kind() == ErrorKind::Conflict));
    assert_eq!(
        count(&database, "items"),
        0,
        "the first insert went with the second's failure"
    );
});

on_each_dialect!(
    a_dollar_inside_a_string_a_quoted_name_or_a_comment_is_not_a_parameter,
    |fixture| {
        let database = support::open(&fixture);
        let row = database
            .read(|tx| {
                tx.query_opt(
                    "SELECT '$1', \"x$2\", $1 /* $2 */ FROM (SELECT 7 AS \"x$2\") AS t -- $3",
                    &[Value::from("p")],
                )
            })
            .unwrap()
            .unwrap();
        assert_eq!(row.text(0).unwrap(), "$1");
        assert_eq!(row.int(1).unwrap(), 7);
        assert_eq!(row.text(2).unwrap(), "p");
    }
);

on_each_dialect!(a_parameter_may_be_used_twice_and_out_of_order, |fixture| {
    let database = support::open(&fixture);
    let row = database
        .read(|tx| {
            tx.query_opt(
                "SELECT CAST($2 AS INTEGER) + CAST($2 AS INTEGER), CAST($1 AS INTEGER)",
                &[3.into(), 4.into()],
            )
        })
        .unwrap()
        .unwrap();
    assert_eq!((row.int(0).unwrap(), row.int(1).unwrap()), (8, 3));
});

on_each_dialect!(every_kind_of_value_makes_the_round_trip, |fixture| {
    let database = support::open(&fixture);
    let row = database
        .read(|tx| {
            tx.query_opt(
                "SELECT CAST($1 AS INTEGER), CAST($2 AS DOUBLE PRECISION), CAST($3 AS TEXT), CAST($4 AS INTEGER)",
                &[
                    Value::Int(i64::from(i32::MAX)),
                    Value::Real(0.25),
                    Value::from("héllo"),
                    Value::Null,
                ],
            )
        })
        .unwrap()
        .unwrap();
    assert_eq!(row.int(0).unwrap(), i64::from(i32::MAX));
    assert_eq!(row.real(1).unwrap(), 0.25);
    assert_eq!(row.text(2).unwrap(), "héllo");
    assert_eq!(row.opt_int(3).unwrap(), None);
});

on_each_dialect!(
    a_lone_read_runs_one_statement_and_refuses_a_second,
    |fixture| {
        let database = support::open(&fixture);
        let rows = database.read_one("SELECT 41 + 1", &[]).unwrap();
        assert_eq!(rows[0].int(0).unwrap(), 42);
        let refused: Result<(), Error> = database.read_lone(|tx| {
            tx.query("SELECT 1", &[])?;
            tx.query("SELECT 2", &[])?;
            Ok(())
        });
        assert_eq!(refused.unwrap_err().kind(), ErrorKind::Usage);
    }
);

on_each_dialect!(the_database_counts_transactions_and_statements, |fixture| {
    let database = support::open(&fixture);
    let before = database.stats();
    database
        .read(|tx| {
            tx.query("SELECT 1", &[])?;
            tx.query("SELECT 2", &[])
        })
        .unwrap();
    let after_read = database.stats();
    assert_eq!(after_read.transactions - before.transactions, 1);
    assert_eq!(after_read.statements - before.statements, 2);

    database.read_one("SELECT 3", &[]).unwrap();
    let after_lone = database.stats();
    assert_eq!(
        after_lone.transactions, after_read.transactions,
        "a lone read is no transaction"
    );
    assert_eq!(after_lone.statements - after_read.statements, 1);

    database
        .write(|tx| tx.execute("INSERT INTO counter (id, n) VALUES (1, 0)", &[]))
        .unwrap();
    let after_write = database.stats();
    assert_eq!(after_write.transactions - after_lone.transactions, 1);
    assert_eq!(after_write.statements - after_lone.statements, 1);
});

on_each_dialect!(the_database_clock_is_in_unix_seconds, |fixture| {
    let database = support::open(&fixture);
    let now = database.read(|tx| tx.now()).unwrap();
    let ours = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    assert!((now - ours).abs() < 5.0, "{now} against {ours}");
    let dialect = database.dialect();
    let by_expression = database
        .read(|tx| tx.query_opt(&format!("SELECT {}", dialect.now_expr()), &[]))
        .unwrap()
        .unwrap()
        .real(0)
        .unwrap();
    assert!((by_expression - now).abs() < 5.0);
});

on_each_dialect!(
    the_database_clock_is_one_instant_per_transaction,
    |fixture| {
        let database = support::open(&fixture);
        for access in [Access::Read, Access::Write] {
            let (first, second) = database
                .transaction(access)
                .run(|tx| {
                    let first = tx.now()?;
                    std::thread::sleep(Duration::from_millis(20));
                    Ok::<_, Error>((first, tx.now()?))
                })
                .unwrap();
            assert_eq!(first, second, "two reads 20 ms apart in one transaction");
            std::thread::sleep(Duration::from_millis(20));
            let later = database.read(|tx| tx.now()).unwrap();
            assert!(later > first, "{later} after {first}");
        }
    }
);

on_each_dialect!(
    the_clock_is_read_after_a_wait_for_a_lock_held_by_another,
    |fixture| {
        let holder = support::open(&fixture);
        let waiter = support::open(&fixture);
        holder
            .write(|tx| tx.execute("INSERT INTO counter (id, n) VALUES (1, 0)", &[]))
            .unwrap();
        let postgres = holder.dialect() == Dialect::Postgres;
        // The database's own clock, read as a statement runs, in microseconds since 1970.
        let clock = if postgres {
            "SELECT (extract(epoch FROM clock_timestamp()) * 1000000)::int8"
        } else {
            "SELECT CAST(round(unixepoch('subsec') * 1000) AS INTEGER) * 1000"
        };
        let held = Barrier::new(2);
        let (released, read) = std::thread::scope(|scope| {
            let holding = scope.spawn(|| {
                holder
                    .write(|tx| {
                        // SQLite's write transaction holds the database from its start.
                        if postgres {
                            tx.query("SELECT n FROM counter WHERE id = 1 FOR UPDATE", &[])?;
                        }
                        held.wait();
                        std::thread::sleep(Duration::from_millis(200));
                        tx.query_opt(clock, &[])?.unwrap().int(0)
                    })
                    .unwrap()
            });
            let waiting = scope.spawn(|| {
                held.wait();
                waiter
                    .write(|tx| {
                        // PostgreSQL begins here and waits on the row; SQLite waited to begin.
                        tx.query("SELECT 1", &[])?;
                        if postgres {
                            tx.query("SELECT n FROM counter WHERE id = 1 FOR UPDATE", &[])?;
                        }
                        tx.now()
                    })
                    .unwrap()
            });
            (holding.join().unwrap(), waiting.join().unwrap())
        });
        let released = released as f64 / 1e6;
        assert!(
            read >= released - 1e-6,
            "the waiter read {read}, before the holder let go at {released}"
        );
    }
);

on_each_dialect!(
    a_transaction_is_given_the_access_and_isolation_asked_for,
    |fixture| {
        let database = support::open(&fixture);
        let seen = database
            .transaction(Access::Write)
            .isolation(Isolation::Serializable)
            .run(|tx| {
                Ok::<_, Error>(match tx.dialect() {
                    Dialect::Postgres => Some(
                        tx.query_opt("SHOW transaction_isolation", &[])?
                            .unwrap()
                            .text(0)?,
                    ),
                    _ => None,
                })
            })
            .unwrap();
        if database.dialect() == Dialect::Postgres {
            assert_eq!(seen.as_deref(), Some("serializable"));
        }
        let read = database
            .transaction(Access::Read)
            .isolation(Isolation::ReadCommitted)
            .run(|tx| {
                Ok::<_, Error>(match tx.dialect() {
                    Dialect::Postgres => Some((
                        tx.query_opt("SHOW transaction_isolation", &[])?
                            .unwrap()
                            .text(0)?,
                        tx.query_opt("SHOW transaction_read_only", &[])?
                            .unwrap()
                            .text(0)?,
                    )),
                    _ => None,
                })
            })
            .unwrap();
        if database.dialect() == Dialect::Postgres {
            assert_eq!(read, Some(("read committed".to_owned(), "on".to_owned())));
        }
    }
);

on_each_dialect!(
    six_writers_at_once_all_succeed_and_none_is_lost,
    |fixture| {
        let seed = support::open(&fixture);
        seed.write(|tx| tx.execute("INSERT INTO counter (id, n) VALUES (1, 0)", &[]))
            .unwrap();
        let start = Arc::new(Barrier::new(6));
        let writers: Vec<_> = (0..6)
            .map(|_| {
                let location = fixture.location.clone();
                let start = start.clone();
                std::thread::spawn(move || {
                    let database = Database::builder(location)
                        .schema(support::items_schema())
                        .open()
                        .unwrap();
                    start.wait();
                    for _ in 0..5 {
                        database
                            .write(|tx| {
                                tx.execute("UPDATE counter SET n = n + 1 WHERE id = 1", &[])
                            })
                            .unwrap();
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        let total = seed
            .read(|tx| tx.query_opt("SELECT n FROM counter WHERE id = 1", &[]))
            .unwrap()
            .unwrap()
            .int(0)
            .unwrap();
        assert_eq!(total, 30);
    }
);

on_each_dialect!(
    a_unique_violation_is_a_conflict_whose_message_quotes_no_row,
    |fixture| {
        let database = support::open(&fixture);
        database
            .write(|tx| {
                tx.execute(
                    "INSERT INTO items (id, name) VALUES (1, $1)",
                    &["secret-key-123".into()],
                )
            })
            .unwrap();
        let failure = database
            .write(|tx| {
                tx.execute(
                    "INSERT INTO items (id, name) VALUES (2, $1)",
                    &["secret-key-123".into()],
                )
            })
            .unwrap_err();
        assert_eq!(failure.kind(), ErrorKind::Conflict);
        let message = failure.to_string();
        assert!(!message.contains("secret-key-123"), "{message}");
        assert_eq!(
            std::io::Error::from(failure).kind(),
            std::io::ErrorKind::AlreadyExists
        );
    }
);

on_each_dialect!(a_busy_database_is_timed_out_not_hung, |fixture| {
    let database = Database::builder(fixture.location.clone())
        .schema(support::items_schema())
        .busy_timeout(Duration::from_millis(200))
        .lock_timeout(Duration::from_millis(200))
        .pool_size(2)
        .open()
        .unwrap();
    database
        .write(|tx| tx.execute("INSERT INTO counter (id, n) VALUES (1, 0)", &[]))
        .unwrap();
    let held = Arc::new(Barrier::new(2));
    std::thread::scope(|scope| {
        let holder = scope.spawn(|| {
            database
                .write(|tx| {
                    tx.execute("UPDATE counter SET n = 1 WHERE id = 1", &[])?;
                    held.wait();
                    held.wait();
                    Ok::<_, Error>(())
                })
                .unwrap();
        });
        held.wait();
        let refused = database
            .write(|tx| tx.execute("UPDATE counter SET n = 2 WHERE id = 1", &[]))
            .unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::TimedOut, "{refused}");
        assert_eq!(
            std::io::Error::from(refused).kind(),
            std::io::ErrorKind::TimedOut
        );
        held.wait();
        holder.join().unwrap();
    });
});

#[cfg(feature = "testing")]
mod postgres {
    use super::*;

    fn show(tx: &mut coqui_db::Transaction<'_>, setting: &str) -> Result<String, Error> {
        tx.query_opt(&format!("SHOW {setting}"), &[])?
            .expect("a setting")
            .text(0)
    }

    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn writes_read_committed_and_reads_one_snapshot_whatever_the_server_default() {
        let fixture = support::postgres();
        let location =
            support::with_server_option(&fixture, "default_transaction_isolation%3Dserializable");
        let database = Database::builder(location)
            .schema(support::items_schema())
            .open()
            .unwrap();
        assert_eq!(
            database
                .write(|tx| show(tx, "transaction_isolation"))
                .unwrap(),
            "read committed"
        );
        assert_eq!(
            database
                .read(|tx| Ok::<_, Error>((
                    show(tx, "transaction_isolation")?,
                    show(tx, "transaction_read_only")?
                )))
                .unwrap(),
            ("repeatable read".to_owned(), "on".to_owned())
        );
    }

    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn six_writers_still_succeed_under_a_serializable_server_default() {
        let fixture = support::postgres();
        let location =
            support::with_server_option(&fixture, "default_transaction_isolation%3Dserializable");
        let seed = Database::builder(location.clone())
            .schema(support::items_schema())
            .open()
            .unwrap();
        seed.write(|tx| tx.execute("INSERT INTO counter (id, n) VALUES (1, 0)", &[]))
            .unwrap();
        let writers: Vec<_> = (0..6)
            .map(|_| {
                let location = location.clone();
                std::thread::spawn(move || {
                    let database = Database::builder(location).open().unwrap();
                    for _ in 0..5 {
                        database
                            .write(|tx| {
                                tx.execute("UPDATE counter SET n = n + 1 WHERE id = 1", &[])
                            })
                            .unwrap();
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
        let total = seed
            .read(|tx| tx.query_opt("SELECT n FROM counter WHERE id = 1", &[]))
            .unwrap()
            .unwrap()
            .int(0)
            .unwrap();
        assert_eq!(total, 30);
    }

    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn a_bool_and_a_small_integer_cross_as_integers() {
        let fixture = support::postgres();
        let database = support::open(&fixture);
        let row = database
            .read(|tx| {
                tx.query_opt(
                    "SELECT true, false, 3::int2, $1::bool, $2::int2",
                    &[Value::Int(1), Value::Int(9)],
                )
            })
            .unwrap()
            .unwrap();
        let ints: Vec<i64> = (0..5).map(|index| row.int(index).unwrap()).collect();
        assert_eq!(ints, vec![1, 0, 3, 1, 9]);
    }

    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn a_server_detail_is_never_in_the_message() {
        let fixture = support::postgres();
        let database = support::open(&fixture);
        database
            .write(|tx| {
                tx.execute(
                    "INSERT INTO items (id, name) VALUES (1, 'detail-value-77')",
                    &[],
                )
            })
            .unwrap();
        let failure = database
            .write(|tx| {
                tx.execute(
                    "INSERT INTO items (id, name) VALUES (2, 'detail-value-77')",
                    &[],
                )
            })
            .unwrap_err();
        assert!(
            !failure.to_string().contains("detail-value-77"),
            "{failure}"
        );
    }
}
