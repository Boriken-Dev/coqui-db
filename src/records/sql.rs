// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Records on SQLite and PostgreSQL: what each column kind is called, the statements that read
//! and write rows, and bringing a database up to a record schema.

use alloc::collections::{BTreeMap, BTreeSet};
use core::fmt::Write as _;

use super::clause;
use super::copy;
use super::filter::{self, Filter, Node, Op, Order, column_kind};
use super::row;
use super::schema::{RecordSchema, Step, StepKind};
use super::table::{ColumnKind, Def, Index, REVISION};
use crate::database::Database;
use crate::dialect::Dialect;
use crate::error::{Error, ErrorKind, Result};
use crate::lex::{Brackets, Skipped, skip};
use crate::schema::parse::Made;
use crate::transaction::Transaction;
use crate::value::{Row, Value};

/// The table holding the version each record schema was brought to, by the schema's name.
pub(crate) const VERSION_TABLE: &str = "coqui_db_schema";
/// The table holding each record table's revision counter and the schema that owns it.
pub(crate) const REVISIONS: &str = "coqui_db_revisions";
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
}

/// `name` as a quoted SQL name, so any name a table allows is kept as it is.
pub(super) fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// What `dialect` calls a column of `kind`. PostgreSQL text compares by its bytes (`"C"`), as
/// SQLite's does, so a filter and an order answer the same on both.
fn sql_type(kind: ColumnKind, dialect: Dialect) -> &'static str {
    let postgres = dialect == Dialect::Postgres;
    match kind {
        ColumnKind::Int if postgres => "BIGINT",
        ColumnKind::Bool if postgres => "BOOLEAN",
        ColumnKind::Int | ColumnKind::Bool => "INTEGER",
        ColumnKind::Timestamp if postgres => "BIGINT",
        ColumnKind::Timestamp => "INTEGER",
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
    parts.extend(
        index
            .columns
            .iter()
            .map(|column| def.columns[*column].name()),
    );
    let only = index
        .only
        .as_ref()
        .map(|only| written(def, only, Dialect::Sqlite));
    if let Some(only) = &only {
        parts.extend(["where", only]);
    }
    made_name("coqui_ix_", &parts)
}

/// `node` as SQL with its values written in place, as an index's condition holds them.
pub(super) fn written(def: &Def, node: &Node, dialect: Dialect) -> String {
    render(def, node, dialect, &mut Place::Written)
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
        let _ = write!(
            sql,
            "{} {}{constraint}, ",
            quote(column.name()),
            sql_type(column.kind(), dialect),
        );
    }
    if assigned.is_some() && dialect == Dialect::Sqlite {
        let _ = write!(
            sql,
            "{} INTEGER NOT NULL DEFAULT 0) STRICT",
            quote(REVISION)
        );
        return sql;
    }
    let key: Vec<String> = def
        .key
        .iter()
        .map(|index| quote(def.columns[*index].name()))
        .collect();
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
        let name = index_name(def, index);
        if present.contains(&name.to_ascii_lowercase()) {
            continue;
        }
        let columns: Vec<String> = index
            .columns
            .iter()
            .map(|column| quote(def.columns[*column].name()))
            .collect();
        let only = index.only.as_ref().map_or_else(String::new, |only| {
            format!(" WHERE {}", written(def, only, tx.dialect()))
        });
        tx.batch(&format!(
            "CREATE INDEX IF NOT EXISTS {} ON {} ({}){only}",
            quote(&name),
            quote(&def.name),
            columns.join(", ")
        ))?;
    }
    Ok(())
}

fn columns_list(def: &Def) -> String {
    let mut names: Vec<String> = def.columns.iter().map(|c| quote(c.name())).collect();
    names.push(quote(REVISION));
    names.join(", ")
}

