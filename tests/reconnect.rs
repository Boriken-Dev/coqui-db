//! A connection that closes is replaced, and a server that cannot be reached is told apart from
//! a location that never could work.

mod support;

#[cfg(feature = "postgres")]
mod postgres {
    use coqui_sql::{Database, ErrorKind, Location};

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn opening(text: &str) -> ErrorKind {
        match Database::builder(Location::parse(text).unwrap()).open() {
            Ok(_) => panic!("{text} opened"),
            Err(failure) => failure.kind(),
        }
    }

    #[test]
    fn a_server_that_cannot_be_reached_is_unreachable_so_a_caller_can_try_again() {
        let port = free_port();
        assert_eq!(
            opening(&format!("postgres://u@127.0.0.1:{port}/db?sslmode=disable")),
            ErrorKind::Unreachable
        );
        // A name that does not resolve ("invalid" is reserved, RFC 6761).
        assert_eq!(
            opening("postgres://u@no-such-host.invalid/db?sslmode=disable"),
            ErrorKind::Unreachable
        );
    }

    #[test]
    fn a_location_retrying_cannot_fix_is_not_unreachable() {
        assert_eq!(
            opening("postgres://u@127.0.0.1:notaport/db"),
            ErrorKind::InvalidLocation
        );
        assert_eq!(
            opening("postgres://u@127.0.0.1/db?sslmode=verify-full&sslrootcert=/no/such.pem"),
            ErrorKind::InvalidLocation
        );
    }
}

#[cfg(feature = "testing")]
mod server {
    use coqui_sql::testing;
    use coqui_sql::{Database, Error, Location};

    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn after_the_server_ends_the_connection_the_next_read_succeeds() {
        let fixture = crate::support::postgres();
        let database = Database::builder(fixture.location.clone()).open().unwrap();
        let pid = database
            .read(|tx| tx.query_opt("SELECT pg_backend_pid()", &[]))
            .unwrap()
            .unwrap()
            .int(0)
            .unwrap();
        let server =
            Location::parse(&crate::support::required(crate::support::POSTGRES_URL)).unwrap();
        testing::admin(&server, &format!("SELECT pg_terminate_backend({pid})")).unwrap();
        let after = database
            .read(|tx| tx.query_opt("SELECT pg_backend_pid()", &[]))
            .unwrap()
            .unwrap()
            .int(0)
            .unwrap();
        assert_ne!(after, pid, "a new connection answered");
    }

    #[test]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    fn after_the_server_ends_the_connection_a_lone_read_succeeds_once_the_loss_is_seen() {
        let fixture = crate::support::postgres();
        let database = Database::builder(fixture.location.clone()).open().unwrap();
        let pid = database.read_one("SELECT pg_backend_pid()", &[]).unwrap()[0]
            .int(0)
            .unwrap();
        let server =
            Location::parse(&crate::support::required(crate::support::POSTGRES_URL)).unwrap();
        testing::admin(&server, &format!("SELECT pg_terminate_backend({pid})")).unwrap();
        // The driver learns of the loss on its own task: give it a moment.
        std::thread::sleep(std::time::Duration::from_millis(300));
        let after: Result<_, Error> = database.read_one("SELECT pg_backend_pid()", &[]);
        assert_ne!(after.unwrap()[0].int(0).unwrap(), pid);
    }
}
