// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Whether a database already is as a record schema declares it, asked in one statement: beside
//! each schema's version, the build that last checked the tables whole keeps a digest of what it
//! would make, and an open that would make the same ends at that answer, with no lock taken.
//!
//! A build that knows no digest leaves it as it was. It cannot make a wrong one hold: the digest
//! covers the version, which such a build raises when it runs steps, and is in the row such a
//! build removes when it retires the schema.

use super::derived;
use super::render::VERSION_TABLE;
use super::schema::RecordSchema;
use super::sql::{
    accepted, columns, create_table, index_statement, newer, objects_table, revisions_table,
    sql_type, statement_digest, unique_statement, version_table,
};
use super::table::Def;
use crate::database::Database;
use crate::dialect::Dialect;
use crate::error::Result;
use crate::transaction::Transaction;
use crate::value::Value;

/// The savepoint the digest is kept under on PostgreSQL.
const SAVEPOINT: &str = "coqui_db_d";

/// The column of the version table that keeps the digest.
pub(super) const DIGEST: &str = "digest";

/// What the whole check compares, past what the statements say. Raise it when the check looks at
/// something more, so every database is checked whole once by the build that does.
const CHECK: &str = "1";

/// FNV-1a of 128 bits over parts, each led by its length, so no two lists of parts run into one.
struct Fnv1a(u128);

impl Fnv1a {
    fn new() -> Self {
        Self(0x6c62_272e_07bb_0142_62b8_2175_6295_c58d)
    }

    fn bytes(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 ^= u128::from(*byte);
            self.0 = self
                .0
                .wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b);
        }
    }

    fn part(&mut self, part: &str) {
        self.bytes(&(part.len() as u64).to_le_bytes());
        self.bytes(part.as_bytes());
    }
}

/// The digest of everything the whole check of `schema` compares and of every statement this
/// crate makes it with, on `dialect`: 32 hexadecimal digits, the same on every run and platform.
///
/// What an open at the schema's own version does not look at is left out: the steps, the oldest
/// version, a field's default, whether a write needs a hold.
pub(super) fn digest(schema: &RecordSchema, dialect: Dialect) -> String {
    let mut hash = Fnv1a::new();
    for part in [
        "coqui-db records",
        CHECK,
        dialect.name(),
        &schema.name,
        &schema.version.to_string(),
        &version_table(dialect),
        &revisions_table(dialect),
        &objects_table(),
    ] {
        hash.part(part);
    }
    for def in &schema.tables {
        table(&mut hash, def, &schema.name, dialect);
    }
    for object in schema.objects.of(dialect) {
        hash.part("object");
        hash.part(&object.creates);
        hash.part(&statement_digest(&object.text));
    }
    format!("{:032x}", hash.0)
}

fn table(hash: &mut Fnv1a, def: &Def, owner: &str, dialect: Dialect) {
    // The counter: the table's name as counted, and the schema that owns it.
    for part in ["table", &def.name, owner] {
        hash.part(part);
    }
    hash.part(&create_table(def, &def.name, dialect));
    for column in &def.columns {
        // Two kinds may be one type of the database's; a kind says what the type is taken for.
        hash.part(column.name());
        hash.part(&format!("{:?}", column.kind()));
        hash.part(sql_type(column.kind(), dialect));
        hash.part(&accepted(column.kind(), dialect).join(" "));
        // The length is in the table's statement.
        if let Some(vector) = column.vector() {
            hash.part(&format!("{:?}", vector.distance()));
        }
    }
    for index in &def.indexes {
        hash.part(&index_statement(def, index, dialect));
    }
    for unique in &def.uniques {
        hash.part(&unique_statement(def, unique, dialect));
    }
    for declared in &def.declared {
        for statement in derived::statements(def, declared, dialect) {
            hash.part(&statement);
        }
    }
}

/// What a database keeps of a schema: its version, and whether the digest beside it is the one
/// this build would write.
struct Kept {
    version: i64,
    as_declared: bool,
}

