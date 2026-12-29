// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The exact answer to a question of nearness: every row the filter keeps is read as its key and
//! its vector, one at a time, and the nearest are kept.

use alloc::collections::BinaryHeap;
use core::cmp::Ordering;

use super::exec::Exec;
use super::instant::{self, INSTANTS};
use super::nearest::Nearest;
use super::plan::{Param, Statement};
use super::render::{condition, part_place, part_select, quote};
use super::row;
use super::store::Stored;
use super::table::{Column, ColumnKind, Def, sql_columns};
use super::vector::Asked;
use crate::dialect::Dialect;
use crate::error::Result;
use crate::transaction::Scanned;
use crate::value::{Row, Value};

/// A row [`RecordTx::nearest`](super::RecordTx::nearest) answers, and how far its vector is from
/// the one asked about.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Near<T> {
    /// The row, as [`find`](super::RecordTx::find) answers it.
    pub row: Stored<T>,
    /// The distance, as the column's [`Distance`](super::Distance) says: the same bits on every
    /// store and platform.
    pub distance: f64,
}

/// A row found: its distance, and its key's SQL columns as they are read.
pub(super) struct Found {
    distance: f64,
    key: Vec<Value>,
}

impl Ord for Found {
    fn cmp(&self, other: &Self) -> Ordering {
        self.distance
            .total_cmp(&other.distance)
            .then_with(|| by_key(&self.key, &other.key))
    }
}

impl PartialOrd for Found {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Found {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Found {}

/// Two keys of one table in ascending order, text by its bytes, as every store sorts them.
fn by_key(left: &[Value], right: &[Value]) -> Ordering {
    left.iter()
        .zip(right)
        .map(|parts| match parts {
            (Value::Int(left), Value::Int(right)) => left.cmp(right),
            (Value::Text(left), Value::Text(right)) => left.as_bytes().cmp(right.as_bytes()),
            (Value::Bytes(left), Value::Bytes(right)) => left.cmp(right),
            _ => Ordering::Equal,
        })
        .find(|order| order.is_ne())
        .unwrap_or(Ordering::Equal)
}

/// The nearest rows met so far, no more than a limit, the farthest on top.
struct Best {
    limit: usize,
    heap: BinaryHeap<Found>,
}

impl Best {
    fn new(limit: usize) -> Self {
        Self {
            limit,
            heap: BinaryHeap::new(),
        }
    }

    /// Keeps a row at `distance` when it is among the nearest; `key` is read only then.
    fn offer(&mut self, distance: f64, key: impl FnOnce() -> Result<Vec<Value>>) -> Result<()> {
        if self.heap.len() < self.limit {
            self.heap.push(Found {
                distance,
                key: key()?,
            });
        } else if let Some(mut farthest) = self.heap.peek_mut()
            && distance.total_cmp(&farthest.distance).is_le()
        {
            let found = Found {
                distance,
                key: key()?,
            };
            if found < *farthest {
                *farthest = found;
            }
        }
        Ok(())
    }
}

/// The SQL columns of `def`'s key, in order, each with the column it is of.
fn key_parts(def: &Def) -> Vec<(&Column, String)> {
    def.key
        .iter()
        .map(|index| &def.columns[*index])
        .flat_map(|column| {
            sql_columns(column)
                .into_iter()
                .map(move |name| (column, name))
        })
        .collect()
}

/// What a query reads the SQL columns of `def`'s key with.
fn key_list(def: &Def, dialect: Dialect) -> Vec<String> {
    key_parts(def)
        .iter()
        .map(|(column, name)| part_select(column, name, dialect))
        .collect()
}

/// The rows of `def` nearest what `nearest`, already checked, asks of `column`, at most `limit`,
/// the nearest first.
pub(super) fn exact(
    exec: &mut Exec<'_>,
    def: &Def,
    nearest: &Nearest,
    column: &Column,
    limit: usize,
) -> Result<Vec<Found>> {
    let Some(vector) = column.vector() else {
        return Ok(Vec::new());
    };
    let asked = Asked::new(&nearest.to, vector);
    let width = key_parts(def).len();
    let mut best = Best::new(limit);
    let statement = every_vector(def, nearest, column, exec.dialect());
    exec.scan(&statement, &mut |row: &dyn Scanned| {
        let key = || {
            (0..width)
                .map(|index| row.value(index))
                .collect::<Result<Vec<_>>>()
        };
        let distance = match row.bytes(width) {
            Some(bytes) => asked.distance(bytes),
            None => Err("holds a value of another kind than bytes".to_owned()),
        };
        match distance {
            Ok(distance) => best.offer(distance, key),
            Err(reason) => Err(row::stored_refused(
                def,
                key()?,
                format_args!("column {} {reason}", column.name()),
            )),
        }
    })?;
    Ok(best.heap.into_sorted_vec())
}

/// The read of the key and the vector of every row `nearest` keeps.
fn every_vector(def: &Def, nearest: &Nearest, column: &Column, dialect: Dialect) -> Statement {
    let mut params = Vec::new();
    let vector = quote(column.name());
    let mut conditions = Vec::new();
    if !nearest.filter.is_all() {
        let filter = condition(def, &nearest.filter.0, dialect, &mut params);
        conditions.push(format!("({filter})"));
    }
    if column.is_nullable() {
        conditions.push(format!("{vector} IS NOT NULL"));
    }
    let only = if conditions.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conditions.join(" AND "))
    };
    let mut read = key_list(def, dialect);
    read.push(vector);
    let sql = format!("SELECT {} FROM {}{only}", read.join(", "), quote(&def.name));
    Statement::rows(sql, params)
}

