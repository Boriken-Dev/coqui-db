//! What a dialect says about LISTEN, which needs no driver.

use coqui_sql::Dialect;

#[test]
fn only_postgres_listens() {
    assert!(Dialect::Postgres.supports_listen());
    assert!(!Dialect::Sqlite.supports_listen());
}
