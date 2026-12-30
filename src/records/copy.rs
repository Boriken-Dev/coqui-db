// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The copy step on SQLite and PostgreSQL: a table's rows moved through a converter into the
//! table as now declared, refusing to drop what the old table held beyond its columns.

use alloc::collections::BTreeMap;

use super::derived;
use super::instant;
use super::plan::Param;
use super::render::{self, OnConflict};
use super::row::{self, KeyGiven, Layout};
use super::schema::RecordSchema;
use super::sql::{
    Catalog, REVISIONS, add_counter, columns, counters, create_indexes, create_table, held_uniques,
    index_name, keeps_microseconds, last_assigned, made_name, make_uniques, names, quote,
    refuse_case_twin, run_given, unique_sql_columns, vector_unlike,
};
use super::table::{Def, is_instant, nanoseconds_column};
use crate::dialect::Dialect;
use crate::error::{Error, ErrorKind, Result};
use crate::lex::{Brackets, Skipped, skip};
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
/// that neither table declares, or a view stands over it, and `dropping` does not name it. The
/// views over `from` are dropped first.
pub(super) fn copy(
    tx: &mut Transaction<'_>,
    from: &Def,
    into: &Def,
    version: i64,
    schema: &RecordSchema,
    convert: Converter<'_>,
    dropping: &[String],
) -> Result<()> {
    let dialect = tx.dialect();
    let owner = schema.name.as_str();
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
    let views = views_over(tx, &from.name)?;
    refuse_losses(tx, from, into, dropping, &views)?;
    drop_views(tx, views)?;
    derived::drop_of(tx, &from.name)?;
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
    add_counter(tx, &into.name, schema)?;
    let (moved, _) = run_given(tx, &render::bump(&into.name))?;
    let revision = moved
        .first()
        .map(|row| row.int(0))
        .transpose()?
        .ok_or_else(|| super::plan::no_counter(&into.name))?;
    // Only the columns `from` declares: a table made without this crate has no revision.
    let (layouts, fields) = stored_layouts(tx, from)?;
    let read = format!("SELECT {} FROM {}", fields.join(", "), quote(&from.name));
    let kept = into.kept_key_from(from);
    let outside: Vec<usize> = from
        .key
        .iter()
        .copied()
        .filter(|index| !from.columns[*index].is_field())
        .collect();
    for stored in tx.query(&read, &[])? {
        let cells = row::from_stored(from, &layouts, stored.into_values())?;
        let old: guatiao::Value = row::decode(from, &cells)?;
        let key = row::key_of(from, &cells);
        let keyed = row::shown_key(&key);
        let new = convert(old).map_err(|error| {
            Error::invalid_data(format!(
                "copying table {}, row keyed {keyed}, into table {}: {error}",
                from.name, into.name
            ))
            .with_row_key(key.clone())
        })?;
        let encoded = match kept {
            Some(index) => row::encode(into, &new, KeyGiven::Kept(&cells[index])),
            None => {
                let parts: Vec<Value> = outside.iter().map(|index| cells[*index].clone()).collect();
                row::encode(into, &new, KeyGiven::Outside(&parts))
            }
        };
        let cells = encoded.map_err(|error| {
            Error::invalid_data(format!(
                "copying table {}, row keyed {keyed}, into {error}",
                from.name
            ))
            .with_row_key(key)
        })?;
        let insert = render::insert(
            into,
            &target,
            &cells,
            Param::Value(Value::Int(revision)),
            OnConflict::KeepKey,
            dialect,
        )?;
        if run_given(tx, &insert)?.1 == 0 {
            return Err(Error::new(
                ErrorKind::Conflict,
                format!(
                    "copying table {} into table {}: two rows convert to one key",
                    from.name, into.name
                ),
            ));
        }
    }
    // What the old table's sequence assigned stays taken, though its rows may be gone. That
    // sequence is on the old table's own assigned key, which may have another name.
    let assigned = into.assigned().map(|index| into.columns[index].name());
    let old_assigned =
        assigned.and_then(|column| from.assigned().or_else(|| from.position(column)));
    let taken = match old_assigned {
        Some(index) => last_assigned(tx, &from.name, from.columns[index].name())?,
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
        for statement in render::assign_past(&into.name, column, largest.max(taken), dialect) {
            run_given(tx, &statement)?;
        }
    }
    let indexes = names(tx, &Catalog::Indexes)?;
    create_indexes(tx, into, &indexes)?;
    make_uniques(tx, into)?;
    derived::make_all(tx, into, false)
}

