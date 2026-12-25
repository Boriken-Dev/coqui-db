// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Leases in a table of records: [`Lease::next`] is the whole rule, the table is the store's own,
//! and the lease's end is an instant of the record layer's clock.

use core::time::Duration;

use guatiao::{FromValue, Schema, Timestamp, ToValue};

use super::filter::Filter;
use super::instant::instant_of_seconds;
use super::store::RecordTx;
use super::table::Table;
use crate::error::{Error, Result};
use crate::lease::Lease;
use crate::value::Value;

/// A lease as its table keeps it: the row [`Leases::table`] declares.
#[derive(ToValue, FromValue, Schema, Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct LeaseRecord {
    /// The name leased: the table's key.
    pub name: String,
    /// Who holds it; empty once released.
    pub holder: String,
    /// When it lapses.
    pub expires: Timestamp,
    /// How many times the name has changed hands.
    pub term: i64,
}

impl LeaseRecord {
    fn lease(self) -> Result<Lease> {
        let term = u64::try_from(self.term)
            .map_err(|_| Error::invalid_data("a lease holds a negative term"))?;
        Ok(Lease::from_parts(
            self.name,
            self.holder,
            seconds(self.expires),
            term,
        ))
    }
}

fn seconds(at: Timestamp) -> f64 {
    at.seconds() as f64 + f64::from(at.nanoseconds()) / 1e9
}

/// The leases kept in one table of records: a name, its holder, its end and its term, by the one
/// rule of [`Lease::next`], on the database's clock.
///
/// Declare [`table`](Self::table) in a [`RecordSchema`](super::RecordSchema) (it is the schema's
/// own: name it as the key). Every call takes a [`RecordTx`]; `acquire`, `renew` and `release`
/// are writes, so the lease table's counter is taken first and holders queue on it: two askers
/// never both win. A lease table in a schema built with `require_hold` must be held first.
#[derive(Debug, Clone)]
pub struct Leases {
    table: Table<LeaseRecord>,
}

impl Leases {
    /// Leases kept in the table `name`, keyed by the lease's name.
    ///
    /// # Errors
    ///
    /// `Usage` for a table name a record table cannot have.
    pub fn new(name: &str) -> Result<Self> {
        Ok(Self {
            table: Table::new::<LeaseRecord>(name).key(&["name"]),
        })
    }

    /// The table, for a [`RecordSchemaBuilder::table`](super::RecordSchemaBuilder::table).
    pub fn table(&self) -> &Table<LeaseRecord> {
        &self.table
    }

    /// Asks for the lease `name` for `holder` for `ttl` from the transaction's instant: the
    /// lease as it now stands, or `None` while another holder's is live (see [`Lease::next`]).
    /// The holder renews by asking again before the end.
    ///
    /// # Errors
    ///
    /// `Usage` for an empty name or holder, a zero `ttl` and a read transaction.
    pub fn acquire(
        &self,
        tx: &mut RecordTx<'_>,
        name: &str,
        holder: &str,
        ttl: Duration,
    ) -> Result<Option<Lease>> {
        self.ask(tx, name, holder, ttl, true)
    }

    /// As [`acquire`](Self::acquire) for a holder that only keeps what it has: `None` when
    /// `holder` does not hold `name` (a lapsed lease nobody took included, which `acquire` would
    /// give it again), and nothing is written.
    ///
    /// # Errors
    ///
    /// As [`acquire`](Self::acquire).
    pub fn renew(
        &self,
        tx: &mut RecordTx<'_>,
        name: &str,
        holder: &str,
        ttl: Duration,
    ) -> Result<Option<Lease>> {
        self.ask(tx, name, holder, ttl, false)
    }

