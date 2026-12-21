// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Reading a PostgreSQL location, and a client whose connection runs on a runtime of its own.

use alloc::collections::BTreeSet;
use alloc::sync::Arc;
use core::time::Duration;
use std::thread::JoinHandle;

use rustls::ClientConfig;
use tokio_postgres::config::SslMode;

use super::block_on::block_on;
use super::tls::{self, Roots, RustlsConnect};
use crate::error::{Error, ErrorKind, Result};
use crate::location::{Location, TlsMode, parameters};
use crate::schema::is_identifier;
use crate::settings::{Settings, whole_seconds};

/// A `postgres://` location, read.
pub(crate) struct Parsed {
    pub(crate) config: tokio_postgres::Config,
    pub(crate) tls: TlsMode,
    pub(crate) root_cert: Option<String>,
    /// The location's own `options`: server settings the settings leave as given.
    pub(crate) options: String,
}

/// Reads a location, applying `settings` where the location sets nothing itself.
pub(crate) fn parse(location: &Location, settings: &Settings) -> Result<Parsed> {
    let tls = location.tls_mode();
    let (base, pairs) = parameters(location.as_str())?;
    let mut root_cert = None;
    let mut given = BTreeSet::new();
    let mut kept = Vec::new();
    for parameter in pairs {
        match parameter.key.as_str() {
            "sslrootcert" => root_cert = Some(parameter.value),
            "sslmode" => {}
            _ => {
                given.insert(parameter.key);
                kept.push(parameter.written);
            }
        }
    }
    let rebuilt = if kept.is_empty() {
        base.to_owned()
    } else {
        format!("{base}?{}", kept.join("&"))
    };
    let mut config: tokio_postgres::Config = rebuilt.parse().map_err(|reason| {
        Error::invalid_location(format!("invalid PostgreSQL location: {reason}"))
    })?;
    config.ssl_mode(match tls {
        TlsMode::Disable => SslMode::Disable,
        _ => SslMode::Require,
    });
    if config.get_password().is_none()
        && let Some(password) = &settings.password
    {
        config.password(password.expose());
    }
    if !given.contains("connect_timeout") {
        config.connect_timeout(settings.connect_timeout);
    }
    if !given.contains("keepalives_idle") {
        config.keepalives_idle(whole_seconds(settings.keepalives_idle));
    }
    // With no interval, Windows sends probes 0 ms apart and resets a connection idle past
    // `keepalives_idle` unless the server's answer has already arrived.
    if !given.contains("keepalives_interval") {
        config.keepalives_interval(whole_seconds(settings.keepalives_interval));
    }
    if !given.contains("tcp_user_timeout") {
        config.tcp_user_timeout(settings.tcp_user_timeout);
    }
    let options = config.get_options().unwrap_or_default().to_owned();
    Ok(Parsed {
        config,
        tls,
        root_cert,
        options,
    })
}

/// The `SET` statements a new connection runs: the server-side timeouts and the settings the
/// location's own `options` do not set.
pub(crate) fn session_sql(parsed: &Parsed, settings: &Settings) -> Result<String> {
    let mut sql = String::new();
    // PostgreSQL reads 0 as no timeout at all, so a sub-millisecond one is sent as 1 ms.
    for (name, value) in [
        ("statement_timeout", settings.statement_timeout),
        ("lock_timeout", settings.lock_timeout),
        (
            "idle_in_transaction_session_timeout",
            settings.idle_in_transaction_timeout,
        ),
    ] {
        if !parsed.options.contains(name) {
            sql.push_str(&format!("SET {name} = {}; ", value.as_millis().max(1)));
        }
    }
    if settings.read_only && !parsed.options.contains("default_transaction_read_only") {
        sql.push_str("SET default_transaction_read_only = on; ");
    }
    for (name, value) in &settings.session_settings {
        if !is_setting_name(name) {
            return Err(Error::usage(format!(
                "a session setting's name must be an identifier: {name:?}"
            )));
        }
        if !parsed.options.contains(name.as_str()) {
            sql.push_str(&format!("SET {name} = '{}'; ", value.replace('\'', "''")));
        }
    }
    Ok(sql)
}

