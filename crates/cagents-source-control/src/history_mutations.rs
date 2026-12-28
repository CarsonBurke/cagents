//! Commits and stopped Git operations for local and device checkouts.

use crate::{abort_snapshot, replaced_folders};
use cagents::{
    repository::{
        AbortedOperation, CancellationToken, CommandSpec, CommitOutcome, CommitRequest, HeadState,
        MutationFailure, MutationOutcome, MutationScope, Oid, OperationKind, ProcessExecutor,
        RepositoryError, RepositoryService, ShownCheckout, ShownStep, ValidationError, git_failure,
        repository_warning,
    },
    worktree_cleanup,
};
use std::{ffi::OsString, fs, path::Path};

#[cfg(test)]
mod tests;

fn it_or_them(count: usize) -> &'static str {
    if count == 1 { "it" } else { "them" }
}

/// Writes local history using the checkout's configured Git executor.
pub struct HistoryMutations<'a, E> {
    repository: &'a RepositoryService<E>,
}

impl<'a, E: ProcessExecutor> HistoryMutations<'a, E> {
    pub fn new(repository: &'a RepositoryService<E>) -> Self {
        Self { repository }
    }

    pub fn commit_command(&self, request: &CommitRequest) -> Result<CommandSpec, ValidationError> {
        if request.message.trim().is_empty() {
            return Err(ValidationError::EmptyCommitMessage);
        }
        let command = self
            .repository
            .git_mutation(
                &request.worktree,
                // The message travels on stdin so that no length limit,
                // quoting rule, or temporary file is involved.
                //
                // `whitespace`, not `strip`, and for the same reason Git itself
                // defaults `--file` to it: `strip` removes every line beginning
                // with `core.commentChar`, which is what an editor session
                // needs and is silent data loss for a message that was never in
                // an editor. A message beginning `#42 fix the thing` would be
                // committed without its first line, and one written entirely in
                // such lines would be committed as empty.
                ["commit", "--file=-", "--cleanup=whitespace"],
            )
            .stdin(request.message.clone().into_bytes());
        Ok(self.repository.running_hooks(command))
    }

