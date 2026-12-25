// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Claims on records: a holder and an end in the columns of a record, claimed, renewed,
//! released and taken over through the same layer that reads the rows, so a claim is a write of
//! the table (a revision stamped, its counter moved, `require_hold` obeyed) and its end is an
//! instant of the record's own kind.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;

use guatiao::value::visit::FromWalk;

use super::expr::Expr;
use super::filter::Filter;
use super::order::Order;
use super::render::{combinations, joins_lists};
use super::store::{RecordTx, Stored};
use super::table::{ColumnKind, Table, is_instant};
use crate::error::{Error, Result};
use crate::value::Value;

/// A bound on the live claims of a table.
///
/// A [`per`](Self::per) cap bounds the claims of each value of a column (the group a row belongs
/// to); a [`total`](Self::total) cap bounds the claims a filter answers together, however many
/// values of however many columns that takes, and holds for every row of the call that gets it
/// (the caller knows it applies to the rows it claims). A claim takes at most what is left of
/// each cap, counted in the statement that takes the rows.
///
/// A claim is live while its end has not passed, whatever the row's state: a finished row that
/// keeps its holder counts against the caps until its end passes. Ways round it: a total cap's
/// [`except`](Self::except) names the finished rows, or the finishing write sets the end to now
/// (or empties the holder, as `update_held` with `release` does).
#[derive(Debug, Clone, PartialEq)]
#[must_use]
pub struct Cap {
    label: String,
    max: u64,
    scope: Scope,
    except: Option<Filter>,
    lapsed: bool,
}

#[derive(Debug, Clone, PartialEq)]
enum Scope {
    Per(String),
    Total(Filter),
}

impl Cap {
    /// At most `max` live claims for each value of `column`, an integer, text, bytes or boolean
    /// column. A row whose value is null belongs to no group: nothing caps it.
    ///
    /// A claim of more than one row under this cap ranks the ready rows within their groups, in one
    /// query over every ready row: it does not read from the index and stop. A claim of one row does
    /// (it leaves out the groups that are full); [`Claims::explain`](super::Claims::explain) says which.
    pub fn per(column: &str, max: u64) -> Self {
        Self {
            label: column.to_owned(),
            max,
            scope: Scope::Per(column.to_owned()),
            except: None,
            lapsed: false,
        }
    }

    /// At most `max` live claims among the rows `counting` answers, named `label` in
    /// [`Claimed::full`]: a bound on a set of groups, such as a subtree of operations.
    pub fn total(label: &str, max: u64, counting: Filter) -> Self {
        Self {
            label: label.to_owned(),
            max,
            scope: Scope::Total(counting),
            except: None,
            lapsed: false,
        }
    }

    /// The live claims `filter` answers do not count toward a [`total`](Self::total) cap, as a
    /// run that waits for a person takes no place. A `per` cap has none (`Usage` at the claim).
    pub fn except(mut self, filter: Filter) -> Self {
        self.except = Some(filter);
        self
    }

    /// Counts a claim whose end has passed as long as it still has a holder: a claim nobody has
    /// taken over, released or recovered keeps its place, as a consumer's lease on a claimed row
    /// does until its recovery runs. Without it a claim frees its place at its end.
    pub fn counting_lapsed(mut self) -> Self {
        self.lapsed = true;
        self
    }
}

/// A cap that had no room when a claim came up short.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Full {
    /// The cap's label.
    pub cap: String,
    /// Its most live claims.
    pub max: u64,
    /// The live claims it counted after the claim.
    pub live: u64,
}

/// The values of a column among the rows a claim could take: see [`Claims::lanes`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Lanes {
    /// The values, in order.
    pub values: Vec<String>,
    /// Whether there were more than were asked for.
    pub more: bool,
}

