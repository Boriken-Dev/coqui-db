// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A schema of its own on a PostgreSQL test server, for tests of this crate and of crates built
//! on it.

use crate::database::Database;
use crate::error::Result;
use crate::location::Location;

/// A schema made for one test and dropped, with everything in it, when this value is.
///
/// It lets a test open its database in a schema of its own, so its tables are not counted with
/// another test's.
#[derive(Debug)]
pub struct TestSchema {
    server: Location,
    name: String,
}

impl TestSchema {
    /// Makes a schema named for this run on the server at `server`, a PostgreSQL location whose
    /// user may create schemas.
    ///
    /// # Errors
    ///
    /// `InvalidLocation` when `server` is not a PostgreSQL location, and what connecting and
    /// creating a schema fail with.
    pub fn create(server: &str) -> Result<Self> {
        let server = Location::parse(server)?;
        let name = format!("coqui_sql_test_{}", uuid::Uuid::new_v4().simple());
        admin(&server, &format!("CREATE SCHEMA {name}"))?;
        Ok(Self { server, name })
    }

    /// The schema's name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The server's location with this schema first on the search path: what a test opens its
    /// database at.
    #[must_use]
    pub fn location(&self) -> Location {
        let text = self.server.as_str();
        let separator = if text.contains('?') { '&' } else { '?' };
        Location::parse(&format!(
            "{text}{separator}options=-c%20search_path%3D{}",
            self.name
        ))
        .expect("a PostgreSQL location with one more parameter")
    }
}

impl Drop for TestSchema {
    fn drop(&mut self) {
        let _ = admin(
            &self.server,
            &format!("DROP SCHEMA IF EXISTS {} CASCADE", self.name),
        );
    }
}

/// Runs `sql` on a connection of its own at the PostgreSQL `location`, outside any database's
/// pool: what a test uses to end another connection or make a role.
///
/// # Errors
///
/// What connecting and running the statements fail with.
pub fn admin(location: &Location, sql: &str) -> Result<()> {
    let database = Database::builder(location.clone()).open()?;
    database.write(|tx| tx.batch(sql))
}
