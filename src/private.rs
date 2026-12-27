// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Files made for their owner alone.

use std::fs::OpenOptions;
use std::io;
use std::path::Path;

/// Makes an empty file at `path`, where there may be nothing yet, not even a link.
///
/// On Unix it is its owner's alone from the call that makes it. One the superuser makes in a
/// folder of another user is given to that user, who could not open it otherwise; where the
/// system refuses that, it stays the superuser's. Elsewhere it takes its folder's access list.
///
/// # Errors
///
/// `AlreadyExists` when anything is at `path`, and the system's own.
pub(crate) fn create_new(path: &Path) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let folder = match path.parent() {
            Some(folder) if !folder.as_os_str().is_empty() => folder,
            _ => Path::new("."),
        };
        if let (Ok(made), Ok(folder)) = (file.metadata(), std::fs::metadata(folder))
            && made.uid() == 0
            && folder.uid() != 0
        {
            let _ = std::os::unix::fs::fchown(&file, Some(folder.uid()), Some(folder.gid()));
        }
    }
    drop(file);
    Ok(())
}