/// What a claim took, and what it left.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Claimed<T> {
    /// The rows now held, in the claim's order, as they are after the claim.
    pub rows: Vec<Stored<T>>,
    /// The rows still ready and claimable after a claim that took fewer than it was asked: what
    /// a cap kept. 0 when the claim took all it was asked for, and unless the claims are
    /// [`explaining`](Claims::explaining) (nothing is counted then).
    pub left: u64,
    /// The [`total`](Cap::total) caps with no room after a short claim, in the order given
    /// (the table's own first); empty when the claim took all it was asked for. A
    /// [`per`](Cap::per) cap is not listed: `left` says rows were kept. Empty unless the claims
    /// are [`explaining`](Claims::explaining).
    pub full: Vec<Full>,
}

/// The claims of one table of records: which columns say who holds a row and until when, which
/// rows are ready, and in which order they are taken.
///
/// A row is *live* when its holder is not empty and its end is not before the transaction's
/// instant ([`RecordTx::now`](super::RecordTx::now): the database's clock, one instant per
/// transaction); it is *claimable* when it is [`ready`](Self::ready) and not live. A claim writes
/// the table: it stamps the revision, moves the counter, needs a write transaction, and under
/// [`require_hold`](super::RecordSchemaBuilder::require_hold) the table must be held first.
/// Writers of the table queue on its counter, so racing claimers never take one row twice and
/// the caps are counted over what every earlier claimer committed.
///
/// `claim`, `claim_keys`, `renew`, `release` and `take_over` are each one statement after the
/// table's counter and the clock: 3 round trips when no row changes, 4 when one does.
///
/// ```no_run
/// # use coqui_db::records::{Claims, Filter, Order, RecordTx, Table};
/// # fn run(tx: &mut RecordTx<'_>, jobs: &Table<()>) -> coqui_db::Result<()> {
/// let claims = Claims::new(jobs, "claimed_by", "claimed_until")?
///     .ready(Filter::eq("state", "queued"))
///     .order(Order::desc("priority"))
///     .group("queue", 2);
/// let taken = claims.claim(tx, "worker-1", std::time::Duration::from_secs(30), 5)?;
/// # let _ = taken; Ok(()) }
/// ```
#[derive(Debug, Clone)]
#[must_use]
pub struct Claims<T = guatiao::Value> {
    table: Table<T>,
    holder: String,
    until: String,
    ready: Filter,
    order: Order,
    set: Vec<(String, Expr)>,
    on_release: Vec<(String, Expr)>,
    on_take_over: Vec<(String, Expr)>,
    caps: Vec<Cap>,
    explaining: bool,
    branches: usize,
    /// Whether the log has said that `ready` has more combinations than `branches`.
    warned: Arc<AtomicBool>,
}

/// How many branches a claim splits into unless told otherwise.
const DEFAULT_BRANCHES: usize = 16;

/// A claim's checked parts, for the transaction to run.
pub(super) struct ClaimParts<'a> {
    pub(super) candidate: &'a Filter,
    pub(super) live: &'a Filter,
    pub(super) order: &'a Order,
    pub(super) limit: usize,
    pub(super) set: &'a [(&'a str, Expr)],
    pub(super) caps: &'a [CheckedCap],
    pub(super) branches: usize,
}

/// A cap as the transaction runs it.
pub(super) struct CheckedCap {
    pub(super) per: Option<String>,
    pub(super) max: i64,
    /// What a per cap counts as held, when it is not the claim's live rows.
    pub(super) held: Option<Filter>,
    /// What a total cap counts: the live claims it covers, less its exceptions.
    pub(super) counting: Option<Filter>,
}

