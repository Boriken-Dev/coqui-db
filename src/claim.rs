// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Claims: rows of the caller's own table taken by one worker at a time, and given back when the
//! claim lapses.

use core::time::Duration;

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::schema::is_identifier;
use crate::transaction::Transaction;
use crate::value::{Row, Value};

/// How workers claim rows of one table: which columns hold the claim, which rows are ready, and
/// in what order they go.
///
/// The table is the caller's. Besides its key it needs a holder column (text, `NULL` or empty
/// when unclaimed) and an until column (a floating-point time, in Unix seconds on the database's
/// clock). A row is claimable when it is ready and unclaimed, or its claim has lapsed. "Now" is
/// the transaction's instant ([`Transaction::now`]): a claim's `ttl` counts from it, so a claim
/// taken late in a long transaction has that much less of it left at commit.
///
/// Table and column names must be identifiers (`[A-Za-z_][A-Za-z0-9_]*`), which each call
/// checks before it sends anything. [`ready`](Self::ready), [`order`](Self::order) and
/// [`set`](Self::set) are SQL the caller writes: they are put in the statement as given, so a
/// value that varies per claimer is a parameter (`$5` onward, passed to
/// [`claim_with`](Self::claim_with)), never pasted into the text.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use]
pub struct Claims {
    table: String,
    key: String,
    holder: String,
    until: String,
    ready: String,
    order: Option<String>,
    set: Option<String>,
    returning: Option<Vec<String>>,
}

impl Claims {
    /// Claims on `table`, keyed by `id`, held in `claimed_by` until `claimed_until`, every row
    /// ready, taken in key order, and returning the key.
    pub fn new(table: &str) -> Self {
        Self {
            table: table.to_owned(),
            key: "id".to_owned(),
            holder: "claimed_by".to_owned(),
            until: "claimed_until".to_owned(),
            ready: "1 = 1".to_owned(),
            order: None,
            set: None,
            returning: None,
        }
    }

    /// The column that identifies a row.
    pub fn key(mut self, column: &str) -> Self {
        column.clone_into(&mut self.key);
        self
    }

    /// The column that names who holds the claim.
    pub fn holder(mut self, column: &str) -> Self {
        column.clone_into(&mut self.holder);
        self
    }

    /// The column that holds when the claim lapses.
    pub fn until(mut self, column: &str) -> Self {
        column.clone_into(&mut self.until);
        self
    }

    /// The condition a row must meet to be claimed, as a SQL expression (for example `due <=
    /// 100`).
    pub fn ready(mut self, condition: &str) -> Self {
        condition.clone_into(&mut self.ready);
        self
    }

    /// The `ORDER BY` terms rows are taken in, as SQL.
    pub fn order(mut self, order: &str) -> Self {
        self.order = Some(order.to_owned());
        self
    }

    /// Assignments run on each row claimed, besides the claim's own, as SQL (for example
    /// `attempts = attempts + 1`).
    pub fn set(mut self, assignments: &str) -> Self {
        self.set = Some(assignments.to_owned());
        self
    }

    /// The columns [`claim`](Self::claim) returns, as they are after the claim.
    pub fn returning(mut self, columns: &[&str]) -> Self {
        self.returning = Some(columns.iter().map(|column| (*column).to_owned()).collect());
        self
    }

    /// Claims up to `limit` ready rows for `holder` until `ttl` from now, and returns them.
    ///
    /// A row is taken when its holder is empty or its claim has lapsed. On PostgreSQL the rows
    /// are chosen `FOR UPDATE SKIP LOCKED`, so a claimer skips the rows another transaction
    /// holds and never waits for them. On SQLite the statement runs under the write
    /// transaction's lock, so one claimer at a time chooses and the next sees the rows taken.
    ///
    /// This is [`claim_with`](Self::claim_with) with no parameters of the caller's own.
    ///
    /// # Errors
    ///
    /// `Usage` in a transaction that cannot write, or for a name that is not an identifier;
    /// the database's own otherwise.
    pub fn claim(
        &self,
        tx: &mut Transaction<'_>,
        holder: &str,
        ttl: Duration,
        limit: usize,
    ) -> Result<Vec<Row>> {
        self.claim_with(tx, holder, ttl, limit, &[])
    }

