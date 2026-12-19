// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A schema a database is brought up to date with, written once for both dialects.

#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod migrate;
pub(crate) mod parse;

use alloc::collections::BTreeSet;

use crate::dialect::Dialect;
use crate::error::{Error, ErrorKind, Result};
use parse::Statement;

/// SQL text with a form for each dialect: a dialect's own text if it has one, else the shared
/// text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Text {
    sqlite: Option<String>,
    postgres: Option<String>,
    shared: Option<String>,
}

impl Text {
    /// Text of no dialect yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The text SQLite runs, in place of the shared text.
    #[must_use]
    pub fn sqlite(mut self, text: impl Into<String>) -> Self {
        self.sqlite = Some(text.into());
        self
    }

    /// The text PostgreSQL runs, in place of the shared text.
    #[must_use]
    pub fn postgres(mut self, text: impl Into<String>) -> Self {
        self.postgres = Some(text.into());
        self
    }

    /// The text both dialects run unless one has its own.
    #[must_use]
    pub fn shared(mut self, text: impl Into<String>) -> Self {
        self.shared = Some(text.into());
        self
    }

    /// This text followed by `next`, dialect by dialect: what a dialect runs is its text of this
    /// followed by its text of `next`. A dialect either lacks stays without it.
    #[must_use]
    pub fn and(self, next: Text) -> Text {
        let join = |dialect| match (self.for_dialect(dialect), next.for_dialect(dialect)) {
            (Some(first), Some(second)) => Some(format!("{first}\n;\n{second}")),
            _ => None,
        };
        Text {
            sqlite: join(Dialect::Sqlite),
            postgres: join(Dialect::Postgres),
            shared: None,
        }
    }

    pub(crate) fn for_dialect(&self, dialect: Dialect) -> Option<&str> {
        match dialect {
            Dialect::Sqlite => self.sqlite.as_deref().or(self.shared.as_deref()),
            Dialect::Postgres => self.postgres.as_deref().or(self.shared.as_deref()),
            Dialect::Files => None,
        }
    }

    /// The text of each dialect, or a refusal naming `what` when one has none.
    fn both(&self, what: &str) -> Result<[&str; 2]> {
        let missing = |dialect: Dialect| {
            Error::usage(format!(
                "{what} has no text for {dialect}: give it its own or a shared one"
            ))
        };
        Ok([
            self.for_dialect(Dialect::Sqlite)
                .ok_or_else(|| missing(Dialect::Sqlite))?,
            self.for_dialect(Dialect::Postgres)
                .ok_or_else(|| missing(Dialect::Postgres))?,
        ])
    }
}

/// The index of a dialect in the pair each part of a schema keeps; `None` for one that runs no
/// SQL.
fn slot(dialect: Dialect) -> Option<usize> {
    match dialect {
        Dialect::Sqlite => Some(0),
        Dialect::Postgres => Some(1),
        Dialect::Files => None,
    }
}

#[derive(Debug, Clone)]
#[cfg_attr(
    not(any(feature = "sqlite", feature = "postgres")),
    allow(dead_code, reason = "only a database runs seeds and steps")
)]
struct Seed {
    inserts: [Vec<String>; 2],
    count_query: String,
    fewer_than: i64,
}

#[derive(Debug, Clone)]
#[cfg_attr(
    not(any(feature = "sqlite", feature = "postgres")),
    allow(dead_code, reason = "only a database runs seeds and steps")
)]
struct Step {
    version: i64,
    text: [String; 2],
}

/// What a database must hold, and how it is brought there.
///
/// Built once with [`Schema::builder`] and given to a database, which at open makes the tables,
/// indexes and views it lacks, fills what a seed says, runs the steps from the stored version
/// up, and refuses what it cannot make. Nothing runs when nothing is missing, so a role without
/// the right to create opens a database someone else keeps up to date.
#[derive(Debug, Clone)]
#[cfg_attr(
    not(any(feature = "sqlite", feature = "postgres")),
    allow(
        dead_code,
        reason = "only a database migrates with the lock key, label, seeds and steps"
    )
)]
pub struct Schema {
    version_table: String,
    version: i64,
    lock_key: i32,
    label: String,
    objects: [Vec<Statement>; 2],
    seeds: Vec<Seed>,
    steps: Vec<Step>,
}

/// Builds a [`Schema`].
#[derive(Debug, Clone)]
#[must_use]
pub struct SchemaBuilder {
    version_table: String,
    version: i64,
    lock_key: Option<i64>,
    label: String,
    objects: Text,
    seeds: Vec<(Text, String, i64)>,
    steps: Vec<(i64, Text)>,
}

impl Schema {
    /// A builder for a schema of `version`, whose stored version lives in `version_table`: a
    /// table with a `version` column, which the objects make, or this crate makes when they do
    /// not.
    pub fn builder(version_table: &str, version: i64) -> SchemaBuilder {
        SchemaBuilder {
            version_table: version_table.to_owned(),
            version,
            lock_key: None,
            label: "the schema".to_owned(),
            objects: Text::new(),
            seeds: Vec::new(),
            steps: Vec::new(),
        }
    }

    /// The version this schema writes.
    #[must_use]
    pub fn version(&self) -> i64 {
        self.version
    }

    /// The table the stored version lives in.
    #[must_use]
    pub fn version_table(&self) -> &str {
        &self.version_table
    }

