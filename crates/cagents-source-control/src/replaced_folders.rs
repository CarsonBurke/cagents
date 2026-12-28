//! Folders that Git would delete to put a file in their place.
//!
//! Git looks after untracked files in such a folder, but neither a `.git`
//! beside files it tracks nor a submodule: they go with all that is in them,
//! and Git reports success.

use crate::stash::{LISTING_LIMIT, PATHS, listed_submodules, repository_in_the_way};
use cagents::{
    process::{CommandSpec, DEFAULT_STDERR_LIMIT},
    repository::{
        CancellationToken, MutationFailure, MutationOutcome, Oid, OperationKind, ProcessExecutor,
        RepoPath, RepositoryError, RepositoryService, ValidationError, git_read::NO_SIGNATURES,
    },
};
use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs, io,
    os::unix::ffi::OsStrExt as _,
    path::{Path, PathBuf},
};

/// Lists what [`written`] reads.
pub(crate) const RAW_WRITTEN: [&str; 4] = ["-z", "--raw", "--no-renames", "--diff-filter=ATU"];

/// A path that one side of a comparison has, and that the other lacks, has as
/// something of another type or has in conflict.
pub(crate) struct Written {
    pub(crate) path: RepoPath,
    pub(crate) added: bool,
    submodule: bool,
}

/// What a comparison with [`RAW_WRITTEN`] lists: both modes, both objects and
/// the status, then the path.
pub(crate) fn written(listed: &[u8]) -> impl Iterator<Item = Written> {
    let mut fields = listed.split(|byte| *byte == 0);
    std::iter::from_fn(move || {
        loop {
            let Some(change) = fields.next()?.strip_prefix(b":") else {
                continue;
            };
            let Ok(path) = RepoPath::from_bytes(fields.next()?) else {
                continue;
            };
            // For a path in conflict Git gives only the mode in the commit,
            // and gives that first.
            let side = usize::from(!change.ends_with(b"U"));
            let mode = change.split(|byte| *byte == b' ').nth(side);
            if mode == Some(b"000000".as_slice()) {
                continue;
            }
            return Some(Written {
                path,
                added: change.ends_with(b"A"),
                submodule: mode == Some(b"160000".as_slice()),
            });
        }
    })
}

/// What `command` lists, which grows with the repository.
pub(crate) fn listing<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    command: CommandSpec,
    cancellation: &CancellationToken,
) -> Result<Vec<u8>, RepositoryError> {
    let command = command.output_limits(LISTING_LIMIT, DEFAULT_STDERR_LIMIT);
    Ok(repository.run_checked(&command, cancellation)?.stdout)
}

/// A refusal of `doing` where one of `files` would take the place of a folder
/// with a repository in it, or with files in a submodule that isn't checked
/// out. Only such a folder is looked through.
pub(crate) fn refusal<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    doing: &str,
    files: &[Written],
    cancellation: &CancellationToken,
) -> Result<Option<MutationOutcome>, RepositoryError> {
    let mut folders = Vec::new();
    // Git leaves a folder as it is when a submodule takes its place.
    for file in files.iter().filter(|file| !file.submodule) {
        let folder = worktree.join(file.path.as_path());
        if !folder
            .symlink_metadata()
            .is_ok_and(|found| found.file_type().is_dir())
        {
            continue;
        }
        folders.push(file.path.as_path());
        let Some(nested) =
            repository_within(&folder).map_err(|error| ValidationError::Io(error.to_string()))?
        else {
            continue;
        };
        let nested = nested.strip_prefix(worktree).unwrap_or(&nested);
        let tracked = listing(
            repository,
            repository.git_literal_read(
                worktree,
                ["ls-files", "-z", "--"]
                    .map(OsStr::new)
                    .into_iter()
                    .chain([nested.as_os_str()]),
            ),
            cancellation,
        )?;
        // Moving away a folder whose files are tracked would delete those. For
        // a submodule, or a file it took the place of, Git lists only itself.
        let beside = tracked
            .split(|byte| *byte == 0)
            .any(|name| name.len() > nested.as_os_str().len());
        let reason = if beside {
            repository_in_the_way(doing, nested.join(".git").display())
        } else {
            repository_in_the_way(doing, nested.display())
        };
        return Ok(Some(MutationOutcome::NotApplied {
            failure: MutationFailure::Rejected { reason },
        }));
    }
    for some in folders.chunks(64) {
        let tracked = listing(
            repository,
            repository
                .git_literal_read(worktree, ["ls-files", "--stage", "-z", "--"])
                .args(some.iter().map(|folder| folder.as_os_str())),
            cancellation,
        )?;
        let filled = listed_submodules(&tracked).find(|submodule| {
            worktree
                .join(submodule.as_path())
                .read_dir()
                .is_ok_and(|mut inside| inside.next().is_some())
        });
        if let Some(submodule) = filled {
            return Ok(Some(MutationOutcome::NotApplied {
                failure: MutationFailure::Rejected {
                    reason: format!(
                        "{doing} could delete the files in {submodule}, which Git doesn't track. Move them away first."
                    ),
                },
            }));
        }
    }
    Ok(None)
}

