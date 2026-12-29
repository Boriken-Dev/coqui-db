// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A grouped read of one table, checked: the rows with the expressions a grouping names, the
//! groups with each aggregate as a column of their own, and the answer over those columns.
//! Pure: a query in, its levels out, so the text of each is written by name and a `GROUP BY`
//! never repeats an expression (PostgreSQL tells `$1` from `$5`, and reads a name as an input
//! column before an output one). A read with running sums is checked here too: the rows with
//! each sum a column, and the answer over them.

#![cfg_attr(
    not(any(feature = "sqlite", feature = "postgres")),
    allow(dead_code, reason = "only a store runs a query")
)]

use super::expr::{self, Aggregate, Kind, Lowered, Term};
use super::filter::{Filter, Node};
use super::order::{By, Order, Sortable};
use super::query::{Output, Select};
use super::table::{
    Column, ColumnKind, Def, RESERVED, REVISION, check_name, is_instant, nanoseconds_column,
};
use crate::dialect::Dialect;
use crate::error::{Error, Result};

/// A grouped read, as three levels: rows, groups and the answer.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Grouped {
    /// The table with the named expressions the grouping computes per row, as columns.
    pub(crate) rows: Def,
    /// Those expressions, by name.
    pub(crate) computed: Vec<(String, Term)>,
    /// The columns of `rows` the groups are made by; none for one group of every row.
    pub(crate) keys: Vec<String>,
    /// Each aggregate, the column of the groups it is answered in.
    pub(crate) lifted: Vec<Lifted>,
    /// The groups as the answer reads them: the keys, then the aggregates; keyed by the keys.
    pub(crate) answer: Def,
    /// What the answer holds, each over `answer`'s columns, by name.
    pub(crate) items: Vec<(String, Term)>,
    pub(crate) having: Option<Filter>,
    pub(crate) order: Option<Order>,
    pub(crate) outputs: Vec<Output>,
}

/// An aggregate answered as a column of the groups.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Lifted {
    pub(crate) name: String,
    pub(crate) aggregate: Aggregate,
    /// What it is of, a term over the rows; none for `count()`.
    pub(crate) of: Option<Term>,
    pub(crate) kind: ColumnKind,
}

/// The prefix of the name of an aggregate's column the caller did not name. The crate's own
/// prefix, which no column of a table may take.
const LIFTED: &str = "coqui_db_a";

fn refused(def: &Def, reason: impl core::fmt::Display) -> Error {
    Error::usage(format!("table {}: {reason}", def.name))
}

/// Refuses a name [`Expr::named`](super::Expr::named) gives an item of `select` that a store
/// could take for another: it is checked as a column's name is, may not start with the crate's
/// prefix, and differs, letter case aside (SQLite reads names so), from every column the table
/// holds (each instant's nanoseconds column and the revision included) and from the other names.
pub(crate) fn check_names(select: &Select, def: &Def) -> Result<()> {
    let mut physical: Vec<String> = vec![REVISION.to_owned()];
    for column in &def.columns {
        physical.push(column.name.clone());
        if is_instant(column.kind) {
            physical.push(nanoseconds_column(&column.name));
        }
    }
    let mut given: Vec<&str> = Vec::new();
    for expr in select.exprs.iter().flatten() {
        let Term::Named(_, name) = &expr.0 else {
            continue;
        };
        check_name("a selected expression", name).map_err(|reason| refused(def, reason))?;
        if let Some(column) = physical
            .iter()
            .find(|column| column.eq_ignore_ascii_case(name))
        {
            return Err(refused(
                def,
                format!(
                    "a selected expression is named {name}, which a store takes for the table's \
                     column {column}"
                ),
            ));
        }
        if name.to_ascii_lowercase().starts_with(RESERVED) {
            return Err(refused(
                def,
                format!(
                    "a selected expression is named {name}, and a name starting with {RESERVED} \
                     is this crate's own"
                ),
            ));
        }
        if let Some(other) = given.iter().find(|other| other.eq_ignore_ascii_case(name)) {
            return Err(refused(
                def,
                format!("two selected expressions are named {other} and {name}"),
            ));
        }
        given.push(name);
    }
    Ok(())
}

