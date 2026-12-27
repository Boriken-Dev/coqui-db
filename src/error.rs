// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The one error type of the crate, and what it says about a failure.

use core::error::Error as StdError;
use core::fmt;
use std::io;

use crate::value::Value;

/// What a caller can act on when a call fails.
///
/// A caller matches on the kind; the message is for a person.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ErrorKind {
    /// A unique or primary key constraint refused a row, or there is something at the path a copy
    /// of a database was to be made at.
    Conflict,
    /// The database was busy or locked, a statement or lock wait ran out, or no pooled
    /// connection was free in time.
    TimedOut,
    /// The role may not do what was asked, the database was opened read-only, or a file or
    /// folder may not be written that has to be.
    PermissionDenied,
    /// Changes wait in a SQLite file's write-ahead log, and a read-only open cannot read them in
    /// a folder that cannot be written. The file alone would show an older state. Opening the
    /// database once where its folder can be written puts them in the file. It is also said of a
    /// file of 0 bytes beside a log that holds something, wherever it is.
    LogWaiting,
    /// A server that cannot be reached for now: an unresolvable or unroutable name, a refused
    /// or dropped connection, a server still starting or full. Trying again may work.
    Unreachable,
    /// A connection closed under a statement or a transaction.
    ConnectionLost,
    /// The location is not one this crate reads, or retrying cannot make it work: a malformed
    /// port, an unknown `sslmode`, a certificate file that does not exist.
    InvalidLocation,
    /// This build or this database does not do what was asked: a database whose cargo feature
    /// is off, `LISTEN` on SQLite, or a copy to a file on PostgreSQL.
    Unsupported,
    /// The database holds a schema newer than this build knows.
    SchemaNewer,
    /// The database lacks a column the schema makes its tables with.
    SchemaLacking,
    /// There is no store here yet: a records store was opened read-only on a database with no
    /// table at all, as a SQLite file of 0 bytes is. One that holds other tables is
    /// `SchemaLacking`, and a damaged one `InvalidData`.
    NoStore,
    /// A value or an answer is not what was expected: a SQLite file that is not a database or is
    /// damaged, a column of another type, a NULL where there must be none, text that is not UTF-8.
    InvalidData,
    /// The database rolled the transaction back because it lost to another that holds what it
    /// needs (a deadlock or a serialization failure), or a file read without locks changed under
    /// a read. Running it again may work.
    Contended,
    /// The caller used the API wrongly: a second statement in a lone read, a write in a read
    /// transaction, a name that is not an identifier.
    Usage,
    /// Anything else a database or driver reports.
    Other,
}

/// A failure of this crate.
///
/// `Display` gives the failure and its cause chain in one sentence, and never a parameter's
/// value, a password, or the `DETAIL` and `HINT` a server may attach to an error, which can
/// quote row values.
///
/// A refusal that names a stored row shows an integer key and only the length of a text or
/// bytes key, which may be a secret; [`Error::row_key`] gives the whole key to the caller, and
/// neither `Display` nor `Debug` shows it.
#[derive(thiserror::Error)]
#[error("{message}")]
pub struct Error {
    kind: ErrorKind,
    message: String,
    row_key: Option<Vec<Value>>,
    /// A record table's unique constraint a write broke, by its declared name.
    constraint: Option<String>,
    /// What the database said was broken: PostgreSQL's constraint name, or the columns SQLite
    /// names (`t.a, t.b`).
    reported: Option<String>,
    #[source]
    source: Option<Box<dyn StdError + Send + Sync>>,
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Error")
            .field("kind", &self.kind)
            .field("message", &self.message)
            .field("row_key", &self.row_key.as_deref().map(Withheld))
            .field("constraint", &self.constraint)
            .field("source", &self.source)
            .finish()
    }
}

/// A row's key in `Debug`: how many parts it has, never their values.
struct Withheld<'a>(&'a [Value]);

impl fmt::Debug for Withheld<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<{} part(s), see Error::row_key>", self.0.len())
    }
}

/// The result of a call of this crate.
pub type Result<T, E = Error> = core::result::Result<T, E>;

impl Error {
    pub(crate) fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            row_key: None,
            constraint: None,
            reported: None,
            source: None,
        }
    }

    /// This error, carrying the key of the stored row its message names.
    #[cfg_attr(
        not(all(feature = "records", any(feature = "sqlite", feature = "postgres"))),
        allow(dead_code, reason = "only a store names a row")
    )]
    pub(crate) fn with_row_key(mut self, key: Vec<Value>) -> Self {
        self.row_key = Some(key);
        self
    }

    #[cfg(feature = "postgres")]
    /// An error caused by `source`, whose own causes follow `message`: a driver's `Display`
    /// names its failure and leaves the reason, such as which certificate check failed, to its
    /// sources.
    pub(crate) fn with_source(
        kind: ErrorKind,
        message: impl Into<String>,
        source: impl StdError + Send + Sync + 'static,
    ) -> Self {
        let mut message = message.into();
        let mut cause = source.source();
        while let Some(current) = cause {
            message.push_str(": ");
            message.push_str(&current.to_string());
            cause = current.source();
        }
        Self {
            kind,
            message,
            row_key: None,
            constraint: None,
            reported: None,
            source: Some(Box::new(source)),
        }
    }

    pub(crate) fn invalid_data(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidData, message)
    }

    pub(crate) fn usage(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Usage, message)
    }

    pub(crate) fn invalid_location(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidLocation, message)
    }

    #[cfg(any(feature = "sqlite", feature = "postgres"))]
    pub(crate) fn unsupported(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Unsupported, message)
    }

    /// What a caller can act on.
    #[must_use]
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// The unique constraint a record write broke, by the name its table declares it with
    /// ([`Table::unique`](crate::records::Table::unique)), for a `Conflict` a record operation
    /// answers; `None` for a row of the same key, and for any other failure, a statement of the
    /// caller's own SQL included.
    #[must_use]
    pub fn constraint(&self) -> Option<&str> {
        self.constraint.as_deref()
    }

    #[cfg_attr(
        not(all(feature = "records", any(feature = "sqlite", feature = "postgres"))),
        allow(dead_code, reason = "only a store names a constraint")
    )]
    pub(crate) fn with_constraint(mut self, name: &str) -> Self {
        self.constraint = Some(name.to_owned());
        self
    }

    #[cfg_attr(
        not(all(feature = "records", any(feature = "sqlite", feature = "postgres"))),
        allow(dead_code, reason = "only a store names a constraint")
    )]
    pub(crate) fn reported(&self) -> Option<&str> {
        self.reported.as_deref()
    }

    #[cfg(any(feature = "sqlite", feature = "postgres"))]
    pub(crate) fn with_reported(mut self, reported: Option<String>) -> Self {
        self.reported = reported;
        self
    }

    /// The key of the stored row the failure names, its parts in key order as
    /// `records::Stored::key` gives them, when it names one: a stored
    /// row that does not read, and a row a copy refuses. The message shows a text or bytes key
    /// only by its length, since it may be a secret; this gives it whole, for the caller who
    /// owns the data, and neither `Display` nor `Debug` shows it.
    #[must_use]
    pub fn row_key(&self) -> Option<&[Value]> {
        self.row_key.as_deref()
    }
}

