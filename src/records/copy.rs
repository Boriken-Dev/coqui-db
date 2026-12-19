// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The copy step on SQLite and PostgreSQL: a table's rows moved through a converter into the
//! table as now declared, refusing to drop what the old table held beyond its columns.

use super::row::{self, KeyGiven};
use super::sql::{
    Catalog, REVISIONS, add_counter, assign_past, bump, counters, create_indexes, create_table,
    insert, last_assigned, made_name, names, quote, refuse_case_twin,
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

/// Moves every row of `from` into `into` through `convert`, then drops `from`; refuses, before
/// anything is changed, when `from` holds an index, a UNIQUE constraint or a generated column
/// that `into` does not declare and `dropping` does not name.
pub(super) fn copy(
    tx: &mut Transaction<'_>,
    from: &Def,
    into: &Def,
    version: i64,
    owner: &str,
    convert: Converter<'_>,
    dropping: &[String],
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
    refuse_case_twin(tx, &from.name)?;
    refuse_losses(tx, from, into, dropping)?;
    let in_place = from.name.eq_ignore_ascii_case(&into.name)
        || !tables.contains(&into.name.to_ascii_lowercase());
    let target = if in_place {
        let target = made_name("coqui_db_copy_", &[&into.name, &version.to_string()]);
        tx.batch(&create_table(into, &target, dialect))?;
        target
    } else {
        into.name.clone()
    };
    if from.name.eq_ignore_ascii_case(&into.name) {
        // Only the letter case of the name changes: the counter takes the new spelling and keeps its
        // revision, since counters are looked up by the exact name.
        for (counted, _) in counters(tx)?.into_iter().filter(|(counted, by)| {
            counted.eq_ignore_ascii_case(&into.name) && *counted != into.name && by == owner
        }) {
            tx.execute(
                &format!("UPDATE {REVISIONS} SET tbl = $1 WHERE tbl = $2"),
                &[
                    Value::from(into.name.as_str()),
                    Value::from(counted.as_str()),
                ],
            )?;
        }
    }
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
    // What the old table's sequence assigned stays taken, though its rows may be gone.
    let assigned = into.assigned().map(|index| into.columns[index].name());
    let taken = match assigned {
        Some(column) => last_assigned(tx, &from.name, column)?,
        None => 0,
    };
    tx.batch(&format!("DROP TABLE {}", quote(&from.name)))?;
    if !from.name.eq_ignore_ascii_case(&into.name) {
        for (counted, _) in counters(tx)?
            .into_iter()
            .filter(|(counted, by)| counted.eq_ignore_ascii_case(&from.name) && by == owner)
        {
            tx.execute(
                &format!("DELETE FROM {REVISIONS} WHERE tbl = $1"),
                &[Value::from(counted.as_str())],
            )?;
        }
    }
    if in_place {
        tx.batch(&format!(
            "ALTER TABLE {} RENAME TO {}",
            quote(&target),
            quote(&into.name)
        ))?;
        if dialect == Dialect::Postgres {
            name_key(tx, &into.name)?;
            if let Some(column) = assigned {
                name_sequence(tx, &into.name, column)?;
            }
        }
    }
    if let Some(column) = assigned {
        let largest = tx
            .query_opt(
                &format!("SELECT max({}) FROM {}", quote(column), quote(&into.name)),
                &[],
            )?
            .map(|row| row.opt_int(0))
            .transpose()?
            .flatten()
            .unwrap_or(0);
        assign_past(&mut *tx, &into.name, column, largest.max(taken))?;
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

/// Gives the sequence that assigns `column` of `table` the name PostgreSQL gives the one of a
/// table it makes, `<table>_<column>_seq`, when that name fits and is free.
fn name_sequence(tx: &mut Transaction<'_>, table: &str, column: &str) -> Result<()> {
    let wanted = format!("{table}_{column}_seq");
    if wanted.len() > 63 {
        return Ok(());
    }
    let current = tx.query_opt(
        "SELECT c.relname::text FROM pg_catalog.pg_class c \
         WHERE c.oid = pg_get_serial_sequence($1, $2)::regclass",
        &[Value::from(quote(table)), Value::from(column)],
    )?;
    let Some(current) = current.map(|row| row.text(0)).transpose()? else {
        return Ok(());
    };
    if current != wanted && !names(tx, &Catalog::Sequences)?.contains(&wanted.to_ascii_lowercase())
    {
        tx.batch(&format!(
            "ALTER SEQUENCE {} RENAME TO {}",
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

/// Something a table holds beyond its columns and its key.
struct Extra {
    /// What it is, as a message names it.
    what: &'static str,
    name: String,
    /// For a plain index (not unique, partial or of expressions): its columns, in lower case.
    columns: Option<Vec<String>>,
}

fn refuse_losses(
    tx: &mut Transaction<'_>,
    from: &Def,
    into: &Def,
    dropping: &[String],
) -> Result<()> {
    let declared: Vec<Vec<String>> = into
        .indexes
        .iter()
        .map(|index| {
            index
                .iter()
                .map(|column| into.columns[*column].name().to_ascii_lowercase())
                .collect()
        })
        .collect();
    let lost: Vec<String> = extras(tx, &from.name)?
        .into_iter()
        .filter(|extra| {
            !extra
                .columns
                .as_ref()
                .is_some_and(|columns| declared.contains(columns))
        })
        .filter(|extra| !dropping.iter().any(|name| name == &extra.name))
        .map(|extra| format!("{} {}", extra.what, extra.name))
        .collect();
    if lost.is_empty() {
        return Ok(());
    }
    Err(Error::usage(format!(
        "a copy of table {} into table {} would drop its {}: declare the index on the new \
         table, or name what may go in the step's dropping",
        from.name,
        into.name,
        lost.join(", ")
    )))
}

/// The indexes, UNIQUE constraints and generated columns of `table`, its key aside.
fn extras(tx: &mut Transaction<'_>, table: &str) -> Result<Vec<Extra>> {
    if tx.dialect() == Dialect::Postgres {
        return postgres_extras(tx, table);
    }
    let mut found = Vec::new();
    let listed = tx.query(
        "SELECT name, \"unique\", origin, partial FROM pragma_index_list($1)",
        &[Value::from(table)],
    )?;
    for index in listed {
        let name = index.text(0)?;
        let origin = index.text(2)?;
        if origin == "pk" {
            continue;
        }
        if origin == "u" {
            found.push(Extra {
                what: "UNIQUE constraint",
                name,
                columns: None,
            });
            continue;
        }
        let unique = index.int(1)? != 0;
        let partial = index.int(3)? != 0;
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
        found.push(Extra {
            what: if unique { "unique index" } else { "index" },
            name,
            columns: columns.filter(|_| !unique && !partial),
        });
    }
    for column in tx.query(
        "SELECT name FROM pragma_table_xinfo($1) WHERE hidden IN (2, 3)",
        &[Value::from(table)],
    )? {
        found.push(Extra {
            what: "generated column",
            name: column.text(0)?,
            columns: None,
        });
    }
    Ok(found)
}

fn postgres_extras(tx: &mut Transaction<'_>, table: &str) -> Result<Vec<Extra>> {
    let mut found = Vec::new();
    // Column names joined by a control character, which no declared name holds; an
    // expression's place is empty.
    let listed = tx.query(
        "SELECT i.relname::text, x.indisunique, \
         (x.indpred IS NOT NULL OR x.indexprs IS NOT NULL OR x.indnatts <> x.indnkeyatts), \
         COALESCE((SELECT con.contype::text FROM pg_catalog.pg_constraint con \
           WHERE con.conindid = x.indexrelid AND con.conrelid = x.indrelid LIMIT 1), ''), \
         COALESCE((SELECT string_agg(COALESCE(a.attname::text, ''), chr(31) ORDER BY k.o) \
           FROM unnest(x.indkey::int2[]) WITH ORDINALITY AS k(n, o) \
           LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid = x.indrelid AND a.attnum = k.n), '') \
         FROM pg_catalog.pg_index x \
         JOIN pg_catalog.pg_class t ON t.oid = x.indrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace \
         JOIN pg_catalog.pg_class i ON i.oid = x.indexrelid \
         WHERE n.nspname = current_schema() AND t.relname::text = $1 AND NOT x.indisprimary",
        &[Value::from(table)],
    )?;
    for index in listed {
        let name = index.text(0)?;
        let unique = index.int(1)? != 0;
        let special = index.int(2)? != 0;
        let what = match index.text(3)?.as_str() {
            "u" => "UNIQUE constraint",
            "x" => "exclusion constraint",
            _ if unique => "unique index",
            _ => "index",
        };
        let joined = index.text(4)?;
        let columns: Vec<String> = joined
            .split('\u{1f}')
            .map(str::to_ascii_lowercase)
            .collect();
        let plain = !unique && !special && columns.iter().all(|column| !column.is_empty());
        found.push(Extra {
            what,
            name,
            columns: plain.then_some(columns),
        });
    }
    for column in tx.query(
        "SELECT a.attname::text FROM pg_catalog.pg_attribute a \
         JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = current_schema() AND c.relname::text = $1 \
         AND a.attnum > 0 AND NOT a.attisdropped AND a.attgenerated <> ''",
        &[Value::from(table)],
    )? {
        found.push(Extra {
            what: "generated column",
            name: column.text(0)?,
            columns: None,
        });
    }
    Ok(found)
}
