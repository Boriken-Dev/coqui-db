// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The text of every statement a record operation sends, per store, with the parameters an
//! executor fills. Pure: a table's declaration, a filter and a dialect in, a statement out.

#![cfg_attr(
    not(any(feature = "sqlite", feature = "postgres")),
    allow(dead_code, reason = "only a store renders a statement")
)]

use alloc::collections::BTreeSet;

use super::clause;
use super::derived;
use super::expr::{self, Kind, Lowered, Render};
use super::filter::{Cursor, Filter, Node, Op, Spatial, column_kind};
use super::instant;
use super::order::{By, Order, Sortable, nullable};
use super::plan::{Param, Statement};
use super::query::Body;
use super::row;
use super::select;
use super::table::{Area, Declared, TextSearch};
use super::table::{Column, ColumnKind, Def, REVISION, nanoseconds_column, sql_columns};
use super::words::{Mode, Words};
use crate::dialect::Dialect;
use crate::error::Result;
use crate::value::Value;

/// The table holding the version each record schema was brought to, by the schema's name.
pub(crate) const VERSION_TABLE: &str = "coqui_db_schema";
/// The table holding each record table's revision counter and the schema that owns it.
pub(crate) const REVISIONS: &str = "coqui_db_revisions";

/// `name` as a quoted SQL name, so any name a table allows is kept as it is.
pub(crate) fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn push(params: &mut Vec<Param>, value: Value) -> String {
    params.push(Param::Value(value));
    format!("${}", params.len())
}

fn place(params: &mut Vec<Param>, param: Param) -> String {
    params.push(param);
    format!("${}", params.len())
}

/// What stands for parameter `n`, a value of `column`: PostgreSQL reads a `Timestamp` from its
/// text.
pub(crate) fn part_place(column: &Column, n: usize, dialect: Dialect) -> String {
    if column.kind() == ColumnKind::Timestamp && dialect == Dialect::Postgres {
        format!("${n}::text::timestamptz")
    } else {
        format!("${n}")
    }
}

/// What a query reads SQL column `name` of `column` with: PostgreSQL's `Timestamp` as its
/// microseconds since 1970.
pub(crate) fn part_select(column: &Column, name: &str, dialect: Dialect) -> String {
    if column.kind() == ColumnKind::Timestamp && dialect == Dialect::Postgres {
        instant::postgres_micros(&quote(name))
    } else {
        quote(name)
    }
}

/// Every SQL column of `def`, quoted, then the revision: what an insert names.
fn column_names(def: &Def) -> String {
    let mut names: Vec<String> = def
        .columns
        .iter()
        .flat_map(sql_columns)
        .map(|name| quote(&name))
        .collect();
    names.push(quote(REVISION));
    names.join(", ")
}

/// What a query reads each SQL column of `def` with, then the revision: what
/// [`row::from_stored`] reads, with the revision last.
pub(crate) fn select_list(def: &Def, dialect: Dialect) -> String {
    let mut names: Vec<String> = def
        .columns
        .iter()
        .flat_map(|column| {
            sql_columns(column)
                .into_iter()
                .map(move |name| part_select(column, &name, dialect))
        })
        .collect();
    names.push(quote(REVISION));
    names.join(", ")
}

/// The SQL columns of `def`'s key, quoted, in order.
pub(crate) fn key_columns(def: &Def) -> Vec<String> {
    def.key
        .iter()
        .flat_map(|index| sql_columns(&def.columns[*index]))
        .map(|name| quote(&name))
        .collect()
}

/// Pushes the values of `column`'s SQL columns for `cell` onto `params`, and answers each SQL
/// column quoted, with what stands for its value.
fn put_cell(
    column: &Column,
    cell: &Value,
    dialect: Dialect,
    params: &mut Vec<Param>,
) -> Result<Vec<(String, String)>> {
    let values = row::sql_values(column, cell, dialect)?;
    let mut placed = Vec::with_capacity(values.len());
    for (name, value) in sql_columns(column).iter().zip(values) {
        params.push(Param::Value(value));
        placed.push((quote(name), part_place(column, params.len(), dialect)));
    }
    Ok(placed)
}

/// `"c1" = $n AND "c2" = $n+1 …` for the columns at `columns` holding `cells`, their values
/// pushed onto `params`.
fn cells_condition(
    def: &Def,
    columns: &[usize],
    cells: &[&Value],
    dialect: Dialect,
    params: &mut Vec<Param>,
) -> Result<String> {
    let mut parts = Vec::with_capacity(columns.len());
    for (index, cell) in columns.iter().zip(cells) {
        for (name, place) in put_cell(&def.columns[*index], cell, dialect, params)? {
            parts.push(format!("{name} = {place}"));
        }
    }
    Ok(parts.join(" AND "))
}

/// The condition naming the row of `key`, a key as [`row::check_key`] keeps it.
fn key_condition(
    def: &Def,
    key: &[Value],
    dialect: Dialect,
    params: &mut Vec<Param>,
) -> Result<String> {
    let cells: Vec<&Value> = key.iter().collect();
    cells_condition(def, &def.key, &cells, dialect, params)
}

/// How an insert meets a row already there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OnConflict {
    /// Leaves a row of the key, and fails on any other constraint.
    KeepKey,
    /// Leaves a row that any constraint finds, the key's or a unique one's.
    KeepAny,
    /// Replaces the row of the key.
    ReplaceKey,
}

/// Writes `cells` as a row of `def` in the table `name` (`def`'s own, or one a copy fills),
/// stamped `revision`. Answers the rows written.
pub(crate) fn insert(
    def: &Def,
    name: &str,
    cells: &[Value],
    revision: Param,
    on_conflict: OnConflict,
    dialect: Dialect,
) -> Result<Statement> {
    let mut params = Vec::new();
    let mut places = Vec::new();
    for (column, cell) in def.columns.iter().zip(cells) {
        places.extend(
            put_cell(column, cell, dialect, &mut params)?
                .into_iter()
                .map(|(_, place)| place),
        );
    }
    places.push(place(&mut params, revision));
    let mut sql = format!(
        "INSERT INTO {} ({}) VALUES ({}) ON CONFLICT ",
        quote(name),
        column_names(def),
        places.join(", "),
    );
    let key = key_columns(def).join(", ");
    match on_conflict {
        OnConflict::KeepAny => sql.push_str("DO NOTHING"),
        OnConflict::KeepKey => sql.push_str(&format!("({key}) DO NOTHING")),
        OnConflict::ReplaceKey => {
            let set: Vec<String> = def
                .columns
                .iter()
                .enumerate()
                .filter(|(index, _)| !def.is_key(*index))
                .flat_map(|(_, column)| sql_columns(column))
                .chain([REVISION.to_owned()])
                .map(|name| format!("{0} = excluded.{0}", quote(&name)))
                .collect();
            sql.push_str(&format!("({key}) DO UPDATE SET {}", set.join(", ")));
        }
    }
    Ok(Statement::count(sql, params))
}

/// Which constraint the row `cells`, which an insert left out, met: 0 for the key, `n` for the
/// table's unique `n - 1`, -1 for none (it is gone).
pub(crate) fn which_constraint(def: &Def, cells: &[Value], dialect: Dialect) -> Result<Statement> {
    let mut params = Vec::new();
    let table = quote(&def.name);
    let mut cases = Vec::new();
    let key_cells: Vec<&Value> = def.key.iter().map(|index| &cells[*index]).collect();
    let key = cells_condition(def, &def.key, &key_cells, dialect, &mut params)?;
    cases.push(format!(
        "WHEN EXISTS (SELECT 1 FROM {table} WHERE {key}) THEN 0"
    ));
    for (position, unique) in def.uniques.iter().enumerate() {
        let columns: Vec<usize> = unique
            .columns
            .iter()
            .filter_map(|name| def.position(name))
            .collect();
        let unique_cells: Vec<&Value> = columns.iter().map(|index| &cells[*index]).collect();
        // An empty value meets no unique constraint.
        if unique_cells.iter().any(|cell| **cell == Value::Null) {
            continue;
        }
        let mut condition = cells_condition(def, &columns, &unique_cells, dialect, &mut params)?;
        // The revision a write stamps is the transaction's, which its plan has moved by now.
        if unique.columns.iter().any(|name| name == REVISION) {
            let revision = place(&mut params, Param::Revision(def.name.clone()));
            if !condition.is_empty() {
                condition.push_str(" AND ");
            }
            condition.push_str(&format!("{} = {revision}", quote(REVISION)));
        }
        cases.push(format!(
            "WHEN EXISTS (SELECT 1 FROM {table} WHERE {condition}) THEN {}",
            position + 1
        ));
    }
    Ok(Statement::rows(
        format!("SELECT CASE {} ELSE -1 END", cases.join(" ")),
        params,
    ))
}

/// Adds `cells` as a row of `def`, stamped `revision`, leaving its assigned key to the
/// database; answers the key assigned.
pub(crate) fn insert_assigned(
    def: &Def,
    assigned: usize,
    cells: &[Value],
    revision: Param,
    dialect: Dialect,
) -> Result<Statement> {
    let mut names = Vec::with_capacity(cells.len());
    let mut places = Vec::with_capacity(cells.len());
    let mut params = Vec::with_capacity(cells.len());
    for (index, column) in def.columns.iter().enumerate() {
        if index != assigned {
            for (name, place) in put_cell(column, &cells[index], dialect, &mut params)? {
                names.push(name);
                places.push(place);
            }
        }
    }
    names.push(quote(REVISION));
    places.push(place(&mut params, revision));
    Ok(Statement::rows(
        format!(
            "INSERT INTO {} ({}) VALUES ({}) RETURNING {}",
            quote(&def.name),
            names.join(", "),
            places.join(", "),
            quote(def.columns[assigned].name())
        ),
        params,
    ))
}

