// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Expressions over a row's columns: what `update_where` sets a column to, and the two sides of a
//! comparison. Checked against a table, then rendered per store; no caller text reaches SQL.

#![cfg_attr(
    not(any(feature = "sqlite", feature = "postgres")),
    allow(dead_code, reason = "only a store renders an expression")
)]

use core::time::Duration;

use guatiao::Timestamp;

use super::filter::{Filter, Node as FilterNode, Op, column_kind};
use super::order::Order;
use super::plan::{Const, Param, Part};
use super::table::{ColumnKind, Def, REVISION, nanoseconds_column};
use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::value::Value;

/// The least 64-bit integer as SQLite reads it: its digits alone are past 64 bits, a real.
const LEAST_INT: &str = "(-9223372036854775807 - 1)";

/// A value computed from a row as stored: a column, a value given, the database's clock, and
/// arithmetic over them. [`RecordTx::update_where`](super::RecordTx::update_where) sets
/// columns from expressions, [`eq`](Self::eq) and the other comparisons make a [`Filter`], and
/// [`Query::select`](super::Query::select) answers them.
///
/// An expression is checked against the table before anything is sent (`Usage` otherwise):
///
/// - an integer and a number make a number; an instant (a column of either instant kind,
///   [`now`](Self::now), or a value given as a guatiao `Timestamp` or RFC 3339 text) plus or
///   minus an integer of nanoseconds ([`duration`](Self::duration) makes one) is an instant, and
///   an instant minus an instant is an integer of nanoseconds; an instant with a number, or
///   multiplied or divided, is refused, since a double cannot hold nanoseconds since 1970
///   exactly;
/// - [`mul`](Self::mul), [`div`](Self::div), [`floor`](Self::floor) and
///   [`least`](Self::least) take numbers, [`byte_length`](Self::byte_length) text or bytes;
/// - text, bytes and booleans are otherwise only compared and set, never added;
/// - a nested column is refused anywhere.
///
/// Values are always parameters. The constant part of an expression (values, durations,
/// `now`) is computed when the statement runs, so a comparison of a column with `now()` plus a
/// duration is a column against one parameter, which an index on the column serves.
#[derive(Debug, Clone, PartialEq)]
#[must_use]
pub struct Expr(pub(crate) Term);

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Term {
    Column(String),
    Value(Value),
    Null,
    Duration(Duration),
    Now,
    Add(Box<Term>, Box<Term>),
    Sub(Box<Term>, Box<Term>),
    Mul(Box<Term>, Box<Term>),
    Div(Box<Term>, Box<Term>),
    Floor(Box<Term>),
    Least(Box<Term>, Box<Term>),
    ByteLength(Box<Term>),
    Coalesce(Box<Term>, Box<Term>),
    /// An expression answered under a name of the caller's.
    Named(Box<Term>, String),
    /// An aggregate of a group's rows, of a term over them (none for `count()`).
    Aggregate(Aggregate, Option<Box<Term>>),
    /// The sum of a column over a row and every row before it in an order.
    RunningSum(String, Box<Order>),
}

/// What an aggregate computes over a group's rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Aggregate {
    Count,
    CountDistinct,
    CountValues,
    Min,
    Max,
    Avg,
    Sum,
}

impl Aggregate {
    /// Its name, as [`Expr`] makes it.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Count => "count",
            Self::CountDistinct => "count_distinct",
            Self::CountValues => "count_values",
            Self::Min => "min",
            Self::Max => "max",
            Self::Avg => "avg",
            Self::Sum => "sum",
        }
    }
}

impl Term {
    /// Calls `visit` on this term and each term inside it.
    pub(crate) fn visit(&self, visit: &mut dyn FnMut(&Term)) {
        visit(self);
        match self {
            Self::Add(left, right)
            | Self::Sub(left, right)
            | Self::Mul(left, right)
            | Self::Div(left, right)
            | Self::Least(left, right)
            | Self::Coalesce(left, right) => {
                left.visit(visit);
                right.visit(visit);
            }
            Self::Floor(inner) | Self::ByteLength(inner) | Self::Named(inner, _) => {
                inner.visit(visit);
            }
            Self::Aggregate(_, Some(inner)) => inner.visit(visit),
            Self::Column(_)
            | Self::Value(_)
            | Self::Null
            | Self::Duration(_)
            | Self::Now
            | Self::Aggregate(_, None)
            | Self::RunningSum(..) => {}
        }
    }

    /// This term with each term directly inside it made by `make`.
    pub(crate) fn map(&self, make: &mut dyn FnMut(&Term) -> Result<Term>) -> Result<Term> {
        let mut boxed = |term: &Term| make(term).map(Box::new);
        Ok(match self {
            Self::Add(left, right) => Self::Add(boxed(left)?, boxed(right)?),
            Self::Sub(left, right) => Self::Sub(boxed(left)?, boxed(right)?),
            Self::Mul(left, right) => Self::Mul(boxed(left)?, boxed(right)?),
            Self::Div(left, right) => Self::Div(boxed(left)?, boxed(right)?),
            Self::Least(left, right) => Self::Least(boxed(left)?, boxed(right)?),
            Self::Coalesce(left, right) => Self::Coalesce(boxed(left)?, boxed(right)?),
            Self::Floor(inner) => Self::Floor(boxed(inner)?),
            Self::ByteLength(inner) => Self::ByteLength(boxed(inner)?),
            Self::Named(inner, name) => Self::Named(boxed(inner)?, name.clone()),
            Self::Aggregate(aggregate, Some(inner)) => {
                Self::Aggregate(*aggregate, Some(boxed(inner)?))
            }
            leaf => leaf.clone(),
        })
    }
}

impl Expr {
    /// The column `name` of the row as stored, or [`REVISION`](super::REVISION).
    pub fn column(name: &str) -> Self {
        Self(Term::Column(name.to_owned()))
    }

