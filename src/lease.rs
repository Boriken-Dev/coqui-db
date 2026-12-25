// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Leases: a name held by one holder at a time, renewed before it lapses, judged on the
//! database's own clock so no holder's clock matters.

use core::time::Duration;

/// A lease on a name: who holds it, until when, and which holding of the name it is.
#[derive(Debug, Clone, PartialEq)]
pub struct Lease {
    name: String,
    holder: String,
    expires: f64,
    term: u64,
}

impl Lease {
    /// The lease `holder` has on `name` after asking for it at `now` (Unix seconds), given the
    /// lease `current` as it stands, or `None` while another holder's is live.
    ///
    /// - The holder asking again keeps its term and has its expiry moved to `now + ttl`.
    /// - A lease that expires at or after `now` is live: another holder is refused.
    /// - Otherwise the lease is taken, with the term after the last one (1 for a name never
    ///   held).
    #[must_use]
    pub fn next(
        name: &str,
        current: Option<&Lease>,
        holder: &str,
        ttl: Duration,
        now: f64,
    ) -> Option<Lease> {
        let expires = now + ttl.as_secs_f64();
        let taken = |term| Lease {
            name: name.to_owned(),
            holder: holder.to_owned(),
            expires,
            term,
        };
        match current {
            Some(held) if held.holder == holder => Some(taken(held.term)),
            Some(held) if held.expires >= now => None,
            _ => Some(taken(current.map_or(0, |lease| lease.term) + 1)),
        }
    }

    /// A lease read back from a store.
    #[cfg(all(feature = "records", any(feature = "sqlite", feature = "postgres")))]
    pub(crate) fn from_parts(name: String, holder: String, expires: f64, term: u64) -> Self {
        Self {
            name,
            holder,
            expires,
            term,
        }
    }

    /// The name leased.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Who holds it.
    #[must_use]
    pub fn holder(&self) -> &str {
        &self.holder
    }

    /// When it lapses, in Unix seconds on the database's clock.
    #[must_use]
    pub fn expires(&self) -> f64 {
        self.expires
    }

    /// How many times the name has changed hands, counting the first holder: it grows each time
    /// a holder other than the last takes the lease, so a holder that was replaced can tell.
    #[must_use]
    pub fn term(&self) -> u64 {
        self.term
    }
}

#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub use leases::Leases;