impl From<Error> for io::Error {
    /// The `std::io::ErrorKind` each kind has always been reported as: `Conflict` is
    /// `AlreadyExists`, `Unreachable` is `ConnectionRefused`, `ConnectionLost` is
    /// `ConnectionAborted`, `InvalidLocation` is `InvalidInput`, `Unsupported` and
    /// `SchemaNewer` are `Unsupported`, `SchemaLacking` and `InvalidData` are `InvalidData`,
    /// `Contended` is `ResourceBusy`, `LogWaiting` is `PermissionDenied`, `NoStore` is `NotFound`,
    /// and `Usage` and `Other` are `Other`.
    fn from(error: Error) -> Self {
        let kind = match error.kind {
            ErrorKind::Conflict => io::ErrorKind::AlreadyExists,
            ErrorKind::TimedOut => io::ErrorKind::TimedOut,
            ErrorKind::PermissionDenied | ErrorKind::LogWaiting => io::ErrorKind::PermissionDenied,
            ErrorKind::NoStore => io::ErrorKind::NotFound,
            ErrorKind::Unreachable => io::ErrorKind::ConnectionRefused,
            ErrorKind::ConnectionLost => io::ErrorKind::ConnectionAborted,
            ErrorKind::InvalidLocation => io::ErrorKind::InvalidInput,
            ErrorKind::Unsupported | ErrorKind::SchemaNewer => io::ErrorKind::Unsupported,
            ErrorKind::SchemaLacking | ErrorKind::InvalidData => io::ErrorKind::InvalidData,
            ErrorKind::Contended => io::ErrorKind::ResourceBusy,
            ErrorKind::Usage | ErrorKind::Other => io::ErrorKind::Other,
        };
        io::Error::new(kind, error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_is_the_io_kind_it_has_always_been_reported_as() {
        use io::ErrorKind as Io;
        for (kind, io_kind) in [
            (ErrorKind::Conflict, Io::AlreadyExists),
            (ErrorKind::TimedOut, Io::TimedOut),
            (ErrorKind::PermissionDenied, Io::PermissionDenied),
            (ErrorKind::LogWaiting, Io::PermissionDenied),
            (ErrorKind::NoStore, Io::NotFound),
            (ErrorKind::Unreachable, Io::ConnectionRefused),
            (ErrorKind::ConnectionLost, Io::ConnectionAborted),
            (ErrorKind::InvalidLocation, Io::InvalidInput),
            (ErrorKind::Unsupported, Io::Unsupported),
            (ErrorKind::SchemaNewer, Io::Unsupported),
            (ErrorKind::SchemaLacking, Io::InvalidData),
            (ErrorKind::InvalidData, Io::InvalidData),
            (ErrorKind::Contended, Io::ResourceBusy),
            (ErrorKind::Usage, Io::Other),
            (ErrorKind::Other, Io::Other),
        ] {
            let converted = io::Error::from(Error::new(kind, "x"));
            assert_eq!(converted.kind(), io_kind, "{kind:?}");
            assert_eq!(converted.to_string(), "x");
        }
    }

    #[test]
    fn a_row_key_is_given_whole_and_shown_by_neither_display_nor_debug() {
        let key = vec![Value::from("tok-secret"), Value::Int(7)];
        let error = Error::invalid_data("table t, row keyed (<text of 10 bytes>, 7): refused")
            .with_row_key(key.clone());
        assert_eq!(error.row_key(), Some(&key[..]));
        let debug = format!("{error:?}");
        for shown in [error.to_string(), debug.clone(), format!("{error:#?}")] {
            assert!(!shown.contains("tok-secret"), "{shown}");
        }
        assert!(debug.contains("<2 part(s), see Error::row_key>"), "{debug}");
        assert_eq!(Error::usage("x").row_key(), None);
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn a_source_chain_follows_the_message_once() {
        #[derive(Debug, thiserror::Error)]
        #[error("outer")]
        struct Outer(#[source] Inner);
        #[derive(Debug, thiserror::Error)]
        #[error("inner")]
        struct Inner;
        let error = Error::with_source(ErrorKind::Other, "failed", Outer(Inner));
        assert_eq!(error.to_string(), "failed: inner");
        assert!(core::error::Error::source(&error).is_some());
    }
}