/// `name` or `extension.name`, each part an identifier.
fn is_setting_name(name: &str) -> bool {
    !name.is_empty() && name.split('.').all(is_identifier)
}

/// How to make a connection: where, with what TLS, and what to run first.
pub(crate) struct Link {
    pub(super) config: tokio_postgres::Config,
    pub(super) tls: Option<Arc<ClientConfig>>,
    pub(super) session: String,
    pub(super) runtime: tokio::runtime::Handle,
}

impl Link {
    pub(crate) fn new(
        parsed: Parsed,
        session: String,
        roots: &Roots,
        client_config: Option<&Arc<ClientConfig>>,
        runtime: tokio::runtime::Handle,
    ) -> Result<Self> {
        let tls = tls::config(
            parsed.tls,
            parsed.root_cert.as_deref(),
            roots,
            client_config,
        )?;
        Ok(Self {
            config: parsed.config,
            tls,
            session,
            runtime,
        })
    }

    /// A new client, with its session settings applied.
    pub(crate) fn connect(&self) -> Result<tokio_postgres::Client> {
        let config = self.config.clone();
        let task = match &self.tls {
            None => self.runtime.spawn(connect(config, tokio_postgres::NoTls)),
            Some(tls) => self
                .runtime
                .spawn(connect(config, RustlsConnect(tls.clone()))),
        };
        let client = block_on(task).map_err(|reason| {
            Error::new(ErrorKind::Other, format!("the connection task: {reason}"))
        })??;
        if !self.session.is_empty() {
            block_on(client.batch_execute(&self.session)).map_err(super::error)?;
        }
        Ok(client)
    }
}

async fn connect<T>(config: tokio_postgres::Config, tls: T) -> Result<tokio_postgres::Client>
where
    T: tokio_postgres::tls::MakeTlsConnect<tokio_postgres::Socket> + Send + 'static,
    T::Stream: Send + 'static,
{
    let (client, connection) = config.connect(tls).await.map_err(connect_error)?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    Ok(client)
}

/// A failed connection, as [`super::error`] reports it. A server that cannot be reached for now
/// (an unresolvable or unroutable name, a refused or dropped connection, a server still
/// starting or full) is `Unreachable`, so a caller can try again. A refusal retrying cannot fix
/// (a bad password, a failed certificate check, malformed settings) keeps the kind
/// [`super::error`] gives it.
pub(super) fn connect_error(failure: tokio_postgres::Error) -> Error {
    use tokio_postgres::error::SqlState;
    let transient = match failure.code() {
        Some(code) => [
            SqlState::CANNOT_CONNECT_NOW,
            SqlState::TOO_MANY_CONNECTIONS,
            SqlState::ADMIN_SHUTDOWN,
            SqlState::CRASH_SHUTDOWN,
        ]
        .contains(code),
        None => failed_in_the_network(&failure),
    };
    let failure = super::error(failure);
    if transient {
        Error::new(ErrorKind::Unreachable, failure.to_string())
    } else {
        failure
    }
}

/// Whether `failure` came from the network and not from TLS: an I/O error in its causes, none of
/// them a certificate or protocol refusal.
fn failed_in_the_network(failure: &tokio_postgres::Error) -> bool {
    let mut network = false;
    let mut source = core::error::Error::source(failure);
    while let Some(cause) = source {
        if cause.is::<rustls::Error>() {
            return false;
        }
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            // An I/O error's own `source` skips the error it wraps.
            if io
                .get_ref()
                .is_some_and(|inner| inner.is::<rustls::Error>())
            {
                return false;
            }
            network = true;
        }
        source = cause.source();
    }
    network
}

