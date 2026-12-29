// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Records on SQLite and PostgreSQL: what each column kind is called, and bringing a database
//! up to a record schema.

use alloc::collections::{BTreeMap, BTreeSet};
use core::fmt::Write as _;

use super::copy;
use super::current;
use super::derived;
use super::held::{Columns, Held, HeldUnique, Names, StoredColumn};
pub(super) use super::held::{columns, columns_of, held_uniques};
use super::instant::MICROS;
pub(crate) use super::render::{REVISIONS, VERSION_TABLE, quote, written};
use super::render::{key_columns, part_place};
use super::row;
use super::schema::{RecordSchema, Step, StepKind};
use super::table::{
    Column, ColumnKind, Def, Index, REVISION, is_instant, nanoseconds_column, sql_columns,
};
use super::vector::{NUMBER, Vector};
use crate::database::Database;
use crate::dialect::Dialect;
use crate::error::{Error, ErrorKind, Result};
use crate::lex::{Brackets, Skipped, skip};
use crate::schema::parse::Made;
use crate::transaction::{Scanned, Transaction};
use crate::value::{Row, Value};
/// The table holding a digest of each index and view a record schema declared, by its name.
pub(crate) const OBJECTS: &str = "coqui_db_objects";

/// What the record layer asks of a transaction, so a record transaction holds any.
pub(crate) trait Sql {
    fn dialect(&self) -> Dialect;
    fn execute(&mut self, sql: &str, params: &[Value]) -> Result<u64>;
    fn query(&mut self, sql: &str, params: &[Value]) -> Result<Vec<Row>>;
    /// Runs a query and gives `visit` each row as it is read: see [`Transaction::scan`].
    fn scan(
        &mut self,
        sql: &str,
        params: &[Value],
        visit: &mut dyn FnMut(&dyn Scanned) -> Result<()>,
    ) -> Result<Result<()>>;
    /// The database's clock, in nanoseconds since 1970-01-01T00:00:00Z.
    fn now(&mut self) -> Result<i64>;
    fn require_write(&self, reason: &str) -> Result<()>;
    /// Runs `work` on the transaction underneath, when there is one.
    fn transaction(&mut self, work: &mut dyn FnMut(&mut Transaction<'_>));
    /// Runs statements that take no parameters.
    fn batch(&mut self, sql: &str) -> Result<()>;
    /// Whether no statement of the transaction has failed.
    fn clean(&self) -> bool;
    /// Forgets the failed statement the database undid alone, when the transaction was `clean`
    /// before it.
    fn undone(&mut self, clean: bool);
}

impl Sql for Transaction<'_> {
    fn dialect(&self) -> Dialect {
        Transaction::dialect(self)
    }
    fn execute(&mut self, sql: &str, params: &[Value]) -> Result<u64> {
        Transaction::execute(self, sql, params)
    }
    fn query(&mut self, sql: &str, params: &[Value]) -> Result<Vec<Row>> {
        Transaction::query(self, sql, params)
    }
    fn scan(
        &mut self,
        sql: &str,
        params: &[Value],
        visit: &mut dyn FnMut(&dyn Scanned) -> Result<()>,
    ) -> Result<Result<()>> {
        Transaction::scan(self, sql, params, visit)
    }
    fn now(&mut self) -> Result<i64> {
        Transaction::clock(self)
    }
    fn require_write(&self, reason: &str) -> Result<()> {
        Transaction::require_write(self, reason)
    }
    fn transaction(&mut self, work: &mut dyn FnMut(&mut Transaction<'_>)) {
        work(self);
    }
    fn batch(&mut self, sql: &str) -> Result<()> {
        Transaction::batch(self, sql)
    }
    fn clean(&self) -> bool {
        self.failed_kind().is_none()
    }
    fn undone(&mut self, clean: bool) {
        Transaction::undone(self, clean);
    }
}

/// What `dialect` calls a column of `kind`. PostgreSQL text compares by its bytes (`"C"`), as
/// SQLite's does, so a filter and an order answer the same on both.
pub(super) fn sql_type(kind: ColumnKind, dialect: Dialect) -> &'static str {
    let postgres = dialect == Dialect::Postgres;
    match kind {
        ColumnKind::Int if postgres => "BIGINT",
        ColumnKind::Bool if postgres => "BOOLEAN",
        ColumnKind::Int | ColumnKind::Bool => "INTEGER",
        ColumnKind::TimeSpec if postgres => "BIGINT",
        ColumnKind::Timestamp if postgres => "TIMESTAMPTZ",
        ColumnKind::TimeSpec | ColumnKind::Timestamp => "INTEGER",
        ColumnKind::Real if postgres => "DOUBLE PRECISION",
        ColumnKind::Real => "REAL",
        ColumnKind::Text if postgres => "TEXT COLLATE \"C\"",
        ColumnKind::Text => "TEXT",
        ColumnKind::Bytes | ColumnKind::Nested | ColumnKind::Vector if postgres => "BYTEA",
        ColumnKind::Bytes | ColumnKind::Nested | ColumnKind::Vector => "BLOB",
    }
}

fn int_type(dialect: Dialect) -> &'static str {
    if dialect == Dialect::Postgres {
        "BIGINT"
    } else {
        "INTEGER"
    }
}

/// A name of at most 25 bytes for something this crate makes on `parts`, the same every run:
/// FNV-1a over the parts.
pub(super) fn made_name(prefix: &str, parts: &[&str]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for byte in part.bytes().chain([0]) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    format!("{prefix}{hash:016x}")
}

/// The name of `index` of `def`. A partial index's name holds its rows' condition, as SQLite
/// writes it, so a changed condition is another index.
pub(super) fn index_name(def: &Def, index: &Index) -> String {
    let mut parts = vec![def.name.as_str()];
    parts.extend(index.columns.iter().map(String::as_str));
    let only = index
        .only
        .as_ref()
        .map(|only| written(def, only, Dialect::Sqlite));
    if let Some(only) = &only {
        parts.extend(["where", only]);
    }
    made_name("coqui_ix_", &parts)
}

/// `CHECK (…)` holding the `TimeSpec` nanoseconds column `name` to the nanoseconds of one
/// second.
fn nanoseconds_check(name: &str) -> String {
    format!("CHECK ({0} >= 0 AND {0} < 1000000000)", quote(name))
}

/// `CHECK (…)` holding the SQLite `Timestamp` column `name` to the microseconds of the instants
/// it keeps. SQLite types it as it typed an earlier layout's nanoseconds, so this is also what
/// tells the two apart when a store opens.
fn micros_check(name: &str) -> String {
    format!(
        "CHECK ({} BETWEEN {} AND {})",
        quote(name),
        MICROS.0,
        MICROS.1
    )
}

/// `CHECK (…)` holding the vector column `name` to the bytes of `vector`. It is also what tells
/// a vector's column from any other of bytes, and its length, when a store opens.
fn length_check(name: &str, vector: Vector, dialect: Dialect) -> String {
    let start = match dialect {
        Dialect::Postgres => format!("CHECK (octet_length({}) = ", quote(name)),
        _ => length_check_start(name),
    };
    format!("{start}{})", vector.bytes())
}

/// How SQLite's statement of a table starts the CHECK of the length of the vector column `name`.
pub(super) fn length_check_start(name: &str) -> String {
    format!("CHECK (length({}) = ", quote(name))
}

/// The type of SQL column `part` (0 the column's own, 1 a `TimeSpec`'s nanoseconds) of `column`.
pub(super) fn part_type(column: &Column, part: usize, dialect: Dialect) -> &'static str {
    if part == 1 {
        "INTEGER"
    } else {
        sql_type(column.kind(), dialect)
    }
}

/// The CHECK of SQL column `part` of `column`, with a space before it, if it has one.
fn part_check(column: &Column, part: usize, dialect: Dialect) -> String {
    match (column.kind(), part) {
        (ColumnKind::TimeSpec, 1) => {
            format!(" {}", nanoseconds_check(&nanoseconds_column(column.name())))
        }
        (ColumnKind::Timestamp, _) if dialect == Dialect::Sqlite => {
            format!(" {}", micros_check(column.name()))
        }
        _ => column.vector().map_or_else(String::new, |vector| {
            format!(" {}", length_check(column.name(), vector, dialect))
        }),
    }
}

