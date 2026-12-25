//! Keeps a person's own changes through the abort of a stopped operation.
//!
//! Git decides whether it aborts, exactly as it would without this: nothing is
//! changed first, so whatever Git refuses to overwrite still stops it. What it
//! would overwrite or delete without a word is copied beforehand, byte for
//! byte as it is on disk, because what Git stores of a file can lack what a
//! filter leaves out. The copies are in the repository's own Git directory and
//! outlive a crash.
//!
//! Afterwards a change goes back where the operation had left the file as it
//! is again now, which is a change to a file it had nothing to do with. Any
//! other stays among the copies, and the outcome says where.

use crate::{
    replaced_folders::{begun_at, leaves_files},
    stash::LISTING_LIMIT,
};
use cagents::{
    process::{CommandSpec, DEFAULT_STDERR_LIMIT},
    repository::{
        CancellationToken, MutationFailure, MutationOutcome, MutationScope, OperationKind,
        ProcessExecutor, RepoPath, RepositoryError, RepositoryService, ValidationError,
    },
};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs, io,
    os::unix::{
        ffi::OsStrExt as _,
        fs::{MetadataExt as _, PermissionsExt as _, symlink},
    },
    path::{Path, PathBuf},
};

/// In the repository's Git directory, a folder for each abort that has copies.
const KEPT: &str = "cagents-kept";
/// In such a folder, the files as they were on disk and as they were staged.
const FILES: &str = "files";
const STAGED: &str = "staged";
/// In such a folder until the abort has ended, naming its checkout. The abort
/// holds a lock on it, so one that nobody holds is of an abort cut short.
const UNFINISHED: &str = "unfinished";

/// How many files a notice names.
const NAMED: usize = 5;

/// How many paths one Git command is given.
const BATCH: usize = 256;

/// What the index or a tree has at a path, as Git's raw format says it.
/// `None` where it has nothing.
type Entry = Option<Object>;

#[derive(Clone, Debug, PartialEq, Eq)]
struct Object {
    mode: String,
    oid: String,
}

impl Object {
    fn is_submodule(&self) -> bool {
        self.mode == "160000"
    }
}

fn entry(mode: &str, oid: &str) -> Entry {
    (mode != "000000").then(|| Object {
        mode: mode.into(),
        oid: oid.into(),
    })
}

/// What was on disk at a path.
enum OnDisk {
    /// A copy, and how the file looked just before it was made.
    Copied(Looks),
    /// Nothing, where the operation had left a file.
    Deleted,
    /// Nothing worth keeping: as the operation left it, or a submodule, whose
    /// folder Git leaves alone.
    Unchanged,
}

/// Tells whether a file was written to since.
#[derive(PartialEq, Eq)]
struct Looks {
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Looks {
    fn of(file: &Path) -> io::Result<Self> {
        let found = file.symlink_metadata()?;
        Ok(Self {
            inode: found.ino(),
            size: found.size(),
            modified: (found.mtime(), found.mtime_nsec()),
            changed: (found.ctime(), found.ctime_nsec()),
        })
    }
}

/// A path where somebody's change would be taken away.
struct Edit {
    on_disk: OnDisk,
    staged: Entry,
    /// As the operation left it, if that is known.
    left: Option<Entry>,
    /// Whether the file is outside a sparse checkout. Staging it again would
    /// make it look deleted.
    sparse: bool,
}

pub(crate) struct KeptEdits<'a, E> {
    repository: &'a RepositoryService<E>,
    worktree: &'a Path,
    operation: OperationKind,
    edits: BTreeMap<RepoPath, Edit>,
    /// How long the names of this repository's objects are.
    digits: usize,
    /// Holds the copies.
    folder: tempfile::TempDir,
}

fn io_error(error: impl ToString) -> RepositoryError {
    ValidationError::Io(error.to_string()).into()
}

fn line(output: &[u8]) -> String {
    String::from_utf8_lossy(output.trim_ascii_end()).into_owned()
}

