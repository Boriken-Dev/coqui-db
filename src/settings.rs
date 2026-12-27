// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What a database is opened with, as plain data.

use alloc::collections::BTreeMap;
use core::time::Duration;

use coqui_builder::{Datum, Describe, Leaf, NonDefault, Secret, Shown};

/// The settings of a [`Database`](crate::Database), with the defaults a registry ran on.
///
/// Plain data with a `Default`: a caller takes the default and changes what differs. It is
/// described field by field, so a profile can judge it, and [`non_defaults`](Self::non_defaults)
/// lists what departs from the defaults, as data and never as a warning.
///
/// A location's own parameters (a query parameter, or `-c` in `options`) win over these: the
/// settings fill only what the location leaves out. SQLite reads only `busy_timeout`, `pool_size`,
/// `checkout_timeout`, `sqlite_pragmas`, `read_only` and `owner_only`.
#[derive(Debug, Clone, PartialEq, Describe)]
#[map(default)]
#[cfg_attr(
    feature = "guatiao",
    derive(guatiao::ToValue, guatiao::FromValue, guatiao::Schema)
)]
#[non_exhaustive]
pub struct Settings {
    /// The password to connect with when the location gives none. With the `guatiao` feature it is
    /// not a key of the settings (guatiao has its own secret type), so a document cannot hold it:
    /// it comes from `DatabaseBuilder::password`.
    #[cfg_attr(feature = "guatiao", map(skip))]
    pub password: Option<Secret<String>>,
    /// How long a PostgreSQL statement may run (`statement_timeout`). A zero is sent as 1 ms,
    /// since the server reads 0 as no timeout at all. Default 15 s.
    pub statement_timeout: Duration,
    /// How long a PostgreSQL statement may wait for a lock (`lock_timeout`). Default 15 s.
    pub lock_timeout: Duration,
    /// How long a PostgreSQL transaction may sit idle before the server ends it
    /// (`idle_in_transaction_session_timeout`). Default 15 s.
    pub idle_in_transaction_timeout: Duration,
    /// How long connecting to PostgreSQL may take. Default 10 s.
    pub connect_timeout: Duration,
    /// How long a PostgreSQL connection is idle before TCP keepalive probes start, rounded up to
    /// whole seconds (at least one): a shorter time is truncated to 0, which Linux refuses.
    /// Default 10 s.
    pub keepalives_idle: Duration,
    /// How often keepalive probes are sent, rounded up as `keepalives_idle` is. Without an
    /// interval, Windows probes 0 ms apart and resets an idle connection. Default 1 s.
    pub keepalives_interval: Duration,
    /// How long unacknowledged data may sit on a PostgreSQL connection before the system drops
    /// it, where the platform has `TCP_USER_TIMEOUT`. Default 15 s.
    pub tcp_user_timeout: Duration,
    /// How long a SQLite connection waits for a lock another connection holds. Default 30 s.
    pub busy_timeout: Duration,
    /// How many connections the database keeps at most. Default 1.
    pub pool_size: usize,
    /// How long a call waits for a free connection before failing with `TimedOut`; `None`
    /// waits until one is free. Default `None`.
    pub checkout_timeout: Option<Duration>,
    /// How long a listener waits before it makes its connection again after losing it, and
    /// again after each failure. Default 1 s.
    pub listen_retry: Duration,
    /// How many events a listener queues before it drops them and delivers one `Event::Lagged`.
    /// At least 1 (a listen of 0 is refused). Default 1024.
    pub listen_queue: usize,
    /// Server settings to `SET` on every new PostgreSQL connection, by name, except those the
    /// location's own `options` set. PostgreSQL only; SQLite ignores them. Default none.
    pub session_settings: BTreeMap<String, String>,
    /// `PRAGMA`s to run on every new SQLite connection, by name (an identifier) and value (letters,
    /// digits, `_`, `-`, `+`, `.`), after the connection's own setup. SQLite only; PostgreSQL
    /// ignores them. Default none.
    pub sqlite_pragmas: BTreeMap<String, String>,
    /// Whether the database may only be read. SQLite opens the file read-only (a file or a
    /// directory that cannot be written is no obstacle), keeps its journal mode as it is and
    /// turns `query_only` on; PostgreSQL sets `default_transaction_read_only` on each
    /// connection. A write, and `compact`, answer `PermissionDenied`. A records store opened on
    /// it only checks that the records are as its schema declares. Default `false`.
    pub read_only: bool,
    /// Whether a SQLite file the database makes is its owner's alone. On Unix the file has mode
    /// `0600` from the call that makes it, and SQLite gives its `-wal`, `-shm` and `-journal`
    /// files the mode and owner of the file, whatever the umask when it makes them. Made by the
    /// superuser in another user's folder, the file is given to that user. A link to nothing in
    /// the file's place is refused, so nothing is made elsewhere through it. A file that is there
    /// already keeps its permissions: `Database::file_access` tells them. Only Unix does it (on
    /// Windows a file takes its folder's access list), and only for a location that is a path:
    /// SQLite makes the file of a URI filename (`file:…`) by the umask. `false` leaves every file
    /// to SQLite and the umask. PostgreSQL ignores it. Default `true`.
    pub owner_only: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            password: None,
            statement_timeout: Duration::from_secs(15),
            lock_timeout: Duration::from_secs(15),
            idle_in_transaction_timeout: Duration::from_secs(15),
            connect_timeout: Duration::from_secs(10),
            keepalives_idle: Duration::from_secs(10),
            keepalives_interval: Duration::from_secs(1),
            tcp_user_timeout: Duration::from_secs(15),
            busy_timeout: Duration::from_secs(30),
            pool_size: 1,
            checkout_timeout: None,
            listen_retry: Duration::from_secs(1),
            listen_queue: 1024,
            session_settings: BTreeMap::new(),
            sqlite_pragmas: BTreeMap::new(),
            read_only: false,
            owner_only: true,
        }
    }
}

impl Settings {
    /// What differs from [`Settings::default`], each as `{setting, value, default}`. A password
    /// is shown masked.
    #[must_use]
    pub fn non_defaults(&self) -> Vec<NonDefault> {
        let mut found = coqui_builder::non_defaults(self);
        // A description may report no difference from an absent default (and with `guatiao` the
        // password is no key at all), so the two optional settings are reported here when the
        // description has not.
        let reported =
            |found: &[NonDefault], name: &str| found.iter().any(|each| each.setting == name);
        if self.password.is_some() && !reported(&found, "password") {
            found.push(NonDefault::new(
                "password",
                Shown::One(Datum::new("String", "").sensitive()),
                Shown::Unset,
            ));
        }
        if let Some(timeout) = self.checkout_timeout
            && !reported(&found, "checkout_timeout")
        {
            found.push(NonDefault::new(
                "checkout_timeout",
                Shown::One(Datum::new("Duration", timeout.to_text())),
                Shown::Unset,
            ));
        }
        found
    }
}

/// `duration` rounded up to whole seconds, one at least.
#[cfg(feature = "postgres")]
pub(crate) fn whole_seconds(duration: Duration) -> Duration {
    Duration::from_secs(duration.as_secs() + u64::from(duration.subsec_nanos() > 0))
        .max(Duration::from_secs(1))
}
