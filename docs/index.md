# coqui-db

A **synchronous Rust API over SQLite and PostgreSQL**: statements written once with `$n`
parameters, transactions with a fixed isolation, and a schema that brings its database up to
date. The [Rust API reference](https://boriken-dev.github.io/coqui-db/rust/index.html) lists every
item.

## Installation

```bash
cargo add coqui-db --features sqlite,postgres
```

| Feature | Adds | Needed for |
| --- | --- | --- |
| (none) | `Location`, `Value`, `Row`, `Dialect`, `Error`, `Settings`, `Schema`, `Lease::next` | reading a location or a schema with no driver |
| `sqlite` | `Database`, `Leases` and `Claims` on SQLite (bundled; needs a C compiler) | SQLite databases |
| `postgres` | `Database` on PostgreSQL, `Listener`, TLS through rustls | PostgreSQL databases |
| `databases` | `sqlite` and `postgres` | a program that picks its database by location |
| `testing` | `testing::TestSchema`, `testing::admin`, `testing::Scratch`, `testing::layout`, `testing::rows` | tests on a PostgreSQL server or none |
| `guatiao` | guatiao's derives on `Settings` | settings read from a document |
| `records` | `records`: tables of typed records on a store over SQLite or PostgreSQL | records without SQL text |

## How it works

- **Transactions.** `Database::read` is one snapshot (`REPEATABLE READ READ ONLY` on PostgreSQL),
  `Database::write` reads what the last writer committed (`READ COMMITTED`; `IMMEDIATE` on SQLite),
  and `Database::read_lone` sends one statement with no transaction around it. A transaction is
  never retried for the caller.
- **Schemas.** A `Schema` holds the tables, indexes and views for each dialect. Opening makes what is
  missing under an advisory lock, so two openers at once make it once. A database that has everything
  is asked one question and no lock is taken, so a role without the right to create opens it, and an
  open waits for nobody.
- **Values.** `Value` is `Null`, `Int`, `Real`, `Text` or `Bytes`. PostgreSQL binds a parameter it
  infers as `BOOL`, `INT2`, `INT4`, `INT8`, `FLOAT8`, `TEXT`, `VARCHAR` or `BYTEA`; one it infers as
  `box`, `jsonb`, `timestamptz` or `float4` fails at bind time, so cast in the SQL (`$1::text::jsonb`,
  `$2::float8::real`) and read such a column back with `::text`.
- **Copies.** `Database::copy_to` copies a SQLite database to a new file while it is written to: whole, of
  one moment, its owner's alone on Unix. On PostgreSQL use `pg_dump`.
- **Settings.** `Settings` is plain data with defaults; `non_defaults()` lists what differs.
  `session_setting` is PostgreSQL's `SET` on each connection; SQLite's per-connection settings are
  `sqlite_pragma(name, value)`. `read_only(true)` opens a database that can only be read;
  a SQLite file whose folder cannot be written opens too when no changes wait in its log
  (`ErrorKind::LogWaiting` otherwise), and nobody may write to it meanwhile.
  `owner_only`, on by default, makes a new SQLite file its owner's alone on Unix; `Database::file_access`
  says who may reach the file, one that was there included.
- **Leases and claims.** `Leases` gives a name to one holder at a time and `Claims` hands ready rows
  to one worker at a time, both inside `Database::write` and on the database's clock; `Lease::next`
  is the rule, usable with no database. A claim's ready condition takes the claimer's own values as
  parameters (`claim_with`, from `$5`), and `Claims::holds` says whether a claim is still live.
- **Events.** `Database::listen` listens on a connection of its own, made again after a loss with an
  `Event::Reconnected`; `Transaction::notify` sends at commit. At most `listen_queue` events wait: past
  that the queue is dropped for one `Event::Lagged`, which, like `Reconnected`, means read your state
  again. SQLite answers `Unsupported`.
- **Records.** A `records::Table` takes its columns from a guatiao schema: a Rust type's own, or
  one known only at run time with rows as `guatiao::Value`. A scalar field is a column of its type,
  an instant is exact to the nanosecond as whole seconds and nanoseconds in two columns
  (`TimeSpec`), or the store's own `timestamptz` or microseconds (`Timestamp`), and a struct,
  list or map is one bytes column in guatiao's wire encoding, unless `flatten` makes a struct's
  fields columns of their own. A key may be an integer the database assigns in order, beside the record
  (`assigned_key`) or as its own field (`assigned_key_field`). A `Store` checks filters against
  the table before sending them, reads through typed queries (`Query`: set operations whose
  method chain is the precedence, `in_query` against a query the database reads, keyset cursors
  an index serves, `select` into tuples of Rust values, typed expressions, `group_by` with
  aggregates, and running sums over an order),
  stamps each write with a revision for `update_if`, sets columns from expressions over the row
  (`update_where`, `Expr::now()` the transaction's clock), counts (`increment`) and takes rows,
  holds every table a transaction writes in one statement first (`hold`, which a schema may
  require) so check-then-write is safe across connections, refuses a write once a newer build has
  migrated the database, enforces named unique constraints outside the key (a broken one is
  `Conflict` naming it, the transaction going on), keeps partial indexes, text indexes whose
  words answer alike on both stores (`matches`), bounds indexes of a box (`within`, `intersects`)
  and hash indexes, each declared on the table with no SQL and kept in step with every write, and
  runs a `RecordSchema`'s steps, which can take over or replace indexes made by hand; a `copy`
  step that cannot convert a row refuses the upgrade, naming the table and the field, and keeps
  every row. Several named schemas share one database, each with its own version, and
  `existing` adopts the tables of a database made without the store, so its steps can convert them.
  An open that made or checked a schema whole keeps a digest of it beside its version, and the next
  open of the same declarations reads the two in one statement and ends there, with no lock; what was
  changed by hand since is found by `Store::check`, which looks at every table and writes nothing.
  A store attaches further schemas
  and writes their tables and its own in one transaction, beside SQL of its own (`RecordTx::sql`);
  `retire` drops a schema's tables on purpose, refusing any that hold rows unless told.
- **Vectors.** `Table::vector` keeps a list of numbers of one length as 32-bit floats, the same bytes on
  both stores, and `RecordTx::nearest` answers the rows nearest a vector asked about by cosine distance,
  among those any filter keeps: exact, the same to the last bit on both stores, and with no extension of
  either. `nearest_as` answers named columns with the distance. Every row the filter keeps is read, so
  the time grows with them: 100,000 vectors of 512 numbers took 440 ms on SQLite and about 730 ms on
  PostgreSQL, and a tenth of them 33 and 70 ms, measured locally on two machines. The vector is in the
  row, so on SQLite another scan of the table passes over it (307 ms against 16 ms for the same rows): a
  table often read without its vectors keeps them in a table of their own, under the same key. SQLite
  reads the file again for each search with its default 2 MB cache: there, `sqlite_pragma("mmap_size", …)`
  over the file took the 440 ms to 30, and a `cache_size` of 1 GB to 54. Tables named and sized at run
  time share one Rust type, each with a schema of its own that `Store::attach` adds and `retire` drops.
- **Testing.** `tools/test-postgres.sh` starts a plaintext and a TLS-only PostgreSQL in containers;
  the tests that need one are ignored unless `COQUI_SQL_TEST_POSTGRES_URL` and
  `COQUI_SQL_TEST_POSTGRES_TLS_URL` name them, and fail when run without.
