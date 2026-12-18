//! Reading schema text needs no database and no driver.

use coqui_sql::{Dialect, ErrorKind, Schema, Text};

const BASE: &str = "CREATE TABLE IF NOT EXISTS vt (version INTEGER NOT NULL);";

fn schema_of(version: i64, objects: &str) -> Schema {
    Schema::builder("vt", version)
        .objects(Text::new().shared(objects))
        .build()
        .unwrap()
}

#[test]
fn only_statements_that_can_run_again_are_accepted_as_objects() {
    for refused in [
        "DROP TABLE x",
        "CREATE TABLE x (a INTEGER)",
        "CREATE INDEX i ON x (a)",
        "INSERT INTO x VALUES (1)",
        "ALTER TABLE x ADD COLUMN b INTEGER",
    ] {
        let failure = Schema::builder("vt", 1)
            .objects(Text::new().shared(refused))
            .build()
            .unwrap_err();
        assert_eq!(failure.kind(), ErrorKind::InvalidData, "{refused}");
        assert!(
            failure.to_string().contains("not a repeatable statement"),
            "{failure}"
        );
    }
}

#[test]
fn every_repeatable_statement_is_accepted() {
    let text = "
        CREATE TABLE IF NOT EXISTS a (x INTEGER);
        CREATE VIRTUAL TABLE IF NOT EXISTS v USING fts5(body);
        CREATE INDEX IF NOT EXISTS ia ON a (x);
        CREATE UNIQUE INDEX IF NOT EXISTS ua ON a (x);
        CREATE VIEW IF NOT EXISTS w AS SELECT x FROM a;
        CREATE OR REPLACE VIEW w2 AS SELECT x FROM a;
    ";
    let schema = Schema::builder("vt", 1)
        .objects(Text::new().shared(text))
        .build()
        .unwrap();
    // The version table is added when the text does not make it.
    assert_eq!(schema.statements(Dialect::Sqlite).len(), 7);
    assert!(schema.statements(Dialect::Postgres)[0].contains("vt"));
}

#[test]
fn a_semicolon_or_a_comment_inside_text_does_not_split_a_statement() {
    let text = "
        -- a comment; with a semicolon
        CREATE TABLE IF NOT EXISTS a (x TEXT DEFAULT 'a;b', /* ; */ y TEXT DEFAULT \"c;d\");
        CREATE TABLE IF NOT EXISTS b (z INTEGER); -- trailing; comment
    ";
    let schema = Schema::builder("vt", 1)
        .objects(Text::new().shared(text))
        .build()
        .unwrap();
    assert_eq!(schema.statements(Dialect::Sqlite).len(), 3);
}

#[test]
fn a_dialect_with_neither_its_own_text_nor_a_shared_one_is_refused() {
    let failure = Schema::builder("vt", 1)
        .objects(Text::new().sqlite("CREATE TABLE IF NOT EXISTS a (x INTEGER)"))
        .build()
        .unwrap_err();
    assert_eq!(failure.kind(), ErrorKind::Usage);
    Schema::builder("vt", 1)
        .objects(
            Text::new()
                .sqlite("CREATE TABLE IF NOT EXISTS a (x INTEGER)")
                .postgres("CREATE TABLE IF NOT EXISTS a (x INTEGER)"),
        )
        .build()
        .unwrap();
}

#[test]
fn a_version_table_that_is_not_an_identifier_or_a_step_out_of_range_is_refused() {
    assert_eq!(
        Schema::builder("vt; DROP", 1).build().unwrap_err().kind(),
        ErrorKind::Usage
    );
    assert_eq!(
        Schema::builder("vt", 2)
            .step(3, Text::new().shared("SELECT 1"))
            .build()
            .unwrap_err()
            .kind(),
        ErrorKind::Usage
    );
}

#[test]
fn a_version_newer_than_the_schemas_is_refused_by_check_version() {
    let schema = schema_of(2, BASE);
    schema.check_version(0).unwrap();
    schema.check_version(2).unwrap();
    let failure = schema.check_version(3).unwrap_err();
    assert_eq!(failure.kind(), ErrorKind::SchemaNewer);
    assert_eq!(
        std::io::Error::from(failure).kind(),
        std::io::ErrorKind::Unsupported
    );
}

#[test]
fn text_followed_by_text_runs_both_in_order_for_each_dialect() {
    let joined = Text::new()
        .shared("CREATE TABLE IF NOT EXISTS a (x INTEGER)")
        .and(
            Text::new()
                .sqlite("CREATE TABLE IF NOT EXISTS b (s INTEGER)")
                .postgres("CREATE TABLE IF NOT EXISTS b (p INTEGER)"),
        );
    let schema = Schema::builder("vt", 1).objects(joined).build().unwrap();
    let sqlite = schema.statements(Dialect::Sqlite);
    let postgres = schema.statements(Dialect::Postgres);
    assert_eq!(sqlite.len(), 3, "{sqlite:?}");
    assert!(sqlite[1].contains("a (x") && sqlite[2].contains("b (s"));
    assert!(postgres[1].contains("a (x") && postgres[2].contains("b (p"));
}

#[test]
fn text_followed_by_text_a_dialect_lacks_still_lacks_it() {
    let joined = Text::new()
        .sqlite("CREATE TABLE IF NOT EXISTS a (x INTEGER)")
        .and(Text::new().shared("CREATE TABLE IF NOT EXISTS b (y INTEGER)"));
    let refused = Schema::builder("vt", 1)
        .objects(joined)
        .build()
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Usage, "{refused}");
}
