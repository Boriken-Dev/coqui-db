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
    Build, Flat, FromWalk, ListVisitor, MapVisitor, MapWalker, Seed, TreeSink, Visitor, Walk,
    Walker,
};
use guatiao::value::wire::{self, Decoder};
use guatiao::{MapError, Timestamp, ValueError};

use super::flat::Slot;
use super::table::{ColumnKind, Def};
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

/// Refuses a key that does not fit `def`'s: a part too many or too few, or of another kind.
pub(crate) fn check_key(def: &Def, key: &[Value]) -> Result<()> {
    if key.len() != def.key.len() {
        return Err(Error::usage(format!(
            "table {} has a key of {} part(s), not {}",
            def.name,
            def.key.len(),
            key.len()
        )));
    }
    for (part, index) in key.iter().zip(&def.key) {
        let column = &def.columns[*index];
        let fits = matches!(
            (column.kind(), part),
            (ColumnKind::Int | ColumnKind::Timestamp, Value::Int(_))
                | (ColumnKind::Text, Value::Text(_))
                | (ColumnKind::Bytes, Value::Bytes(_))
        );
        if !fits {
            let takes = match column.kind() {
                ColumnKind::Timestamp => "a whole number, nanoseconds since 1970-01-01T00:00:00Z",
                kind => kind_name(kind),
            };
            return Err(Error::usage(format!(
                "table {}: key column {} takes {takes}",
                def.name,
                column.name(),
            )));
        }
    }
    Ok(())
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
    };
    row.walk(Record {
        def,
        state: &mut state,
    })
    .and_then(|()| settle(def, &mut state))
    .map_err(|refusal| refusal.into_error(def))?;
    let State { mut cells, groups } = state;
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
            check_key(def, key)?;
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
    Ok(out)
}

/// The record `cells`, one per column of `def`, read as a `T`. An empty column is a field the
/// record leaves out. A timestamp column holds nanoseconds, and a real number there is refused.
pub(crate) fn decode<T: FromWalk>(def: &Def, cells: &[Value]) -> Result<T> {
    read_row(def, cells, false)
}

/// As [`decode`], for a copy's read of the old table: a real number in a timestamp column is
/// the Unix seconds a table of an earlier layout holds.
pub(crate) fn decode_copied<T: FromWalk>(def: &Def, cells: &[Value]) -> Result<T> {
    read_row(def, cells, true)
}

fn read_row<T: FromWalk>(def: &Def, cells: &[Value], seconds: bool) -> Result<T> {
    let mut failure = None;
    let read = T::from_walk(RowWalker {
        def,
        cells,
        seconds,
        failure: &mut failure,
    });
    if let Some(failure) = failure {
        return Err(failure);
    }
    read.map_err(|error| {
        Error::invalid_data(format!(
            "table {}{}: a stored row does not read as its record: {error}",
            def.name,
            row_named(def, cells)
        ))
    })
}

/// `, row keyed …` naming the row `cells` by its key, for a message.
fn row_named(def: &Def, cells: &[Value]) -> String {
    format!(", row keyed {}", shown_key(&key_of(def, cells)))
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
        ColumnKind::Timestamp => "an RFC 3339 date-time",
        ColumnKind::Nested => "a value",
    }
}

const NANOS_PER_SECOND: i64 = 1_000_000_000;

/// The instants a record keeps, in a timestamp column or nested: those whose nanoseconds since
/// 1970-01-01T00:00:00Z fit in 64 bits.
pub(crate) const INSTANTS: &str =
    "1677-09-21T00:12:43.145224192Z to 2262-04-11T23:47:16.854775807Z";

/// The nanoseconds since 1970-01-01T00:00:00Z a timestamp column holds for `at`, or `None` when
/// `at` is outside [`INSTANTS`].
pub(crate) fn nanoseconds_of(at: Timestamp) -> Option<i64> {
    let nanoseconds =
        i128::from(at.seconds()) * i128::from(NANOS_PER_SECOND) + i128::from(at.nanoseconds());
    i64::try_from(nanoseconds).ok()
}

