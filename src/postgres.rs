// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! PostgreSQL through `tokio-postgres`: connecting, running statements, and reading values back.

mod block_on;
pub(crate) mod connection;
mod listen;
pub(crate) mod tls;

use alloc::sync::Arc;

use rustls::ClientConfig;
use tokio_postgres::types::{Format, IsNull, ToSql, Type};

use crate::database::pool::{Checkout, Pool};
use crate::error::{Error, ErrorKind, Result};
use crate::location::Location;
use crate::settings::Settings;
use crate::transaction::{Access, Isolation};
use crate::value::{Answer, Row, Value};
use block_on::block_on;
use connection::{Link, Runtime};
use tls::Roots;

/// A PostgreSQL server: the pool of its clients, how to make another, and the runtime that
/// drives them.
#[derive(Debug)]
pub(crate) struct Backend {
    pool: Pool<tokio_postgres::Client>,
    link: Link,
    // Last, so the clients are dropped before the runtime that drives them stops.
    _runtime: Runtime,
}

impl core::fmt::Debug for Link {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.debug_struct("Link").finish_non_exhaustive()
    }
}

impl Backend {
    /// Reads the location, starts the runtime and connects once, so a wrong location fails at
    /// once.
    pub(crate) fn open(
        location: &Location,
        settings: &Settings,
        roots: &Roots,
        client_config: Option<&Arc<ClientConfig>>,
    ) -> Result<Self> {
        let parsed = connection::parse(location, settings)?;
        let session = connection::session_sql(&parsed, settings)?;
        let runtime = Runtime::start()?;
        let link = Link::new(parsed, session, roots, client_config, runtime.handle())?;
        let first = link.connect()?;
        Ok(Self {
            pool: Pool::new(settings.pool_size, settings.checkout_timeout, first),
            link,
            _runtime: runtime,
        })
    }

    /// A client, replacing one whose connection closed.
    pub(crate) fn checkout(&self) -> Result<Checkout<'_, tokio_postgres::Client>> {
        let mut client = self.pool.checkout(|| self.link.connect())?;
        if client.is_closed() {
            *client = self.link.connect()?;
        }
        Ok(client)
    }

    /// Starts a listener on `channels`, on a connection of its own.
    pub(crate) fn listen(
        &self,
        channels: &[&str],
        retry: core::time::Duration,
        queued: usize,
    ) -> Result<crate::listen::Listener> {
        self.link.listen(channels, retry, queued)
    }

    /// `VACUUM` on a connection of its own, outside any transaction.
    pub(crate) fn compact(&self) -> Result<()> {
        let client = self.checkout()?;
        block_on(client.batch_execute("VACUUM")).map_err(error)
    }

    /// A new client in place of `client`, which the server closed.
    pub(crate) fn reconnect(&self, client: &mut tokio_postgres::Client) -> Result<()> {
        *client = self.link.connect()?;
        Ok(())
    }
}

/// What PostgreSQL statements run in: a transaction, or the connection itself for one statement.
pub(crate) enum Tx<'a> {
    Transaction(tokio_postgres::Transaction<'a>),
    Lone(&'a tokio_postgres::Client),
}

impl Tx<'_> {
    /// One statement with parameters, in one round trip: the server infers each parameter's type
    /// from the SQL, as it does for a prepared statement, and reads the value's text for it (see
    /// [`inferred`]), so nothing is prepared first.
    pub(crate) fn execute(&self, sql: &str, params: &[Value]) -> Result<u64> {
        let typed = inferred(params);
        match self {
            Self::Transaction(tx) => block_on(tx.execute_typed(sql, &typed)),
            Self::Lone(client) => block_on(client.execute_typed(sql, &typed)),
        }
        .map_err(error)
    }

    pub(crate) fn query(&self, sql: &str, params: &[Value]) -> Result<Vec<Row>> {
        self.rows(sql, params, |failure| error(failure))?
            .iter()
            .map(row)
            .collect()
    }

    /// The rows of one statement in one round trip, a failure mapped by `failed`.
    fn rows(
        &self,
        sql: &str,
        params: &[Value],
        failed: impl FnOnce(tokio_postgres::Error) -> Error,
    ) -> Result<Vec<tokio_postgres::Row>> {
        let typed = inferred(params);
        match self {
            Self::Transaction(tx) => block_on(tx.query_typed(sql, &typed)),
            Self::Lone(client) => block_on(client.query_typed(sql, &typed)),
        }
        .map_err(failed)
    }

    /// As [`query`](Self::query) with no statement prepared: one round trip in place of two.
    pub(crate) fn query_once(&self, sql: &str, params: &[Value]) -> Result<Vec<Row>> {
        let typed: Vec<(&(dyn ToSql + Sync), Type)> = params
            .iter()
            .map(|value| (value as &(dyn ToSql + Sync), type_of(value)))
            .collect();
        match self {
            Self::Transaction(tx) => block_on(tx.query_typed(sql, &typed)),
            Self::Lone(client) => block_on(client.query_typed(sql, &typed)),
        }
        .map_err(error)?
        .iter()
        .map(row)
        .collect()
    }

    /// One query, with the names of its columns. The server refusing a write in the read-only
    /// transaction is `Usage`: the statement was not a read.
    pub(crate) fn answer(&self, sql: &str, params: &[Value]) -> Result<Answer> {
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
                    Self::Transaction(tx) => block_on(tx.prepare(sql)),
                    Self::Lone(client) => block_on(client.prepare(sql)),
                }
                .map_err(error)?;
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

    pub(crate) fn batch(&self, sql: &str) -> Result<()> {
        match self {
            Self::Transaction(tx) => block_on(tx.batch_execute(sql)),
            Self::Lone(client) => block_on(client.batch_execute(sql)),
        }
        .map_err(error)
    }

    pub(crate) fn commit(self) -> Result<()> {
        match self {
            Self::Transaction(tx) => block_on(tx.commit()).map_err(error),
            // A lone statement has no transaction to end.
            Self::Lone(_) => Ok(()),
        }
    }
}