    /// The statements that make this schema's tables, indexes and views for `dialect`, in
    /// order, with comments removed; none for [`Dialect::Files`], which runs no SQL.
    #[must_use]
    pub fn statements(&self, dialect: Dialect) -> Vec<&str> {
        slot(dialect).map_or_else(Vec::new, |slot| {
            self.objects[slot]
                .iter()
                .map(|statement| statement.text.as_str())
                .collect()
        })
    }

    /// Refuses a stored `found` version newer than this schema's, which a build that knows only
    /// this schema must not write records in.
    ///
    /// # Errors
    ///
    /// `SchemaNewer` when `found` is above [`version`](Self::version).
    pub fn check_version(&self, found: i64) -> Result<()> {
        if found > self.version {
            return Err(Error::new(
                ErrorKind::SchemaNewer,
                format!(
                    "the database schema is version {found}; this build knows versions up to {}",
                    self.version
                ),
            ));
        }
        Ok(())
    }
}

impl SchemaBuilder {
    /// The key the advisory lock that serializes openers of a PostgreSQL schema is taken on,
    /// together with the schema's name. It must fit in 32 bits. Default: derived from the
    /// version table's name.
    pub fn lock_key(mut self, key: i64) -> Self {
        self.lock_key = Some(key);
        self
    }

    /// Names the schema's source in a refusal, such as the path of its file.
    pub fn label(mut self, label: &str) -> Self {
        label.clone_into(&mut self.label);
        self
    }

    /// The tables, indexes and views, as repeatable statements: `CREATE TABLE`, `CREATE VIRTUAL
    /// TABLE`, `CREATE INDEX`, `CREATE UNIQUE INDEX` and `CREATE VIEW`, each with `IF NOT
    /// EXISTS`, and PostgreSQL's `CREATE OR REPLACE VIEW`.
    pub fn objects(mut self, text: Text) -> Self {
        self.objects = text;
        self
    }

    /// `INSERT` statements run after the tables are made, while `count_query` (a query of one
    /// integer) answers fewer than `fewer_than`.
    pub fn seed(mut self, inserts: Text, count_query: impl Into<String>, fewer_than: i64) -> Self {
        self.seeds.push((inserts, count_query.into(), fewer_than));
        self
    }

    /// What upgrades a database of an older version to `version`: run once, in order of
    /// version, on a database whose stored version is below it. A new database takes the
    /// latest shape from the objects and runs no step.
    pub fn step(mut self, version: i64, text: Text) -> Self {
        self.steps.push((version, text));
        self
    }

    /// The schema, with its text read for both dialects.
    ///
    /// # Errors
    ///
    /// `Usage` for a version table that is not an identifier, a lock key past 32 bits, a step
    /// outside `1..=version` or given twice, or text a dialect lacks; `InvalidData` for an object
    /// that could not run again or a seed that is not an `INSERT`.
    pub fn build(self) -> Result<Schema> {
        if !is_identifier(&self.version_table) {
            return Err(Error::usage(
                "a schema's version table must be an identifier",
            ));
        }
        let lock_key = match self.lock_key {
            Some(key) => i32::try_from(key)
                .map_err(|_| Error::usage("a schema's lock key must fit in 32 bits"))?,
            None => derived_key(&self.version_table),
        };
        let [sqlite, postgres] = self.objects.both("the objects of a schema")?;
        let mut objects = [parse::objects(sqlite)?, parse::objects(postgres)?];
        for statements in &mut objects {
            if !statements
                .iter()
                .any(|statement| statement.creates == self.version_table.to_ascii_lowercase())
            {
                let text = format!(
                    "CREATE TABLE IF NOT EXISTS {} (version BIGINT NOT NULL)",
                    self.version_table
                );
                statements.insert(0, parse::objects(&text)?.remove(0));
            }
        }
        let mut seeds = Vec::new();
        for (text, count_query, fewer_than) in self.seeds {
            let [sqlite, postgres] = text.both("a seed")?;
            seeds.push(Seed {
                inserts: [parse::inserts(sqlite)?, parse::inserts(postgres)?],
                count_query,
                fewer_than,
            });
        }
        let mut steps = Vec::new();
        let mut seen = BTreeSet::new();
        for (version, text) in self.steps {
            if version < 1 || version > self.version || !seen.insert(version) {
                return Err(Error::usage(format!(
                    "step {version} is outside 1..={} or given twice",
                    self.version
                )));
            }
            let [sqlite, postgres] = text.both("a step")?;
            steps.push(Step {
                version,
                text: [sqlite.to_owned(), postgres.to_owned()],
            });
        }
        steps.sort_by_key(|step| step.version);
        Ok(Schema {
            version_table: self.version_table,
            version: self.version,
            lock_key,
            label: self.label,
            objects,
            seeds,
            steps,
        })
    }
}

/// Whether `name` is `[A-Za-z_][A-Za-z0-9_]*`: safe to put in SQL as it is.
pub(crate) fn is_identifier(name: &str) -> bool {
    let mut characters = name.chars();
    characters
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && characters.all(|character| character.is_ascii_alphanumeric() || character == '_')
}

/// A key for a name, the same on every run: FNV-1a folded to 31 bits.
fn derived_key(name: &str) -> i32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in name.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    i32::try_from(hash & 0x7fff_ffff).unwrap_or(0)
}
