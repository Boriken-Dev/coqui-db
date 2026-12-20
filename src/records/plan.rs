// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! What a record operation sends, as values: statements with the parameters an executor fills,
//! the steps on the tables' counters around them, and the state that decides `hold`'s rules and
//! the schema check. Nothing here holds a database or a transaction, or does I/O.

#![cfg_attr(
    not(any(feature = "sqlite", feature = "postgres")),
    allow(dead_code, reason = "only a store runs a plan")
)]

use alloc::collections::{BTreeMap, BTreeSet};

use guatiao::Timestamp;

use super::instant;
use super::schema::RecordSchema;
use crate::error::{Error, ErrorKind, Result};
use crate::value::Value;

/// A value an executor computes when it runs a statement: a constant of an expression, over the
/// transaction's clock.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Const {
    /// The transaction's clock: the instant `RecordTx::now` answers.
    Now,
    At(Timestamp),
    Int(i64),
    Real(f64),
    Add(Box<Const>, Box<Const>),
    Sub(Box<Const>, Box<Const>),
}

/// A constant evaluated: an instant is nanoseconds since 1970, wide enough for any sum of two.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Evaluated {
    Int(i128),
    Real(f64),
    Instant(i128),
}

const NANOS: i128 = 1_000_000_000;

impl Const {
    /// The constant's value, `now` being the transaction's clock in nanoseconds since 1970.
    pub(crate) fn evaluate(&self, now: &mut dyn FnMut() -> Result<i64>) -> Result<Evaluated> {
        Ok(match self {
            Self::Now => Evaluated::Instant(i128::from(now()?)),
            Self::At(at) => Evaluated::Instant(nanos_of(*at)),
            Self::Int(value) => Evaluated::Int(i128::from(*value)),
            Self::Real(value) => Evaluated::Real(*value),
            Self::Add(left, right) | Self::Sub(left, right) => {
                let sign = if matches!(self, Self::Add(..)) { 1 } else { -1 };
                match (left.evaluate(now)?, right.evaluate(now)?) {
                    (Evaluated::Instant(at), Evaluated::Int(by)) => {
                        Evaluated::Instant(at + sign * by)
                    }
                    (Evaluated::Int(by), Evaluated::Instant(at)) if sign == 1 => {
                        Evaluated::Instant(at + by)
                    }
                    (Evaluated::Instant(left), Evaluated::Instant(right)) => {
                        Evaluated::Int(left - right)
                    }
                    (Evaluated::Int(left), Evaluated::Int(right)) => {
                        Evaluated::Int(left + sign * right)
                    }
                    (left, right) if sign == 1 => Evaluated::Real(real(left) + real(right)),
                    (left, right) => Evaluated::Real(real(left) - real(right)),
                }
            }
        })
    }
}

fn real(value: Evaluated) -> f64 {
    match value {
        Evaluated::Real(value) => value,
        Evaluated::Int(value) | Evaluated::Instant(value) => value as f64,
    }
}

/// `at` as nanoseconds since 1970.
pub(crate) fn nanos_of(at: Timestamp) -> i128 {
    i128::from(at.seconds()) * NANOS + i128::from(at.nanoseconds())
}

/// Which part of an evaluated constant a parameter carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Part {
    /// The value itself: an integer or a real number.
    Whole,
    /// An instant's whole seconds since 1970, floored.
    Seconds,
    /// The nanoseconds of an instant after its whole seconds.
    Nanoseconds,
    /// An instant's microseconds since 1970, floored: SQLite's `Timestamp`.
    MicrosFloor,
    /// An instant's microseconds since 1970, rounded up.
    MicrosCeil,
    /// The text PostgreSQL reads as an instant floored to its microsecond.
    PostgresFloor,
    /// The text PostgreSQL reads as an instant rounded up to its microsecond.
    PostgresCeil,
    /// An integer of nanoseconds as its whole seconds, floored.
    SplitSeconds,
    /// An integer of nanoseconds after its whole seconds, 0 to 999 999 999.
    SplitNanoseconds,
    /// An integer of nanoseconds as whole microseconds, floored.
    SplitMicros,
}

/// A parameter of a statement.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Param {
    Value(Value),
    /// A constant the executor evaluates against the transaction's clock.
    Const(Const, Part),
    /// The revision this transaction stamps the table's rows with.
    Revision(String),
}

impl Param {
    /// The parameter's value, filled from the transaction's clock and its revisions.
    pub(crate) fn fill(
        &self,
        now: &mut dyn FnMut() -> Result<i64>,
        state: &TxState<'_>,
    ) -> Result<Value> {
        match self {
            Self::Value(value) => Ok(value.clone()),
            Self::Revision(table) => state.stamp(table).map(Value::Int).ok_or_else(|| {
                Error::invalid_data(format!(
                    "table {table} is written before its counter is taken"
                ))
            }),
            Self::Const(constant, part) => filled(constant.evaluate(now)?, *part),
        }
    }
}