    /// Abandons the operation the worktree stopped in, restoring what it
    /// held before the operation began. Saves a `refs/cagents/snapshots/`
    /// snapshot first so the user's edits can be restored afterwards, deleted
    /// only if `HEAD` holds the same. If the snapshot fails, or Git would
    /// delete something it can't hold, nothing is changed. Files inside
    /// submodules are left as they are.
    ///
    /// `expected` is the operation the user saw; a worktree that has since
    /// moved on to a different one, or finished, is refused rather than
    /// having whatever it is in now abandoned.
    pub fn abort_operation(
        &self,
        worktree: &Path,
        expected: OperationKind,
        cancellation: &CancellationToken,
    ) -> Result<AbortedOperation, RepositoryError> {
        let _protection = worktree_cleanup::protect(worktree)
            .map_err(|error| ValidationError::Io(error.to_string()))?;
        let unsaved = |outcome| AbortedOperation {
            outcome,
            snapshot: None,
            restorable_files: 0,
            conflicted: Vec::new(),
        };
        let refused = |reason| {
            unsaved(MutationOutcome::NotApplied {
                failure: MutationFailure::Rejected { reason },
            })
        };
        if let Some(refusal) = self.operation_refusal(worktree, expected, cancellation)? {
            return Ok(unsaved(refusal));
        }
        let Some(begun_at) =
            replaced_folders::begun_at(self.repository, worktree, expected, cancellation)?
        else {
            return Ok(refused(
                "There is no commit to go back to, so nothing was aborted.".to_owned(),
            ));
        };
        let autostash =
            replaced_folders::autostash(self.repository, worktree, expected, cancellation)?;
        let files = replaced_folders::put_back_by_abort(
            self.repository,
            worktree,
            expected,
            &begun_at,
            cancellation,
        )?;
        let stashed = match &autostash {
            Some(autostash) => replaced_folders::put_back_by_autostash(
                self.repository,
                worktree,
                autostash,
                cancellation,
            )?,
            None => Vec::new(),
        };
        for files in [&files, &stashed] {
            if let Some(refusal) = replaced_folders::refusal(
                self.repository,
                worktree,
                "Aborting",
                files,
                cancellation,
            )? {
                return Ok(unsaved(refusal));
            }
        }
        let saved = match abort_snapshot::save(
            self.repository,
            worktree,
            expected,
            &begun_at,
            cancellation,
        ) {
            Ok(saved) => saved,
            Err(error) => {
                return Ok(refused(format!(
                    "Couldn't save a snapshot of the worktree before aborting, so nothing was changed: {error}"
                )));
            }
        };
        let is_unchanged = |cancellation: &CancellationToken| {
            abort_snapshot::is_unchanged(self.repository, worktree, &saved, cancellation)
        };
        // Whoever else writes here may have done so since, so what the
        // snapshot lacks is looked for last.
        let refusal = || {
            if !is_unchanged(cancellation)? {
                return Ok(Some(
                    "Files changed while they were being saved, so nothing was aborted. Try again."
                        .to_owned(),
                ));
            }
            let in_the_way = |files| {
                replaced_folders::untracked_in_the_way(
                    self.repository,
                    worktree,
                    files,
                    cancellation,
                )
                .map_err(|error| error.to_string())
            };
            let mut untracked = in_the_way(&files)?;
            let mut stops_autostash = in_the_way(&stashed)?;
            untracked.extend(
                replaced_folders::ignored(
                    self.repository,
                    worktree,
                    &stops_autostash,
                    cancellation,
                )
                .map_err(|error| error.to_string())?,
            );
            stops_autostash.retain(|path| !untracked.contains(path));
            if !untracked.is_empty() {
                let (them, untracked) = (it_or_them(untracked.len()), Vec::from_iter(untracked));
                return Ok(Some(format!(
                    "Aborting would delete {}, which Git doesn't track. Move {them} away first.",
                    abort_snapshot::format_paths(&untracked)
                )));
            }
            if !stops_autostash.is_empty() {
                return Ok(Some(format!(
                    "Aborting couldn't put back the changes that Git stashed when the {} began over {}, which it doesn't track. Move {} away first.",
                    expected.noun(),
                    abort_snapshot::format_paths(&Vec::from_iter(stops_autostash.iter().cloned())),
                    it_or_them(stops_autostash.len())
                )));
            }
            let filtered = abort_snapshot::kept_out_of_git(
                self.repository,
                worktree,
                expected,
                &begun_at,
                autostash.as_ref(),
                &saved,
                cancellation,
            )?;
            Ok::<_, String>((!filtered.is_empty()).then(|| {
                format!(
                    "Aborting would lose what a Git filter leaves out of {}. Move {} away first.",
                    abort_snapshot::format_paths(&filtered),
                    it_or_them(filtered.len())
                )
            }))
        };
        let refusal = refusal().unwrap_or_else(|error| {
            Some(format!(
                "Couldn't check the snapshot of the worktree before aborting, so nothing was changed: {error}"
            ))
        });
        if let Some(reason) = refusal {
            abort_snapshot::forget(self.repository, worktree, &saved.snapshot);
            return Ok(refused(reason));
        }
        // The snapshot has only the commit a submodule is at, so Git must not
        // reset the files in it, as this setting makes it do.
        let command = self.repository.git_mutation(
            worktree,
            [
                "-c",
                "submodule.recurse=false",
                expected.command(),
                "--abort",
            ],
        );
        let outcome = match self.repository.run_mutation(
            &command,
            Vec::new(),
            MutationScope::AllOrNothing,
            cancellation,
        ) {
            // Git puts files back before it does what can still fail, such as
            // moving `HEAD`.
            MutationOutcome::NotApplied {
                failure: MutationFailure::Process(failure),
            } if failure.started && !is_unchanged(&CancellationToken::new()).unwrap_or(false) => {
                MutationOutcome::OutcomeUnknown {
                    failure: MutationFailure::Process(failure),
                }
            }
            outcome => outcome,
        };
        if saved.holds_nothing || matches!(outcome, MutationOutcome::NotApplied { .. }) {
            abort_snapshot::forget(self.repository, worktree, &saved.snapshot);
            return Ok(unsaved(outcome));
        }
        Ok(AbortedOperation {
            outcome,
            snapshot: Some(saved.snapshot),
            restorable_files: saved.restorable_files,
            conflicted: saved.conflicted,
        })
    }