/// Moves the sequence that assigns `column` of `table` past `key`: PostgreSQL's identity, or
/// SQLite's AUTOINCREMENT row, which is two statements.
pub(crate) fn assign_past(table: &str, column: &str, key: i64, dialect: Dialect) -> Vec<Statement> {
    match dialect {
        Dialect::Postgres => vec![Statement::rows(
            "SELECT setval(pg_get_serial_sequence($1, $2), $3::bigint) \
             WHERE $3::bigint > COALESCE(pg_sequence_last_value(\
             pg_get_serial_sequence($1, $2)::regclass), 0)"
                .to_owned(),
            vec![
                Param::Value(Value::from(quote(table))),
                Param::Value(Value::from(column)),
                Param::Value(Value::Int(key)),
            ],
        )],
        _ => {
            let params = || {
                vec![
                    Param::Value(Value::from(table)),
                    Param::Value(Value::Int(key)),
                ]
            };
            // A table made with AUTOINCREMENT has a row here once it has held one.
            vec![
                Statement::count(
                    "UPDATE sqlite_sequence SET seq = $2 WHERE name = $1 AND seq < $2".to_owned(),
                    params(),
                ),
                Statement::count(
                    "INSERT INTO sqlite_sequence (name, seq) SELECT $1, $2 \
                     WHERE NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = $1)"
                        .to_owned(),
                    params(),
                ),
            ]
        }
    }
}

pub(crate) fn get(def: &Def, key: &[Value], dialect: Dialect) -> Result<Statement> {
    let mut params = Vec::new();
    let condition = key_condition(def, key, dialect, &mut params)?;
    Ok(Statement::rows(
        format!(
            "SELECT {} FROM {} WHERE {condition}",
            select_list(def, dialect),
            quote(&def.name)
        ),
        params,
    ))
}

/// Writes `cells` over the row of `key` when its revision is `expected`, stamping `revision`.
pub(crate) fn update_if(
    def: &Def,
    key: &[Value],
    expected: i64,
    cells: &[Value],
    revision: Param,
    dialect: Dialect,
) -> Result<Statement> {
    let mut params = Vec::new();
    let mut set = Vec::new();
    for (index, column) in def.columns.iter().enumerate() {
        if !def.is_key(index) {
            for (name, place) in put_cell(column, &cells[index], dialect, &mut params)? {
                set.push(format!("{name} = {place}"));
            }
        }
    }
    set.push(format!(
        "{} = {}",
        quote(REVISION),
        place(&mut params, revision)
    ));
    let condition = key_condition(def, key, dialect, &mut params)?;
    let expected = push(&mut params, Value::Int(expected));
    Ok(Statement::count(
        format!(
            "UPDATE {} SET {} WHERE {condition} AND {} = {expected}",
            quote(&def.name),
            set.join(", "),
            quote(REVISION),
        ),
        params,
    ))
}

pub(crate) fn delete(def: &Def, key: &[Value], dialect: Dialect) -> Result<Statement> {
    let mut params = Vec::new();
    let condition = key_condition(def, key, dialect, &mut params)?;
    Ok(Statement::count(
        format!("DELETE FROM {} WHERE {condition}", quote(&def.name)),
        params,
    ))
}

/// Removes the rows of `def` a checked `filter` answers.
pub(crate) fn delete_where(def: &Def, filter: &Filter, dialect: Dialect) -> Statement {
    let mut params = Vec::new();
    let condition = condition(def, &filter.0, dialect, &mut params);
    Statement::count(
        format!("DELETE FROM {} WHERE {condition}", quote(&def.name)),
        params,
    )
}

/// One term of an `ORDER BY`: its SQL, its direction, and where empty values go for a term that
/// may be empty (`None` for one that may not, so PostgreSQL serves it from a plain index).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sorted {
    pub(crate) sql: String,
    pub(crate) descending: bool,
    pub(crate) empty_first: Option<bool>,
}

impl Sorted {
    fn text(&self) -> String {
        let direction = if self.descending { "DESC" } else { "ASC" };
        match self.empty_first {
            Some(true) => format!("{} {direction} NULLS FIRST", self.sql),
            Some(false) => format!("{} {direction} NULLS LAST", self.sql),
            None => format!("{} {direction}", self.sql),
        }
    }
}

/// The terms a checked `order` of `def` sorts by, then the key columns it does not name: a
/// time spec by its seconds, then its nanoseconds, and an instant expression likewise. The
/// values of its expressions are pushed onto `params`.
pub(crate) fn sorted(
    def: &Def,
    order: &Order,
    dialect: Dialect,
    params: &mut Vec<Param>,
) -> Vec<Sorted> {
    let mut terms = Vec::new();
    for key in &order.keys {
        let descending = key.descending;
        match &key.by {
            By::Column(column) => {
                let empty_first = nullable(def, column).then(|| key.empty_first());
                for name in column_parts(def, column) {
                    terms.push(Sorted {
                        sql: name,
                        descending,
                        empty_first,
                    });
                }
            }
            By::Expr(Sortable(term)) => {
                // Checked before: an expression that does not check sorts nothing.
                let Ok((lowered, may_be_empty)) = expr::check_order(def, term) else {
                    continue;
                };
                let empty_first = may_be_empty.then(|| key.empty_first());
                let mut render = Render { dialect, params };
                let parts = if lowered.kind() == Kind::Instant {
                    let (seconds, nanoseconds) = render.pair(&lowered);
                    vec![seconds, nanoseconds]
                } else {
                    vec![render.scalar(&lowered)]
                };
                terms.extend(parts.into_iter().map(|sql| Sorted {
                    sql,
                    descending,
                    empty_first,
                }));
            }
        }
    }
    for index in order.tie(def) {
        let column = &def.columns[index];
        let empty_first = column.is_nullable().then_some(!order.tie_descending);
        for name in sql_columns(column) {
            terms.push(Sorted {
                sql: quote(&name),
                descending: order.tie_descending,
                empty_first,
            });
        }
    }
    terms
}

/// `terms` as the text after `ORDER BY`.
pub(crate) fn order_by(terms: &[Sorted]) -> String {
    terms
        .iter()
        .map(Sorted::text)
        .collect::<Vec<_>>()
        .join(", ")
}

/// The SQL columns, quoted, that keep the column `name` of `def`: a time spec's two, the
/// revision's one.
pub(crate) fn column_parts(def: &Def, name: &str) -> Vec<String> {
    match def.position(name) {
        Some(index) => sql_columns(&def.columns[index])
            .iter()
            .map(|part| quote(part))
            .collect(),
        None => vec![quote(name)],
    }
}

/// At most `limit` rows of `def` a checked `filter` answers, in `order`, as
/// [`row::from_stored`] reads them, the revision last.
pub(crate) fn find(
    def: &Def,
    filter: &Filter,
    order: &Order,
    limit: usize,
    dialect: Dialect,
) -> Statement {
    let mut params = Vec::new();
    let condition = condition(def, &filter.0, dialect, &mut params);
    let by = order_by(&sorted(def, order, dialect, &mut params));
    let limit = push(&mut params, Value::from(limit));
    Statement::rows(
        format!(
            "SELECT {} FROM {} WHERE {condition} ORDER BY {by} LIMIT {limit}",
            select_list(def, dialect),
            quote(&def.name),
        ),
        params,
    )
}

pub(crate) fn count(def: &Def, filter: &Filter, dialect: Dialect) -> Statement {
    let mut params = Vec::new();
    let condition = condition(def, &filter.0, dialect, &mut params);
    Statement::rows(
        format!(
            "SELECT count(*) FROM {} WHERE {condition}",
            quote(&def.name)
        ),
        params,
    )
}

/// Sets each column at `set` from its checked expression on every row a checked `filter`
/// answers, stamping the table's revision.
pub(crate) fn update_where(
    def: &Def,
    filter: &Filter,
    set: &[(usize, Lowered)],
    dialect: Dialect,
) -> Statement {
    let mut params = Vec::new();
    let assignments = assignments(def, set, dialect, &mut params);
    let condition = condition(def, &filter.0, dialect, &mut params);
    Statement::count(
        format!(
            "UPDATE {} SET {} WHERE {condition}",
            quote(&def.name),
            assignments.join(", ")
        ),
        params,
    )
}

/// The assignments of each column at `set` from its checked expression, then the table's
/// revision, their values pushed onto `params`.
fn assignments(
    def: &Def,
    set: &[(usize, Lowered)],
    dialect: Dialect,
    params: &mut Vec<Param>,
) -> Vec<String> {
    let mut assignments = Vec::new();
    for (index, lowered) in set {
        let column = &def.columns[*index];
        let mut render = Render { dialect, params };
        match column.kind() {
            ColumnKind::TimeSpec => {
                let (seconds, nanos) = render.pair(lowered);
                assignments.push(format!("{} = {seconds}", quote(column.name())));
                assignments.push(format!(
                    "{} = {nanos}",
                    quote(&nanoseconds_column(column.name()))
                ));
            }
            ColumnKind::Timestamp => {
                let native = render.native(lowered);
                assignments.push(format!("{} = {native}", quote(column.name())));
            }
            _ => {
                let scalar = render.scalar(lowered);
                assignments.push(format!("{} = {scalar}", quote(column.name())));
            }
        }
    }
    let revision = place(params, Param::Revision(def.name.clone()));
    assignments.push(format!("{} = {revision}", quote(REVISION)));
    assignments
}

/// One cap of a claim, checked: at most `max` live claims.
pub(crate) struct CapSql<'a> {
    /// A cap per value of this column (an index into the table's columns), or for the rows
    /// `counting` answers together.
    pub(crate) per: Option<usize>,
    pub(crate) max: i64,
    /// What a per cap counts as held, when it is not the claim's live rows.
    pub(crate) held: Option<&'a Filter>,
    /// The live claims a total cap counts, already limited to live ones.
    pub(crate) counting: Option<&'a Filter>,
}

/// A claim's parts, each checked.
pub(crate) struct ClaimSql<'a> {
    pub(crate) candidate: &'a Filter,
    pub(crate) live: &'a Filter,
    pub(crate) order: &'a Order,
    pub(crate) limit: usize,
    pub(crate) set: &'a [(usize, Lowered)],
    pub(crate) caps: &'a [CapSql<'a>],
    pub(crate) branches: usize,
}

