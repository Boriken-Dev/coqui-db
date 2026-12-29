// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A store of records over a database, and the transactions that read and write its rows.

use core::fmt;

use guatiao::value::visit::{FromWalk, Walk};

use super::cell::{self, Cells};
use super::claims::ClaimParts;
use super::exec::{Exec, key_conflict, unique_conflict};
use super::expr::{Expr, check_set};
use super::filter::Filter;
use super::nearest::Nearest;
use super::order::Order;
use super::plan::{Param, Plan, PlanStep, Statement, no_counter};
use super::query::{Body, Query, column_outputs};
use super::render::{self, OnConflict};
use super::retire::{self, Retire, Retired};
use super::row::{self, KeyGiven};
use super::scan::{self, Near};
use super::schema::RecordSchema;
use super::select;
use super::sql::{self, Sql};
use super::table::{ColumnKind, Def, Table};
use crate::database::Database;
use crate::dialect::Dialect;
use crate::error::{Error, ErrorKind, Result};
use crate::listen::Listener;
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
    /// is one write transaction: a refused step leaves the database as it was.
    ///
    /// The transaction ends by keeping, beside the schema's version, a digest of what was made
    /// and checked. An open that would write the same version and digest asks one question, takes
    /// no lock and ends there, so it does not notice what was changed by hand since: that is
    /// [`check`](Self::check). A changed declaration, and a build of this crate that makes
    /// something differently, have another digest and are checked whole.
    ///
    /// # Errors
    ///
    /// `SchemaNewer` for records of a newer version; `SchemaLacking` for a table, column or index
    /// the schema declares that no step made, or a column kept otherwise than declared;
    /// `NoStore` for a database opened read-only that holds no table at all;
    /// `InvalidData` naming the table and the field for a row a copy cannot convert; `Usage` for
    /// a table another schema owns; `Unsupported` for records kept below the schema's
    /// [`oldest`](super::RecordSchemaBuilder::oldest) version; what the database fails with
    /// otherwise.
    pub fn with_database(database: Database, schema: &RecordSchema) -> Result<Self> {
        sql::bring_up(&database, schema)?;
        Ok(Self {
            database,
            schemas: vec![schema.clone()],
        })
    }

    /// Opens the database at `location` with `settings` and brings its records up to every one of
    /// `schemas`, as [`with_schemas`](Self::with_schemas) does.
    ///
    /// # Errors
    ///
    /// As [`open`](Self::open) and [`with_schemas`](Self::with_schemas).
    pub fn open_schemas(
        location: Location,
        schemas: &[&RecordSchema],
        settings: Settings,
    ) -> Result<Self> {
        if location.dialect() == Dialect::Files {
            return Err(Error::new(
                ErrorKind::Unsupported,
                format!("{location} is a files store, which this build cannot open"),
            ));
        }
        let database = Database::builder(location).settings(settings).open()?;
        Self::with_schemas(database, schemas)
    }

    /// A store over `database` whose records are brought up to every one of `schemas`, the first
    /// being [`schema`](Self::schema): what [`with_database`](Self::with_database) does for one and
    /// [`attach`](Self::attach) for each other, asking the database once whether all of them are
    /// current (one round trip on PostgreSQL, whatever their number) and bringing up only those
    /// that are not, in the order given.
    ///
    /// # Errors
    ///
    /// `Usage` for no schema, two of one name, or a table two of them declare; as
    /// [`with_database`](Self::with_database) otherwise.
    pub fn with_schemas(database: Database, schemas: &[&RecordSchema]) -> Result<Self> {
        if schemas.is_empty() {
            return Err(Error::usage(
                "a store opens with at least one record schema",
            ));
        }
        for (at, schema) in schemas.iter().enumerate() {
            for other in &schemas[..at] {
                if other.name == schema.name {
                    return Err(Error::usage(format!(
                        "the record schema {} is given twice",
                        schema.name
                    )));
                }
                if let Some(def) = schema.tables.iter().find(|def| {
                    other
                        .tables
                        .iter()
                        .any(|held| held.name.eq_ignore_ascii_case(&def.name))
                }) {
                    return Err(Error::usage(format!(
                        "table {} belongs to the record schema {}, and the schema {} declares it \
                         too: a table belongs to one schema",
                        def.name, other.name, schema.name
                    )));
                }
            }
        }
        sql::bring_up_all(&database, schemas)?;
        Ok(Self {
            database,
            schemas: schemas.iter().map(|schema| (*schema).clone()).collect(),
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
        sql::bring_up(&self.database, schema)?;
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

    /// Checks the database whole against every schema the store has opened or attached: each
    /// table, column, index, unique constraint and object they declare, as an open does that
    /// finds no digest of its schema (see [`with_database`](Self::with_database)). It reads one
    /// snapshot, takes no lock, and makes and changes nothing, the digests included.
    ///
    /// It finds what an open of a database already at its version does not look for: a table
    /// changed by hand, an index that was dropped, a counter of another version than the schema's
    /// (whose table's writers may be refused), a dump that was not restored whole.
    ///
    /// # Errors
    ///
    /// `SchemaLacking`, naming each thing the first schema at fault lacks or keeps otherwise than
    /// declared; `SchemaNewer` once a newer build has brought one to its version.
    pub fn check(&self) -> Result<()> {
        sql::check(&self.database, &self.schemas, sql::Counters::AtVersion)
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

    /// Whether [`listen`](Self::listen) and [`RecordTx::notify`] work on this store: true on
    /// PostgreSQL, false on SQLite.
    #[must_use]
    pub fn listens(&self) -> bool {
        self.database.listens()
    }

    /// A [`Listener`] on `channels`, as [`Database::listen`] makes one on the store's database:
    /// it hears what [`RecordTx::notify`] sends once its transaction commits.
    ///
    /// # Errors
    ///
    /// `Unsupported` where [`listens`](Self::listens) is false; what [`Database::listen`] fails
    /// with otherwise.
    pub fn listen(&self, channels: &[&str]) -> Result<Listener> {
        self.database.listen(channels)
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
                contended = records.exec.sql.contended;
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

mod sealed {
    use crate::error::Result;
    use crate::records::RecordSchema;

    /// What [`AnyTable`](super::AnyTable) asks of a table, kept out of reach so only this crate's
    /// tables are any.
    pub trait Sealed {
        /// The table's name, once it is found declared as it is in `schemas`.
        fn declared_name(&self, schemas: &[RecordSchema]) -> Result<String>;
    }
}

/// A [`Table`] of any record type, so one slice names tables of several:
/// `tx.hold(&[&briefs, &leases])`. Shared between threads as a table is.
pub trait AnyTable: sealed::Sealed + Send + Sync {}

impl<T> sealed::Sealed for Table<T> {
    fn declared_name(&self, schemas: &[RecordSchema]) -> Result<String> {
        declared(self, schemas).map(|def| def.name.clone())
    }
}

impl<T> AnyTable for Table<T> {}

/// `table` as `schemas` declare it.
fn declared<'s, T>(table: &Table<T>, schemas: &'s [RecordSchema]) -> Result<&'s Def> {
    declared_def(table.checked()?, schemas)
}

/// `def` as `schemas` declare it, the same.
fn declared_def<'s>(def: &Def, schemas: &'s [RecordSchema]) -> Result<&'s Def> {
    match schemas.iter().find_map(|schema| schema.def(&def.name)) {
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

/// The record operations of one transaction of a [`Store`].
///
/// Every operation names a [`Table`] that a schema the store was opened with or has attached
/// declares, as it declares it (`Usage`, naming the table, otherwise). A table's revision moves
/// on once per writing transaction, at its first write, and every row that transaction writes
/// is stamped with it. [`Store::read`] and [`Store::write`] give one; [`within`](Self::within)
/// makes one over a transaction of the caller's.
///
/// A write takes its table's counter before it touches a row, and holds it to the end of the
/// transaction, so the writers of one table queue on it. [`hold`](Self::hold) takes the counters
/// of every table a transaction will write at once, before it reads what it decides on: a
/// read-decide-write then sees every earlier writer's commit, and transactions that hold what
/// they write never deadlock. Each counter taken first checks that its schema is still at the
/// version this store opened or attached (`SchemaNewer` once a newer build migrated it, nothing
/// written).
pub struct RecordTx<'a> {
    exec: Exec<'a>,
}

impl fmt::Debug for RecordTx<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RecordTx")
            .field("dialect", &self.exec.dialect())
            .finish_non_exhaustive()
    }
}

