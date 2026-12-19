// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A store of records over a database, and the transactions that read and write its rows.

use alloc::collections::BTreeMap;
use core::fmt;

use guatiao::value::visit::{FromWalk, Walk};

use super::filter::{Filter, Order};
use super::row::{self, KeyGiven};
use super::schema::RecordSchema;
use super::sql::{self, Sql};
use super::table::{Def, Table};
use crate::database::Database;
use crate::dialect::Dialect;
use crate::error::{Error, ErrorKind, Result};
use crate::location::Location;
use crate::settings::Settings;
use crate::value::Value;

/// A row as a store holds it: its key, the revision of its last write, and its record.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Stored<T> {
    /// The row's key, one value per key column, in order.
    pub key: Vec<Value>,
    /// The revision of the row's last write: what [`RecordTx::update_if`] compares.
    pub revision: i64,
    /// The record.
    pub row: T,
}

/// Tables of records kept in a database, brought up to a [`RecordSchema`] when opened.
#[derive(Debug)]
pub struct Store {
    database: Database,
    schema: RecordSchema,
}

impl Store {
    /// Opens the database at `location` with `settings` and brings its records up to `schema`.
    ///
    /// # Errors
    ///
    /// `Unsupported` for a `files:` location, which this build cannot open; what
    /// [`DatabaseBuilder::open`](crate::DatabaseBuilder::open) and
    /// [`with_database`](Self::with_database) fail with.
    pub fn open(location: Location, schema: &RecordSchema, settings: Settings) -> Result<Self> {
        if location.dialect() == Dialect::Files {
            return Err(Error::new(
                ErrorKind::Unsupported,
                format!("{location} is a files store, which this build cannot open"),
            ));
        }
        let database = Database::builder(location).settings(settings).open()?;
        Self::with_database(database, schema)
    }

    /// A store over `database`, whose records are brought up to `schema`. The database's own
    /// SQL tables are left alone, so one database may hold both.
    ///
    /// A new database is made as the schema declares, and runs no step. An older one runs each
    /// step above its stored version, in one write transaction: a refused step leaves it as it
    /// was. Nothing is written when nothing is missing.
    ///
    /// # Errors
    ///
    /// `SchemaNewer` for records of a newer version; `SchemaLacking` for a table, column or index
    /// the schema declares that no step made; `InvalidData` naming the table and the field for
    /// a row a copy cannot convert; what the database fails with otherwise.
    pub fn with_database(database: Database, schema: &RecordSchema) -> Result<Self> {
        sql::migrate(&database, schema)?;
        Ok(Self {
            database,
            schema: schema.clone(),
        })
    }

    /// The database the records are kept in, for statements of SQL beside them.
    #[must_use]
    pub fn database(&self) -> Option<&Database> {
        Some(&self.database)
    }

    /// The schema the store was opened with.
    #[must_use]
    pub fn schema(&self) -> &RecordSchema {
        &self.schema
    }

    /// Runs `work` in a transaction that writes nothing: it sees one snapshot.
    ///
    /// # Errors
    ///
    /// `work`'s own, or a failure to begin, converted into `E`.
    pub fn read<T, E: From<Error>>(
        &self,
        work: impl FnOnce(&mut RecordTx<'_>) -> core::result::Result<T, E>,
    ) -> core::result::Result<T, E> {
        self.database
            .read(|tx| work(&mut RecordTx::new(tx, &self.schema)))
    }

    /// Runs `work` in a write transaction, committed when it returns `Ok` and rolled back when
    /// it returns `Err`.
    ///
    /// # Errors
    ///
    /// `work`'s own, or a failure to begin or commit, converted into `E`.
    pub fn write<T, E: From<Error>>(
        &self,
        work: impl FnOnce(&mut RecordTx<'_>) -> core::result::Result<T, E>,
    ) -> core::result::Result<T, E> {
        self.database
            .write(|tx| work(&mut RecordTx::new(tx, &self.schema)))
    }
}

/// The record operations of one transaction of a [`Store`].
///
/// Every operation names a [`Table`] the store's schema declares, as it declares it (`Usage`
/// otherwise). A table's revision moves on once per writing transaction, at its first write,
/// and every row that transaction writes is stamped with it.
pub struct RecordTx<'a> {
    sql: &'a mut (dyn Sql + 'a),
    schema: &'a RecordSchema,
    revisions: BTreeMap<String, i64>,
}

