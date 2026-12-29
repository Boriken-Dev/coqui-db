// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The order of the rows a query answers: keys, each a column or an expression, ascending or
//! descending, with empty values first or last, then the table's key so the order is total.

#![cfg_attr(
    not(any(feature = "sqlite", feature = "postgres")),
    allow(dead_code, reason = "only a store sorts")
)]

use super::expr::{self, Expr, Term};
use super::filter::column_kind;
use super::table::{ColumnKind, Def, REVISION};
use crate::error::{Error, Result};
use crate::value::Value;

/// The order of the rows a query answers: keys, each a column (or [`REVISION`](super::REVISION))
/// or an [`Expr`] over the row, ascending or descending, then the table's key columns the order
/// does not name, ascending, so the order is the same every time.
///
/// An empty value comes first ascending and last descending, unless
/// [`empty_first`](Self::empty_first) or [`empty_last`](Self::empty_last) says otherwise for a
/// key. [`reversed`](Self::reversed) is the exact reverse, the key columns added at the end
/// included, which is how a page is read backwards with [`Filter::past`](super::Filter::past).
/// Text and bytes sort by their bytes on every store.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[must_use]
pub struct Order {
    pub(crate) keys: Vec<Key>,
    /// Whether the key columns added to make the order total run descending.
    pub(crate) tie_descending: bool,
}

/// One key of an order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Key {
    pub(crate) by: By,
    pub(crate) descending: bool,
    /// Where empty values go when the order says: first (`true`) or last.
    pub(crate) empty: Option<bool>,
}

impl Key {
    /// A key whose empty values come first or not: kept only where that is not the default for
    /// its direction, so two keys that sort alike are equal.
    fn placed(by: By, descending: bool, first: bool) -> Self {
        Self {
            by,
            descending,
            empty: (first == descending).then_some(first),
        }
    }

    /// Whether empty values come first: as said, else first ascending and last descending.
    pub(crate) fn empty_first(&self) -> bool {
        self.empty.unwrap_or(!self.descending)
    }
}

/// What a key sorts by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum By {
    Column(String),
    Expr(Sortable),
}

/// An expression a key sorts by, equal to another of the same shape, a real number by its bits,
/// so an order always equals itself.
#[derive(Debug, Clone)]
pub(crate) struct Sortable(pub(crate) Term);

impl PartialEq for Sortable {
    fn eq(&self, other: &Self) -> bool {
        same(&self.0, &other.0)
    }
}

impl Eq for Sortable {}

fn same(left: &Term, right: &Term) -> bool {
    match (left, right) {
        (Term::Value(Value::Real(a)), Term::Value(Value::Real(b))) => a.to_bits() == b.to_bits(),
        (Term::Add(a, b), Term::Add(c, d))
        | (Term::Sub(a, b), Term::Sub(c, d))
        | (Term::Mul(a, b), Term::Mul(c, d))
        | (Term::Div(a, b), Term::Div(c, d))
        | (Term::Least(a, b), Term::Least(c, d))
        | (Term::Coalesce(a, b), Term::Coalesce(c, d)) => same(a, c) && same(b, d),
        (Term::Floor(a), Term::Floor(b)) | (Term::ByteLength(a), Term::ByteLength(b)) => same(a, b),
        (Term::Named(a, x), Term::Named(b, y)) => x == y && same(a, b),
        (Term::Aggregate(a, Some(x)), Term::Aggregate(b, Some(y))) => a == b && same(x, y),
        _ => left == right,
    }
}

/// A column of a cursor: a key of the order, or a key column the order does not name.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CursorKey {
    pub(crate) column: String,
    pub(crate) kind: ColumnKind,
    pub(crate) descending: bool,
}

impl Order {
    /// By key, ascending.
    pub fn by_key() -> Self {
        Self::default()
    }

    /// By `column`, ascending.
    pub fn asc(column: &str) -> Self {
        Self::by_key().then_asc(column)
    }

    /// By `column`, descending.
    pub fn desc(column: &str) -> Self {
        Self::by_key().then_desc(column)
    }

    /// Then by `column`, ascending.
    pub fn then_asc(self, column: &str) -> Self {
        self.then(By::Column(column.to_owned()), false)
    }

    /// Then by `column`, descending.
    pub fn then_desc(self, column: &str) -> Self {
        self.then(By::Column(column.to_owned()), true)
    }

    /// By `expr`, worked out for each row, ascending. An expression reads at least one column.
    pub fn asc_by(expr: Expr) -> Self {
        Self::by_key().then_asc_by(expr)
    }

    /// By `expr`, descending.
    pub fn desc_by(expr: Expr) -> Self {
        Self::by_key().then_desc_by(expr)
    }

    /// Then by `expr`, ascending.
    pub fn then_asc_by(self, expr: Expr) -> Self {
        self.then(by_expr(expr), false)
    }

    /// Then by `expr`, descending.
    pub fn then_desc_by(self, expr: Expr) -> Self {
        self.then(by_expr(expr), true)
    }

    /// Empty values of the last key added come first, whatever its direction. On an order of no
    /// key it changes nothing.
    pub fn empty_first(self) -> Self {
        self.placed(true)
    }

    /// Empty values of the last key added come last, whatever its direction.
    pub fn empty_last(self) -> Self {
        self.placed(false)
    }

