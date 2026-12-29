# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

- Records: `Table::vector(column, Vector::new(length, Distance::Cosine))` keeps a list of numbers as a vector
  (`ColumnKind::Vector`): `f32`s in a column of bytes held to their length, the same on SQLite and PostgreSQL,
  with no extension. A write refuses a list of another length, a number that is not finite as an `f32` and a
  vector of zeros, naming the table, the key and the column. `Step::add_column` adds one and `Step::copy`
  makes one of a stored list or changes its length; a table kept at another length is `SchemaLacking`, naming
  both. A schema with no vector opens as before, its digest unchanged.
- Records: `RecordTx::nearest` answers the rows whose vector is nearest one asked about (`Nearest::to`, with
  any `Filter` and a required limit), each with its distance (`Near`), nearest first and ties in key order:
  exact, and the same bits on every store and platform. The rows are read one at a time and never held
  together. `RecordTx::nearest_as` answers named columns and the distance, decoding no vector.
- `testing::ColumnLayout::length`: how many numbers a vector column holds.
- `Settings::owner_only` and `DatabaseBuilder::owner_only`, on by default: a SQLite file the database
  makes is its owner's alone on Unix (mode `0600` from the call that makes it), and so are the `-wal`,
  `-shm` and `-journal` SQLite makes beside it, whatever the umask. Made by the superuser in another
  user's folder, the file is that user's. A link to nothing in the file's place is refused
  (`InvalidLocation`) where a file was made through it. A file that is there keeps its permissions, and
  `Database::file_access` tells them (`FileAccess`). On Windows a file takes its folder's access list, as
  before.
- `Database::copy_to(path)` copies a SQLite database to a new file while it is written to: whole, as one
  moment had it, its owner's alone on Unix, holding up no writer and ending however busy they are. There
  may be nothing at `path` (`Conflict`), and a copy that fails leaves nothing. PostgreSQL answers
  `Unsupported`: use `pg_dump`.
- `DatabaseBuilder::read_only` opens a SQLite file in WAL mode in a folder that cannot be written when there
  is no `-wal` beside it, or an empty one (SQLite refused it: "attempt to write a readonly database"). It is
  opened as immutable, so nobody may write to it meanwhile; a read it is seen to change under is `Contended`.
- `ErrorKind::LogWaiting`: the same file with a `-wal` that holds something is refused, saying that changes
  wait in the log, where SQLite said "unable to open database file". So is a file of 0 bytes beside such a
  log, in any folder: SQLite removed the log unread and showed an empty database.
- `ErrorKind::NoStore`: a records store opened read-only on a database with no table at all, a SQLite file of
  0 bytes included, says that there is no store yet. It was `SchemaLacking`, which a database that holds other
  tables still is.
- Records: `Store::open_schemas` and `Store::with_schemas` open a store on several schemas at once. The
  open asks one question for all of them (their versions and digests in one statement), and a check,
  `Store::check` or a read-only open, asks the bookkeeping once for all, so the round trips of an open
  or a check do not grow with the number of schemas.

- Records: `records::Claims`, claims on the rows of a record table: a holder and an end in two columns
  of the record (the end a `TimeSpec` or a `Timestamp`), taken, renewed, released and taken over
  through the layer that reads the rows, so a claim stamps the revision, moves the table's counter and
  obeys `require_hold`. `claim`, `claim_within` and `claim_keys` take up to a limit of the ready rows
  that are not live, in an order, in one statement, with their caps counted in it: `Cap::per` (at most
  `max` live claims for each value of a column; `group(column, max)` keeps one on every claim) and
  `Cap::total` (at most `max` among the rows a filter answers together, with `except` and
  `counting_lapsed`), which a short claim names through `Claimed::full` and `Claimed::left`. `renew` and
  `release` go by the holder; `take_over` and `release_lapsed` act on a lapsed claim only as the caller
  read it (its holder and its end), so two takers of one claim have one winner. `holds` and `live`
  read. A claim is 4 statements however many rows or caps, 3 when it takes nothing; a claim of one row, or
  under total caps only, walks the order's index and stops at its limit, and `Claims::explain` shows the
  database's plan for it. `update_held` writes a result only while the claimant still holds the row,
  in the one statement that checks it. `Claimed::left` and `Claimed::full` are filled only by
  `Claims::explaining`.