/// `"k1" = $n AND "k2" = $n+1 …`, the key's values pushed onto `params`.
fn key_condition(def: &Def, key: &[Value], params: &mut Vec<Value>) -> String {
    let mut parts = Vec::with_capacity(key.len());
    for (part, index) in key.iter().zip(&def.key) {
        params.push(part.clone());
        parts.push(format!(
            "{} = ${}",
            quote(def.columns[*index].name()),
            params.len()
        ));
    }
    parts.join(" AND ")
}

/// A row as stored, split into its columns and its revision.
fn split(row: Row) -> Result<(Vec<Value>, i64)> {
    let mut values = row.into_values();
    match values.pop() {
        Some(Value::Int(revision)) => Ok((values, revision)),
        _ => Err(Error::invalid_data("a stored row has no revision")),
    }
}

/// Moves `table`'s revision counter on by one and answers it.
pub(crate) fn bump(sql: &mut dyn Sql, table: &str) -> Result<i64> {
    let rows = sql.query(
        &format!(
            "UPDATE {REVISIONS} SET revision = revision + 1 WHERE tbl = $1 RETURNING revision"
        ),
        &[Value::from(table)],
    )?;
    rows.first()
        .map(|row| row.int(0))
        .transpose()?
        .ok_or_else(|| Error::invalid_data(format!("table {table} has no revision counter")))
}

/// Takes `table`'s counter to the end of the transaction without moving it, as `bump` takes it:
/// every write takes the counter before any row of its table, so two writers never hold one each.
/// SQLite admits one writer at a time and needs no lock.
pub(crate) fn hold(sql: &mut dyn Sql, table: &str) -> Result<()> {
    if sql.dialect() == Dialect::Postgres {
        sql.query(
            &format!("SELECT revision FROM {REVISIONS} WHERE tbl = $1 FOR UPDATE"),
            &[Value::from(table)],
        )?;
    }
    Ok(())
}

/// Writes `cells` as a row of `def` in the table `name` (`def`'s own, or one a copy fills),
/// stamped `revision`: replacing the row of its key when `replace`, else leaving it. Answers
/// the rows written.
pub(crate) fn insert(
    sql: &mut dyn Sql,
    def: &Def,
    name: &str,
    cells: &[Value],
    revision: i64,
    replace: bool,
) -> Result<u64> {
    let mut params = cells.to_vec();
    params.push(Value::Int(revision));
    let places: Vec<String> = (1..=params.len()).map(|n| format!("${n}")).collect();
    let key: Vec<String> = def
        .key
        .iter()
        .map(|index| quote(def.columns[*index].name()))
        .collect();
    let mut statement = format!(
        "INSERT INTO {} ({}) VALUES ({}) ON CONFLICT ({}) DO ",
        quote(name),
        columns_list(def),
        places.join(", "),
        key.join(", ")
    );
    if replace {
        let set: Vec<String> = def
            .columns
            .iter()
            .enumerate()
            .filter(|(index, _)| !def.is_key(*index))
            .map(|(_, column)| column.name())
            .chain([REVISION])
            .map(|name| format!("{0} = excluded.{0}", quote(name)))
            .collect();
        let _ = write!(statement, "UPDATE SET {}", set.join(", "));
    } else {
        statement.push_str("NOTHING");
    }
    sql.execute(&statement, &params)
}

/// Adds `cells` as a row of `def`, stamped `revision`, leaving its assigned key to the database;
/// answers the key assigned.
pub(crate) fn insert_assigned(
    sql: &mut dyn Sql,
    def: &Def,
    assigned: usize,
    cells: &[Value],
    revision: i64,
) -> Result<i64> {
    let mut names = Vec::with_capacity(cells.len());
    let mut params = Vec::with_capacity(cells.len());
    for (index, column) in def.columns.iter().enumerate() {
        if index != assigned {
            names.push(quote(column.name()));
            params.push(cells[index].clone());
        }
    }
    names.push(quote(REVISION));
    params.push(Value::Int(revision));
    let places: Vec<String> = (1..=params.len()).map(|n| format!("${n}")).collect();
    let statement = format!(
        "INSERT INTO {} ({}) VALUES ({}) RETURNING {}",
        quote(&def.name),
        names.join(", "),
        places.join(", "),
        quote(def.columns[assigned].name())
    );
    sql.query(&statement, &params)?
        .first()
        .map(|row| row.int(0))
        .transpose()?
        .ok_or_else(|| Error::invalid_data(format!("table {} assigned no key", def.name)))
}

