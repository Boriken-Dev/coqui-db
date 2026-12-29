// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A record as column values and back, streamed: a record type and a [`guatiao::Value`] both
//! walk, so one mapping serves both, and a nested field goes to its wire bytes in one step.

#![cfg_attr(
    not(any(feature = "sqlite", feature = "postgres")),
    allow(dead_code, reason = "only a store reads and writes rows")
)]

use core::convert::Infallible;
use core::marker::PhantomData;

use guatiao::value::visit::{
    Build, FromWalk, ListVisitor, ListWalker, MapVisitor, MapWalker, Seed, Visitor, Walk, Walker,
};
use guatiao::value::wire::{self, Decoder};
use guatiao::{MapError, Timestamp, ValueError};

use super::flat::Slot;
use super::instant::{self, INSTANTS};
use super::table::{Column, ColumnKind, Def};
use super::vector::{self, NUMBER, Vector};
use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::value::Value;

/// How the key of a row written is given.
#[derive(Clone, Copy)]
pub(crate) enum KeyGiven<'a> {
    /// Not given: every key column is a field of the record.
    No,
    /// Not given: the database assigns the key, whose column is left empty here.
    Assigned,
    /// The whole key, in order: a part for a field of the record must equal it.
    Whole(&'a [Value]),
    /// The parts of the key outside the record, in key order: what a copy keeps of a row whose
    /// record it converted.
    Outside(&'a [Value]),
    /// The whole key, one whole number a copy takes across by position, into the column beside
    /// the record or into the record's field.
    Kept(&'a Value),
}

/// The key `key` as `def` keeps it, or `Usage` for one that does not fit: a part too many or
/// too few, or of another kind. An instant's part is its RFC 3339 text as its column keeps it
/// (floored to its microsecond for a `Timestamp`), written as a `Timestamp` writes it, so one
/// instant is one key however its offset was spelled, and a key names the row a write of it
/// made.
pub(crate) fn check_key(def: &Def, key: &[Value]) -> Result<Vec<Value>> {
    if key.len() != def.key.len() {
        return Err(Error::usage(format!(
            "table {} has a key of {} part(s), not {}",
            def.name,
            def.key.len(),
            key.len()
        )));
    }
    let mut kept = Vec::with_capacity(key.len());
    for (part, index) in key.iter().zip(&def.key) {
        let column = &def.columns[*index];
        let fits = match (column.kind(), part) {
            (ColumnKind::Timestamp | ColumnKind::TimeSpec, Value::Text(text)) => {
                instant_text(text, column.kind()).map(Value::Text)
            }
            (ColumnKind::Int, Value::Int(_))
            | (ColumnKind::Text, Value::Text(_))
            | (ColumnKind::Bytes, Value::Bytes(_)) => Some(part.clone()),
            _ => None,
        };
        let Some(fits) = fits else {
            let takes = match column.kind() {
                ColumnKind::Timestamp | ColumnKind::TimeSpec => {
                    "an RFC 3339 date-time as text (Value::from of a guatiao Timestamp)"
                }
                kind => kind_name(kind),
            };
            return Err(Error::usage(format!(
                "table {}: key column {} takes {takes}",
                def.name,
                column.name(),
            )));
        };
        kept.push(fits);
    }
    Ok(kept)
}

/// The value of every column of `def` for `row`, in column order: the record's fields, a
/// default or an empty value for a field it leaves out, and the key columns `key` gives.
pub(crate) fn encode<T: Walk + ?Sized>(
    def: &Def,
    row: &T,
    key: KeyGiven<'_>,
) -> Result<Vec<Value>> {
    let mut state = State {
        cells: vec![None; def.columns.len()],
        groups: vec![Presence::Absent; def.groups.len()],
        refused: None,
    };
    row.walk(Record {
        def,
        state: &mut state,
    })
    .and_then(|()| settle(def, &mut state))
    .map_err(|refusal| refusal.into_error(def))?;
    let State {
        mut cells,
        groups,
        refused,
    } = state;
    let outside: Vec<usize> = def
        .key
        .iter()
        .copied()
        .filter(|index| !def.columns[*index].is_field())
        .collect();
    let compared = match key {
        KeyGiven::No => {
            if let Some(index) = outside.first() {
                let column = &def.columns[*index];
                return Err(Error::usage(if column.is_assigned() {
                    format!(
                        "table {} keys on {}, which the database assigns: insert_assigned \
                         adds a row, insert_at and put_at give the key",
                        def.name,
                        column.name()
                    )
                } else {
                    format!(
                        "table {} keys on {}, which is outside the record: give the key",
                        def.name,
                        column.name()
                    )
                }));
            }
            None
        }
        KeyGiven::Assigned => {
            let Some(index) = def.assigned() else {
                return Err(Error::usage(format!(
                    "table {} has no key the database assigns: insert adds its rows",
                    def.name
                )));
            };
            let column = &def.columns[index];
            if column.is_field()
                && let Some(Value::Int(given)) = cells[index]
                && given != 0
            {
                return Err(Error::usage(format!(
                    "table {}: insert_assigned assigns field {}, which holds a key already: \
                     insert, put, insert_at and put_at keep a key given",
                    def.name,
                    column.name()
                )));
            }
            cells[index] = Some(Value::Null);
            None
        }
        KeyGiven::Whole(key) => {
            let key = check_key(def, key)?;
            for (part, index) in key.iter().zip(&def.key) {
                if !def.columns[*index].is_field() {
                    cells[*index] = Some(part.clone());
                }
            }
            Some(key)
        }
        KeyGiven::Outside(parts) => {
            if parts.len() != outside.len() {
                return Err(Error::invalid_data(format!(
                    "table {}: a copied row lacks its key outside the record",
                    def.name
                )));
            }
            for (part, index) in parts.iter().zip(&outside) {
                cells[*index] = Some(part.clone());
            }
            None
        }
        KeyGiven::Kept(part) => {
            let [index] = def.key[..] else {
                return Err(Error::invalid_data(format!(
                    "table {}: a copy takes one key across, and the table's has {} parts",
                    def.name,
                    def.key.len()
                )));
            };
            let column = &def.columns[index];
            if column.is_field() && column.is_assigned() && *part == Value::Int(0) {
                return Err(Error::invalid_data(format!(
                    "table {}: a copied row is keyed 0, which in field {} marks a record the \
                     database has not given its key",
                    def.name,
                    column.name()
                )));
            }
            // A column beside the record is never filled by the walk; a field is empty or 0 when
            // the old table kept the key beside its record, so the converter never saw it.
            match &cells[index] {
                None | Some(Value::Int(0)) => cells[index] = Some(part.clone()),
                Some(held) if held == part => {}
                Some(_) => {
                    return Err(Error::invalid_data(format!(
                        "table {}: the converted record's field {} is not the key its row had, \
                         which a copy keeps",
                        def.name,
                        column.name()
                    )));
                }
            }
            None
        }
    };
    let mut out = Vec::with_capacity(cells.len());
    for (index, cell) in cells.into_iter().enumerate() {
        let column = &def.columns[index];
        let cell = match cell {
            Some(cell) => cell,
            None if column
                .group
                .is_some_and(|group| groups[group] != Presence::Present) =>
            {
                Value::Null
            }
            None => match column.default() {
                Some(default) => cell_of(def, index, default)
                    .map_err(|refusal| refusal.into_error(def))?
                    .unwrap_or(Value::Null),
                None if column.optional => Value::Null,
                None => {
                    return Err(Error::invalid_data(format!(
                        "table {}: the record lacks field {}",
                        def.name,
                        column.name()
                    )));
                }
            },
        };
        out.push(cell);
    }
    if let Some(key) = compared {
        for (part, index) in key.iter().zip(&def.key) {
            if def.columns[*index].is_field() && out[*index] != *part {
                return Err(Error::usage(format!(
                    "table {}: the key given is not the record's own {}",
                    def.name,
                    def.columns[*index].name()
                )));
            }
        }
    }
    match refused {
        None => Ok(out),
        Some(reason) if matches!(key, KeyGiven::Assigned) => {
            Err(Error::invalid_data(format!("table {}: {reason}", def.name)))
        }
        Some(reason) => Err(row_refused(def, &out, reason)),
    }
}

/// The record `cells`, one per column of `def` as [`from_stored`] reads them, as a `T`. An empty
/// column is a field the record leaves out.
pub(crate) fn decode<T: FromWalk>(def: &Def, cells: &[Value]) -> Result<T> {
    let mut failure = None;
    let read = T::from_walk(RowWalker {
        def,
        cells,
        failure: &mut failure,
    });
    if let Some(failure) = failure {
        return Err(failure);
    }
    read.map_err(|error| {
        row_refused(
            def,
            cells,
            format_args!("a stored row does not read as its record: {error}"),
        )
    })
}

/// `InvalidData` for the stored row `cells` of `def`, naming the table and the row by its key
/// (as [`shown_key`] shows it) before `reason`, and carrying the whole key.
fn row_refused(def: &Def, cells: &[Value], reason: impl core::fmt::Display) -> Error {
    keyed_refused(def, key_of(def, cells), reason)
}

/// As [`row_refused`], for the row of `def` whose key's SQL columns hold `stored`, in order, as
/// a query reads them.
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) fn stored_refused(
    def: &Def,
    stored: Vec<Value>,
    reason: impl core::fmt::Display,
) -> Error {
    let mut stored = stored.into_iter();
    let mut next = || stored.next().unwrap_or(Value::Null);
    let key = def
        .key
        .iter()
        .map(|index| {
            let column = &def.columns[*index];
            match column.kind() {
                ColumnKind::TimeSpec => instant_of_timespec(column.name(), next(), next()),
                ColumnKind::Timestamp => instant_of_micros(column.name(), next()),
                _ => Ok(next()),
            }
            .unwrap_or(Value::Null)
        })
        .collect();
    keyed_refused(def, key, reason)
}

fn keyed_refused(def: &Def, key: Vec<Value>, reason: impl core::fmt::Display) -> Error {
    Error::invalid_data(format!(
        "table {}, row keyed {}: {reason}",
        def.name,
        shown_key(&key)
    ))
    .with_row_key(key)
}

/// A key as a message shows it: its parts in order, text quoted and bytes in hexadecimal.
pub(crate) fn shown_key(key: &[Value]) -> String {
    let parts: Vec<String> = key
        .iter()
        .map(|part| match part {
            Value::Null => "NULL".to_owned(),
            Value::Int(value) => value.to_string(),
            Value::Real(value) => format!("{value:?}"),
            // A text or bytes key may be a secret (a token, a digest): its length locates the row
            // without quoting it.
            Value::Text(text) => format!("<text of {} bytes>", text.len()),
            Value::Bytes(bytes) => format!("<{} bytes>", bytes.len()),
        })
        .collect();
    match &parts[..] {
        [one] => one.clone(),
        _ => format!("({})", parts.join(", ")),
    }
}

/// The value column `index` of `def` takes when a row leaves it out: its default, else empty.
pub(crate) fn default_cell(def: &Def, index: usize) -> Result<Value> {
    match def.columns[index].default() {
        Some(default) => Ok(cell_of(def, index, default)
            .map_err(|refusal| refusal.into_error(def))?
            .unwrap_or(Value::Null)),
        None => Ok(Value::Null),
    }
}

/// Why column `index`'s default is no value of it, if it has one that is not.
pub(crate) fn default_refused(def: &Def, index: usize) -> Option<String> {
    let refused = cell_of(def, index, def.columns[index].default()?).err()?;
    Some(match refused {
        Refusal::Value(error) => error.to_string(),
        Refusal::Field(reason) | Refusal::Vector(reason) => reason,
    })
}

/// The key of a row, `cells` in column order.
pub(crate) fn key_of(def: &Def, cells: &[Value]) -> Vec<Value> {
    def.key.iter().map(|index| cells[*index].clone()).collect()
}

fn kind_name(kind: ColumnKind) -> &'static str {
    match kind {
        ColumnKind::Int => "a whole number of 64 bits",
        ColumnKind::Real => "a number",
        ColumnKind::Text => "text",
        ColumnKind::Bytes => "bytes",
        ColumnKind::Bool => "true or false",
        ColumnKind::Timestamp | ColumnKind::TimeSpec => "an RFC 3339 date-time",
        ColumnKind::Nested => "a value",
        ColumnKind::Vector => "a list of numbers",
    }
}

