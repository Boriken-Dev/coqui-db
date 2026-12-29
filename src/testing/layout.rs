// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What a database holds, read from its catalog: tables, their columns and their indexes, in a
//! form two databases compare by.

use alloc::collections::BTreeMap;

use super::{key_columns, table_columns};
use crate::database::Database;
use crate::dialect::Dialect;
use crate::error::Result;
use crate::records::ColumnKind;
use crate::transaction::Transaction;
use crate::value::Value;

/// The tables of a database, by name, as its catalog holds them: what an upgraded store and a
/// store made fresh are compared by. The tables this crate keeps for itself (`coqui_db_*`,
/// with SQLite's virtual tables of text and bounds indexes) and SQLite's own (`sqlite_*`) are
/// left out.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Layout {
    /// Each table, by its name as the database spells it.
    pub tables: BTreeMap<String, TableLayout>,
}

/// A table of a [`Layout`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct TableLayout {
    /// Its columns, sorted by name: a column a step added sits where one made fresh does.
    pub columns: Vec<ColumnLayout>,
    /// Its primary key's columns, in key order; empty when it has none.
    pub key: Vec<String>,
    /// Its indexes beside the primary key, sorted by kind then columns, each as often as the
    /// database holds one.
    pub indexes: Vec<IndexLayout>,
}

/// A column of a [`TableLayout`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ColumnLayout {
    /// The column's name.
    pub name: String,
    /// The kind of value the column holds, by its type, or `None` for a type this crate never
    /// makes a column of. Several kinds share a type, so the answer is the kind the type
    /// stands for: on SQLite an integer is [`ColumnKind::Int`] (a `Bool` and a `TimeSpec`'s
    /// two parts too) unless it is a `Timestamp`'s, held by the range CHECK the store gives
    /// one; a nested field is [`ColumnKind::Bytes`] on both stores, and a column of bytes held
    /// to one length by the CHECK the store gives a vector is a [`ColumnKind::Vector`].
    pub kind: Option<ColumnKind>,
    /// How many numbers a vector column holds; `None` for any other.
    pub length: Option<usize>,
    /// Whether the column may be empty (`NULL`).
    pub nullable: bool,
}

/// An index of a [`TableLayout`], by its kind and the columns it is of, never its name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub struct IndexLayout {
    /// What the index is.
    pub kind: IndexKind,
    /// The columns it is of, in order; an expression's place in a plain or unique index is
    /// empty. A text index is of its column, a bounds index of its four in `Bounds` order
    /// (`min_x`, `max_x`, `min_y`, `max_y`).
    pub columns: Vec<String>,
}

/// What an [`IndexLayout`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum IndexKind {
    /// An index that is none of the others, a partial one included.
    Plain,
    /// A unique index or UNIQUE constraint.
    Unique,
    /// A text index: SQLite's FTS5 table, PostgreSQL's GIN.
    Text,
    /// A bounds index: SQLite's R*Tree, PostgreSQL's GiST.
    Bounds,
    /// A hash index on PostgreSQL. SQLite keeps one as a B-tree, which reads as [`Plain`](Self::Plain).
    Hash,
}

/// What `db` holds: its tables (in the current schema on PostgreSQL), with their columns and
/// indexes, its own bookkeeping left out. Two databases whose tables are declared alike answer
/// equal layouts, whether a store was brought up by steps or made fresh, on the same kind of
/// database.
///
/// # Errors
///
/// What the database fails with reading its catalog.
pub fn layout(db: &Database) -> Result<Layout> {
    db.read(|tx| {
        let mut tables = BTreeMap::new();
        for table in table_names(tx)? {
            let columns = columns(tx, &table)?;
            let key = key_columns(tx, &table)?;
            let mut indexes = match tx.dialect() {
                Dialect::Postgres => postgres_indexes(tx, &table)?,
                _ => sqlite_indexes(tx, &table)?,
            };
            indexes.sort();
            tables.insert(
                table,
                TableLayout {
                    columns,
                    key,
                    indexes,
                },
            );
        }
        Ok(Layout { tables })
    })
}

