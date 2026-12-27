// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Where a database is: a SQLite file, a PostgreSQL connection URL or a directory of records.

use core::fmt;
use core::hash::{BuildHasher, Hasher};
use core::str::FromStr;
use std::collections::hash_map::RandomState;
use std::path::Path;

use crate::dialect::Dialect;
use crate::error::{Error, Result};

/// What a PostgreSQL location asks of TLS, from its `sslmode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TlsMode {
    /// Encrypted, with the server's certificate checked against the trusted roots and the
    /// server's name: `sslmode=verify-full`, the default.
    VerifyFull,
    /// Encrypted, with any certificate accepted: `sslmode=require`.
    Require,
    /// Not encrypted: `sslmode=disable`.
    Disable,
}

/// The place of a database.
///
/// `Display` and `Debug` show the location with any password hidden; [`as_str`](Self::as_str)
/// is the text as given.
#[derive(Clone, PartialEq, Eq)]
pub struct Location {
    text: String,
    dialect: Dialect,
    tls: TlsMode,
}

/// One query parameter of a location, decoded, with the pair as written.
pub(crate) struct Parameter<'a> {
    pub(crate) key: String,
    pub(crate) value: String,
    #[cfg_attr(
        not(feature = "postgres"),
        allow(
            dead_code,
            reason = "only a PostgreSQL connection rebuilds its location"
        )
    )]
    pub(crate) written: &'a str,
}

impl Location {
    /// Reads `sqlite:PATH`, `sqlite://PATH`, `postgres://…`, `postgresql://…` and `files:PATH`.
    ///
    /// A PostgreSQL URL's parameters pass to the server (`options=-c search_path=…` for a
    /// schema), besides `sslmode` (`verify-full`, the default, `require` or `disable`) and
    /// `sslrootcert` (a file of trusted roots, or `system`) which this crate reads.
    ///
    /// # Errors
    ///
    /// `InvalidLocation` for any other scheme, an empty SQLite or files path, an `sslmode` other
    /// than the three, or a malformed `%` escape in a parameter.
    pub fn parse(text: &str) -> Result<Self> {
        if let Some(path) = text.strip_prefix("files:") {
            if path.is_empty() {
                return Err(Error::invalid_location(
                    "a files: location needs a directory path",
                ));
            }
            return Ok(Self {
                text: text.to_owned(),
                dialect: Dialect::Files,
                tls: TlsMode::Disable,
            });
        }
        if let Some(path) = sqlite_path(text) {
            if path.is_empty() {
                return Err(Error::invalid_location(
                    "a sqlite: location needs a file path",
                ));
            }
            return Ok(Self {
                text: text.to_owned(),
                dialect: Dialect::Sqlite,
                tls: TlsMode::Disable,
            });
        }
        if is_postgres(text) {
            return Ok(Self {
                text: text.to_owned(),
                dialect: Dialect::Postgres,
                tls: tls_mode(text)?,
            });
        }
        Err(Error::invalid_location(
            "a location starts with sqlite:, postgres:// or files:",
        ))
    }

    /// The one-file database at `path`, of the kind this release keeps in one file (SQLite), so
    /// a caller names a file without naming the database.
    ///
    /// The text is `sqlite:` and the path (`sqlite://` and the path when it starts with `//`), so
    /// [`parse`](Self::parse) of [`as_str`](Self::as_str) gives it back. A relative path whose
    /// text SQLite would take for something else (empty, `:memory:`, or starting `file:`) is
    /// written with `./` before it. A path that is not Unicode keeps its Unicode parts, each
    /// other part becoming U+FFFD.
    #[must_use]
    pub fn file(path: &Path) -> Self {
        let path = path.to_string_lossy();
        let path = if path.is_empty() || path == MEMORY || path.starts_with("file:") {
            format!("./{path}")
        } else {
            path.into_owned()
        };
        let scheme = if path.starts_with("//") {
            "sqlite://"
        } else {
            "sqlite:"
        };
        Self {
            text: format!("{scheme}{path}"),
            dialect: Dialect::Sqlite,
            tls: TlsMode::Disable,
        }
    }

