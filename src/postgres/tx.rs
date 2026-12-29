// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What PostgreSQL statements run in: a transaction this crate begins with its first statement, or
//! the connection itself for one statement.

use tokio_postgres::types::{ToSql, Type};

use super::block_on::{block_on, both, send_unawaited};
use super::{Backend, connection_gone, error, inferred, row, type_of};
use crate::error::{Error, Result};
use crate::transaction::{Access, Isolation};
use crate::value::{Answer, Row, Value};

/// Runs the future `work` (which reads the client as `client`) on a transaction's client, with the
/// transaction's `START TRANSACTION` queued beside it if it has not gone out yet, and answers
/// `work`'s output, a failure mapped by `failed`.
///
/// Queued one after the other, the begin and the statement leave in one flush, so a begin the
/// server refuses does not stop the statement: only a serializable begin can be refused by a
/// server that takes the others, and it is sent alone. When the connection is gone, nothing of the
/// transaction was committed, so the client is replaced and both are sent again, once.
macro_rules! run {
    ($open:expr, $failed:expr, |$client:ident| $work:expr) => {{
        let open: &mut Open<'_> = $open;
        match open.pending.take() {
            None => {
                let $client: &tokio_postgres::Client = &*open.client;
                block_on($work).map_err(|failure| ($failed)(failure))
            }
            Some(begin) => {
                let (started, answer) = {
                    let $client: &tokio_postgres::Client = &*open.client;
                    block_on(both($client.batch_execute(&begin), $work))
                };
                match started {
                    Ok(()) => answer.map_err(|failure| ($failed)(failure)),
                    Err(gone) if connection_gone(&gone) => {
                        open.backend.reconnect(open.client)?;
                        let $client: &tokio_postgres::Client = &*open.client;
                        block_on($client.batch_execute(&begin)).map_err(error)?;
                        block_on($work).map_err(|failure| ($failed)(failure))
                    }
                    Err(refused) => Err(error(refused)),
                }
            }
        }
    }};
}

/// What PostgreSQL statements run in: a transaction, or the connection itself for one statement.
pub(crate) enum Tx<'a> {
    Open(Open<'a>),
    Lone(&'a tokio_postgres::Client),
}

/// A transaction on a client. Its `START TRANSACTION` goes out in the same flush as its first
/// statement, so the two cost one round trip; with no statement it is never sent.
pub(crate) struct Open<'a> {
    client: &'a mut tokio_postgres::Client,
    backend: &'a Backend,
    /// The statement that begins it, until it is sent.
    pending: Option<String>,
    /// Whether it ended in a commit, which a drop must not roll back.
    finished: bool,
}

impl<'a> Tx<'a> {
    /// A transaction of `access` and `isolation` on `client`; `None` for isolation is each
    /// access's own: `REPEATABLE READ` for a read, `READ COMMITTED` for a write, whatever the
    /// server's default.
    ///
    /// A serializable transaction begins at once: a server that cannot give it (a standby) says
    /// so before a statement runs outside any transaction. A client whose connection the server
    /// closed since it was taken is replaced, once, when the first statement meets it.
    pub(crate) fn begin(
        client: &'a mut tokio_postgres::Client,
        backend: &'a Backend,
        access: Access,
        isolation: Option<Isolation>,
    ) -> Result<Self> {
        let level = match (isolation, access) {
            (Some(Isolation::ReadCommitted), _) | (None, Access::Write) => "READ COMMITTED",
            (Some(Isolation::RepeatableRead), _) | (None, Access::Read) => "REPEATABLE READ",
            (Some(Isolation::Serializable), _) => "SERIALIZABLE",
        };
        let mode = if access == Access::Read {
            "READ ONLY"
        } else {
            "READ WRITE"
        };
        let begin = format!("START TRANSACTION ISOLATION LEVEL {level}, {mode}");
        let mut open = Open {
            client,
            backend,
            pending: Some(begin),
            finished: false,
        };
        if level == "SERIALIZABLE" {
            open.send_begin()?;
        }
        Ok(Self::Open(open))
    }

    /// One statement with parameters, in one round trip: the server infers each parameter's type
    /// from the SQL, as it does for a prepared statement, and reads the value's text for it (see
    /// [`inferred`]), so nothing is prepared first.
    pub(crate) fn execute(&mut self, sql: &str, params: &[Value]) -> Result<u64> {
        let typed = inferred(params);
        match self {
            Self::Open(open) => run!(open, error, |client| client.execute_typed(sql, &typed)),
            Self::Lone(client) => block_on(client.execute_typed(sql, &typed)).map_err(error),
        }
    }

    pub(crate) fn query(&mut self, sql: &str, params: &[Value]) -> Result<Vec<Row>> {
        self.rows(sql, params, error)?.iter().map(row).collect()
    }

