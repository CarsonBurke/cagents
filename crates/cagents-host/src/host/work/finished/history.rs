//! Whether what only Git's own directory for a worktree knows is kept by
//! something else.
//!
//! The log of HEAD goes with the worktree, and may be all that still knows
//! a commit made on a detached HEAD, amended or reset away. Other files there
//! can be the only copy of something too.
use std::{
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    fs, io,
    os::unix::fs::FileTypeExt,
    path::{Path, PathBuf},
};

use crate::{
    host::work::removal::discards,
    process::{CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor},
    repository::RepositoryService,
    worktree_content::{merge_autostash, unfinished_operation},
};

/// The files in a worktree's own Git directory that are the only copy of
/// nothing worth keeping it for, or that something judges.
const KNOWN: [&str; 19] = [
    // Judged here, and by the inspection before a removal.
    "HEAD",
    "ORIG_HEAD",
    "REBASE_HEAD",
    "config.worktree",
    "index",
    "locked",
    "logs/HEAD",
    // Where it belongs, and which of its files are shown.
    "commondir",
    "gitdir",
    "info/sparse-checkout",
    // The removal's own at the second look. It can't begin while another
    // command holds this.
    "HEAD.lock",
    // What Git made of other commits in the last fetch or conflict.
    "AUTO_MERGE",
    "FETCH_HEAD",
    "MERGE_MODE",
    "MERGE_RR",
    // The last commit message, which Git leaves in place once it is used.
    "COMMIT_EDITMSG",
    "MERGE_MSG",
    "SQUASH_MSG",
    // What `scripts/cargo-offload` last sent to the build host.
    "cagents-offload-digests",
];

/// Refuses the worktree at `path` unless a branch, a tag or the default branch
/// holds every commit that its HEAD's log, ORIG_HEAD and REBASE_HEAD name. The
/// log has to be whole, from the worktree's creation to the commit it is on.
/// Nor may its Git directory hold anything that isn't [`KNOWN`], other than a
/// folder for discards with nothing in it that isn't settled or due to go.
///
/// A remote-tracking branch other than the default one holds nothing: a
/// pruning fetch drops it once it is deleted on the remote. Nor does a branch's
/// own log, which expires.
pub(super) fn ensure_held(path: &Path, cancellation: &CancellationToken) -> Result<(), String> {
    let git = crate::project_location::git_directories(path)
        .ok_or("Git's directory for it can't be read")?;
    if let Some(operation) = unfinished_operation(&git.private) {
        return Err(format!("a {operation} is in progress in it"));
    }
    if !matches!(merge_autostash(&git.private), Ok(None)) {
        return Err("it still holds changes that a merge set aside".into());
    }
    discards::ensure_none(path)?;
    let service = RepositoryService::system("git");
    let spent = cagents_source_control::Index::new(&service)
        .spent_discards(path)
        .map_err(|error| format!("what it keeps for Undo can't be read: {error}"))?;
    if let Some(name) = unknown_in(&git.private, Path::new(""), spent.as_deref())
        .map_err(|error| format!("Git's directory for it can't be read: {error}"))?
    {
        return Err(format!(
            "{} in Git's directory for it may be the only copy of something",
            name.display()
        ));
    }
    if let Some(name) = service
        .own_setting(&git.private, cancellation)
        .map_err(|error| format!("its settings can't be read: {error}"))?
    {
        return Err(format!("it alone has the setting {name}"));
    }
    let log = fs::read(git.private.join("logs/HEAD")).map_err(|error| {
        format!("Git's log of what was checked out in it can't be read: {error}")
    })?;
    let Log { mut commits, last } =
        parse(&log).ok_or("Git's log of what was checked out in it is incomplete")?;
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
    for name in ["ORIG_HEAD", "REBASE_HEAD"] {
        match fs::read(git.private.join(name)) {
            Ok(named) => {
                let first = named.split(u8::is_ascii_whitespace).next();
                let commit = first.and_then(id);
                commits.insert(commit.ok_or_else(|| format!("its {name} can't be read"))?);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("its {name} can't be read: {error}")),
        }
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

/// Whether `name` is a part of the index that `core.splitIndex` keeps apart.
/// Git reads it with the index, and fails without it.
fn is_shared_index(name: &Path) -> bool {
    name.to_str()
        .and_then(|name| name.strip_prefix("sharedindex."))
        .is_some_and(|hash| id(hash.as_bytes()).is_some())
}

/// Something in `folder` of the Git directory `private` that isn't [`KNOWN`] or
/// `spent`, by its path in there. Git leaves empty folders behind for refs and
/// logs, and for `core.fsmonitor`, whose process listens on a socket.
fn unknown_in(private: &Path, folder: &Path, spent: Option<&OsStr>) -> io::Result<Option<PathBuf>> {
    for entry in fs::read_dir(private.join(folder))? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let name = folder.join(entry.file_name());
        let unknown = if kind.is_dir()
            && ["fsmonitor--daemon", "info", "logs", "refs"]
                .iter()
                .any(|known| name.starts_with(known))
        {
            unknown_in(private, &name, spent)?
        } else {
            let known = if kind.is_socket() {
                name == Path::new("fsmonitor--daemon.ipc")
            } else {
                kind.is_dir() && spent.is_some_and(|spent| name == Path::new(spent))
                    || kind.is_file()
                        && (is_shared_index(&name)
                            || KNOWN.iter().any(|known| name == Path::new(known)))
            };
            (!known).then_some(name)
        };
        if unknown.is_some() {
            return Ok(unknown);
        }
    }
    Ok(None)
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
