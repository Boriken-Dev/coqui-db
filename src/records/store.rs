// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A store of records over a database, and the transactions that read and write its rows.

use alloc::collections::BTreeMap;
use core::fmt;

use guatiao::value::visit::{FromWalk, Walk};

use super::filter::{Filter, Order};
use super::retire::{self, Retire, Retired};
use super::row::{self, KeyGiven};
use super::schema::RecordSchema;
use super::sql::{self, Sql};
use super::table::{Def, Table};
use crate::database::Database;
use crate::dialect::Dialect;
use crate::error::{Error, ErrorKind, Result};
use crate::location::Location;
use crate::settings::Settings;
use crate::transaction::Transaction;
use crate::value::{Row, Value};

/// How many times [`Store::write`] runs its work when the database fails it for contention.
const WRITE_ATTEMPTS: u32 = 4;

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

/// A row [`RecordTx::insert_assigned`] added: the key the database assigned it and the revision
/// it was written at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Assigned {
    /// The key the database assigned.
    pub key: i64,
    /// The revision the row was written at.
    pub revision: i64,
}

/// Tables of records kept in a database, brought up to a [`RecordSchema`] when opened, and to
/// each schema [`attach`](Self::attach)ed after.
#[derive(Debug)]
pub struct Store {
    database: Database,
    /// The schema the store was opened with, then those attached, each as last brought up.
    schemas: Vec<RecordSchema>,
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
    /// Other record schemas may share the database: each keeps its version under its name. A
    /// database the schema has never opened is made as the schema declares and runs no step,
    /// unless it holds a table [`existing`](super::RecordSchemaBuilder::existing) names: then it
    /// starts at that version. An older one runs each step above its stored version. All of it
    /// is one write transaction: a refused step leaves the database as it was. Nothing is
    /// written when nothing is missing.
    ///
    /// # Errors
    ///
    /// `SchemaNewer` for records of a newer version; `SchemaLacking` for a table, column or index
    /// the schema declares that no step made, or a column kept otherwise than declared;
    /// `InvalidData` naming the table and the field for a row a copy cannot convert; `Usage` for
    /// a table another schema owns; what the database fails with otherwise.
    pub fn with_database(database: Database, schema: &RecordSchema) -> Result<Self> {
        sql::migrate(&database, schema)?;
        Ok(Self {
            database,
            schemas: vec![schema.clone()],
        })
    }

    /// Brings the records of `schema` up to date as [`with_database`](Self::with_database) does,
    /// beside the schemas the store already has, and lets this store's transactions use its
    /// tables: one [`write`](Self::write) then changes tables of several schemas atomically.
    ///
    /// A schema of a name the store has at the same version is left as it is, with nothing
    /// sent; at another version it is brought to that one and replaces it. Each table still
    /// belongs to one schema: a schema declaring a table another owns, or a step changing one
    /// (a copy from it included), is refused and nothing changes.
    ///
    /// # Errors
    ///
    /// `Usage` for a table another schema of this store declares, and as
    /// [`with_database`](Self::with_database) otherwise; `SchemaNewer` for a version below the
    /// database's.
    pub fn attach(&mut self, schema: &RecordSchema) -> Result<()> {
        if self
            .schemas
            .iter()
            .any(|open| open.name == schema.name && open.version == schema.version)
        {
            return Ok(());
        }
        for def in &schema.tables {
            let owner = self.schemas.iter().find(|open| {
                open.name != schema.name
                    && open
                        .tables
                        .iter()
                        .any(|other| other.name.eq_ignore_ascii_case(&def.name))
            });
            if let Some(owner) = owner {
                return Err(Error::usage(format!(
                    "table {} belongs to the record schema {}, and the schema {} declares it \
                     too: a table belongs to one schema",
                    def.name, owner.name, schema.name
                )));
            }
        }
        sql::migrate(&self.database, schema)?;
        match self
            .schemas
            .iter_mut()
            .find(|open| open.name == schema.name)
        {
            Some(open) => *open = schema.clone(),
            None => self.schemas.push(schema.clone()),
        }
        Ok(())
    }