/// The instant `nanoseconds` after 1970-01-01T00:00:00Z: every such instant is one a
/// `Timestamp` holds.
pub(crate) fn instant_of(nanoseconds: i64) -> Option<Timestamp> {
    let below = u32::try_from(nanoseconds.rem_euclid(NANOS_PER_SECOND)).ok()?;
    Timestamp::from_unix(nanoseconds.div_euclid(NANOS_PER_SECOND), below).ok()
}

/// Why `at`, a field `name` holds, is not written.
pub(crate) fn out_of_range(name: &str, at: Timestamp) -> String {
    format!("field {name} holds {at}, outside the instants a record keeps, {INSTANTS}")
}

/// The instant a double in a timestamp column names, to the nearest microsecond: the Unix
/// seconds a table of an earlier layout holds, read so that a copy converts it.
fn instant_of_seconds(seconds: f64) -> Option<Timestamp> {
    let whole = seconds.floor();
    let mut micros = ((seconds - whole) * 1e6).round();
    let mut whole = whole;
    if micros >= 1e6 {
        whole += 1.0;
        micros = 0.0;
    }
    if !whole.is_finite() || whole < i64::MIN as f64 || whole >= i64::MAX as f64 {
        return None;
    }
    Timestamp::from_unix(whole as i64, micros as u32 * 1000).ok()
}

/// Why a record could not be written.
enum Refusal {
    Value(ValueError),
    Field(String),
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
            Self::Field(reason) => Error::invalid_data(format!("table {}: {reason}", def.name)),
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
                self.state.cells[index] = cell_of(self.def, index, value)?;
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
        let bytes = match &column.instants {
            Some(instants) => {
                let mut sink = TreeSink::new();
                value.walk(Flat(&mut sink))?;
                let tree = sink.into_value()?;
                instants
                    .check(&tree)
                    .map_err(|at| Refusal::Field(out_of_range(name, at)))?;
                wire::to_bytes(&tree)?
            }
            None => wire::to_bytes_of(value)?,
        };
        if bytes == wire::to_bytes(&guatiao::Value::absent())? {
            return Ok(None);
        }
        if column.is_nullable() && bytes == wire::to_bytes(&guatiao::Value::null())? {
            return Ok(Some(Value::Null));
        }
        return Ok(Some(Value::Bytes(bytes)));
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
        (ColumnKind::Timestamp, Scalar::Text(text)) => match text.parse::<Timestamp>() {
            Ok(at) => match nanoseconds_of(at) {
                Some(nanoseconds) => Value::Int(nanoseconds),
                None => return Err(Refusal::Field(out_of_range(name, at))),
            },
            Err(_) => return Err(refused("text that is not a date-time")),
        },
        (_, other) => return Err(refused(other.what())),
    };
    Ok(Some(cell))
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
struct Skipped<O>(Scalar, PhantomData<O>);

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

impl MapVisitor for Skipped<Scalar> {
    type Ok = Scalar;
    type Error = Refusal;

    fn entry<W: Walk + ?Sized>(&mut self, _: &str, _: &W) -> core::result::Result<(), Refusal> {
        Ok(())
    }

    fn end(self) -> core::result::Result<Scalar, Refusal> {
        Ok(self.0)
    }
}

/// A stored row, walked as the map of its record's fields.
struct RowWalker<'a> {
    def: &'a Def,
    cells: &'a [Value],
    /// Whether a real number in a timestamp column is read as Unix seconds.
    seconds: bool,
    failure: &'a mut Option<Error>,
}

impl Walker for RowWalker<'_> {
    fn build<B: Build>(self, build: B) -> core::result::Result<B::Out, MapError> {
        build.map(StoredFields::new(
            self.def,
            self.cells,
            None,
            self.seconds,
            self.failure,
        ))
    }
}

/// A flattened field of a stored row, walked as the map of its fields.
struct GroupWalker<'a> {
    def: &'a Def,
    cells: &'a [Value],
    group: usize,
    seconds: bool,
    failure: &'a mut Option<Error>,
}

