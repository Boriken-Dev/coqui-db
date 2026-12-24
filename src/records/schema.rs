// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What a store of records holds, and the steps that bring an older store up to date.

#![cfg_attr(
    not(any(feature = "sqlite", feature = "postgres")),
    allow(dead_code, reason = "only a store runs steps")
)]

use alloc::sync::Arc;
use core::fmt;

use guatiao::MapError;

use super::table::{ColumnKind, Declared, Def, RESERVED, Table};
use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::schema::Text;
use crate::schema::parse::{self, Made, Statement};

/// What a copy does with each row: the old record in, the new one out.
pub(crate) type Convert =
    Arc<dyn Fn(guatiao::Value) -> core::result::Result<guatiao::Value, MapError> + Send + Sync>;

#[derive(Clone)]
pub(crate) enum StepKind {
    AddTable(String),
    AddColumn(String, String),
    /// The table, the columns, and what of the database the index takes the place of.
    AddIndex(String, Vec<String>, Vec<String>),
    /// The table, the constraint's name, and what of the database it takes the place of.
    AddUnique(String, String, Vec<String>),
    /// The table and the columns of an index an earlier version declared.
    DropIndex(String, Vec<String>),
    /// A text, bounds or hash index the table declares, and what of the database it replaces.
    AddDeclared {
        table: String,
        which: Which,
        replacing: Vec<String>,
    },
    Copy {
        from: Def,
        refused: Option<String>,
        into: String,
        convert: Convert,
        /// What the old table holds beyond its columns that the copy may drop.
        dropping: Vec<String>,
    },
    /// A step made wrongly, refused when the schema is built.
    Refused(String),
}

/// Which declared index a step makes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Which {
    Text(String),
    Bounds,
    Hash(String),
}

impl Which {
    /// The declared index of `def` it names, if `def` declares it.
    pub(crate) fn of<'d>(&self, def: &'d Def) -> Option<&'d Declared> {
        def.declared.iter().find(|declared| match (self, declared) {
            (Self::Text(column), Declared::Text { column: c, .. }) => c == column,
            (Self::Bounds, Declared::Bounds(_)) => true,
            (Self::Hash(column), Declared::Hash(c)) => c == column,
            _ => false,
        })
    }
}

/// One change that brings a store of an older version up to date, given to
/// [`RecordSchemaBuilder::step`]. A step never drops a row: a change that is not an addition
/// is a [`copy`](Self::copy), which refuses the whole upgrade when a row will not convert.
#[derive(Clone)]
#[must_use]
pub struct Step(pub(crate) StepKind);

impl fmt::Debug for Step {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            StepKind::AddTable(table) => formatter.debug_tuple("AddTable").field(table).finish(),
            StepKind::AddColumn(table, column) => formatter
                .debug_tuple("AddColumn")
                .field(table)
                .field(column)
                .finish(),
            StepKind::AddIndex(table, columns, replacing) => formatter
                .debug_tuple("AddIndex")
                .field(table)
                .field(columns)
                .field(replacing)
                .finish(),
            StepKind::AddUnique(table, name, replacing) => formatter
                .debug_tuple("AddUnique")
                .field(table)
                .field(name)
                .field(replacing)
                .finish(),
            StepKind::DropIndex(table, columns) => formatter
                .debug_tuple("DropIndex")
                .field(table)
                .field(columns)
                .finish(),
            StepKind::AddDeclared {
                table,
                which,
                replacing,
            } => formatter
                .debug_struct("AddDeclared")
                .field("table", table)
                .field("which", which)
                .field("replacing", replacing)
                .finish(),
            StepKind::Copy {
                from,
                into,
                dropping,
                ..
            } => formatter
                .debug_struct("Copy")
                .field("from", &from.name)
                .field("into", into)
                .field("dropping", dropping)
                .finish_non_exhaustive(),
            StepKind::Refused(reason) => formatter.debug_tuple("Refused").field(reason).finish(),
        }
    }
}

impl Step {
    /// Makes the table `table` as the schema declares it, with its indexes.
    pub fn add_table(table: &str) -> Self {
        Self(StepKind::AddTable(table.to_owned()))
    }

    /// Adds the column `column` to the table `table`, as the schema declares it. The rows already
    /// there take the field's default, or stay empty when the column may be; a column that may
    /// not be empty and has no default is refused when the schema is built.
    pub fn add_column(table: &str, column: &str) -> Self {
        Self(StepKind::AddColumn(table.to_owned(), column.to_owned()))
    }