pub(super) fn create_table(def: &Def, name: &str, dialect: Dialect) -> String {
    let mut sql = format!("CREATE TABLE {} (", quote(name));
    let assigned = def.assigned();
    for (index, column) in def.columns.iter().enumerate() {
        let assigned_here = assigned == Some(index);
        // SQLite's AUTOINCREMENT is a clause of the column, which is then the whole key.
        let constraint = match (assigned_here, dialect) {
            (true, Dialect::Postgres) => " GENERATED BY DEFAULT AS IDENTITY NOT NULL",
            (true, _) => " PRIMARY KEY AUTOINCREMENT",
            (false, _) if column.is_nullable() => "",
            (false, _) => " NOT NULL",
        };
        for (part, part_name) in sql_columns(column).iter().enumerate() {
            let _ = write!(
                sql,
                "{} {}{constraint}{}, ",
                quote(part_name),
                part_type(column, part, dialect),
                part_check(column, part, dialect),
            );
        }
    }
    if assigned.is_some() && dialect == Dialect::Sqlite {
        let _ = write!(
            sql,
            "{} INTEGER NOT NULL DEFAULT 0) STRICT",
            quote(REVISION)
        );
        return sql;
    }
    let key = key_columns(def);
    // The default is the revision of a row written by SQL that leaves the column out, as an
    // adopted table's rows are: one state for every table, however it was made.
    let _ = write!(
        sql,
        "{} {} NOT NULL DEFAULT 0, PRIMARY KEY ({}))",
        quote(REVISION),
        int_type(dialect),
        key.join(", ")
    );
    if dialect == Dialect::Sqlite {
        sql.push_str(" STRICT");
    }
    sql
}

pub(super) fn create_indexes(
    tx: &mut Transaction<'_>,
    def: &Def,
    present: &BTreeSet<String>,
) -> Result<()> {
    for index in &def.indexes {
        create_index(tx, def, index, present)?;
    }
    Ok(())
}

/// The statement that makes `index` of `def`.
pub(super) fn index_statement(def: &Def, index: &Index, dialect: Dialect) -> String {
    let columns: Vec<String> = index
        .columns
        .iter()
        .flat_map(|column| {
            let down = index.descending.contains(column);
            def.stored_columns(core::slice::from_ref(column))
                .into_iter()
                .map(move |name| {
                    if down {
                        format!("{} DESC", quote(&name))
                    } else {
                        quote(&name)
                    }
                })
        })
        .collect();
    let only = index.only.as_ref().map_or_else(String::new, |only| {
        format!(" WHERE {}", written(def, only, dialect))
    });
    format!(
        "CREATE INDEX IF NOT EXISTS {} ON {} ({}){only}",
        quote(&index_name(def, index)),
        quote(&def.name),
        columns.join(", ")
    )
}

/// Makes `index` of `def` unless its name is among those `present`.
fn create_index(
    tx: &mut Transaction<'_>,
    def: &Def,
    index: &Index,
    present: &BTreeSet<String>,
) -> Result<()> {
    if present.contains(&index_name(def, index)) {
        return Ok(());
    }
    tx.batch(&index_statement(def, index, tx.dialect()))
}

/// Runs `statement`, whose parameters are all given, on `tx`: what a step runs. Answers its rows
/// and its count of rows changed.
pub(super) fn run_given(
    tx: &mut Transaction<'_>,
    statement: &super::plan::Statement,
) -> Result<(Vec<Row>, u64)> {
    let values = statement.values()?;
    if statement.rows {
        let rows = tx.query(&statement.sql, &values)?;
        let count = u64::try_from(rows.len()).unwrap_or(u64::MAX);
        Ok((rows, count))
    } else {
        Ok((Vec::new(), tx.execute(&statement.sql, &values)?))
    }
}

/// The last key the sequence of `column` of `table` assigned or was moved past, if any.
pub(super) fn last_assigned(tx: &mut Transaction<'_>, table: &str, column: &str) -> Result<i64> {
    let found = match tx.dialect() {
        Dialect::Postgres => tx.query_opt(
            "SELECT pg_sequence_last_value(pg_get_serial_sequence($1, $2)::regclass)",
            &[Value::from(quote(table)), Value::from(column)],
        )?,
        _ => {
            if !names(tx, &Catalog::Tables)?.contains("sqlite_sequence") {
                return Ok(0);
            }
            tx.query_opt(
                "SELECT seq FROM sqlite_sequence WHERE name = $1 COLLATE NOCASE",
                &[Value::from(table)],
            )?
        }
    };
    Ok(found
        .map(|row| row.opt_int(0))
        .transpose()?
        .flatten()
        .unwrap_or(0))
}

/// Brings `database` up to `schema`: a database the schema has never opened is made as the
/// schema declares, or adopted at the version [`existing`](super::RecordSchemaBuilder::existing)
/// names; an older one runs the steps above its version; and either is refused when it does not
/// hold what the schema declares. One write transaction: a refused step leaves the database as
/// it was.
///
/// A writer that read a table, and has not yet taken its counter, can wait on this migration
/// while it waits on the writer: the database fails one of the two as `Contended`, and the
/// migration runs again, at most 4 runs in all.
pub(crate) fn migrate(database: &Database, schema: &RecordSchema) -> Result<()> {
    let mut attempt = 1;
    loop {
        match database.write(|tx| Migration { tx, schema }.run()) {
            Err(error) if error.kind() == ErrorKind::Contended && attempt < 4 => attempt += 1,
            done => return done,
        }
    }
}

/// Brings `database` up to `schema`: see [`bring_up_all`].
pub(crate) fn bring_up(database: &Database, schema: &RecordSchema) -> Result<()> {
    bring_up_all(database, &[schema])
}

/// Brings `database` up to every one of `schemas`. Those that already are, as the build that last
/// checked each whole said, are asked about in one question for all of them and no more;
/// the others are [`migrate`]d in turn, or [`check`]ed together when the database was opened
/// read-only.
pub(crate) fn bring_up_all(database: &Database, schemas: &[&RecordSchema]) -> Result<()> {
    let current = current::are_current(database, schemas)?;
    let behind: Vec<&RecordSchema> = schemas
        .iter()
        .zip(current)
        .filter_map(|(schema, current)| (!current).then_some(*schema))
        .collect();
    if behind.is_empty() {
        return Ok(());
    }
    if database.settings().read_only {
        let owned: Vec<RecordSchema> = behind.iter().map(|schema| (*schema).clone()).collect();
        check(database, &owned, Counters::Owned)
    } else {
        behind
            .into_iter()
            .try_for_each(|schema| migrate(database, schema))
    }
}

/// What a check asks of the tables' counters.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Counters {
    /// That each is the schema's: all that reading the tables needs.
    Owned,
    /// That each is of the schema's version too, by which the writers of its table are judged.
    AtVersion,
}

/// Checks everything `schemas` declare against the database, in one read transaction and with no
/// lock: what a read-only open does in place of [`migrate`], and [`Store::check`] on demand. It
/// makes and changes nothing, and answers `SchemaLacking` for whatever a writer would have to
/// make or step, `SchemaNewer` for records of a newer version, and what [`check_present`] finds
/// otherwise; an open of a database with no table at all is `NoStore`.
///
/// [`Store::check`]: super::Store::check
pub(crate) fn check(database: &Database, schemas: &[RecordSchema], asked: Counters) -> Result<()> {
    database.read(|tx| {
        let names = Names::read(tx)?;
        if asked == Counters::Owned && names.tables.is_empty() {
            return Err(Error::new(
                ErrorKind::NoStore,
                "there is no store here yet: the database holds no table, and a read-only open \
                 makes none",
            ));
        }
        let mut tables: Vec<&str> = schemas.iter().flat_map(RecordSchema::tables).collect();
        tables.push(REVISIONS);
        let held = Held::read(tx, names, &tables)?;
        let bookkeeping = held.names.tables.has(VERSION_TABLE) && held.names.tables.has(REVISIONS);
        // A database an earlier build kept may have no versions there.
        let versioned = held
            .columns(REVISIONS)
            .is_some_and(|columns| columns.contains_key("version"));
        let counted = asked == Counters::AtVersion && versioned;
        // What every schema needs of the bookkeeping, asked once for all of them.
        let known = if bookkeeping {
            Known::read(tx, schemas, &held.names, counted)?
        } else {
            Known::default()
        };
        for schema in schemas {
            check_schema(tx, schema, &held, bookkeeping, &known)?;
            if counted {
                check_counters(schema, &known.faults)?;
            }
        }
        Ok(())
    })
}

/// What a check asks the bookkeeping tables for, in one statement whatever the number of
/// schemas.
#[derive(Default)]
struct Known {
    /// Each schema's stored version, by name.
    versions: BTreeMap<String, i64>,
    /// Each counter: table, owner.
    counters: Vec<(String, String)>,
    /// Each counter that carries a version other than its schema's: owner, table, version.
    faults: Vec<(String, String, i64)>,
    /// The digest of each object each schema made, by the schema's name.
    objects: BTreeMap<String, BTreeMap<String, String>>,
}

