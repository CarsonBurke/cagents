//! Keeps a person's own changes through the abort of a stopped operation.
//!
//! Aborting resets every file that is staged, and in a rebase every tracked
//! file, whether or not the operation had anything to do with it. What the
//! operation itself left is on record as `AUTO_MERGE`, so what differs from
//! that, apart from the conflicts, was changed since or was there before.
//!
//! All of it goes into a snapshot first. The changes are then taken out of the
//! index, where Git leaves alone what it doesn't have to put back, and are
//! staged again afterwards. A rebase overwrites the files too, so those are
//! copied, bytes and all, rather than read back through Git's filters. The
//! snapshot stays only where something couldn't be put back.

use crate::replaced_folders::{begun_at, leaves_files};
use crate::stash::LISTING_LIMIT;
use cagents::{
    process::{CommandSpec, DEFAULT_STDERR_LIMIT},
    repository::{
        CancellationToken, MutationFailure, MutationOutcome, MutationScope, OperationKind,
        ProcessExecutor, RepoPath, RepositoryError, RepositoryService, ValidationError,
    },
    worktree_content::Snapshot,
    worktree_snapshot::Contents,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs, io,
    os::unix::{ffi::OsStrExt as _, fs::symlink},
    path::{Path, PathBuf},
};

/// Inspections of a worktree remove a folder of this name that a crash left
/// behind. It is in the repository, so that copies can be renamed into place.
const SCRATCH_PREFIX: &str = "cagents-content-";

/// How many files a notice names.
const NAMED: usize = 5;

const SUBMODULE: &str = "160000";

/// What a tree has at a path, as Git's raw format says it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry {
    mode: String,
    oid: String,
}

impl Entry {
    fn exists(&self) -> bool {
        self.mode != "000000"
    }
}

/// One path that somebody changed.
struct Edit {
    /// As the operation left it.
    left: Entry,
    staged: Entry,
    work: Entry,
    /// As it is once aborted.
    target: Entry,
    /// Where the file is copied to, if aborting would overwrite it.
    copy: Option<PathBuf>,
}

impl Edit {
    /// Whether the change can go on top of what aborting puts back, as the
    /// operation didn't touch the file.
    fn returns(&self) -> bool {
        self.left == self.target
    }

    /// Whether aborting takes away something that only this change has.
    fn holds_content(&self) -> bool {
        self.work.exists() && self.work != self.target
            || self.staged.exists() && self.staged != self.left && self.staged != self.target
    }
}

pub(crate) struct KeptEdits<'a, E> {
    repository: &'a RepositoryService<E>,
    worktree: &'a Path,
    operation: OperationKind,
    snapshot: Snapshot,
    edits: BTreeMap<RepoPath, Edit>,
    /// The tree the operation left, if it is on record. Without it, its own
    /// changes are among the edits.
    left: Option<String>,
    /// Holds the copies.
    _scratch: tempfile::TempDir,
}

fn io_error(error: impl ToString) -> RepositoryError {
    ValidationError::Io(error.to_string()).into()
}

fn line(output: &[u8]) -> String {
    String::from_utf8_lossy(output.trim_ascii_end()).into_owned()
}

/// The entries on both sides in what Git's raw `-z` format lists:
/// ":<mode> <mode> <oid> <oid> <status>", then the path.
fn changes(listed: &[u8]) -> impl Iterator<Item = (RepoPath, Entry, Entry)> {
    let mut fields = listed.split(|byte| *byte == 0);
    std::iter::from_fn(move || Some((fields.next()?, fields.next()?))).filter_map(
        |(change, path)| {
            let change = std::str::from_utf8(change.strip_prefix(b":")?).ok()?;
            let mut words = change.split(' ').map(str::to_owned);
            let (from, to) = (words.next()?, words.next()?);
            let (old, new) = (words.next()?, words.next()?);
            Some((
                RepoPath::from_bytes(path).ok()?,
                Entry {
                    mode: from,
                    oid: old,
                },
                Entry { mode: to, oid: new },
            ))
        },
    )
}