    /// Makes the index on `columns` of the table `table`, which the schema declares.
    pub fn add_index(table: &str, columns: &[&str]) -> Self {
        Self(StepKind::AddIndex(
            table.to_owned(),
            columns.iter().map(|&column| column.to_owned()).collect(),
            Vec::new(),
        ))
    }

    /// Drops the index on `columns` of the table `table` that an earlier version declared, by
    /// the name this crate gave it (`coqui_ix_` and a hash); nothing happens when the database
    /// holds none. Refused when the schema is built (`Usage`) while the table still declares an
    /// index on those columns.
    pub fn drop_index(table: &str, columns: &[&str]) -> Self {
        Self(StepKind::DropIndex(
            table.to_owned(),
            columns.iter().map(|&column| column.to_owned()).collect(),
        ))
    }

    /// Makes the unique constraint `name` that the table `table` declares
    /// ([`Table::unique`]). A constraint of the same columns the table holds under another name
    /// is taken and renamed instead. Refused with `InvalidData`, naming the table and the
    /// constraint and never a value, when rows already collide; the upgrade then changes
    /// nothing.
    pub fn add_unique(table: &str, name: &str) -> Self {
        Self(StepKind::AddUnique(
            table.to_owned(),
            name.to_owned(),
            Vec::new(),
        ))
    }

    /// Makes the text index on `column` that the table `table` declares
    /// ([`Table::text_index`]), filled from the rows there. On PostgreSQL an index of the table
    /// identical to it under another name (as PostgreSQL writes the two, past their names) is
    /// taken and renamed instead, with no build; on SQLite the FTS5 table, any mapping table and
    /// the triggers are made. [`replacing`](Self::replacing) names what it takes the place of.
    pub fn add_text_index(table: &str, column: &str) -> Self {
        Self::declared(table, Which::Text(column.to_owned()))
    }

    /// Makes the bounds index the table `table` declares ([`Table::bounds_index`]), as
    /// [`add_text_index`](Self::add_text_index) makes a text index.
    pub fn add_bounds_index(table: &str) -> Self {
        Self::declared(table, Which::Bounds)
    }

    /// Makes the hash index on `column` that the table `table` declares
    /// ([`Table::hash_index`]), as [`add_text_index`](Self::add_text_index) makes a text index.
    pub fn add_hash_index(table: &str, column: &str) -> Self {
        Self::declared(table, Which::Hash(column.to_owned()))
    }

    fn declared(table: &str, which: Which) -> Self {
        Self(StepKind::AddDeclared {
            table: table.to_owned(),
            which,
            replacing: Vec::new(),
        })
    }

    /// Lets an `add_index`, `add_unique`, `add_text_index`, `add_bounds_index` or
    /// `add_hash_index` step drop what the declared index takes the place of, named as the database names it: an index, a table (an
    /// FTS5 or R*Tree table goes with its shadow tables), a view, a trigger, or a column of the
    /// step's table (a generated one), each kept by hand or by
    /// [`objects`](RecordSchemaBuilder::objects), whose digest of it is forgotten. An index
    /// PostgreSQL takes as the declared one is kept, renamed; every other name is dropped
    /// before the declared index is built, columns last, and a name the database lacks is
    /// ignored. A table a record schema owns is refused (`Usage`) when the step runs. Refused
    /// when the schema is built (`Usage`): a name starting with `coqui_db_`, one of a table or a
    /// unique constraint the schema declares, and this given to any other step.
    ///
    /// The step runs in the migration's transaction, so on PostgreSQL the table is under ACCESS
    /// EXCLUSIVE (a dropped column, the build) until it commits: readers and writers of the table
    /// wait out the build of its rows.
    pub fn replacing(self, names: &[&str]) -> Self {
        match self.0 {
            StepKind::AddDeclared {
                table,
                which,
                mut replacing,
            } => {
                replacing.extend(names.iter().map(|&name| name.to_owned()));
                Self(StepKind::AddDeclared {
                    table,
                    which,
                    replacing,
                })
            }
            StepKind::AddIndex(table, columns, mut replacing) => {
                replacing.extend(names.iter().map(|&name| name.to_owned()));
                Self(StepKind::AddIndex(table, columns, replacing))
            }
            StepKind::AddUnique(table, name, mut replacing) => {
                replacing.extend(names.iter().map(|&name| name.to_owned()));
                Self(StepKind::AddUnique(table, name, replacing))
            }
            StepKind::Refused(reason) => Self(StepKind::Refused(reason)),
            other => Self(StepKind::Refused(format!(
                "replacing is given to the step {:?}, which makes no index",
                Self(other)
            ))),
        }
    }

