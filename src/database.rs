// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A database, opened from a location: its builder, its handle and the transactions it runs.

pub(crate) mod pool;

use core::time::Duration;
use std::path::Path;

use coqui_builder::{Datum, NonDefault, Shown};

use crate::dialect::Dialect;
use crate::error::{Error, ErrorKind, Result};
use crate::lex::Brackets;
use crate::listen::Listener;
use crate::location::{Location, TlsMode};
use crate::schema::Schema;
use crate::settings::Settings;
use crate::transaction::{Access, Counters, Inner, Isolation, Stats, Transaction};

#[cfg(feature = "postgres")]
use alloc::sync::Arc;

/// Sets what a [`Database`] is opened with, then opens it.
///
/// A setter is named for its setting (see [`Settings`]). What the location sets itself (a query
/// parameter, or `-c` in `options`) wins over the builder; the builder fills only what the
/// location leaves out.
#[derive(Debug)]
#[must_use]
pub struct DatabaseBuilder {
    location: Location,
    settings: Settings,
    schema: Option<Schema>,
    #[cfg(feature = "postgres")]
    roots: crate::postgres::tls::Roots,
    #[cfg(feature = "postgres")]
    client_config: Option<Arc<rustls::ClientConfig>>,
}

impl DatabaseBuilder {
    /// All the settings at once, in place of those set so far.
    pub fn settings(mut self, settings: Settings) -> Self {
        self.settings = settings;
        self
    }

    /// The password to connect with when the location gives none.
    pub fn password(mut self, password: impl Into<String>) -> Self {
        self.settings.password = Some(coqui_builder::Secret::new(password.into()));
        self
    }

    /// How long a PostgreSQL statement may run. Default 15 s.
    pub fn statement_timeout(mut self, timeout: Duration) -> Self {
        self.settings.statement_timeout = timeout;
        self
    }

    /// How long a PostgreSQL statement may wait for a lock. Default 15 s.
    pub fn lock_timeout(mut self, timeout: Duration) -> Self {
        self.settings.lock_timeout = timeout;
        self
    }

    /// How long a PostgreSQL transaction may sit idle. Default 15 s.
    pub fn idle_in_transaction_timeout(mut self, timeout: Duration) -> Self {
        self.settings.idle_in_transaction_timeout = timeout;
        self
    }