/// Whether `term` holds an aggregate.
pub(crate) fn has_aggregate(term: &Term) -> bool {
    let mut found = false;
    term.visit(&mut |term| found |= matches!(term, Term::Aggregate(..)));
    found
}

fn node_has_aggregate(node: &Node) -> bool {
    match node {
        Node::Expr(_, left, right) => has_aggregate(left) || has_aggregate(right),
        Node::Not(inner) => node_has_aggregate(inner),
        Node::And(left, right) | Node::Or(left, right) => {
            node_has_aggregate(left) || node_has_aggregate(right)
        }
        _ => false,
    }
}

/// Whether a read of one table is grouped: it names a grouping, or answers or filters by an
/// aggregate.
pub(crate) fn is_grouped(select: &Select) -> bool {
    !is_windowed(select)
        && (select.group.is_some()
            || select.having.is_some()
            || select
                .exprs
                .iter()
                .flatten()
                .any(|expr| has_aggregate(&expr.0)))
}

/// Whether `term` holds a running sum.
fn has_window(term: &Term) -> bool {
    let mut found = false;
    term.visit(&mut |term| found |= matches!(term, Term::RunningSum(..)));
    found
}

fn node_has_window(node: &Node) -> bool {
    match node {
        Node::Expr(_, left, right) => has_window(left) || has_window(right),
        Node::Not(inner) => node_has_window(inner),
        Node::And(left, right) | Node::Or(left, right) => {
            node_has_window(left) || node_has_window(right)
        }
        _ => false,
    }
}

/// Whether a read of one table answers or filters by a running sum.
pub(crate) fn is_windowed(select: &Select) -> bool {
    select
        .exprs
        .iter()
        .flatten()
        .any(|expr| has_window(&expr.0))
        || select
            .having
            .as_ref()
            .is_some_and(|having| node_has_window(&having.0))
}

/// A read of one table with running sums, as two levels: the rows the filter keeps, each sum
/// a column of them, and the answer over those columns.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Windowed {
    pub(crate) windows: Vec<Window>,
    /// The table with each sum a column, keyed as the table is.
    pub(crate) answer: Def,
    pub(crate) items: Vec<(String, Term)>,
    pub(crate) having: Option<Filter>,
    pub(crate) order: Option<Order>,
    pub(crate) outputs: Vec<Output>,
}

/// A running sum answered as a column of the rows.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Window {
    pub(crate) name: String,
    pub(crate) column: String,
    pub(crate) order: Order,
    pub(crate) kind: ColumnKind,
}

/// The prefix of the name of a running sum's column the caller did not name.
const WINDOW: &str = "coqui_db_w";

