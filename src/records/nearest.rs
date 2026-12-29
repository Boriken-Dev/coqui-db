// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A question of nearness: which rows' vectors are nearest one asked about. Built from values
//! and checked against the table's declaration, with no store and no I/O.

#![cfg_attr(
    not(any(feature = "sqlite", feature = "postgres")),
    allow(dead_code, reason = "only a store answers it")
)]

use super::filter::Filter;
use super::table::{Column, Def, sql_width};
use crate::error::{Error, Result};

/// The most values one statement takes on every store: SQLite's limit.
const MOST_PARAMETERS: usize = 32_766;

/// The rows of a table whose vector is nearest one asked about, by the distance the column
/// declares: what `RecordTx::nearest` and `RecordTx::nearest_as` answer.
///
/// Every row the [`filter`](Self::filter) keeps is compared, so the answer is exact. The nearest
/// comes first, and rows at one distance come in key order, ascending. A row whose vector is
/// empty is near nothing. [`limit`](Self::limit) is required.
///
/// What it names is checked against the table before anything is sent (`Usage`): a column that is
/// not a vector, a vector asked about that the column would not take (another length, a number
/// that is not finite, zeros for a cosine distance), a filter the table cannot answer, no limit
/// or one of 0.
///
/// ```
/// use coqui_db::records::{Filter, Nearest};
///
/// let nearest = Nearest::to("embedding", &[0.1, 0.7, -0.2])
///     .filter(Filter::eq("kind", "note"))
///     .limit(10);
/// ```
#[derive(Debug, Clone, PartialEq)]
#[must_use]
pub struct Nearest {
    pub(crate) column: String,
    pub(crate) to: Vec<f32>,
    pub(crate) filter: Filter,
    pub(crate) limit: Option<u64>,
}

impl Nearest {
    /// The rows whose vector `column` is nearest `to`.
    pub fn to(column: &str, to: &[f32]) -> Self {
        Self {
            column: column.to_owned(),
            to: to.to_vec(),
            filter: Filter::all(),
            limit: None,
        }
    }

    /// Of only the rows `filter` answers, and those an earlier filter does: applied before the
    /// limit, by the database, so an index of the table serves it and only the rows it keeps are
    /// compared.
    pub fn filter(mut self, filter: Filter) -> Self {
        self.filter = if self.filter.is_all() {
            filter
        } else {
            self.filter.and(filter)
        };
        self
    }

    /// At most `rows` rows: at least 1, and at most 32,766 for a table keyed by one column, half
    /// that for a key of two (an instant that keeps nanoseconds counts as two), and so on.
    pub fn limit(mut self, rows: u64) -> Self {
        self.limit = Some(rows);
        self
    }

    /// The column it searches and the rows it answers at most, or `Usage` for a question `def`
    /// cannot answer, its filter aside.
    pub(crate) fn check<'d>(&self, def: &'d Def) -> Result<(&'d Column, usize)> {
        let refused = |reason: String| Err(Error::usage(format!("table {}: {reason}", def.name)));
        let name = &self.column;
        let found = def.position(name).map(|index| &def.columns[index]);
        let Some((column, vector)) = found.and_then(|column| Some((column, column.vector()?)))
        else {
            return refused(format!(
                "nearest searches a vector column, and {name} is not one"
            ));
        };
        if let Some(reason) = vector.refuses(&self.to) {
            return refused(format!("the vector asked about in column {name} {reason}"));
        }
        let width: usize = def.key.iter().map(|at| sql_width(&def.columns[*at])).sum();
        let most = MOST_PARAMETERS / width.max(1);
        match self.limit.map(usize::try_from) {
            Some(Ok(limit)) if (1..=most).contains(&limit) => Ok((column, limit)),
            None => refused("nearest needs a limit".to_owned()),
            Some(_) => refused(format!("nearest answers 1 to {most} rows of this table")),
        }
    }
}
