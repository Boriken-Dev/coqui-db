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
    }
    let indexes = names(tx, &Catalog::Indexes)?;
    create_indexes(tx, into, &indexes)
}