    /// `value`, sent as a parameter. An instant is a guatiao `Timestamp` (`Value::from(at)`) or
    /// RFC 3339 text; `Value::Null` is refused ([`null`](Self::null) empties a column).
    pub fn value(value: impl Into<Value>) -> Self {
        Self(Term::Value(value.into()))
    }

    /// Empty: only what `update_where` sets a nullable column to.
    pub fn null() -> Self {
        Self(Term::Null)
    }

    /// `span` as an integer of nanoseconds, what an instant is moved by; one past what 64 bits
    /// hold (about 292 years) is refused.
    pub fn duration(span: Duration) -> Self {
        Self(Term::Duration(span))
    }

    /// The database's clock: the instant [`RecordTx::now`](super::RecordTx::now) answers, the
    /// clock as the transaction first read it, on both stores. A statement holding it reads the
    /// clock then if the transaction has not, so call `hold` first when a transaction waits.
    pub fn now() -> Self {
        Self(Term::Now)
    }

    /// This plus `other`.
    #[expect(
        clippy::should_implement_trait,
        reason = "an expression is built, never computed: `+` would read as arithmetic in Rust"
    )]
    pub fn add(self, other: Expr) -> Self {
        Self(Term::Add(Box::new(self.0), Box::new(other.0)))
    }

    /// This minus `other`.
    #[expect(
        clippy::should_implement_trait,
        reason = "an expression is built, never computed: `-` would read as arithmetic in Rust"
    )]
    pub fn sub(self, other: Expr) -> Self {
        Self(Term::Sub(Box::new(self.0), Box::new(other.0)))
    }

    /// This times `other`: numbers only. An integer past 64 bits is not defined: PostgreSQL
    /// refuses it, and SQLite answers a real number, which an integer cell does not read.
    #[expect(
        clippy::should_implement_trait,
        reason = "an expression is built, never computed: `*` would read as arithmetic in Rust"
    )]
    pub fn mul(self, other: Expr) -> Self {
        Self(Term::Mul(Box::new(self.0), Box::new(other.0)))
    }

    /// This divided by `other`: numbers only. Two integers divide to an integer, truncated
    /// toward zero (`-7 / 2` is `-3`); with a number on either side the answer is a number. A
    /// division by zero is empty on every store, so the quotient may be empty unless `other` is
    /// a value other than zero. The least integer divided by `-1`, past 64 bits, is an error on
    /// every store.
    #[expect(
        clippy::should_implement_trait,
        reason = "an expression is built, never computed: `/` would read as arithmetic in Rust"
    )]
    pub fn div(self, other: Expr) -> Self {
        Self(Term::Div(Box::new(self.0), Box::new(other.0)))
    }

    /// The greatest integer at most this, toward the past (`-3.5` floors to `-4`): an integer.
    /// An integer is its own floor, so `floor` of an integer division keeps its truncation. A
    /// number whose floor is past 64 bits (from `2^63` up, below `-2^63`) is an error on every
    /// store.
    pub fn floor(self) -> Self {
        Self(Term::Floor(Box::new(self.0)))
    }

    /// The lesser of this and `other`: numbers that may not be empty, since the stores treat an
    /// empty side differently. An integer beside a number makes a number.
    pub fn least(self, other: Expr) -> Self {
        Self(Term::Least(Box::new(self.0), Box::new(other.0)))
    }

    /// The length of this text or these bytes in bytes, never characters, so `"é"` is 2 on every
    /// store: an integer.
    pub fn byte_length(self) -> Self {
        Self(Term::ByteLength(Box::new(self.0)))
    }

    /// This, or `other` where this is empty.
    pub fn coalesce(self, other: Expr) -> Self {
        Self(Term::Coalesce(Box::new(self.0), Box::new(other.0)))
    }

    /// This, answered by [`Query::select`](super::Query::select) as the column `name`, which an
    /// order and a grouping name it by. Elsewhere the name changes nothing.
    ///
    /// A query is `Usage` when the name is not one a column could have (1 to 63 bytes, no
    /// control character, not starting with `coqui_db_`), or when it matches, letter case
    /// aside, a column of the table (an instant's `<column>_nsec` and the revision included) or
    /// another item's name: SQLite reads names without letter case, and would take one for the
    /// other.
    pub fn named(self, name: &str) -> Self {
        Self(Term::Named(Box::new(self.0), name.to_owned()))
    }

    fn aggregate(aggregate: Aggregate, of: Option<Expr>) -> Self {
        Self(Term::Aggregate(aggregate, of.map(|of| Box::new(of.0))))
    }

    /// How many rows a group holds: an integer, never empty.
    ///
    /// This and the other aggregates stand only in [`Query::select`](super::Query::select) and
    /// [`Query::having`](super::Query::having) (and in a grouped query's order); anywhere else
    /// they are `Usage`. A query answering one makes its rows groups: those of
    /// [`Query::group_by`](super::Query::group_by), or one group of every row the filter keeps.
    pub fn count() -> Self {
        Self::aggregate(Aggregate::Count, None)
    }

    /// How many different values `of` takes over a group's rows, empty values left out: an
    /// integer, never empty.
    pub fn count_distinct(of: Expr) -> Self {
        Self::aggregate(Aggregate::CountDistinct, Some(of))
    }

    /// How many of a group's rows have a value of `of`, that is, `of` not empty: an integer,
    /// never empty. It stands where [`count`](Self::count) does.
    pub fn count_values(of: Expr) -> Self {
        Self::aggregate(Aggregate::CountValues, Some(of))
    }

    /// The least value of `of` over a group's rows, empty values left out, in the order
    /// [`Order`](super::Order) sorts by (text and bytes by their bytes, an instant to the
    /// nanosecond, a time spec's seconds and nanoseconds compared together): of `of`'s kind, a
    /// boolean refused. Empty when every value is, and over no row of a query with no grouping.
    pub fn min(of: Expr) -> Self {
        Self::aggregate(Aggregate::Min, Some(of))
    }

    /// The greatest value of `of` over a group's rows: as [`min`](Self::min) otherwise.
    pub fn max(of: Expr) -> Self {
        Self::aggregate(Aggregate::Max, Some(of))
    }

    /// The mean of the numbers `of` takes over a group's rows, empty values left out: a number.
    /// An instant is refused, since its nanoseconds since 1970 are not exact as a real number.
    /// The mean of numbers that are not integers may differ in the last bit between stores,
    /// which add them up differently. Empty as [`min`](Self::min) is.
    pub fn avg(of: Expr) -> Self {
        Self::aggregate(Aggregate::Avg, Some(of))
    }

    /// The sum of the numbers `of` takes over a group's rows, empty values left out: an integer
    /// of integers, else a number. A sum of integers past 64 bits is an error on every store;
    /// SQLite adds in the order it reads the rows and fails when a partial sum passes them,
    /// even if the total would not (`MAX, 1, -1`), where PostgreSQL answers the total.
    /// Empty as [`min`](Self::min) is.
    pub fn sum(of: Expr) -> Self {
        Self::aggregate(Aggregate::Sum, Some(of))
    }

    /// The sum of the number column `column` over a row and every row before it in `order`,
    /// among the rows the query's filter keeps: an integer of integers, else a number.
    ///
    /// `order` is a cursor's: of columns that may not be empty, then the table's key columns it
    /// does not name, so each row has one place and ties between rows are broken the same way
    /// on every store. This stands only in [`Query::select`](super::Query::select) and
    /// [`Query::having`](super::Query::having), of a query neither grouped nor distinct;
    /// anywhere else it is `Usage`. In `having` it filters the rows after the sums are
    /// worked out, where `filter` chooses the rows they are worked out over.
    ///
    /// ```no_run
    /// # use coqui_db::records::{Expr, Filter, Order, Query, RecordTx, Table};
    /// # fn run(tx: &mut RecordTx<'_>, log: &Table<()>, budget: i64) -> coqui_db::Result<()> {
    /// // The latest lines of a conversation that fit in a budget of bytes, oldest first.
    /// let newest = Order::desc("at").then_desc("id");
    /// let before = Expr::running_sum("bytes", &newest).sub(Expr::column("bytes"));
    /// let lines: Vec<(i64, String)> = tx.select(
    ///     &Query::table(log)
    ///         .columns(&["id", "text"])
    ///         .filter(Filter::eq("conversation", "c1"))
    ///         .having(before.lt(Expr::value(budget)))
    ///         .order(Order::asc("at")),
    /// )?;
    /// # Ok(()) }
    /// ```
    pub fn running_sum(column: &str, order: &Order) -> Self {
        Self(Term::RunningSum(column.to_owned(), Box::new(order.clone())))
    }

    fn compare(self, op: Op, other: Expr) -> Filter {
        Filter(FilterNode::Expr(op, self.0, other.0))
    }

    /// Rows where this equals `other`. A comparison with an empty side is false.
    pub fn eq(self, other: Expr) -> Filter {
        self.compare(Op::Eq, other)
    }

    /// Rows where this differs from `other`.
    pub fn ne(self, other: Expr) -> Filter {
        self.compare(Op::Ne, other)
    }

    /// Rows where this is less than `other`.
    pub fn lt(self, other: Expr) -> Filter {
        self.compare(Op::Lt, other)
    }

    /// Rows where this is at most `other`.
    pub fn le(self, other: Expr) -> Filter {
        self.compare(Op::Le, other)
    }

    /// Rows where this is greater than `other`.
    pub fn gt(self, other: Expr) -> Filter {
        self.compare(Op::Gt, other)
    }

    /// Rows where this is at least `other`.
    pub fn ge(self, other: Expr) -> Filter {
        self.compare(Op::Ge, other)
    }
}

