# `coqui-sql` — API header

Header-file-style reference for the `coqui-sql` crate: every public item with its signature,
contract and gotchas, so the crate can be used without reading its source. It ships inside the
package and is self-contained. Development documentation lives with the source at
<https://github.com/Boriken-Dev/coqui-sql>.

| Feature | Adds | Default |
| --- | --- | --- |
| `sqlite` | `Database` and its transactions on SQLite (`rusqlite`, bundled; needs a C compiler) | no |
| `postgres` | `Database` on PostgreSQL (`tokio-postgres`, `tokio-rustls`, `rustls` with ring, `rustls-native-certs`, `tokio`), and the `tls` module | no |
| `testing` | `testing::TestSchema` and `testing::admin`; implies `postgres` (`uuid`) | no |
| `guatiao` | guatiao's `ToValue`, `FromValue` and `Schema` derives on `Settings` (`guatiao`) | no |

MSRV 1.89, edition 2024. A default build depends on `coqui-builder` and `thiserror` and has no
driver: it reads a `Location`, a `Schema`'s text and a `Row`. `Database`, `DatabaseBuilder`,
`TransactionBuilder`, `Transaction`, `Access`, `Isolation` and `Stats` exist with `sqlite` or
`postgres`. The crate holds no `unsafe` (`#![forbid(unsafe_code)]`), no `static` and no logger;
with a driver it emits `tracing` events at `debug`.

The root re-exports `Database`, `DatabaseBuilder`, `TransactionBuilder`, `Transaction`, `Access`,
`Isolation`, `Stats`, `Dialect`, `Error`, `ErrorKind`, `Result`, `Location`, `TlsMode`, `Schema`,
`SchemaBuilder`, `Text`, `Settings`, `Row` and `Value`. The modules `location` (`redact`), `tls`
(`postgres`) and `testing` (`testing`) are public.

## Locations (`coqui_sql::location`)

```rust
pub struct Location;   // Clone, PartialEq, Eq, FromStr, Display and Debug (password hidden)
impl Location {
    pub fn parse(text: &str) -> Result<Location>;
    pub fn dialect(&self) -> Dialect;
    pub fn tls_mode(&self) -> TlsMode;            // SQLite answers Disable
    pub fn sqlite_path(&self) -> Option<&str>;
    pub fn redacted(&self) -> String;
    pub fn as_str(&self) -> &str;                 // as given, password included
}
pub enum TlsMode { VerifyFull, Require, Disable }   // non_exhaustive
pub fn redact(text: &str) -> String;
```

`parse` reads `sqlite:PATH`, `sqlite://PATH`, `postgres://…` and `postgresql://…`; anything else, an
empty SQLite path, an `sslmode` other than `verify-full` (the default), `require` or `disable`, and
a malformed `%` escape in a parameter are `InvalidLocation`. A PostgreSQL URL's other parameters
pass to the server (`options=-c search_path=…`); `sslmode` and `sslrootcert` (a PEM file, or
`system`) are read here. `redact` hides a password in the user info and in a `password` parameter of
any PostgreSQL URL and returns other text as it is.

## Database (`Database`, `DatabaseBuilder`; `sqlite` or `postgres`)

```rust
impl Database {
    pub fn builder(location: Location) -> DatabaseBuilder;
    pub fn dialect(&self) -> Dialect;
    pub fn location(&self) -> &Location;
    pub fn settings(&self) -> &Settings;
    pub fn non_defaults(&self) -> Vec<coqui_builder::NonDefault>;
    pub fn stats(&self) -> Stats;                                   // { transactions, statements }
    pub fn read<T, E: From<Error>>(&self, work: impl FnOnce(&mut Transaction<'_>) -> Result<T, E>) -> Result<T, E>;
    pub fn read_lone<T, E: From<Error>>(&self, work: impl FnOnce(&mut Transaction<'_>) -> Result<T, E>) -> Result<T, E>;
    pub fn read_one(&self, sql: &str, params: &[Value]) -> Result<Vec<Row>>;
    pub fn write<T, E: From<Error>>(&self, work: impl FnOnce(&mut Transaction<'_>) -> Result<T, E>) -> Result<T, E>;
    pub fn transaction(&self, access: Access) -> TransactionBuilder<'_>;   // .isolation(Isolation).run(work)
}
```

`Database` is `Send + Sync`. Its calls block the calling thread: async code calls them through
`spawn_blocking`. PostgreSQL connections are driven by one current-thread Tokio runtime per
database, on a thread named `coqui-sql-postgres`; the call waits on it with a parking executor that
never enters a runtime, so any thread works. Dropping the database stops the runtime and joins the
thread, waiting at most a second.

- **`read`**: `REPEATABLE READ READ ONLY` on PostgreSQL (one snapshot across statements), `DEFERRED`
  on SQLite; its rollback is not waited for.
- **`read_lone`**: on PostgreSQL the statement goes out with no transaction; a second statement is
  `Usage`. On SQLite it is a `DEFERRED` transaction. `read_one` is its one-query form.
- **`write`**: `READ COMMITTED` on PostgreSQL whatever the server's default, `IMMEDIATE` on SQLite. An
  `Err` from `work` rolls back.
- **`transaction(access).isolation(level).run(work)`**: `Access::{Read, Write}` and
  `Isolation::{ReadCommitted, RepeatableRead, Serializable}`; SQLite takes any isolation and stays
  serializable.
- A transaction is never retried for the caller. A connection the server closed before it began is
  replaced and the begin tried once more; a closed one found at checkout is replaced.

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
    pub fn session_setting(self, name: impl Into<String>, value: impl Into<String>) -> Self;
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
`session_setting` values are quoted as literals; each is sent with `SET` on every new connection
unless the location's `options` set that name. `tls_client_config` replaces the configuration the
`sslmode` would build, for any mode but `disable`.