/// The levels of a read of `def` with running sums, checked before anything is sent to a store
/// of `dialect`, in `order` when it has one.
pub(crate) fn windowed(
    select: &Select,
    def: &Def,
    order: Option<&Order>,
    dialect: Option<Dialect>,
) -> Result<Windowed> {
    check_names(select, def)?;
    let aggregates = select
        .exprs
        .iter()
        .flatten()
        .any(|expr| has_aggregate(&expr.0))
        || select
            .having
            .as_ref()
            .is_some_and(|having| node_has_aggregate(&having.0));
    if select.group.is_some() || aggregates {
        return Err(refused(
            def,
            "a query is grouped or sums over an order, never both",
        ));
    }
    if select.distinct {
        return Err(refused(
            def,
            "a query summing over an order takes no distinct",
        ));
    }
    let mut windows = Vec::new();
    let mut items = Vec::new();
    for (name, term) in select.items(def) {
        let term = match &term {
            Term::Named(inner, named) if matches!(**inner, Term::RunningSum(..)) => Term::Named(
                Box::new(lift_window(def, inner, Some(named), &mut windows)?),
                named.clone(),
            ),
            term => lift_window(def, term, None, &mut windows)?,
        };
        items.push((name, term));
    }
    let having = match &select.having {
        Some(having) => Some(Filter(lift_window_node(def, &having.0, &mut windows)?)),
        None => None,
    };
    let order = match order {
        Some(order) => {
            let mut lifted = order.clone();
            for key in &mut lifted.keys {
                if let By::Expr(Sortable(term)) = &key.by {
                    key.by = match lift_window(def, term, None, &mut windows)? {
                        Term::Column(name) => By::Column(name),
                        term => By::Expr(Sortable(term)),
                    };
                }
            }
            Some(lifted)
        }
        None => None,
    };
    let mut answer = def.clone();
    for window in &windows {
        if is_table_column(def, &window.name) {
            return Err(refused(
                def,
                format!(
                    "a running sum is named {}, a column of the table",
                    window.name
                ),
            ));
        }
        let nullable = super::order::nullable(def, &window.column);
        answer
            .columns
            .push(made(&window.name, window.kind, nullable));
    }
    let mut outputs = Vec::with_capacity(items.len());
    for (name, term) in &items {
        let (lowered, nullable) = expr::check_output(&answer, term)?;
        if outputs.iter().any(|output: &Output| output.name == *name) {
            return Err(refused(def, format!("a query answers column {name} twice")));
        }
        outputs.push(Output {
            kind: expr::output_kind(&lowered),
            empty: nullable.then(|| name.clone()),
            name: name.clone(),
        });
    }
    if outputs.is_empty() {
        return Err(refused(def, "a query answers no column"));
    }
    if let Some(having) = &having {
        having.check(&answer, dialect)?;
    }
    if let Some(order) = &order {
        order.check(&answer)?;
    }
    Ok(Windowed {
        windows,
        answer,
        items,
        having,
        order,
        outputs,
    })
}

/// `term` with each running sum in it the column that answers it, `named` naming the column of
/// one standing alone.
fn lift_window(
    def: &Def,
    term: &Term,
    named: Option<&str>,
    windows: &mut Vec<Window>,
) -> Result<Term> {
    let Term::RunningSum(column, order) = term else {
        return term.map(&mut |inner| lift_window(def, inner, None, windows));
    };
    if let Some(found) = windows
        .iter()
        .find(|window| window.column == *column && window.order == **order)
    {
        return Ok(Term::Column(found.name.clone()));
    }
    let kind = super::filter::column_kind(def, column)?;
    if !matches!(kind, ColumnKind::Int | ColumnKind::Real) || column == REVISION {
        return Err(refused(
            def,
            format!("running_sum takes a number column, and {column} is {kind:?}"),
        ));
    }
    order.check(def)?;
    order.cursor_keys(def)?;
    let taken = |name: &str| windows.iter().any(|window| window.name == name);
    let name = match named {
        Some(name) if !taken(name) => name.to_owned(),
        _ => format!("{WINDOW}{}", windows.len() + 1),
    };
    windows.push(Window {
        name: name.clone(),
        column: column.clone(),
        order: (**order).clone(),
        kind,
    });
    Ok(Term::Column(name))
}

fn lift_window_node(def: &Def, node: &Node, windows: &mut Vec<Window>) -> Result<Node> {
    Ok(match node {
        Node::Expr(op, left, right) => Node::Expr(
            *op,
            lift_window(def, left, None, windows)?,
            lift_window(def, right, None, windows)?,
        ),
        Node::Not(inner) => Node::Not(Box::new(lift_window_node(def, inner, windows)?)),
        Node::And(left, right) => Node::And(
            Box::new(lift_window_node(def, left, windows)?),
            Box::new(lift_window_node(def, right, windows)?),
        ),
        Node::Or(left, right) => Node::Or(
            Box::new(lift_window_node(def, left, windows)?),
            Box::new(lift_window_node(def, right, windows)?),
        ),
        other => other.clone(),
    })
}

