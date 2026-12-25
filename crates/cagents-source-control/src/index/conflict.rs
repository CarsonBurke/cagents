//! Choosing one side of a conflicted path, and putting the conflict back.
//!
//! The file changes first and the index last, so that whatever stops this
//! half-way leaves the path in conflict. The file is moved away into the
//! recovery store, beside the conflict's index entries, and what takes its
//! place is moved there only while nothing is, so no write by anyone else is
//! ever replaced. Git's own way back, `--unresolve`, would also reopen a merge
//! committed since.

use super::*;
use crate::discard_recovery::{ConflictRecord, place};
use cagents::repository::{
    GitFileLock, IndexVersion, ProcessFailure, ResolveConflictRequest, ShownConflict,
    conflict::{ABSENT, NOT_A_FILE, fingerprint},
};

fn rejected(reason: String) -> MutationOutcome {
    MutationOutcome::NotApplied {
        failure: MutationFailure::Rejected { reason },
    }
}

fn looked_at_another(path: &RepoPath) -> MutationOutcome {
    rejected(format!(
        "{path} changed since you opened it. Look at it again, then choose"
    ))
}

/// `git update-index --index-info` input that leaves `path` with exactly
/// `entries`, some of the stages of `shown`.
fn index_info<'a>(
    path: &RepoPath,
    shown: &ShownConflict,
    entries: impl IntoIterator<Item = (u8, &'a IndexVersion)>,
) -> Vec<u8> {
    let entries = entries.into_iter().collect::<Vec<_>>();
    let width = stages(shown)
        .next()
        .map_or(40, |(_, version)| version.oid.as_str().len());
    let removal = format!("0 {}\t", "0".repeat(width));
    let mut input = Vec::new();
    for header in
        std::iter::once(removal).chain(entries.iter().map(|(stage, version)| {
            format!("{:o} {} {stage}\t", version.mode, version.oid.as_str())
        }))
    {
        input.extend_from_slice(header.as_bytes());
        input.extend_from_slice(path.as_bytes());
        input.push(0);
    }
    input
}

fn stages(shown: &ShownConflict) -> impl Iterator<Item = (u8, &IndexVersion)> {
    [(1, &shown.base), (2, &shown.ours), (3, &shown.theirs)]
        .into_iter()
        .filter_map(|(stage, version)| Some((stage, version.as_ref()?)))
}