    /// Moves every row of the table `from` declares, as it was, into the table `into` as the
    /// schema declares it, through `convert`, then drops the old table. `from` may have the
    /// name of `into` (a table whose columns change) or another (a table renamed).
    ///
    /// `convert` takes each old record as a map of its fields and returns the new one; the key
    /// columns outside the record go across as they were, and `into`'s key must name the same
    /// columns as `from`'s. When either table's key is assigned and both are one whole number,
    /// the key goes across by position instead, in the record or beside it on either side: into
    /// the column beside the new record, or into its field when the converted record leaves the
    /// field out or 0 (another value is `InvalidData`: a copy keeps the key); a key moving out
    /// of the record leaves the field for `convert` to remove. A record `convert` refuses, or one
    /// `into` cannot hold, refuses the whole upgrade with `InvalidData` naming the table and the
    /// field, and the store is left as it was, every row kept.
    ///
    /// `convert` may run more than once over every row: a migration the database fails as
    /// `Contended` (a deadlock with a writer) runs again from the start, up to 4 runs. It must
    /// have no side effects; only the record it returns counts.
    ///
    /// The old table is dropped with everything it holds beyond its columns, and `into` is made
    /// with what it declares. What `from` declares goes with it, found under the name the store
    /// gives it (never read from the database): every index, unique index, text, bounds and
    /// hash index, and a unique ([`Table::unique`]) held under its name on its columns, so a
    /// copy that changes a table's indexes needs no [`dropping`](Self::dropping). A UNIQUE
    /// constraint or unique index of the old table is also carried when `into` declares a unique
    /// of the same columns, made on the new table (`InvalidData` when converted rows collide),
    /// and an index the schema's [`objects`](RecordSchemaBuilder::objects) declare is made
    /// again; the views over it are dropped first and those the objects declare made again.
    /// Anything else, made outside the store (an index, UNIQUE constraint, generated column or
    /// view), refuses the upgrade with `Usage` naming each, unless `dropping` names it.
    pub fn copy<T>(
        from: &Table<T>,
        into: &str,
        convert: impl Fn(guatiao::Value) -> core::result::Result<guatiao::Value, MapError>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        let refused = from.checked().err().map(|error| error.to_string());
        Self(StepKind::Copy {
            from: from.def.clone(),
            refused,
            into: into.to_owned(),
            convert: Arc::new(convert),
            dropping: Vec::new(),
        })
    }

    /// Lets a [`copy`](Self::copy) drop the indexes, UNIQUE constraints and generated columns of
    /// the old table, and the views over it, named in `names`, as the database names them: what
    /// was made outside the store, since what the old table's declaration makes goes without
    /// being named. A name the table lacks is ignored. Given to any other step, the schema is
    /// refused when built.
    pub fn dropping(self, names: &[&str]) -> Self {
        match self.0 {
            StepKind::Copy {
                from,
                refused,
                into,
                convert,
                mut dropping,
            } => {
                dropping.extend(names.iter().map(|&name| name.to_owned()));
                Self(StepKind::Copy {
                    from,
                    refused,
                    into,
                    convert,
                    dropping,
                })
            }
            StepKind::Refused(reason) => Self(StepKind::Refused(reason)),
            other => Self(StepKind::Refused(format!(
                "dropping is given to the step {:?}, which is not a copy",
                Self(other)
            ))),
        }
    }

    /// Whether the step names things of the database to drop, whoever made them.
    pub(crate) fn drops_by_name(&self) -> bool {
        match &self.0 {
            StepKind::AddIndex(_, _, names)
            | StepKind::AddUnique(_, _, names)
            | StepKind::AddDeclared {
                replacing: names, ..
            }
            | StepKind::Copy {
                dropping: names, ..
            } => !names.is_empty(),
            StepKind::AddTable(_)
            | StepKind::AddColumn(..)
            | StepKind::DropIndex(..)
            | StepKind::Refused(_) => false,
        }
    }