/// Moves the sequence that assigns `column` of `table` past `key`, so no row is assigned a key
/// one was given. SQLite's AUTOINCREMENT does this itself; on PostgreSQL an identity does not.
pub(crate) fn assign_past(sql: &mut dyn Sql, table: &str, column: &str, key: i64) -> Result<()> {
    match sql.dialect() {
        Dialect::Postgres => {
            // Writers of one table queue on its revision counter, so the reading and the moving
            // are not raced by another writer through the store.
            sql.query(
                "SELECT setval(pg_get_serial_sequence($1, $2), $3::bigint) \
                 WHERE $3::bigint > COALESCE(pg_sequence_last_value(\
                 pg_get_serial_sequence($1, $2)::regclass), 0)",
                &[
                    Value::from(quote(table)),
                    Value::from(column),
                    Value::Int(key),
                ],
            )?;
        }
        _ => {
            // A table made with AUTOINCREMENT has a row here once it has held one.
            let params = [Value::from(table), Value::Int(key)];
            sql.execute(
                "UPDATE sqlite_sequence SET seq = $2 WHERE name = $1 AND seq < $2",
                &params,
            )?;
            sql.execute(
                "INSERT INTO sqlite_sequence (name, seq) SELECT $1, $2 \
                 WHERE NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = $1)",
                &params,
            )?;
        }
    }
    Ok(())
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

pub(crate) fn get(
    sql: &mut dyn Sql,
    def: &Def,
    key: &[Value],
) -> Result<Option<(Vec<Value>, i64)>> {
    let mut params = Vec::new();
    let condition = key_condition(def, key, &mut params);
    let statement = format!(
        "SELECT {} FROM {} WHERE {condition}",
        columns_list(def),
        quote(&def.name)
    );
    sql.query(&statement, &params)?
        .into_iter()
        .next()
        .map(split)
        .transpose()
}

/// Writes `cells` over the row of `key` when its revision is `expected`, stamping `revision`;
/// answers the rows written.
pub(crate) fn update_if(
    sql: &mut dyn Sql,
    def: &Def,
    key: &[Value],
    expected: i64,
    cells: &[Value],
    revision: i64,
) -> Result<u64> {
    let mut params = Vec::new();
    let mut set = Vec::new();
    for (index, column) in def.columns.iter().enumerate() {
        if !def.is_key(index) {
            params.push(cells[index].clone());
            set.push(format!("{} = ${}", quote(column.name()), params.len()));
        }
    }
    params.push(Value::Int(revision));
    set.push(format!("{} = ${}", quote(REVISION), params.len()));
    let condition = key_condition(def, key, &mut params);
    params.push(Value::Int(expected));
    let statement = format!(
        "UPDATE {} SET {} WHERE {condition} AND {} = ${}",
        quote(&def.name),
        set.join(", "),
        quote(REVISION),
        params.len()
    );
    sql.execute(&statement, &params)
}

/// Removes the rows of `def` a checked `filter` answers; answers how many.
pub(crate) fn delete_where(sql: &mut dyn Sql, def: &Def, filter: &Filter) -> Result<u64> {
    let mut params = Vec::new();
    let condition = condition(def, &filter.0, sql.dialect(), &mut params);
    sql.execute(
        &format!("DELETE FROM {} WHERE {condition}", quote(&def.name)),
        &params,
    )
}

pub(crate) fn delete(sql: &mut dyn Sql, def: &Def, key: &[Value]) -> Result<u64> {
    let mut params = Vec::new();
    let condition = key_condition(def, key, &mut params);
    sql.execute(
        &format!("DELETE FROM {} WHERE {condition}", quote(&def.name)),
        &params,
    )
}

pub(crate) fn find(
    sql: &mut dyn Sql,
    def: &Def,
    filter: &Filter,
    order: &Order,
    limit: usize,
) -> Result<Vec<(Vec<Value>, i64)>> {
    let mut params = Vec::new();
    let condition = condition(def, &filter.0, sql.dialect(), &mut params);
    let mut by: Vec<String> = order
        .0
        .iter()
        .map(|(column, descending)| {
            if *descending {
                format!("{} DESC NULLS LAST", quote(column))
            } else {
                format!("{} ASC NULLS FIRST", quote(column))
            }
        })
        .collect();
    by.extend(
        def.key
            .iter()
            .map(|index| format!("{} ASC", quote(def.columns[*index].name()))),
    );
    params.push(Value::from(limit));
    let statement = format!(
        "SELECT {} FROM {} WHERE {condition} ORDER BY {} LIMIT ${}",
        columns_list(def),
        quote(&def.name),
        by.join(", "),
        params.len()
    );
    sql.query(&statement, &params)?
        .into_iter()
        .map(split)
        .collect()
}

pub(crate) fn count(sql: &mut dyn Sql, def: &Def, filter: &Filter) -> Result<u64> {
    let mut params = Vec::new();
    let condition = condition(def, &filter.0, sql.dialect(), &mut params);
    let statement = format!(
        "SELECT count(*) FROM {} WHERE {condition}",
        quote(&def.name)
    );
    let counted = sql
        .query(&statement, &params)?
        .first()
        .map(|row| row.int(0))
        .transpose()?
        .unwrap_or(0);
    Ok(u64::try_from(counted).unwrap_or(0))
}

/// A checked filter as SQL, its values pushed onto `params`.
fn condition(def: &Def, node: &Node, dialect: Dialect, params: &mut Vec<Value>) -> String {
    render(def, node, dialect, &mut Place::Sent(params))
}

/// Where a filter's values go: sent as parameters, or written into the text.
enum Place<'a> {
    Sent(&'a mut Vec<Value>),
    Written,
}

impl Place<'_> {
    /// The text that stands for `value` of a column of kind `kind`: an instant given as text is
    /// its nanoseconds, as the column holds it, so integers compare in the instants' order.
    fn put(&mut self, value: &Value, kind: ColumnKind, dialect: Dialect) -> String {
        let value = match (kind, value) {
            (ColumnKind::Real, Value::Int(number)) => Value::Real(*number as f64),
            (ColumnKind::Timestamp, Value::Text(text)) => {
                filter::nanoseconds_in(text).map_or_else(|| value.clone(), Value::Int)
            }
            _ => value.clone(),
        };
        match self {
            Place::Sent(params) => {
                params.push(value);
                format!("${}", params.len())
            }
            Place::Written => literal(&value, kind, dialect),
        }
    }
}

