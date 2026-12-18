// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Events between connections to one database: `LISTEN` and `NOTIFY` on PostgreSQL.

use core::time::Duration;
use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError};

use crate::error::{Error, ErrorKind, Result};
use crate::schema::is_identifier;

/// A notification must be shorter than this many bytes: PostgreSQL's own limit.
pub(crate) const PAYLOAD_LIMIT: usize = 8000;

/// A channel name is cut at this many bytes by PostgreSQL, so a longer one would name another
/// channel than it was written for.
const CHANNEL_LIMIT: usize = 63;

/// A notification sent with [`Transaction::notify`](crate::Transaction::notify).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Notification {
    /// The channel it was sent on.
    pub channel: String,
    /// The text sent with it.
    pub payload: String,
    /// The process id of the sending connection's server process.
    pub process_id: i32,
}

/// What a [`Listener`] reports.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Event {
    /// A notification on a channel listened to.
    Notification(Notification),
    /// The connection was lost and made again, and `LISTEN` issued again. Whatever was sent
    /// meanwhile is lost: read the state again before relying on the next notification.
    Reconnected,
}

/// A connection of its own that listens on channels, which events are read from.
///
/// It is made by [`Database::listen`](crate::Database::listen) and is `Send`, so it may be held
/// across an `.await` and used on any thread. Dropping it ends its connection. Events queue
/// without limit until they are read.
#[must_use]
pub struct Listener {
    events: Receiver<Event>,
    #[cfg(feature = "postgres")]
    task: tokio::task::AbortHandle,
}

impl core::fmt::Debug for Listener {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.debug_struct("Listener").finish_non_exhaustive()
    }
}

impl Listener {
    #[cfg(feature = "postgres")]
    pub(crate) fn new(events: Receiver<Event>, task: tokio::task::AbortHandle) -> Self {
        Self { events, task }
    }

    /// The next event, waiting up to `timeout` for one: `None` when none came.
    ///
    /// # Errors
    ///
    /// `ConnectionLost` when the listener can no longer receive: its database was dropped.
    pub fn recv(&self, timeout: Duration) -> Result<Option<Event>> {
        match self.events.recv_timeout(timeout) {
            Ok(event) => Ok(Some(event)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => Err(ended()),
        }
    }

    /// The next event if one is waiting, without waiting.
    ///
    /// # Errors
    ///
    /// As [`recv`](Self::recv).
    pub fn try_recv(&self) -> Result<Option<Event>> {
        match self.events.try_recv() {
            Ok(event) => Ok(Some(event)),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => Err(ended()),
        }
    }
}

#[cfg(feature = "postgres")]
impl Drop for Listener {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn ended() -> Error {
    Error::new(
        ErrorKind::ConnectionLost,
        "the listener ended: its database was dropped",
    )
}

/// The refusal SQLite gives.
pub(crate) fn unsupported() -> Error {
    Error::unsupported(
        "SQLite has no LISTEN or NOTIFY: one process holds a SQLite database, so its events stay \
         in that process",
    )
}

/// Refuses a channel PostgreSQL would read as another name.
pub(crate) fn check_channel(channel: &str) -> Result<()> {
    if !is_identifier(channel) || channel.len() > CHANNEL_LIMIT {
        return Err(Error::usage(format!(
            "a channel is an identifier of at most {CHANNEL_LIMIT} bytes: letters, digits and `_`"
        )));
    }
    Ok(())
}