- Records: `records::Leases`, the `Lease::next` rule over a record table of the store (`acquire`,
  `renew`, which only keeps what the holder holds, `current` and `release`), on the database's
  clock, with a term to fence a stale holder: `Leases::fence` says whether a writer still holds the
  lease at the term it was given, locking that lease's row for share and not the table's counter.
- Records: a claim over a long queue reads about as many index entries as it takes rows. A `ready` with
  `Filter::in_list` conditions (a list of states, a list of lanes a claimer serves) is read as one
  ordered branch per combination of their values, each stopped at the limit, the best taken
  (`Claims::branch_limit`, default 16); `Table::index_ordered(columns, descending)` declares the index a
  branch reads in the claim's order and directions, and `Claims::lanes` answers the distinct values of a
  text column among the rows a claim could take by jumping from value to value in that index.
  A value named twice in a list is one branch (a list the database might read as one value, as `1` and
  `1.0` or two spellings of an instant, is not split); SQLite never gets more than its 500 terms of a
  compound SELECT, so more branches read as one query; `Claims::explain` says when a claim is not split and
  the log says so once, with the number needed. On PostgreSQL the lists of a claim are read as one join, planned once
  whatever their lengths, where a union of branches was planned branch by branch (128 values on a quiet machine:
  planning 16-18 ms down to 3 ms, empty claim 13-17 ms down to 3 ms; 500 values: 100 ms down to 7 ms).
- An open of a database that already is as declared asks one question, takes no lock and ends there,
  whatever the number of tables: a record store keeps a digest of each schema beside its version
  (`coqui_db_schema.digest`, a new column, filled by the first open of an existing store, which checks
  it whole), and a `Schema` reads its version, names, columns and seed counts in one statement. An
  opener with nothing to do no longer waits for, or times out behind, one that is making tables.
- `Store::check`, the whole check of every schema a store has opened or attached, on demand: an open
  that finds its digest does not look for what was changed by hand since. It names a counter of another
  version than its schema's too.
- A digest that cannot be kept (a role that may not write it, a table others are reading) is logged at
  `warn`, with what it costs and why: the open succeeds, and so does every later one, checking whole.
- The whole check of a record schema reads the catalog in the same few statements for any number of
  tables, and a read-only open that finds a declared unique under another name, or a declared object
  missing, says so as `SchemaLacking`.

- `DatabaseBuilder::read_only` and `Settings::read_only`: a database that can only be read. SQLite
  opens the file read-only (a file or directory that cannot be written is no obstacle, and the journal
  mode is left as it is); PostgreSQL sets `default_transaction_read_only`. A write is
  `PermissionDenied`, and a `records::Store` opened on it only checks its schema, answering
  `SchemaLacking` or `SchemaNewer` and making nothing.
- `Database::read_statement`, which runs one query that writes nothing and answers its column names
  with its rows (`Answer`), and `Database::compact` (`VACUUM`, and on SQLite emptying the log).
- SQLite errors: a file that is not a database or is damaged is `InvalidData`, `SQLITE_READONLY` is
  `PermissionDenied`; PostgreSQL's read-only transaction is `PermissionDenied`.
- Records: `Filter::contains` and `Filter::suffix` (text, case kept, literal); `Expr::count_values`,
  the count of rows where an expression is not empty; `Vec<Value>` as a row of `select`, one
  `Value` per column, for a query known only at run time; `Step::drop_index`, which drops an index
  an earlier version declared; and `replacing` on `add_index` and `add_unique`.