impl<T> Claims<T> {
    /// The claims of `table`, whose `holder` column (text, nullable) says who holds a row and
    /// whose `until` column (an instant, `TimeSpec` or `Timestamp`, nullable) says until when.
    /// Neither is part of the key. Every row is ready, and rows are taken in key order, until
    /// [`ready`](Self::ready) and [`order`](Self::order) say otherwise.
    ///
    /// # Errors
    ///
    /// `Usage` for a column the table lacks or of another kind or nullability.
    pub fn new(table: &Table<T>, holder: &str, until: &str) -> Result<Self> {
        let def = table.checked()?;
        let column = |name: &str, what: &str| {
            let refused = |why: &str| {
                Err(Error::usage(format!(
                    "claims on table {}: the {what} column {name} {why}",
                    def.name
                )))
            };
            let Some(index) = def.position(name) else {
                return refused("is not a column of the table");
            };
            if def.is_key(index) {
                return refused("is part of the key");
            }
            if !def.columns[index].is_nullable() {
                return refused("may not be empty");
            }
            Ok(def.columns[index].kind())
        };
        if column(holder, "holder")? != ColumnKind::Text {
            return Err(Error::usage(format!(
                "claims on table {}: the holder column {holder} is not text",
                def.name
            )));
        }
        if !is_instant(column(until, "until")?) {
            return Err(Error::usage(format!(
                "claims on table {}: the until column {until} is not an instant (a guatiao \
                 Timestamp, as a TimeSpec or a native Timestamp)",
                def.name
            )));
        }
        Ok(Self {
            table: table.clone(),
            holder: holder.to_owned(),
            until: until.to_owned(),
            ready: Filter::all(),
            order: Order::by_key(),
            set: Vec::new(),
            on_release: Vec::new(),
            on_take_over: Vec::new(),
            caps: Vec::new(),
            explaining: false,
            branches: DEFAULT_BRANCHES,
            warned: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Which rows may be claimed at all, besides not being live: and-ed with an earlier call.
    pub fn ready(mut self, filter: Filter) -> Self {
        self.ready = self.ready.and(filter);
        self
    }

    /// The order rows are taken in, ties by key.
    pub fn order(mut self, order: Order) -> Self {
        self.order = order;
        self
    }

    /// Columns set on each row a claim takes, from the row as it was and the transaction's
    /// instant (`attempts = attempts + 1`, a state): `Usage` at the claim for a key column, the
    /// holder or end columns (the claim sets them), or one named twice.
    pub fn set(mut self, assignments: &[(&str, Expr)]) -> Self {
        self.set = own(assignments);
        self
    }

    /// Columns set on each row `release` frees, besides emptying the holder and the end.
    pub fn on_release(mut self, assignments: &[(&str, Expr)]) -> Self {
        self.on_release = own(assignments);
        self
    }

    /// Columns set on the row `take_over` takes, besides the new holder and end (the claim's
    /// [`set`](Self::set) does not run: a row taken over is not claimed again).
    pub fn on_take_over(mut self, assignments: &[(&str, Expr)]) -> Self {
        self.on_take_over = own(assignments);
        self
    }

    /// At most `max` live claims for each value of `column`: [`Cap::per`], kept on these claims.
    pub fn group(self, column: &str, max: u64) -> Self {
        self.cap(Cap::per(column, max))
    }

    /// Makes a claim that comes up short say why: [`Claimed::left`] and [`Claimed::full`] are
    /// counted, in one more statement that reads the claimable rows (otherwise they stay empty).
    pub fn explaining(mut self) -> Self {
        self.explaining = true;
        self
    }

    /// How many combinations of the values of its lists a claim reads one by one: a `ready` with `In`
    /// conditions (a list of states, a list of lanes) is read for each combination of their values,
    /// each from an index in the claim's order stopped at the limit, and the best of them kept. On
    /// PostgreSQL the combinations are one join over the lists, planned once whatever their number, so
    /// what the limit bounds there is the index probes of a claim; on SQLite they are one branch of a
    /// union each, planned one by one, and at most 500 (what a statement holds). More combinations
    /// than `max` read as one query (correct, and it reads every ready row to sort them): `explain`
    /// says so in its first line, which also says which shape a claim has, and the log says it once,
    /// with the number needed. The default is 16; 1 turns the split off.
    pub fn branch_limit(mut self, max: usize) -> Self {
        self.branches = max.max(1);
        self
    }

    /// Keeps `cap` on every claim of these claims.
    pub fn cap(mut self, cap: Cap) -> Self {
        self.caps.push(cap);
        self
    }

    /// Says in the log, once for these claims and the clones of them, that `candidate` has more
    /// combinations of `In` lists than the branch limit allows, so every claim reads the ready rows
    /// of the table whole.
    fn warn_when_unsplit(&self, candidate: &Filter, limit: usize) {
        let needed = combinations(&self.table.def, &candidate.0);
        if needed > limit && !self.warned.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                table = %self.table.name(),
                needed,
                branch_limit = limit,
                "the ready rows of these claims have more combinations of lists than the branch \
                 limit (the one set, or the most the database takes in one statement), so each claim reads one query over every ready row: raise branch_limit to \
                 the number needed, or name fewer values"
            );
        }
    }

    /// The most branches a claim of these claims in `tx` splits into: the limit set, and no more
    /// than the database takes in one statement.
    fn effective_branches(&self, tx: &RecordTx<'_>) -> usize {
        self.branches.min(tx.branch_ceiling())
    }

    /// Rows with a holder, lapsed or not.
    fn held_filter(&self) -> Filter {
        Filter::not_null(&self.holder).and(Filter::ne(&self.holder, ""))
    }

    fn live_filter(&self) -> Filter {
        self.held_filter()
            .and(Expr::column(&self.until).ge(Expr::now()))
    }

    fn claimable(&self) -> Filter {
        Filter::is_null(&self.holder)
            .or(Filter::eq(&self.holder, ""))
            .or(Filter::is_null(&self.until))
            .or(Expr::column(&self.until).lt(Expr::now()))
    }

    fn keyed(&self, keys: &[&[Value]]) -> Result<Filter> {
        let names: Vec<&str> = self
            .table
            .key_columns()
            .map(|column| column.name())
            .collect();
        let mut any = None::<Filter>;
        for key in keys {
            if key.len() != names.len() {
                return Err(Error::usage(format!(
                    "table {}: a key has {} part(s), and {} were given",
                    self.table.name(),
                    names.len(),
                    key.len()
                )));
            }
            let one = names
                .iter()
                .zip(*key)
                .map(|(name, value)| Filter::eq(name, value.clone()))
                .reduce(Filter::and)
                .unwrap_or_else(Filter::all);
            any = Some(match any {
                Some(earlier) => earlier.or(one),
                None => one,
            });
        }
        // No key names no row; `in_list` of nothing matches nothing.
        Ok(any.unwrap_or_else(|| Filter::in_list::<i64>(&self.holder, [])))
    }

    fn held_by(&self, holder: &str) -> Filter {
        Filter::eq(&self.holder, holder)
    }

    fn expiry(&self, ttl: Duration) -> Expr {
        Expr::now().add(Expr::duration(ttl))
    }

    fn check_request(holder: &str, ttl: Duration) -> Result<()> {
        if holder.trim().is_empty() || ttl.is_zero() {
            return Err(Error::usage(
                "a claim needs a holder that is not empty and a positive ttl",
            ));
        }
        Ok(())
    }

    /// Updates the rows `filter` answers with `set`, answering how many.
    fn update(
        &self,
        tx: &mut RecordTx<'_>,
        filter: &Filter,
        set: &[(&str, Expr)],
        also: &[(String, Expr)],
    ) -> Result<u64> {
        let mut all: Vec<(&str, Expr)> = set.to_vec();
        all.extend(
            also.iter()
                .map(|(name, value)| (name.as_str(), value.clone())),
        );
        tx.update_where(&self.table, filter, &all)
    }
}

fn own(assignments: &[(&str, Expr)]) -> Vec<(String, Expr)> {
    assignments
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}

/// A claim's filters, caps and assignments, built once for the claim and for its plan.
struct Prepared {
    candidate: Filter,
    live: Filter,
    checked: Vec<CheckedCap>,
    counting: Vec<(String, u64, Filter)>,
    set: Vec<(String, Expr)>,
}

impl<T> Claims<T> {
    fn prepare(
        &self,
        limit: usize,
        holder: &str,
        ttl: Duration,
        named: Option<Filter>,
        extra: &[Cap],
    ) -> Result<Prepared> {
        Self::check_request(holder, ttl)?;
        let live = self.live_filter();
        let mut candidate = self.ready.clone().and(self.claimable());
        if let Some(named) = named {
            candidate = candidate.and(named);
        }
        self.warn_when_unsplit(&candidate, limit);
        let mut checked = Vec::new();
        let mut counting = Vec::new();
        for cap in self.caps.iter().chain(extra) {
            let max = i64::try_from(cap.max).unwrap_or(i64::MAX);
            match &cap.scope {
                Scope::Per(column) => {
                    if cap.except.is_some() {
                        return Err(Error::usage(format!(
                            "a cap per value of {column} has no exceptions: use Cap::total"
                        )));
                    }
                    checked.push(CheckedCap {
                        per: Some(column.clone()),
                        max,
                        held: cap.lapsed.then(|| self.held_filter()),
                        counting: None,
                    });
                }
                Scope::Total(filter) => {
                    let base = if cap.lapsed {
                        self.held_filter()
                    } else {
                        live.clone()
                    };
                    let mut filter = base.and(filter.clone());
                    if let Some(except) = &cap.except {
                        filter = filter.and(except.clone().not());
                    }
                    counting.push((cap.label.clone(), cap.max, filter.clone()));
                    checked.push(CheckedCap {
                        per: None,
                        max,
                        held: None,
                        counting: Some(filter),
                    });
                }
            }
        }
        let mut set = vec![
            (self.holder.clone(), Expr::value(holder)),
            (self.until.clone(), self.expiry(ttl)),
        ];
        set.extend(self.set.iter().cloned());
        Ok(Prepared {
            candidate,
            live,
            checked,
            counting,
            set,
        })
    }