/// Gives the first rows of `def` that `claim.candidate` answers, in `claim.order`, what `set`
/// says, as many as `claim.limit` and each cap leave room for, in one statement: the live
/// claims are counted by the statement that takes the rows. Answers the rows as [`find`] does
/// (SQLite after each row's sort keys, which [`sort_taken`] orders by).
pub(crate) fn claim(def: &Def, claim: &ClaimSql<'_>, dialect: Dialect) -> Statement {
    let mut params = Vec::new();
    let assignments = assignments(def, claim.set, dialect, &mut params);
    let by_group = |caps: &[CapSql<'_>]| caps.iter().any(|cap| cap.per.is_some());
    let fast = claim.limit == 1 || !by_group(claim.caps);
    let lists = if fast && dialect == Dialect::Postgres {
        lateral(def, &claim.candidate.0, claim.branches)
    } else {
        None
    };
    let alternatives = if fast && lists.is_none() {
        split(def, &claim.candidate.0, claim.branches)
    } else {
        None
    };
    let candidate = if alternatives.is_some() {
        String::new()
    } else if let Some(lateral) = &lists {
        condition(def, &lateral.rest, dialect, &mut params)
    } else {
        condition(def, &claim.candidate.0, dialect, &mut params)
    };
    let terms = sorted(def, claim.order, dialect, &mut params);
    let by = order_by(&terms);
    let key = key_columns(def).join(", ");
    let table = quote(&def.name);
    let updated = if fast {
        // One statement that walks the order's index and stops at the limit: a cap per value
        // leaves out the rows of a group that is full (the groups with live claims are few), and
        // a total cap lowers the limit by the claims it already counts.
        let mut leave_out = String::new();
        let mut limit = push(&mut params, Value::from(claim.limit));
        let mut room = Vec::new();
        for cap in claim.caps {
            let max = push(&mut params, Value::Int(cap.max));
            match (cap.per, cap.counting) {
                (Some(index), _) => {
                    let column = quote(def.columns[index].name());
                    let live =
                        condition(def, &cap.held.unwrap_or(claim.live).0, dialect, &mut params);
                    leave_out.push_str(&format!(
                        " AND (p.{column} IS NULL OR p.{column} NOT IN (SELECT {column} FROM \
                         {table} WHERE {live} AND {column} IS NOT NULL GROUP BY {column} \
                         HAVING count(*) >= {max}))"
                    ));
                }
                (None, Some(counting)) => {
                    let live = condition(def, &counting.0, dialect, &mut params);
                    room.push(format!(
                        "{max} - (SELECT count(*) FROM {table} WHERE {live})"
                    ));
                }
                (None, None) => {}
            }
        }
        if !room.is_empty() {
            room.insert(0, limit);
            let (least, greatest) = if dialect == Dialect::Postgres {
                ("LEAST", "GREATEST")
            } else {
                ("min", "max")
            };
            limit = format!("{greatest}(0, {least}({}))", room.join(", "));
        }
        let inner = match (&alternatives, &lists) {
            (None, Some(lateral)) => {
                // One join over the lists, planned once whatever their length: each combination is
                // one probe of the index, ordered and stopped at the limit.
                let carried: Vec<String> = terms
                    .iter()
                    .enumerate()
                    .map(|(at, term)| format!("{} AS coqui_o{at}", term.sql))
                    .collect();
                let carried = carried.join(", ");
                let aliased: Vec<Sorted> = terms
                    .iter()
                    .enumerate()
                    .map(|(at, term)| Sorted {
                        sql: format!("coqui_o{at}"),
                        descending: term.descending,
                        empty_first: term.empty_first,
                    })
                    .collect();
                let outer = order_by(&aliased);
                let mut sources = String::new();
                let mut equal = String::new();
                for (at, (column, kind, values)) in lateral.lists.iter().enumerate() {
                    let cast = if *kind == ColumnKind::Int {
                        "bigint"
                    } else {
                        "text"
                    };
                    let rows: Vec<String> = values
                        .iter()
                        .map(|value| format!("({}::{cast})", push(&mut params, value.clone())))
                        .collect();
                    sources.push_str(&format!(
                        "(VALUES {}) AS coqui_v{at}(c) CROSS JOIN ",
                        rows.join(", ")
                    ));
                    equal.push_str(&format!(" AND {} = coqui_v{at}.c", quote(column)));
                }
                format!(
                    "SELECT {key} FROM (SELECT coqui_b.* FROM {sources}LATERAL (SELECT {key}, \
                     {carried} FROM {table} AS p WHERE {candidate}{equal}{leave_out} ORDER BY {by} \
                     LIMIT {limit}) AS coqui_b) AS coqui_u ORDER BY {outer} LIMIT {limit}"
                )
            }
            (None, None) => format!(
                "SELECT {key} FROM {table} AS p WHERE {candidate}{leave_out} ORDER BY {by} \
                 LIMIT {limit}"
            ),
            (Some(nodes), _) => {
                // One ordered branch per combination, each stopped at the limit (an index on
                // the branch's columns then the order serves it), the best of them kept.
                let aliased: Vec<Sorted> = terms
                    .iter()
                    .enumerate()
                    .map(|(at, term)| Sorted {
                        sql: format!("coqui_o{at}"),
                        descending: term.descending,
                        empty_first: term.empty_first,
                    })
                    .collect();
                let outer = order_by(&aliased);
                let carried: Vec<String> = terms
                    .iter()
                    .enumerate()
                    .map(|(at, term)| format!("{} AS coqui_o{at}", term.sql))
                    .collect();
                let carried = carried.join(", ");
                let mut parts = Vec::new();
                for (at, node) in nodes.iter().enumerate() {
                    let candidate = condition(def, node, dialect, &mut params);
                    parts.push(format!(
                        "SELECT * FROM (SELECT {key}, {carried} FROM {table} AS p WHERE \
                         {candidate}{leave_out} ORDER BY {by} LIMIT {limit}) AS coqui_b{at}"
                    ));
                }
                format!(
                    "SELECT {key} FROM ({}) AS coqui_u ORDER BY {outer} LIMIT {limit}",
                    parts.join(" UNION ALL ")
                )
            }
        };
        format!(
            "UPDATE {table} SET {} WHERE ({key}) IN ({inner})",
            assignments.join(", ")
        )
    } else {
        // Several rows of capped groups: each row is ranked within its group, and only the
        // survivors are counted against the limit and the total caps, so a full group never
        // uses up the rows asked for.
        let mut ranks = String::new();
        let mut per_room = Vec::new();
        let mut total_room = Vec::new();
        for (at, cap) in claim.caps.iter().enumerate() {
            let max = push(&mut params, Value::Int(cap.max));
            match (cap.per, cap.counting) {
                (Some(index), _) => {
                    let column = quote(def.columns[index].name());
                    ranks.push_str(&format!(
                        ", ROW_NUMBER() OVER (PARTITION BY {column} ORDER BY {by}) AS coqui_p{at}"
                    ));
                    let live =
                        condition(def, &cap.held.unwrap_or(claim.live).0, dialect, &mut params);
                    per_room.push(format!(
                        "(p.{column} IS NULL OR p.coqui_p{at} <= {max} - (SELECT count(*) FROM \
                         {table} WHERE {live} AND {column} = p.{column}))"
                    ));
                }
                (None, Some(counting)) => {
                    let live = condition(def, &counting.0, dialect, &mut params);
                    total_room.push(format!(
                        "c.coqui_n <= {max} - (SELECT count(*) FROM {table} WHERE {live})"
                    ));
                }
                (None, None) => {}
            }
        }
        let source = format!(
            "(SELECT {table}.*{ranks} FROM {table} WHERE {candidate}) AS p WHERE {}",
            per_room.join(" AND ")
        );
        let limit = push(&mut params, Value::from(claim.limit));
        let mut room = vec![format!("c.coqui_n <= {limit}")];
        room.extend(total_room);
        let room = room.join(" AND ");
        format!(
            "UPDATE {table} SET {} WHERE ({key}) IN (SELECT {key} FROM (SELECT {key}, \
             ROW_NUMBER() OVER (ORDER BY {by}) AS coqui_n FROM {source}) AS c WHERE {room})",
            assignments.join(", ")
        )
    };
    let select = select_list(def, dialect);
    let sql = if dialect == Dialect::Postgres {
        format!(
            "WITH claimed AS ({updated} RETURNING *) SELECT {select} FROM claimed ORDER BY {by}"
        )
    } else {
        let keys: Vec<&str> = terms.iter().map(|term| term.sql.as_str()).collect();
        format!("{updated} RETURNING {select}, {}", keys.join(", "))
    };
    Statement::rows(sql, params)
}

/// A filter read as one join over the lists of its `In` conditions: PostgreSQL plans it once whatever
/// the lists' lengths, where a union of branches is planned branch by branch.
struct Lateral {
    /// Each list: its column, the column's kind and its distinct values.
    lists: Vec<(String, ColumnKind, Vec<Value>)>,
    /// The filter without those conditions.
    rest: Node,
}

/// The lists of `node`'s top-level `In` conditions of two or more distinct values of a text or
/// integer column, when their combinations are between 2 and `limit`.
fn lateral(def: &Def, node: &Node, limit: usize) -> Option<Lateral> {
    fn take(
        def: &Def,
        node: &Node,
        lists: &mut Vec<(String, ColumnKind, Vec<Value>)>,
    ) -> Option<Node> {
        match node {
            Node::And(a, b) => Some(Node::And(
                Box::new(take(def, a, lists)?),
                Box::new(take(def, b, lists)?),
            )),
            Node::In(column, values) => match distinct(def, column, values) {
                Some(each) if each.len() >= 2 => {
                    let kind = def.columns[def.position(column)?].kind;
                    if !matches!(kind, ColumnKind::Text | ColumnKind::Int)
                        || each.iter().any(|value| {
                            !matches!(
                                (kind, value),
                                (ColumnKind::Text, Value::Text(_))
                                    | (ColumnKind::Int, Value::Int(_))
                            )
                        })
                    {
                        return None;
                    }
                    lists.push((column.clone(), kind, each.into_iter().cloned().collect()));
                    Some(Node::All)
                }
                _ => Some(node.clone()),
            },
            _ => Some(node.clone()),
        }
    }
    if !(2..=limit).contains(&combinations(def, node)) {
        return None;
    }
    let mut lists = Vec::new();
    let rest = take(def, node, &mut lists)?;
    (!lists.is_empty()).then_some(Lateral { lists, rest })
}

/// Whether a claim of `node` is read as one join over its lists.
pub(crate) fn joins_lists(def: &Def, node: &Node, limit: usize) -> bool {
    lateral(def, node, limit).is_some()
}

/// How many alternatives the `In` conditions of two or more values of `node` stand for together (1
/// when it has none).
pub(crate) fn combinations(def: &Def, node: &Node) -> usize {
    match node {
        Node::And(a, b) => combinations(def, a).saturating_mul(combinations(def, b)),
        Node::In(column, values) => match distinct(def, column, values) {
            Some(each) if each.len() >= 2 => each.len(),
            _ => 1,
        },
        _ => 1,
    }
}

/// The values of an `In` list the database tells apart, each once, or `None` when it might not:
/// an integer beside a number (`1` and `1.0` are one value), and two values of an instant column
/// (spellings of one instant, `Z` and `+00:00`, are one). A list that is `None` is not split.
fn distinct<'a>(def: &Def, column: &str, values: &'a [Value]) -> Option<Vec<&'a Value>> {
    let mut each: Vec<&Value> = Vec::new();
    for value in values {
        if !each.contains(&value) {
            each.push(value);
        }
    }
    let numbers = |wanted: fn(&Value) -> bool| each.iter().any(|value| wanted(value));
    if numbers(|value| matches!(value, Value::Int(_)))
        && numbers(|value| matches!(value, Value::Real(_)))
    {
        return None;
    }
    let instants = def.position(column).is_some_and(|at| {
        matches!(
            def.columns[at].kind,
            ColumnKind::Timestamp | ColumnKind::TimeSpec
        )
    });
    (!(instants && each.len() >= 2)).then_some(each)
}

