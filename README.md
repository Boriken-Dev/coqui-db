# coqui-db

[![Version](https://img.shields.io/crates/v/coqui-db.svg)](https://crates.io/crates/coqui-db)
[![Rust version](https://img.shields.io/crates/msrv/coqui-db.svg)](https://crates.io/crates/coqui-db)
[![License: MPL-2.0](https://img.shields.io/badge/license-MPL--2.0-blue.svg)](https://github.com/Boriken-Dev/coqui-db/blob/main/LICENSE)
[![Docs](https://img.shields.io/badge/docs-latest-blue.svg)](https://boriken-dev.github.io/coqui-db/)
[![CI](https://img.shields.io/github/actions/workflow/status/Boriken-Dev/coqui-db/test.yml)](https://github.com/Boriken-Dev/coqui-db/actions/workflows/test.yml)

**One synchronous API over SQLite and PostgreSQL: the same statements, transactions and schema
on both.** Statements are written once with `$1` parameters, values cross as plain `Value`s, and
a schema brings its own database up to date. See the
[documentation site](https://boriken-dev.github.io/coqui-db/).

## Features

- **One statement text** — `$n` parameters on both databases; on SQLite a `$` inside a string, a
  quoted name or a comment stays text.
- **Fixed isolation** — a write reads what the last writer committed and a read sees one snapshot,
  whatever the server's default.
- **A schema that migrates itself** — it makes what is missing, refuses what it cannot make, and
  two openers at once make it once. A database that already has it all is asked one question, with no
  lock. Each dialect may have its own DDL (full-text and spatial indexes differ).
- **Reconnects** — a connection the server closed is replaced at its next use; a server that cannot
  be reached for now is told apart from a location that never could work.
- **A file of its owner's** — on Unix a SQLite file the database makes, and the log beside it, may be
  read by its owner alone; `file_access` says who may reach one that was there.
- **A copy of a live SQLite file** — `copy_to` makes one whole file of one moment while others write;
  PostgreSQL has `pg_dump`.
- **Settings as data** — every setting has a default, is described field by field, and
  `non_defaults()` lists what departs from the defaults, never as a warning.
- **TLS through rustls** — `verify-full` by default, with roots from a file, the platform or the
  caller, and a hook for the caller's own verifier.
- **Leases and claims** — one holder of a name at a time, judged on the database's clock; ready rows
  taken by one worker at a time (`FOR UPDATE SKIP LOCKED` on PostgreSQL, the write lock on SQLite).
- **Events** — `LISTEN` on a connection of its own that reconnects, with a bounded queue that says
  `Lagged` when it overflows, and `NOTIFY` at commit, on PostgreSQL; SQLite answers `Unsupported`.

## Installation

```bash
cargo add coqui-db --features sqlite,postgres
```

| Feature | Adds | Needed for |
| --- | --- | --- |
| (none) | `Location`, `redact`, `Value`, `Row`, `Dialect`, `Error`, `Settings`, `Schema` and its text parser, `Lease::next` | reading a location or a schema with no driver |
| `sqlite` | `Database`, its transactions, `Leases`, `Claims` and `listen` (unsupported) on SQLite, through `rusqlite` (bundled; needs a C compiler) | SQLite databases |
| `postgres` | `Database` on PostgreSQL with `Listener`, through `tokio-postgres`, `tokio-rustls`, `rustls` (ring), `rustls-native-certs` and `tokio` | PostgreSQL databases |
| `databases` | `sqlite` and `postgres`: every database this release supports | a program that picks its database by location at run time |
| `testing` | `testing::TestSchema`, `testing::admin`, `testing::Scratch` and `testing::rows`, with `records` `testing::layout`; implies `postgres` | tests on a PostgreSQL server or none |
| `guatiao` | guatiao's `ToValue`, `FromValue` and `Schema` derives on `Settings` | settings read from a document |
| `records` | `records`: tables of typed records whose columns come from a guatiao schema, on a store over SQLite or PostgreSQL; implies `guatiao` | records without SQL text |

## Quick start

A database is opened from a location, with a schema; the same code runs on either dialect.

```rust
# #[cfg(feature = "sqlite")]
# fn main() -> Result<(), Box<dyn std::error::Error>> {
use coqui_db::{Database, Location, Schema, Text};

# let directory = std::env::temp_dir().join(format!("coqui-db-readme-{}", std::process::id()));
# std::fs::create_dir_all(&directory)?;
# let path = directory.join("app.db");
let schema = Schema::builder("app_schema", 1)
    .objects(Text::new().shared(
        "CREATE TABLE IF NOT EXISTS app_schema (version INTEGER NOT NULL);
         CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, body TEXT NOT NULL);",
    ))
    .build()?;
let database = Database::builder(Location::parse(&format!("sqlite:{}", path.display()))?)
    .schema(schema)
    .open()?;

database.write(|tx| {
    tx.execute("INSERT INTO notes (id, body) VALUES ($1, $2)", &[1.into(), "hello".into()])
})?;
let notes = database.read(|tx| tx.query("SELECT body FROM notes WHERE id = $1", &[1.into()]))?;
assert_eq!(notes[0].text(0)?, "hello");
# drop(database);
# std::fs::remove_dir_all(&directory)?;
# Ok(())
# }
# #[cfg(not(feature = "sqlite"))]
# fn main() {}
```

Settings differ from their defaults as data:

```rust
use coqui_db::{Location, Settings};

# fn main() -> Result<(), coqui_db::Error> {
let location = Location::parse("postgres://app@db.example/app?sslmode=require")?;
assert_eq!(location.tls_mode(), coqui_db::TlsMode::Require);

let mut settings = Settings::default();
settings.statement_timeout = std::time::Duration::from_millis(500);
let found = settings.non_defaults();
assert_eq!(found[0].setting, "statement_timeout");
# Ok(())
# }
```

## API overview

| Item | Purpose |
| --- | --- |
| `Location`, `location::redact` | where a database is; a location with its password hidden |
| `Database`, `DatabaseBuilder` | open a database (read-only if asked, in a folder that cannot be written too), run `read`, `read_lone`, `write` and `transaction`, one `read_statement` with its column names, `compact` and `copy_to`; `stats`; `file_access`, who may reach a SQLite file |
| `Transaction`, `Access`, `Isolation` | the statements of a transaction; what a transaction may do and how it is isolated |
| `Schema`, `SchemaBuilder`, `Text` | tables, indexes, views, seeds and steps, with a text for each dialect |
| `Settings` | timeouts, pool and password, as described data with `non_defaults()` |
| `Value`, `Row`, `Answer` | what crosses the API |
| `Error`, `ErrorKind` | one error type; what a caller can act on |
| `tls::Roots` | the certificates `verify-full` trusts (`postgres`) |
| `testing::TestSchema`, `testing::admin` | a schema of its own on a test server (`testing`) |
| `records::{Table, RecordSchema, Step, Store, RecordTx, Filter, Order, Expr, Nearest}` | records whose columns come from a guatiao schema, typed or known at run time (rows of any width as `Vec<Value>`; `prefix`, `contains` and `suffix` filters); revisions, compare-and-swap, writes from expressions, counters, `hold` for check-then-write, vector columns and an exact search of the nearest (`Nearest`) with no extension, unique constraints outside the key, keys the database assigns, flattened structs, partial indexes, SQL indexes and views beside the tables, named schemas side by side and versioned steps that adopt an existing database; an open of a store that is as declared asks one question, and `Store::check` looks at all of it (`records`) |

## Development

```bash
cargo fmt --all --check
cargo clippy --all-targets --all-features -- -D warnings
bash tools/test-postgres.sh start
COQUI_SQL_TEST_POSTGRES_URL="$(bash tools/test-postgres.sh url)" \
COQUI_SQL_TEST_POSTGRES_TLS_URL="$(bash tools/test-postgres.sh tls-url)" \
  cargo test --all-features -- --include-ignored
bash tools/test-postgres.sh stop
```

A PostgreSQL test is ignored unless its server is named, and fails when it is run without the
variable. The `sqlite` feature compiles SQLite and needs a C compiler.

### Releasing

A `v*` tag runs the test and strict docs gates, then creates the release from `CHANGELOG.md`.

## License

[MPL-2.0](https://github.com/Boriken-Dev/coqui-db/blob/main/LICENSE)