/// `value` written as SQL. A number that is not finite was refused when the index was declared.
fn literal(value: &Value, kind: ColumnKind, dialect: Dialect) -> String {
    let postgres = dialect == Dialect::Postgres;
    match value {
        Value::Null => "NULL".to_owned(),
        Value::Int(flag) if kind == ColumnKind::Bool && postgres => {
            if *flag == 0 { "FALSE" } else { "TRUE" }.to_owned()
        }
        Value::Int(number) => number.to_string(),
        Value::Real(number) => format!("{number:?}"),
        Value::Text(text) => format!("'{}'", text.replace('\'', "''")),
        Value::Bytes(bytes) => {
            let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
            if postgres {
                format!("'\\x{hex}'::bytea")
            } else {
                format!("X'{hex}'")
            }
        }
    }
}

fn render(def: &Def, node: &Node, dialect: Dialect, place: &mut Place<'_>) -> String {
    let kind = |column: &str| column_kind(def, column).unwrap_or(ColumnKind::Nested);
    match node {
        Node::All => "1 = 1".to_owned(),
        Node::Compare(column, op, value) => {
            let op = match op {
                Op::Eq => "=",
                Op::Ne => "<>",
                Op::Lt => "<",
                Op::Le => "<=",
                Op::Gt => ">",
                Op::Ge => ">=",
            };
            format!(
                "{} {op} {}",
                quote(column),
                place.put(value, kind(column), dialect)
            )
        }
        Node::In(_, values) if values.is_empty() => "1 = 0".to_owned(),
        Node::In(column, values) => {
            let places: Vec<String> = values
                .iter()
                .map(|value| place.put(value, kind(column), dialect))
                .collect();
            format!("{} IN ({})", quote(column), places.join(", "))
        }
        Node::IsNull(column) => format!("{} IS NULL", quote(column)),
        Node::Prefix(column, prefix) => {
            let at = place.put(&Value::from(prefix.as_str()), ColumnKind::Text, dialect);
            match dialect {
                Dialect::Postgres => format!("starts_with({}, {at})", quote(column)),
                _ => format!("substr({}, 1, length({at})) = {at}", quote(column)),
            }
        }
        Node::InSelect(column, select, given) => {
            // Refused in an index, the one place values are written, and by the filter's check
            // when outside what a clause of this store takes.
            let (Place::Sent(params), Ok(found)) = (place, clause::parameters(select, dialect))
            else {
                return "1 = 0".to_owned();
            };
            let by = u64::try_from(params.len()).unwrap_or(u64::MAX);
            let select = clause::shifted(select, &found, by);
            params.extend(given.iter().cloned());
            // The closing parenthesis on a line of its own: a second guard, after the check that
            // refuses comments, against a `--` that would hide it.
            format!("{} IN ({select}\n)", quote(column))
        }
        Node::And(left, right) => format!(
            "({} AND {})",
            render(def, left, dialect, place),
            render(def, right, dialect, place)
        ),
        Node::Or(left, right) => format!(
            "({} OR {})",
            render(def, left, dialect, place),
            render(def, right, dialect, place)
        ),
    }
}