    fn ask(
        &self,
        tx: &mut RecordTx<'_>,
        name: &str,
        holder: &str,
        ttl: Duration,
        take: bool,
    ) -> Result<Option<Lease>> {
        if name.is_empty() || holder.is_empty() || ttl.is_zero() {
            return Err(Error::usage(
                "a lease needs a name, a holder and a positive ttl",
            ));
        }
        // The counter first: what is read next is what every earlier asker committed.
        tx.lock(&self.table)?;
        let now = tx.now()?;
        let key = [Value::from(name)];
        let stored = tx.get(&self.table, &key)?;
        let current = stored
            .as_ref()
            .map(|stored| stored.row.clone().lease())
            .transpose()?;
        if !take && current.as_ref().is_none_or(|held| held.holder() != holder) {
            return Ok(None);
        }
        let Some(next) = Lease::next(name, current.as_ref(), holder, ttl, seconds(now)) else {
            return Ok(None);
        };
        let expires = instant_of_seconds(next.expires())
            .ok_or_else(|| Error::usage("a lease's end is outside the instants a record holds"))?;
        let row = LeaseRecord {
            name: name.to_owned(),
            holder: holder.to_owned(),
            expires,
            term: i64::try_from(next.term())
                .map_err(|_| Error::invalid_data("a lease's term is past 64 bits"))?,
        };
        match stored {
            Some(stored) => tx.update_if(&self.table, &key, stored.revision, &row)?,
            None => tx.insert(&self.table, &row)?,
        };
        Ok(Some(next))
    }

    /// Whether `holder` holds the live lease `name` at `term`, and keeps the lease from changing
    /// until this transaction ends: the row of that lease alone is locked for share (PostgreSQL
    /// `FOR SHARE`; SQLite's write transaction holds the file), so a renewal or a take-over of it
    /// waits for the transaction, and fenced writers of one lease, or of two, never wait for each
    /// other. Call it first in the write transaction it fences: a leader that lost its lease
    /// finds `false` and writes nothing. A write transaction only.
    ///
    /// # Errors
    ///
    /// `Usage` for an empty name or holder and in a read transaction.
    pub fn fence(
        &self,
        tx: &mut RecordTx<'_>,
        name: &str,
        holder: &str,
        term: u64,
    ) -> Result<bool> {
        if name.is_empty() || holder.is_empty() {
            return Err(Error::usage("a fence needs a name and a holder"));
        }
        tx.lock_row(&self.table, &[Value::from(name)])?;
        Ok(self
            .current(tx, name)?
            .is_some_and(|lease| lease.holder() == holder && lease.term() == term))
    }

    /// The live lease on `name`: held and not lapsed by the database's clock. It works in a read
    /// transaction.
    ///
    /// # Errors
    ///
    /// `Usage` for an empty name.
    pub fn current(&self, tx: &mut RecordTx<'_>, name: &str) -> Result<Option<Lease>> {
        if name.is_empty() {
            return Err(Error::usage("a lease needs a name"));
        }
        let now = seconds(tx.now()?);
        let found = tx.get(&self.table, &[Value::from(name)])?;
        found
            .map(|stored| stored.row.lease())
            .transpose()
            .map(|lease| lease.filter(|lease| !lease.holder().is_empty() && lease.expires() >= now))
    }

    /// Releases the lease `name` if `holder` holds it: the holder emptied and the end moved to
    /// the epoch, the term kept, so the next asker, the releasing holder
    /// included, gets the term after it. Answers whether `holder` held it.
    ///
    /// # Errors
    ///
    /// `Usage` for an empty name or holder and a read transaction.
    pub fn release(&self, tx: &mut RecordTx<'_>, name: &str, holder: &str) -> Result<bool> {
        if name.is_empty() || holder.is_empty() {
            return Err(Error::usage("a release needs a name and a holder"));
        }
        let released = tx.update_where(
            &self.table,
            &Filter::eq("name", name).and(Filter::eq("holder", holder)),
            &[
                ("holder", super::Expr::value("")),
                (
                    "expires",
                    super::Expr::value(Timestamp::from_unix(0, 0).expect("the epoch")),
                ),
            ],
        )?;
        Ok(released == 1)
    }
}
