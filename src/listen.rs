// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Events between connections to one database: `LISTEN` and `NOTIFY` on PostgreSQL.

#![cfg_attr(
    not(feature = "postgres"),
    allow(
        dead_code,
        reason = "the queue is fed by the PostgreSQL connection task"
    )
)]

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::time::Duration;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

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
    /// The events were not read as fast as they came, and the queue (`listen_queue` events)
    /// filled: the events queued, and the one that found it full, were dropped. Read the state
    /// again before relying on the next notification. The events after this one are in order.
    Lagged,
}

/// The queue between the task that reads a connection and the [`Listener`] that hands events
/// out: at most `capacity` events wait, and a full queue is replaced by one `Lagged`.
struct Queue {
    state: Mutex<State>,
    arrived: Condvar,
    capacity: usize,
}

struct State {
    events: VecDeque<Event>,
    /// The sending side is gone: no event will come but those queued.
    closed: bool,
    /// The receiving side is gone: nobody reads what is sent.
    abandoned: bool,
}

impl Queue {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The sending end: held by the task that reads the connection. Dropping it ends the stream.
pub(crate) struct Sender(Arc<Queue>);

/// The receiving end, held by the [`Listener`].
pub(crate) struct Receiver(Arc<Queue>);

/// A queue of at most `capacity` events (at least one).
pub(crate) fn queue(capacity: usize) -> (Sender, Receiver) {
    let shared = Arc::new(Queue {
        state: Mutex::new(State {
            events: VecDeque::new(),
            closed: false,
            abandoned: false,
        }),
        arrived: Condvar::new(),
        capacity: capacity.max(1),
    });
    (Sender(shared.clone()), Receiver(shared))
}

impl Sender {
    /// Queues `event`; when the queue is full, drops what it holds and the event, and queues one
    /// `Lagged`. Returns false when the listener is gone.
    pub(crate) fn send(&self, event: Event) -> bool {
        let mut state = self.0.lock();
        if state.abandoned {
            return false;
        }
        if state.events.len() >= self.0.capacity {
            state.events.clear();
            state.events.push_back(Event::Lagged);
        } else {
            state.events.push_back(event);
        }
        drop(state);
        self.0.arrived.notify_one();
        true
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.0.lock().closed = true;
        self.0.arrived.notify_all();
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.abandoned = true;
        state.events.clear();
    }
}

impl Receiver {
    /// The next event, waiting up to `timeout`; `Err` when none is queued and none will come.
    fn recv(&self, timeout: Duration) -> core::result::Result<Option<Event>, ()> {
        let deadline = Instant::now().checked_add(timeout);
        let mut state = self.0.lock();
        loop {
            if let Some(event) = state.events.pop_front() {
                return Ok(Some(event));
            }
            if state.closed {
                return Err(());
            }
            state = match deadline {
                None => self
                    .0
                    .arrived
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner),
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Ok(None);
                    }
                    self.0
                        .arrived
                        .wait_timeout(state, left)
                        .unwrap_or_else(PoisonError::into_inner)
                        .0
                }
            };
        }
    }
}

/// A connection of its own that listens on channels, which events are read from.
///
/// It is made by [`Database::listen`](crate::Database::listen) and is `Send`, so it may be held
/// across an `.await` and used on any thread. Dropping it ends its connection.
///
/// At most `listen_queue` events (a setting) wait to be read. When more come, the queued events
/// are dropped and one [`Event::Lagged`] takes their place: the reader reads its state again, as
/// it does after [`Event::Reconnected`].
#[must_use]
pub struct Listener {
    events: Receiver,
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
    pub(crate) fn new(events: Receiver, task: tokio::task::AbortHandle) -> Self {
        Self { events, task }
    }

    /// The next event, waiting up to `timeout` for one: `None` when none came. It blocks the
    /// thread while it waits: from async code, call it on a blocking thread (such as tokio's
    /// `spawn_blocking`).
    ///
    /// # Errors
    ///
    /// `ConnectionLost` when the listener can no longer receive: its database was dropped.
    pub fn recv(&self, timeout: Duration) -> Result<Option<Event>> {
        self.events.recv(timeout).map_err(|()| ended())
    }

    /// The next event if one is waiting, without waiting.
    ///
    /// # Errors
    ///
    /// As [`recv`](Self::recv).
    pub fn try_recv(&self) -> Result<Option<Event>> {
        self.recv(Duration::ZERO)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn notification(payload: &str) -> Event {
        Event::Notification(Notification {
            channel: "c".to_owned(),
            payload: payload.to_owned(),
            process_id: 1,
        })
    }

    fn drain(receiver: &Receiver) -> Vec<Event> {
        let mut events = Vec::new();
        while let Some(event) = receiver.recv(Duration::ZERO).unwrap() {
            events.push(event);
        }
        events
    }

    #[test]
    fn events_within_the_capacity_are_kept_in_order() {
        let (sender, receiver) = queue(3);
        for payload in ["1", "2", "3"] {
            assert!(sender.send(notification(payload)));
        }
        assert_eq!(
            drain(&receiver),
            [notification("1"), notification("2"), notification("3")]
        );
    }

    #[test]
    fn an_event_past_the_capacity_replaces_the_queue_with_one_lagged() {
        let (sender, receiver) = queue(3);
        for payload in ["1", "2", "3", "4"] {
            assert!(sender.send(notification(payload)));
        }
        assert_eq!(drain(&receiver), [Event::Lagged]);
        // Later events queue behind nothing, in order; overflowing again is one more Lagged.
        for payload in ["5", "6"] {
            sender.send(notification(payload));
        }
        assert_eq!(drain(&receiver), [notification("5"), notification("6")]);
        for payload in ["7", "8", "9", "10"] {
            sender.send(notification(payload));
        }
        assert_eq!(drain(&receiver), [Event::Lagged]);
    }

    #[test]
    fn a_queue_of_nothing_holds_one_event() {
        let (sender, receiver) = queue(0);
        sender.send(notification("1"));
        assert_eq!(drain(&receiver), [notification("1")]);
    }

    #[test]
    fn a_closed_queue_gives_what_it_holds_and_then_ends() {
        let (sender, receiver) = queue(3);
        sender.send(Event::Reconnected);
        drop(sender);
        assert_eq!(receiver.recv(Duration::ZERO), Ok(Some(Event::Reconnected)));
        assert_eq!(receiver.recv(Duration::from_secs(5)), Err(()));
    }

    #[test]
    fn a_waiting_reader_wakes_when_an_event_comes() {
        let (sender, receiver) = queue(3);
        let started = Instant::now();
        let sending = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            sender.send(notification("late"));
            sender
        });
        assert_eq!(
            receiver.recv(Duration::from_secs(30)),
            Ok(Some(notification("late")))
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        let _sender = sending.join().unwrap();
        assert_eq!(receiver.recv(Duration::from_millis(50)), Ok(None));
    }

    #[test]
    fn sending_to_a_dropped_listener_says_so() {
        let (sender, receiver) = queue(3);
        drop(receiver);
        assert!(!sender.send(Event::Reconnected));
    }
}
