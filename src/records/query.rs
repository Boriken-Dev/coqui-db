// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A typed read: the columns of rows of one record table, or a set operation of such reads.
//! Built from values and checked against the tables' declarations, with no store and no I/O.

#![cfg_attr(
    not(any(feature = "sqlite", feature = "postgres")),
    allow(dead_code, reason = "only a store runs a query")
)]

use alloc::sync::Arc;
use core::fmt;

use super::expr::{self, Expr, Term};
use super::filter::{Filter, Node, column_kind};
use super::order::{Order, nullable};
use super::table::{ColumnKind, Def, Table};
use crate::dialect::Dialect;
use crate::error::{Error, Result};

/// A read of one record table, or a set operation of reads: what
/// [`RecordTx::select`](super::RecordTx::select), [`rows`](super::RecordTx::rows),
/// [`count_of`](super::RecordTx::count_of) and [`exists`](super::RecordTx::exists) run, and what
/// [`Filter::in_query`] compares a column with.
///
/// [`Query::table`] reads the table's key columns; [`columns`](Self::columns) chooses others (the
/// [`REVISION`](super::REVISION) among them), [`filter`](Self::filter) keeps the rows a
/// [`Filter`] answers, [`distinct`](Self::distinct) keeps each answer once, and
/// [`order`](Self::order), [`limit`](Self::limit) and [`offset`](Self::offset) page them.
///
/// [`union`](Self::union), [`intersect`](Self::intersect) and [`except`](Self::except) combine
/// two queries as sets, each answer once, and the method chain is the precedence:
/// `a.union(b).intersect(c)` is `(a ∪ b) ∩ c` and `a.union(b.intersect(c))` is `a ∪ (b ∩ c)`, on
/// every store. The two sides answer as many columns, of one kind at each position; the answer
/// takes the left side's column names. An order, a limit and an offset of a compound query apply
/// to the whole, and its order names the columns it answers; a filter, chosen columns and
/// `distinct` belong to the sides.
///
/// A query keeps a copy of each table's declaration, so it is checked before anything is sent:
/// an unknown or nested column, an order the rows cannot have and sides that do not match are
/// `Usage`, and so is a table the store has not opened or declares otherwise.
#[derive(Debug, Clone, PartialEq)]
#[must_use]
pub struct Query {
    pub(crate) body: Body,
    pub(crate) order: Option<Order>,
    pub(crate) limit: Option<u64>,
    pub(crate) offset: Option<u64>,
    /// What building it refused, reported when it is checked.
    pub(crate) refused: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Body {
    Select(Select),
    Set(SetOp, Box<Query>, Box<Query>),
}

/// A set operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SetOp {
    Union,
    Intersect,
    Except,
}

impl SetOp {
    pub(crate) fn keyword(self) -> &'static str {
        match self {
            Self::Union => "UNION",
            Self::Intersect => "INTERSECT",
            Self::Except => "EXCEPT",
        }
    }
}

/// A read of one table.
#[derive(Clone, PartialEq)]
pub(crate) struct Select {
    pub(crate) name: String,
    /// The table as declared, or why its declaration was refused.
    pub(crate) def: core::result::Result<Arc<Def>, String>,
    /// The columns it answers; the key columns when not chosen.
    pub(crate) columns: Option<Vec<String>>,
    /// The expressions it answers, in place of columns.
    pub(crate) exprs: Option<Vec<Expr>>,
    pub(crate) filter: Filter,
    pub(crate) distinct: bool,
}

impl fmt::Debug for Select {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Select")
            .field("table", &self.name)
            .field("columns", &self.columns)
            .field("exprs", &self.exprs)
            .field("filter", &self.filter)
            .field("distinct", &self.distinct)
            .finish()
    }
}

/// A column a query answers.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Output {
    pub(crate) name: String,
    pub(crate) kind: ColumnKind,
    /// The column of a side that may be empty, by its own name, or `None` when none may be.
    pub(crate) empty: Option<String>,
}

impl Select {
    /// The table as declared.
    pub(crate) fn def(&self) -> Result<&Def> {
        self.def
            .as_deref()
            .map_err(|reason| Error::usage(reason.clone()))
    }

    /// The names of the columns it answers.
    pub(crate) fn names(&self, def: &Def) -> Vec<String> {
        match &self.columns {
            Some(columns) => columns.clone(),
            None => def
                .key
                .iter()
                .map(|index| def.columns[*index].name().to_owned())
                .collect(),
        }
    }

