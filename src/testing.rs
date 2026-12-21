// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Test support for this crate and for crates built on it: a database of its own for one test,
//! on a PostgreSQL server or without one, and what a database holds, to compare.

#[cfg(feature = "records")]
mod layout;

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::database::Database;
use crate::dialect::Dialect;
use crate::error::{Error, ErrorKind, Result};
use crate::location::Location;
use crate::value::{Row, Value};

#[cfg(feature = "records")]
pub use layout::{ColumnLayout, IndexKind, IndexLayout, Layout, TableLayout, layout};

/// A schema made for one test and dropped, with everything in it, when this value is.
///
/// It lets a test open its database in a schema of its own, so its tables are not counted with
/// another test's.
#[derive(Debug)]
pub struct TestSchema {
    server: Location,
    name: String,
}

impl TestSchema {
    /// Makes a schema named for this run on the server at `server`, a PostgreSQL location whose
    /// user may create schemas.
    ///
    /// # Errors
    ///
    /// `InvalidLocation` when `server` is not a PostgreSQL location, and what connecting and
    /// creating a schema fail with.
    pub fn create(server: &str) -> Result<Self> {
        let server = Location::parse(server)?;
        let name = format!("coqui_db_test_{}", uuid::Uuid::new_v4().simple());
        admin(&server, &format!("CREATE SCHEMA {name}"))?;
        Ok(Self { server, name })
    }

    /// The schema's name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The server's location with this schema first on the search path: what a test opens its
    /// database at.
    #[must_use]
    pub fn location(&self) -> Location {
        let text = self.server.as_str();
        let separator = if text.contains('?') { '&' } else { '?' };
        Location::parse(&format!(
            "{text}{separator}options=-c%20search_path%3D{}",
            self.name
        ))
        .expect("a PostgreSQL location with one more parameter")
    }
}

impl Drop for TestSchema {
    fn drop(&mut self) {
        let _ = admin(
            &self.server,
            &format!("DROP SCHEMA IF EXISTS {} CASCADE", self.name),
        );
    }
}

/// Runs `sql` on a connection of its own at the PostgreSQL `location`, outside any database's
/// pool: what a test uses to end another connection or make a role.
///
/// # Errors
///
/// What connecting and running the statements fail with.
pub fn admin(location: &Location, sql: &str) -> Result<()> {
    let database = Database::builder(location.clone()).open()?;
    database.write(|tx| tx.batch(sql))
}

/// Where a [`Scratch`] keeps its database when no server is named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Alone<'a> {
    /// In memory ([`Location::memory`]): shared by the handles open on it at once, and gone
    /// when the last is dropped.
    Memory,
    /// A file of this name ([`Location::file`]), alone in a temporary folder made for it, so a
    /// test may drop its handles and open the database again.
    File(&'a str),
}

/// A database of its own for one test, on the PostgreSQL server an environment variable names
/// or, when it names none, in memory or in a temporary file, so one test runs on every
/// database the machine has. Dropping it removes the database: drop the handles opened on it
/// first (a file still open cannot be removed on every system).
#[derive(Debug)]
pub struct Scratch {
    location: Location,
    kept: Kept,
}

/// What a [`Scratch`] removes when dropped.
#[derive(Debug)]
enum Kept {
    Schema(
        #[expect(
            dead_code,
            reason = "held to be dropped with the scratch, which drops the schema"
        )]
        TestSchema,
    ),
    Folder(PathBuf),
    Memory,
}

impl Scratch {
    /// A schema of its own ([`TestSchema`]) on the server the environment variable `variable`
    /// names, when it is set and not empty; else the database `alone` says, made for this
    /// scratch.
    ///
    /// # Errors
    ///
    /// What [`TestSchema::create`] fails with on a server; `Usage` for an [`Alone::File`] whose
    /// name is not one plain file name (empty, `.`, `..`, or holding a path separator); `Other`
    /// when the temporary folder cannot be made.
    pub fn new(variable: &str, alone: Alone<'_>) -> Result<Self> {
        if let Some(server) = std::env::var(variable)
            .ok()
            .filter(|server| !server.is_empty())
        {
            let schema = TestSchema::create(&server)?;
            return Ok(Self {
                location: schema.location(),
                kept: Kept::Schema(schema),
            });
        }
        match alone {
            Alone::Memory => Ok(Self {
                location: Location::memory(),
                kept: Kept::Memory,
            }),
            Alone::File(name) => {
                let plain = !matches!(name, "" | "." | "..")
                    && !name.contains(['/', '\\'])
                    && Path::new(name).file_name() == Some(OsStr::new(name));
                if !plain {
                    return Err(Error::usage(format!(
                        "a scratch file is named by one plain file name, not {name:?}"
                    )));
                }
                let folder = std::env::temp_dir()
                    .join(format!("coqui_db_test_{}", uuid::Uuid::new_v4().simple()));
                std::fs::create_dir(&folder).map_err(|error| {
                    Error::new(
                        ErrorKind::Other,
                        format!("making the folder {}: {error}", folder.display()),
                    )
                })?;
                Ok(Self {
                    location: Location::file(&folder.join(name)),
                    kept: Kept::Folder(folder),
                })
            }
        }
    }