    /// How long connecting to PostgreSQL may take. Default 10 s.
    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.settings.connect_timeout = timeout;
        self
    }

    /// How long a PostgreSQL connection is idle before keepalive probes start. Default 10 s.
    pub fn keepalives_idle(mut self, idle: Duration) -> Self {
        self.settings.keepalives_idle = idle;
        self
    }

    /// How often keepalive probes are sent. Default 1 s.
    pub fn keepalives_interval(mut self, interval: Duration) -> Self {
        self.settings.keepalives_interval = interval;
        self
    }

    /// How long unacknowledged data may sit on a PostgreSQL connection. Default 15 s.
    pub fn tcp_user_timeout(mut self, timeout: Duration) -> Self {
        self.settings.tcp_user_timeout = timeout;
        self
    }

    /// How long a SQLite connection waits for another's lock. Default 30 s.
    pub fn busy_timeout(mut self, timeout: Duration) -> Self {
        self.settings.busy_timeout = timeout;
        self
    }

    /// How many connections the database keeps at most. Default 1.
    pub fn pool_size(mut self, size: usize) -> Self {
        self.settings.pool_size = size;
        self
    }

    /// How long a call waits for a free connection before failing with `TimedOut`. Default:
    /// until one is free.
    pub fn checkout_timeout(mut self, timeout: Duration) -> Self {
        self.settings.checkout_timeout = Some(timeout);
        self
    }

    /// How long a listener waits before it makes its connection again. Default 1 s.
    pub fn listen_retry(mut self, retry: Duration) -> Self {
        self.settings.listen_retry = retry;
        self
    }

    /// How many events a listener queues before it drops them and reports one
    /// [`Event::Lagged`](crate::Event::Lagged). Default 1024; at least 1.
    pub fn listen_queue(mut self, events: usize) -> Self {
        self.settings.listen_queue = events;
        self
    }

    /// A server setting to `SET` on each new PostgreSQL connection, unless the location's
    /// `options` set it. It applies to PostgreSQL only: SQLite ignores it (its per-connection
    /// settings are [`sqlite_pragma`](Self::sqlite_pragma)). The name must be an identifier
    /// (`extension.name` is allowed) and the value is quoted as a literal.
    pub fn session_setting(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.settings
            .session_settings
            .insert(name.into(), value.into());
        self
    }

    /// A SQLite `PRAGMA` to run on each new connection, after the connection's own setup (WAL
    /// and the busy timeout). The name must be an identifier and the value letters, digits, `_`,
    /// `-`, `+` or `.` (for example `foreign_keys` `ON`, `synchronous` `NORMAL`, `cache_size`
    /// `-2000`); `open` refuses anything else. PostgreSQL ignores it, as SQLite ignores
    /// [`session_setting`](Self::session_setting).
    pub fn sqlite_pragma(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.settings
            .sqlite_pragmas
            .insert(name.into(), value.into());
        self
    }

    /// Whether the database may only be read; see [`Settings::read_only`]. Default `false`.
    ///
    /// A SQLite file in WAL mode in a folder that cannot be written is opened as immutable when
    /// there is no `-wal` beside it or an empty one. **Nobody may write to the file meanwhile**:
    /// SQLite takes no lock on it then and does not look for changes. This crate looks at the
    /// file's length and time before and after each transaction, and answers `Contended` for one
    /// it changed under; that is a help and no guarantee. With a `-wal` that holds something,
    /// which SQLite cannot read there, `open` is [`ErrorKind::LogWaiting`].
    pub fn read_only(mut self, yes: bool) -> Self {
        self.settings.read_only = yes;
        self
    }

    /// Whether a SQLite file the database makes is its owner's alone; see
    /// [`Settings::owner_only`]. Default `true`.
    pub fn owner_only(mut self, yes: bool) -> Self {
        self.settings.owner_only = yes;
        self
    }

    /// The schema to bring the database up to date with when it is opened.
    pub fn schema(mut self, schema: Schema) -> Self {
        self.schema = Some(schema);
        self
    }

    /// What differs from the defaults: each setting that does, and the `sslmode` when it
    /// encrypts less than `verify-full`.
    #[must_use]
    pub fn non_defaults(&self) -> Vec<NonDefault> {
        non_defaults(&self.location, &self.settings)
    }

    /// Opens the database: connects, and brings the schema up to date if one was given.
    ///
    /// # Errors
    ///
    /// `Unsupported` when this build lacks the location's cargo feature (`sqlite`, `postgres`),
    /// `InvalidLocation` for a location that could not work (with
    /// [`owner_only`](Self::owner_only), a link to nothing in a SQLite file's place),
    /// `Unreachable` for a server that cannot be reached for now, `Usage` for a pool of no connections, a session setting whose name is
    /// not an identifier, or a SQLite pragma whose name or value is not one (on SQLite), and what
    /// the schema refuses.
    pub fn open(self) -> Result<Database> {
        if self.settings.pool_size == 0 {
            return Err(Error::usage("a pool needs at least one connection"));
        }
        let non_defaults = self.non_defaults();
        if !non_defaults.is_empty() {
            tracing::debug!(
                location = %self.location,
                settings = ?non_defaults.iter().map(|each| each.setting.as_str()).collect::<Vec<_>>(),
                "opening a database with settings that differ from their defaults"
            );
        }
        let backend = match self.location.dialect() {
            Dialect::Sqlite => self.open_sqlite()?,
            Dialect::Postgres => self.open_postgres()?,
            Dialect::Files => {
                return Err(Error::unsupported(format!(
                    "{} is a files location, which holds records and runs no SQL: \
                     open it as a records store",
                    self.location
                )));
            }
        };
        let database = Database {
            location: self.location,
            settings: self.settings,
            backend,
            counters: Counters::default(),
        };
        if let Some(schema) = &self.schema {
            schema.migrate(&database)?;
        }
        Ok(database)
    }

    #[cfg(feature = "sqlite")]
    fn open_sqlite(&self) -> Result<Backend> {
        let path = self.location.sqlite_path().unwrap_or_default();
        Ok(Backend::Sqlite(crate::sqlite::Backend::open(
            path,
            &self.settings,
        )?))
    }

    #[cfg(not(feature = "sqlite"))]
    fn open_sqlite(&self) -> Result<Backend> {
        Err(Error::unsupported(
            "this build has no SQLite support (cargo feature `sqlite`)",
        ))
    }

    #[cfg(feature = "postgres")]
    fn open_postgres(&self) -> Result<Backend> {
        Ok(Backend::Postgres(Box::new(crate::postgres::Backend::open(
            &self.location,
            &self.settings,
            &self.roots,
            self.client_config.as_ref(),
        )?)))
    }

    #[cfg(not(feature = "postgres"))]
    fn open_postgres(&self) -> Result<Backend> {
        Err(Error::unsupported(
            "this build has no PostgreSQL support (cargo feature `postgres`)",
        ))
    }
}