impl Known {
    fn read(
        tx: &mut Transaction<'_>,
        schemas: &[RecordSchema],
        names: &Names,
        counted: bool,
    ) -> Result<Self> {
        let mut known = Self::default();
        let named: Vec<Value> = schemas
            .iter()
            .map(|schema| Value::from(schema.name.as_str()))
            .collect();
        let list = (1..=named.len())
            .map(|at| format!("${at}"))
            .collect::<Vec<_>>()
            .join(", ");
        // One statement, rows told apart by their first column: kind, then three texts and a
        // number.
        let version = if counted {
            "version"
        } else {
            "CAST(NULL AS BIGINT)"
        };
        let mut sql = format!(
            "SELECT 'v', name, CAST(NULL AS TEXT), CAST(NULL AS TEXT), version FROM \
             {VERSION_TABLE} WHERE name IN ({list}) \
             UNION ALL SELECT 'c', tbl, owner, CAST(NULL AS TEXT), {version} FROM {REVISIONS}"
        );
        if names.tables.has(OBJECTS) {
            sql.push_str(&format!(
                " UNION ALL SELECT 'o', schema_name, name, digest, CAST(NULL AS BIGINT) FROM \
                 {OBJECTS} WHERE schema_name IN ({list})"
            ));
        }
        for row in tx.query_once(&sql, &named)? {
            match row.text(0)?.as_str() {
                "v" => {
                    known.versions.insert(row.text(1)?, row.int(4)?);
                }
                "c" => {
                    let (table, owner) = (row.text(1)?, row.text(2)?);
                    // A counter that carries none is no fault: the version kept of the schema
                    // stands for it.
                    if let Some(carried) = row.opt_int(4)? {
                        known.faults.push((owner.clone(), table.clone(), carried));
                    }
                    known.counters.push((table, owner));
                }
                _ => {
                    known
                        .objects
                        .entry(row.text(1)?)
                        .or_default()
                        .insert(row.text(2)?, row.text(3)?);
                }
            }
        }
        known.faults.retain(|(owner, _, carried)| {
            schemas
                .iter()
                .any(|schema| schema.name == *owner && schema.version != *carried)
        });
        known.faults.sort();
        Ok(known)
    }
}

/// Refuses a counter of the schema that carries another version than its own, which an open that
/// looks would set.
fn check_counters(schema: &RecordSchema, faults: &[(String, String, i64)]) -> Result<()> {
    let faults = faults
        .iter()
        .filter(|(owner, ..)| *owner == schema.name)
        .map(|(_, table, version)| format!("the counter of table {table} is of version {version}"))
        .collect::<Vec<_>>();
    if faults.is_empty() {
        return Ok(());
    }
    Err(Error::new(
        ErrorKind::SchemaLacking,
        format!(
            "the records of schema {} are at version {}, and not every counter is: {}; one of a \
             later version refuses the table's writers, and an open that checks the schema whole \
             sets each",
            schema.name,
            schema.version,
            faults.join("; ")
        ),
    ))
}

/// Checks `schema` against what the database holds of it, as [`check`] does: `bookkeeping` says
/// whether it holds the tables that keep the versions and the `counters`.
fn check_schema(
    tx: &mut Transaction<'_>,
    schema: &RecordSchema,
    held: &Held,
    bookkeeping: bool,
    known: &Known,
) -> Result<()> {
    let lacking = |what: String| {
        Error::new(
            ErrorKind::SchemaLacking,
            format!(
                "the records of schema {} are not as version {} declares them, and a check \
                     or a read-only open makes and changes nothing: {what}",
                schema.name, schema.version
            ),
        )
    };
    if !bookkeeping {
        return Err(lacking("the database holds no record schema".to_owned()));
    }
    let Some(stored) = known.versions.get(&schema.name).copied() else {
        return Err(lacking("the schema has never been opened here".to_owned()));
    };
    if stored > schema.version {
        return Err(newer(schema, stored));
    }
    if stored < schema.version {
        return Err(lacking(format!(
            "they are at version {stored}, and a writer has to run the steps above it"
        )));
    }
    for def in &schema.tables {
        if owner_among(&known.counters, &def.name) != Some(schema.name.as_str()) {
            return Err(lacking(format!(
                "table {} has no counter of this schema",
                def.name
            )));
        }
    }
    check_present(schema, tx.dialect(), held)?;
    let statements = schema.objects.of(tx.dialect());
    if statements.is_empty() {
        return Ok(());
    }
    let made = known.objects.get(&schema.name).cloned().unwrap_or_default();
    let faults: Vec<String> = statements
        .iter()
        .filter_map(|statement| {
            let name = &statement.creates;
            match object_spelled(&held.names, name) {
                None => Some(format!("{name}, which the database lacks")),
                Some(_) => match object_made(&made, name, &statement_digest(&statement.text)) {
                    ObjectMade::AsDeclared => None,
                    ObjectMade::Otherwise => Some(object_changed(name)),
                    ObjectMade::Elsewhere => Some(object_foreign(name)),
                },
            }
        })
        .collect();
    refuse_objects(schema, &faults)
}

/// The refusal of records kept at version `stored`, above the one `schema` knows.
pub(super) fn newer(schema: &RecordSchema, stored: i64) -> Error {
    Error::new(
        ErrorKind::SchemaNewer,
        format!(
            "the records of schema {} are at version {stored}; this build knows versions up to {}",
            schema.name, schema.version
        ),
    )
}

struct Migration<'a, 't> {
    tx: &'a mut Transaction<'t>,
    schema: &'a RecordSchema,
}

/// Takes the lock openers that make or change the tables of record schemas take turns on, to the
/// end of the transaction: on SQLite the write transaction is it.
pub(super) fn lock(tx: &mut Transaction<'_>) -> Result<()> {
    if tx.dialect() == Dialect::Postgres {
        tx.query_once(
            "SELECT pg_advisory_xact_lock(hashtext('coqui_db_schema'), \
             hashtext(current_schema())) IS NULL",
            &[],
        )?;
    }
    Ok(())
}

/// Names a catalog holds, in lower case.
pub(super) enum Catalog {
    Tables,
    Indexes,
    /// PostgreSQL's sequences; SQLite has none.
    Sequences,
}

impl Migration<'_, '_> {
    fn run(self) -> Result<()> {
        let Self { tx, schema } = self;
        // Two openers upgrade once: the second waits, then finds the work done.
        lock(tx)?;
        let found = Names::read(tx)?;
        let bookkeeping = columns_of(tx, &[VERSION_TABLE, REVISIONS])?;
        // The database may keep no digest of its schemas yet: an earlier build made the table.
        let digests = bookkeeping
            .get(VERSION_TABLE)
            .map(|columns| columns.contains_key(current::DIGEST));
        if digests == Some(true) && current::is_current_in(tx, schema)? {
            return Ok(());
        }
        let digests = digests != Some(false);
        let kept = add_bookkeeping(tx, &found, bookkeeping.get(REVISIONS))?;
        derived::refuse_unsupported(tx, &schema.tables)?;
        let (stored, adopted) = match stored_version(tx, &schema.name)? {
            Some(version) => (version, false),
            None => match adopted_at(schema, &found) {
                Some(version) => (version, true),
                None => return make_new(tx, schema, &found, digests),
            },
        };
        if stored > schema.version {
            return Err(newer(schema, stored));
        }
        if let Some(oldest) = schema.oldest
            && stored < oldest
        {
            return Err(Error::new(
                ErrorKind::Unsupported,
                format!(
                    "the records of schema {} are at version {stored}; this build brings them \
                     up from version {oldest} on: open them with an earlier build first",
                    schema.name
                ),
            ));
        }
        if adopted {
            // Before any step, which may name it.
            add_revision_columns(tx, schema)?;
        }
        if stored < schema.version {
            // Before any step: a writer of the version before that waits on these counters
            // reads the new version from the row it waited on, and is refused.
            stamp_counters(tx, schema, true)?;
        }
        let mut recorded = stored;
        let steps: Vec<&(i64, Step)> = schema
            .steps
            .iter()
            .filter(|(version, _)| *version > stored)
            .collect();
        for (position, (version, step)) in steps.iter().enumerate() {
            run_step(tx, schema, *version, step)?;
            let last_of_version = steps
                .get(position + 1)
                .is_none_or(|(next, _)| next != version);
            if last_of_version {
                record(tx, &schema.name, *version)?;
                recorded = *version;
            }
        }
        if adopted || recorded < schema.version {
            record(tx, &schema.name, schema.version)?;
        }
        if adopted {
            index_revisions(tx, schema)?;
            for def in &schema.tables {
                if names(tx, &Catalog::Tables)?.contains(&def.name.to_ascii_lowercase()) {
                    derived::make_all(tx, def, true)?;
                }
            }
        }
        // Read again only once something was made or changed since.
        let moved = adopted || stored < schema.version;
        let found = if moved || !kept {
            Names::read(tx)?
        } else {
            found
        };
        settle(tx, schema, found, moved, digests)
    }
}

