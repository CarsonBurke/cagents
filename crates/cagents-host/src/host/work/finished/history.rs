//! Whether the commits a worktree was ever on are kept by something else.
//!
//! Its own log of HEAD goes with the worktree, and may be all that still knows
//! a commit made on a detached HEAD, amended or reset away.
use std::{collections::BTreeSet, ffi::OsString, fs, io, path::Path};

use crate::{
    process::{CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor},
    repository::RepositoryService,
};

/// Refuses the worktree at `path` unless a branch, a tag or the default branch
/// holds every commit that its HEAD's log and its ORIG_HEAD name. The log has
/// to be whole, from the worktree's creation to the commit it is on.
///
/// A remote-tracking branch other than the default one holds nothing: a
/// pruning fetch drops it once it is deleted on the remote. Nor does a branch's
/// own log, which expires.
pub(super) fn ensure_held(path: &Path, cancellation: &CancellationToken) -> Result<(), String> {
    let git = crate::project_location::git_directories(path)
        .ok_or("Git's directory for it can't be read")?;
    // A merge that was given up can leave this, and nothing else shows it.
    match fs::symlink_metadata(git.private.join("MERGE_AUTOSTASH")) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        _ => return Err("it still holds changes that a merge set aside".into()),
    }
    let log = fs::read(git.private.join("logs/HEAD")).map_err(|error| {
        format!("Git's log of what was checked out in it can't be read: {error}")
    })?;
    let Log { mut commits, last } =
        parse(&log).ok_or("Git's log of what was checked out in it is incomplete")?;
    let service = RepositoryService::system("git");
    let run = |command: &CommandSpec| {
        SystemProcessExecutor
            .execute(command, cancellation)
            .and_then(|output| output.require_success(&command.program))
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            .map_err(|error| format!("its commits can't be read: {}", error.reported_detail()))
    };
    if run(&service.git_read(path, ["rev-parse", "--verify", "HEAD^{commit}"]))? != last {
        return Err("Git's log of what was checked out in it doesn't end at its commit".into());
    }
    match fs::read(git.private.join("ORIG_HEAD")) {
        Ok(original) => {
            let first = original.split(u8::is_ascii_whitespace).next();
            commits.insert(first.and_then(id).ok_or("its ORIG_HEAD can't be read")?);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("its ORIG_HEAD can't be read: {error}")),
    }
    let default = service
        .default_branch_ref(path, cancellation)
        .map_err(|error| error.to_string())?;
    // A commit that Git no longer has fails the command, so it stays then too.
    let lost = service
        .git_read(
            path,
            [
                "rev-list",
                "--max-count=1",
                "--stdin",
                "--not",
                "--glob=refs/heads/",
                "--glob=refs/tags/",
            ]
            .map(OsString::from)
            .into_iter()
            .chain(default.map(OsString::from)),
        )
        // A replacement would answer for a commit that isn't the same.
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .stdin(
            commits
                .into_iter()
                .fold(String::new(), |list, commit| list + &commit + "\n"),
        );
    let lost = run(&lost)?;
    if lost.is_empty() {
        return Ok(());
    }
    Err(format!(
        "commit {} was checked out in it and is on no branch or tag",
        lost.get(..12).unwrap_or(&lost)
    ))
}

/// What a whole log of HEAD says.
#[derive(Debug, PartialEq, Eq)]
struct Log {
    commits: BTreeSet<String>,
    /// The commit HEAD moved to last.
    last: String,
}

/// Reads a log of lines "<old> <new> <who> <when>\t<why>". `None` if a line is
/// damaged or one is missing: each begins at the commit the one before it ended
/// at, and the first at none.
fn parse(log: &[u8]) -> Option<Log> {
    let mut commits = BTreeSet::new();
    let mut last = None;
    for line in log.strip_suffix(b"\n")?.split(|byte| *byte == b'\n') {
        let mut ids = line.split(|byte| *byte == b' ').map(id);
        let (old, new) = (ids.next()??, ids.next()??);
        if last.as_ref().map_or(!is_none(&old), |last| *last != old) {
            return None;
        }
        if !is_none(&new) {
            commits.insert(new.clone());
        }
        last = Some(new);
    }
    last.map(|last| Log { commits, last })
}

/// The zeros Git writes where there is no commit.
fn is_none(id: &str) -> bool {
    id.bytes().all(|digit| digit == b'0')
}

fn id(field: &[u8]) -> Option<String> {
    (matches!(field.len(), 40 | 64) && field.iter().all(u8::is_ascii_hexdigit))
        .then(|| String::from_utf8_lossy(field).into_owned())
}

#[cfg(test)]
mod tests;
