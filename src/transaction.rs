// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! An open transaction, and the choices that start one.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::dialect::Dialect;
use crate::error::{Error, ErrorKind, Result};
use crate::value::{Answer, Row, Value};

/// What a transaction may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Access {
    /// Reads only. PostgreSQL enforces it (`READ ONLY`).
    Read,
    /// Reads and writes.
    Write,
}

/// How far a transaction is kept from the others, as PostgreSQL knows the levels. SQLite takes
/// any of them and stays serializable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Isolation {
    /// Each statement sees what was committed before it began.
    ReadCommitted,
    /// Every statement sees one snapshot.
    RepeatableRead,
    /// As if transactions ran one at a time; one may fail and need running again.
    Serializable,
}

/// How much a database has been asked of: transactions, and statements run in them or alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Stats {
    /// The transactions begun. A lone read is not one.
    pub transactions: u64,
    /// The statements run, in a transaction or alone.
    pub statements: u64,
}

/// The counters a database keeps and its transactions bump.
#[derive(Debug, Default)]
pub(crate) struct Counters {
    transactions: AtomicU64,
    statements: AtomicU64,
}

impl Counters {
    pub(crate) fn transaction(&self) {
        self.transactions.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn statement(&self) {
        self.statements.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn read(&self) -> Stats {
        Stats {
            transactions: self.transactions.load(Ordering::Relaxed),
            statements: self.statements.load(Ordering::Relaxed),
        }
    }
}

/// A row being read, while the database still holds it: what [`Transaction::scan`] gives.
#[cfg(feature = "records")]
pub(crate) trait Scanned {
    /// The bytes of column `index`, not copied; `None` when it is empty or of another type.
    fn bytes(&self, index: usize) -> Option<&[u8]>;
    /// The value of column `index`.
    fn value(&self, index: usize) -> Result<Value>;
}

pub(crate) enum Inner<'a> {
    #[cfg(feature = "sqlite")]
    Sqlite(rusqlite::Transaction<'a>),
    #[cfg(feature = "postgres")]
    Postgres(crate::postgres::Tx<'a>),
}

/// An open transaction, which a statement runs in.
///
/// Statements are written with `$n` parameters on both databases. A transaction is committed
/// when the work that was given it returns `Ok`, and rolled back when it returns `Err`.
pub struct Transaction<'a> {
    pub(crate) inner: Inner<'a>,
    pub(crate) counters: &'a Counters,
    /// For a lone read: the statements it has run. It may run one.
    pub(crate) lone: Option<u32>,
    pub(crate) access: Access,
    /// The first statement the database failed: its kind and message.
    pub(crate) failed: Option<(ErrorKind, String)>,
    /// The database's clock as this transaction read it, in nanoseconds since 1970.
    pub(crate) clock: Option<i64>,
}

impl core::fmt::Debug for Transaction<'_> {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("Transaction")
            .field("dialect", &self.dialect())
            .field("access", &self.access)
            .finish_non_exhaustive()
    }
}

