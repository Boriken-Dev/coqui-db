// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A pool of connections, made as callers need them and handed out one at a time.

use core::ops::{Deref, DerefMut};
use core::time::Duration;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use crate::error::{Error, ErrorKind, Result};

/// At most `size` connections, each in use by one caller or idle.
#[derive(Debug)]
pub(crate) struct Pool<C> {
    state: Mutex<State<C>>,
    returned: Condvar,
    size: usize,
    timeout: Option<Duration>,
}

#[derive(Debug)]
struct State<C> {
    idle: Vec<C>,
    /// Connections made and not dropped: idle, in use or being made.
    made: usize,
}

/// A connection taken from a pool; it goes back when this is dropped.
#[derive(Debug)]
pub(crate) struct Checkout<'a, C> {
    pool: &'a Pool<C>,
    connection: Option<C>,
}

impl<C> Pool<C> {
    /// A pool of up to `size` connections holding `first`, which counts as one.
    pub(crate) fn new(size: usize, timeout: Option<Duration>, first: C) -> Self {
        Self {
            state: Mutex::new(State {
                idle: vec![first],
                made: 1,
            }),
            returned: Condvar::new(),
            size,
            timeout,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State<C>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// An idle connection, else a new one from `make` while the pool is below its size, else
    /// the next one a caller returns.
    ///
    /// # Errors
    ///
    /// `TimedOut` when no connection is free within the pool's checkout timeout; `make`'s own
    /// error.
    pub(crate) fn checkout(&self, make: impl FnOnce() -> Result<C>) -> Result<Checkout<'_, C>> {
        let deadline = self.timeout.map(|timeout| Instant::now() + timeout);
        let mut state = self.lock();
        loop {
            if let Some(connection) = state.idle.pop() {
                return Ok(self.checked_out(connection));
            }
            if state.made < self.size {
                state.made += 1;
                drop(state);
                return match make() {
                    Ok(connection) => Ok(self.checked_out(connection)),
                    Err(failure) => {
                        self.lock().made -= 1;
                        self.returned.notify_one();
                        Err(failure)
                    }
                };
            }
            state = match deadline {
                None => self
                    .returned
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner),
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(Error::new(
                            ErrorKind::TimedOut,
                            "no database connection was free in time",
                        ));
                    }
                    self.returned
                        .wait_timeout(state, left)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
            };
        }
    }

    fn checked_out(&self, connection: C) -> Checkout<'_, C> {
        Checkout {
            pool: self,
            connection: Some(connection),
        }
    }
}

impl<C> Deref for Checkout<'_, C> {
    type Target = C;

    fn deref(&self) -> &C {
        self.connection.as_ref().expect("held until dropped")
    }
}

impl<C> DerefMut for Checkout<'_, C> {
    fn deref_mut(&mut self) -> &mut C {
        self.connection.as_mut().expect("held until dropped")
    }
}

impl<C> Drop for Checkout<'_, C> {
    fn drop(&mut self) {
        if let Some(connection) = self.connection.take() {
            self.pool.lock().idle.push(connection);
            self.pool.returned.notify_one();
        }
    }
}
