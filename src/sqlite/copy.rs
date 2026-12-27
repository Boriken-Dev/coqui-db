// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A copy of a database made while others write to it, through SQLite's online backup.

use core::hash::{BuildHasher, Hasher};
use core::time::Duration;
use std::collections::hash_map::RandomState;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Instant;

use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, OpenFlags};

use super::{Backend, begin, connect_read_only, error};
use crate::error::{Error, ErrorKind, Result};
use crate::location::plain_file;
use crate::transaction::Access;

impl Backend {
    /// Copies the database as one read transaction sees it to `to`, where there may be nothing.
    ///
    /// The transaction is what ends the copy: a backup that lets go of the database between its
    /// steps starts again at each write of another connection. With a log it holds up no writer.
    pub(crate) fn copy_to(&self, to: &Path) -> Result<()> {
        if fs::symlink_metadata(to).is_ok() {
            return Err(taken());
        }
        let (mut own, mut pooled);
        // A connection of its own leaves the pool to its callers. A database in memory may be
        // its connection's alone, so it is read through the pool.
        let source = if plain_file(&self.path).is_some() {
            own = connect_read_only(&self.path, self.busy_timeout, "")?;
            &mut own
        } else {
            pooled = self.checkout()?;
            &mut *pooled
        };
        let snapshot = begin(source, Access::Read)?;
        // The first read is what fixes the snapshot, and waits for a lock as any read does.
        snapshot
            .query_row("SELECT count(*) FROM sqlite_schema", [], |_| Ok(()))
            .map_err(error)?;
        let part = Part::beside(to)?;
        write_pages(&snapshot, &part.0, self.busy_timeout)?;
        drop(snapshot);
        source.unchanged()?;
        part.put_at(to)
    }
}

/// Writes every page of `source` to the empty file at `to`.
fn write_pages(source: &Connection, to: &Path, busy_timeout: Duration) -> Result<()> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let mut copy = Connection::open_with_flags(to, flags).map_err(error)?;
    copy.busy_timeout(busy_timeout).map_err(error)?;
    let backup = Backup::new(source, &mut copy).map_err(error)?;
    let started = Instant::now();
    while backup.step(-1).map_err(error)? != StepResult::Done {
        if started.elapsed() >= busy_timeout {
            return Err(Error::new(
                ErrorKind::TimedOut,
                "the copy waited too long for a lock",
            ));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(backup);
    copy.close().map_err(|(_, failure)| error(failure))
}

/// A copy being made, beside the place it is for; removed when dropped, with what SQLite kept
/// beside it, unless it was put in its place.
struct Part(PathBuf);

impl Part {
    fn beside(to: &Path) -> Result<Self> {
        let mut name = to.as_os_str().to_owned();
        name.push(format!(
            ".{:016x}.part",
            RandomState::new().build_hasher().finish()
        ));
        let path = PathBuf::from(name);
        crate::private::create_new(&path).map_err(unmade)?;
        Ok(Self(path))
    }

    /// Gives the whole copy its name. The name is taken by an empty file first, which fails where
    /// there is something: a rename alone would replace it.
    fn put_at(self, to: &Path) -> Result<()> {
        crate::private::create_new(to).map_err(unmade)?;
        if let Err(failure) = rename(&self.0, to) {
            let _ = fs::remove_file(to);
            return Err(unmade(failure));
        }
        // The new name is on the disk once its folder is.
        #[cfg(unix)]
        {
            let folder = to.parent().filter(|folder| !folder.as_os_str().is_empty());
            if let Ok(folder) = fs::File::open(folder.unwrap_or(Path::new("."))) {
                let _ = folder.sync_all();
            }
        }
        Ok(())
    }
}

impl Drop for Part {
    fn drop(&mut self) {
        for suffix in ["", "-journal", "-wal", "-shm"] {
            let mut name = self.0.as_os_str().to_owned();
            name.push(suffix);
            let _ = fs::remove_file(name);
        }
    }
}

/// Renames, on Windows again for about a second while it is refused: a scanner that opens a file
/// just written holds up its rename.
fn rename(from: &Path, to: &Path) -> io::Result<()> {
    let mut wait = Duration::from_millis(2);
    loop {
        match fs::rename(from, to) {
            Err(failure)
                if cfg!(windows)
                    && failure.kind() == io::ErrorKind::PermissionDenied
                    && wait <= Duration::from_millis(512) =>
            {
                std::thread::sleep(wait);
                wait *= 2;
            }
            done => return done,
        }
    }
}

fn taken() -> Error {
    Error::new(
        ErrorKind::Conflict,
        "a copy is made where there is nothing, and there is something at its path",
    )
}

fn unmade(failure: io::Error) -> Error {
    let kind = match failure.kind() {
        io::ErrorKind::AlreadyExists => return taken(),
        io::ErrorKind::NotFound => ErrorKind::InvalidLocation,
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
            ErrorKind::PermissionDenied
        }
        _ => ErrorKind::Other,
    };
    Error::new(
        kind,
        format!("the file of the copy cannot be made: {failure}"),
    )
}
