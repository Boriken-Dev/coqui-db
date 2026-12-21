// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Text, bounds and hash indexes on SQLite and PostgreSQL: their names, the statements that
//! make and fill them, and what an open checks, adopts, replaces and drops of them.
//!
//! On PostgreSQL each is one index of the table. On SQLite a text or bounds index is a virtual
//! table (FTS5, R*Tree) beside the table, its rows named by the key when that is one whole
//! number and otherwise by a mapping table of the key, kept in step by three triggers.

use alloc::collections::BTreeSet;

use super::filter::named_columns;
use super::render::{key_columns, quote, written};
use super::sql::{Catalog, OBJECTS, columns, made_name, names, owner_of, part_type};
use super::table::{Declared, Def, TextSearch, sql_columns};
use crate::dialect::Dialect;
use crate::error::{Error, ErrorKind, Result};
#[cfg(feature = "testing")]
use crate::lex::{Brackets, Skipped, skip};
use crate::transaction::Transaction;
use crate::value::Value;

/// The alias of a mapping table inside a statement: a table's name never starts so.
const MAPPED: &str = "coqui_db_m";
/// The mapping table's own column, which the virtual table names a row by.
const MAP_ID: &str = "coqui_db_rowid";
/// The one column of a text index's FTS5 table.
const WORDS: &str = "w";
/// The SQLite version that deletes from a contentless FTS5 table.
const SQLITE_LEAST: (i64, i64) = (3, 43);

/// The hash a declared index is named by: its table and declaration, as the SQLite text of a
/// partial index's rows. The kind leads with a control character no column name holds, so no
/// plain index hashes alike.
fn hash(def: &Def, declared: &Declared) -> String {
    let mut parts: Vec<String> = vec![def.name.clone()];
    match declared {
        Declared::Text {
            column,
            search,
            only,
        } => {
            parts.push("\u{1}text".to_owned());
            parts.push(column.clone());
            parts.push(
                match search {
                    TextSearch::Words => "words",
                    TextSearch::Simple => "simple",
                }
                .to_owned(),
            );
            if let Some(only) = only {
                parts.push("where".to_owned());
                parts.push(written(def, only, Dialect::Sqlite));
            }
        }
        Declared::Bounds(columns) => {
            parts.push("\u{1}bounds".to_owned());
            parts.extend(columns.iter().cloned());
        }
        Declared::Hash(column) => {
            parts.push("\u{1}hash".to_owned());
            parts.push(column.clone());
        }
    }
    let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
    made_name("", &parts)
}

/// The index's name on PostgreSQL, and a hash index's on SQLite.
pub(crate) fn index_name(def: &Def, declared: &Declared) -> String {
    format!("coqui_ix_{}", hash(def, declared))
}

/// SQLite's virtual table of a text or bounds index.
pub(crate) fn virtual_name(def: &Def, declared: &Declared) -> Option<String> {
    match declared {
        Declared::Text { .. } => Some(format!("coqui_db_text_{}", hash(def, declared))),
        Declared::Bounds(_) => Some(format!("coqui_db_bounds_{}", hash(def, declared))),
        Declared::Hash(_) => None,
    }
}

/// SQLite's mapping table of a text or bounds index, on a table whose key is not one whole
/// number.
pub(crate) fn mapping_name(def: &Def, declared: &Declared) -> Option<String> {
    if def.integer_key().is_some() {
        return None;
    }
    virtual_name(def, declared).map(|name| mapping_of(&name))
}

fn mapping_of(virtual_table: &str) -> String {
    virtual_table
        .replacen("coqui_db_text_", "coqui_db_textkey_", 1)
        .replacen("coqui_db_bounds_", "coqui_db_boundskey_", 1)
}

/// The triggers that keep SQLite's virtual table `name` in step: after an insert, an update and
/// a delete.
fn triggers_of(name: &str) -> [String; 3] {
    ["i", "u", "d"].map(|end| format!("{name}_{end}"))
}

/// PostgreSQL's expression a text index is made of, and a match reads.
pub(crate) fn postgres_text(column: &str, search: TextSearch) -> String {
    match search {
        TextSearch::Words => format!("string_to_array({}, ' ')", quote(column)),
        TextSearch::Simple => format!("to_tsvector('simple'::regconfig, {})", quote(column)),
    }
}

/// PostgreSQL's box of a bounds index's columns, which its GiST index is made of.
pub(crate) fn postgres_box(columns: &[String; 4]) -> String {
    format!(
        "box(point({}, {}), point({}, {}))",
        quote(&columns[0]),
        quote(&columns[2]),
        quote(&columns[1]),
        quote(&columns[3])
    )
}

/// PostgreSQL's statement making `declared` of `def` as the index `name` on the table `table`.
fn postgres_create(def: &Def, declared: &Declared, name: &str, table: &str) -> String {
    let (method, of, only) = match declared {
        Declared::Text {
            column,
            search,
            only,
        } => ("gin", postgres_text(column, *search), only.as_ref()),
        Declared::Bounds(columns) => ("gist", postgres_box(columns), None),
        Declared::Hash(column) => ("hash", quote(column), None),
    };
    let only = only.map_or_else(String::new, |only| {
        format!(" WHERE {}", written(def, only, Dialect::Postgres))
    });
    format!(
        "CREATE INDEX IF NOT EXISTS {} ON {table} USING {method} ({of}){only}",
        quote(name)
    )
}

/// The rows of `def` a virtual table's `select` of row names answers, by the key when it is
/// one whole number and else through the mapping table `mapping`.
pub(crate) fn sqlite_rows(def: &Def, mapping: Option<&str>, select: &str) -> String {
    let keys = key_columns(def);
    match mapping {
        None => format!("{} IN ({select})", keys.join(", ")),
        Some(mapping) => {
            let mapped: Vec<String> = keys.iter().map(|key| format!("{MAPPED}.{key}")).collect();
            let outer = if keys.len() == 1 {
                keys[0].clone()
            } else {
                format!("({})", keys.join(", "))
            };
            format!(
                "{outer} IN (SELECT {} FROM {} AS {MAPPED} WHERE {MAPPED}.{} IN ({select}))",
                mapped.join(", "),
                quote(mapping),
                quote(MAP_ID)
            )
        }
    }
}

