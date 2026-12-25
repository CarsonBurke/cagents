//! What was deleted while nobody watched, for whoever finds a folder gone.
//! The daemon's own messages go nowhere in an ordinary start.
use std::{
    fmt::Display,
    fs::File,
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
};

/// The file's name in this instance's state directory.
const NAME: &str = "deleted-worktrees.log";

pub(in crate::host::work) fn path() -> io::Result<PathBuf> {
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
    append(&self::path()?, |now| failure(now, path, &reason))
}

fn failure(now: &str, path: &Path, reason: &str) -> String {
    format!("{now} could not delete {path:?}: {reason:?}\n")
}

/// Writes that the worktree at `path`, on `commit`, is still there if the last
/// word of the `log` on it is that it is about to go, as when the daemon
/// stopped meanwhile.
pub(in crate::host::work) fn stayed(log: &Path, path: &Path, commit: &str) -> io::Result<()> {
    let lines = match File::open(log) {
        Ok(file) => BufReader::new(file).split(b'\n'),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let (deleting, failed) = (
        format!("deleting {path:?}, "),
        format!("could not delete {path:?}: "),
    );
    let mut going = false;
    for line in lines {
        let line = line?;
        let line = String::from_utf8_lossy(&line);
        // After when it was written.
        let said = line.split_once(' ').map_or("", |(_, said)| said);
        if said.starts_with(&deleting) {
            going = said.ends_with(&format!(", last commit {commit}"));
        } else if said.starts_with(&failed) {
            going = false;
        }
    }
    if going {
        let reason = "cagents stopped before it was gone, so it is still there";
        append(log, |now| failure(now, path, reason))?;
    }
    Ok(())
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