    /// A database of its own in memory, private to whoever holds this location and gone when
    /// the last handle opened at it is dropped: every call names another.
    ///
    /// Handles opened at one such location while another is open share its tables, so a pool
    /// of several connections, or a second handle, sees one database. The text is a SQLite URI
    /// filename of the in-memory file system (`sqlite:file:/coqui-db-memory-…?vfs=memdb`), so
    /// [`parse`](Self::parse) of [`as_str`](Self::as_str) gives it back.
    #[must_use]
    pub fn memory() -> Self {
        // A random 64 bits per call, with no global state: each `RandomState` is seeded apart.
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| since.as_nanos()),
        );
        Self {
            text: format!(
                "sqlite:file:/coqui-db-memory-{:016x}?vfs=memdb",
                hasher.finish()
            ),
            dialect: Dialect::Sqlite,
            tls: TlsMode::Disable,
        }
    }

    /// The file the location names (SQLite's), or the directory of a `files:` location; `None`
    /// for a server, a database in memory (`:memory:`, [`memory`](Self::memory)) or any other
    /// SQLite URI filename (`file:…`), which is not a path.
    #[must_use]
    pub fn file_path(&self) -> Option<&Path> {
        if let Some(path) = self.files_path() {
            return Some(Path::new(path));
        }
        plain_file(self.sqlite_path()?)
    }

    /// The location with a relative [`file_path`](Self::file_path) joined to `base`, so a path a
    /// configuration file gives is read from the file's folder; any other location as it is.
    #[must_use]
    pub fn relative_to(&self, base: &Path) -> Self {
        match self.file_path() {
            Some(path) if path.is_relative() && !path.has_root() => {
                let joined = base.join(path);
                if self.dialect == Dialect::Files {
                    Self {
                        text: format!("files:{}", joined.to_string_lossy()),
                        dialect: Dialect::Files,
                        tls: TlsMode::Disable,
                    }
                } else {
                    Self::file(&joined)
                }
            }
            _ => self.clone(),
        }
    }

    /// The dialect of the database the location names.
    #[must_use]
    pub fn dialect(&self) -> Dialect {
        self.dialect
    }

    /// The TLS the location asks for. A SQLite or files location has none and answers
    /// [`TlsMode::Disable`].
    #[must_use]
    pub fn tls_mode(&self) -> TlsMode {
        self.tls
    }

    /// The SQLite file's path, `None` for any other location.
    #[must_use]
    pub fn sqlite_path(&self) -> Option<&str> {
        sqlite_path(&self.text)
    }

    /// The directory of a `files:` location, `None` for any other location.
    #[must_use]
    pub fn files_path(&self) -> Option<&str> {
        self.text.strip_prefix("files:")
    }

    /// The location with any password hidden, for a message or a log.
    #[must_use]
    pub fn redacted(&self) -> String {
        redact(&self.text)
    }

    /// The location as it was given, password included.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }
}

impl fmt::Display for Location {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.redacted())
    }
}

impl fmt::Debug for Location {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("Location")
            .field(&self.redacted())
            .finish()
    }
}

impl FromStr for Location {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        Self::parse(text)
    }
}

/// SQLite's name for a database of a connection's own, in memory.
const MEMORY: &str = ":memory:";

/// The file a SQLite `path` names; `None` for a database in memory and for a URI filename.
pub(crate) fn plain_file(path: &str) -> Option<&Path> {
    (path != MEMORY && !path.starts_with("file:")).then(|| Path::new(path))
}

fn sqlite_path(text: &str) -> Option<&str> {
    text.strip_prefix("sqlite://")
        .or_else(|| text.strip_prefix("sqlite:"))
}

fn is_postgres(text: &str) -> bool {
    text.starts_with("postgres://") || text.starts_with("postgresql://")
}

/// A location before its query, and its query parameters.
pub(crate) fn parameters(location: &str) -> Result<(&str, Vec<Parameter<'_>>)> {
    let (base, query) = location.split_once('?').unwrap_or((location, ""));
    let mut pairs = Vec::new();
    for written in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = written.split_once('=').unwrap_or((written, ""));
        pairs.push(Parameter {
            key: decode(key)?,
            value: decode(value)?,
            written,
        });
    }
    Ok((base, pairs))
}