#[cfg(feature = "postgres")]
impl DatabaseBuilder {
    /// The certificates a `verify-full` connection trusts, when the location names no
    /// `sslrootcert` (which wins). Default: the platform's roots.
    pub fn tls_roots(mut self, roots: crate::postgres::tls::Roots) -> Self {
        self.roots = roots;
        self
    }

    /// The rustls configuration to use for TLS, in place of the one the location's `sslmode`
    /// builds: the way in for a caller that brings its own verifier or client certificate.
    /// `sslmode=disable` still means no TLS.
    pub fn tls_client_config(mut self, config: Arc<rustls::ClientConfig>) -> Self {
        self.client_config = Some(config);
        self
    }
}

/// The settings that differ from their defaults, and the `sslmode` when it is not
/// `verify-full`.
fn non_defaults(location: &Location, settings: &Settings) -> Vec<NonDefault> {
    let mut found = settings.non_defaults();
    let mode = match location.tls_mode() {
        TlsMode::Require if location.dialect() == Dialect::Postgres => Some("require"),
        TlsMode::Disable if location.dialect() == Dialect::Postgres => Some("disable"),
        _ => None,
    };
    if let Some(mode) = mode {
        found.push(NonDefault::new(
            "sslmode",
            Shown::One(Datum::new("String", mode)),
            Shown::One(Datum::new("String", "verify-full")),
        ));
    }
    found
}

#[derive(Debug)]
enum Backend {
    #[cfg(feature = "sqlite")]
    Sqlite(crate::sqlite::Backend),
    #[cfg(feature = "postgres")]
    Postgres(Box<crate::postgres::Backend>),
}

/// Who may reach the file of a database: see [`Database::file_access`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FileAccess {
    /// Its owner alone, and the superuser.
    OwnerOnly,
    /// Others too.
    Others {
        /// The Unix permission bits (`0o644`) of the file, its `-wal` and its `-shm` together: a
        /// bit is set when any of them has it.
        mode: u32,
    },
    /// Not known: the system has no permission bits (Windows), or the file cannot be looked at.
    Unknown,
}

/// An open database, with its schema in place.
///
/// A handle is `Send + Sync` and may be used from any thread, async workers included; its calls
/// block the thread that makes them, so async code reaches it through `spawn_blocking`. Dropping
/// it closes its connections.
#[derive(Debug)]
pub struct Database {
    location: Location,
    settings: Settings,
    backend: Backend,
    counters: Counters,
}