/// The end of every open that found or made the schema's tables, whose names are `names`: gives
/// each its counter, takes what stands for a declared unique, refuses what is not as declared,
/// makes the objects declared in SQL, and last keeps the digest that says all of it is so.
/// `digests` says whether the version table has the column for it.
fn settle(
    tx: &mut Transaction<'_>,
    schema: &RecordSchema,
    names: Names,
    moved: bool,
    digests: bool,
) -> Result<()> {
    refuse_case_twins(schema, &names)?;
    settle_counters(tx, schema)?;
    let mut held = Held::read(tx, names, &schema.tables().collect::<Vec<_>>())?;
    for def in &schema.tables {
        for unique in &def.uniques {
            take_unique(tx, def, unique, held.uniques_mut(&def.name))?;
        }
    }
    check_present(schema, tx.dialect(), &held)?;
    make_objects(tx, schema, &held.names, moved)?;
    current::keep(tx, schema, digests)
}

/// Sets the version of the schema's counters to the one this open brings it to: every one
/// (`all`), or those that carry another or none. The rows are locked first in the order
/// [`hold`](super::RecordTx::hold) takes them, so an open and a holder never wait on each other
/// in a circle.
fn stamp_counters(tx: &mut Transaction<'_>, schema: &RecordSchema, all: bool) -> Result<()> {
    let differing = if all {
        ""
    } else {
        " AND (version IS NULL OR version <> $2)"
    };
    let params = [
        Value::from(schema.name.as_str()),
        Value::Int(schema.version),
    ];
    if tx.dialect() == Dialect::Postgres {
        tx.query(
            &format!(
                "SELECT tbl FROM {REVISIONS} WHERE owner = $1{differing} \
                 ORDER BY lower(tbl COLLATE \"C\"), tbl COLLATE \"C\" FOR UPDATE"
            ),
            if all { &params[..1] } else { &params },
        )?;
    }
    tx.execute(
        &format!("UPDATE {REVISIONS} SET version = $2 WHERE owner = $1{differing}"),
        &params,
    )
    .map(|_| ())
}

/// Refuses a declared table whose name differs only by letter case from a table in the
/// database, once the steps have run (a copy may change a name's case).
fn refuse_case_twins(schema: &RecordSchema, names: &Names) -> Result<()> {
    for def in &schema.tables {
        if let Some(twin) = names.tables.twin(&def.name) {
            return Err(case_twin(&def.name, twin));
        }
    }
    Ok(())
}

/// The digest of each object the schema made, by its name.
fn objects_made(
    tx: &mut Transaction<'_>,
    schema: &RecordSchema,
    names: &Names,
) -> Result<BTreeMap<String, String>> {
    if !names.tables.has(OBJECTS) {
        return Ok(BTreeMap::new());
    }
    tx.query_once(
        &format!("SELECT name, digest FROM {OBJECTS} WHERE schema_name = $1"),
        &[Value::from(schema.name.as_str())],
    )?
    .iter()
    .map(|row| Ok((row.text(0)?, row.text(1)?)))
    .collect()
}

/// The index or view `name` as the database spells it, if it holds one.
fn object_spelled<'n>(names: &'n Names, name: &str) -> Option<&'n str> {
    names
        .indexes
        .spelled(name)
        .or_else(|| names.views.spelled(name))
}

/// Who made an object the database holds under a declared name.
enum ObjectMade {
    AsDeclared,
    /// The schema, of another statement.
    Otherwise,
    /// Not the schema.
    Elsewhere,
}

fn object_made(made: &BTreeMap<String, String>, name: &str, digest: &str) -> ObjectMade {
    match made.get(name) {
        None => ObjectMade::Elsewhere,
        Some(kept) if kept == digest => ObjectMade::AsDeclared,
        Some(_) => ObjectMade::Otherwise,
    }
}

fn object_foreign(name: &str) -> String {
    format!(
        "{name}, which the database holds and the schema did not make (drop it, or let a copy's \
         dropping name it)"
    )
}

fn object_changed(name: &str) -> String {
    format!(
        "{name} as declared, which differs from the one made at this version (a changed object \
         needs a new version)"
    )
}

/// `SchemaLacking` naming each of `faults`, when there is any.
fn refuse_objects(schema: &RecordSchema, faults: &[String]) -> Result<()> {
    if faults.is_empty() {
        return Ok(());
    }
    Err(Error::new(
        ErrorKind::SchemaLacking,
        format!(
            "the records do not hold the objects version {} of the schema {} declares: {}",
            schema.version,
            schema.name,
            faults.join("; ")
        ),
    ))
}

/// Makes the indexes and views the schema declares: each one the database lacks, and, when this
/// open moved the schema's version (`moved`), each whose statement changed since the schema made
/// it. A changed one at the version that made it, and a name the database holds that the schema
/// did not make, are `SchemaLacking`: nothing is kept stale or skipped without a word.
fn make_objects(
    tx: &mut Transaction<'_>,
    schema: &RecordSchema,
    names: &Names,
    moved: bool,
) -> Result<()> {
    let statements = schema.objects.of(tx.dialect());
    if statements.is_empty() {
        return Ok(());
    }
    if !names.tables.has(OBJECTS) {
        tx.batch(&objects_table())?;
    }
    let made = objects_made(tx, schema, names)?;
    let held = |name: &str| object_spelled(names, name);
    let digests: Vec<String> = statements
        .iter()
        .map(|statement| statement_digest(&statement.text))
        .collect();
    let mut lacking = Vec::new();
    let mut changed = Vec::new();
    for (position, statement) in statements.iter().enumerate() {
        let name = &statement.creates;
        if held(name).is_none() {
            continue;
        }
        match object_made(&made, name, &digests[position]) {
            ObjectMade::AsDeclared => {}
            ObjectMade::Elsewhere => lacking.push(object_foreign(name)),
            ObjectMade::Otherwise if moved => changed.push(position),
            ObjectMade::Otherwise => lacking.push(object_changed(name)),
        }
    }
    refuse_objects(schema, &lacking)?;
    // A declared view may read one declared before it: from the first changed view on, every
    // view goes, the last first, and each is made again.
    let first_view = changed
        .iter()
        .copied()
        .find(|position| statements[*position].made == Made::View);
    let mut gone: Vec<usize> = changed
        .iter()
        .copied()
        .filter(|position| statements[*position].made == Made::Index)
        .collect();
    if let Some(first) = first_view {
        gone.extend(
            (first..statements.len())
                .rev()
                .filter(|position| statements[*position].made == Made::View),
        );
    }
    for position in &gone {
        let statement = &statements[*position];
        if let Some(name) = held(&statement.creates) {
            let kind = match statement.made {
                Made::Index => "INDEX",
                _ => "VIEW",
            };
            tx.batch(&format!("DROP {kind} IF EXISTS {}", quote(name)))?;
        }
    }
    for (position, statement) in statements.iter().enumerate() {
        if held(&statement.creates).is_some() && !gone.contains(&position) {
            continue;
        }
        tx.batch(&statement.text)?;
        tx.execute(
            &format!(
                "INSERT INTO {OBJECTS} (schema_name, name, digest) VALUES ($1, $2, $3) \
                 ON CONFLICT (schema_name, name) DO UPDATE SET digest = excluded.digest"
            ),
            &[
                Value::from(schema.name.as_str()),
                Value::from(statement.creates.as_str()),
                Value::from(digests[position].as_str()),
            ],
        )?;
    }
    Ok(())
}

/// A digest of an object's statement, its spacing outside strings and quoted names aside.
pub(super) fn statement_digest(statement: &str) -> String {
    let mut text = String::with_capacity(statement.len());
    let mut index = 0;
    let mut space = false;
    while index < statement.len() {
        if let Some(Skipped::Quoted(end) | Skipped::Comment(end)) =
            skip(statement, index, Brackets::Plain)
        {
            if space && !text.is_empty() {
                text.push(' ');
            }
            space = false;
            text.push_str(&statement[index..end]);
            index = end;
            continue;
        }
        let character = statement[index..].chars().next().expect("inside the text");
        index += character.len_utf8();
        if character.is_whitespace() {
            space = true;
            continue;
        }
        if space && !text.is_empty() {
            text.push(' ');
        }
        space = false;
        text.push(character);
    }
    made_name("", &[&text])
}