fn filled(value: Evaluated, part: Part) -> Result<Value> {
    let integer = |value: i128| {
        i64::try_from(value)
            .map(Value::Int)
            .map_err(|_| Error::usage("an expression's integer is past what 64 bits hold"))
    };
    let instant = |nanos: i128| {
        let seconds = i64::try_from(nanos.div_euclid(NANOS)).ok();
        let below = u32::try_from(nanos.rem_euclid(NANOS)).ok();
        seconds
            .zip(below)
            .and_then(|(seconds, below)| Timestamp::from_unix(seconds, below).ok())
            .ok_or_else(|| {
                Error::usage(format!(
                    "an expression's instant is outside the instants a record keeps, {}",
                    instant::INSTANTS
                ))
            })
    };
    match (value, part) {
        (Evaluated::Real(value), Part::Whole) => Ok(Value::Real(value)),
        (Evaluated::Int(value), Part::Whole) => integer(value),
        (Evaluated::Int(value), Part::SplitSeconds) => integer(value.div_euclid(NANOS)),
        (Evaluated::Int(value), Part::SplitNanoseconds) => integer(value.rem_euclid(NANOS)),
        (Evaluated::Int(value), Part::SplitMicros) => integer(value.div_euclid(1_000)),
        (Evaluated::Instant(nanos), _) => {
            let at = instant(nanos)?;
            let up = || {
                if at.nanoseconds() % 1_000 == 0 {
                    Ok(at)
                } else {
                    instant(nanos - i128::from(at.nanoseconds() % 1_000) + 1_000)
                }
            };
            Ok(match part {
                Part::Seconds => Value::Int(at.seconds()),
                Part::Nanoseconds => Value::Int(i64::from(at.nanoseconds())),
                Part::MicrosFloor => Value::Int(instant::micros_of(at)),
                Part::MicrosCeil => Value::Int(instant::micros_of(up()?)),
                Part::PostgresFloor => Value::Text(instant::postgres_text(at)),
                Part::PostgresCeil => Value::Text(instant::postgres_text(up()?)),
                _ => return integer(nanos),
            })
        }
        _ => Err(Error::usage(
            "an expression's value is not of the kind its place takes",
        )),
    }
}

/// One statement: its text, with `$n` parameters, and what fills them.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Statement {
    pub(crate) sql: String,
    pub(crate) params: Vec<Param>,
    /// Whether it answers rows (a `SELECT` or a `RETURNING`), rather than a count of rows changed.
    pub(crate) rows: bool,
}

impl Statement {
    pub(crate) fn rows(sql: String, params: Vec<Param>) -> Self {
        Self {
            sql,
            params,
            rows: true,
        }
    }

    pub(crate) fn count(sql: String, params: Vec<Param>) -> Self {
        Self {
            sql,
            params,
            rows: false,
        }
    }

    /// The parameters, each a value given: what a statement run outside a record transaction
    /// (a copy step) holds.
    pub(crate) fn values(&self) -> Result<Vec<Value>> {
        self.params
            .iter()
            .map(|param| match param {
                Param::Value(value) => Ok(value.clone()),
                _ => Err(Error::invalid_data(
                    "a statement run outside a transaction's records has a parameter only one \
                     fills",
                )),
            })
            .collect()
    }
}

/// One step of a record operation.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PlanStep {
    /// Takes the counters of every table named, in one statement, in name order: the counter
    /// rows locked to the end of the transaction, each with its owning schema's version.
    Hold(Vec<String>),
    /// Takes the table's counter without moving it, unless this transaction has it.
    Lock(String),
    /// Moves the table's counter on, unless this transaction has moved it.
    Bump(String),
    /// Runs a statement: its rows, or its count of rows changed, are the operation's answer.
    Run(Statement),
    /// Moves the table's counter on when the statement before changed a row.
    BumpIfChanged(String),
}

/// A record operation's steps, and whether its statements run under a savepoint, so that a
/// unique constraint's refusal leaves the transaction usable.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Plan {
    pub(crate) steps: Vec<PlanStep>,
    pub(crate) guarded: bool,
}

impl Plan {
    pub(crate) fn read(statement: Statement) -> Self {
        Self {
            steps: vec![PlanStep::Run(statement)],
            guarded: false,
        }
    }
}

/// What a statement answered.
#[derive(Debug, Default)]
pub(crate) struct Answer {
    pub(crate) rows: Vec<crate::value::Row>,
    pub(crate) changed: u64,
}

