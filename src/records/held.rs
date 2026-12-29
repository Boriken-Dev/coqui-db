// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What a database holds, read from its catalog: the same few statements however many tables are
//! asked about.

use alloc::collections::{BTreeMap, BTreeSet};

use super::sql::length_check_start;
#[cfg(feature = "testing")]
use super::vector::NUMBER;
use crate::dialect::Dialect;
use crate::error::Result;
use crate::transaction::Transaction;
use crate::value::Value;

/// Between the names of a list sent as one parameter: a control character, which no declared
/// name holds.
const BETWEEN: &str = "\u{1f}";

/// Names of one kind, as the database spells them; asked for without letter case.
#[derive(Default)]
pub(super) struct Spelled {
    all: Vec<String>,
    lower: BTreeSet<String>,
}

impl Spelled {
    fn add(&mut self, name: String) {
        self.lower.insert(name.to_ascii_lowercase());
        self.all.push(name);
    }

    pub(super) fn has(&self, name: &str) -> bool {
        self.lower.contains(&name.to_ascii_lowercase())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.all.is_empty()
    }

    /// `name` as the database spells it.
    pub(super) fn spelled(&self, name: &str) -> Option<&str> {
        self.all
            .iter()
            .find(|held| held.eq_ignore_ascii_case(name))
            .map(String::as_str)
    }

    /// A name that differs from `name` only by letter case.
    pub(super) fn twin(&self, name: &str) -> Option<&str> {
        self.all
            .iter()
            .find(|held| held.eq_ignore_ascii_case(name) && *held != name)
            .map(String::as_str)
    }

    pub(super) fn lower(&self) -> &BTreeSet<String> {
        &self.lower
    }
}

/// The names of everything the database holds, read in one statement.
#[derive(Default)]
pub(super) struct Names {
    pub(super) tables: Spelled,
    pub(super) indexes: Spelled,
    pub(super) views: Spelled,
    /// SQLite's triggers; none are read on PostgreSQL, where this crate makes none.
    pub(super) triggers: Spelled,
    /// SQLite's statement of each table, by its name in lower case.
    statements: BTreeMap<String, String>,
}

impl Names {
    pub(super) fn read(tx: &mut Transaction<'_>) -> Result<Self> {
        let sql = match tx.dialect() {
            Dialect::Postgres => {
                "SELECT c.relkind::text, c.relname::text, NULL::text FROM pg_catalog.pg_class c \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = current_schema() \
                 AND c.relkind IN ('r', 'p', 'i', 'I', 'v', 'm')"
            }
            _ => "SELECT type, name, sql FROM sqlite_master",
        };
        let mut names = Self::default();
        for row in tx.query_once(sql, &[])? {
            let (kind, name) = (row.text(0)?, row.text(1)?);
            match kind.as_str() {
                "r" | "p" | "table" => {
                    if let Some(sql) = row.opt_text(2)? {
                        names.statements.insert(name.to_ascii_lowercase(), sql);
                    }
                    names.tables.add(name);
                }
                "i" | "I" | "index" => names.indexes.add(name),
                "v" | "m" | "view" => names.views.add(name),
                "trigger" => names.triggers.add(name),
                _ => {}
            }
        }
        Ok(names)
    }

    /// SQLite's statement of `table`, empty when it holds none.
    pub(super) fn statement(&self, table: &str) -> &str {
        self.statements
            .get(&table.to_ascii_lowercase())
            .map_or("", String::as_str)
    }
}

/// A column as the database keeps it.
pub(super) struct StoredColumn {
    /// PostgreSQL's type name (`int8`, `text`, ...; `timestamptz` of microseconds, and
    /// `timestamptz(n)` of fewer digits), or the SQLite type affinity (`INTEGER`, `TEXT`,
    /// `BLOB`, `REAL`, `NUMERIC`).
    pub(super) kind: String,
    pub(super) not_null: bool,
    /// PostgreSQL's collation of a text column; empty otherwise.
    pub(super) collation: String,
    /// PostgreSQL: whether it is an identity or has a sequence of its own.
    pub(super) sequenced: bool,
    /// The bytes a CHECK holds each value of a column of bytes to, as a vector's has.
    pub(super) length: Option<usize>,
}

