//! The commits a worktree moved away from, by a reset, a rebase or leaving a
//! detached HEAD. Its own log of HEAD, which goes with it, may be all that
//! still knows them.
use super::{ContentError, Git, SNAPSHOT_REFS};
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
    find(repository, common, admin, stays, cancellation).map_err(ContentError::Abandoned)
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
    let mut directory = OsString::from("--git-dir=");
    directory.push(admin);
    let command = git
        .command([directory])
        .args([
            "rev-list",
            "--parents",
            // One that Git already dropped can't be kept any more. Nor need
            // there be an ORIG_HEAD, or a commit on HEAD.
            "--ignore-missing",
            "--stdin",
            "ORIG_HEAD",
            "--not",
            "HEAD",
            "--branches",
            "--tags",
        ])
        .arg(format!("--glob={SNAPSHOT_REFS}"))
        .args(default)
        .stdin(revisions);
    let output = git.checked(&command).map_err(|error| error.to_string())?;
    let output = String::from_utf8_lossy(&output);
    let mut commits = Vec::new();
    let mut parents = HashSet::new();
    for line in output.lines() {
        let mut ids = line.split(' ');
        commits.extend(ids.next());
        parents.extend(ids);
    }
    commits.retain(|commit| !parents.contains(commit));
    if commits.len() > LIMIT {
        return Err(format!(
            "there are {}, more than the {LIMIT} a snapshot keeps",
            commits.len()
        ));
    }
    Ok(commits.into_iter().map(str::to_owned).collect())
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
    // "<old> <new> <who> <when>\t<why>"
    for line in lines.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let mut ids = line.split(|byte| *byte == b' ');
        for _ in 0..2 {
            let id = ids
                .next()
                .filter(|id| matches!(id.len(), 40 | 64) && id.iter().all(u8::is_ascii_hexdigit))
                .ok_or_else(|| failed(&"a line of it is damaged"))?;
            // The commit before the first one.
            if id.iter().any(|digit| *digit != b'0') {
                commits.insert(id.to_vec());
            }
        }
    }
    Ok(commits)
}