/// The statement that makes the table of each schema's version, and the digest an open compares.
pub(super) fn version_table(dialect: Dialect) -> String {
    format!(
        "CREATE TABLE {VERSION_TABLE} (name TEXT PRIMARY KEY, version {} NOT NULL, {} TEXT)",
        int_type(dialect),
        current::DIGEST
    )
}

/// The statement that makes the table of each table's counter.
pub(super) fn revisions_table(dialect: Dialect) -> String {
    let int = int_type(dialect);
    format!(
        "CREATE TABLE {REVISIONS} (tbl TEXT PRIMARY KEY, owner TEXT NOT NULL, \
         revision {int} NOT NULL, version {int})"
    )
}

/// The statement that makes the table of the digests of objects declared in SQL.
pub(super) fn objects_table() -> String {
    format!(
        "CREATE TABLE {OBJECTS} (schema_name TEXT NOT NULL, name TEXT NOT NULL, \
         digest TEXT NOT NULL, PRIMARY KEY (schema_name, name))"
    )
}

/// Makes the tables that keep each schema's version and each table's revision, where missing.
/// A counter carries the version of its schema, which the writers of the table check; a
/// database an earlier build kept gains the column, filled from each schema's kept version.
/// `revisions` is the columns of the counters' table, if it is there. Answers whether both were
/// there already, the counters with their version.
fn add_bookkeeping(
    tx: &mut Transaction<'_>,
    names: &Names,
    revisions: Option<&Columns>,
) -> Result<bool> {
    let mut kept = true;
    if !names.tables.has(VERSION_TABLE) {
        kept = false;
        tx.batch(&version_table(tx.dialect()))?;
    }
    if !names.tables.has(REVISIONS) {
        kept = false;
        tx.batch(&revisions_table(tx.dialect()))?;
    } else if revisions.is_none_or(|columns| !columns.contains_key("version")) {
        kept = false;
        let int = int_type(tx.dialect());
        tx.batch(&format!("ALTER TABLE {REVISIONS} ADD COLUMN version {int}"))?;
        tx.execute(
            &format!(
                "UPDATE {REVISIONS} SET version = (SELECT s.version FROM {VERSION_TABLE} s \
                 WHERE s.name = {REVISIONS}.owner)"
            ),
            &[],
        )?;
    }
    Ok(kept)
}

/// The version the schema `name` was brought to, if any.
fn stored_version(tx: &mut Transaction<'_>, name: &str) -> Result<Option<i64>> {
    tx.query_once(
        &format!("SELECT version FROM {VERSION_TABLE} WHERE name = $1"),
        &[Value::from(name)],
    )?
    .first()
    .map(|row| row.int(0))
    .transpose()
}

/// The version a database the schema has never opened is at, when it holds a table the schema
/// says an existing database holds.
fn adopted_at(schema: &RecordSchema, names: &Names) -> Option<i64> {
    let (version, known) = schema.existing.as_ref()?;
    known
        .iter()
        .any(|table| names.tables.has(table))
        .then_some(*version)
}

fn record(tx: &mut Transaction<'_>, name: &str, version: i64) -> Result<()> {
    tx.execute(
        &format!(
            "INSERT INTO {VERSION_TABLE} (name, version) VALUES ($1, $2) \
             ON CONFLICT (name) DO UPDATE SET version = excluded.version"
        ),
        &[Value::from(name), Value::Int(version)],
    )
    .map(|_| ())
}

fn make_new(
    tx: &mut Transaction<'_>,
    schema: &RecordSchema,
    names: &Names,
    digests: bool,
) -> Result<()> {
    let dialect = tx.dialect();
    refuse_case_twins(schema, names)?;
    // A table already there under a declared name was made by someone else: it is checked
    // below, never altered.
    for def in &schema.tables {
        if !names.tables.has(&def.name) {
            tx.batch(&create_table(def, &def.name, dialect))?;
            create_indexes(tx, def, names.indexes.lower())?;
            make_uniques(tx, def)?;
            derived::make_all(tx, def, false)?;
        }
    }
    record(tx, &schema.name, schema.version)?;
    let names = Names::read(tx)?;
    settle(tx, schema, names, true, digests)
}

/// Makes the indexes and unique constraints naming the revision that the declared tables of an
/// adopted database lack, which no database could hold before it held the revision; one on a
/// column the table lacks is left for the open's check to name.
fn index_revisions(tx: &mut Transaction<'_>, schema: &RecordSchema) -> Result<()> {
    let tables = names(tx, &Catalog::Tables)?;
    let indexes = names(tx, &Catalog::Indexes)?;
    for def in &schema.tables {
        if !tables.contains(&def.name.to_ascii_lowercase()) {
            continue;
        }
        let have = columns(tx, &def.name)?;
        let held = |names: &[String]| {
            names.iter().any(|name| name == REVISION)
                && def
                    .stored_columns(names)
                    .iter()
                    .all(|name| have.contains_key(&name.to_ascii_lowercase()))
        };
        for index in def.indexes.iter().filter(|index| held(&index.columns)) {
            create_index(tx, def, index, &indexes)?;
        }
        for unique in def.uniques.iter().filter(|unique| held(&unique.columns)) {
            make_unique(tx, def, unique)?;
        }
    }
    Ok(())
}

/// Gives each declared table of an adopted database the revision column, its rows at 0.
fn add_revision_columns(tx: &mut Transaction<'_>, schema: &RecordSchema) -> Result<()> {
    let int = int_type(tx.dialect());
    let tables = names(tx, &Catalog::Tables)?;
    for def in &schema.tables {
        if tables.contains(&def.name.to_ascii_lowercase())
            && !columns(tx, &def.name)?.contains_key(REVISION)
        {
            tx.batch(&format!(
                "ALTER TABLE {} ADD COLUMN {} {int} NOT NULL DEFAULT 0",
                quote(&def.name),
                quote(REVISION)
            ))?;
        }
    }
    Ok(())
}

/// Gives each table its revision counter, owned by the schema, where it has none, and every
/// counter of the schema its version; refuses a table another schema owns.
fn settle_counters(tx: &mut Transaction<'_>, schema: &RecordSchema) -> Result<()> {
    let mut stale = false;
    let mut counted = Vec::new();
    for row in tx.query_once(&format!("SELECT tbl, owner, version FROM {REVISIONS}"), &[])? {
        let (table, owner) = (row.text(0)?, row.text(1)?);
        stale |= owner == schema.name && row.opt_int(2)? != Some(schema.version);
        counted.push((table, owner));
    }
    for def in &schema.tables {
        match owner_among(&counted, &def.name) {
            Some(owner) if owner == schema.name => {}
            Some(owner) => return Err(owned(&def.name, owner, &schema.name)),
            None => {
                stale = true;
                insert_counter(tx, &def.name, &schema.name)?;
            }
        }
    }
    if stale {
        stamp_counters(tx, schema, false)?;
    }
    Ok(())
}

/// Every table's counter: its name as counted, and the schema that owns it.
pub(super) fn counters(tx: &mut Transaction<'_>) -> Result<Vec<(String, String)>> {
    tx.query(&format!("SELECT tbl, owner FROM {REVISIONS}"), &[])?
        .iter()
        .map(|row| Ok((row.text(0)?, row.text(1)?)))
        .collect()
}

/// Gives `table` its counter, owned by `owner`, where it has none; refuses a table another
/// schema owns. Names compare without letter case, as SQLite compares them, on every database.
pub(super) fn add_counter(tx: &mut Transaction<'_>, table: &str, owner: &str) -> Result<()> {
    if let Some(other) = owner_of(tx, table)? {
        return if other == owner {
            Ok(())
        } else {
            Err(owned(table, &other, owner))
        };
    }
    insert_counter(tx, table, owner)
}

/// The refusal of `table`, which the schema `other` owns, to the schema `owner`.
fn owned(table: &str, other: &str, owner: &str) -> Error {
    Error::usage(format!(
        "table {table} belongs to the record schema {other}, and the schema {owner} declares it \
         too: a table belongs to one schema"
    ))
}

fn insert_counter(tx: &mut Transaction<'_>, table: &str, owner: &str) -> Result<()> {
    tx.execute(
        &format!(
            "INSERT INTO {REVISIONS} (tbl, owner, revision) VALUES ($1, $2, 0) \
             ON CONFLICT (tbl) DO NOTHING"
        ),
        &[Value::from(table), Value::from(owner)],
    )
    .map(|_| ())
}

