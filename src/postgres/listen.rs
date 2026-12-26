// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A connection of its own that listens, and is made again when it is lost.

use core::future::poll_fn;
use core::time::Duration;
use std::sync::mpsc::{Sender, channel};

use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
use tokio_postgres::tls::MakeTlsConnect;
use tokio_postgres::{AsyncMessage, Socket};

use super::connection::{Link, connect_error};
use super::tls::RustlsConnect;
use crate::error::{Error, ErrorKind, Result};
use crate::listen::{Event, Listener, Notification, Sender as Events, queue};

/// Ends the task that drives a connection when it is dropped, so a connection lost and one
/// replaced never leave a driver running.
struct Driver(tokio::task::AbortHandle);

impl Drop for Driver {
    fn drop(&mut self) {
        self.0.abort();
    }
}

type Incoming =
    UnboundedReceiver<core::result::Result<tokio_postgres::Notification, tokio_postgres::Error>>;

impl Link {
    /// Starts a listener on `channels` on the runtime, and returns once its first `LISTEN` has
    /// been answered. A later loss is retried every `retry`, with no end, and at most `queued`
    /// events wait to be read.
    pub(crate) fn listen(
        &self,
        channels: &[&str],
        retry: Duration,
        queued: usize,
    ) -> Result<Listener> {
        let (events, receiver) = queue(queued);
        let (ready, answered) = channel();
        let sql = listen_sql(&self.session_statements(), channels);
        let config = self.config.clone();
        let task = match &self.tls {
            None => self.runtime.spawn(run(
                config,
                tokio_postgres::NoTls,
                sql,
                retry,
                events,
                ready,
            )),
            Some(tls) => self.runtime.spawn(run(
                config,
                RustlsConnect(tls.clone()),
                sql,
                retry,
                events,
                ready,
            )),
        };
        match answered.recv() {
            Ok(Ok(())) => Ok(Listener::new(receiver, task.abort_handle())),
            Ok(Err(failure)) => Err(failure),
            Err(_) => Err(Error::new(
                ErrorKind::Other,
                "the listening task ended before its connection was ready",
            )),
        }
    }
}

/// The session's own settings, then a `LISTEN` for each channel, quoted so its case is kept.
fn listen_sql(session: &str, channels: &[&str]) -> String {
    let mut sql = session.to_owned();
    for channel in channels {
        sql.push_str(&format!("LISTEN \"{channel}\"; "));
    }
    sql
}

/// Listens, and listens again after each loss, until the listener is dropped.
async fn run<T>(
    config: tokio_postgres::Config,
    tls: T,
    sql: String,
    retry: Duration,
    events: Events,
    ready: Sender<Result<()>>,
) where
    T: MakeTlsConnect<Socket> + Clone + Send + 'static,
    T::Stream: Send + 'static,
{
    let mut first = Some(ready);
    loop {
        match session(&config, tls.clone(), &sql).await {
            Ok((_client, mut incoming, _driver)) => {
                match first.take() {
                    Some(ready) => {
                        let _ = ready.send(Ok(()));
                    }
                    // Sent before any notification of the new connection is passed on.
                    None if !events.send(Event::Reconnected) => return,
                    None => {}
                }
                while let Some(Ok(notification)) = incoming.recv().await {
                    let event = Event::Notification(Notification {
                        channel: notification.channel().to_owned(),
                        payload: notification.payload().to_owned(),
                        process_id: notification.process_id(),
                    });
                    if !events.send(event) {
                        return;
                    }
                }
                tracing::debug!("a listening connection was lost");
            }
            Err(failure) => match first.take() {
                Some(ready) => {
                    let _ = ready.send(Err(failure));
                    return;
                }
                None => tracing::debug!(%failure, "a listening connection could not be made again"),
            },
        }
        tokio::time::sleep(retry).await;
    }
}

/// One connection with `sql` run on it, and its notifications as they come. It ends (the
/// receiver answers `None` or an error) when the connection does.
async fn session<T>(
    config: &tokio_postgres::Config,
    tls: T,
    sql: &str,
) -> Result<(tokio_postgres::Client, Incoming, Driver)>
where
    T: MakeTlsConnect<Socket> + Send + 'static,
    T::Stream: Send + 'static,
{
    let (client, mut connection) = config.connect(tls).await.map_err(connect_error)?;
    let (sender, incoming) = unbounded_channel();
    let driver = tokio::spawn(async move {
        loop {
            match poll_fn(|context| connection.poll_message(context)).await {
                Some(Ok(AsyncMessage::Notification(notification))) => {
                    if sender.send(Ok(notification)).is_err() {
                        return;
                    }
                }
                Some(Ok(_)) => {}
                Some(Err(failure)) => {
                    let _ = sender.send(Err(failure));
                    return;
                }
                None => return,
            }
        }
    });
    let driver = Driver(driver.abort_handle());
    client.batch_execute(sql).await.map_err(super::error)?;
    Ok((client, incoming, driver))
}