/// Reads what the database keeps of `schemas`, one answer for each, in one statement: `None` for a
/// schema never opened there. Fails where there is no version table, and on SQLite where it has no
/// digest.
fn kept(tx: &mut Transaction<'_>, schemas: &[&RecordSchema]) -> Result<Vec<Option<Kept>>> {
    let dialect = tx.dialect();
    let names = (1..=schemas.len())
        .map(|at| format!("${at}"))
        .collect::<Vec<_>>()
        .join(", ");
    // The table in the schema objects are made in, whatever else the search path finds; read as
    // JSON, a column that is not there is empty rather than an error.
    let sql = match dialect {
        Dialect::Postgres => format!(
            "SELECT s.name, s.version, to_jsonb(s) ->> '{DIGEST}', s.tableoid::int8 \
             FROM {VERSION_TABLE} s \
             JOIN pg_catalog.pg_class c ON c.oid = s.tableoid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE s.name IN ({names}) AND n.nspname = current_schema()"
        ),
        _ => format!(
            "SELECT name, version, {DIGEST}, 0, {} FROM {VERSION_TABLE} WHERE name IN ({names})",
            derived::LIBRARY
        ),
    };
    let params: Vec<Value> = schemas
        .iter()
        .map(|schema| Value::from(schema.name.as_str()))
        .collect();
    let rows = tx.query_once(&sql, &params)?;
    schemas
        .iter()
        .map(|schema| {
            let Some(row) = rows
                .iter()
                .find(|row| row.text(0).is_ok_and(|n| n == schema.name))
            else {
                return Ok(None);
            };
            // Another process may use a SQLite library that lacks what the tables need.
            let able = dialect == Dialect::Postgres
                || derived::Library::read(row, 4)?
                    .lacks(&schema.tables)
                    .is_empty();
            let expected = marked(&digest(schema, dialect), row.int(3)?, dialect);
            Ok(Some(Kept {
                version: row.int(1)?,
                as_declared: able && row.opt_text(2)? == Some(expected),
            }))
        })
        .collect()
}

/// `digest` as the version table `table` (its OID) keeps it. PostgreSQL's names the table, so
/// one that a restored dump brought along vouches for nothing until the database it was restored
/// to has been checked whole.
fn marked(digest: &str, table: i64, dialect: Dialect) -> String {
    match dialect {
        Dialect::Postgres => format!("{digest}@{table}"),
        _ => digest.to_owned(),
    }
}

/// Whether the database is as each of `schemas` declares it and there is nothing to do, asked in
/// one statement outside any transaction, no lock taken: `false` for one that is not or cannot
/// be said.
///
/// # Errors
///
/// `SchemaNewer` for records of a newer version.
pub(super) fn are_current(database: &Database, schemas: &[&RecordSchema]) -> Result<Vec<bool>> {
    match database.read_lone(|tx| kept(tx, schemas)) {
        Ok(all) => schemas
            .iter()
            .zip(&all)
            .map(|(schema, kept)| kept.as_ref().map_or(Ok(false), |kept| answer(schema, kept)))
            .collect(),
        // No version table yet, or a failure the whole way meets again and reports.
        Err(_) => Ok(vec![false; schemas.len()]),
    }
}

/// As [`are_current`] for one, in the transaction that holds the lock: what another process made
/// while this one waited. The version table is there, with its digest.
pub(super) fn is_current_in(tx: &mut Transaction<'_>, schema: &RecordSchema) -> Result<bool> {
    match kept(tx, &[schema])?.remove(0) {
        Some(kept) => answer(schema, &kept),
        None => Ok(false),
    }
}

fn answer(schema: &RecordSchema, kept: &Kept) -> Result<bool> {
    if kept.version > schema.version {
        return Err(newer(schema, kept.version));
    }
    Ok(kept.version == schema.version && kept.as_declared)
}

