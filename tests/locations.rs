//! Reading a location, and keeping its password out of every message.

use coqui_db::location::{self, TlsMode};
use coqui_db::{Dialect, ErrorKind, Location};

#[test]
fn sqlite_and_sqlite_slashes_both_name_a_file() {
    for text in ["sqlite:/var/db/app.db", "sqlite:///var/db/app.db"] {
        let location = Location::parse(text).expect("a SQLite location");
        assert_eq!(location.dialect(), Dialect::Sqlite);
        assert!(
            location
                .sqlite_path()
                .is_some_and(|path| path.ends_with("app.db"))
        );
    }
    assert_eq!(
        Location::parse("sqlite:relative.db").unwrap().sqlite_path(),
        Some("relative.db")
    );
}

#[test]
fn postgres_and_postgresql_schemes_both_name_a_server() {
    for text in ["postgres://u@db/app", "postgresql://u@db/app"] {
        let location = Location::parse(text).expect("a PostgreSQL location");
        assert_eq!(location.dialect(), Dialect::Postgres);
        assert_eq!(location.sqlite_path(), None);
    }
}

#[test]
fn a_location_that_is_neither_is_refused_as_invalid() {
    for text in [
        "",
        "mysql://u@db/app",
        "/var/db/app.db",
        "sqlite:",
        "sqlite://",
    ] {
        let failure = Location::parse(text).expect_err(text);
        assert_eq!(failure.kind(), ErrorKind::InvalidLocation, "{text}");
    }
}

#[test]
fn each_sslmode_is_read_and_the_default_verifies_the_server() {
    let mode = |text: &str| Location::parse(text).unwrap().tls_mode();
    assert_eq!(mode("postgres://u@db/app"), TlsMode::VerifyFull);
    assert_eq!(
        mode("postgres://u@db/app?sslmode=verify-full"),
        TlsMode::VerifyFull
    );
    assert_eq!(
        mode("postgres://u@db/app?sslmode=require"),
        TlsMode::Require
    );
    assert_eq!(
        mode("postgres://u@db/app?sslmode=disable"),
        TlsMode::Disable
    );
    assert_eq!(
        mode("postgres://u@db/app?a=b&sslmode=require&c=d"),
        TlsMode::Require
    );
}

#[test]
fn an_unknown_sslmode_is_refused_naming_the_modes_that_work() {
    for mode in ["prefer", "allow", "verify-ca", "REQUIRE"] {
        let failure =
            Location::parse(&format!("postgres://u@db/app?sslmode={mode}")).expect_err(mode);
        assert_eq!(failure.kind(), ErrorKind::InvalidLocation, "{mode}");
        let message = failure.to_string();
        assert!(
            message.contains("verify-full") && message.contains("require"),
            "{message}"
        );
    }
}

#[test]
fn a_malformed_escape_in_a_parameter_is_refused() {
    let failure = Location::parse("postgres://u@db/app?options=%zz").unwrap_err();
    assert_eq!(failure.kind(), ErrorKind::InvalidLocation);
}

const SECRET: &str = "s3cret-pass";

fn with_password() -> [String; 3] {
    [
        format!("postgres://ai6:{SECRET}@db.internal:5432/ai6?sslmode=require"),
        format!("postgresql://ai6@db.internal/ai6?password={SECRET}&sslmode=require"),
        format!("postgres://ai6:{SECRET}@db.internal/ai6?password={SECRET}"),
    ]
}

#[test]
fn a_password_never_reaches_display_debug_or_redact() {
    for text in with_password() {
        let location = Location::parse(&text).unwrap();
        for shown in [
            location.to_string(),
            format!("{location:?}"),
            format!("{location:#?}"),
            location.redacted(),
            location::redact(&text),
        ] {
            assert!(!shown.contains(SECRET), "{shown}");
        }
        assert!(location.redacted().contains("***"));
    }
}