/// What an expression computes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Int,
    Real,
    Text,
    Bytes,
    Bool,
    Instant,
}

/// The kind a column of `kind` holds.
pub(crate) fn kind_of(kind: ColumnKind) -> Option<Kind> {
    Some(match kind {
        ColumnKind::Int => Kind::Int,
        ColumnKind::Real => Kind::Real,
        ColumnKind::Text => Kind::Text,
        ColumnKind::Bytes => Kind::Bytes,
        ColumnKind::Bool => Kind::Bool,
        ColumnKind::TimeSpec | ColumnKind::Timestamp => Kind::Instant,
        _ => return None,
    })
}

/// An expression checked against a table: each node's kind known, its constants gathered for
/// the executor.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Lowered {
    /// A number or an instant the executor computes.
    Const(Const, Kind),
    /// Text, bytes or a boolean given.
    Value(Value, Kind),
    Null(Kind),
    Column(String, ColumnKind),
    /// `left + right` or `left - right`, of `kind`.
    Arith(bool, Box<Lowered>, Box<Lowered>, Kind),
    /// `left * right`, or `left / right` when `true`, of `kind`, a number or an integer.
    Product(bool, Box<Lowered>, Box<Lowered>, Kind),
    /// The floor of a number, an integer.
    Floor(Box<Lowered>),
    /// The lesser of two numbers that may not be empty, of `kind`.
    Least(Box<Lowered>, Box<Lowered>, Kind),
    /// The length of text or bytes in bytes.
    ByteLength(Box<Lowered>),
    Coalesce(Box<Lowered>, Box<Lowered>, Kind),
}

impl Lowered {
    pub(crate) fn kind(&self) -> Kind {
        match self {
            Self::Const(_, kind)
            | Self::Value(_, kind)
            | Self::Null(kind)
            | Self::Arith(.., kind)
            | Self::Product(.., kind)
            | Self::Least(.., kind)
            | Self::Coalesce(.., kind) => *kind,
            Self::Floor(_) | Self::ByteLength(_) => Kind::Int,
            Self::Column(_, kind) => kind_of(*kind).unwrap_or(Kind::Bytes),
        }
    }

    fn constant(&self) -> Option<&Const> {
        match self {
            Self::Const(constant, _) => Some(constant),
            _ => None,
        }
    }
}