/// Keeps the digest of `schema`, whose tables this transaction has made or checked whole:
/// `column` says whether the version table has its column yet.
///
/// An open is as good without it, so on PostgreSQL a failure to keep it is undone alone and the
/// next open checks whole again: a role that may read the version table and not write it, or a
/// table made before it had the column that others are reading. The column is waited for less
/// than PostgreSQL waits before it looks for a deadlock (1 s), so a writer that waits on this
/// open is not the one to fail.
pub(super) fn keep(tx: &mut Transaction<'_>, schema: &RecordSchema, column: bool) -> Result<()> {
    let dialect = tx.dialect();
    let add = format!("ALTER TABLE {VERSION_TABLE} ADD COLUMN {DIGEST} TEXT");
    let params = [
        Value::from(schema.name.as_str()),
        Value::from(digest(schema, dialect)),
    ];
    if dialect != Dialect::Postgres {
        if !column {
            tx.batch(&add)?;
        }
        return tx
            .execute(
                &format!("UPDATE {VERSION_TABLE} SET {DIGEST} = $2 WHERE name = $1"),
                &params,
            )
            .map(|_| ());
    }
    let begin = if column {
        format!("SAVEPOINT {SAVEPOINT}")
    } else {
        format!("SAVEPOINT {SAVEPOINT}; SET LOCAL lock_timeout = '500ms'; {add}")
    };
    // As `marked` writes it.
    let update = format!(
        "UPDATE {VERSION_TABLE} SET {DIGEST} = $2 || '@' || tableoid::int8 WHERE name = $1 \
         RETURNING 1"
    );
    let kept = tx
        .batch(&begin)
        .and_then(|()| tx.query_once(&update, &params));
    match kept {
        Ok(_) => tx.batch(&format!("RELEASE SAVEPOINT {SAVEPOINT}")),
        Err(failure) => {
            tx.batch(&format!(
                "ROLLBACK TO SAVEPOINT {SAVEPOINT}; RELEASE SAVEPOINT {SAVEPOINT}"
            ))?;
            tx.undone(true);
            tracing::warn!(
                schema = %schema.name,
                %failure,
                "the digest of a record schema could not be kept, so every open of it checks all \
                 of its tables under the lock, until one keeps it"
            );
            Ok(())
        }
    }
}