/// The entries on both sides in what Git's raw `-z` format lists:
/// ":<mode> <mode> <oid> <oid> <status>", then the path. Those in conflict
/// have none.
fn changes(listed: &[u8]) -> BTreeMap<RepoPath, (Entry, Entry)> {
    let mut fields = listed.split(|byte| *byte == 0);
    std::iter::from_fn(move || Some((fields.next()?, fields.next()?)))
        .filter_map(|(change, path)| {
            let change = std::str::from_utf8(change.strip_prefix(b":")?).ok()?;
            let mut words = change.split(' ');
            let (from, to) = (words.next()?, words.next()?);
            let (old, new) = (words.next()?, words.next()?);
            if words.next()? == "U" {
                return None;
            }
            let path = RepoPath::from_bytes(path).ok()?;
            Some((path, (entry(from, old), entry(to, new))))
        })
        .collect()
}

/// The words and the path of each entry that `ls-files` lists.
fn listed_files(listed: &[u8]) -> impl Iterator<Item = (Vec<&str>, RepoPath)> {
    listed.split(|byte| *byte == 0).filter_map(|entry| {
        let tab = entry.iter().position(|byte| *byte == b'\t')?;
        let words = std::str::from_utf8(&entry[..tab]).ok()?;
        let path = RepoPath::from_bytes(&entry[tab + 1..]).ok()?;
        Some((words.split(' ').collect(), path))
    })
}

/// What `update-index -z --index-info` reads. A file can only take a folder's
/// place, or the reverse, once what was there has gone.
fn index_info(entries: &[(&RepoPath, &Entry)], digits: usize) -> Vec<u8> {
    let (added, removed): (Vec<_>, Vec<_>) = entries.iter().partition(|(_, entry)| entry.is_some());
    let mut input = Vec::new();
    for (path, entry) in removed.into_iter().chain(added) {
        match entry {
            Some(object) => {
                input.extend_from_slice(format!("{} {}\t", object.mode, object.oid).as_bytes());
            }
            // The format wants an object here too, of the length it has.
            None => input.extend_from_slice(format!("0 {:0<digits$}\t", 0).as_bytes()),
        }
        input.extend_from_slice(path.as_bytes());
        input.push(0);
    }
    input
}

/// Nothing is there, or something that isn't a folder is in the way.
fn is_missing(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

/// The files that would have to go for a file to be written at `path`: the one
/// there, one that has the place of a folder above it, or all in a folder that
/// has its place.
fn occupants(worktree: &Path, path: &Path) -> io::Result<Vec<PathBuf>> {
    let mut above = path.ancestors().skip(1).collect::<Vec<_>>();
    // The checkout itself.
    above.pop();
    for folder in above.into_iter().rev() {
        match worktree.join(folder).symlink_metadata() {
            Ok(found) if found.is_dir() => {}
            Ok(_) => return Ok(vec![folder.to_owned()]),
            Err(error) if is_missing(&error) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        }
    }
    match worktree.join(path).symlink_metadata() {
        Ok(found) if found.is_dir() => {}
        Ok(_) => return Ok(vec![path.to_owned()]),
        Err(error) if is_missing(&error) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    }
    let mut files = Vec::new();
    let mut folders = vec![path.to_owned()];
    while let Some(folder) = folders.pop() {
        for found in worktree.join(&folder).read_dir()? {
            let found = found?;
            let path = folder.join(found.file_name());
            if found.file_type()?.is_dir() {
                folders.push(path);
            } else {
                files.push(path);
            }
        }
    }
    Ok(files)
}

fn copy_file(from: &Path, to: &Path) -> io::Result<()> {
    if let Some(folder) = to.parent() {
        fs::create_dir_all(folder)?;
    }
    if from.symlink_metadata()?.is_symlink() {
        symlink(fs::read_link(from)?, to)
    } else {
        fs::copy(from, to).map(drop)
    }
}

fn same_file(one: &Path, other: &Path) -> io::Result<bool> {
    let (first, second) = (one.symlink_metadata()?, other.symlink_metadata()?);
    if first.is_symlink() && second.is_symlink() {
        return Ok(fs::read_link(one)? == fs::read_link(other)?);
    }
    // Git keeps no other permission than this one.
    let executable = |file: &fs::Metadata| file.permissions().mode() & 0o100 != 0;
    Ok(first.is_file()
        && second.is_file()
        && first.len() == second.len()
        && executable(&first) == executable(&second)
        && fs::read(one)? == fs::read(other)?)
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

/// What `tree` and the index have, where that differs.
fn staged_since<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    tree: &str,
    cancellation: &CancellationToken,
) -> Result<BTreeMap<RepoPath, (Entry, Entry)>, RepositoryError> {
    let arguments = [
        "diff-index",
        "--cached",
        "-z",
        "--raw",
        "--no-abbrev",
        "--no-renames",
        "--ignore-submodules=none",
        tree,
        "--",
    ];
    read(repository, worktree, &arguments, cancellation).map(|listed| changes(&listed))
}

/// The files that Git didn't write last, with what the index has for them. It
/// goes by their size and times alone, so that a change which a filter hides
/// from it counts too.
fn written_since<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    cancellation: &CancellationToken,
) -> Result<BTreeMap<RepoPath, Entry>, RepositoryError> {
    let arguments = [
        "diff-files",
        "-z",
        "--raw",
        "--no-abbrev",
        "--no-renames",
        "--ignore-submodules=all",
    ];
    let listed = read(repository, worktree, &arguments, cancellation)?;
    Ok(changes(&listed)
        .into_iter()
        .map(|(path, (staged, _))| (path, staged))
        .collect())
}