/// A table's counter as a transaction holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Counter {
    /// Locked at this value, not moved: a write stamps the next one.
    Locked(i64),
    /// Moved to this value by this transaction, which stamps it on every row it writes.
    Moved(i64),
}

/// What a record transaction has done, and what it may do next: the tables it holds, whether it
/// has written, and each table's counter. Pure: the executor feeds it the answers.
#[derive(Debug)]
pub(crate) struct TxState<'a> {
    schemas: &'a [RecordSchema],
    held: Option<BTreeSet<String>>,
    wrote: bool,
    counters: BTreeMap<String, Counter>,
}

impl<'a> TxState<'a> {
    pub(crate) fn new(schemas: &'a [RecordSchema]) -> Self {
        Self {
            schemas,
            held: None,
            wrote: false,
            counters: BTreeMap::new(),
        }
    }

    /// Refuses a `hold` that is not the transaction's first record write.
    pub(crate) fn may_hold(&self) -> Result<()> {
        if let Some(held) = &self.held {
            return Err(Error::usage(format!(
                "a transaction holds once, and this one holds {} already: one hold names every \
                 table it writes",
                listed(held)
            )));
        }
        if self.wrote {
            return Err(Error::usage(
                "hold comes before the transaction's first record write, so its tables are \
                 taken in one order",
            ));
        }
        Ok(())
    }

    /// Refuses a write to `table` the transaction may not make: one not held after a `hold`, or
    /// one of a schema that requires `hold` before it. A write allowed is noted.
    pub(crate) fn may_write(&mut self, table: &str, required: bool) -> Result<()> {
        let held = self.held.as_ref();
        if held.is_some_and(|held| !held.contains(table)) || (held.is_none() && required) {
            let held = held.map_or_else(|| "[]".to_owned(), listed);
            return Err(Error::usage(format!(
                "table {table} is written, and this transaction holds {held}: hold every table a \
                 transaction writes before its first read"
            )));
        }
        self.wrote = true;
        Ok(())
    }

    /// Every counter this transaction holds, for [`restore`](Self::restore).
    pub(crate) fn counters(&self) -> BTreeMap<String, Counter> {
        self.counters.clone()
    }

    /// Holds `counters` again, as before a savepoint the database rolled back to.
    pub(crate) fn restore(&mut self, counters: BTreeMap<String, Counter>) {
        self.counters = counters;
    }

    /// What this transaction holds of `table`'s counter, if anything.
    pub(crate) fn counter(&self, table: &str) -> Option<Counter> {
        self.counters.get(table).copied()
    }

    /// The revision a row of `table` written now is stamped with.
    pub(crate) fn stamp(&self, table: &str) -> Option<i64> {
        match self.counters.get(table)? {
            Counter::Locked(revision) => revision.checked_add(1),
            Counter::Moved(revision) => Some(*revision),
        }
    }

    /// Notes the counters a `hold` took: `rows` are each table's name, counter and owning
    /// schema's stored version, as the database answered them.
    pub(crate) fn held(
        &mut self,
        tables: &[String],
        rows: &[(String, i64, Option<i64>)],
    ) -> Result<()> {
        for table in tables {
            let Some((_, revision, version)) = rows.iter().find(|(name, ..)| name == table) else {
                return Err(no_counter(table));
            };
            let version = version.ok_or_else(|| {
                Error::new(
                    ErrorKind::SchemaLacking,
                    format!("the record schema owning table {table} has no version kept"),
                )
            })?;
            self.check_version(table, version)?;
            self.counters
                .insert(table.clone(), Counter::Locked(*revision));
        }
        self.held = Some(tables.iter().cloned().collect());
        Ok(())
    }

    /// Notes `table`'s counter taken at `revision`, its owning schema stored at `version`.
    pub(crate) fn locked(&mut self, table: &str, revision: i64, version: i64) -> Result<()> {
        self.check_version(table, version)?;
        self.counters
            .insert(table.to_owned(), Counter::Locked(revision));
        Ok(())
    }

    /// Notes `table`'s counter moved to `revision`, its owning schema stored at `version`.
    pub(crate) fn moved(&mut self, table: &str, revision: i64, version: i64) -> Result<()> {
        if let Some(Counter::Locked(locked)) = self.counter(table)
            && locked.checked_add(1) != Some(revision)
        {
            return Err(Error::invalid_data(format!(
                "the counter of table {table} moved from {locked} to {revision} while this \
                 transaction held it"
            )));
        }
        self.check_version(table, version)?;
        self.counters
            .insert(table.to_owned(), Counter::Moved(revision));
        Ok(())
    }

