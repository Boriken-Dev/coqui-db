# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

- Records (`records`): a `Table` of a Rust type deriving guatiao's `ToValue`, `FromValue` and
  `Schema`, or of a schema known at run time with rows as `guatiao::Value`, whose columns come
  from the schema (a nested field is one bytes column in guatiao's wire encoding, a `Timestamp`
  is Unix seconds), with key columns outside the record; a `Store` over SQLite or PostgreSQL
  with `insert`, `put`, `get`, `update_if` on a revision, `delete`, `find` and `count` through
  `Filter` and `Order`; a `RecordSchema` whose steps add tables, columns and indexes and copy rows
  through a converter, refusing a row it cannot convert. Several named schemas share a database,
  each with its own version; `existing` says where a database made without this crate starts, so
  its tables are adopted and stepped on; adopted tables are checked for type, nullability and
  collation. The revision the store keeps is the column `coqui_db_revision` (`REVISION`), so a
  record may have a field `revision`. `Store::write` runs its work again when the database fails
  it for contention. `Location` reads `files:PATH` (`Dialect::Files`), which a `Database` refuses.
- `ErrorKind::Contended`: a transaction PostgreSQL rolled back after a deadlock or a serialization
  failure, which was `Other`.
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
- Leader leases: `Lease::next`, the rule that decides who holds a lease (no database needed), and
  `Leases`, which keeps leases in a table and takes, reads and releases them on the database's clock
  so two askers never both win.
- Claims: `Claims` takes ready rows for a holder (`FOR UPDATE SKIP LOCKED` on PostgreSQL, the write
  lock on SQLite), renews them and releases them, with a lapsed claim taken again.
- `LISTEN` and `NOTIFY`: `Database::listen` gives a `Listener` on a connection of its own that is
  made again after a loss (`listen_retry`) with an `Event::Reconnected`, `Transaction::notify` sends
  at commit, `Dialect::supports_listen` says which databases listen, and SQLite answers
  `Unsupported`.
- `Text::and` joins two schema texts, dialect by dialect.
- `Claims::claim_with` takes parameters for the ready condition, the order and the set clause, from
  `$5` after the claim's own, so a condition that depends on the claimer needs no pasted text.
- `Claims::holds` says whether a claim is live on the database's clock. `renew` is documented to
  revive a lapsed claim nobody took.
- `listen_queue` bounds a listener's queue (1024 by default); on overflow the queue is dropped and
  one `Event::Lagged` delivered.
- `sqlite_pragma` and `Settings::sqlite_pragmas` run a `PRAGMA` on every new SQLite connection
  (`session_setting` is PostgreSQL's).
- The PostgreSQL parameter types are documented, with the cast that reaches `box`, `jsonb`,
  `timestamptz` and `float4`.

### Fixed

- A schema check read the options of an FTS5 table written with spaces (`tokenize = '...'`) as
  columns and refused the database as lacking them. A quoted column name with spaces and a constraint
  written `CHECK(...)` without a space are read right too.