/// The paths in what `ls-files` lists with a tab before each.
fn paths_after_tab(listed: &[u8]) -> impl Iterator<Item = (&[u8], RepoPath)> {
    listed.split(|byte| *byte == 0).filter_map(|entry| {
        let tab = entry.iter().position(|byte| *byte == b'\t')?;
        Some((&entry[..tab], RepoPath::from_bytes(&entry[tab + 1..]).ok()?))
    })
}

/// What `update-index -z --index-info` reads. A file can only take a folder's
/// place, or the reverse, once what was there has gone.
fn index_info<'e>(entries: impl Iterator<Item = (&'e RepoPath, &'e Entry)>) -> Vec<u8> {
    let (added, removed): (Vec<_>, Vec<_>) = entries.partition(|(_, entry)| entry.exists());
    removed
        .into_iter()
        .chain(added)
        .fold(Vec::new(), |mut input, (path, entry)| {
            input.extend_from_slice(format!("{} {}\t", entry.mode, entry.oid).as_bytes());
            input.extend_from_slice(path.as_bytes());
            input.push(0);
            input
        })
}

/// The paths where something is staged, rather than only taken away.
fn with_content<'e>(staged: &[(&'e RepoPath, &'e Edit)]) -> Vec<&'e RepoPath> {
    staged
        .iter()
        .filter(|(_, edit)| edit.staged.exists())
        .map(|(path, _)| *path)
        .collect()
}

/// Copies the index with its modification time, by which Git knows which files
/// it has to read again. A newer one would make it trust their times.
fn copy_index(index: &Path, copy: &Path) -> io::Result<()> {
    let mut original = fs::File::open(index)?;
    let modified = original.metadata()?.modified()?;
    let mut copy = fs::File::create(copy)?;
    io::copy(&mut original, &mut copy)?;
    copy.set_modified(modified)
}

fn copy_file(from: &Path, to: &Path) -> io::Result<()> {
    if from.symlink_metadata()?.is_symlink() {
        symlink(fs::read_link(from)?, to)
    } else {
        fs::copy(from, to).map(drop)
    }
}

fn same_file(one: &Path, other: &Path) -> io::Result<bool> {
    use std::os::unix::fs::PermissionsExt as _;
    let (first, second) = (one.symlink_metadata()?, other.symlink_metadata()?);
    if first.is_symlink() && second.is_symlink() {
        return Ok(fs::read_link(one)? == fs::read_link(other)?);
    }
    Ok(first.is_file()
        && second.is_file()
        && first.len() == second.len()
        && first.permissions().mode() == second.permissions().mode()
        && fs::read(one)? == fs::read(other)?)
}

/// Moves `copy` to `place`, whatever file is there.
fn put_in_place(copy: &Path, place: &Path) -> io::Result<()> {
    if let Some(folder) = place.parent() {
        fs::create_dir_all(folder)?;
    }
    match fs::rename(copy, place) {
        Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
            // Through a link, the copy would land in what it leads to.
            match fs::remove_file(place) {
                Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                _ => copy_file(copy, place),
            }
        }
        renamed => renamed,
    }
}

/// The trees a snapshot is made of, read through a copy of the index.
struct Trees<'a, E> {
    repository: &'a RepositoryService<E>,
    worktree: &'a Path,
    index: PathBuf,
    cancellation: &'a CancellationToken,
}