    /// The reverse of this order: every key's direction and empty placement turned around, and
    /// the key columns added at the end descending. Reversed twice, it equals this order.
    pub fn reversed(&self) -> Self {
        Self {
            keys: self
                .keys
                .iter()
                .map(|key| Key::placed(key.by.clone(), !key.descending, !key.empty_first()))
                .collect(),
            tie_descending: !self.tie_descending,
        }
    }

    fn then(mut self, by: By, descending: bool) -> Self {
        self.keys.push(Key {
            by,
            descending,
            empty: None,
        });
        self
    }

    fn placed(mut self, first: bool) -> Self {
        if let Some(key) = self.keys.last_mut() {
            *key = Key::placed(key.by.clone(), key.descending, first);
        }
        self
    }

    /// Whether a key of the order is the column `name`.
    pub(crate) fn names(&self, name: &str) -> bool {
        self.keys
            .iter()
            .any(|key| matches!(&key.by, By::Column(column) if column == name))
    }

    /// The positions of `def`'s key columns the order does not name: what is added to make it
    /// total.
    pub(crate) fn tie(&self, def: &Def) -> Vec<usize> {
        def.key
            .iter()
            .copied()
            .filter(|index| !self.names(def.columns[*index].name()))
            .collect()
    }

    /// Refuses an order `def` cannot sort by, before anything is sent.
    pub(crate) fn check(&self, def: &Def) -> Result<()> {
        for key in &self.keys {
            match &key.by {
                By::Column(column) => {
                    if let Some(what) = column_kind(def, column)?.whole() {
                        return Err(Error::usage(format!(
                            "table {}: {what} column {column} has no order",
                            def.name
                        )));
                    }
                }
                By::Expr(Sortable(term)) => {
                    expr::check_order(def, term)?;
                }
            }
        }
        Ok(())
    }

    /// Refuses an order of a query's answer other than by the columns `names` it answers: a
    /// distinct or a compound query sorts its rows by what they hold.
    pub(crate) fn check_answer(&self, names: &[String], what: &str) -> Result<()> {
        for key in &self.keys {
            match &key.by {
                By::Column(column) if names.contains(column) => {}
                By::Column(column) => {
                    return Err(Error::usage(format!(
                        "{what} is ordered by the columns it answers, and {column} is not one"
                    )));
                }
                By::Expr(_) => {
                    return Err(Error::usage(format!(
                        "{what} is ordered by the columns it answers, never an expression"
                    )));
                }
            }
        }
        Ok(())
    }

    /// The columns a cursor over this order holds, in order: its keys, then the key columns of
    /// `def` it does not name. Each is a column that may not be empty.
    pub(crate) fn cursor_keys(&self, def: &Def) -> Result<Vec<CursorKey>> {
        let mut keys = Vec::with_capacity(self.keys.len() + def.key.len());
        let mut add = |column: &str, descending: bool| -> Result<()> {
            let kind = column_kind(def, column)?;
            if let Some(what) = kind.whole() {
                return Err(Error::usage(format!(
                    "table {}: {what} column {column} has no order",
                    def.name
                )));
            }
            if nullable(def, column) {
                return Err(Error::usage(format!(
                    "table {}: a cursor's columns may not be empty, and {column} may be",
                    def.name
                )));
            }
            keys.push(CursorKey {
                column: column.to_owned(),
                kind,
                descending,
            });
            Ok(())
        };
        for key in &self.keys {
            match &key.by {
                By::Column(column) => add(column, key.descending)?,
                By::Expr(_) => {
                    return Err(Error::usage(format!(
                        "table {}: a cursor follows an order of columns, and this one sorts by \
                         an expression",
                        def.name
                    )));
                }
            }
        }
        for index in self.tie(def) {
            add(def.columns[index].name(), self.tie_descending)?;
        }
        Ok(keys)
    }
}

/// An expression to sort by; a plain column is the column.
fn by_expr(expr: Expr) -> By {
    match expr.0 {
        Term::Column(name) => By::Column(name),
        term => By::Expr(Sortable(term)),
    }
}

/// Whether the column `name` of `def` may be empty; the revision never is.
pub(crate) fn nullable(def: &Def, name: &str) -> bool {
    name != REVISION
        && def
            .position(name)
            .is_some_and(|index| def.columns[index].is_nullable())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reversed_turns_every_key_and_the_tie_around() {
        let order = Order::asc("a").then_desc("b").empty_first();
        let back = order.reversed();
        let placed = |order: &Order| -> Vec<(bool, bool)> {
            order
                .keys
                .iter()
                .map(|key| (key.descending, key.empty_first()))
                .collect()
        };
        assert_eq!(placed(&order), [(false, true), (true, true)]);
        assert_eq!(placed(&back), [(true, false), (false, false)]);
        assert!(back.tie_descending);
        let again = back.reversed();
        assert_eq!(placed(&again), placed(&order));
        assert!(!again.tie_descending);
        assert_eq!(Order::asc_by(Expr::column("a")), Order::asc("a"));
        let real = Order::asc_by(Expr::column("a").add(Expr::value(f64::NAN)));
        assert_eq!(real, real.clone(), "an order equals itself");
        for order in [
            Order::by_key(),
            Order::asc("a"),
            Order::desc("a").then_asc("b").empty_first(),
            Order::desc("a").empty_last(),
            Order::asc_by(Expr::column("a").add(Expr::value(1))).empty_last(),
            real,
        ] {
            assert_eq!(order.reversed().reversed(), order, "{order:?}");
        }
        assert_eq!(
            Order::desc("a").empty_last(),
            Order::desc("a"),
            "a placement that is the default is no placement"
        );
    }
}