impl Walker for GroupWalker<'_> {
    fn build<B: Build>(self, build: B) -> core::result::Result<B::Out, MapError> {
        build.map(StoredFields::new(
            self.def,
            self.cells,
            Some(self.group),
            self.seconds,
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
    seconds: bool,
    failure: &'a mut Option<Error>,
}

impl<'a> StoredFields<'a> {
    fn new(
        def: &'a Def,
        cells: &'a [Value],
        container: Option<usize>,
        seconds: bool,
        failure: &'a mut Option<Error>,
    ) -> Self {
        Self {
            def,
            cells,
            slots: def.slots(container),
            next: 0,
            pending: None,
            seconds,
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
            *self.failure = Some(Error::invalid_data(format!(
                "table {}{}: {reason}",
                self.def.name,
                row_named(self.def, self.cells)
            )));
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
                    seconds: self.seconds,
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
            (ColumnKind::Timestamp, Value::Int(nanoseconds)) => match instant_of(*nanoseconds) {
                Some(at) => seed.read(Cell::Text(&at.to_string())),
                None => Err(self.fail(format!(
                    "column {name} holds {nanoseconds} nanoseconds, outside the instants a record \
                     keeps, {INSTANTS}"
                ))),
            },
            (ColumnKind::Timestamp, Value::Real(seconds)) if self.seconds => {
                match instant_of_seconds(*seconds) {
                    Some(at) => seed.read(Cell::Text(&at.to_string())),
                    None => Err(self.fail(format!(
                        "column {name} holds {seconds:?} Unix seconds, outside the instants a \
                         record keeps, {INSTANTS}"
                    ))),
                }
            }
            // A table that is not STRICT takes a real from SQL into an INTEGER column, and keeps
            // a whole one as an integer: reading either as seconds would mix two units.
            (ColumnKind::Timestamp, Value::Real(number)) => Err(self.fail(format!(
                "column {name} holds the real number {number:?}, where a whole number of \
                 nanoseconds since 1970-01-01T00:00:00Z is kept"
            ))),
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
}

impl Walker for Cell<'_> {
    fn build<B: Build>(self, build: B) -> core::result::Result<B::Out, MapError> {
        match self {
            Self::Int(value) => build.i64(value),
            Self::Real(value) => build.f64(value),
            Self::Text(text) => build.string(text),
            Self::Bytes(bytes) => build.bytes(bytes),
            Self::Bool(value) => build.bool(value),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_instants_kept_are_the_nanoseconds_of_64_bits() {
        let (first, last) = INSTANTS.split_once(" to ").unwrap();
        let (first, last): (Timestamp, Timestamp) = (first.parse().unwrap(), last.parse().unwrap());
        assert_eq!(nanoseconds_of(first), Some(i64::MIN));
        assert_eq!(nanoseconds_of(last), Some(i64::MAX));
        assert_eq!(instant_of(i64::MIN), Some(first));
        assert_eq!(instant_of(i64::MAX), Some(last));
        let before = Timestamp::from_unix(first.seconds(), first.nanoseconds() - 1).unwrap();
        let after = Timestamp::from_unix(last.seconds(), last.nanoseconds() + 1).unwrap();
        assert_eq!(nanoseconds_of(before), None);
        assert_eq!(nanoseconds_of(after), None);
        let just_before_1970 = Timestamp::from_unix(-1, 999_999_999).unwrap();
        assert_eq!(nanoseconds_of(just_before_1970), Some(-1));
        assert_eq!(instant_of(-1), Some(just_before_1970));
    }

    #[test]
    fn a_double_of_unix_seconds_reads_to_its_microsecond() {
        let seconds = -2.0 + 999_999.0 / 1e6;
        assert_eq!(
            instant_of_seconds(seconds),
            Some(Timestamp::from_unix(-2, 999_999_000).unwrap())
        );
        assert_eq!(instant_of_seconds(f64::NAN), None);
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