/// A table's columns, by their names in lower case.
pub(super) type Columns = BTreeMap<String, StoredColumn>;

/// A unique constraint or unique index a table holds, of plain columns, on every row, checked
/// at once and with empty values distinct: one a declared unique can be.
#[derive(Clone)]
pub(super) struct HeldUnique {
    pub(super) name: String,
    /// Its SQL columns, in order, in lower case.
    pub(super) columns: Vec<String>,
    /// PostgreSQL: a constraint, rather than an index alone.
    pub(super) constraint: bool,
    /// SQLite: the index of a UNIQUE in the table's statement, which cannot be renamed or
    /// dropped.
    pub(super) automatic: bool,
}

/// What a database holds of some tables.
pub(super) struct Held {
    pub(super) names: Names,
    columns: BTreeMap<String, Columns>,
    uniques: BTreeMap<String, Vec<HeldUnique>>,
    /// SQLite's `STRICT` tables, in lower case.
    strict: BTreeSet<String>,
}

impl Held {
    /// What the database holds of `tables`, whose catalog names are `names`.
    pub(super) fn read(tx: &mut Transaction<'_>, names: Names, tables: &[&str]) -> Result<Self> {
        Ok(Self {
            names,
            columns: columns_of(tx, tables)?,
            uniques: uniques_of(tx, tables)?,
            strict: strict_of(tx, tables)?,
        })
    }

    /// The columns of `table`; `None` when it has none, as a table that is not there.
    pub(super) fn columns(&self, table: &str) -> Option<&Columns> {
        self.columns.get(&table.to_ascii_lowercase())
    }

    pub(super) fn uniques(&self, table: &str) -> &[HeldUnique] {
        self.uniques
            .get(&table.to_ascii_lowercase())
            .map_or(&[], Vec::as_slice)
    }

    pub(super) fn uniques_mut(&mut self, table: &str) -> &mut Vec<HeldUnique> {
        self.uniques.entry(table.to_ascii_lowercase()).or_default()
    }

    pub(super) fn is_strict(&self, table: &str) -> bool {
        self.strict.contains(&table.to_ascii_lowercase())
    }
}

/// `tables` as the one parameter a catalog read names them by: PostgreSQL splits it, and SQLite
/// looks for a name, which it compares without letter case, between two separators.
fn listed(tables: &[&str], dialect: Dialect) -> Value {
    let joined = tables.join(BETWEEN);
    Value::from(if dialect == Dialect::Postgres {
        joined
    } else {
        format!("{BETWEEN}{}{BETWEEN}", joined.to_ascii_lowercase())
    })
}