/// What the SQLite triggers and fill write of one kind of virtual table.
struct Shape {
    /// The virtual table's column naming a row.
    id: &'static str,
    /// Its other columns, and what fills each, of the table's row.
    columns: Vec<(&'static str, String)>,
    /// When a row is in the virtual table.
    guard: String,
    /// The table's columns whose change moves a row in or out, or changes it.
    watched: Vec<String>,
    /// The statement making the virtual table.
    create: String,
}

fn shape(def: &Def, declared: &Declared, name: &str) -> Option<Shape> {
    match declared {
        Declared::Text {
            column,
            search,
            only,
        } => {
            let tokenize = match search {
                TextSearch::Words => "ascii",
                TextSearch::Simple => "unicode61 remove_diacritics 0",
            };
            let mut guard = format!("{} IS NOT NULL", quote(column));
            let mut watched = vec![column.clone()];
            if let Some(only) = only {
                guard = format!("{guard} AND ({})", written(def, only, Dialect::Sqlite));
                for named in named_columns(only) {
                    if !watched.contains(&named) {
                        watched.push(named);
                    }
                }
            }
            Some(Shape {
                id: "rowid",
                columns: vec![(WORDS, quote(column))],
                guard,
                watched: watched
                    .iter()
                    .flat_map(|name| def.stored_columns(core::slice::from_ref(name)))
                    .collect(),
                create: format!(
                    "CREATE VIRTUAL TABLE {} USING fts5({WORDS}, content='', contentless_delete=1, \
                     tokenize='{tokenize}')",
                    quote(name)
                ),
            })
        }
        Declared::Bounds(columns) => {
            let [min_x, max_x, min_y, max_y] = columns.each_ref().map(|column| quote(column));
            Some(Shape {
                id: "id",
                columns: vec![
                    ("min_x", min_x.clone()),
                    ("max_x", max_x.clone()),
                    ("min_y", min_y.clone()),
                    ("max_y", max_y.clone()),
                ],
                guard: format!("{min_x} <= {max_x} AND {min_y} <= {max_y}"),
                watched: columns.to_vec(),
                create: format!(
                    "CREATE VIRTUAL TABLE {} USING rtree(id, min_x, max_x, min_y, max_y)",
                    quote(name)
                ),
            })
        }
        Declared::Hash(_) => None,
    }
}

/// SQLite's statements making `declared` of `def`, then filling it from the rows there, then
/// its triggers.
pub(crate) fn sqlite_create(def: &Def, declared: &Declared) -> Vec<String> {
    let table = quote(&def.name);
    let Some(name) = virtual_name(def, declared) else {
        let Declared::Hash(column) = declared else {
            return Vec::new();
        };
        return vec![format!(
            "CREATE INDEX IF NOT EXISTS {} ON {table} ({})",
            quote(&index_name(def, declared)),
            quote(column)
        )];
    };
    let Some(shape) = shape(def, declared, &name) else {
        return Vec::new();
    };
    let mapping = mapping_name(def, declared);
    let keys = key_columns(def);
    // A row's name in the virtual table, of a row of the table qualified by `of`.
    let id_of = |of: &str| match &mapping {
        None => format!("{of}{}", keys[0]),
        Some(mapping) => {
            let pairs: Vec<String> = keys
                .iter()
                .map(|key| format!("{MAPPED}.{key} = {of}{key}"))
                .collect();
            format!(
                "(SELECT {MAPPED}.{} FROM {} AS {MAPPED} WHERE {})",
                quote(MAP_ID),
                quote(mapping),
                pairs.join(" AND ")
            )
        }
    };
    let names: Vec<&str> = shape.columns.iter().map(|(column, _)| *column).collect();
    let values: Vec<&str> = shape
        .columns
        .iter()
        .map(|(_, value)| value.as_str())
        .collect();
    let insert_head = format!(
        "INSERT INTO {} ({}, {})",
        quote(&name),
        shape.id,
        names.join(", ")
    );
    let this_row = |of: &str| -> String {
        keys.iter()
            .map(|key| format!("{key} = {of}{key}"))
            .collect::<Vec<_>>()
            .join(" AND ")
    };
    let insert_new = format!(
        "{insert_head} SELECT {}, {} FROM {table} WHERE {} AND {}",
        id_of(&format!("{table}.")),
        values.join(", "),
        this_row("new."),
        shape.guard
    );
    let delete_old = format!(
        "DELETE FROM {} WHERE {} = {}",
        quote(&name),
        shape.id,
        id_of("old.")
    );
    let mut statements = vec![shape.create.clone()];
    let mut on_insert = Vec::new();
    let mut on_delete = vec![delete_old.clone()];
    if let Some(mapping) = &mapping {
        let mut columns: Vec<String> = Vec::new();
        for index in &def.key {
            let column = &def.columns[*index];
            for (part, part_name) in sql_columns(column).iter().enumerate() {
                columns.push(format!(
                    "{} {} NOT NULL",
                    quote(part_name),
                    part_type(column, part, Dialect::Sqlite)
                ));
            }
        }
        statements.push(format!(
            "CREATE TABLE {} ({} INTEGER PRIMARY KEY AUTOINCREMENT, {}, UNIQUE ({}))",
            quote(mapping),
            quote(MAP_ID),
            columns.join(", "),
            keys.join(", ")
        ));
        statements.push(format!(
            "INSERT INTO {} ({}) SELECT {} FROM {table}",
            quote(mapping),
            keys.join(", "),
            keys.join(", ")
        ));
        let new_keys: Vec<String> = keys.iter().map(|key| format!("new.{key}")).collect();
        on_insert.push(format!(
            "INSERT INTO {} ({}) VALUES ({})",
            quote(mapping),
            keys.join(", "),
            new_keys.join(", ")
        ));
        on_delete.push(format!(
            "DELETE FROM {} WHERE {}",
            quote(mapping),
            this_row("old.")
        ));
    }
    statements.push(format!(
        "{insert_head} SELECT {}, {} FROM {table} WHERE {}",
        id_of(&format!("{table}.")),
        values.join(", "),
        shape.guard
    ));
    on_insert.push(insert_new.clone());
    let [after_insert, after_update, after_delete] = triggers_of(&name);
    let body = |steps: &[String]| -> String {
        steps
            .iter()
            .map(|step| format!("{step}; "))
            .collect::<String>()
    };
    statements.push(format!(
        "CREATE TRIGGER {} AFTER INSERT ON {table} BEGIN {}END",
        quote(&after_insert),
        body(&on_insert)
    ));
    // A key changed by SQL moves the row: its virtual-table row goes by the old key, the mapping
    // row (its id kept) follows the key, and the row comes back under the new one.
    let mut watched: Vec<String> = shape.watched.iter().map(|name| quote(name)).collect();
    for key in &keys {
        if !watched.contains(key) {
            watched.push(key.clone());
        }
    }
    let changed: Vec<String> = watched
        .iter()
        .map(|column| format!("old.{column} IS NOT new.{column}"))
        .collect();
    let mut on_update = vec![delete_old];
    if let Some(mapping) = &mapping {
        let moved: Vec<String> = keys
            .iter()
            .map(|key| format!("{key} = new.{key}"))
            .collect();
        let key_changed: Vec<String> = keys
            .iter()
            .map(|key| format!("old.{key} IS NOT new.{key}"))
            .collect();
        on_update.push(format!(
            "UPDATE {} SET {} WHERE {} AND ({})",
            quote(mapping),
            moved.join(", "),
            this_row("old."),
            key_changed.join(" OR ")
        ));
    }
    on_update.push(insert_new);
    statements.push(format!(
        "CREATE TRIGGER {} AFTER UPDATE OF {} ON {table} WHEN {} BEGIN {}END",
        quote(&after_update),
        watched.join(", "),
        changed.join(" OR "),
        body(&on_update)
    ));
    statements.push(format!(
        "CREATE TRIGGER {} AFTER DELETE ON {table} BEGIN {}END",
        quote(&after_delete),
        body(&on_delete)
    ));
    statements
}

/// The table's columns the insert trigger `trigger` (its SQL) of SQLite's virtual table `name`
/// writes into it, in order, as [`sqlite_create`] writes the trigger: what the text or bounds
/// index is of. `None` for a trigger of another shape.
#[cfg(feature = "testing")]
pub(crate) fn sqlite_indexed(trigger: &str, name: &str) -> Option<Vec<String>> {
    let head = format!("INSERT INTO {} (", quote(name));
    let rest = &trigger[trigger.rfind(&head)? + head.len()..];
    let rest = &rest[rest.find(") SELECT ")? + ") SELECT ".len()..];
    let bytes = rest.as_bytes();
    let mut items: Vec<&str> = Vec::new();
    let (mut depth, mut start, mut index) = (0_usize, 0, 0);
    while index < rest.len() {
        if let Some(Skipped::Quoted(end) | Skipped::Comment(end)) =
            skip(rest, index, Brackets::Quote)
        {
            index = end;
            continue;
        }
        match bytes[index] {
            b'(' => depth += 1,
            b')' => depth = depth.checked_sub(1)?,
            b',' if depth == 0 => {
                items.push(rest[start..index].trim());
                start = index + 1;
            }
            b' ' if depth == 0 && bytes[index..].starts_with(b" FROM ") => {
                items.push(rest[start..index].trim());
                break;
            }
            _ => {}
        }
        index += rest[index..].chars().next().map_or(1, char::len_utf8);
    }
    // The first item names the row; each other is one of the table's columns, quoted.
    items
        .into_iter()
        .skip(1)
        .map(|item| {
            item.strip_prefix('"')?
                .strip_suffix('"')
                .map(|name| name.replace("\"\"", "\""))
        })
        .collect()
}

/// The names of SQLite's triggers on `table`, as written.
fn sqlite_triggers(tx: &mut Transaction<'_>, table: Option<&str>) -> Result<Vec<String>> {
    let rows = match table {
        Some(table) => tx.query(
            "SELECT name FROM sqlite_master WHERE type = 'trigger' AND tbl_name = $1 \
             COLLATE NOCASE",
            &[Value::from(table)],
        )?,
        None => tx.query("SELECT name FROM sqlite_master WHERE type = 'trigger'", &[])?,
    };
    rows.iter().map(|row| row.text(0)).collect()
}

/// What the database lacks of `declared` of `def`: nothing when it is all there.
fn missing(
    tx: &mut Transaction<'_>,
    def: &Def,
    declared: &Declared,
    held: &Held,
) -> Result<Vec<String>> {
    let mut lacking = Vec::new();
    let mut need = |name: String, set: &BTreeSet<String>| {
        if !set.contains(&name.to_ascii_lowercase()) {
            lacking.push(name);
        }
    };
    match (tx.dialect(), virtual_name(def, declared)) {
        (Dialect::Sqlite, Some(name)) => {
            for trigger in triggers_of(&name) {
                need(trigger, &held.triggers);
            }
            if let Some(mapping) = mapping_name(def, declared) {
                need(mapping, &held.tables);
            }
            need(name, &held.tables);
        }
        _ => need(index_name(def, declared), &held.indexes),
    }
    Ok(lacking)
}

/// The names a database holds, in lower case.
struct Held {
    tables: BTreeSet<String>,
    indexes: BTreeSet<String>,
    triggers: BTreeSet<String>,
}

impl Held {
    fn read(tx: &mut Transaction<'_>) -> Result<Self> {
        let triggers = if tx.dialect() == Dialect::Sqlite {
            sqlite_triggers(tx, None)?
                .iter()
                .map(|name| name.to_ascii_lowercase())
                .collect()
        } else {
            BTreeSet::new()
        };
        Ok(Self {
            tables: names(tx, &Catalog::Tables)?,
            indexes: names(tx, &Catalog::Indexes)?,
            triggers,
        })
    }
}

/// Each declared index of `def` the database lacks, as an open names it.
pub(crate) fn lacking(tx: &mut Transaction<'_>, def: &Def) -> Result<Vec<String>> {
    let held = Held::read(tx)?;
    let mut found = Vec::new();
    for declared in &def.declared {
        if !missing(tx, def, declared, &held)?.is_empty() {
            found.push(format!("{} of table {}", declared.what(), def.name));
        }
    }
    Ok(found)
}

/// Makes `declared` of `def` from the rows there, unless the database holds it. Whatever of
/// it is there but not whole (a virtual table whose triggers were dropped) is made again.
fn make(tx: &mut Transaction<'_>, def: &Def, declared: &Declared) -> Result<()> {
    let held = Held::read(tx)?;
    if missing(tx, def, declared, &held)?.is_empty() {
        return Ok(());
    }
    match tx.dialect() {
        Dialect::Postgres => tx.batch(&postgres_create(
            def,
            declared,
            &index_name(def, declared),
            &quote(&def.name),
        )),
        _ => {
            drop_parts(tx, def, declared)?;
            for statement in sqlite_create(def, declared) {
                tx.batch(&statement)?;
            }
            Ok(())
        }
    }
}

/// Drops SQLite's virtual table, mapping table and triggers of `declared`, where present.
fn drop_parts(tx: &mut Transaction<'_>, def: &Def, declared: &Declared) -> Result<()> {
    let Some(name) = virtual_name(def, declared) else {
        return Ok(());
    };
    for trigger in triggers_of(&name) {
        tx.batch(&format!("DROP TRIGGER IF EXISTS {}", quote(&trigger)))?;
    }
    tx.batch(&format!("DROP TABLE IF EXISTS {}", quote(&name)))?;
    tx.batch(&format!(
        "DROP TABLE IF EXISTS {}",
        quote(&mapping_of(&name))
    ))
}

/// Makes every declared index of `def` the database lacks: with the table, after a copy's
/// rows, at adoption (where PostgreSQL first takes an identical index of another name).
pub(crate) fn make_all(tx: &mut Transaction<'_>, def: &Def, adopting: bool) -> Result<()> {
    let have = columns(tx, &def.name)?;
    for declared in &def.declared {
        let named = match declared {
            Declared::Text { column, only, .. } => {
                let mut named = vec![column.clone()];
                named.extend(only.iter().flat_map(named_columns));
                named
            }
            Declared::Bounds(columns) => columns.to_vec(),
            Declared::Hash(column) => vec![column.clone()],
        };
        // A column an adopted table lacks is for the open's check to name.
        if !def
            .stored_columns(&named)
            .iter()
            .all(|name| have.contains_key(&name.to_ascii_lowercase()))
        {
            continue;
        }
        if adopting && tx.dialect() == Dialect::Postgres {
            adopt(tx, def, declared)?;
        }
        make(tx, def, declared)?;
    }
    Ok(())
}

/// What a step does for `declared` of `def`: on PostgreSQL an identical index of another name
/// is taken and renamed (its `objects` digest forgotten); every name of `replacing` that is not
/// the one taken is dropped; then the index is made from the rows unless taken.
pub(crate) fn step(
    tx: &mut Transaction<'_>,
    schema: &str,
    def: &Def,
    declared: &Declared,
    replacing: &[String],
) -> Result<()> {
    let taken = if tx.dialect() == Dialect::Postgres {
        adopt(tx, def, declared)?
    } else {
        None
    };
    let dropped: Vec<&String> = replacing
        .iter()
        .filter(|name| {
            taken
                .as_ref()
                .is_none_or(|taken| !taken.eq_ignore_ascii_case(name))
        })
        .collect();
    drop_replaced(tx, schema, def, &dropped)?;
    make(tx, def, declared)
}

/// On PostgreSQL, takes an index of `def`'s table identical to `declared` (by PostgreSQL's own
/// text of the two, past their names) under another name: renamed to the declared one, its
/// `objects` digest row deleted. Answers the name it had.
fn adopt(tx: &mut Transaction<'_>, def: &Def, declared: &Declared) -> Result<Option<String>> {
    let ours = index_name(def, declared);
    if names(tx, &Catalog::Indexes)?.contains(&ours) {
        return Ok(None);
    }
    let wanted = probe(tx, def, declared)?;
    let candidates = tx.query(
        "SELECT i.relname::text, pg_get_indexdef(i.oid) FROM pg_catalog.pg_index x \
         JOIN pg_catalog.pg_class i ON i.oid = x.indexrelid \
         JOIN pg_catalog.pg_class t ON t.oid = x.indrelid \
         JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace \
         WHERE n.nspname = current_schema() AND t.relname::text = $1 \
         AND NOT x.indisunique AND NOT x.indisprimary ORDER BY 1",
        &[Value::from(def.name.as_str())],
    )?;
    for candidate in candidates {
        let (name, definition) = (candidate.text(0)?, candidate.text(1)?);
        if definition.starts_with("CREATE INDEX ") && tail(&definition) == Some(wanted.as_str()) {
            tx.batch(&format!(
                "ALTER INDEX {} RENAME TO {}",
                quote(&name),
                quote(&ours)
            ))?;
            forget_objects(tx, &[&name])?;
            return Ok(Some(name));
        }
    }
    Ok(None)
}

/// PostgreSQL's own text of `declared` past its table's name: the index made on an empty
/// temporary copy of the table's columns, read back, and dropped with it.
fn probe(tx: &mut Transaction<'_>, def: &Def, declared: &Declared) -> Result<String> {
    tx.batch(&format!(
        "CREATE TEMPORARY TABLE coqui_db_probe (LIKE {})",
        quote(&def.name)
    ))?;
    tx.batch(&postgres_create(
        def,
        declared,
        "coqui_db_probe_ix",
        "pg_temp.coqui_db_probe",
    ))?;
    let text = tx
        .query_opt(
            "SELECT pg_get_indexdef(c.oid) FROM pg_catalog.pg_class c \
             WHERE c.relname = 'coqui_db_probe_ix' AND c.relnamespace = pg_my_temp_schema()",
            &[],
        )?
        .map(|row| row.text(0))
        .transpose()?
        .unwrap_or_default();
    tx.batch("DROP TABLE pg_temp.coqui_db_probe")?;
    Ok(tail(&text).unwrap_or_default().to_owned())
}

/// The text of an index's definition from its access method on: what two indexes of one
/// table share when they are alike but for their names.
fn tail(definition: &str) -> Option<&str> {
    definition.find(" USING ").map(|at| &definition[at..])
}

/// Deletes the `objects` digest rows of `names`, which a step drops or takes.
fn forget_objects(tx: &mut Transaction<'_>, names_gone: &[&str]) -> Result<()> {
    if !names(tx, &Catalog::Tables)?.contains(OBJECTS) {
        return Ok(());
    }
    for name in names_gone {
        tx.execute(
            &format!("DELETE FROM {OBJECTS} WHERE lower(name) = lower($1)"),
            &[Value::from(*name)],
        )?;
    }
    Ok(())
}

/// Drops each name of `replacing` that the database holds, as a step's
/// [`replacing`](crate::records::Step::replacing) says.
pub(crate) fn drop_replacing(
    tx: &mut Transaction<'_>,
    schema: &str,
    def: &Def,
    replacing: &[String],
) -> Result<()> {
    let names: Vec<&String> = replacing.iter().collect();
    drop_replaced(tx, schema, def, &names)
}

/// What a name `replacing` gives is, in the database.
enum Replaced {
    Index,
    Table,
    View,
    MaterializedView,
    Trigger,
    Column,
    Absent,
}

fn replaced(tx: &mut Transaction<'_>, table: &str, name: &str) -> Result<Replaced> {
    let kind = match tx.dialect() {
        Dialect::Postgres => tx
            .query_opt(
                "SELECT c.relkind::text FROM pg_catalog.pg_class c \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = current_schema() AND c.relname::text = $1",
                &[Value::from(name)],
            )?
            .map(|row| row.text(0))
            .transpose()?
            .map(|kind| match kind.as_str() {
                "i" | "I" => Replaced::Index,
                "r" | "p" => Replaced::Table,
                "v" => Replaced::View,
                "m" => Replaced::MaterializedView,
                _ => Replaced::Absent,
            }),
        _ => tx
            .query_opt(
                "SELECT type FROM sqlite_master WHERE name = $1 COLLATE NOCASE",
                &[Value::from(name)],
            )?
            .map(|row| row.text(0))
            .transpose()?
            .map(|kind| match kind.as_str() {
                "index" => Replaced::Index,
                "table" => Replaced::Table,
                "view" => Replaced::View,
                "trigger" => Replaced::Trigger,
                _ => Replaced::Absent,
            }),
    };
    if let Some(kind) = kind {
        return Ok(kind);
    }
    let (column, trigger) = match tx.dialect() {
        Dialect::Postgres => (
            "SELECT 1 FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c \
             ON c.oid = a.attrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = current_schema() AND c.relname::text = $1 \
             AND a.attname::text = $2 AND a.attnum > 0 AND NOT a.attisdropped",
            "SELECT 1 FROM pg_catalog.pg_trigger g JOIN pg_catalog.pg_class c \
             ON c.oid = g.tgrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = current_schema() AND c.relname::text = $1 \
             AND g.tgname::text = $2",
        ),
        _ => (
            "SELECT 1 FROM pragma_table_xinfo($1) WHERE name = $2 COLLATE NOCASE",
            "SELECT 1 WHERE 0 = 1 AND $1 = $2",
        ),
    };
    let params = [Value::from(table), Value::from(name)];
    if tx.query_opt(column, &params)?.is_some() {
        return Ok(Replaced::Column);
    }
    if tx.query_opt(trigger, &params)?.is_some() {
        return Ok(Replaced::Trigger);
    }
    Ok(Replaced::Absent)
}

/// Drops each of `replaced_names`, whatever it is (an index, a table, a view, a trigger, a
/// column of `def`'s table), columns last; refuses a table a record schema owns.
fn drop_replaced(
    tx: &mut Transaction<'_>,
    schema: &str,
    def: &Def,
    replaced_names: &[&String],
) -> Result<()> {
    let table = quote(&def.name);
    let mut columns = Vec::new();
    for name in replaced_names {
        let quoted = quote(name);
        match replaced(tx, &def.name, name)? {
            Replaced::Index => tx.batch(&format!("DROP INDEX IF EXISTS {quoted}"))?,
            Replaced::Table => {
                if let Some(owner) = owner_of(tx, name)? {
                    return Err(Error::usage(format!(
                        "a step of the record schema {schema} replaces table {name}, which the \
                         record schema {owner} owns: retire a record table instead"
                    )));
                }
                // An FTS5 or R*Tree table drops its shadow tables with it.
                tx.batch(&format!("DROP TABLE IF EXISTS {quoted}"))?;
            }
            Replaced::View => tx.batch(&format!("DROP VIEW IF EXISTS {quoted}"))?,
            Replaced::MaterializedView => {
                tx.batch(&format!("DROP MATERIALIZED VIEW IF EXISTS {quoted}"))?;
            }
            Replaced::Trigger if tx.dialect() == Dialect::Postgres => {
                tx.batch(&format!("DROP TRIGGER IF EXISTS {quoted} ON {table}"))?;
            }
            Replaced::Trigger => tx.batch(&format!("DROP TRIGGER IF EXISTS {quoted}"))?,
            Replaced::Column => columns.push(quoted),
            Replaced::Absent => {}
        }
    }
    for column in columns {
        let exists = if tx.dialect() == Dialect::Postgres {
            " IF EXISTS"
        } else {
            ""
        };
        tx.batch(&format!("ALTER TABLE {table} DROP COLUMN{exists} {column}"))?;
    }
    let gone: Vec<&str> = replaced_names.iter().map(|name| name.as_str()).collect();
    forget_objects(tx, &gone)
}

/// Drops the virtual and mapping tables of SQLite's text and bounds indexes on `table`, found
/// by their triggers, before the table goes: a copy or a retire drops them with it.
pub(crate) fn drop_of(tx: &mut Transaction<'_>, table: &str) -> Result<()> {
    if tx.dialect() != Dialect::Sqlite {
        return Ok(());
    }
    let mut found: Vec<String> = Vec::new();
    for trigger in sqlite_triggers(tx, Some(table))? {
        let lower = trigger.to_ascii_lowercase();
        if (lower.starts_with("coqui_db_text_") || lower.starts_with("coqui_db_bounds_"))
            && lower.len() > 2
        {
            let name = trigger[..trigger.len() - 2].to_owned();
            if !found.contains(&name) {
                found.push(name);
            }
        }
    }
    for name in found {
        for trigger in triggers_of(&name) {
            tx.batch(&format!("DROP TRIGGER IF EXISTS {}", quote(&trigger)))?;
        }
        tx.batch(&format!("DROP TABLE IF EXISTS {}", quote(&name)))?;
        tx.batch(&format!(
            "DROP TABLE IF EXISTS {}",
            quote(&mapping_of(&name))
        ))?;
    }
    Ok(())
}

/// The indexes `def`'s declared ones are among a table's, in lower case: what a copy lets go
/// with the old table and makes on the new one.
pub(crate) fn index_names(def: &Def) -> Vec<String> {
    def.declared
        .iter()
        .map(|declared| index_name(def, declared))
        .collect()
}

/// Refuses, before anything is made, a SQLite library that cannot keep what the tables
/// declare: FTS5 and a delete from a contentless FTS5 table (3.43) for a text index, the R*Tree
/// for a bounds index.
pub(crate) fn refuse_unsupported(tx: &mut Transaction<'_>, defs: &[Def]) -> Result<()> {
    if tx.dialect() != Dialect::Sqlite {
        return Ok(());
    }
    let text = defs
        .iter()
        .flat_map(|def| &def.declared)
        .any(|declared| matches!(declared, Declared::Text { .. }));
    let bounds = defs.iter().any(|def| def.bounds().is_some());
    if !text && !bounds {
        return Ok(());
    }
    let options: Vec<String> = tx
        .query("SELECT compile_options FROM pragma_compile_options", &[])?
        .iter()
        .map(|row| row.text(0))
        .collect::<Result<_>>()?;
    let has = |option: &str| options.iter().any(|held| held == option);
    let version = tx
        .query_opt("SELECT sqlite_version()", &[])?
        .map(|row| row.text(0))
        .transpose()?
        .unwrap_or_default();
    let mut parts = version
        .split('.')
        .map(|part| part.parse::<i64>().unwrap_or(0));
    let held = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    let mut lacking = Vec::new();
    if text && !has("ENABLE_FTS5") {
        lacking.push("FTS5, which a text index needs".to_owned());
    }
    if text && held < SQLITE_LEAST {
        lacking.push(format!(
            "version {}.{} or later, which a text index needs (this is {version})",
            SQLITE_LEAST.0, SQLITE_LEAST.1
        ));
    }
    if bounds && !has("ENABLE_RTREE") {
        lacking.push("the R*Tree, which a bounds index needs".to_owned());
    }
    if lacking.is_empty() {
        return Ok(());
    }
    Err(Error::new(
        ErrorKind::Unsupported,
        format!("this SQLite lacks {}", lacking.join(", and ")),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::records::{Bounds, Filter, Table};

    #[derive(guatiao::ToValue, guatiao::FromValue, guatiao::Schema)]
    struct Report {
        id: String,
        scope: String,
        words: String,
        x0: f64,
        x1: f64,
        y0: f64,
        y1: f64,
    }

    fn reports() -> Def {
        Table::new::<Report>("reports")
            .key(&["id"])
            .text_index("words", TextSearch::Words)
            .bounds_index(Bounds {
                min_x: "x0",
                max_x: "x1",
                min_y: "y0",
                max_y: "y1",
            })
            .hash_index("scope")
            .checked()
            .expect("declared")
            .clone()
    }

    #[test]
    fn names_hash_the_declaration_and_differ_by_kind() {
        let def = reports();
        let text = &def.declared[0];
        let bounds = &def.declared[1];
        let named = virtual_name(&def, text).unwrap();
        assert!(
            named.starts_with("coqui_db_text_") && named.len() == 30,
            "{named}"
        );
        assert!(
            mapping_name(&def, text)
                .unwrap()
                .starts_with("coqui_db_textkey_")
        );
        assert!(
            mapping_name(&def, bounds)
                .unwrap()
                .starts_with("coqui_db_boundskey_")
        );
        assert_ne!(index_name(&def, text), index_name(&def, bounds));
        let partial = Table::new::<Report>("reports")
            .key(&["id"])
            .text_index_where("words", TextSearch::Words, &Filter::eq("scope", "a"))
            .checked()
            .unwrap()
            .clone();
        assert_ne!(
            index_name(&def, text),
            index_name(&partial, &partial.declared[0])
        );
    }

    #[test]
    fn postgres_makes_one_expression_index_per_declaration() {
        let def = reports();
        let made: Vec<String> = def
            .declared
            .iter()
            .map(|declared| postgres_create(&def, declared, "ix", "\"reports\""))
            .collect();
        assert_eq!(
            made,
            [
                "CREATE INDEX IF NOT EXISTS \"ix\" ON \"reports\" USING gin \
                 (string_to_array(\"words\", ' '))",
                "CREATE INDEX IF NOT EXISTS \"ix\" ON \"reports\" USING gist \
                 (box(point(\"x0\", \"y0\"), point(\"x1\", \"y1\")))",
                "CREATE INDEX IF NOT EXISTS \"ix\" ON \"reports\" USING hash (\"scope\")",
            ]
        );
        let simple = Table::new::<Report>("reports")
            .key(&["id"])
            .text_index_where("words", TextSearch::Simple, &Filter::is_null("scope"))
            .checked()
            .unwrap()
            .clone();
        assert_eq!(
            postgres_create(&simple, &simple.declared[0], "ix", "\"reports\""),
            "CREATE INDEX IF NOT EXISTS \"ix\" ON \"reports\" USING gin \
             (to_tsvector('simple'::regconfig, \"words\")) WHERE \"scope\" IS NULL"
        );
    }

    #[cfg(feature = "testing")]
    #[test]
    fn the_columns_of_a_text_or_bounds_index_read_back_from_its_insert_trigger() {
        #[derive(guatiao::ToValue, guatiao::FromValue, guatiao::Schema)]
        struct Numbered {
            n: i64,
            #[map(rename = "odd \"name\", (with) FROM")]
            odd: String,
        }
        let numbered = Table::new::<Numbered>("numbered")
            .key(&["n"])
            .text_index("odd \"name\", (with) FROM", TextSearch::Simple)
            .checked()
            .expect("declared")
            .clone();
        let cases = [
            (reports(), 0, vec!["words"]),
            (reports(), 1, vec!["x0", "x1", "y0", "y1"]),
            (numbered, 0, vec!["odd \"name\", (with) FROM"]),
        ];
        for (def, at, expected) in cases {
            let declared = &def.declared[at];
            let name = virtual_name(&def, declared).unwrap();
            let head = format!("CREATE TRIGGER {}", quote(&format!("{name}_i")));
            let trigger = sqlite_create(&def, declared)
                .into_iter()
                .find(|statement| statement.starts_with(&head))
                .expect("an insert trigger");
            assert_eq!(
                sqlite_indexed(&trigger, &name),
                Some(expected.iter().map(|column| column.to_string()).collect()),
                "{trigger}"
            );
        }
        assert_eq!(
            sqlite_indexed("CREATE TRIGGER x AFTER INSERT ON t BEGIN END", "v"),
            None
        );
    }

    #[test]
    fn sqlite_keeps_a_text_key_in_a_mapping_table_and_three_triggers() {
        let def = reports();
        let text = &def.declared[0];
        let v = quote(&virtual_name(&def, text).unwrap());
        let m = quote(&mapping_name(&def, text).unwrap());
        let made = sqlite_create(&def, text);
        let id_of = |of: &str| {
            format!(
                "(SELECT coqui_db_m.\"coqui_db_rowid\" FROM {m} AS coqui_db_m WHERE \
                 coqui_db_m.\"id\" = {of}\"id\")"
            )
        };
        let insert = format!(
            "INSERT INTO {v} (rowid, w) SELECT {}, \"words\" FROM \"reports\" WHERE \"id\" = \
             new.\"id\" AND \"words\" IS NOT NULL",
            id_of("\"reports\".")
        );
        let delete = format!("DELETE FROM {v} WHERE rowid = {}", id_of("old."));
        let trigger = |end: &str| quote(&format!("{}_{end}", &v[1..v.len() - 1]));
        assert_eq!(
            made,
            [
                format!(
                    "CREATE VIRTUAL TABLE {v} USING fts5(w, content='', contentless_delete=1, \
                     tokenize='ascii')"
                ),
                format!(
                    "CREATE TABLE {m} (\"coqui_db_rowid\" INTEGER PRIMARY KEY AUTOINCREMENT, \
                     \"id\" TEXT NOT NULL, UNIQUE (\"id\"))"
                ),
                format!("INSERT INTO {m} (\"id\") SELECT \"id\" FROM \"reports\""),
                format!(
                    "INSERT INTO {v} (rowid, w) SELECT {}, \"words\" FROM \"reports\" WHERE \
                     \"words\" IS NOT NULL",
                    id_of("\"reports\".")
                ),
                format!(
                    "CREATE TRIGGER {} AFTER INSERT ON \"reports\" BEGIN INSERT INTO {m} \
                     (\"id\") VALUES (new.\"id\"); {insert}; END",
                    trigger("i")
                ),
                format!(
                    "CREATE TRIGGER {} AFTER UPDATE OF \"words\", \"id\" ON \"reports\" WHEN \
                     old.\"words\" IS NOT new.\"words\" OR old.\"id\" IS NOT new.\"id\" BEGIN \
                     {delete}; UPDATE {m} SET \"id\" = new.\"id\" WHERE \"id\" = old.\"id\" AND \
                     (old.\"id\" IS NOT new.\"id\"); {insert}; END",
                    trigger("u")
                ),
                format!(
                    "CREATE TRIGGER {} AFTER DELETE ON \"reports\" BEGIN {delete}; DELETE FROM \
                     {m} WHERE \"id\" = old.\"id\"; END",
                    trigger("d")
                ),
            ]
        );
    }

    fn rendered(def: &Def, filter: &Filter, dialect: Dialect) -> (String, Vec<Value>) {
        filter.check(def, Some(dialect)).expect("checked");
        let mut params = Vec::new();
        let text = super::super::render::condition(def, &filter.0, dialect, &mut params);
        let values = params
            .into_iter()
            .map(|param| match param {
                super::super::plan::Param::Value(value) => value,
                other => panic!("not a value: {other:?}"),
            })
            .collect();
        (text, values)
    }

    #[test]
    fn matches_renders_per_store_and_search() {
        use crate::records::Words;
        let def = reports();
        let v = quote(&virtual_name(&def, &def.declared[0]).unwrap());
        let m = quote(&mapping_name(&def, &def.declared[0]).unwrap());
        let any = Filter::matches("words", Words::any(["Or", "café"]).unwrap());
        assert_eq!(
            rendered(&def, &any, Dialect::Sqlite),
            (
                format!(
                    "\"id\" IN (SELECT coqui_db_m.\"id\" FROM {m} AS coqui_db_m WHERE \
                     coqui_db_m.\"coqui_db_rowid\" IN (SELECT rowid FROM {v} WHERE {v} MATCH $1))"
                ),
                vec![Value::from("\"or\" OR \"café\"")]
            )
        );
        assert_eq!(
            rendered(&def, &any, Dialect::Postgres),
            (
                "string_to_array(\"words\", ' ') && string_to_array($1, ' ')".to_owned(),
                vec![Value::from("or café")]
            )
        );
        let phrase = Filter::matches("words", Words::phrase("a b").unwrap());
        assert_eq!(
            rendered(&def, &phrase, Dialect::Postgres),
            (
                "(string_to_array(\"words\", ' ') @> string_to_array($1, ' ') AND strpos(' ' || \
                 \"words\" || ' ', $2) > 0)"
                    .to_owned(),
                vec![Value::from("a b"), Value::from(" a b ")]
            )
        );
        let all = Filter::matches("words", Words::all("a b").unwrap());
        assert_eq!(
            rendered(&def, &all, Dialect::Postgres).0,
            "string_to_array(\"words\", ' ') @> string_to_array($1, ' ')"
        );
        #[derive(guatiao::ToValue, guatiao::FromValue, guatiao::Schema)]
        struct Value_ {
            id: i64,
            text: String,
            num: Option<f64>,
        }
        let values = Table::new::<Value_>("values")
            .key(&["id"])
            .text_index_where("text", TextSearch::Simple, &Filter::is_null("num"))
            .checked()
            .unwrap()
            .clone();
        let w = quote(&virtual_name(&values, &values.declared[0]).unwrap());
        let any = Filter::matches("text", Words::any(["a", "b"]).unwrap());
        assert_eq!(
            rendered(&values, &any, Dialect::Sqlite).0,
            format!("\"id\" IN (SELECT rowid FROM {w} WHERE {w} MATCH $1)")
        );
        assert_eq!(
            rendered(&values, &any, Dialect::Postgres),
            (
                "(\"num\" IS NULL AND to_tsvector('simple'::regconfig, \"text\") @@ \
                 (plainto_tsquery('simple'::regconfig, $1) || plainto_tsquery('simple'::regconfig, \
                 $2)))"
                    .to_owned(),
                vec![Value::from("a"), Value::from("b")]
            )
        );
        let phrase = Filter::matches("text", Words::phrase("a b").unwrap());
        assert_eq!(
            rendered(&values, &phrase, Dialect::Postgres).0,
            "(\"num\" IS NULL AND to_tsvector('simple'::regconfig, \"text\") @@ \
             phraseto_tsquery('simple'::regconfig, $1))"
        );
        let long = "a".repeat(2048);
        let none = Filter::matches("text", Words::any([long.as_str()]).unwrap());
        assert_eq!(rendered(&values, &none, Dialect::Sqlite).0, "1 = 0");
    }

    #[test]
    fn an_area_narrows_by_the_index_and_decides_by_the_columns() {
        use crate::records::Area;
        let def = reports();
        let r = quote(&virtual_name(&def, &def.declared[1]).unwrap());
        let m = quote(&mapping_name(&def, &def.declared[1]).unwrap());
        let area = Area {
            min_x: -1.0,
            max_x: 1.0,
            min_y: -2.0,
            max_y: 2.0,
        };
        let (sqlite, values) = rendered(&def, &Filter::within(area), Dialect::Sqlite);
        assert_eq!(
            sqlite,
            format!(
                "(\"id\" IN (SELECT coqui_db_m.\"id\" FROM {m} AS coqui_db_m WHERE \
                 coqui_db_m.\"coqui_db_rowid\" IN (SELECT id FROM {r} WHERE max_x >= $1 AND \
                 min_x <= $2 AND max_y >= $3 AND min_y <= $4)) AND \"x0\" >= $5 AND \"x1\" <= $6 \
                 AND \"y0\" >= $7 AND \"y1\" <= $8 AND \"x0\" <= \"x1\" AND \"y0\" <= \"y1\")"
            )
        );
        assert_eq!(
            values,
            [-1.0, 1.0, -2.0, 2.0, -1.0, 1.0, -2.0, 2.0].map(Value::Real)
        );
        assert_eq!(
            rendered(&def, &Filter::intersects(area), Dialect::Postgres).0,
            "(box(point(\"x0\", \"y0\"), point(\"x1\", \"y1\")) && box(point($1, $3), point($2, \
             $4)) AND \"x0\" <= $6 AND \"x1\" >= $5 AND \"y0\" <= $8 AND \"y1\" >= $7 AND \
             (LEAST(\"x0\", \"x1\") <> \"x1\" OR \"x0\" = \"x1\") AND (LEAST(\"y0\", \"y1\") <> \
             \"y1\" OR \"y0\" = \"y1\"))"
        );
        // Narrowed by overlap too, as PostgreSQL estimates `&&` above `<@`; the columns decide.
        let (postgres, values) = rendered(&def, &Filter::within(area), Dialect::Postgres);
        assert_eq!(
            postgres,
            "(box(point(\"x0\", \"y0\"), point(\"x1\", \"y1\")) && box(point($1, $3), point($2, \
             $4)) AND \"x0\" >= $5 AND \"x1\" <= $6 AND \"y0\" >= $7 AND \"y1\" <= $8 AND \
             (LEAST(\"x0\", \"x1\") <> \"x1\" OR \"x0\" = \"x1\") AND (LEAST(\"y0\", \"y1\") <> \
             \"y1\" OR \"y0\" = \"y1\"))"
        );
        assert_eq!(
            values,
            [-1.0, 1.0, -2.0, 2.0, -1.0, 1.0, -2.0, 2.0].map(Value::Real)
        );
    }

    #[test]
    fn a_match_through_the_mapping_table_reads_its_key_columns() {
        let def = reports();
        assert_eq!(
            sqlite_rows(&def, Some("map"), "SELECT 1"),
            "\"id\" IN (SELECT coqui_db_m.\"id\" FROM \"map\" AS coqui_db_m WHERE \
             coqui_db_m.\"coqui_db_rowid\" IN (SELECT 1))"
        );
        #[derive(guatiao::ToValue, guatiao::FromValue, guatiao::Schema)]
        struct Pair {
            a: String,
            b: i64,
            words: String,
        }
        let pair = Table::new::<Pair>("pairs")
            .key(&["a", "b"])
            .text_index("words", TextSearch::Simple)
            .checked()
            .unwrap()
            .clone();
        assert_eq!(
            sqlite_rows(&pair, Some("map"), "SELECT 1"),
            "(\"a\", \"b\") IN (SELECT coqui_db_m.\"a\", coqui_db_m.\"b\" FROM \"map\" AS \
             coqui_db_m WHERE coqui_db_m.\"coqui_db_rowid\" IN (SELECT 1))"
        );
    }
}