    /// The plan the database makes for a claim of `limit` rows by `holder`: its lines, as
    /// `EXPLAIN` writes them (nothing is claimed or written, though it takes the table's counter
    /// as a claim does). The same statement `claim` sends.
    ///
    /// # Errors
    ///
    /// As [`claim`](Self::claim).
    pub fn explain(
        &self,
        tx: &mut RecordTx<'_>,
        holder: &str,
        ttl: Duration,
        limit: usize,
        caps: &[Cap],
    ) -> Result<Vec<String>> {
        let branches = self.effective_branches(tx);
        let prepared = self.prepare(branches, holder, ttl, None, caps)?;
        let set: Vec<(&str, Expr)> = prepared
            .set
            .iter()
            .map(|(name, value)| (name.as_str(), value.clone()))
            .collect();
        let mut lines = tx.claim_plan(
            &self.table,
            &ClaimParts {
                candidate: &prepared.candidate,
                live: &prepared.live,
                order: &self.order,
                limit: limit.max(1),
                set: &set,
                caps: &prepared.checked,
                branches,
            },
        )?;
        let needed = combinations(&self.table.def, &prepared.candidate.0);
        let grouped = prepared.checked.iter().find_map(|cap| cap.per.as_deref());
        let first = if let (Some(column), true) = (grouped, limit > 1) {
            format!(
                "claim branches: none: a cap per value of {column} with more than one row reads every \
                 ready row"
            )
        } else if needed < 2 {
            "claim branches: none (ready has no list of two or more distinct values)".to_owned()
        } else if needed <= branches
            && tx.joins_lists()
            && joins_lists(&self.table.def, &prepared.candidate.0, branches)
        {
            format!(
                "claim branches: {needed} combinations of the lists in ready, read as one join planned once"
            )
        } else if needed <= branches {
            format!(
                "claim branches: {needed} (one ordered branch per combination of the lists in ready)"
            )
        } else {
            format!(
                "claim branches: none: ready has {needed} combinations of lists, more than \
                 the {branches} branches allowed (branch_limit, and at most what the database takes); \
                 read as one query over every ready row"
            )
        };
        lines.insert(0, first);
        Ok(lines)
    }