- Records (`records`): a `Table` of a Rust type deriving guatiao's `ToValue`, `FromValue` and
  `Schema`, or of a schema known at run time with rows as `guatiao::Value`, whose columns come
  from the schema (a nested field is one bytes column in guatiao's wire encoding), with key columns
  outside the record; a `Store` over SQLite or PostgreSQL
  with `insert`, `put`, `get`, `update_if` on a revision, `delete`, `find` and `count` through
  `Filter` and `Order`; a `RecordSchema` whose steps add tables, columns and indexes and copy rows
  through a converter, refusing a row it cannot convert. Several named schemas share a database,
  each with its own version; `existing` says where a database made without this crate starts, so
  its tables are adopted and stepped on; adopted tables are checked for type, nullability and
  collation. The revision the store keeps is the column `coqui_db_revision` (`REVISION`), so a
  record may have a field `revision`. `Store::write` runs its work again when the database fails
  it for contention. `Location` reads `files:PATH` (`Dialect::Files`), which a `Database` refuses.
- Record instants come in two column kinds, both reading and writing a guatiao `Timestamp` from
  0000 to 9999. `ColumnKind::TimeSpec`, the default, is POSIX's `timespec` on both stores: whole
  Unix seconds in the field's column and nanoseconds in `<column>_nsec` beside it (a CHECK holds
  them to one second), exact to the nanosecond, compared, ordered and indexed as the row of the
  two. `ColumnKind::Timestamp`, which `Table::native_timestamp` declares, is the store's own type
  to the microsecond: `timestamptz` on PostgreSQL, an `INTEGER` of microseconds with a range CHECK
  on SQLite; a finer instant is floored when written (`records::floor_microseconds`), and a finer
  filter value keeps its meaning against the floored values (`eq` matches none, `lt` is `<=` the
  floor, `gt` is `>` it). A filter or key takes an instant as a `Timestamp` (`Value` has
  `From<guatiao::Timestamp>`, its RFC 3339 text) or RFC 3339 text, and refuses a number; a key
  reads back as that text. `<column>_nsec` is reserved beside each instant column. A `TimeSpec`
  with one of its two columns empty is `InvalidData` naming the row. Inside a nested field an
  instant is kept whole. `RecordTx::now` answers the database's clock as a `Timestamp`, one
  instant per transaction.
- **Breaking** for a table made by commit ef9e4e5, which kept an instant as one 64-bit integer of
  nanoseconds since 1970, and by commit 9037993 and earlier, which kept Unix seconds as a double:
  opening it is `SchemaLacking`, naming each column, until a copy step from the table as now
  declared (`Step::copy(&table, "name", Ok)`) converts every row, nanoseconds exactly into a
  `TimeSpec` and floored into a `Timestamp`, seconds to their nearest microsecond into either. A
  copy also converts between the two kinds. On SQLite an `INTEGER` is adopted as a `Timestamp`
  only with the range CHECK the store gives one, so a table of nanoseconds is never read as
  microseconds.
- Records across schemas: `Store::attach` brings another named schema up to date on the store's
  database and lets one `Store::write` change its tables and the store's own atomically, each table
  kept with the one schema that owns it; `RecordTx::sql` runs SQL in the records' transaction, and
  `RecordTx::within` runs records in a `Database` transaction of the caller's; `Store::retire` drops
  a schema's tables, version and counters in one transaction, refusing tables that hold rows unless
  given `Retire::EvenWithRows`, and answers each table dropped with its rows (`Retired`);
  `RecordTx::delete_where` removes the rows a `Filter` answers, moving the table's revision once,
  and refuses a filter of no criteria, which `RecordTx::delete_all` is for; `Step::dropping` names
  what a copy may drop of the old table.
- Records with keys the database assigns: `Table::assigned_key` declares the whole key an integer
  the database assigns (an identity on PostgreSQL, AUTOINCREMENT on SQLite), and
  `RecordTx::insert_assigned` adds a row and answers its key (`Assigned`). Keys follow the order
  rows are added and are never reused, after a deleted row or a key given with `insert_at` or
  `put_at`, and a copy keeps them; `Column::is_assigned` says which column it is.
  `Table::assigned_key_field` makes an integer field of the record the assigned key, the field
  being the key column: `insert_assigned` takes the record with the field 0, `get` and `find` read
  the key back into it, and `insert`, `put`, `insert_at` and `put_at` keep a key the field gives. A
  copy step takes an assigned key across by position, between the record and beside it.
- `Table::flatten` keeps a nested struct field as a column per field (`<column>_<field>`), so
  filters, orders and indexes reach inside it; flattening one a store holds is a copy step.