/// The filter as the alternatives its `In` conditions of two or more values stand for, one with
/// each value of each (their combinations), when there are between 2 and `limit` of them.
fn split(def: &Def, node: &Node, limit: usize) -> Option<Vec<Node>> {
    fn expand(def: &Def, node: &Node) -> Vec<Node> {
        match node {
            Node::And(a, b) => {
                let (xs, ys) = (expand(def, a), expand(def, b));
                let mut out = Vec::new();
                for x in &xs {
                    for y in &ys {
                        out.push(Node::And(Box::new(x.clone()), Box::new(y.clone())));
                    }
                }
                out
            }
            Node::In(column, values) => match distinct(def, column, values) {
                Some(each) if each.len() >= 2 => each
                    .into_iter()
                    .map(|value| Node::Compare(column.clone(), Op::Eq, value.clone()))
                    .collect(),
                _ => vec![node.clone()],
            },
            _ => vec![node.clone()],
        }
    }
    (2..=limit)
        .contains(&combinations(def, node))
        .then(|| expand(def, node))
}

/// The distinct values of the column at `column` among the rows `candidate` answers, at most `max`,
/// in order, found by jumping from value to value (a recursive `min(column) > last`) in each branch
/// `candidate` splits into.
pub(crate) fn claim_lanes(
    def: &Def,
    candidate: &Filter,
    column: usize,
    max: usize,
    branches: usize,
    dialect: Dialect,
) -> Statement {
    let mut params = Vec::new();
    let table = quote(&def.name);
    let name = quote(def.columns[column].name());
    let max = push(&mut params, Value::from(max));
    let nodes = split(def, &candidate.0, branches).unwrap_or_else(|| vec![candidate.0.clone()]);
    let mut parts = Vec::new();
    for (at, node) in nodes.iter().enumerate() {
        let first = condition(def, node, dialect, &mut params);
        let next = condition(def, node, dialect, &mut params);
        parts.push(format!(
            "SELECT v FROM (WITH RECURSIVE l{at}(v) AS (SELECT min({name}) FROM {table} WHERE \
             {first} UNION ALL SELECT (SELECT min({name}) FROM {table} WHERE {next} AND {name} > \
             l{at}.v) FROM l{at} WHERE l{at}.v IS NOT NULL) SELECT v FROM l{at} WHERE v IS NOT \
             NULL LIMIT {max}) AS coqui_b{at}"
        ));
    }
    Statement::rows(
        format!(
            "SELECT v FROM ({}) AS coqui_u ORDER BY v LIMIT {max}",
            parts.join(" UNION ")
        ),
        params,
    )
}

/// How many rows `candidate` still answers, then how many live claims each of `counting`
/// answers: one row of counts.
pub(crate) fn claim_left(
    def: &Def,
    candidate: &Filter,
    counting: &[&Filter],
    dialect: Dialect,
) -> Statement {
    let mut params = Vec::new();
    let table = quote(&def.name);
    let mut counts = Vec::new();
    for filter in core::iter::once(candidate).chain(counting.iter().copied()) {
        let condition = condition(def, &filter.0, dialect, &mut params);
        counts.push(format!("(SELECT count(*) FROM {table} WHERE {condition})"));
    }
    Statement::rows(format!("SELECT {}", counts.join(", ")), params)
}

/// Adds `by` to the integer column at `column` of the row of `cells`' key, inserting `cells`
/// when there is none; answers the column's value after.
pub(crate) fn increment(
    def: &Def,
    cells: &[Value],
    column: usize,
    by: i64,
    dialect: Dialect,
) -> Result<Statement> {
    let mut statement = insert(
        def,
        &def.name,
        cells,
        Param::Revision(def.name.clone()),
        OnConflict::KeepKey,
        dialect,
    )?;
    let name = quote(def.columns[column].name());
    let by = push(&mut statement.params, Value::Int(by));
    let keep = format!("({}) DO NOTHING", key_columns(def).join(", "));
    let sql = statement.sql.strip_suffix(&keep).unwrap_or(&statement.sql);
    statement.sql = format!(
        "{sql}({}) DO UPDATE SET {name} = {}.{name} + {by}, {revision} = excluded.{revision} \
         RETURNING {name}",
        key_columns(def).join(", "),
        quote(&def.name),
        revision = quote(REVISION),
    );
    statement.rows = true;
    Ok(statement)
}

/// Removes at most `limit` rows of `def` a checked `filter` answers, the first in `order`, and
/// answers them as [`find`] does.
pub(crate) fn take(
    def: &Def,
    filter: &Filter,
    order: &Order,
    limit: usize,
    dialect: Dialect,
) -> Statement {
    let mut params = Vec::new();
    let condition = condition(def, &filter.0, dialect, &mut params);
    let terms = sorted(def, order, dialect, &mut params);
    let by = order_by(&terms);
    let limit = push(&mut params, Value::from(limit));
    let key = key_columns(def).join(", ");
    let table = quote(&def.name);
    let removed = format!(
        "DELETE FROM {table} WHERE ({key}) IN (SELECT {key} FROM {table} WHERE {condition} \
         ORDER BY {by} LIMIT {limit})"
    );
    let select = select_list(def, dialect);
    // SQLite takes RETURNING only at the top of a statement, in no order: it answers what each
    // row sorts by after its columns, and `sort_taken` orders the rows by them.
    let sql = if dialect == Dialect::Postgres {
        format!("WITH taken AS ({removed} RETURNING *) SELECT {select} FROM taken ORDER BY {by}")
    } else {
        let keys: Vec<&str> = terms.iter().map(|term| term.sql.as_str()).collect();
        format!("{removed} RETURNING {select}, {}", keys.join(", "))
    };
    Statement::rows(sql, params)
}

/// Sorts `rows` of `def`, as [`take`] answers them on SQLite, by what each answers after its
/// columns, as SQLite's `ORDER BY` would: numbers before text before bytes, text bytewise, empty
/// values where the order puts them; then drops those values.
pub(crate) fn sort_taken(
    def: &Def,
    order: &Order,
    dialect: Dialect,
    rows: Vec<crate::value::Row>,
) -> Vec<crate::value::Row> {
    use core::cmp::Ordering;
    let terms = sorted(def, order, dialect, &mut Vec::new());
    let width = def
        .columns
        .iter()
        .map(|column| sql_columns(column).len())
        .sum::<usize>()
        + 1;
    let mut rows = rows;
    rows.sort_by(|left, right| {
        terms
            .iter()
            .enumerate()
            .map(|(at, term)| {
                let (a, b) = (left.get(width + at), right.get(width + at));
                let empty = |value: Option<&Value>| matches!(value, None | Some(Value::Null));
                let first = term.empty_first.unwrap_or(!term.descending);
                match (empty(a), empty(b)) {
                    (true, true) => Ordering::Equal,
                    (true, false) if first => Ordering::Less,
                    (true, false) => Ordering::Greater,
                    (false, true) if first => Ordering::Greater,
                    (false, true) => Ordering::Less,
                    (false, false) if term.descending => sqlite_order(a, b).reverse(),
                    (false, false) => sqlite_order(a, b),
                }
            })
            .find(|ordered| ordered.is_ne())
            .unwrap_or(Ordering::Equal)
    });
    rows.into_iter()
        .map(|row| {
            let mut values = row.into_values();
            values.truncate(width);
            crate::value::Row::new(values)
        })
        .collect()
}

/// SQLite's order of two values of one column.
fn sqlite_order(left: Option<&Value>, right: Option<&Value>) -> core::cmp::Ordering {
    use core::cmp::Ordering;
    fn rank(value: Option<&Value>) -> u8 {
        match value {
            None | Some(Value::Null) => 0,
            Some(Value::Int(_) | Value::Real(_)) => 1,
            Some(Value::Text(_)) => 2,
            Some(Value::Bytes(_)) => 3,
        }
    }
    match (left, right) {
        (Some(Value::Int(a)), Some(Value::Int(b))) => a.cmp(b),
        (Some(Value::Text(a)), Some(Value::Text(b))) => a.as_bytes().cmp(b.as_bytes()),
        (Some(Value::Bytes(a)), Some(Value::Bytes(b))) => a.cmp(b),
        (
            Some(a @ (Value::Int(_) | Value::Real(_))),
            Some(b @ (Value::Int(_) | Value::Real(_))),
        ) => {
            let number = |value: &Value| match value {
                #[expect(clippy::cast_precision_loss, reason = "SQLite compares them as reals")]
                Value::Int(int) => *int as f64,
                Value::Real(real) => *real,
                _ => 0.0,
            };
            number(a).partial_cmp(&number(b)).unwrap_or(Ordering::Equal)
        }
        _ => rank(left).cmp(&rank(right)),
    }
}