pub(super) fn names(tx: &mut Transaction<'_>, catalog: &Catalog) -> Result<BTreeSet<String>> {
    Ok(spelled(tx, catalog)?
        .iter()
        .map(|name| name.to_ascii_lowercase())
        .collect())
}

/// Refuses `table` when the database holds a table of that name in other letter case: SQLite
/// takes the two for one table and PostgreSQL for two, so a name is used one way only.
pub(super) fn refuse_case_twin(tx: &mut Transaction<'_>, table: &str) -> Result<()> {
    match spelled(tx, &Catalog::Tables)?
        .into_iter()
        .find(|name| name.eq_ignore_ascii_case(table) && name != table)
    {
        Some(twin) => Err(case_twin(table, &twin)),
        None => Ok(()),
    }
}

fn case_twin(table: &str, twin: &str) -> Error {
    Error::usage(format!(
        "table {table} differs only by letter case from table {twin} in the database: name a \
         table one way"
    ))
}

/// The names a catalog holds, as the database spells them.
pub(super) fn spelled(tx: &mut Transaction<'_>, catalog: &Catalog) -> Result<Vec<String>> {
    let sql = match (tx.dialect(), catalog) {
        (Dialect::Postgres, Catalog::Tables) => {
            "SELECT c.relname::text FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = current_schema() AND c.relkind IN ('r', 'p')"
        }
        (Dialect::Postgres, Catalog::Indexes) => {
            "SELECT c.relname::text FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = current_schema() AND c.relkind IN ('i', 'I')"
        }
        (Dialect::Postgres, Catalog::Sequences) => {
            "SELECT c.relname::text FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = current_schema() AND c.relkind = 'S'"
        }
        (_, Catalog::Sequences) => "SELECT name FROM sqlite_master WHERE 0 = 1",
        (_, Catalog::Tables) => "SELECT name FROM sqlite_master WHERE type = 'table'",
        (_, Catalog::Indexes) => "SELECT name FROM sqlite_master WHERE type = 'index'",
    };
    tx.query(sql, &[])?.iter().map(|row| row.text(0)).collect()
}

/// The stored types a column of `kind` reads and writes as this crate needs.
pub(super) fn accepted(kind: ColumnKind, dialect: Dialect) -> &'static [&'static str] {
    let postgres = dialect == Dialect::Postgres;
    match kind {
        ColumnKind::Int if postgres => &["int8", "int4", "int2"],
        ColumnKind::Bool if postgres => &["bool"],
        ColumnKind::Int | ColumnKind::Bool => &["INTEGER"],
        ColumnKind::TimeSpec if postgres => &["int8"],
        ColumnKind::Timestamp if postgres => &["timestamptz"],
        ColumnKind::TimeSpec | ColumnKind::Timestamp => &["INTEGER"],
        ColumnKind::Real if postgres => &["float8"],
        ColumnKind::Real => &["REAL"],
        ColumnKind::Text if postgres => &["text", "varchar"],
        ColumnKind::Text => &["TEXT"],
        ColumnKind::Bytes | ColumnKind::Nested | ColumnKind::Vector if postgres => &["bytea"],
        ColumnKind::Bytes | ColumnKind::Nested | ColumnKind::Vector => &["BLOB"],
    }
}

/// What makes the stored column `name` of `table` unlike the declared one, if anything.
fn unlike(
    dialect: Dialect,
    table: &str,
    name: &str,
    kind: ColumnKind,
    nullable: bool,
    key: bool,
    stored: &StoredColumn,
) -> Option<String> {
    unlike_typed(
        dialect,
        table,
        name,
        (kind, accepted(kind, dialect), sql_type(kind, dialect)),
        nullable,
        key,
        stored,
    )
}

/// As [`unlike`], for a column of `kind` whose stored types are `accepted` and whose type, as
/// a message names it, is `needed`.
fn unlike_typed(
    dialect: Dialect,
    table: &str,
    name: &str,
    (kind, accepted, needed): (ColumnKind, &[&str], &str),
    nullable: bool,
    key: bool,
    stored: &StoredColumn,
) -> Option<String> {
    if !accepted.contains(&stored.kind.as_str()) {
        return Some(format!(
            "column {name} of table {table} is {} where {needed} is needed",
            stored.kind,
        ));
    }
    if dialect == Dialect::Postgres && kind == ColumnKind::Text && stored.collation != "C" {
        return Some(format!(
            "column {name} of table {table} compares by collation {}, where bytewise (\"C\") is \
             needed",
            stored.collation
        ));
    }
    if stored.not_null && nullable {
        return Some(format!(
            "column {name} of table {table} may not be empty, where the record lets it be"
        ));
    }
    if !stored.not_null && !nullable && !key {
        return Some(format!(
            "column {name} of table {table} may be empty, where the record needs a value"
        ));
    }
    None
}

/// The SQL columns `unique` of `def` is on, in order, in lower case.
pub(super) fn unique_sql_columns(def: &Def, unique: &super::table::Unique) -> Vec<String> {
    def.stored_columns(&unique.columns)
        .iter()
        .map(|name| name.to_ascii_lowercase())
        .collect()
}

/// What a table holds of a declared unique.
enum Taken {
    /// It, by its name, on its columns.
    Same,
    /// One of its name on other columns.
    Differs,
    /// One of its columns under another name, at this position of those the table holds.
    Named(usize),
    /// Nothing of its name or its columns.
    Missing,
}

/// Finds the declared `unique` of `def` among those its table holds: by its name, or else one
/// of the same columns under another name.
fn find_unique(def: &Def, unique: &super::table::Unique, held: &[HeldUnique]) -> Taken {
    let wanted = unique_sql_columns(def, unique);
    if let Some(found) = held
        .iter()
        .find(|held| held.name.eq_ignore_ascii_case(&unique.name))
    {
        return if found.columns == wanted {
            Taken::Same
        } else {
            Taken::Differs
        };
    }
    // One the table declares under its own name is that one's, never this one's.
    held.iter()
        .position(|held| {
            held.columns == wanted
                && !def
                    .uniques
                    .iter()
                    .any(|other| other.name.eq_ignore_ascii_case(&held.name))
        })
        .map_or(Taken::Missing, Taken::Named)
}

/// Finds the declared `unique` of `def` as [`find_unique`] does, and renames one of the same
/// columns under another name to it. SQLite cannot rename the index of a UNIQUE in a table's
/// statement: the declared index is made beside it. `held` is then as the table is.
fn take_unique(
    tx: &mut Transaction<'_>,
    def: &Def,
    unique: &super::table::Unique,
    held: &mut Vec<HeldUnique>,
) -> Result<Taken> {
    let at = match find_unique(def, unique, held) {
        Taken::Named(at) => at,
        found => return Ok(found),
    };
    let found = held[at].clone();
    let (table, old, new) = (quote(&def.name), quote(&found.name), quote(&unique.name));
    match tx.dialect() {
        Dialect::Postgres if found.constraint => {
            tx.batch(&format!(
                "ALTER TABLE {table} RENAME CONSTRAINT {old} TO {new}"
            ))?;
        }
        Dialect::Postgres => tx.batch(&format!("ALTER INDEX {old} RENAME TO {new}"))?,
        _ => {
            tx.batch(&unique_statement(def, unique, Dialect::Sqlite))?;
            if !found.automatic {
                tx.batch(&format!("DROP INDEX {old}"))?;
            }
        }
    }
    if !found.automatic {
        held.remove(at);
    }
    held.push(HeldUnique {
        name: unique.name.clone(),
        automatic: false,
        ..found
    });
    Ok(Taken::Same)
}

/// The statement that makes `unique` on `def`'s table.
pub(super) fn unique_statement(
    def: &Def,
    unique: &super::table::Unique,
    dialect: Dialect,
) -> String {
    let columns: Vec<String> = def
        .stored_columns(&unique.columns)
        .iter()
        .map(|name| quote(name))
        .collect();
    let (table, name, columns) = (quote(&def.name), quote(&unique.name), columns.join(", "));
    match dialect {
        Dialect::Postgres => {
            format!("ALTER TABLE {table} ADD CONSTRAINT {name} UNIQUE ({columns})")
        }
        _ => format!("CREATE UNIQUE INDEX {name} ON {table} ({columns})"),
    }
}

/// Makes each unique `def` declares that its table lacks.
pub(super) fn make_uniques(tx: &mut Transaction<'_>, def: &Def) -> Result<()> {
    for unique in &def.uniques {
        make_unique(tx, def, unique)?;
    }
    Ok(())
}

