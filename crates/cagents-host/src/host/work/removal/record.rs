//! What is left of a worktree that was deleted because it was finished: a
//! snapshot like any other removal's, which says so. It brings the worktree
//! back, tells the person's windows about it, and keeps the worktree from
//! being deleted again once it is back.
use std::{
    collections::HashSet,
    path::Path,
    time::{Duration, SystemTime},
};

use super::{Handle, SharedHost, branch, restore};
use crate::{
    process::{CancellationToken, ProcessExecutor, SystemProcessExecutor},
    repository::RepositoryService,
    work::{FinishedDeletion, Scope},
    worktree_content::SNAPSHOT_REFS,
};

/// The trailer of a snapshot that is such a record.
pub(super) const KEY: &str = "Cagents-Deleted";
/// How long ago a deletion may be and still be news.
const NEWS: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// The most that are told of, which one answer has room for.
const MOST: usize = 500;

struct Record {
    refname: String,
    at_unix_ms: u64,
    origin: restore::Origin,
}

/// Every record in `repository`, newest first.
fn records(repository: &Path, cancellation: &CancellationToken) -> Result<Vec<Record>, String> {
    let command = branch::git_read_command(repository)
        .args([
            "for-each-ref",
            &format!(
                "--format=%(refname)%00%(trailers:key={KEY},valueonly,separator=%x00)%00{}",
                "%(parent)%00%(subject)%00%(trailers:key=Cagents-Worktree,valueonly,separator=%x00)"
            ),
            SNAPSHOT_REFS,
        ])
        .output_limits(4 * 1024 * 1024, 64 * 1024);
    let output = SystemProcessExecutor
        .execute(&command, cancellation)
        .and_then(|output| output.require_success(&command.program))
        .map_err(|error| error.reported_detail())?;
    let mut records = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(parse)
        .collect::<Vec<_>>();
    records.sort_by_key(|record| std::cmp::Reverse(record.at_unix_ms));
    Ok(records)
}

fn parse(line: &str) -> Option<Record> {
    let mut fields = line.splitn(3, '\0');
    let refname = fields.next()?;
    fields.next().filter(|deleted| !deleted.is_empty())?;
    let origin = restore::parse_origin(fields.next()?)?;
    let (at, _) = refname.strip_prefix(SNAPSHOT_REFS)?.split_once('-')?;
    Some(Record {
        refname: refname.to_owned(),
        at_unix_ms: at.parse().ok()?,
        origin,
    })
}

/// Refuses to delete a finished worktree again: a person brought it back, and
/// nothing was committed there since. Refuses, too, where no record could say
/// which folder it was.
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
        record.origin.path == path && head.is_none_or(|head| head == record.origin.head)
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
    let since = now
        .checked_sub(NEWS)
        .and_then(|since| since.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map_or(0, |since| since.as_millis());
    let mut records = records(repository, cancellation)?;
    records.retain(|record| u128::from(record.at_unix_ms) >= since);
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
            snapshot: record.refname,
            at_unix_ms: record.at_unix_ms,
        })
        .collect())
}

#[cfg(test)]
mod tests;