/// What the index has at each of `paths`, without those it has nothing for.
fn staged_at<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    paths: &[&RepoPath],
    cancellation: &CancellationToken,
) -> Result<BTreeMap<RepoPath, Entry>, RepositoryError> {
    let mut found = BTreeMap::new();
    for some in paths.chunks(BATCH) {
        let command = repository
            .git_literal_read(worktree, ["ls-files", "--stage", "-z", "--"])
            .args(some.iter().map(|path| path.as_os_str()))
            .output_limits(LISTING_LIMIT, DEFAULT_STDERR_LIMIT);
        let listed = repository.run_checked(&command, cancellation)?.stdout;
        for (words, path) in listed_files(&listed) {
            if let [mode, oid, _] = words[..] {
                found.insert(path, entry(mode, oid));
            }
        }
    }
    Ok(found)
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

/// When Git wrote the state file `name`, if there is one.
fn written_at<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    name: &str,
    cancellation: &CancellationToken,
) -> Result<Option<(i64, i64)>, RepositoryError> {
    let path = read(
        repository,
        worktree,
        &["rev-parse", "--path-format=absolute", "--git-path", name],
        cancellation,
    )?;
    let path = Path::new(OsStr::from_bytes(path.strip_suffix(b"\n").unwrap_or(&path)));
    match path.symlink_metadata() {
        Ok(found) => Ok(Some((found.mtime(), found.mtime_nsec()))),
        Err(error) if is_missing(&error) => Ok(None),
        Err(error) => Err(io_error(error)),
    }
}

/// What `operation` left in the files.
struct Stopped {
    /// `None` where nothing tells it from what was changed since.
    left: Option<String>,
    /// Whether it stopped within a step rather than between two.
    within_step: bool,
}