#[test]
fn redact_hides_the_password_and_keeps_the_rest() {
    assert_eq!(
        location::redact("postgres://ai6:s3cret@db.internal:5432/ai6?sslmode=require&password=two"),
        "postgres://ai6:***@db.internal:5432/ai6?sslmode=require&password=***"
    );
    assert_eq!(
        location::redact("postgres://ai6@db/ai6"),
        "postgres://ai6@db/ai6"
    );
    assert_eq!(
        location::redact("sqlite:/var/db/a.db"),
        "sqlite:/var/db/a.db"
    );
    assert_eq!(location::redact("not a location"), "not a location");
}

#[test]
fn a_location_reads_back_from_its_text_as_given() {
    let text = format!("postgres://ai6:{SECRET}@db/ai6");
    let location: Location = text.parse().unwrap();
    assert_eq!(location.as_str(), text);
}

#[test]
fn files_names_a_directory_of_records() {
    let location = Location::parse("files:/var/db/records").expect("a files location");
    assert_eq!(location.dialect(), Dialect::Files);
    assert_eq!(location.files_path(), Some("/var/db/records"));
    assert_eq!(location.sqlite_path(), None);
    assert_eq!(location.tls_mode(), TlsMode::Disable);
    assert_eq!(
        Location::parse("files:").unwrap_err().kind(),
        ErrorKind::InvalidLocation
    );
    assert_eq!(Location::parse("sqlite:x.db").unwrap().files_path(), None);
}

#[cfg(any(feature = "sqlite", feature = "postgres"))]
#[test]
fn a_files_location_never_opens_a_sql_database() {
    let location = Location::parse("files:/var/db/records").unwrap();
    let refused = coqui_db::Database::builder(location).open().unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Unsupported);
    assert!(refused.to_string().contains("files"), "{refused}");
}

/// Every spelling a person who wants a password to leak could try, and what is shown.
const SPELLINGS: &[(&str, &str)] = &[
    ("postgres://u:hunter2@h/db", "postgres://u:***@h/db"),
    ("postgres://u:hun@ter2@h/db", "postgres://u:***@h/db"),
    ("postgres://u:hun%40ter2@h/db", "postgres://u:***@h/db"),
    ("postgres://u:hun:ter2@h/db", "postgres://u:***@h/db"),
    ("postgres://u:%68unter2@h/db", "postgres://u:***@h/db"),
    ("postgres://u:@h/db", "postgres://u:***@h/db"),
    ("postgres://:hunter2@h/db", "postgres://:***@h/db"),
    ("postgres://u:hun/ter2@h/db", "postgres://***"),
    ("postgres://u:hun?ter2@h/db", "postgres://***"),
    ("postgres://u:hun#ter2@h/db", "postgres://***"),
    ("postgres://u@h/db?application_name=a@b", "postgres://***"),
    ("POSTGRES://u:hunter2@h/db", "POSTGRES://u:***@h/db"),
    ("PostgreSQL://u:hunter2@h/db", "PostgreSQL://u:***@h/db"),
    (
        "postgres://h/db?password=hunter2",
        "postgres://h/db?password=***",
    ),
    (
        "postgres://h/db?PASSWORD=hunter2",
        "postgres://h/db?PASSWORD=***",
    ),
    (
        "postgres://h/db?%70assword=hunter2",
        "postgres://h/db?password=***",
    ),
    (
        "postgres://h/db?pass%77ord=hunter2",
        "postgres://h/db?password=***",
    ),
    (
        "postgres://h/db?password=a=hunter2",
        "postgres://h/db?password=***",
    ),
    (
        "postgres://h/db?password=%zz",
        "postgres://h/db?password=***",
    ),
    ("postgres://h/db?%zz=hunter2", "postgres://h/db?***"),
    ("postgres://h/db?=hunter2", "postgres://h/db?***"),
    ("postgres://h/db?hunter2", "postgres://h/db?***"),
    ("postgres://h/db?password", "postgres://h/db?***"),
    (
        "postgres://h/db?sslpassword=hunter2",
        "postgres://h/db?sslpassword=***",
    ),
    (
        "postgres://h/db?passfile=/x/hunter2",
        "postgres://h/db?passfile=***",
    ),
    (
        "postgres://h/db?sslkey=/x/hunter2",
        "postgres://h/db?sslkey=***",
    ),
    (
        "postgres://h/db?service=hunter2",
        "postgres://h/db?service=***",
    ),
    (
        "postgres://h/db?options=-c%20password%3Dhunter2",
        "postgres://h/db?options=***",
    ),
    (
        "postgres://h/db?options=-c search_path=hunter2",
        "postgres://h/db?options=***",
    ),
    (
        "postgres://h/db?password=hunter2&password=hunter2",
        "postgres://h/db?password=***&password=***",
    ),
    (
        "postgres://h/db?sslmode=require&password=hunter2&connect_timeout=3&application_name=x",
        "postgres://h/db?sslmode=require&password=***&connect_timeout=3&application_name=x",
    ),
    (
        "postgres:///db?host=/run/pg&port=1&user=u&dbname=d&password=hunter2",
        "postgres:///db?host=/run/pg&port=1&user=u&dbname=d&password=***",
    ),
    ("postgres://h/db#hunter2", "postgres://h/db#***"),
    (
        "postgres://u:hunter2@h/db?x=1#hunter2",
        "postgres://u:***@h/db?x=***#***",
    ),
];