    /// As [`query`](Self::query), each parameter sent as the type its value has: for SQL written
    /// for that.
    pub(crate) fn query_once(&mut self, sql: &str, params: &[Value]) -> Result<Vec<Row>> {
        let typed: Vec<(&(dyn ToSql + Sync), Type)> = params
            .iter()
            .map(|value| (value as &(dyn ToSql + Sync), type_of(value)))
            .collect();
        match self {
            Self::Open(open) => run!(open, error, |client| client.query_typed(sql, &typed)),
            Self::Lone(client) => block_on(client.query_typed(sql, &typed)).map_err(error),
        }?
        .iter()
        .map(row)
        .collect()
    }

    /// One query, each row given to `visit` as it arrives: `visit`'s failure, the inner result,
    /// ends it, and the connection passes over what is left. The driver reads no further ahead
    /// than its own buffer, so the server waits for `visit`.
    #[cfg(feature = "records")]
    pub(crate) fn scan(
        &mut self,
        sql: &str,
        params: &[Value],
        visit: &mut dyn FnMut(&dyn crate::transaction::Scanned) -> Result<()>,
    ) -> Result<Result<()>> {
        use futures_core::Stream as _;
        let typed = inferred(params);
        let rows = match self {
            Self::Open(open) => run!(open, error, |client| client
                .query_typed_raw(sql, typed.iter().cloned())),
            Self::Lone(client) => {
                block_on(client.query_typed_raw(sql, typed.iter().cloned())).map_err(error)
            }
        }?;
        let mut rows = core::pin::pin!(rows);
        while let Some(row) = block_on(core::future::poll_fn(|cx| rows.as_mut().poll_next(cx))) {
            if let Err(refused) = visit(&row.map_err(error)?) {
                return Ok(Err(refused));
            }
        }
        Ok(Ok(()))
    }

    /// The rows of one statement in one round trip, a failure mapped by `failed`.
    fn rows(
        &mut self,
        sql: &str,
        params: &[Value],
        failed: impl Fn(tokio_postgres::Error) -> Error,
    ) -> Result<Vec<tokio_postgres::Row>> {
        let typed = inferred(params);
        match self {
            Self::Open(open) => run!(open, failed, |client| client.query_typed(sql, &typed)),
            Self::Lone(client) => block_on(client.query_typed(sql, &typed)).map_err(failed),
        }
    }

    /// One query, with the names of its columns. The server refusing a write in the read-only
    /// transaction is `Usage`: the statement was not a read.
    pub(crate) fn answer(&mut self, sql: &str, params: &[Value]) -> Result<Answer> {
        let found = self.rows(sql, params, |failure| {
            if failure.code() == Some(&tokio_postgres::error::SqlState::READ_ONLY_SQL_TRANSACTION) {
                Error::usage("a read statement may not write: this one would change the database")
            } else {
                error(failure)
            }
        })?;
        // The names come with the rows. A query that answered none is described by the server in
        // a round trip of its own: the one case a read statement takes two.
        let columns = match found.first() {
            Some(first) => first
                .columns()
                .iter()
                .map(|column| column.name().to_owned())
                .collect(),
            None => {
                let prepared = match self {
                    Self::Open(open) => run!(open, error, |client| client.prepare(sql))?,
                    Self::Lone(client) => block_on(client.prepare(sql)).map_err(error)?,
                };
                prepared
                    .columns()
                    .iter()
                    .map(|column| column.name().to_owned())
                    .collect()
            }
        };
        let rows = found.iter().map(row).collect::<Result<Vec<_>>>()?;
        Ok(Answer { columns, rows })
    }

    pub(crate) fn batch(&mut self, sql: &str) -> Result<()> {
        match self {
            Self::Open(open) => run!(open, error, |client| client.batch_execute(sql)),
            Self::Lone(client) => block_on(client.batch_execute(sql)).map_err(error),
        }
    }

    pub(crate) fn commit(self) -> Result<()> {
        match self {
            Self::Open(mut open) => open.commit(),
            // A lone statement has no transaction to end.
            Self::Lone(_) => Ok(()),
        }
    }
}

impl Open<'_> {
    /// Sends the begin now, on a replaced client if the connection is gone.
    fn send_begin(&mut self) -> Result<()> {
        let Some(begin) = self.pending.take() else {
            return Ok(());
        };
        let mut started = block_on(self.client.batch_execute(&begin));
        if started.as_ref().is_err_and(connection_gone) {
            self.backend.reconnect(self.client)?;
            started = block_on(self.client.batch_execute(&begin));
        }
        started.map_err(error)
    }

    fn commit(&mut self) -> Result<()> {
        self.finished = true;
        // A transaction that ran no statement never began.
        if self.pending.take().is_some() {
            return Ok(());
        }
        block_on(self.client.batch_execute("COMMIT")).map_err(error)
    }
}

impl Drop for Open<'_> {
    /// Rolls back what was not committed, without waiting for the answer: one round trip less
    /// for a slow link to hold the connection.
    fn drop(&mut self) {
        if !self.finished && self.pending.is_none() {
            send_unawaited(self.client.batch_execute("ROLLBACK"));
        }
    }
}
