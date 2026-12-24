//! What the open of a record store of PostgreSQL logs when it cannot keep the digest of its schema.
//!
//! One test in this binary: `tracing` asks only the thread that first reaches an event whether anyone
//! listens, so a test beside this one without a subscriber would turn the warning off for both.

#![cfg(all(feature = "records", feature = "testing"))]

mod support;

use std::sync::{Arc, Mutex};

use coqui_db::records::{RecordSchema, Store, Table};
use coqui_db::testing::{TestSchema, admin};
use coqui_db::{Location, Settings};
use support::{POSTGRES_URL, Role, required};

#[derive(guatiao::ToValue, guatiao::FromValue, guatiao::Schema, Debug, Clone, PartialEq)]
struct Note {
    id: String,
    n: i64,
}

/// Keeps the warnings logged on this thread, each as its fields.
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<String>>>);

impl tracing::Subscriber for Warnings {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() <= tracing::Level::WARN
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Fields(String);
        impl tracing::field::Visit for Fields {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                self.0.push_str(&format!("{field}={value:?} "));
            }
        }
        let mut fields = Fields(String::new());
        event.record(&mut fields);
        self.0.lock().unwrap().push(fields.0);
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// What opening `schema` at `location` warned of.
fn warned(location: &Location, schema: &RecordSchema) -> Vec<String> {
    let warnings = Warnings::default();
    tracing::subscriber::with_default(warnings.clone(), || {
        Store::open(location.clone(), schema, Settings::default())
    })
    .unwrap();
    warnings.0.lock().unwrap().clone()
}

#[test]
#[ignore = "needs COQUI_SQL_TEST_POSTGRES_URL"]
fn a_digest_that_cannot_be_kept_is_a_warning_of_its_cost_and_reason() {
    let server = required(POSTGRES_URL);
    let place = TestSchema::create(&server).unwrap();
    let notes = RecordSchema::builder("notes", 1)
        .table(&Table::new::<Note>("notes").key(&["id"]))
        .build()
        .unwrap();
    assert_eq!(warned(&place.location(), &notes), [""; 0], "it is kept");
    let role = Role::new(&server, place.name());
    role.grant("SELECT");
    assert_eq!(warned(&role.location(), &notes), [""; 0], "it is there");
    admin(
        &place.location(),
        "UPDATE coqui_db_schema SET digest = NULL",
    )
    .unwrap();
    for _ in 0..2 {
        let found = warned(&role.location(), &notes);
        assert_eq!(found.len(), 1, "{found:?}");
        for said in [
            "schema=notes",
            "every open of it checks all of its tables",
            "permission denied for table coqui_db_schema",
        ] {
            assert!(found[0].contains(said), "{said}: {found:?}");
        }
    }
}
