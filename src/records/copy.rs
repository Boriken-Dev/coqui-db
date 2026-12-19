// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The copy step on SQLite and PostgreSQL: a table's rows moved through a converter into the
//! table as now declared.

use super::row::{self, KeyGiven};
use super::sql::{
    Catalog, REVISIONS, add_counter, bump, create_indexes, create_table, insert, made_name, names,
    quote,
};
use super::table::Def;
use crate::dialect::Dialect;
use crate::error::{Error, ErrorKind, Result};
use crate::transaction::Transaction;
use crate::value::Value;

/// What a copy does with each row.
pub(super) type Converter<'a> = &'a (
        dyn Fn(guatiao::Value) -> core::result::Result<guatiao::Value, guatiao::MapError>
            + Send
            + Sync
    );

/// Moves every row of `from` into `into` through `convert`, then drops `from`.
pub(super) fn copy(
    tx: &mut Transaction<'_>,
    from: &Def,
    into: &Def,
    version: i64,
    owner: &str,
    convert: Converter<'_>,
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
    add_counter(tx, &into.name, owner)?;
    let revision = bump(&mut *tx, &into.name)?;
    // Only the columns `from` declares: a table made without this crate has no revision.
    let fields: Vec<String> = from.columns.iter().map(|c| quote(c.name())).collect();
    let read = format!("SELECT {} FROM {}", fields.join(", "), quote(&from.name));
    let outside: Vec<usize> = from
        .key
        .iter()
        .copied()
        .filter(|index| !from.columns[*index].is_field())
        .collect();
    for stored in tx.query(&read, &[])? {
        let cells = stored.into_values();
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
    if from.name != into.name {
        tx.execute(
            &format!("DELETE FROM {REVISIONS} WHERE tbl = $1 AND owner = $2"),
            &[Value::from(from.name.as_str()), Value::from(owner)],
        )?;
    }
    if in_place {
        tx.batch(&format!(
            "ALTER TABLE {} RENAME TO {}",
            quote(&target),
            quote(&into.name)
        ))?;
        if dialect == Dialect::Postgres {
            name_key(tx, &into.name)?;
        }
    }
    let indexes = names(tx, &Catalog::Indexes)?;
    create_indexes(tx, into, &indexes)
}

/// Gives the primary key of `table` the name PostgreSQL gives the key of a table it makes,
/// rather than the name of the table it was made as.
fn name_key(tx: &mut Transaction<'_>, table: &str) -> Result<()> {
    let current = tx.query_opt(
        "SELECT con.conname::text FROM pg_catalog.pg_constraint con \
         JOIN pg_catalog.pg_class c ON c.oid = con.conrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = current_schema() AND c.relname::text = $1 AND con.contype = 'p'",
        &[Value::from(table)],
    )?;
    let Some(current) = current.map(|row| row.text(0)).transpose()? else {
        return Ok(());
    };
    let wanted = key_name(table);
    if current != wanted {
        tx.batch(&format!(
            "ALTER TABLE {} RENAME CONSTRAINT {} TO {}",
            quote(table),
            quote(&current),
            quote(&wanted)
        ))?;
    }
    Ok(())
}

/// `<table>_pkey`, the table's name cut at a character to fit 63 bytes, as PostgreSQL names it.
fn key_name(table: &str) -> String {
    let mut end = table.len().min(63 - "_pkey".len());
    while !table.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}_pkey", &table[..end])
}