    /// As [`claim`](Self::claim), with parameters for the SQL of [`ready`](Self::ready),
    /// [`order`](Self::order) and [`set`](Self::set).
    ///
    /// The claim's own parameters are `$1` to `$4` (holder, the time the claim lapses, now and
    /// the limit), so `params` are `$5` onward: `params[0]` is `$5`. A ready condition that depends
    /// on who claims takes the value as a parameter (`needs IS NULL OR needs = $5`), never
    /// pasted into the text. Every parameter must be used by the statement, and its type is what
    /// PostgreSQL infers from where it stands (see the PostgreSQL parameter types under Values).
    ///
    /// # Errors
    ///
    /// As [`claim`](Self::claim).
    pub fn claim_with(
        &self,
        tx: &mut Transaction<'_>,
        holder: &str,
        ttl: Duration,
        limit: usize,
        params: &[Value],
    ) -> Result<Vec<Row>> {
        tx.require_write("rows are claimed in a write transaction")?;
        self.check()?;
        if holder.is_empty() {
            return Err(Error::usage("the holder of a claim must not be empty"));
        }
        if limit == 0 {
            return Ok(Vec::new());
        }
        let (table, key, holder_column, until) =
            (&self.table, &self.key, &self.holder, &self.until);
        let order = self.order.as_deref().unwrap_or(key);
        let extra = self
            .set
            .as_deref()
            .map_or_else(String::new, |set| format!(", {set}"));
        let returning = self
            .returning
            .as_ref()
            .map_or_else(|| key.clone(), |columns| columns.join(", "));
        let skip = match tx.dialect() {
            Dialect::Postgres => " FOR UPDATE SKIP LOCKED",
            Dialect::Sqlite | Dialect::Files => "",
        };
        let now = tx.now()?;
        let mut all = vec![
            Value::from(holder),
            Value::Real(now + ttl.as_secs_f64()),
            Value::Real(now),
            Value::Int(i64::try_from(limit).unwrap_or(i64::MAX)),
        ];
        all.extend_from_slice(params);
        tx.query(
            &format!(
                "UPDATE {table} SET {holder_column} = $1, {until} = $2{extra} \
                 WHERE {key} IN (SELECT {key} FROM {table} WHERE ({ready}) \
                 AND ({holder_column} IS NULL OR {holder_column} = '' OR {until} IS NULL \
                 OR {until} < $3) ORDER BY {order} LIMIT $4{skip}) RETURNING {returning}",
                ready = self.ready,
            ),
            &all,
        )
    }

    /// Whether `holder` holds the claim on the row `key` now: the row is claimed by `holder` and
    /// the claim has not lapsed, on the database's clock.
    ///
    /// It may run in a read transaction. A claim can lapse between this call and the next
    /// statement, so a worker that must not act without it asks again, or renews, in the
    /// transaction that does the work.
    ///
    /// # Errors
    ///
    /// `Usage` for an empty holder or a name that is not an identifier; the database's own
    /// otherwise.
    pub fn holds(
        &self,
        tx: &mut Transaction<'_>,
        holder: &str,
        key: impl Into<Value>,
    ) -> Result<bool> {
        self.check()?;
        if holder.is_empty() {
            return Err(Error::usage("the holder of a claim must not be empty"));
        }
        let now = tx.now()?;
        let (table, key_column, holder_column, until) =
            (&self.table, &self.key, &self.holder, &self.until);
        Ok(tx
            .query_opt(
                &format!(
                    "SELECT 1 FROM {table} WHERE {key_column} = $1 AND {holder_column} = $2 \
                     AND {until} >= $3"
                ),
                &[key.into(), Value::from(holder), Value::Real(now)],
            )?
            .is_some())
    }

    /// Moves the claim of `holder` on the rows `keys` to `ttl` from now. Returns how many
    /// rows were renewed: a row someone else holds is not `holder`'s to renew.
    ///
    /// Only the holder is checked, not whether the claim lapsed: a claim that has lapsed and was
    /// not taken by another is made live again, with the same holder. A worker that must not
    /// carry on after its claim lapsed asks [`holds`](Self::holds) first, or does so in the
    /// transaction that renews.
    ///
    /// # Errors
    ///
    /// As [`claim`](Self::claim).
    pub fn renew(
        &self,
        tx: &mut Transaction<'_>,
        holder: &str,
        keys: &[Value],
        ttl: Duration,
    ) -> Result<u64> {
        tx.require_write("claims are renewed in a write transaction")?;
        self.check()?;
        if keys.is_empty() {
            return Ok(0);
        }
        let now = tx.now()?;
        let (table, until, holder_column) = (&self.table, &self.until, &self.holder);
        let mut params = vec![Value::from(holder), Value::Real(now + ttl.as_secs_f64())];
        let marks = keys_in(&mut params, keys);
        tx.execute(
            &format!(
                "UPDATE {table} SET {until} = $2 WHERE {holder_column} = $1 AND {} IN ({marks})",
                self.key
            ),
            &params,
        )
    }

    /// Gives up the claim of `holder` on the rows `keys`, so another may take them. Returns how
    /// many rows were released.
    ///
    /// # Errors
    ///
    /// As [`claim`](Self::claim).
    pub fn release(&self, tx: &mut Transaction<'_>, holder: &str, keys: &[Value]) -> Result<u64> {
        tx.require_write("claims are released in a write transaction")?;
        self.check()?;
        if keys.is_empty() {
            return Ok(0);
        }
        let (table, until, holder_column) = (&self.table, &self.until, &self.holder);
        let mut params = vec![Value::from(holder)];
        let marks = keys_in(&mut params, keys);
        tx.execute(
            &format!(
                "UPDATE {table} SET {holder_column} = NULL, {until} = NULL \
                 WHERE {holder_column} = $1 AND {} IN ({marks})",
                self.key
            ),
            &params,
        )
    }

    /// Refuses a name that is not an identifier.
    fn check(&self) -> Result<()> {
        let names = [&self.table, &self.key, &self.holder, &self.until]
            .into_iter()
            .chain(self.returning.iter().flatten());
        for name in names {
            if !is_identifier(name) {
                return Err(Error::usage(
                    "a table or column of a claim must be an identifier: letters, digits and `_`",
                ));
            }
        }
        Ok(())
    }
}

/// Appends `keys` to `params` and returns the placeholders that follow the ones already there.
fn keys_in(params: &mut Vec<Value>, keys: &[Value]) -> String {
    let first = params.len() + 1;
    params.extend_from_slice(keys);
    (first..first + keys.len())
        .map(|number| format!("${number}"))
        .collect::<Vec<_>>()
        .join(", ")
}