/// `IN ($1, …)` over `tables`, their names pushed onto `params`.
fn tables_in(tables: &[String], params: &mut Vec<Param>) -> String {
    let places: Vec<String> = tables
        .iter()
        .map(|table| push(params, Value::from(table.as_str())))
        .collect();
    format!("IN ({})", places.join(", "))
}

/// The version a writer of a counter row checks: the higher of the row's own, which every
/// migration of its schema sets first, and the schema's kept version, either one standing alone
/// when the other is empty.
///
/// The row's own is what a writer that waited on the row's lock sees fresh: PostgreSQL reads
/// the locked row again, never another table joined to it. The kept version covers a migration
/// by an earlier build, which raised it and left the counters as they were.
fn row_version(row: &str, dialect: Dialect) -> String {
    let kept = format!("(SELECT s.version FROM {VERSION_TABLE} s WHERE s.name = {row}.owner)");
    if dialect == Dialect::Postgres {
        // GREATEST passes over an empty value.
        format!("GREATEST({row}.version, {kept})")
    } else {
        // SQLite's max is empty when any value is.
        format!("max(COALESCE({row}.version, {kept}), COALESCE({kept}, {row}.version))")
    }
}

/// Each of `tables`' counter and the version of its schema it carries, locked to the end of the
/// transaction on PostgreSQL, the rows taken in the order of the names compared without letter
/// case: one statement whatever the number of tables. SQLite's write transaction holds the
/// whole database.
pub(crate) fn hold(tables: &[String], dialect: Dialect) -> Statement {
    let mut params = Vec::new();
    let names = tables_in(tables, &mut params);
    let (order, lock) = if dialect == Dialect::Postgres {
        (
            "lower(r.tbl COLLATE \"C\"), r.tbl COLLATE \"C\"",
            " FOR UPDATE OF r",
        )
    } else {
        ("lower(r.tbl), r.tbl", "")
    };
    Statement::rows(
        format!(
            "SELECT r.tbl, r.revision, {} FROM {REVISIONS} r WHERE r.tbl {names} \
             ORDER BY {order}{lock}",
            row_version("r", dialect)
        ),
        params,
    )
}

/// `table`'s counter and the version of its schema it carries, locked as [`hold`] locks it,
/// without moving it.
pub(crate) fn lock(table: &str, dialect: Dialect) -> Statement {
    let lock = if dialect == Dialect::Postgres {
        " FOR UPDATE OF r"
    } else {
        ""
    };
    Statement::rows(
        format!(
            "SELECT r.revision, {} FROM {REVISIONS} r WHERE r.tbl = $1{lock}",
            row_version("r", dialect)
        ),
        vec![Param::Value(Value::from(table))],
    )
}

/// Moves `table`'s counter on by one; answers it and the version of its schema it carries.
pub(crate) fn bump(table: &str, dialect: Dialect) -> Statement {
    Statement::rows(
        format!(
            "UPDATE {REVISIONS} SET revision = revision + 1 WHERE tbl = $1 RETURNING revision, {}",
            row_version(REVISIONS, dialect)
        ),
        vec![Param::Value(Value::from(table))],
    )
}

/// The sum of `tables`' counters, each named once.
pub(crate) fn counter_of(tables: &[String], dialect: Dialect) -> Statement {
    let mut params = Vec::new();
    let unique: BTreeSet<&String> = tables.iter().collect();
    let unique: Vec<String> = unique.into_iter().cloned().collect();
    let names = tables_in(&unique, &mut params);
    let sum = if dialect == Dialect::Postgres {
        "COALESCE(sum(revision), 0)::int8"
    } else {
        "COALESCE(sum(revision), 0)"
    };
    Statement::rows(
        format!("SELECT {sum}, count(*) FROM {REVISIONS} WHERE tbl {names}"),
        params,
    )
}

/// A checked filter as SQL, its values pushed onto `params`.
pub(crate) fn condition(
    def: &Def,
    node: &Node,
    dialect: Dialect,
    params: &mut Vec<Param>,
) -> String {
    condition_in(def, node, dialect, params, &quote(&def.name))
}

/// A checked filter as SQL, of rows of a source named `scope` in the statement (its alias, or its
/// table's quoted name): what a correlated subquery inside it refers to.
pub(crate) fn condition_in(
    def: &Def,
    node: &Node,
    dialect: Dialect,
    params: &mut Vec<Param>,
    scope: &str,
) -> String {
    render(def, node, dialect, &mut Place::Sent(params), scope)
}

/// `node` as SQL with its values written in place, as an index's condition holds them.
pub(crate) fn written(def: &Def, node: &Node, dialect: Dialect) -> String {
    render(def, node, dialect, &mut Place::Written, &quote(&def.name))
}

/// Where a filter's values go: sent as parameters, or written into the text.
enum Place<'a> {
    Sent(&'a mut Vec<Param>),
    Written,
}

impl Place<'_> {
    /// The text that stands for `value` of a column of kind `kind`.
    fn put(&mut self, value: &Value, kind: ColumnKind, dialect: Dialect) -> String {
        let value = match (kind, value) {
            (ColumnKind::Real, Value::Int(number)) => Value::Real(*number as f64),
            _ => value.clone(),
        };
        match self {
            Place::Sent(params) => push(params, value),
            Place::Written => literal(&value, kind, dialect),
        }
    }

    /// What stands for the instant `at` in a `Timestamp` column: PostgreSQL's text of it, read
    /// as a `timestamptz`, or SQLite's microseconds.
    fn timestamp(&mut self, at: guatiao::Timestamp, dialect: Dialect) -> String {
        if dialect != Dialect::Postgres {
            return self.put(
                &Value::Int(instant::micros_of(at)),
                ColumnKind::Int,
                dialect,
            );
        }
        let text = instant::postgres_text(at);
        match self {
            Place::Sent(params) => {
                format!("{}::text::timestamptz", push(params, Value::Text(text)))
            }
            Place::Written => format!("'{text}'::timestamptz"),
        }
    }
}

/// The instant a checked filter's `value` names. A filter is checked before it is written, so
/// `value` is an instant's text.
fn instant_value(value: &Value) -> Option<guatiao::Timestamp> {
    match value {
        Value::Text(text) => text.parse().ok(),
        _ => None,
    }
}

/// `column`, a `TimeSpec`, compared with `value` by `op` over its two columns: equality as both
/// columns equal, and an order as a row comparison of (seconds, nanoseconds), which an index
/// on the two columns serves on both stores.
fn compare_timespec(
    column: &str,
    op: &str,
    value: &Value,
    dialect: Dialect,
    place: &mut Place<'_>,
) -> String {
    let Some(at) = instant_value(value) else {
        return "1 = 0".to_owned();
    };
    let seconds = place.put(&Value::Int(at.seconds()), ColumnKind::Int, dialect);
    let nanoseconds = place.put(
        &Value::Int(i64::from(at.nanoseconds())),
        ColumnKind::Int,
        dialect,
    );
    let (whole, below) = (quote(column), quote(&nanoseconds_column(column)));
    if op == "=" {
        format!("({whole} = {seconds} AND {below} = {nanoseconds})")
    } else {
        format!("({whole}, {below}) {op} ({seconds}, {nanoseconds})")
    }
}

/// `column`, a `Timestamp`, compared with `value` by `op`. A value finer than the microseconds
/// the column keeps keeps its meaning against the values stored: with `f` the value floored,
/// below it is `<= f`, above it `> f`, equal to it no row, and other than it every row with a
/// value.
fn compare_timestamp(
    column: &str,
    op: Op,
    value: &Value,
    dialect: Dialect,
    place: &mut Place<'_>,
) -> String {
    let Some(at) = instant_value(value) else {
        return "1 = 0".to_owned();
    };
    let floor = instant::floor_microseconds(at);
    let symbol = if floor == at {
        expr::symbol(op)
    } else {
        match op {
            Op::Lt | Op::Le => "<=",
            Op::Gt | Op::Ge => ">",
            Op::Eq => return "1 = 0".to_owned(),
            Op::Ne => return format!("{} IS NOT NULL", quote(column)),
        }
    };
    format!(
        "{} {symbol} {}",
        quote(column),
        place.timestamp(floor, dialect)
    )
}

/// `value` written as SQL. A number that is not finite was refused when the index was declared.
fn literal(value: &Value, kind: ColumnKind, dialect: Dialect) -> String {
    let postgres = dialect == Dialect::Postgres;
    match value {
        Value::Null => "NULL".to_owned(),
        Value::Int(flag) if kind == ColumnKind::Bool && postgres => {
            if *flag == 0 { "FALSE" } else { "TRUE" }.to_owned()
        }
        Value::Int(number) => number.to_string(),
        Value::Real(number) => format!("{number:?}"),
        Value::Text(text) => format!("'{}'", text.replace('\'', "''")),
        Value::Bytes(bytes) => {
            let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
            if postgres {
                format!("'\\x{hex}'::bytea")
            } else {
                format!("X'{hex}'")
            }
        }
    }
}

/// SQL columns as one value: a column alone, or several as a row.
fn row_of(parts: impl IntoIterator<Item = String>) -> String {
    let parts: Vec<String> = parts.into_iter().collect();
    match &parts[..] {
        [one] => one.clone(),
        _ => format!("({})", parts.join(", ")),
    }
}

