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
use std::{
    collections::{BTreeSet, HashSet},
    fmt,
    path::Path,
    sync::LazyLock,
};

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
    parent: Option<String>,
    untracked: Option<String>,
    unix_seconds: i64,
    subject: String,
}

/// The most one listing of a repository's files may take.
pub(crate) const LISTING_LIMIT: usize = 64 * 1024 * 1024;

/// How often a drop is tried while others change the list.
const DROPS: usize = 3;

/// How many paths one command is given.
pub(crate) const PATHS: usize = 200;

/// The files in a folder that Git doesn't track, ignored or not.
const UNTRACKED_IN: [&str; 5] = [
    "ls-files",
    "--others",
    "--directory",
    "--no-empty-directory",
    "-z",
];

enum Obstacle {
    /// The place itself, or a folder on the way to it, is a file.
    File(RepoPath),
    Folder,
}

fn rejected(reason: impl Into<String>) -> MutationOutcome {
    MutationOutcome::NotApplied {
        failure: MutationFailure::Rejected {
            reason: reason.into(),
        },
    }
}

/// The change was made, and `reason` says what about it wasn't.
fn partly(reason: impl Into<String>, failure: Option<MutationFailure>) -> MutationOutcome {
    MutationOutcome::PartiallyApplied {
        paths: Vec::new(),
        failures: std::iter::once(MutationFailure::Rejected {
            reason: reason.into(),
        })
        .chain(failure)
        .collect(),
    }
}

fn failure_of(outcome: MutationOutcome) -> Option<MutationFailure> {
    match outcome {
        MutationOutcome::Applied { .. } => None,
        MutationOutcome::PartiallyApplied { failures, .. } => failures.into_iter().next(),
        MutationOutcome::NotApplied { failure } | MutationOutcome::OutcomeUnknown { failure } => {
            Some(failure)
        }
    }
}

/// The commit `git stash drop` says it removed, as in
/// `Dropped stash@{0} (<commit>)`.
fn dropped(said: &[u8]) -> Option<Oid> {
    let said = String::from_utf8_lossy(said);
    let (_, commit) = said.trim_end().strip_suffix(')')?.rsplit_once('(')?;
    Oid::parse(commit).ok()
}

fn paths(listed: &[u8]) -> impl Iterator<Item = RepoPath> {
    listed
        .split(|byte| *byte == 0)
        .filter_map(|name| RepoPath::from_bytes(name).ok())
}

/// The submodules, on either side, in what Git's raw `-z` format lists: a line
/// starting with both modes, then its path.
fn submodules(listed: &[u8]) -> impl Iterator<Item = RepoPath> {
    let mut fields = listed.split(|byte| *byte == 0);
    std::iter::from_fn(move || Some((fields.next()?, fields.next()?)))
        .filter(|(modes, _)| {
            modes.strip_prefix(b":").is_some_and(|modes| {
                modes
                    .split(|byte| *byte == b' ')
                    .take(2)
                    .any(|mode| mode == b"160000")
            })
        })
        .filter_map(|(_, path)| RepoPath::from_bytes(path).ok())
}

/// The submodules in what `ls-files --stage -z` or `ls-tree -z` lists.
pub(crate) fn listed_submodules(listed: &[u8]) -> impl Iterator<Item = RepoPath> {
    listed
        .split(|byte| *byte == 0)
        .filter_map(|entry| entry.strip_prefix(b"160000 "))
        .filter_map(|entry| {
            let name = entry.iter().position(|byte| *byte == b'\t')? + 1;
            RepoPath::from_bytes(&entry[name..]).ok()
        })
}