impl<E: ProcessExecutor> Trees<'_, E> {
    fn run(&self, arguments: &[&str], input: Option<Vec<u8>>) -> Result<Vec<u8>, RepositoryError> {
        let mut command = self
            .repository
            .git_mutation(
                self.worktree,
                ["-c", "core.splitIndex=false"]
                    .iter()
                    .chain(arguments)
                    .copied(),
            )
            .env("GIT_INDEX_FILE", self.index.as_os_str())
            .output_limits(LISTING_LIMIT, DEFAULT_STDERR_LIMIT);
        if let Some(input) = input {
            command = command.stdin(input);
        }
        Ok(self
            .repository
            .run_checked(&command, self.cancellation)?
            .stdout)
    }

    /// Settles each conflict on this side's version. Git can't write a tree
    /// otherwise, nor add a submodule in conflict that isn't checked out.
    fn settle(&self, unmerged: &[u8]) -> Result<(), RepositoryError> {
        let mut entries = BTreeMap::new();
        for (entry, path) in paths_after_tab(unmerged) {
            let entry = String::from_utf8_lossy(entry);
            let mut words = entry.split(' ');
            let (Some(mode), Some(oid), Some(stage)) = (words.next(), words.next(), words.next())
            else {
                continue;
            };
            let settled = entries.entry(path).or_insert_with(|| Entry {
                mode: "000000".into(),
                oid: "0".repeat(oid.len()),
            });
            if stage == "2" {
                *settled = Entry {
                    mode: mode.into(),
                    oid: oid.into(),
                };
            }
        }
        if entries.is_empty() {
            return Ok(());
        }
        self.run(
            &["update-index", "-z", "--index-info"],
            Some(index_info(entries.iter())),
        )
        .map(drop)
    }

    /// Has Git look at the files it was told to take as unchanged. Aborting a
    /// rebase puts those back all the same.
    fn look_everywhere(&self) -> Result<(), RepositoryError> {
        let tagged = self.run(&["ls-files", "-v", "-z"], None)?;
        let assumed = tagged
            .split(|byte| *byte == 0)
            .filter(|entry| entry.first().is_some_and(u8::is_ascii_lowercase))
            .filter_map(|entry| entry.get(2..))
            .flat_map(|path| path.iter().copied().chain([0]))
            .collect::<Vec<_>>();
        if assumed.is_empty() {
            return Ok(());
        }
        self.run(
            &["update-index", "--no-assume-unchanged", "-z", "--stdin"],
            Some(assumed),
        )
        .map(drop)
    }

    fn write(&self) -> Result<String, RepositoryError> {
        self.run(&["write-tree"], None).map(|tree| line(&tree))
    }
}

fn read<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    arguments: &[&str],
    cancellation: &CancellationToken,
) -> Result<Vec<u8>, RepositoryError> {
    let command: CommandSpec = repository
        .git_literal_read(worktree, arguments.iter().copied())
        .output_limits(LISTING_LIMIT, DEFAULT_STDERR_LIMIT);
    Ok(repository.run_checked(&command, cancellation)?.stdout)
}

fn compared<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    from: &str,
    to: &str,
    cancellation: &CancellationToken,
) -> Result<Vec<(RepoPath, Entry, Entry)>, RepositoryError> {
    let listed = read(
        repository,
        worktree,
        &[
            "diff-tree",
            "-r",
            "-z",
            "--raw",
            "--no-abbrev",
            "--no-renames",
            from,
            to,
            "--",
        ],
        cancellation,
    )?;
    Ok(changes(&listed).collect())
}

/// The object `revision` names, if there is one.
fn named<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    revision: &str,
    cancellation: &CancellationToken,
) -> Result<Option<String>, RepositoryError> {
    let command = repository.git_read(worktree, ["rev-parse", "--quiet", "--verify", revision]);
    let output = repository.run(&command, cancellation)?;
    Ok(output.success.then(|| line(&output.stdout)))
}

/// The tree that `operation` left the files as where Git recorded none: the
/// last commit's, if it stopped between two steps. `None` if a strategy that
/// keeps no record stopped at a conflict.
fn left_unrecorded<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    operation: OperationKind,
    conflicted: bool,
    cancellation: &CancellationToken,
) -> Result<Option<String>, RepositoryError> {
    let uncommitted = match operation {
        OperationKind::Merge => Some("MERGE_HEAD"),
        OperationKind::CherryPick => Some("CHERRY_PICK_HEAD"),
        OperationKind::Revert => Some("REVERT_HEAD"),
        OperationKind::Rebase => None,
    };
    if conflicted {
        return Ok(None);
    }
    if let Some(revision) = uncommitted
        && named(repository, worktree, revision, cancellation)?.is_some()
    {
        return Ok(None);
    }
    named(repository, worktree, "HEAD^{tree}", cancellation)
}