    /// The table the step changes.
    pub(crate) fn table(&self) -> &str {
        match &self.0 {
            StepKind::AddTable(table)
            | StepKind::AddColumn(table, _)
            | StepKind::AddIndex(table, ..)
            | StepKind::AddUnique(table, ..)
            | StepKind::DropIndex(table, _)
            | StepKind::AddDeclared { table, .. } => table,
            StepKind::Copy { into, .. } => into,
            StepKind::Refused(_) => "",
        }
    }
}

/// The tables of a store, its name and version, and the steps from older versions.
///
/// One database holds the tables of several schemas, each with a name of its own: each schema's
/// version is kept under its name and moves on by its own steps, and a table belongs to the
/// schema that made or adopted it.
#[derive(Debug, Clone)]
pub struct RecordSchema {
    pub(crate) name: String,
    pub(crate) version: i64,
    pub(crate) tables: Vec<Def>,
    /// In the order they run: by version, then in the order given.
    pub(crate) steps: Vec<(i64, Step)>,
    /// The version a database this schema has never opened is at when it holds any of these
    /// tables.
    pub(crate) existing: Option<(i64, Vec<String>)>,
    pub(crate) objects: Objects,
    /// Whether every record write to its tables needs a `hold` of the table first.
    pub(crate) require_hold: bool,
    /// The oldest version a store may be kept at and still be brought up.
    pub(crate) oldest: Option<i64>,
}

/// The indexes and views a schema declares in SQL beside its tables, each dialect's own.
#[derive(Debug, Clone, Default)]
pub(crate) struct Objects {
    sqlite: Vec<Statement>,
    postgres: Vec<Statement>,
}

impl Objects {
    /// The statements `dialect` runs, in the order declared.
    pub(crate) fn of(&self, dialect: Dialect) -> &[Statement] {
        match dialect {
            Dialect::Postgres => &self.postgres,
            _ => &self.sqlite,
        }
    }
}

/// Builds a [`RecordSchema`].
#[derive(Debug, Clone)]
#[must_use]
pub struct RecordSchemaBuilder {
    name: String,
    version: i64,
    tables: Vec<core::result::Result<Def, String>>,
    steps: Vec<(i64, Step)>,
    existing: Option<(i64, Vec<String>)>,
    objects: Vec<Text>,
    require_hold: bool,
    oldest: Option<i64>,
}

impl RecordSchema {
    /// A builder for the schema `name` at `version`. The name keeps the schema's version apart
    /// from other schemas' in one database, so it never changes once a store holds it.
    pub fn builder(name: &str, version: i64) -> RecordSchemaBuilder {
        RecordSchemaBuilder {
            name: name.to_owned(),
            version,
            tables: Vec::new(),
            steps: Vec::new(),
            existing: None,
            objects: Vec::new(),
            require_hold: false,
            oldest: None,
        }
    }

    /// The name the schema's version is kept under.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The version a store is brought to.
    #[must_use]
    pub fn version(&self) -> i64 {
        self.version
    }

    /// The tables' names, in the order they were given.
    pub fn tables(&self) -> impl Iterator<Item = &str> {
        self.tables.iter().map(|def| def.name.as_str())
    }

    pub(crate) fn def(&self, name: &str) -> Option<&Def> {
        self.tables.iter().find(|def| def.name == name)
    }
}

impl RecordSchemaBuilder {
    /// A table the store holds, as it is at this version.
    pub fn table<T>(mut self, table: &Table<T>) -> Self {
        self.tables
            .push(table.checked().cloned().map_err(|error| error.to_string()));
        self
    }

    /// What brings a store of an older version to `version`: the steps of a version run in the
    /// order given, after those of every older version, on a store whose version is below it. A
    /// new store is made as the tables are declared and runs no step.
    pub fn step(mut self, version: i64, step: Step) -> Self {
        self.steps.push((version, step));
        self
    }

    /// Where a database starts that this schema has never opened but that already holds tables
    /// made without this crate: when it holds any of `tables`, it is taken to be at `version`
    /// (0 to the schema's version), and the steps above `version` run. Each declared table it
    /// holds is adopted: given the revision column this crate keeps (its rows at revision 0),
    /// then checked like any other. A database that holds none of `tables` is new.
    pub fn existing(mut self, version: i64, tables: &[&str]) -> Self {
        self.existing = Some((
            version,
            tables.iter().map(|&table| table.to_owned()).collect(),
        ));
        self
    }