fn decode(text: &str) -> Result<String> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let byte = text
                .get(index + 1..index + 3)
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                .ok_or_else(|| Error::invalid_location("a location has a malformed %-escape"))?;
            decoded.push(byte);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).map_err(|_| Error::invalid_location("a location is not UTF-8"))
}

fn tls_mode(location: &str) -> Result<TlsMode> {
    let mut mode = TlsMode::VerifyFull;
    for parameter in parameters(location)?.1 {
        if parameter.key == "sslmode" {
            mode = match parameter.value.as_str() {
                "verify-full" => TlsMode::VerifyFull,
                "require" => TlsMode::Require,
                "disable" => TlsMode::Disable,
                _ => {
                    return Err(Error::invalid_location(
                        "the sslmode is not supported: use verify-full (the default), require or \
                         disable",
                    ));
                }
            };
        }
    }
    Ok(mode)
}

/// The parameters of a PostgreSQL URL whose value is shown as written: each is known to hold no
/// secret. Every other parameter (a `password`, an `sslpassword`, a `passfile`, an `sslkey`,
/// `options`, which can carry anything, and any a later driver adds) is shown as `name=***`.
const HARMLESS: &[&str] = &[
    "application_name",
    "channel_binding",
    "connect_timeout",
    "dbname",
    "host",
    "hostaddr",
    "keepalives",
    "keepalives_idle",
    "keepalives_interval",
    "load_balance_hosts",
    "port",
    "sslmode",
    "sslrootcert",
    "target_session_attrs",
    "tcp_user_timeout",
    "user",
];

/// `text` with everything of a PostgreSQL URL that is not known to be harmless replaced by `***`,
/// for messages and logs: the password of the user info (however it is written, `@`, `:` and
/// `%` escapes in it included), every query parameter but the few that hold no secret (compared
/// on the decoded name, so `%70assword` is `password`), and a fragment. A URL whose user info
/// cannot be told from its path, because a `/`, `?` or `#` comes before its last `@`, is shown as
/// its scheme and `***`. Text that is not a PostgreSQL URL is returned as it is.
#[must_use]
pub fn redact(text: &str) -> String {
    let Some((scheme, rest)) = text.split_once("://") else {
        return text.to_owned();
    };
    if !(scheme.eq_ignore_ascii_case("postgres") || scheme.eq_ignore_ascii_case("postgresql")) {
        return text.to_owned();
    }
    let at = rest.rfind('@');
    if let Some(at) = at
        && rest
            .find(['/', '?', '#'])
            .is_some_and(|delimiter| delimiter < at)
    {
        return format!("{scheme}://***");
    }
    let (userinfo, remainder) = match at {
        Some(at) => (Some(&rest[..at]), &rest[at + 1..]),
        None => (None, rest),
    };
    let mut shown = format!("{scheme}://");
    if let Some(userinfo) = userinfo {
        match userinfo.split_once(':') {
            Some((user, _)) => {
                shown.push_str(user);
                shown.push_str(":***@");
            }
            None => {
                shown.push_str(userinfo);
                shown.push('@');
            }
        }
    }
    let (remainder, fragment) = match remainder.split_once('#') {
        Some((before, fragment)) => (before, Some(fragment)),
        None => (remainder, None),
    };
    let (path, query) = match remainder.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (remainder, None),
    };
    shown.push_str(path);
    if let Some(query) = query {
        shown.push('?');
        let pairs: Vec<String> = query
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(redact_pair)
            .collect();
        shown.push_str(&pairs.join("&"));
    }
    if fragment.is_some_and(|fragment| !fragment.is_empty()) {
        shown.push_str("#***");
    }
    shown
}

/// One `key=value` pair of a query, its value hidden unless its decoded key is harmless.
fn redact_pair(pair: &str) -> String {
    let Some((written_key, _)) = pair.split_once('=') else {
        return "***".to_owned();
    };
    let Ok(key) = decode(written_key) else {
        return "***".to_owned();
    };
    if HARMLESS.iter().any(|known| key.eq_ignore_ascii_case(known)) {
        return pair.to_owned();
    }
    let a_name = !key.is_empty()
        && key.len() <= 64
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'));
    if a_name {
        format!("{key}=***")
    } else {
        "***".to_owned()
    }
}