/// The instant `text` names as a column of `kind` keeps it, written as a `Timestamp` writes it:
/// floored to its microsecond for a `Timestamp`. `None` when `text` is not an RFC 3339
/// date-time.
pub(crate) fn instant_text(text: &str, kind: ColumnKind) -> Option<String> {
    let at = text.parse::<Timestamp>().ok()?;
    Some(match kind {
        ColumnKind::Timestamp => instant::floor_microseconds(at).to_string(),
        _ => at.to_string(),
    })
}

/// The instant a row's value for an instant column names, if any.
fn instant_in(value: &Value) -> Result<Option<Timestamp>> {
    match value {
        Value::Null => Ok(None),
        Value::Text(text) => text
            .parse()
            .map(Some)
            .map_err(|_| Error::invalid_data("an instant is not an RFC 3339 date-time")),
        _ => Err(Error::invalid_data(
            "an instant is not an RFC 3339 date-time",
        )),
    }
}

/// How a column of a table is kept in SQL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Layout {
    /// One SQL column, of the column's own kind.
    One,
    /// A `TimeSpec`: whole seconds, then the nanoseconds after them.
    TimeSpec,
    /// A `Timestamp`: its microseconds since 1970, which SQLite keeps and PostgreSQL's
    /// `timestamptz` is read as.
    Micros,
    /// An instant in one column, as an earlier layout kept it: an integer of nanoseconds since
    /// 1970-01-01T00:00:00Z, or a real number of Unix seconds. Only a copy reads it.
    Single,
}