impl<E: ProcessExecutor> Index<'_, E> {
    /// Makes the chosen side the file and its resolution, for the conflict
    /// that was shown and no other.
    pub fn resolve_conflict(
        &self,
        request: &ResolveConflictRequest,
        cancellation: &CancellationToken,
    ) -> Result<Discarded, RepositoryError> {
        self.resolve_conflict_in(request, None, cancellation)
    }

    #[allow(clippy::result_large_err)]
    pub(crate) fn resolve_conflict_in(
        &self,
        request: &ResolveConflictRequest,
        selected: Option<&Root>,
        cancellation: &CancellationToken,
    ) -> Result<Discarded, RepositoryError> {
        if !request.worktree.is_absolute() {
            return Err(
                ValidationError::InvalidWorktree(request.worktree.display().to_string()).into(),
            );
        }
        let ResolveConflictRequest { path, shown, .. } = request;
        let checkout = DiscardCheckout::open(&request.worktree, selected)?;
        checkout.validate_repository(self.repository, cancellation)?;
        let _protection = checkout.protect()?;
        let refused = |outcome| Ok(Discarded::nothing_saved(outcome));
        let mut index_lock = match checkout.lock_index() {
            Ok(lock) => lock,
            Err(reason) => return refused(rejected(reason)),
        };
        match self
            .repository
            .shown_conflict(checkout.root(), path, cancellation)?
        {
            None => return refused(rejected(format!("{path} is no longer in conflict"))),
            Some(now) if now != *shown => return refused(looked_at_another(path)),
            Some(_) => {}
        }
        let existing = match TrackedEntry::read(checkout.root(), path) {
            Ok(existing) => existing,
            Err(error) => return refused(rejected(format!("{path}: {error}"))),
        };
        let side = shown.side(request.keep);
        // `None` where the file stays as it is: a submodule's folder, or one
        // that took the deleted file's place.
        let existing = match (side, existing) {
            (Some(side), TrackedEntry::File { .. }) if side.mode == GITLINK_MODE => {
                return refused(rejected(format!(
                    "{path} is a submodule on that side and a file here; move the file away first"
                )));
            }
            (Some(side), _) if side.mode == GITLINK_MODE => None,
            (Some(_), TrackedEntry::Directory) => {
                return refused(rejected(format!(
                    "a folder has taken the place of {path}; move it away first"
                )));
            }
            (None, TrackedEntry::Directory) => None,
            (_, existing) => Some(existing),
        };

        let scratch =
            tempfile::tempdir().map_err(|error| ValidationError::Io(error.to_string()))?;
        let index = scratch.path().join("index");
        checkout.copy_index(&index)?;
        let recorded = match side {
            // Not `--index-info`, which would drop whatever is staged beneath
            // the path, or at one of the folders above it, to make room.
            Some(side) => {
                let mut entry = OsString::from(format!("{:o},{},", side.mode, side.oid.as_str()));
                entry.push(path.as_os_str());
                let arguments = ["--add".into(), "--cacheinfo".into(), entry];
                self.edit_copy(&checkout, &index, arguments, Vec::new(), cancellation)
            }
            None => self.edit_copy(
                &checkout,
                &index,
                INDEX_INFO.map(OsString::from),
                index_info(path, shown, None),
                cancellation,
            ),
        };
        if let Err(error) = recorded {
            let said = String::from_utf8_lossy(&error.stderr);
            return refused(rejected(
                if said.contains("both a file and as a directory") {
                    format!(
                        "{path} is staged as a folder as well as a file; unstage or resolve what \
                         is in the folder first"
                    )
                } else {
                    error.to_string()
                },
            ));
        }

        let record = ConflictRecord {
            shown: shown.clone(),
            keep: request.keep,
            file: existing.is_some(),
        };
        // The export needs the store's lock, and what is in it goes before
        // the batch is closed.
        let mut recovery = None;
        let changed = begin_recovery(&mut recovery, &checkout, path, &record)
            .map_err(rejected)
            .and_then(|(store, batch)| {
                let Some(existing) = &existing else {
                    return batch
                        .save_nothing(0)
                        .map_err(|error| rejected(unsaved(&error)));
                };
                let export = match side {
                    Some(_) => {
                        let git = checkout
                            .git(
                                self.repository,
                                &index,
                                &[PathSelection::new(path.clone())],
                                cancellation,
                            )
                            .map_err(|error| rejected(error.to_string()))?;
                        let paths = std::slice::from_ref(path);
                        let export = self
                            .export(&checkout, &git, &index, store, paths, cancellation)
                            .map_err(rejected)?;
                        Some(export)
                    }
                    None => None,
                };
                change_file(
                    &checkout,
                    path,
                    existing,
                    export.as_ref().map(|(_, export)| export),
                    shown,
                    &index_lock,
                    batch,
                    cancellation,
                )
            });
        if changed.is_ok() && existing.is_some() && side.is_some() {
            // Without this Git takes the file for changed until it next
            // compares it. It does that by itself, so a failure is no matter.
            let command = self
                .index_copy_command(&checkout, &index)
                .args(["add", "--refresh", "--"])
                .arg(path.as_os_str());
            let _ = self.repository.run_checked(&command, cancellation);
        }
        let mut failures = Vec::new();
        if let Err(mut outcome) = changed {
            if let (MutationOutcome::NotApplied { .. }, Some((_, batch))) =
                (&outcome, &mut recovery)
            {
                batch.abandon();
            }
            let recovery = finish_recovery(recovery, &mut failures);
            if let MutationOutcome::PartiallyApplied { failures: all, .. } = &mut outcome {
                all.append(&mut failures);
            }
            return Ok(Discarded {
                outcome,
                recovery,
                conflict: true,
            });
        }

        if let Err(reason) = index_lock.publish(&index) {
            if !record.file {
                if let Some((_, batch)) = &mut recovery {
                    batch.abandon();
                }
                finish_recovery(recovery, &mut failures);
                return refused(rejected(reason));
            }
            failures.push(MutationFailure::Path {
                path: path.clone(),
                reason: format!(
                    "the file was replaced but is still marked as in conflict: {reason}"
                ),
            });
        }
        let recovery = finish_recovery(recovery, &mut failures);
        Ok(Discarded {
            outcome: report_discard(vec![path.clone()], failures),
            recovery,
            conflict: true,
        })
    }

    /// Git on a private copy of the index. Locks and hooks belong to the real
    /// one.
    fn index_copy_command(&self, checkout: &DiscardCheckout, index: &Path) -> CommandSpec {
        self.repository
            .git_literal_mutation(
                checkout.root().path(),
                [
                    "-c",
                    "core.splitIndex=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                ],
            )
            .env("GIT_INDEX_FILE", index)
            .env("LC_ALL", "C")
    }

    fn edit_copy(
        &self,
        checkout: &DiscardCheckout,
        index: &Path,
        arguments: impl IntoIterator<Item = OsString>,
        input: Vec<u8>,
        cancellation: &CancellationToken,
    ) -> Result<(), ProcessFailure> {
        let command = self
            .index_copy_command(checkout, index)
            .arg("update-index")
            .args(arguments)
            .stdin(input);
        self.repository
            .run_checked(&command, cancellation)
            .map(|_| ())
    }

    /// Puts back the index entries a resolution replaced, unless the path or
    /// the merge has moved on. `index_lock` is taken anew afterwards: Git
    /// gives a lock's name to the index it publishes.
    pub(super) fn reopen_conflict(
        &self,
        checkout: &DiscardCheckout,
        record: &ConflictRecord,
        left: Option<&str>,
        path: &RepoPath,
        index_lock: &mut GitFileLock,
        cancellation: &CancellationToken,
    ) -> Result<(), String> {
        let root = checkout.root();
        let shown = &record.shown;
        if record.file {
            // Before the index, so that a file which can't be put back
            // doesn't leave the path in conflict without it.
            let now = fingerprint(root, path.as_path()).map_err(|error| error.to_string())?;
            if now != ABSENT && now != shown.file && Some(now.as_str()) != left {
                return Err(
                    "the file changed after the conflict was resolved; move or rename it, then \
                     undo again"
                        .into(),
                );
            }
        }
        let read = || {
            self.repository
                .resolved_conflict(root, path, cancellation)
                .map_err(|error| error.to_string())
        };
        let (staged, now) = read()?;
        if now.head != shown.head
            || now.operation != shown.operation
            || now.progress != shown.progress
            || now.applying != shown.applying
        {
            return Err(format!(
                "the {} has moved on since, so its conflict can't be opened again",
                shown
                    .operation
                    .map_or("branch", |operation| operation.noun())
            ));
        }
        let open = |staged: &Option<IndexVersion>, now: &ShownConflict| {
            staged.is_none() && stages(now).eq(stages(shown))
        };
        if open(&staged, &now) {
            // Never resolved, or opened again by an undo that was cut short.
            return Ok(());
        }
        if stages(&now).next().is_some() || staged.as_ref() != shown.side(record.keep) {
            return Err(
                "the file has been staged again since, so its conflict can't be opened again"
                    .into(),
            );
        }
        let scratch = tempfile::tempdir().map_err(|error| error.to_string())?;
        let index = scratch.path().join("index");
        checkout
            .copy_index(&index)
            .map_err(|error| error.to_string())?;
        self.edit_copy(
            checkout,
            &index,
            INDEX_INFO.map(OsString::from),
            index_info(path, shown, stages(shown)),
            cancellation,
        )
        .map_err(|error| error.to_string())?;
        index_lock.publish(&index)?;
        *index_lock = checkout.lock_index().map_err(|reason| {
            format!("the conflict is open again, but its file wasn't put back: {reason}")
        })?;
        // Another Git command may have come first.
        let (staged, now) = read()?;
        if !open(&staged, &now) {
            return Err(
                "the file was staged again while its conflict was being opened, so it was left as \
                 it is"
                    .into(),
            );
        }
        Ok(())
    }
}

