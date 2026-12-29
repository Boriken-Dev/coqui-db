// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Runs a record operation's plan in a transaction: the counters taken in its steps, its
//! statements' parameters filled from the clock and the revisions, and a unique constraint's
//! refusal undone so the transaction goes on.

use super::plan::{Answer, Counter, Plan, PlanStep, Statement, TxState, no_counter};
use super::render;
use super::schema::RecordSchema;
use super::sql::Sql;
use super::table::Def;
use crate::dialect::Dialect;
use crate::error::{Error, ErrorKind, Result};
use crate::transaction::{Scanned, Transaction};
use crate::value::{Row, Value};

/// A transaction that notes a statement the database failed for contention.
pub(crate) struct Watched<'a> {
    pub(crate) sql: &'a mut (dyn Sql + 'a),
    pub(crate) contended: bool,
}

impl Watched<'_> {
    pub(crate) fn note<V>(&mut self, result: Result<V>) -> Result<V> {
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
    fn scan(
        &mut self,
        sql: &str,
        params: &[Value],
        visit: &mut dyn FnMut(&dyn Scanned) -> Result<()>,
    ) -> Result<Result<()>> {
        let result = self.sql.scan(sql, params, visit);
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
    fn batch(&mut self, sql: &str) -> Result<()> {
        let result = self.sql.batch(sql);
        self.note(result)
    }
    fn clean(&self) -> bool {
        self.sql.clean()
    }
    fn undone(&mut self, clean: bool) {
        self.sql.undone(clean);
    }
}

/// The savepoint a write to a table with a unique constraint runs under on PostgreSQL.
const SAVEPOINT: &str = "coqui_db_w";

/// Runs plans in one transaction, keeping what it holds.
pub(crate) struct Exec<'a> {
    pub(crate) sql: Watched<'a>,
    pub(crate) state: TxState<'a>,
    pub(crate) schemas: &'a [RecordSchema],
}