const WRITE: &str = "a record is written in a write transaction";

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
            exec: Exec::new(sql, schemas),
        }
    }

    /// The table as the store's schemas declare it.
    fn def<T>(&self, table: &Table<T>) -> Result<&'a Def> {
        declared(table, self.exec.schemas)
    }

    /// Refuses a filter of `def` this store cannot run: one it cannot answer, or one comparing
    /// with a query of a table the store has not opened or declares otherwise.
    fn known_filter(&self, def: &Def, filter: &Filter) -> Result<()> {
        filter.check(def, Some(self.exec.dialect()))?;
        for query in filter.queries() {
            self.known_tables(query)?;
        }
        Ok(())
    }

    /// Refuses a query this store cannot run, and answers what it answers.
    fn known_query(&self, query: &Query) -> Result<Vec<super::query::Output>> {
        let outputs = query.check(Some(self.exec.dialect()))?;
        self.known_tables(query)?;
        Ok(outputs)
    }

    fn known_tables(&self, query: &Query) -> Result<()> {
        query
            .selects()
            .into_iter()
            .try_for_each(|select| declared_def(select.def()?, self.exec.schemas).map(|_| ()))
    }

    /// The answers of a read the store runs, with no table's counter taken.
    fn answer(&mut self, statement: Statement) -> Result<Vec<Row>> {
        Ok(self.exec.unguarded(&[PlanStep::Run(statement)])?.rows)
    }

    /// The rows `query` answers, each read into `R`, a tuple with a [`Cell`](super::Cell) per
    /// column it answers: `i64`, `f64`, `bool`, `String`, `Vec<u8>`, a guatiao `Timestamp`, a
    /// [`Value`], or an `Option` of one for a column that may be empty. A read of one table
    /// with no order answers in key order; a compound query, unordered, in the store's order.
    ///
    /// ```no_run
    /// # use coqui_db::records::{Filter, Order, Query, RecordTx, Table};
    /// # fn run(tx: &mut RecordTx<'_>, items: &Table<()>) -> coqui_db::Result<()> {
    /// let names: Vec<(i64, String)> = tx.select(
    ///     &Query::table(items)
    ///         .columns(&["id", "name"])
    ///         .filter(Filter::prefix("name", "a"))
    ///         .order(Order::asc("name"))
    ///         .limit(10),
    /// )?;
    /// # Ok(()) }
    /// ```
    ///
    /// # Errors
    ///
    /// `Usage`, before anything is sent, for a query the store's tables cannot answer, and for
    /// an `R` of another width or a cell that does not take its column's kind; `InvalidData`
    /// for an empty value read into a cell that is not an `Option`.
    pub fn select<R: Cells>(&mut self, query: &Query) -> Result<Vec<R>> {
        let outputs = self.known_query(query)?;
        cell::fits::<R>(&outputs)?;
        let rows = self.answer(select::select(query, self.exec.dialect()))?;
        cell::decode(&outputs, rows)
    }

    /// The whole rows a query of `table` answers, as [`find`](Self::find) reads them, in its
    /// order then by key, its limit and offset applied: `query` reads `table` alone, with no
    /// set operation, chosen columns or expressions, grouping or `distinct`.
    ///
    /// # Errors
    ///
    /// `Usage`, before anything is sent, for a query of another shape or another table, or one
    /// the store's tables cannot answer; `InvalidData` for a stored row that does not read as
    /// `T`.
    pub fn rows<T: FromWalk>(&mut self, table: &Table<T>, query: &Query) -> Result<Vec<Stored<T>>> {
        let def = self.def(table)?;
        let select = match &query.body {
            Body::Select(select)
                if select.name == def.name
                    && select.columns.is_none()
                    && select.exprs.is_none()
                    && select.group.is_none()
                    && select.having.is_none()
                    && !select.distinct =>
            {
                select
            }
            _ => {
                return Err(Error::usage(format!(
                    "rows reads whole rows of table {}, from a query of it alone with no \
                     columns or expressions chosen, set operation or distinct",
                    def.name
                )));
            }
        };
        self.known_query(query)?;
        let rows = self.answer(select::rows(def, query, select, self.exec.dialect()))?;
        stored_rows(def, rows)
    }

    /// The rows of `table` whose vector is nearest the one `nearest` asks about, each with its
    /// distance: the nearest first, rows at one distance in key order, text by its bytes. The
    /// answer is exact and the same on every store, the distance to its last bit.
    ///
    /// Every row the filter keeps is read as its key and its vector, one at a time, and compared
    /// here, so the time grows with those rows and the memory only with the limit; a second
    /// statement then reads the rows answered whole. In a [`Store::read`] both see one snapshot.
    /// In a write transaction on PostgreSQL, a row another transaction commits a change to between
    /// the two is answered as it then is and one it removes is left out, unless
    /// [`hold`](Self::hold) took the table first.
    ///
    /// ```no_run
    /// # use coqui_db::records::{Filter, Nearest, RecordTx, Table};
    /// # fn run(tx: &mut RecordTx<'_>, items: &Table, asked: &[f32]) -> coqui_db::Result<()> {
    /// let nearest = Nearest::to("embedding", asked)
    ///     .filter(Filter::eq("kind", "note"))
    ///     .limit(10);
    /// for near in tx.nearest(items, &nearest)? {
    ///     println!("{:?} at {}", near.row.key, near.distance);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// `Usage`, before anything is sent, for a question [`Nearest`] refuses or a filter the store
    /// cannot run; `InvalidData`, naming the row, for a stored vector the column would not take,
    /// which only SQL writes, and for a row that does not read as `T`.
    pub fn nearest<T: FromWalk>(
        &mut self,
        table: &Table<T>,
        nearest: &Nearest,
    ) -> Result<Vec<Near<T>>> {
        let def = self.def(table)?;
        let read = render::select_list(def, self.exec.dialect());
        self.near(def, nearest, &read)?
            .into_iter()
            .map(|(row, distance)| {
                Ok(Near {
                    row: stored_row(def, row)?,
                    distance,
                })
            })
            .collect()
    }

    /// As [`nearest`](Self::nearest), each row answered as its `columns` read into `R`, a tuple
    /// with a [`Cell`](super::Cell) per column as [`select`](Self::select) reads them, and its
    /// distance: `tx.nearest_as::<(String,)>(&items, &nearest, &["name"])`. No vector is read
    /// into a record, so this costs less than whole rows. `columns` may name
    /// [`REVISION`](super::REVISION).
    ///
    /// # Errors
    ///
    /// As [`nearest`](Self::nearest), and `Usage` for no column, one named twice, a nested or
    /// vector column, and a cell that does not take its column.
    pub fn nearest_as<R: Cells>(
        &mut self,
        table: &dyn AnyTable,
        nearest: &Nearest,
        columns: &[&str],
    ) -> Result<Vec<(R, f64)>> {
        let name = table.declared_name(self.exec.schemas)?;
        let def = self
            .exec
            .schemas
            .iter()
            .find_map(|schema| schema.def(&name))
            .ok_or_else(|| Error::usage(format!("table {name} is in no schema of the store")))?;
        let outputs = column_outputs(def, columns.iter().map(|&name| name.to_owned()).collect())?;
        cell::fits::<R>(&outputs)?;
        let read = select::decoded(def, &outputs, self.exec.dialect());
        let (rows, distances): (Vec<Row>, Vec<f64>) =
            self.near(def, nearest, &read)?.into_iter().unzip();
        Ok(cell::decode(&outputs, rows)?
            .into_iter()
            .zip(distances)
            .collect())
    }

    /// What `read` reads of each row nearest what `nearest` asks of `def`, and its distance.
    fn near(&mut self, def: &Def, nearest: &Nearest, read: &str) -> Result<Vec<(Row, f64)>> {
        let (column, limit) = nearest.check(def)?;
        self.known_filter(def, &nearest.filter)?;
        let found = scan::exact(&mut self.exec, def, nearest, column, limit)?;
        scan::whole(&mut self.exec, def, found, read)
    }

    /// How many rows `query` answers.
    ///
    /// # Errors
    ///
    /// `Usage`, before anything is sent, for a query the store's tables cannot answer.
    pub fn count_of(&mut self, query: &Query) -> Result<u64> {
        self.known_query(query)?;
        let rows = self.answer(select::count_of(query, self.exec.dialect()))?;
        let counted = rows.first().map(|row| row.int(0)).transpose()?.unwrap_or(0);
        Ok(u64::try_from(counted).unwrap_or(0))
    }

    /// Whether `query` answers a row; the database stops at the first.
    ///
    /// # Errors
    ///
    /// As [`count_of`](Self::count_of).
    pub fn exists(&mut self, query: &Query) -> Result<bool> {
        self.known_query(query)?;
        let rows = self.answer(select::exists(query, self.exec.dialect()))?;
        match rows.first().and_then(|row| row.get(0)) {
            Some(Value::Int(found)) => Ok(*found != 0),
            _ => Err(Error::invalid_data("an exists answered no boolean")),
        }
    }

    /// Refuses a write to `def` this transaction may not make: in a read transaction, to a table
    /// not held after a `hold`, or to a table of a schema that requires `hold` without one.
    fn writing(&mut self, def: &Def) -> Result<()> {
        self.exec.sql.require_write(WRITE)?;
        let required = self
            .exec
            .schemas
            .iter()
            .any(|schema| schema.require_hold && schema.def(&def.name).is_some());
        self.exec.state.may_write(&def.name, required)
    }

    /// The revision this transaction has stamped `def`'s rows with.
    fn stamped(&self, def: &Def) -> Result<i64> {
        self.exec
            .state
            .stamp(&def.name)
            .ok_or_else(|| no_counter(&def.name))
    }

    /// Takes the counters of `tables` now, every one this transaction will write, before the
    /// work reads what it decides on: in name order (compared without letter case), in one
    /// statement, each locked to the end of the transaction, without moving them.
    ///
    /// It is the transaction's first record write: after a write or an earlier `hold` it is
    /// `Usage`, since a late one would break the order. After it, a record write to a table not
    /// held is `Usage`, naming the table and the tables held. [`sql`](Self::sql) is never a
    /// record write: SQL beside the records may run before or after it, and its own row locks
    /// come after the counters when it runs after. A transaction writing tables of a schema
    /// that [requires it](super::RecordSchemaBuilder::require_hold) and of one that does not
    /// holds them all.
    ///
    /// Read [`now`](Self::now) after `hold`: a clock read before a wait for the counters would
    /// judge expiry by a stale instant. On SQLite, whose write transaction holds the whole
    /// database, it checks the schemas' versions only.
    ///
    /// # Errors
    ///
    /// `Usage` as above, in a read transaction, and for a table no schema of the store
    /// declares; `SchemaNewer` when a newer build migrated a held table's schema since this
    /// store opened it, nothing written.
    pub fn hold(&mut self, tables: &[&dyn AnyTable]) -> Result<()> {
        self.exec.sql.require_write(WRITE)?;
        let mut names = Vec::with_capacity(tables.len());
        for table in tables {
            let name = table.declared_name(self.exec.schemas)?;
            if !names.contains(&name) {
                names.push(name);
            }
        }
        self.exec.state.may_hold()?;
        self.exec.unguarded(&[PlanStep::Hold(names)]).map(|_| ())
    }

    fn write<T: Walk + ?Sized>(
        &mut self,
        def: &Def,
        key: KeyGiven<'_>,
        row: &T,
        replace: bool,
    ) -> Result<i64> {
        self.exec.sql.require_write(WRITE)?;
        let cells = row::encode(def, row, key)?;
        refuse_unassigned(def, &cells)?;
        self.writing(def)?;
        let dialect = self.exec.dialect();
        let uniques = !def.uniques.is_empty();
        let on_conflict = match (replace, uniques) {
            (true, _) => OnConflict::ReplaceKey,
            (false, true) => OnConflict::KeepAny,
            (false, false) => OnConflict::KeepKey,
        };
        let insert = render::insert(def, &def.name, &cells, revision(def), on_conflict, dialect)?;
        let plan = Plan {
            steps: vec![PlanStep::Bump(def.name.clone()), PlanStep::Run(insert)],
            guarded: replace && uniques,
        };
        if self.exec.run(def, &plan)?.changed == 0 {
            return Err(self.met(def, &cells)?);
        }
        // SQLite's AUTOINCREMENT moves past a key given; PostgreSQL's identity does not.
        if let Some(index) = def.assigned()
            && let Value::Int(key) = cells[index]
            && dialect == Dialect::Postgres
        {
            for statement in render::assign_past(&def.name, def.columns[index].name(), key, dialect)
            {
                self.exec.statement(&statement)?;
            }
        }
        self.stamped(def)
    }

    /// The `Conflict` of an insert that left out `cells`: the key's, or the unique
    /// constraint's the row met.
    fn met(&mut self, def: &Def, cells: &[Value]) -> Result<Error> {
        if def.uniques.is_empty() {
            return Ok(key_conflict(def));
        }
        let which = render::which_constraint(def, cells, self.exec.dialect())?;
        let found = self
            .exec
            .statement(&which)?
            .rows
            .first()
            .map(|row| row.int(0))
            .transpose()?
            .unwrap_or(-1);
        let unique = usize::try_from(found - 1)
            .ok()
            .and_then(|position| def.uniques.get(position));
        Ok(match (found, unique) {
            (0, _) => key_conflict(def),
            (_, Some(unique)) => unique_conflict(def, &unique.name),
            _ => Error::new(
                ErrorKind::Conflict,
                format!(
                    "table {}: the row met a row another transaction wrote, which this one does \
                     not see",
                    def.name
                ),
            ),
        })
    }

    /// Adds `row` to a table whose key the database assigns ([`Table::assigned_key`] or
    /// [`Table::assigned_key_field`]), and answers the key it was given and its revision. Keys
    /// are assigned in the order rows are added, each greater than any the table has assigned or
    /// been given. When the key is a field of the record, the row's field holds the key, as
    /// [`get`](Self::get) reads it back; `row`'s own field is 0 or left out.
    ///
    /// # Errors
    ///
    /// `Conflict` naming the [unique constraint](Table::unique) the row breaks, the transaction
    /// left usable; `Usage` in a read transaction, for a table whose key is not assigned, and
    /// for a record whose key field holds anything but 0; `InvalidData` naming the field for a
    /// record the table cannot hold.
    pub fn insert_assigned<T: Walk>(&mut self, table: &Table<T>, row: &T) -> Result<Assigned> {
        let def = self.def(table)?;
        self.exec.sql.require_write(WRITE)?;
        let cells = row::encode(def, row, KeyGiven::Assigned)?;
        let index = def
            .assigned()
            .ok_or_else(|| Error::usage(format!("table {} assigns no key", def.name)))?;
        self.writing(def)?;
        let insert =
            render::insert_assigned(def, index, &cells, revision(def), self.exec.dialect())?;
        let plan = Plan {
            steps: vec![PlanStep::Bump(def.name.clone()), PlanStep::Run(insert)],
            guarded: !def.uniques.is_empty(),
        };
        let key = self
            .exec
            .run(def, &plan)?
            .rows
            .first()
            .map(|row| row.int(0))
            .transpose()?
            .ok_or_else(|| Error::invalid_data(format!("table {} assigned no key", def.name)))?;
        Ok(Assigned {
            key,
            revision: self.stamped(def)?,
        })
    }

    /// Adds `row`, whose key is in the record, and answers its revision.
    ///
    /// # Errors
    ///
    /// `Conflict` when a row of its key is there, or one holding its values of a
    /// [unique constraint](Table::unique) ([`Error::constraint`] names it), the transaction left
    /// usable; `Usage` in a read transaction, for a table keyed on a column outside the record,
    /// and for a record whose assigned key field ([`Table::assigned_key_field`]) is 0;
    /// `InvalidData` naming the field for a record the table cannot hold.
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
    /// As [`insert`](Self::insert), with a `Conflict` only for a unique constraint.
    pub fn put<T: Walk>(&mut self, table: &Table<T>, row: &T) -> Result<i64> {
        let def = self.def(table)?;
        self.write(def, KeyGiven::No, row, true)
    }

    /// Writes `row` under `key` in place of any row of that key, and answers its revision.
    ///
    /// # Errors
    ///
    /// As [`insert_at`](Self::insert_at), with a `Conflict` only for a unique constraint.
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
        let statement = render::get(def, &key, self.exec.dialect())?;
        let found = self.exec.run(def, &Plan::read(statement))?.rows;
        match found.into_iter().next() {
            Some(stored) => {
                let (cells, revision) = split(def, stored)?;
                Ok(Some(Stored {
                    key,
                    revision,
                    row: row::decode(def, &cells)?,
                }))
            }
            None => Ok(None),
        }
    }

    /// Writes `row` over the row of `key` if its revision is still `revision`, and answers the
    /// new revision: a compare-and-swap. A part of the key that is a field of the record must
    /// equal it.
    ///
    /// # Errors
    ///
    /// `Conflict` when the row's revision is another or the row is gone, or for a unique
    /// constraint, the transaction left usable; as [`insert_at`](Self::insert_at) otherwise.
    pub fn update_if<T: Walk>(
        &mut self,
        table: &Table<T>,
        key: &[Value],
        revision: i64,
        row: &T,
    ) -> Result<i64> {
        let def = self.def(table)?;
        self.exec.sql.require_write(WRITE)?;
        let cells = row::encode(def, row, KeyGiven::Whole(key))?;
        let key = row::check_key(def, key)?;
        self.writing(def)?;
        let update = render::update_if(
            def,
            &key,
            revision,
            &cells,
            self::revision(def),
            self.exec.dialect(),
        )?;
        let plan = Plan {
            steps: vec![PlanStep::Bump(def.name.clone()), PlanStep::Run(update)],
            guarded: !def.uniques.is_empty(),
        };
        if self.exec.run(def, &plan)?.changed == 0 {
            return Err(Error::new(
                ErrorKind::Conflict,
                format!(
                    "table {}: the row is not at revision {revision}, or is gone",
                    def.name
                ),
            ));
        }
        self.stamped(def)
    }

    /// Removes the row of `key`; `true` when there was one.
    ///
    /// # Errors
    ///
    /// `Usage` in a read transaction or for a key that does not fit the table's.
    pub fn delete<T>(&mut self, table: &Table<T>, key: &[Value]) -> Result<bool> {
        let def = self.def(table)?;
        self.exec
            .sql
            .require_write("a record is removed in a write transaction")?;
        let key = row::check_key(def, key)?;
        self.writing(def)?;
        let delete = render::delete(def, &key, self.exec.dialect())?;
        Ok(self.removing(def, delete)? > 0)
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
        self.known_filter(def, filter)?;
        self.removing_where(def, filter)
    }

    /// Removes every row of `table`, and answers how many; the revision moves as for
    /// [`delete_where`](Self::delete_where).
    ///
    /// # Errors
    ///
    /// `Usage` in a read transaction.
    pub fn delete_all<T>(&mut self, table: &Table<T>) -> Result<u64> {
        let def = self.def(table)?;
        self.removing_where(def, &Filter::all())
    }

    fn removing_where(&mut self, def: &Def, filter: &Filter) -> Result<u64> {
        self.exec
            .sql
            .require_write("a record is removed in a write transaction")?;
        self.writing(def)?;
        let delete = render::delete_where(def, filter, self.exec.dialect());
        self.removing(def, delete)
    }

    /// Runs `statement`, a removal, between taking `def`'s counter and moving it when a row
    /// went: a removal touches rows only once it holds the counter.
    fn removing(&mut self, def: &Def, statement: Statement) -> Result<u64> {
        let plan = Plan {
            steps: vec![
                PlanStep::Lock(def.name.clone()),
                PlanStep::Run(statement),
                PlanStep::BumpIfChanged(def.name.clone()),
            ],
            guarded: false,
        };
        Ok(self.exec.run(def, &plan)?.changed)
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
        self.known_filter(def, filter)?;
        order.check(def)?;
        let statement = render::find(def, filter, order, limit, self.exec.dialect());
        let rows = self.exec.run(def, &Plan::read(statement))?.rows;
        stored_rows(def, rows)
    }

    /// How many rows `filter` answers.
    ///
    /// # Errors
    ///
    /// As [`find`](Self::find).
    pub fn count<T>(&mut self, table: &Table<T>, filter: &Filter) -> Result<u64> {
        let def = self.def(table)?;
        self.known_filter(def, filter)?;
        let statement = render::count(def, filter, self.exec.dialect());
        let counted = self
            .exec
            .run(def, &Plan::read(statement))?
            .rows
            .first()
            .map(|row| row.int(0))
            .transpose()?
            .unwrap_or(0);
        Ok(u64::try_from(counted).unwrap_or(0))
    }

    /// Sets the columns `set` names, each from its [`Expr`] over the row as stored, on every row
    /// `filter` answers, and answers how many it wrote: the same count on both databases. The
    /// rows written are stamped with the table's revision, which moves on only when a row was
    /// written.
    ///
    /// A column set is neither a key column nor [`REVISION`](super::REVISION) nor nested (`put`
    /// rewrites those), is named once, and takes an expression of its kind: an instant column
    /// an instant, a number an integer or a number. An expression that may be empty
    /// ([`Expr::null`], a column that may be) needs a column that may be; a field inside a
    /// flattened field that may be left out may be emptied only when the field itself may be
    /// left out, or when it is the one that tells the flattened field is there.
    ///
    /// # Errors
    ///
    /// `Usage`, before anything is sent, for a filter, a column or an expression refused as
    /// above, for no column to set, and in a read transaction; `Conflict` naming the
    /// [unique constraint](Table::unique) a row would break, nothing written and the
    /// transaction left usable.
    pub fn update_where<T>(
        &mut self,
        table: &Table<T>,
        filter: &Filter,
        set: &[(&str, Expr)],
    ) -> Result<u64> {
        let def = self.def(table)?;
        self.exec.sql.require_write(WRITE)?;
        self.known_filter(def, filter)?;
        if set.is_empty() {
            return Err(Error::usage(format!(
                "an update_where on table {} sets no column",
                def.name
            )));
        }
        let lowered = lowered_set(def, set)?;
        self.writing(def)?;
        let update = render::update_where(def, filter, &lowered, self.exec.dialect());
        let plan = Plan {
            steps: vec![
                PlanStep::Lock(def.name.clone()),
                PlanStep::Run(update),
                PlanStep::BumpIfChanged(def.name.clone()),
            ],
            guarded: !def.uniques.is_empty(),
        };
        Ok(self.exec.run(def, &plan)?.changed)
    }

    /// Adds `by` to the integer `column` of the row of `start`'s key, and answers the value
    /// after; when no row has that key, inserts `start` and answers its value of `column`. One
    /// statement, after the table's counter, which it always moves: two transactions
    /// incrementing one row answer consecutive values. `start` gives the key and every other
    /// value of a row it inserts.
    ///
    /// # Errors
    ///
    /// `Usage` for a column that is not an integer field of the record, is part of the key or
    /// may be empty, for a table keyed outside the record, and in a read transaction;
    /// `Conflict` naming the [unique constraint](Table::unique) an inserted row would break;
    /// `InvalidData` naming the field for a record the table cannot hold; the database's error
    /// for a sum past 64 bits.
    pub fn increment<T: Walk>(
        &mut self,
        table: &Table<T>,
        start: &T,
        column: &str,
        by: i64,
    ) -> Result<i64> {
        let def = self.def(table)?;
        self.exec.sql.require_write(WRITE)?;
        let index = def
            .field(column)
            .filter(|index| {
                let column = &def.columns[*index];
                column.kind() == ColumnKind::Int && !column.is_nullable() && !def.is_key(*index)
            })
            .ok_or_else(|| {
                Error::usage(format!(
                    "table {}: increment adds to an integer field of the record that is not part \
                     of the key and may not be empty, and {column} is not one",
                    def.name
                ))
            })?;
        let cells = row::encode(def, start, KeyGiven::No)?;
        refuse_unassigned(def, &cells)?;
        self.writing(def)?;
        let increment = render::increment(def, &cells, index, by, self.exec.dialect())?;
        let plan = Plan {
            steps: vec![PlanStep::Bump(def.name.clone()), PlanStep::Run(increment)],
            guarded: !def.uniques.is_empty(),
        };
        self.exec
            .run(def, &plan)?
            .rows
            .first()
            .map(|row| row.int(0))
            .transpose()?
            .ok_or_else(|| {
                Error::invalid_data(format!("table {}: an increment answered no row", def.name))
            })
    }

    /// Removes at most `limit` rows `filter` answers, the first in `order` then by key, and
    /// answers them as [`find`](Self::find) reads them, in that order. The table's revision
    /// moves on when a row went. Two transactions taking from one table queue on its counter:
    /// the second takes the rows the first left, never one it took.
    ///
    /// # Errors
    ///
    /// As [`find`](Self::find), and `Usage` in a read transaction.
    pub fn take<T: FromWalk>(
        &mut self,
        table: &Table<T>,
        filter: &Filter,
        order: &Order,
        limit: usize,
    ) -> Result<Vec<Stored<T>>> {
        let def = self.def(table)?;
        self.exec
            .sql
            .require_write("a record is removed in a write transaction")?;
        self.known_filter(def, filter)?;
        order.check(def)?;
        self.writing(def)?;
        let take = render::take(def, filter, order, limit, self.exec.dialect());
        let plan = Plan {
            steps: vec![
                PlanStep::Lock(def.name.clone()),
                PlanStep::Run(take),
                PlanStep::BumpIfChanged(def.name.clone()),
            ],
            guarded: false,
        };
        let mut rows = self.exec.run(def, &plan)?.rows;
        if self.exec.dialect() != Dialect::Postgres {
            rows = render::sort_taken(def, order, self.exec.dialect(), rows);
        }
        stored_rows(def, rows)
    }

    /// Takes the counter of `table` as a write does, before any row, without moving it: the
    /// writers of the table queue on it, so what this transaction reads next is what every
    /// earlier writer committed. It is a record write for [`hold`](Self::hold) and
    /// `require_hold`.
    pub(super) fn lock<T>(&mut self, table: &Table<T>) -> Result<()> {
        let def = self.def(table)?;
        self.writing(def)?;
        self.exec
            .unguarded(&[PlanStep::Lock(def.name.clone())])
            .map(|_| ())
    }

    /// Gives the first rows of `table` that `claim.candidate` answers what `claim.set` says,
    /// in one statement, as many as the limit and the caps leave room for; answers them in
    /// order, as [`find`](Self::find) reads them. See [`Claims`](super::Claims).
    pub(super) fn claim_rows<T: FromWalk>(
        &mut self,
        table: &Table<T>,
        claim: &ClaimParts<'_>,
    ) -> Result<Vec<Stored<T>>> {
        let def = self.def(table)?;
        self.exec.sql.require_write(WRITE)?;
        self.known_filter(def, claim.candidate)?;
        self.known_filter(def, claim.live)?;
        claim.order.check(def)?;
        let statement = self.claim_statement(def, claim)?;
        self.writing(def)?;
        let plan = Plan {
            steps: vec![
                PlanStep::Lock(def.name.clone()),
                PlanStep::Run(statement),
                PlanStep::BumpIfChanged(def.name.clone()),
            ],
            guarded: !def.uniques.is_empty(),
        };
        let mut rows = self.exec.run(def, &plan)?.rows;
        if self.exec.dialect() != Dialect::Postgres {
            rows = render::sort_taken(def, claim.order, self.exec.dialect(), rows);
        }
        stored_rows(def, rows)
    }

    /// Takes a shared lock on the row `key` of `table` until the transaction ends: on PostgreSQL
    /// `FOR SHARE`, so a writer of that row waits for this transaction and no other row or table
    /// is touched; SQLite's write transaction already holds the whole database. The counter is
    /// not taken. A write transaction only.
    pub(super) fn lock_row<T>(&mut self, table: &Table<T>, key: &[Value]) -> Result<()> {
        let def = self.def(table)?;
        self.exec.sql.require_write(WRITE)?;
        let key = row::check_key(def, key)?;
        let mut statement = render::get(def, &key, self.exec.dialect())?;
        if self.exec.dialect() == Dialect::Postgres {
            statement.sql.push_str(" FOR SHARE");
        }
        self.exec.run(def, &Plan::read(statement)).map(|_| ())
    }

    /// The statement of a claim, its parts checked against `def`.
    fn claim_statement(&self, def: &Def, claim: &ClaimParts<'_>) -> Result<Statement> {
        let lowered = lowered_set(def, claim.set)?;
        let mut caps = Vec::with_capacity(claim.caps.len());
        for cap in claim.caps {
            let per = match &cap.per {
                Some(column) => Some(grouped(def, column)?),
                None => None,
            };
            if let Some(counting) = &cap.counting {
                self.known_filter(def, counting)?;
            }
            if let Some(held) = &cap.held {
                self.known_filter(def, held)?;
            }
            caps.push(render::CapSql {
                per,
                max: cap.max,
                held: cap.held.as_ref(),
                counting: cap.counting.as_ref(),
            });
        }
        let statement = render::claim(
            def,
            &render::ClaimSql {
                candidate: claim.candidate,
                live: claim.live,
                order: claim.order,
                limit: claim.limit,
                set: &lowered,
                caps: &caps,
                branches: claim.branches,
            },
            self.exec.dialect(),
        );
        Ok(statement)
    }

    /// The lines of the plan the database makes for the statement of a claim; nothing runs.
    pub(super) fn claim_plan<T>(
        &mut self,
        table: &Table<T>,
        claim: &ClaimParts<'_>,
    ) -> Result<Vec<String>> {
        let def = self.def(table)?;
        self.exec.sql.require_write(WRITE)?;
        self.known_filter(def, claim.candidate)?;
        self.known_filter(def, claim.live)?;
        claim.order.check(def)?;
        let mut statement = self.claim_statement(def, claim)?;
        let explain = if self.exec.dialect() == Dialect::Postgres {
            "EXPLAIN"
        } else {
            "EXPLAIN QUERY PLAN"
        };
        statement.sql = format!("{explain} {}", statement.sql);
        let rows = self
            .exec
            .unguarded(&[PlanStep::Lock(def.name.clone()), PlanStep::Run(statement)])?
            .rows;
        let last = if self.exec.dialect() == Dialect::Postgres {
            0
        } else {
            3
        };
        rows.iter()
            .map(|row| row.text(last).map(|line| line.to_owned()))
            .collect()
    }

    /// Whether claims over lists are read as one join (PostgreSQL) rather than a union of branches.
    pub(super) fn joins_lists(&self) -> bool {
        self.exec.dialect() == Dialect::Postgres
    }

    /// The most branches of one statement the database takes: SQLite's default limit on the terms of
    /// a compound SELECT is 500.
    pub(super) fn branch_ceiling(&self) -> usize {
        match self.exec.dialect() {
            Dialect::Sqlite => 500,
            _ => usize::MAX,
        }
    }

    /// The distinct values of text column `column` among the rows `candidate` answers: at most
    /// `max`, in order.
    pub(super) fn claim_lanes<T>(
        &mut self,
        table: &Table<T>,
        candidate: &Filter,
        column: &str,
        max: usize,
        branches: usize,
    ) -> Result<Vec<String>> {
        let def = self.def(table)?;
        self.known_filter(def, candidate)?;
        let Some(index) = def.position(column) else {
            return Err(Error::usage(format!(
                "lanes of table {}: {column} is not a column",
                def.name
            )));
        };
        if def.columns[index].kind() != ColumnKind::Text {
            return Err(Error::usage(format!(
                "lanes of table {}: {column} is not a text column",
                def.name
            )));
        }
        let statement =
            render::claim_lanes(def, candidate, index, max, branches, self.exec.dialect());
        let rows = self.exec.run(def, &Plan::read(statement))?.rows;
        rows.iter()
            .map(|row| row.text(0).map(|value| value.to_owned()))
            .collect()
    }

    /// How many rows `candidate` answers, then how many each of `counting` answers.
    pub(super) fn claim_counts<T>(
        &mut self,
        table: &Table<T>,
        candidate: &Filter,
        counting: &[&Filter],
    ) -> Result<Vec<u64>> {
        let def = self.def(table)?;
        self.known_filter(def, candidate)?;
        for filter in counting {
            self.known_filter(def, filter)?;
        }
        let statement = render::claim_left(def, candidate, counting, self.exec.dialect());
        let rows = self.exec.run(def, &Plan::read(statement))?.rows;
        let row = rows
            .first()
            .ok_or_else(|| Error::invalid_data("a count of claims answered no row"))?;
        (0..=counting.len())
            .map(|at| Ok(u64::try_from(row.int(at)?).unwrap_or(0)))
            .collect()
    }

    /// The table's counter as this transaction sees it: the revision of the last write
    /// committed to it, or this transaction's own.
    ///
    /// # Errors
    ///
    /// As [`counter_of`](Self::counter_of).
    pub fn counter<T>(&mut self, table: &Table<T>) -> Result<i64> {
        let name = self.def(table)?.name.clone();
        self.sum_of(&[name])
    }

    /// The sum of the tables' counters, each named once, in one statement: it moves on whenever
    /// any of them is written, so one number stands for a family of tables. Only a
    /// [`retire`](Store::retire) of one of them, or a [`Step::copy`](super::Step::copy) into a
    /// new name (the counter starts again under it), lowers it; nothing else ever does.
    ///
    /// # Errors
    ///
    /// `Usage` for a table no schema of the store declares; `InvalidData` for one with no
    /// counter.
    pub fn counter_of(&mut self, tables: &[&dyn AnyTable]) -> Result<i64> {
        let mut names = Vec::with_capacity(tables.len());
        for table in tables {
            let name = table.declared_name(self.exec.schemas)?;
            if !names.contains(&name) {
                names.push(name);
            }
        }
        self.sum_of(&names)
    }

    /// The sum of the counters of the tables `names`, each named once.
    fn sum_of(&mut self, names: &[String]) -> Result<i64> {
        let statement = render::counter_of(names, self.exec.dialect());
        let row = self
            .exec
            .statement(&statement)?
            .rows
            .into_iter()
            .next()
            .ok_or_else(|| Error::invalid_data("a counter's sum answered no row"))?;
        let found = usize::try_from(row.int(1)?).unwrap_or(0);
        if found < names.len() {
            return Err(Error::invalid_data(format!(
                "of tables {}, one or more has no revision counter",
                names.join(", ")
            )));
        }
        row.int(0)
    }

    /// Runs `work` on the SQL transaction the records are written in, so SQL beside them
    /// commits or rolls back with them, and answers what `work` does.
    ///
    /// `work` may read any table, a record table included, and sees what this transaction
    /// wrote. It may write tables of its own. It must not write the rows of a record table: a
    /// row it writes keeps the revision it gives it (0 when it leaves the column out) and moves
    /// no counter, so the store does not know it changed. Nor may it alter or drop a record
    /// table, `coqui_db_schema` or `coqui_db_revisions`. It is never a record write: allowed
    /// before or after a [`hold`](Self::hold), and never refused by
    /// [`require_hold`](super::RecordSchemaBuilder::require_hold). In a [`Store::write`] that
    /// runs again after `Contended`, `work` runs again too, its earlier run rolled back.
    ///
    /// # Errors
    ///
    /// `work`'s own; a `Contended` one makes [`Store::write`] run its work again, as a record
    /// operation's does.
    pub fn sql<T>(&mut self, work: impl FnOnce(&mut Transaction<'_>) -> Result<T>) -> Result<T> {
        let mut work = Some(work);
        let mut answer = None;
        self.exec.sql.sql.transaction(&mut |tx| {
            answer = work.take().map(|work| work(tx));
        });
        let answer = answer.unwrap_or_else(|| {
            Err(Error::new(
                ErrorKind::Unsupported,
                "this store keeps its records without SQL",
            ))
        });
        self.exec.sql.note(answer)
    }

    /// Sends `payload` to the listeners of `channel` ([`Store::listen`]) once this transaction
    /// commits, and to none if it rolls back, as [`Transaction::notify`] does.
    ///
    /// In a [`Store::write`] that runs its work again after `Contended`, the run that failed is
    /// rolled back with its notifications, so only the run that commits delivers: once. Identical
    /// notifications (same channel and payload) in one transaction arrive as one. It is
    /// not a record write: allowed before or after a [`hold`](Self::hold), and never refused by
    /// [`require_hold`](super::RecordSchemaBuilder::require_hold).
    ///
    /// # Errors
    ///
    /// `Unsupported` where [`Store::listens`] is false (SQLite). `Usage` in a read transaction,
    /// for a channel that is not an identifier of at most 63 bytes, or for a payload of 8000
    /// bytes or more, before anything is sent; the database's own otherwise.
    pub fn notify(&mut self, channel: &str, payload: &str) -> Result<()> {
        self.sql(|tx| tx.notify(channel, payload))
    }

    /// The store's clock, the database's own, as a [`Timestamp`](guatiao::Timestamp): the type an
    /// instant column ([`ColumnKind::TimeSpec`](super::ColumnKind::TimeSpec) or
    /// [`ColumnKind::Timestamp`](super::ColumnKind::Timestamp)) holds. It is one instant
    /// per transaction, the one [`Transaction::now`] and [`Expr::now`] answer: the clock at the
    /// first call in the transaction, on both databases, so call it after what the transaction
    /// waits for (after [`hold`](Self::hold)). SQLite's clock counts milliseconds and
    /// PostgreSQL's microseconds; the digits below are zero.
    ///
    /// # Errors
    ///
    /// When the database cannot be asked.
    pub fn now(&mut self) -> Result<guatiao::Timestamp> {
        let nanoseconds = self.exec.sql.now()?;
        super::instant::instant_of(nanoseconds).ok_or_else(|| {
            Error::invalid_data(format!(
                "the database's clock reads {nanoseconds} nanoseconds, outside what a record holds"
            ))
        })
    }
}