#[test]
fn every_spelling_of_a_secret_is_hidden() {
    for (given, shown) in SPELLINGS {
        assert_eq!(location::redact(given), *shown, "{given}");
        assert!(!location::redact(given).contains("hunter"), "{given}");
        // A location that parses shows the same through Display, Debug and `redacted`.
        if let Ok(location) = Location::parse(given) {
            assert_eq!(location.redacted(), *shown, "{given}");
            assert_eq!(location.to_string(), *shown, "{given}");
            assert!(!format!("{location:?}").contains("hunter"), "{given}");
            assert!(!format!("{location:#?}").contains("hunter"), "{given}");
        }
    }
}

#[test]
fn only_the_parameters_known_to_be_harmless_are_shown() {
    for key in [
        "sslmode",
        "sslrootcert",
        "application_name",
        "connect_timeout",
        "host",
        "port",
        "dbname",
    ] {
        let given = format!("postgres://h/db?{key}=v");
        assert_eq!(location::redact(&given), given);
    }
    for key in [
        "options",
        "sslpassword",
        "sslcert",
        "krbsrvname",
        "anything",
    ] {
        assert_eq!(
            location::redact(&format!("postgres://h/db?{key}=v")),
            format!("postgres://h/db?{key}=***")
        );
    }
}

#[test]
#[cfg_attr(not(feature = "postgres"), allow(clippy::bind_instead_of_map))]
fn a_rejected_location_never_quotes_its_secret() {
    for given in [
        "postgres://u:hunter2@h:notaport/db",
        "postgres://u:hunter2@h/db?sslmode=hunter2",
        "postgres://u:hunter2@h/db?password=%zz-hunter2",
        "postgres://u:hunter2@h/db?hunter2=%zz",
    ] {
        let failure = Location::parse(given)
            .and_then(|location| {
                #[cfg(feature = "postgres")]
                {
                    coqui_db::Database::builder(location).open().map(|_| ())
                }
                #[cfg(not(feature = "postgres"))]
                {
                    drop(location);
                    Ok(())
                }
            })
            .err();
        if let Some(failure) = failure {
            assert!(
                !failure.to_string().contains("hunter"),
                "{given}: {failure}"
            );
            assert!(
                !format!("{failure:?}").contains("hunter"),
                "{given}: {failure:?}"
            );
        }
    }
}