    /// The distinct values of the text column `column` among the rows a claim could take now (ready
    /// and not live, by the database's clock: a `ready` that leaves out rows that start later
    /// leaves them out here), in order, at most `max` of them, and whether there were more.
    ///
    /// It jumps from value to value in an index that begins with the columns the `ready`'s lists
    /// and then `column` (a recursive `min(column) > last` per branch, see
    /// [`branch_limit`](Self::branch_limit)), so its cost follows the values it answers, not the
    /// rows. A row whose `column` is NULL has no value; the empty text is a value like any other. Works in a read
    /// transaction.
    ///
    /// # Errors
    ///
    /// `Usage` for a column that is not a text column of the table.
    pub fn lanes(&self, tx: &mut RecordTx<'_>, column: &str, max: usize) -> Result<Lanes> {
        let candidate = self.ready.clone().and(self.claimable());
        let limit = self.effective_branches(tx);
        self.warn_when_unsplit(&candidate, limit);
        let mut values = tx.claim_lanes(
            &self.table,
            &candidate,
            column,
            max.saturating_add(1),
            limit,
        )?;
        let more = values.len() > max;
        values.truncate(max);
        Ok(Lanes { values, more })
    }
}

impl<T: FromWalk> Claims<T> {
    /// Takes up to `limit` rows that are ready and not live for `holder`, in the claim's order,
    /// until `ttl` from the transaction's instant, under the caps given to these claims.
    ///
    /// # Errors
    ///
    /// `Usage` for an empty holder, a zero `ttl`, a filter, order, cap or assignment the table
    /// cannot answer, and in a read transaction; `Conflict` naming a
    /// [unique constraint](Table::unique) a row taken would break.
    pub fn claim(
        &self,
        tx: &mut RecordTx<'_>,
        holder: &str,
        ttl: Duration,
        limit: usize,
    ) -> Result<Claimed<T>> {
        self.claim_within(tx, holder, ttl, limit, &[])
    }

