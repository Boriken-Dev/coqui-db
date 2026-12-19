// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Bringing a database up to date with its schema.

use alloc::collections::{BTreeMap, BTreeSet};

use super::parse::{Made, Statement};
use super::{Schema, slot};
use crate::database::Database;
use crate::dialect::Dialect;
use crate::error::{Error, ErrorKind, Result};
use crate::transaction::Transaction;
use crate::value::Value;

impl Schema {
    /// The version stored in the database, 0 when nothing is recorded.
    ///
    /// # Errors
    ///
    /// When the version table cannot be read.
    pub fn stored_version(&self, tx: &mut Transaction<'_>) -> Result<i64> {
        let sql = format!("SELECT max(version) FROM {}", self.version_table);
        match tx.query_opt(&sql, &[])? {
            Some(row) => Ok(row.opt_int(0)?.unwrap_or(0)),
            None => Ok(0),
        }
    }

    /// The names, in lower case, of the tables, indexes and views the database holds in its
    /// current schema. Reading them needs no right beyond connecting.
    ///
    /// # Errors
    ///
    /// When the catalog cannot be read.
    pub fn objects_present(&self, tx: &mut Transaction<'_>) -> Result<BTreeSet<String>> {
        let sql = match tx.dialect() {
            Dialect::Sqlite | Dialect::Files => {
                "SELECT name FROM sqlite_master WHERE type IN ('table', 'index', 'view')"
            }
            Dialect::Postgres => {
                "SELECT c.relname::text FROM pg_catalog.pg_class c \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = current_schema() AND c.relkind IN ('r', 'p', 'i', 'I', 'v')"
            }
        };
        tx.query(sql, &[])?
            .into_iter()
            .map(|row| row.text(0).map(|name| name.to_ascii_lowercase()))
            .collect()
    }

    /// Makes the tables the database lacks, then the indexes and views it lacks, and refuses a
    /// table without a column this schema makes it with.
    pub(crate) fn migrate(&self, database: &Database) -> Result<()> {
        let dialect = database.dialect();
        let Some(slot) = slot(dialect) else {
            return Err(Error::new(
                ErrorKind::Unsupported,
                format!("a schema of SQL text does not apply to {dialect}"),
            ));
        };
        let statements = &self.objects[slot];
        // Tables come before indexes, since an index names a column of a table.
        database.migration(|tx| {
            self.lock(tx)?;
            let present = self.objects_present(tx)?;
            let fresh = !present.contains(&self.version_table.to_ascii_lowercase());
            let stored = if fresh { 0 } else { self.stored_version(tx)? };
            // A newer build's database is refused before anything is made in it.
            self.check_version(stored)?;
            self.make_missing(tx, statements, &present, |s| s.made == Made::Table)?;
            self.seed(tx, slot)?;
            self.upgrade(tx, slot, fresh, stored)
        })?;
        database.migration(|tx| {
            self.lock(tx)?;
            let present = self.objects_present(tx)?;
            self.make_missing(tx, statements, &present, |s| s.made != Made::Table)?;
            self.check_columns(tx, statements)
        })
    }

    /// Two openers of a database that lacks something make it once: SQLite's IMMEDIATE
    /// transaction and this lock make the second wait for the first.
    fn lock(&self, tx: &mut Transaction<'_>) -> Result<()> {
        if tx.dialect() == Dialect::Postgres {
            tx.execute(
                "SELECT pg_advisory_xact_lock($1, hashtext(current_schema()))",
                &[Value::Int(i64::from(self.lock_key))],
            )?;
        }
        Ok(())
    }

    fn seed(&self, tx: &mut Transaction<'_>, slot: usize) -> Result<()> {
        for seed in &self.seeds {
            let count = tx
                .query_opt(&seed.count_query, &[])?
                .ok_or_else(|| Error::invalid_data("a seed's count query returned no row"))?
                .int(0)?;
            if count < seed.fewer_than {
                for insert in &seed.inserts[slot] {
                    tx.batch(insert)?;
                }
            }
        }
        Ok(())
    }

    /// Runs the steps above the stored version, then records the schema's version.
    fn upgrade(
        &self,
        tx: &mut Transaction<'_>,
        slot: usize,
        fresh: bool,
        stored: i64,
    ) -> Result<()> {
        let record = format!("INSERT INTO {} (version) VALUES ($1)", self.version_table);
        let mut recorded = stored;
        if !fresh {
            for step in self.steps.iter().filter(|step| step.version > stored) {
                tx.batch(&step.text[slot])?;
                tx.execute(&record, &[Value::Int(step.version)])?;
                recorded = step.version;
            }
        }
        if recorded < self.version {
            tx.execute(&record, &[Value::Int(self.version)])?;
        }
        Ok(())
    }