/// An expression checked, and whether it may be empty.
struct Checked {
    lowered: Lowered,
    nullable: bool,
}

fn refused(def: &Def, reason: impl core::fmt::Display) -> Error {
    Error::usage(format!("table {}: {reason}", def.name))
}

fn lower(def: &Def, term: &Term) -> Result<Checked> {
    Ok(match term {
        Term::Column(name) => {
            let kind = column_kind(def, name)?;
            if let Some(what) = kind.whole() {
                return Err(refused(
                    def,
                    format!("{what} column {name} is in no expression"),
                ));
            }
            let nullable = name != REVISION
                && def
                    .position(name)
                    .is_some_and(|index| def.columns[index].is_nullable());
            Checked {
                lowered: Lowered::Column(name.clone(), kind),
                nullable,
            }
        }
        Term::Value(value) => Checked {
            lowered: match value {
                Value::Null => {
                    return Err(refused(
                        def,
                        "an expression's value is never Null: Expr::null empties a column",
                    ));
                }
                Value::Int(number) => Lowered::Const(Const::Int(*number), Kind::Int),
                Value::Real(number) => Lowered::Const(Const::Real(*number), Kind::Real),
                Value::Text(_) => Lowered::Value(value.clone(), Kind::Text),
                Value::Bytes(_) => Lowered::Value(value.clone(), Kind::Bytes),
            },
            nullable: false,
        },
        Term::Null => Checked {
            lowered: Lowered::Null(Kind::Int),
            nullable: true,
        },
        Term::Duration(span) => {
            let nanos = i64::try_from(span.as_nanos())
                .map_err(|_| refused(def, "a duration is past the nanoseconds 64 bits hold"))?;
            Checked {
                lowered: Lowered::Const(Const::Int(nanos), Kind::Int),
                nullable: false,
            }
        }
        Term::Now => Checked {
            lowered: Lowered::Const(Const::Now, Kind::Instant),
            nullable: false,
        },
        Term::Add(left, right) | Term::Sub(left, right) => {
            let add = matches!(term, Term::Add(..));
            arith(def, add, lower(def, left)?, lower(def, right)?)?
        }
        Term::Named(inner, _) => lower(def, inner)?,
        // A grouped query answers each aggregate as a column before its expressions are
        // lowered, so one met here stands where no group is.
        Term::RunningSum(..) => {
            return Err(refused(
                def,
                "running_sum stands only in the select or having of a query neither grouped \
                 nor distinct",
            ));
        }
        Term::Aggregate(aggregate, _) => {
            return Err(refused(
                def,
                format!(
                    "{} is an aggregate, which stands only in a query's select, having or a \
                     grouped query's order, and never inside another aggregate",
                    aggregate.name()
                ),
            ));
        }
        Term::Mul(left, right) | Term::Div(left, right) => {
            let div = matches!(term, Term::Div(..));
            product(def, div, lower(def, left)?, lower(def, right)?)?
        }
        Term::Floor(inner) => {
            let inner = lower(def, inner)?;
            match inner.lowered.kind() {
                // An integer is its own floor.
                Kind::Int => inner,
                Kind::Real => Checked {
                    lowered: Lowered::Floor(Box::new(inner.lowered)),
                    nullable: inner.nullable,
                },
                kind => return Err(refused(def, format!("floor takes a number, not {kind:?}"))),
            }
        }
        Term::Least(left, right) => {
            let left = lower(def, left)?;
            let right = lower(def, right)?;
            if left.nullable || right.nullable {
                return Err(refused(
                    def,
                    "least compares two sides that may not be empty, and one may be: the stores \
                     treat an empty side differently",
                ));
            }
            let kind = numbers(def, "least", left.lowered.kind(), right.lowered.kind())?;
            Checked {
                lowered: Lowered::Least(Box::new(left.lowered), Box::new(right.lowered), kind),
                nullable: false,
            }
        }
        Term::ByteLength(inner) => {
            let inner = lower(def, inner)?;
            match inner.lowered.kind() {
                Kind::Text | Kind::Bytes => Checked {
                    lowered: Lowered::ByteLength(Box::new(inner.lowered)),
                    nullable: inner.nullable,
                },
                kind => {
                    return Err(refused(
                        def,
                        format!("byte_length takes text or bytes, not {kind:?}"),
                    ));
                }
            }
        }
        Term::Coalesce(left, right) => {
            let left = lower(def, left)?;
            let right = lower(def, right)?;
            let left_null = matches!(left.lowered, Lowered::Null(_));
            let (left_lowered, right_lowered) = unify(def, left.lowered, right.lowered)?;
            let kind = joined(def, left_lowered.kind(), right_lowered.kind())?;
            match (left_null, left.nullable) {
                (true, _) => Checked {
                    lowered: right_lowered,
                    nullable: right.nullable,
                },
                (false, false) => Checked {
                    lowered: left_lowered,
                    nullable: false,
                },
                (false, true) => Checked {
                    lowered: Lowered::Coalesce(
                        Box::new(left_lowered),
                        Box::new(right_lowered),
                        kind,
                    ),
                    nullable: right.nullable,
                },
            }
        }
    })
}

/// `left` and `right` of one kind: text given beside an instant read as an instant, an empty
/// one taking the other's kind.
fn unify(def: &Def, left: Lowered, right: Lowered) -> Result<(Lowered, Lowered)> {
    let (left_kind, right_kind) = (left.kind(), right.kind());
    Ok(match (&left, &right) {
        (Lowered::Null(_), _) => (Lowered::Null(right_kind), right),
        (_, Lowered::Null(_)) => (left, Lowered::Null(left_kind)),
        _ if left_kind == Kind::Instant => (left, fit(def, right, Kind::Instant)?),
        _ if right_kind == Kind::Instant => (fit(def, left, Kind::Instant)?, right),
        _ if left_kind == Kind::Bool => (left, fit(def, right, Kind::Bool)?),
        _ if right_kind == Kind::Bool => (fit(def, left, Kind::Bool)?, right),
        _ => (left, right),
    })
}