    /// What it answers, each under its name: an expression [`named`](Expr::named) by it, a
    /// column by its own, and any other expression by its position.
    pub(crate) fn items(&self, def: &Def) -> Vec<(String, Term)> {
        match &self.exprs {
            Some(exprs) => exprs
                .iter()
                .enumerate()
                .map(|(index, expr)| {
                    let name = match &expr.0 {
                        Term::Named(_, name) | Term::Column(name) => name.clone(),
                        _ => format!("expression {}", index + 1),
                    };
                    (name, expr.0.clone())
                })
                .collect(),
            None => self
                .names(def)
                .into_iter()
                .map(|name| (name.clone(), Term::Column(name)))
                .collect(),
        }
    }

    /// The columns it answers, each a column of the table that is not nested or an expression
    /// over its columns, named once.
    pub(crate) fn outputs(&self, def: &Def) -> Result<Vec<Output>> {
        if self.exprs.is_some() {
            return self.expression_outputs(def);
        }
        let names = self.names(def);
        if names.is_empty() {
            return Err(Error::usage(format!(
                "a query of table {} answers no column",
                def.name
            )));
        }
        let mut outputs: Vec<Output> = Vec::with_capacity(names.len());
        for name in names {
            let kind = column_kind(def, &name)?;
            if kind == ColumnKind::Nested {
                return Err(Error::usage(format!(
                    "table {}: nested column {name} is read whole, with rows",
                    def.name
                )));
            }
            if outputs.iter().any(|output| output.name == name) {
                return Err(Error::usage(format!(
                    "a query of table {} answers column {name} twice",
                    def.name
                )));
            }
            outputs.push(Output {
                empty: nullable(def, &name).then(|| name.clone()),
                name,
                kind,
            });
        }
        Ok(outputs)
    }

    fn expression_outputs(&self, def: &Def) -> Result<Vec<Output>> {
        let items = self.items(def);
        if items.is_empty() {
            return Err(Error::usage(format!(
                "a query of table {} answers no column",
                def.name
            )));
        }
        let mut outputs: Vec<Output> = Vec::with_capacity(items.len());
        for (name, term) in items {
            let (lowered, nullable) = expr::check_output(def, &term)?;
            if outputs.iter().any(|output| output.name == name) {
                return Err(Error::usage(format!(
                    "a query of table {} answers column {name} twice",
                    def.name
                )));
            }
            outputs.push(Output {
                kind: expr::output_kind(&lowered),
                empty: nullable.then(|| name.clone()),
                name,
            });
        }
        Ok(outputs)
    }
}

impl Query {
    /// The key columns of every row of `table`.
    pub fn table<T>(table: &Table<T>) -> Self {
        let def = table
            .checked()
            .map(|def| Arc::new(def.clone()))
            .map_err(|error| error.to_string());
        Self::of(Body::Select(Select {
            name: table.name().to_owned(),
            def,
            columns: None,
            exprs: None,
            filter: Filter::all(),
            distinct: false,
        }))
    }

    fn of(body: Body) -> Self {
        Self {
            body,
            order: None,
            limit: None,
            offset: None,
            refused: None,
        }
    }

    /// The read of one table this is, or `None` for a compound query, which is noted refused.
    fn select_mut(&mut self, what: &str) -> Option<&mut Select> {
        match &mut self.body {
            Body::Select(select) => Some(select),
            Body::Set(..) => {
                self.refused.get_or_insert_with(|| {
                    format!("a compound query {what} through its sides, never as a whole")
                });
                None
            }
        }
    }

    /// The columns `names` in place of the key columns, in that order; they may name
    /// [`REVISION`](super::REVISION). A nested column is `Usage`.
    pub fn columns(mut self, names: &[&str]) -> Self {
        if let Some(select) = self.select_mut("chooses its columns") {
            select.columns = Some(names.iter().map(|&name| name.to_owned()).collect());
            select.exprs = None;
        }
        self
    }

    /// The expressions `exprs` in place of the key columns or [`columns`](Self::columns), in
    /// that order, each over a row of the table: a column, arithmetic, [`Expr::now`] and the
    /// rest. Each is answered under its [`named`](Expr::named) name, a column under its own,
    /// and any other expression under its position (`expression 2`).
    ///
    /// Each answer reads into the [`Cell`](super::Cell) of its kind: a number for arithmetic
    /// with a number in it, an integer for [`floor`](Expr::floor) and
    /// [`byte_length`](Expr::byte_length), an instant for an instant expression, an `Option`
    /// where it may be empty (a nullable column, or a division by what may be zero).
    ///
    /// ```no_run
    /// # use coqui_db::records::{Expr, Query, RecordTx, Table};
    /// # fn run(tx: &mut RecordTx<'_>, frames: &Table<()>) -> coqui_db::Result<()> {
    /// let sizes: Vec<(i64, i64)> = tx.select(
    ///     &Query::table(frames).select([Expr::column("seq"), Expr::column("frame").byte_length()]),
    /// )?;
    /// # Ok(()) }
    /// ```
    pub fn select(mut self, exprs: impl IntoIterator<Item = Expr>) -> Self {
        if let Some(select) = self.select_mut("chooses its columns") {
            select.exprs = Some(exprs.into_iter().collect());
            select.columns = None;
        }
        self
    }