/// What fills a row's revision: the one this transaction stamps `def`'s rows with.
fn revision(def: &Def) -> Param {
    Param::Revision(def.name.clone())
}

/// Refuses a row whose assigned key field is 0, which marks a record not yet given its key.
fn refuse_unassigned(def: &Def, cells: &[Value]) -> Result<()> {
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
    Ok(())
}

/// The position of the column `name` of `def` a cap counts per value of: one SQL column of a
/// kind with an equality of its own.
fn grouped(def: &Def, name: &str) -> Result<usize> {
    let refused = |why: &str| {
        Err(Error::usage(format!(
            "table {}: a cap per value of column {name}, which {why}",
            def.name
        )))
    };
    let Some(index) = def.position(name) else {
        return refused("the table lacks");
    };
    match def.columns[index].kind() {
        ColumnKind::Int | ColumnKind::Text | ColumnKind::Bytes | ColumnKind::Bool => Ok(index),
        _ => refused("is not an integer, text, bytes or boolean"),
    }
}

/// The columns `set` names as the positions `update_where` writes, each with its checked
/// expression.
fn lowered_set(def: &Def, set: &[(&str, Expr)]) -> Result<Vec<(usize, super::expr::Lowered)>> {
    let mut lowered = Vec::with_capacity(set.len());
    for (name, value) in set {
        let index = settable(def, name)?;
        if lowered.iter().any(|(other, _)| *other == index) {
            return Err(Error::usage(format!(
                "an update_where on table {} sets column {name} twice",
                def.name
            )));
        }
        lowered.push((
            index,
            check_set(def, index, &value.0, may_be_emptied(def, index))?,
        ));
    }
    Ok(lowered)
}