    /// Drops every table the record schema `name` owns, with its rows, and removes its version
    /// and its tables' counters, in one transaction, then answers each table dropped with the
    /// rows it held, by name. This is never a step: no step drops a row.
    ///
    /// Only the tables the database records as the schema's are touched, whatever their names.
    /// A table outside the schema with a foreign key to one of them refuses it, on both
    /// databases. The drop has no `CASCADE`: on PostgreSQL a view on one of them fails it and
    /// nothing changes. A name the database does not know
    /// drops nothing. Another process with the schema open is not seen: retire a schema none
    /// uses.
    ///
    /// # Errors
    ///
    /// `Usage` for a schema this store has open or attached, for a foreign key to one of its
    /// tables from a table outside it, for a table counted for another
    /// schema too or spelled by the database in other letter case, and, under
    /// [`Retire::IfEmpty`], for a schema whose tables hold rows, naming each with its count,
    /// nothing dropped; what the database fails with otherwise.
    pub fn retire(&self, name: &str, rows: Retire) -> Result<Vec<Retired>> {
        if self.schemas.iter().any(|open| open.name == name) {
            return Err(Error::usage(format!(
                "the record schema {name} is open in this store, and an open schema is not retired"
            )));
        }
        retire::retire(&self.database, name, rows)
    }

    /// The database the records are kept in, for statements of SQL beside them.
    #[must_use]
    pub fn database(&self) -> Option<&Database> {
        Some(&self.database)
    }

    /// The schema the store was opened with, at the version it was last brought to.
    #[must_use]
    pub fn schema(&self) -> &RecordSchema {
        &self.schemas[0]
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
            .read(|tx| work(&mut RecordTx::new(tx, &self.schemas)))
    }

    /// Runs `work` in a write transaction, committed when it returns `Ok` and rolled back when
    /// it returns `Err`.
    ///
    /// A transaction takes each table's revision when it first writes the table and holds it to
    /// the end, so two transactions writing the same tables in opposite orders can wait on each
    /// other. The database then fails one of them as `Contended`: when a statement of `work`
    /// failed so, the transaction is rolled back and `work` runs again, up to 4 times in all,
    /// whether `work` returned the failure or let it go. A run in which any statement failed
    /// commits nothing, as [`Database::write`] says. `work` may therefore run more than once:
    /// what it does outside the transaction is done again, and what it captured is not reset
    /// between runs; what it does inside, SQL run through [`RecordTx::sql`] included, is rolled
    /// back with the run that failed.
    ///
    /// # Errors
    ///
    /// `work`'s own, or a failure to begin or commit, converted into `E`; the last one when every
    /// run was `Contended`.
    pub fn write<T, E: From<Error>>(
        &self,
        mut work: impl FnMut(&mut RecordTx<'_>) -> core::result::Result<T, E>,
    ) -> core::result::Result<T, E> {
        let mut attempt = 1;
        loop {
            let mut contended = false;
            let result = self.database.write(|tx| {
                let mut records = RecordTx::new(tx, &self.schemas);
                let result = work(&mut records);
                contended = records.sql.contended;
                // A contended statement `work` let go of still ends the run, so it runs again.
                contended |= tx.failed_kind() == Some(ErrorKind::Contended);
                result
            });
            if result.is_err() && contended && attempt < WRITE_ATTEMPTS {
                attempt += 1;
                continue;
            }
            return result;
        }
    }
}

/// A transaction that notes a statement the database failed for contention.
struct Watched<'a> {
    sql: &'a mut (dyn Sql + 'a),
    contended: bool,
}

impl Watched<'_> {
    fn note<V>(&mut self, result: Result<V>) -> Result<V> {
        if result
            .as_ref()
            .is_err_and(|error| error.kind() == ErrorKind::Contended)
        {
            self.contended = true;
        }
        result
    }
}

impl Sql for Watched<'_> {
    fn dialect(&self) -> Dialect {
        self.sql.dialect()
    }
    fn execute(&mut self, sql: &str, params: &[Value]) -> Result<u64> {
        let result = self.sql.execute(sql, params);
        self.note(result)
    }
    fn query(&mut self, sql: &str, params: &[Value]) -> Result<Vec<Row>> {
        let result = self.sql.query(sql, params);
        self.note(result)
    }
    fn now(&mut self) -> Result<i64> {
        let result = self.sql.now();
        self.note(result)
    }
    fn require_write(&self, reason: &str) -> Result<()> {
        self.sql.require_write(reason)
    }
    fn transaction(&mut self, work: &mut dyn FnMut(&mut Transaction<'_>)) {
        self.sql.transaction(work);
    }
}