/// How each column of `def` is kept in a table this crate made.
pub(crate) fn layouts(def: &Def) -> Vec<Layout> {
    def.columns
        .iter()
        .map(|column| match column.kind() {
            ColumnKind::TimeSpec => Layout::TimeSpec,
            ColumnKind::Timestamp => Layout::Micros,
            _ => Layout::One,
        })
        .collect()
}

/// The values of `column`'s SQL columns on `dialect` for its value `cell`: a `TimeSpec`'s
/// seconds and nanoseconds, and a `Timestamp` as SQLite's microseconds or the text PostgreSQL
/// reads it from.
pub(crate) fn sql_values(column: &Column, cell: &Value, dialect: Dialect) -> Result<Vec<Value>> {
    match column.kind() {
        ColumnKind::TimeSpec => Ok(match instant_in(cell)? {
            Some(at) => vec![
                Value::Int(at.seconds()),
                Value::Int(i64::from(at.nanoseconds())),
            ],
            None => vec![Value::Null, Value::Null],
        }),
        ColumnKind::Timestamp => Ok(vec![match instant_in(cell)? {
            Some(at) if dialect == Dialect::Postgres => Value::Text(instant::postgres_text(at)),
            Some(at) => Value::Int(instant::micros_of(at)),
            None => Value::Null,
        }]),
        _ => Ok(vec![cell.clone()]),
    }
}

/// The values of a stored row's SQL columns, each column of `def` kept as `layouts` says, as
/// one value per column: an instant as its RFC 3339 text. An instant of one column empty and
/// the other not, outside what a `Timestamp` holds, or of another kind is `InvalidData`, naming
/// the table, the row and the column.
pub(crate) fn from_stored(def: &Def, layouts: &[Layout], stored: Vec<Value>) -> Result<Vec<Value>> {
    let mut stored = stored.into_iter();
    let mut cells = Vec::with_capacity(def.columns.len());
    let mut failure = None;
    for (column, layout) in def.columns.iter().zip(layouts) {
        let first = stored.next().unwrap_or(Value::Null);
        let name = column.name();
        let read = match layout {
            Layout::One => Ok(first),
            Layout::TimeSpec => {
                let second = stored.next().unwrap_or(Value::Null);
                instant_of_timespec(name, first, second)
            }
            Layout::Micros => instant_of_micros(name, first),
            Layout::Single => instant_of_single(name, first),
        };
        match read {
            Ok(cell) => cells.push(cell),
            Err(reason) => {
                failure.get_or_insert(reason);
                cells.push(Value::Null);
            }
        }
    }
    match failure {
        Some(reason) => Err(row_refused(def, &cells, reason)),
        None => Ok(cells),
    }
}