impl Transaction<'_> {
    /// The dialect of the database the transaction runs in.
    #[must_use]
    pub fn dialect(&self) -> Dialect {
        match &self.inner {
            #[cfg(feature = "sqlite")]
            Inner::Sqlite(_) => Dialect::Sqlite,
            #[cfg(feature = "postgres")]
            Inner::Postgres(_) => Dialect::Postgres,
        }
    }

    /// Counts a statement, and refuses the second of a lone read.
    fn counted(&mut self) -> Result<()> {
        self.counters.statement();
        if let Some(ran) = &mut self.lone {
            *ran += 1;
            if *ran > 1 {
                return Err(Error::usage(
                    "a read of one statement ran a second; reads of several take `read`",
                ));
            }
        }
        Ok(())
    }

    /// The database's clock, in Unix seconds: one clock for everyone using the database,
    /// whatever their own clocks say.
    ///
    /// One instant per transaction, the same on both databases: the clock as the first call in
    /// the transaction reads it (PostgreSQL's `clock_timestamp()`, SQLite's `unixepoch`). Every
    /// later call answers the same, so a lease or claim is judged and written at one instant, and
    /// a `ttl` counts from it. A transaction that waits on a lock before its first call reads the
    /// clock after the wait: call it once the transaction holds what it decides on. SQLite's clock
    /// counts milliseconds and PostgreSQL's microseconds.
    ///
    /// # Errors
    ///
    /// When the database cannot be asked.
    pub fn now(&mut self) -> Result<f64> {
        let clock = self.clock()?;
        let below = clock.rem_euclid(1_000_000_000);
        Ok((clock - below) as f64 / 1e9 + below as f64 / 1e9)
    }

    /// The database's clock in nanoseconds since 1970-01-01T00:00:00Z, read once per
    /// transaction; see [`now`](Self::now).
    pub(crate) fn clock(&mut self) -> Result<i64> {
        if let Some(clock) = self.clock {
            return Ok(clock);
        }
        // Scaled to nanoseconds by the database, with no double in between. PostgreSQL's
        // `transaction_timestamp()` is the transaction's start, which a wait for a lock leaves
        // behind; `clock_timestamp()` is the clock when this statement reads it.
        let sql = match self.dialect() {
            Dialect::Postgres => {
                "SELECT (extract(epoch FROM clock_timestamp()) * 1000000)::int8 * 1000"
            }
            _ => "SELECT CAST(round(unixepoch('subsec') * 1000) AS INTEGER) * 1000000",
        };
        let clock = self
            .query_opt(sql, &[])?
            .ok_or_else(|| Error::invalid_data("the database returned no time"))?
            .int(0)?;
        self.clock = Some(clock);
        Ok(clock)
    }

    /// Runs one statement and returns how many rows it changed.
    ///
    /// # Errors
    ///
    /// The database's own, with the kind it maps to (`Conflict` for a unique violation,
    /// `TimedOut` for a lock that was not freed in time); `Usage` for a second statement of a
    /// lone read.
    pub fn execute(&mut self, sql: &str, params: &[Value]) -> Result<u64> {
        self.counted()?;
        let result = match &mut self.inner {
            #[cfg(feature = "sqlite")]
            Inner::Sqlite(transaction) => crate::sqlite::execute(transaction, sql, params),
            #[cfg(feature = "postgres")]
            Inner::Postgres(transaction) => transaction.execute(sql, params),
        };
        self.noted(result)
    }

    /// Runs one query and returns every row.
    ///
    /// # Errors
    ///
    /// As [`execute`](Self::execute), and `InvalidData` for a column of a type `Value` has no
    /// form for.
    pub fn query(&mut self, sql: &str, params: &[Value]) -> Result<Vec<Row>> {
        self.counted()?;
        let result = match &mut self.inner {
            #[cfg(feature = "sqlite")]
            Inner::Sqlite(transaction) => crate::sqlite::query(transaction, sql, params),
            #[cfg(feature = "postgres")]
            Inner::Postgres(transaction) => transaction.query(sql, params),
        };
        self.noted(result)
    }

    /// Runs one query and gives `visit` each row as it is read, so an answer of any size is never
    /// held whole. The outer result is the database's, as [`query`](Self::query) gives it; the
    /// inner one is `visit`'s failure, which ends the read and leaves the transaction as it was.
    #[cfg(feature = "records")]
    pub(crate) fn scan(
        &mut self,
        sql: &str,
        params: &[Value],
        visit: &mut dyn FnMut(&dyn Scanned) -> Result<()>,
    ) -> Result<Result<()>> {
        self.counted()?;
        let result = match &mut self.inner {
            #[cfg(feature = "sqlite")]
            Inner::Sqlite(transaction) => crate::sqlite::scan(transaction, sql, params, visit),
            #[cfg(feature = "postgres")]
            Inner::Postgres(transaction) => transaction.scan(sql, params, visit),
        };
        self.noted(result)
    }

    /// Runs one query that writes nothing and returns its column names and rows: what
    /// [`Database::read_statement`](crate::Database::read_statement) answers.
    ///
    /// # Errors
    ///
    /// As [`query`](Self::query), and `Usage` for a statement that would write or a second one.
    pub(crate) fn query_named(&mut self, sql: &str, params: &[Value]) -> Result<Answer> {
        self.counted()?;
        let result = match &mut self.inner {
            #[cfg(feature = "sqlite")]
            Inner::Sqlite(transaction) => crate::sqlite::answer(transaction, sql, params),
            #[cfg(feature = "postgres")]
            Inner::Postgres(transaction) => transaction.answer(sql, params),
        };
        self.noted(result)
    }

    /// As [`query`](Self::query), in one round trip on PostgreSQL: the statement is not prepared,
    /// so each parameter is sent as the type its value has and the SQL must take it as that.
    pub(crate) fn query_once(&mut self, sql: &str, params: &[Value]) -> Result<Vec<Row>> {
        self.counted()?;
        let result = match &mut self.inner {
            #[cfg(feature = "sqlite")]
            Inner::Sqlite(transaction) => crate::sqlite::query(transaction, sql, params),
            #[cfg(feature = "postgres")]
            Inner::Postgres(transaction) => transaction.query_once(sql, params),
        };
        self.noted(result)
    }

    /// Runs one query and returns its first row, if it has one.
    ///
    /// # Errors
    ///
    /// As [`query`](Self::query).
    pub fn query_opt(&mut self, sql: &str, params: &[Value]) -> Result<Option<Row>> {
        Ok(self.query(sql, params)?.into_iter().next())
    }

    /// Runs statements that take no parameters, such as DDL; more than one may be given.
    ///
    /// # Errors
    ///
    /// As [`execute`](Self::execute).
    pub fn batch(&mut self, sql: &str) -> Result<()> {
        self.counted()?;
        let result = match &mut self.inner {
            #[cfg(feature = "sqlite")]
            Inner::Sqlite(transaction) => crate::sqlite::batch(transaction, sql),
            #[cfg(feature = "postgres")]
            Inner::Postgres(transaction) => transaction.batch(sql),
        };
        self.noted(result)
    }

    /// Keeps the first failure the database answered, so the transaction ends in it.
    fn noted<V>(&mut self, result: Result<V>) -> Result<V> {
        if let Err(error) = &result
            && self.failed.is_none()
        {
            self.failed = Some((error.kind(), error.to_string()));
        }
        result
    }

    /// The kind of the first statement the database failed, if one did.
    #[cfg_attr(
        not(feature = "records"),
        allow(dead_code, reason = "only a record write asks which kind failed")
    )]
    pub(crate) fn failed_kind(&self) -> Option<ErrorKind> {
        self.failed.as_ref().map(|(kind, _)| *kind)
    }

    /// Forgets the failed statement noted since `clean` (whether none was noted before it):
    /// for a statement the database undid alone, a SQLite constraint failure or a PostgreSQL
    /// one rolled back to a savepoint, after which the transaction goes on as it was.
    #[cfg_attr(
        not(feature = "records"),
        allow(dead_code, reason = "only a record write undoes one statement")
    )]
    pub(crate) fn undone(&mut self, clean: bool) {
        if clean {
            self.failed = None;
        }
    }

    /// The error a transaction ends in when its work went on after a failed statement and
    /// returned `Ok`: PostgreSQL has rolled it back, and SQLite is made to do the same.
    pub(crate) fn went_on(&self) -> Option<Error> {
        self.failed.as_ref().map(|(kind, message)| {
            Error::new(
                *kind,
                format!(
                    "the transaction was rolled back: a statement of it failed and its work went \
                     on: {message}"
                ),
            )
        })
    }

    /// Refuses a transaction that cannot write: `Usage`, with `reason`.
    pub(crate) fn require_write(&self, reason: &str) -> Result<()> {
        if self.access == Access::Write {
            Ok(())
        } else {
            Err(Error::usage(reason))
        }
    }

    /// Sends a notification to the listeners of `channel` when this transaction commits, and to
    /// none if it rolls back. A listener on any handle of the same database receives it.
    ///
    /// A channel is an identifier of at most 63 bytes (`[A-Za-z_][A-Za-z0-9_]*`, case kept) and a
    /// payload is under 8000 bytes.
    ///
    /// # Errors
    ///
    /// `Unsupported` on SQLite, which tells no other process of a write.
    /// `Usage` for a transaction that cannot write, a channel that is not an identifier, or a
    /// payload of 8000 bytes or more, all before anything is sent; the database's own otherwise.
    pub fn notify(&mut self, channel: &str, payload: &str) -> Result<()> {
        if !self.dialect().supports_listen() {
            return Err(crate::listen::unsupported());
        }
        self.require_write("a notification is sent in a write transaction")?;
        if self.lone.is_some() {
            return Err(Error::usage("a notification belongs to a transaction"));
        }
        crate::listen::check_channel(channel)?;
        if payload.len() >= crate::listen::PAYLOAD_LIMIT {
            return Err(Error::usage(format!(
                "a notification's payload must be under {} bytes",
                crate::listen::PAYLOAD_LIMIT
            )));
        }
        self.execute(
            "SELECT pg_notify($1, $2)",
            &[Value::from(channel), Value::from(payload)],
        )
        .map(|_| ())
    }

    pub(crate) fn commit(self) -> Result<()> {
        match self.inner {
            #[cfg(feature = "sqlite")]
            Inner::Sqlite(transaction) => transaction.commit().map_err(crate::sqlite::error),
            #[cfg(feature = "postgres")]
            Inner::Postgres(transaction) => transaction.commit(),
        }
    }
}