/// The levels of a grouped read of `def`, checked before anything is sent to a store of
/// `dialect`, in `order` when it has one.
pub(crate) fn grouped(
    select: &Select,
    def: &Def,
    order: Option<&Order>,
    dialect: Option<Dialect>,
) -> Result<Grouped> {
    check_names(select, def)?;
    let having_aggregates = select
        .having
        .as_ref()
        .is_some_and(|having| node_has_aggregate(&having.0));
    let item_aggregates = select
        .exprs
        .iter()
        .flatten()
        .any(|expr| has_aggregate(&expr.0));
    if select.group.is_none() && !having_aggregates && !item_aggregates {
        return Err(refused(
            def,
            "having filters groups: a query with no group_by and no aggregate is filtered with \
             filter",
        ));
    }
    if select.distinct {
        return Err(refused(
            def,
            "a grouped query answers each group once, and takes no distinct",
        ));
    }
    let items = select.items(def);
    let keys = select.group.clone().unwrap_or_default();
    for (index, key) in keys.iter().enumerate() {
        if keys[..index].contains(key) {
            return Err(refused(def, format!("group_by names {key} twice")));
        }
    }
    let mut rows = def.clone();
    let mut computed = Vec::new();
    for key in &keys {
        if is_table_column(def, key) {
            if expr::kind_of(super::filter::column_kind(def, key)?).is_none() {
                return Err(refused(def, format!("nested column {key} makes no group")));
            }
            continue;
        }
        let named = items.iter().find_map(|(name, term)| match term {
            Term::Named(inner, _) if name == key => Some(&**inner),
            _ => None,
        });
        let Some(inner) = named else {
            return Err(refused(
                def,
                format!(
                    "group_by names {key}, which is neither a column of the table nor a \
                     selected expression named so"
                ),
            ));
        };
        if has_aggregate(inner) {
            return Err(refused(
                def,
                format!("group_by names {key}, an aggregate: a group is made by row values"),
            ));
        }
        let (lowered, nullable) = expr::check_output(def, inner)?;
        if lowered.kind() == Kind::Instant {
            return Err(refused(
                def,
                format!("group_by names {key}, an instant expression: group by an instant column"),
            ));
        }
        rows.columns
            .push(made(key, expr::output_kind(&lowered), nullable));
        computed.push((key.clone(), inner.clone()));
    }
    let mut lifter = Lifter {
        rows: &rows,
        lifted: Vec::new(),
    };
    let mut lifted_items = Vec::with_capacity(items.len());
    for (name, term) in &items {
        let term = match term {
            // A computed key is answered as the groups' column.
            Term::Named(_, named) if computed.iter().any(|(key, _)| key == named) => {
                Term::Column(named.clone())
            }
            Term::Named(inner, named) if matches!(**inner, Term::Aggregate(..)) => {
                Term::Named(Box::new(lifter.lift(inner, Some(named))?), named.clone())
            }
            term => lifter.lift(term, None)?,
        };
        lifted_items.push((name.clone(), term));
    }
    let having = match &select.having {
        Some(having) => Some(Filter(lifter.lift_node(&having.0)?)),
        None => None,
    };
    let order = match order {
        Some(order) => Some(lifter.lift_order(order)?),
        None => None,
    };
    let lifted = lifter.lifted;
    let mut answer = Def {
        name: def.name.clone(),
        columns: Vec::with_capacity(keys.len() + lifted.len()),
        key: (0..keys.len()).collect(),
        indexes: Vec::new(),
        groups: Vec::new(),
        uniques: Vec::new(),
        declared: Vec::new(),
    };
    for key in &keys {
        let column = match rows.position(key) {
            Some(index) => rows.columns[index].clone(),
            None => made(REVISION, ColumnKind::Int, false),
        };
        answer.columns.push(column);
    }
    for lift in &lifted {
        if answer.position(&lift.name).is_some() {
            return Err(refused(
                def,
                format!(
                    "the name {} is an aggregate's and a grouping's both",
                    lift.name
                ),
            ));
        }
        let nullable = lift.nullable(&rows, !keys.is_empty())?;
        answer.columns.push(made(&lift.name, lift.kind, nullable));
    }
    let mut outputs = Vec::with_capacity(lifted_items.len());
    for (name, term) in &lifted_items {
        ungrouped_term(term, &answer, def)?;
        let (lowered, nullable) = expr::check_output(&answer, term)?;
        if outputs.iter().any(|output: &Output| output.name == *name) {
            return Err(refused(def, format!("a query answers column {name} twice")));
        }
        outputs.push(Output {
            kind: expr::output_kind(&lowered),
            empty: nullable.then(|| name.clone()),
            name: name.clone(),
        });
    }
    if outputs.is_empty() {
        return Err(refused(def, "a query answers no column"));
    }
    if let Some(having) = &having {
        ungrouped_node(&having.0, &answer, def)?;
        having.check(&answer, dialect)?;
    }
    if let Some(order) = &order {
        for key in &order.keys {
            match &key.by {
                By::Column(name) => ungrouped_name(name, &answer, def)?,
                By::Expr(Sortable(term)) => ungrouped_term(term, &answer, def)?,
            }
        }
        order.check(&answer)?;
    }
    Ok(Grouped {
        rows,
        computed,
        keys,
        lifted,
        answer,
        items: lifted_items,
        having,
        order,
        outputs,
    })
}