/// The alias of a subquery's table correlated with the source named `scope`: one `scope` is not.
fn alias_beside(scope: &str) -> &'static str {
    let named = |alias: &str| {
        scope.eq_ignore_ascii_case(alias) || scope.eq_ignore_ascii_case(&format!("\"{alias}\""))
    };
    if named("s1") { "s2" } else { "s1" }
}

/// The rows of the source `scope` whose `columns` hold none of the rows a plain query of one
/// table answers, as a correlated `NOT EXISTS`, which both stores plan as an anti-join. Its
/// columns may not be empty, so it answers what `NOT IN` would.
fn not_exists(
    def: &Def,
    columns: &[String],
    query: &super::query::Query,
    dialect: Dialect,
    params: &mut Vec<Param>,
    scope: &str,
) -> String {
    let Body::Select(inner) = &query.body else {
        return "1 = 0".to_owned();
    };
    let Ok(inner_def) = inner.def() else {
        return "1 = 0".to_owned();
    };
    let alias = alias_beside(scope);
    let condition = condition_in(inner_def, &inner.filter.0, dialect, params, alias);
    let outer = columns.iter().flat_map(|column| column_parts(def, column));
    let answered = inner
        .names(inner_def)
        .iter()
        .flat_map(|name| column_parts(inner_def, name))
        .collect::<Vec<_>>();
    let pairs: Vec<String> = answered
        .iter()
        .zip(outer)
        .map(|(theirs, ours)| format!("{alias}.{theirs} = {scope}.{ours}"))
        .collect();
    format!(
        "NOT EXISTS (SELECT 1 FROM {} AS {alias} WHERE {condition} AND {})",
        quote(&inner_def.name),
        pairs.join(" AND ")
    )
}

/// The rows past a checked cursor in its order: one row comparison when every column runs one
/// way, which an index on them serves, else the comparison expanded. A `Timestamp` value finer
/// than the microseconds stored is never equal to one, so the comparison ends at it: past its
/// floor ascending, at or before its floor descending.
fn past(def: &Def, cursor: &Cursor, dialect: Dialect, place: &mut Place<'_>) -> String {
    let Ok(keys) = cursor.order.cursor_keys(def) else {
        return "1 = 0".to_owned();
    };
    // Each SQL column, whether it runs descending, and what stands for the cursor's value.
    let mut parts: Vec<(String, bool, String)> = Vec::new();
    let mut ended = false;
    for (key, value) in keys.iter().zip(&cursor.values) {
        let column = quote(&key.column);
        match key.kind {
            ColumnKind::TimeSpec => {
                let Some(at) = instant_value(value) else {
                    return "1 = 0".to_owned();
                };
                let seconds = place.put(&Value::Int(at.seconds()), ColumnKind::Int, dialect);
                let nanos = Value::Int(i64::from(at.nanoseconds()));
                let nanos = place.put(&nanos, ColumnKind::Int, dialect);
                parts.push((column, key.descending, seconds));
                parts.push((
                    quote(&nanoseconds_column(&key.column)),
                    key.descending,
                    nanos,
                ));
            }
            ColumnKind::Timestamp => {
                let Some(at) = instant_value(value) else {
                    return "1 = 0".to_owned();
                };
                let floor = instant::floor_microseconds(at);
                parts.push((column, key.descending, place.timestamp(floor, dialect)));
                if floor != at {
                    ended = true;
                    break;
                }
            }
            kind => parts.push((column, key.descending, place.put(value, kind, dialect))),
        }
    }
    let Some((_, last_descending, _)) = parts.last().cloned() else {
        return "1 = 0".to_owned();
    };
    let inclusive = if ended {
        last_descending
    } else {
        cursor.inclusive
    };
    let symbol = |descending: bool, inclusive: bool| match (descending, inclusive) {
        (false, false) => ">",
        (false, true) => ">=",
        (true, false) => "<",
        (true, true) => "<=",
    };
    if parts
        .iter()
        .all(|(_, descending, _)| *descending == last_descending)
    {
        let op = symbol(last_descending, inclusive);
        let columns = row_of(parts.iter().map(|(column, ..)| column.clone()));
        let values = row_of(parts.iter().map(|(.., value)| value.clone()));
        return format!("{columns} {op} {values}");
    }
    let mut parts = parts.into_iter().rev();
    let Some((column, descending, value)) = parts.next() else {
        return "1 = 0".to_owned();
    };
    let mut text = format!("{column} {} {value}", symbol(descending, inclusive));
    for (column, descending, value) in parts {
        let op = symbol(descending, false);
        text = format!("({column} {op} {value} OR ({column} = {value} AND {text}))");
    }
    text
}

/// The rows whose text index `declared` holds `words`: on SQLite the rows FTS5 names, on
/// PostgreSQL the index's expression against the words, a partial index's rows and-ed in so
/// its index serves.
fn matches(
    def: &Def,
    declared: &Declared,
    words: &Words,
    dialect: Dialect,
    params: &mut Vec<Param>,
) -> String {
    let Declared::Text {
        column,
        search,
        only,
    } = declared
    else {
        return "1 = 0".to_owned();
    };
    if words.terms.is_empty() {
        return "1 = 0".to_owned();
    }
    if dialect != Dialect::Postgres {
        let Some(name) = derived::virtual_name(def, declared) else {
            return "1 = 0".to_owned();
        };
        let at = push(params, Value::Text(words.fts5_query()));
        let select = format!("SELECT rowid FROM {0} WHERE {0} MATCH {at}", quote(&name));
        let mapping = derived::mapping_name(def, declared);
        return derived::sqlite_rows(def, mapping.as_deref(), &select);
    }
    let of = derived::postgres_text(column, *search);
    let found = match (search, words.mode) {
        (TextSearch::Words, mode) => {
            let joined = words.terms.join(" ");
            let at = push(params, Value::Text(joined.clone()));
            let words_of = format!("string_to_array({at}, ' ')");
            match mode {
                Mode::Any => format!("{of} && {words_of}"),
                Mode::All => format!("{of} @> {words_of}"),
                Mode::Phrase => {
                    let spaced = push(params, Value::Text(format!(" {joined} ")));
                    format!(
                        "({of} @> {words_of} AND strpos(' ' || {} || ' ', {spaced}) > 0)",
                        quote(column)
                    )
                }
            }
        }
        (TextSearch::Simple, Mode::Any) => {
            let each: Vec<String> = words
                .terms
                .iter()
                .map(|term| {
                    let at = push(params, Value::Text(term.clone()));
                    format!("plainto_tsquery('simple'::regconfig, {at})")
                })
                .collect();
            format!("{of} @@ ({})", each.join(" || "))
        }
        (TextSearch::Simple, Mode::All) => {
            let at = push(params, Value::Text(words.terms.join(" ")));
            format!("{of} @@ plainto_tsquery('simple'::regconfig, {at})")
        }
        (TextSearch::Simple, Mode::Phrase) => {
            let at = push(params, Value::Text(words.terms.join(" ")));
            format!("{of} @@ phraseto_tsquery('simple'::regconfig, {at})")
        }
    };
    match only {
        Some(only) => format!("({} AND {found})", written(def, only, dialect)),
        None => found,
    }
}

/// The rows whose box, the bounds index's `columns`, is inside or meets `area`: the index
/// narrows by the boxes meeting the area (SQLite's R*Tree keeps bounds rounded outward to 32
/// bits, PostgreSQL's GiST compares with a tolerance), and the row's own columns decide.
fn within(
    def: &Def,
    columns: &[String; 4],
    spatial: Spatial,
    area: &Area,
    dialect: Dialect,
    params: &mut Vec<Param>,
) -> String {
    let values = [area.min_x, area.max_x, area.min_y, area.max_y];
    let postgres = dialect == Dialect::Postgres;
    let narrow = if postgres {
        // PostgreSQL prices `&&` at a fixed 0.5% of the rows whatever the area, and `<@` at 0.1%.
        let [min_x, max_x, min_y, max_y] = values.map(|value| push(params, Value::Real(value)));
        format!(
            "{} && box(point({min_x}, {min_y}), point({max_x}, {max_y}))",
            derived::postgres_box(columns)
        )
    } else {
        let Some(declared) = def
            .declared
            .iter()
            .find(|declared| matches!(declared, Declared::Bounds(_)))
        else {
            return "1 = 0".to_owned();
        };
        let Some(name) = derived::virtual_name(def, declared) else {
            return "1 = 0".to_owned();
        };
        let [min_x, max_x, min_y, max_y] = values.map(|value| push(params, Value::Real(value)));
        let select = format!(
            "SELECT id FROM {} WHERE max_x >= {min_x} AND min_x <= {max_x} AND max_y >= {min_y} \
             AND min_y <= {max_y}",
            quote(&name)
        );
        let mapping = derived::mapping_name(def, declared);
        derived::sqlite_rows(def, mapping.as_deref(), &select)
    };
    let [x0, x1, y0, y1] = columns.each_ref().map(|column| quote(column));
    let [min_x, max_x, min_y, max_y] = values.map(|value| push(params, Value::Real(value)));
    let exact = match spatial {
        Spatial::Within => {
            format!("{x0} >= {min_x} AND {x1} <= {max_x} AND {y0} >= {min_y} AND {y1} <= {max_y}")
        }
        Spatial::Intersects => {
            format!("{x0} <= {max_x} AND {x1} >= {min_x} AND {y0} <= {max_y} AND {y1} >= {min_y}")
        }
    };
    // An upright box. On PostgreSQL the LEAST form equals `x0 <= x1` for every float8 (NaN, ±0 and
    // NULL included), but is priced near every row where a two-column `<=` is priced at a third,
    // so a box holding every row is not estimated at one. Do not write it back as `<=`.
    let upright = if postgres {
        format!(
            "(LEAST({x0}, {x1}) <> {x1} OR {x0} = {x1}) AND (LEAST({y0}, {y1}) <> {y1} OR {y0} = \
             {y1})"
        )
    } else {
        format!("{x0} <= {x1} AND {y0} <= {y1}")
    };
    format!("({narrow} AND {exact} AND {upright})")
}

