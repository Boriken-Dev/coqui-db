// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Records on SQLite and PostgreSQL: what each column kind is called, the statements that read
//! and write rows, and bringing a database up to a record schema.

use alloc::collections::BTreeSet;
use core::fmt::Write as _;

use super::filter::{Filter, Node, Op, Order, column_kind};
use super::row::{self, KeyGiven};
use super::schema::{RecordSchema, Step, StepKind};
use super::table::{ColumnKind, Def, REVISION};
use crate::database::Database;
use crate::dialect::Dialect;
use crate::error::{Error, ErrorKind, Result};
use crate::transaction::Transaction;
use crate::value::{Row, Value};

/// The table holding the version a database's records were brought to.
pub(crate) const VERSION_TABLE: &str = "coqui_db_schema";
/// The table holding each record table's revision counter.
pub(crate) const REVISIONS: &str = "coqui_db_revisions";

/// What the record layer asks of a transaction, so a record transaction holds any.
pub(crate) trait Sql {
    fn dialect(&self) -> Dialect;
    fn execute(&mut self, sql: &str, params: &[Value]) -> Result<u64>;
    fn query(&mut self, sql: &str, params: &[Value]) -> Result<Vec<Row>>;
    fn now(&mut self) -> Result<f64>;
    fn require_write(&self, reason: &str) -> Result<()>;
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
    fn now(&mut self) -> Result<f64> {
        Transaction::now(self)
    }
    fn require_write(&self, reason: &str) -> Result<()> {
        Transaction::require_write(self, reason)
    }
}