/// Forgets the digest of every schema but `name`, so the next open of each checks it whole.
pub(super) fn forget_others(tx: &mut Transaction<'_>, name: &str) -> Result<()> {
    if !columns(tx, VERSION_TABLE)?.contains_key(DIGEST) {
        return Ok(());
    }
    tx.execute(
        &format!(
            "UPDATE {VERSION_TABLE} SET {DIGEST} = NULL WHERE name <> $1 AND {DIGEST} IS NOT NULL"
        ),
        &[Value::from(name)],
    )
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::records::{Bounds, Distance, Filter, Step, Table, TextSearch, Vector};

    #[derive(guatiao::ToValue, guatiao::FromValue, guatiao::Schema)]
    struct Place {
        id: String,
        n: i64,
        at: guatiao::Timestamp,
        words: String,
        x0: f64,
        x1: f64,
        y0: f64,
        y1: f64,
    }

    #[derive(guatiao::ToValue, guatiao::FromValue, guatiao::Schema)]
    struct Spot {
        id: String,
        near: Vec<f32>,
    }

    fn places() -> Table<Place> {
        Table::new::<Place>("places").key(&["id"])
    }

    fn whole() -> Table<Place> {
        places()
            .index(&["n"])
            .index_where(&["at"], &Filter::gt("n", 1))
            .unique("once", &["n", "x0"])
            .text_index("words", TextSearch::Words)
            .hash_index("words")
            .bounds_index(Bounds {
                min_x: "x0",
                max_x: "x1",
                min_y: "y0",
                max_y: "y1",
            })
    }

    fn of(table: &Table<Place>) -> RecordSchema {
        RecordSchema::builder("map", 3)
            .table(table)
            .build()
            .unwrap()
    }

    #[test]
    fn fnv_1a_of_128_bits_is_the_published_one() {
        // The vectors of the reference implementation, http://www.isthe.com/chongo/tech/comp/fnv/.
        for (text, expected) in [
            ("", 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d_u128),
            ("a", 0xd228_cb69_6f1a_8caf_7891_2b70_4e4a_8964),
            ("foobar", 0x343e_1662_793c_64bf_6f0d_3597_ba44_6f18),
        ] {
            let mut hash = Fnv1a::new();
            hash.bytes(text.as_bytes());
            assert_eq!(hash.0, expected, "{text}");
        }
    }

    #[test]
    fn two_lists_of_parts_that_join_alike_differ() {
        let of = |parts: &[&str]| {
            let mut hash = Fnv1a::new();
            for part in parts {
                hash.part(part);
            }
            hash.0
        };
        assert_ne!(of(&["ab", "c"]), of(&["a", "bc"]));
        assert_ne!(of(&["ab"]), of(&["ab", ""]));
    }

    /// The bytes a database keeps: another value here has every database checked whole once by
    /// the build that writes it, so it changes only with what the store makes or checks.
    #[test]
    fn the_digest_of_a_declaration_is_fixed() {
        assert_eq!(
            [Dialect::Sqlite, Dialect::Postgres].map(|dialect| digest(&of(&whole()), dialect)),
            [
                "c1bfa4e2f784786c960c05cc409e7868",
                "75fdc755621b796fec3a0f9a43bf6a7b"
            ]
        );
    }

    #[test]
    fn every_part_of_a_declaration_is_in_the_digest() {
        let mut declared = vec![
            ("a table", of(&places())),
            ("an index", of(&places().index(&["n"]))),
            (
                "a partial index",
                of(&places().index_where(&["n"], &Filter::gt("n", 1))),
            ),
            (
                "its rows",
                of(&places().index_where(&["n"], &Filter::gt("n", 2))),
            ),
            ("a unique", of(&places().unique("once", &["n"]))),
            ("its name", of(&places().unique("one", &["n"]))),
            (
                "a text index",
                of(&places().text_index("words", TextSearch::Words)),
            ),
            (
                "its search",
                of(&places().text_index("words", TextSearch::Simple)),
            ),
            ("a hash index", of(&places().hash_index("words"))),
            ("an instant's kind", of(&places().native_timestamp("at"))),
            ("the key", of(&Table::new::<Place>("places").key(&["n"]))),
            (
                "an assigned key",
                of(&Table::new::<Place>("places").assigned_key_field("n")),
            ),
        ];
        let named = |name: &str, version| {
            RecordSchema::builder(name, version)
                .table(&places())
                .build()
                .unwrap()
        };
        declared.push(("the schema's name", named("maps", 3)));
        let spots = |length: Option<usize>| {
            let table = Table::new::<Spot>("places").key(&["id"]);
            let table = match length {
                Some(length) => table.vector("near", Vector::new(length, Distance::Cosine)),
                None => table,
            };
            RecordSchema::builder("map", 3)
                .table(&table)
                .build()
                .unwrap()
        };
        declared.push(("a list", spots(None)));
        declared.push(("a vector", spots(Some(3))));
        declared.push(("its length", spots(Some(4))));
        declared.push(("the version", named("map", 4)));
        #[expect(deprecated, reason = "objects are still made and checked")]
        declared.push((
            "an object",
            RecordSchema::builder("map", 3)
                .table(&places())
                .objects(
                    crate::Text::new().shared("CREATE INDEX IF NOT EXISTS places_n ON places (n)"),
                )
                .build()
                .unwrap(),
        ));
        for dialect in [Dialect::Sqlite, Dialect::Postgres] {
            for (position, (what, schema)) in declared.iter().enumerate() {
                for (other, against) in &declared[..position] {
                    assert_ne!(
                        digest(schema, dialect),
                        digest(against, dialect),
                        "{what} and {other} on {dialect}"
                    );
                }
            }
        }
        assert_ne!(
            digest(&declared[0].1, Dialect::Sqlite),
            digest(&declared[0].1, Dialect::Postgres)
        );
    }

    #[test]
    fn what_an_open_at_the_version_does_not_look_at_is_not_in_the_digest() {
        let stepped = RecordSchema::builder("map", 3)
            .table(&places())
            .step(2, Step::add_table("places"))
            .existing(1, &["places"])
            .oldest(1)
            .require_hold()
            .build()
            .unwrap();
        for dialect in [Dialect::Sqlite, Dialect::Postgres] {
            assert_eq!(digest(&stepped, dialect), digest(&of(&places()), dialect));
        }
    }
}