    /// Only the rows `filter` answers, and-ed with a filter given before.
    pub fn filter(mut self, filter: Filter) -> Self {
        if let Some(select) = self.select_mut("is filtered") {
            let earlier = core::mem::take(&mut select.filter);
            select.filter = match earlier.0 {
                Node::All => filter,
                _ => earlier.and(filter),
            };
        }
        self
    }

    /// Each answer once.
    pub fn distinct(mut self) -> Self {
        if let Some(select) = self.select_mut("is made distinct") {
            select.distinct = true;
        }
        self
    }

    /// The answers in `order`, in place of an order given before. A read of one table adds its
    /// key columns the order does not name; a distinct query, which is ordered by the columns
    /// it answers, adds those it does not name; a compound query adds nothing.
    pub fn order(mut self, order: Order) -> Self {
        self.order = Some(order);
        self
    }

    /// At most `rows` answers.
    pub fn limit(mut self, rows: u64) -> Self {
        self.limit = Some(rows);
        self
    }

    /// The answers after the first `rows`.
    pub fn offset(mut self, rows: u64) -> Self {
        self.offset = Some(rows);
        self
    }

    /// What this query or `other` answers, each answer once.
    pub fn union(self, other: Query) -> Self {
        Self::of(Body::Set(SetOp::Union, Box::new(self), Box::new(other)))
    }

    /// What this query and `other` both answer.
    pub fn intersect(self, other: Query) -> Self {
        Self::of(Body::Set(SetOp::Intersect, Box::new(self), Box::new(other)))
    }

    /// What this query answers and `other` does not.
    pub fn except(self, other: Query) -> Self {
        Self::of(Body::Set(SetOp::Except, Box::new(self), Box::new(other)))
    }

    /// Refuses a query its tables cannot answer, before anything is sent to a store of
    /// `dialect`, and answers the columns it answers.
    pub(crate) fn check(&self, dialect: Option<Dialect>) -> Result<Vec<Output>> {
        if let Some(reason) = &self.refused {
            return Err(Error::usage(reason.clone()));
        }
        match &self.body {
            Body::Select(select) => {
                let def = select.def()?;
                let outputs = select.outputs(def)?;
                select.filter.check(def, dialect)?;
                if let Some(order) = &self.order {
                    if select.distinct {
                        let names: Vec<String> =
                            outputs.iter().map(|output| output.name.clone()).collect();
                        order.check_answer(&names, &format!("a distinct query of {}", def.name))?;
                    } else {
                        order.check(def)?;
                    }
                }
                Ok(outputs)
            }
            Body::Set(op, left, right) => {
                let mut outputs = left.check(dialect)?;
                let others = right.check(dialect)?;
                let keyword = op.keyword();
                if outputs.len() != others.len() {
                    return Err(Error::usage(format!(
                        "the sides of a {keyword} answer {} and {} columns",
                        outputs.len(),
                        others.len()
                    )));
                }
                for (position, (output, other)) in outputs.iter_mut().zip(&others).enumerate() {
                    if output.kind != other.kind {
                        return Err(Error::usage(format!(
                            "the sides of a {keyword} answer {:?} and {:?} as column {}",
                            output.kind,
                            other.kind,
                            position + 1
                        )));
                    }
                    if output.empty.is_none() {
                        output.empty.clone_from(&other.empty);
                    }
                }
                if let Some(order) = &self.order {
                    let names: Vec<String> =
                        outputs.iter().map(|output| output.name.clone()).collect();
                    order.check_answer(&names, "a compound query")?;
                }
                Ok(outputs)
            }
        }
    }

    /// Every read of one table in this query: its sides, and the queries its filters compare
    /// with.
    pub(crate) fn selects(&self) -> Vec<&Select> {
        let mut found = Vec::new();
        self.gather(&mut found);
        found
    }

    fn gather<'q>(&'q self, found: &mut Vec<&'q Select>) {
        match &self.body {
            Body::Select(select) => {
                found.push(select);
                for query in select.filter.queries() {
                    query.gather(found);
                }
            }
            Body::Set(_, left, right) => {
                left.gather(found);
                right.gather(found);
            }
        }
    }

    /// Whether this is a plain read of one table's columns: no set operation, expression,
    /// distinct, limit or offset.
    pub(crate) fn is_plain(&self) -> bool {
        matches!(&self.body, Body::Select(select) if !select.distinct && select.exprs.is_none())
            && self.limit.is_none()
            && self.offset.is_none()
            && self.refused.is_none()
    }
}
