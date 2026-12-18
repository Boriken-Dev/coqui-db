// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The two SQL dialects, and what differs between them.

use core::fmt;

/// The dialect of a database. Both variants exist in every build, so a feature never changes an
/// exhaustive `match`; a dialect whose feature is off is refused when a database is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Dialect {
    /// SQLite.
    Sqlite,
    /// PostgreSQL.
    Postgres,
}

impl Dialect {
    /// The SQL expression for the database's own clock, in Unix seconds as a floating-point
    /// number: what [`Transaction::now`](crate::Transaction::now) reads.
    #[must_use]
    pub fn now_expr(self) -> &'static str {
        match self {
            Self::Sqlite => "unixepoch('subsec')",
            Self::Postgres => "extract(epoch FROM clock_timestamp())::float8",
        }
    }

    /// Whether the database tells its connections of events (`LISTEN` and `NOTIFY`): PostgreSQL
    /// does. SQLite does not, since one process holds its file.
    #[must_use]
    pub fn supports_listen(self) -> bool {
        match self {
            Self::Sqlite => false,
            Self::Postgres => true,
        }
    }

    /// The database's name, as it spells itself.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Sqlite => "SQLite",
            Self::Postgres => "PostgreSQL",
        }
    }
}

impl fmt::Display for Dialect {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}
