// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The Rust values a query's answer reads into: one [`Cell`] per column, a tuple of them per
//! row. Decoding is pure: the rows a statement answered in, typed rows out.

use guatiao::Timestamp;

use super::instant::{self, INSTANTS};
use super::query::Output;
use super::table::ColumnKind;
use crate::error::{Error, Result};
use crate::value::{Row, Value};

mod sealed {
    use crate::error::Result;
    use crate::records::ColumnKind;
    use crate::value::Value;

    /// What [`Cell`](super::Cell) asks of a type, out of reach so only this crate's are cells.
    pub trait Cell: Sized {
        /// Whether a column of `kind` reads into it.
        fn takes(kind: ColumnKind) -> bool;
        /// It from a column's value: an instant as its RFC 3339 text, a boolean as 0 or 1.
        fn read(value: Value) -> Result<Self>;
    }

    /// What [`Cells`](super::Cells) asks of a type.
    pub trait Cells: Sized {
        /// How many columns it reads, or `None` when it reads as many as the query answers.
        fn width() -> Option<usize>;
        /// Whether a column of `kind` reads into its cell at `index`.
        fn takes(index: usize, kind: ColumnKind) -> bool;
        /// It from a row's values, one per column, in order.
        fn read(values: Vec<Value>) -> Result<Self>;
    }
}

/// A Rust value one column of a query's answer reads into: `i64` (an integer), `f64` (a number),
/// `bool`, `String` (text), `Vec<u8>` (bytes), a guatiao `Timestamp` (an instant of either
/// kind), [`Value`] (any column, an instant as its RFC 3339 text), and `Option` of any of them
/// for a column that may be empty.
pub trait Cell: sealed::Cell {}

/// A row of a query's answer: a tuple of one to twelve [`Cell`]s, one per column in order, or a
/// `Vec<Value>` of one [`Value`] per column, for a query whose columns are known only at run
/// time.
pub trait Cells: sealed::Cells {}

fn wrong(what: &str) -> Error {
    Error::invalid_data(format!("a query's answer holds {what}"))
}

macro_rules! cell {
    ($type:ty, $kinds:pat, $value:pat => $read:expr, $what:literal) => {
        impl sealed::Cell for $type {
            fn takes(kind: ColumnKind) -> bool {
                matches!(kind, $kinds)
            }
            fn read(value: Value) -> Result<Self> {
                match value {
                    $value => Ok($read),
                    Value::Null => Err(Error::invalid_data(
                        "a query's answer holds an empty value where its cell is not an Option",
                    )),
                    _ => Err(wrong($what)),
                }
            }
        }
        impl Cell for $type {}
    };
}

cell!(i64, ColumnKind::Int, Value::Int(value) => value, "a value of another kind than an integer");
cell!(f64, ColumnKind::Real, Value::Real(value) => value, "a value of another kind than a number");
cell!(String, ColumnKind::Text, Value::Text(value) => value, "a value of another kind than text");
cell!(Vec<u8>, ColumnKind::Bytes, Value::Bytes(value) => value, "a value of another kind than bytes");

impl sealed::Cell for bool {
    fn takes(kind: ColumnKind) -> bool {
        kind == ColumnKind::Bool
    }
    fn read(value: Value) -> Result<Self> {
        match value {
            Value::Int(0) => Ok(false),
            Value::Int(1) => Ok(true),
            Value::Null => Err(Error::invalid_data(
                "a query's answer holds an empty value where its cell is not an Option",
            )),
            _ => Err(wrong("a value of another kind than true or false")),
        }
    }
}
impl Cell for bool {}

impl sealed::Cell for Timestamp {
    fn takes(kind: ColumnKind) -> bool {
        matches!(kind, ColumnKind::TimeSpec | ColumnKind::Timestamp)
    }
    fn read(value: Value) -> Result<Self> {
        match value {
            Value::Text(text) => text
                .parse()
                .map_err(|_| wrong("an instant that does not read")),
            Value::Null => Err(Error::invalid_data(
                "a query's answer holds an empty value where its cell is not an Option",
            )),
            _ => Err(wrong("a value of another kind than an instant")),
        }
    }
}
impl Cell for Timestamp {}

impl sealed::Cell for Value {
    fn takes(_: ColumnKind) -> bool {
        true
    }
    fn read(value: Value) -> Result<Self> {
        Ok(value)
    }
}
impl Cell for Value {}

impl<C: Cell> sealed::Cell for Option<C> {
    fn takes(kind: ColumnKind) -> bool {
        C::takes(kind)
    }
    fn read(value: Value) -> Result<Self> {
        match value {
            Value::Null => Ok(None),
            value => C::read(value).map(Some),
        }
    }
}
impl<C: Cell> Cell for Option<C> {}