/// The instant the `TimeSpec` column `name` keeps as `seconds` and `nanoseconds`.
fn instant_of_timespec(
    name: &str,
    seconds: Value,
    nanoseconds: Value,
) -> core::result::Result<Value, String> {
    match (seconds, nanoseconds) {
        (Value::Null, Value::Null) => Ok(Value::Null),
        (Value::Int(seconds), Value::Int(nanoseconds)) => {
            instant::timespec_instant(seconds, nanoseconds)
                .map(|at| Value::Text(at.to_string()))
                .ok_or_else(|| {
                    format!(
                        "column {name} holds {seconds} seconds and {nanoseconds} nanoseconds, \
                         outside the instants a record keeps, {INSTANTS}"
                    )
                })
        }
        (Value::Null, _) | (_, Value::Null) => Err(format!(
            "column {name} holds an instant with one of its two columns empty: its seconds and \
             its nanoseconds are both empty or neither"
        )),
        // A table that is not STRICT takes a real from SQL into an INTEGER column.
        (Value::Real(number), _) | (_, Value::Real(number)) => Err(format!(
            "column {name} holds the real number {number:?}, where whole seconds and \
             nanoseconds are kept"
        )),
        _ => Err(format!(
            "column {name} holds a value of another kind than an instant's seconds and \
             nanoseconds"
        )),
    }
}

/// The instant the `Timestamp` column `name` keeps as `micros` since 1970.
fn instant_of_micros(name: &str, micros: Value) -> core::result::Result<Value, String> {
    match micros {
        Value::Null => Ok(Value::Null),
        Value::Int(micros) => instant::micros_instant(micros)
            .map(|at| Value::Text(at.to_string()))
            .ok_or_else(|| {
                format!(
                    "column {name} holds {micros} microseconds since 1970, outside the instants \
                     a record keeps, {INSTANTS}"
                )
            }),
        // A table that is not STRICT takes a real from SQL into an INTEGER column.
        Value::Real(number) => Err(format!(
            "column {name} holds the real number {number:?}, where whole microseconds are kept"
        )),
        _ => Err(format!(
            "column {name} holds a value of another kind than an instant"
        )),
    }
}

/// The instant an instant column of an earlier layout keeps in one column: an integer is
/// nanoseconds since 1970-01-01T00:00:00Z, a real number Unix seconds.
fn instant_of_single(name: &str, value: Value) -> core::result::Result<Value, String> {
    match value {
        Value::Null => Ok(Value::Null),
        Value::Int(nanoseconds) => instant::instant_of(nanoseconds)
            .map(|at| Value::Text(at.to_string()))
            .ok_or_else(|| format!("column {name} holds {nanoseconds} nanoseconds, no instant")),
        Value::Real(seconds) => instant::instant_of_seconds(seconds)
            .map(|at| Value::Text(at.to_string()))
            .ok_or_else(|| {
                format!(
                    "column {name} holds {seconds:?} Unix seconds, outside the instants a record \
                     keeps, {INSTANTS}"
                )
            }),
        _ => Err(format!(
            "column {name} holds a value of another kind than an instant"
        )),
    }
}

/// Why a record could not be written.
enum Refusal {
    Value(ValueError),
    Field(String),
    /// What a vector column does not take: said once the row's key is known.
    Vector(String),
}

impl From<ValueError> for Refusal {
    fn from(error: ValueError) -> Self {
        Self::Value(error)
    }
}

impl Refusal {
    fn into_error(self, def: &Def) -> Error {
        match self {
            Self::Value(error) => Error::invalid_data(format!(
                "table {}: the record could not be written: {error}",
                def.name
            )),
            Self::Field(reason) | Self::Vector(reason) => {
                Error::invalid_data(format!("table {}: {reason}", def.name))
            }
        }
    }
}

/// A visitor never asked for a list: it refuses the list before one is made.
struct Never<O>(Infallible, PhantomData<O>);

impl<O> ListVisitor for Never<O> {
    type Ok = O;
    type Error = Refusal;

    fn item<W: Walk + ?Sized>(&mut self, _: &W) -> core::result::Result<(), Refusal> {
        match self.0 {}
    }

    fn end(self) -> core::result::Result<O, Refusal> {
        match self.0 {}
    }
}

impl<O> MapVisitor for Never<O> {
    type Ok = O;
    type Error = Refusal;

    fn entry<W: Walk + ?Sized>(&mut self, _: &str, _: &W) -> core::result::Result<(), Refusal> {
        match self.0 {}
    }

    fn end(self) -> core::result::Result<O, Refusal> {
        match self.0 {}
    }
}

/// What a record written so far holds: a value per column, and whether each flattened field
/// was there.
struct State {
    cells: Vec<Option<Value>>,
    groups: Vec<Presence>,
    /// Why a vector column does not take its field, the first of them.
    refused: Option<String>,
}

/// Whether a record holds a flattened field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Presence {
    Absent,
    Null,
    Present,
}

/// Settles each flattened field the record left out: its default, else empty when it may be.
/// A field inside one that is not there is not there either.
fn settle(def: &Def, state: &mut State) -> core::result::Result<(), Refusal> {
    for (index, group) in def.groups.iter().enumerate() {
        if group
            .parent
            .is_some_and(|parent| state.groups[parent] != Presence::Present)
        {
            state.groups[index] = Presence::Null;
            continue;
        }
        if state.groups[index] == Presence::Absent
            && let Some(default) = &group.default
        {
            default.walk(GroupOf {
                def,
                group: index,
                state: &mut *state,
            })?;
        }
        if state.groups[index] == Presence::Absent {
            if !group.optional {
                return Err(Refusal::Field(format!(
                    "the record lacks field {}",
                    group.name
                )));
            }
            state.groups[index] = Presence::Null;
        }
    }
    Ok(())
}

/// The top of a record, which must be a map of its fields.
struct Record<'a, 's> {
    def: &'a Def,
    state: &'s mut State,
}

fn not_a_map() -> Refusal {
    Refusal::Field("a record is a map of its fields".to_owned())
}

impl<'a, 's> Visitor for Record<'a, 's> {
    type Ok = ();
    type Error = Refusal;
    type List = Never<()>;
    type Map = Fields<'a, 's>;

