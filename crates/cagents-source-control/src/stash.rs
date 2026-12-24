//! Putting uncommitted work aside in Git's stash, and taking it back.
//!
//! Every worktree of a repository shares one stash, and an agent or a terminal
//! may use it at any moment. So a stash is named by its commit here, never by
//! its place in the list, which is what Git's own commands take.

use cagents::{
    process::CommandSpec,
    repository::{
        CancellationToken, MutationFailure, MutationLocks, MutationOutcome, MutationScope, Oid,
        ProcessExecutor, RepoPath, RepositoryError, RepositoryService, Stash, ValidationError,
    },
    worktree_cleanup,
};
use std::{path::Path, sync::LazyLock};

#[cfg(test)]
mod tests;

/// The most a list gives. Older ones stay in Git.
const LISTED: usize = 50;

/// Changes of a repository's stash running in this process. Finding a stash's
/// place and dropping what is there are two commands.
static CHANGES: LazyLock<MutationLocks> = LazyLock::new(MutationLocks::new);

pub(crate) struct Stashes<'a, E> {
    repository: &'a RepositoryService<E>,
    worktree: &'a Path,
}

/// One entry of the list, newest first, as Git's own commands count them.
struct Entry {
    oid: String,
    unix_seconds: i64,
    subject: String,
}

fn rejected(reason: impl Into<String>) -> MutationOutcome {
    MutationOutcome::NotApplied {
        failure: MutationFailure::Rejected {
            reason: reason.into(),
        },
    }
}

/// "WIP on <branch>: <commit> <subject>" when nobody gave a message, and
/// "On <branch>: <message>" when somebody did.
fn described(subject: &str) -> (Option<String>, String) {
    let named = subject
        .strip_prefix("WIP on ")
        .or_else(|| subject.strip_prefix("On "))
        .and_then(|rest| rest.split_once(": "));
    match named {
        Some((branch, message)) => (
            (branch != "(no branch)").then(|| branch.to_owned()),
            message.to_owned(),
        ),
        None => (None, subject.to_owned()),
    }
}

impl<'a, E: ProcessExecutor> Stashes<'a, E> {
    pub(crate) fn new(repository: &'a RepositoryService<E>, worktree: &'a Path) -> Self {
        Self {
            repository,
            worktree,
        }
    }