/// How the table `from` keeps each of its columns, as the database holds it, and what a query
/// reads each with. An instant column may be of the other kind than `from` declares: a
/// `TimeSpec` when its nanoseconds column is there, else a `Timestamp`, which the database keeps
/// as microseconds (PostgreSQL's `timestamptz`, SQLite's INTEGER with this crate's range check).
///
/// Refuses (`SchemaLacking`) an instant column the database keeps as neither, a vector column it
/// keeps as anything but vectors of the length `from` declares, and a nested one it keeps
/// vectors in: none reads as the other.
fn stored_layouts(tx: &mut Transaction<'_>, from: &Def) -> Result<(Vec<Layout>, Vec<String>)> {
    let dialect = tx.dialect();
    let have = columns(tx, &from.name)?;
    let mut layouts = Vec::with_capacity(from.columns.len());
    let mut fields = Vec::with_capacity(from.columns.len());
    for column in &from.columns {
        let name = column.name();
        if let Some(unlike) = have
            .get(&name.to_ascii_lowercase())
            .and_then(|stored| vector_unlike(&from.name, column, stored))
        {
            return Err(Error::new(
                ErrorKind::SchemaLacking,
                format!(
                    "a copy from table {} declares it otherwise: {unlike}",
                    from.name
                ),
            ));
        }
        let layout = if !is_instant(column.kind()) {
            Layout::One
        } else if have.contains_key(&nanoseconds_column(name).to_ascii_lowercase()) {
            Layout::TimeSpec
        } else {
            // A column that is not there is left to the query that reads it.
            if let Some(stored) = have.get(&name.to_ascii_lowercase()) {
                let kind = stored.kind.as_str();
                let microseconds = match dialect {
                    Dialect::Postgres => kind.starts_with("timestamptz"),
                    _ => kind == "INTEGER" && keeps_microseconds(tx, &from.name, name)?,
                };
                if !microseconds {
                    return Err(Error::new(
                        ErrorKind::SchemaLacking,
                        format!(
                            "a copy from table {} declares it otherwise: column {name} of table {} \
                             is {kind} and holds no instant as this crate keeps one: declare it in \
                             the copy's `from` as it is kept, and convert the value",
                            from.name, from.name
                        ),
                    ));
                }
            }
            Layout::Micros
        };
        match layout {
            Layout::TimeSpec => {
                fields.push(quote(name));
                fields.push(quote(&nanoseconds_column(name)));
            }
            Layout::Micros if dialect == Dialect::Postgres => {
                fields.push(instant::postgres_micros(&quote(name)));
            }
            _ => fields.push(quote(name)),
        }
        layouts.push(layout);
    }
    Ok((layouts, fields))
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
    views: &BTreeMap<String, View>,
) -> Result<()> {
    // An index the database holds is like a plain one `into` declares when it is on the SQL
    // columns that keep them.
    let plain: Vec<Vec<String>> = into
        .indexes
        .iter()
        .filter(|index| index.only.is_none())
        .map(|index| {
            into.stored_columns(&index.columns)
                .iter()
                .map(|name| name.to_ascii_lowercase())
                .collect()
        })
        .collect();
    // Every index `from` declares is the store's, found under the name the store computes for
    // it: it goes with the old table, and `into` makes what it declares.
    let carried: Vec<String> = from
        .indexes
        .iter()
        .map(|index| index_name(from, index))
        .collect();
    // A unique of `from` on the columns of one `into` declares is made on the new table; one
    // `from` declares goes with the old table when the database holds it, under its declared
    // name, on its declared columns.
    let declared_uniques: Vec<Vec<String>> = into
        .uniques
        .iter()
        .map(|unique| unique_sql_columns(into, unique))
        .collect();
    let carried_uniques: Vec<String> = held_uniques(tx, &from.name)?
        .into_iter()
        .filter(|held| {
            declared_uniques.contains(&held.columns)
                || from.uniques.iter().any(|unique| {
                    unique.name.eq_ignore_ascii_case(&held.name)
                        && unique_sql_columns(from, unique) == held.columns
                })
        })
        .map(|held| held.name.to_ascii_lowercase())
        .collect();
    // A text, bounds or hash index either declares is the store's: it goes with the old table.
    let mut theirs = derived::index_names(from);
    theirs.extend(derived::index_names(into));
    let made_again = |name: &str| {
        let name = name.to_ascii_lowercase();
        carried.contains(&name) || theirs.contains(&name) || carried_uniques.contains(&name)
    };
    let mut found = extras(tx, &from.name)?;
    found.extend(views.iter().map(|(name, view)| Extra {
        what: view.what,
        name: name.clone(),
        columns: None,
    }));
    let lost: Vec<String> = found
        .into_iter()
        .filter(|extra| {
            !extra
                .columns
                .as_ref()
                .is_some_and(|columns| plain.contains(columns))
        })
        .filter(|extra| !made_again(&extra.name))
        .filter(|extra| !dropping.iter().any(|name| name == &extra.name))
        .map(|extra| format!("{} {}", extra.what, extra.name))
        .collect();
    if lost.is_empty() {
        return Ok(());
    }
    Err(Error::usage(format!(
        "a copy of table {} into table {} would drop its {}: declare on the new table what it \
         keeps of them, or name what may go in the step's dropping",
        from.name,
        into.name,
        lost.join(", ")
    )))
}

/// A view that stands over a table, or over such a view.
struct View {
    /// What it is, as a message names it.
    what: &'static str,
    /// The views that stand over it in turn, in lower case.
    over_it: Vec<String>,
}