    fn absent(self) -> core::result::Result<(), Refusal> {
        Err(not_a_map())
    }
    fn null(self) -> core::result::Result<(), Refusal> {
        Err(not_a_map())
    }
    fn bool(self, _: bool) -> core::result::Result<(), Refusal> {
        Err(not_a_map())
    }
    fn number(self, _: &str) -> core::result::Result<(), Refusal> {
        Err(not_a_map())
    }
    fn string(self, _: &str) -> core::result::Result<(), Refusal> {
        Err(not_a_map())
    }
    fn bytes(self, _: &[u8]) -> core::result::Result<(), Refusal> {
        Err(not_a_map())
    }
    fn list(self, _: Option<usize>) -> core::result::Result<Never<()>, Refusal> {
        Err(not_a_map())
    }
    fn map(self, _: Option<usize>) -> core::result::Result<Fields<'a, 's>, Refusal> {
        Ok(Fields {
            def: self.def,
            container: None,
            state: self.state,
        })
    }
}

/// A flattened field's value, which must be a map of its fields, or null when it may be.
struct GroupOf<'a, 's> {
    def: &'a Def,
    group: usize,
    state: &'s mut State,
}

impl GroupOf<'_, '_> {
    fn refuse(&self, what: &str) -> Refusal {
        Refusal::Field(format!(
            "field {} is {what} where a map was needed",
            self.def.groups[self.group].name
        ))
    }
}

impl<'a, 's> Visitor for GroupOf<'a, 's> {
    type Ok = ();
    type Error = Refusal;
    type List = Never<()>;
    type Map = Fields<'a, 's>;

    fn absent(self) -> core::result::Result<(), Refusal> {
        Ok(())
    }
    fn null(self) -> core::result::Result<(), Refusal> {
        if !self.def.groups[self.group].optional {
            return Err(Refusal::Field(format!(
                "field {} is null and may not be",
                self.def.groups[self.group].name
            )));
        }
        self.state.groups[self.group] = Presence::Null;
        Ok(())
    }
    fn bool(self, _: bool) -> core::result::Result<(), Refusal> {
        Err(self.refuse("true or false"))
    }
    fn number(self, _: &str) -> core::result::Result<(), Refusal> {
        Err(self.refuse("a number"))
    }
    fn string(self, _: &str) -> core::result::Result<(), Refusal> {
        Err(self.refuse("text"))
    }
    fn bytes(self, _: &[u8]) -> core::result::Result<(), Refusal> {
        Err(self.refuse("bytes"))
    }
    fn list(self, _: Option<usize>) -> core::result::Result<Never<()>, Refusal> {
        Err(self.refuse("a list"))
    }
    fn map(self, _: Option<usize>) -> core::result::Result<Fields<'a, 's>, Refusal> {
        self.state.groups[self.group] = Presence::Present;
        Ok(Fields {
            def: self.def,
            container: Some(self.group),
            state: self.state,
        })
    }
}

/// The fields of a record, or of a flattened field, as they are walked, each put in its column.
struct Fields<'a, 's> {
    def: &'a Def,
    container: Option<usize>,
    state: &'s mut State,
}

impl MapVisitor for Fields<'_, '_> {
    type Ok = ();
    type Error = Refusal;

    fn entry<W: Walk + ?Sized>(
        &mut self,
        key: &str,
        value: &W,
    ) -> core::result::Result<(), Refusal> {
        match self.def.slot(self.container, key) {
            Some(Slot::Column(index)) => {
                if self.state.cells[index].is_some() {
                    return Err(Refusal::Field(format!(
                        "field {} is given twice",
                        self.def.columns[index].name()
                    )));
                }
                self.state.cells[index] = match cell_of(self.def, index, value) {
                    Err(Refusal::Vector(reason)) => {
                        self.state.refused.get_or_insert(reason);
                        Some(Value::Null)
                    }
                    cell => cell?,
                };
                Ok(())
            }
            Some(Slot::Group(group)) => {
                if self.state.groups[group] != Presence::Absent {
                    return Err(Refusal::Field(format!(
                        "field {} is given twice",
                        self.def.groups[group].name
                    )));
                }
                value.walk(GroupOf {
                    def: self.def,
                    group,
                    state: &mut *self.state,
                })
            }
            None => Err(Refusal::Field(match self.container {
                Some(group) => format!("field {} has no field {key}", self.def.groups[group].name),
                None => format!("the record has no field {key}"),
            })),
        }
    }

    fn end(self) -> core::result::Result<(), Refusal> {
        Ok(())
    }
}

/// The value of column `index` for a field's `value`; `None` when the value is absent.
fn cell_of<W: Walk + ?Sized>(
    def: &Def,
    index: usize,
    value: &W,
) -> core::result::Result<Option<Value>, Refusal> {
    let column = &def.columns[index];
    let name = column.name();
    if column.kind() == ColumnKind::Nested {
        let bytes = wire::to_bytes_of(value)?;
        if bytes == wire::to_bytes(&guatiao::Value::absent())? {
            return Ok(None);
        }
        if column.is_nullable() && bytes == wire::to_bytes(&guatiao::Value::null())? {
            return Ok(Some(Value::Null));
        }
        return Ok(Some(Value::Bytes(bytes)));
    }
    if let Some(vector) = column.vector() {
        return vector_cell(column, vector, value);
    }
    let scalar = value.walk(ScalarOf)?;
    let refused = |what: &str| {
        Refusal::Field(format!(
            "field {name} is {what} where {} was needed",
            kind_name(column.kind())
        ))
    };
    let cell = match (column.kind(), scalar) {
        (_, Scalar::Absent) => return Ok(None),
        (_, Scalar::Null) if column.is_nullable() => Value::Null,
        (_, Scalar::Null) => {
            return Err(Refusal::Field(format!(
                "field {name} is null and its column may not be empty"
            )));
        }
        (ColumnKind::Int, Scalar::Number(text)) => Value::Int(
            text.parse()
                .map_err(|_| refused("a number out of its range"))?,
        ),
        (ColumnKind::Real, Scalar::Number(text)) => match text.parse::<f64>() {
            Ok(number) if number.is_finite() => Value::Real(number),
            _ => return Err(refused("a number out of its range")),
        },
        (ColumnKind::Text, Scalar::Text(text)) => Value::Text(text),
        (ColumnKind::Bytes, Scalar::Bytes(bytes)) => Value::Bytes(bytes),
        (ColumnKind::Bool, Scalar::Bool(flag)) => Value::from(flag),
        (ColumnKind::Timestamp | ColumnKind::TimeSpec, Scalar::Text(text)) => {
            match instant_text(&text, column.kind()) {
                Some(at) => Value::Text(at),
                None => return Err(refused("text that is not a date-time")),
            }
        }
        (_, other) => return Err(refused(other.what())),
    };
    Ok(Some(cell))
}