const INDEX_INFO: [&str; 2] = ["-z", "--index-info"];

fn unsaved(error: &io::Error) -> String {
    format!("could not save the conflict for undo: {error}")
}

fn begin_recovery<'a>(
    recovery: &'a mut Option<(Store, Batch)>,
    checkout: &DiscardCheckout,
    path: &RepoPath,
    record: &ConflictRecord,
) -> Result<(&'a Store, &'a mut Batch), String> {
    let store = Store::open(checkout.root(), checkout.admin()).map_err(|error| unsaved(&error))?;
    let batch = store
        .begin_conflict(checkout.root(), path, record)
        .map_err(|error| unsaved(&error))?;
    let (store, batch) = recovery.insert((store, batch));
    Ok((&*store, batch))
}

/// Moves the file into `batch` and the one in `export`, if the side has any,
/// into its place. An error that isn't `NotApplied` left the file in `batch`.
#[allow(clippy::too_many_arguments, clippy::result_large_err)]
fn change_file(
    checkout: &DiscardCheckout,
    path: &RepoPath,
    existing: &TrackedEntry,
    export: Option<&Root>,
    shown: &ShownConflict,
    index_lock: &GitFileLock,
    batch: &mut Batch,
    cancellation: &CancellationToken,
) -> Result<(), MutationOutcome> {
    let root = checkout.root();
    let left = match export {
        Some(export) => fingerprint(export, path.as_path())
            .map_err(|error| rejected(format!("could not read what Git wrote: {error}")))?,
        None => ABSENT.to_owned(),
    };
    if left == NOT_A_FILE || (export.is_some() && left == ABSENT) {
        return Err(rejected(format!("Git could not write that side of {path}")));
    }
    batch
        .expect(&[(0, left)])
        .map_err(|error| rejected(unsaved(&error)))?;
    // Read after `existing`, to which `preserve` holds the file.
    match fingerprint(root, path.as_path()) {
        Ok(now) if now == shown.file => {}
        Ok(_) => return Err(looked_at_another(path)),
        Err(error) => return Err(rejected(error.to_string())),
    }
    checkout
        .check_locations()
        .map_err(|error| error.to_string())
        .and_then(|()| index_lock.check())
        .and_then(|()| {
            if cancellation.is_cancelled() {
                return Err("cancelled before the file was changed".to_owned());
            }
            Ok(())
        })
        .map_err(rejected)?;

    let kept = |reason: String| MutationOutcome::OutcomeUnknown {
        failure: MutationFailure::Path {
            path: path.clone(),
            reason,
        },
    };
    let taken = if let TrackedEntry::File {
        parent,
        name,
        metadata,
    } = existing
    {
        match batch.preserve(parent, name, 0, metadata) {
            Ok(None) => {}
            // Taken away, and neither complete nor returned.
            Ok(Some(reason)) => return Err(kept(reason)),
            Err(error) => {
                return Err(rejected(format!("could not take the file away: {error}")));
            }
        }
        true
    } else {
        batch
            .save(0, existing)
            .map_err(|error| rejected(unsaved(&error)))?;
        false
    };
    // What was taken, and not an earlier look, decides whether it is the file
    // that was shown.
    let changed = match batch.saved(0) {
        _ if !taken => Ok(()),
        Ok(saved) if saved == shown.file => Ok(()),
        Ok(_) => Err(looked_at_another(path)),
        Err(error) => Err(rejected(error.to_string())),
    }
    .and_then(|()| match export {
        Some(export) => place(export, root, path).map_err(|error| {
            rejected(format!(
                "could not put that side of {path} in place: {error}"
            ))
        }),
        None => {
            batch.prune_empty_parents(root, path);
            Ok(())
        }
    });
    let Err(outcome) = changed else {
        return Ok(());
    };
    if !taken {
        return Err(outcome);
    }
    match batch.put_back(root, 0, path) {
        Ok(()) => Err(outcome),
        Err(error) => Err(kept(format!(
            "the file could not be put back: {error}. It is kept for undo"
        ))),
    }
}

#[cfg(test)]
mod tests;
