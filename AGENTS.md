# `coqui-db` — API header

Header-file-style reference for the `coqui-db` crate: every public item with its signature,
contract and gotchas, so the crate can be used without reading its source. It ships inside the
package and is self-contained. Development documentation lives with the source at
<https://github.com/Boriken-Dev/coqui-db>.

| Feature | Adds | Default |
| --- | --- | --- |
| `sqlite` | `Database` and its transactions on SQLite (`rusqlite`, bundled; needs a C compiler) | no |
| `postgres` | `Database` on PostgreSQL (`tokio-postgres`, `tokio-rustls`, `rustls` with ring, `rustls-native-certs`, `tokio`), and the `tls` module | no |
| `databases` | every database this release supports: `sqlite` and `postgres`, so a program enables `records` and `databases` and picks one by its location at run time | no |
| `testing` | `testing::TestSchema`, `testing::admin`, `testing::Scratch` and `testing::rows`, and with `records` `testing::layout`; implies `postgres` (`uuid`) | no |
| `guatiao` | guatiao's `ToValue`, `FromValue` and `Schema` derives on `Settings` (`guatiao`) | no |
| `records` | the `records` module: tables of records whose columns come from a guatiao schema; implies `guatiao`. `Store`, `RecordTx` and `Stored` need `sqlite` or `postgres` too | no |

MSRV 1.89, edition 2024. A default build depends on `coqui-builder` and `thiserror` and has no
driver: it reads a `Location`, a `Schema`'s text, a `Row` and the `Lease` rule. `Database`,
`DatabaseBuilder`, `TransactionBuilder`, `Transaction`, `Access`, `Isolation`, `Stats`, `Leases`,
`Claims`, `Listener`, `Event`, `Notification` and `FileAccess` exist with `sqlite` or `postgres`; only `postgres`
listens. The crate holds no `unsafe` (`#![forbid(unsafe_code)]`), no `static` and no logger;
with a driver it emits `tracing` events at `debug`, and one at `warn` (Records, "One question").

The root re-exports `Database`, `DatabaseBuilder`, `TransactionBuilder`, `Transaction`, `Access`,
`Isolation`, `Stats`, `FileAccess`, `Answer`, `Lease`, `Leases`, `Claims`, `Listener`, `Event`, `Notification`, `Dialect`, `Error`, `ErrorKind`, `Result`, `Location`, `TlsMode`, `Schema`,
`SchemaBuilder`, `Text`, `Settings`, `Row` and `Value`. The modules `location` (`redact`), `tls`
(`postgres`), `testing` (`testing`) and `records` (`records`) are public.

## Locations (`coqui_db::location`)

```rust
pub struct Location;   // Clone, PartialEq, Eq, FromStr, Display and Debug (password hidden)
impl Location {
    pub fn parse(text: &str) -> Result<Location>;
    pub fn file(path: &Path) -> Location;                // this build's one-file database (SQLite)
    pub fn memory() -> Location;                         // a private database in memory, a new one each call
    pub fn file_path(&self) -> Option<&Path>;            // the file, or a files: directory; None for a server or memory
    pub fn relative_to(&self, base: &Path) -> Location;  // a relative file joined to base; anything else as it is
    pub fn dialect(&self) -> Dialect;
    pub fn tls_mode(&self) -> TlsMode;            // SQLite answers Disable
    pub fn sqlite_path(&self) -> Option<&str>;
    pub fn files_path(&self) -> Option<&str>;     // a files: location's directory
    pub fn redacted(&self) -> String;
    pub fn as_str(&self) -> &str;                 // as given, password included
}
pub enum TlsMode { VerifyFull, Require, Disable }   // non_exhaustive
pub fn redact(text: &str) -> String;
```

`parse` reads `sqlite:PATH`, `sqlite://PATH`, `postgres://…`, `postgresql://…` and `files:PATH` (a
directory of records, `Dialect::Files`, which runs no SQL: `Database` refuses it as `Unsupported`);
anything else, an empty SQLite or files path, an `sslmode` other than `verify-full` (the default), `require` or `disable`, and
a malformed `%` escape in a parameter are `InvalidLocation`. A PostgreSQL URL's other parameters
pass to the server (`options=-c search_path=…`); `sslmode` and `sslrootcert` (a PEM file, or
`system`) are read here. `redact` shows only what is known to be harmless of a PostgreSQL URL: the
user and host, the path, and the values of `sslmode`, `sslrootcert`, `application_name`,
`connect_timeout`, `dbname`, `host`, `hostaddr`, `port`, `user`, `keepalives`, `keepalives_idle`,
`keepalives_interval`, `tcp_user_timeout`, `target_session_attrs`, `channel_binding` and
`load_balance_hosts` (compared on the decoded name, without letter case). The password of the user
info (`@`, `:` and `%` escapes in it included), every other parameter's value (`password`,
`sslpassword`, `passfile`, `options`, ...) and a fragment are `***`; a pair with no `=` is `***`. A
URL whose user info cannot be told from its path (a `/`, `?` or `#` before its last `@`) is shown as
its scheme and `***`. It matches the scheme without letter case and returns other text as it is. No
error message of this crate quotes a value of a location.

A caller names a database without naming its kind through `file(path)` and `memory()`, so a
location from configuration picks the database alone. `file` is `sqlite:` and the path
(`sqlite://` and the path when it starts with `//`); a relative path SQLite would read otherwise
(empty, `:memory:`, starting `file:`) gets `./` before it, and a path that is not Unicode keeps its
Unicode parts (U+FFFD for the rest). `memory()` is
`sqlite:file:/coqui-db-memory-<16 hex digits>?vfs=memdb`, random each call: the handles open at it
at once share one database (a pool of several connections, a second `Database`), and it is gone with
the last of them; a location of another call is another database. `file_path` is the SQLite file or
the `files:` directory, and `None` for a server, `:memory:`, `memory()` and any other SQLite URI
filename (`file:…`). `relative_to(base)` joins a relative, unrooted `file_path` to `base` (a path
read from a configuration file, joined to the file's folder) and returns any other location as it
is. Each round-trips through `parse` and `as_str`, and `redact` treats them as it treats any.

## Database (`Database`, `DatabaseBuilder`; `sqlite` or `postgres`)

```rust
impl Database {
    pub fn builder(location: Location) -> DatabaseBuilder;
    pub fn dialect(&self) -> Dialect;
    pub fn location(&self) -> &Location;
    pub fn settings(&self) -> &Settings;
    pub fn non_defaults(&self) -> Vec<coqui_builder::NonDefault>;
    pub fn stats(&self) -> Stats;                                   // { transactions, statements }
    pub fn file_access(&self) -> Option<FileAccess>;                // who may reach the SQLite file; None for a server or memory
    pub fn read<T, E: From<Error>>(&self, work: impl FnOnce(&mut Transaction<'_>) -> Result<T, E>) -> Result<T, E>;
    pub fn read_lone<T, E: From<Error>>(&self, work: impl FnOnce(&mut Transaction<'_>) -> Result<T, E>) -> Result<T, E>;
    pub fn read_one(&self, sql: &str, params: &[Value]) -> Result<Vec<Row>>;
    pub fn read_statement(&self, sql: &str, params: &[Value]) -> Result<Answer>;   // one query, with its column names
    pub fn write<T, E: From<Error>>(&self, work: impl FnOnce(&mut Transaction<'_>) -> Result<T, E>) -> Result<T, E>;
    pub fn transaction(&self, access: Access) -> TransactionBuilder<'_>;   // .isolation(Isolation).run(work)
    pub fn listen(&self, channels: &[&str]) -> Result<Listener>;           // PostgreSQL; Unsupported on SQLite
    pub fn listens(&self) -> bool;                                         // whether listen and notify work: PostgreSQL
    pub fn compact(&self) -> Result<()>;                                   // VACUUM; SQLite also empties its log
    pub fn copy_to(&self, path: &Path) -> Result<()>;                      // SQLite, to a new file; Unsupported on PostgreSQL
}

#[non_exhaustive] pub struct Answer { pub columns: Vec<String>, pub rows: Vec<Row> }   // Debug, Clone, PartialEq
#[non_exhaustive] pub enum FileAccess { OwnerOnly, Others { mode: u32 }, Unknown }   // Debug, Clone, Copy, PartialEq, Eq, Hash
```

`Database` is `Send + Sync`. Its calls block the calling thread: async code calls them through
`spawn_blocking`. PostgreSQL connections are driven by one current-thread Tokio runtime per
database, on a thread named `coqui-db-postgres`; the call waits on it with a parking executor that
never enters a runtime, so any thread works. Dropping the database stops the runtime and joins the
thread, waiting at most a second.

- **`read`**: `REPEATABLE READ READ ONLY` on PostgreSQL (one snapshot across statements), `DEFERRED`
  on SQLite; its rollback is not waited for.
- **`read_lone`**: on PostgreSQL the statement goes out with no transaction; a second statement is
  `Usage`. On SQLite it is a `DEFERRED` transaction. `read_one` is its one-query form.
- **`write`**: `READ COMMITTED` on PostgreSQL whatever the server's default, `IMMEDIATE` on SQLite. An
  `Err` from `work` rolls back. A statement that failed rolls back too, even when `work` let it go and
  returned `Ok`: the write then answers that statement's kind, saying the transaction was rolled back
  (PostgreSQL can commit nothing after a failure, and SQLite is made to match). This holds after a
  `ROLLBACK TO SAVEPOINT` too, and for an error the client finds before sending (a wrong parameter
  count): a write cannot recover from a failed statement and commit. A read answers what `work`
  returned.
- **`read_statement`** runs a person's own query and answers its column names with its rows (the
  names are there when no row came back; an `AS` alias is the name). `params` are `$1`, `$2`, …, and
  SQLite also takes `?`. It runs as `read` does, so the database refuses a change. The text is one
  statement with at most a closing `;`, and starts as a query: `SELECT`, `WITH`, `VALUES` or
  `EXPLAIN` (PostgreSQL also `TABLE` and `SHOW`). A second statement, any other first word
  (`PRAGMA`, `BEGIN`, `ATTACH`, a write) and a statement that turns out to write (`WITH x AS (…)
  DELETE …`) are `Usage`; SQLite's `pragma_…` table functions read what `PRAGMA` does.
- **`compact`** gives back unused space. SQLite runs `VACUUM`, then `PRAGMA wal_checkpoint(TRUNCATE)`
  so the log empties and the file shrinks, each on one connection with no transaction open;
  PostgreSQL runs `VACUUM`. It holds the database's lock for as long as the rewrite takes
  (`TimedOut` after `busy_timeout` on SQLite). `PermissionDenied` when read-only.
- **`copy_to(path)`** copies a SQLite database to a new file while it is read and written: whole, and as
  one moment had it. It is SQLite's online backup inside one read transaction, on a connection of its own
  (a database in memory is read through the pool), so it ends however busy the writers are and, in WAL
  mode, holds up none of them; the log grows until it is done. In another journal mode a writer waits for
  it. There may be nothing at `path`, a link included (`Conflict`, left as it is). The copy is its owner's
  alone on Unix (mode `0600` from the call that makes it; made by the superuser in another user's folder,
  that user's) and takes its folder's access list on Windows. It is written as
  `<path>.<16 hex digits>.part` and named when whole: a failure removes it, a process killed meanwhile
  leaves the `.part` file, or an empty file at `path` when killed in the instant before the rename.
  `InvalidLocation` for a folder that does not exist, `PermissionDenied` for one that may not be written,
  `TimedOut` for a lock held past `busy_timeout`. It works on a database opened read-only. PostgreSQL is
  `Unsupported`: use `pg_dump`.
- **`transaction(access).isolation(level).run(work)`**: `Access::{Read, Write}` and
  `Isolation::{ReadCommitted, RepeatableRead, Serializable}`; SQLite takes any isolation and stays
  serializable.
- On PostgreSQL a transaction's `START TRANSACTION` goes out in the same flush as its first statement
  (one round trip for both), and a transaction that runs no statement sends nothing; a serializable one
  begins at once. A transaction is never retried for the caller. A connection the server closed before
  the transaction began is replaced, and the begin and the first statement sent again once (nothing of
  the transaction had committed); a closed one found at checkout is replaced.

```rust
pub struct DatabaseBuilder;   // #[must_use]; every setter takes and returns self
impl DatabaseBuilder {
    pub fn settings(self, settings: Settings) -> Self;     // all at once, in place of those set so far
    pub fn password(self, password: impl Into<String>) -> Self;
    pub fn statement_timeout(self, timeout: Duration) -> Self;
    pub fn lock_timeout(self, timeout: Duration) -> Self;
    pub fn idle_in_transaction_timeout(self, timeout: Duration) -> Self;
    pub fn connect_timeout(self, timeout: Duration) -> Self;
    pub fn keepalives_idle(self, idle: Duration) -> Self;
    pub fn keepalives_interval(self, interval: Duration) -> Self;
    pub fn tcp_user_timeout(self, timeout: Duration) -> Self;
    pub fn busy_timeout(self, timeout: Duration) -> Self;
    pub fn pool_size(self, size: usize) -> Self;
    pub fn checkout_timeout(self, timeout: Duration) -> Self;
    pub fn listen_retry(self, retry: Duration) -> Self;
    pub fn listen_queue(self, events: usize) -> Self;
    pub fn session_setting(self, name: impl Into<String>, value: impl Into<String>) -> Self;   // PostgreSQL only
    pub fn sqlite_pragma(self, name: impl Into<String>, value: impl Into<String>) -> Self;    // SQLite only
    pub fn read_only(self, yes: bool) -> Self;                                 // default false
    pub fn owner_only(self, yes: bool) -> Self;                                // default true; SQLite on Unix
    pub fn schema(self, schema: Schema) -> Self;
    pub fn tls_roots(self, roots: tls::Roots) -> Self;                          // postgres
    pub fn tls_client_config(self, config: Arc<rustls::ClientConfig>) -> Self;  // postgres
    pub fn non_defaults(&self) -> Vec<coqui_builder::NonDefault>;
    pub fn open(self) -> Result<Database>;
}
```

`open` connects (so a wrong location fails at once) and brings the schema up to date. A location's own
parameters, and `-c` in its `options`, win over the builder's settings; the builder fills only what
the location leaves out. A dialect whose cargo feature is off is `Unsupported`; `pool_size(0)` and a
`session_setting` name that is not an identifier (`extension.name` is allowed) are `Usage`.
On PostgreSQL the three timeouts (`statement_timeout`, `lock_timeout`, `idle_in_transaction_timeout`)
travel with the connection's startup as `-c` options, so a connection costs one round trip and the
timeouts none; the other session settings are `SET` statements after it. A server that refuses
startup options (PgBouncer answers `unsupported startup parameter: options`, SQLSTATE `08P01`; a
server that does not know a setting answers `unrecognized configuration parameter`) is asked again
without them, its timeouts are sent with `SET`, and the connections after it start that way. A
pooler that accepts the option and ignores it (`ignore_startup_parameters = options`) leaves the
timeouts unset with no error: set them on the role or the database, or in the location's own
`options`, behind such a pooler.
`session_setting` values are quoted as literals; each is sent with `SET` on every new connection
unless the location's `options` set that name. **`session_setting` applies to PostgreSQL only; SQLite
ignores it.** SQLite's per-connection settings are `sqlite_pragma(name, value)`: each runs
`PRAGMA name = value` on every new connection of the pool, after the connection's own setup (WAL and
`busy_timeout`), so a pragma may override those. A name that is not an identifier, and a value that is
empty or holds anything but letters, digits, `_`, `-`, `+` and `.` (`foreign_keys` `OFF`,
`synchronous` `NORMAL`, `cache_size` `-2000`), is `Usage` from `open`, before anything runs. PostgreSQL
ignores pragmas. The bundled SQLite is built with `foreign_keys` on, and `synchronous` is 2 (FULL). `tls_client_config` replaces the configuration the
`sslmode` would build, for any mode but `disable`.

**`read_only(true)`** (`Settings::read_only`) makes a database that can only be read. SQLite opens the
file with `SQLITE_OPEN_READ_ONLY` and `query_only` on, never switches the journal mode, makes no file
(a missing one fails to open) and reads the file's header, so a file or a directory that cannot be
written is no obstacle, and a file that is not a database fails `open` as `InvalidData`. A database in
WAL mode in a directory that cannot be written, where SQLite cannot make its `-shm`, opens as SQLite's
`immutable` when there is no `-wal` beside it or an empty one. **Nobody may write to the file meanwhile**:
SQLite takes no lock on it then and does not look for changes. The crate looks at the file's length and
time around each transaction and answers `Contended` for one it changed under (read again); that is a help
and no guarantee. With a `-wal` that holds something, `open` is `LogWaiting`, never the older state the file
alone holds: open the database once where its directory can be written. A file of 0 bytes beside a `-wal` that
holds something is `LogWaiting` anywhere, and the log is left (SQLite would remove it unread). Only
`read_only` does any of this.
PostgreSQL sets `default_transaction_read_only = on` on each connection. Any write transaction
(`write`, `transaction(Access::Write)`, and so a `schema` given to the builder), a statement that
writes, and `compact` are `PermissionDenied`. A `records::Store` opened on it only checks: a database
with no table at all (a SQLite file of 0 bytes included) is `NoStore`; the schema never opened in one that
holds other tables, or at a version below the stored one, is `SchemaLacking`; one above is
`SchemaNewer`; what a writer would have made or changed is `SchemaLacking` too, and nothing is made.

