//! The commits a worktree moved away from, by a reset, a rebase or leaving a
//! detached HEAD. Its own log of HEAD, which goes with it, may be all that
//! still knows them.
use super::{ContentError, Snapshot, checked, git_command, succeeded};
use crate::process::{CancellationToken, ProcessOutput};
use cagents_os::credentials::without_credentials;
use std::{
    collections::HashSet,
    ffi::{OsStr, OsString},
    io::{self, ErrorKind},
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
pub fn abandoned(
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
pub fn forget(
    repository: &Path,
    admin: &Path,
    snapshot: &Snapshot,
    cancellation: &CancellationToken,
) -> bool {
    let git = |arguments: &[&str]| checked(&git_command(repository).args(arguments), cancellation);
    let Ok(mut held) = logged(&admin.join("logs/HEAD")) else {
        return false;
    };
    // Git may be set to keep no log.
    let head = git_command(admin)
        .arg(git_directory(admin))
        .args(["rev-parse", "--verify", "HEAD"]);
    if let Ok(head) = checked(&head, cancellation) {
        held.insert(head.trim_ascii_end().to_vec());
    }
    git(&["rev-parse", &format!("{}^2^@", snapshot.oid)]).is_ok_and(|kept| {
        kept.trim_ascii_end()
            .split(|byte| *byte == b'\n')
            .all(|commit| held.contains(commit))
    }) && git(&["update-ref", "-d", &snapshot.refname, &snapshot.oid]).is_ok()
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
    let mut commits = logged(&admin.join("logs/HEAD"))?;
    let mut kept = HashSet::new();
    let head = std::fs::read(admin.join("HEAD")).map_err(|error| format!("HEAD: {error}"))?;
    if let Some(branch) = head.trim_ascii_end().strip_prefix(b"ref: ") {
        // What a reftable repository has there, whose logs are in its tables.
        if branch == b"refs/heads/.invalid" {
            return Err("the logs of a reftable repository can't be read".into());
        }
        let log = logged(&common.join("logs").join(OsStr::from_bytes(branch)));
        if stays {
            // Without its log, it keeps none of them.
            kept = log.unwrap_or_default();
        } else {
            commits.extend(log?);
        }
    }
    let mut revisions = Vec::new();
    for commit in &commits {
        revisions.extend_from_slice(commit);
        revisions.push(b'\n');
    }
    let mut named = revisions.clone();
    if admin.join("ORIG_HEAD").exists() {
        named.extend_from_slice(b"ORIG_HEAD\n");
    }
    for commit in &kept {
        revisions.push(b'^');
        revisions.extend_from_slice(commit);
        revisions.push(b'\n');
    }
    let keeping = crate::repository::RepositoryService::system("git")
        .keeping_revisions(repository, cancellation)
        .map_err(|error| error.to_string())?;
    let directory = git_directory(admin);
    let last = |commit_graph: bool| {
        let command = git_command(admin)
            .args([
                OsString::from("-c"),
                format!("core.commitGraph={commit_graph}").into(),
                directory.clone(),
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
            ])
            .args(keeping.clone())
            .stdin(revisions.clone())
            .env("LC_ALL", "C");
        let output = succeeded(&command, cancellation).map_err(|error| error.to_string())?;
        if let Some(complaint) = complaint(&output, |line| !is_dead_alternate(line)) {
            return Err(complaint);
        }
        Ok(last_of(&String::from_utf8_lossy(&output.stdout)))
    };
    let commits = match last(true) {
        Ok(none) if none.is_empty() => none,
        // The commit graph also lists commits that Git no longer has.
        _ => last(false)?,
    };
    let looked_up = git_command(admin)
        .args([directory.as_os_str(), OsStr::new("cat-file")])
        .arg("--batch-check")
        .stdin(named)
        .env("LC_ALL", "C");
    let found = succeeded(&looked_up, cancellation).map_err(|error| error.to_string())?;
    if found
        .stdout
        .split(|byte| *byte == b'\n')
        .any(|line| line.ends_with(b" missing"))
    {
        // What is missing may be where Git could not look.
        if let Some(complaint) = complaint(&found, |_| true) {
            return Err(complaint);
        }
        match ensure_packs_open(repository, common, cancellation) {
            // A repack replaces packs while they are read.
            Err(error) if error.kind() == ErrorKind::NotFound => {
                ensure_packs_open(repository, common, cancellation)
            }
            opened => opened,
        }
        .map_err(|error| error.to_string())?;
    }
    if commits.len() > LIMIT {
        return Err(format!(
            "there are {}, more than the {LIMIT} a snapshot keeps",
            commits.len()
        ));
    }
    Ok(commits)
}

/// What Git says it had to do without, though it answered, if that `matters`.
fn complaint(output: &ProcessOutput, matters: impl Fn(&str) -> bool) -> Option<String> {
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .find(|line| line.starts_with("error: ") && matters(line))
        .map(without_credentials)
}

/// Whether Git complains only that a repository this one borrows objects from
/// is gone. That matters once an object is missing.
fn is_dead_alternate(complaint: &str) -> bool {
    complaint.starts_with("error: unable to normalize alternate object path: ")
        || (complaint.starts_with("error: object directory ")
            && complaint.ends_with(" does not exist; check .git/objects/info/alternates"))
}

/// Git says nothing about a pack it can't open, and takes what is in there for
/// gone.
fn ensure_packs_open(
    repository: &Path,
    common: &Path,
    cancellation: &CancellationToken,
) -> io::Result<()> {
    let counted = checked(
        &git_command(repository).args(["count-objects", "-v"]),
        cancellation,
    )
    .map_err(io::Error::other)?;
    let borrowed = counted
        .split(|byte| *byte == b'\n')
        .filter_map(|line| line.strip_prefix(b"alternate: "))
        .map(|path| Path::new(OsStr::from_bytes(path)).to_owned());
    for objects in std::iter::once(common.join("objects")).chain(borrowed) {
        let failed = |path: &Path, error: io::Error| {
            io::Error::new(error.kind(), format!("{}: {error}", path.display()))
        };
        // Git quotes an unusual path, which then isn't found here.
        std::fs::metadata(&objects).map_err(|error| failed(&objects, error))?;
        let packs = objects.join("pack");
        let entries = match std::fs::read_dir(&packs) {
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            entries => entries.map_err(|error| failed(&packs, error))?,
        };
        for entry in entries {
            let path = entry.map_err(|error| failed(&packs, error))?.path();
            if path
                .extension()
                .is_some_and(|kind| kind == "idx" || kind == "pack")
            {
                for half in ["idx", "pack"].map(|kind| path.with_extension(kind)) {
                    std::fs::File::open(&half).map_err(|error| failed(&half, error))?;
                }
            }
        }
    }
    Ok(())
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

/// The commits that the worktree whose Git directory is `admin` was at, by its
/// own log.
pub fn been_at(admin: &Path) -> Result<HashSet<Vec<u8>>, String> {
    logged(&admin.join("logs/HEAD"))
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