/// What Git doesn't track, ignored or not, that putting `files` in the worktree
/// takes the place of: at their paths, where they need a folder, and in the
/// folders they replace. Git asks about none that it ignores.
pub(crate) fn untracked_in_the_way<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    files: &[Written],
    cancellation: &CancellationToken,
) -> Result<BTreeSet<RepoPath>, RepositoryError> {
    let mut standing = BTreeSet::new();
    let mut folders = BTreeSet::new();
    for file in files {
        let mut reached = PathBuf::new();
        let mut parts = file.path.as_path().components();
        let is_folder = parts.all(|part| {
            reached.push(part);
            worktree
                .join(&reached)
                .symlink_metadata()
                .is_ok_and(|found| found.is_dir())
        });
        if is_folder {
            // Git leaves a folder as it is when a submodule takes its place.
            if !file.submodule {
                folders.insert(file.path.clone());
            }
        } else if worktree.join(&reached).symlink_metadata().is_ok() {
            standing.insert(RepoPath::parse(reached).map_err(ValidationError::from)?);
        }
    }
    let list = |arguments, paths| list_among(repository, worktree, arguments, paths, cancellation);
    let tracked = list(&["ls-files", "-z"], &standing)?;
    // With `--directory`, Git lists nothing in a folder that has the place of a
    // tracked file.
    let mut in_the_way = list(&["ls-files", "--others", "-z"], &folders)?;
    in_the_way.extend(standing.difference(&tracked).cloned());
    Ok(in_the_way)
}

/// Those of `paths`, which Git doesn't track, that it ignores.
pub(crate) fn ignored<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    paths: &BTreeSet<RepoPath>,
    cancellation: &CancellationToken,
) -> Result<BTreeSet<RepoPath>, RepositoryError> {
    let arguments = [
        "ls-files",
        "--others",
        "--ignored",
        "--exclude-standard",
        "-z",
    ];
    list_among(repository, worktree, &arguments, paths, cancellation)
}

/// What `arguments` list at `paths`.
fn list_among<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    arguments: &[&str],
    paths: &BTreeSet<RepoPath>,
    cancellation: &CancellationToken,
) -> Result<BTreeSet<RepoPath>, RepositoryError> {
    let mut found = BTreeSet::new();
    for some in paths.iter().collect::<Vec<_>>().chunks(PATHS) {
        let listed = listing(
            repository,
            repository
                .git_literal_read(worktree, arguments)
                .args(["--"])
                .args(some.iter().map(|path| path.as_path())),
            cancellation,
        )?;
        found.extend(
            listed
                .split(|byte| *byte == 0)
                .filter_map(|path| RepoPath::from_bytes(path).ok()),
        );
    }
    Ok(found)
}

/// The outermost repository in `folder`, which may be `folder` itself.
fn repository_within(folder: &Path) -> io::Result<Option<PathBuf>> {
    let mut folders = vec![folder.to_owned()];
    while let Some(folder) = folders.pop() {
        if folder.join(".git").symlink_metadata().is_ok() {
            return Ok(Some(folder));
        }
        for entry in folder.read_dir()? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                folders.push(entry.path());
            }
        }
    }
    Ok(None)
}