- `Filter::in_select` answers the rows whose column is among the values an SQL query selects, its
  parameters numbered after the filter's own, so a set of any size never crosses as parameters.
  The text sits inside the store's own `IN (…)`, so it must read there as the store reads it: it
  is held to a plain subset of SQL that the store it runs on reads one way only (ASCII; `'…'`
  strings and `"…"` names, a doubled quote their only escape; `$n` parameters; no comments,
  backslash, dollar quotes, `;` or unbalanced parentheses; on SQLite no `?`, `:`, `@`, `#` or
  `[ ]`; on PostgreSQL `::`, `@@`, `@>` and `<@`), and anything else is `Usage`. `E'\''`, `U&'…'`
  and the like are refused by design: write `''`.
- Partial indexes, `Table::index_where(columns, &filter)`, and indexes and views declared in SQL
  beside a record schema's tables, `RecordSchemaBuilder::objects(Text)`: made where missing at each
  open, dropped by a copy that remakes a table under them and made again after it. A copy refuses
  a view over the old table the schema does not declare unless the step's `dropping` names it. The
  store keeps a digest of each (`coqui_db_objects`): an open that moves the version makes a changed
  one again, and a changed one at the same version, or a name the database holds that the schema did
  not make, is `SchemaLacking`; a view form a dialect lacks is `Usage` at `build`.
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
- `Error::row_key` gives the whole key of the stored row a refusal names (a row that does not
  read, a row a copy refuses), whose message shows a text or bytes key only by its length;
  neither `Display` nor `Debug` shows it.
- Records: `RecordTx::hold` takes, in one statement, the counter of every table a transaction will
  write, in name order, before it reads what it decides on, so check-then-write is safe across
  connections and writers that hold what they write never deadlock. `RecordSchemaBuilder::require_hold`
  makes a record write to the schema's tables without a prior `hold` `Usage`, as is a write to a
  table not held, a second `hold` and a `hold` after a write; `RecordTx::sql` is never refused.
  `AnyTable` names tables of several record types in one slice.
- Records: every counter carries its schema's version (`coqui_db_revisions.version`), which a
  migration sets before its first step with the counters locked, and every counter read checks in
  the same statement, with the schema's kept version when that is higher (a migration by an
  earlier build), so a store a newer build has migrated under is `SchemaNewer` at its next
  write, nothing written, including a writer that waited on the migration. A database kept by an
  earlier build gains the column at its next open, filled from each schema's kept version.
- Records: `RecordTx::update_where` sets columns from expressions on every row a filter answers;
  `increment` adds to an integer field, inserting the row when it is missing, and answers the value
  after; `take` removes rows and answers them in the order given; `counter` and `counter_of`
  answer a table's counter
  and the sum of several in one statement.
