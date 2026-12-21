// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The values that cross the API: a parameter or a column, and a row of them.

use crate::error::{Error, Result};

/// A parameter or a column value, the same on both databases.
///
/// PostgreSQL's `BOOL` and `INT2` columns come back as [`Int`](Value::Int), and a `BOOL` or
/// `INT2` parameter takes an [`Int`](Value::Int).
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    /// SQL `NULL`.
    Null,
    /// A 64-bit integer.
    Int(i64),
    /// A double-precision number.
    Real(f64),
    /// UTF-8 text.
    Text(String),
    /// Raw bytes.
    Bytes(Vec<u8>),
}

impl Value {
    /// What this value is, for a message: never the value itself, which may be a secret.
    fn what(&self) -> &'static str {
        match self {
            Self::Null => "NULL",
            Self::Int(_) => "an integer",
            Self::Real(_) => "a number",
            Self::Text(_) => "text",
            Self::Bytes(_) => "bytes",
        }
    }
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Self::Text(value.to_owned())
    }
}

impl From<String> for Value {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

impl From<&String> for Value {
    fn from(value: &String) -> Self {
        Self::Text(value.clone())
    }
}

impl From<i64> for Value {
    fn from(value: i64) -> Self {
        Self::Int(value)
    }
}

impl From<i32> for Value {
    fn from(value: i32) -> Self {
        Self::Int(i64::from(value))
    }
}

impl From<u32> for Value {
    fn from(value: u32) -> Self {
        Self::Int(i64::from(value))
    }
}

impl From<usize> for Value {
    /// A count past `i64::MAX` is `i64::MAX`.
    fn from(value: usize) -> Self {
        Self::Int(i64::try_from(value).unwrap_or(i64::MAX))
    }
}

impl From<f64> for Value {
    fn from(value: f64) -> Self {
        Self::Real(value)
    }
}

impl From<bool> for Value {
    /// `1` for true, `0` for false.
    fn from(value: bool) -> Self {
        Self::Int(i64::from(value))
    }
}

impl From<&[u8]> for Value {
    fn from(value: &[u8]) -> Self {
        Self::Bytes(value.to_vec())
    }
}

#[cfg(feature = "guatiao")]
impl From<guatiao::Timestamp> for Value {
    /// Its RFC 3339 text, `2026-10-21T13:45:00.5Z`: how a record filter and key take an
    /// instant. Plain SQL writes an instant column in the column's own form.
    fn from(value: guatiao::Timestamp) -> Self {
        Self::Text(value.to_string())
    }
}

impl<T: Into<Value>> From<Option<T>> for Value {
    /// `None` is [`Value::Null`].
    fn from(value: Option<T>) -> Self {
        value.map_or(Self::Null, Into::into)
    }
}

/// What a statement answered: the names of its columns and its rows.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Answer {
    /// The name of each column, in order, as the database gives it (the alias of `AS`); present
    /// when no row came back.
    pub columns: Vec<String>,
    /// The rows, each of one value per column.
    pub rows: Vec<Row>,
}

/// One result row.
#[derive(Debug, Clone, PartialEq)]
pub struct Row(Vec<Value>);

impl Row {
    /// A row of `values`, in column order.
    #[must_use]
    pub fn new(values: Vec<Value>) -> Self {
        Self(values)
    }

    /// How many columns the row has.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the row has no columns.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The value of column `index`, if there is one.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<&Value> {
        self.0.get(index)
    }

    /// The row's values, in column order.
    #[must_use]
    pub fn into_values(self) -> Vec<Value> {
        self.0
    }

    fn column(&self, index: usize) -> Result<&Value> {
        self.0
            .get(index)
            .ok_or_else(|| Error::invalid_data(format!("no column {index} in the result")))
    }

    fn mismatch(index: usize, wanted: &str, found: &Value) -> Error {
        Error::invalid_data(format!("column {index} is {}, not {wanted}", found.what()))
    }

    /// Column `index` as text.
    ///
    /// # Errors
    ///
    /// `InvalidData` when there is no such column, it is `NULL` or it is not text.
    pub fn text(&self, index: usize) -> Result<String> {
        self.opt_text(index)?
            .ok_or_else(|| Error::invalid_data(format!("column {index} is NULL")))
    }

    /// Column `index` as text, `None` for `NULL`.
    ///
    /// # Errors
    ///
    /// `InvalidData` when there is no such column or it is not text.
    pub fn opt_text(&self, index: usize) -> Result<Option<String>> {
        match self.column(index)? {
            Value::Null => Ok(None),
            Value::Text(text) => Ok(Some(text.clone())),
            other => Err(Self::mismatch(index, "text", other)),
        }
    }

    /// Column `index` as an integer.
    ///
    /// # Errors
    ///
    /// `InvalidData` when there is no such column, it is `NULL` or it is not an integer.
    pub fn int(&self, index: usize) -> Result<i64> {
        self.opt_int(index)?
            .ok_or_else(|| Error::invalid_data(format!("column {index} is NULL")))
    }

    /// Column `index` as an integer, `None` for `NULL`.
    ///
    /// # Errors
    ///
    /// `InvalidData` when there is no such column or it is not an integer.
    pub fn opt_int(&self, index: usize) -> Result<Option<i64>> {
        match self.column(index)? {
            Value::Null => Ok(None),
            Value::Int(value) => Ok(Some(*value)),
            other => Err(Self::mismatch(index, "an integer", other)),
        }
    }

    /// Column `index` as a number.
    ///
    /// # Errors
    ///
    /// `InvalidData` when there is no such column, it is `NULL` or it is not a number.
    pub fn real(&self, index: usize) -> Result<f64> {
        self.opt_real(index)?
            .ok_or_else(|| Error::invalid_data(format!("column {index} is NULL")))
    }

    /// Column `index` as a number, `None` for `NULL`.
    ///
    /// # Errors
    ///
    /// `InvalidData` when there is no such column or it is not a number.
    pub fn opt_real(&self, index: usize) -> Result<Option<f64>> {
        match self.column(index)? {
            Value::Null => Ok(None),
            Value::Real(value) => Ok(Some(*value)),
            other => Err(Self::mismatch(index, "a number", other)),
        }
    }

    /// Column `index` as bytes.
    ///
    /// # Errors
    ///
    /// `InvalidData` when there is no such column, it is `NULL` or it is not bytes.
    pub fn bytes(&self, index: usize) -> Result<Vec<u8>> {
        self.opt_bytes(index)?
            .ok_or_else(|| Error::invalid_data(format!("column {index} is NULL")))
    }

    /// Column `index` as bytes, `None` for `NULL`.
    ///
    /// # Errors
    ///
    /// `InvalidData` when there is no such column or it is not bytes.
    pub fn opt_bytes(&self, index: usize) -> Result<Option<Vec<u8>>> {
        match self.column(index)? {
            Value::Null => Ok(None),
            Value::Bytes(value) => Ok(Some(value.clone())),
            other => Err(Self::mismatch(index, "bytes", other)),
        }
    }
}
