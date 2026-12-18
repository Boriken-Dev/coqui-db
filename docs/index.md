# coqui-sql

A **synchronous Rust API over SQLite and PostgreSQL**: statements written once with `$n`
parameters, transactions with a fixed isolation, and a schema that brings its database up to
date. The [Rust API reference](https://boriken-dev.github.io/coqui-sql/rust/index.html) lists every
item.

## Installation

```bash
cargo add coqui-sql --features sqlite,postgres
```

| Feature | Adds | Needed for |
| --- | --- | --- |
| (none) | `Location`, `Value`, `Row`, `Dialect`, `Error`, `Settings`, `Schema` | reading a location or a schema with no driver |
| `sqlite` | `Database` on SQLite (bundled; needs a C compiler) | SQLite databases |
| `postgres` | `Database` on PostgreSQL, TLS through rustls | PostgreSQL databases |
| `testing` | `testing::TestSchema`, `testing::admin` | tests on a PostgreSQL server |
| `guatiao` | guatiao's derives on `Settings` | settings read from a document |

## How it works

- **Transactions.** `Database::read` is one snapshot (`REPEATABLE READ READ ONLY` on PostgreSQL),
  `Database::write` reads what the last writer committed (`READ COMMITTED`; `IMMEDIATE` on SQLite),
  and `Database::read_lone` sends one statement with no transaction around it. A transaction is
  never retried for the caller.
- **Schemas.** A `Schema` holds the tables, indexes and views for each dialect. Opening makes what is
  missing under an advisory lock, so two openers at once make it once, and runs nothing when nothing
  is missing, so a role without the right to create opens a finished database.
- **Settings.** `Settings` is plain data with defaults; `non_defaults()` lists what differs.
- **Testing.** `tools/test-postgres.sh` starts a plaintext and a TLS-only PostgreSQL in containers;
  the tests that need one are ignored unless `COQUI_SQL_TEST_POSTGRES_URL` and
  `COQUI_SQL_TEST_POSTGRES_TLS_URL` name them, and fail when run without.