    /// Runs the statements `which` picks that make something `present` lacks. Nothing runs when
    /// nothing is missing, since `IF NOT EXISTS` needs the rights of a `CREATE` even then, and a
    /// role without them may run a database someone else keeps up to date.
    fn make_missing(
        &self,
        tx: &mut Transaction<'_>,
        statements: &[Statement],
        present: &BTreeSet<String>,
        which: impl Fn(&Statement) -> bool,
    ) -> Result<()> {
        // Asked first: PostgreSQL ends the transaction at a refused statement. A refusal names
        // everything missing, tables and indexes, so one start as a role that may makes it all.
        let missing: Vec<&Statement> = statements
            .iter()
            .filter(|s| !present.contains(&s.creates))
            .collect();
        if !missing.iter().any(|s| which(s)) {
            return Ok(());
        }
        let at = where_we_are(tx)?;
        for statement in missing.iter().filter(|s| which(s)) {
            tx.batch(&statement.text).map_err(|failure| {
                if failure.kind() == ErrorKind::PermissionDenied {
                    self.refused_to_create(&at, &missing, &failure)
                } else {
                    failure
                }
            })?;
        }
        Ok(())
    }

    fn refused_to_create(
        &self,
        (role, schema): &(String, String),
        missing: &[&Statement],
        failure: &Error,
    ) -> Error {
        let names: Vec<&str> = missing.iter().map(|s| s.creates.as_str()).collect();
        Error::new(
            ErrorKind::PermissionDenied,
            format!(
                "this database lacks {} and role {role} may not make them in schema {schema}: \
                 open it once as a role that may, or create them as {} makes them and grant them \
                 to {role} ({failure})",
                names.join(", "),
                self.label
            ),
        )
    }

    /// Each table's columns as the database's catalog has them, in lower case; reading them
    /// needs no right on the tables.
    fn table_columns(tx: &mut Transaction<'_>) -> Result<BTreeMap<String, BTreeSet<String>>> {
        let sql = match tx.dialect() {
            // Hidden 1 is a virtual table's own hidden column, which no statement names.
            Dialect::Sqlite | Dialect::Files => {
                "SELECT m.name, c.name FROM sqlite_master m, pragma_table_xinfo(m.name) c \
                 WHERE m.type = 'table' AND c.hidden <> 1"
            }
            Dialect::Postgres => {
                "SELECT c.relname::text, a.attname::text FROM pg_catalog.pg_attribute a \
                 JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = current_schema() AND c.relkind IN ('r', 'p') \
                 AND a.attnum > 0 AND NOT a.attisdropped"
            }
        };
        let mut tables = BTreeMap::<String, BTreeSet<String>>::new();
        for row in tx.query(sql, &[])? {
            tables
                .entry(row.text(0)?.to_ascii_lowercase())
                .or_default()
                .insert(row.text(1)?.to_ascii_lowercase());
        }
        Ok(tables)
    }

    /// Refuses a database whose tables lack a column the schema makes them with. A column this
    /// build does not know is left alone, as an earlier build opening a later one's database
    /// finds.
    fn check_columns(&self, tx: &mut Transaction<'_>, statements: &[Statement]) -> Result<()> {
        let tables = Self::table_columns(tx)?;
        let mut lacking = Vec::new();
        for statement in statements {
            let Some(columns) = &statement.columns else {
                continue;
            };
            let have = tables.get(&statement.creates);
            for column in columns {
                if !have.is_some_and(|have| have.contains(column)) {
                    lacking.push(format!("table {} lacks column {column}", statement.creates));
                }
            }
        }
        if lacking.is_empty() {
            return Ok(());
        }
        Err(Error::new(
            ErrorKind::SchemaLacking,
            format!(
                "this database does not have what {} needs, and nothing in this build adds it: \
                 {}; put each column back as {} makes it",
                self.label,
                lacking.join(", "),
                self.label
            ),
        ))
    }
}

/// The role and schema a `CREATE` would run as and in; on SQLite, the file's own.
fn where_we_are(tx: &mut Transaction<'_>) -> Result<(String, String)> {
    match tx.dialect() {
        Dialect::Sqlite | Dialect::Files => Ok(("this process".to_owned(), "main".to_owned())),
        Dialect::Postgres => {
            let row = tx
                .query_opt("SELECT current_user::text, current_schema()::text", &[])?
                .ok_or_else(|| Error::invalid_data("the database did not say who is connected"))?;
            Ok((row.text(0)?, row.text(1)?))
        }
    }
}
