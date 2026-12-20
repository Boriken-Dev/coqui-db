// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! SQLite through `rusqlite`: opening a file, running statements, and reading values back.

use alloc::borrow::Cow;
use alloc::collections::BTreeMap;
use core::time::Duration;
use std::time::Instant;

use rusqlite::types::{ToSqlOutput, ValueRef};
use rusqlite::{Connection, ErrorCode, TransactionBehavior};

use crate::database::pool::{Checkout, Pool};
use crate::error::{Error, ErrorKind, Result};
use crate::lex::{Brackets, Skipped, skip};
use crate::schema::is_identifier;
use crate::settings::Settings;
use crate::transaction::Access;
use crate::value::{Row, Value};

/// A SQLite file and the connections to it.
#[derive(Debug)]
pub(crate) struct Backend {
    path: String,
    busy_timeout: Duration,
    pragmas: String,
    pool: Pool<Connection>,
}

impl Backend {
    /// Opens the file and its first connection, so a wrong path fails at once.
    pub(crate) fn open(path: &str, settings: &Settings) -> Result<Self> {
        let pragmas = pragma_sql(&settings.sqlite_pragmas)?;
        let first = connect(path, settings.busy_timeout, &pragmas)?;
        Ok(Self {
            path: path.to_owned(),
            busy_timeout: settings.busy_timeout,
            pragmas,
            pool: Pool::new(settings.pool_size, settings.checkout_timeout, first),
        })
    }

    pub(crate) fn checkout(&self) -> Result<Checkout<'_, Connection>> {
        self.pool
            .checkout(|| connect(&self.path, self.busy_timeout, &self.pragmas))
    }
}

/// The statements that apply `pragmas`, refusing a name or a value that is not what a pragma is
/// written with, so neither can carry other SQL.
fn pragma_sql(pragmas: &BTreeMap<String, String>) -> Result<String> {
    let mut sql = String::new();
    for (name, value) in pragmas {
        let plain = |character: char| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '+' | '.')
        };
        if !is_identifier(name) || value.is_empty() || !value.chars().all(plain) {
            return Err(Error::usage(
                "a SQLite pragma is an identifier and a value of letters, digits, `_`, `-`, `+` and `.`",
            ));
        }
        sql.push_str(&format!("PRAGMA {name} = {value}; "));
    }
    Ok(sql)
}

fn connect(path: &str, busy_timeout: Duration, pragmas: &str) -> Result<Connection> {
    let connection = Connection::open(path).map_err(error)?;
    connection.busy_timeout(busy_timeout).map_err(error)?;
    // WAL lets readers in other processes carry on while one writes. Changing to it answers busy
    // at once while another connection does the same, without the busy handler.
    let waiting = Instant::now();
    loop {
        match connection.execute_batch("PRAGMA journal_mode = WAL;") {
            Ok(()) => break,
            Err(rusqlite::Error::SqliteFailure(failure, _))
                if failure.code == ErrorCode::DatabaseBusy && waiting.elapsed() < busy_timeout =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(failure) => return Err(error(failure)),
        }
    }
    if !pragmas.is_empty() {
        connection.execute_batch(pragmas).map_err(error)?;
    }
    Ok(connection)
}

/// A transaction of the behaviour an access calls for: a write starts IMMEDIATE so it holds
/// SQLite's write lock from its first read, and a read never meets another writer half-way.
pub(crate) fn begin(
    connection: &mut Connection,
    access: Access,
) -> Result<rusqlite::Transaction<'_>> {
    let behavior = match access {
        Access::Read => TransactionBehavior::Deferred,
        Access::Write => TransactionBehavior::Immediate,
    };
    connection
        .transaction_with_behavior(behavior)
        .map_err(error)
}

pub(crate) fn execute(
    transaction: &rusqlite::Transaction<'_>,
    sql: &str,
    params: &[Value],
) -> Result<u64> {
    let mut statement = transaction
        .prepare_cached(&parameters(sql))
        .map_err(error)?;
    statement
        .execute(rusqlite::params_from_iter(params))
        .map(|changed| changed as u64)
        .map_err(error)
}