/// The bytes of the vector column `column` for a field's `value`; `None` when it is absent.
fn vector_cell<W: Walk + ?Sized>(
    column: &Column,
    vector: Vector,
    value: &W,
) -> core::result::Result<Option<Value>, Refusal> {
    let refused = |reason: String| Refusal::Vector(format!("column {} {reason}", column.name()));
    match value.walk(NumbersOf)? {
        Listed::Numbers(numbers, None) => match vector.refuses(&numbers) {
            None => Ok(Some(Value::Bytes(vector::to_bytes(&numbers)))),
            Some(reason) => Err(refused(reason)),
        },
        Listed::Numbers(_, Some(reason)) => Err(refused(reason)),
        Listed::Other(Scalar::Absent) => Ok(None),
        Listed::Other(Scalar::Null) if column.is_nullable() => Ok(Some(Value::Null)),
        Listed::Other(Scalar::Null) => Err(Refusal::Field(format!(
            "field {} is null and its column may not be empty",
            column.name()
        ))),
        Listed::Other(other) => Err(refused(format!(
            "is {} where a list of {} numbers was needed",
            other.what(),
            vector.length()
        ))),
    }
}

/// A field's value as a list of numbers, or what it is instead.
enum Listed {
    /// The numbers, and why one of them is none an `f32` keeps.
    Numbers(Vec<f32>, Option<String>),
    Other(Scalar),
}

/// Reads a field as [`Listed`]. A list that no vector is made of is still read to its end, so
/// the rest of the row, its key among it, can be told.
struct NumbersOf;

impl Visitor for NumbersOf {
    type Ok = Listed;
    type Error = Refusal;
    type List = Numbers;
    type Map = Skipped<Listed>;

    fn absent(self) -> core::result::Result<Listed, Refusal> {
        Ok(Listed::Other(Scalar::Absent))
    }
    fn null(self) -> core::result::Result<Listed, Refusal> {
        Ok(Listed::Other(Scalar::Null))
    }
    fn bool(self, value: bool) -> core::result::Result<Listed, Refusal> {
        Ok(Listed::Other(Scalar::Bool(value)))
    }
    fn number(self, _: &str) -> core::result::Result<Listed, Refusal> {
        Ok(Listed::Other(Scalar::Container("a number")))
    }
    fn string(self, _: &str) -> core::result::Result<Listed, Refusal> {
        Ok(Listed::Other(Scalar::Container("text")))
    }
    fn bytes(self, _: &[u8]) -> core::result::Result<Listed, Refusal> {
        Ok(Listed::Other(Scalar::Container("bytes")))
    }
    fn list(self, length: Option<usize>) -> core::result::Result<Numbers, Refusal> {
        Ok(Numbers {
            numbers: Vec::with_capacity(length.unwrap_or(0).min(Vector::LONGEST)),
            refused: None,
        })
    }
    fn map(self, _: Option<usize>) -> core::result::Result<Skipped<Listed>, Refusal> {
        Ok(Skipped(
            Listed::Other(Scalar::Container("a map")),
            PhantomData,
        ))
    }
}

/// The numbers of a list, each the `f32` nearest the number as it is written: a list of `f32`s,
/// of `f64`s and of values read at run time keep the same bits.
struct Numbers {
    numbers: Vec<f32>,
    refused: Option<String>,
}

impl ListVisitor for Numbers {
    type Ok = Listed;
    type Error = Refusal;

    fn item<W: Walk + ?Sized>(&mut self, item: &W) -> core::result::Result<(), Refusal> {
        let at = self.numbers.len();
        let read = match item.walk(ScalarOf) {
            Ok(Scalar::Number(text)) => match text.parse::<f32>() {
                Ok(number) if number.is_finite() => Ok(number),
                _ => Err(format!("holds a number no finite 32-bit float is, at {at}")),
            },
            Ok(other) => Err(format!(
                "holds {} where a number was needed, at {at}",
                other.what()
            )),
            // The one value a number's walk refuses is one that is not finite.
            Err(_) => Err(format!("holds a number that is not finite, at {at}")),
        };
        self.numbers.push(match read {
            Ok(number) => number,
            Err(reason) => {
                self.refused.get_or_insert(reason);
                0.0
            }
        });
        Ok(())
    }

    fn end(self) -> core::result::Result<Listed, Refusal> {
        Ok(Listed::Numbers(self.numbers, self.refused))
    }
}