/// Whether `name` is a column of `def`, the revision included.
fn is_table_column(def: &Def, name: &str) -> bool {
    name == REVISION || def.position(name).is_some()
}

/// A column a level of a query makes, of `kind`.
fn made(name: &str, kind: ColumnKind, nullable: bool) -> Column {
    Column {
        name: name.to_owned(),
        key: name.to_owned(),
        kind,
        nullable,
        optional: nullable,
        default: None,
        in_model: true,
        assigned: false,
        group: None,
        nested: None,
        numbers: false,
        vector: None,
    }
}

/// Refuses a column of the table `def` that the groups `answer` do not hold.
fn ungrouped_name(name: &str, answer: &Def, def: &Def) -> Result<()> {
    if answer.position(name).is_none() && is_table_column(def, name) {
        return Err(refused(
            def,
            format!("column {name} is neither grouped nor inside an aggregate"),
        ));
    }
    Ok(())
}

fn ungrouped_term(term: &Term, answer: &Def, def: &Def) -> Result<()> {
    let mut result = Ok(());
    term.visit(&mut |term| {
        if let (Term::Column(name), Ok(())) = (term, &result) {
            result = ungrouped_name(name, answer, def);
        }
    });
    result
}

fn ungrouped_node(node: &Node, answer: &Def, def: &Def) -> Result<()> {
    match node {
        Node::Compare(column, ..)
        | Node::In(column, _)
        | Node::IsNull(column)
        | Node::NotNull(column)
        | Node::Prefix(column, _)
        | Node::Contains(column, _)
        | Node::Suffix(column, _)
        | Node::Matches(column, _)
        | Node::InSelect(column, ..) => ungrouped_name(column, answer, def),
        Node::Area(..) => Err(refused(
            def,
            "an area filter is of a table's rows, never of groups",
        )),
        Node::InQuery(columns, _) => columns
            .iter()
            .try_for_each(|column| ungrouped_name(column, answer, def)),
        Node::Expr(_, left, right) => {
            ungrouped_term(left, answer, def)?;
            ungrouped_term(right, answer, def)
        }
        Node::Past(cursor) => cursor.order.keys.iter().try_for_each(|key| match &key.by {
            By::Column(name) => ungrouped_name(name, answer, def),
            By::Expr(Sortable(term)) => ungrouped_term(term, answer, def),
        }),
        Node::Not(inner) => ungrouped_node(inner, answer, def),
        Node::And(left, right) | Node::Or(left, right) => {
            ungrouped_node(left, answer, def)?;
            ungrouped_node(right, answer, def)
        }
        Node::All => Ok(()),
    }
}

/// Puts each aggregate of a query in a column of the groups, an aggregate written twice in one.
struct Lifter<'a> {
    rows: &'a Def,
    lifted: Vec<Lifted>,
}

