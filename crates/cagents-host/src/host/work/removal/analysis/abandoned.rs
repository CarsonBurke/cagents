//! The commits a worktree moved away from, by a reset, a rebase or leaving a
//! detached HEAD. Its own log of HEAD, which goes with it, may be all that
//! still knows them.
use super::{ContentError, Git, Snapshot, kept_snapshots};
use crate::process::CancellationToken;
use std::{
    collections::HashSet,
    ffi::{OsStr, OsString},
    io::ErrorKind,
    os::unix::ffi::OsStrExt,
    path::Path,
};

/// A snapshot has each of them as a parent. So many are nobody's lost work,
/// and need a person to look.
const LIMIT: usize = 1000;

/// The commits that go with the worktree whose Git directory is `admin`, as
/// far as neither HEAD, a branch, a tag, the default branch nor a snapshot
/// reaches them. It names the last ones, whose ancestors include the rest.
///
/// A branch that `stays` keeps its own log, and with it what it moved away
/// from. One that goes takes that along.
pub(in super::super) fn abandoned(
    repository: &Path,
    common: &Path,
    admin: &Path,
    stays: bool,
    cancellation: &CancellationToken,
) -> Result<Vec<String>, ContentError> {
    find(repository, common, admin, stays, cancellation).map_err(|reason| {
        if cancellation.is_cancelled() {
            ContentError::Cancelled
        } else {
            ContentError::Abandoned(reason)
        }
    })
}

/// Deletes the snapshot of a removal that failed, which holds nothing but
/// commits, if the worktree at `admin` still has each of them, as its HEAD or
/// in the log of it. Otherwise it stays.
pub(in super::super) fn forget(
    repository: &Path,
    admin: &Path,
    snapshot: &Snapshot,
    cancellation: &CancellationToken,
) -> bool {
    let git = Git {
        worktree: repository,
        index: None,
        quarantine: None,
        cancellation,
    };
    let Ok(mut held) = logged(&admin.join("logs/HEAD")) else {
        return false;
    };
    // Git may be set to keep no log.
    let head = Git {
        worktree: admin,
        ..git
    }
    .read([
        git_directory(admin),
        "rev-parse".into(),
        "--verify".into(),
        "HEAD".into(),
    ]);
    if let Ok(head) = head {
        held.insert(head.trim_ascii_end().to_vec());
    }
    git.read(["rev-parse", &format!("{}^2^@", snapshot.oid)])
        .is_ok_and(|kept| {
            kept.trim_ascii_end()
                .split(|byte| *byte == b'\n')
                .all(|commit| held.contains(commit))
        })
        && git
            .read(["update-ref", "-d", &snapshot.refname, &snapshot.oid])
            .is_ok()
}

fn git_directory(admin: &Path) -> OsString {
    let mut argument = OsString::from("--git-dir=");
    argument.push(admin);
    argument
}

fn find(
    repository: &Path,
    common: &Path,
    admin: &Path,
    stays: bool,
    cancellation: &CancellationToken,
) -> Result<Vec<String>, String> {
    let mut revisions = Vec::new();
    for commit in logged(&admin.join("logs/HEAD"))? {
        revisions.extend_from_slice(&commit);
        revisions.push(b'\n');
    }
    let head = std::fs::read(admin.join("HEAD")).map_err(|error| format!("HEAD: {error}"))?;
    if let Some(branch) = head.trim_ascii_end().strip_prefix(b"ref: ") {
        let log = logged(&common.join("logs").join(OsStr::from_bytes(branch)));
        // Without its log, a branch that stays keeps none of them.
        let commits = if stays { log.unwrap_or_default() } else { log? };
        for commit in commits {
            if stays {
                revisions.push(b'^');
            }
            revisions.extend_from_slice(&commit);
            revisions.push(b'\n');
        }
    }
    let default = crate::repository::RepositoryService::system("git")
        .default_branch_ref(repository, cancellation)
        .map_err(|error| error.to_string())?;
    let git = Git {
        worktree: admin,
        index: None,
        quarantine: None,
        cancellation,
    };
    let snapshots = kept_snapshots(
        &Git {
            worktree: repository,
            ..git
        },
        None,
    )
    .map_err(|error| error.to_string())?;
    for snapshot in snapshots {
        revisions.extend_from_slice(format!("^{snapshot}\n").as_bytes());
    }
    let last = |commit_graph: bool| {
        let command = git
            .command([
                OsString::from("-c"),
                format!("core.commitGraph={commit_graph}").into(),
                git_directory(admin),
            ])
            .args([
                "rev-list",
                "--parents",
                // One that Git already dropped can't be kept any more. Nor
                // need there be an ORIG_HEAD, or a commit on HEAD.
                "--ignore-missing",
                "--stdin",
                "ORIG_HEAD",
                "--not",
                "HEAD",
                "--branches",
                "--tags",
            ])
            .args(default.clone())
            .stdin(revisions.clone());
        git.checked(&command)
            .map(|listed| last_of(&String::from_utf8_lossy(&listed)))
            .map_err(|error| error.to_string())
    };
    let commits = match last(true) {
        Ok(none) if none.is_empty() => none,
        // The commit graph also lists commits that Git no longer has.
        _ => last(false)?,
    };
    if commits.len() > LIMIT {
        return Err(format!(
            "there are {}, more than the {LIMIT} a snapshot keeps",
            commits.len()
        ));
    }
    Ok(commits)
}

/// Those of the commits `listed` with their parents that are nobody's parent.
fn last_of(listed: &str) -> Vec<String> {
    let mut commits = Vec::new();
    let mut parents = HashSet::new();
    for line in listed.lines() {
        let mut ids = line.split(' ');
        commits.extend(ids.next());
        parents.extend(ids);
    }
    commits.retain(|commit| !parents.contains(commit));
    commits.into_iter().map(str::to_owned).collect()
}

/// Every commit a ref's `log` names, or none without one.
fn logged(log: &Path) -> Result<HashSet<Vec<u8>>, String> {
    let failed = |reason: &dyn std::fmt::Display| format!("{}: {reason}", log.display());
    let lines = match std::fs::read(log) {
        Ok(lines) => lines,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(HashSet::new()),
        Err(error) => return Err(failed(&error)),
    };
    let mut commits = HashSet::new();
    for line in lines.split_inclusive(|byte| *byte == b'\n') {
        // A crash can leave zeros at the end, where a later line follows them,
        // or cut the last line short.
        let zeros = line.iter().take_while(|byte| **byte == 0).count();
        let line = &line[zeros..];
        let Some(whole) = line.strip_suffix(b"\n") else {
            commits.extend(ids(line).into_iter().flatten().map(<[u8]>::to_vec));
            continue;
        };
        if !whole.is_empty() {
            let ids = ids(whole).ok_or_else(|| failed(&"a line of it is damaged"))?;
            commits.extend(ids.map(<[u8]>::to_vec));
        }
    }
    // Stands for the commit before the first one.
    commits.retain(|commit| commit.iter().any(|digit| *digit != b'0'));
    Ok(commits)
}

/// The commits that a log's line, "<old> <new> <who> <when>\t<why>", names.
fn ids(line: &[u8]) -> Option<[&[u8]; 2]> {
    let mut ids = line.split(|byte| *byte == b' ');
    let mut id = || {
        ids.next()
            .filter(|id| matches!(id.len(), 40 | 64) && id.iter().all(u8::is_ascii_hexdigit))
    };
    Some([id()?, id()?])
}