fn render(def: &Def, node: &Node, dialect: Dialect, place: &mut Place<'_>, scope: &str) -> String {
    let kind = |column: &str| column_kind(def, column).unwrap_or(ColumnKind::Nested);
    match node {
        Node::All => "1 = 1".to_owned(),
        Node::Compare(column, op, value) => match kind(column) {
            ColumnKind::TimeSpec => {
                compare_timespec(column, expr::symbol(*op), value, dialect, place)
            }
            ColumnKind::Timestamp => compare_timestamp(column, *op, value, dialect, place),
            column_kind => format!(
                "{} {} {}",
                quote(column),
                expr::symbol(*op),
                place.put(value, column_kind, dialect)
            ),
        },
        Node::In(_, values) if values.is_empty() => "1 = 0".to_owned(),
        Node::In(column, values) if kind(column) == ColumnKind::TimeSpec => {
            let each: Vec<String> = values
                .iter()
                .map(|value| compare_timespec(column, "=", value, dialect, place))
                .collect();
            format!("({})", each.join(" OR "))
        }
        // A value finer than the column's microseconds equals none of them.
        Node::In(column, values) if kind(column) == ColumnKind::Timestamp => {
            let places: Vec<String> = values
                .iter()
                .filter_map(instant_value)
                .filter(|at| instant::floor_microseconds(*at) == *at)
                .map(|at| place.timestamp(at, dialect))
                .collect();
            if places.is_empty() {
                return "1 = 0".to_owned();
            }
            format!("{} IN ({})", quote(column), places.join(", "))
        }
        Node::In(column, values) => {
            let places: Vec<String> = values
                .iter()
                .map(|value| place.put(value, kind(column), dialect))
                .collect();
            format!("{} IN ({})", quote(column), places.join(", "))
        }
        Node::IsNull(column) => format!("{} IS NULL", quote(column)),
        Node::NotNull(column) => format!("{} IS NOT NULL", quote(column)),
        Node::Prefix(column, prefix) => {
            let at = place.put(&Value::from(prefix.as_str()), ColumnKind::Text, dialect);
            match dialect {
                Dialect::Postgres => format!("starts_with({}, {at})", quote(column)),
                _ => format!("substr({}, 1, length({at})) = {at}", quote(column)),
            }
        }
        // An empty needle is every row that has a value; SQLite's `substr(c, -0)` would read the
        // whole text, so the case is written out.
        Node::Contains(column, needle) | Node::Suffix(column, needle) if needle.is_empty() => {
            format!("{} IS NOT NULL", quote(column))
        }
        Node::Contains(column, needle) => {
            let at = place.put(&Value::from(needle.as_str()), ColumnKind::Text, dialect);
            match dialect {
                Dialect::Postgres => format!("strpos({}, {at}) > 0", quote(column)),
                _ => format!("instr({}, {at}) > 0", quote(column)),
            }
        }
        Node::Suffix(column, suffix) => {
            let at = place.put(&Value::from(suffix.as_str()), ColumnKind::Text, dialect);
            match dialect {
                Dialect::Postgres => {
                    format!("right({}, char_length({at})) = {at}", quote(column))
                }
                _ => format!("substr({}, -length({at})) = {at}", quote(column)),
            }
        }
        Node::InSelect(column, select, given) => {
            // Refused in an index, the one place values are written, and by the filter's check
            // when outside what a clause of this store takes.
            let (Place::Sent(params), Ok(found)) = (place, clause::parameters(select, dialect))
            else {
                return "1 = 0".to_owned();
            };
            let by = u64::try_from(params.len()).unwrap_or(u64::MAX);
            let select = clause::shifted(select, &found, by);
            params.extend(given.iter().cloned().map(Param::Value));
            // The closing parenthesis on a line of its own: a second guard, after the check that
            // refuses comments, against a `--` that would hide it.
            format!("{} IN ({select}\n)", quote(column))
        }
        Node::Expr(op, left, right) => {
            // Refused in an index, the one place values are written, and checked before.
            let (Place::Sent(params), Ok((left, right))) =
                (place, expr::check_compare(def, left, right))
            else {
                return "1 = 0".to_owned();
            };
            Render { dialect, params }.compare(*op, &left, &right)
        }
        Node::InQuery(columns, query) => {
            // Refused in an index, the one place values are written.
            let Place::Sent(params) = place else {
                return "1 = 0".to_owned();
            };
            let outer = row_of(columns.iter().flat_map(|column| column_parts(def, column)));
            format!("{outer} IN ({})", select::subquery(query, dialect, params))
        }
        Node::Past(cursor) => past(def, cursor, dialect, place),
        Node::Matches(column, words) => {
            // Refused in an index, the one place values are written, and checked before.
            let (Place::Sent(params), Some(declared)) = (place, def.text_index(column)) else {
                return "1 = 0".to_owned();
            };
            matches(def, declared, words, dialect, params)
        }
        Node::Area(spatial, area) => {
            let (Place::Sent(params), Some(columns)) = (place, def.bounds()) else {
                return "1 = 0".to_owned();
            };
            within(def, columns, *spatial, area, dialect, params)
        }
        Node::Not(inner) => match (&**inner, place) {
            (Node::InQuery(columns, query), Place::Sent(params)) if query.is_plain() => {
                not_exists(def, columns, query, dialect, params, scope)
            }
            (inner, place) => format!(
                "({}) IS NOT TRUE",
                render(def, inner, dialect, place, scope)
            ),
        },
        Node::And(left, right) => format!(
            "({} AND {})",
            render(def, left, dialect, place, scope),
            render(def, right, dialect, place, scope)
        ),
        Node::Or(left, right) => format!(
            "({} OR {})",
            render(def, left, dialect, place, scope),
            render(def, right, dialect, place, scope)
        ),
    }
}

#[cfg(test)]
mod tests {
    use guatiao::Timestamp;

    use super::*;
    use crate::records::plan::{Const, Part};
    use crate::records::{Expr, Table};

    #[derive(guatiao::ToValue, guatiao::FromValue, guatiao::Schema)]
    struct Lease {
        key: String,
        n: i64,
        expires: Timestamp,
        until: Option<Timestamp>,
    }