impl fmt::Debug for RecordTx<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RecordTx")
            .field("dialect", &self.sql.dialect())
            .finish_non_exhaustive()
    }
}

impl<'a> RecordTx<'a> {
    fn new(sql: &'a mut (dyn Sql + 'a), schema: &'a RecordSchema) -> Self {
        Self {
            sql,
            schema,
            revisions: BTreeMap::new(),
        }
    }

    /// The table as the store's schema declares it.
    fn def<T>(&self, table: &Table<T>) -> Result<&'a Def> {
        let def = table.checked()?;
        match self.schema.def(&def.name) {
            Some(declared) if declared == def => Ok(declared),
            Some(_) => Err(Error::usage(format!(
                "table {} is declared otherwise in the store's schema",
                def.name
            ))),
            None => Err(Error::usage(format!(
                "table {} is not in the store's schema",
                def.name
            ))),
        }
    }

    /// The revision this transaction stamps `def`'s rows with, moving the table's counter on at
    /// its first write.
    fn revision(&mut self, def: &Def) -> Result<i64> {
        self.sql
            .require_write("a record is written in a write transaction")?;
        if let Some(revision) = self.revisions.get(&def.name) {
            return Ok(*revision);
        }
        let revision = sql::bump(self.sql, &def.name)?;
        self.revisions.insert(def.name.clone(), revision);
        Ok(revision)
    }

    fn write<T: Walk + ?Sized>(
        &mut self,
        def: &Def,
        key: KeyGiven<'_>,
        row: &T,
        replace: bool,
    ) -> Result<i64> {
        self.sql
            .require_write("a record is written in a write transaction")?;
        let cells = row::encode(def, row, key)?;
        let revision = self.revision(def)?;
        let written = sql::insert(self.sql, def, &def.name, &cells, revision, replace)?;
        if written == 0 {
            return Err(Error::new(
                ErrorKind::Conflict,
                format!("table {} already holds a row of that key", def.name),
            ));
        }
        Ok(revision)
    }

    /// Adds `row`, whose key is in the record, and answers its revision.
    ///
    /// # Errors
    ///
    /// `Conflict` when a row of its key is there, the transaction left usable; `Usage` in a read
    /// transaction, or for a table keyed on a column outside the record; `InvalidData` naming
    /// the field for a record the table cannot hold.
    pub fn insert<T: Walk>(&mut self, table: &Table<T>, row: &T) -> Result<i64> {
        let def = self.def(table)?;
        self.write(def, KeyGiven::No, row, false)
    }

    /// Adds `row` under `key`, every key column in order, and answers its revision: how a table
    /// keyed on columns outside the record is written. A part of the key that is a field of the
    /// record must equal it.
    ///
    /// # Errors
    ///
    /// As [`insert`](Self::insert), and `Usage` for a key that does not fit the table's.
    pub fn insert_at<T: Walk>(&mut self, table: &Table<T>, key: &[Value], row: &T) -> Result<i64> {
        let def = self.def(table)?;
        self.write(def, KeyGiven::Whole(key), row, false)
    }

    /// Writes `row`, whose key is in the record, in place of any row of its key, and answers
    /// its revision.
    ///
    /// # Errors
    ///
    /// As [`insert`](Self::insert), with no `Conflict`.
    pub fn put<T: Walk>(&mut self, table: &Table<T>, row: &T) -> Result<i64> {
        let def = self.def(table)?;
        self.write(def, KeyGiven::No, row, true)
    }

    /// Writes `row` under `key` in place of any row of that key, and answers its revision.
    ///
    /// # Errors
    ///
    /// As [`insert_at`](Self::insert_at), with no `Conflict`.
    pub fn put_at<T: Walk>(&mut self, table: &Table<T>, key: &[Value], row: &T) -> Result<i64> {
        let def = self.def(table)?;
        self.write(def, KeyGiven::Whole(key), row, true)
    }

    /// The row of `key`, if there is one.
    ///
    /// # Errors
    ///
    /// `Usage` for a key that does not fit the table's; `InvalidData` for a stored row that does
    /// not read as `T`.
    pub fn get<T: FromWalk>(
        &mut self,
        table: &Table<T>,
        key: &[Value],
    ) -> Result<Option<Stored<T>>> {
        let def = self.def(table)?;
        row::check_key(def, key)?;
        match sql::get(self.sql, def, key)? {
            Some((cells, revision)) => Ok(Some(Stored {
                key: key.to_vec(),
                revision,
                row: row::decode(def, &cells)?,
            })),
            None => Ok(None),
        }
    }

    /// Writes `row` over the row of `key` if its revision is still `revision`, and answers the
    /// new revision: a compare-and-swap. A part of the key that is a field of the record must
    /// equal it.
    ///
    /// # Errors
    ///
    /// `Conflict` when the row's revision is another or the row is gone, the transaction left
    /// usable; as [`insert_at`](Self::insert_at) otherwise.
    pub fn update_if<T: Walk>(
        &mut self,
        table: &Table<T>,
        key: &[Value],
        revision: i64,
        row: &T,
    ) -> Result<i64> {
        let def = self.def(table)?;
        self.sql
            .require_write("a record is written in a write transaction")?;
        let cells = row::encode(def, row, KeyGiven::Whole(key))?;
        let stamped = self.revision(def)?;
        if sql::update_if(self.sql, def, key, revision, &cells, stamped)? == 0 {
            return Err(Error::new(
                ErrorKind::Conflict,
                format!(
                    "table {}: the row is not at revision {revision}, or is gone",
                    def.name
                ),
            ));
        }
        Ok(stamped)
    }

    /// Removes the row of `key`; `true` when there was one.
    ///
    /// # Errors
    ///
    /// `Usage` in a read transaction or for a key that does not fit the table's.
    pub fn delete<T>(&mut self, table: &Table<T>, key: &[Value]) -> Result<bool> {
        let def = self.def(table)?;
        self.sql
            .require_write("a record is removed in a write transaction")?;
        row::check_key(def, key)?;
        let removed = sql::delete(self.sql, def, key)? > 0;
        if removed {
            self.revision(def)?;
        }
        Ok(removed)
    }

    /// At most `limit` rows `filter` answers, in `order` then by key (`usize::MAX` for all).
    ///
    /// # Errors
    ///
    /// `Usage`, before anything is sent, for a filter or an order the table cannot answer;
    /// `InvalidData` for a stored row that does not read as `T`.
    pub fn find<T: FromWalk>(
        &mut self,
        table: &Table<T>,
        filter: &Filter,
        order: &Order,
        limit: usize,
    ) -> Result<Vec<Stored<T>>> {
        let def = self.def(table)?;
        filter.check(def)?;
        order.check(def)?;
        sql::find(self.sql, def, filter, order, limit)?
            .into_iter()
            .map(|(cells, revision)| {
                Ok(Stored {
                    key: row::key_of(def, &cells),
                    revision,
                    row: row::decode(def, &cells)?,
                })
            })
            .collect()
    }

    /// How many rows `filter` answers.
    ///
    /// # Errors
    ///
    /// As [`find`](Self::find).
    pub fn count<T>(&mut self, table: &Table<T>, filter: &Filter) -> Result<u64> {
        let def = self.def(table)?;
        filter.check(def)?;
        sql::count(self.sql, def, filter)
    }

    /// The store's clock, in Unix seconds: the database's own.
    ///
    /// # Errors
    ///
    /// When the database cannot be asked.
    pub fn now(&mut self) -> Result<f64> {
        self.sql.now()
    }
}