- Records: `Expr`, a value the database works out per row (a column, a value, a span, `Expr::now()`
  for the transaction's clock, `add`, `sub`, `coalesce`), sets columns in `update_where` and compares
  in a `Filter` (`Expr::eq` and the others). `Expr::now()` is the instant `RecordTx::now` answers,
  sent as parameters, so a column compared with it uses its index; a `TimeSpec` stays exact to the
  nanosecond.
- Records: `Table::unique` declares a UNIQUE constraint outside the key, and `Step::add_unique` makes
  it on an existing table, refusing rows that already collide (`InvalidData`, no value quoted). A
  write that breaks one is `Conflict` naming it (`Error::constraint`) and the transaction goes on (a
  savepoint on PostgreSQL, only for writes to a table that declares a unique). A unique of the same
  columns in the database is adopted, renamed when its name differs; a copy carries one.
- Records: `Query`, a typed read of one table (`columns`, `filter`, `order`, `limit`, `offset`,
  `distinct`) or a set operation of reads (`union`, `intersect`, `except`) whose method chain is
  its precedence on both stores; `RecordTx::select` reads each row into a tuple of `Cell`s (`i64`,
  `f64`, `bool`, `String`, `Vec<u8>`, `Timestamp`, `Value`, `Option` of one), `rows` reads whole
  rows, and `count_of` and `exists` answer how many and whether. Checked before anything is sent.
- Records: `Query::select` answers typed expressions in place of columns, each under its
  `Expr::named` name, which is refused when a store would take it for a column of the table or
  for another name, letter case aside; `Expr::mul`, `div` (`/ 0` is empty on both stores, and a quotient or a floor past 64 bits an error on both),
  `floor`, `least` and
  `byte_length` answer alike on SQLite and PostgreSQL.
- Records: `Query::group_by` and `having`, with the aggregates `Expr::count`, `count_distinct`,
  `min`, `max`, `avg` and `sum`, read in one statement on both stores; a group key may be an
  expression holding values. The minimum or maximum of an instant compares it to the nanosecond, an
  integer sum past 64 bits is an error on both stores (on SQLite also a partial sum past them), and a grouped order is tie-broken by the
  grouping. A grouped query is a side of a set operation, the query of `in_query` and paged by a
  cursor in `having`.
- Records: `Expr::running_sum`, the sum of a column over the rows before each one in an order
  tie-broken by the key, answered by `select` and filtered by `having`, so the newest rows within a
  budget are read, or the rest deleted through `in_query`, in one statement.
- Records: `Filter::in_query` and `tuple_in_query` compare columns with what a `Query` answers, in
  the same statement; negated, a plain query of one table is sent as `NOT EXISTS`. `Filter::not`
  answers every row its filter does not, rows with empty columns included; `Filter::not_null`.
- Records: keyset cursors, `Filter::past` and `at_or_past`, over an order of any directions: one
  row comparison an index serves when every column runs one way, an instant's two columns
  included, and exact for a `Timestamp` value finer than a microsecond.
- Records: `Order` sorts by expressions (`asc_by`, `desc_by`, `then_asc_by`, `then_desc_by`), places
  empty values (`empty_first`, `empty_last`), and turns around (`reversed`). `NULLS FIRST`/`LAST` is
  written only for a key that may be empty, so PostgreSQL reads an order of columns that may not be
  from a plain index.

- Records: text, bounds and hash indexes declared on a `Table` (`text_index`, `text_index_where`,
  `bounds_index`, `hash_index`), kept by the store with no SQL: made with the table, by
  `Step::add_text_index`, `add_bounds_index` and `add_hash_index`, at adoption, and after a copy;
  dropped by `retire`. `Filter::matches` finds `Words` (`any`, `all`, `phrase`, split by the one
  rule `Words::split`) through a text index; `Filter::within` and `intersects` compare an `Area`
  with a bounds index's box, edges included. SQLite keeps FTS5 and R*Tree tables beside the table
  (through a mapping table when the key is not one integer) in step by triggers, a key changed by
  SQL included; PostgreSQL keeps a
  GIN, GiST or hash index. `TextSearch::Words` answers alike on both stores. `replacing` lets such a
  step take over an identical PostgreSQL index (renamed, its OID kept) or drop what it replaces:
  an index, an FTS5 or R*Tree table, a view, a trigger, a generated column.
- `Database::listens` says whether `listen` and `notify` work on the database (PostgreSQL), without
  naming its dialect; `records::Store::listens` and `Store::listen` say and do the same for a
  store, and `RecordTx::notify` sends a notification from a record transaction: delivered once at
  commit, never after a rollback, and only by the run that commits when `Store::write` runs its
  work again after `Contended`. It is no record write: `require_hold` never refuses it.
- Locations without a scheme: `Location::file(path)` is this build's one-file database (SQLite),
  `Location::memory()` a database in memory of its own, shared by the handles open at it at once
  and gone with the last, `Location::file_path` the file or `files:` directory a location names,
  and `Location::relative_to(base)` a relative file joined to a folder. Each reads back through
  `parse` from its text. The `databases` feature enables every database this release supports
  (`sqlite` and `postgres`), so a program picks one by its location at run time.
- Records: `RecordSchemaBuilder::oldest(v)`, the oldest version a schema brings a store up from: a
  store kept below `v` is refused (`Unsupported`, naming both versions) before any step runs.
- Test support (`testing`) with no backend named: `Scratch::new(variable, alone)` is a schema of its
  own on the server an environment variable names, else a database in memory or a file in a
  temporary folder (`Alone`), removed when dropped; `rows(db, table, columns)` answers a table's
  rows in key order; and with `records`, `layout(db)` answers each table's columns (name, kind,
  nullable), key and indexes (kind and columns), its own tables left out, equal for a store
  brought up by steps and one made fresh.

### Changed

- `guatiao` (feature `guatiao`, so `records`) at 60dded53 and `coqui-builder` at c51fa944: the wire encoding, the derives and the schema documents give the same bytes as before (`tests/guatiao_bytes.rs` holds what the earlier pin wrote and reads it back), so no stored value, digest or statement changes, and no API of this crate changes.