/// Git records what a step that stopped has left, with the conflict markers
/// it wrote, as `AUTO_MERGE`. Unstashing over it replaces that record, so it
/// counts only if it is no newer than what Git writes last as it stops.
fn stopped<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    operation: OperationKind,
    conflicted: bool,
    cancellation: &CancellationToken,
) -> Result<Stopped, RepositoryError> {
    let written_last: &[&str] = match operation {
        OperationKind::Merge => &["MERGE_HEAD"],
        OperationKind::CherryPick => &["CHERRY_PICK_HEAD"],
        OperationKind::Revert => &["REVERT_HEAD"],
        // One for each of its backends.
        OperationKind::Rebase => &["REBASE_HEAD", "rebase-apply/orig-head"],
    };
    let mut stopped_at: Option<(i64, i64)> = None;
    for name in written_last {
        stopped_at = stopped_at.max(written_at(repository, worktree, name, cancellation)?);
    }
    let recorded_at = written_at(repository, worktree, "AUTO_MERGE", cancellation)?;
    if recorded_at.is_some() {
        let left = if recorded_at <= stopped_at {
            named(repository, worktree, "AUTO_MERGE^{tree}", cancellation)?
        } else {
            None
        };
        return Ok(Stopped {
            left,
            within_step: true,
        });
    }
    // Some strategies keep no record. A rebase also stops between two steps
    // with nothing to commit, and still names the last one.
    if conflicted || operation != OperationKind::Rebase && stopped_at.is_some() {
        return Ok(Stopped {
            left: None,
            within_step: true,
        });
    }
    Ok(Stopped {
        left: named(repository, worktree, "HEAD^{tree}", cancellation)?,
        within_step: false,
    })
}

impl<'a, E: ProcessExecutor> KeptEdits<'a, E> {
    /// Copies what aborting `operation` would take away though it isn't part
    /// of it. `None` if there is nothing of the kind.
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
        let since = |tree: &str| staged_since(repository, worktree, tree, cancellation);
        let mut conflicts = listed_files(&list(&["ls-files", "--unmerged", "-z"])?)
            .map(|(_, path)| path)
            .collect::<BTreeSet<_>>();
        let stopped = stopped(
            repository,
            worktree,
            operation,
            !conflicts.is_empty(),
            cancellation,
        )?;
        if stopped.within_step {
            // Those staged since. Between two steps, any that Git still lists
            // are of one that is committed.
            let resolved = list(&["ls-files", "--resolve-undo", "-z"])?;
            conflicts.extend(listed_files(&resolved).map(|(_, path)| path));
        }

        let target = begun_at(repository, worktree, operation, cancellation)?;
        let since_target = since(target.as_ref().unwrap_or(&head).as_str())?;
        let since_head = since(head.as_str())?;
        let since_left = stopped.left.as_deref().map(since).transpose()?;
        let written = written_since(repository, worktree, cancellation)?;
        // Files Git was told not to look at, which the above leaves out.
        let unseen = listed_files(&list(&["ls-files", "-v", "--stage", "-z"])?)
            .filter_map(|(words, path)| match words[..] {
                [tag, mode, oid, _] if tag == "S" || tag.starts_with(char::is_lowercase) => {
                    Some((path, (tag.eq_ignore_ascii_case("S"), entry(mode, oid))))
                }
                _ => None,
            })
            .collect::<BTreeMap<_, _>>();
        let staged = |path: &RepoPath| -> Entry {
            since_target
                .get(path)
                .or_else(|| since_head.get(path))
                .or_else(|| since_left.as_ref()?.get(path))
                .map(|(_, staged)| staged)
                .or_else(|| written.get(path))
                .or_else(|| unseen.get(path).map(|(_, staged)| staged))
                .cloned()
                .flatten()
        };
        let left = |path: &RepoPath| -> Option<Entry> {
            Some(match since_left.as_ref()?.get(path) {
                Some((left, _)) => left.clone(),
                None => staged(path),
            })
        };