impl<'a, E: ProcessExecutor> KeptEdits<'a, E> {
    /// Saves what aborting `operation` would take away though it isn't part of
    /// it. `None` if there is nothing of the kind.
    pub(crate) fn save(
        repository: &'a RepositoryService<E>,
        worktree: &'a Path,
        operation: OperationKind,
        cancellation: &CancellationToken,
    ) -> Result<Option<Self>, RepositoryError> {
        let Some(head) = repository.resolve_head(worktree, cancellation)? else {
            return Ok(None);
        };
        if leaves_files(repository, worktree, operation, &head, cancellation)? {
            return Ok(None);
        }
        let list = |arguments: &[&str]| read(repository, worktree, arguments, cancellation);
        let unmerged = list(&["ls-files", "--unmerged", "-z"])?;
        // With the conflict markers it wrote.
        let recorded = named(repository, worktree, "AUTO_MERGE^{tree}", cancellation)?;
        let head_tree = format!("{}^{{tree}}", head.as_str());
        let mut conflicts = paths_after_tab(&unmerged)
            .map(|(_, path)| path)
            .collect::<BTreeSet<_>>();
        let left = if recorded.is_some() {
            // Those staged since. Without the record, any that Git still lists
            // are of a step that is committed.
            let resolved = list(&["ls-files", "--resolve-undo", "-z"])?;
            conflicts.extend(paths_after_tab(&resolved).map(|(_, path)| path));
            recorded
        } else {
            left_unrecorded(
                repository,
                worktree,
                operation,
                !unmerged.is_empty(),
                cancellation,
            )?
        };

        let common = repository.common_dir(worktree, cancellation)?;
        let scratch = tempfile::Builder::new()
            .prefix(SCRATCH_PREFIX)
            .tempdir_in(common)
            .map_err(io_error)?;
        let index = list(&["rev-parse", "--path-format=absolute", "--git-path", "index"])?;
        let index = PathBuf::from(OsStr::from_bytes(
            index.strip_suffix(b"\n").unwrap_or(&index),
        ));
        let trees = Trees {
            repository,
            worktree,
            index: scratch.path().join("index"),
            cancellation,
        };
        copy_index(&index, &trees.index).map_err(io_error)?;
        trees.settle(&unmerged)?;
        let staged = trees.write()?;
        trees.look_everywhere()?;
        trees.run(&["add", "--update"], None)?;
        let work = trees.write()?;

        let base = left.as_deref().unwrap_or(&head_tree);
        let compare = |to: &str| -> Result<_, RepositoryError> {
            compared(repository, worktree, base, to, cancellation)
        };
        let mut edits = BTreeMap::new();
        for (path, left, now) in compare(&work)? {
            edits.insert(
                path,
                Edit {
                    staged: left.clone(),
                    target: left.clone(),
                    left,
                    work: now,
                    copy: None,
                },
            );
        }
        for (path, left, now) in compare(&staged)? {
            edits
                .entry(path)
                .or_insert_with(|| Edit {
                    work: left.clone(),
                    staged: left.clone(),
                    target: left.clone(),
                    left,
                    copy: None,
                })
                .staged = now;
        }
        edits.retain(|path, _| !conflicts.contains(path));
        if edits.is_empty() {
            return Ok(None);
        }
        let target = begun_at(repository, worktree, operation, cancellation)?
            .as_ref()
            .map_or_else(
                || head_tree.clone(),
                |commit| format!("{}^{{tree}}", commit.as_str()),
            );
        for (path, _, target) in compare(&target)? {
            if let Some(edit) = edits.get_mut(&path) {
                edit.target = target;
            }
        }
        if operation == OperationKind::Rebase {
            for (number, (path, edit)) in edits.iter_mut().enumerate() {
                if edit.returns() && edit.work.exists() && edit.work.mode != SUBMODULE {
                    let copy = scratch.path().join(number.to_string());
                    copy_file(&worktree.join(path.as_path()), &copy).map_err(io_error)?;
                    edit.copy = Some(copy);
                }
            }
        }
        let branch = repository.symbolic_head(worktree, cancellation)?;
        let snapshot = Contents {
            repository: worktree,
            worktree,
            branch: branch
                .as_ref()
                .map(|name| name.as_str())
                .map(|name| name.strip_prefix("refs/heads/").unwrap_or(name)),
            head: head.as_str(),
            index: &staged,
            work: &work,
            untracked: None,
            abandoned: &[],
        }
        .store(cancellation)
        .map_err(io_error)?;
        Ok(Some(Self {
            repository,
            worktree,
            operation,
            snapshot,
            edits,
            left,
            _scratch: scratch,
        }))
    }

