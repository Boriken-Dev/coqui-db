//! Settings: their defaults, what departs from them, and who wins when a location and the
//! builder both say.

#![cfg(any(feature = "sqlite", feature = "postgres"))]

mod support;

use std::time::Duration;

use coqui_sql::{Database, Location, Settings};

fn location(text: &str) -> Location {
    Location::parse(text).expect("a location")
}

#[test]
fn the_defaults_are_the_ones_a_registry_ran_on_and_report_no_difference() {
    let settings = Settings::default();
    assert_eq!(settings.statement_timeout, Duration::from_secs(15));
    assert_eq!(settings.lock_timeout, Duration::from_secs(15));
    assert_eq!(
        settings.idle_in_transaction_timeout,
        Duration::from_secs(15)
    );
    assert_eq!(settings.tcp_user_timeout, Duration::from_secs(15));
    assert_eq!(settings.connect_timeout, Duration::from_secs(10));
    assert_eq!(settings.keepalives_idle, Duration::from_secs(10));
    assert_eq!(settings.keepalives_interval, Duration::from_secs(1));
    assert_eq!(settings.busy_timeout, Duration::from_secs(30));
    assert_eq!(settings.pool_size, 1);
    assert_eq!(settings.checkout_timeout, None);
    assert!(settings.password.is_none());
    assert!(settings.non_defaults().is_empty());
    assert!(
        Database::builder(location("postgres://u@db/app"))
            .non_defaults()
            .is_empty()
    );
}

#[test]
fn a_changed_timeout_is_reported_as_data_with_its_default() {
    let builder = Database::builder(location("postgres://u@db/app"))
        .statement_timeout(Duration::from_millis(500));
    let found = builder.non_defaults();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].setting, "statement_timeout");
    assert_eq!(found[0].value.to_string(), "Duration(500ms)");
    assert_eq!(found[0].default.to_string(), "Duration(15s)");
}

#[test]
fn an_sslmode_that_encrypts_less_than_the_default_is_reported() {
    for (mode, shown) in [("require", "require"), ("disable", "disable")] {
        let builder = Database::builder(location(&format!("postgres://u@db/app?sslmode={mode}")));
        let found = builder.non_defaults();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].setting, "sslmode");
        assert_eq!(found[0].value.to_string(), format!("String({shown})"));
        assert_eq!(found[0].default.to_string(), "String(verify-full)");
    }
    assert!(
        Database::builder(location("postgres://u@db/app?sslmode=verify-full"))
            .non_defaults()
            .is_empty()
    );
    assert!(
        Database::builder(location("sqlite:/tmp/a.db"))
            .non_defaults()
            .is_empty(),
        "SQLite has no TLS to report"
    );
}

#[test]
fn a_password_in_the_settings_is_hidden_from_debug_and_from_non_defaults() {
    let builder = Database::builder(location("postgres://u@db/app")).password("hunter2");
    let found = builder.non_defaults();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].setting, "password");
    let shown = format!("{found:?} {builder:?}");
    assert!(!shown.contains("hunter2"), "{shown}");
}

#[test]
fn settings_given_at_once_equal_the_same_setters_one_by_one() {
    let mut settings = Settings::default();
    settings.lock_timeout = Duration::from_secs(3);
    settings.pool_size = 4;
    let at_once = Database::builder(location("postgres://u@db/app")).settings(settings);
    let one_by_one = Database::builder(location("postgres://u@db/app"))
        .lock_timeout(Duration::from_secs(3))
        .pool_size(4);
    assert_eq!(at_once.non_defaults(), one_by_one.non_defaults());
    assert_eq!(at_once.non_defaults().len(), 2);
}

#[test]
fn a_pool_of_no_connections_is_refused_at_open() {
    let fixture = support::sqlite();
    let failure = Database::builder(fixture.location.clone())
        .pool_size(0)
        .open()
        .unwrap_err();
    assert_eq!(failure.kind(), coqui_sql::ErrorKind::Usage);
}

#[cfg(feature = "sqlite")]
#[test]
fn the_busy_timeout_reaches_a_sqlite_connection() {
    let fixture = support::sqlite();
    let database = Database::builder(fixture.location.clone())
        .busy_timeout(Duration::from_millis(1234))
        .open()
        .unwrap();
    let milliseconds = database
        .read(|tx| tx.query_opt("PRAGMA busy_timeout", &[]))
        .unwrap()
        .unwrap()
        .int(0)
        .unwrap();
    assert_eq!(milliseconds, 1234);
}

#[cfg(feature = "testing")]
mod postgres {
    use super::*;
    use coqui_sql::ErrorKind;

    fn setting(database: &Database, name: &str) -> String {
        database
            .read(|tx| tx.query_opt(&format!("SHOW {name}"), &[]))
            .unwrap()
            .unwrap()
            .text(0)
            .unwrap()
    }