    /// Restores uncommitted changes saved in `snapshot` before an abort.
    pub fn restore_abort_snapshot(
        &self,
        worktree: &Path,
        snapshot: &str,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        abort_snapshot::restore(self.repository, worktree, snapshot, cancellation)
    }

    /// Resumes the operation the worktree stopped in, once its conflicts are
    /// resolved and staged: `git <operation> --continue`, which commits the
    /// staged step and applies the rest.
    ///
    /// Git asks an editor for the message of the step it commits, and there
    /// is no terminal to show one in. The editor given instead writes
    /// `message` once, when there is one, so the first commit records what
    /// the user wrote and any later step, such as a `reword`, keeps the
    /// message Git prepared for it.
    ///
    /// A Continue that stops at the next step's conflict exits non-zero, yet
    /// the operation has moved on: that is progress, and is reported as
    /// applied rather than as a failure.
    ///
    /// `shown`, if given, is the step the person saw and wrote `message` for.
    /// An operation that has gone on to another since is left alone.
    pub fn continue_operation(
        &self,
        worktree: &Path,
        expected: OperationKind,
        shown: Option<&ShownStep>,
        message: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        let _protection = worktree_cleanup::protect(worktree)
            .map_err(|error| ValidationError::Io(error.to_string()))?;
        if let Some(refusal) = self.operation_refusal(worktree, expected, cancellation)? {
            return Ok(refusal);
        }
        if let Some(shown) = shown {
            let progress = self.repository.operation_progress(worktree, cancellation)?;
            let head = self.repository.resolve_head(worktree, cancellation)?;
            if shown.progress != progress
                || (shown.head.is_some() && shown.head.as_deref() != head.as_ref().map(Oid::as_str))
            {
                return Ok(MutationOutcome::NotApplied {
                    failure: MutationFailure::Rejected {
                        reason: format!(
                            "The {} has moved on since. Look at the step it is at now, then continue.",
                            expected.noun()
                        ),
                    },
                });
            }
        }
        let files = replaced_folders::written_by_later_steps(
            self.repository,
            worktree,
            expected,
            cancellation,
        )?;
        if let Some(refusal) = replaced_folders::refusal(
            self.repository,
            worktree,
            "Continuing",
            &files,
            cancellation,
        )? {
            return Ok(refusal);
        }
        // The message goes to the first commit Git opens an editor for,
        // which is this step's only when something is staged for it. With
        // nothing staged Git commits nothing here, or drops the step, and
        // the first editor would be a later reword or squash step's.
        let message = match message
            .map(str::trim_end)
            .filter(|message| !message.is_empty())
        {
            Some(message) if self.repository.has_staged_changes(worktree, cancellation)? => {
                Some(message)
            }
            _ => None,
        };
        let staging = message
            .map(|message| -> Result<_, RepositoryError> {
                let directory =
                    tempfile::tempdir().map_err(|error| ValidationError::Io(error.to_string()))?;
                let path = directory.path().join("message");
                fs::write(&path, format!("{message}\n"))
                    .map_err(|error| ValidationError::Io(error.to_string()))?;
                Ok((directory, path))
            })
            .transpose()?;
        let mut command = self
            .repository
            .git_mutation(worktree, [expected.command(), "--continue"])
            .env("GIT_SEQUENCE_EDITOR", "true");
        command = match &staging {
            // Git runs an editor containing shell syntax as `sh -c '<editor>
            // "$@"'`, so `$1` is the file it asks to have edited.
            Some((_, path)) => command
                .env(
                    "GIT_EDITOR",
                    r#"m=$CAGENTS_CONTINUE_MESSAGE; if test -f "$m"; then mv -f "$m" "$1"; fi; :"#,
                )
                .env("CAGENTS_CONTINUE_MESSAGE", path.as_os_str()),
            None => command.env("GIT_EDITOR", "true"),
        };
        self.run_step(worktree, command, cancellation)
    }