/// The kind two sides of one comparison or `coalesce` make.
fn joined(def: &Def, left: Kind, right: Kind) -> Result<Kind> {
    match (left, right) {
        (left, right) if left == right => Ok(left),
        (Kind::Int | Kind::Real, Kind::Int | Kind::Real) => Ok(Kind::Real),
        _ => Err(refused(
            def,
            format!("an expression puts {left:?} beside {right:?}, which do not compare"),
        )),
    }
}

fn arith(def: &Def, add: bool, left: Checked, right: Checked) -> Result<Checked> {
    let nullable = left.nullable || right.nullable;
    let instant_text = |lowered: &Lowered| matches!(lowered, Lowered::Value(Value::Text(_), _));
    let mut left_lowered = left.lowered;
    let mut right_lowered = right.lowered;
    // Text beside an instant or a duration is an instant.
    if instant_text(&left_lowered) && matches!(right_lowered.kind(), Kind::Int | Kind::Instant) {
        left_lowered = fit(def, left_lowered, Kind::Instant)?;
    }
    if instant_text(&right_lowered) && left_lowered.kind() == Kind::Instant {
        right_lowered = fit(def, right_lowered, Kind::Instant)?;
    }
    let kind = match (left_lowered.kind(), right_lowered.kind()) {
        (Kind::Instant, Kind::Int) => Kind::Instant,
        (Kind::Int, Kind::Instant) if add => Kind::Instant,
        (Kind::Instant, Kind::Instant) if !add => Kind::Int,
        (Kind::Int, Kind::Int) => Kind::Int,
        (Kind::Int | Kind::Real, Kind::Int | Kind::Real) => Kind::Real,
        (Kind::Instant, Kind::Real) | (Kind::Real, Kind::Instant) => {
            return Err(refused(
                def,
                "an instant moves by an integer of nanoseconds (Expr::duration), never a real \
                 number, which cannot hold them exactly",
            ));
        }
        (left, right) => {
            let op = if add { "plus" } else { "minus" };
            return Err(refused(
                def,
                format!("an expression of {left:?} {op} {right:?} has no meaning"),
            ));
        }
    };
    // An instant is kept on the left, the integer it moves by on the right.
    if kind == Kind::Instant && left_lowered.kind() == Kind::Int {
        core::mem::swap(&mut left_lowered, &mut right_lowered);
    }
    let lowered = match (left_lowered.constant(), right_lowered.constant()) {
        (Some(left), Some(right)) => {
            let (left, right) = (Box::new(left.clone()), Box::new(right.clone()));
            Lowered::Const(
                if add {
                    Const::Add(left, right)
                } else {
                    Const::Sub(left, right)
                },
                kind,
            )
        }
        _ => Lowered::Arith(add, Box::new(left_lowered), Box::new(right_lowered), kind),
    };
    Ok(Checked { lowered, nullable })
}

/// The kind two numbers make under `what`: an integer of two integers, else a number.
fn numbers(def: &Def, what: &str, left: Kind, right: Kind) -> Result<Kind> {
    match (left, right) {
        (Kind::Int, Kind::Int) => Ok(Kind::Int),
        (Kind::Int | Kind::Real, Kind::Int | Kind::Real) => Ok(Kind::Real),
        (Kind::Instant, _) | (_, Kind::Instant) => Err(refused(
            def,
            format!(
                "{what} takes numbers, and an instant is only moved by an integer of nanoseconds \
                 (add or sub)"
            ),
        )),
        (left, right) => Err(refused(
            def,
            format!("{what} takes numbers, not {left:?} and {right:?}"),
        )),
    }
}

fn product(def: &Def, div: bool, left: Checked, right: Checked) -> Result<Checked> {
    let what = if div { "div" } else { "mul" };
    let kind = numbers(def, what, left.lowered.kind(), right.lowered.kind())?;
    // A division by zero is empty, so only a divisor given as a value other than zero keeps the
    // quotient from being empty.
    let nonzero = matches!(
        right.lowered,
        Lowered::Const(Const::Int(number), _) if number != 0
    ) || matches!(
        right.lowered,
        Lowered::Const(Const::Real(number), _) if number != 0.0
    );
    Ok(Checked {
        nullable: left.nullable || right.nullable || (div && !nonzero),
        lowered: Lowered::Product(div, Box::new(left.lowered), Box::new(right.lowered), kind),
    })
}

/// `lowered` as a value of `want`, or `Usage`.
fn fit(def: &Def, lowered: Lowered, want: Kind) -> Result<Lowered> {
    let kind = lowered.kind();
    Ok(match (lowered, want) {
        (Lowered::Null(_), want) => Lowered::Null(want),
        (Lowered::Value(Value::Text(text), _), Kind::Instant) => {
            let at = text.parse::<Timestamp>().map_err(|_| {
                refused(
                    def,
                    "an instant is given as a Timestamp or RFC 3339 text, and this text is \
                     neither",
                )
            })?;
            Lowered::Const(Const::At(at), Kind::Instant)
        }
        (Lowered::Const(Const::Int(flag @ (0 | 1)), _), Kind::Bool) => {
            Lowered::Value(Value::Int(flag), Kind::Bool)
        }
        (lowered, Kind::Real) if kind == Kind::Int => lowered,
        (lowered, want) if kind == want => lowered,
        (_, want) => {
            let hint = if want == Kind::Instant {
                ": give a Timestamp or RFC 3339 text, an instant column, or now()"
            } else {
                ""
            };
            return Err(refused(
                def,
                format!("an expression of {kind:?} stands where {want:?} is needed{hint}"),
            ));
        }
    })
}