pub(crate) fn repository_in_the_way(doing: &str, repository: impl fmt::Display) -> String {
    format!("{doing} could delete {repository}, a Git repository of its own. Move it away first.")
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
                    parent: entry.parent.as_deref().and_then(|oid| Oid::parse(oid).ok()),
                    untracked: entry
                        .untracked
                        .as_deref()
                        .and_then(|oid| Oid::parse(oid).ok()),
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
            "--encoding=UTF-8",
            "--format=%H%x00%P%x00%ct%x00%gs",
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
        while let (Some(oid), Some(parents), Some(time), Some(subject)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        {
            let mut parents = parents.split_whitespace();
            let parent = parents.next().map(str::to_owned);
            let _index = parents.next();
            let untracked = parents.next().map(str::to_owned);
            entries.push(Entry {
                oid: oid.to_owned(),
                parent,
                untracked,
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

    fn read(
        &self,
        arguments: &[&str],
        cancellation: &CancellationToken,
    ) -> Result<Vec<u8>, RepositoryError> {
        Ok(self
            .repository
            .run_checked(
                &self
                    .repository
                    .git_literal_read(self.worktree, arguments.iter().copied())
                    .output_limits(LISTING_LIMIT, 64 * 1024),
                cancellation,
            )?
            .stdout)
    }

    fn has_conflicts(&self, cancellation: &CancellationToken) -> Result<bool, RepositoryError> {
        Ok(!self
            .read(&["ls-files", "--unmerged", "-z"], cancellation)?
            .is_empty())
    }

    /// Everything Git sees as changed, to tell whether a command that failed
    /// did something first.
    fn state(&self, cancellation: &CancellationToken) -> Result<Vec<u8>, RepositoryError> {
        self.read(
            &["status", "--porcelain=v2", "--untracked-files=all", "-z"],
            cancellation,
        )
    }

    /// The failure says only what Git reported. What it did before that is
    /// for the caller to find out.
    fn run(&self, command: CommandSpec, cancellation: &CancellationToken) -> MutationOutcome {
        self.repository.run_mutation(
            &self.repository.running_hooks(command),
            Vec::new(),
            MutationScope::AllOrNothing,
            cancellation,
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
            if let Some(reason) = self.would_lose(cancellation)? {
                return Ok(rejected(reason));
            }
            let before = self
                .entries(&[], cancellation)?
                .into_iter()
                .map(|entry| entry.oid)
                .collect::<HashSet<_>>();
            let outcome = self.run(
                self.repository.git_mutation(
                    self.worktree,
                    [
                        "stash",
                        "push",
                        "--include-untracked",
                        "--quiet",
                        "--message",
                        message,
                    ],
                ),
                cancellation,
            );
            // Someone else may have stashed meanwhile, under another name.
            let after = match self.entries(&[], &CancellationToken::new()) {
                Ok(after) => after,
                Err(error) => {
                    return Ok(MutationOutcome::OutcomeUnknown {
                        failure: failure_of(outcome).unwrap_or(MutationFailure::Reconciliation {
                            reason: format!("The stash couldn't be read afterwards: {error}"),
                        }),
                    });
                }
            };
            let new = after
                .iter()
                .filter(|entry| !before.contains(&entry.oid))
                .collect::<Vec<_>>();
            let failure = failure_of(outcome);
            // Git lists a message with its spaces run together.
            let named = |given: &str| given.split_whitespace().eq(message.split_whitespace());
            let saved = new.iter().any(|entry| named(&described(&entry.subject).1))
                || failure.is_none() && new.len() == 1;
            Ok(match failure {
                None if saved => MutationOutcome::Applied { paths: Vec::new() },
                None => rejected("There is nothing Git could stash."),
                // Git saves everything before it clears the first file.
                failure if saved => partly(
                    "Everything is saved in the stash, but some of it is still in the worktree too.",
                    failure,
                ),
                Some(failure) => MutationOutcome::NotApplied { failure },
            })
        })
    }

    /// What stashing would remove without saving it, though Git says nothing.
    fn would_lose(
        &self,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, RepositoryError> {
        // A lowercase tag marks a file Git was told to take as unchanged. It
        // goes back to the committed version all the same.
        let tagged = self.read(&["ls-files", "-v", "-z"], cancellation)?;
        if let Some(entry) = tagged
            .split(|byte| *byte == 0)
            .find(|entry| entry.first().is_some_and(u8::is_ascii_lowercase))
        {
            return Ok(Some(format!(
                "Git is told to ignore changes to {}. Stashing would undo them without saving them. Run git update-index --no-assume-unchanged on it first.",
                String::from_utf8_lossy(entry.get(2..).unwrap_or_default())
            )));
        }
        // The committed file takes the folder's place. Git deletes the ignored
        // files in it, and can't bring back the other untracked ones.
        let replaced = self.read(
            &[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                "--name-only",
                "--diff-filter=DT",
                "-z",
                "HEAD",
            ],
            cancellation,
        )?;
        let mut files = BTreeSet::new();
        let mut folders = BTreeSet::new();
        for path in paths(&replaced) {
            match self.obstacle(&path) {
                Some(Obstacle::File(file)) if file != path => {
                    files.insert(file);
                }
                Some(Obstacle::Folder) => {
                    folders.insert(path);
                }
                Some(Obstacle::File(_)) | None => {}
            }
        }
        // Git lists nothing of a repository in the file's own place, nor of one
        // beside files it tracks, and deletes both.
        let tracked = self.listed(&["ls-files", "-z"], &folders, cancellation)?;
        let above = tracked
            .iter()
            .flat_map(|path| path.as_path().ancestors().skip(1))
            .filter(|at| {
                folders
                    .iter()
                    .any(|folder| at.starts_with(folder.as_path()))
            })
            .collect::<BTreeSet<_>>();
        let git = |at: &Path| {
            let git = at.join(".git");
            let found = self.worktree.join(&git).symlink_metadata();
            found.is_ok().then_some(git)
        };
        // Without the tracked files, which Git can bring back.
        if let Some(git) = above.into_iter().find_map(git) {
            return Ok(Some(repository_in_the_way("Stashing", git.display())));
        }
        if let Some(path) = folders.iter().find(|path| git(path.as_path()).is_some()) {
            return Ok(Some(repository_in_the_way("Stashing", path)));
        }
        // With `--directory`, Git leaves out a folder whose name it tracks.
        if let Some(path) = self
            .listed(&["ls-files", "--others", "-z"], &folders, cancellation)?
            .into_iter()
            .next()
        {
            // Git names a repository as a whole, and would stash no more of it
            // than which commit it is at.
            return Ok(Some(if self.worktree.join(path.as_path()).is_dir() {
                repository_in_the_way("Stashing", &path)
            } else {
                format!(
                    "{path} is in a tracked file's place, and Git couldn't bring back what it doesn't track there. Stage it or move it away first."
                )
            }));
        }
        let staged = self.listing(&["ls-files", "--stage", "-z"], &folders, cancellation)?;
        if let Some(path) = listed_submodules(&staged).next() {
            return Ok(Some(repository_in_the_way("Stashing", &path)));
        }
        // Git deletes this one for the folder that was there.
        let ignored = [
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "-z",
        ];
        Ok(self
            .listed(&ignored, &files, cancellation)?
            .into_iter()
            .next()
            .map(|path| {
                format!(
                    "{path} took a folder's place, and Git ignores it, so stashing would lose it. Move it away first."
                )
            }))
    }

    /// What is where a file at `path` would go.
    fn obstacle(&self, path: &RepoPath) -> Option<Obstacle> {
        path.as_path()
            .ancestors()
            .filter_map(|at| RepoPath::parse(at).ok())
            .find_map(|at| {
                let found = self.worktree.join(at.as_path()).symlink_metadata().ok()?;
                match (found.is_dir(), at == *path) {
                    (false, _) => Some(Obstacle::File(at)),
                    (true, true) => Some(Obstacle::Folder),
                    (true, false) => None,
                }
            })
    }

    /// The paths Git lists with `arguments` at or in `at`.
    fn listed(
        &self,
        arguments: &[&str],
        at: &BTreeSet<RepoPath>,
        cancellation: &CancellationToken,
    ) -> Result<HashSet<RepoPath>, RepositoryError> {
        Ok(paths(&self.listing(arguments, at, cancellation)?).collect())
    }

    fn listing(
        &self,
        arguments: &[&str],
        at: &BTreeSet<RepoPath>,
        cancellation: &CancellationToken,
    ) -> Result<Vec<u8>, RepositoryError> {
        let mut listing = Vec::new();
        for some in at.iter().collect::<Vec<_>>().chunks(PATHS) {
            let output = self.repository.run_checked(
                &self
                    .repository
                    .git_literal_read(self.worktree, arguments.iter().copied())
                    .arg("--")
                    .args(some.iter().map(|path| path.as_os_str()))
                    .output_limits(LISTING_LIMIT, 64 * 1024),
                cancellation,
            )?;
            listing.extend(output.stdout);
        }
        Ok(listing)
    }

    /// Takes `stash` back into the worktree, and out of the list once all of
    /// it is there. After a conflict it stays until the person deletes it.
    pub(crate) fn restore(
        &self,
        stash: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        self.changing(cancellation, || {
            if let Some(refusal) = self.refusal(cancellation)? {
                return Ok(refusal);
            }
            if !self
                .entries(&[], cancellation)?
                .iter()
                .any(|entry| entry.oid == stash.as_str())
            {
                return Ok(rejected("This stash is gone."));
            }
            // Git may bring half of it back before it finds something in its
            // way, so nothing may be.
            if let Some(reason) = self.in_the_way(stash, cancellation)? {
                return Ok(rejected(reason));
            }
            let before = self.state(cancellation)?;
            // Git empties the index to bring back what was staged, so what is
            // staged now would be lost.
            let mut index = !self
                .repository
                .has_staged_changes(self.worktree, cancellation)?;
            let observation = &CancellationToken::new();
            let untouched = || self.state(observation).is_ok_and(|now| now == before);
            let apply = |index: &str| {
                self.run(
                    self.repository.git_mutation(
                        self.worktree,
                        ["stash", "apply", "--quiet", index, stash.as_str()],
                    ),
                    cancellation,
                )
            };
            let mut outcome = apply(if index { "--index" } else { "--no-index" });
            if index
                && matches!(outcome, MutationOutcome::NotApplied { .. })
                && !cancellation.is_cancelled()
                && untouched()
            {
                // What was staged no longer fits. The changes still may.
                index = false;
                outcome = apply("--no-index");
            }
            let Some(failure) = failure_of(outcome) else {
                // The stash is the only place that has it.
                if !index && self.leaves_staged(stash, observation).unwrap_or(true) {
                    return Ok(partly(
                        "The files are back, but not what was staged. The stash still has that, and stays listed until you delete it.",
                        None,
                    ));
                }
                // Git says nothing of a submodule it is told to ignore.
                if index && self.leaves_submodule(stash, observation).unwrap_or(true) {
                    return Ok(partly(
                        "The files are back, but not the commit that was staged for a submodule. The stash still has that, and stays listed until you delete it.",
                        None,
                    ));
                }
                return Ok(match self.drop_found(stash, observation) {
                    Ok(MutationOutcome::Applied { paths }) => MutationOutcome::Applied { paths },
                    Ok(other) => partly(
                        "The changes are back, but the stash may still be listed.",
                        failure_of(other),
                    ),
                    Err(error) => partly(
                        format!("The changes are back, but the stash may still be listed: {error}"),
                        None,
                    ),
                });
            };
            Ok(if self.has_conflicts(observation).unwrap_or(false) {
                partly(
                    "It conflicts with what is here now. Resolve the conflicts; the stash stays listed until you delete it.",
                    None,
                )
            } else if untouched() {
                MutationOutcome::NotApplied { failure }
            } else {
                partly(
                    "Some of the stash may be in the worktree now. All of it is still in the stash.",
                    Some(failure),
                )
            })
        })
    }

    /// The paths that differ between two commits of a stash.
    fn differing(
        &self,
        from: &str,
        to: &str,
        cancellation: &CancellationToken,
    ) -> Result<BTreeSet<RepoPath>, RepositoryError> {
        let differing = self.read(
            &[
                "diff-tree",
                "-r",
                "-z",
                "--name-only",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                // Otherwise a repository's settings could hide one.
                "--ignore-submodules=none",
                from,
                to,
            ],
            cancellation,
        )?;
        Ok(paths(&differing).collect())
    }

    /// Whether `stash` has something staged that didn't come back with its
    /// files alone.
    fn leaves_staged(
        &self,
        stash: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<bool, RepositoryError> {
        let commit = stash.as_str();
        let staged = format!("{commit}^2");
        let changed = self.differing(&format!("{commit}^1"), &staged, cancellation)?;
        let since = self.differing(&staged, commit, cancellation)?;
        Ok(!changed.is_disjoint(&since) || self.leaves_submodule(stash, cancellation)?)
    }

    /// Whether `stash` has a commit staged for a submodule that the index
    /// doesn't have now. Git doesn't move the submodule's folder to it, so
    /// nothing else can.
    fn leaves_submodule(
        &self,
        stash: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<bool, RepositoryError> {
        let commit = stash.as_str();
        let staged = format!("{commit}^2");
        let changed = self.differing(&format!("{commit}^1"), &staged, cancellation)?;
        let elsewhere = self.read(
            &[
                "diff-index",
                "--cached",
                "-z",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--ignore-submodules=none",
                &staged,
            ],
            cancellation,
        )?;
        Ok(submodules(&elsewhere).any(|path| changed.contains(&path)))
    }

    /// Deletes `stash`.
    pub(crate) fn drop(
        &self,
        stash: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        self.changing(cancellation, || self.drop_found(stash, cancellation))
    }

    /// Git drops by place, and an agent may stash or drop something between
    /// finding the place and Git's taking it. Git says which it removed, so
    /// another one is listed again at once.
    fn drop_found(
        &self,
        stash: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        for _ in 0..DROPS {
            let listed = self.entries(&[], cancellation)?;
            let Some(place) = listed.iter().position(|entry| entry.oid == stash.as_str()) else {
                // Someone else dropped it, which is what was asked for.
                return Ok(MutationOutcome::Applied { paths: Vec::new() });
            };
            let command = self
                .repository
                .git_mutation(
                    self.worktree,
                    ["stash", "drop", &format!("stash@{{{place}}}")],
                )
                // What it says is read below.
                .env("LC_ALL", "C");
            // Stopped halfway, it couldn't say what it removed.
            let output = match self
                .repository
                .run_checked(&command, &CancellationToken::new())
            {
                Ok(output) => output,
                Err(failure) if failure.started && failure.exit_code.is_none() => {
                    return Ok(MutationOutcome::OutcomeUnknown {
                        failure: failure.into(),
                    });
                }
                // The place is empty now, or Git couldn't remove anything.
                Err(failure) => {
                    if self
                        .entries(&[], cancellation)?
                        .get(place)
                        .is_some_and(|entry| entry.oid == stash.as_str())
                    {
                        return Ok(MutationOutcome::NotApplied {
                            failure: failure.into(),
                        });
                    }
                    continue;
                }
            };
            let Some(removed) = dropped(&output.stdout) else {
                return Ok(MutationOutcome::OutcomeUnknown {
                    failure: MutationFailure::Reconciliation {
                        reason: "Git didn't say which stash it removed.".into(),
                    },
                });
            };
            if removed == *stash {
                return Ok(MutationOutcome::Applied { paths: Vec::new() });
            }
            let name = listed
                .into_iter()
                .find(|entry| entry.oid == removed.as_str())
                .map(|entry| entry.subject);
            if let Err(error) = self.list_again(&removed, name) {
                return Ok(partly(
                    format!(
                        "The list changed meanwhile, and another stash was removed from it. Put it back with git stash store {}",
                        removed.as_str()
                    ),
                    Some(MutationFailure::Reconciliation {
                        reason: error.to_string(),
                    }),
                ));
            }
        }
        Ok(rejected(
            "The list of stashes keeps changing. Try again in a moment.",
        ))
    }

    /// Lists a stash again under the `name` it had, or its commit's when it
    /// wasn't listed yet.
    fn list_again(&self, stash: &Oid, name: Option<String>) -> Result<(), RepositoryError> {
        // Whoever cancelled didn't mean another's stash.
        let cancellation = &CancellationToken::new();
        let name = name
            .or_else(|| {
                self.read(
                    &[
                        "log",
                        "-1",
                        "--no-show-signature",
                        "--encoding=UTF-8",
                        "--format=%s",
                        stash.as_str(),
                    ],
                    cancellation,
                )
                .ok()
                .map(|name| String::from_utf8_lossy(&name).trim_end().to_owned())
            })
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "Stash".into());
        self.repository.run_checked(
            &self.repository.git_mutation(
                self.worktree,
                [
                    "stash",
                    "store",
                    "--quiet",
                    "--message",
                    &name,
                    stash.as_str(),
                ],
            ),
            cancellation,
        )?;
        Ok(())
    }

    /// What in the worktree `stash` would run into, in words.
    fn in_the_way(
        &self,
        stash: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, RepositoryError> {
        let commit = stash.as_str();
        let base = format!("{commit}^1");
        let mut changes = self.differing(&base, commit, cancellation)?;
        let staged = format!("{commit}^2");
        changes.extend(self.differing(&base, &staged, cancellation)?);
        // A third parent, when there is one, holds the new files.
        let parents = self.read(&["rev-parse", &format!("{commit}^@")], cancellation)?;
        let parents = String::from_utf8_lossy(&parents);
        let new_files = match parents.lines().nth(2) {
            Some(commit) => paths(&self.read(
                &["ls-tree", "-r", "-z", "--name-only", "--full-tree", commit],
                cancellation,
            )?)
            .collect::<BTreeSet<_>>(),
            None => BTreeSet::new(),
        };

        // Git leaves a submodule's folder as it is, both when it stashes and
        // when it restores, but only where the stash has the submodule too.
        // It deletes the folder for a file, and what only that has with it.
        let submodules = |commit: &str| {
            let tree = ["ls-tree", "-z", "--full-tree", commit];
            let listed = self.listing(&tree, &changes, cancellation)?;
            Ok::<_, RepositoryError>(listed_submodules(&listed).collect::<HashSet<_>>())
        };
        let mut left_alone = submodules(commit)?;
        let staged = submodules(&staged)?;
        left_alone.retain(|path| staged.contains(path));
        let replaced = changes
            .iter()
            .chain(&new_files)
            .filter(|path| !left_alone.contains(*path));
        let at = replaced
            .clone()
            .flat_map(|path| path.as_path().ancestors())
            .collect::<BTreeSet<_>>();
        let folders = replaced
            .filter(|path| matches!(self.obstacle(path), Some(Obstacle::Folder)))
            .cloned()
            .collect::<BTreeSet<_>>();
        let within = self.listing(&["ls-files", "--stage", "-z"], &folders, cancellation)?;
        for path in at
            .into_iter()
            .filter_map(|at| RepoPath::parse(at).ok())
            .chain(listed_submodules(&within))
        {
            let git = self.worktree.join(path.as_path()).join(".git");
            if git.symlink_metadata().is_err() {
                continue;
            }
            let at = BTreeSet::from([path.clone()]);
            let tracked = self.listing(&["ls-files", "--stage", "-z"], &at, cancellation)?;
            // Git tracks files beside another repository's own.
            let beside = !tracked.is_empty()
                && listed_submodules(&tracked).all(|submodule| submodule != path);
            if !beside {
                return Ok(Some(repository_in_the_way("Restoring", &path)));
            }
            // It restores those one by one, except where a file takes the
            // place of the whole folder.
            if folders
                .iter()
                .any(|folder| path.as_path().starts_with(folder.as_path()))
            {
                // Without the tracked files, which would count as deleted.
                return Ok(Some(repository_in_the_way(
                    "Restoring",
                    format_args!("{path}/.git"),
                )));
            }
        }
        // Git doesn't list what is in a submodule that isn't checked out.
        if let Some(path) = listed_submodules(&within).find(|at| {
            let folder = self.worktree.join(at.as_path());
            folder
                .read_dir()
                .is_ok_and(|mut inside| inside.next().is_some())
        }) {
            return Ok(Some(format!(
                "{path} is in the stash's way, and Git doesn't track what is in it. Move it away first."
            )));
        }

        // Whether they clash is for the person to sort out while each is
        // still whole.
        // `diff` won't do: without refreshing the index it also names files
        // that were written again with what they had, and with that it leaves
        // out what only a clean filter removes, which Git would overwrite.
        let status = self.read(
            &[
                "status",
                "--porcelain=v1",
                "--no-renames",
                "--untracked-files=no",
                "--ignore-submodules=none",
                "-z",
            ],
            cancellation,
        )?;
        // Each says first whether the index differs, then whether the file
        // does, and with a space that it doesn't.
        let changed = |column: usize| {
            status
                .split(|byte| *byte == 0)
                .filter(move |entry| entry.get(column).is_some_and(|state| *state != b' '))
                .filter_map(|entry| RepoPath::from_bytes(entry.get(3..)?).ok())
        };
        // A submodule that is left alone clashes only once it is staged, and
        // so does one that was moved away, which leaves nothing to lose.
        let unstaged = changed(1).collect::<BTreeSet<_>>();
        let tree = ["ls-tree", "-z", "--full-tree", "HEAD"];
        let submodules = listed_submodules(&self.listing(&tree, &unstaged, cancellation)?)
            .collect::<HashSet<_>>();
        let mut here = unstaged
            .into_iter()
            .filter(|path| match self.obstacle(path) {
                Some(Obstacle::Folder) => !left_alone.contains(path),
                Some(Obstacle::File(_)) => true,
                None => !submodules.contains(path),
            })
            .chain(changed(0));
        let above = changes
            .iter()
            .flat_map(|change| change.as_path().ancestors())
            .collect::<HashSet<_>>();
        if let Some(path) = here.find(|path| {
            above.contains(path.as_path())
                || path
                    .as_path()
                    .ancestors()
                    .filter_map(|at| RepoPath::parse(at).ok())
                    .any(|at| changes.contains(&at))
        }) {
            return Ok(Some(format!(
                "You have changes to {path}, and so does the stash. Commit or stash yours first."
            )));
        }

        let mut files = BTreeSet::new();
        let mut folders = BTreeSet::new();
        // Git puts a new file only where nothing is, once the changes are in.
        let mut new_at = BTreeSet::new();
        for path in changes.iter().chain(&new_files) {
            let at = match self.obstacle(path) {
                Some(Obstacle::File(file)) => {
                    files.insert(file.clone());
                    file
                }
                Some(Obstacle::Folder) => {
                    folders.insert(path.clone());
                    path.clone()
                }
                None => continue,
            };
            if new_files.contains(path) {
                new_at.insert(at);
            }
        }
        // Git replaces what it ignores without a word.
        let tracked = self.listed(&["ls-files", "-z"], &files, cancellation)?;
        let untracked = self.listed(&UNTRACKED_IN, &folders, cancellation)?;
        if let Some(path) = files
            .iter()
            .find(|path| !tracked.contains(*path))
            .or_else(|| untracked.iter().next())
        {
            return Ok(Some(format!(
                "{path} is in the stash's way, and Git doesn't track it. Move it away first."
            )));
        }
        let there = self.listed(&["ls-files", "-z"], &new_at, cancellation)?;
        Ok(there
            .iter()
            .find(|path| !changes.contains(*path))
            .map(|path| {
                format!("{path} is in the way of a new file in the stash. Move it away first.")
            }))
    }
}
