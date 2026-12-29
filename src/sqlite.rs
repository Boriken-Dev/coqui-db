// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! SQLite through `rusqlite`: opening a file, running statements, and reading values back.

mod copy;
mod still;

use alloc::borrow::Cow;
use alloc::collections::BTreeMap;
use core::ops::{Deref, DerefMut};
use core::time::Duration;
use std::path::{Path, PathBuf};
use std::time::Instant;

use rusqlite::types::{ToSqlOutput, ValueRef};
use rusqlite::{Connection, ErrorCode, OpenFlags, TransactionBehavior};

use crate::database::FileAccess;
use crate::database::pool::{Checkout, Pool};
use crate::error::{Error, ErrorKind, Result};
use crate::lex::{Brackets, Skipped, skip};
use crate::location::plain_file;
use crate::schema::is_identifier;
use crate::settings::Settings;
use crate::transaction::Access;
use crate::value::{Answer, Row, Value};
use still::Still;

/// A SQLite file and the connections to it.
#[derive(Debug)]
pub(crate) struct Backend {
    path: String,
    busy_timeout: Duration,
    pragmas: String,
    read_only: bool,
    owner_only: bool,
    /// The file as SQLite resolved it, links followed; `None` for a database in memory.
    file: Option<PathBuf>,
    pool: Pool<Link>,
}

/// A connection, with what its file was when it was opened as immutable, if it was.
#[derive(Debug)]
pub(crate) struct Link {
    connection: Connection,
    still: Option<Still>,
}

impl Link {
    /// `Contended` when the file was opened as immutable and is not as it was: what was read since
    /// may be of two moments.
    pub(crate) fn unchanged(&self) -> Result<()> {
        if self.still.as_ref().is_none_or(Still::holds) {
            return Ok(());
        }
        Err(Error::new(
            ErrorKind::Contended,
            "the file was written to while it was read without locks, in a folder where the \
             reader can make no lock file: read it again",
        ))
    }
}

impl Deref for Link {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        &self.connection
    }
}

impl DerefMut for Link {
    fn deref_mut(&mut self) -> &mut Connection {
        &mut self.connection
    }
}

impl Backend {
    /// Opens the file and its first connection, so a wrong path fails at once.
    pub(crate) fn open(path: &str, settings: &Settings) -> Result<Self> {
        let pragmas = pragma_sql(&settings.sqlite_pragmas)?;
        let read_only = settings.read_only;
        let owner_only = settings.owner_only;
        let first = connect(path, settings.busy_timeout, &pragmas, read_only, owner_only)?;
        let file = first.path().filter(|file| !file.is_empty());
        Ok(Self {
            file: file.map(PathBuf::from),
            path: path.to_owned(),
            busy_timeout: settings.busy_timeout,
            pragmas,
            read_only,
            owner_only,
            pool: Pool::new(settings.pool_size, settings.checkout_timeout, first),
        })
    }

    pub(crate) fn checkout(&self) -> Result<Checkout<'_, Link>> {
        let make = || {
            connect(
                &self.path,
                self.busy_timeout,
                &self.pragmas,
                self.read_only,
                self.owner_only,
            )
        };
        let mut link = self.pool.checkout(make)?;
        if link.unchanged().is_err() {
            *link = make()?;
        }
        Ok(link)
    }

    /// Who may reach the file and the two SQLite keeps beside it.
    pub(crate) fn file_access(&self) -> Option<FileAccess> {
        self.file.as_deref().map(file_access)
    }

    /// Rebuilds the file without its free pages, then folds the write-ahead log into it: the
    /// rebuild goes through the log, so the file only shrinks, and the log only empties, once
    /// it is checkpointed. Each is a statement of a connection with no transaction open.
    pub(crate) fn compact(&self) -> Result<()> {
        let connection = self.checkout()?;
        connection.execute_batch("VACUUM;").map_err(error)?;
        connection
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .map_err(error)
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

#[cfg(unix)]
fn file_access(file: &Path) -> FileAccess {
    use std::os::unix::fs::PermissionsExt;
    let bits = |path: &Path| Some(std::fs::metadata(path).ok()?.permissions().mode() & 0o777);
    let Some(mut mode) = bits(file) else {
        return FileAccess::Unknown;
    };
    for suffix in ["-wal", "-shm"] {
        let mut beside = file.as_os_str().to_owned();
        beside.push(suffix);
        mode |= bits(Path::new(&beside)).unwrap_or(0);
    }
    if mode & 0o077 == 0 {
        FileAccess::OwnerOnly
    } else {
        FileAccess::Others { mode }
    }
}

#[cfg(not(unix))]
fn file_access(_: &Path) -> FileAccess {
    FileAccess::Unknown
}

/// Makes the file at `path` its owner's alone where there is none, and refuses a link to nothing,
/// through which a file would be made in a place the caller did not name. Whatever else keeps the
/// file from being made is left for SQLite to report when it opens it.
fn make_private(path: &Path) -> Result<()> {
    let taken = crate::private::create_new(path)
        .is_err_and(|failure| failure.kind() == std::io::ErrorKind::AlreadyExists);
    if taken
        && std::fs::symlink_metadata(path).is_ok_and(|found| found.is_symlink())
        && std::fs::metadata(path)
            .is_err_and(|failure| failure.kind() == std::io::ErrorKind::NotFound)
    {
        return Err(Error::invalid_location(
            "a link to a file that does not exist is in the database's place: make the file, or \
             open the database with `owner_only` off",
        ));
    }
    Ok(())
}

fn connect(
    path: &str,
    busy_timeout: Duration,
    pragmas: &str,
    read_only: bool,
    owner_only: bool,
) -> Result<Link> {
    if read_only {
        return connect_read_only(path, busy_timeout, pragmas);
    }
    let mut flags = OpenFlags::default();
    if let Some(file) = plain_file(path).filter(|_| owner_only && cfg!(unix)) {
        make_private(file)?;
        // SQLite would make a missing file with the permissions the umask leaves.
        flags.remove(OpenFlags::SQLITE_OPEN_CREATE);
    }
    let connection = Connection::open_with_flags(path, flags).map_err(error)?;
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
    Ok(Link {
        connection,
        still: None,
    })
}

/// A connection that cannot write, to a file that need not be writable: it makes no file, does
/// not switch the journal mode, and reads the file's header, so a file that is not a database
/// fails at once.
fn connect_read_only(path: &str, busy_timeout: Duration, pragmas: &str) -> Result<Link> {
    let file = plain_file(path).map(still::followed);
    if file.as_deref().is_some_and(still::is_only_a_log) {
        return Err(Error::new(
            ErrorKind::LogWaiting,
            "the file holds nothing and changes wait in the write-ahead log beside it, which \
             SQLite would remove unread: put back the file the log belongs to",
        ));
    }
    let link = match open_read_only(path, busy_timeout) {
        Ok(connection) => Link {
            connection,
            still: None,
        },
        Err(failure) => open_immutable(file.as_deref(), busy_timeout, failure)?,
    };
    if !pragmas.is_empty() {
        link.execute_batch(pragmas).map_err(error)?;
    }
    Ok(link)
}

fn open_read_only(path: &str, busy_timeout: Duration) -> rusqlite::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let connection = Connection::open_with_flags(path, flags)?;
    connection.busy_timeout(busy_timeout)?;
    connection.execute_batch("PRAGMA query_only = ON; PRAGMA schema_version;")?;
    Ok(connection)
}