/// The record operations of one transaction of a [`Store`].
///
/// Every operation names a [`Table`] that a schema the store was opened with or has attached
/// declares, as it declares it (`Usage`, naming the table, otherwise). A table's revision moves
/// on once per writing transaction, at its first write, and every row that transaction writes
/// is stamped with it. [`Store::read`] and [`Store::write`] give one; [`within`](Self::within)
/// makes one over a transaction of the caller's.
pub struct RecordTx<'a> {
    sql: Watched<'a>,
    schemas: &'a [RecordSchema],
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
    /// The record operations of `store` in `tx`, a transaction the caller began on the store's
    /// own database (`store.database()`), so code built on [`Database::write`] and
    /// [`Database::read`] runs them beside its SQL and commits or rolls back both as one.
    ///
    /// Make one per transaction: each moves a table's revision at its own first write to it,
    /// so a second over the same transaction moves it again. Nothing runs the work again on
    /// `Contended`, as [`Store::write`] does: the failure is the caller's.
    ///
    /// # Errors
    ///
    /// `Usage` for a transaction of another [`Database`] handle, even on the same database:
    /// the store knows its tables are up to date on its own handle's.
    pub fn within(tx: &'a mut Transaction<'_>, store: &'a Store) -> Result<Self> {
        if !store.database.began(tx) {
            return Err(Error::usage(
                "a record transaction is made over a transaction of the store's own database",
            ));
        }
        Ok(Self::new(tx, &store.schemas))
    }

    fn new(sql: &'a mut (dyn Sql + 'a), schemas: &'a [RecordSchema]) -> Self {
        Self {
            sql: Watched {
                sql,
                contended: false,
            },
            schemas,
            revisions: BTreeMap::new(),
        }
    }

    /// The table as the store's schemas declare it.
    fn def<T>(&self, table: &Table<T>) -> Result<&'a Def> {
        let def = table.checked()?;
        match self.schemas.iter().find_map(|schema| schema.def(&def.name)) {
            Some(declared) if declared == def => Ok(declared),
            Some(_) => Err(Error::usage(format!(
                "table {} is declared otherwise in the store's schemas",
                def.name
            ))),
            None => Err(Error::usage(format!(
                "table {} is in no schema the store has opened or attached",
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
        let revision = sql::bump(&mut self.sql, &def.name)?;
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
        if let Some(index) = def.assigned()
            && def.columns[index].is_field()
            && cells[index] == Value::Int(0)
        {
            return Err(Error::usage(format!(
                "table {}: field {} is 0, which marks a record the database has not given its \
                 key: insert_assigned adds it",
                def.name,
                def.columns[index].name()
            )));
        }
        let revision = self.revision(def)?;
        let written = sql::insert(&mut self.sql, def, &def.name, &cells, revision, replace)?;
        if written == 0 {
            return Err(Error::new(
                ErrorKind::Conflict,
                format!("table {} already holds a row of that key", def.name),
            ));
        }
        // SQLite's AUTOINCREMENT moves past a key given; PostgreSQL's identity does not.
        if let Some(index) = def.assigned()
            && let Value::Int(key) = cells[index]
            && self.sql.dialect() == Dialect::Postgres
        {
            sql::assign_past(&mut self.sql, &def.name, def.columns[index].name(), key)?;
        }
        Ok(revision)
    }

    /// Adds `row` to a table whose key the database assigns ([`Table::assigned_key`] or
    /// [`Table::assigned_key_field`]), and answers the key it was given and its revision. Keys
    /// are assigned in the order rows are added, each greater than any the table has assigned or
    /// been given. When the key is a field of the record, the row's field holds the key, as
    /// [`get`](Self::get) reads it back; `row`'s own field is 0 or left out.
    ///
    /// # Errors
    ///
    /// `Usage` in a read transaction, for a table whose key is not assigned, and for a record
    /// whose key field holds anything but 0; `InvalidData` naming the field for a record the
    /// table cannot hold.
    pub fn insert_assigned<T: Walk>(&mut self, table: &Table<T>, row: &T) -> Result<Assigned> {
        let def = self.def(table)?;
        self.sql
            .require_write("a record is written in a write transaction")?;
        let cells = row::encode(def, row, KeyGiven::Assigned)?;
        let index = def
            .assigned()
            .ok_or_else(|| Error::usage(format!("table {} assigns no key", def.name)))?;
        let revision = self.revision(def)?;
        let key = sql::insert_assigned(&mut self.sql, def, index, &cells, revision)?;
        Ok(Assigned { key, revision })
    }

    /// Adds `row`, whose key is in the record, and answers its revision.
    ///
    /// # Errors
    ///
    /// `Conflict` when a row of its key is there, the transaction left usable; `Usage` in a read
    /// transaction, for a table keyed on a column outside the record, and for a record whose
    /// assigned key field ([`Table::assigned_key_field`]) is 0; `InvalidData` naming the field
    /// for a record the table cannot hold.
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
        let key = row::check_key(def, key)?;
        match sql::get(&mut self.sql, def, &key)? {
            Some((cells, revision)) => Ok(Some(Stored {
                key,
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
        let key = row::check_key(def, key)?;
        let stamped = self.revision(def)?;
        if sql::update_if(&mut self.sql, def, &key, revision, &cells, stamped)? == 0 {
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
        let key = row::check_key(def, key)?;
        self.hold(def)?;
        let removed = sql::delete(&mut self.sql, def, &key)? > 0;
        if removed {
            self.revision(def)?;
        }
        Ok(removed)
    }

    /// Removes every row `filter` answers, and answers how many: the table's revision moves on
    /// when one or more went, as for any write, and stays when none did.
    ///
    /// # Errors
    ///
    /// `Usage`, before anything is sent, for a filter the table cannot answer, for
    /// [`Filter::all`] (the filter of no criteria, which [`delete_all`](Self::delete_all) is
    /// for), and in a read transaction.
    pub fn delete_where<T>(&mut self, table: &Table<T>, filter: &Filter) -> Result<u64> {
        let def = self.def(table)?;
        if filter.is_all() {
            return Err(Error::usage(format!(
                "a delete_where on table {} has no criteria and would remove every row: \
                 delete_all removes them all",
                def.name
            )));
        }
        filter.check(def, Some(self.sql.dialect()))?;
        self.removing(def, filter)
    }

    /// Removes every row of `table`, and answers how many; the revision moves as for
    /// [`delete_where`](Self::delete_where).
    ///
    /// # Errors
    ///
    /// `Usage` in a read transaction.
    pub fn delete_all<T>(&mut self, table: &Table<T>) -> Result<u64> {
        let def = self.def(table)?;
        self.removing(def, &Filter::all())
    }

    fn removing(&mut self, def: &Def, filter: &Filter) -> Result<u64> {
        self.sql
            .require_write("a record is removed in a write transaction")?;
        self.hold(def)?;
        let removed = sql::delete_where(&mut self.sql, def, filter)?;
        if removed > 0 {
            self.revision(def)?;
        }
        Ok(removed)
    }

    /// Takes `def`'s counter before a removal touches its rows, unless this transaction has.
    fn hold(&mut self, def: &Def) -> Result<()> {
        if self.revisions.contains_key(&def.name) {
            return Ok(());
        }
        sql::hold(&mut self.sql, &def.name)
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
        filter.check(def, Some(self.sql.dialect()))?;
        order.check(def)?;
        sql::find(&mut self.sql, def, filter, order, limit)?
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
        filter.check(def, Some(self.sql.dialect()))?;
        sql::count(&mut self.sql, def, filter)
    }

    /// Runs `work` on the SQL transaction the records are written in, so SQL beside them
    /// commits or rolls back with them, and answers what `work` does.
    ///
    /// `work` may read any table, a record table included, and sees what this transaction
    /// wrote. It may write tables of its own. It must not write the rows of a record table: a
    /// row it writes keeps the revision it gives it (0 when it leaves the column out) and moves
    /// no counter, so the store does not know it changed. Nor may it alter or drop a record
    /// table, `coqui_db_schema` or `coqui_db_revisions`. In a [`Store::write`] that runs again
    /// after `Contended`, `work` runs again too, its earlier run rolled back.
    ///
    /// # Errors
    ///
    /// `work`'s own; a `Contended` one makes [`Store::write`] run its work again, as a record
    /// operation's does.
    pub fn sql<T>(&mut self, work: impl FnOnce(&mut Transaction<'_>) -> Result<T>) -> Result<T> {
        let mut work = Some(work);
        let mut answer = None;
        self.sql.sql.transaction(&mut |tx| {
            answer = work.take().map(|work| work(tx));
        });
        let answer = answer.unwrap_or_else(|| {
            Err(Error::new(
                ErrorKind::Unsupported,
                "this store keeps its records without SQL",
            ))
        });
        self.sql.note(answer)
    }

    /// The store's clock, the database's own, as a [`Timestamp`](guatiao::Timestamp): the type an
    /// instant column ([`ColumnKind::TimeSpec`](super::ColumnKind::TimeSpec) or
    /// [`ColumnKind::Timestamp`](super::ColumnKind::Timestamp)) holds. It is one instant
    /// per transaction, the one [`Transaction::now`] answers: the clock at the first call in the
    /// transaction, on both databases, so call it after what the transaction waits for. SQLite's
    /// clock counts milliseconds and PostgreSQL's microseconds; the digits below are zero.
    ///
    /// # Errors
    ///
    /// When the database cannot be asked.
    pub fn now(&mut self) -> Result<guatiao::Timestamp> {
        let nanoseconds = self.sql.now()?;
        super::instant::instant_of(nanoseconds).ok_or_else(|| {
            Error::invalid_data(format!(
                "the database's clock reads {nanoseconds} nanoseconds, outside what a record holds"
            ))
        })
    }
}
