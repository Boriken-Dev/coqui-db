//! A database is used and dropped on any thread, an async worker included, and is `Send`.

#![cfg(any(feature = "sqlite", feature = "testing"))]

mod support;

use coqui_sql::{Database, Error, Location};

fn use_and_drop(location: &Location) {
    let database = Database::builder(location.clone())
        .schema(support::items_schema())
        .open()
        .unwrap();
    database
        .write(|tx| tx.execute("INSERT INTO counter (id, n) VALUES (1, 0)", &[]))
        .unwrap();
    drop(database);
}

async fn take(location: Location) -> Database {
    tokio::task::yield_now().await;
    Database::builder(location)
        .schema(support::items_schema())
        .open()
        .unwrap()
}

/// A database taken from an `.await`, held across another, and used on a spawned task: the
/// future is `Send` only if `Database` is.
async fn held_across_an_await(first: Location, second: Location) {
    let held = take(first).await;
    let other = take(second).await;
    let result = tokio::spawn(async move {
        tokio::task::yield_now().await;
        let count = held
            .read(|tx| tx.query_opt("SELECT count(*) FROM counter", &[]))
            .unwrap()
            .unwrap()
            .int(0)
            .unwrap();
        (held, count)
    })
    .await
    .unwrap();
    assert_eq!(result.1, 0);
    other.read(|_| Ok::<_, Error>(())).unwrap();
}

#[cfg(feature = "sqlite")]
mod sqlite {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn a_database_is_used_and_dropped_on_a_single_threaded_runtime() {
        use_and_drop(&support::sqlite().location);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_database_is_used_and_dropped_on_an_async_worker() {
        use_and_drop(&support::sqlite().location);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_database_taken_from_an_await_is_held_across_another() {
        let (one, two) = (support::sqlite(), support::sqlite());
        held_across_an_await(one.location.clone(), two.location.clone()).await;
    }
}

#[cfg(feature = "testing")]
mod postgres {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    async fn a_database_is_used_and_dropped_on_a_single_threaded_runtime() {
        use_and_drop(&support::postgres().location);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    async fn a_database_is_used_and_dropped_on_an_async_worker() {
        use_and_drop(&support::postgres().location);
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
    async fn a_database_taken_from_an_await_is_held_across_another() {
        let (one, two) = (support::postgres(), support::postgres());
        held_across_an_await(one.location.clone(), two.location.clone()).await;
    }
}