/// Makes `unique` of `def` unless the table holds it (or one to take); `InvalidData`, naming
/// the table and the constraint and never a value, when rows collide on it.
pub(super) fn make_unique(
    tx: &mut Transaction<'_>,
    def: &Def,
    unique: &super::table::Unique,
) -> Result<()> {
    let mut held = held_uniques(tx, &def.name)?;
    match take_unique(tx, def, unique, &mut held)? {
        // The open's check names one that differs.
        Taken::Same | Taken::Differs => return Ok(()),
        Taken::Named(_) | Taken::Missing => {}
    }
    let columns: Vec<String> = def
        .stored_columns(&unique.columns)
        .iter()
        .map(|name| quote(name))
        .collect();
    let filled: Vec<String> = columns
        .iter()
        .map(|column| format!("{column} IS NOT NULL"))
        .collect();
    let colliding = tx.query(
        &format!(
            "SELECT 1 FROM {} WHERE {} GROUP BY {} HAVING count(*) > 1 LIMIT 1",
            quote(&def.name),
            filled.join(" AND "),
            columns.join(", ")
        ),
        &[],
    )?;
    if !colliding.is_empty() {
        return Err(Error::invalid_data(format!(
            "table {} holds rows that collide on unique constraint {} ({}): change or remove \
             them before the step that makes it",
            def.name,
            unique.name,
            unique.columns.join(", ")
        )));
    }
    tx.batch(&unique_statement(def, unique, tx.dialect()))
}

fn run_step(
    tx: &mut Transaction<'_>,
    schema: &RecordSchema,
    version: i64,
    step: &Step,
) -> Result<()> {
    let def = schema
        .def(step.table())
        .ok_or_else(|| Error::usage(format!("no table {}", step.table())))?;
    let dialect = tx.dialect();
    refuse_others(tx, schema, step)?;
    if step.drops_by_name() {
        // What goes by its name may be another schema's, whose next open then looks.
        current::forget_others(tx, &schema.name)?;
    }
    match &step.0 {
        StepKind::AddTable(_) => {
            if !names(tx, &Catalog::Tables)?.contains(&def.name.to_ascii_lowercase()) {
                tx.batch(&create_table(def, &def.name, dialect))?;
            }
            let indexes = names(tx, &Catalog::Indexes)?;
            create_indexes(tx, def, &indexes)?;
            make_uniques(tx, def)?;
            derived::make_all(tx, def, false)?;
            add_counter(tx, &def.name, &schema.name)
        }
        StepKind::AddColumn(_, name) => {
            if columns(tx, &def.name)?.contains_key(&name.to_ascii_lowercase()) {
                return Ok(());
            }
            let index = def
                .position(name)
                .ok_or_else(|| Error::usage(format!("table {} has no column {name}", def.name)))?;
            add_column(tx, def, index)
        }
        StepKind::AddIndex(_, _, replacing) => {
            derived::drop_replacing(tx, &schema.name, def, replacing)?;
            let indexes = names(tx, &Catalog::Indexes)?;
            create_indexes(tx, def, &indexes)
        }
        StepKind::DropIndex(_, columns) => {
            let mut parts = vec![def.name.as_str()];
            parts.extend(columns.iter().map(String::as_str));
            let name = made_name("coqui_ix_", &parts);
            tx.batch(&format!("DROP INDEX IF EXISTS {}", quote(&name)))
        }
        StepKind::AddDeclared {
            which, replacing, ..
        } => match which.of(def) {
            Some(declared) => derived::step(tx, &schema.name, def, declared, replacing),
            None => Err(Error::usage(format!(
                "table {} does not declare the index a step adds",
                def.name
            ))),
        },
        StepKind::AddUnique(_, name, replacing) => match def.unique(name) {
            Some(unique) => {
                derived::drop_replacing(tx, &schema.name, def, replacing)?;
                make_unique(tx, def, unique)
            }
            None => Err(Error::usage(format!(
                "table {} declares no unique constraint {name}",
                def.name
            ))),
        },
        StepKind::Copy {
            from,
            convert,
            dropping,
            ..
        } => copy::copy(
            tx,
            from,
            def,
            version,
            &schema.name,
            convert.as_ref(),
            dropping,
            schema.objects.of(dialect),
        ),
        StepKind::Refused(reason) => Err(Error::usage(reason.clone())),
    }
}

/// Refuses a step that changes a table another schema owns: a schema changes its own tables
/// only, and a copy drops the table it copies from.
fn refuse_others(tx: &mut Transaction<'_>, schema: &RecordSchema, step: &Step) -> Result<()> {
    let mut changed = vec![step.table()];
    if let StepKind::Copy { from, .. } = &step.0 {
        changed.push(&from.name);
    }
    for table in changed {
        if let Some(owner) = owner_of(tx, table)?
            && owner != schema.name
        {
            return Err(Error::usage(format!(
                "a step of the record schema {} changes table {table}, which belongs to the \
                 record schema {owner}: a schema changes its own tables only",
                schema.name
            )));
        }
    }
    Ok(())
}

/// The schema that owns `table`, its name compared without letter case, if one does.
pub(super) fn owner_of(tx: &mut Transaction<'_>, table: &str) -> Result<Option<String>> {
    Ok(owner_among(&counters(tx)?, table).map(str::to_owned))
}

/// The schema that owns `table` among `counters`, its name compared without letter case.
fn owner_among<'c>(counters: &'c [(String, String)], table: &str) -> Option<&'c str> {
    counters
        .iter()
        .find(|(counted, _)| counted.eq_ignore_ascii_case(table))
        .map(|(_, owner)| owner.as_str())
}

/// Adds column `index` of `def` (a time spec's two), the rows already there taking its default.
fn add_column(tx: &mut Transaction<'_>, def: &Def, index: usize) -> Result<()> {
    let column = &def.columns[index];
    let dialect = tx.dialect();
    let defaults = row::sql_values(column, &row::default_cell(def, index)?, dialect)?;
    let table = quote(&def.name);
    for (part, (name, default)) in sql_columns(column).iter().zip(defaults).enumerate() {
        let kind = part_type(column, part, dialect);
        let check = part_check(column, part, dialect);
        let name = quote(name);
        if dialect == Dialect::Postgres {
            tx.batch(&format!(
                "ALTER TABLE {table} ADD COLUMN {name} {kind}{check}"
            ))?;
            if default != Value::Null {
                let place = if part == 0 {
                    part_place(column, 1, dialect)
                } else {
                    "$1".to_owned()
                };
                tx.execute(&format!("UPDATE {table} SET {name} = {place}"), &[default])?;
            }
            if !column.is_nullable() {
                tx.batch(&format!(
                    "ALTER TABLE {table} ALTER COLUMN {name} SET NOT NULL"
                ))?;
            }
            continue;
        }
        // SQLite adds a column that may not be empty only with a constant default, written in
        // the statement itself.
        let mut statement = format!("ALTER TABLE {table} ADD COLUMN {name} {kind}");
        if default != Value::Null {
            let _ = write!(statement, " DEFAULT {}", sqlite_literal(&default)?);
        }
        if !column.is_nullable() {
            statement.push_str(" NOT NULL");
        }
        statement.push_str(&check);
        tx.batch(&statement)?;
    }
    Ok(())
}

fn sqlite_literal(value: &Value) -> Result<String> {
    Ok(match value {
        Value::Null => "NULL".to_owned(),
        Value::Int(number) => number.to_string(),
        Value::Real(number) => format!("{number:?}"),
        Value::Text(text) if text.contains('\0') => {
            return Err(Error::usage(
                "a default text added as a column holds a NUL, which SQLite cannot write",
            ));
        }
        Value::Text(text) => format!("'{}'", text.replace('\'', "''")),
        Value::Bytes(bytes) => {
            let mut hex = String::with_capacity(bytes.len() * 2 + 3);
            hex.push_str("X'");
            for byte in bytes {
                let _ = write!(hex, "{byte:02x}");
            }
            hex.push('\'');
            hex
        }
    })
}

/// Whether the SQLite table `table` declares the `Timestamp` column `column` with the range
/// check this crate gives one, which tells microseconds from an earlier layout's nanoseconds.
pub(crate) fn keeps_microseconds(
    tx: &mut Transaction<'_>,
    table: &str,
    column: &str,
) -> Result<bool> {
    let row = tx.query_opt(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = $1 COLLATE NOCASE",
        &[Value::from(table)],
    )?;
    let text = row.map(|row| row.opt_text(0)).transpose()?.flatten();
    Ok(text.is_some_and(|text| text.contains(&micros_check(column))))
}