impl Database {
    /// A builder to open the database at `location`.
    pub fn builder(location: Location) -> DatabaseBuilder {
        DatabaseBuilder {
            location,
            settings: Settings::default(),
            schema: None,
            #[cfg(feature = "postgres")]
            roots: crate::postgres::tls::Roots::default(),
            #[cfg(feature = "postgres")]
            client_config: None,
        }
    }

    /// The dialect of the database.
    #[must_use]
    pub fn dialect(&self) -> Dialect {
        self.location.dialect()
    }

    /// The location the database was opened at.
    #[must_use]
    pub fn location(&self) -> &Location {
        &self.location
    }

    /// The settings the database was opened with.
    #[must_use]
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// What differs from the defaults, as [`DatabaseBuilder::non_defaults`] reported at open.
    #[must_use]
    pub fn non_defaults(&self) -> Vec<NonDefault> {
        non_defaults(&self.location, &self.settings)
    }

    /// Who may reach the SQLite file, its `-wal` and its `-shm` as they are at this call; `None`
    /// for a server and for a database in memory. A file that was there before the database was
    /// opened keeps its permissions whatever [`Settings::owner_only`] says, and this is where the
    /// caller learns that others may read it.
    #[must_use]
    pub fn file_access(&self) -> Option<FileAccess> {
        match &self.backend {
            #[cfg(feature = "sqlite")]
            Backend::Sqlite(backend) => backend.file_access(),
            #[cfg(feature = "postgres")]
            Backend::Postgres(_) => None,
        }
    }

    /// Whether [`listen`](Self::listen) and [`Transaction::notify`] work on this database: true
    /// on PostgreSQL, false on SQLite, which tells no other process of a write.
    #[must_use]
    pub fn listens(&self) -> bool {
        self.dialect().supports_listen()
    }

    /// What this handle has asked of its database so far.
    #[must_use]
    pub fn stats(&self) -> Stats {
        self.counters.read()
    }

    /// A [`Listener`](crate::Listener) on `channels`, on a connection of its own, so it takes no
    /// slot of the pool. It reports each notification sent on a channel by any connection of the
    /// database ([`Transaction::notify`]), and an [`Event::Reconnected`](crate::Event::Reconnected)
    /// after it lost its connection and made it again, every
    /// [`listen_retry`](DatabaseBuilder::listen_retry); anything sent while it was down is lost. At most
    /// [`listen_queue`](DatabaseBuilder::listen_queue) events wait to be read: past that the queue
    /// is dropped and one [`Event::Lagged`](crate::Event::Lagged) delivered, which means the same as
    /// `Reconnected`: read the state again. Make the listener before reading the state it
    /// watches: a change between the read and the listener's start is otherwise missed.
    ///
    /// # Errors
    ///
    /// `Unsupported` on SQLite. `Usage` for no channel, or a channel that is not an identifier of
    /// at most 63 bytes, or for a `listen_queue` of 0. What connecting fails with otherwise.
    pub fn listen(&self, channels: &[&str]) -> Result<Listener> {
        if !self.dialect().supports_listen() {
            return Err(crate::listen::unsupported());
        }
        if channels.is_empty() {
            return Err(Error::usage("a listener needs at least one channel"));
        }
        for channel in channels {
            crate::listen::check_channel(channel)?;
        }
        match &self.backend {
            #[cfg(feature = "sqlite")]
            Backend::Sqlite(_) => Err(crate::listen::unsupported()),
            #[cfg(feature = "postgres")]
            Backend::Postgres(backend) => {
                if self.settings.listen_queue == 0 {
                    return Err(Error::usage("a listener queues at least one event"));
                }
                backend.listen(
                    channels,
                    self.settings.listen_retry,
                    self.settings.listen_queue,
                )
            }
        }
    }