    pub(crate) fn list(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<Vec<Stash>, RepositoryError> {
        let limit = format!("--max-count={LISTED}");
        Ok(self
            .entries(&[&limit], cancellation)?
            .into_iter()
            .filter_map(|entry| {
                let (branch, message) = described(&entry.subject);
                Some(Stash {
                    oid: Oid::parse(&entry.oid).ok()?,
                    branch,
                    message,
                    unix_seconds: entry.unix_seconds,
                })
            })
            .collect())
    }

    fn entries(
        &self,
        options: &[&str],
        cancellation: &CancellationToken,
    ) -> Result<Vec<Entry>, RepositoryError> {
        let arguments = [
            "stash",
            "list",
            "-z",
            "--no-show-signature",
            "--format=%H%x00%ct%x00%gs",
        ];
        let output = self.repository.run_checked(
            &self
                .repository
                .git_literal_read(self.worktree, arguments.iter().chain(options).copied()),
            cancellation,
        )?;
        let listed = String::from_utf8_lossy(&output.stdout);
        let mut fields = listed.split('\0');
        let mut entries = Vec::new();
        while let (Some(oid), Some(time), Some(subject)) =
            (fields.next(), fields.next(), fields.next())
        {
            entries.push(Entry {
                oid: oid.to_owned(),
                unix_seconds: time.parse().unwrap_or_default(),
                subject: subject.to_owned(),
            });
        }
        Ok(entries)
    }

    /// Runs `change` as the only one of this process on the repository's
    /// stash, with the worktree kept from cleanup.
    fn changing(
        &self,
        cancellation: &CancellationToken,
        change: impl FnOnce() -> Result<MutationOutcome, RepositoryError>,
    ) -> Result<MutationOutcome, RepositoryError> {
        let _protection = worktree_cleanup::protect(self.worktree)
            .map_err(|error| ValidationError::Io(error.to_string()))?;
        let common_dir = self.repository.common_dir(self.worktree, cancellation)?;
        let Some(_turn) = CHANGES.lock_unless_cancelled(&common_dir, cancellation) else {
            return Ok(rejected("It was cancelled."));
        };
        change()
    }

    /// Why nothing can be stashed or taken back right now.
    fn refusal(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<Option<MutationOutcome>, RepositoryError> {
        if let Some(kind) = self
            .repository
            .operation_kind(self.worktree, cancellation)?
        {
            return Ok(Some(rejected(format!(
                "Finish or abort the {} first.",
                kind.noun()
            ))));
        }
        Ok(self
            .has_conflicts(cancellation)?
            .then(|| rejected("Resolve the conflicts first.")))
    }

    fn has_conflicts(&self, cancellation: &CancellationToken) -> Result<bool, RepositoryError> {
        let unmerged = self.repository.run_checked(
            &self
                .repository
                .git_literal_read(self.worktree, ["ls-files", "--unmerged", "-z"]),
            cancellation,
        )?;
        Ok(!unmerged.stdout.is_empty())
    }

    /// Git writes many files, and stopping it halfway helps nobody.
    fn run(&self, command: CommandSpec) -> MutationOutcome {
        self.repository.run_mutation(
            &self.repository.running_hooks(command),
            Vec::new(),
            MutationScope::AllOrNothing,
            &CancellationToken::new(),
        )
    }

    /// Puts every change aside, staged, unstaged and new files alike, under
    /// `message`. Ignored files stay where they are.
    pub(crate) fn push(
        &self,
        message: &str,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        self.changing(cancellation, || {
            if let Some(refusal) = self.refusal(cancellation)? {
                return Ok(refusal);
            }
            let observation = &CancellationToken::new();
            let newest = || {
                self.entries(&["--max-count=1"], observation)
                    .map(|entries| entries.into_iter().next().map(|entry| entry.oid))
            };
            let before = newest()?;
            let outcome = self.run(self.repository.git_mutation(
                self.worktree,
                [
                    "stash",
                    "push",
                    "--include-untracked",
                    "--quiet",
                    "--message",
                    message,
                ],
            ));
            let saved = newest()? != before;
            Ok(match outcome {
                MutationOutcome::Applied { .. } if !saved => {
                    rejected("There is nothing Git could stash.")
                }
                // Git saves everything before it clears the first file.
                MutationOutcome::NotApplied { failure }
                | MutationOutcome::OutcomeUnknown { failure }
                    if saved =>
                {
                    MutationOutcome::PartiallyApplied {
                        paths: Vec::new(),
                        failures: vec![
                            MutationFailure::Rejected {
                                reason: "Everything is saved in the stash, but some of it is still in the worktree too.".into(),
                            },
                            failure,
                        ],
                    }
                }
                outcome => outcome,
            })
        })
    }

    /// Takes `stash` back into the worktree, and out of the list once all of
    /// it is there. A conflict is Git asking for help, so it counts as
    /// applied, and the stash stays until the person drops it.
    pub(crate) fn restore(
        &self,
        stash: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        self.changing(cancellation, || {
            if let Some(refusal) = self.refusal(cancellation)? {
                return Ok(refusal);
            }
            if self.place(stash, cancellation)?.is_none() {
                return Ok(rejected("This stash is gone."));
            }
            // Git would bring back the changes to tracked files, and only then
            // find that it can't write a new one.
            if let Some(path) = self.in_the_way(stash, cancellation)? {
                return Ok(rejected(format!(
                    "The stash has a new file {path}, and there is one here already. Move yours away first."
                )));
            }
            let apply = |index: Option<&str>| {
                self.run(
                    self.repository.git_mutation(
                        self.worktree,
                        ["stash", "apply", "--quiet"]
                            .into_iter()
                            .chain(index)
                            .chain([stash.as_str()]),
                    ),
                )
            };
            let observation = &CancellationToken::new();
            let mut outcome = apply(Some("--index"));
            if matches!(outcome, MutationOutcome::NotApplied { .. })
                && !self.has_conflicts(observation)?
            {
                // What was staged no longer fits, which Git finds out before
                // it writes anything. The changes themselves still may.
                outcome = apply(None);
            }
            match outcome {
                MutationOutcome::Applied { .. } => self.drop_found(stash, observation).map(
                    |dropped| match dropped {
                        MutationOutcome::Applied { .. } => dropped,
                        MutationOutcome::NotApplied { failure }
                        | MutationOutcome::OutcomeUnknown { failure } => {
                            MutationOutcome::PartiallyApplied {
                                paths: Vec::new(),
                                failures: vec![
                                    MutationFailure::Rejected {
                                        reason: "The changes are back, but the stash is still listed too."
                                            .into(),
                                    },
                                    failure,
                                ],
                            }
                        }
                        partial => partial,
                    },
                ),
                MutationOutcome::NotApplied { .. } if self.has_conflicts(observation)? => {
                    Ok(MutationOutcome::Applied { paths: Vec::new() })
                }
                outcome => Ok(outcome),
            }
        })
    }

    /// Deletes `stash`.
    pub(crate) fn drop(
        &self,
        stash: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        self.changing(cancellation, || self.drop_found(stash, cancellation))
    }

    fn place(
        &self,
        stash: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<Option<usize>, RepositoryError> {
        Ok(self
            .entries(&[], cancellation)?
            .iter()
            .position(|entry| entry.oid == stash.as_str()))
    }

    fn drop_found(
        &self,
        stash: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        let before = self.entries(&[], cancellation)?;
        let Some(place) = before.iter().position(|entry| entry.oid == stash.as_str()) else {
            // Someone else dropped it, which is what was asked for.
            return Ok(MutationOutcome::Applied { paths: Vec::new() });
        };
        let outcome = self.run(self.repository.git_mutation(
            self.worktree,
            ["stash", "drop", "--quiet", &format!("stash@{{{place}}}")],
        ));
        // An agent may have stashed or dropped something since the list was
        // read, and then another stash was in that place. Git still has it.
        let observation = &CancellationToken::new();
        let after = self.entries(&[], observation)?;
        let listed = |oid: &str| after.iter().any(|entry| entry.oid == oid);
        if !listed(stash.as_str()) {
            return Ok(outcome);
        }
        for lost in before.iter().filter(|entry| !listed(&entry.oid)) {
            self.repository.run_checked(
                &self.repository.git_mutation(
                    self.worktree,
                    [
                        "stash",
                        "store",
                        "--quiet",
                        "--message",
                        &lost.subject,
                        &lost.oid,
                    ],
                ),
                observation,
            )?;
        }
        Ok(match outcome {
            MutationOutcome::Applied { .. } => {
                rejected("The list of stashes changed meanwhile. Try again.")
            }
            outcome => outcome,
        })
    }

    /// A new file of `stash` whose place is taken.
    fn in_the_way(
        &self,
        stash: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<Option<RepoPath>, RepositoryError> {
        // A third parent, when there is one, holds the new files.
        let parents = self.repository.run_checked(
            &self.repository.git_literal_read(
                self.worktree,
                ["rev-parse", &format!("{}^@", stash.as_str())],
            ),
            cancellation,
        )?;
        let parents = String::from_utf8_lossy(&parents.stdout);
        let Some(new_files) = parents.lines().nth(2) else {
            return Ok(None);
        };
        let listed = self.repository.run_checked(
            &self.repository.git_literal_read(
                self.worktree,
                [
                    "ls-tree",
                    "-r",
                    "-z",
                    "--name-only",
                    "--full-tree",
                    new_files,
                ],
            ),
            cancellation,
        )?;
        Ok(listed
            .stdout
            .split(|byte| *byte == 0)
            .filter_map(|name| RepoPath::from_bytes(name).ok())
            .find(|path| {
                path.as_path().ancestors().any(|at| {
                    !at.as_os_str().is_empty()
                        && self
                            .worktree
                            .join(at)
                            .symlink_metadata()
                            .is_ok_and(|found| at == path.as_path() || !found.is_dir())
                })
            }))
    }
}