/// The assigned key `column` of `def` when the database does not assign it as
/// [`Table::assigned_key`] declares it: an identity or a column with a sequence of its own on
/// PostgreSQL, AUTOINCREMENT on SQLite.
///
/// [`Table::assigned_key`]: super::Table::assigned_key
fn unassigned<'d>(def: &'d Def, dialect: Dialect, held: &Held, have: &Columns) -> Option<&'d str> {
    let name = def.columns[def.assigned()?].name();
    // A column that is not there is named as lacking already.
    let stored = have.get(&name.to_ascii_lowercase())?;
    let assigns = match dialect {
        Dialect::Postgres => stored.sequenced,
        _ => held
            .names
            .statement(&def.name)
            .to_ascii_uppercase()
            .contains("AUTOINCREMENT"),
    };
    (!assigns).then_some(name)
}

/// Why the instant `column` of `def` (at `index`), as the database keeps it in the columns
/// `have`, is not as declared, if it is not: an earlier layout, the other instant kind, another
/// type or nullability.
fn instant_unlike(
    def: &Def,
    index: usize,
    dialect: Dialect,
    held: &Held,
    have: &Columns,
) -> Vec<String> {
    let column = &def.columns[index];
    let (name, table) = (column.name(), def.name.as_str());
    let Some(stored) = have.get(&name.to_ascii_lowercase()) else {
        return vec![format!("column {name} of table {table}")];
    };
    let nanoseconds = nanoseconds_column(name);
    let beside = have.get(&nanoseconds.to_ascii_lowercase());
    let needed = match (column.kind(), dialect) {
        (ColumnKind::TimeSpec, _) => {
            format!("whole seconds, and nanoseconds in {nanoseconds} beside it")
        }
        (_, Dialect::Postgres) => "a timestamptz".to_owned(),
        _ => "an INTEGER of microseconds with this crate's range check".to_owned(),
    };
    let earlier = |what: String| {
        vec![format!(
            "column {name} of table {table} keeps an instant {what}, where {needed} is needed (a \
             copy converts it)"
        )]
    };
    let nullable = column.is_nullable();
    let key = def.is_key(index);
    if column.kind() == ColumnKind::TimeSpec {
        let Some(beside) = beside else {
            return earlier(format!("in one column of {}", stored.kind));
        };
        let mut found: Vec<String> =
            unlike(dialect, table, name, column.kind(), nullable, key, stored)
                .into_iter()
                .collect();
        let integer: &[&str] = if dialect == Dialect::Postgres {
            &["int4"]
        } else {
            &["INTEGER"]
        };
        found.extend(unlike_typed(
            dialect,
            table,
            &nanoseconds,
            (ColumnKind::Int, integer, "INTEGER"),
            nullable,
            key,
            beside,
        ));
        return found;
    }
    if beside.is_some() {
        return earlier(format!("as a TimeSpec, its nanoseconds in {nanoseconds}"));
    }
    let microseconds = match dialect {
        Dialect::Postgres => stored.kind.starts_with("timestamptz"),
        _ => stored.kind == "INTEGER" && held.names.statement(table).contains(&micros_check(name)),
    };
    if !microseconds && !stored.kind.starts_with("timestamptz") {
        let what = if stored.kind == "INTEGER" {
            "in an INTEGER without this crate's range check, which may be the nanoseconds since \
             1970 an earlier layout kept"
                .to_owned()
        } else {
            format!("in one column of {}", stored.kind)
        };
        return earlier(what);
    }
    unlike(dialect, table, name, column.kind(), nullable, key, stored)
        .into_iter()
        .collect()
}

/// Why `stored` does not keep the vectors `column` of `table` declares, or keeps vectors where it
/// declares another value, if so. Both are bytes: only the CHECK of the length tells a vector.
pub(super) fn vector_unlike(table: &str, column: &Column, stored: &StoredColumn) -> Option<String> {
    let name = column.name();
    let held = |bytes: usize| match bytes % NUMBER {
        0 => format!("vectors of {} numbers", bytes / NUMBER),
        _ => format!("values of {bytes} bytes"),
    };
    match (column.vector(), stored.length) {
        (Some(vector), Some(bytes)) if bytes == vector.bytes() => None,
        (Some(vector), Some(bytes)) => Some(format!(
            "column {name} of table {table} holds {}, where vectors of {} numbers are declared (a \
             copy converts it)",
            held(bytes),
            vector.length()
        )),
        (Some(vector), None) => Some(format!(
            "column {name} of table {table} holds bytes without this crate's length check, which \
             may be a list in its wire encoding, where vectors of {} numbers are declared (a copy \
             converts it)",
            vector.length()
        )),
        (None, Some(bytes)) if column.kind() == ColumnKind::Nested => Some(format!(
            "column {name} of table {table} holds {}, where a nested value is declared (a copy \
             converts it)",
            held(bytes)
        )),
        (None, _) => None,
    }
}

/// Refuses a database that lacks a table, column or index the schema declares, or keeps a
/// column otherwise than declared: of another type, collation or nullability, or an instant in
/// an earlier layout or as the other kind, or a vector of another length; on SQLite, a table
/// holding an instant or vector column must be `STRICT`. `held` is what the database holds of the
/// schema's tables; nothing is asked of it.
fn check_present(schema: &RecordSchema, dialect: Dialect, held: &Held) -> Result<()> {
    let mut lacking = Vec::new();
    for def in &schema.tables {
        let Some(have) = held
            .columns(&def.name)
            .filter(|_| held.names.tables.has(&def.name))
        else {
            lacking.push(format!("table {}", def.name));
            continue;
        };
        for (index, column) in def.columns.iter().enumerate() {
            if is_instant(column.kind()) {
                lacking.extend(instant_unlike(def, index, dialect, held, have));
                continue;
            }
            match have.get(&column.name().to_ascii_lowercase()) {
                None => lacking.push(format!("column {} of table {}", column.name(), def.name)),
                Some(stored) => lacking.extend(
                    unlike(
                        dialect,
                        &def.name,
                        column.name(),
                        column.kind(),
                        column.is_nullable(),
                        def.is_key(index),
                        stored,
                    )
                    .or_else(|| vector_unlike(&def.name, column, stored)),
                ),
            }
        }
        let typed: Vec<&str> = def
            .columns
            .iter()
            .filter(|column| is_instant(column.kind()) || column.vector().is_some())
            .map(Column::name)
            .collect();
        if dialect == Dialect::Sqlite && !typed.is_empty() && !held.is_strict(&def.name) {
            lacking.push(format!(
                "table {} is not STRICT, which its instant and vector columns ({}) need: SQL could \
                 write a value of another type there",
                def.name,
                typed.join(", ")
            ));
        }
        if let Some(name) = unassigned(def, dialect, held, have) {
            lacking.push(format!(
                "column {name} of table {} is not assigned by the database",
                def.name
            ));
        }
        for unique in &def.uniques {
            let wanted = unique_sql_columns(def, unique);
            match find_unique(def, unique, held.uniques(&def.name)) {
                Taken::Same => {}
                Taken::Differs => lacking.push(format!(
                    "unique constraint {} of table {} as declared, on {}: the database holds one \
                     of that name otherwise",
                    unique.name,
                    def.name,
                    wanted.join(", ")
                )),
                Taken::Named(_) | Taken::Missing => lacking.push(format!(
                    "unique constraint {} on {} of table {}",
                    unique.name,
                    wanted.join(", "),
                    def.name
                )),
            }
        }
        lacking.extend(derived::lacking(def, dialect, &held.names));
        match have.get(REVISION) {
            None => lacking.push(format!("column {REVISION} of table {}", def.name)),
            Some(stored) => lacking.extend(unlike(
                dialect,
                &def.name,
                REVISION,
                ColumnKind::Int,
                false,
                false,
                stored,
            )),
        }
        for index in &def.indexes {
            if !held.names.indexes.has(&index_name(def, index)) {
                let names: Vec<&str> = index.columns.iter().map(String::as_str).collect();
                let only = index.only.as_ref().map_or_else(String::new, |only| {
                    format!(" where {}", written(def, only, dialect))
                });
                lacking.push(format!(
                    "the index on {}{only} of table {}",
                    names.join(", "),
                    def.name
                ));
            }
        }
    }
    if lacking.is_empty() {
        return Ok(());
    }
    Err(Error::new(
        ErrorKind::SchemaLacking,
        format!(
            "the records do not hold what version {} of the schema {} declares, and no step \
             makes it: {}; add a step that does (a copy remakes a table)",
            schema.version,
            schema.name,
            lacking.join("; ")
        ),
    ))
}