/// A Tokio runtime on a thread of its own, which drives every connection of a database. Dropping
/// it stops the runtime and joins the thread, waiting at most a second for what is still
/// running on it.
pub(crate) struct Runtime {
    handle: tokio::runtime::Handle,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl core::fmt::Debug for Runtime {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter.debug_struct("Runtime").finish_non_exhaustive()
    }
}

impl Runtime {
    pub(crate) fn start() -> Result<Self> {
        let io = |reason: std::io::Error| {
            Error::with_source(
                ErrorKind::Other,
                format!("starting the runtime: {reason}"),
                reason,
            )
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(io)?;
        let handle = runtime.handle().clone();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let thread = std::thread::Builder::new()
            .name("coqui-db-postgres".to_owned())
            .spawn(move || {
                runtime.block_on(async {
                    let _ = stopped.await;
                });
                runtime.shutdown_timeout(Duration::from_secs(1));
            })
            .map_err(io)?;
        Ok(Self {
            handle,
            stop: Some(stop),
            thread: Some(thread),
        })
    }

    pub(crate) fn handle(&self) -> tokio::runtime::Handle {
        self.handle.clone()
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str, settings: &Settings) -> Parsed {
        parse(&Location::parse(text).unwrap(), settings).unwrap()
    }

    #[test]
    fn keepalives_probe_at_an_interval_unless_the_location_gives_one() {
        let settings = Settings::default();
        let interval = |text: &str| read(text, &settings).config.get_keepalives_interval();
        assert_eq!(interval("postgres://db/app"), Some(Duration::from_secs(1)));
        assert_eq!(
            interval("postgres://db/app?keepalives_idle=30"),
            Some(Duration::from_secs(1)),
            "a location's own idle still gets an interval"
        );
        assert_eq!(
            interval("postgres://db/app?keepalives_interval=7"),
            Some(Duration::from_secs(7))
        );
    }

    #[test]
    fn keepalives_are_whole_seconds_whatever_the_settings() {
        let settings = Settings {
            keepalives_idle: Duration::from_millis(1500),
            keepalives_interval: Duration::from_millis(10),
            ..Settings::default()
        };
        let parsed = read("postgres://db/app", &settings);
        assert_eq!(parsed.config.get_keepalives_idle(), Duration::from_secs(2));
        assert_eq!(
            parsed.config.get_keepalives_interval(),
            Some(Duration::from_secs(1))
        );
    }

    #[test]
    fn each_timeout_is_the_settings_unless_the_location_gives_its_own() {
        let settings = Settings {
            connect_timeout: Duration::from_secs(3),
            tcp_user_timeout: Duration::from_secs(4),
            ..Settings::default()
        };
        let own = read("postgres://db/app", &settings).config;
        assert_eq!(own.get_connect_timeout(), Some(&Duration::from_secs(3)));
        assert_eq!(own.get_tcp_user_timeout(), Some(&Duration::from_secs(4)));
        let given = read(
            "postgres://db/app?connect_timeout=9&tcp_user_timeout=8000",
            &settings,
        )
        .config;
        assert_eq!(given.get_connect_timeout(), Some(&Duration::from_secs(9)));
        assert_ne!(given.get_tcp_user_timeout(), Some(&Duration::from_secs(4)));
    }

    #[test]
    fn a_session_setting_the_locations_options_set_is_not_sent_again() {
        let mut settings = Settings::default();
        settings
            .session_settings
            .insert("application_name".to_owned(), "mine".to_owned());
        let parsed = read(
            "postgres://db/app?options=-c%20application_name%3Dtheirs%20-c%20lock_timeout%3D5",
            &settings,
        );
        let sql = session_sql(&parsed, &settings).unwrap();
        assert!(sql.contains("statement_timeout") && sql.contains("idle_in_transaction"));
        assert!(
            !sql.contains("application_name") && !sql.contains("lock_timeout"),
            "{sql}"
        );
    }
}