/// The rows `found`, each what `read` reads of it beside its distance, in the same order. One
/// statement names them all by key; a row gone since it was found, which another transaction can
/// do to a write at `READ COMMITTED`, is left out.
pub(super) fn whole(
    exec: &mut Exec<'_>,
    def: &Def,
    found: Vec<Found>,
    read: &str,
) -> Result<Vec<(Row, f64)>> {
    if found.is_empty() {
        return Ok(Vec::new());
    }
    let dialect = exec.dialect();
    let statement = by_keys(def, &found, read, dialect)?;
    let width = key_parts(def).len();
    let mut rows = Vec::with_capacity(found.len());
    for row in exec.statement(&statement)?.rows {
        let mut key = row.into_values();
        let read = key.split_off(width.min(key.len()));
        rows.push((key, Some(Row::new(read))));
    }
    rows.sort_by(|left, right| by_key(&left.0, &right.0));
    Ok(found
        .into_iter()
        .filter_map(|found| {
            let at = rows
                .binary_search_by(|(key, _)| by_key(key, &found.key))
                .ok()?;
            Some((rows[at].1.take()?, found.distance))
        })
        .collect())
}

/// The read of the key, then `read`, of every row `found` names.
fn by_keys(def: &Def, found: &[Found], read: &str, dialect: Dialect) -> Result<Statement> {
    let parts = key_parts(def);
    let mut params = Vec::with_capacity(found.len() * parts.len());
    let mut keys = Vec::with_capacity(found.len());
    for row in found {
        let mut places = Vec::with_capacity(parts.len());
        for ((column, _), value) in parts.iter().zip(&row.key) {
            params.push(Param::Value(sent(def, column, value, &row.key, dialect)?));
            places.push(part_place(column, params.len(), dialect));
        }
        keys.push(places.join(", "));
    }
    let names: Vec<String> = parts.iter().map(|(_, name)| quote(name)).collect();
    let named = match (names.len(), dialect) {
        (1, _) => format!("{} IN ({})", names[0], keys.join(", ")),
        // PostgreSQL would take the parameters of a VALUES list for text.
        (_, Dialect::Postgres) => format!("({}) IN (({}))", names.join(", "), keys.join("), (")),
        _ => format!("({}) IN (VALUES ({}))", names.join(", "), keys.join("), (")),
    };
    let sql = format!(
        "SELECT {}, {read} FROM {} WHERE {named}",
        key_list(def, dialect).join(", "),
        quote(&def.name)
    );
    Ok(Statement::rows(sql, params))
}

/// The part `value` of `key`, as it was read, as a statement sends it: PostgreSQL reads a
/// `Timestamp` as microseconds and takes it as text.
fn sent(
    def: &Def,
    column: &Column,
    value: &Value,
    key: &[Value],
    dialect: Dialect,
) -> Result<Value> {
    let Value::Int(micros) = value else {
        return Ok(value.clone());
    };
    if column.kind() != ColumnKind::Timestamp || dialect != Dialect::Postgres {
        return Ok(value.clone());
    }
    match instant::micros_instant(*micros) {
        Some(at) => Ok(Value::Text(instant::postgres_text(at))),
        None => Err(row::stored_refused(
            def,
            key.to_vec(),
            format_args!(
                "column {} holds an instant outside {INSTANTS}",
                column.name()
            ),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(id: i64, name: &str) -> Vec<Value> {
        vec![Value::Int(id), Value::from(name)]
    }

    #[test]
    fn the_nearest_are_kept_and_a_tie_goes_to_the_lesser_key() {
        let rows = [
            (0.5, key(3, "a")),
            (0.1, key(9, "a")),
            (0.5, key(1, "b")),
            (0.5, key(1, "B")),
            (0.9, key(0, "a")),
            (0.1, key(-2, "a")),
        ];
        let order = [5, 1, 3, 2, 0, 4];
        for limit in 1..=rows.len() + 1 {
            let mut best = Best::new(limit);
            for (distance, key) in &rows {
                best.offer(*distance, || Ok(key.clone())).unwrap();
            }
            let found: Vec<Vec<Value>> = best
                .heap
                .into_sorted_vec()
                .into_iter()
                .map(|found| found.key)
                .collect();
            let expected: Vec<Vec<Value>> = order
                .iter()
                .take(limit)
                .map(|at| rows[*at].1.clone())
                .collect();
            assert_eq!(found, expected, "limit {limit}");
        }
    }

    #[test]
    fn the_key_of_a_farther_row_is_never_read() {
        let mut best = Best::new(1);
        best.offer(0.2, || Ok(key(1, "a"))).unwrap();
        best.offer(0.3, || panic!("read")).unwrap();
        assert_eq!(best.heap.len(), 1);
    }
}