#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod leases {
    use core::time::Duration;

    use super::Lease;
    use crate::dialect::Dialect;
    use crate::error::{Error, Result};
    use crate::schema::{Text, is_identifier};
    use crate::transaction::Transaction;
    use crate::value::{Row, Value};

    /// The leases kept in one table.
    ///
    /// The table is [`schema`](Self::schema)'s, which the caller adds to its own
    /// [`Schema`](crate::Schema). Every call takes the transaction of a write
    /// ([`Database::write`](crate::Database::write)), and reads time from the database, so holders on different
    /// machines agree on who holds a lease.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Leases {
        table: String,
    }

    impl Leases {
        /// Leases kept in `table`.
        ///
        /// # Errors
        ///
        /// `Usage` when `table` is not an identifier (`[A-Za-z_][A-Za-z0-9_]*`).
        pub fn new(table: &str) -> Result<Self> {
            if !is_identifier(table) {
                return Err(Error::usage(
                    "the table of leases must be an identifier: letters, digits and `_`",
                ));
            }
            Ok(Self {
                table: table.to_owned(),
            })
        }

        /// The table the leases are kept in.
        #[must_use]
        pub fn table(&self) -> &str {
            &self.table
        }

        /// The statement that makes the table (`name` primary key, `holder`, `expires`, `term`),
        /// for the caller's [`Schema`](crate::Schema): join it to the schema's other objects
        /// with [`Text::and`].
        #[must_use]
        pub fn schema(&self) -> Text {
            let table = &self.table;
            Text::new()
                .sqlite(format!(
                    "CREATE TABLE IF NOT EXISTS {table} (name TEXT PRIMARY KEY, \
                     holder TEXT NOT NULL, expires REAL NOT NULL, term BIGINT NOT NULL)"
                ))
                .postgres(format!(
                    "CREATE TABLE IF NOT EXISTS {table} (name TEXT PRIMARY KEY, \
                     holder TEXT NOT NULL, expires double precision NOT NULL, \
                     term BIGINT NOT NULL)"
                ))
        }

        /// Asks for the lease on `name` for `holder` for `ttl` from now: the lease when
        /// `holder` now holds it (taken, or renewed with the same term), `None` while another
        /// holder's is live. Two askers never both get it: the row is locked while it is read
        /// and rewritten (`FOR UPDATE` on PostgreSQL, the write lock on SQLite). The lease is
        /// judged and written at the transaction's instant ([`Transaction::now`]), so `ttl`
        /// counts from it, not from the commit.
        ///
        /// # Errors
        ///
        /// `Usage` in a transaction that cannot write, for an empty `name` or `holder`, or a
        /// zero `ttl`; the database's own otherwise.
        pub fn acquire(
            &self,
            tx: &mut Transaction<'_>,
            name: &str,
            holder: &str,
            ttl: Duration,
        ) -> Result<Option<Lease>> {
            tx.require_write("a lease is taken in a write transaction")?;
            check_name(name, "the name of a lease")?;
            check_name(holder, "the holder of a lease")?;
            if ttl.is_zero() {
                return Err(Error::usage("a lease must last longer than no time"));
            }
            let table = &self.table;
            tx.execute(
                &format!(
                    "INSERT INTO {table} (name, holder, expires, term) VALUES ($1, '', 0, 0) \
                     ON CONFLICT (name) DO NOTHING"
                ),
                &[Value::from(name)],
            )?;
            let lock = match tx.dialect() {
                Dialect::Postgres => " FOR UPDATE",
                Dialect::Sqlite | Dialect::Files => "",
            };
            let current = self.read(tx, name, lock)?;
            let now = tx.now()?;
            let Some(next) = Lease::next(name, current.as_ref(), holder, ttl, now) else {
                return Ok(None);
            };
            tx.execute(
                &format!("UPDATE {table} SET holder = $2, expires = $3, term = $4 WHERE name = $1"),
                &[
                    Value::from(name),
                    Value::from(holder),
                    Value::Real(next.expires()),
                    Value::Int(
                        i64::try_from(next.term())
                            .map_err(|_| Error::invalid_data("a lease's term outgrew 63 bits"))?,
                    ),
                ],
            )?;
            Ok(Some(next))
        }

        /// The lease on `name` if it is held and has not lapsed, by the database's clock.
        ///
        /// # Errors
        ///
        /// The database's own, and `InvalidData` for a row that is not a lease.
        pub fn current(&self, tx: &mut Transaction<'_>, name: &str) -> Result<Option<Lease>> {
            let Some(lease) = self.read(tx, name, "")? else {
                return Ok(None);
            };
            let now = tx.now()?;
            Ok((!lease.holder().is_empty() && lease.expires() >= now).then_some(lease))
        }

        /// Gives up `holder`'s lease on `name` so the next asker takes it at once, with the
        /// next term even if it is `holder` again. `true` when `holder` held it.
        ///
        /// # Errors
        ///
        /// `Usage` in a transaction that cannot write or for an empty `holder`; the database's
        /// own otherwise.
        pub fn release(&self, tx: &mut Transaction<'_>, name: &str, holder: &str) -> Result<bool> {
            tx.require_write("a lease is released in a write transaction")?;
            check_name(holder, "the holder of a lease")?;
            let table = &self.table;
            let changed = tx.execute(
                &format!(
                    "UPDATE {table} SET holder = '', expires = 0 WHERE name = $1 AND holder = $2"
                ),
                &[Value::from(name), Value::from(holder)],
            )?;
            Ok(changed > 0)
        }

        /// The row of `name`, `lock` being the clause that locks it.
        fn read(&self, tx: &mut Transaction<'_>, name: &str, lock: &str) -> Result<Option<Lease>> {
            let table = &self.table;
            let row = tx.query_opt(
                &format!("SELECT holder, expires, term FROM {table} WHERE name = $1{lock}"),
                &[Value::from(name)],
            )?;
            row.map(|row| lease_of(name, &row)).transpose()
        }
    }

    fn check_name(text: &str, what: &str) -> Result<()> {
        if text.is_empty() {
            return Err(Error::usage(format!("{what} must not be empty")));
        }
        Ok(())
    }

    fn lease_of(name: &str, row: &Row) -> Result<Lease> {
        let term = u64::try_from(row.int(2)?)
            .map_err(|_| Error::invalid_data("a lease has a negative term"))?;
        Ok(Lease {
            name: name.to_owned(),
            holder: row.text(0)?,
            expires: row.real(1)?,
            term,
        })
    }
}
