// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A file in WAL mode, read where SQLite cannot make the `-shm` it shares the log through.
//!
//! SQLite opens such a file as immutable: with no lock, and blind to a change. That is right only
//! while nothing waits beside the file and nobody writes to it, so both are looked at before a
//! read and after it.

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// A file as it was when it was opened as immutable.
#[derive(Debug)]
pub(super) struct Still {
    file: PathBuf,
    length: u64,
    modified: SystemTime,
}

impl Still {
    /// The file at `path` as it is, or `None` when a log or a journal beside it holds something.
    pub(super) fn of(path: &Path) -> io::Result<Option<Self>> {
        if length_beside(path, "-wal")? > 0 || length_beside(path, "-journal")? > 0 {
            return Ok(None);
        }
        let found = fs::metadata(path)?;
        Ok(Some(Self {
            file: path.to_owned(),
            length: found.len(),
            modified: found.modified()?,
        }))
    }

    /// Whether the file is as it was, with nothing waiting beside it.
    pub(super) fn holds(&self) -> bool {
        Self::of(&self.file).is_ok_and(|now| {
            now.is_some_and(|now| now.length == self.length && now.modified == self.modified)
        })
    }

    /// The SQLite URI filename that opens the file as immutable.
    pub(super) fn uri(&self) -> io::Result<String> {
        Ok(immutable(
            &std::path::absolute(&self.file)?.to_string_lossy(),
            cfg!(windows),
        ))
    }
}

/// The length of the file SQLite keeps beside `path` under `suffix`, 0 when there is none.
fn length_beside(path: &Path, suffix: &str) -> io::Result<u64> {
    let mut beside = path.as_os_str().to_owned();
    beside.push(suffix);
    match fs::metadata(beside) {
        Ok(found) => Ok(found.len()),
        Err(failure) if failure.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(failure) => Err(failure),
    }
}

/// The file SQLite opens at `path`, whose log is beside it: on Unix it follows links first.
pub(super) fn followed(path: &Path) -> PathBuf {
    let followed = cfg!(unix).then(|| fs::canonicalize(path).ok()).flatten();
    followed.unwrap_or_else(|| path.to_owned())
}

/// Whether the file holds nothing and its write-ahead log does. SQLite removes such a log unread,
/// on a connection that may only read too.
pub(super) fn is_only_a_log(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|found| found.len() == 0)
        && length_beside(path, "-wal").is_ok_and(|length| length > 0)
}

/// Whether the file's header says it is written through a log.
pub(super) fn keeps_a_log(path: &Path) -> bool {
    // https://www.sqlite.org/fileformat2.html, "File format version numbers".
    const READ_VERSION: usize = 19;
    let mut header = [0; READ_VERSION + 1];
    fs::File::open(path)
        .and_then(|mut file| file.read_exact(&mut header))
        .is_ok_and(|()| header[READ_VERSION] == 2)
}

/// `path`, which is absolute, as a URI with an empty authority.
fn immutable(path: &str, windows: bool) -> String {
    let mut uri = String::from("file://");
    if windows && !path.starts_with(['/', '\\']) {
        uri.push('/');
    }
    for character in path.chars() {
        match character {
            '\\' if windows => uri.push('/'),
            '%' | '?' | '#' => uri.push_str(&format!("%{:02X}", u32::from(character))),
            _ => uri.push(character),
        }
    }
    uri.push_str("?immutable=1");
    uri
}

#[cfg(test)]
mod tests {
    use super::immutable;

    #[test]
    fn a_path_is_written_so_that_sqlite_reads_the_same_path_back() {
        for (path, windows, uri) in [
            ("/srv/a b.db", false, "file:///srv/a b.db?immutable=1"),
            ("//srv/a.db", false, "file:////srv/a.db?immutable=1"),
            ("/srv/a\\b.db", false, "file:///srv/a\\b.db?immutable=1"),
            (
                "/a?b#c%20.db",
                false,
                "file:///a%3Fb%23c%2520.db?immutable=1",
            ),
            (r"C:\data\a.db", true, "file:///C:/data/a.db?immutable=1"),
            (
                r"\\host\share\a.db",
                true,
                "file:////host/share/a.db?immutable=1",
            ),
        ] {
            assert_eq!(immutable(path, windows), uri);
        }
    }
}
