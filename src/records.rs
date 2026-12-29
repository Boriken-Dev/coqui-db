// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tables of typed records: a record's fields are columns of their own types, read from its
//! guatiao schema, and the same operations run on every store.
//!
//! A [`Table`] is declared from a Rust type deriving guatiao's `ToValue`, `FromValue` and
//! `Schema` ([`Table::new`]), or at run time from a schema value with rows as
//! [`guatiao::Value`] ([`Table::from_schema`]); both map the schema to columns the same way. A
//! [`RecordSchema`] lists the tables and the [`Step`]s that bring an older store up to date, and
//! a [`Store`] runs [`RecordTx`] transactions over it.

mod clause;
mod expr;
mod filter;
mod flat;
mod group;
mod instant;
mod nearest;
mod order;
mod plan;
mod query;
mod row;
mod schema;
mod table;
mod vector;
mod words;

#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod cell;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod claims;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod copy;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod current;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod derived;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod exec;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod held;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod leases;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod render;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod retire;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod scan;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod select;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod sql;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod store;

#[cfg(feature = "testing")]
pub(crate) use derived::sqlite_indexed;
#[cfg(feature = "testing")]
pub(crate) use held::vector_lengths;
#[cfg(feature = "testing")]
pub(crate) use sql::keeps_microseconds;

#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub use cell::{Cell, Cells};
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub use claims::{Cap, Claimed, Claims, Full, Lanes};
pub use expr::Expr;
pub use filter::Filter;
pub use instant::floor_microseconds;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub use leases::{LeaseRecord, Leases};
pub use nearest::Nearest;
pub use order::Order;
pub use query::Query;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub use retire::{Retire, Retired};
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub use scan::Near;
pub use schema::{RecordSchema, RecordSchemaBuilder, Step};
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub use store::{AnyTable, Assigned, RecordTx, Store, Stored};
pub use table::{Area, Bounds, Column, ColumnKind, REVISION, Table, TextSearch};
pub use vector::{Distance, Vector};
pub use words::Words;