    /// Runs `work` in a transaction that writes nothing: `REPEATABLE READ READ ONLY` on
    /// PostgreSQL, so a read of several tables sees one commit, and `DEFERRED` on SQLite. An
    /// `Err` from `work` rolls back; a read's rollback is not waited for.
    ///
    /// # Errors
    ///
    /// `work`'s own, or a failure to begin or commit, converted into `E`.
    pub fn read<T, E: From<Error>>(
        &self,
        work: impl FnOnce(&mut Transaction<'_>) -> core::result::Result<T, E>,
    ) -> core::result::Result<T, E> {
        self.run(Access::Read, None, false, work)
    }

    /// Runs `work`, which asks the database one question, with no transaction around it where
    /// the database has none to spare: on PostgreSQL the statement goes out on its own, one round
    /// trip where a transaction takes three and holds the connection idle in a transaction
    /// between them. A second statement is `Usage`: a read of several needs one snapshot, which
    /// is [`read`](Self::read).
    ///
    /// # Errors
    ///
    /// As [`read`](Self::read).
    pub fn read_lone<T, E: From<Error>>(
        &self,
        work: impl FnOnce(&mut Transaction<'_>) -> core::result::Result<T, E>,
    ) -> core::result::Result<T, E> {
        self.run(Access::Read, None, true, work)
    }

    /// Runs one query that writes nothing, with no transaction around it (see
    /// [`read_lone`](Self::read_lone)).
    ///
    /// # Errors
    ///
    /// As [`read`](Self::read).
    pub fn read_one(&self, sql: &str, params: &[crate::Value]) -> Result<Vec<crate::Row>> {
        self.read_lone(|tx| tx.query(sql, params))
    }

    /// Runs one statement that only reads, such as a person's own query, and answers its column
    /// names with its rows. `params` are `$1`, `$2`, …; SQLite also takes its own `?`.
    ///
    /// The text is one query (`SELECT`, `WITH`, `VALUES` or `EXPLAIN`, and `TABLE` or `SHOW` on
    /// PostgreSQL), with at most a closing `;`. It runs in a read transaction, as
    /// [`read`](Self::read) does, so the database itself refuses a change.
    ///
    /// # Errors
    ///
    /// `Usage` for a second statement, for one that does not start as a query (`PRAGMA`,
    /// `BEGIN`, `ATTACH`, a write), and for one that turns out to write (`WITH x AS (…) DELETE`);
    /// the database's own otherwise, as [`read`](Self::read).
    pub fn read_statement(&self, sql: &str, params: &[crate::Value]) -> Result<crate::Answer> {
        let postgres = self.dialect() == Dialect::Postgres;
        let brackets = if postgres {
            Brackets::Plain
        } else {
            Brackets::Quote
        };
        let shape = crate::lex::shape(sql, brackets);
        if shape.statements != 1 {
            return Err(Error::usage(
                "a read statement is one statement, with at most a closing `;`",
            ));
        }
        let reads = match shape.keyword.as_str() {
            "SELECT" | "WITH" | "VALUES" | "EXPLAIN" => true,
            "TABLE" | "SHOW" => postgres,
            _ => false,
        };
        if !reads {
            return Err(Error::usage(
                "a read statement starts as a query: SELECT, WITH, VALUES or EXPLAIN (on SQLite \
                 `pragma_…` functions read what PRAGMA does)",
            ));
        }
        self.read(|tx| tx.query_named(sql, params))
    }

    /// Gives back the space the database holds and no longer uses. SQLite rebuilds the file
    /// (`VACUUM`) and then empties the write-ahead log into it (`PRAGMA wal_checkpoint(TRUNCATE)`),
    /// each outside a transaction; PostgreSQL runs `VACUUM`. It takes the database's lock a
    /// while: a file of many pages is rewritten.
    ///
    /// # Errors
    ///
    /// `PermissionDenied` for a database opened read-only, `TimedOut` when another connection
    /// holds it longer than the busy timeout, the database's own otherwise.
    pub fn compact(&self) -> Result<()> {
        self.refuse_write()?;
        match &self.backend {
            #[cfg(feature = "sqlite")]
            Backend::Sqlite(backend) => {
                self.counters.statement();
                self.counters.statement();
                backend.compact()
            }
            #[cfg(feature = "postgres")]
            Backend::Postgres(backend) => {
                self.counters.statement();
                backend.compact()
            }
        }
    }

    /// Copies the database to a new file at `path` while it is read and written, whole and as one
    /// moment had it: what is committed after the copy began is not in it.
    ///
    /// SQLite's online backup copies it page by page inside one read transaction, on a connection
    /// of its own, so the copy ends however busy the writers are, takes no slot of the pool (but
    /// for a database in memory) and, with the write-ahead log a database is opened with, holds up
    /// no writer; the log grows meanwhile, since it cannot be emptied past the copy's moment. In
    /// another journal mode a writer waits until the copy is made.
    ///
    /// The copy is its owner's alone, whatever the settings: on Unix mode `0600` from the call
    /// that makes the file, and given to the folder's owner when the superuser makes it in another
    /// user's; on Windows it takes its folder's access list. It is written beside
    /// `path`, under that name and `.<16 hex digits>.part`, and gets its name once it is whole. A
    /// failure removes it; a process killed meanwhile leaves the `.part` file, or an empty file at
    /// `path` when killed in the instant before the rename, never half a copy there.
    ///
    /// # Errors
    ///
    /// `Unsupported` on PostgreSQL, whose `pg_dump` does this. `Conflict` when there is anything at
    /// `path`, a link included, which is left as it is. `InvalidLocation` when its folder does not
    /// exist, `PermissionDenied` when the folder may not be written, `TimedOut` for a lock held
    /// longer than the busy timeout, and the database's own otherwise.
    pub fn copy_to(&self, path: &Path) -> Result<()> {
        match &self.backend {
            #[cfg(feature = "sqlite")]
            Backend::Sqlite(backend) => {
                self.counters.statement();
                backend.copy_to(path)
            }
            #[cfg(feature = "postgres")]
            Backend::Postgres(_) => {
                let _ = path;
                Err(Error::unsupported(
                    "a PostgreSQL database is not copied to a file here: use pg_dump",
                ))
            }
        }
    }

    /// `PermissionDenied` for a database opened read-only.
    fn refuse_write(&self) -> Result<()> {
        if self.settings.read_only {
            return Err(Error::new(
                ErrorKind::PermissionDenied,
                "the database was opened read-only",
            ));
        }
        Ok(())
    }

    /// Runs `work` in a write transaction: `READ COMMITTED` on PostgreSQL whatever the server's
    /// default, so each statement sees what the last writer committed, and `IMMEDIATE` on
    /// SQLite, so a read-then-write never meets another writer half-way. An `Err` from `work`
    /// rolls everything back. So does a statement that failed, even when `work` let the failure
    /// go and returned `Ok`: PostgreSQL can commit nothing after it, and SQLite is made to match.
    ///
    /// # Errors
    ///
    /// As [`read`](Self::read), and the first failed statement's kind, the transaction rolled
    /// back, when `work` returned `Ok` after it.
    pub fn write<T, E: From<Error>>(
        &self,
        work: impl FnOnce(&mut Transaction<'_>) -> core::result::Result<T, E>,
    ) -> core::result::Result<T, E> {
        self.run(Access::Write, None, false, work)
    }

    /// A transaction of the access and isolation given, for what [`read`](Self::read) and
    /// [`write`](Self::write) do not cover.
    pub fn transaction(&self, access: Access) -> TransactionBuilder<'_> {
        TransactionBuilder {
            database: self,
            access,
            isolation: None,
        }
    }

    /// Whether `tx` is a transaction of this handle.
    #[cfg(feature = "records")]
    pub(crate) fn began(&self, tx: &Transaction<'_>) -> bool {
        core::ptr::eq(tx.counters, &self.counters)
    }

    /// A write transaction that makes or checks the schema.
    pub(crate) fn migration<T>(
        &self,
        work: impl FnOnce(&mut Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        self.run(Access::Write, None, false, work)
    }

    fn run<T, E: From<Error>>(
        &self,
        access: Access,
        isolation: Option<Isolation>,
        lone: bool,
        work: impl FnOnce(&mut Transaction<'_>) -> core::result::Result<T, E>,
    ) -> core::result::Result<T, E> {
        if access == Access::Write {
            self.refuse_write()?;
        }
        // A lone statement is not a transaction, whatever the database does for it.
        if !lone {
            self.counters.transaction();
        }
        match &self.backend {
            #[cfg(feature = "sqlite")]
            Backend::Sqlite(backend) => {
                let _ = isolation;
                let mut connection = backend.checkout()?;
                let transaction = crate::sqlite::begin(&mut connection, access)?;
                let mut tx = Transaction {
                    inner: Inner::Sqlite(transaction),
                    counters: &self.counters,
                    lone: lone.then_some(0),
                    access,
                    failed: None,
                    clock: None,
                };
                let value = match work(&mut tx) {
                    Ok(value) => value,
                    Err(failure) => {
                        drop(tx);
                        // A file that changed under the read may have read as a damaged one.
                        connection.unchanged()?;
                        return Err(failure);
                    }
                };
                // Work that went on after a failed statement ends in it, as on PostgreSQL;
                // dropping the transaction rolls it back.
                if let Some(failure) = tx.went_on().filter(|_| !lone && access != Access::Read) {
                    return Err(failure.into());
                }
                tx.commit()?;
                connection.unchanged()?;
                Ok(value)
            }
            #[cfg(feature = "postgres")]
            Backend::Postgres(backend) => {
                let mut client = backend.checkout()?;
                if lone {
                    let mut tx = Transaction {
                        inner: Inner::Postgres(crate::postgres::Tx::Lone(&client)),
                        counters: &self.counters,
                        lone: Some(0),
                        access,
                        failed: None,
                        clock: None,
                    };
                    return work(&mut tx);
                }
                // A client whose connection the server closed since the last check is replaced
                // by the first statement that meets it, before anything is committed.
                let transaction =
                    crate::postgres::Tx::begin(&mut client, backend, access, isolation)?;
                let mut tx = Transaction {
                    inner: Inner::Postgres(transaction),
                    counters: &self.counters,
                    lone: None,
                    access,
                    failed: None,
                    clock: None,
                };
                let outcome = work(&mut tx);
                // PostgreSQL answers the commit of a transaction a statement failed in with a
                // rollback, which the driver reports as success: the work's `Ok` would hide it.
                let outcome = match (outcome, tx.went_on().filter(|_| access != Access::Read)) {
                    (Ok(_), Some(failure)) => Err(failure.into()),
                    (outcome, _) => outcome,
                };
                match (access, outcome) {
                    // Nothing was written, so there is nothing to wait for: dropping the
                    // transaction sends its rollback without waiting for the answer, one round
                    // trip less for a slow link to hold the connection.
                    (Access::Read, outcome) => outcome,
                    (_, Ok(value)) => {
                        tx.commit()?;
                        Ok(value)
                    }
                    (_, Err(failure)) => Err(failure),
                }
            }
        }
    }
}

/// A transaction waiting for its isolation, if it needs one other than its access's own.
#[derive(Debug)]
#[must_use]
pub struct TransactionBuilder<'a> {
    database: &'a Database,
    access: Access,
    isolation: Option<Isolation>,
}

impl TransactionBuilder<'_> {
    /// The isolation to begin with, in place of the access's own (`REPEATABLE READ` for a read,
    /// `READ COMMITTED` for a write). SQLite takes any and stays serializable.
    pub fn isolation(mut self, isolation: Isolation) -> Self {
        self.isolation = Some(isolation);
        self
    }

    /// Runs `work` in the transaction, as [`Database::read`] and [`Database::write`] do.
    ///
    /// # Errors
    ///
    /// As [`Database::read`].
    pub fn run<T, E: From<Error>>(
        self,
        work: impl FnOnce(&mut Transaction<'_>) -> core::result::Result<T, E>,
    ) -> core::result::Result<T, E> {
        self.database.run(self.access, self.isolation, false, work)
    }
}