/// Brings `database` up to `schema`: a database the schema has never opened is made as the
/// schema declares, or adopted at the version [`existing`](super::RecordSchemaBuilder::existing)
/// names; an older one runs the steps above its version; and either is refused when it does not
/// hold what the schema declares. One write transaction: a refused step leaves the database as
/// it was.
pub(crate) fn migrate(database: &Database, schema: &RecordSchema) -> Result<()> {
    database.write(|tx| Migration { tx, schema }.run())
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
            add_revision_columns(tx, schema)?;
        }
        refuse_case_twins(tx, schema)?;
        add_counters(tx, schema)?;
        check_present(tx, schema)?;
        make_objects(tx, schema, adopted || stored < schema.version)
    }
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
             revision {int} NOT NULL)"
        ))?;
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
        }
    }
    record(tx, &schema.name, schema.version)?;
    add_counters(tx, schema)?;
    check_present(tx, schema)?;
    make_objects(tx, schema, true)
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
struct StoredColumn {
    /// PostgreSQL's type name (`int8`, `text`, ...), or the SQLite type affinity
    /// (`INTEGER`, `TEXT`, `BLOB`, `REAL`, `NUMERIC`).
    kind: String,
    not_null: bool,
    /// PostgreSQL's collation of a text column; empty otherwise.
    collation: String,
}