- PostgreSQL: a connection costs one round trip in place of two: `statement_timeout`, `lock_timeout` and
  `idle_in_transaction_timeout` travel with its startup as `options`, no `SET` after it. A server that
  refuses startup options (PgBouncer's `unsupported startup parameter`) is asked again without, the
  timeouts then sent with `SET`, and every later connection starts that way. A pooler that ignores the
  option leaves the timeouts unset: set them on the role or in the location's `options`.

- PostgreSQL: a transaction's `START TRANSACTION` travels with its first statement, one round trip for
  both, and a transaction that runs no statement sends nothing. A connection the server closed before
  the transaction began is replaced by that first statement, which is sent again with the begin, once.
- PostgreSQL: a statement with parameters is one round trip, in a transaction and alone, in place of
  two (it was prepared, then run): the statement goes out unprepared, the server infers each
  parameter's type from the SQL as before, and reads the value's text for it. A `box`, `jsonb`,
  `timestamptz`, `float4`, `uuid` or `numeric` parameter now takes its text with no cast (it was
  refused at bind), and a value the inferred type cannot read, such as an integer past `int2`, is the
  server's refusal in place of the client's. `read_statement` takes two round trips only when its query
  answers no row, to learn the column names.

- `guatiao` (feature `guatiao`, so `records`) at db837c57; the kinds' own changes (a kind that grew, the wire compared at the handshake) touch no API of this crate.
- Records: a `copy` drops, with its old table, everything the old table's declaration makes (every
  index and partial index, unique, text, bounds and hash index), found under the name the store
  gives it, never read from the database, so a copy that changes a table's indexes needs no
  `dropping`. An index the old table declared that the new one lacks refused the copy unless the
  step named it, which meant reading the catalog for its name. What was made outside the store is
  still refused unless `dropping` names it.
- Records (performance): a typed query whose filter keeps every row is sent with no `WHERE`, in a
  read of its own and inside `in_query` alike, and a grouped query or one with running sums and no
  `having` has no `WHERE` around its groups or sums. Each was sent `WHERE 1 = 1`, which kept
  SQLite from reading `c IN (SELECT k FROM t)` from t's index on `k`: it read the whole subquery
  into a list first, every time the statement ran.
- Records (performance): a compound query on the left of another set operation is written in
  place, with no derived table, on SQLite always and on PostgreSQL unless it is a `UNION` or
  `EXCEPT` under an `INTERSECT`, so `a.intersect(b).except(c)` is `a INTERSECT b EXCEPT c` on both.
  It was a derived table whenever the two operations differed, which SQLite sorted again before
  merging it. A side that is ordered, limited or offset, and a compound right side, are still
  derived tables, and the method chain is still the precedence on both stores.
- Records (performance): a grouped query ordered by its grouping names alone, as one with no order
  is, sorts its groups by that order where it makes them, as well as its answer, so SQLite sorts
  the rows once, for the `GROUP BY`, and reads the groups in order; it sorted the groups a second
  time.
- Records (performance): on PostgreSQL `Filter::within` narrows by `&&` as `intersects` does, and
  both check that a box is upright as `LEAST(x0, x1) <> x1 OR x0 = x1`. PostgreSQL prices `<@` at
  0.1% of the rows and `x0 <= x1` at a third, whatever the area, so an area holding all 10,000 rows
  was estimated at one and a query joining it planned a nested loop; it is now estimated as the
  narrowing alone is (0.5%). The answers are the same.

### Deprecated

- `Filter::in_select`: `Filter::in_query` takes a typed `Query` and needs no SQL.
- `RecordSchemaBuilder::objects`: declare `Table::text_index`, `bounds_index` or `hash_index`, and
  take an object made by it over with `Step::replacing`.

### Fixed

- Location redaction (`Location` `Display`, `Debug`, `redacted`, `location::redact`) showed any password a
  parameter spelled otherwise than `password` carried (`sslpassword`, `%70assword`, `passfile`, `options`).
  It now shows only what is known to be harmless: the values of a short list of parameters (`sslmode`,
  `application_name`, `connect_timeout`, `host`, `port`, `dbname`, ...), compared on the decoded name;
  every other value, a fragment, and a user info the URL cannot tell from its path are `***`. A refused
  `sslmode` no longer quotes its value.