impl sealed::Cells for Vec<Value> {
    fn width() -> Option<usize> {
        None
    }
    fn takes(_: usize, _: ColumnKind) -> bool {
        true
    }
    fn read(values: Vec<Value>) -> Result<Self> {
        Ok(values)
    }
}
impl Cells for Vec<Value> {}

macro_rules! cells {
    ($width:literal; $($name:ident $index:tt),+) => {
        impl<$($name: Cell),+> sealed::Cells for ($($name,)+) {
            fn width() -> Option<usize> {
                Some($width)
            }
            fn takes(index: usize, kind: ColumnKind) -> bool {
                match index {
                    $($index => $name::takes(kind),)+
                    _ => false,
                }
            }
            fn read(values: Vec<Value>) -> Result<Self> {
                let mut values = values.into_iter();
                Ok(($($name::read(values.next().unwrap_or(Value::Null))?,)+))
            }
        }
        impl<$($name: Cell),+> Cells for ($($name,)+) {}
    };
}

cells!(1; A 0);
cells!(2; A 0, B 1);
cells!(3; A 0, B 1, C 2);
cells!(4; A 0, B 1, C 2, D 3);
cells!(5; A 0, B 1, C 2, D 3, E 4);
cells!(6; A 0, B 1, C 2, D 3, E 4, F 5);
cells!(7; A 0, B 1, C 2, D 3, E 4, F 5, G 6);
cells!(8; A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7);
cells!(9; A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8);
cells!(10; A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8, J 9);
cells!(11; A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8, J 9, K 10);
cells!(12; A 0, B 1, C 2, D 3, E 4, F 5, G 6, H 7, I 8, J 9, K 10, L 11);

/// Refuses `R` for a query answering `outputs`, before anything is sent.
pub(crate) fn fits<R: Cells>(outputs: &[Output]) -> Result<()> {
    if let Some(width) = R::width()
        && width != outputs.len()
    {
        return Err(Error::usage(format!(
            "a query answers {} columns, and its rows are read into a tuple of {width}",
            outputs.len()
        )));
    }
    for (index, output) in outputs.iter().enumerate() {
        if !R::takes(index, output.kind) {
            return Err(Error::usage(format!(
                "a query's column {} ({}) holds {:?}, which cell {} of the tuple does not take",
                index + 1,
                output.name,
                output.kind,
                index + 1
            )));
        }
    }
    Ok(())
}

/// `rows`, as a query answering `outputs` reads them decoded, each into an `R`.
pub(crate) fn decode<R: Cells>(outputs: &[Output], rows: Vec<Row>) -> Result<Vec<R>> {
    rows.into_iter()
        .map(|row| R::read(values(outputs, row)?))
        .collect()
}

/// A row's values, one per column answered: an instant as its RFC 3339 text.
fn values(outputs: &[Output], row: Row) -> Result<Vec<Value>> {
    let mut stored = row.into_values().into_iter();
    let mut values = Vec::with_capacity(outputs.len());
    for output in outputs {
        let first = stored.next().unwrap_or(Value::Null);
        let name = &output.name;
        let value = match output.kind {
            ColumnKind::TimeSpec => match (first, stored.next().unwrap_or(Value::Null)) {
                (Value::Null, Value::Null) => Value::Null,
                (Value::Int(seconds), Value::Int(nanoseconds)) => {
                    instant::timespec_instant(seconds, nanoseconds)
                        .map(|at| Value::Text(at.to_string()))
                        .ok_or_else(|| {
                            Error::invalid_data(format!(
                                "a query's column {name} holds an instant outside {INSTANTS}"
                            ))
                        })?
                }
                _ => {
                    return Err(Error::invalid_data(format!(
                        "a query's column {name} holds an instant with one of its two columns \
                         empty, or of another kind"
                    )));
                }
            },
            ColumnKind::Timestamp => match first {
                Value::Null => Value::Null,
                Value::Int(micros) => instant::micros_instant(micros)
                    .map(|at| Value::Text(at.to_string()))
                    .ok_or_else(|| {
                        Error::invalid_data(format!(
                            "a query's column {name} holds an instant outside {INSTANTS}"
                        ))
                    })?,
                _ => {
                    return Err(Error::invalid_data(format!(
                        "a query's column {name} holds a value of another kind than an instant"
                    )));
                }
            },
            _ => first,
        };
        values.push(value);
    }
    Ok(values)
}
