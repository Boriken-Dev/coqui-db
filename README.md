# coqui-sql

[![Version](https://img.shields.io/crates/v/coqui-sql.svg)](https://crates.io/crates/coqui-sql)
[![Rust version](https://img.shields.io/crates/msrv/coqui-sql.svg)](https://crates.io/crates/coqui-sql)
[![License: MPL-2.0](https://img.shields.io/badge/license-MPL--2.0-blue.svg)](https://github.com/Boriken-Dev/coqui-sql/blob/main/LICENSE)
[![Docs](https://img.shields.io/badge/docs-latest-blue.svg)](https://boriken-dev.github.io/coqui-sql/)
[![CI](https://img.shields.io/github/actions/workflow/status/Boriken-Dev/coqui-sql/test.yml)](https://github.com/Boriken-Dev/coqui-sql/actions/workflows/test.yml)

**One synchronous API over SQLite and PostgreSQL: the same statements, transactions and schema
on both.** Statements are written once with `$1` parameters, values cross as plain `Value`s,
and a schema brings its own database up to date. See the
[documentation site](https://boriken-dev.github.io/coqui-sql/).

## Features

- **One statement text** — `$n` parameters on both databases.
- **Fixed isolation** — a write reads what the last writer committed, and a read sees one snapshot,
  whatever the server's default.
- **A schema that migrates itself** — it makes what is missing, refuses what it cannot make, and two
  openers at once make it once.

## Installation

```bash
cargo add coqui-sql --features sqlite,postgres
```

| Feature | Adds | Needed for |
| --- | --- | --- |
| (none) | `Location`, `Value`, `Row`, `Dialect`, `Error`, `Settings` and the schema-text parser | parsing a location, no driver |
| `sqlite` | `rusqlite` (bundled SQLite; needs a C compiler) | SQLite databases |
| `postgres` | `tokio-postgres`, `tokio-rustls`, `rustls`, `rustls-native-certs`, `tokio` | PostgreSQL databases |
| `testing` | `uuid`; implies `postgres` | `testing::TestSchema` |
| `guatiao` | `guatiao` | guatiao's derives on `Settings` |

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

### Releasing

A `v*` tag runs the test and strict docs gates, then creates the release from `CHANGELOG.md`.

## License

[MPL-2.0](https://github.com/Boriken-Dev/coqui-sql/blob/main/LICENSE)