/// Starts a transaction of `access` and `isolation` on `client`; `None` for isolation is each
/// access's own: `REPEATABLE READ` for a read, `READ COMMITTED` for a write, whatever the server's
/// default.
pub(crate) fn begin(
    client: &mut tokio_postgres::Client,
    access: Access,
    isolation: Option<Isolation>,
) -> core::result::Result<tokio_postgres::Transaction<'_>, tokio_postgres::Error> {
    use tokio_postgres::IsolationLevel;
    let level = match (isolation, access) {
        (Some(Isolation::ReadCommitted), _) | (None, Access::Write) => {
            IsolationLevel::ReadCommitted
        }
        (Some(Isolation::RepeatableRead), _) | (None, Access::Read) => {
            IsolationLevel::RepeatableRead
        }
        (Some(Isolation::Serializable), _) => IsolationLevel::Serializable,
    };
    block_on(
        client
            .build_transaction()
            .isolation_level(level)
            .read_only(access == Access::Read)
            .start(),
    )
}

impl ToSql for Value {
    fn to_sql(
        &self,
        ty: &Type,
        out: &mut tokio_postgres::types::private::BytesMut,
    ) -> core::result::Result<IsNull, Box<dyn core::error::Error + Sync + Send>> {
        if ty.oid() == INFERRED {
            return self.to_inferred(out);
        }
        match self {
            Self::Null => Ok(IsNull::Yes),
            Self::Int(value) if *ty == Type::FLOAT8 => (*value as f64).to_sql(ty, out),
            Self::Int(value) if *ty == Type::INT4 => i32::try_from(*value)?.to_sql(ty, out),
            Self::Int(value) if *ty == Type::INT2 => i16::try_from(*value)?.to_sql(ty, out),
            Self::Int(value) if *ty == Type::BOOL => (*value != 0).to_sql(ty, out),
            Self::Int(value) => value.to_sql(ty, out),
            Self::Real(value) => value.to_sql(ty, out),
            Self::Text(value) => value.as_str().to_sql(ty, out),
            Self::Bytes(value) => value.as_slice().to_sql(ty, out),
        }
    }

    fn accepts(ty: &Type) -> bool {
        ty.oid() == INFERRED
            || [
                Type::BOOL,
                Type::INT2,
                Type::INT4,
                Type::INT8,
                Type::FLOAT8,
                Type::TEXT,
                Type::VARCHAR,
                Type::BYTEA,
            ]
            .contains(ty)
    }

    fn encode_format(&self, ty: &Type) -> Format {
        match self {
            // Raw bytes are the binary form of `bytea` and of `text`.
            Self::Bytes(_) => Format::Binary,
            _ if ty.oid() == INFERRED => Format::Text,
            _ => Format::Binary,
        }
    }

    tokio_postgres::types::to_sql_checked!();
}

/// The OID that asks the server to infer a parameter's type from the SQL, as it does when a
/// statement is prepared: PostgreSQL's `InvalidOid`.
const INFERRED: u32 = 0;

impl Value {
    /// The value for a parameter whose type the server infers: its text, which the server reads as
    /// that type (so `1` is a `bool`, an `int4` or a `numeric` as the SQL needs), and a byte string
    /// as it is, which `bytea` and `text` read alike. A number the type cannot hold is the
    /// server's refusal.
    fn to_inferred(
        &self,
        out: &mut tokio_postgres::types::private::BytesMut,
    ) -> core::result::Result<IsNull, Box<dyn core::error::Error + Sync + Send>> {
        use core::fmt::Write as _;
        match self {
            Self::Null => return Ok(IsNull::Yes),
            Self::Int(value) => write!(out, "{value}")?,
            Self::Real(value) => write!(out, "{value}")?,
            Self::Text(value) => out.extend_from_slice(value.as_bytes()),
            Self::Bytes(value) => out.extend_from_slice(value),
        }
        Ok(IsNull::No)
    }
}