/// The columns of the table `table`, by their names in lower case.
fn columns(tx: &mut Transaction<'_>, table: &str) -> Result<BTreeMap<String, StoredColumn>> {
    let postgres = tx.dialect() == Dialect::Postgres;
    let sql = if postgres {
        "SELECT a.attname::text, t.typname::text, a.attnotnull, \
         COALESCE(co.collname::text, '') FROM pg_catalog.pg_attribute a \
         JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_catalog.pg_type t ON t.oid = a.atttypid \
         LEFT JOIN pg_catalog.pg_collation co ON co.oid = a.attcollation \
         WHERE n.nspname = current_schema() AND c.relname::text = $1 \
         AND a.attnum > 0 AND NOT a.attisdropped"
    } else {
        "SELECT name, type, \"notnull\", '' FROM pragma_table_info($1)"
    };
    tx.query(sql, &[Value::from(table)])?
        .iter()
        .map(|row| {
            let declared = row.text(1)?;
            let column = StoredColumn {
                kind: if postgres {
                    declared
                } else {
                    sqlite_affinity(&declared).to_owned()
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
        ColumnKind::Timestamp if postgres => &["int8"],
        ColumnKind::Timestamp => &["INTEGER"],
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
    if !accepted(kind, dialect).contains(&stored.kind.as_str()) {
        return Some(format!(
            "column {name} of table {table} is {} where {} is needed",
            stored.kind,
            sql_type(kind, dialect)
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
        StepKind::AddIndex(..) => {
            let indexes = names(tx, &Catalog::Indexes)?;
            create_indexes(tx, def, &indexes)
        }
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

/// Adds column `index` of `def`, the rows already there taking its default.
fn add_column(tx: &mut Transaction<'_>, def: &Def, index: usize) -> Result<()> {
    let column = &def.columns[index];
    let dialect = tx.dialect();
    let default = row::default_cell(def, index)?;
    let table = quote(&def.name);
    let name = quote(column.name());
    let kind = sql_type(column.kind(), dialect);
    if dialect == Dialect::Postgres {
        tx.batch(&format!("ALTER TABLE {table} ADD COLUMN {name} {kind}"))?;
        if default != Value::Null {
            tx.execute(&format!("UPDATE {table} SET {name} = $1"), &[default])?;
        }
        if !column.is_nullable() {
            tx.batch(&format!(
                "ALTER TABLE {table} ALTER COLUMN {name} SET NOT NULL"
            ))?;
        }
        return Ok(());
    }
    // SQLite adds a column that may not be empty only with a constant default, written in the
    // statement itself.
    let mut statement = format!("ALTER TABLE {table} ADD COLUMN {name} {kind}");
    if default != Value::Null {
        let _ = write!(statement, " DEFAULT {}", sqlite_literal(&default)?);
    }
    if !column.is_nullable() {
        statement.push_str(" NOT NULL");
    }
    tx.batch(&statement)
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

/// Whether the SQLite table `table` is `STRICT`, so a column takes only values of its type.
fn strict(tx: &mut Transaction<'_>, table: &str) -> Result<bool> {
    let row = tx.query_opt(
        "SELECT strict FROM pragma_table_list($1)",
        &[Value::from(table)],
    )?;
    Ok(row.map(|row| row.int(0)).transpose()?.unwrap_or(0) != 0)
}

/// Refuses a database that lacks a table, column or index the schema declares, or keeps a
/// column otherwise than declared: of another type, collation or nullability; on SQLite, a
/// table holding a timestamp column must be `STRICT`.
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
            .filter(|column| column.kind() == ColumnKind::Timestamp)
            .map(super::table::Column::name)
            .collect();
        if dialect == Dialect::Sqlite && !instants.is_empty() && !strict(tx, &def.name)? {
            lacking.push(format!(
                "table {} is not STRICT, which its timestamp columns ({}) need: SQL could write a \
                 real number there, and a whole one would read as nanoseconds",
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
                let names: Vec<&str> = index
                    .columns
                    .iter()
                    .map(|c| def.columns[*c].name())
                    .collect();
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