    /// Every record write to this schema's tables needs a [`hold`](super::RecordTx::hold) of
    /// that table earlier in the transaction: one without is `Usage` naming the table and the
    /// tables held, before anything is sent. The record writes are `insert`, `insert_at`,
    /// `insert_assigned`, `put`, `put_at`, `update_if`, `delete`, `delete_where`, `delete_all`,
    /// `update_where`, `increment` and `take`; [`RecordTx::sql`](super::RecordTx::sql) is never
    /// one. It is the program's write model, so it belongs to the code that declares the tables:
    /// a schema [`attach`](super::Store::attach)ed without it keeps first-write order, and a
    /// transaction writing tables of both holds them all, before its first read.
    pub fn require_hold(mut self) -> Self {
        self.require_hold = true;
        self
    }

    /// The oldest version this schema brings a store up from: a store kept below `version` is
    /// refused when opened (`Unsupported`, naming `version` and the version kept), before any
    /// step runs, so a build that dropped the steps of old versions says so rather than failing
    /// half-way. A database the schema has never opened is made at the schema's version and
    /// never refused; one [`existing`](Self::existing) adopts at a version below `version` is.
    pub fn oldest(mut self, version: i64) -> Self {
        self.oldest = Some(version);
        self
    }

    /// Indexes and views in SQL beside the tables, which the store makes where missing each time
    /// it opens, after the tables are brought up to date: an index a [`Table`] cannot declare (of
    /// an expression, or of a kind one store has, such as PostgreSQL's GIN), or a view over the
    /// records.
    ///
    /// `text` holds `CREATE INDEX IF NOT EXISTS`, `CREATE UNIQUE INDEX IF NOT EXISTS`, `CREATE
    /// VIEW IF NOT EXISTS` (SQLite) or `CREATE OR REPLACE VIEW` (PostgreSQL) statements,
    /// separated by `;`, each dialect's own or shared ([`Text`]); a dialect with no text has none
    /// of them, and a view form the dialect lacks is `Usage` at `build`. An object is made when
    /// the database has nothing of its name, and the store keeps a digest of its statement
    /// (spacing aside): an open that moves the schema's version makes a changed one again (a
    /// changed view, and every declared view after it, dropped and made again), and a changed one
    /// at the version that made it is `SchemaLacking`, as is a name the database holds that the
    /// schema did not make. A [`copy`](Step::copy) drops the declared views over the tables it
    /// remakes, and the declared indexes go with the old table; the store makes them again once
    /// the steps are done.
    ///
    /// Deprecated: [`Table::text_index`], [`Table::bounds_index`] and [`Table::hash_index`]
    /// declare the indexes this was for, kept by the store on every database with no SQL, and
    /// a step's [`replacing`](Step::replacing) takes over or drops one made here.
    ///
    /// ```compile_fail
    /// #![deny(deprecated)]
    /// let _ = coqui_db::records::RecordSchema::builder("s", 1).objects(coqui_db::Text::new());
    /// ```
    #[deprecated(
        note = "declare Table::text_index, bounds_index or hash_index, and take an object over \
                with Step::replacing"
    )]
    pub fn objects(mut self, text: Text) -> Self {
        self.objects.push(text);
        self
    }

    /// The schema.
    ///
    /// # Errors
    ///
    /// `Usage` for an empty name, a table refused while it was declared or declared twice, a
    /// unique constraint's name given twice or as a table's, a
    /// step outside `1..=version` or naming a table, column or index the schema does not
    /// declare, a column added that may not be empty and has no default, a copy whose `into`
    /// keys on other columns than its `from`, an [`existing`](Self::existing) version
    /// outside `0..=version` or with no table, an [`oldest`](Self::oldest) version outside
    /// `1..=version`, and [`objects`](Self::objects) holding another
    /// statement than an index or a view, or naming one twice or by a table's name.
    pub fn build(self) -> Result<RecordSchema> {
        if self.name.is_empty() {
            return Err(Error::usage("a record schema's name is not empty"));
        }
        if let Some(oldest) = self.oldest
            && (oldest < 1 || oldest > self.version)
        {
            return Err(Error::usage(format!(
                "the oldest version a store is brought up from is in 1..={}, not {oldest}",
                self.version
            )));
        }
        if let Some((version, tables)) = &self.existing
            && (*version < 0 || *version > self.version || tables.is_empty())
        {
            return Err(Error::usage(format!(
                "an existing database starts at a version in 0..={} and is known by at least \
                 one table",
                self.version
            )));
        }
        let mut tables: Vec<Def> = Vec::with_capacity(self.tables.len());
        for table in self.tables {
            let def = table.map_err(Error::usage)?;
            if tables
                .iter()
                .any(|other| other.name.eq_ignore_ascii_case(&def.name))
            {
                return Err(Error::usage(format!("table {} is given twice", def.name)));
            }
            tables.push(def);
        }
        let mut uniques: Vec<&str> = Vec::new();
        for unique in tables.iter().flat_map(|def| &def.uniques) {
            let taken = uniques
                .iter()
                .any(|other| other.eq_ignore_ascii_case(&unique.name))
                || tables
                    .iter()
                    .any(|def| def.name.eq_ignore_ascii_case(&unique.name));
            if taken {
                return Err(Error::usage(format!(
                    "unique constraint {} is named twice in the schema, or as a table: the \
                     database keeps one name for one thing",
                    unique.name
                )));
            }
            uniques.push(&unique.name);
        }
        let objects = Objects {
            sqlite: objects_of(&self.objects, Dialect::Sqlite, &tables)?,
            postgres: objects_of(&self.objects, Dialect::Postgres, &tables)?,
        };
        let schema = RecordSchema {
            name: self.name,
            version: self.version,
            tables,
            steps: Vec::new(),
            existing: self.existing,
            objects,
            require_hold: self.require_hold,
            oldest: self.oldest,
        };
        let mut steps = self.steps;
        for (version, step) in &steps {
            if *version < 1 || *version > self.version {
                return Err(Error::usage(format!(
                    "a step of version {version} is outside 1..={}",
                    self.version
                )));
            }
            check_step(&schema, step)?;
        }
        steps.sort_by_key(|(version, _)| *version);
        Ok(RecordSchema { steps, ..schema })
    }
}