/// Every view that stands over `table`, directly or through another view, by its name as the
/// database writes it.
fn views_over(tx: &mut Transaction<'_>, table: &str) -> Result<BTreeMap<String, View>> {
    let mut found: BTreeMap<String, View> = BTreeMap::new();
    let mut pending = vec![table.to_owned()];
    let listed = if tx.dialect() == Dialect::Postgres {
        None
    } else {
        let views = tx.query(
            "SELECT name, sql FROM sqlite_master WHERE type = 'view'",
            &[],
        )?;
        Some(
            views
                .iter()
                .map(|view| Ok((view.text(0)?, names_in(&view.text(1)?))))
                .collect::<Result<Vec<(String, Vec<String>)>>>()?,
        )
    };
    while let Some(over) = pending.pop() {
        let direct: Vec<(String, &'static str)> = match &listed {
            Some(views) => views
                .iter()
                .filter(|(name, read)| {
                    !name.eq_ignore_ascii_case(&over) && read.contains(&over.to_ascii_lowercase())
                })
                .map(|(name, _)| (name.clone(), "view"))
                .collect(),
            None => tx
                .query(
                    "SELECT DISTINCT v.relname::text, v.relkind::text \
                     FROM pg_catalog.pg_depend d \
                     JOIN pg_catalog.pg_rewrite r ON r.oid = d.objid \
                     JOIN pg_catalog.pg_class v ON v.oid = r.ev_class \
                     JOIN pg_catalog.pg_namespace vn ON vn.oid = v.relnamespace \
                     JOIN pg_catalog.pg_class t ON t.oid = d.refobjid \
                     JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace \
                     WHERE d.classid = 'pg_catalog.pg_rewrite'::regclass \
                     AND d.refclassid = 'pg_catalog.pg_class'::regclass \
                     AND n.nspname = current_schema() AND vn.nspname = current_schema() \
                     AND t.relname::text = $1 AND v.oid <> t.oid",
                    &[Value::from(over.as_str())],
                )?
                .iter()
                .map(|view| {
                    let what = if view.text(1)? == "m" {
                        "materialized view"
                    } else {
                        "view"
                    };
                    Ok((view.text(0)?, what))
                })
                .collect::<Result<_>>()?,
        };
        let names: Vec<String> = direct
            .iter()
            .map(|(name, _)| name.to_ascii_lowercase())
            .collect();
        if let Some(view) = found
            .iter_mut()
            .find(|(name, _)| name.eq_ignore_ascii_case(&over))
        {
            view.1.over_it = names;
        }
        for (name, what) in direct {
            if let alloc::collections::btree_map::Entry::Vacant(entry) = found.entry(name) {
                pending.push(entry.key().clone());
                entry.insert(View {
                    what,
                    over_it: Vec::new(),
                });
            }
        }
    }
    Ok(found)
}

/// The names SQL text reads, in lower case: its words and quoted names, its strings and
/// comments aside. More than the tables it reads, never fewer.
fn names_in(sql: &str) -> Vec<String> {
    let mut found = Vec::new();
    let bytes = sql.as_bytes();
    let mut index = 0;
    while index < sql.len() {
        let word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$';
        match skip(sql, index, Brackets::Quote) {
            Some(Skipped::Quoted(end)) if bytes[index] != b'$' => {
                let quote = bytes[index];
                if quote != b'\'' && end >= index + 2 {
                    let inner = &sql[index + 1..end - 1];
                    let name = match quote {
                        b'"' => inner.replace("\"\"", "\""),
                        b'`' => inner.replace("``", "`"),
                        _ => inner.to_owned(),
                    };
                    found.push(name.to_ascii_lowercase());
                }
                index = end;
            }
            Some(Skipped::Comment(end)) => index = end,
            _ if word(bytes[index]) => {
                let end = sql[index..]
                    .bytes()
                    .position(|byte| !word(byte))
                    .map_or(sql.len(), |length| index + length);
                found.push(sql[index..end].to_ascii_lowercase());
                index = end;
            }
            _ => {
                index += sql[index..].chars().next().map_or(1, char::len_utf8);
            }
        }
    }
    found
}

/// Drops `views`, each after every view that stands over it.
fn drop_views(tx: &mut Transaction<'_>, mut views: BTreeMap<String, View>) -> Result<()> {
    while !views.is_empty() {
        let next = views
            .iter()
            .find(|(_, view)| {
                view.over_it
                    .iter()
                    .all(|over| !views.keys().any(|name| name.eq_ignore_ascii_case(over)))
            })
            .map(|(name, _)| name.clone());
        // Views never stand over one another in a ring; were one found, the database refuses.
        let name = next.unwrap_or_else(|| views.keys().next().cloned().unwrap_or_default());
        let Some(view) = views.remove(&name) else {
            break;
        };
        let kind = if view.what == "materialized view" {
            "MATERIALIZED VIEW"
        } else {
            "VIEW"
        };
        tx.batch(&format!("DROP {kind} IF EXISTS {}", quote(&name)))?;
    }
    Ok(())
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
