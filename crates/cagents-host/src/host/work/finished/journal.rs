//! What was deleted while nobody watched, for whoever finds a folder gone.
//! The daemon's own messages go nowhere in an ordinary start.
use std::{
    fmt::Display,
    fs::File,
    io::{self, Write},
    path::{Path, PathBuf},
};

/// The file's name in this instance's state directory.
const NAME: &str = "deleted-worktrees.log";

pub(super) fn path() -> io::Result<PathBuf> {
    Ok(crate::diagnostics::state_path()?.with_file_name(NAME))
}

/// Writes that the worktree at `path` is about to go, on the disk once this
/// returns.
pub(super) fn deleting(path: &Path, branch: &str, commit: &str) -> io::Result<()> {
    append(&self::path()?, |now| {
        format!("{now} deleting {path:?}, branch {branch:?}, last commit {commit}\n")
    })
}

/// Writes that the worktree at `path` was not deleted after all.
pub(super) fn failed(path: &Path, reason: &impl Display) -> io::Result<()> {
    let reason = reason.to_string();
    append(&self::path()?, |now| {
        format!("{now} could not delete {path:?}: {reason:?}\n")
    })
}

fn append(log: &Path, line: impl FnOnce(&str) -> String) -> io::Result<()> {
    let line = line(&format!("{:.0}", jiff::Timestamp::now()));
    let mut file = crate::secure_file::open_private_append_file(log)?;
    let length = file.metadata()?.len();
    if let Err(error) = file
        .write_all(line.as_bytes())
        .and_then(|()| file.sync_all())
    {
        // Half a line would run into the next one.
        let _ = file.set_len(length);
        return Err(error);
    }
    if length == 0
        && let Some(directory) = log.parent()
    {
        File::open(directory)?.sync_all()?;
    }
    Ok(())
}