## Transactions (`Transaction`)

```rust
impl Transaction<'_> {
    pub fn dialect(&self) -> Dialect;
    pub fn execute(&mut self, sql: &str, params: &[Value]) -> Result<u64>;        // rows changed
    pub fn query(&mut self, sql: &str, params: &[Value]) -> Result<Vec<Row>>;
    pub fn query_opt(&mut self, sql: &str, params: &[Value]) -> Result<Option<Row>>;
    pub fn batch(&mut self, sql: &str) -> Result<()>;                               // no parameters; several statements
    pub fn now(&mut self) -> Result<f64>;                                           // the database's clock, Unix seconds
}
```

Write SQL once with `$n` parameters. On SQLite `$` followed by digits becomes `?` and the digits,
except inside a quoted string, a quoted name (`"…"`, `` `…` ``, `[…]`) or a comment. `Stats` counts
transactions (a lone read is not one) and statements; opening with a schema counts its own.

## Values (`Value`, `Row`)

```rust
pub enum Value { Null, Int(i64), Real(f64), Text(String), Bytes(Vec<u8>) }
// From: &str, String, &String, i64, i32, u32, usize (saturating), f64, bool (1/0), &[u8], Option<T: Into<Value>>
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
come back as `Int`, and an `Int` binds to a `BOOL`, `INT2`, `INT4`, `INT8` or `FLOAT8` parameter
(refused if it does not fit). Other column types are read as text: cast what has no `Value` form
(`::text`).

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
impl Text { pub fn new() -> Text; pub fn sqlite(self, ..) -> Text; pub fn postgres(self, ..) -> Text; pub fn shared(self, ..) -> Text; }
```

`Text` is a dialect's own text, else the shared one; `build` refuses a text a dialect has neither
for (`Usage`; pass `""` for none). The objects are repeatable statements: `CREATE TABLE`, `CREATE
VIRTUAL TABLE`, `CREATE INDEX`, `CREATE UNIQUE INDEX` and `CREATE VIEW`, each with `IF NOT EXISTS`,
and `CREATE OR REPLACE VIEW`; anything else is `InvalidData`. A `;` inside a string, a quoted name, a
dollar-quoted body or a comment does not split a statement. A seed is `INSERT` statements. The
version table is made when the objects do not make it (a `version BIGINT` column).

Opening runs two write transactions, each under `pg_advisory_xact_lock(lock_key,
hashtext(current_schema()))` on PostgreSQL:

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
    pub session_settings: BTreeMap<String, String>,
}
impl Settings { pub fn non_defaults(&self) -> Vec<NonDefault>; }
```

`non_defaults()` (also on the builder and the database) lists each setting that differs, as
`{setting, value, default}`; a password shows as `String(***)`, and the builder's and database's add
`sslmode` when it is `require` or `disable`. Nothing is logged above `debug`. With `guatiao`,
`password` is not a key of the settings (guatiao has its own secret type): set it through the
builder.

## Errors

```rust
pub struct Error;   // Display, Debug, std::error::Error; kind(), source()
impl Error { pub fn kind(&self) -> ErrorKind; }
#[non_exhaustive] pub enum ErrorKind {
    Conflict, TimedOut, PermissionDenied, Unreachable, ConnectionLost, InvalidLocation,
    Unsupported, SchemaNewer, SchemaLacking, InvalidData, Usage, Other,
}
impl From<Error> for std::io::Error   // AlreadyExists, TimedOut, PermissionDenied, ConnectionRefused,
                                      // ConnectionAborted, InvalidInput, Unsupported (twice),
                                      // InvalidData (twice), Other (twice), in ErrorKind order
```

`Unreachable` is a server that cannot be reached for now (refused, unresolvable name, starting, full):
trying again may work. A malformed port, an unknown `sslmode`, a missing `sslrootcert` file, a bad
password and a failed certificate check are not. `TimedOut` is a busy SQLite database, a lock or
statement timeout, or a checkout that waited past `checkout_timeout`. `Display` gives the failure
and its cause chain; for a server's own error it gives the severity and message only, never its
`DETAIL` or `HINT`, which can quote row values.

## TLS (`coqui_sql::tls`, `postgres`)

```rust
#[non_exhaustive] pub enum Roots { Platform, File(PathBuf), Certificates(Vec<CertificateDer<'static>>) }  // Default: Platform
pub use rustls;
```

`verify-full` trusts the location's `sslrootcert` (a PEM file, the only trust, or `system`), else
the builder's `Roots`. An empty root store is `InvalidLocation`. `require` encrypts and checks no
certificate; `disable` sends plaintext. No pin, client certificate or channel binding is built in:
`tls_client_config` is the way in.

## Test support (`coqui_sql::testing`, `testing`)

```rust
pub struct TestSchema;
impl TestSchema {
    pub fn create(server: &str) -> Result<TestSchema>;   // makes coqui_sql_test_<uuid> on the server
    pub fn name(&self) -> &str;
    pub fn location(&self) -> Location;                  // the server's, with the schema first on the search path
}                                                         // Drop drops the schema with CASCADE
pub fn admin(location: &Location, sql: &str) -> Result<()>;  // statements on a connection of their own
```

## Environment variables

The crate reads none. The test suite reads `COQUI_SQL_TEST_POSTGRES_URL` (a plaintext server whose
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
- A driver's message may quote what the statement said (PostgreSQL's `invalid input syntax for type
  integer: "…"`); the crate never adds a parameter or a password to one.