**`owner_only`** (`Settings::owner_only`, on by default) makes a SQLite file the database makes its
owner's alone. On Unix the file has mode `0600` from the call that makes it (there is no moment at which
others may open it), and SQLite gives the `-wal`, `-shm` and `-journal` it makes beside it, then or
later, the file's mode and owner whatever the umask. Made by the superuser in another user's folder, the
file is given to that user and group. A link to nothing in the file's place is `InvalidLocation`, and
nothing is made through it; a link to a file opens the file. A file that is there keeps the permissions
it has: `Database::file_access()` tells them at each call, `OwnerOnly`, `Others { mode }` (the bits of
the file, its `-wal` and its `-shm` together) or `Unknown`, and the caller decides (narrow the file while
nothing has it open: a log that is there keeps its own). Only Unix does it: on Windows a new file takes
its folder's access list and `file_access` is `Unknown`. A URI filename (`sqlite:file:…`) is made by
SQLite and the umask. `false` leaves every file to SQLite and the umask, as before.

## Transactions (`Transaction`)

```rust
impl Transaction<'_> {
    pub fn dialect(&self) -> Dialect;
    pub fn execute(&mut self, sql: &str, params: &[Value]) -> Result<u64>;        // rows changed
    pub fn query(&mut self, sql: &str, params: &[Value]) -> Result<Vec<Row>>;
    pub fn query_opt(&mut self, sql: &str, params: &[Value]) -> Result<Option<Row>>;
    pub fn batch(&mut self, sql: &str) -> Result<()>;                               // no parameters; several statements
    pub fn now(&mut self) -> Result<f64>;                                           // the database's clock, Unix seconds; one instant per transaction
    pub fn notify(&mut self, channel: &str, payload: &str) -> Result<()>;           // delivered at commit; see LISTEN
}
```

`now` is one instant per transaction, every call answering the same: the clock as the first call
in the transaction reads it, on both databases (PostgreSQL's `clock_timestamp()`, SQLite's
`unixepoch`; milliseconds on SQLite, microseconds on PostgreSQL). A transaction that waits on a lock
before its first call reads the clock after the wait, so call it once the transaction holds what it
decides on. `Dialect::now_expr()` is the instant of the statement that holds it
(`statement_timestamp()` on PostgreSQL), which is not `now`'s: bind `now` where the two must
agree.

Write SQL once with `$n` parameters. On SQLite `$` followed by digits becomes `?` and the digits,
except inside a quoted string, a quoted name (`"…"`, `` `…` ``, `[…]`) or a comment. `Stats` counts
transactions (a lone read is not one) and statements; opening with a schema counts its own.

## Values (`Value`, `Row`)

```rust
pub enum Value { Null, Int(i64), Real(f64), Text(String), Bytes(Vec<u8>) }
// From: &str, String, &String, i64, i32, u32, usize (saturating), f64, bool (1/0), &[u8], Option<T: Into<Value>>,
//       and with `guatiao` a guatiao::Timestamp (its RFC 3339 text, Value::Text)
impl Row {
    pub fn new(values: Vec<Value>) -> Row;
    pub fn len(&self) -> usize;  pub fn is_empty(&self) -> bool;
    pub fn get(&self, index: usize) -> Option<&Value>;
    pub fn text(&self, index: usize) -> Result<String>;     pub fn opt_text(..) -> Result<Option<String>>;
    pub fn int(&self, index: usize) -> Result<i64>;         pub fn opt_int(..) -> Result<Option<i64>>;
    pub fn real(&self, index: usize) -> Result<f64>;        pub fn opt_real(..) -> Result<Option<f64>>;
    pub fn bytes(&self, index: usize) -> Result<Vec<u8>>;   pub fn opt_bytes(..) -> Result<Option<Vec<u8>>>;
    pub fn into_values(self) -> Vec<Value>;
}
```

An accessor is `InvalidData` for a missing column, a `NULL` where there must be none, or another type;
the message names the column and the types, never the value. PostgreSQL `BOOL` and `INT2` columns
come back as `Int`. Other column types are read as text: cast what has no `Value` form (`::text`).

**PostgreSQL parameter types.** A statement with parameters is one round trip, in a transaction and
alone (`query`, `execute`, `read_statement`, `read_one`): nothing is prepared first. The server infers
each parameter's type from the SQL, as for a prepared statement, and reads the value's text for it:
an `Int` as its digits, a `Real` as its shortest decimal text (`NaN`, `inf`), a `Text` as it is, `Null`
as `NULL`. So `1` is a `bool`, an `int4` or a `numeric` as the SQL needs, and a `box`, `jsonb`,
`timestamptz`, `float4`, `uuid` or `numeric` parameter takes its text with no cast (`::text::box` still
works). A value the inferred type cannot read (an integer past `int2` or other than 0 and 1 for a `bool`,
`{not json` for `jsonb`) is the
server's refusal (`Other`) and writes nothing. A `Bytes` goes as raw bytes, which `bytea` and `text`
read alike. A parameter nothing in the SQL types (`SELECT $1`) is the server's refusal, as before.
Reading goes the other way: select `col::text`, or `col::float8` for a `float4`. A `read_statement`
that answers no row asks the server for its column names in a second round trip.

## Schemas (`Schema`, `SchemaBuilder`, `Text`)

```rust
impl Schema {
    pub fn builder(version_table: &str, version: i64) -> SchemaBuilder;
    pub fn version(&self) -> i64;   pub fn version_table(&self) -> &str;
    pub fn statements(&self, dialect: Dialect) -> Vec<&str>;
    pub fn check_version(&self, found: i64) -> Result<()>;                    // SchemaNewer when found > version
    pub fn stored_version(&self, tx: &mut Transaction<'_>) -> Result<i64>;   // sqlite or postgres
    pub fn objects_present(&self, tx: &mut Transaction<'_>) -> Result<BTreeSet<String>>;  // lower-case names
}
impl SchemaBuilder {   // #[must_use]
    pub fn lock_key(self, key: i64) -> Self;                       // fits i32; default derived from the version table
    pub fn label(self, label: &str) -> Self;                       // names the schema's source in refusals
    pub fn objects(self, text: Text) -> Self;
    pub fn seed(self, inserts: Text, count_query: impl Into<String>, fewer_than: i64) -> Self;
    pub fn step(self, version: i64, text: Text) -> Self;
    pub fn build(self) -> Result<Schema>;
}
impl Text { pub fn new() -> Text; pub fn sqlite(self, ..) -> Text; pub fn postgres(self, ..) -> Text; pub fn shared(self, ..) -> Text;
             pub fn and(self, next: Text) -> Text; }
```

`Text` is a dialect's own text, else the shared one; `build` refuses a text a dialect has neither
for (`Usage`; pass `""` for none). `a.and(b)` is a's text then b's, dialect
by dialect (what `Leases::schema` is joined to a schema with); a dialect either lacks stays without. The objects are repeatable statements: `CREATE TABLE`, `CREATE
VIRTUAL TABLE`, `CREATE INDEX`, `CREATE UNIQUE INDEX` and `CREATE VIEW`, each with `IF NOT EXISTS`,
and `CREATE OR REPLACE VIEW`; anything else is `InvalidData`. A `;` inside a string, a quoted name, a
dollar-quoted body or a comment does not split a statement. A seed is `INSERT` statements. The
version table is made when the objects do not make it (a `version BIGINT` column).

Opening first asks one question, outside any transaction and with no lock: the stored version, the
names and columns the database holds of what the schema makes, and each seed's count. When the version
is the schema's, nothing is missing and no seed is short, the open ends there, whatever another
connection holds; a newer version is `SchemaNewer` there. It looks at all the full way looks at, so
nothing goes unnoticed. Otherwise (or when a `count_query` cannot stand in parentheses inside another
query, as one ending in `;`) it runs two write transactions, each under
`pg_advisory_xact_lock(lock_key, hashtext(current_schema()))` on PostgreSQL:

1. Read the stored version and refuse a newer one (`SchemaNewer`) before anything is made; make the
   missing tables; run each seed whose `count_query` answers fewer than `fewer_than`; run the steps
   above the stored version in order, each recording its version; record the schema's version if
   it is not yet. A database with no version table is new: it runs no step and takes the version.
2. Make the missing indexes and views, then refuse a table that lacks a column its statement
   names (`SchemaLacking`, naming each table and column and the label). A column the schema does not
   name is left alone.

Nothing runs when nothing is missing, so a role without `CREATE` opens a whole database. When
something is missing and the role may not make it, the open is `PermissionDenied` naming everything
missing, the role and the schema. A view is made when missing, not replaced.

## Leases (`Lease`; `Leases` with `sqlite` or `postgres`)

```rust
pub struct Lease;   // Debug, Clone, PartialEq
impl Lease {
    pub fn next(name: &str, current: Option<&Lease>, holder: &str, ttl: Duration, now: f64) -> Option<Lease>;
    pub fn name(&self) -> &str;  pub fn holder(&self) -> &str;
    pub fn expires(&self) -> f64;                  // Unix seconds on the database's clock
    pub fn term(&self) -> u64;
}
pub struct Leases;   // Debug, Clone
impl Leases {
    pub fn new(table: &str) -> Result<Leases>;      // Usage unless an identifier
    pub fn table(&self) -> &str;
    pub fn schema(&self) -> Text;                   // the table: name PRIMARY KEY, holder, expires, term
    pub fn acquire(&self, tx: &mut Transaction<'_>, name: &str, holder: &str, ttl: Duration) -> Result<Option<Lease>>;
    pub fn current(&self, tx: &mut Transaction<'_>, name: &str) -> Result<Option<Lease>>;
    pub fn release(&self, tx: &mut Transaction<'_>, name: &str, holder: &str) -> Result<bool>;
}
```