/// A field's value when it is not a container.
enum Scalar {
    Absent,
    Null,
    Bool(bool),
    Number(String),
    Text(String),
    Bytes(Vec<u8>),
    Container(&'static str),
}

impl Scalar {
    fn what(&self) -> &'static str {
        match self {
            Self::Absent => "absent",
            Self::Null => "null",
            Self::Bool(_) => "true or false",
            Self::Number(_) => "a number",
            Self::Text(_) => "text",
            Self::Bytes(_) => "bytes",
            Self::Container(what) => what,
        }
    }
}

/// Reads one field's value as a [`Scalar`], with no tree built.
struct ScalarOf;

impl Visitor for ScalarOf {
    type Ok = Scalar;
    type Error = Refusal;
    type List = Skipped<Scalar>;
    type Map = Skipped<Scalar>;

    fn absent(self) -> core::result::Result<Scalar, Refusal> {
        Ok(Scalar::Absent)
    }
    fn null(self) -> core::result::Result<Scalar, Refusal> {
        Ok(Scalar::Null)
    }
    fn bool(self, value: bool) -> core::result::Result<Scalar, Refusal> {
        Ok(Scalar::Bool(value))
    }
    fn number(self, text: &str) -> core::result::Result<Scalar, Refusal> {
        Ok(Scalar::Number(text.to_owned()))
    }
    fn string(self, text: &str) -> core::result::Result<Scalar, Refusal> {
        Ok(Scalar::Text(text.to_owned()))
    }
    fn bytes(self, bytes: &[u8]) -> core::result::Result<Scalar, Refusal> {
        Ok(Scalar::Bytes(bytes.to_vec()))
    }
    fn list(self, _: Option<usize>) -> core::result::Result<Skipped<Scalar>, Refusal> {
        Ok(Skipped(Scalar::Container("a list"), PhantomData))
    }
    fn map(self, _: Option<usize>) -> core::result::Result<Skipped<Scalar>, Refusal> {
        Ok(Skipped(Scalar::Container("a map"), PhantomData))
    }
}

/// A container a column of one value cannot hold: its elements are passed over, and what it
/// was is answered so the refusal can name it.
struct Skipped<O>(O, PhantomData<O>);

impl ListVisitor for Skipped<Scalar> {
    type Ok = Scalar;
    type Error = Refusal;

    fn item<W: Walk + ?Sized>(&mut self, _: &W) -> core::result::Result<(), Refusal> {
        Ok(())
    }

    fn end(self) -> core::result::Result<Scalar, Refusal> {
        Ok(self.0)
    }
}

impl<O> MapVisitor for Skipped<O> {
    type Ok = O;
    type Error = Refusal;

    fn entry<W: Walk + ?Sized>(&mut self, _: &str, _: &W) -> core::result::Result<(), Refusal> {
        Ok(())
    }

    fn end(self) -> core::result::Result<O, Refusal> {
        Ok(self.0)
    }
}

/// A stored row, walked as the map of its record's fields.
struct RowWalker<'a> {
    def: &'a Def,
    cells: &'a [Value],
    failure: &'a mut Option<Error>,
}

impl Walker for RowWalker<'_> {
    fn build<B: Build>(self, build: B) -> core::result::Result<B::Out, MapError> {
        build.map(StoredFields::new(self.def, self.cells, None, self.failure))
    }
}

/// A flattened field of a stored row, walked as the map of its fields.
struct GroupWalker<'a> {
    def: &'a Def,
    cells: &'a [Value],
    group: usize,
    failure: &'a mut Option<Error>,
}

impl Walker for GroupWalker<'_> {
    fn build<B: Build>(self, build: B) -> core::result::Result<B::Out, MapError> {
        build.map(StoredFields::new(
            self.def,
            self.cells,
            Some(self.group),
            self.failure,
        ))
    }
}

/// The fields of a stored row, or of a flattened field of it, one after another; an empty
/// column, or a flattened field the row does not hold, is left out.
struct StoredFields<'a> {
    def: &'a Def,
    cells: &'a [Value],
    slots: Vec<Slot>,
    next: usize,
    pending: Option<Slot>,
    failure: &'a mut Option<Error>,
}

impl<'a> StoredFields<'a> {
    fn new(
        def: &'a Def,
        cells: &'a [Value],
        container: Option<usize>,
        failure: &'a mut Option<Error>,
    ) -> Self {
        Self {
            def,
            cells,
            slots: def.slots(container),
            next: 0,
            pending: None,
            failure,
        }
    }

    fn shown(&self, slot: Slot) -> bool {
        match slot {
            Slot::Column(index) => self.cells[index] != Value::Null,
            Slot::Group(group) => self.def.present(group, self.cells),
        }
    }

    fn fail(&mut self, reason: String) -> MapError {
        if self.failure.is_none() {
            *self.failure = Some(row_refused(self.def, self.cells, reason));
        }
        MapError::stopped()
    }
}