/// Where Git keeps the state of a rebase, by either backend, and of a
/// sequence of cherry-picks or reverts.
struct StateFolders {
    rebase_merge: PathBuf,
    rebase_apply: PathBuf,
    sequencer: PathBuf,
    merge_autostash: PathBuf,
}

impl StateFolders {
    fn locate<E: ProcessExecutor>(
        repository: &RepositoryService<E>,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Self, RepositoryError> {
        let output = repository.run_checked(
            &repository.git_read(
                worktree,
                [
                    "rev-parse",
                    "--git-path",
                    "rebase-merge",
                    "--git-path",
                    "rebase-apply",
                    "--git-path",
                    "sequencer",
                    "--git-path",
                    "MERGE_AUTOSTASH",
                ],
            ),
            cancellation,
        )?;
        let mut lines = output.stdout.split(|byte| *byte == b'\n');
        let mut next = || {
            lines
                .next()
                .filter(|line| !line.is_empty())
                .map(|line| worktree.join(OsStr::from_bytes(line)))
                .ok_or_else(|| RepositoryError::InvalidOutput {
                    field: "git-path",
                    reason: "expected 4 paths".into(),
                })
        };
        Ok(Self {
            rebase_merge: next()?,
            rebase_apply: next()?,
            sequencer: next()?,
            merge_autostash: next()?,
        })
    }
}

/// The commit a state file names. A sequence begun on a branch without
/// commits has only zeros there.
fn commit_in(file: &Path) -> Option<Oid> {
    Oid::parse_object(fs::read_to_string(file).ok()?.trim()).ok()
}

/// The commit that aborting `operation` goes back to.
pub(crate) fn begun_at<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    operation: OperationKind,
    cancellation: &CancellationToken,
) -> Result<Option<Oid>, RepositoryError> {
    let begun_at = match operation {
        OperationKind::Merge => None,
        OperationKind::Rebase => {
            let state = StateFolders::locate(repository, worktree, cancellation)?;
            commit_in(&state.rebase_merge.join("orig-head"))
                .or_else(|| commit_in(&state.rebase_apply.join("orig-head")))
        }
        OperationKind::CherryPick | OperationKind::Revert => {
            let state = StateFolders::locate(repository, worktree, cancellation)?;
            commit_in(&state.sequencer.join("head"))
        }
    };
    match begun_at {
        Some(commit) => Ok(Some(commit)),
        None => repository.resolve_head(worktree, cancellation),
    }
}

/// The changes that Git put aside when `operation` began, as `--autostash` has
/// it do. Aborting applies them again.
pub(crate) fn autostash<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    operation: OperationKind,
    cancellation: &CancellationToken,
) -> Result<Option<Oid>, RepositoryError> {
    let state = StateFolders::locate(repository, worktree, cancellation)?;
    Ok(match operation {
        OperationKind::Merge => commit_in(&state.merge_autostash),
        OperationKind::Rebase => commit_in(&state.rebase_merge.join("autostash"))
            .or_else(|| commit_in(&state.rebase_apply.join("autostash"))),
        OperationKind::CherryPick | OperationKind::Revert => None,
    })
}

/// What applying `autostash` puts in the worktree. Git replaces ignored files to
/// do so. Where another file is, it applies nothing and keeps the stash.
pub(crate) fn put_back_by_autostash<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    autostash: &Oid,
    cancellation: &CancellationToken,
) -> Result<Vec<Written>, RepositoryError> {
    let before = format!("{autostash}^1");
    let mut arguments = vec!["diff-tree", "-r"];
    arguments.extend(RAW_WRITTEN);
    arguments.extend([before.as_str(), autostash.as_str(), "--"]);
    let listed = listing(
        repository,
        repository.git_read(worktree, arguments),
        cancellation,
    )?;
    Ok(written(&listed).collect())
}