- Records: an index (`index`, `index_where`) or a unique constraint may name `REVISION`, alone or
  with other columns, so a page ordered by revision past a cursor reads the index on both stores
  instead of scanning and sorting the table. It is made with the table, by `Step::add_index`, at
  adoption once the revision column is added, and carried by a `copy`. Naming it was refused as a
  column the table lacks.

- Records: a negated `in_query` of a compound query whose side may answer an empty value is refused
  naming that side's column; it named the first side's. `Order::reversed` twice is equal to the
  order (`==`), as an explicit placement that is the default for its direction is none.

- Records: a copy reads a double of Unix seconds to its nearest microsecond exactly, from the
  double's mantissa and exponent, a tie going to the even microsecond as PostgreSQL's
  `to_timestamp` rounds one. Within about 8192 s of 1970 a double a hair from half a microsecond
  could land a microsecond off, and a tie went up.

- Records: a real number in a timestamp column is read as Unix seconds only by a copy converting a
  table of an older layout; on any other read it is `InvalidData`, naming the table, the row's key,
  the column and the number. It read as seconds everywhere, so a SQLite table that is not STRICT,
  where SQL can write a real into an INTEGER column and keeps a whole one as an integer, mixed
  seconds with nanoseconds. On SQLite a table holding a timestamp column must be STRICT: an
  adopted one that is not is `SchemaLacking` until a copy into its own name remakes it.

- Records: a copy that refuses a row names the row's key, and a timestamp it cannot convert names
  the value; a stored row that does not read names its key. An integer key is shown; a text or
  bytes key, which may be a secret, is shown only by its length.

- `Transaction::now` and `records::RecordTx::now` are one instant per transaction: the clock as
  the first call in the transaction reads it, on both databases (`clock_timestamp()` on
  PostgreSQL, `unixepoch` on SQLite), so a call after a wait for a lock reads the time after the
  wait, never the transaction's start. Each call read the clock again, so two calls 20 ms apart
  differed. Leases and claims are judged and written at that instant, and a `ttl` counts from it.
  `Dialect::now_expr` is the instant of the statement holding it on both databases
  (`statement_timestamp()` on PostgreSQL).

- Records: a copy into a table whose assigned key is a field of the record refuses a row keyed 0
  (`InvalidData`, every row kept), which marks a record the database has not given its key; it
  wrote the row with its field 0, which `put` and `insert_at` then refused.

- Records: `retire` refuses while a table outside the schema has a foreign key to one of its
  tables, on SQLite as on PostgreSQL; SQLite with foreign keys on deleted the rows that referred to
  it.

- Records: `delete` and `delete_where` take the table's counter before its rows, as every write
  does, so a removal and a write of one table no longer deadlock on PostgreSQL.

- A write in which a statement failed answers that failure, rolled back, even when its work let the
  failure go and returned `Ok`: PostgreSQL answered `Ok` and committed nothing, and SQLite committed
  the rest. `records::Store::write` runs its work again for a `Contended` statement the work let go.

- Records: table names compare without letter case in every check of ownership, step, copy and
  `retire`, on both databases, and a declared name or a copy's source that differs only by case
  from a table in the database is refused; on SQLite a schema could take another's table by
  spelling it in other case, then `retire` or a copy dropped it.

- A record table's `coqui_db_revision` defaults to 0 whether the table was made, copied or adopted
  (a made or copied one had no default), and a table a copy remade on PostgreSQL has its primary key
  named `<table>_pkey`, as a table made fresh, where it kept the name of the table it was made as.
- A copy step refuses to drop an index, UNIQUE constraint or generated column of the old table that
  the new table does not declare, naming each, where it dropped them; an index the new table
  declares on the same columns is made again.
- A step that changes a table another record schema owns, a copy from it included, is refused; a
  copy could drop another schema's table. A copy into another name removes the old table's counter.

- A schema check read the options of an FTS5 table written with spaces (`tokenize = '...'`) as
  columns and refused the database as lacking them. A quoted column name with spaces and a constraint
  written `CHECK(...)` without a space are read right too.