/// The position of the column `name` of `def` that `update_where` may set.
fn settable(def: &Def, name: &str) -> Result<usize> {
    let refused = |why: &str| {
        Err(Error::usage(format!(
            "table {}: update_where sets column {name}, which {why}",
            def.name
        )))
    };
    if name == super::REVISION {
        return refused("the store keeps");
    }
    let Some(index) = def.position(name) else {
        return refused("the table lacks");
    };
    if def.is_key(index) {
        return refused("is part of the key: put writes a row of another key");
    }
    if let Some(what) = def.columns[index].kind().whole() {
        return refused(&format!("is {what}: put rewrites it"));
    }
    Ok(index)
}

/// Whether `update_where` may empty column `index` of `def`: one whose field may be left out,
/// or the column that tells a flattened field that may be left out is there.
fn may_be_emptied(def: &Def, index: usize) -> bool {
    let column = &def.columns[index];
    if column.group.is_none() {
        return column.is_nullable();
    }
    column.optional
        || def
            .groups
            .iter()
            .enumerate()
            .any(|(group, held)| held.optional && def.marker(group) == Some(index))
}

/// A row of `def` as stored, read into its columns and its revision.
fn split(def: &Def, row: Row) -> Result<(Vec<Value>, i64)> {
    let mut values = row.into_values();
    match values.pop() {
        Some(Value::Int(revision)) => {
            Ok((row::from_stored(def, &row::layouts(def), values)?, revision))
        }
        _ => Err(Error::invalid_data("a stored row has no revision")),
    }
}

fn stored_rows<T: FromWalk>(def: &Def, rows: Vec<Row>) -> Result<Vec<Stored<T>>> {
    rows.into_iter().map(|row| stored_row(def, row)).collect()
}

fn stored_row<T: FromWalk>(def: &Def, row: Row) -> Result<Stored<T>> {
    let (cells, revision) = split(def, row)?;
    Ok(Stored {
        key: row::key_of(def, &cells),
        revision,
        row: row::decode(def, &cells)?,
    })
}