    /// Drops the step a cherry-pick, revert or rebase stopped at and goes on
    /// with the rest: `git <operation> --skip`. This is how a pick whose
    /// changes are already present, so that nothing is left to commit, is
    /// concluded; Git refuses to commit it empty.
    ///
    /// Git resets the index and, in a rebase, the files with it. Skipping is
    /// for a step with nothing left in it, so one that has something by now,
    /// from an edit or as another step stopped at its conflicts, is refused.
    pub fn skip_operation(
        &self,
        worktree: &Path,
        expected: OperationKind,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        let _protection = worktree_cleanup::protect(worktree)
            .map_err(|error| ValidationError::Io(error.to_string()))?;
        if expected == OperationKind::Merge {
            return Ok(MutationOutcome::NotApplied {
                failure: MutationFailure::Rejected {
                    reason: "a merge has no step to skip".into(),
                },
            });
        }
        if let Some(refusal) = self.operation_refusal(worktree, expected, cancellation)? {
            return Ok(refusal);
        }
        if self.skipping_loses_changes(worktree, expected, cancellation)? {
            return Ok(MutationOutcome::NotApplied {
                failure: MutationFailure::Rejected {
                    reason: "There are changes here now, and skipping would throw them away. \
                             Resolve and commit them, or discard them first."
                        .into(),
                },
            });
        }
        let files = replaced_folders::written_by_later_steps(
            self.repository,
            worktree,
            expected,
            cancellation,
        )?;
        if let Some(refusal) =
            replaced_folders::refusal(self.repository, worktree, "Skipping", &files, cancellation)?
        {
            return Ok(refusal);
        }
        let command = self
            .repository
            .git_mutation(worktree, [expected.command(), "--skip"])
            .env("GIT_EDITOR", "true")
            .env("GIT_SEQUENCE_EDITOR", "true");
        self.run_step(worktree, command, cancellation)
    }

    /// Whether a `--skip` would reset changes to tracked files: any at all in
    /// a rebase, else those staged or in conflict.
    fn skipping_loses_changes(
        &self,
        worktree: &Path,
        operation: OperationKind,
        cancellation: &CancellationToken,
    ) -> Result<bool, RepositoryError> {
        if self.repository.has_staged_changes(worktree, cancellation)? {
            return Ok(true);
        }
        if operation != OperationKind::Rebase {
            return Ok(false);
        }
        // `diff` leaves out what only a clean filter removes, which a reset
        // throws away too.
        let command = self.repository.git_read(
            worktree,
            [
                "status",
                "--porcelain=v1",
                "--no-renames",
                "--untracked-files=no",
                // A reset leaves what a submodule has checked out.
                "--ignore-submodules=all",
                "-z",
            ],
        );
        let output = self.repository.run(&command, cancellation)?;
        if !output.success {
            return Err(git_failure(&command, output).into());
        }
        Ok(!output.stdout.is_empty())
    }

    /// Runs a command that advances a stopped operation. One that exits
    /// non-zero at a conflict that wasn't there before got to a later step,
    /// which the next snapshot shows. HEAD needn't have moved for that: a
    /// dropped step commits nothing, nor does Continue when the last step was
    /// already committed.
    fn run_step(
        &self,
        worktree: &Path,
        command: CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        let command = self.repository.running_hooks(command);
        let before = self.repository.resolve_head(worktree, cancellation)?;
        let conflicted = self.has_conflicts(worktree, cancellation)?;
        let outcome = self.repository.run_mutation(
            &command,
            Vec::new(),
            MutationScope::AllOrNothing,
            cancellation,
        );
        if matches!(outcome, MutationOutcome::Applied { .. }) {
            return Ok(outcome);
        }
        // A cancelled step still learns how far it got.
        let cancellation = &CancellationToken::new();
        let moved = matches!(
            self.repository.resolve_head(worktree, cancellation),
            Ok(after) if after != before
        );
        // Stopping at the next step's conflict is how a sequence asks for
        // help, not a failure. Anything else that stopped it is reported,
        // with the progress if a step was committed.
        if (moved || !conflicted) && self.has_conflicts(worktree, cancellation).unwrap_or(false) {
            return Ok(MutationOutcome::Applied { paths: Vec::new() });
        }
        Ok(match outcome {
            MutationOutcome::NotApplied { failure }
            | MutationOutcome::OutcomeUnknown { failure }
                if moved =>
            {
                MutationOutcome::PartiallyApplied {
                    paths: Vec::new(),
                    failures: vec![failure],
                }
            }
            outcome => outcome,
        })
    }