    /// As [`claim`](Self::claim), under `caps` besides the caps kept on these claims.
    ///
    /// # Errors
    ///
    /// As [`claim`](Self::claim).
    pub fn claim_within(
        &self,
        tx: &mut RecordTx<'_>,
        holder: &str,
        ttl: Duration,
        limit: usize,
        caps: &[Cap],
    ) -> Result<Claimed<T>> {
        self.take(tx, holder, ttl, limit, None, caps)
    }

    /// Takes the rows of `keys` that are ready and not live, in the claim's order, under the
    /// caps given: a claim of rows the caller chose (a brief by its key, jobs it picked by what
    /// a node can run). A key that does not name a claimable row takes nothing.
    ///
    /// # Errors
    ///
    /// As [`claim`](Self::claim), and `Usage` for a key of another length than the table's.
    pub fn claim_keys(
        &self,
        tx: &mut RecordTx<'_>,
        holder: &str,
        ttl: Duration,
        keys: &[&[Value]],
        caps: &[Cap],
    ) -> Result<Claimed<T>> {
        let named = self.keyed(keys)?;
        self.take(tx, holder, ttl, keys.len(), Some(named), caps)
    }

    fn take(
        &self,
        tx: &mut RecordTx<'_>,
        holder: &str,
        ttl: Duration,
        limit: usize,
        named: Option<Filter>,
        extra: &[Cap],
    ) -> Result<Claimed<T>> {
        let branches = self.effective_branches(tx);
        let Prepared {
            candidate,
            live,
            checked,
            counting,
            set,
        } = self.prepare(branches, holder, ttl, named, extra)?;
        if limit == 0 {
            return Ok(Claimed {
                rows: Vec::new(),
                left: 0,
                full: Vec::new(),
            });
        }
        let set: Vec<(&str, Expr)> = set
            .iter()
            .map(|(name, value)| (name.as_str(), value.clone()))
            .collect();
        let rows = tx.claim_rows(
            &self.table,
            &ClaimParts {
                candidate: &candidate,
                live: &live,
                order: &self.order,
                limit,
                set: &set,
                caps: &checked,
                branches,
            },
        )?;
        if !self.explaining || checked.is_empty() || rows.len() >= limit {
            return Ok(Claimed {
                rows,
                left: 0,
                full: Vec::new(),
            });
        }
        let filters: Vec<&Filter> = counting.iter().map(|(_, _, filter)| filter).collect();
        let counts = tx.claim_counts(&self.table, &candidate, &filters)?;
        let full = counting
            .iter()
            .zip(counts.iter().skip(1))
            .filter(|((_, max, _), live)| live >= &max)
            .map(|((label, max, _), live)| Full {
                cap: label.clone(),
                max: *max,
                live: *live,
            })
            .collect();
        Ok(Claimed {
            rows,
            left: counts[0],
            full,
        })
    }
}

impl<T> Claims<T> {
    /// Moves the end of each of `keys` that `holder` holds to `ttl` from the transaction's
    /// instant, and answers how many rows it moved (0 for another holder's rows).
    ///
    /// It checks the holder only, not the lapse: a claim that lapsed and that nobody took is
    /// made live again by its old holder's `renew`. A worker that must not carry on after its
    /// claim lapsed asks [`holds`](Self::holds) first, in the transaction that does the work.
    ///
    /// # Errors
    ///
    /// `Usage` as for [`claim`](Self::claim).
    pub fn renew(
        &self,
        tx: &mut RecordTx<'_>,
        holder: &str,
        keys: &[&[Value]],
        ttl: Duration,
    ) -> Result<u64> {
        Self::check_request(holder, ttl)?;
        if keys.is_empty() {
            return Ok(0);
        }
        let filter = self.keyed(keys)?.and(self.held_by(holder));
        self.update(tx, &filter, &[(self.until.as_str(), self.expiry(ttl))], &[])
    }