    /// Where the database is: what a test opens it at.
    #[must_use]
    pub fn location(&self) -> Location {
        self.location.clone()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // The schema drops itself; a database in memory went with its last handle.
        if let Kept::Folder(folder) = &self.kept {
            let _ = std::fs::remove_dir_all(folder);
        }
    }
}

/// The rows of `table` (in the database's current schema on PostgreSQL), each holding
/// `columns` in order, sorted by the table's primary key (by `columns` when it has none): what
/// a test compares after an upgrade.
///
/// A value comes as [`Row`] gives it: on PostgreSQL a column of a type with no [`Value`] form
/// (a `timestamptz`, a `numeric`) is read as its text, and a `real` as a double.
///
/// # Errors
///
/// `Usage` for no column, or a table or column the database lacks; what the database fails
/// with otherwise.
pub fn rows(db: &Database, table: &str, columns: &[&str]) -> Result<Vec<Row>> {
    if columns.is_empty() {
        return Err(Error::usage("rows reads at least one column"));
    }
    db.read(|tx| {
        let held = table_columns(tx, table)?;
        if held.is_empty() {
            return Err(Error::usage(format!("the database has no table {table}")));
        }
        let mut read = Vec::with_capacity(columns.len());
        for column in columns {
            let Some((_, kind)) = held.iter().find(|(name, _)| name == column) else {
                return Err(Error::usage(format!(
                    "table {table} has no column {column}"
                )));
            };
            read.push(match (tx.dialect(), kind.as_str()) {
                (Dialect::Postgres, "float4") => format!("{}::float8", quote(column)),
                (
                    Dialect::Postgres,
                    "int2" | "int4" | "int8" | "float8" | "bool" | "bytea" | "text" | "varchar",
                )
                | (Dialect::Sqlite | Dialect::Files, _) => quote(column),
                (Dialect::Postgres, _) => format!("{}::text", quote(column)),
            });
        }
        let key = key_columns(tx, table)?;
        let order: Vec<String> = if key.is_empty() {
            columns.iter().map(|column| quote(column)).collect()
        } else {
            key.iter().map(|column| quote(column)).collect()
        };
        tx.query(
            &format!(
                "SELECT {} FROM {} ORDER BY {}",
                read.join(", "),
                quote(table),
                order.join(", ")
            ),
            &[],
        )
    })
}

/// `name` as a quoted SQL name.
fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The columns of `table`, in the table's order, with the type the database names each by:
/// SQLite's declared type, PostgreSQL's type name.
fn table_columns(tx: &mut crate::Transaction<'_>, table: &str) -> Result<Vec<(String, String)>> {
    let sql = match tx.dialect() {
        Dialect::Postgres => {
            "SELECT a.attname::text, t.typname::text FROM pg_catalog.pg_attribute a \
             JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             JOIN pg_catalog.pg_type t ON t.oid = a.atttypid \
             WHERE n.nspname = current_schema() AND c.relname::text = $1 \
             AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum"
        }
        _ => "SELECT name, type FROM pragma_table_info($1) ORDER BY cid",
    };
    tx.query(sql, &[Value::from(table)])?
        .iter()
        .map(|row| Ok((row.text(0)?, row.text(1)?)))
        .collect()
}

/// The primary key columns of `table`, in key order; none when it has no primary key.
fn key_columns(tx: &mut crate::Transaction<'_>, table: &str) -> Result<Vec<String>> {
    let sql = match tx.dialect() {
        Dialect::Postgres => {
            "SELECT a.attname::text FROM pg_catalog.pg_index x \
             JOIN pg_catalog.pg_class c ON c.oid = x.indrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             CROSS JOIN LATERAL unnest(x.indkey::int2[]) WITH ORDINALITY AS k(number, place) \
             JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum = k.number \
             WHERE n.nspname = current_schema() AND c.relname::text = $1 AND x.indisprimary \
             ORDER BY k.place"
        }
        _ => "SELECT name FROM pragma_table_info($1) WHERE pk > 0 ORDER BY pk",
    };
    tx.query(sql, &[Value::from(table)])?
        .iter()
        .map(|row| row.text(0))
        .collect()
}
