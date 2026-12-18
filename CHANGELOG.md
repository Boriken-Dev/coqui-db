# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

- One synchronous API over SQLite (`sqlite`) and PostgreSQL (`postgres`): `Database::builder`,
  `read`, `read_lone`, `read_one`, `write` and `transaction(Access).isolation(Isolation).run`, with
  `$n` parameters on both and `Value` and `Row` for what crosses. PostgreSQL writes run `READ
  COMMITTED` and reads `REPEATABLE READ READ ONLY` whatever the server's default.
- A pool of connections (`pool_size`, `checkout_timeout`), replacement of a connection the server
  closed, and an `Unreachable` error kind for a server that cannot be reached for now.
- `Schema` with a text for each dialect: tables, virtual tables, indexes and views made when
  missing, seeds, versioned steps, a lock that serializes openers, and refusals that name what is
  missing, the role and the schema.
- `Settings`, described by `coqui-builder`, with `non_defaults()` on the settings, the builder and the
  database; `Location` and `location::redact`; TLS through rustls with `Roots` and
  `tls_client_config`; `testing::TestSchema` and `testing::admin`.