fn table_names(tx: &mut Transaction<'_>) -> Result<Vec<String>> {
    let sql = match tx.dialect() {
        Dialect::Postgres => {
            "SELECT c.relname::text FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = current_schema() AND c.relkind IN ('r', 'p') \
             AND lower(c.relname::text) NOT LIKE 'coqui\\_db\\_%'"
        }
        _ => {
            "SELECT name FROM sqlite_master WHERE type = 'table' \
             AND lower(name) NOT LIKE 'coqui\\_db\\_%' ESCAPE '\\' \
             AND lower(name) NOT LIKE 'sqlite\\_%' ESCAPE '\\'"
        }
    };
    tx.query(sql, &[])?.iter().map(|row| row.text(0)).collect()
}

fn columns(tx: &mut Transaction<'_>, table: &str) -> Result<Vec<ColumnLayout>> {
    let nullable = match tx.dialect() {
        Dialect::Postgres => {
            "SELECT a.attname::text, NOT a.attnotnull FROM pg_catalog.pg_attribute a \
             JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = current_schema() AND c.relname::text = $1 \
             AND a.attnum > 0 AND NOT a.attisdropped"
        }
        _ => "SELECT name, \"notnull\" = 0 FROM pragma_table_info($1)",
    };
    let nullable: BTreeMap<String, bool> = tx
        .query(nullable, &[Value::from(table)])?
        .iter()
        .map(|row| Ok((row.text(0)?, row.int(1)? != 0)))
        .collect::<Result<_>>()?;
    let vectors = crate::records::vector_lengths(tx, table)?;
    let mut found = Vec::new();
    for (name, declared) in table_columns(tx, table)? {
        let length = vectors.get(&name.to_ascii_lowercase()).copied();
        let kind = match tx.dialect() {
            Dialect::Postgres => postgres_kind(&declared),
            _ => match sqlite_kind(&declared) {
                Some(ColumnKind::Int) if crate::records::keeps_microseconds(tx, table, &name)? => {
                    Some(ColumnKind::Timestamp)
                }
                kind => kind,
            },
        };
        let kind = if length.is_some() {
            Some(ColumnKind::Vector)
        } else {
            kind
        };
        found.push(ColumnLayout {
            length,
            nullable: nullable.get(&name).copied().unwrap_or(true),
            name,
            kind,
        });
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(found)
}

/// A PostgreSQL type's kind, by its name.
fn postgres_kind(name: &str) -> Option<ColumnKind> {
    Some(match name {
        "int2" | "int4" | "int8" => ColumnKind::Int,
        "float4" | "float8" => ColumnKind::Real,
        "text" | "varchar" | "bpchar" => ColumnKind::Text,
        "bytea" => ColumnKind::Bytes,
        "bool" => ColumnKind::Bool,
        "timestamptz" => ColumnKind::Timestamp,
        _ => return None,
    })
}

/// A SQLite declared type's kind, by SQLite's rules of type affinity.
fn sqlite_kind(declared: &str) -> Option<ColumnKind> {
    let upper = declared.to_ascii_uppercase();
    Some(if upper.contains("INT") {
        ColumnKind::Int
    } else if ["CHAR", "CLOB", "TEXT"]
        .iter()
        .any(|word| upper.contains(word))
    {
        ColumnKind::Text
    } else if upper.contains("BLOB") || upper.is_empty() {
        ColumnKind::Bytes
    } else if ["REAL", "FLOA", "DOUB"]
        .iter()
        .any(|word| upper.contains(word))
    {
        ColumnKind::Real
    } else {
        return None;
    })
}

fn sqlite_indexes(tx: &mut Transaction<'_>, table: &str) -> Result<Vec<IndexLayout>> {
    let mut found = Vec::new();
    let listed = tx.query(
        "SELECT name, \"unique\" FROM pragma_index_list($1) WHERE origin <> 'pk'",
        &[Value::from(table)],
    )?;
    for index in listed {
        let name = index.text(0)?;
        let columns = tx
            .query(
                "SELECT name FROM pragma_index_info($1) ORDER BY seqno",
                &[Value::from(name.as_str())],
            )?
            .iter()
            .map(|column| column.opt_text(0).map(Option::unwrap_or_default))
            .collect::<Result<_>>()?;
        let kind = if index.int(1)? != 0 {
            IndexKind::Unique
        } else {
            IndexKind::Plain
        };
        found.push(IndexLayout { kind, columns });
    }
    // A text or bounds index is a virtual table beside the table, named by its triggers: the
    // insert trigger says which of the table's columns it holds.
    let triggers = tx.query(
        "SELECT name, sql FROM sqlite_master WHERE type = 'trigger' \
         AND tbl_name = $1 COLLATE NOCASE",
        &[Value::from(table)],
    )?;
    for trigger in triggers {
        let name = trigger.text(0)?;
        let kind = if name.starts_with("coqui_db_text_") {
            IndexKind::Text
        } else if name.starts_with("coqui_db_bounds_") {
            IndexKind::Bounds
        } else {
            continue;
        };
        let Some(virtual_table) = name.strip_suffix("_i") else {
            continue;
        };
        if let Some(columns) = crate::records::sqlite_indexed(&trigger.text(1)?, virtual_table) {
            found.push(IndexLayout { kind, columns });
        }
    }
    Ok(found)
}

fn postgres_indexes(tx: &mut Transaction<'_>, table: &str) -> Result<Vec<IndexLayout>> {
    // Column names joined by a control character, which no declared name holds. An index of
    // expressions is of the columns its expressions read, in the order they read them.
    let listed = tx.query(
        "SELECT am.amname::text, x.indisunique, \
         COALESCE((SELECT string_agg(COALESCE(a.attname::text, ''), chr(31) ORDER BY k.o) \
           FROM unnest(x.indkey::int2[]) WITH ORDINALITY AS k(n, o) \
           LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid = x.indrelid AND a.attnum = k.n), \
           ''), \
         COALESCE((SELECT string_agg(a.attname::text, chr(31) ORDER BY m.o) \
           FROM regexp_matches(COALESCE(x.indexprs::text, ''), ':varattno (\\d+)', 'g') \
             WITH ORDINALITY AS m(v, o) \
           JOIN pg_catalog.pg_attribute a ON a.attrelid = x.indrelid \
             AND a.attnum = m.v[1]::int2), '') \
         FROM pg_catalog.pg_index x \
         JOIN pg_catalog.pg_class t ON t.oid = x.indrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace \
         JOIN pg_catalog.pg_class i ON i.oid = x.indexrelid \
         JOIN pg_catalog.pg_am am ON am.oid = i.relam \
         WHERE n.nspname = current_schema() AND t.relname::text = $1 AND NOT x.indisprimary",
        &[Value::from(table)],
    )?;
    let split = |joined: String| -> Vec<String> {
        if joined.is_empty() {
            Vec::new()
        } else {
            joined.split('\u{1f}').map(str::to_owned).collect()
        }
    };
    let mut found = Vec::new();
    for index in listed {
        let method = index.text(0)?;
        let unique = index.int(1)? != 0;
        let keyed = split(index.text(2)?);
        let read = split(index.text(3)?);
        let (kind, columns) = match method.as_str() {
            "gin" => (IndexKind::Text, read),
            // A box reads its corners, min_x and min_y then max_x and max_y: in `Bounds` order
            // that is the first, the third, the second and the fourth.
            "gist" if read.len() == 4 => (
                IndexKind::Bounds,
                vec![
                    read[0].clone(),
                    read[2].clone(),
                    read[1].clone(),
                    read[3].clone(),
                ],
            ),
            "gist" => (IndexKind::Bounds, read),
            "hash" => (IndexKind::Hash, keyed),
            _ if unique => (IndexKind::Unique, keyed),
            _ => (IndexKind::Plain, keyed),
        };
        found.push(IndexLayout { kind, columns });
    }
    Ok(found)
}
