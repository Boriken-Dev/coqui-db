// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

#![doc = include_str!("../README.md")]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![warn(
    clippy::std_instead_of_core,
    clippy::std_instead_of_alloc,
    clippy::alloc_instead_of_core
)]

extern crate alloc;

#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod claim;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod database;
mod dialect;
mod error;
mod lease;
mod lex;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod listen;
pub mod location;
#[cfg(feature = "postgres")]
mod postgres;
#[cfg(feature = "sqlite")]
mod private;
#[cfg(feature = "records")]
#[cfg_attr(docsrs, doc(cfg(feature = "records")))]
pub mod records;
mod schema;
mod settings;
#[cfg(feature = "sqlite")]
mod sqlite;
#[cfg(feature = "testing")]
pub mod testing;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod transaction;
mod value;

/// TLS for PostgreSQL: the trusted roots, and the rustls this crate was built with.
#[cfg(feature = "postgres")]
#[cfg_attr(docsrs, doc(cfg(feature = "postgres")))]
pub mod tls {
    pub use crate::postgres::tls::Roots;
    pub use rustls;
}

#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub use claim::Claims;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub use database::{Database, DatabaseBuilder, FileAccess, TransactionBuilder};
pub use dialect::Dialect;
pub use error::{Error, ErrorKind, Result};
pub use lease::Lease;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub use lease::Leases;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub use listen::{Event, Listener, Notification};
pub use location::{Location, TlsMode};
pub use schema::{Schema, SchemaBuilder, Text};
pub use settings::Settings;
#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub use transaction::{Access, Isolation, Stats, Transaction};
pub use value::{Answer, Row, Value};