    /// The test schema's location with `option` added to its `options` parameter.
    fn with_option(fixture: &support::Fixture, option: &str) -> Location {
        location(&format!("{}%20-c%20{option}", fixture.location.as_str()))
    }

    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn the_builders_timeouts_and_session_settings_reach_the_session() {
        let fixture = support::postgres();
        let database = Database::builder(fixture.location.clone())
            .statement_timeout(Duration::from_millis(1500))
            .lock_timeout(Duration::from_secs(3))
            .idle_in_transaction_timeout(Duration::from_secs(4))
            .session_setting("application_name", "coqui_sql_settings")
            .open()
            .unwrap();
        assert_eq!(setting(&database, "statement_timeout"), "1500ms");
        assert_eq!(setting(&database, "lock_timeout"), "3s");
        assert_eq!(
            setting(&database, "idle_in_transaction_session_timeout"),
            "4s"
        );
        assert_eq!(setting(&database, "application_name"), "coqui_sql_settings");
    }

    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn a_location_that_sets_a_timeout_itself_keeps_it_over_the_builder() {
        let fixture = support::postgres();
        let location = with_option(
            &fixture,
            "statement_timeout%3D2000%20-c%20application_name%3Dfrom_location",
        );
        let database = Database::builder(location)
            .statement_timeout(Duration::from_millis(500))
            .lock_timeout(Duration::from_secs(3))
            .session_setting("application_name", "from_builder")
            .open()
            .unwrap();
        assert_eq!(setting(&database, "statement_timeout"), "2s");
        assert_eq!(setting(&database, "application_name"), "from_location");
        assert_eq!(
            setting(&database, "lock_timeout"),
            "3s",
            "what the location leaves out is the builder's"
        );
    }

    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn a_zero_timeout_is_sent_as_one_millisecond_so_the_server_does_not_read_it_as_none() {
        let fixture = support::postgres();
        let database = Database::builder(fixture.location.clone())
            .lock_timeout(Duration::ZERO)
            .open()
            .unwrap();
        assert_eq!(setting(&database, "lock_timeout"), "1ms");
    }

    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn a_session_setting_that_is_not_an_identifier_is_refused_before_anything_is_sent() {
        let fixture = support::postgres();
        let failure = Database::builder(fixture.location.clone())
            .session_setting("a; DROP SCHEMA public", "x")
            .open()
            .unwrap_err();
        assert_eq!(failure.kind(), ErrorKind::Usage);
    }

    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn a_session_setting_value_is_quoted_as_a_literal() {
        let fixture = support::postgres();
        let database = Database::builder(fixture.location.clone())
            .session_setting("application_name", "it's; DROP TABLE x")
            .open()
            .unwrap();
        assert_eq!(setting(&database, "application_name"), "it's; DROP TABLE x");
    }

    /// The server's location with its password removed, and the password.
    fn without_password() -> (Location, String) {
        let url = support::required(support::POSTGRES_URL);
        let (scheme, rest) = url.split_once("://").unwrap();
        let (userinfo, host) = rest.split_once('@').unwrap();
        let (user, password) = userinfo
            .split_once(':')
            .expect("a password in the test URL");
        (
            location(&format!("{scheme}://{user}@{host}")),
            password.to_owned(),
        )
    }

    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn a_password_comes_from_the_builder_when_the_location_has_none() {
        let (bare, password) = without_password();
        Database::builder(bare.clone())
            .password(password)
            .open()
            .unwrap();
        assert!(
            Database::builder(bare).open().is_err(),
            "no password, no connection"
        );
    }

    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn a_password_in_the_location_wins_over_the_builders() {
        let (_, password) = without_password();
        let url = support::required(support::POSTGRES_URL);
        // The location's own password is the right one; the builder's is wrong.
        Database::builder(location(&url))
            .password("not-the-password")
            .open()
            .unwrap();
        // The location's own password is wrong; the builder's right one is not tried.
        let wrong = url.replace(&format!(":{password}@"), ":wrong@");
        assert!(
            Database::builder(location(&wrong))
                .password(password)
                .open()
                .is_err()
        );
    }
}

#[test]
fn the_listen_retry_is_one_second_and_a_changed_one_is_reported_as_data() {
    assert_eq!(Settings::default().listen_retry, Duration::from_secs(1));
    let builder =
        Database::builder(location("postgres://u@db/app")).listen_retry(Duration::from_millis(250));
    let found = builder.non_defaults();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].setting, "listen_retry");
    assert_eq!(found[0].value.to_string(), "Duration(250ms)");
    assert_eq!(found[0].default.to_string(), "Duration(1s)");
}

#[test]
fn the_listen_queue_is_1024_and_a_changed_one_is_reported_as_data() {
    assert_eq!(Settings::default().listen_queue, 1024);
    let found = Database::builder(location("postgres://u@db/app"))
        .listen_queue(8)
        .non_defaults();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].setting, "listen_queue");
    assert_eq!(found[0].value.to_string(), "usize(8)");
}

#[test]
fn sqlite_pragmas_are_none_by_default_and_reported_as_data_when_set() {
    assert!(Settings::default().sqlite_pragmas.is_empty());
    let found = Database::builder(location("sqlite:/tmp/x.db"))
        .sqlite_pragma("foreign_keys", "ON")
        .non_defaults();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].setting, "sqlite_pragmas.foreign_keys");
}