impl Lifter<'_> {
    /// `term` with each aggregate in it the column that answers it; `named` names the column
    /// of an aggregate standing alone.
    fn lift(&mut self, term: &Term, named: Option<&str>) -> Result<Term> {
        Ok(match term {
            Term::Aggregate(aggregate, of) => {
                if of.as_deref().is_some_and(has_aggregate) {
                    return Err(refused(
                        self.rows,
                        "an aggregate is never inside an aggregate",
                    ));
                }
                let of = of.as_deref().cloned();
                if let Some(found) = self
                    .lifted
                    .iter()
                    .find(|lift| lift.aggregate == *aggregate && lift.of == of)
                {
                    return Ok(Term::Column(found.name.clone()));
                }
                let kind = aggregate_kind(self.rows, *aggregate, of.as_ref())?;
                let taken = |name: &str| self.lifted.iter().any(|lift| lift.name == name);
                let name = match named {
                    Some(name) if !taken(name) => name.to_owned(),
                    _ => format!("{LIFTED}{}", self.lifted.len() + 1),
                };
                self.lifted.push(Lifted {
                    name: name.clone(),
                    aggregate: *aggregate,
                    of,
                    kind,
                });
                Term::Column(name)
            }
            other => other.map(&mut |inner| self.lift(inner, None))?,
        })
    }

    fn lift_node(&mut self, node: &Node) -> Result<Node> {
        Ok(match node {
            Node::Expr(op, left, right) => {
                Node::Expr(*op, self.lift(left, None)?, self.lift(right, None)?)
            }
            Node::Not(inner) => Node::Not(Box::new(self.lift_node(inner)?)),
            Node::And(left, right) => Node::And(
                Box::new(self.lift_node(left)?),
                Box::new(self.lift_node(right)?),
            ),
            Node::Or(left, right) => Node::Or(
                Box::new(self.lift_node(left)?),
                Box::new(self.lift_node(right)?),
            ),
            other => other.clone(),
        })
    }

    fn lift_order(&mut self, order: &Order) -> Result<Order> {
        let mut lifted = order.clone();
        for key in &mut lifted.keys {
            if let By::Expr(Sortable(term)) = &key.by {
                key.by = match self.lift(term, None)? {
                    Term::Column(name) => By::Column(name),
                    term => By::Expr(Sortable(term)),
                };
            }
        }
        Ok(lifted)
    }
}

impl Lifted {
    /// Whether the aggregate may be empty: every one but a count over no row of a query
    /// with no grouping, or over rows whose values are all empty.
    fn nullable(&self, rows: &Def, grouped: bool) -> Result<bool> {
        if matches!(
            self.aggregate,
            Aggregate::Count | Aggregate::CountDistinct | Aggregate::CountValues
        ) {
            return Ok(false);
        }
        let of_nullable = match &self.of {
            Some(of) => expr::check_output(rows, of)?.1,
            None => false,
        };
        Ok(of_nullable || !grouped)
    }
}

/// The kind of the column answering `aggregate` of `of`, a term over `rows`.
fn aggregate_kind(rows: &Def, aggregate: Aggregate, of: Option<&Term>) -> Result<ColumnKind> {
    let name = aggregate.name();
    let Some(of) = of else {
        return Ok(ColumnKind::Int);
    };
    let (lowered, _) = expr::check_output(rows, of)?;
    let kind = lowered.kind();
    let refuse = |why: &str| Err(refused(rows, format!("{name} {why}, not {kind:?}")));
    match aggregate {
        Aggregate::Count | Aggregate::CountDistinct | Aggregate::CountValues => Ok(ColumnKind::Int),
        Aggregate::Min | Aggregate::Max => match kind {
            Kind::Bool => refuse("takes a value with an order"),
            Kind::Instant => Ok(match lowered {
                Lowered::Column(_, ColumnKind::Timestamp) => ColumnKind::Timestamp,
                _ => ColumnKind::TimeSpec,
            }),
            _ => Ok(expr::output_kind(&lowered)),
        },
        Aggregate::Avg => match kind {
            Kind::Int | Kind::Real => Ok(ColumnKind::Real),
            Kind::Instant => refuse(
                "takes numbers, and a number of nanoseconds since 1970 is not exact as a real",
            ),
            _ => refuse("takes numbers"),
        },
        Aggregate::Sum => match kind {
            Kind::Int => Ok(ColumnKind::Int),
            Kind::Real => Ok(ColumnKind::Real),
            _ => refuse("takes numbers"),
        },
    }
}
