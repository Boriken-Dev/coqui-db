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
    Build, FromWalk, ListVisitor, MapVisitor, MapWalker, Seed, Visitor, Walk, Walker,
};
use guatiao::value::wire::{self, Decoder};
use guatiao::{MapError, Timestamp, ValueError};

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
            (ColumnKind::Int, Value::Int(_))
                | (ColumnKind::Text, Value::Text(_))
                | (ColumnKind::Bytes, Value::Bytes(_))
        );
        if !fits {
            return Err(Error::usage(format!(
                "table {}: key column {} takes {}",
                def.name,
                column.name(),
                kind_name(column.kind())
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
    let mut cells = row
        .walk(Record { def })
        .map_err(|refusal| refusal.into_error(def))?;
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
    };
    let mut out = Vec::with_capacity(cells.len());
    for (index, cell) in cells.into_iter().enumerate() {
        let column = &def.columns[index];
        let cell = match cell {
            Some(cell) => cell,
            None => match column.default() {
                Some(default) => cell_of(def, index, default)
                    .map_err(|refusal| refusal.into_error(def))?
                    .unwrap_or(Value::Null),
                None if column.is_nullable() => Value::Null,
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
/// record leaves out.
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
        Error::invalid_data(format!(
            "table {}: a stored row does not read as its record: {error}",
            def.name
        ))
    })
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

/// Unix seconds as a real number, as a timestamp column keeps them: the instant truncated to its
/// microsecond, so every store reads back the same instant. A double holds a whole microsecond
/// exactly enough to be read back within 2^33 seconds of 1970.
pub(crate) fn seconds_of(at: Timestamp) -> f64 {
    at.seconds() as f64 + f64::from(at.nanoseconds() / 1000) / 1e6
}

/// The instant a timestamp column holds, to the nearest microsecond: what a double keeps of the
/// truncated instant [`seconds_of`] wrote.
fn timestamp_of(seconds: f64) -> Option<Timestamp> {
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

/// A visitor never asked for a container: it refuses the container before one is made.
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

/// The top of a record, which must be a map of its fields.
struct Record<'a> {
    def: &'a Def,
}

type Cells = Vec<Option<Value>>;

fn not_a_map() -> Refusal {
    Refusal::Field("a record is a map of its fields".to_owned())
}

impl<'a> Visitor for Record<'a> {
    type Ok = Cells;
    type Error = Refusal;
    type List = Never<Cells>;
    type Map = Fields<'a>;

    fn absent(self) -> core::result::Result<Cells, Refusal> {
        Err(not_a_map())
    }
    fn null(self) -> core::result::Result<Cells, Refusal> {
        Err(not_a_map())
    }
    fn bool(self, _: bool) -> core::result::Result<Cells, Refusal> {
        Err(not_a_map())
    }
    fn number(self, _: &str) -> core::result::Result<Cells, Refusal> {
        Err(not_a_map())
    }
    fn string(self, _: &str) -> core::result::Result<Cells, Refusal> {
        Err(not_a_map())
    }
    fn bytes(self, _: &[u8]) -> core::result::Result<Cells, Refusal> {
        Err(not_a_map())
    }
    fn list(self, _: Option<usize>) -> core::result::Result<Never<Cells>, Refusal> {
        Err(not_a_map())
    }
    fn map(self, _: Option<usize>) -> core::result::Result<Fields<'a>, Refusal> {
        Ok(Fields {
            def: self.def,
            cells: vec![None; self.def.columns.len()],
        })
    }
}

/// The fields of a record as they are walked, each put in its column.
struct Fields<'a> {
    def: &'a Def,
    cells: Cells,
}

impl MapVisitor for Fields<'_> {
    type Ok = Cells;
    type Error = Refusal;

    fn entry<W: Walk + ?Sized>(
        &mut self,
        key: &str,
        value: &W,
    ) -> core::result::Result<(), Refusal> {
        let Some(index) = self.def.field(key) else {
            return Err(Refusal::Field(format!("the record has no field {key}")));
        };
        if self.cells[index].is_some() {
            return Err(Refusal::Field(format!("field {key} is given twice")));
        }
        self.cells[index] = cell_of(self.def, index, value)?;
        Ok(())
    }

    fn end(self) -> core::result::Result<Cells, Refusal> {
        Ok(self.cells)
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
            Ok(at) => Value::Real(seconds_of(at)),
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
    failure: &'a mut Option<Error>,
}

impl Walker for RowWalker<'_> {
    fn build<B: Build>(self, build: B) -> core::result::Result<B::Out, MapError> {
        build.map(StoredFields {
            def: self.def,
            cells: self.cells,
            next: 0,
            pending: None,
            failure: self.failure,
        })
    }
}

/// The fields of a stored row, one column after another; an empty column is left out.
struct StoredFields<'a> {
    def: &'a Def,
    cells: &'a [Value],
    next: usize,
    pending: Option<usize>,
    failure: &'a mut Option<Error>,
}

impl StoredFields<'_> {
    fn shown(&self, index: usize) -> bool {
        self.def.columns[index].is_field() && self.cells[index] != Value::Null
    }

    fn fail(&mut self, reason: String) -> MapError {
        if self.failure.is_none() {
            *self.failure = Some(Error::invalid_data(format!(
                "table {}: {reason}",
                self.def.name
            )));
        }
        MapError::stopped()
    }
}

impl MapWalker for StoredFields<'_> {
    fn len_hint(&self) -> Option<usize> {
        Some(
            (self.next..self.cells.len())
                .filter(|index| self.shown(*index))
                .count(),
        )
    }

    fn next_key<R>(
        &mut self,
        read: impl FnOnce(&str) -> R,
    ) -> core::result::Result<Option<R>, MapError> {
        self.pending = None;
        while self.next < self.cells.len() {
            let index = self.next;
            self.next += 1;
            if self.shown(index) {
                self.pending = Some(index);
                return Ok(Some(read(self.def.columns[index].name())));
            }
        }
        Ok(None)
    }

    fn value_seed<S: Seed>(&mut self, seed: S) -> core::result::Result<S::Out, MapError> {
        let Some(index) = self.pending.take() else {
            return Err(MapError::bad_value("a key read before its value"));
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
            (ColumnKind::Timestamp, Value::Real(seconds)) => match timestamp_of(*seconds) {
                Some(at) => seed.read(Cell::Text(&at.to_string())),
                None => Err(self.fail(format!("column {name} holds an instant out of range"))),
            },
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