/// The statements `dialect` runs of every text in `texts`, each an index or a view of a name
/// of its own.
fn objects_of(texts: &[Text], dialect: Dialect, tables: &[Def]) -> Result<Vec<Statement>> {
    let mut statements: Vec<Statement> = Vec::new();
    for text in texts {
        let Some(text) = text.for_dialect(dialect) else {
            continue;
        };
        for statement in parse::objects(text).map_err(|error| {
            Error::usage(format!("a record schema's objects for {dialect}: {error}"))
        })? {
            let words: Vec<String> = statement
                .text
                .split_whitespace()
                .take(4)
                .map(str::to_ascii_uppercase)
                .collect();
            let head: Vec<&str> = words.iter().map(String::as_str).collect();
            let lacking = match (dialect, head.as_slice()) {
                (Dialect::Sqlite, ["CREATE", "OR", "REPLACE", ..]) => Some(
                    "SQLite has no CREATE OR REPLACE VIEW: its text writes CREATE VIEW IF NOT EXISTS",
                ),
                (Dialect::Postgres, ["CREATE", "VIEW", "IF", "NOT"]) => Some(
                    "PostgreSQL has no CREATE VIEW IF NOT EXISTS: its text writes CREATE OR REPLACE VIEW",
                ),
                _ => None,
            };
            if let Some(lacking) = lacking {
                return Err(Error::usage(format!(
                    "a record schema's object {}: {lacking}",
                    statement.creates
                )));
            }
            if statement.made == Made::Table {
                return Err(Error::usage(format!(
                    "a record schema's objects are indexes and views, and {} is a table: a table                      is declared with Table",
                    statement.creates
                )));
            }
            let taken = statements
                .iter()
                .any(|other| other.creates == statement.creates)
                || tables.iter().any(|def| {
                    def.name.eq_ignore_ascii_case(&statement.creates)
                        || def
                            .uniques
                            .iter()
                            .any(|unique| unique.name.eq_ignore_ascii_case(&statement.creates))
                });
            if taken {
                return Err(Error::usage(format!(
                    "a record schema's objects name {} twice, or as a table",
                    statement.creates
                )));
            }
            statements.push(statement);
        }
    }
    Ok(statements)
}