/// `term` as the value of column `index` of `def`: of the column's kind, and never empty unless
/// `may_be_empty`.
pub(crate) fn check_set(
    def: &Def,
    index: usize,
    term: &Term,
    may_be_empty: bool,
) -> Result<Lowered> {
    let column = &def.columns[index];
    let want = kind_of(column.kind()).ok_or_else(|| {
        refused(
            def,
            format!(
                "nested column {} is not set from an expression: put the record",
                column.name()
            ),
        )
    })?;
    let checked = lower(def, term)?;
    if checked.nullable && !may_be_empty {
        return Err(refused(
            def,
            format!(
                "column {} may not be empty, and its expression may be",
                column.name()
            ),
        ));
    }
    fit(def, checked.lowered, want).map_err(|_| {
        refused(
            def,
            format!(
                "column {} holds {want:?}, and its expression is of another kind",
                column.name()
            ),
        )
    })
}

/// `term` as a key to sort by, and whether it may be empty: it reads a column, since a
/// constant orders nothing.
pub(crate) fn check_order(def: &Def, term: &Term) -> Result<(Lowered, bool)> {
    // An aggregate reads its group's rows; out of a group, lowering refuses it.
    let mut reads_column = false;
    term.visit(&mut |term| {
        reads_column |= matches!(
            term,
            Term::Column(_) | Term::Aggregate(..) | Term::RunningSum(..)
        );
    });
    if !reads_column {
        return Err(refused(
            def,
            "an order's expression reads a column: a constant orders nothing",
        ));
    }
    let checked = lower(def, term)?;
    Ok((checked.lowered, checked.nullable))
}

/// `term` as a column a query answers, and whether it may be empty.
pub(crate) fn check_output(def: &Def, term: &Term) -> Result<(Lowered, bool)> {
    let checked = lower(def, term)?;
    if matches!(checked.lowered, Lowered::Null(_)) {
        return Err(refused(
            def,
            "a query answers no Expr::null: it only empties a column in update_where",
        ));
    }
    Ok((checked.lowered, checked.nullable))
}

/// The column kind an answer of `lowered` reads as: a column's own, else its kind, an instant
/// as a time spec's seconds and nanoseconds.
pub(crate) fn output_kind(lowered: &Lowered) -> ColumnKind {
    match lowered {
        Lowered::Column(_, kind) => *kind,
        other => match other.kind() {
            Kind::Int => ColumnKind::Int,
            Kind::Real => ColumnKind::Real,
            Kind::Text => ColumnKind::Text,
            Kind::Bytes => ColumnKind::Bytes,
            Kind::Bool => ColumnKind::Bool,
            Kind::Instant => ColumnKind::TimeSpec,
        },
    }
}

/// The two sides of a comparison, checked and of one kind.
pub(crate) fn check_compare(def: &Def, left: &Term, right: &Term) -> Result<(Lowered, Lowered)> {
    let left = lower(def, left)?;
    let right = lower(def, right)?;
    if matches!(left.lowered, Lowered::Null(_)) || matches!(right.lowered, Lowered::Null(_)) {
        return Err(refused(
            def,
            "a comparison with Expr::null is never true: an empty column is Filter::is_null",
        ));
    }
    let (left, right) = unify(def, left.lowered, right.lowered)?;
    joined(def, left.kind(), right.kind())?;
    Ok((left, right))
}

/// Renders checked expressions for one store, their parameters pushed onto `params`.
pub(crate) struct Render<'a> {
    pub(crate) dialect: Dialect,
    pub(crate) params: &'a mut Vec<Param>,
}

pub(crate) fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