    /// Runs `abort` with the changes out of its way, then puts them back.
    pub(crate) fn through(
        self,
        abort: &CommandSpec,
        cancellation: &CancellationToken,
    ) -> MutationOutcome {
        let staged = self.returning().filter(|(_, edit)| {
            // Git takes a new file it only knows the name of for a staged one.
            edit.staged != edit.left || !edit.left.exists()
        });
        let input = index_info(staged.map(|(path, edit)| (path, &edit.left)));
        if let Err(failure) = self.stage(input, cancellation) {
            // One that was cut short may have gone through.
            let failure = if self.put_back(false).is_empty() {
                self.forget();
                failure
            } else {
                self.with_snapshot(&failure)
            };
            return MutationOutcome::NotApplied { failure };
        }
        let outcome = self.repository.run_mutation(
            abort,
            Vec::new(),
            MutationScope::AllOrNothing,
            cancellation,
        );
        // However it ended, the changes go back.
        let ended = matches!(outcome, MutationOutcome::Applied { .. })
            || !matches!(
                self.repository
                    .operation_kind(self.worktree, &CancellationToken::new()),
                Ok(Some(current)) if current == self.operation
            );
        let lost = self.put_back(ended);
        let failure = match outcome {
            // Git may have been at the files when it was cut short.
            MutationOutcome::OutcomeUnknown { failure } if !ended => {
                return MutationOutcome::OutcomeUnknown {
                    failure: self.with_snapshot(&failure),
                };
            }
            outcome if lost.is_empty() => {
                self.forget();
                return outcome;
            }
            MutationOutcome::NotApplied { failure } if !ended => {
                return MutationOutcome::NotApplied {
                    failure: self.with_snapshot(&failure),
                };
            }
            MutationOutcome::NotApplied { failure }
            | MutationOutcome::OutcomeUnknown { failure } => vec![failure],
            MutationOutcome::PartiallyApplied { failures, .. } => failures,
            MutationOutcome::Applied { .. } => Vec::new(),
        };
        MutationOutcome::PartiallyApplied {
            paths: Vec::new(),
            failures: std::iter::once(MutationFailure::Rejected {
                reason: self.not_put_back(&lost),
            })
            .chain(failure)
            .collect(),
        }
    }

    fn returning(&self) -> impl Iterator<Item = (&RepoPath, &Edit)> {
        self.edits
            .iter()
            .filter(|(_, edit)| self.left.is_some() && edit.returns())
    }

    /// Changes the entries in the checkout's own index.
    fn stage(
        &self,
        input: Vec<u8>,
        cancellation: &CancellationToken,
    ) -> Result<(), MutationFailure> {
        if input.is_empty() {
            return Ok(());
        }
        let command = self
            .repository
            .git_mutation(self.worktree, ["update-index", "-z", "--index-info"])
            .stdin(input);
        match self.repository.run_mutation(
            &command,
            Vec::new(),
            MutationScope::AllOrNothing,
            cancellation,
        ) {
            MutationOutcome::NotApplied { failure }
            | MutationOutcome::OutcomeUnknown { failure } => Err(failure),
            MutationOutcome::Applied { .. } | MutationOutcome::PartiallyApplied { .. } => Ok(()),
        }
    }

    /// Puts back the files, then what was staged, wherever nobody else has
    /// changed something since. Returns the paths whose changes are only in
    /// the snapshot now.
    fn put_back(&self, aborted: bool) -> Vec<&RepoPath> {
        // The caller giving up must not keep the changes away.
        let cancellation = &CancellationToken::new();
        let mut lost = self
            .edits
            .iter()
            .filter(|(_, edit)| aborted && !(self.left.is_some() && edit.returns()))
            .filter(|(_, edit)| edit.holds_content())
            .map(|(path, _)| path)
            .collect::<BTreeSet<_>>();
        lost.extend(self.put_back_files(cancellation));
        lost.extend(self.put_back_staged(cancellation));
        lost.into_iter().collect()
    }