/// The `file` opened as immutable, when what `failed` is SQLite making the files it keeps
/// beside one with a log, and there is no log or an empty one. SQLite reads the file alone then:
/// with a log that holds something, that would be an older state shown as the current one.
fn open_immutable(
    file: Option<&Path>,
    busy_timeout: Duration,
    failed: rusqlite::Error,
) -> Result<Link> {
    let beside = matches!(
        failed.sqlite_error_code(),
        Some(ErrorCode::CannotOpen | ErrorCode::ReadOnly)
    );
    let Some(file) = file.filter(|file| beside && still::keeps_a_log(file)) else {
        return Err(error(failed));
    };
    match Still::of(file) {
        Ok(Some(still)) => {
            let uri = still.uri().map_err(|_| error(failed))?;
            Ok(Link {
                connection: open_read_only(&uri, busy_timeout).map_err(error)?,
                still: Some(still),
            })
        }
        Ok(None) => Err(Error::new(
            ErrorKind::LogWaiting,
            "changes wait in the write-ahead log beside the file, and reading them takes a `-shm` \
             file that cannot be made there: open the database once where its folder can be \
             written",
        )),
        Err(_) => Err(error(failed)),
    }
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
    rows_of(&mut statement, params)
}

#[cfg(feature = "records")]
impl crate::transaction::Scanned for rusqlite::Row<'_> {
    fn bytes(&self, index: usize) -> Option<&[u8]> {
        match self.get_ref(index) {
            Ok(rusqlite::types::ValueRef::Blob(bytes)) => Some(bytes),
            _ => None,
        }
    }

    fn value(&self, index: usize) -> Result<Value> {
        self.get_ref(index).map(value).map_err(error)
    }
}

/// One query, each row given to `visit` as SQLite steps to it: `visit`'s failure, the inner
/// result, ends it.
#[cfg(feature = "records")]
pub(crate) fn scan(
    transaction: &rusqlite::Transaction<'_>,
    sql: &str,
    params: &[Value],
    visit: &mut dyn FnMut(&dyn crate::transaction::Scanned) -> Result<()>,
) -> Result<Result<()>> {
    let mut statement = transaction
        .prepare_cached(&parameters(sql))
        .map_err(error)?;
    let mut rows = statement
        .query(rusqlite::params_from_iter(params))
        .map_err(error)?;
    while let Some(row) = rows.next().map_err(error)? {
        if let Err(refused) = visit(row) {
            return Ok(Err(refused));
        }
    }
    Ok(Ok(()))
}

/// One statement that writes nothing, its column names and its rows. A statement that would
/// change the database, or a second one, is `Usage`.
pub(crate) fn answer(
    transaction: &rusqlite::Transaction<'_>,
    sql: &str,
    params: &[Value],
) -> Result<Answer> {
    let mut statement = transaction
        .prepare_cached(&parameters(sql))
        .map_err(error)?;
    if !statement.readonly() {
        return Err(Error::usage(
            "a read statement may not write: this one would change the database",
        ));
    }
    let columns = statement.column_names().map(str::to_owned).collect();
    let rows = rows_of(&mut statement, params)?;
    Ok(Answer { columns, rows })
}

fn rows_of(statement: &mut rusqlite::Statement<'_>, params: &[Value]) -> Result<Vec<Row>> {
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
        Some(ErrorCode::ReadOnly) => ErrorKind::PermissionDenied,
        Some(ErrorCode::NotADatabase | ErrorCode::DatabaseCorrupt) => ErrorKind::InvalidData,
        _ if matches!(error, rusqlite::Error::MultipleStatement) => ErrorKind::Usage,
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
