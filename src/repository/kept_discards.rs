//! Files discarded in a worktree and kept for Undo in Git's own directory for
//! it, which go with that. Source control puts them there and takes them back.

use std::{
    ffi::OsStr,
    fs, io,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

/// Begins the name of a user's store, before their number.
pub const STORE: &str = ".cagents-discard-";
/// Begins the name of what one discard took, in the store.
pub const BATCH: &str = "discard-";
/// What a batch holds besides an entry for each path: which paths it took, that
/// it isn't over yet, what Git left in their place, and that the person no
/// longer wants its undo offered.
pub const MANIFEST: &str = "original-paths";
pub const PENDING: &str = "pending";
pub const LEFT: &str = "left-by-git";
pub const DISMISSED: &str = "dismissed";

/// A store in Git's directory `admin` that still holds a file, whoever put it
/// there.
pub fn find(admin: &Path) -> io::Result<Option<PathBuf>> {
    let begins = |name: &OsStr, with: &str| name.as_bytes().starts_with(with.as_bytes());
    for store in fs::read_dir(admin)? {
        let store = store?;
        if !begins(&store.file_name(), STORE) {
            continue;
        }
        for batch in fs::read_dir(store.path())? {
            let batch = batch?;
            if !begins(&batch.file_name(), BATCH) {
                continue;
            }
            for entry in fs::read_dir(batch.path())? {
                let name = entry?.file_name();
                if ![MANIFEST, PENDING, LEFT, DISMISSED]
                    .iter()
                    .any(|own| name == *own)
                {
                    return Ok(Some(store.path()));
                }
            }
        }
    }
    Ok(None)
}
