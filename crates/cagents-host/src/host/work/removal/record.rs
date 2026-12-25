//! What is left of a worktree that was deleted because it was finished: a
//! snapshot like any other removal's, among refs of its own. It brings the
//! worktree back, tells the person's windows about it, and keeps the worktree
//! from being deleted again once it is back.
//!
//! It is written before the worktree goes. The record of a deletion that was
//! cut short is known by the worktree still being the very one it names.
use std::{collections::HashSet, io::ErrorKind, path::Path, time::SystemTime};

use super::{Handle, SharedHost, branch, restore};
use crate::{
    process::{CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor},
    project_location::{git_directories, worktree_identity},
    repository::RepositoryService,
    work::{FinishedDeletion, FinishedDeletions, Scope},
    worktree_content::{FINISHED_REFS, SNAPSHOT_REFS},
};

/// The most that are told of, which one answer has room for.
const MOST: usize = 500;

struct Record {
    /// Its ref below [`FINISHED_REFS`].
    name: String,
    oid: String,
    at_unix_ms: u64,
    /// The worktree's [`worktree_identity`], if it had one.
    identity: Option<String>,
    origin: restore::Origin,
}

impl Record {
    /// Whether the worktree never went: the one at its path isn't a later one.
    fn was_cut_short(&self) -> bool {
        self.identity.is_some() && self.identity == worktree_identity(&self.origin.path)
    }
}

fn run(command: &CommandSpec, cancellation: &CancellationToken) -> Result<Vec<u8>, String> {
    SystemProcessExecutor
        .execute(command, cancellation)
        .and_then(|output| output.require_success(&command.program))
        .map(|output| output.stdout)
        .map_err(|error| error.reported_detail())
}

/// Every record in `repository`, newest first.
fn records(repository: &Path, cancellation: &CancellationToken) -> Result<Vec<Record>, String> {
    let command = branch::git_read_command(repository)
        .args(restore::TRAILERS)
        .args([
            "for-each-ref",
            concat!(
                "--format=%(refname)%00%(objectname)%00",
                "%(trailers:key=Cagents-Worktree-Id,valueonly,separator=%x00)%00",
                "%(parent)%00%(subject)%00",
                "%(trailers:key=Cagents-Worktree,valueonly,separator=%x00)"
            ),
            FINISHED_REFS,
        ])
        .output_limits(4 * 1024 * 1024, 64 * 1024);
    let mut records = String::from_utf8_lossy(&run(&command, cancellation)?)
        .lines()
        .filter_map(parse)
        .collect::<Vec<_>>();
    records.sort_by_key(|record| std::cmp::Reverse(record.at_unix_ms));
    Ok(records)
}

fn parse(line: &str) -> Option<Record> {
    let mut fields = line.splitn(4, '\0');
    let name = fields.next()?.strip_prefix(FINISHED_REFS)?;
    let oid = fields.next()?;
    let identity = fields.next()?;
    Some(Record {
        name: name.to_owned(),
        oid: oid.to_owned(),
        at_unix_ms: name.split_once('-')?.0.parse().ok()?,
        identity: (!identity.is_empty()).then(|| identity.to_owned()),
        origin: restore::parse_origin(fields.next()?)?,
    })
}

/// Makes ordinary snapshots of the records of deletions that were cut short,
/// so that none is told of once a person deletes the worktree. What they hold
/// is kept.
pub(in crate::host::work) fn settle(
    repository: &Path,
    cancellation: &CancellationToken,
) -> Result<(), String> {
    for record in records(repository, cancellation)? {
        // In this order. Another daemon that is still at it holds the lock
        // from before it wrote the record until the worktree is gone or back.
        if !is_unlocked(&record.origin.path) || !record.was_cut_short() {
            continue;
        }
        let Record { name, oid, .. } = &record;
        let command = branch::git_command(repository)
            .args(["update-ref", "--stdin"])
            .stdin(format!(
                "create {SNAPSHOT_REFS}{name} {oid}\ndelete {FINISHED_REFS}{name} {oid}\n"
            ));
        run(&command, cancellation)?;
    }
    Ok(())
}

/// Whether the HEAD of the worktree at `path` can be read and isn't locked.
fn is_unlocked(path: &Path) -> bool {
    git_directories(path).is_some_and(|git| {
        let lock = git.private.join("HEAD.lock").symlink_metadata();
        lock.is_err_and(|error| error.kind() == ErrorKind::NotFound)
    })
}

/// Refuses to delete a finished worktree again: a person brought it back, and
/// nothing was committed there since. One that never went isn't back. Refuses,
/// too, where no record could say which folder it was.
pub(in crate::host::work) fn ensure_deletable(
    repository: &Path,
    path: &Path,
    head: Option<&str>,
    cancellation: &CancellationToken,
) -> Result<(), String> {
    let recordable = path.to_str().is_some_and(|path| {
        path.trim() == path && !path.contains(|c: char| c.is_control() || c == '\u{fffd}')
    });
    if !recordable {
        return Err("its path has characters that no snapshot can keep".into());
    }
    let again = records(repository, cancellation)?.iter().any(|record| {
        record.origin.path == path
            && head.is_none_or(|head| head == record.origin.head)
            && !record.was_cut_short()
    });
    if again {
        return Err("it was deleted before and is back".into());
    }
    Ok(())
}

impl Handle {
    /// The worktrees deleted lately because they were finished, newest first,
    /// but for those that are back. A project that can't be read hides no
    /// other.
    pub(in crate::host) fn finished_deletions(
        &self,
        host: &SharedHost,
        scope: &Scope,
    ) -> Result<Vec<FinishedDeletion>, String> {
        let mut deletions = Vec::new();
        for project in self.resolve(host, scope)? {
            match news(&project.repository, SystemTime::now(), &self.0.cancellation) {
                Ok(found) => deletions.extend(found),
                Err(error) => tracing::warn!(
                    project = %project.repository.display(),
                    %error,
                    "could not read which finished worktrees were deleted"
                ),
            }
        }
        deletions.sort_by_key(|deletion| std::cmp::Reverse(deletion.at_unix_ms));
        deletions.truncate(MOST);
        Ok(deletions)
    }
}

fn news(
    repository: &Path,
    now: SystemTime,
    cancellation: &CancellationToken,
) -> Result<Vec<FinishedDeletion>, String> {
    let now = now
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |now| now.as_millis());
    let since = now.saturating_sub(FinishedDeletions::NEWS_MS.into());
    let mut records = records(repository, cancellation)?;
    records.retain(|record| u128::from(record.at_unix_ms) >= since);
    // One from while the clock was ahead isn't the latest of its worktree if
    // there is another.
    records.sort_by_key(|record| u128::from(record.at_unix_ms) > now);
    if records.is_empty() {
        return Ok(Vec::new());
    }
    // One that is still there was put back, by a person or because its
    // deletion was cut short.
    let mut told = RepositoryService::system("git")
        .list_worktrees(repository, cancellation)
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|worktree| worktree.path)
        .collect::<HashSet<_>>();
    Ok(records
        .into_iter()
        .filter(|record| told.insert(record.origin.path.clone()))
        .map(|record| FinishedDeletion {
            project: repository.to_owned(),
            path: record.origin.path,
            branch: record.origin.branch,
            snapshot: format!("{FINISHED_REFS}{}", record.name),
            at_unix_ms: record.at_unix_ms,
        })
        .collect())
}

#[cfg(test)]
mod tests;