/// The columns of each of `tables`, by its name in lower case.
pub(super) fn columns_of(
    tx: &mut Transaction<'_>,
    tables: &[&str],
) -> Result<BTreeMap<String, Columns>> {
    let postgres = tx.dialect() == Dialect::Postgres;
    let sql = if postgres {
        "SELECT c.relname::text, a.attname::text, t.typname::text, a.attnotnull, \
         COALESCE(co.collname::text, ''), a.atttypmod, \
         CASE WHEN t.typname IN ('int8', 'int4', 'int2') THEN pg_get_serial_sequence(\
           format('%I.%I', n.nspname, c.relname), a.attname::text) IS NOT NULL ELSE false END, \
         CASE WHEN t.typname = 'bytea' THEN (\
           SELECT string_agg(pg_get_constraintdef(k.oid), chr(31)) \
           FROM pg_catalog.pg_constraint k WHERE k.conrelid = c.oid AND k.contype = 'c' \
           AND k.convalidated AND k.conkey = ARRAY[a.attnum]) END \
         FROM pg_catalog.pg_attribute a \
         JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_catalog.pg_type t ON t.oid = a.atttypid \
         LEFT JOIN pg_catalog.pg_collation co ON co.oid = a.attcollation \
         WHERE n.nspname = current_schema() \
         AND c.relname::text = ANY (string_to_array($1, chr(31))) \
         AND c.relkind IN ('r', 'p') AND a.attnum > 0 AND NOT a.attisdropped"
    } else {
        "SELECT m.name, c.name, c.type, c.\"notnull\", '', -1, 0, \
         CASE WHEN c.type = 'BLOB' COLLATE NOCASE THEN m.sql END \
         FROM sqlite_master m JOIN pragma_table_info(m.name) c \
         WHERE m.type = 'table' AND instr($1, char(31) || lower(m.name) || char(31)) > 0"
    };
    let mut found = BTreeMap::<String, Columns>::new();
    for row in tx.query_once(sql, &[listed(tables, tx.dialect())])? {
        let declared = row.text(2)?;
        let modifier = row.int(5)?;
        let name = row.text(1)?;
        let checks = row.opt_text(7)?.unwrap_or_default();
        let length = if postgres {
            checks.split(BETWEEN).find_map(postgres_length)
        } else {
            sqlite_length(&checks, &name)
        };
        let column = StoredColumn {
            kind: match declared.as_str() {
                // -1 is the type's own precision, six digits.
                "timestamptz" if postgres && !matches!(modifier, -1 | 6) => {
                    format!("timestamptz({modifier})")
                }
                _ if postgres => declared,
                _ => sqlite_affinity(&declared).to_owned(),
            },
            not_null: row.int(3)? != 0,
            collation: row.text(4)?,
            sequenced: row.int(6)? != 0,
            length,
        };
        found
            .entry(row.text(0)?.to_ascii_lowercase())
            .or_default()
            .insert(name.to_ascii_lowercase(), column);
    }
    Ok(found)
}

/// The bytes the PostgreSQL constraint of one column, as `pg_get_constraintdef` writes it, holds
/// the column to, when it is a check of its length.
fn postgres_length(constraint: &str) -> Option<usize> {
    let (_, length) = constraint
        .strip_prefix("CHECK ((octet_length(")?
        .strip_suffix("))")?
        .rsplit_once(") = ")?;
    length.parse().ok()
}

/// The bytes the SQLite table made by `statement` holds its column `name` to, when it has the
/// check of a length this crate gives a vector.
fn sqlite_length(statement: &str, name: &str) -> Option<usize> {
    let (_, rest) = statement.split_once(&length_check_start(name))?;
    rest.split_once(')')?.0.parse().ok()
}

/// How many numbers each vector column of `table` holds, by its name in lower case.
#[cfg(feature = "testing")]
pub(crate) fn vector_lengths(
    tx: &mut Transaction<'_>,
    table: &str,
) -> Result<BTreeMap<String, usize>> {
    Ok(columns(tx, table)?
        .into_iter()
        .filter_map(|(name, column)| match column.length? {
            bytes if bytes > 0 && bytes.is_multiple_of(NUMBER) => Some((name, bytes / NUMBER)),
            _ => None,
        })
        .collect())
}