/// `values` as parameters of a statement whose types the server infers.
fn inferred(values: &[Value]) -> Vec<(&(dyn ToSql + Sync), Type)> {
    let unknown = Type::new(
        "unknown".to_owned(),
        INFERRED,
        tokio_postgres::types::Kind::Simple,
        "pg_catalog".to_owned(),
    );
    values
        .iter()
        .map(|value| (value as &(dyn ToSql + Sync), unknown.clone()))
        .collect()
}

/// The type a value is sent as when the server is not asked which it takes.
fn type_of(value: &Value) -> Type {
    match value {
        Value::Null | Value::Text(_) => Type::TEXT,
        Value::Int(_) => Type::INT8,
        Value::Real(_) => Type::FLOAT8,
        Value::Bytes(_) => Type::BYTEA,
    }
}

fn row(row: &tokio_postgres::Row) -> Result<Row> {
    let mut values = Vec::with_capacity(row.len());
    for (index, column) in row.columns().iter().enumerate() {
        let ty = column.type_();
        let value = if *ty == Type::INT8 {
            row.try_get::<_, Option<i64>>(index)
                .map(|value| value.map(Value::Int))
        } else if *ty == Type::INT4 {
            row.try_get::<_, Option<i32>>(index)
                .map(|value| value.map(|value| Value::Int(i64::from(value))))
        } else if *ty == Type::INT2 {
            row.try_get::<_, Option<i16>>(index)
                .map(|value| value.map(|value| Value::Int(i64::from(value))))
        } else if *ty == Type::BOOL {
            row.try_get::<_, Option<bool>>(index)
                .map(|value| value.map(|value| Value::Int(i64::from(value))))
        } else if *ty == Type::FLOAT8 {
            row.try_get::<_, Option<f64>>(index)
                .map(|value| value.map(Value::Real))
        } else if *ty == Type::BYTEA {
            row.try_get::<_, Option<Vec<u8>>>(index)
                .map(|value| value.map(Value::Bytes))
        } else {
            row.try_get::<_, Option<String>>(index)
                .map(|value| value.map(Value::Text))
        };
        values.push(value.map_err(error)?.unwrap_or(Value::Null));
    }
    Ok(Row::new(values))
}

/// Whether `failure` says the connection is gone: closed, or ended by the server (a connection
/// exception, an administrator's shutdown or a crash).
pub(crate) fn connection_gone(failure: &tokio_postgres::Error) -> bool {
    failure.is_closed()
        || failure.code().is_some_and(|code| {
            matches!(code.code(), "57P01" | "57P02") || code.code().starts_with("08")
        })
}

/// A failure of the driver, as this crate reports it. `Display` of the driver's error holds the
/// reason, such as which certificate check failed, and never a server's `DETAIL` or `HINT`.
pub(crate) fn error(error: tokio_postgres::Error) -> Error {
    use tokio_postgres::error::SqlState;
    if error.code().is_some_and(|code| {
        *code == SqlState::T_R_DEADLOCK_DETECTED || *code == SqlState::T_R_SERIALIZATION_FAILURE
    }) {
        return Error::new(
            ErrorKind::Contended,
            "the transaction lost to another that holds what it needs (a deadlock or a \
             serialization failure) and was rolled back: run it again",
        );
    }
    let kind = match error.code() {
        Some(code) if *code == SqlState::UNIQUE_VIOLATION => ErrorKind::Conflict,
        Some(code)
            if *code == SqlState::LOCK_NOT_AVAILABLE || *code == SqlState::QUERY_CANCELED =>
        {
            ErrorKind::TimedOut
        }
        Some(code)
            if *code == SqlState::INSUFFICIENT_PRIVILEGE
                || *code == SqlState::READ_ONLY_SQL_TRANSACTION =>
        {
            ErrorKind::PermissionDenied
        }
        _ if connection_gone(&error) => ErrorKind::ConnectionLost,
        _ => ErrorKind::Other,
    };
    // A server's own report is its severity and message: its DETAIL and HINT can quote row
    // values, so they are neither in the message nor reachable as a source.
    if let Some(report) = error.as_db_error() {
        return Error::new(
            kind,
            format!("PostgreSQL: {}: {}", report.severity(), report.message()),
        )
        .with_reported(
            (kind == ErrorKind::Conflict)
                .then(|| report.constraint().map(str::to_owned))
                .flatten(),
        );
    }
    Error::with_source(kind, format!("PostgreSQL: {error}"), error)
}