impl Render<'_> {
    fn postgres(&self) -> bool {
        self.dialect == Dialect::Postgres
    }

    fn push(&mut self, param: Param) -> String {
        self.params.push(param);
        format!("${}", self.params.len())
    }

    /// A constant's part as a parameter, cast where PostgreSQL could not infer its type.
    pub(crate) fn constant(&mut self, constant: &Const, part: Part, kind: Kind) -> String {
        let place = self.push(Param::Const(constant.clone(), part));
        if !self.postgres() {
            return place;
        }
        match part {
            Part::PostgresFloor | Part::PostgresCeil => format!("{place}::text::timestamptz"),
            Part::Whole if kind == Kind::Real => format!("{place}::float8"),
            _ => format!("{place}::int8"),
        }
    }

    /// An expression that is not an instant.
    pub(crate) fn scalar(&mut self, lowered: &Lowered) -> String {
        match lowered {
            Lowered::Const(constant, kind) => self.constant(constant, Part::Whole, *kind),
            Lowered::Value(value, _) => self.push(Param::Value(value.clone())),
            Lowered::Null(_) => "NULL".to_owned(),
            Lowered::Column(name, _) => quote(name),
            // Only an instant minus an instant answers a number: their nanoseconds apart.
            Lowered::Arith(_, left, right, _) if left.kind() == Kind::Instant => {
                let (left_seconds, left_nanos) = self.pair(left);
                let (right_seconds, right_nanos) = self.pair(right);
                format!(
                    "(({left_seconds} - {right_seconds}) * 1000000000 + ({left_nanos} - \
                     {right_nanos}))"
                )
            }
            Lowered::Arith(add, left, right, _) => {
                let op = if *add { "+" } else { "-" };
                format!("({} {op} {})", self.scalar(left), self.scalar(right))
            }
            Lowered::Product(false, left, right, _) => {
                format!("({} * {})", self.scalar(left), self.scalar(right))
            }
            // PostgreSQL refuses a division by zero, which SQLite answers as empty.
            Lowered::Product(true, left, right, _) if self.postgres() => {
                format!(
                    "({} / NULLIF({}, 0))",
                    self.scalar(left),
                    self.scalar(right)
                )
            }
            // SQLite answers the one quotient of integers past 64 bits, the least integer over
            // -1, as a real; `abs` of the least integer fails, as PostgreSQL does. A divisor
            // given as another value needs no guard.
            Lowered::Product(true, left, right, Kind::Int) if !matches!(**right, Lowered::Const(Const::Int(number), _) if number != -1) =>
            {
                let (left, right) = (self.scalar(left), self.scalar(right));
                format!(
                    "(CASE WHEN {left} = {LEAST_INT} AND {right} = -1 THEN abs({left}) ELSE \
                     ({left} / {right}) END)"
                )
            }
            Lowered::Product(true, left, right, _) => {
                format!("({} / {})", self.scalar(left), self.scalar(right))
            }
            Lowered::Floor(inner) => {
                let inner = self.scalar(inner);
                if self.postgres() {
                    format!("floor({inner})::int8")
                } else {
                    // The bundled SQLite has no floor(); a cast truncates toward zero, and one
                    // less where that went up. A cast past 64 bits saturates, so a number
                    // outside them fails instead, through `abs` of the least integer.
                    let cast = format!("CAST({inner} AS INTEGER)");
                    format!(
                        "(CASE WHEN {inner} >= 9223372036854775808.0 OR {inner} < \
                         -9223372036854775808.0 THEN abs({LEAST_INT} + ({cast} - {cast})) ELSE \
                         ({cast} - ({inner} < {cast})) END)"
                    )
                }
            }
            Lowered::Least(left, right, kind) => {
                let (left, right) = (self.real(left, *kind), self.real(right, *kind));
                if self.postgres() {
                    format!("LEAST({left}, {right})")
                } else {
                    format!("min({left}, {right})")
                }
            }
            Lowered::ByteLength(inner) => {
                let inner = self.typed(inner);
                if self.postgres() {
                    format!("octet_length({inner})")
                } else {
                    format!("length(CAST({inner} AS BLOB))")
                }
            }
            Lowered::Coalesce(left, right, _) => {
                format!("COALESCE({}, {})", self.scalar(left), self.scalar(right))
            }
        }
    }

    /// `lowered` where a number of `kind` is wanted: SQLite's `min` answers whichever side is
    /// least as it is, so an integer side beside a number is made a number first.
    fn real(&mut self, lowered: &Lowered, kind: Kind) -> String {
        let text = self.scalar(lowered);
        if kind == Kind::Real && lowered.kind() == Kind::Int && !self.postgres() {
            format!("CAST({text} AS REAL)")
        } else {
            text
        }
    }

    /// The SQL columns answering an expression that is not a column: an instant as its seconds
    /// and nanoseconds, a number made one on SQLite, where an integer side can leave it one.
    pub(crate) fn output(&mut self, lowered: &Lowered) -> Vec<String> {
        match lowered.kind() {
            Kind::Instant => {
                let (seconds, nanoseconds) = self.pair(lowered);
                vec![seconds, nanoseconds]
            }
            Kind::Real if !self.postgres() => {
                vec![format!("CAST({} AS REAL)", self.scalar(lowered))]
            }
            _ => vec![self.typed(lowered)],
        }
    }

    /// `lowered` with its type said where PostgreSQL could not infer a parameter's.
    pub(crate) fn typed(&mut self, lowered: &Lowered) -> String {
        let text = self.scalar(lowered);
        match lowered {
            Lowered::Value(_, Kind::Text) if self.postgres() => format!("{text}::text"),
            Lowered::Value(_, Kind::Bytes) if self.postgres() => format!("{text}::bytea"),
            _ => text,
        }
    }

    /// An integer of nanoseconds as its whole seconds, floored, and the nanoseconds after them;
    /// negated when `negate`.
    fn split(&mut self, by: &Lowered, negate: bool) -> (String, String) {
        if let Lowered::Const(constant, kind) = by {
            let constant = negated(constant, negate);
            return (
                self.constant(&constant, Part::SplitSeconds, *kind),
                self.constant(&constant, Part::SplitNanoseconds, *kind),
            );
        }
        let mut by = self.scalar(by);
        if negate {
            by = format!("(-{by})");
        }
        let nanos = format!("((({by} % 1000000000) + 1000000000) % 1000000000)");
        (format!("(({by} - {nanos}) / 1000000000)"), nanos)
    }

    /// An integer of nanoseconds as whole microseconds, floored; negated when `negate`.
    fn micros(&mut self, by: &Lowered, negate: bool) -> String {
        if let Lowered::Const(constant, kind) = by {
            return self.constant(&negated(constant, negate), Part::SplitMicros, *kind);
        }
        let mut by = self.scalar(by);
        if negate {
            by = format!("(-{by})");
        }
        format!("(({by} - ((({by} % 1000) + 1000) % 1000)) / 1000)")
    }

    /// An instant as its whole seconds since 1970, floored, and the nanoseconds after them.
    pub(crate) fn pair(&mut self, lowered: &Lowered) -> (String, String) {
        match lowered {
            Lowered::Column(name, ColumnKind::TimeSpec) => {
                (quote(name), quote(&nanoseconds_column(name)))
            }
            Lowered::Column(name, _) if self.postgres() => {
                let column = quote(name);
                (
                    format!("floor(extract(epoch FROM {column}))::int8"),
                    format!("(extract(microseconds FROM {column})::int8 % 1000000 * 1000)"),
                )
            }
            Lowered::Column(name, _) => {
                let column = quote(name);
                let below = format!("((({column} % 1000000) + 1000000) % 1000000)");
                (
                    format!("(({column} - {below}) / 1000000)"),
                    format!("({below} * 1000)"),
                )
            }
            Lowered::Const(constant, kind) => (
                self.constant(constant, Part::Seconds, *kind),
                self.constant(constant, Part::Nanoseconds, *kind),
            ),
            Lowered::Arith(add, at, by, _) => {
                let (seconds, nanos) = self.pair(at);
                let (by_seconds, by_nanos) = self.split(by, !add);
                (
                    format!("({seconds} + {by_seconds} + ({nanos} + {by_nanos}) / 1000000000)"),
                    format!("(({nanos} + {by_nanos}) % 1000000000)"),
                )
            }
            Lowered::Coalesce(left, right, _) => {
                let (left_seconds, left_nanos) = self.pair(left);
                let (right_seconds, right_nanos) = self.pair(right);
                (
                    format!("COALESCE({left_seconds}, {right_seconds})"),
                    format!("COALESCE({left_nanos}, {right_nanos})"),
                )
            }
            // Only instants reach here; the rest answer no instant.
            Lowered::Null(_)
            | Lowered::Value(..)
            | Lowered::Product(..)
            | Lowered::Floor(_)
            | Lowered::Least(..)
            | Lowered::ByteLength(_) => ("NULL".to_owned(), "NULL".to_owned()),
        }
    }

    /// An instant in the store's own type: PostgreSQL's `timestamptz`, SQLite's integer of
    /// microseconds since 1970, floored.
    pub(crate) fn native(&mut self, lowered: &Lowered) -> String {
        let postgres = self.postgres();
        match lowered {
            Lowered::Column(name, ColumnKind::Timestamp) => quote(name),
            Lowered::Column(..) => {
                let (seconds, nanos) = self.pair(lowered);
                if postgres {
                    // Exact: a whole number of seconds below 2^53 is a double as it is.
                    format!(
                        "(to_timestamp({seconds}) + ({nanos} / 1000) * interval '1 microsecond')"
                    )
                } else {
                    format!("({seconds} * 1000000 + {nanos} / 1000)")
                }
            }
            Lowered::Const(constant, kind) => {
                let part = if postgres {
                    Part::PostgresFloor
                } else {
                    Part::MicrosFloor
                };
                self.constant(constant, part, *kind)
            }
            Lowered::Arith(add, at, by, _) => {
                let at = self.native(at);
                let micros = self.micros(by, !add);
                if postgres {
                    format!("({at} + {micros} * interval '1 microsecond')")
                } else {
                    format!("({at} + {micros})")
                }
            }
            Lowered::Coalesce(left, right, _) => {
                format!("COALESCE({}, {})", self.native(left), self.native(right))
            }
            // Only instants reach here; the rest answer no instant.
            Lowered::Null(_)
            | Lowered::Value(..)
            | Lowered::Product(..)
            | Lowered::Floor(_)
            | Lowered::Least(..)
            | Lowered::ByteLength(_)
                if postgres =>
            {
                "NULL::timestamptz".to_owned()
            }
            Lowered::Null(_)
            | Lowered::Value(..)
            | Lowered::Product(..)
            | Lowered::Floor(_)
            | Lowered::Least(..)
            | Lowered::ByteLength(_) => "NULL".to_owned(),
        }
    }

    /// A comparison of two checked sides of one kind. A column against a constant instant
    /// compares as the column's own values do, so an index on the column serves it.
    pub(crate) fn compare(&mut self, op: Op, left: &Lowered, right: &Lowered) -> String {
        if left.kind() != Kind::Instant {
            return format!(
                "{} {} {}",
                self.scalar(left),
                symbol(op),
                self.scalar(right)
            );
        }
        match (left, right) {
            (Lowered::Column(name, kind), Lowered::Const(constant, _)) => {
                self.column_against(name, *kind, op, constant)
            }
            (Lowered::Const(constant, _), Lowered::Column(name, kind)) => {
                self.column_against(name, *kind, flipped(op), constant)
            }
            _ => {
                let (left_seconds, left_nanos) = self.pair(left);
                let (right_seconds, right_nanos) = self.pair(right);
                let equal =
                    format!("({left_seconds} = {right_seconds} AND {left_nanos} = {right_nanos})");
                match op {
                    Op::Eq => equal,
                    Op::Ne => format!("NOT {equal}"),
                    op => format!(
                        "({left_seconds}, {left_nanos}) {} ({right_seconds}, {right_nanos})",
                        symbol(op)
                    ),
                }
            }
        }
    }

    /// The instant column `name` against a constant instant. A `Timestamp` keeps microseconds:
    /// below a finer instant is at most its floor, above it is past its floor, and equal to it
    /// is nothing, so each comparison is against the floor or the ceiling.
    fn column_against(&mut self, name: &str, kind: ColumnKind, op: Op, constant: &Const) -> String {
        let column = quote(name);
        if kind == ColumnKind::TimeSpec {
            let seconds = self.constant(constant, Part::Seconds, Kind::Instant);
            let nanos = self.constant(constant, Part::Nanoseconds, Kind::Instant);
            let below = quote(&nanoseconds_column(name));
            return match op {
                Op::Eq => format!("({column} = {seconds} AND {below} = {nanos})"),
                Op::Ne => format!("NOT ({column} = {seconds} AND {below} = {nanos})"),
                op => format!("({column}, {below}) {} ({seconds}, {nanos})", symbol(op)),
            };
        }
        let (floor, ceil) = if self.postgres() {
            (Part::PostgresFloor, Part::PostgresCeil)
        } else {
            (Part::MicrosFloor, Part::MicrosCeil)
        };
        let mut bound = |part| self.constant(constant, part, Kind::Instant);
        match op {
            Op::Lt => format!("{column} < {}", bound(ceil)),
            Op::Le => format!("{column} <= {}", bound(floor)),
            Op::Gt => format!("{column} > {}", bound(floor)),
            Op::Ge => format!("{column} >= {}", bound(ceil)),
            Op::Eq => format!(
                "({column} >= {} AND {column} <= {})",
                bound(ceil),
                bound(floor)
            ),
            Op::Ne => format!(
                "({column} < {} OR {column} > {})",
                bound(ceil),
                bound(floor)
            ),
        }
    }
}

fn negated(constant: &Const, negate: bool) -> Const {
    if negate {
        Const::Sub(Box::new(Const::Int(0)), Box::new(constant.clone()))
    } else {
        constant.clone()
    }
}

pub(crate) fn symbol(op: Op) -> &'static str {
    match op {
        Op::Eq => "=",
        Op::Ne => "<>",
        Op::Lt => "<",
        Op::Le => "<=",
        Op::Gt => ">",
        Op::Ge => ">=",
    }
}

fn flipped(op: Op) -> Op {
    match op {
        Op::Lt => Op::Gt,
        Op::Le => Op::Ge,
        Op::Gt => Op::Lt,
        Op::Ge => Op::Le,
        op => op,
    }
}