    /// Refuses a schema the database holds at another version than the one this store opened
    /// or attached: a newer build migrated it since.
    fn check_version(&self, table: &str, stored: i64) -> Result<()> {
        let Some(schema) = self
            .schemas
            .iter()
            .find(|schema| schema.def(table).is_some())
        else {
            return Ok(());
        };
        if stored == schema.version {
            return Ok(());
        }
        let kind = if stored > schema.version {
            ErrorKind::SchemaNewer
        } else {
            ErrorKind::SchemaLacking
        };
        Err(Error::new(
            kind,
            format!(
                "the records of schema {} are at version {stored}, and this store opened them at \
                 version {}: another build changed the database since; nothing was written",
                schema.name, schema.version
            ),
        ))
    }
}

pub(crate) fn no_counter(table: &str) -> Error {
    Error::invalid_data(format!("table {table} has no revision counter"))
}

fn listed(tables: &BTreeSet<String>) -> String {
    let names: Vec<&str> = tables.iter().map(String::as_str).collect();
    format!("[{}]", names.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(seconds: i64, nanoseconds: u32) -> Timestamp {
        Timestamp::from_unix(seconds, nanoseconds).unwrap()
    }

    fn fill(constant: Const, part: Part) -> Result<Value> {
        let state = TxState::new(&[]);
        Param::Const(constant, part).fill(&mut || Ok(1_500_000_999), &state)
    }

    #[test]
    fn a_constant_instant_fills_each_part_its_column_needs() {
        let due = Const::Add(Box::new(Const::Now), Box::new(Const::Int(-3_000_000_000)));
        assert_eq!(fill(due.clone(), Part::Seconds).unwrap(), Value::Int(-2));
        assert_eq!(
            fill(due.clone(), Part::Nanoseconds).unwrap(),
            Value::Int(500_000_999)
        );
        assert_eq!(
            fill(due.clone(), Part::MicrosFloor).unwrap(),
            Value::Int(-1_500_000)
        );
        assert_eq!(fill(due, Part::MicrosCeil).unwrap(), Value::Int(-1_499_999));
        let whole = Const::At(at(7, 5_000));
        assert_eq!(
            fill(whole.clone(), Part::MicrosCeil).unwrap(),
            Value::Int(7_000_005)
        );
        assert_eq!(
            fill(whole, Part::PostgresCeil).unwrap(),
            Value::Text("1970-01-01 00:00:07.000005+00".to_owned())
        );
        let span = Const::Int(-1);
        assert_eq!(
            fill(span.clone(), Part::SplitSeconds).unwrap(),
            Value::Int(-1)
        );
        assert_eq!(
            fill(span.clone(), Part::SplitNanoseconds).unwrap(),
            Value::Int(999_999_999)
        );
        assert_eq!(fill(span, Part::SplitMicros).unwrap(), Value::Int(-1));
    }

    #[test]
    fn a_constant_past_its_range_is_refused_when_filled() {
        let late = Const::Add(
            Box::new(Const::At(at(253_402_300_799, 999_999_999))),
            Box::new(Const::Int(1)),
        );
        assert_eq!(
            fill(late, Part::Seconds).unwrap_err().kind(),
            ErrorKind::Usage
        );
        let big = Const::Add(Box::new(Const::Int(i64::MAX)), Box::new(Const::Int(1)));
        assert_eq!(fill(big, Part::Whole).unwrap_err().kind(), ErrorKind::Usage);
    }

    #[test]
    fn hold_comes_first_and_once_and_covers_every_write() {
        let mut state = TxState::new(&[]);
        state.may_write("a", false).unwrap();
        assert_eq!(state.may_hold().unwrap_err().kind(), ErrorKind::Usage);
        let mut state = TxState::new(&[]);
        let refused = state.may_write("a", true).unwrap_err();
        assert!(refused.to_string().contains("holds []"), "{refused}");
        state.may_hold().unwrap();
        state
            .held(
                &["b".to_owned(), "c".to_owned()],
                &[("c".to_owned(), 4, Some(1)), ("b".to_owned(), 2, Some(1))],
            )
            .unwrap();
        assert_eq!(state.stamp("b"), Some(3));
        let refused = state.may_write("a", false).unwrap_err();
        assert!(
            refused
                .to_string()
                .contains("table a is written, and this transaction holds [b, c]"),
            "{refused}"
        );
        assert_eq!(state.may_hold().unwrap_err().kind(), ErrorKind::Usage);
        state.may_write("b", true).unwrap();
        state.moved("b", 3, 1).unwrap();
        assert_eq!(state.stamp("b"), Some(3));
        assert_eq!(
            state.moved("c", 9, 1).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }
}