impl<'a> Exec<'a> {
    pub(crate) fn new(sql: &'a mut (dyn Sql + 'a), schemas: &'a [RecordSchema]) -> Self {
        Self {
            sql: Watched {
                sql,
                contended: false,
            },
            state: TxState::new(schemas),
            schemas,
        }
    }

    pub(crate) fn dialect(&self) -> Dialect {
        self.sql.dialect()
    }

    /// Runs `plan` for `def`, and answers its last statement's rows and count. In a guarded plan
    /// (of a table with a unique constraint), a statement the key or a declared unique refuses
    /// is undone alone, under a savepoint on PostgreSQL, so the transaction goes on; the failure
    /// is `Conflict` naming the constraint as `def` declares it.
    pub(crate) fn run(&mut self, def: &Def, plan: &Plan) -> Result<Answer> {
        let savepoint = plan.guarded && self.dialect() == Dialect::Postgres;
        let clean = self.sql.clean();
        let held = self.state.counters();
        if savepoint {
            self.sql.batch(&format!("SAVEPOINT {SAVEPOINT}"))?;
        }
        match self.steps(&plan.steps) {
            Ok(answer) => {
                if savepoint {
                    self.sql.batch(&format!("RELEASE SAVEPOINT {SAVEPOINT}"))?;
                }
                Ok(answer)
            }
            Err(error) if plan.guarded => match named(def, &error) {
                Some(conflict) => {
                    if savepoint {
                        self.sql.batch(&format!(
                            "ROLLBACK TO SAVEPOINT {SAVEPOINT}; RELEASE SAVEPOINT {SAVEPOINT}"
                        ))?;
                        // What the savepoint took is given back with it.
                        self.state.restore(held);
                    }
                    // SQLite undoes the failed statement alone.
                    self.sql.undone(clean);
                    Err(conflict)
                }
                None => Err(error),
            },
            Err(error) => Err(error),
        }
    }

    /// Runs `steps` with no savepoint: a plan of several tables, such as a hold.
    pub(crate) fn unguarded(&mut self, steps: &[PlanStep]) -> Result<Answer> {
        self.steps(steps)
    }

    fn steps(&mut self, steps: &[PlanStep]) -> Result<Answer> {
        let dialect = self.dialect();
        let mut answer = Answer::default();
        for step in steps {
            match step {
                PlanStep::Hold(tables) => {
                    let rows = self.query(&render::hold(tables, dialect))?;
                    let found = rows
                        .iter()
                        .map(|row| Ok((row.text(0)?, row.int(1)?, row.opt_int(2)?)))
                        .collect::<Result<Vec<_>>>()?;
                    self.state.held(tables, &found)?;
                }
                PlanStep::Lock(table) => {
                    if self.state.counter(table).is_none() {
                        let (revision, version) =
                            self.counter_row(&render::lock(table, dialect), table)?;
                        self.state.locked(table, revision, version)?;
                    }
                }
                PlanStep::Bump(table) => self.bump(table)?,
                PlanStep::BumpIfChanged(table) => {
                    if answer.changed > 0 {
                        self.bump(table)?;
                    }
                }
                PlanStep::Run(statement) => answer = self.statement(statement)?,
            }
        }
        Ok(answer)
    }

    fn bump(&mut self, table: &str) -> Result<()> {
        if !matches!(self.state.counter(table), Some(Counter::Moved(_))) {
            let (revision, version) =
                self.counter_row(&render::bump(table, self.dialect()), table)?;
            self.state.moved(table, revision, version)?;
        }
        Ok(())
    }

    /// A counter statement's answer: the counter, and its owning schema's stored version.
    fn counter_row(&mut self, statement: &Statement, table: &str) -> Result<(i64, i64)> {
        let rows = self.query(statement)?;
        let row = rows.first().ok_or_else(|| no_counter(table))?;
        let version = row.opt_int(1)?.ok_or_else(|| {
            Error::new(
                ErrorKind::SchemaLacking,
                format!("the record schema owning table {table} has no version kept"),
            )
        })?;
        Ok((row.int(0)?, version))
    }

    fn query(&mut self, statement: &Statement) -> Result<Vec<Row>> {
        Ok(self.statement(statement)?.rows)
    }

    /// The values of `statement`'s parameters.
    fn values(&mut self, statement: &Statement) -> Result<Vec<Value>> {
        let Self { sql, state, .. } = self;
        let mut now = || sql.now();
        statement
            .params
            .iter()
            .map(|param| param.fill(&mut now, state))
            .collect()
    }

    /// Runs one query, its parameters filled, and gives `visit` each row as it is read; `visit`'s
    /// failure ends it.
    pub(crate) fn scan(
        &mut self,
        statement: &Statement,
        visit: &mut dyn FnMut(&dyn Scanned) -> Result<()>,
    ) -> Result<()> {
        let values = self.values(statement)?;
        self.sql.scan(&statement.sql, &values, visit)?
    }

    /// Runs one statement, its parameters filled.
    pub(crate) fn statement(&mut self, statement: &Statement) -> Result<Answer> {
        let values = self.values(statement)?;
        if statement.rows {
            let rows = self.sql.query(&statement.sql, &values)?;
            let changed = u64::try_from(rows.len()).unwrap_or(u64::MAX);
            Ok(Answer { rows, changed })
        } else {
            let changed = self.sql.execute(&statement.sql, &values)?;
            Ok(Answer {
                rows: Vec::new(),
                changed,
            })
        }
    }
}

/// A unique constraint's refusal as `def` declares the constraint (PostgreSQL names it, and
/// SQLite names its columns), or the key's; `None` for any other failure, a constraint `def`
/// does not declare included.
fn named(def: &Def, error: &Error) -> Option<Error> {
    if error.kind() != ErrorKind::Conflict {
        return None;
    }
    let reported = error.reported()?;
    let columns = |names: &[String]| -> Vec<String> {
        def.stored_columns(names)
            .iter()
            .map(|name| name.to_ascii_lowercase())
            .collect()
    };
    let declared = if reported.contains('.') {
        // SQLite: `t.a, t.b`.
        let found: Vec<String> = reported
            .split(", ")
            .map(|part| {
                part.rsplit_once('.')
                    .map_or(part, |(_, column)| column)
                    .to_ascii_lowercase()
            })
            .collect();
        let key: Vec<String> = def
            .key
            .iter()
            .map(|index| def.columns[*index].name().to_owned())
            .collect();
        if found == columns(&key) {
            return Some(key_conflict(def));
        }
        def.uniques
            .iter()
            .find(|unique| columns(&unique.columns) == found)
    } else if reported == format!("{}_pkey", def.name) {
        return Some(key_conflict(def));
    } else {
        def.uniques
            .iter()
            .find(|unique| unique.name.eq_ignore_ascii_case(reported))
    };
    declared.map(|unique| unique_conflict(def, &unique.name))
}

pub(crate) fn key_conflict(def: &Def) -> Error {
    Error::new(
        ErrorKind::Conflict,
        format!("table {} already holds a row of that key", def.name),
    )
}

pub(crate) fn unique_conflict(def: &Def, name: &str) -> Error {
    Error::new(
        ErrorKind::Conflict,
        format!(
            "table {}: another row holds the values of unique constraint {name}",
            def.name
        ),
    )
    .with_constraint(name)
}