        // Aborting puts back what is staged, and in a rebase whatever isn't as
        // Git wrote it.
        let mut overwritten = since_target.keys().collect::<BTreeSet<_>>();
        if operation == OperationKind::Rebase {
            overwritten.extend(written.keys());
            overwritten.extend(
                unseen
                    .keys()
                    .filter(|path| worktree.join(path.as_path()).symlink_metadata().is_ok()),
            );
        }
        let mut edits = BTreeMap::new();
        // Those of which more than the file on disk is to be copied.
        let mut staged_too = Vec::new();
        for path in overwritten {
            let (is_staged, was_left) = (staged(path), left(path));
            let put_back = since_target
                .get(path)
                .and_then(|(target, _)| target.as_ref());
            let submodule = [is_staged.as_ref(), put_back]
                .into_iter()
                .flatten()
                .any(Object::is_submodule);
            let there = if submodule {
                Vec::new()
            } else {
                occupants(worktree, path.as_path()).map_err(io_error)?
            };
            if there.is_empty() && !conflicts.contains(path) {
                let sparse = unseen.get(path).is_some_and(|(sparse, _)| *sparse);
                let deleted =
                    !submodule && !sparse && was_left.as_ref().is_some_and(Option::is_some);
                let differs = match &was_left {
                    Some(left) => is_staged != *left,
                    None => is_staged.is_some() && since_head.contains_key(path),
                };
                if differs
                    && is_staged
                        .as_ref()
                        .is_some_and(|staged| !staged.is_submodule())
                {
                    staged_too.push(path.clone());
                }
                if deleted || differs {
                    edits.insert(
                        path.clone(),
                        Edit {
                            on_disk: if deleted {
                                OnDisk::Deleted
                            } else {
                                OnDisk::Unchanged
                            },
                            staged: is_staged,
                            left: was_left,
                            sparse,
                        },
                    );
                }
            }
            for file in there {
                let path = RepoPath::from_bytes(file.as_os_str().as_bytes()).map_err(io_error)?;
                if conflicts.contains(&path) || edits.contains_key(&path) {
                    continue;
                }
                let (staged, left) = (staged(&path), left(&path));
                let as_staged =
                    staged.is_some() && !written.contains_key(&path) && !unseen.contains_key(&path);
                // What the operation left, or a commit has.
                let known = left.as_ref() == Some(&staged) || !since_head.contains_key(&path);
                if as_staged && known {
                    continue;
                }
                if !as_staged && staged.is_some() && left.as_ref() != Some(&staged) {
                    staged_too.push(path.clone());
                }
                let looks = Looks::of(&worktree.join(path.as_path())).map_err(io_error)?;
                edits.insert(
                    path,
                    Edit {
                        on_disk: OnDisk::Copied(looks),
                        staged,
                        left,
                        sparse: false,
                    },
                );
            }
        }
        if edits.is_empty() {
            return Ok(None);
        }

        let kept = repository.common_dir(worktree, cancellation)?.join(KEPT);
        fs::create_dir_all(&kept).map_err(io_error)?;
        let folder = tempfile::Builder::new()
            .prefix(&format!("{}-", operation.command()))
            .tempdir_in(kept)
            .map_err(io_error)?;
        for (path, edit) in &edits {
            if matches!(edit.on_disk, OnDisk::Copied(_)) {
                let copy = folder.path().join(FILES).join(path.as_path());
                copy_file(&worktree.join(path.as_path()), &copy).map_err(io_error)?;
            }
        }
        if !staged_too.is_empty() {
            let mut prefix = OsStr::new("--prefix=").to_owned();
            prefix.push(folder.path().join(STAGED));
            prefix.push("/");
            let paths = staged_too
                .iter()
                .flat_map(|path| path.as_bytes().iter().copied().chain([0]))
                .collect::<Vec<_>>();
            let command = repository
                .git_mutation(worktree, ["checkout-index", "--ignore-skip-worktree-bits"])
                .arg(prefix)
                .args(["-z", "--stdin"])
                .stdin(paths);
            repository.run_checked(&command, cancellation)?;
        }
        Ok(Some(Self {
            repository,
            worktree,
            operation,
            edits,
            digits: head.as_str().len(),
            folder,
        }))
    }

    /// Runs `abort`, then puts back the changes that can go back.
    pub(crate) fn through(
        self,
        abort: &CommandSpec,
        cancellation: &CancellationToken,
    ) -> MutationOutcome {
        let Self {
            repository,
            worktree,
            operation,
            mut edits,
            digits,
            folder,
        } = self;
        let ready = copy_again(worktree, folder.path(), &mut edits)
            .and_then(|()| mark_unfinished(worktree, folder.path()));
        let mark = match ready {
            Ok(mark) => mark,
            Err(error) => {
                return MutationOutcome::NotApplied {
                    failure: not_saved(error),
                };
            }
        };
        let kept = Kept {
            repository,
            worktree,
            edits,
            digits,
            folder: folder.keep(),
        };
        let outcome =
            repository.run_mutation(abort, Vec::new(), MutationScope::AllOrNothing, cancellation);
        // The caller giving up must not keep the changes away.
        let cancellation = &CancellationToken::new();
        let ended = matches!(outcome, MutationOutcome::Applied { .. })
            || !matches!(
                repository.operation_kind(worktree, cancellation),
                Ok(Some(current)) if current == operation
            );
        let not_back = kept.put_back(ended, cancellation);
        // From here on nothing needs finishing, and the outcome names what is
        // still in the folder.
        let _ = fs::remove_file(kept.folder.join(UNFINISHED));
        drop(mark);
        if not_back.is_empty() {
            let _ = fs::remove_dir_all(&kept.folder);
            return outcome;
        }
        kept.drop_copies_of_others(&not_back);
        with_notice(outcome, kept.notice(&not_back, operation))
    }
}