/// Refuses a name a step replaces that the schema or this crate made.
fn check_replacing(schema: &RecordSchema, replacing: &[String]) -> Result<()> {
    for replaced in replacing {
        let declared = schema.tables.iter().any(|def| {
            def.name.eq_ignore_ascii_case(replaced)
                || def
                    .uniques
                    .iter()
                    .any(|unique| unique.name.eq_ignore_ascii_case(replaced))
        });
        if declared || replaced.to_ascii_lowercase().starts_with(RESERVED) {
            return Err(Error::usage(format!(
                "a step replaces {replaced}, which is the schema's own: a step replaces \
                 what was made without it"
            )));
        }
    }
    Ok(())
}

fn check_step(schema: &RecordSchema, step: &Step) -> Result<()> {
    if let StepKind::Refused(reason) = &step.0 {
        return Err(Error::usage(reason.clone()));
    }
    let name = step.table();
    let def = schema.def(name).ok_or_else(|| {
        Error::usage(format!(
            "a step names table {name}, which the schema does not declare"
        ))
    })?;
    match &step.0 {
        StepKind::AddTable(_) | StepKind::Refused(_) => Ok(()),
        StepKind::AddColumn(_, column) => {
            let Some(index) = def.position(column) else {
                return Err(Error::usage(format!(
                    "a step adds column {column}, which table {name} does not declare"
                )));
            };
            let column = &def.columns[index];
            if def.is_key(index) {
                return Err(Error::usage(format!(
                    "a step adds key column {} to table {name}: a key changes by a copy",
                    column.name()
                )));
            }
            // A row that lacks the flattened field must keep the columns that tell it so empty.
            if def.in_optional_group(index) && !column.optional {
                return Err(Error::usage(format!(
                    "a step adds column {} to table {name} inside a flattened field that may be \
                     left out: a copy adds it",
                    column.name()
                )));
            }
            if !column.is_nullable() && column.default().is_none() {
                return Err(Error::usage(format!(
                    "a step adds column {} to table {name}, which may not be empty and has no \
                     default for the rows already there",
                    column.name()
                )));
            }
            Ok(())
        }
        StepKind::DropIndex(_, columns) => {
            if def
                .indexes
                .iter()
                .any(|index| &index.columns == columns && index.only.is_none())
            {
                Err(Error::usage(format!(
                    "a step drops the index on {} that table {name} still declares",
                    columns.join(", ")
                )))
            } else {
                Ok(())
            }
        }
        StepKind::AddIndex(_, columns, replacing) => {
            if def.indexes.iter().any(|index| &index.columns == columns) {
                check_replacing(schema, replacing)
            } else {
                Err(Error::usage(format!(
                    "a step adds an index on {} that table {name} does not declare",
                    columns.join(", ")
                )))
            }
        }
        StepKind::AddUnique(_, unique, replacing) => {
            if def.unique(unique).is_some() {
                check_replacing(schema, replacing)
            } else {
                Err(Error::usage(format!(
                    "a step adds unique constraint {unique}, which table {name} does not declare"
                )))
            }
        }
        StepKind::AddDeclared {
            which, replacing, ..
        } => {
            if which.of(def).is_none() {
                let what = match which {
                    Which::Text(column) => format!("a text index on {column}"),
                    Which::Bounds => "a bounds index".to_owned(),
                    Which::Hash(column) => format!("a hash index on {column}"),
                };
                return Err(Error::usage(format!(
                    "a step adds {what}, which table {name} does not declare"
                )));
            }
            check_replacing(schema, replacing)
        }
        StepKind::Copy { from, refused, .. } => {
            if let Some(refused) = refused {
                return Err(Error::usage(refused.clone()));
            }
            if def.kept_key_from(from).is_some() {
                return Ok(());
            }
            let keys = |def: &Def| -> Vec<(String, ColumnKind, bool)> {
                def.key
                    .iter()
                    .map(|index| {
                        let column = &def.columns[*index];
                        (column.name().to_owned(), column.kind(), column.is_field())
                    })
                    .collect()
            };
            let outside = |def: &Def| -> Vec<(String, ColumnKind, bool)> {
                keys(def).into_iter().filter(|key| !key.2).collect()
            };
            if outside(from) != outside(def) {
                return Err(Error::usage(format!(
                    "a copy from table {} into table {name} needs the same key columns outside \
                     the record in both",
                    from.name
                )));
            }
            Ok(())
        }
    }
}