/// `name` as a quoted SQL name, so any name a table allows is kept as it is.
fn quote(name: &str) -> String {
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
        ColumnKind::Real | ColumnKind::Timestamp if postgres => "DOUBLE PRECISION",
        ColumnKind::Real | ColumnKind::Timestamp => "REAL",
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
fn made_name(prefix: &str, parts: &[&str]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for byte in part.bytes().chain([0]) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    format!("{prefix}{hash:016x}")
}

fn index_name(def: &Def, index: &[usize]) -> String {
    let mut parts = vec![def.name.as_str()];
    parts.extend(index.iter().map(|column| def.columns[*column].name()));
    made_name("coqui_ix_", &parts)
}

fn create_table(def: &Def, name: &str, dialect: Dialect) -> String {
    let mut sql = format!("CREATE TABLE {} (", quote(name));
    for column in &def.columns {
        let _ = write!(
            sql,
            "{} {}{}, ",
            quote(column.name()),
            sql_type(column.kind(), dialect),
            if column.is_nullable() {
                ""
            } else {
                " NOT NULL"
            }
        );
    }
    let key: Vec<String> = def
        .key
        .iter()
        .map(|index| quote(def.columns[*index].name()))
        .collect();
    let _ = write!(
        sql,
        "{} {} NOT NULL, PRIMARY KEY ({}))",
        quote(REVISION),
        int_type(dialect),
        key.join(", ")
    );
    if dialect == Dialect::Sqlite {
        sql.push_str(" STRICT");
    }
    sql
}

fn create_indexes(tx: &mut Transaction<'_>, def: &Def, present: &BTreeSet<String>) -> Result<()> {
    for index in &def.indexes {
        let name = index_name(def, index);
        if present.contains(&name.to_ascii_lowercase()) {
            continue;
        }
        let columns: Vec<String> = index
            .iter()
            .map(|column| quote(def.columns[*column].name()))
            .collect();
        tx.batch(&format!(
            "CREATE INDEX IF NOT EXISTS {} ON {} ({})",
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
    let mut place = |value: &Value, column: &str| {
        let real = matches!(
            column_kind(def, column),
            Ok(ColumnKind::Real | ColumnKind::Timestamp)
        );
        params.push(match value {
            Value::Int(number) if real => Value::Real(*number as f64),
            other => other.clone(),
        });
        format!("${}", params.len())
    };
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
            format!("{} {op} {}", quote(column), place(value, column))
        }
        Node::In(_, values) if values.is_empty() => "1 = 0".to_owned(),
        Node::In(column, values) => {
            let places: Vec<String> = values.iter().map(|value| place(value, column)).collect();
            format!("{} IN ({})", quote(column), places.join(", "))
        }
        Node::IsNull(column) => format!("{} IS NULL", quote(column)),
        Node::Prefix(column, prefix) => {
            let at = place(&Value::from(prefix.as_str()), column);
            match dialect {
                Dialect::Postgres => format!("starts_with({}, {at})", quote(column)),
                _ => format!("substr({}, 1, length({at})) = {at}", quote(column)),
            }
        }
        Node::And(left, right) => format!(
            "({} AND {})",
            condition(def, left, dialect, params),
            condition(def, right, dialect, params)
        ),
        Node::Or(left, right) => format!(
            "({} OR {})",
            condition(def, left, dialect, params),
            condition(def, right, dialect, params)
        ),
    }
}

/// Brings `database` up to `schema`: a new database is made as the schema declares, an older one
/// runs the steps above its version, and either is refused when it lacks what the schema
/// declares. One write transaction: a refused step leaves the database as it was.
pub(crate) fn migrate(database: &Database, schema: &RecordSchema) -> Result<()> {
    database.write(|tx| Migration { tx, schema }.run())
}

struct Migration<'a, 't> {
    tx: &'a mut Transaction<'t>,
    schema: &'a RecordSchema,
}

/// Names a catalog holds, in lower case.
enum Catalog {
    Tables,
    Indexes,
}

impl Migration<'_, '_> {
    fn run(self) -> Result<()> {
        let Self { tx, schema } = self;
        let dialect = tx.dialect();
        if dialect == Dialect::Postgres {
            // Two openers of one schema upgrade it once: the second waits, then finds it done.
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtext('coqui_db_schema'), hashtext(current_schema()))",
                &[],
            )?;
        }
        let tables = names(tx, &Catalog::Tables)?;
        if !tables.contains(VERSION_TABLE) {
            return make_new(tx, schema);
        }
        let stored = tx
            .query(&format!("SELECT max(version) FROM {VERSION_TABLE}"), &[])?
            .first()
            .map(|row| row.opt_int(0))
            .transpose()?
            .flatten()
            .unwrap_or(0);
        if stored > schema.version {
            return Err(Error::new(
                ErrorKind::SchemaNewer,
                format!(
                    "the records are of schema version {stored}; this build knows versions up to {}",
                    schema.version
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
                record(tx, *version)?;
                recorded = *version;
            }
        }
        if recorded < schema.version {
            record(tx, schema.version)?;
        }
        add_counters(tx, schema)?;
        check_present(tx, schema)
    }
}

fn record(tx: &mut Transaction<'_>, version: i64) -> Result<()> {
    tx.execute(
        &format!("INSERT INTO {VERSION_TABLE} (version) VALUES ($1)"),
        &[Value::Int(version)],
    )
    .map(|_| ())
}

fn make_new(tx: &mut Transaction<'_>, schema: &RecordSchema) -> Result<()> {
    let dialect = tx.dialect();
    let int = int_type(dialect);
    tx.batch(&format!(
        "CREATE TABLE IF NOT EXISTS {VERSION_TABLE} (version {int} NOT NULL)"
    ))?;
    let tables = names(tx, &Catalog::Tables)?;
    if !tables.contains(REVISIONS) {
        tx.batch(&format!(
            "CREATE TABLE {REVISIONS} (tbl TEXT PRIMARY KEY, revision {int} NOT NULL)"
        ))?;
    }
    let indexes = names(tx, &Catalog::Indexes)?;
    // A table already there under a declared name was made by someone else: it is checked
    // below, never altered.
    for def in &schema.tables {
        if !tables.contains(&def.name.to_ascii_lowercase()) {
            tx.batch(&create_table(def, &def.name, dialect))?;
            create_indexes(tx, def, &indexes)?;
        }
    }
    record(tx, schema.version)?;
    add_counters(tx, schema)?;
    check_present(tx, schema)
}

/// Gives each table its revision counter, where it has none.
fn add_counters(tx: &mut Transaction<'_>, schema: &RecordSchema) -> Result<()> {
    let have: BTreeSet<String> = tx
        .query(&format!("SELECT tbl FROM {REVISIONS}"), &[])?
        .iter()
        .map(|row| row.text(0))
        .collect::<Result<_>>()?;
    for def in &schema.tables {
        if !have.contains(&def.name) {
            add_counter(tx, &def.name)?;
        }
    }
    Ok(())
}

fn add_counter(tx: &mut Transaction<'_>, table: &str) -> Result<()> {
    tx.execute(
        &format!(
            "INSERT INTO {REVISIONS} (tbl, revision) VALUES ($1, 0) ON CONFLICT (tbl) DO NOTHING"
        ),
        &[Value::from(table)],
    )
    .map(|_| ())
}

fn names(tx: &mut Transaction<'_>, catalog: &Catalog) -> Result<BTreeSet<String>> {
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
        (_, Catalog::Tables) => "SELECT name FROM sqlite_master WHERE type = 'table'",
        (_, Catalog::Indexes) => "SELECT name FROM sqlite_master WHERE type = 'index'",
    };
    tx.query(sql, &[])?
        .iter()
        .map(|row| row.text(0).map(|name| name.to_ascii_lowercase()))
        .collect()
}

/// The columns of the table `table`, in lower case.
fn columns(tx: &mut Transaction<'_>, table: &str) -> Result<BTreeSet<String>> {
    let sql = match tx.dialect() {
        Dialect::Postgres => {
            "SELECT a.attname::text FROM pg_catalog.pg_attribute a \
             JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = current_schema() AND c.relname::text = $1 \
             AND a.attnum > 0 AND NOT a.attisdropped"
        }
        _ => "SELECT name FROM pragma_table_info($1)",
    };
    tx.query(sql, &[Value::from(table)])?
        .iter()
        .map(|row| row.text(0).map(|name| name.to_ascii_lowercase()))
        .collect()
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
    match &step.0 {
        StepKind::AddTable(_) => {
            if !names(tx, &Catalog::Tables)?.contains(&def.name.to_ascii_lowercase()) {
                tx.batch(&create_table(def, &def.name, dialect))?;
            }
            let indexes = names(tx, &Catalog::Indexes)?;
            create_indexes(tx, def, &indexes)?;
            add_counter(tx, &def.name)
        }
        StepKind::AddColumn(_, name) => {
            if columns(tx, &def.name)?.contains(&name.to_ascii_lowercase()) {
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
        StepKind::Copy { from, convert, .. } => copy(tx, from, def, version, convert.as_ref()),
    }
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

/// Moves every row of `from` into `into` through `convert`, then drops `from`.
fn copy(
    tx: &mut Transaction<'_>,
    from: &Def,
    into: &Def,
    version: i64,
    convert: &(
         dyn Fn(guatiao::Value) -> core::result::Result<guatiao::Value, guatiao::MapError>
             + Send
             + Sync
     ),
) -> Result<()> {
    let dialect = tx.dialect();
    let tables = names(tx, &Catalog::Tables)?;
    if !tables.contains(&from.name.to_ascii_lowercase()) {
        return Err(Error::new(
            ErrorKind::SchemaLacking,
            format!(
                "a copy from table {} into table {} finds no table {}",
                from.name, into.name, from.name
            ),
        ));
    }
    let in_place = from.name.eq_ignore_ascii_case(&into.name)
        || !tables.contains(&into.name.to_ascii_lowercase());
    let target = if in_place {
        let target = made_name("coqui_db_copy_", &[&into.name, &version.to_string()]);
        tx.batch(&create_table(into, &target, dialect))?;
        target
    } else {
        into.name.clone()
    };
    add_counter(tx, &into.name)?;
    let revision = bump(&mut *tx, &into.name)?;
    let read = format!("SELECT {} FROM {}", columns_list(from), quote(&from.name));
    let outside: Vec<usize> = from
        .key
        .iter()
        .copied()
        .filter(|index| !from.columns[*index].is_field())
        .collect();
    for stored in tx.query(&read, &[])? {
        let (cells, _) = split(stored)?;
        let old: guatiao::Value = row::decode(from, &cells)?;
        let new = convert(old).map_err(|error| {
            Error::invalid_data(format!(
                "copying table {} into table {}: {error}",
                from.name, into.name
            ))
        })?;
        let parts: Vec<Value> = outside.iter().map(|index| cells[*index].clone()).collect();
        let cells = row::encode(into, &new, KeyGiven::Outside(&parts)).map_err(|error| {
            Error::invalid_data(format!("copying table {} into {error}", from.name))
        })?;
        if insert(&mut *tx, into, &target, &cells, revision, false)? == 0 {
            return Err(Error::new(
                ErrorKind::Conflict,
                format!(
                    "copying table {} into table {}: two rows convert to one key",
                    from.name, into.name
                ),
            ));
        }
    }
    tx.batch(&format!("DROP TABLE {}", quote(&from.name)))?;
    if in_place {
        tx.batch(&format!(
            "ALTER TABLE {} RENAME TO {}",
            quote(&target),
            quote(&into.name)
        ))?;
    }
    let indexes = names(tx, &Catalog::Indexes)?;
    create_indexes(tx, into, &indexes)
}

/// Refuses a database that lacks a table, column or index the schema declares.
fn check_present(tx: &mut Transaction<'_>, schema: &RecordSchema) -> Result<()> {
    let tables = names(tx, &Catalog::Tables)?;
    let indexes = names(tx, &Catalog::Indexes)?;
    let mut lacking = Vec::new();
    for def in &schema.tables {
        if !tables.contains(&def.name.to_ascii_lowercase()) {
            lacking.push(format!("table {}", def.name));
            continue;
        }
        let have = columns(tx, &def.name)?;
        for column in &def.columns {
            if !have.contains(&column.name().to_ascii_lowercase()) {
                lacking.push(format!("column {} of table {}", column.name(), def.name));
            }
        }
        for index in &def.indexes {
            if !indexes.contains(&index_name(def, index)) {
                let names: Vec<&str> = index.iter().map(|c| def.columns[*c].name()).collect();
                lacking.push(format!(
                    "the index on {} of table {}",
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
            "the records lack what schema version {} declares, and no step adds it: {}; add a \
             step that does",
            schema.version,
            lacking.join(", ")
        ),
    ))
}
