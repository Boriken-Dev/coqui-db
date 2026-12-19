// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Retiring a record schema: its tables dropped and its bookkeeping removed, as an explicit act
//! and never as a step.

use super::sql::{Catalog, REVISIONS, VERSION_TABLE, counters, names, quote, spelled};
use crate::database::Database;
use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::value::Value;

/// Whether [`Store::retire`](super::Store::retire) drops tables that still hold rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Retire {
    /// Only when every table of the schema is empty; otherwise nothing is dropped.
    IfEmpty,
    /// Whatever the tables hold: their rows are gone with them.
    EvenWithRows,
}

/// A table [`Store::retire`](super::Store::retire) dropped, and how many rows it held.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Retired {
    /// The table's name.
    pub table: String,
    /// The rows it held when it was dropped.
    pub rows: u64,
}

/// Drops the tables the schema `name` owns, its version and its counters, in one transaction.
pub(super) fn retire(database: &Database, name: &str, rows: Retire) -> Result<Vec<Retired>> {
    database.write(|tx| {
        if tx.dialect() == Dialect::Postgres {
            // The lock an opener takes to upgrade: no schema is upgraded while one is retired.
            tx.execute(
                "SELECT pg_advisory_xact_lock(hashtext('coqui_db_schema'), hashtext(current_schema()))",
                &[],
            )?;
        }
        let tables = names(tx, &Catalog::Tables)?;
        if !tables.contains(VERSION_TABLE) || !tables.contains(REVISIONS) {
            return Ok(Vec::new());
        }
        let counted = counters(tx)?;
        let mut owned: Vec<String> = Vec::new();
        for (table, owner) in &counted {
            if owner != name {
                continue;
            }
            // Names compare without letter case, as SQLite compares them: a table counted for
            // another schema in other case is that schema's on SQLite, so nothing is dropped.
            if let Some((_, other)) = counted
                .iter()
                .find(|(twin, by)| by != name && twin.eq_ignore_ascii_case(table))
            {
                return Err(Error::usage(format!(
                    "the record schema {name} is not retired: its table {table} is also counted \
                     for the record schema {other}, in other letter case"
                )));
            }
            owned.push(table.clone());
        }
        owned.sort();
        let spelled = spelled(tx, &Catalog::Tables)?;
        let mut present = Vec::new();
        for table in owned {
            if spelled.contains(&table) {
                present.push(table);
            } else if let Some(twin) = spelled.iter().find(|t| t.eq_ignore_ascii_case(&table)) {
                return Err(Error::usage(format!(
                    "the record schema {name} is not retired: it counts table {table}, and the \
                     database holds {twin}, which differs only by letter case"
                )));
            }
            // Otherwise the counter outlived its table (a step dropped it): nothing to drop.
        }
        let mut retired = Vec::new();
        for table in present {
            if tx.dialect() == Dialect::Postgres {
                // No writer adds a row between the count and the drop.
                tx.batch(&format!(
                    "LOCK TABLE {} IN ACCESS EXCLUSIVE MODE",
                    quote(&table)
                ))?;
            }
            let counted = tx
                .query(&format!("SELECT count(*) FROM {}", quote(&table)), &[])?
                .first()
                .map(|row| row.int(0))
                .transpose()?
                .unwrap_or(0);
            retired.push(Retired {
                table,
                rows: u64::try_from(counted).unwrap_or(0),
            });
        }
        let holding: Vec<String> = retired
            .iter()
            .filter(|table| table.rows > 0)
            .map(|table| format!("{} ({} rows)", table.table, table.rows))
            .collect();
        if rows == Retire::IfEmpty && !holding.is_empty() {
            return Err(Error::usage(format!(
                "the record schema {name} is not retired: its tables hold rows ({}); retire it \
                 with Retire::EvenWithRows to drop them",
                holding.join(", ")
            )));
        }
        for table in &retired {
            tx.batch(&format!("DROP TABLE {}", quote(&table.table)))?;
        }
        tx.execute(
            &format!("DELETE FROM {REVISIONS} WHERE owner = $1"),
            &[Value::from(name)],
        )?;
        tx.execute(
            &format!("DELETE FROM {VERSION_TABLE} WHERE name = $1"),
            &[Value::from(name)],
        )?;
        Ok(retired)
    })
}