impl MapWalker for StoredFields<'_> {
    fn len_hint(&self) -> Option<usize> {
        Some(
            self.slots[self.next..]
                .iter()
                .filter(|slot| self.shown(**slot))
                .count(),
        )
    }

    fn next_key<R>(
        &mut self,
        read: impl FnOnce(&str) -> R,
    ) -> core::result::Result<Option<R>, MapError> {
        self.pending = None;
        while self.next < self.slots.len() {
            let slot = self.slots[self.next];
            self.next += 1;
            if self.shown(slot) {
                self.pending = Some(slot);
                return Ok(Some(read(self.def.slot_key(slot))));
            }
        }
        Ok(None)
    }

    fn value_seed<S: Seed>(&mut self, seed: S) -> core::result::Result<S::Out, MapError> {
        let index = match self.pending.take() {
            Some(Slot::Column(index)) => index,
            Some(Slot::Group(group)) => {
                return seed.read(GroupWalker {
                    def: self.def,
                    cells: self.cells,
                    group,
                    failure: &mut *self.failure,
                });
            }
            None => return Err(MapError::bad_value("a key read before its value")),
        };
        let column = &self.def.columns[index];
        let name = column.name();
        match (column.kind(), &self.cells[index]) {
            (ColumnKind::Nested, Value::Bytes(bytes)) => {
                let mut decoder = Decoder::new(bytes);
                let read = seed.read(&mut decoder);
                if let Some(failure) = decoder.failure() {
                    let reason = format!("column {name} does not hold a value: {failure}");
                    return Err(self.fail(reason));
                }
                let read = read?;
                if let Err(failure) = decoder.finish() {
                    return Err(
                        self.fail(format!("column {name} does not hold a value: {failure}"))
                    );
                }
                Ok(read)
            }
            (ColumnKind::Int, Value::Int(value)) => seed.read(Cell::Int(*value)),
            (ColumnKind::Real, Value::Real(value)) => seed.read(Cell::Real(*value)),
            (ColumnKind::Text, Value::Text(text)) => seed.read(Cell::Text(text)),
            (ColumnKind::Bytes, Value::Bytes(bytes)) => seed.read(Cell::Bytes(bytes)),
            (ColumnKind::Bool, Value::Int(value)) => seed.read(Cell::Bool(*value != 0)),
            (ColumnKind::Timestamp | ColumnKind::TimeSpec, Value::Text(at)) => {
                seed.read(Cell::Text(at))
            }
            (ColumnKind::Vector, Value::Bytes(bytes)) => {
                let numbers = column
                    .vector()
                    .ok_or_else(|| "has no length declared".to_owned())
                    .and_then(|vector| vector::from_bytes(bytes, vector));
                match numbers {
                    Ok(numbers) => seed.read(Cell::Vector(numbers)),
                    Err(reason) => Err(self.fail(format!("column {name} {reason}"))),
                }
            }
            _ => Err(self.fail(format!(
                "column {name} holds a value of another kind than {}",
                kind_name(column.kind())
            ))),
        }
    }

    fn skip_value(&mut self) -> core::result::Result<(), MapError> {
        self.pending = None;
        Ok(())
    }
}

/// One column's value, walked as the field it holds.
enum Cell<'a> {
    Int(i64),
    Real(f64),
    Text(&'a str),
    Bytes(&'a [u8]),
    Bool(bool),
    Vector(&'a [[u8; NUMBER]]),
}

/// The numbers of a stored vector, one after another.
struct StoredNumbers<'a>(core::slice::Iter<'a, [u8; NUMBER]>);

impl ListWalker for StoredNumbers<'_> {
    fn len_hint(&self) -> Option<usize> {
        Some(self.0.len())
    }

    fn next_seed<S: Seed>(&mut self, seed: S) -> core::result::Result<Option<S::Out>, MapError> {
        self.0
            .next()
            .map(|number| seed.read(Cell::Real(f64::from(vector::read(*number)))))
            .transpose()
    }
}

impl Walker for Cell<'_> {
    fn build<B: Build>(self, build: B) -> core::result::Result<B::Out, MapError> {
        match self {
            Self::Int(value) => build.i64(value),
            Self::Real(value) => build.f64(value),
            Self::Text(text) => build.string(text),
            Self::Bytes(bytes) => build.bytes(bytes),
            Self::Bool(value) => build.bool(value),
            Self::Vector(numbers) => build.list(StoredNumbers(numbers.iter())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_timespec_reads_from_both_columns_or_neither() {
        assert_eq!(
            instant_of_timespec("at", Value::Int(-2), Value::Int(500_000_000)),
            Ok(Value::from("1969-12-31T23:59:58.5Z"))
        );
        assert_eq!(
            instant_of_timespec("at", Value::Null, Value::Null),
            Ok(Value::Null)
        );
        for (seconds, nanoseconds) in [
            (Value::Int(1), Value::Null),
            (Value::Null, Value::Int(1)),
            (Value::Int(1), Value::Int(1_000_000_000)),
            (Value::Int(1), Value::Int(-1)),
            (Value::Int(i64::MAX), Value::Int(0)),
            (Value::Int(1), Value::Real(0.5)),
        ] {
            let refused = instant_of_timespec("at", seconds.clone(), nanoseconds.clone());
            assert!(refused.is_err(), "{seconds:?}, {nanoseconds:?}");
        }
    }

    #[test]
    fn a_timestamp_reads_from_its_microseconds() {
        assert!(instant_of_micros("at", Value::Real(1.5)).is_err());
        assert_eq!(
            instant_of_micros("at", Value::Int(-1_500_000)),
            Ok(Value::from("1969-12-31T23:59:58.5Z"))
        );
        assert!(instant_of_micros("at", Value::Int(i64::MAX)).is_err());
    }

    #[test]
    fn a_written_instant_is_floored_only_in_a_timestamp() {
        let given = "1969-12-31T23:59:59.999999999Z";
        assert_eq!(
            instant_text(given, ColumnKind::TimeSpec).as_deref(),
            Some(given)
        );
        assert_eq!(
            instant_text(given, ColumnKind::Timestamp).as_deref(),
            Some("1969-12-31T23:59:59.999999Z")
        );
        assert_eq!(
            instant_text("10000-01-01T00:00:00Z", ColumnKind::TimeSpec),
            None
        );
    }

    #[test]
    fn a_message_shows_an_integer_key_and_only_the_length_of_a_text_or_bytes_key() {
        assert_eq!(shown_key(&[Value::Int(7)]), "7");
        let secret = shown_key(&[
            Value::Text("tok-secret".to_owned()),
            Value::Bytes(vec![1, 2]),
        ]);
        assert_eq!(secret, "(<text of 10 bytes>, <2 bytes>)");
        assert!(!secret.contains("secret"), "{secret}");
    }
}