    fn def(native: bool) -> Def {
        let table = Table::new::<Lease>("leases")
            .key(&["key"])
            .unique("leases_n_key", &["n"]);
        let table = if native {
            table.native_timestamp("expires").native_timestamp("until")
        } else {
            table
        };
        table.checked().expect("the table is declared").clone()
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|&name| name.to_owned()).collect()
    }

    fn values(params: &[Param]) -> Vec<Value> {
        params
            .iter()
            .map(|param| match param {
                Param::Value(value) => value.clone(),
                other => panic!("not a value: {other:?}"),
            })
            .collect()
    }

    #[test]
    fn a_hold_is_one_statement_with_the_schema_versions() {
        let held = hold(&names(&["b", "a"]), Dialect::Postgres);
        assert_eq!(
            held.sql,
            "SELECT r.tbl, r.revision, GREATEST(r.version, (SELECT s.version FROM \
             coqui_db_schema s WHERE s.name = r.owner)) FROM coqui_db_revisions r WHERE r.tbl IN \
             ($1, $2) ORDER BY lower(r.tbl COLLATE \"C\"), r.tbl COLLATE \"C\" FOR UPDATE OF r"
        );
        assert_eq!(values(&held.params), [Value::from("b"), Value::from("a")]);
        assert_eq!(
            hold(&names(&["b"]), Dialect::Sqlite).sql,
            "SELECT r.tbl, r.revision, max(COALESCE(r.version, (SELECT s.version FROM \
             coqui_db_schema s WHERE s.name = r.owner)), COALESCE((SELECT s.version FROM \
             coqui_db_schema s WHERE s.name = r.owner), r.version)) FROM coqui_db_revisions r \
             WHERE r.tbl IN ($1) ORDER BY lower(r.tbl), r.tbl"
        );
        assert_eq!(
            lock("t", Dialect::Postgres).sql,
            "SELECT r.revision, GREATEST(r.version, (SELECT s.version FROM coqui_db_schema s \
             WHERE s.name = r.owner)) FROM coqui_db_revisions r WHERE r.tbl = $1 FOR UPDATE OF r"
        );
        assert_eq!(
            bump("t", Dialect::Postgres).sql,
            "UPDATE coqui_db_revisions SET revision = revision + 1 WHERE tbl = $1 RETURNING \
             revision, GREATEST(coqui_db_revisions.version, (SELECT s.version FROM \
             coqui_db_schema s WHERE s.name = coqui_db_revisions.owner))"
        );
        let summed = counter_of(&names(&["b", "a", "b"]), Dialect::Postgres);
        assert_eq!(
            summed.sql,
            "SELECT COALESCE(sum(revision), 0)::int8, count(*) FROM coqui_db_revisions WHERE tbl \
             IN ($1, $2)"
        );
        assert_eq!(values(&summed.params), [Value::from("a"), Value::from("b")]);
    }

    fn set(def: &Def, set: &[(&str, Expr)]) -> Vec<(usize, Lowered)> {
        set.iter()
            .map(|(name, value)| {
                let index = def.position(name).expect("a column");
                let lowered = expr::check_set(def, index, &value.0, true).expect("checked");
                (index, lowered)
            })
            .collect()
    }

    fn stamped() -> Vec<(&'static str, Expr)> {
        vec![
            ("expires", Expr::now()),
            (
                "until",
                Expr::column("expires")
                    .add(Expr::duration(core::time::Duration::from_nanos(1_500))),
            ),
        ]
    }

    #[test]
    fn update_where_renders_now_as_parameters_the_executor_fills() {
        let spec = def(false);
        let filter = Filter::eq("n", 1);
        let update = update_where(&spec, &filter, &set(&spec, &stamped()), Dialect::Postgres);
        assert_eq!(
            update.sql,
            "UPDATE \"leases\" SET \"expires\" = $1::int8, \"expires_nsec\" = $2::int8, \
             \"until\" = (\"expires\" + $3::int8 + (\"expires_nsec\" + $4::int8) / 1000000000), \
             \"until_nsec\" = ((\"expires_nsec\" + $4::int8) % 1000000000), \
             \"coqui_db_revision\" = $5 WHERE \"n\" = $6"
        );
        assert_eq!(
            update.params[..5],
            [
                Param::Const(Const::Now, Part::Seconds),
                Param::Const(Const::Now, Part::Nanoseconds),
                Param::Const(Const::Int(1_500), Part::SplitSeconds),
                Param::Const(Const::Int(1_500), Part::SplitNanoseconds),
                Param::Revision("leases".to_owned()),
            ]
        );
        assert!(!update.rows);
        let sqlite = update_where(&spec, &filter, &set(&spec, &stamped()), Dialect::Sqlite);
        assert_eq!(sqlite.sql, update.sql.replace("::int8", ""));
        let native = def(true);
        assert_eq!(
            update_where(
                &native,
                &filter,
                &set(&native, &stamped()),
                Dialect::Postgres
            )
            .sql,
            "UPDATE \"leases\" SET \"expires\" = $1::text::timestamptz, \"until\" = (\"expires\" \
             + $2::int8 * interval '1 microsecond'), \"coqui_db_revision\" = $3 WHERE \"n\" = $4"
        );
        let native_sqlite =
            update_where(&native, &filter, &set(&native, &stamped()), Dialect::Sqlite);
        assert_eq!(
            native_sqlite.sql,
            "UPDATE \"leases\" SET \"expires\" = $1, \"until\" = (\"expires\" + $2), \
             \"coqui_db_revision\" = $3 WHERE \"n\" = $4"
        );
        assert_eq!(
            native_sqlite.params[..2],
            [
                Param::Const(Const::Now, Part::MicrosFloor),
                Param::Const(Const::Int(1_500), Part::SplitMicros),
            ]
        );
    }

    #[test]
    fn a_column_against_now_is_the_column_against_parameters() {
        let due = Expr::column("expires").lt(Expr::now());
        assert_eq!(
            delete_where(&def(false), &due, Dialect::Postgres).sql,
            "DELETE FROM \"leases\" WHERE (\"expires\", \"expires_nsec\") < ($1::int8, $2::int8)"
        );
        let native = delete_where(&def(true), &due, Dialect::Postgres);
        assert_eq!(
            native.sql,
            "DELETE FROM \"leases\" WHERE \"expires\" < $1::text::timestamptz"
        );
        assert_eq!(
            native.params,
            [Param::Const(Const::Now, Part::PostgresCeil)]
        );
        let later = Expr::now().ge(Expr::column("expires"));
        let sqlite = delete_where(&def(true), &later, Dialect::Sqlite);
        assert_eq!(sqlite.sql, "DELETE FROM \"leases\" WHERE \"expires\" <= $1");
        assert_eq!(sqlite.params, [Param::Const(Const::Now, Part::MicrosFloor)]);
    }

    #[test]
    fn take_increment_and_a_unique_table_insert_render_per_store() {
        let spec = def(false);
        let taken = take(
            &spec,
            &Filter::all(),
            &Order::asc("n"),
            2,
            Dialect::Postgres,
        );
        assert_eq!(
            taken.sql,
            "WITH taken AS (DELETE FROM \"leases\" WHERE (\"key\") IN (SELECT \"key\" FROM \
             \"leases\" WHERE 1 = 1 ORDER BY \"n\" ASC, \"key\" ASC LIMIT $1) \
             RETURNING *) SELECT \"key\", \"n\", \
             \"expires\", \"expires_nsec\", \"until\", \"until_nsec\", \"coqui_db_revision\" FROM \
             taken ORDER BY \"n\" ASC, \"key\" ASC"
        );
        assert!(taken.rows);
        let cells = [
            Value::from("k"),
            Value::Int(1),
            Value::from("1970-01-01T00:00:01Z"),
            Value::Null,
        ];
        let incremented = increment(&spec, &cells, 1, 5, Dialect::Sqlite).unwrap();
        assert_eq!(
            incremented.sql,
            "INSERT INTO \"leases\" (\"key\", \"n\", \"expires\", \"expires_nsec\", \"until\", \
             \"until_nsec\", \"coqui_db_revision\") VALUES ($1, $2, $3, $4, $5, $6, $7) ON \
             CONFLICT (\"key\") DO UPDATE SET \"n\" = \"leases\".\"n\" + $8, \
             \"coqui_db_revision\" = excluded.\"coqui_db_revision\" RETURNING \"n\""
        );
        assert_eq!(incremented.params[6], Param::Revision("leases".to_owned()));
        assert_eq!(incremented.params[7], Param::Value(Value::Int(5)));
        let kept = insert(
            &spec,
            "leases",
            &cells,
            Param::Revision("leases".to_owned()),
            OnConflict::KeepAny,
            Dialect::Postgres,
        )
        .unwrap();
        assert!(
            kept.sql.ends_with(") ON CONFLICT DO NOTHING"),
            "{}",
            kept.sql
        );
        let which = which_constraint(&spec, &cells, Dialect::Postgres).unwrap();
        assert_eq!(
            which.sql,
            "SELECT CASE WHEN EXISTS (SELECT 1 FROM \"leases\" WHERE \"key\" = $1) THEN 0 WHEN \
             EXISTS (SELECT 1 FROM \"leases\" WHERE \"n\" = $2) THEN 1 ELSE -1 END"
        );
        assert_eq!(values(&which.params), [Value::from("k"), Value::Int(1)]);
    }

    #[test]
    fn a_comparison_of_two_expressions_renders_by_their_kind() {
        let spec = def(false);
        let mut params = Vec::new();
        let filter = Expr::column("expires")
            .sub(Expr::column("until"))
            .gt(Expr::duration(core::time::Duration::from_secs(1)));
        assert_eq!(
            condition(&spec, &filter.0, Dialect::Sqlite, &mut params),
            "((\"expires\" - \"until\") * 1000000000 + (\"expires_nsec\" - \"until_nsec\")) > $1"
        );
        assert_eq!(
            params,
            [Param::Const(Const::Int(1_000_000_000), Part::Whole)]
        );
        let at = Timestamp::from_unix(5, 7).unwrap();
        let mut params = Vec::new();
        let both = Expr::column("until")
            .coalesce(Expr::column("expires"))
            .eq(Expr::value(Value::from(at)));
        assert_eq!(
            condition(&spec, &both.0, Dialect::Postgres, &mut params),
            "(COALESCE(\"until\", \"expires\") = $1::int8 AND COALESCE(\"until_nsec\", \
             \"expires_nsec\") = $2::int8)"
        );
        assert_eq!(
            params,
            [
                Param::Const(Const::At(at), Part::Seconds),
                Param::Const(Const::At(at), Part::Nanoseconds),
            ]
        );
    }

    /// The text of `filter` on `dialect`.
    fn condition_of(filter: &Filter, dialect: Dialect) -> String {
        condition(&def(false), &filter.0, dialect, &mut Vec::new())
    }

    #[test]
    fn products_floor_least_and_byte_length_render_alike_on_both_stores() {
        let n = || Expr::column("n");
        let quotient = n().mul(Expr::value(3)).div(n()).gt(Expr::value(0));
        assert_eq!(
            condition_of(&quotient, Dialect::Sqlite),
            "(CASE WHEN (\"n\" * $1) = (-9223372036854775807 - 1) AND \"n\" = -1 THEN \
             abs((\"n\" * $1)) ELSE ((\"n\" * $1) / \"n\") END) > $2"
        );
        // A divisor given as a value other than -1 cannot take a quotient past 64 bits.
        let halved = n().div(Expr::value(2)).gt(Expr::value(0));
        assert_eq!(condition_of(&halved, Dialect::Sqlite), "(\"n\" / $1) > $2");
        assert_eq!(
            condition_of(&quotient, Dialect::Postgres),
            "((\"n\" * $1::int8) / NULLIF(\"n\", 0)) > $2::int8"
        );
        let floored = n().add(Expr::value(0.5)).floor().lt(Expr::value(0));
        assert_eq!(
            condition_of(&floored, Dialect::Sqlite),
            "(CASE WHEN (\"n\" + $1) >= 9223372036854775808.0 OR (\"n\" + $1) < \
             -9223372036854775808.0 THEN abs((-9223372036854775807 - 1) + (CAST((\"n\" + $1) AS \
             INTEGER) - CAST((\"n\" + $1) AS INTEGER))) ELSE (CAST((\"n\" + $1) AS INTEGER) - \
             ((\"n\" + $1) < CAST((\"n\" + $1) AS INTEGER))) END) < $2"
        );
        assert_eq!(
            condition_of(&floored, Dialect::Postgres),
            "floor((\"n\" + $1::float8))::int8 < $2::int8"
        );
        let least = n().least(Expr::value(2.5)).le(Expr::value(1));
        assert_eq!(
            condition_of(&least, Dialect::Sqlite),
            "min(CAST(\"n\" AS REAL), $1) <= $2"
        );
        assert_eq!(
            condition_of(&least, Dialect::Postgres),
            "LEAST(\"n\", $1::float8) <= $2::int8"
        );
        let length = Expr::column("key")
            .byte_length()
            .eq(Expr::value("é").byte_length());
        assert_eq!(
            condition_of(&length, Dialect::Sqlite),
            "length(CAST(\"key\" AS BLOB)) = length(CAST($1 AS BLOB))"
        );
        assert_eq!(
            condition_of(&length, Dialect::Postgres),
            "octet_length(\"key\") = octet_length($1::text)"
        );
        let spec = def(false);
        let refused = |filter: Filter| filter.check(&spec, None).unwrap_err().to_string();
        assert!(refused(Expr::column("expires").mul(Expr::value(2)).gt(n())).contains("instant"));
        assert!(refused(Expr::column("key").floor().gt(n())).contains("floor takes a number"));
        assert!(refused(n().byte_length().gt(n())).contains("text or bytes"));
        assert!(refused(n().least(Expr::column("key")).gt(n())).contains("least takes numbers"));
        // An integer's floor is the integer: nothing is sent for it.
        assert_eq!(
            condition_of(&n().floor().eq(Expr::value(1)), Dialect::Postgres),
            "\"n\" = $1::int8"
        );
    }
}