/// What aborting `operation`, begun at `begun_at`, puts back, without its
/// autostash.
pub(crate) fn put_back_by_abort<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    operation: OperationKind,
    begun_at: &Oid,
    cancellation: &CancellationToken,
) -> Result<Vec<Written>, RepositoryError> {
    let mut arguments = vec!["diff-index", "-R"];
    arguments.extend(RAW_WRITTEN);
    // Aborting a rebase also puts back tracked files that are only gone from
    // the disk. The others leave alone what differs from the index.
    if operation != OperationKind::Rebase {
        arguments.push("--cached");
    }
    arguments.extend([begun_at.as_str(), "--"]);
    let listed = listing(
        repository,
        repository.git_read(worktree, arguments),
        cancellation,
    )?;
    Ok(written(&listed).collect())
}

/// What the steps of `operation` that are still to come write.
pub(crate) fn written_by_later_steps<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    operation: OperationKind,
    cancellation: &CancellationToken,
) -> Result<Vec<Written>, RepositoryError> {
    // Going on with a merge only commits it.
    if operation == OperationKind::Merge {
        return Ok(Vec::new());
    }
    let state = StateFolders::locate(repository, worktree, cancellation)?;
    let mut arguments = vec!["log", NO_SIGNATURES, "--root", "--format="];
    arguments.extend(RAW_WRITTEN);
    let revisions = if operation == OperationKind::Rebase && !state.rebase_merge.is_dir() {
        // This backend lists its steps as patches, so all of the branch's
        // commits count, those it has applied too.
        let Some(branch) = commit_in(&state.rebase_apply.join("orig-head")) else {
            return Ok(Vec::new());
        };
        format!("{}\n^HEAD\n", branch.as_str())
    } else {
        let todo = if operation == OperationKind::Rebase {
            state.rebase_merge.join("git-rebase-todo")
        } else {
            state.sequencer.join("todo")
        };
        // That one still begins with the step Git stopped at.
        let stopped_at = usize::from(operation != OperationKind::Rebase);
        // There is none for a single commit.
        let todo = fs::read(todo).unwrap_or_default();
        let commits: String = String::from_utf8_lossy(&todo)
            .lines()
            .filter_map(commit_of_step)
            .skip(stopped_at)
            .flat_map(|commit| [commit, "\n"])
            .collect();
        if commits.is_empty() {
            return Ok(Vec::new());
        }
        arguments.extend(["--no-walk", "--diff-merges=first-parent"]);
        if operation == OperationKind::Revert {
            arguments.push("-R");
        }
        commits
    };
    arguments.push("--stdin");
    let listed = listing(
        repository,
        repository.git_read(worktree, arguments).stdin(revisions),
        cancellation,
    )?;
    Ok(written(&listed).collect())
}

/// The commit that a line of a to-do list applies.
fn commit_of_step(line: &str) -> Option<&str> {
    let mut words = line.split_whitespace();
    let commit = match words.next()? {
        "pick" | "p" | "reword" | "r" | "edit" | "e" | "squash" | "s" | "fixup" | "f"
        | "revert" => words.find(|word| !word.starts_with('-')),
        // Without the option there is only a label.
        "merge" | "m" => words
            .next()
            .filter(|option| option.eq_ignore_ascii_case("-c"))
            .and_then(|_| words.next()),
        _ => None,
    };
    commit.filter(|commit| commit.bytes().all(|digit| digit.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_to_do_list_names_the_commits_it_applies() {
        for (line, commit) in [
            ("pick 0a1b2c3 # subject", Some("0a1b2c3")),
            ("p 0a1b2c3 subject", Some("0a1b2c3")),
            ("revert 0a1b2c3 subject", Some("0a1b2c3")),
            ("fixup -C 0a1b2c3 # subject", Some("0a1b2c3")),
            ("merge -C 0a1b2c3 topic # subject", Some("0a1b2c3")),
            ("merge beef # subject", None),
            ("drop 0a1b2c3 # subject", None),
            ("exec make 0a1b2c3", None),
            ("update-ref refs/heads/topic", None),
            ("# pick 0a1b2c3", None),
            ("", None),
        ] {
            assert_eq!(commit_of_step(line), commit, "{line}");
        }
    }
}