/// Copies those files again that were written to in the meantime.
fn copy_again(
    worktree: &Path,
    folder: &Path,
    edits: &mut BTreeMap<RepoPath, Edit>,
) -> io::Result<()> {
    for (path, edit) in edits {
        let OnDisk::Copied(before) = &mut edit.on_disk else {
            continue;
        };
        let file = worktree.join(path.as_path());
        match Looks::of(&file) {
            Ok(now) if now != *before => {
                let copy = folder.join(FILES).join(path.as_path());
                fs::remove_file(&copy)?;
                copy_file(&file, &copy)?;
                *before = now;
            }
            Ok(_) => {}
            // Deleted since. The copy does no harm.
            Err(error) if is_missing(&error) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Has the folder say that its abort hasn't ended, for as long as it takes.
fn mark_unfinished(worktree: &Path, folder: &Path) -> io::Result<fs::File> {
    use io::Write as _;
    let mut mark = fs::File::create(folder.join(UNFINISHED))?;
    // Without locks here, a later abort can't tell and says nothing.
    let _ = mark.lock();
    mark.write_all(worktree.canonicalize()?.as_os_str().as_bytes())?;
    Ok(mark)
}

/// Why nothing was aborted, where the changes couldn't be copied.
pub(crate) fn not_saved(error: impl std::fmt::Display) -> MutationFailure {
    MutationFailure::Rejected {
        reason: format!(
            "Your other changes couldn't be saved first, so nothing was aborted: {error}"
        ),
    }
}

/// The newest stash. Git puts there what it had set aside as an operation
/// began, if it can't put it back as that is aborted, and reports success.
pub(crate) fn newest_stash<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    cancellation: &CancellationToken,
) -> Result<Option<String>, RepositoryError> {
    named(repository, worktree, "refs/stash", cancellation)
}

/// `outcome`, with something that the person has to know besides.
pub(crate) fn with_notice(outcome: MutationOutcome, notice: String) -> MutationOutcome {
    let joined = |failure: MutationFailure| MutationFailure::Reconciliation {
        reason: format!("{failure}\n{notice}"),
    };
    match outcome {
        MutationOutcome::NotApplied { failure } => MutationOutcome::NotApplied {
            failure: joined(failure),
        },
        MutationOutcome::OutcomeUnknown { failure } => MutationOutcome::OutcomeUnknown {
            failure: joined(failure),
        },
        MutationOutcome::Applied { paths } => MutationOutcome::PartiallyApplied {
            paths,
            failures: vec![MutationFailure::Rejected { reason: notice }],
        },
        MutationOutcome::PartiallyApplied {
            paths,
            mut failures,
        } => {
            failures.push(MutationFailure::Rejected { reason: notice });
            MutationOutcome::PartiallyApplied { paths, failures }
        }
    }
}

/// Adds to `outcome` where the copies are that an abort in `worktree` left
/// behind when it was cut short. Each is named once.
pub(crate) fn with_unfinished<E: ProcessExecutor>(
    outcome: MutationOutcome,
    repository: &RepositoryService<E>,
    worktree: &Path,
) -> MutationOutcome {
    let found = || -> Option<Vec<String>> {
        let kept = repository
            .common_dir(worktree, &CancellationToken::new())
            .ok()?
            .join(KEPT);
        let checkout = worktree.canonicalize().ok()?;
        let mut folders = Vec::new();
        for folder in kept.read_dir().ok()?.flatten() {
            let folder = folder.path();
            let mark = folder.join(UNFINISHED);
            if fs::read(&mark).is_ok_and(|named| named == checkout.as_os_str().as_bytes())
                && fs::File::open(&mark).is_ok_and(|mark| mark.try_lock().is_ok())
                && fs::remove_file(&mark).is_ok()
            {
                folders.push(folder.display().to_string());
            }
        }
        (!folders.is_empty()).then_some(folders)
    };
    match found() {
        Some(folders) => with_notice(
            outcome,
            format!(
                "An earlier abort here was cut short. The files it could have changed are saved as they were before it in {}",
                folders.join(" and ")
            ),
        ),
        None => outcome,
    }
}

/// The copies while Git aborts and after.
struct Kept<'a, E> {
    repository: &'a RepositoryService<E>,
    worktree: &'a Path,
    edits: BTreeMap<RepoPath, Edit>,
    digits: usize,
    folder: PathBuf,
}

impl<E: ProcessExecutor> Kept<'_, E> {
    fn copy(&self, path: &RepoPath) -> PathBuf {
        self.folder.join(FILES).join(path.as_path())
    }

    /// Puts back what was on disk and staged, wherever the operation had left
    /// what is there now. Returns the paths of which something is only among
    /// the copies.
    fn put_back(&self, ended: bool, cancellation: &CancellationToken) -> BTreeSet<&RepoPath> {
        let paths = self.edits.keys().collect::<Vec<_>>();
        let now = staged_at(self.repository, self.worktree, &paths, cancellation);
        let written = written_since(self.repository, self.worktree, cancellation);
        let mut not_back = BTreeSet::new();
        let mut stage = Vec::new();
        for (path, edit) in &self.edits {
            let staged_now = now
                .as_ref()
                .ok()
                .map(|now| now.get(path).cloned().flatten());
            let returns = ended && !edit.sparse && staged_now.is_some() && edit.left == staged_now;
            // Whether the file there is what Git has just put back.
            let from_git = || {
                staged_now.as_ref().is_some_and(Option::is_some)
                    && written
                        .as_ref()
                        .is_ok_and(|written| !written.contains_key(path))
            };
            match &edit.on_disk {
                OnDisk::Copied(_) => {
                    if !self.put_back_file(path, returns, from_git)
                        && !self.is_what_was_left(path, edit, cancellation)
                    {
                        not_back.insert(path);
                        continue;
                    }
                }
                OnDisk::Deleted => {
                    let place = self.worktree.join(path.as_path());
                    // Only what is committed goes: nothing was here before.
                    if returns
                        && from_git()
                        && place.symlink_metadata().is_ok_and(|there| !there.is_dir())
                    {
                        let _ = fs::remove_file(place);
                    }
                }
                OnDisk::Unchanged => {}
            }
            if !ended
                || edit.left.as_ref() == Some(&edit.staged)
                || staged_now.as_ref() == Some(&edit.staged)
            {
                continue;
            }
            if returns {
                stage.push((path, &edit.staged));
            } else if edit.staged.is_some() {
                not_back.insert(path);
            }
        }
        if !stage.is_empty() {
            let command = self
                .repository
                .git_mutation(self.worktree, ["update-index", "-z", "--index-info"])
                .stdin(index_info(&stage, self.digits));
            if self.repository.run_checked(&command, cancellation).is_err() {
                not_back.extend(
                    stage
                        .into_iter()
                        .filter(|(_, staged)| staged.is_some())
                        .map(|(path, _)| path),
                );
            }
        }
        not_back
    }

    /// Whether the file is as it was, once it has been put back if it may be.
    fn put_back_file(&self, path: &RepoPath, returns: bool, from_git: impl Fn() -> bool) -> bool {
        let (copy, place) = (self.copy(path), self.worktree.join(path.as_path()));
        let same = || same_file(&copy, &place).unwrap_or(false);
        if same() {
            return true;
        }
        let free = match occupants(self.worktree, path.as_path()).as_deref() {
            Ok([]) => true,
            Ok([there]) => there == path.as_path() && from_git(),
            _ => false,
        };
        returns && free && self.write(&copy, &place).is_ok() && same()
    }

    /// Writes a copy of `copy` to `place` in one step.
    fn write(&self, copy: &Path, place: &Path) -> io::Result<()> {
        let ready = self.folder.join("ready");
        copy_file(copy, &ready)?;
        if let Some(folder) = place.parent() {
            fs::create_dir_all(folder)?;
        }
        match fs::rename(&ready, place) {
            Err(error) if error.kind() == io::ErrorKind::CrossesDevices => {
                fs::remove_file(&ready)?;
                // Through a link, the copy would land in what it leads to.
                match fs::remove_file(place) {
                    Err(error) if !is_missing(&error) => Err(error),
                    _ => copy_file(copy, place),
                }
            }
            renamed => renamed,
        }
    }

    /// Whether the copy has only what the operation itself wrote, though the
    /// file was written again since.
    fn is_what_was_left(
        &self,
        path: &RepoPath,
        edit: &Edit,
        cancellation: &CancellationToken,
    ) -> bool {
        let Some(Some(left)) = &edit.left else {
            return false;
        };
        if edit.staged.as_ref() != Some(left) {
            return false;
        }
        let mut option = OsStr::new("--path=").to_owned();
        option.push(path.as_os_str());
        let command = self
            .repository
            .git_mutation(self.worktree, ["cat-file", "--filters"])
            .arg(option)
            .arg(&left.oid)
            .output_limits(LISTING_LIMIT, DEFAULT_STDERR_LIMIT);
        let copy = self.copy(path);
        let plain = copy.symlink_metadata().is_ok_and(|copy| copy.is_file());
        plain
            && self
                .repository
                .run_checked(&command, cancellation)
                .is_ok_and(|written| fs::read(copy).is_ok_and(|copy| copy == written.stdout))
    }

    /// Leaves only what `not_back` names in the folder.
    fn drop_copies_of_others(&self, not_back: &BTreeSet<&RepoPath>) {
        for path in self.edits.keys().filter(|path| !not_back.contains(path)) {
            for part in [FILES, STAGED] {
                let part = self.folder.join(part);
                let copy = part.join(path.as_path());
                if fs::remove_file(&copy).is_err() {
                    continue;
                }
                // Goes on until a folder still has something in it.
                for folder in copy
                    .ancestors()
                    .skip(1)
                    .take_while(|folder| *folder != part)
                {
                    if fs::remove_dir(folder).is_err() {
                        break;
                    }
                }
            }
        }
    }

    fn notice(&self, not_back: &BTreeSet<&RepoPath>, operation: OperationKind) -> String {
        let folder = self.folder.display();
        if not_back.iter().any(|path| self.edits[*path].left.is_none()) {
            return format!(
                "Your own changes couldn't be told from the {}'s, so the files are saved as they were in {folder}",
                operation.noun()
            );
        }
        let mut names = not_back
            .iter()
            .take(NAMED)
            .map(|path| path.display().into_owned())
            .collect::<Vec<_>>()
            .join(", ");
        if let Some(more) = not_back.len().checked_sub(NAMED).filter(|more| *more > 0) {
            names.push_str(&format!(" and {more} more"));
        }
        format!("Your changes to {names} aren't in the checkout now. They are saved in {folder}")
    }
}
