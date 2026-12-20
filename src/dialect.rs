// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The kinds of database, and what differs between them.

use core::fmt;

/// The kind of a database. Every variant exists in every build, so a feature never changes an
/// exhaustive `match`; a kind whose feature is off is refused when a database is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Dialect {
    /// SQLite.
    Sqlite,
    /// PostgreSQL.
    Postgres,
    /// A directory of files holding records: it runs no SQL, so it is never a
    /// [`Database`](crate::Database).
    Files,
}

impl Dialect {
    /// The SQL expression for the database's own clock, in Unix seconds as a floating-point
    /// number. On PostgreSQL it is the transaction's start, the instant
    /// [`Transaction::now`](crate::Transaction::now) answers; on SQLite it is the statement's
    /// own, which may be later than the instant `now` read at its first call. Empty for
    /// [`Files`](Self::Files), which runs no SQL.
    #[must_use]
    pub fn now_expr(self) -> &'static str {
        match self {
            Self::Sqlite => "unixepoch('subsec')",
            Self::Postgres => "extract(epoch FROM transaction_timestamp())::float8",
            Self::Files => "",
        }
    }

    /// Whether the database tells its connections of events (`LISTEN` and `NOTIFY`): PostgreSQL
    /// does. SQLite does not, since one process holds its file.
    #[must_use]
    pub fn supports_listen(self) -> bool {
        match self {
            Self::Sqlite | Self::Files => false,
            Self::Postgres => true,
        }
    }

    /// The database's name, as it spells itself.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Sqlite => "SQLite",
            Self::Postgres => "PostgreSQL",
            Self::Files => "files",
        }
    }
}

impl fmt::Display for Dialect {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}