    fn has_conflicts(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<bool, RepositoryError> {
        let unmerged = self.repository.run_checked(
            &self
                .repository
                .git_literal_read(worktree, ["ls-files", "--unmerged", "-z"]),
            cancellation,
        )?;
        Ok(!unmerged.stdout.is_empty())
    }

    /// A refusal when the worktree is not in the `expected` operation.
    fn operation_refusal(
        &self,
        worktree: &Path,
        expected: OperationKind,
        cancellation: &CancellationToken,
    ) -> Result<Option<MutationOutcome>, RepositoryError> {
        let current = self.repository.operation_kind(worktree, cancellation)?;
        if current == Some(expected) {
            return Ok(None);
        }
        let reason = match current {
            Some(current) => format!(
                "the worktree is in a {} now, not a {}",
                current.noun(),
                expected.noun()
            ),
            None => format!("there is no {} in progress", expected.noun()),
        };
        Ok(Some(MutationOutcome::NotApplied {
            failure: MutationFailure::Rejected { reason },
        }))
    }

    /// Commits the index, reconciling the outcome against HEAD.
    pub fn commit(
        &self,
        request: &CommitRequest,
        cancellation: &CancellationToken,
    ) -> Result<CommitOutcome, RepositoryError> {
        self.commit_shown(request, false, None, None, cancellation)
    }

    /// [`Self::commit`], or with `amend` a replacement of the last commit, for
    /// a person who saw `amends` as the last commit and the checkout as
    /// `shown`. Where either is another by now, nothing is committed.
    pub fn commit_shown(
        &self,
        request: &CommitRequest,
        amend: bool,
        amends: Option<&Oid>,
        shown: Option<&ShownCheckout>,
        cancellation: &CancellationToken,
    ) -> Result<CommitOutcome, RepositoryError> {
        // Keep the actual mutation protected even if its UI task is dropped.
        let _protection = worktree_cleanup::protect(&request.worktree)
            .map_err(|error| ValidationError::Io(error.to_string()))?;
        let mut command = self.commit_command(request)?;
        if let Some(shown) = shown
            && let Some(reason) = self.switched_since(&request.worktree, shown, cancellation)?
        {
            return Ok(CommitOutcome::NotCreated {
                failure: MutationFailure::Rejected { reason },
            });
        }
        if amend {
            command = command.arg("--amend");
        }
        if !amend
            && !self
                .repository
                .has_staged_changes(&request.worktree, cancellation)?
            && !self
                .repository
                .has_pending_merge(&request.worktree, cancellation)?
        {
            return Ok(CommitOutcome::NotCreated {
                failure: MutationFailure::Rejected {
                    reason: "there are no staged changes to commit".into(),
                },
            });
        }
        let before = self
            .repository
            .resolve_head(&request.worktree, cancellation)?;
        if amend && amends.is_some() && amends != before.as_ref() {
            return Ok(CommitOutcome::NotCreated {
                failure: MutationFailure::Rejected {
                    reason: "The branch has a different last commit now, so nothing was amended."
                        .into(),
                },
            });
        }
        let failure = match self.repository.run(&command, cancellation) {
            Ok(output) if output.success => None,
            Ok(output) => Some(MutationFailure::from(git_failure(&command, output))),
            // A process that never started cannot have committed.
            Err(failure) if !failure.started => {
                return Ok(CommitOutcome::NotCreated {
                    failure: failure.into(),
                });
            }
            Err(failure) => Some(MutationFailure::from(failure)),
        };
        // HEAD is the only authority on whether the commit exists: a failing
        // post-commit hook, or a cancellation after `git commit` already wrote
        // the object, both leave a real commit behind. The reconciliation runs
        // under a fresh token so a cancelled operation still learns the truth.
        let reconciliation = CancellationToken::new();
        let after = match self
            .repository
            .resolve_head(&request.worktree, &reconciliation)
        {
            Ok(after) => after,
            Err(error) => {
                return Ok(CommitOutcome::OutcomeUnknown {
                    failure: failure.unwrap_or_else(|| {
                        MutationFailure::Process(repository_warning(&command.program, error))
                    }),
                });
            }
        };
        let moved = match &after {
            Some(oid) if Some(oid) != before.as_ref() => Some(oid),
            // An identical amend can produce the same object within one second.
            Some(oid) if amend && failure.is_none() => Some(oid),
            _ => None,
        };
        let Some(oid) = moved else {
            return Ok(match failure {
                Some(failure) => CommitOutcome::NotCreated { failure },
                None => CommitOutcome::OutcomeUnknown {
                    failure: MutationFailure::Rejected {
                        reason: "git reported success but HEAD did not move".into(),
                    },
                },
            });
        };
        let Some(failure) = failure else {
            // Git exited 0, which is Git saying it made this commit, and the
            // ref it moved is the one it made. A hook is entitled to rewrite
            // the message Git stored — prepending a ticket prefix is the whole
            // purpose of `prepare-commit-msg`, and reflowing one is a
            // `commit-msg` hook's — so no comparison against the message this
            // call sent can be the authority here. Making one the authority
            // reported every commit in such a repository as a failure.
            return Ok(CommitOutcome::Created {
                oid: oid.clone(),
                warnings: Vec::new(),
            });
        };
        // Git failed and HEAD moved anyway. Either this call's commit object
        // was written before whatever failed — a cancellation arriving after
        // `git commit` had already updated the ref — or the user's own
        // terminal committed in this worktree, which `MutationLocks` cannot
        // exclude, and claiming that object id would attribute a stranger's
        // commit, with a stranger's message and contents, to this call.
        //
        // The stored message is the only evidence there is, and it points one
        // way only: finding the message this call sent identifies the commit
        // as this call's, while not finding it establishes nothing, because a
        // hook may have rewritten it. So a match is reported as created with
        // the failure demoted to a warning, and everything else — a mismatch,
        // or a reconciliation read that failed itself — is the unknown outcome
        // it really is, rather than a claim in either direction. A read is
        // never allowed to turn a mutation that completed into an error.
        if matches!(
            self.carries_sent_message(&request.worktree, oid, &request.message, &reconciliation),
            Ok(true)
        ) {
            return Ok(CommitOutcome::Created {
                oid: oid.clone(),
                warnings: vec![failure],
            });
        }
        Ok(CommitOutcome::OutcomeUnknown { failure })
    }

    /// Why a commit for a person who saw `shown` would be another than they
    /// meant: it would conclude an operation begun since, or go to another
    /// branch, or to none. Commits made there since don't matter.
    fn switched_since(
        &self,
        worktree: &Path,
        shown: &ShownCheckout,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, RepositoryError> {
        let operation = self.repository.operation_kind(worktree, cancellation)?;
        if operation != shown.operation {
            return Ok(Some(match (operation, shown.operation) {
                (Some(now), _) => format!(
                    "A {} is in progress now, which this commit would become part of. Look at the changes again first.",
                    now.noun()
                ),
                (None, was) => format!(
                    "The {} is over. Look at the changes again, then commit.",
                    was.map_or("operation", OperationKind::noun)
                ),
            }));
        }
        let was = match &shown.head {
            HeadState::Branch { name, .. } | HeadState::Unborn { branch: Some(name) } => Some(name),
            HeadState::Detached { .. } => None,
            HeadState::Unborn { branch: None } | HeadState::Unknown => return Ok(None),
        };
        // Compared as the status read it, lossily where it isn't UTF-8.
        let command = self
            .repository
            .git_read(worktree, ["symbolic-ref", "--quiet", "HEAD"]);
        let output = self.repository.run(&command, cancellation)?;
        let now = match output.exit_code {
            Some(0) => {
                let head = String::from_utf8_lossy(&output.stdout);
                let head = head.trim_end_matches('\n');
                Some(head.strip_prefix("refs/heads/").unwrap_or(head).to_owned())
            }
            Some(1) => None,
            _ => return Err(git_failure(&command, output).into()),
        };
        Ok(match (was, now) {
            (Some(was), Some(now)) if *was == now => None,
            (Some(was), Some(now)) => Some(format!(
                "{was} is no longer checked out; {now} is. Commit again if it belongs there."
            )),
            (Some(was), None) => Some(format!(
                "{was} is no longer checked out, and no other branch is. Check out a branch first."
            )),
            (None, Some(now)) => Some(format!(
                "{now} is checked out now. Commit again if it belongs there."
            )),
            (None, None) => {
                let HeadState::Detached { oid } = &shown.head else {
                    return Ok(None);
                };
                let command = self.repository.git_read(
                    worktree,
                    ["merge-base", "--is-ancestor", oid.as_str(), "HEAD"],
                );
                let output = self.repository.run(&command, cancellation)?;
                match output.exit_code {
                    Some(0) => None,
                    Some(1) => Some(
                        "Another commit is checked out now. Commit again if it belongs there."
                            .to_owned(),
                    ),
                    _ => return Err(git_failure(&command, output).into()),
                }
            }
        })
    }

    /// The whole message of the commit at `oid`. Its subject and body aren't
    /// it: Git joins the lines of a wrapped subject.
    pub fn message(
        &self,
        worktree: &Path,
        oid: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<String, RepositoryError> {
        let command = self.repository.git_read(
            worktree,
            [
                OsString::from("log"),
                OsString::from(cagents::repository::git_read::NO_SIGNATURES),
                OsString::from("-z"),
                OsString::from("--max-count=1"),
                OsString::from("--format=%B"),
                OsString::from("--end-of-options"),
                OsString::from(oid.as_str()),
            ],
        );
        let output = self.repository.run_checked(&command, cancellation)?;
        // `-z` terminates the record, so the stored message is exactly what
        // precedes the NUL and no trailing newline has to be guessed at.
        let stored = output.stdout.strip_suffix(&[0]).unwrap_or(&output.stdout);
        Ok(String::from_utf8_lossy(stored).into_owned())
    }

    /// True when the commit at `oid` carries the message this call sent.
    ///
    /// Positive evidence of authorship and nothing more. A `commit-msg` hook
    /// may append to a message — a `Change-Id` trailer is the common case — so
    /// the sent message is looked for as a prefix rather than as an equal, and
    /// both sides are cleaned the way `--cleanup=whitespace` cleaned the one
    /// Git stored. A hook that *prepends*, *reflows* or replaces the message
    /// makes this false for a commit this call did write, which is why a false
    /// answer is never read as "someone else wrote it".
    fn carries_sent_message(
        &self,
        worktree: &Path,
        oid: &Oid,
        message: &str,
        cancellation: &CancellationToken,
    ) -> Result<bool, RepositoryError> {
        let stored = self.message(worktree, oid, cancellation)?;
        Ok(cleanup_whitespace(&stored).starts_with(&cleanup_whitespace(message)))
    }
}

/// Applies Git's `--cleanup=whitespace` to a commit message.
///
/// Trailing whitespace goes from every line, leading and trailing empty lines
/// go, and a run of empty lines becomes one. Comment lines are kept, which is
/// the whole difference from `strip`. Used to compare a message this service
/// sent against the one Git stored, so both sides are reduced by the same rule
/// that Git already applied to one of them — which is why "whitespace" has to
/// mean exactly what `git stripspace` means by it, and no more:
/// `strbuf_stripspace` right-trims each line with Git's own `isspace`, whose
/// `sane_ctype` table holds space, tab, LF and CR and deliberately leaves out
/// vertical tab and form feed, so `is_ascii_whitespace` is the wrong set.
/// `str::lines` takes one CR as part of a CRLF terminator and leaves any
/// others, so a line ending `\r\r\n` needs the second one taken here.
fn cleanup_whitespace(message: &str) -> String {
    let mut cleaned = String::with_capacity(message.len());
    let mut pending_blank = false;
    for line in message.lines() {
        let line = line.trim_end_matches([' ', '\t', '\r']);
        if line.is_empty() {
            // Only remembered, so leading and trailing runs never reach the
            // output and an interior run collapses to one.
            pending_blank = !cleaned.is_empty();
            continue;
        }
        if !cleaned.is_empty() {
            cleaned.push('\n');
        }
        if pending_blank {
            cleaned.push('\n');
            pending_blank = false;
        }
        cleaned.push_str(line);
    }
    cleaned
}