    /// Frees each of `keys` that `holder` holds: its holder and end empty, then the
    /// [`on_release`](Self::on_release) columns; answers how many rows it freed.
    ///
    /// # Errors
    ///
    /// `Usage` as for [`claim`](Self::claim).
    pub fn release(&self, tx: &mut RecordTx<'_>, holder: &str, keys: &[&[Value]]) -> Result<u64> {
        if holder.trim().is_empty() {
            return Err(Error::usage("a release needs a holder that is not empty"));
        }
        if keys.is_empty() {
            return Ok(0);
        }
        let filter = self.keyed(keys)?.and(self.held_by(holder));
        self.update(
            tx,
            &filter,
            &[
                (self.holder.as_str(), Expr::null()),
                (self.until.as_str(), Expr::null()),
            ],
            &self.on_release,
        )
    }

    /// Whether the row `key` is held by `holder` and its end is not before the transaction's
    /// instant: live, on the database's clock. It works in a read transaction.
    ///
    /// # Errors
    ///
    /// `Usage` for a key of another length than the table's.
    pub fn holds(&self, tx: &mut RecordTx<'_>, holder: &str, key: &[Value]) -> Result<bool> {
        let filter = self
            .keyed(&[key])?
            .and(self.held_by(holder))
            .and(self.live_filter());
        Ok(tx.count(&self.table, &filter)? > 0)
    }

    /// How many live claims `filter` answers (all with [`Filter::all`]): what a cap counts,
    /// for a caller that keeps a count of its own (seats per account). It works in a read
    /// transaction.
    ///
    /// # Errors
    ///
    /// `Usage` for a filter the table cannot answer.
    pub fn live(&self, tx: &mut RecordTx<'_>, filter: &Filter) -> Result<u64> {
        tx.count(&self.table, &self.live_filter().and(filter.clone()))
    }