/// The columns of the table `table`, by their names in lower case.
pub(super) fn columns(tx: &mut Transaction<'_>, table: &str) -> Result<Columns> {
    Ok(columns_of(tx, &[table])?
        .remove(&table.to_ascii_lowercase())
        .unwrap_or_default())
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

/// The unique constraints and unique indexes of each of `tables` a declared unique can be, its
/// key aside, by the table's name in lower case.
fn uniques_of(
    tx: &mut Transaction<'_>,
    tables: &[&str],
) -> Result<BTreeMap<String, Vec<HeldUnique>>> {
    let mut found = BTreeMap::<String, Vec<HeldUnique>>::new();
    let named = [listed(tables, tx.dialect())];
    if tx.dialect() == Dialect::Postgres {
        // Column names joined by a control character, which no declared name holds.
        let rows = tx.query_once(
            "SELECT t.relname::text, i.relname::text, \
             EXISTS (SELECT 1 FROM pg_catalog.pg_constraint con \
               WHERE con.conindid = x.indexrelid AND con.conrelid = x.indrelid \
               AND con.contype = 'u'), \
             (SELECT string_agg(a.attname::text, chr(31) ORDER BY k.o) \
               FROM unnest(x.indkey::int2[]) WITH ORDINALITY AS k(n, o) \
               JOIN pg_catalog.pg_attribute a ON a.attrelid = x.indrelid AND a.attnum = k.n) \
             FROM pg_catalog.pg_index x \
             JOIN pg_catalog.pg_class t ON t.oid = x.indrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace \
             JOIN pg_catalog.pg_class i ON i.oid = x.indexrelid \
             WHERE n.nspname = current_schema() \
             AND t.relname::text = ANY (string_to_array($1, chr(31))) \
             AND x.indisunique AND NOT x.indisprimary AND x.indimmediate \
             AND x.indpred IS NULL AND x.indexprs IS NULL AND x.indnatts = x.indnkeyatts \
             AND NOT COALESCE((to_jsonb(x) ->> 'indnullsnotdistinct')::bool, false)",
            &named,
        )?;
        for row in rows {
            found
                .entry(row.text(0)?.to_ascii_lowercase())
                .or_default()
                .push(HeldUnique {
                    name: row.text(1)?,
                    constraint: row.int(2)? != 0,
                    columns: row
                        .opt_text(3)?
                        .unwrap_or_default()
                        .split(BETWEEN)
                        .map(str::to_ascii_lowercase)
                        .collect(),
                    automatic: false,
                });
        }
        return Ok(found);
    }
    // A row per column of each index; the column of an expression has no name.
    let rows = tx.query_once(
        "SELECT m.name, l.name, l.origin, i.name \
         FROM sqlite_master m JOIN pragma_index_list(m.name) l JOIN pragma_index_info(l.name) i \
         WHERE m.type = 'table' AND instr($1, char(31) || lower(m.name) || char(31)) > 0 \
         AND l.\"unique\" = 1 AND l.origin <> 'pk' AND l.partial = 0 \
         ORDER BY m.name, l.seq, i.seqno",
        &named,
    )?;
    let mut of_expressions = BTreeSet::new();
    for row in rows {
        let (table, index) = (row.text(0)?.to_ascii_lowercase(), row.text(1)?);
        let Some(column) = row.opt_text(3)? else {
            of_expressions.insert(index);
            continue;
        };
        let held = found.entry(table).or_default();
        let column = column.to_ascii_lowercase();
        match held.iter_mut().find(|held| held.name == index) {
            Some(held) => held.columns.push(column),
            None => held.push(HeldUnique {
                automatic: row.text(2)? == "u",
                name: index,
                columns: vec![column],
                constraint: false,
            }),
        }
    }
    for held in found.values_mut() {
        held.retain(|unique| !of_expressions.contains(&unique.name));
    }
    Ok(found)
}

/// The unique constraints and unique indexes of `table` a declared unique can be, its key aside.
pub(super) fn held_uniques(tx: &mut Transaction<'_>, table: &str) -> Result<Vec<HeldUnique>> {
    Ok(uniques_of(tx, &[table])?
        .remove(&table.to_ascii_lowercase())
        .unwrap_or_default())
}

/// Which of `tables` are `STRICT` on SQLite, so a column takes only values of its type.
fn strict_of(tx: &mut Transaction<'_>, tables: &[&str]) -> Result<BTreeSet<String>> {
    if tx.dialect() == Dialect::Postgres {
        return Ok(BTreeSet::new());
    }
    tx.query_once(
        "SELECT lower(m.name) FROM sqlite_master m JOIN pragma_table_list(m.name) l \
         WHERE m.type = 'table' AND instr($1, char(31) || lower(m.name) || char(31)) > 0 \
         AND l.strict = 1",
        &[listed(tables, tx.dialect())],
    )?
    .iter()
    .map(|row| row.text(0))
    .collect()
}