`Lease::next` is the whole rule, with no database: the holder asking again keeps its term and has its
expiry moved to `now + ttl`; another holder is refused (`None`) while `expires >= now`; otherwise the
lease is taken with the next term (1 for a name never held). Add `Leases::schema()` to your `Schema`
with `Text::and`. `acquire` runs in a `Database::write` (`Usage` in a read, for an empty name or
holder, or a zero `ttl`): it inserts the row if absent (`ON CONFLICT DO NOTHING`), reads it (`FOR
UPDATE` on PostgreSQL; SQLite's `IMMEDIATE` transaction holds the write lock), asks `Lease::next` at
`tx.now()`, the transaction's one instant, and writes the answer, so two askers never both win; `ttl`
counts from that instant, not from the commit. A holder renews by asking again
before `expires`: ask every `ttl / 3`. `current` is the live lease (held and not lapsed by the
database's clock) and works in a read. `release` empties the holder and expires the lease, keeping
the term, so the next asker, the releasing holder included, gets term + 1; it is `true` when
`holder` held it.

## Claims (`Claims`; `sqlite` or `postgres`)

```rust
pub struct Claims;   // Debug, Clone, PartialEq, Eq; #[must_use] builder
impl Claims {
    pub fn new(table: &str) -> Claims;           // key "id", holder "claimed_by", until "claimed_until", ready "1 = 1"
    pub fn key(self, column: &str) -> Claims;    pub fn holder(self, column: &str) -> Claims;
    pub fn until(self, column: &str) -> Claims;
    pub fn ready(self, condition: &str) -> Claims;   // SQL; may use $5 onward
    pub fn order(self, order: &str) -> Claims;       // SQL; default the key; may use $5 onward
    pub fn set(self, assignments: &str) -> Claims;   // SQL run on each row claimed, e.g. "attempts = attempts + 1"; may use $5 onward
    pub fn returning(self, columns: &[&str]) -> Claims;   // default the key
    pub fn claim(&self, tx: &mut Transaction<'_>, holder: &str, ttl: Duration, limit: usize) -> Result<Vec<Row>>;
    pub fn claim_with(&self, tx: &mut Transaction<'_>, holder: &str, ttl: Duration, limit: usize, params: &[Value]) -> Result<Vec<Row>>;
    pub fn holds(&self, tx: &mut Transaction<'_>, holder: &str, key: impl Into<Value>) -> Result<bool>;
    pub fn renew(&self, tx: &mut Transaction<'_>, holder: &str, keys: &[Value], ttl: Duration) -> Result<u64>;
    pub fn release(&self, tx: &mut Transaction<'_>, holder: &str, keys: &[Value]) -> Result<u64>;
}
```

The table is the caller's: a key, a holder column (text, `NULL` or empty when unclaimed) and an until
column (floating point, Unix seconds). `claim` runs in a `Database::write` and updates up to `limit`
rows that are `ready` and unclaimed or lapsed (`until` before `tx.now()`), in `order`, then returns
the `returning` columns as they are after the update. On PostgreSQL the choice is `FOR UPDATE SKIP
LOCKED`: a claimer skips rows another transaction holds and never waits for them. On SQLite the same
statement runs under the write transaction's lock, so one claimer at a time chooses and the next
sees the rows taken. "Now" is `tx.now()`, the transaction's one instant, and `ttl` counts from it, so
a claim taken late in a long transaction has that much less of it left at commit. `renew` moves
`until` to `ttl` from now on the rows `holder` holds; `release`
clears holder and until; both return the rows changed (0 for another holder's rows). Every call is
`Usage` in a read transaction (but `holds`, which only reads), and the table and column names are
checked as identifiers (`[A-Za-z_][A-Za-z0-9_]*`, `Usage` otherwise) before anything is sent.

`ready`, `order` and `set` are SQL you write, put in the statement as given, so a value that depends on
the claimer is a parameter, never pasted into the text. The claim's own parameters are `$1` to `$4`
(holder, the lapse time, now, the limit); `claim_with` appends yours after them, so `params[0]` is
`$5`: `.ready("needs IS NULL OR needs IN ($5, $6)")` with `&[Value::from("gpu"), Value::from("tape")]`.
Every parameter must appear in the statement, and its type is what PostgreSQL infers from where it
stands (see Values, PostgreSQL parameter types). `claim` is `claim_with` with none.

`holds(tx, holder, key)` is true when the row `key` is claimed by `holder` and `until` is not before
`tx.now()`: live, on the database's clock. It works in a read. **`renew` checks the holder only, not
the lapse**: a claim that lapsed and that nobody took is made live again by its old holder's `renew`.
A worker that must not carry on after its claim lapsed asks `holds` first (in the transaction that
does the work). Once another holder has taken the row, `renew` is 0 and `holds` is false.

## LISTEN and NOTIFY (`Database::listen`, `Transaction::notify`)

```rust
impl Dialect { pub fn supports_listen(self) -> bool; }   // PostgreSQL true, SQLite and Files false
impl Database { pub fn listen(&self, channels: &[&str]) -> Result<Listener>; pub fn listens(&self) -> bool; }
impl Transaction<'_> { pub fn notify(&mut self, channel: &str, payload: &str) -> Result<()>; }
pub struct Listener;   // Debug, Send; #[must_use]; dropping it ends its connection
impl Listener {
    pub fn recv(&self, timeout: Duration) -> Result<Option<Event>>;   // None when none came in time
    pub fn try_recv(&self) -> Result<Option<Event>>;
}
#[non_exhaustive] pub enum Event { Notification(Notification), Reconnected, Lagged }   // Debug, Clone, PartialEq, Eq
#[non_exhaustive] pub struct Notification { pub channel: String, pub payload: String, pub process_id: i32 }
```

`Database::listens()` says whether `listen` and `notify` work on the database without naming its
dialect (`Dialect::supports_listen` of its dialect): true on PostgreSQL, false on SQLite. A records
store has the same in `Store::listens`, `Store::listen` and `RecordTx::notify` (Records, below).
`listen` opens a connection of its own on the database's runtime (it takes no slot of the pool), issues
`LISTEN` for each channel and returns once the server has answered. A channel is an identifier of at
most 63 bytes (`Usage` otherwise, as is no channel), and its case is kept. `notify` runs
`SELECT pg_notify($1, $2)` in a write transaction: it is delivered when the transaction commits and
never if it rolls back; a payload of 8000 bytes or more is `Usage` before anything is sent. When the
listener's connection is lost it is made again every `listen_retry` (1 s by default) with `LISTEN`
issued again, and `Event::Reconnected` comes before any later notification: **what was sent while it
was down is lost**, so read your state again on `Reconnected`. `recv` and `try_recv` are
`ConnectionLost` once the database is dropped. At most `listen_queue` events (default 1024; 0 is
`Usage` from `listen`) wait to be read. When one more comes, the queued events and that one are
dropped and a single `Event::Lagged` takes their place: it means the same as `Reconnected`, read your
state again. Events that come after it queue in order behind it, and a reader that keeps up never sees
it. On SQLite,
`listen` and `notify` are `Unsupported`: SQLite tells no other process of a write, and the crate offers no
polling. Several processes may have one file open (Gotchas); ask `counter_of` whether another has written.

## Records (`coqui_db::records`, `records`)

```rust
pub struct Table<T = guatiao::Value>;   // Clone, Debug; builders are #[must_use]
impl Table {
    pub fn new<T: guatiao::Schema>(name: &str) -> Table<T>;                   // Table::new::<Job>("jobs")
    pub fn from_schema(name: &str, schema: guatiao::schema::SchemaRef<'_>) -> Table;   // rows as guatiao::Value
}
impl<T> Table<T> {
    pub fn key(self, fields: &[&str]) -> Self;                     // fields of the record, in order
    pub fn key_column(self, name: &str, kind: ColumnKind) -> Self; // a key part outside the record: Int, Text, Bytes, TimeSpec or Timestamp
    pub fn assigned_key(self, name: &str) -> Self;                 // the whole key: an Int outside the record the database assigns
    pub fn assigned_key_field(self, field: &str) -> Self;          // the whole key: an Int field of the record the database assigns
    pub fn flatten(self, column: &str) -> Self;                    // a nested map of fixed fields as <column>_<field> columns
    pub fn native_timestamp(self, column: &str) -> Self;           // an instant column in the store's own type, to the microsecond
    pub fn index(self, columns: &[&str]) -> Self;                  // columns may include REVISION
    pub fn index_ordered(self, columns: &[&str], descending: &[&str]) -> Self;   // an index whose `descending` columns run high to low
    pub fn index_where(self, columns: &[&str], only: &Filter) -> Self;   // a partial index of the rows `only` answers
    pub fn unique(self, name: &str, columns: &[&str]) -> Self;     // a UNIQUE constraint outside the key, named; may include REVISION
    pub fn text_index(self, column: &str, search: TextSearch) -> Self;   // words of a text column, for Filter::matches
    pub fn text_index_where(self, column: &str, search: TextSearch, only: &Filter) -> Self;   // of the rows `only` answers
    pub fn bounds_index(self, bounds: Bounds<'_>) -> Self;         // a box of four real columns, for within and intersects
    pub fn hash_index(self, column: &str) -> Self;                 // equality on a value of any length
    pub fn vector(self, column: &str, vector: Vector) -> Self;     // a list of numbers as a vector, for RecordTx::nearest; after flatten
    pub fn name(&self) -> &str;
    pub fn columns(&self) -> &[Column];
    pub fn key_columns(&self) -> impl Iterator<Item = &Column>;
}
pub struct Column;   // Debug, Clone, PartialEq
impl Column { pub fn name(&self) -> &str; pub fn kind(&self) -> ColumnKind; pub fn is_nullable(&self) -> bool;
              pub fn default(&self) -> Option<&guatiao::Value>; pub fn is_field(&self) -> bool;
              pub fn is_assigned(&self) -> bool; pub fn vector(&self) -> Option<Vector>; }
#[non_exhaustive] pub enum ColumnKind { Int, Real, Text, Bytes, Bool, Timestamp, Nested, TimeSpec, Vector }   // Copy, Eq, Hash
pub struct Vector;   // Debug, Clone, Copy, PartialEq, Eq, Hash
impl Vector {
    pub const LONGEST: usize = 65_536;                             // numbers: 256 KiB in every row
    pub const fn new(length: usize, distance: Distance) -> Vector;
    pub const fn length(&self) -> usize;  pub const fn distance(&self) -> Distance;
}
#[non_exhaustive] pub enum Distance { Cosine }   // Copy, Eq, Hash: 1 - cos, in 0..=2
#[non_exhaustive] pub enum TextSearch { Words, Simple }   // Copy, Eq, Hash: pre-split words, or each store's free-text parser
pub struct Bounds<'a> { pub min_x: &'a str, pub max_x: &'a str, pub min_y: &'a str, pub max_y: &'a str }   // column names; Copy, Eq
pub struct Area { pub min_x: f64, pub max_x: f64, pub min_y: f64, pub max_y: f64 }   // edges included; Copy, PartialEq
pub struct Words;   // Debug, Clone, PartialEq, Eq; #[must_use]
impl Words {
    pub fn any<S: AsRef<str>>(terms: impl IntoIterator<Item = S>) -> Result<Words>;   // a row holding one of them
    pub fn all(text: &str) -> Result<Words>;      // a row holding every word of `text`
    pub fn phrase(text: &str) -> Result<Words>;   // a row holding the words of `text` in a row, in order
    pub fn split(text: &str) -> impl Iterator<Item = String> + '_;   // the one rule: runs of letters and digits, lower-cased
}   // Usage when the text holds no word
pub fn floor_microseconds(at: guatiao::Timestamp) -> guatiao::Timestamp;   // what a Timestamp column keeps of `at`

pub struct RecordSchema;   // Debug, Clone
pub const REVISION: &str = "coqui_db_revision";   // the column the store keeps: name it in a Filter or Order
impl RecordSchema {
    pub fn builder(name: &str, version: i64) -> RecordSchemaBuilder;   // name: where its version is kept
    pub fn name(&self) -> &str;
    pub fn version(&self) -> i64;
    pub fn tables(&self) -> impl Iterator<Item = &str>;
}
impl RecordSchemaBuilder {   // #[must_use]
    pub fn table<T>(self, table: &Table<T>) -> Self;
    pub fn step(self, version: i64, step: Step) -> Self;   // 1..=version; run by version, then as given
    pub fn existing(self, version: i64, tables: &[&str]) -> Self;   // where a database made without this crate starts
    #[deprecated] pub fn objects(self, text: Text) -> Self;   // indexes and views in SQL, made where missing, remade with a new version
    pub fn require_hold(self) -> Self;                     // a write to its tables needs RecordTx::hold first
    pub fn oldest(self, version: i64) -> Self;             // a store kept below it is refused before any step
    pub fn build(self) -> Result<RecordSchema>;            // Usage for a refused table or step
}
pub struct Step;   // Debug, Clone
impl Step {
    pub fn add_table(table: &str) -> Step;
    pub fn add_column(table: &str, column: &str) -> Step;   // nullable, or with a default
    pub fn add_index(table: &str, columns: &[&str]) -> Step;
    pub fn drop_index(table: &str, columns: &[&str]) -> Step;   // drops the index an earlier version declared there (its `coqui_ix_` name); Usage at build while the table still declares one
    pub fn add_unique(table: &str, name: &str) -> Step;    // makes the unique the table declares under `name`
    pub fn add_text_index(table: &str, column: &str) -> Step;   // makes the declared index from the rows
    pub fn add_bounds_index(table: &str) -> Step;
    pub fn add_hash_index(table: &str, column: &str) -> Step;
    pub fn replacing(self, names: &[&str]) -> Step;   // what an add_index, add_unique or declared-index step takes over or drops: indexes, tables, views, triggers, columns
    pub fn copy<T>(from: &Table<T>, into: &str,
                   convert: impl Fn(guatiao::Value) -> Result<guatiao::Value, guatiao::MapError> + Send + Sync + 'static) -> Step;
    pub fn dropping(self, names: &[&str]) -> Step;   // a copy's leave to drop what was made outside the store
}

pub struct Filter;   // Debug, Clone, PartialEq, Default (all); #[must_use]
impl Filter {
    pub fn all() -> Filter;
    pub fn eq(column: &str, value: impl Into<Value>) -> Filter;   // also ne, lt, le, gt, ge
    pub fn in_list<V: Into<Value>>(column: &str, values: impl IntoIterator<Item = V>) -> Filter;
    pub fn is_null(column: &str) -> Filter;  pub fn not_null(column: &str) -> Filter;
    pub fn prefix(column: &str, prefix: &str) -> Filter;           // text, case kept
    pub fn contains(column: &str, needle: &str) -> Filter;         // text, case kept, literal; empty = every row with a value
    pub fn suffix(column: &str, suffix: &str) -> Filter;           // text, case kept, literal; empty = every row with a value
    pub fn in_query(column: &str, query: Query) -> Filter;         // column IN (query), read by the database
    pub fn tuple_in_query(columns: &[&str], query: Query) -> Filter;   // (a, b) IN (query)
    pub fn past(order: &Order, cursor: &[Value]) -> Filter;        // keyset: strictly after the cursor in `order`
    pub fn at_or_past(order: &Order, cursor: &[Value]) -> Filter;  // the cursor's row too
    pub fn matches(column: &str, words: Words) -> Filter;          // by the column's text index
    pub fn within(area: Area) -> Filter;  pub fn intersects(area: Area) -> Filter;   // by the table's bounds index
    #[deprecated] pub fn in_select<V: Into<Value>>(column: &str, select: &str, params: impl IntoIterator<Item = V>) -> Filter;
    pub fn and(self, other: Filter) -> Filter;  pub fn or(self, other: Filter) -> Filter;
    pub fn not(self) -> Filter;   // every row the filter does not answer, rows with empty columns included
}
pub struct Expr;   // Debug, Clone, PartialEq; #[must_use]; a value worked out by the database, per row
impl Expr {
    pub fn column(name: &str) -> Expr;  pub fn value(value: impl Into<Value>) -> Expr;  pub fn null() -> Expr;
    pub fn duration(span: core::time::Duration) -> Expr;   // a span of nanoseconds, to add to an instant
    pub fn now() -> Expr;                                  // the transaction's clock: RecordTx::now
    pub fn add(self, other: Expr) -> Expr;  pub fn sub(self, other: Expr) -> Expr;  pub fn coalesce(self, other: Expr) -> Expr;
    pub fn mul(self, other: Expr) -> Expr;  pub fn div(self, other: Expr) -> Expr;   // numbers; / 0 is empty
    pub fn floor(self) -> Expr;  pub fn least(self, other: Expr) -> Expr;  pub fn byte_length(self) -> Expr;
    pub fn named(self, name: &str) -> Expr;   // its name in Query::select, an order and group_by
    pub fn count() -> Expr;  pub fn count_distinct(of: Expr) -> Expr;   // aggregates: select, having, a grouped order
    pub fn count_values(of: Expr) -> Expr;   // rows where `of` is not empty; where count() is
    pub fn min(of: Expr) -> Expr;  pub fn max(of: Expr) -> Expr;  pub fn avg(of: Expr) -> Expr;  pub fn sum(of: Expr) -> Expr;
    pub fn running_sum(column: &str, order: &Order) -> Expr;   // select and having of a query not grouped
    pub fn eq(self, other: Expr) -> Filter;   // also ne, lt, le, gt, ge: a Filter comparing two expressions
}
pub struct Order;   // Debug, Clone, PartialEq, Eq, Default (by key); #[must_use]
impl Order { pub fn by_key() -> Order; pub fn asc(column: &str) -> Order; pub fn desc(column: &str) -> Order;
             pub fn then_asc(self, column: &str) -> Order; pub fn then_desc(self, column: &str) -> Order;
             pub fn asc_by(expr: Expr) -> Order; pub fn desc_by(expr: Expr) -> Order;   // an expression reading a column
             pub fn then_asc_by(self, expr: Expr) -> Order; pub fn then_desc_by(self, expr: Expr) -> Order;
             pub fn empty_first(self) -> Order; pub fn empty_last(self) -> Order;   // of the last key added
             pub fn reversed(&self) -> Order; }   // every key and the key tie-break turned around
pub struct Query;   // Debug, Clone, PartialEq; #[must_use]; a read of one table, or a set operation of reads
impl Query {
    pub fn table<T>(table: &Table<T>) -> Query;   // its key columns, every row
    pub fn columns(self, names: &[&str]) -> Query;   // in place of the key columns; REVISION allowed
    pub fn select(self, exprs: impl IntoIterator<Item = Expr>) -> Query;   // expressions in place of columns
    pub fn filter(self, filter: Filter) -> Query;    // and-ed with an earlier one
    pub fn group_by(self, names: &[&str]) -> Query;   // columns or named select items
    pub fn having(self, filter: Filter) -> Query;    // over the groups, or the rows with their running sums
    pub fn distinct(self) -> Query;
    pub fn order(self, order: Order) -> Query;  pub fn limit(self, rows: u64) -> Query;  pub fn offset(self, rows: u64) -> Query;
    pub fn union(self, other: Query) -> Query;  pub fn intersect(self, other: Query) -> Query;  pub fn except(self, other: Query) -> Query;
}
pub struct Nearest;   // Debug, Clone, PartialEq; #[must_use]; the rows whose vector is nearest one
impl Nearest {
    pub fn to(column: &str, to: &[f32]) -> Nearest;
    pub fn filter(self, filter: Filter) -> Nearest;   // and-ed with an earlier one; before the limit
    pub fn limit(self, rows: u64) -> Nearest;         // required: 1 to 32,766 over the key's SQL columns
}

// with `sqlite` or `postgres`:
pub struct Store;   // Debug
impl Store {
    pub fn open(location: Location, schema: &RecordSchema, settings: Settings) -> Result<Store>;
    pub fn with_database(database: Database, schema: &RecordSchema) -> Result<Store>;
    pub fn open_schemas(location: Location, schemas: &[&RecordSchema], settings: Settings) -> Result<Store>;   // several schemas, asked once
    pub fn with_schemas(database: Database, schemas: &[&RecordSchema]) -> Result<Store>;   // the first of the list is `schema()`; one question and one check for all
    pub fn attach(&mut self, schema: &RecordSchema) -> Result<()>;   // another schema's tables, in the same transactions
    pub fn check(&self) -> Result<()>;       // the whole check an open may skip, of every schema opened or attached; writes nothing
    pub fn retire(&self, name: &str, rows: Retire) -> Result<Vec<Retired>>;   // drops a schema's tables and bookkeeping
    pub fn database(&self) -> Option<&Database>;
    pub fn schema(&self) -> &RecordSchema;   // the one opened with, at its current version
    pub fn listens(&self) -> bool;           // whether listen and RecordTx::notify work: PostgreSQL
    pub fn listen(&self, channels: &[&str]) -> Result<Listener>;   // Database::listen on the store's database
    pub fn read<T, E: From<Error>>(&self, work: impl FnOnce(&mut RecordTx<'_>) -> Result<T, E>) -> Result<T, E>;
    pub fn write<T, E: From<Error>>(&self, work: impl FnMut(&mut RecordTx<'_>) -> Result<T, E>) -> Result<T, E>;   // runs again when Contended
}
pub enum Retire { IfEmpty, EvenWithRows }   // Debug, Clone, Copy, PartialEq, Eq
#[non_exhaustive] pub struct Retired { pub table: String, pub rows: u64 }   // Debug, Clone, PartialEq, Eq
pub trait AnyTable: Send + Sync {}   // sealed; every Table<T>: `&[&briefs, &leases]` names tables of several types
impl<'a> RecordTx<'a> {   // Debug
    pub fn within(tx: &'a mut Transaction<'_>, store: &'a Store) -> Result<RecordTx<'a>>;   // over the caller's transaction
    pub fn hold(&mut self, tables: &[&dyn AnyTable]) -> Result<()>;   // every counter the transaction writes, first, one statement
    pub fn insert<T: Walk>(&mut self, table: &Table<T>, row: &T) -> Result<i64>;   // the revision written
    pub fn insert_at<T: Walk>(&mut self, table: &Table<T>, key: &[Value], row: &T) -> Result<i64>;
    pub fn insert_assigned<T: Walk>(&mut self, table: &Table<T>, row: &T) -> Result<Assigned>;   // the key the database gave
    pub fn put<T: Walk>(&mut self, table: &Table<T>, row: &T) -> Result<i64>;
    pub fn put_at<T: Walk>(&mut self, table: &Table<T>, key: &[Value], row: &T) -> Result<i64>;
    pub fn get<T: FromWalk>(&mut self, table: &Table<T>, key: &[Value]) -> Result<Option<Stored<T>>>;
    pub fn update_if<T: Walk>(&mut self, table: &Table<T>, key: &[Value], revision: i64, row: &T) -> Result<i64>;
    pub fn delete<T>(&mut self, table: &Table<T>, key: &[Value]) -> Result<bool>;
    pub fn delete_where<T>(&mut self, table: &Table<T>, filter: &Filter) -> Result<u64>;   // the rows removed
    pub fn delete_all<T>(&mut self, table: &Table<T>) -> Result<u64>;   // every row; the rows removed
    pub fn find<T: FromWalk>(&mut self, table: &Table<T>, filter: &Filter, order: &Order, limit: usize)
        -> Result<Vec<Stored<T>>>;
    pub fn count<T>(&mut self, table: &Table<T>, filter: &Filter) -> Result<u64>;
    pub fn select<R: Cells>(&mut self, query: &Query) -> Result<Vec<R>>;   // each row read into a tuple of cells
    pub fn rows<T: FromWalk>(&mut self, table: &Table<T>, query: &Query) -> Result<Vec<Stored<T>>>;   // whole rows, as find
    pub fn nearest<T: FromWalk>(&mut self, table: &Table<T>, nearest: &Nearest) -> Result<Vec<Near<T>>>;   // nearest first
    pub fn nearest_as<R: Cells>(&mut self, table: &dyn AnyTable, nearest: &Nearest, columns: &[&str])
        -> Result<Vec<(R, f64)>>;   // named columns and the distance, no vector decoded
    pub fn count_of(&mut self, query: &Query) -> Result<u64>;
    pub fn exists(&mut self, query: &Query) -> Result<bool>;
    pub fn update_where<T>(&mut self, table: &Table<T>, filter: &Filter, set: &[(&str, Expr)]) -> Result<u64>;   // rows written
    pub fn increment<T: Walk>(&mut self, table: &Table<T>, start: &T, column: &str, by: i64) -> Result<i64>;   // the value after
    pub fn take<T: FromWalk>(&mut self, table: &Table<T>, filter: &Filter, order: &Order, limit: usize)
        -> Result<Vec<Stored<T>>>;   // removed and answered, in `order` then by key
    pub fn counter<T>(&mut self, table: &Table<T>) -> Result<i64>;
    pub fn counter_of(&mut self, tables: &[&dyn AnyTable]) -> Result<i64>;   // the sum, one statement
    pub fn now(&mut self) -> Result<Timestamp>;   // the database's clock: Transaction::now's one instant per transaction
    pub fn sql<T>(&mut self, work: impl FnOnce(&mut Transaction<'_>) -> Result<T>) -> Result<T>;   // SQL in this transaction
    pub fn notify(&mut self, channel: &str, payload: &str) -> Result<()>;   // delivered once, at commit; no record write
}
#[non_exhaustive] pub struct Stored<T> { pub key: Vec<Value>, pub revision: i64, pub row: T }   // Debug, Clone, PartialEq
#[non_exhaustive] pub struct Near<T> { pub row: Stored<T>, pub distance: f64 }   // Debug, Clone, PartialEq
pub trait Cell {}    // sealed: i64, f64, bool, String, Vec<u8>, guatiao Timestamp, Value, Option<C: Cell>
pub trait Cells {}   // sealed: a tuple of 1 to 12 cells, or Vec<Value>: one Value per column of the query, any width
#[non_exhaustive] pub struct Assigned { pub key: i64, pub revision: i64 }   // Debug, Clone, Copy, PartialEq, Eq
```

`Walk` and `FromWalk` are guatiao's (`guatiao::value::visit`): a type deriving `ToValue` and
`FromValue` has them, and so does `guatiao::Value`, so one mapping serves typed and run-time tables.
Columns are a pure function of the record's schema: `integer` is `Int`, `number` `Real`, `string`
`Text` (an enumeration of strings too), `bytes` `Bytes`, `boolean` `Bool`, a `string` of `format:
date-time` (a guatiao `Timestamp`) `TimeSpec` (or `Timestamp`, below), and anything else (a struct, list, map, union, any
value) `Nested`: one column of bytes holding guatiao's wire encoding of the field. A column is
nullable when the field is nullable, or neither required nor defaulted; a field left out is written
as its default. The schema's root is an object with properties.

**Flattened fields.** `flatten(column)` keeps a `Nested` field whose schema is a map of fixed fields
(a struct) as a column per field, named `<column>_<field>`, in the map's order and in `column`'s
place, each of the kind and nullability it would have as a field of the record (and nullable when
`column` may be left out). The names are stable: filters, orders, indexes and SQL name them. A field
of the map that is itself a map of fixed fields stays one `Nested` column until flattened by its own
name: `flatten("shape").flatten("shape_live")` makes `shape_live_<field>`. A list, a map whose keys
are data, a union, a tagged enumeration and a key column are refused (`Usage` at `build`), as is a
made name another column has. When `column` may be left out or null, one of its fields must be
neither optional nor nullable, or have a default: a row whose first such column is empty has
`column` left out (`Usage` at `build` when there is none). The record reads and writes as before.
Flattening a field a store already holds, or no longer flattening it, changes the columns, so the
store is `SchemaLacking` until a `copy` from the table as it was moves the rows (an index the old
table declares on a flattened column goes with it); `add_column` of a field
inside a flattened field that may be left out is refused at `build` unless the field is optional.

On SQL: `Int` is `INTEGER`/`BIGINT`, the instant kinds are as below, `Real`
`REAL`/`DOUBLE PRECISION`, `Text` `TEXT`/`TEXT COLLATE "C"` (bytewise on both), `Bytes` and
`Nested` `BLOB`/`BYTEA`, a `Vector` the same with a CHECK of its length, `Bool` `INTEGER`/`BOOLEAN`. SQLite tables are `STRICT`. Every table has a
`coqui_db_revision` column (`REVISION`, `NOT NULL DEFAULT 0`, so a row SQL writes without it is at
revision 0, as an adopted table's rows are), and the store keeps `coqui_db_schema` (each schema's version
and digest, by its name: "One question", below), `coqui_db_revisions` (a counter per table, the schema that owns the table, and the version of
that schema the counter carries) and, once a
schema declares `objects`, `coqui_db_objects` (a digest of each declared index and view): a
table, field or key column whose name starts with `coqui_db_` is refused, and a field may be called
`revision`. Names are quoted as given and compared without case; at most 63 bytes.

**Instants and the clock.** A field of a guatiao `Timestamp` is a column of one of two kinds, both
reading and writing a `Timestamp`:

| Kind | PostgreSQL | SQLite (`STRICT`) | Keeps |
| --- | --- | --- | --- |
| `TimeSpec`, the default | `"at" BIGINT`, `"at_nsec" INTEGER` | `"at" INTEGER`, `"at_nsec" INTEGER` | 0000 to 9999, to the nanosecond |
| `Timestamp` (`native_timestamp`) | `"at" TIMESTAMPTZ` | `"at" INTEGER` of microseconds since 1970 | 0000 to 9999, to the microsecond |

A `TimeSpec` is POSIX's `timespec`, the same on both stores: whole Unix seconds in the column of the
field's name, floored (-1.5 s is -2 and 500000000, 1969-12-31T23:59:58.5Z), and the nanoseconds
after them in `<name>_nsec`, held by `CHECK ("at_nsec" >= 0 AND "at_nsec" < 1000000000)`. An empty
one is both columns empty, and a stored row with only one of them empty is `InvalidData` naming the
row. It compares and orders as the row (`"at"`, `"at_nsec"`): an index or key naming it is on both
columns in that order, and both stores use it for the row comparison a filter writes (SQLite reads
row values since 3.15). `in_select` on one is `Usage`; `in_query` compares both columns.
A `Timestamp` is the store's own type, to the microsecond on both so they agree: PostgreSQL's
`timestamptz`; SQLite's `INTEGER` of microseconds since 1970-01-01T00:00:00Z, held by `CHECK ("at"
BETWEEN -62167219200000000 AND 253402300799999999)`. `native_timestamp(column)` declares one,
after `flatten` for a flattened field's column: a guatiao schema says only `format: date-time`, so
the table states the store's layout, as `flatten` and `key` do (any other column is `Usage` at
`build`). A finer instant is floored toward the past when written, in a column and a key
(`floor_microseconds` is that floor), so `get` with the instant a `put` was given finds the row.
Pick a `TimeSpec` for an exact instant that code in any language reads as two integers; pick a
`Timestamp` for SQL tools, date functions and time zones, when microseconds are enough.

Inside a nested field an instant is kept whole in the wire bytes, so a field flattened or not keeps
the same instant. A filter's or key's instant is a guatiao `Timestamp` (`Value::from(at)`, its RFC
3339 text) or RFC 3339 text at any offset; an `Int` or `Real` says no unit and is `Usage`, naming
the column ("give a Timestamp or RFC 3339 text"), as is text past 9999. On a `Timestamp` a value
finer than a microsecond is not floored but keeps its meaning against the floored values stored:
with `f` the value floored, `lt` and `le` are `<= f`, `gt` and `ge` are `> f`, `eq` matches no row,
`ne` every row with a value, and `in_list` leaves the value out (empty, it matches nothing); a value
of whole microseconds compares as given.
`RecordTx::now()` is the database's clock as a `Timestamp`, one instant per transaction, the one
`Transaction::now` answers (the clock at the first call in the transaction, on both databases), so
a transaction's statements share it. It counts milliseconds on SQLite and microseconds on PostgreSQL,
so both kinds keep it as it is.

Plain SQL, for each kind (`$n` parameters as the store binds them):

- `TimeSpec`, both stores: compare as the row, `WHERE ("at", "at_nsec") > ($1, $2)`, equality as
  `"at" = $1 AND "at_nsec" = $2`, order `ORDER BY "at", "at_nsec"`, each with `Value::Int` seconds
  and nanoseconds, which the index serves. Write `SET "at" = $1, "at_nsec" = $2`, or the clock:
  `floor(extract(epoch FROM statement_timestamp()))::int8` and `(extract(microseconds FROM
  statement_timestamp())::int8 % 1000000 * 1000)::int4` on PostgreSQL; `unixepoch()` and
  `CAST(round((unixepoch('subsec') - unixepoch()) * 1000) AS INTEGER) * 1000000` on SQLite (the
  statement's instant, which is not `now()`'s: bind `now()` where they must agree).
- `Timestamp` on PostgreSQL: a `timestamptz` as any, read and written with the native functions;
  bind an instant as text, `$1::text::timestamptz` with
  `Value::from(records::floor_microseconds(at))` (see Values): PostgreSQL rounds a finer instant to
  the nearest microsecond where the store floors, so a bound `Value::from(at)` can be a microsecond
  later than the row the store wrote. To compare with a finer instant `t` as filters do (above),
  with `f` its floored value: `< t` and `<= t` are `<= f`, `> t` and `>= t` are `> f`, `= t` matches
  nothing and `<> t` every row that holds an instant; when `t` is already whole microseconds, use
  it as it is. Write the clock as `statement_timestamp()`, and format it with
  `to_char("at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"')`.
- `Timestamp` on SQLite: a `Value::Int` of microseconds, or the clock as
  `CAST(unixepoch('subsec') * 1000000 AS INTEGER)`; read it as a time with
  `strftime('%Y-%m-%dT%H:%M:%fZ', "at" / 1e6, 'unixepoch')` (milliseconds, rounded), SQLite's date
  functions going no finer. `datetime("at" / 1e6, 'unixepoch')` shows whole seconds of that
  rounded instant, so 1734567890999999 µs shows `…:51`; `datetime("at" / 1000000, 'unixepoch')`
  (integer division, toward zero) shows the second it falls in, from 1970 on.

A table that keeps instants as an earlier build did converts with one copy step (Limits, below).

**Expressions.** An `Expr` is worked out by the database for each row: `update_where` sets columns
from them, and `Expr::eq` and the other comparisons make a `Filter` of two (`and`, `or`, any read or
removal). `Expr::now()` is `RecordTx::now()`, the transaction's one instant: the store fills it in as
parameters, so every row an `update_where` stamps holds the instant `now()` answers, and
`Expr::column("expires").lt(Expr::now())` is the column against a value, which its index serves.
Kinds: an instant (a column, `now()`, a `Timestamp` value or RFC 3339 text), a span of nanoseconds
(`duration`, an integer, an instant minus an instant), an integer, a number, text, a boolean.
Instant plus or minus a span is an instant; a number added to an instant is `Usage` (it says no
unit). `coalesce` takes the first that is not empty, of one kind. A `TimeSpec` stays exact to the
nanosecond through the arithmetic; a `Timestamp` adds a span floored to the microsecond, and
compares with a finer value as filters do (above). Nested columns and `in_select` are not
expressions. Checked before anything is sent (`Usage`, naming the column).

A table's revision moves on once per writing transaction, at its first write, and every row the
transaction writes carries it; a write that ends in `Conflict` may still have moved it.
`delete_where` removes every row a filter answers (checked as for `find`, `Usage` before anything is
sent) and moves the revision when it removed any; a filter of no criteria (`Filter::all()`, which is
also `Filter::default()`, or one `or`-ed with it) is `Usage`, so criteria that were all left out
remove nothing, and `delete_all` removes every row; a keyed table's rows of one item are replaced as
a set by a `delete_where` and the inserts in one transaction. `insert` is `Conflict` when the key is
there, `update_if` when the row's revision is another or the row is gone; both leave the transaction
usable. A key part that is a field of the record must equal the record's. A key's values are `Int`,
`Text` or `Bytes` as the column is, and for an instant a guatiao `Timestamp` (`Value::from(at)`) or
RFC 3339 text (`Usage` otherwise); `Stored::key` answers it as `Value::from` of the instant kept.

**Assigned keys.** `assigned_key(name)` makes the whole key a whole number the database assigns
(`Usage` at `build` with any other key part): `BIGINT GENERATED BY DEFAULT AS IDENTITY` on PostgreSQL,
`INTEGER PRIMARY KEY AUTOINCREMENT` on SQLite. `insert_assigned` adds a row and answers its key and
revision; keys come in the order rows are added, and none is assigned twice, a deleted row's
included. `insert_at` and `put_at` give a key and keep it, and every key assigned after it is
greater (on PostgreSQL the store moves the identity past it, under the table's counter, so writers
through the store never race it; the move is `setval`, which no rollback undoes, so a write that gave
a key and rolled back still leaves the keys assigned after it greater: a gap, as the keys allow).
`insert` and `put`, which take the key from the record, are
`Usage` on such a table, as is `insert_assigned` on any other. A key given by SQL outside the store
does not move the identity on PostgreSQL.
`assigned_key_field(field)` makes the record's own field the assigned key, assigned as above: the
field is the key column, so nothing is stored twice, `get` and `find` read the key back into the
field, and `Column::is_field` and `is_assigned` are both true. 0 marks a record the database has not
given its key: `insert_assigned` takes a record whose field is 0 or left out (any other value is
`Usage`) and answers the key the row's field now holds; `insert`, `put`, `insert_at` and `put_at`
take the key from the field, keep it, and move the identity past it as for a key given beside the
record, and refuse 0 (`Usage`); `insert_at` and `put_at` take a key equal to the field, as for any
key field. The field must be an integer of the record itself, neither nullable nor inside a
flattened field, nor a flattened one (`Usage` at `build`); `assigned_key` naming a field of the
record is refused too. An outside assigned key and a field one of the same name keep the same
column in the database, so a store holds either without a copy; a `copy` between them takes the key
across by position, as below. A declared assigned key that the database does not
assign (no identity or sequence of its own; no AUTOINCREMENT) is `SchemaLacking`: a `copy` remakes
the table, keeping every key and moving the new sequence past every key the old one assigned. A key
the database assigned is never reused, but a rolled-back insert leaves a gap.

`update_where(table, filter, set)` sets each named column from its expression over the row as it
was, on every row the filter answers (`Filter::all()` too), and answers the rows written, the same
count on both stores; it stamps them and moves the counter only when it wrote one. A key column,
`REVISION`, a nested column, a column named twice, no column, or an expression of another kind or
that may be empty for a column that may not is `Usage`, nothing sent. `increment(table, start,
column, by)` adds `by` to an integer field of the row of `start`'s key, inserting `start` when there
is none, and answers the value after; it moves the counter every time, so two transactions
incrementing one row answer consecutive numbers, and a rollback gives the number back. `take`
removes up to `limit` rows the filter answers, the first in `order`, and answers them in that
order, ties by key, as `find` would; two takers never take one row twice. `counter(table)` is the table's counter as this transaction sees it, and
`counter_of(tables)` the sum of several in one statement: it moves whenever any of them is written,
so one number stands for a family of tables. A `retire` of one, or a `copy` into a new name (its
counter starts again), lowers it; nothing else does.

**`hold` and `require_hold`.** `hold(tables)` takes, in one statement, the counter of every table
the transaction will write, before it reads what it decides on: locked in name order (without
letter case), with the schema version each carries, without moving them. It is the
transaction's first record write: a second `hold`, or one after a write, is `Usage`; after it, a
record write to a table it did not hold is `Usage` naming the table and the tables held. A schema
built with `require_hold()` refuses a record write to its tables without a prior `hold` (`Usage`,
`table t is written, and this transaction holds []`, nothing sent): the twelve writes (`insert`,
`insert_at`, `insert_assigned`, `put`, `put_at`, `update_if`, `delete`, `delete_where`,
`delete_all`, `update_where`, `increment`, `take`). `RecordTx::sql` and `RecordTx::notify` are never
refused and never count as a record write, before or after a `hold`. A transaction writing tables of a
`require_hold` schema and of an attached one without it holds them all, before its first read.
Read `now()` after `hold`: an instant read before the wait judges expiry by a stale clock. Holding
everything first is what makes check-then-write safe across connections (a count against a cap, an
election, a recovery that reads a lease before replacing it), and writers that hold what they
write never deadlock. On SQLite, whose write transaction holds the whole database, `hold` checks
the versions only.

**Rolling deploys.** Each counter carries the version of its schema, and each counter read (a
`hold`, a transaction's first write to a table) checks the higher of the row's version and the
schema's kept version in `coqui_db_schema`, in the same statement, so a migration by an earlier
build, which raises the kept version and leaves the counters as they were, is seen too. When a newer build migrated the database since this store opened it, the write is
`SchemaNewer` and nothing is written; a version below the store's is `SchemaLacking`. No extra
round trip. A migration takes its schema's counters, in `hold`'s order, and sets their version
before its first step: a writer that comes after waits on them and is refused once the migration
commits (PostgreSQL reads a row again after waiting on its lock, never a table joined to it), and
one that comes first makes the migration wait for it to commit. A writer that read a table and
has not yet taken its counter can meet a migration in a deadlock; the database fails one, the
migration runs again (at most 4 runs) and `Store::write` runs the writer again. A database kept
by an earlier build gains `coqui_db_revisions.version` at its next open, filled from each
schema's kept version in `coqui_db_schema`; a counter an earlier build still adds carries none,
and the kept version stands alone for it.

**Unique constraints.** `unique(name, columns)` declares a UNIQUE constraint outside the key, named
(the name is what `Error::constraint` gives back): PostgreSQL `ALTER TABLE … ADD CONSTRAINT "name"
UNIQUE (…)`, SQLite `CREATE UNIQUE INDEX "name"`, made with the table. Three shapes: one column
that may be empty (empty values never collide), one column, and several columns none of which may
be empty. `REVISION` may be one of them (every write of a transaction stamps one revision). A
nested column, a nullable column among several, columns that include the whole key, a name starting
`coqui_db_`, a name twice in the schema or equal to a table's is `Usage` at `build`.
A write that would break one is `Conflict` naming it (`constraint()`), nothing written, and the
transaction goes on: on PostgreSQL a write to a table that declares a unique runs under a
savepoint, which only those writes pay (reads, removals and other tables' writes never do); an
`insert` there is one statement unless it wrote nothing. A `Conflict` on the key names no
constraint. A table in the database with a unique of those columns under the name is adopted as
it is; one of the same columns under another name is renamed (PostgreSQL) or made beside the
SQLite UNIQUE the table's statement holds. A declared unique the database lacks is `SchemaLacking`
until `Step::add_unique(table, name)` makes it; rows that already collide refuse the step with
`InvalidData` naming the table and the constraint, never a value. A `copy` makes `into`'s uniques
and carries a unique of `from` (a UNIQUE in the table's statement included) on the columns of one
`into` declares, with no `dropping` needed; rows that collide refuse it the same way. A unique
`from` declares, held under its name on its declared columns, goes with the old table.

A transaction takes a table's counter at its first write to the table, before any of its rows (a
removal included), and holds it to commit, so writers of one table queue on the counter and never
cross on a row, and two transactions writing the same tables in opposite orders wait on each other.
On PostgreSQL the server then fails one with a deadlock, which is `Contended`; `Store::write` rolls
that run back and runs `work` again, at most 4 runs in all, so `work` may run more than once and
must not act outside the transaction: what it does inside, SQL through `RecordTx::sql` included, is
rolled back with the run that failed and done again by the next, so it takes effect once. What
`work` captured is not reset between runs (a list it pushed to, a count, a flag): start each run
from what it needs, and act on the outcome once `write` returns. A `Contended` failure of any
statement runs `work` again, that SQL's included and one `work` let go of. Writing tables in one
order avoids the wait.
SQLite admits one writer at a time and never deadlocks.

Filters and orders name the table's columns or `REVISION` and are checked before anything is sent
(`Usage`): an unknown column, a value of another kind, `Null` as a value, a nested column anywhere
but `is_null`, `prefix`, `contains` or `suffix` on a column that is not text. `contains` and `suffix`
are literal (no `%` or `_` wildcard) and keep case, like `prefix`; an empty needle matches every row
whose column is not empty. `Bool` compares as 0 and 1; `Real` takes an
`Int` too. An instant takes a guatiao `Timestamp` or RFC 3339 text, as above. An empty `in_list`
matches nothing. `ne` and the comparisons skip empty columns; `not` answers every row its filter
does not, so `Filter::eq("c", 1).not()` keeps the rows whose `c` is empty (`(f) IS NOT TRUE`);
`Filter::all().not()` is `Usage`. Ascending puts empty first, descending last, unless `empty_first`
or `empty_last` says otherwise; `NULLS FIRST`/`LAST` is written only for a key that may be empty, so
PostgreSQL serves an order of columns that may not be from a plain index. Rows tie-break on the key
columns the order does not name, ascending (descending in `reversed`): `desc("at").then_desc("id")`
on a table keyed by `id` adds nothing. An expression key reads at least one column (`Usage`
otherwise); an instant expression sorts by its seconds then nanoseconds.

**Queries.** `Query::table(t)` reads `t`'s key columns; `columns` chooses others, `filter`, `order`,
`limit`, `offset` and `distinct` shape it. `union`, `intersect` and `except` combine two queries as
sets, and the method chain is the precedence on both stores (`a.union(b).intersect(c)` is
`(a ∪ b) ∩ c`): a side that is ordered, limited or offset is sent as a derived table, `SELECT * FROM
(…) AS sN`, and so is a compound right side. A compound left side is written in place on SQLite,
which reads a compound left to right, and on PostgreSQL unless it is a `UNION` or `EXCEPT` under an
`INTERSECT`, which binds tighter there. The sides answer as
many columns, of one kind at each position; the answer takes the left side's names. An order of a
compound, or of a `distinct` query, names the columns it answers (never an expression) and is sent by
position; a distinct query adds the columns its order leaves out, a compound adds nothing. A query
keeps each table's declaration and is checked before anything is sent: an unknown or nested column,
sides that do not match, a table the store has not opened or declares otherwise, and `columns`,
`filter` or `distinct` on a compound (which belong to its sides) are `Usage`. `select::<R>` reads
each row into a tuple of `Cell`s, one per column: a width or a cell kind that does not match is
`Usage` before sending, an empty value read into a cell that is not an `Option` `InvalidData`; an
instant of either kind reads as a `Timestamp` (a `Value` cell gets its RFC 3339 text). A read of one
table with no order answers in key order. `rows` reads whole rows of a plain query of `table` (no
columns or expressions chosen, grouping, set operation or `distinct`). `count_of` is
`SELECT count(*) FROM (query)`, `exists` `SELECT EXISTS (query)`. A query whose filter keeps every
row is sent with no `WHERE`, so SQLite reads `c IN (SELECT k FROM t)` from t's index on `k`.

`select(exprs)` answers expressions in place of columns, each named by `named`, its column, or
`expression {n}`. A `named` name is checked as a column's (1 to 63 bytes, no control character, not
starting with `coqui_db_`) and is `Usage` when it matches, letter case aside, a column of the table
(an instant's `<column>_nsec` and the revision included) or another item's name, which SQLite would
take it for. An instant expression reads as a `Timestamp`, a number as `f64` (made one on SQLite),
`floor` as `i64`. `mul` and `div` take numbers (`/ 0` is empty on both stores, integers divide toward
zero), `floor` is an integer (toward minus infinity); a floor past 64 bits (from `2^63` up, below
`-2^63`) and the least integer divided by `-1` are errors on both stores; `least` takes two numbers that may not be empty,
`byte_length` counts the bytes of text or bytes.

`group_by(names)` makes the rows the filter keeps into groups, one per value of table columns or of
`select` items `named` so (worked out per row, values in them sent once; an instant expression is
`Usage`); empty values make one group. A grouped query answers grouping names, aggregates and
expressions of them; a column neither grouped nor inside an aggregate is `Usage`, as is an aggregate
in `filter`, inside another, or in a query's order that is not grouped. With aggregates and no
`group_by`, every row is one group, answered once even over no row. `having` filters the groups. Its
order names what it answers, grouping names or aggregates, and adds the grouping names it leaves out
(ascending), so ties sort alike on both stores; with no order it is by the grouping. Aggregates:
`count()`, `count_distinct(e)` and `count_values(e)` (rows where `e` is not empty) are integers, never empty; `min`/`max` take any kind but a boolean,
text and bytes by their bytes, an instant to the nanosecond (a `TimeSpec`'s seconds and nanoseconds
compared together; a native `Timestamp`'s microseconds); `avg` is a number of numbers (an instant is
`Usage`; of numbers that are not integers the stores may differ in the last bit); `sum` is an
integer of integers, an error on both stores past 64 bits (on SQLite also when a partial sum in the
order it reads the rows passes them, though the total would not), else a number. They
leave empty values out and are empty when every value is, or over no row. A grouped query takes no
`distinct`; it is a side of a set operation, the query of an `in_query`, counted by `count_of`, and
paged by `past` in its `having`. Sent as `SELECT … FROM (SELECT <keys>, <aggregates> FROM (SELECT
*, <key expressions> FROM t WHERE …) AS s1 GROUP BY <keys>) AS s2 WHERE <having> ORDER BY …`, each
`WHERE` only when its filter or `having` leaves rows out; an order of grouping names alone is
written on the groups too (`GROUP BY <keys> ORDER BY …`), so SQLite sorts the rows once.

`Expr::running_sum(column, order)` is the sum of a number column over a row and every row before it
in `order`, among the rows the filter keeps: `sum(c) OVER (ORDER BY … ROWS BETWEEN UNBOUNDED
PRECEDING AND CURRENT ROW)`. `order` is a cursor's (columns that may not be empty, never an
expression) and gets the key columns it does not name as tie-break, so tied rows are summed in one
order everywhere. It stands in `select` and `having`, which then filters the rows after the sums
(the store wraps the query in one of its own); never with grouping or `distinct`. The newest lines
of a conversation within a budget: `having(Expr::running_sum("bytes",
&Order::desc("at")).sub(Expr::column("bytes")).lt(Expr::value(budget)))`; pruning the rest is
`delete_where(&t, &Filter::in_query("id", <the same query with ge>))`.

`in_query(column, query)` is `column IN (query)` and `tuple_in_query(columns, query)` `(a, b) IN
(query)`, read by the database in the same statement: no set is sent, whatever its size, and the
query's values join the statement's parameters. The query answers as many columns as are compared,
each of the compared column's kind (a `TimeSpec` compares both of its columns); it may read any table
the store has opened or attached, be ordered and limited, or be compound. Negated, a plain query of
one table (no set operation, `distinct`, limit or offset) is sent as `NOT EXISTS (SELECT 1 FROM t2 AS
s1 WHERE … AND s1."c2" = "t"."c")`, an anti-join on both stores; any other as `(… IN (…)) IS NOT TRUE`.
A negated `in_query` compares columns that may not be empty, the outer and the query's (`Usage`
otherwise, naming the column that may be: of a compound query, the side's), so it answers what
`NOT IN` would.

`past(order, cursor)` and `at_or_past` are keyset cursors. `cursor` holds a row's values of the
order's columns, in order, then of the key columns the order does not name; every one of them may
not be empty, and an order by an expression has no cursor (`Usage`, as is a cursor of another
length). Every column one way is one row comparison, `("at", "at_nsec", "id") > ($1, $2, $3)`, which
an index on those columns serves on both stores (SQLite `SEARCH … USING INDEX`, PostgreSQL an
`Index Cond` on the `ROW`); mixed directions expand it, `a < $1 OR (a = $1 AND (b > $2 OR …))`. A
`TimeSpec` is its two columns; a `Timestamp` value finer than a microsecond ends the comparison at
its floor (`> floor` ascending, `<= floor` descending), so it keeps its meaning against what is
stored. The page before is `past` in `order.reversed()`, read in that order and turned around
(reversed twice, an order is equal to itself).
A feed of changes is ordered by `REVISION`: an index naming it (`index(&["to", REVISION, "id"])`,
`index(&[REVISION, "id"])`, or in `index_where` or `unique`) serves
`eq("to", x).and(past(&Order::asc(REVISION), &[rev, id]))` ordered by revision (SQLite `SEARCH …
USING COVERING INDEX`, PostgreSQL an `Index Cond` on the `ROW`) instead of a scan and a sort. Such
an index is made with the table, by `Step::add_index`, at adoption once the revision column is
added, and carried by a `copy` into a table that declares it. At adoption the index is built in the
transaction that adds the column, so on PostgreSQL under that table's exclusive lock. An adopted
table's rows are at revision 0: a feed that starts past revision 0 skips them.

`in_select(column, select, params)`, deprecated for `in_query`, is SQL `column IN (select)`: a set of any size, read by the
database, so none of it is sent as a parameter (an `in_list` of tens of thousands of values passes
the stores' parameter limits). `select` is one column of the SQL of the store the filter runs on,
run as given in the filter's transaction (it may read any table, record tables included); its
parameters are `$1`…`$n` for `params`, each named and none beyond, and the store numbers them after
the rest of the filter's, so it combines with `and`, `or` and other `in_select`s. The text sits
inside the store's own `IN (`…`\n)`, so it must read one way only there: it is held to a plain
subset, checked against the store each time the filter runs (`find`, `count`, `delete_where`), and
anything else is `Usage`. Both stores: ASCII, no control character but tab and line break; `'…'`
strings and `"…"` names with a doubled quote as the only escape; no comments, backslash, `` ` `` or
`;`; `$` only as a `$n` parameter between other words (`a$1` is refused); balanced parentheses. So
`E'\''`, `U&'…'`, dollar quotes and `--` notes are refused by design: each store's lexer has corners
(PostgreSQL ends `--` at a carriage return, SQLite reads `:a(…)` as one token) that would let such
text end the clause. SQLite: no `?`, `:`, `@`, `#` or `[ ]`. PostgreSQL: `::` casts, `[ ]`, and `@`
only in `@@`, `@>` and `<@` (`to_tsvector('simple', words) @@ plainto_tsquery('simple', $1)`); no
other `:`, no `?` or `#`. Two valid forms fall outside it too: an array slice `a[1:2]` (its lone
`:`), which has no form inside it, and a quote right after a word (`')'AND"key"`), which needs a
space before the quote. A nested column is `Usage`; a mistake in the query itself is the
database's error.

`Store::open` and `with_database` bring the store up to the schema in one write transaction
(serialized by an advisory lock on PostgreSQL), unless it already is ("One question", below). One
database holds several schemas side by side, each
with its own version under its name; a table belongs to the schema that made or adopted it, and
another schema declaring it is `Usage`. Table names compare without letter case wherever the store
compares them (owners, steps, copies, `retire`), as SQLite compares them, on both databases: a
declared table, or a copy's `from`, whose name differs only by case from a table in the database is
`Usage` and changes nothing.

**Claims and Leases on records** (`records::{Claims, Cap, Claimed, Full, Leases, LeaseRecord}`; `sqlite` or `postgres`).
A claim is a holder and an end in two columns of a record, taken through the layer that reads the
rows: it stamps the revision, moves the table's counter once, obeys `require_hold` and needs a write
transaction (`Usage` in a read, but `holds` and `live`). `claims::Claims` above is the SQL-text form
for tables the caller owns; this is the typed one.

```rust
pub struct Claims<T = guatiao::Value>;   // Debug, Clone; #[must_use]
impl<T> Claims<T> {
    pub fn new(table: &Table<T>, holder: &str, until: &str) -> Result<Self>;   // holder: nullable text, until: nullable TimeSpec or Timestamp, neither in the key
    pub fn ready(self, filter: Filter) -> Self;            // and-ed with an earlier call; default every row
    pub fn order(self, order: Order) -> Self;              // default the key
    pub fn set(self, assignments: &[(&str, Expr)]) -> Self;           // on each row a claim takes
    pub fn on_release(self, assignments: &[(&str, Expr)]) -> Self;    // on each row release / release_lapsed frees
    pub fn on_take_over(self, assignments: &[(&str, Expr)]) -> Self;  // on the row take_over takes
    pub fn group(self, column: &str, max: u64) -> Self;    // Cap::per(column, max) kept on every claim
    pub fn cap(self, cap: Cap) -> Self;
    pub fn explaining(self) -> Self;                       // a short claim fills Claimed::left and ::full (one more read)
    pub fn renew(&self, tx: &mut RecordTx<'_>, holder: &str, keys: &[&[Value]], ttl: Duration) -> Result<u64>;
    pub fn release(&self, tx: &mut RecordTx<'_>, holder: &str, keys: &[&[Value]]) -> Result<u64>;
    pub fn holds(&self, tx: &mut RecordTx<'_>, holder: &str, key: &[Value]) -> Result<bool>;
    pub fn live(&self, tx: &mut RecordTx<'_>, filter: &Filter) -> Result<u64>;
    pub fn take_over(&self, tx: &mut RecordTx<'_>, holder: &str, key: &[Value], seen_holder: &str,
                     seen_until: impl Into<Value>, ttl: Duration) -> Result<bool>;
    pub fn release_lapsed(&self, tx: &mut RecordTx<'_>, key: &[Value], seen_holder: &str,
                          seen_until: impl Into<Value>) -> Result<bool>;
    pub fn update_held(&self, tx: &mut RecordTx<'_>, holder: &str, key: &[Value], set: &[(&str, Expr)],
                       release: bool) -> Result<bool>;   // one UPDATE, only while holder holds the row live
    pub fn explain(&self, tx: &mut RecordTx<'_>, holder: &str, ttl: Duration, limit: usize, caps: &[Cap]) -> Result<Vec<String>>;   // the database's plan for the claim
    pub fn branch_limit(self, max: usize) -> Self;         // combinations of `In` lists in ready a claim splits into (default 16; 1: one query)
    pub fn lanes(&self, tx: &mut RecordTx<'_>, column: &str, max: usize) -> Result<Lanes>;   // distinct values of a text column among the rows a claim could take
}
impl<T: FromValue> Claims<T> {
    pub fn claim(&self, tx: &mut RecordTx<'_>, holder: &str, ttl: Duration, limit: usize) -> Result<Claimed<T>>;
    pub fn claim_within(&self, tx: &mut RecordTx<'_>, holder: &str, ttl: Duration, limit: usize, caps: &[Cap]) -> Result<Claimed<T>>;
    pub fn claim_keys(&self, tx: &mut RecordTx<'_>, holder: &str, ttl: Duration, keys: &[&[Value]], caps: &[Cap]) -> Result<Claimed<T>>;
}
pub struct Cap;   // Debug, Clone, PartialEq; #[must_use]
impl Cap {
    pub fn per(column: &str, max: u64) -> Cap;                     // each value of an integer, text, bytes or bool column
    pub fn total(label: &str, max: u64, counting: Filter) -> Cap;  // the rows `counting` answers, together
    pub fn except(self, filter: Filter) -> Cap;                    // total only: these rows take no place
    pub fn counting_lapsed(self) -> Cap;                           // a lapsed claim nobody took keeps its place
}
pub struct Claimed<T> { pub rows: Vec<Stored<T>>, pub left: u64, pub full: Vec<Full> }   // non_exhaustive
pub struct Full { pub cap: String, pub max: u64, pub live: u64 }                          // non_exhaustive
pub struct Leases;        // Debug, Clone
impl Leases {
    pub fn new(name: &str) -> Result<Leases>;                      // the table's name
    pub fn table(&self) -> &Table<LeaseRecord>;                    // declare it in the RecordSchema
    pub fn acquire(&self, tx: &mut RecordTx<'_>, name: &str, holder: &str, ttl: Duration) -> Result<Option<Lease>>;
    pub fn renew(&self, tx: &mut RecordTx<'_>, name: &str, holder: &str, ttl: Duration) -> Result<Option<Lease>>;
    pub fn current(&self, tx: &mut RecordTx<'_>, name: &str) -> Result<Option<Lease>>;
    pub fn release(&self, tx: &mut RecordTx<'_>, name: &str, holder: &str) -> Result<bool>;
    pub fn fence(&self, tx: &mut RecordTx<'_>, name: &str, holder: &str, term: u64) -> Result<bool>;   // holds the live lease at this term; locks that lease's row for share
}
pub struct LeaseRecord { pub name: String, pub holder: String, pub expires: Timestamp, pub term: i64 }  // non_exhaustive
```

- **Live and claimable.** A row is *live* when its holder is neither null nor empty and its end is
  not before the transaction's instant (`RecordTx::now`, the database's clock, one instant per
  transaction: a client's clock is never read). It is *claimable* when `ready` answers it and it is not
  live (no holder, no end, or an end before now). `claim(tx, holder, ttl, limit)` takes up to `limit`
  claimable rows in the claim's order (ties by key) in one statement, sets the holder, the end (`ttl`
  from the instant, `Usage` for 0) and `set` on each, and answers them as they are after. `claim_keys`
  takes the claimable rows among `keys` (a key that names none takes nothing; a key of another length
  is `Usage`). The writers of a table queue on its counter, so racing claimers, in other processes too,
  never take one row twice, and every cap is counted over what each earlier claimer committed.
- **Caps.** Under `Cap::per(column, max)` each value of the column holds at most `max` live claims
  (a row whose value is null belongs to no group); `group(column, max)` keeps one on every claim.
  `Cap::total(label, max, counting)` bounds the live claims `counting` answers together, however many
  groups that spans (a subtree of operations, from data the caller owns); `except` leaves out rows that
  take no place (a Mission waiting for a person; a row whose column is null is not excepted by an
  `eq` on it). A total cap holds for every row of the call that gets it: the caller names the caps of
  the rows it claims (`claim_keys`, or `claim_within` for a queue under one cap). Caps given to
  `claim_within` and `claim_keys` come after the ones kept on the `Claims`. A claim takes what is left
  of each cap, so a full group does not use up the `limit`: rows of groups with room are taken in
  their place. `counting_lapsed` counts a claim past its end that still has a holder, as a consumer
  whose lease stays until its recovery runs does; without it the claim frees its place at its end.
- **What a short claim says.** `Claimed::left` is the rows still claimable after a claim that took
  fewer than `limit` (0 when it took all), `Claimed::full` the total caps with no room, in the order
  given (the `Claims`' own first), with their `max` and live count; a per cap is not listed (`left`
  says rows were kept). Both stay empty unless the `Claims` are `explaining()`: then a claim that came
  up short under a cap reads once more to count them, over the claimable rows, so ask only when the
  answer is used (AI6 names the first full cap in its refusal).
- **Renew, release, take over.** `renew` moves the end of the rows `holder` holds, by holder only: a
  claim that lapsed and that nobody took is made live again by its old holder (`holds` first, in the
  transaction that does the work, for a worker that must not carry on). `release` empties holder and
  end (and runs `on_release`) on the rows `holder` holds. `take_over(tx, holder, key, seen_holder,
  seen_until, ttl)` gives a lapsed claim to `holder` only when the row is still held by `seen_holder`
  until exactly `seen_until` and that end is before now (so a claim renewed or taken since the caller
  read it is left alone, and of two takers one wins), runs `on_take_over` and not `set` (a taken-over
  row is not claimed again: a counter in `set` stays); `release_lapsed` frees such a claim the same
  way, for a recovery that puts the row back in the queue. Both answer whether they took the row.
  `live(tx, filter)` counts the live claims a filter answers, for a caller that keeps rows of its own
  (seats), and `holds` is a read.
- **Round trips.** Every call is the table's counter (one statement, taken as a write does), the
  clock (once per transaction) and one statement; the counter moves in a fourth when a row changed.
  A claim is 4 statements whatever the number of rows or caps, 3 when it took nothing (4 under a cap,
  which reads once to say why); the transaction's begin and commit are the store's.
- **A queue claim in one statement.** `ready` is and-ed with "not live" in the claim's own statement,
  so `claim_keys` (rows the caller chose from a read) checks `ready` and liveness again where it
  writes: a key whose row left the queue or was taken meanwhile takes nothing. `set` takes
  expressions over the row (`attempts = attempts + 1`, a state). Lapsed rows need no first call: with
  `ready(Filter::in_list("state", ["queued", "running"]))` and `set(state = running)` one claim takes
  queued rows and `running` rows whose end passed or is null, in the claim's order (priority
  descending, then id), and leaves live ones. Per-call conditions (`not_before <= Expr::now()`, a
  `needs` column in a list the node gives) go on a clone: `claims.clone().ready(...).claim(...)`.
- **Finishing.** `update_held(tx, holder, key, set, release)` is the write that must not outlive the
  claim: the key, the holder and "end not before now" are in the one `UPDATE`, so a claimant whose claim
  lapsed writes nothing and learns it from the `false`.
  A finished row that keeps its holder (no `release`) stays a live claim, for every cap, until its end
  passes, whatever its state: pass `release`, or give a total cap an `except` that answers finished rows.
- **Fencing.** A lease's `term` goes up with each new holder (a renewal keeps it). `Leases::fence(tx,
  name, holder, term)` is true when `holder` holds the live lease at that term, and locks that lease's
  row for share until the transaction ends (PostgreSQL `FOR SHARE`; SQLite's write transaction holds
  the file), so the leader's writes of the same transaction cannot meet a take-over. It does not take
  the counter: fenced writers of one lease, or of two, do not wait for each other; a renewal waits
  for the fenced transactions in progress. Use a `Settings::pool_size` above 1 to have several in
  flight.
- **Instants.** The end is a `TimeSpec` or `Timestamp` column, and so is any time a `ready` compares
  with `Expr::now()`: the database's clock, never the client's. A column of Unix milliseconds in an
  integer becomes an instant with `Step::copy(&table, "name", convert)`, `convert` reading the integer
  field and writing `Timestamp::from_unix(ms.div_euclid(1000), ms.rem_euclid(1000) * 1_000_000)` for a
  value and null for null (the copy limits above apply: the table is read into memory and rewritten
  row by row). A column of integer milliseconds cannot be compared with `Expr::now()` as it is.
- **AI6's caps.** `claim_with_lease_within` counts a brief for its Operation and every one above it,
  each cap with its own limit, over the running leases of a set of Operations, leaving out the Missions
  that wait for a person, and refuses naming the first full cap (nearest Operation first). The same
  with `claim_keys(tx, station, ttl, &[&key], &caps)`, `caps` one `Cap::total(ancestor, limit,
  Filter::in_list("operation", subtree)).except(Filter::in_list("mission_id", waiting)).counting_lapsed()`
  per Operation of the brief's ancestry, nearest first, on `Claims` that are `explaining()`: the
  brief is taken when every cap has room; otherwise nothing is written and `Claimed::full[0]` is the
  first full cap with its limit and its count (`Capped`), while an empty `rows` with an empty `full`
  is "no such queued brief" (`Empty`). `counting_lapsed` is there because AI6's lease counts until
  `recover` runs; `set(claims = claims + 1)` keeps its attempt number, `take_over` its `hand_over`
  (`on_take_over` sets nothing of the number), `release_lapsed` its `recover` requeue, `renew` by
  station its `renew`. A seat of `coqui-acp-seats` is a row inserted per run, not a claim of an
  existing row, and its columns are not nullable: it keeps its own table; `Claims` needs a nullable
  holder and end. The case that shows the equivalence is
  `a_total_cap_spans_a_set_of_groups_and_names_the_first_full_one` in `tests/records_claims.rs`: a
  brief of `r1` is refused naming `r1` (limit 1, 1 live) while its waiting Mission took no place, and
  one of `r2` is refused naming the root (limit 2, 2 live), each for the first cap in the order given.
- **A long queue, and the index to declare.** A claim of one row (or of rows under total caps only) is
  `UPDATE ... WHERE key IN (SELECT key ... ORDER BY the claim's order LIMIT n)`. When `ready` holds
  `Filter::in_list` conditions of two or more values (`state in (queued, running)`, `lane in (the
  lanes this claimer serves)`), the claim is read as one ordered branch per combination of their
  values, each stopped at the limit, `UNION ALL`ed and the best `n` kept: a branch is served in order
  by an index that begins with the columns of the list conditions, then the order's columns in their
  directions, then the key. For `state in (queued, running)`, `Order::desc("priority").then_asc("id")`:
  `Table::index_ordered(&["state", "priority", "id"], &["priority"])`; with a lane column the claimer
  names (`ready(... and lane in (...))`): `index_ordered(&["state", "lane", "priority", "id"],
  &["priority"])`. A claim then reads about as many index entries as it takes rows, plus the entries
  it passes over: rows of the branch that `ready` leaves out by a condition the index does not hold
  (`not_before` in the future, a row held live) are read and dropped one by one, and so are the rows of
  a full group under a per-value cap. Declare the column in the index, or make it a lane, to keep
  them out of the walk. `Claims::branch_limit(n)` (default 16, 1 turns the split off) bounds the
  combinations; past it the claim is one query again, correct and reading every ready row: `Claims::explain`
  says so in its first line (`claim branches: ...`), and the log says it once for the claims, with the number
  needed (`tracing` warning).
  `Claims::explain` shows the plan; a test of the caller's own can hold it to the index.
  PostgreSQL's `ORDER BY ... DESC` is served by an index declared with that column descending (an
  ascending index serves the order reversed, not mixed directions); SQLite likewise.
- **What a claim still reads, measured** (WSL, one claim = counter, clock, the claim, the bump; the times are
  those of the whole claim). With the index above, a claim reads index entries up to its limit plus the rows its
  branch holds that `ready` or "not live" leaves out; the cost follows those, never the done rows or the queue:
  - A queue of 50,000 queued rows, five priorities, flat from the start to 25,000 left to 500 left: about 6 ms on
    PostgreSQL and 5 to 14 ms on SQLite per claim (one claimer), 22 to 49 ms with eight claimers (they queue on
    the table's counter). Without the ordered index the same claims took 11 to 23 ms (PostgreSQL) and 17 to 54 ms
    (SQLite), falling as the queue drains, because every claim sorted the queue.
  - Rows passed over stay in that cost: 5,000 queued rows of the highest priority whose `not_before` lies ahead are
    read and dropped by every claim (about 6 ms of the 6 ms above on PostgreSQL), and so are the rows a claim of
    another lane or another caller holds live when they are in the branch (`state = running` under a live
    claim): at 700,000 rows with 7,000 of them (1%), an empty claim took 12 to 14 ms on PostgreSQL and 18 to 38 ms
    on SQLite; with 50 running rows (the shape of a queue that is nearly all done) it takes 2.3 to 3.0 ms on
    PostgreSQL and 0.8 to 1.4 ms on SQLite at 70,134 rows and at 700,000 alike. To keep rows out of the walk, give
    them a lane (a column of `ready`'s lists, in the index), or an index that begins with what they differ by; a
    time that moves (`not_before <= now`) cannot be in an index.
  - Rows at the front that this claimer may not take (they need something it lacks): 25,000 of 50,000 at one
    priority, claimer serving the other lane, index `["state", "lane", "priority", "id"]`: 3 ms (PostgreSQL), flat from
    the first claim to the middle to the end; with the lane in `ready` and not in the index, 9 to 15 ms.
  - `Claims::lanes` over the 50,000 rows: 2.9 ms for 10 values and 15 ms for 500 on PostgreSQL (4 s for the 500
    when the claim is read as one query).
- **Many branches.** A list of values is read once for each value that the database tells apart: a name
  given twice is one branch, `1` beside `1.0` and two values of an instant column are not split at all (they
  may be one value). SQLite takes at most 500 terms in a compound SELECT, so on SQLite more than 500 branches
  read as one query whatever `branch_limit` says (`explain` and the warning say so, for `lanes` too). The
  database plans every branch of a union, so on SQLite the cost grows with the number of branches; on PostgreSQL a
  claim with lists is one join over the lists (`(VALUES ...)` of each list, cross joined, then a `LATERAL`
  probe of the index per combination stopped at the limit, the best kept; text and integer columns), planned once
  whatever the lengths, so `branch_limit` there bounds the index probes of a claim and not the planning. Measured
  on a quiet WSL machine (shared PostgreSQL, 64,000 rows, mostly done, 11 and 60 needs in the table, the planning
  of a claim (`explain`, which plans and does not run) and an empty claim, `needs x 2 states` branches, three runs
  of 128): as a union of branches, PostgreSQL 20 branches planning 5.6-7.2 ms, empty claim 3.7-3.9 ms; 64
  branches 12-16 ms, 8-8.6 ms; 128 branches 15.7-18.5 ms, 12.7-17.5 ms; 500 branches 102-113 ms, 82-97 ms; as one
  join, 20 branches 3.1-4.0 ms, 2.7-3.0 ms; 64 branches 2.9-3.2 ms, 2.8-3.0 ms; 128 branches 2.7-3.9 ms,
  2.6-3.7 ms; 500 branches 7.0-7.4 ms, 5.2-5.7 ms (an earlier 12 ms sample at 128 on a busy laptop was noise).
  SQLite stays on branches: 20 branches 2-7 ms planning, 128 branches 12-21 ms, 500 branches 63-88 ms. `explain`'s first line says which shape a claim has.
  `Claims::lanes` stays a union of recursive branches. Statements are sent unnamed (`query_typed`): nothing is
  prepared or kept, so every execution is parsed and planned; a named statement kept per connection with an
  array parameter would let a generic plan be reused, and was not needed for 128 values in under 10 ms.
- **The lanes present.** `Claims::lanes(tx, "lane", max)` answers (`Lanes { values, more }`) the distinct
  values of a text column among the rows a claim could take now, by jumping from value to value in the
  index (a recursive `min(lane) > last` per branch), so its cost follows the number of values asked
  for, not the rows. It uses the claim's own `ready` and "not live": a row that `ready` leaves out
  because it starts later has no lane in the answer. A NULL lane is no value; the empty text is a value
  like any other, in a list and in the answer. It works in a read transaction.
- **Leases.** `Leases` is the one `Lease::next` rule over a `Table<LeaseRecord>` of the store
  (`name` the key, `holder`, `expires` a `Timestamp`, `term`): `acquire` takes or keeps, `renew` only
  keeps what `holder` holds (`None` for a lapsed lease nobody took, which `acquire` would give it
  again), `current` is the live lease and reads, `release` empties the holder and moves the end to
  the epoch, the term kept. They are writes: the counter is taken first, so two askers never both win.

**One question.** An open that made or checked a schema's tables whole ends by keeping a digest beside
the schema's version, in the same transaction. The next `open`, `with_database` or `attach` of the
schema reads the two in one statement, outside any transaction and with no lock, and ends there when
they are what this build would write: one round trip on PostgreSQL, whatever the number of tables and
whoever holds the lock. A newer version is `SchemaNewer` there. Anything else (no digest, another one,
an older version, a question that fails) goes the full way: the lock, the same question again (another
process may have just done the work), then the steps and the check of every table, in a number of
statements that does not grow with the tables when there is nothing to make. Each schema keeps its own
digest, so an attached one asks its own question, and a new or changed one costs only its own check.

- The digest is FNV-1a of 128 bits, the same on every platform, over the schema's name and version and,
  for the database's dialect, every statement the store makes its tables, columns, indexes, unique
  constraints, SQLite virtual tables and triggers, declared `objects` and own bookkeeping with, the types
  it accepts for each column, and each table's counter and owner. So a declaration changed without a new
  version, and a build of this crate that makes or checks something differently, are checked whole. Two
  builds that differ so at one version, opening in turn, each check whole.
- Not in it, as an open at the schema's version does not look at them: the steps, `oldest`, `existing`,
  `require_hold`, a field's default.
- **What an open does not notice**: what was changed since by hand or by SQL (a column dropped, an index
  missing, a counter's row deleted or its version changed), and a declared object of SQL dropped by hand, which is then not made
  again. **`Store::check`** finds it: the full check of every schema the store has opened or attached, in
  one read transaction with no lock, on a read-only store too; `SchemaLacking` names what is missing or
  otherwise (a declared unique held under another name, and a counter of another version than the
  schema's, which may refuse its table's writers, included), and nothing is made, changed or written.
  To have the next open go the full way instead, and make again what an open makes, clear the
  digest: `UPDATE coqui_db_schema SET digest = NULL WHERE name = '…'`.
- A read-only open takes the digest and never writes one; with none it checks whole each time.
- On PostgreSQL the digest names the table that keeps it (its OID), so one that a dump brought along
  vouches for nothing: the first open of a restored database checks it whole. A SQLite file copied is
  the same database.
- **Beside builds of commit 02411b6 and before**, which know no digest: a store they made gets the full
  check once, then its digest. They open and write a store that has one, and leave it as it was. It
  does not hold once such a build runs a step (it raises the version, which the digest covers) or retires
  the schema (the digest goes with the row). What such a build can change unseen, at the same version: the
  name of a unique constraint, where it declares one of the same columns under another name; and an index,
  view or trigger of another schema that a step of its own names in `replacing` or `dropping`, or
  that is over a table it retires. This build's such steps, and its `retire`, clear the digest of every
  other schema. So programs that share a database move to this build together; one left behind is safe
  to run, and `Store::check` says whether it changed any of these.
- An opener at version V does not wait for an upgrade to V+1 that is running: it opens on V, as a process
  that opened a second earlier has, and once the upgrade commits its writes are refused (`SchemaNewer`)
  by the version the counters carry.
- A role that may read `coqui_db_schema` and not write it opens the store and keeps no digest. Adding the
  column to a store of an earlier build waits at most 0.5 s for its readers, else the open succeeds
  without it and the next one tries again. Either is logged at `warn`, with the schema, what it costs
  (every open checks all of its tables under the lock) and the failure that says why.

`attach` brings another schema up to date on the store's database as `with_database` does, and makes
its tables usable from the store's transactions, so one `write` changes tables of several schemas
atomically: a failure in any rolls back all. A schema of a name the store already has at the same
version is left as it is, nothing sent; at another version it is brought to it (`SchemaNewer` below
the stored one) and replaces it. A table belongs to one schema through attach too: a schema
declaring a table another owns, or with a step that changes one (a `copy` from it included), is
`Usage` and changes nothing. A `RecordTx` refuses a table of no schema the store opened or attached
(`Usage`, naming it, before anything is sent).

`RecordTx::sql` runs `work` on the transaction the records are written in, so SQL beside them
commits and rolls back with them (in `read`, a read transaction). The SQL may read any table, record
tables included, and sees this transaction's writes; it may write tables of its own. It must not
write a record table's rows (a row it writes keeps the revision it gives, 0 when left out, and no
counter moves, so the store does not see the change), nor alter or drop a record table,
`coqui_db_schema` or `coqui_db_revisions`.

`RecordTx::notify(channel, payload)` is `Transaction::notify` in the transaction the records are
written in: delivered to the store's listeners (`Store::listen`, on any handle of the database) when
it commits, never when it rolls back. In a `Store::write` that runs its work again after `Contended`,
the failed run is rolled back with its notifications, so only the run that commits delivers: once.
It is `Unsupported` where `Store::listens` is false (SQLite), and `Usage` in a read, for a channel that
is not an identifier of at most 63 bytes, or for a payload of 8000 bytes or more.

`RecordTx::within(tx, store)` makes the record operations of `store` over a transaction the caller
began on the store's own handle (`store.database()`, through `Database::write` or `read`), so code
that already runs its SQL that way adds records beside it and commits or rolls back both as one. A
transaction of another `Database` handle is `Usage`, even on the same database. Make one per
transaction: each moves a table's revision at its own first write to the table. Nothing runs the
work again on `Contended`; that is `Store::write`'s.

`retire(name, rows)` drops every table the database records as the schema `name`'s (by its counters'
owner, never by name; a counted name another schema also counts, or one the database spells in other
letter case, is `Usage` and nothing is dropped), with its rows, and removes its version and
counters, in one transaction; it answers each table dropped with the rows it held, by name.
`Retire::IfEmpty` refuses (`Usage`, naming each table that holds rows, nothing dropped) unless every
table is empty; `Retire::EvenWithRows` drops them whatever they hold. A schema this store opened or
attached is `Usage`; a name the database does not know drops nothing. A table outside the schema
with a foreign key to one of its tables is `Usage`, naming each, and nothing changes, on both
databases (SQLite with foreign keys on would otherwise delete the rows that refer to it). The drop
has no `CASCADE`: on PostgreSQL a view on one of its tables fails it and nothing changes; SQLite
does not check a view. It is never a step.

- A database the schema has never opened is new: its tables are made as declared and no step runs.
  But when the schema says where an existing database starts (`existing(version, tables)`) and the
  database holds any of those tables, it is taken to be at that version: the steps above it run, and
  each declared table it holds gets the `coqui_db_revision` column with its rows at revision 0.
- A schema opened before runs each step above its stored version, in order; a newer stored version
  is `SchemaNewer`. A schema built with `oldest(v)` refuses a store kept below `v`, adopted by
  `existing` included, before any step runs (`Unsupported`, naming `v` and the version kept;
  nothing changes), so a build that dropped the steps of old versions says so. A new database is
  made as declared. `v` outside `1..=version` is `Usage` at `build`.
- Then every declared table, column and index must be there, and each column of the type, the
  nullability (a key column may be nullable) and, on PostgreSQL, for text the collation `"C"` the
  schema needs: otherwise `SchemaLacking`, naming each. An instant column must be of its kind's
  exact shape: a `TimeSpec` both columns, a `Timestamp` one `timestamptz` (PostgreSQL) or one
  `INTEGER` with the range CHECK above (SQLite); an earlier layout or the other kind is
  `SchemaLacking`, naming the column, until a `copy` converts it. On SQLite a table holding an
  instant column must also be `STRICT`, as the store makes every table: one that is not would take
  a real number from SQL there. A table made outside the store under a declared name is checked and
  never altered: a `copy` from it into its own name remakes it (`STRICT` included).

`add_column` fills the rows already there with the default. `copy` reads every row of `from` (only
the columns `from` declares, so a table made without this crate copies too) as a map, runs
`convert`, and writes it into `into` (`from`'s name or another), keeping the key columns outside the
record; then `from` is dropped. When either table's key is assigned and both are one whole number
(an assigned key beside or in the record, a `key_column` of `Int`, a key field of `integer`), the
key goes across by position instead: into the column beside the new record, or into its field when
the converted record leaves the field out or 0, another value being `InvalidData` (a copy keeps the
key), and a row keyed 0 is `InvalidData` going into a field, where 0 marks a record the database
has not given its key; a key moving out of the record leaves its field for `convert` to remove. The
new table's sequence moves past every key the old one assigned, whatever its key column is named. A row
`convert` refuses or `into` cannot hold refuses the whole upgrade with `InvalidData` naming the
table, the row's key (an integer key as it is; a text or bytes key, which may be a secret, only by
its length; `Error::row_key` gives it whole) and the field (and, for an instant, the value), and
every row stays. No step drops rows. `convert` may run more than once over every row (a migration
failed as `Contended` runs again from the start, up to 4 runs), so it must have no side effects:
only the record it returns counts.
The table a copy makes ends as one made fresh: its revision column defaults to 0 and, on PostgreSQL,
its primary key is named `<table>_pkey`. `from` is dropped with all it holds, and `into` is made
with what it declares. What `from`'s declaration makes goes with it, found under the name the store
gives it (computed from the declaration, never read from the database), so a copy that changes a
table's indexes names none of them: every index and partial index (`coqui_ix_<hash>`), every text,
bounds and hash index (with SQLite's virtual and mapping tables and triggers), and each declared
unique the database holds under its name on its declared columns. An index of the database on the
columns of a plain index `into` declares goes too, as does a UNIQUE constraint or unique index on
the columns of a unique `into` declares. Anything else, made outside the store (an index, unique
index, UNIQUE constraint or generated column, a unique of a declared name on other columns),
refuses the upgrade (`Usage`, naming each, nothing changed) unless the step names it in `dropping`
(as the database names it; a name the table lacks is ignored). `dropping` on another step refuses
the schema at `build`. A copy into another name drops `from`'s counter.
A `files:` location is `Unsupported` here.

**Partial indexes.** `index_where(columns, only)` indexes only the rows the filter `only` answers.
The filter is checked against the table at `build` like any (`Usage`), and written into the index
with its values in place, so `in_query`, `in_select`, a cursor, a number that is not finite and
text holding NUL are refused. A query uses it when its conditions imply `only`'s: PostgreSQL proves it from the
values sent; SQLite asks that the same term appear in the query (`flag = 0` for
`Filter::eq("flag", false)`). The index's name hashes its columns and `only`, so changing the
filter makes another index: the store is `SchemaLacking` until a step (`add_index` on the same
columns, or a `copy`) makes it, and the old one stays until dropped. A copy carries an index both
tables declare alike.

**Objects.** `objects(text)` declares indexes and views in SQL beside the tables: an expression
index, an index of a kind one store has (PostgreSQL's `USING gin (to_tsvector('simple', body))`),
a view over the records. `text` (a `Text`, each dialect's own or shared; a dialect with none has
none of them) holds `CREATE INDEX IF NOT EXISTS`, `CREATE UNIQUE INDEX IF NOT EXISTS`, `CREATE VIEW
IF NOT EXISTS` (SQLite) or `CREATE OR REPLACE VIEW` (PostgreSQL) statements; any other, a view form
the dialect lacks, a name given twice or a table's name is `Usage` at `build`. At each open, after the
steps and the check, the store runs each statement whose index or view the database lacks and keeps
a digest of it (spacing outside strings and quoted names aside). An open that moves the schema's
version makes a changed one again: a changed index is dropped and made, and a changed view and every
declared view after it are dropped, the last first, and made again. A changed one at the version that
made it is `SchemaLacking` (a changed object needs a new version), and so is a name the database
holds that the schema did not make (another table's index, a view of the name). A `copy` drops the views standing over `from`
(directly or through other views), refusing, like an undeclared index, any view the schema does not
declare unless `dropping` names it; declared indexes of `from` go with it. The store makes the
declared ones again once the steps are done. `retire` forgets their digests and drops none of them:
on PostgreSQL a view over a retired table refuses the retire. Deprecated: the indexes it was for
are declared on the `Table` (below), and a step's `replacing` takes over or drops one made here.

**Text, bounds and hash indexes.** A table declares them, and the store keeps them with no SQL of
the caller's: made with the table, by `Step::add_text_index`, `add_bounds_index` and
`add_hash_index` (a store holding the table without one is `SchemaLacking` until its step), at
`existing` adoption, and after a `copy` into a table that declares them; `retire` drops them.

- `text_index(column, TextSearch::Words)`: the column holds words as `Words::split` makes them,
  joined by one space (`Words::split(text).collect::<Vec<_>>().join(" ")`). The rule is runs of
  Unicode letters and digits, lower-cased by `str::to_lowercase`: no stemming, stop words or
  diacritic folding (`café` and `cafe` differ, `ẞ` is `ß`, a CJK run is one word, `abc123` and
  `3`, `14` of `3.14` are words). A word over 2047 bytes is none (PostgreSQL's limit) on both
  when the column is written by `Words::split`; one written another way (SQL, a writer of its
  own) is kept in the column and never found. Lower-casing can add a mark that is no letter (`İ`
  is `i` and U+0307), so a stored word split again asks another question: split the asker's text,
  not stored words.
  SQLite keeps it in FTS5 with the `ascii` tokenizer, PostgreSQL in a GIN of
  `string_to_array(column, ' ')`, so what is written is what matches, alike. A column holding
  anything else (punctuation, upper case) is matched otherwise on each store.
- `TextSearch::Simple`: free text each store splits (`unicode61 remove_diacritics 0`;
  `to_tsvector('simple', column)`). It agrees with the rule on words of letters and digits; it
  differs at what a store's parser takes for one token (PostgreSQL keeps `foo-bar` and `3.14`
  whole beside their parts) and at case outside ASCII, which PostgreSQL folds by the database's
  locale.
- `text_index_where(column, search, only)`: a partial index; a row outside `only` holds no word.
- `Filter::matches(column, words)`: `Words::any` (one of the words), `all` (every one), `phrase`
  (in a row, in order). The words are one parameter, each term quoted, so a keyword (`or`, `not`,
  `near`) or a quote is a character. A question of no word is `Usage`; one whose words were all
  too long answers no row. Rows of no words (`""`) are kept with `.or(Filter::eq(column, ""))`;
  a `hash_index` of the column lets PostgreSQL read both parts by index (`BitmapOr`). It composes
  with every filter, `in_query`, set operations and keyset pages. No ranking, prefix match,
  language or stemming.
- `bounds_index(Bounds { min_x, max_x, min_y, max_y })`: four real columns that may not be empty;
  `Filter::within(area)` (the box inside, edges included) and `intersects(area)` (sharing a point).
  The index narrows and the row's columns decide, so an edge is exact on both stores; a row whose
  least value exceeds its greatest is in no area. An `Area` with min above max (one across the
  antimeridian is two areas) or not finite is `Usage`. SQLite keeps an R*Tree, PostgreSQL a GiST of
  `box(point(min_x, min_y), point(max_x, max_y))`.
- `hash_index(column)`: PostgreSQL `USING hash` (a value of any length fits), a B-tree on SQLite;
  `eq` and `in_list` read it.

On SQLite a text or bounds index is a virtual table `coqui_db_text_<hash>` / `coqui_db_bounds_<hash>`
beside the table, its rows named by the key when that is one integer column and otherwise by a
mapping table `coqui_db_textkey_<hash>` / `coqui_db_boundskey_<hash>` (an `AUTOINCREMENT` id per
key, never reused), kept in step by three triggers (`<name>_i`, `_u`, `_d`) with every write, SQL's
included, in the writing transaction; a key SQL changes moves the row (its mapping id kept). The
store itself never changes a key. SQLite needs FTS5 and 3.43 (a contentless table that deletes)
for a text index and the R*Tree for a bounds index: an open of a schema declaring one is
`Unsupported` otherwise. On PostgreSQL each is one index `coqui_ix_<hash>`.

`replacing(names)` on such a step names what the declared index takes the place of, as the
database names it. On PostgreSQL an index of the table identical to the declared one (as
PostgreSQL writes the two, past their names: an index made on an empty temporary copy of the table
is compared) is renamed to the declared name, its OID and build kept; this happens at `existing`
adoption too. Every other name is dropped (an index, a table, an FTS5 or R*Tree table with its
shadow tables, a view, a trigger, then a column of the step's table such as a generated one), its
`objects` digest forgotten, and the declared index is built from the rows. A table a record
schema owns is refused (`Usage`); a name starting with `coqui_db_`, a declared table's or unique's,
or `replacing` on a step that makes no index is `Usage` at `build`. On `add_index` and `add_unique`
it drops the named objects before the index or constraint is made. SQLite never adopts: it drops and builds.
The step runs in the migration's transaction, so on PostgreSQL the table stays under ACCESS
EXCLUSIVE (a dropped column, the index build) until it commits: readers and writers of it wait out
the build, which grows with its rows.

**Vectors and the nearest.** `vector(column, Vector::new(length, Distance::Cosine))` keeps a field that
is a list of numbers (a schema `number`: `Vec<f32>`, `Vec<f64>`; not a list of integers) as a vector: its
numbers as little-endian `f32`s, four bytes each, the same bytes on both stores, in a `BLOB`/`BYTEA` with
`CHECK (length("v") = 4 * length)` (`octet_length` on PostgreSQL), the product written out. No extension is
asked for, looked for or needed, and a database whose schemas declare no vector is as it was.

- **What is kept.** Each number is rounded to the nearest `f32` and otherwise kept as given, never scaled;
  what is read back is those bits. A write is refused (`InvalidData`, naming the table, the row's key and the
  column, nothing written) for a list of another length, a number that is not finite as an `f32`, and, for
  `Distance::Cosine`, a vector of zeros, which has no direction. A field that may be null or left out is a
  column that may be empty.
- **Refused at `build`** (`Usage`): a length of 0 or over `Vector::LONGEST` (either store keeps a longer
  value; a row is written whole and its vector read whole for each distance), a field that is not a list of
  numbers, a default that is no such vector, and a vector column in a key, an index, a unique, a text, bounds
  or hash index, or flattened. A vector inside a struct is declared by its made name, after `flatten`.
- **Never compared.** A filter, order, query or `update_where` naming one is `Usage`, nothing sent;
  `is_null` and `not_null` work.
- **`nearest`** answers the rows whose vector is nearest the one asked about, each a `Near` with its
  distance, nearest first and, at one distance, in key order ascending (text by its bytes). It is exact:
  the database applies the filter (any `Filter`, `in_query` included), every row left is read as its key and
  its vector, one at a time and never held together, and the distance is computed in this crate, so both
  stores and every platform answer the same bits. A second statement reads the rows answered, by key, in
  the same transaction. A row whose vector is empty is near nothing. `Usage` before anything is sent for a
  column that is not a vector, a vector asked about that the column would refuse, and no limit or one out
  of range. A stored vector that is none, which only SQL writes, is `InvalidData` naming its row.
- **`nearest_as::<R>(&table, &nearest, &["id", "title"])`** answers those columns read into `R` as `select`
  reads them, with the distance; it decodes no vector, so prefer it when the row's is not needed.
- In a write transaction on PostgreSQL, another's commit between the two statements shows: a row it changed
  is answered as it then is, one it removed is left out. `hold` the table first, or ask in a `Store::read`,
  which is one snapshot.
- **Steps.** `add_column` adds one that may be empty. Making a stored list a vector, a vector a list, or
  changing the length is a `copy` from the table as it was; a row that is no such vector refuses it, naming
  the row, and every row stays. Without the copy the store is `SchemaLacking`, naming the table, the column
  and both lengths; the bytes of a list are never read as numbers. An adopted table's column needs the CHECK
  above, spelled so on SQLite, where the table must be `STRICT` too.

Tables whose name and length are known only at run time share one Rust type, each with a schema of its own
attached to the open store, so each is made, kept and dropped alone:

```rust
let name = format!("embeddings_{source}_{length}");
let table = Table::new::<Passage>(&name).key(&["id"])
    .vector("embedding", Vector::new(length, Distance::Cosine));
store.attach(&RecordSchema::builder(&name, 1).table(&table).build()?)?;
let near = store.read(|tx| tx.nearest(&table, &Nearest::to("embedding", &asked).limit(10)))?;
// One no longer used, from a store that has not attached it:
other.retire(&name, Retire::EvenWithRows)?;
```

What it costs, measured locally on two machines, so an order of size and no promise (100,000 rows of 512
numbers, about 415 MB on SQLite). There is no index: the time grows with the rows the filter keeps.

| | SQLite, Windows ARM64 | SQLite, Linux x86-64 | PostgreSQL 17, Linux x86-64 |
| --- | --- | --- | --- |
| the nearest of every row | 440 ms | 221 ms | 707 to 749 ms |
| the same with a `cache_size` of 1 GB | 54 ms | 111 ms | |
| the same with `mmap_size` over the file | 30 ms | 109 ms | |
| the nearest of the 1 in 10 a filter keeps | 33 ms | | 67 to 72 ms |
| a scan that reads no vector | 307 ms | 207 ms | 19 ms |
| that scan, the vectors in a table of their own | 16 ms | 13 ms | |

- **A wide row slows every other scan of its table** on SQLite, which passes over the vectors to reach the
  next row: a table often read without its vectors keeps them in a table of their own, under the same key.
  PostgreSQL moves a value out of a row of over about 2,000 bytes by itself; shorter vectors stay in it.
- **SQLite's cache is 2 MB** unless set, so each search reads the file again, from the system's cache at
  best. `sqlite_pragma("mmap_size", "1073741824")` (bytes) reads through a map of the file and
  `sqlite_pragma("cache_size", "-1000000")` (KiB, negative) keeps up to that much in each connection of the
  pool.
- A filter an index serves leaves fewer vectors to read. On PostgreSQL a search is one statement, held to
  `statement_timeout` (15 s by default) while its rows are read.

Limits:

- `copy` reads the whole source table into memory and inserts its rows one statement at a time; two
  rows converting to one key are `Conflict`, not `InvalidData`. A copy moves one table into one table:
  no split or merge in a step. A copy checks the old table's indexes, UNIQUE constraints and
  generated columns and the views over it, not its CHECK constraints, triggers or foreign keys:
  those go with it. On SQLite a view over the table is found by the names its SQL reads, so a view
  reading a column or alias of the table's name counts too.
- `retire` cannot see a store open in another process: retire a schema nothing uses.
- A table an earlier build made keeps an instant in one column: commit ef9e4e5 as a
  `BIGINT`/`INTEGER` of nanoseconds since 1970, commit 9037993 and before as `REAL`/`DOUBLE
  PRECISION` Unix seconds. Opening it is `SchemaLacking`, naming each column, until a `copy` from the
  table as declared now converts every row: `.step(2, Step::copy(&table, "seen", Ok))`. The copy
  reads nanoseconds exactly into a `TimeSpec` and floored to the microsecond into a `Timestamp`
  (integer division toward the past, before 1970 too), and seconds to their nearest microsecond
  into either, computed exactly from the double, a tie going to the even microsecond (as
  PostgreSQL's `to_timestamp` breaks a tie: 1766000000.0078125 is `….007812`), the second floored
  (-1.5 is 1969-12-31T23:59:58.5Z); a table that kept instants as
  Unix seconds in a `number` field converts the same way once the field is declared a `Timestamp`.
  `to_timestamp` computes in floating point, so away from ties it can differ from the copy by a
  microsecond or more (most near 1970 and near 9999): checked against it, the copy is the exact one.
  A copy converts between the two kinds as well (into a `Timestamp` floored), and an index on the
  instant is carried. A value no instant can be (a double that is not finite, or one past 9999)
  refuses the copy naming the row, every row kept. Outside a copy a real number in an instant
  column is `InvalidData`, naming the table, the row's key, the column and the number.
- SQLite types a `Timestamp`'s microseconds as an `INTEGER`, as commit ef9e4e5 typed nanoseconds,
  so nothing in the type tells them apart. The store reads an `INTEGER` column as a `Timestamp`
  only when the table's SQL (`sqlite_master.sql`) holds the range CHECK it gives one, `CHECK ("at"
  BETWEEN -62167219200000000 AND 253402300799999999)`, spelled so; any other is `SchemaLacking`
  until a copy, which reads it as nanoseconds. A table made by hand to be adopted as a `Timestamp`
  spells that CHECK.
- `<name>_nsec` is reserved beside each instant column, of either kind, so a table converts
  between them: a column of that name (in any letter case), or an instant column whose name leaves
  no room for it in 63 bytes, is `Usage` at `build`.
- A `Timestamp` keeps 0000 to 9999 on both stores. PostgreSQL's `timestamptz` holds more, and a
  value SQL wrote past either end is `InvalidData` naming the row when read; to PostgreSQL year 0
  is `0001 BC`. A `timestamptz(p)` of fewer digits is `SchemaLacking`.
- A table an earlier build made (commit 0f0649b and before) keeps what it got then: a revision
  column with no default and, when a copy made it in place on PostgreSQL, a primary key named
  `coqui_db_copy_<hash>_pkey`. Nothing alters or renames it; a later copy of the table makes it new.
- An opener that has something to make, step or check whole waits for another's upgrade within
  `lock_timeout` and `statement_timeout` (the shorter; 15 s by default; `busy_timeout`, 30 s, on
  SQLite), then fails `TimedOut`: a healthy opener still ends so when the making takes longer, as
  many tables from far away do. One with nothing to do waits for nobody.
- A write that ends in `Conflict` may still move the table's counter, so a reader of changes takes
  the counter, not the highest row revision, as its cursor.
- Table names: declare a name as the database spells it; one that differs from it only by letter
  case is refused rather than taken for it.
- `COLLATE "C"` is on the tables the store makes; an adopted table needs it already (on PostgreSQL).
- Keys are `&[Value]`, checked when used, not by the compiler.
- A column's default text with a NUL cannot be added to existing rows on SQLite.

## Settings (`Settings`)

```rust
#[non_exhaustive] pub struct Settings {   // Default, Clone, PartialEq, Debug; coqui_builder::Describe
    pub password: Option<Secret<String>>,
    pub statement_timeout: Duration,             // 15 s; 0 is sent as 1 ms
    pub lock_timeout: Duration,                  // 15 s
    pub idle_in_transaction_timeout: Duration,   // 15 s
    pub connect_timeout: Duration,               // 10 s
    pub keepalives_idle: Duration,               // 10 s, rounded up to whole seconds (at least 1)
    pub keepalives_interval: Duration,           // 1 s, rounded up likewise
    pub tcp_user_timeout: Duration,              // 15 s
    pub busy_timeout: Duration,                  // 30 s (SQLite)
    pub pool_size: usize,                        // 1
    pub checkout_timeout: Option<Duration>,      // None: wait until a connection is free
    pub listen_retry: Duration,                  // 1 s: between attempts to make a listener's connection again
    pub listen_queue: usize,                     // 1024: events a listener queues before it says Lagged
    pub session_settings: BTreeMap<String, String>,   // PostgreSQL only
    pub sqlite_pragmas: BTreeMap<String, String>,     // SQLite only
    pub read_only: bool,                              // false: see `read_only`
    pub owner_only: bool,                             // true: a SQLite file it makes is its owner's alone (Unix)
}
impl Settings { pub fn non_defaults(&self) -> Vec<NonDefault>; }
```

`non_defaults()` (also on the builder and the database) lists each setting that differs, as
`{setting, value, default}`; a password shows as `String(***)`, and the builder's and database's add
`sslmode` when it is `require` or `disable`. None of it is
logged above `debug`. With `guatiao`,
`password` is not a key of the settings (guatiao has its own secret type): set it through the
builder.

## Errors

```rust
pub struct Error;   // Display, Debug, std::error::Error; kind(), source()
impl Error {
    pub fn kind(&self) -> ErrorKind;
    pub fn row_key(&self) -> Option<&[Value]>;   // the whole key of the stored row a refusal names
    pub fn constraint(&self) -> Option<&str>;    // the declared unique a Conflict broke
}
#[non_exhaustive] pub enum ErrorKind {
    Conflict, TimedOut, PermissionDenied, LogWaiting, Unreachable, ConnectionLost, InvalidLocation,
    Unsupported, SchemaNewer, SchemaLacking, NoStore, InvalidData, Contended, Usage, Other,
}
impl From<Error> for std::io::Error   // AlreadyExists, TimedOut, PermissionDenied (twice),
                                      // ConnectionRefused, ConnectionAborted, InvalidInput,
                                      // Unsupported (twice), InvalidData, NotFound, InvalidData,
                                      // ResourceBusy, Other (twice), in
                                      // ErrorKind order
```

`Conflict` is also something at the path of a `copy_to`. SQLite's own codes map as follows: a unique or key constraint is `Conflict`, busy and locked
`TimedOut`, `SQLITE_READONLY` (and PostgreSQL's read-only transaction) `PermissionDenied`, a file that
is not a database or is damaged (`SQLITE_NOTADB`, `SQLITE_CORRUPT`) `InvalidData`, and a second
statement where one was asked `Usage`.

`Unreachable` is a server that cannot be reached for now (refused, unresolvable name, starting, full):
trying again may work. A malformed port, an unknown `sslmode`, a missing `sslrootcert` file, a bad
password and a failed certificate check are not. `TimedOut` is a busy SQLite database, a lock or
statement timeout, or a checkout that waited past `checkout_timeout`. `Contended` is a transaction
the server rolled back after a deadlock or a serialization failure (PostgreSQL's `40P01` and
`40001`): running it again may work, and `records::Store::write` does. `Display` gives the failure
and its cause chain; for a server's own error it gives the severity and message only, never its
`DETAIL` or `HINT`, which can quote row values.

A refusal naming a stored row (a row that does not read, a `TimeSpec` with one column empty, an
instant out of range, a row a copy refuses) shows an integer key and only the length of a text or
bytes key, which may be a secret. `row_key()` gives that key whole, its parts in key order as
`records::Stored::key` gives them, for the caller who owns the data; neither `Display` nor `Debug`
shows it (`Debug` gives only its number of parts). It is `None` for every other error.

## TLS (`coqui_db::tls`, `postgres`)

```rust
#[non_exhaustive] pub enum Roots { Platform, File(PathBuf), Certificates(Vec<CertificateDer<'static>>) }  // Default: Platform
pub use rustls;
```

`verify-full` trusts the location's `sslrootcert` (a PEM file, the only trust, or `system`), else
the builder's `Roots`. An empty root store is `InvalidLocation`. `require` encrypts and checks no
certificate; `disable` sends plaintext. No pin, client certificate or channel binding is built in:
`tls_client_config` is the way in.

## Test support (`coqui_db::testing`, `testing`)

```rust
pub struct TestSchema;
impl TestSchema {
    pub fn create(server: &str) -> Result<TestSchema>;   // makes coqui_db_test_<uuid> on the server
    pub fn name(&self) -> &str;
    pub fn location(&self) -> Location;                  // the server's, with the schema first on the search path
}                                                         // Drop drops the schema with CASCADE
pub fn admin(location: &Location, sql: &str) -> Result<()>;  // statements on a connection of their own

#[non_exhaustive] pub enum Alone<'a> { Memory, File(&'a str) }   // Debug, Clone, Copy, PartialEq, Eq
pub struct Scratch;   // Debug
impl Scratch {
    pub fn new(variable: &str, alone: Alone<'_>) -> Result<Scratch>;   // the server `variable` names, else `alone`
    pub fn location(&self) -> Location;
}                     // Drop drops the schema, or removes the folder of the file and its side files
pub fn rows(db: &Database, table: &str, columns: &[&str]) -> Result<Vec<Row>>;   // in key order

// with `records`:
pub fn layout(db: &Database) -> Result<Layout>;
#[non_exhaustive] pub struct Layout { pub tables: BTreeMap<String, TableLayout> }   // Debug, Clone, PartialEq, Eq, Default
#[non_exhaustive] pub struct TableLayout { pub columns: Vec<ColumnLayout>, pub key: Vec<String>, pub indexes: Vec<IndexLayout> }
#[non_exhaustive] pub struct ColumnLayout { pub name: String, pub kind: Option<records::ColumnKind>, pub nullable: bool,
                                            pub length: Option<usize> }   // the numbers of a vector
#[non_exhaustive] pub struct IndexLayout { pub kind: IndexKind, pub columns: Vec<String> }   // Ord, Hash
#[non_exhaustive] pub enum IndexKind { Plain, Unique, Text, Bounds, Hash }   // Copy, Ord, Hash
```

`Scratch::new(variable, alone)` is a test's database with no backend named: a `TestSchema` on the
server the environment variable `variable` names when it is set and not empty, else `Alone::Memory`
(`Location::memory()`: shared by the handles open at once, gone with the last) or `Alone::File(name)`
(`Location::file` of `name` alone in a temporary folder made for it, so a test may drop its handles
and open the database again). Dropping it drops the schema or removes the folder, the file's `-wal`,
`-shm` and `-journal` included: drop the handles first. A file name that is empty, `.`, `..` or
holds a path separator is `Usage`.

`layout(db)` reads the catalog: each table (PostgreSQL's current schema) but the crate's own
(`coqui_db_*`, SQLite's virtual tables of text and bounds indexes among them) and SQLite's
(`sqlite_*`), with its columns sorted by name (name, the `ColumnKind` its type stands for or `None`,
nullable), its primary key's columns in order, and its other indexes sorted by kind then columns,
each as often as it is held and never by name. A store brought up by steps and one made fresh of the
same declarations answer equal layouts on the same kind of database; an index made by hand shows.
Kinds by type: an integer is `Int` (a `Bool` and a `TimeSpec`'s two parts on SQLite too) unless
SQLite's range CHECK makes it a `Timestamp`, PostgreSQL's `bool` `Bool`, `timestamptz` `Timestamp`;
a nested field is `Bytes`, and bytes held to a length by a vector's CHECK are a `Vector` of that `length`.
A text index is of its column and a bounds index of its four, in `Bounds`
order, on both stores; SQLite keeps a hash index as a B-tree, which reads as `Plain`. A partial index
reads as the index of its columns.

`rows(db, table, columns)` answers `columns` of every row of `table`, sorted by its primary key (by
`columns` when it has none). On PostgreSQL a type with no `Value` form reads as its text and a
`real` as a double. No column, an unknown table or column is `Usage`.

## Environment variables

The crate reads none of its own; `testing::Scratch::new` reads the one its caller names. The test
suite reads `COQUI_SQL_TEST_POSTGRES_URL` (a plaintext server whose
user may create schemas) and `COQUI_SQL_TEST_POSTGRES_TLS_URL` (a TLS-only server, with
`sslrootcert=` naming its CA); `tools/test-postgres.sh` starts both in containers, using
`COQUI_SQL_ENGINE` (podman by default, or docker).

## Gotchas

- The API is synchronous: async code reaches it through `spawn_blocking`.
- The default statement, lock and idle-in-transaction timeouts are 15 s.
- `sqlite` compiles SQLite and needs a C compiler.
- A location's own parameters win over the builder's settings.
- `pool_size` defaults to 1: one call at a time. SQLite connections of a pool share the file in WAL
  mode; a second writer waits for `busy_timeout`.
- **Several processes on one SQLite file** (a daemon and a command line) work, on one machine and a local
  disk: WAL needs shared memory, so never a network share. Readers carry on while one process writes, a
  second writer waits for `busy_timeout`, then `TimedOut`. Events do not cross. `RecordTx::counter_of(tables)`
  in a `read` is one statement and moves whenever a process writes one of the tables through a `Store`; a
  write by plain SQL does not move it.
- A notification channel belongs to the whole PostgreSQL database, not to a schema: handles on
  different schemas of one database hear each other on a shared name. Tests give each channel a name of
  their own.
- Leases and claims are judged on the database's clock (`tx.now()`), never the caller's, at one
  instant per transaction, the clock at its first read: a `ttl` counts from it, not from the
  commit.
- `session_setting` is PostgreSQL's and `sqlite_pragma` is SQLite's: each is ignored by the other.
- A read-only database refuses a `Schema` given to the builder (`PermissionDenied`): open it without
  one, or open a `records::Store` on it, which only checks.
- A PostgreSQL parameter of type `box`, `jsonb`, `timestamptz` or `float4` needs a cast in the SQL
  (`$1::text::jsonb`); see Values.
- `Claims::renew` revives a lapsed claim nobody took; ask `holds` when that matters.
- `Dialect` has a third variant, `Files`; a `Schema`'s text does not apply to it (`Unsupported`).
- A record instant is a `TimeSpec` (two columns, `<name>` and `<name>_nsec`) unless
  `native_timestamp` names it, and a filter or key takes it as a guatiao `Timestamp` or RFC 3339
  text, never a number. A `Timestamp` floors to the microsecond, so `eq` with a finer value
  matches nothing.
- A record field that is a struct, list or map is one bytes column: filter it with `is_null` only,
  and give it no index. `Table::flatten` makes a struct's fields columns of their own; a list or a
  map whose keys are data stays one column, but for a list of numbers of one length, which
  `Table::vector` makes searchable by distance.
- A driver's message may quote what the statement said (PostgreSQL's `invalid input syntax for type
  integer: "…"`); the crate never adds a parameter or a password to one.