    fn put_back_files(&self, cancellation: &CancellationToken) -> Vec<&RepoPath> {
        // The others leave alone a file whose entry they don't change.
        if self.operation != OperationKind::Rebase {
            return Vec::new();
        }
        // A rebase that set changes aside as it began has put those back.
        let changed = read(
            self.repository,
            self.worktree,
            &[
                "-c",
                "diff.autoRefreshIndex=true",
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                "--no-relative",
                "--name-only",
                "-z",
            ],
            cancellation,
        )
        .map(|listed| {
            listed
                .split(|byte| *byte == 0)
                .filter_map(|path| RepoPath::from_bytes(path).ok())
                .collect::<BTreeSet<_>>()
        });
        let mut lost = Vec::new();
        for (path, edit) in self.returning() {
            let place = self.worktree.join(path.as_path());
            let there = place.symlink_metadata();
            let untouched = edit.left.exists()
                && changed
                    .as_ref()
                    .is_ok_and(|changed| !changed.contains(path));
            if let Some(copy) = &edit.copy {
                let done = match &there {
                    Ok(_) => {
                        same_file(copy, &place).unwrap_or(false)
                            || untouched && put_in_place(copy, &place).is_ok()
                    }
                    Err(error) => {
                        error.kind() == io::ErrorKind::NotFound
                            && put_in_place(copy, &place).is_ok()
                    }
                };
                if !done {
                    lost.push(path);
                }
            } else if !edit.work.exists() && untouched && there.is_ok_and(|there| !there.is_dir()) {
                // Left there, it is only what is committed.
                let _ = fs::remove_file(&place);
            }
        }
        lost
    }

    fn put_back_staged(&self, cancellation: &CancellationToken) -> Vec<&RepoPath> {
        let staged = self
            .returning()
            .filter(|(_, edit)| edit.staged != edit.left)
            .collect::<Vec<_>>();
        let (Some(left), false) = (&self.left, staged.is_empty()) else {
            return Vec::new();
        };
        let listed = read(
            self.repository,
            self.worktree,
            &[
                "diff-index",
                "--cached",
                "-z",
                "--raw",
                "--no-abbrev",
                "--no-renames",
                left,
                "--",
            ],
            cancellation,
        );
        let known = listed.is_ok();
        let now = changes(&listed.unwrap_or_default())
            .map(|(path, _, entry)| (path, entry))
            .collect::<BTreeMap<_, _>>();
        // Somebody else's change to the entry stays.
        let (free, taken): (Vec<_>, Vec<_>) = staged
            .into_iter()
            .filter(|(path, edit)| now.get(*path) != Some(&edit.staged))
            .partition(|(path, _)| known && !now.contains_key(*path));
        let mut lost = with_content(&taken);
        let input = index_info(free.iter().map(|(path, edit)| (*path, &edit.staged)));
        if self.stage(input, cancellation).is_err() {
            lost.extend(with_content(&free));
        }
        lost
    }

    fn forget(&self) {
        let command = self.repository.git_mutation(
            self.worktree,
            [
                "update-ref",
                "-d",
                &self.snapshot.refname,
                &self.snapshot.oid,
            ],
        );
        // One that stays takes little space and does no harm.
        let _ = self.repository.run(&command, &CancellationToken::new());
    }

    fn how_to_get_one(&self) -> String {
        format!(
            "To get one back, run git restore --source={} -- FILE",
            self.snapshot.refname
        )
    }

    fn with_snapshot(&self, failure: &MutationFailure) -> MutationFailure {
        MutationFailure::Reconciliation {
            reason: format!(
                "{failure}\nThe files as they were before are saved. {}",
                self.how_to_get_one()
            ),
        }
    }

    fn not_put_back(&self, lost: &[&RepoPath]) -> String {
        if self.left.is_none() {
            return format!(
                "Your own changes couldn't be told from the {}'s, so all of the changed files are saved as they were. {}",
                self.operation.noun(),
                self.how_to_get_one()
            );
        }
        let mut names = lost
            .iter()
            .take(NAMED)
            .map(|path| path.display().into_owned())
            .collect::<Vec<_>>()
            .join(", ");
        if let Some(more) = lost.len().checked_sub(NAMED).filter(|more| *more > 0) {
            names.push_str(&format!(" and {more} more"));
        }
        format!(
            "Your changes to {names} couldn't be put back, but they are saved. {}",
            self.how_to_get_one()
        )
    }
}
