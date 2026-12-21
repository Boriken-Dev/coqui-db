// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Records on SQLite and PostgreSQL: what each column kind is called, and bringing a database
//! up to a record schema.

use alloc::collections::{BTreeMap, BTreeSet};
use core::fmt::Write as _;

use super::copy;
use super::derived;
use super::instant::MICROS;
pub(crate) use super::render::{REVISIONS, VERSION_TABLE, quote, written};
use super::render::{key_columns, part_place};
use super::row;
use super::schema::{RecordSchema, Step, StepKind};
use super::table::{
    Column, ColumnKind, Def, Index, REVISION, is_instant, nanoseconds_column, sql_columns,
};
use crate::database::Database;
use crate::dialect::Dialect;
use crate::error::{Error, ErrorKind, Result};
use crate::lex::{Brackets, Skipped, skip};
use crate::schema::parse::Made;
use crate::transaction::Transaction;
use crate::value::{Row, Value};
/// The table holding a digest of each index and view a record schema declared, by its name.
pub(crate) const OBJECTS: &str = "coqui_db_objects";

/// What the record layer asks of a transaction, so a record transaction holds any.
pub(crate) trait Sql {
    fn dialect(&self) -> Dialect;
    fn execute(&mut self, sql: &str, params: &[Value]) -> Result<u64>;
    fn query(&mut self, sql: &str, params: &[Value]) -> Result<Vec<Row>>;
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
fn sql_type(kind: ColumnKind, dialect: Dialect) -> &'static str {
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
        ColumnKind::Bytes | ColumnKind::Nested if postgres => "BYTEA",
        ColumnKind::Bytes | ColumnKind::Nested => "BLOB",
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
        _ => String::new(),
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

/// Makes `index` of `def` unless its name is among those `present`.
fn create_index(
    tx: &mut Transaction<'_>,
    def: &Def,
    index: &Index,
    present: &BTreeSet<String>,
) -> Result<()> {
    let name = index_name(def, index);
    if present.contains(&name.to_ascii_lowercase()) {
        return Ok(());
    }
    let columns: Vec<String> = def
        .stored_columns(&index.columns)
        .iter()
        .map(|name| quote(name))
        .collect();
    let only = index.only.as_ref().map_or_else(String::new, |only| {
        format!(" WHERE {}", written(def, only, tx.dialect()))
    });
    tx.batch(&format!(
        "CREATE INDEX IF NOT EXISTS {} ON {} ({}){only}",
        quote(&name),
        quote(&def.name),
        columns.join(", ")
    ))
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

/// Brings `database` up to `schema`: [`migrate`], or [`check`] when it was opened read-only.
pub(crate) fn bring_up(database: &Database, schema: &RecordSchema) -> Result<()> {
    if database.settings().read_only {
        check(database, schema)
    } else {
        migrate(database, schema)
    }
}

/// What a read-only open does in place of [`migrate`]: it makes and changes nothing, and answers
/// `SchemaLacking` for whatever a writer would have to make or step, `SchemaNewer` for records
/// of a newer version, and what [`check_present`] finds otherwise.
pub(crate) fn check(database: &Database, schema: &RecordSchema) -> Result<()> {
    database.read(|tx| {
        let lacking = |what: String| {
            Error::new(
                ErrorKind::SchemaLacking,
                format!(
                    "the records of schema {} are not as version {} declares them, and a database \
                     opened read-only makes and changes nothing: {what}",
                    schema.name, schema.version
                ),
            )
        };
        let tables = names(tx, &Catalog::Tables)?;
        if !tables.contains(VERSION_TABLE) || !tables.contains(REVISIONS) {
            return Err(lacking("the database holds no record schema".to_owned()));
        }
        let Some(stored) = stored_version(tx, &schema.name)? else {
            return Err(lacking("the schema has never been opened here".to_owned()));
        };
        if stored > schema.version {
            return Err(Error::new(
                ErrorKind::SchemaNewer,
                format!(
                    "the records of schema {} are at version {stored}; this build knows versions \
                     up to {}",
                    schema.name, schema.version
                ),
            ));
        }
        if stored < schema.version {
            return Err(lacking(format!(
                "they are at version {stored}, and a writer has to run the steps above it"
            )));
        }
        for def in &schema.tables {
            if owner_of(tx, &def.name)?.as_deref() != Some(schema.name.as_str()) {
                return Err(lacking(format!(
                    "table {} has no counter of this schema",
                    def.name
                )));
            }
        }
        check_present(tx, schema)
    })
}

struct Migration<'a, 't> {
    tx: &'a mut Transaction<'t>,
    schema: &'a RecordSchema,
}

/// Names a catalog holds, in lower case.
pub(super) enum Catalog {
    Tables,
    Indexes,
    /// PostgreSQL's sequences; SQLite has none.
    Sequences,
    /// Views, PostgreSQL's materialized ones included.
    Views,
}

impl Migration<'_, '_> {
    fn run(self) -> Result<()> {
        let Self { tx, schema } = self;
        let dialect = tx.dialect();
        if dialect == Dialect::Postgres {
            // Two openers upgrade once: the second waits, then finds the work done.
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtext('coqui_db_schema'), hashtext(current_schema()))",
                &[],
            )?;
        }
        add_bookkeeping(tx)?;
        derived::refuse_unsupported(tx, &schema.tables)?;
        let (stored, adopted) = match stored_version(tx, &schema.name)? {
            Some(version) => (version, false),
            None => match adopted_at(tx, schema)? {
                Some(version) => (version, true),
                None => return make_new(tx, schema),
            },
        };
        if stored > schema.version {
            return Err(Error::new(
                ErrorKind::SchemaNewer,
                format!(
                    "the records of schema {} are at version {stored}; this build knows versions \
                     up to {}",
                    schema.name, schema.version
                ),
            ));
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
        refuse_case_twins(tx, schema)?;
        add_counters(tx, schema)?;
        stamp_counters(tx, schema, false)?;
        check_present(tx, schema)?;
        make_objects(tx, schema, adopted || stored < schema.version)
    }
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
fn refuse_case_twins(tx: &mut Transaction<'_>, schema: &RecordSchema) -> Result<()> {
    for def in &schema.tables {
        refuse_case_twin(tx, &def.name)?;
    }
    Ok(())
}

/// Makes the indexes and views the schema declares: each one the database lacks, and, when this
/// open moved the schema's version (`moved`), each whose statement changed since the schema made
/// it. A changed one at the version that made it, and a name the database holds that the schema
/// did not make, are `SchemaLacking`: nothing is kept stale or skipped without a word.
fn make_objects(tx: &mut Transaction<'_>, schema: &RecordSchema, moved: bool) -> Result<()> {
    let statements = schema.objects.of(tx.dialect());
    if statements.is_empty() {
        return Ok(());
    }
    if !names(tx, &Catalog::Tables)?.contains(OBJECTS) {
        tx.batch(&format!(
            "CREATE TABLE {OBJECTS} (schema_name TEXT NOT NULL, name TEXT NOT NULL, \
             digest TEXT NOT NULL, PRIMARY KEY (schema_name, name))"
        ))?;
    }
    let made: BTreeMap<String, String> = tx
        .query(
            &format!("SELECT name, digest FROM {OBJECTS} WHERE schema_name = $1"),
            &[Value::from(schema.name.as_str())],
        )?
        .iter()
        .map(|row| Ok((row.text(0)?, row.text(1)?)))
        .collect::<Result<_>>()?;
    let indexes = spelled(tx, &Catalog::Indexes)?;
    let views = spelled(tx, &Catalog::Views)?;
    let held = |name: &str| {
        indexes
            .iter()
            .chain(&views)
            .find(|held| held.eq_ignore_ascii_case(name))
            .cloned()
    };
    let digests: Vec<String> = statements
        .iter()
        .map(|statement| digest(&statement.text))
        .collect();
    let mut lacking = Vec::new();
    let mut changed = Vec::new();
    for (position, statement) in statements.iter().enumerate() {
        let name = &statement.creates;
        if held(name).is_none() {
            continue;
        }
        match made.get(name) {
            None => lacking.push(format!(
                "{name}, which the database holds and the schema did not make (drop it, or let \
                 a copy's dropping name it)"
            )),
            Some(digest) if *digest == digests[position] => {}
            Some(_) if moved => changed.push(position),
            Some(_) => lacking.push(format!(
                "{name} as declared, which differs from the one made at this version (a changed \
                 object needs a new version)"
            )),
        }
    }
    if !lacking.is_empty() {
        return Err(Error::new(
            ErrorKind::SchemaLacking,
            format!(
                "the records do not hold the objects version {} of the schema {} declares: {}",
                schema.version,
                schema.name,
                lacking.join("; ")
            ),
        ));
    }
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
            tx.batch(&format!("DROP {kind} IF EXISTS {}", quote(&name)))?;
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
fn digest(statement: &str) -> String {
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

/// Makes the tables that keep each schema's version and each table's revision, where missing.
/// A counter carries the version of its schema, which the writers of the table check; a
/// database an earlier build kept gains the column, filled from each schema's kept version.
fn add_bookkeeping(tx: &mut Transaction<'_>) -> Result<()> {
    let int = int_type(tx.dialect());
    let tables = names(tx, &Catalog::Tables)?;
    if !tables.contains(VERSION_TABLE) {
        tx.batch(&format!(
            "CREATE TABLE {VERSION_TABLE} (name TEXT PRIMARY KEY, version {int} NOT NULL)"
        ))?;
    }
    if !tables.contains(REVISIONS) {
        tx.batch(&format!(
            "CREATE TABLE {REVISIONS} (tbl TEXT PRIMARY KEY, owner TEXT NOT NULL, \
             revision {int} NOT NULL, version {int})"
        ))?;
    } else if !columns(tx, REVISIONS)?.contains_key("version") {
        tx.batch(&format!("ALTER TABLE {REVISIONS} ADD COLUMN version {int}"))?;
        tx.execute(
            &format!(
                "UPDATE {REVISIONS} SET version = (SELECT s.version FROM {VERSION_TABLE} s \
                 WHERE s.name = {REVISIONS}.owner)"
            ),
            &[],
        )?;
    }
    Ok(())
}

/// The version the schema `name` was brought to, if any.
fn stored_version(tx: &mut Transaction<'_>, name: &str) -> Result<Option<i64>> {
    tx.query(
        &format!("SELECT version FROM {VERSION_TABLE} WHERE name = $1"),
        &[Value::from(name)],
    )?
    .first()
    .map(|row| row.int(0))
    .transpose()
}

/// The version a database the schema has never opened is at, when it holds a table the schema
/// says an existing database holds.
fn adopted_at(tx: &mut Transaction<'_>, schema: &RecordSchema) -> Result<Option<i64>> {
    let Some((version, known)) = &schema.existing else {
        return Ok(None);
    };
    let tables = names(tx, &Catalog::Tables)?;
    Ok(known
        .iter()
        .any(|table| tables.contains(&table.to_ascii_lowercase()))
        .then_some(*version))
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

fn make_new(tx: &mut Transaction<'_>, schema: &RecordSchema) -> Result<()> {
    let dialect = tx.dialect();
    refuse_case_twins(tx, schema)?;
    let tables = names(tx, &Catalog::Tables)?;
    let indexes = names(tx, &Catalog::Indexes)?;
    // A table already there under a declared name was made by someone else: it is checked
    // below, never altered.
    for def in &schema.tables {
        if !tables.contains(&def.name.to_ascii_lowercase()) {
            tx.batch(&create_table(def, &def.name, dialect))?;
            create_indexes(tx, def, &indexes)?;
            make_uniques(tx, def)?;
            derived::make_all(tx, def, false)?;
        }
    }
    record(tx, &schema.name, schema.version)?;
    add_counters(tx, schema)?;
    stamp_counters(tx, schema, false)?;
    check_present(tx, schema)?;
    make_objects(tx, schema, true)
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

/// Gives each table its revision counter, owned by the schema, where it has none; refuses a
/// table another schema owns.
fn add_counters(tx: &mut Transaction<'_>, schema: &RecordSchema) -> Result<()> {
    for def in &schema.tables {
        add_counter(tx, &def.name, &schema.name)?;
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
        if other != owner {
            return Err(Error::usage(format!(
                "table {table} belongs to the record schema {other}, and the schema {owner} \
                 declares it too: a table belongs to one schema"
            )));
        }
        return Ok(());
    }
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
        Some(twin) => Err(Error::usage(format!(
            "table {table} differs only by letter case from table {twin} in the database: name \
             a table one way"
        ))),
        None => Ok(()),
    }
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
        (Dialect::Postgres, Catalog::Views) => {
            "SELECT c.relname::text FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = current_schema() AND c.relkind IN ('v', 'm')"
        }
        (_, Catalog::Views) => "SELECT name FROM sqlite_master WHERE type = 'view'",
        (_, Catalog::Sequences) => "SELECT name FROM sqlite_master WHERE 0 = 1",
        (_, Catalog::Tables) => "SELECT name FROM sqlite_master WHERE type = 'table'",
        (_, Catalog::Indexes) => "SELECT name FROM sqlite_master WHERE type = 'index'",
    };
    tx.query(sql, &[])?.iter().map(|row| row.text(0)).collect()
}

/// A column as the database keeps it.
pub(super) struct StoredColumn {
    /// PostgreSQL's type name (`int8`, `text`, ...; `timestamptz` of microseconds, and
    /// `timestamptz(n)` of fewer digits), or the SQLite type affinity (`INTEGER`, `TEXT`,
    /// `BLOB`, `REAL`, `NUMERIC`).
    pub(super) kind: String,
    not_null: bool,
    /// PostgreSQL's collation of a text column; empty otherwise.
    collation: String,
}

/// The columns of the table `table`, by their names in lower case.
pub(super) fn columns(
    tx: &mut Transaction<'_>,
    table: &str,
) -> Result<BTreeMap<String, StoredColumn>> {
    let postgres = tx.dialect() == Dialect::Postgres;
    let sql = if postgres {
        "SELECT a.attname::text, t.typname::text, a.attnotnull, \
         COALESCE(co.collname::text, ''), a.atttypmod FROM pg_catalog.pg_attribute a \
         JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_catalog.pg_type t ON t.oid = a.atttypid \
         LEFT JOIN pg_catalog.pg_collation co ON co.oid = a.attcollation \
         WHERE n.nspname = current_schema() AND c.relname::text = $1 \
         AND a.attnum > 0 AND NOT a.attisdropped"
    } else {
        "SELECT name, type, \"notnull\", '', -1 FROM pragma_table_info($1)"
    };
    tx.query(sql, &[Value::from(table)])?
        .iter()
        .map(|row| {
            let declared = row.text(1)?;
            let modifier = row.int(4)?;
            let column = StoredColumn {
                kind: match declared.as_str() {
                    // -1 is the type's own precision, six digits.
                    "timestamptz" if postgres && !matches!(modifier, -1 | 6) => {
                        format!("timestamptz({modifier})")
                    }
                    _ if postgres => declared,
                    _ => sqlite_affinity(&declared).to_owned(),
                },
                not_null: row.int(2)? != 0,
                collation: row.text(3)?,
            };
            Ok((row.text(0)?.to_ascii_lowercase(), column))
        })
        .collect()
}

/// The type affinity SQLite gives a column declared as `declared`
/// (<https://sqlite.org/datatype3.html>, "Determination of Column Affinity").
fn sqlite_affinity(declared: &str) -> &'static str {
    let declared = declared.to_ascii_uppercase();
    if declared.contains("INT") {
        "INTEGER"
    } else if ["CHAR", "CLOB", "TEXT"]
        .iter()
        .any(|t| declared.contains(t))
    {
        "TEXT"
    } else if declared.is_empty() || declared.contains("BLOB") {
        "BLOB"
    } else if ["REAL", "FLOA", "DOUB"]
        .iter()
        .any(|t| declared.contains(t))
    {
        "REAL"
    } else {
        "NUMERIC"
    }
}

/// The stored types a column of `kind` reads and writes as this crate needs.
fn accepted(kind: ColumnKind, dialect: Dialect) -> &'static [&'static str] {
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
        ColumnKind::Bytes | ColumnKind::Nested if postgres => &["bytea"],
        ColumnKind::Bytes | ColumnKind::Nested => &["BLOB"],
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

/// A unique constraint or unique index a table holds, of plain columns, on every row, checked
/// at once and with empty values distinct: one a declared unique can be.
pub(super) struct HeldUnique {
    pub(super) name: String,
    /// Its SQL columns, in order, in lower case.
    pub(super) columns: Vec<String>,
    /// PostgreSQL: a constraint, rather than an index alone.
    constraint: bool,
    /// SQLite: the index of a UNIQUE in the table's statement, which cannot be renamed or
    /// dropped.
    automatic: bool,
}

/// The unique constraints and unique indexes of `table` a declared unique can be, its key aside.
pub(super) fn held_uniques(tx: &mut Transaction<'_>, table: &str) -> Result<Vec<HeldUnique>> {
    if tx.dialect() == Dialect::Postgres {
        // Column names joined by a control character, which no declared name holds.
        return tx
            .query(
                "SELECT i.relname::text, EXISTS (SELECT 1 FROM pg_catalog.pg_constraint con \
                   WHERE con.conindid = x.indexrelid AND con.conrelid = x.indrelid \
                   AND con.contype = 'u'), \
                 (SELECT string_agg(a.attname::text, chr(31) ORDER BY k.o) \
                   FROM unnest(x.indkey::int2[]) WITH ORDINALITY AS k(n, o) \
                   JOIN pg_catalog.pg_attribute a ON a.attrelid = x.indrelid AND a.attnum = k.n) \
                 FROM pg_catalog.pg_index x \
                 JOIN pg_catalog.pg_class t ON t.oid = x.indrelid \
                 JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace \
                 JOIN pg_catalog.pg_class i ON i.oid = x.indexrelid \
                 WHERE n.nspname = current_schema() AND t.relname::text = $1 \
                 AND x.indisunique AND NOT x.indisprimary AND x.indimmediate \
                 AND x.indpred IS NULL AND x.indexprs IS NULL AND x.indnatts = x.indnkeyatts \
                 AND NOT COALESCE((to_jsonb(x) ->> 'indnullsnotdistinct')::bool, false)",
                &[Value::from(table)],
            )?
            .iter()
            .map(|row| {
                Ok(HeldUnique {
                    name: row.text(0)?,
                    constraint: row.int(1)? != 0,
                    columns: row
                        .opt_text(2)?
                        .unwrap_or_default()
                        .split('\u{1f}')
                        .map(str::to_ascii_lowercase)
                        .collect(),
                    automatic: false,
                })
            })
            .collect();
    }
    let mut held = Vec::new();
    let listed = tx.query(
        "SELECT name, origin FROM pragma_index_list($1) \
         WHERE \"unique\" = 1 AND origin <> 'pk' AND partial = 0",
        &[Value::from(table)],
    )?;
    for index in listed {
        let name = index.text(0)?;
        let columns: Option<Vec<String>> = tx
            .query(
                "SELECT name FROM pragma_index_info($1) ORDER BY seqno",
                &[Value::from(name.as_str())],
            )?
            .iter()
            .map(|column| match column.get(0) {
                Some(Value::Text(name)) => Some(name.to_ascii_lowercase()),
                _ => None,
            })
            .collect();
        if let Some(columns) = columns {
            held.push(HeldUnique {
                automatic: index.text(1)? == "u",
                name,
                columns,
                constraint: false,
            });
        }
    }
    Ok(held)
}

/// The SQL columns `unique` of `def` is on, in order, in lower case.
pub(super) fn unique_sql_columns(def: &Def, unique: &super::table::Unique) -> Vec<String> {
    def.stored_columns(&unique.columns)
        .iter()
        .map(|name| name.to_ascii_lowercase())
        .collect()
}

/// What a table holds of a declared unique.
pub(super) enum Taken {
    /// It, by its name, on its columns, or one on its columns taken and renamed.
    Same,
    /// One of its name on other columns.
    Differs,
    /// Nothing of its name or its columns.
    Missing,
}

/// Finds the declared `unique` of `def` in the database: by its name, or else one of the same
/// columns under another name, which is renamed to it. SQLite cannot rename the index of a
/// UNIQUE in a table's statement: the declared index is made beside it.
pub(super) fn take_unique(
    tx: &mut Transaction<'_>,
    def: &Def,
    unique: &super::table::Unique,
) -> Result<Taken> {
    let held = held_uniques(tx, &def.name)?;
    let wanted = unique_sql_columns(def, unique);
    if let Some(found) = held
        .iter()
        .find(|held| held.name.eq_ignore_ascii_case(&unique.name))
    {
        return Ok(if found.columns == wanted {
            Taken::Same
        } else {
            Taken::Differs
        });
    }
    // One the table declares under its own name is that one's, never this one's.
    let Some(found) = held.iter().find(|held| {
        held.columns == wanted
            && !def
                .uniques
                .iter()
                .any(|other| other.name.eq_ignore_ascii_case(&held.name))
    }) else {
        return Ok(Taken::Missing);
    };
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
    Ok(Taken::Same)
}

/// The statement that makes `unique` on `def`'s table.
fn unique_statement(def: &Def, unique: &super::table::Unique, dialect: Dialect) -> String {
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
    match take_unique(tx, def, unique)? {
        Taken::Same => return Ok(()),
        // The open's check names it.
        Taken::Differs => return Ok(()),
        Taken::Missing => {}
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
    Ok(counters(tx)?
        .into_iter()
        .find(|(counted, _)| counted.eq_ignore_ascii_case(table))
        .map(|(_, owner)| owner))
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

/// Whether the database assigns `column` of `table` as [`Table::assigned_key`] declares it: an
/// identity or a column with a sequence of its own on PostgreSQL, AUTOINCREMENT on SQLite.
///
/// [`Table::assigned_key`]: super::Table::assigned_key
fn assigns(tx: &mut Transaction<'_>, table: &str, column: &str) -> Result<bool> {
    if tx.dialect() == Dialect::Postgres {
        let row = tx.query_opt(
            "SELECT pg_get_serial_sequence($1, $2) IS NOT NULL",
            &[Value::from(quote(table)), Value::from(column)],
        )?;
        return Ok(row.map(|row| row.int(0)).transpose()?.unwrap_or(0) != 0);
    }
    let row = tx.query_opt(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = $1 COLLATE NOCASE",
        &[Value::from(table)],
    )?;
    let text = row.map(|row| row.opt_text(0)).transpose()?.flatten();
    Ok(text.is_some_and(|text| text.to_ascii_uppercase().contains("AUTOINCREMENT")))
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

/// Why the instant `column` of `def` (at `index`), as the database keeps it in the columns
/// `have`, is not as declared, if it is not: an earlier layout, the other instant kind, another
/// type or nullability.
fn instant_unlike(
    tx: &mut Transaction<'_>,
    def: &Def,
    index: usize,
    have: &BTreeMap<String, StoredColumn>,
) -> Result<Vec<String>> {
    let dialect = tx.dialect();
    let column = &def.columns[index];
    let (name, table) = (column.name(), def.name.as_str());
    let Some(stored) = have.get(&name.to_ascii_lowercase()) else {
        return Ok(vec![format!("column {name} of table {table}")]);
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
            return Ok(earlier(format!("in one column of {}", stored.kind)));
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
        return Ok(found);
    }
    if beside.is_some() {
        return Ok(earlier(format!(
            "as a TimeSpec, its nanoseconds in {nanoseconds}"
        )));
    }
    let microseconds = match dialect {
        Dialect::Postgres => stored.kind.starts_with("timestamptz"),
        _ => stored.kind == "INTEGER" && keeps_microseconds(tx, table, name)?,
    };
    if !microseconds && !stored.kind.starts_with("timestamptz") {
        let what = if stored.kind == "INTEGER" {
            "in an INTEGER without this crate's range check, which may be the nanoseconds since \
             1970 an earlier layout kept"
                .to_owned()
        } else {
            format!("in one column of {}", stored.kind)
        };
        return Ok(earlier(what));
    }
    Ok(
        unlike(dialect, table, name, column.kind(), nullable, key, stored)
            .into_iter()
            .collect(),
    )
}

/// Whether the SQLite table `table` is `STRICT`, so a column takes only values of its type.
fn strict(tx: &mut Transaction<'_>, table: &str) -> Result<bool> {
    let row = tx.query_opt(
        "SELECT strict FROM pragma_table_list($1)",
        &[Value::from(table)],
    )?;
    Ok(row.map(|row| row.int(0)).transpose()?.unwrap_or(0) != 0)
}

/// Refuses a database that lacks a table, column or index the schema declares, or keeps a
/// column otherwise than declared: of another type, collation or nullability, or an instant in
/// an earlier layout or as the other kind; on SQLite, a table holding an instant column must be
/// `STRICT`.
fn check_present(tx: &mut Transaction<'_>, schema: &RecordSchema) -> Result<()> {
    let dialect = tx.dialect();
    let tables = names(tx, &Catalog::Tables)?;
    let indexes = names(tx, &Catalog::Indexes)?;
    let mut lacking = Vec::new();
    for def in &schema.tables {
        if !tables.contains(&def.name.to_ascii_lowercase()) {
            lacking.push(format!("table {}", def.name));
            continue;
        }
        let have = columns(tx, &def.name)?;
        for (index, column) in def.columns.iter().enumerate() {
            if is_instant(column.kind()) {
                lacking.extend(instant_unlike(tx, def, index, &have)?);
                continue;
            }
            match have.get(&column.name().to_ascii_lowercase()) {
                None => lacking.push(format!("column {} of table {}", column.name(), def.name)),
                Some(stored) => lacking.extend(unlike(
                    dialect,
                    &def.name,
                    column.name(),
                    column.kind(),
                    column.is_nullable(),
                    def.is_key(index),
                    stored,
                )),
            }
        }
        let instants: Vec<&str> = def
            .columns
            .iter()
            .filter(|column| is_instant(column.kind()))
            .map(Column::name)
            .collect();
        if dialect == Dialect::Sqlite && !instants.is_empty() && !strict(tx, &def.name)? {
            lacking.push(format!(
                "table {} is not STRICT, which its instant columns ({}) need: SQL could write a \
                 real number there",
                def.name,
                instants.join(", ")
            ));
        }
        if let Some(index) = def.assigned() {
            let name = def.columns[index].name();
            if have.contains_key(&name.to_ascii_lowercase()) && !assigns(tx, &def.name, name)? {
                lacking.push(format!(
                    "column {name} of table {} is not assigned by the database",
                    def.name
                ));
            }
        }
        for unique in &def.uniques {
            let wanted = unique_sql_columns(def, unique);
            match take_unique(tx, def, unique)? {
                Taken::Same => {}
                Taken::Differs => lacking.push(format!(
                    "unique constraint {} of table {} as declared, on {}: the database holds one \
                     of that name otherwise",
                    unique.name,
                    def.name,
                    wanted.join(", ")
                )),
                Taken::Missing => lacking.push(format!(
                    "unique constraint {} on {} of table {}",
                    unique.name,
                    wanted.join(", "),
                    def.name
                )),
            }
        }
        lacking.extend(derived::lacking(tx, def)?);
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
            if !indexes.contains(&index_name(def, index)) {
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