    /// Gives the row `key` to `holder` until `ttl` from the transaction's instant, when it is
    /// still held by `seen_holder` until exactly `seen_until` and that end is before the
    /// transaction's instant: a claim another holder lapsed, which the caller read and must
    /// name, so a claim renewed or taken by someone else since is left alone. Sets the
    /// [`on_take_over`](Self::on_take_over) columns too; answers whether it took the row.
    ///
    /// # Errors
    ///
    /// `Usage` as for [`claim`](Self::claim).
    pub fn take_over(
        &self,
        tx: &mut RecordTx<'_>,
        holder: &str,
        key: &[Value],
        seen_holder: &str,
        seen_until: impl Into<Value>,
        ttl: Duration,
    ) -> Result<bool> {
        Self::check_request(holder, ttl)?;
        let filter = self
            .keyed(&[key])?
            .and(self.held_by(seen_holder))
            .and(Filter::eq(&self.until, seen_until))
            .and(Expr::column(&self.until).lt(Expr::now()));
        let taken = self.update(
            tx,
            &filter,
            &[
                (self.holder.as_str(), Expr::value(holder)),
                (self.until.as_str(), self.expiry(ttl)),
            ],
            &self.on_take_over,
        )?;
        Ok(taken == 1)
    }

    /// Sets `set` on the row `key` only while `holder` still holds it live (its end not before
    /// the transaction's instant), in the one statement that checks the holder: a claimant files
    /// its result with no write after a lapse. With `release` the same statement also empties the
    /// holder and the end and sets the [`on_release`](Self::on_release) columns. Answers whether
    /// the row was held and written.
    ///
    /// Without `release`, a finished row keeps its holder and so stays a live claim, counted by every
    /// [`Cap`] whatever its state, until its end passes. Pass `release`, or give a total cap an
    /// [`except`](Cap::except) that answers the finished rows.
    ///
    /// # Errors
    ///
    /// `Usage` for a column of `set` that is a key column, the holder or the end, or named twice,
    /// for a key of another length than the table's and in a read transaction.
    pub fn update_held(
        &self,
        tx: &mut RecordTx<'_>,
        holder: &str,
        key: &[Value],
        set: &[(&str, Expr)],
        release: bool,
    ) -> Result<bool> {
        if holder.trim().is_empty() {
            return Err(Error::usage("an update needs a holder that is not empty"));
        }
        let filter = self
            .keyed(&[key])?
            .and(self.held_by(holder))
            .and(self.live_filter());
        let mut all: Vec<(&str, Expr)> = set.to_vec();
        let mut also: &[(String, Expr)] = &[];
        if release {
            all.push((self.holder.as_str(), Expr::null()));
            all.push((self.until.as_str(), Expr::null()));
            also = &self.on_release;
        }
        Ok(self.update(tx, &filter, &all, also)? == 1)
    }

    /// Frees the row `key`, as [`release`](Self::release) does and without its holder, when it is
    /// still held by `seen_holder` until exactly `seen_until` and that end is before the
    /// transaction's instant: a lapsed claim the caller read and now recovers (puts back in the
    /// queue), which a holder that renewed in between keeps. Sets the
    /// [`on_release`](Self::on_release) columns; answers whether it freed the row.
    ///
    /// # Errors
    ///
    /// `Usage` for a key of another length than the table's and a read transaction.
    pub fn release_lapsed(
        &self,
        tx: &mut RecordTx<'_>,
        key: &[Value],
        seen_holder: &str,
        seen_until: impl Into<Value>,
    ) -> Result<bool> {
        let filter = self
            .keyed(&[key])?
            .and(self.held_by(seen_holder))
            .and(Filter::eq(&self.until, seen_until))
            .and(Expr::column(&self.until).lt(Expr::now()));
        let freed = self.update(
            tx,
            &filter,
            &[
                (self.holder.as_str(), Expr::null()),
                (self.until.as_str(), Expr::null()),
            ],
            &self.on_release,
        )?;
        Ok(freed == 1)
    }
}