pub(crate) fn query(
    transaction: &rusqlite::Transaction<'_>,
    sql: &str,
    params: &[Value],
) -> Result<Vec<Row>> {
    let mut statement = transaction
        .prepare_cached(&parameters(sql))
        .map_err(error)?;
    let columns = statement.column_count();
    let mut rows = statement
        .query(rusqlite::params_from_iter(params))
        .map_err(error)?;
    let mut result = Vec::new();
    while let Some(row) = rows.next().map_err(error)? {
        let mut values = Vec::with_capacity(columns);
        for index in 0..columns {
            values.push(value(row.get_ref(index).map_err(error)?));
        }
        result.push(Row::new(values));
    }
    Ok(result)
}

pub(crate) fn batch(transaction: &rusqlite::Transaction<'_>, sql: &str) -> Result<()> {
    transaction.execute_batch(sql).map_err(error)
}

/// `sql` with each `$n` parameter written as SQLite's `?n`, except inside a string, a quoted
/// name or a comment, where a `$` is only text.
fn parameters(sql: &str) -> Cow<'_, str> {
    if !sql.contains('$') {
        return Cow::Borrowed(sql);
    }
    let mut out = String::with_capacity(sql.len());
    let bytes = sql.as_bytes();
    let mut index = 0;
    while index < sql.len() {
        if let Some(Skipped::Quoted(end) | Skipped::Comment(end)) =
            skip(sql, index, Brackets::Quote)
            && bytes[index] != b'$'
        {
            out.push_str(&sql[index..end]);
            index = end;
        } else if bytes[index] == b'$' && bytes.get(index + 1).is_some_and(u8::is_ascii_digit) {
            out.push('?');
            index += 1;
        } else {
            let character = sql[index..].chars().next().expect("inside the text");
            out.push(character);
            index += character.len_utf8();
        }
    }
    Cow::Owned(out)
}

impl rusqlite::ToSql for Value {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::Borrowed(match self {
            Self::Null => ValueRef::Null,
            Self::Int(value) => ValueRef::Integer(*value),
            Self::Real(value) => ValueRef::Real(*value),
            Self::Text(value) => ValueRef::Text(value.as_bytes()),
            Self::Bytes(value) => ValueRef::Blob(value),
        }))
    }
}

fn value(value: ValueRef<'_>) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(value) => Value::Int(value),
        ValueRef::Real(value) => Value::Real(value),
        ValueRef::Text(text) => Value::Text(String::from_utf8_lossy(text).into_owned()),
        ValueRef::Blob(bytes) => Value::Bytes(bytes.to_vec()),
    }
}

pub(crate) fn error(error: rusqlite::Error) -> Error {
    let kind = match error.sqlite_error_code() {
        Some(ErrorCode::ConstraintViolation) => ErrorKind::Conflict,
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => ErrorKind::TimedOut,
        _ => ErrorKind::Other,
    };
    // A broken unique constraint is named by its columns: `UNIQUE constraint failed: t.a, t.b`.
    let reported = match &error {
        rusqlite::Error::SqliteFailure(_, Some(message)) if kind == ErrorKind::Conflict => message
            .strip_prefix("UNIQUE constraint failed: ")
            .map(str::to_owned),
        _ => None,
    };
    Error::new(kind, format!("SQLite: {error}")).with_reported(reported)
}

#[cfg(test)]
mod tests {
    use super::parameters;

    #[test]
    fn a_numbered_parameter_becomes_a_question_mark_and_its_number() {
        assert_eq!(parameters("SELECT $1, $12"), "SELECT ?1, ?12");
    }

    #[test]
    fn a_dollar_in_a_string_a_name_a_comment_or_a_word_is_left_alone() {
        let sql = "SELECT '$1', 'it''s $2', \"a$3\", `b$4`, [c$5] /* $6 */ -- $7\n, $name, $1";
        assert_eq!(
            parameters(sql),
            "SELECT '$1', 'it''s $2', \"a$3\", `b$4`, [c$5] /* $6 */ -- $7\n, $name, ?1"
        );
    }

    #[test]
    fn text_without_a_dollar_is_not_copied() {
        assert!(matches!(
            parameters("SELECT 1"),
            alloc::borrow::Cow::Borrowed(_)
        ));
    }
}
