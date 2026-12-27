//! Snapshots taken before aborting a stopped Git operation, and restoring
//! uncommitted edits from them afterwards.
//!
//! Snapshots use the same stash-shaped format under `refs/cagents/snapshots/`
//! that worktree removal writes, with the tree of
//! [`RepositoryService::operation_base`] kept as a second parent of the index
//! commit and named by `Cagents-Abort-Base`. Unmerged entries in the index are
//! normalized to that base tree inside a temporary index copy so `git write-tree`
//! succeeds without touching the worktree's real index.
//!
//! The snapshot holds every tracked file as it is on disk. It is deleted only
//! when that is all the operation's own or in `HEAD`, or when the abort is seen
//! to have changed nothing.

use crate::{replaced_folders::Written, stash::LISTING_LIMIT};
use cagents::{
    process::{CommandSpec, DEFAULT_STDERR_LIMIT},
    repository::{
        CancellationToken, MutationFailure, MutationOutcome, OperationBase, OperationKind,
        ProcessExecutor, RepoPath, RepositoryError, RepositoryService, ValidationError,
    },
    worktree_cleanup,
    worktree_content::{SNAPSHOT_ABORT_TRAILER, SNAPSHOT_REFS, Snapshot},
    worktree_snapshot::IDENTITY,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ffi::{OsStr, OsString},
    fs,
    io::{self, Write as _},
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

/// A snapshot saved right before `git <operation> --abort`.
pub(crate) struct SavedAbort {
    pub(crate) snapshot: Snapshot,
    /// How many files [`restore`] puts back: those with staged or unstaged
    /// changes beyond the operation's base, and the untracked files that
    /// aborting puts others in the place of.
    pub(crate) restorable_files: u32,
    /// Files still in conflict that hold something beyond the base. They may
    /// hold a half-made resolution or only Git's conflict markers, so
    /// [`restore`] leaves them in the snapshot.
    pub(crate) conflicted: Vec<RepoPath>,
    base: OperationBase,
    captured: Captured,
}

impl SavedAbort {
    /// Whether deleting the snapshot loses nothing of the user's.
    pub(crate) fn holds_nothing(&self) -> bool {
        self.restorable_files == 0 && self.conflicted.is_empty()
    }
}

/// The state of a worktree that an abort can take away.
#[derive(PartialEq, Eq)]
struct Captured {
    head: String,
    index_tree: String,
    work_tree: String,
    unmerged: BTreeSet<Vec<u8>>,
    untracked: BTreeSet<Vec<u8>>,
    untracked_tree: Option<String>,
}

/// Snapshot options that avoid mutating or consulting optional caches and
/// keep path handling consistent with [`cagents::worktree_snapshot`].
const SNAPSHOT_CONFIG: [&str; 14] = [
    "-c",
    "core.splitIndex=false",
    "-c",
    "index.sparse=false",
    "-c",
    "core.untrackedCache=false",
    "-c",
    "core.ignoreCase=false",
    "-c",
    "gc.auto=0",
    "-c",
    "maintenance.auto=false",
    // Refuses to add a file whose line endings Git would change.
    "-c",
    "core.safecrlf=false",
];

/// Trailer naming the commit whose tree is the operation's own stopped state.
const ABORT_BASE_TRAILER: &str = "Cagents-Abort-Base";

/// Trailer naming a commit whose tree lists [`SavedAbort::conflicted`].
const ABORT_CONFLICTS_TRAILER: &str = "Cagents-Abort-Conflicts";

/// The untracked files that putting back `put_back` overwrites: those at its
/// paths, and those standing where it needs a folder. Git does so only to
/// ignored files, and refuses to abort over any other.
fn overwritten_untracked(
    worktree: &Path,
    put_back: &[Written],
    tracked: &HashSet<Vec<u8>>,
) -> BTreeSet<Vec<u8>> {
    let mut overwritten = BTreeSet::new();
    for file in put_back {
        let mut reached = PathBuf::new();
        for part in file.path.as_path().components() {
            reached.push(part);
            match worktree.join(&reached).symlink_metadata() {
                Ok(found) if found.is_dir() => {}
                Ok(found) if found.is_file() || found.is_symlink() => {
                    let name = reached.as_os_str().as_bytes();
                    if !tracked.contains(name) {
                        overwritten.insert(name.to_vec());
                    }
                    break;
                }
                _ => break,
            }
        }
    }
    overwritten
}

/// Reads the worktree's staged and unstaged state, and the untracked files that
/// putting back `put_back` overwrites, into trees. Other untracked files stay
/// where they are, however many or large, so they aren't read.
///
/// Works on a temporary copy of the index so the worktree's real index,
/// working files and in-progress operation state are untouched.
fn capture<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    base_tree: &str,
    put_back: &[Written],
    cancellation: &CancellationToken,
) -> Result<Captured, String> {
    let helper = Git {
        repository,
        worktree,
        index: None,
        cancellation,
    };
    let head = helper
        .answer(["rev-parse", "-q", "--verify", "HEAD^{commit}"])?
        .map(trim_line)
        .filter(|oid| !oid.is_empty())
        .ok_or_else(|| "HEAD has no commits, so the worktree can't be saved first".to_owned())?;
    let admin = PathBuf::from(OsStr::from_bytes(
        helper
            .checked(&helper.command(["rev-parse", "--path-format=absolute", "--git-dir"]))?
            .trim_ascii_end(),
    ));
    let common = PathBuf::from(OsStr::from_bytes(
        helper
            .checked(&helper.command(["rev-parse", "--path-format=absolute", "--git-common-dir"]))?
            .trim_ascii_end(),
    ));
    let scratch = tempfile::Builder::new()
        .prefix("cagents-abort-")
        .tempdir_in(&common)
        .map_err(|error| error.to_string())?;
    let temp_index = scratch.path().join("index");
    copy_index(&admin.join("index"), &temp_index).map_err(|error| error.to_string())?;

    let indexed = Git {
        repository,
        worktree,
        index: Some(&temp_index),
        cancellation,
    };

    // "<tag> <mode> <oid> <stage>\t<path>"
    let listed = indexed.read(["ls-files", "-z", "-v", "-s"])?;
    let mut assumed = Vec::new();
    let mut unmerged = BTreeSet::new();
    let mut tracked = HashSet::new();
    for record in nul_records(&listed) {
        let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
            return Err("unexpected ls-files output".into());
        };
        let (meta, path) = (&record[..tab], &record[tab + 1..]);
        tracked.insert(path.to_vec());
        let mut parts = meta.split(|byte| *byte == b' ');
        let (tag, _, _, stage) = (parts.next(), parts.next(), parts.next(), parts.next());
        if stage != Some(b"0".as_slice()) {
            unmerged.insert(path.to_vec());
        }
        if tag
            .and_then(|tag| tag.first())
            .is_some_and(u8::is_ascii_lowercase)
        {
            assumed.push(path.to_vec());
        }
    }
    if !assumed.is_empty() {
        indexed.checked(
            &indexed
                .command(["update-index", "--no-assume-unchanged", "-z", "--stdin"])
                .stdin(nul_joined(&assumed)),
        )?;
    }
    // `git write-tree` refuses unmerged index stages (1/2/3). Replace only
    // unmerged paths in the temporary index with their stage-0 entry from
    // `base_tree` (or remove them if absent there) so every stage-0 staged
    // change stays intact in `index_tree`.
    let mut absent_from_base = Vec::new();
    if !unmerged.is_empty() {
        let base_entries = indexed.tree_entries(base_tree)?;
        let mut updates = Vec::new();
        for path in &unmerged {
            push_index_update(&mut updates, path, None, head.len());
            match base_entries.get(path) {
                Some(entry) => push_index_update(&mut updates, path, Some(entry), head.len()),
                None => absent_from_base.push(path),
            }
        }
        indexed.update_index(updates)?;
    }

    let index_tree = indexed.line(["write-tree"])?;
    indexed.read(["add", "-u", "--sparse"])?;
    // `add -u` skips an unmerged path that the base lacks (for example a
    // both-deleted conflict recreated on disk); add regular files and symlinks
    // back explicitly. `-f` ensures an ignored one never fails snapshotting.
    absent_from_base.retain(|path| {
        worktree
            .join(OsStr::from_bytes(path))
            .symlink_metadata()
            .is_ok_and(|metadata| !metadata.is_dir())
    });
    if !absent_from_base.is_empty() {
        indexed.add_paths(absent_from_base)?;
    }
    let work_tree = indexed.line(["write-tree"])?;

    let untracked = overwritten_untracked(worktree, put_back, &tracked);
    let untracked_tree = if untracked.is_empty() {
        None
    } else {
        let untracked_index = scratch.path().join("untracked-index");
        let only = Git {
            repository,
            worktree,
            index: Some(&untracked_index),
            cancellation,
        };
        only.read(["read-tree", "--empty"])?;
        only.add_paths(&untracked)?;
        Some(only.line(["write-tree"])?)
    };

    Ok(Captured {
        head,
        index_tree,
        work_tree,
        unmerged,
        untracked,
        untracked_tree,
    })
}

/// Saves what [`capture`] reads to a `refs/cagents/snapshots/` ref before
/// `git <operation> --abort` runs.
pub(crate) fn save<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    operation: OperationKind,
    put_back: &[Written],
    cancellation: &CancellationToken,
) -> Result<SavedAbort, String> {
    let base = repository
        .operation_base(worktree, operation, cancellation)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "HEAD has no commits, so the worktree can't be saved first".to_owned())?;
    let captured = capture(repository, worktree, &base.tree, put_back, cancellation)?;
    let helper = Git {
        repository,
        worktree,
        index: None,
        cancellation,
    };
    let head = &captured.head;
    let branch = helper
        .answer(["symbolic-ref", "-q", "HEAD"])?
        .map(trim_line)
        .filter(|name| !name.is_empty())
        .map(|name| match name.strip_prefix("refs/heads/") {
            Some(short) => short.to_owned(),
            None => name,
        });

    let changed_on_disk = helper.diff_tree_names(&base.tree, &captured.work_tree)?;
    // Beyond the operation's own stopped tree, a conflict's change is the
    // user's. Beyond `HEAD`, it can be the markers Git wrote.
    let (conflicted, changed_on_disk): (Vec<_>, Vec<_>) = changed_on_disk
        .into_iter()
        .partition(|path| !base.left_by_operation && captured.unmerged.contains(path));
    let mut restorable: BTreeSet<Vec<u8>> = helper
        .diff_tree_names(&base.tree, &captured.index_tree)?
        .into_iter()
        .collect();
    restorable.extend(changed_on_disk);
    restorable.extend(captured.untracked.iter().cloned());
    let restorable_files = u32::try_from(restorable.len()).unwrap_or(u32::MAX);

    let short = &head[..12.min(head.len())];
    let subject = format!("{}: {short}", branch.as_deref().unwrap_or("(no branch)"));
    let base_commit = helper.commit_tree(
        &base.tree,
        &[head.as_str()],
        &format!("operation base on {subject}"),
    )?;
    let conflicts_commit = if conflicted.is_empty() {
        None
    } else {
        let tree = helper.tree_of(&conflicted, [&captured.work_tree, &base.tree], head.len())?;
        Some(helper.commit_tree(&tree, &[], &format!("conflicts on {subject}"))?)
    };
    let mut index_parents = vec![head.as_str(), base_commit.as_str()];
    index_parents.extend(conflicts_commit.as_deref());
    let index_commit = helper.commit_tree(
        &captured.index_tree,
        &index_parents,
        &format!("index on {subject}"),
    )?;
    let untracked_commit = captured
        .untracked_tree
        .as_deref()
        .map(|tree| helper.commit_tree(tree, &[], &format!("untracked files on {subject}")))
        .transpose()?;
    let mut parents = vec![head.as_str(), index_commit.as_str()];
    if let Some(untracked) = untracked_commit.as_deref() {
        parents.push(untracked);
    }
    // Names no `Cagents-Worktree`, from which `cagents work restore` would
    // make a removed worktree again.
    let mut message = format!(
        "WIP on {subject}\n\n{SNAPSHOT_ABORT_TRAILER}: {}\n{ABORT_BASE_TRAILER}: {base_commit}\n",
        operation.command(),
    );
    if let Some(conflicts) = &conflicts_commit {
        message.push_str(&format!("{ABORT_CONFLICTS_TRAILER}: {conflicts}\n"));
    }
    let oid = helper.commit_tree(&captured.work_tree, &parents, &message)?;

    let mut millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let mut refname = format!("{SNAPSHOT_REFS}{millis}-{short}");
    for _ in 0..16 {
        if helper
            .answer(["rev-parse", "-q", "--verify", &refname])?
            .is_none()
        {
            break;
        }
        millis += 1;
        refname = format!("{SNAPSHOT_REFS}{millis}-{short}");
    }
    let reflog = format!("cagents: snapshot before aborting {}", operation.noun());
    helper.checked(&helper.command(["update-ref", "-m", &reflog, &refname, &oid, ""]))?;

    Ok(SavedAbort {
        snapshot: Snapshot { refname, oid },
        restorable_files,
        conflicted: conflicted
            .iter()
            .map(|path| RepoPath::from_bytes(path).map_err(|error| error.to_string()))
            .collect::<Result<_, _>>()?,
        base,
        captured,
    })
}

/// Whether the worktree still holds just what `saved` does.
pub(crate) fn is_unchanged<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    saved: &SavedAbort,
    put_back: &[Written],
    cancellation: &CancellationToken,
) -> Result<bool, String> {
    capture(
        repository,
        worktree,
        &saved.base.tree,
        put_back,
        cancellation,
    )
    .map(|now| now == saved.captured)
}

/// Removes the ref of a snapshot that holds nothing of the user's, or nothing
/// that isn't still in the worktree.
pub(crate) fn forget<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    snapshot: &Snapshot,
) {
    let command = repository
        .git_mutation(
            worktree,
            ["update-ref", "-d", &snapshot.refname, &snapshot.oid],
        )
        .env("GIT_OPTIONAL_LOCKS", "0");
    let _ = repository.run(&command, &CancellationToken::new());
}

/// Restores staged, unstaged and untracked edits saved in `snapshot_ref`
/// before an abort.
///
/// Paths that already match the saved state (such as unstaged edits kept by
/// `git merge --abort` or `git cherry-pick --abort`) are left as-is. Paths
/// modified differently since the abort are 3-way merged when possible, and
/// left untouched with a clear message if they conflict.
pub(crate) fn restore<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    snapshot_ref: &str,
    cancellation: &CancellationToken,
) -> Result<MutationOutcome, RepositoryError> {
    let _protection = worktree_cleanup::protect(worktree)
        .map_err(|error| ValidationError::Io(error.to_string()))?;
    if !is_valid_snapshot_ref(snapshot_ref) {
        return Ok(rejected(format!("{snapshot_ref} is not a snapshot.")));
    }
    if let Some(kind) = repository.operation_kind(worktree, cancellation)? {
        return Ok(rejected(format!(
            "Finish or abort the {} before restoring the snapshot.",
            kind.noun()
        )));
    }
    let unmerged = repository.run_checked(
        &repository.git_literal_read(worktree, ["ls-files", "--unmerged", "-z"]),
        cancellation,
    )?;
    if !unmerged.stdout.is_empty() {
        return Ok(rejected(
            "Resolve the conflicts before restoring the snapshot.",
        ));
    }

    let helper = Git {
        repository,
        worktree,
        index: None,
        cancellation,
    };
    let Some(work_tree) = helper
        .answer([
            "rev-parse",
            "-q",
            "--verify",
            &format!("{snapshot_ref}^{{tree}}"),
        ])
        .map_err(snapshot_error)?
        .map(trim_line)
        .filter(|oid| !oid.is_empty())
    else {
        return Ok(rejected(format!(
            "The snapshot {snapshot_ref} was not found."
        )));
    };
    let Some(index_tree) = helper
        .answer([
            "rev-parse",
            "-q",
            "--verify",
            &format!("{snapshot_ref}^2^{{tree}}"),
        ])
        .map_err(snapshot_error)?
        .map(trim_line)
        .filter(|oid| !oid.is_empty())
    else {
        return Ok(rejected(format!(
            "The snapshot {snapshot_ref} doesn't hold an index tree."
        )));
    };
    let trailer = |key: &str| {
        let listed = helper
            .read([
                "log",
                "--no-walk",
                "--no-patch",
                "--no-diff-merges",
                "--no-show-signature",
                &format!("--format=%(trailers:key={key},valueonly,separator=%x00)"),
                snapshot_ref,
                "--",
            ])
            .map_err(snapshot_error)?;
        Ok::<_, RepositoryError>(
            nul_records(&listed)
                .next()
                .map(|value| String::from_utf8_lossy(value).trim().to_owned())
                .filter(|value| !value.is_empty()),
        )
    };
    let base_commit = trailer(ABORT_BASE_TRAILER)?;
    let conflicted: BTreeSet<RepoPath> = match trailer(ABORT_CONFLICTS_TRAILER)? {
        Some(commit) => parse_ls_tree(
            &helper
                .read(["ls-tree", "-r", "-z", "--full-tree", &commit])
                .map_err(snapshot_error)?,
            None,
        )
        .map_err(snapshot_error)?
        .into_keys()
        .collect(),
        None => BTreeSet::new(),
    };
    let base_spec = match base_commit {
        Some(commit) => format!("{commit}^{{tree}}"),
        None => format!("{snapshot_ref}^1^{{tree}}"),
    };
    let base_tree = helper
        .line(["rev-parse", "--verify", &base_spec])
        .map_err(snapshot_error)?;
    let untracked_tree = helper
        .answer([
            "rev-parse",
            "-q",
            "--verify",
            &format!("{snapshot_ref}^3^{{tree}}"),
        ])
        .map_err(snapshot_error)?
        .map(trim_line)
        .filter(|oid| !oid.is_empty());

    let staged_paths = parse_repo_paths(
        &helper
            .diff_tree_names(&base_tree, &index_tree)
            .map_err(snapshot_error)?,
    );
    let mut work_paths = parse_repo_paths(
        &helper
            .diff_tree_names(&base_tree, &work_tree)
            .map_err(snapshot_error)?,
    );
    work_paths.retain(|path| !conflicted.contains(path));
    let untracked_entries = match &untracked_tree {
        Some(tree) => parse_ls_tree(
            &helper
                .read(["ls-tree", "-r", "-z", "--full-tree", tree])
                .map_err(snapshot_error)?,
            None,
        )
        .map_err(snapshot_error)?,
        None => BTreeMap::new(),
    };
    let tracked_paths: BTreeSet<RepoPath> =
        staged_paths.iter().chain(&work_paths).cloned().collect();
    if tracked_paths.is_empty() && untracked_entries.is_empty() && conflicted.is_empty() {
        return Ok(MutationOutcome::Applied { paths: Vec::new() });
    }

    let tree_map = |tree: &str| {
        if tracked_paths.is_empty() {
            return Ok(BTreeMap::new());
        }
        helper
            .read(["ls-tree", "-r", "-z", "--full-tree", tree])
            .and_then(|listed| parse_ls_tree(&listed, Some(&tracked_paths)))
            .map_err(snapshot_error)
    };
    let base_map = tree_map(&base_tree)?;
    let index_map = tree_map(&index_tree)?;
    let work_map = tree_map(&work_tree)?;
    let restored_paths = tracked_paths
        .iter()
        .chain(untracked_entries.keys())
        .cloned()
        .collect();
    let cur_idx = helper
        .read(["ls-files", "-s", "-z"])
        .and_then(|listed| parse_ls_files_stage(&listed, &restored_paths))
        .map_err(snapshot_error)?;

    let mut blobs = HashMap::<String, Vec<u8>>::new();
    let mut applied = Vec::<RepoPath>::new();
    let mut conflicts = Vec::<RepoPath>::new();
    let mut idx_updates = Vec::<(RepoPath, Option<TreeObj>)>::new();
    let mut wt_writes = Vec::<(RepoPath, DiskEntry, WtWrite)>::new();
    let mut deleted_wt_paths = BTreeSet::<PathBuf>::new();

    for path in &tracked_paths {
        let base = base_map.get(path);
        let idx = index_map.get(path);
        let work = work_map.get(path);
        let current_idx = cur_idx.get(path);
        let mut path_conflict = false;
        let mut wt_changed = false;
        let mut wt_action = None;

        if work_paths.contains(path) && !is_submodule(work) && !is_submodule(base) {
            match read_disk(worktree, path, &deleted_wt_paths) {
                Ok(disk) => {
                    let found = disk.object(&helper, path).map_err(snapshot_error)?;
                    if disk.is(found.as_ref(), work) {
                        // Already matches the saved working-tree state.
                    } else if disk
                        .is_checked_out(&helper, path, found.as_ref(), base)
                        .map_err(snapshot_error)?
                    {
                        let write = match work {
                            Some(obj) => WtWrite::Object(obj.clone()),
                            None => WtWrite::Delete,
                        };
                        wt_action = Some((disk, write));
                        wt_changed = true;
                    } else if let (
                        DiskEntry::File {
                            bytes: cur_bytes,
                            executable: cur_exec,
                        },
                        Some(base_obj),
                        Some(work_obj),
                    ) = (&disk, base, work)
                        && base_obj.is_regular_file()
                        && work_obj.is_regular_file()
                    {
                        let base_bytes =
                            checked_out(&helper, path, base_obj).map_err(snapshot_error)?;
                        let work_bytes =
                            checked_out(&helper, path, work_obj).map_err(snapshot_error)?;
                        match merge_file(&helper, cur_bytes, &base_bytes, &work_bytes)
                            .map_err(snapshot_error)?
                        {
                            Some(merged) => {
                                let executable = if work_obj.mode != base_obj.mode {
                                    work_obj.is_executable()
                                } else {
                                    *cur_exec
                                };
                                let write = WtWrite::Merged {
                                    bytes: merged,
                                    executable,
                                };
                                wt_action = Some((disk, write));
                                wt_changed = true;
                            }
                            None => path_conflict = true,
                        }
                    } else {
                        path_conflict = true;
                    }
                }
                Err(_) => path_conflict = true,
            }
        }

        let mut idx_changed = false;
        let mut idx_action = None;
        if staged_paths.contains(path) {
            if path_conflict && idx == work {
                // Keep the index aligned with the conflicting disk path.
            } else if current_idx == idx {
                // Already staged identically.
            } else if current_idx == base {
                idx_action = Some(idx.cloned());
                idx_changed = true;
            } else if let (Some(cur_obj), Some(base_obj), Some(idx_obj)) = (current_idx, base, idx)
                && cur_obj.is_regular_file()
                && base_obj.is_regular_file()
                && idx_obj.is_regular_file()
            {
                let cur_bytes =
                    read_blob(&helper, &mut blobs, &cur_obj.oid).map_err(snapshot_error)?;
                let base_bytes =
                    read_blob(&helper, &mut blobs, &base_obj.oid).map_err(snapshot_error)?;
                let idx_bytes =
                    read_blob(&helper, &mut blobs, &idx_obj.oid).map_err(snapshot_error)?;
                match merge_file(&helper, &cur_bytes, &base_bytes, &idx_bytes)
                    .map_err(snapshot_error)?
                {
                    Some(merged) => {
                        let merged_oid = hash_blob(&helper, &merged).map_err(snapshot_error)?;
                        let mode = if idx_obj.mode != base_obj.mode {
                            idx_obj.mode.clone()
                        } else {
                            cur_obj.mode.clone()
                        };
                        idx_action = Some(Some(TreeObj {
                            mode,
                            oid: merged_oid,
                        }));
                        idx_changed = true;
                    }
                    None => path_conflict = true,
                }
            } else {
                path_conflict = true;
            }
        }

        if path_conflict {
            conflicts.push(path.clone());
            continue;
        }
        if let Some((disk, write)) = wt_action {
            if matches!(write, WtWrite::Delete) {
                deleted_wt_paths.insert(path.as_path().to_path_buf());
            }
            wt_writes.push((path.clone(), disk, write));
        }
        if let Some(update) = idx_action {
            idx_updates.push((path.clone(), update));
        }
        if wt_changed || idx_changed {
            applied.push(path.clone());
        }
    }

    for (path, obj) in &untracked_entries {
        match read_disk(worktree, path, &deleted_wt_paths) {
            Ok(disk) => {
                let found = disk.object(&helper, path).map_err(snapshot_error)?;
                if disk.is(found.as_ref(), Some(obj)) {
                    continue;
                }
                // What aborting put in its place is still in the index.
                let current = cur_idx.get(path);
                if matches!(disk, DiskEntry::Absent)
                    || current.is_some()
                        && disk
                            .is_checked_out(&helper, path, found.as_ref(), current)
                            .map_err(snapshot_error)?
                {
                    wt_writes.push((path.clone(), disk, WtWrite::Object(obj.clone())));
                    applied.push(path.clone());
                } else {
                    conflicts.push(path.clone());
                }
            }
            Err(_) => conflicts.push(path.clone()),
        }
    }

    // Remove deleted files first so file-to-directory replacements (e.g.
    // deleting `foo` and creating `foo/bar`) clear the file before writing
    // under the new directory.
    let (deletes, creates): (Vec<_>, Vec<_>) = wt_writes
        .into_iter()
        .partition(|(_, _, write)| matches!(write, WtWrite::Delete));
    let mut failures = Vec::new();
    for (path, found, write) in deletes.into_iter().chain(creates) {
        match apply_wt_write(&helper, worktree, &path, &found, write) {
            Ok(true) => continue,
            Ok(false) => conflicts.push(path.clone()),
            Err(reason) => failures.push(MutationFailure::Path {
                path: path.clone(),
                reason,
            }),
        }
        // What isn't on disk isn't staged either.
        applied.retain(|restored| *restored != path);
        idx_updates.retain(|(updated, _)| *updated != path);
    }
    if !idx_updates.is_empty() {
        let mut input = Vec::new();
        for (path, entry) in idx_updates {
            let entry = entry.map(|obj| (obj.mode.into_bytes(), obj.oid.into_bytes()));
            push_index_update(&mut input, path.as_bytes(), entry.as_ref(), base_tree.len());
        }
        helper.update_index(input).map_err(snapshot_error)?;
    }

    let conflicted: Vec<RepoPath> = conflicted.into_iter().collect();
    let mut reasons = Vec::new();
    if !conflicts.is_empty() {
        reasons.push(format!(
            "Couldn't restore {} without overwriting changes made since aborting.",
            format_paths(&conflicts)
        ));
    }
    if !conflicted.is_empty() {
        reasons.push(format!(
            "Left out {}, which had conflicts when aborting.",
            format_paths(&conflicted)
        ));
    }
    if !reasons.is_empty() {
        failures.push(MutationFailure::Rejected {
            reason: format!(
                "{} The snapshot is still kept in {snapshot_ref}.",
                reasons.join(" ")
            ),
        });
    }
    if failures.is_empty() {
        Ok(MutationOutcome::Applied { paths: applied })
    } else if applied.is_empty() && failures.len() == 1 {
        Ok(MutationOutcome::NotApplied {
            failure: failures.remove(0),
        })
    } else {
        Ok(MutationOutcome::PartiallyApplied {
            paths: applied,
            failures,
        })
    }
}

struct Git<'a, E> {
    repository: &'a RepositoryService<E>,
    worktree: &'a Path,
    index: Option<&'a Path>,
    cancellation: &'a CancellationToken,
}

impl<E: ProcessExecutor> Git<'_, E> {
    fn command<I, S>(&self, arguments: I) -> CommandSpec
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.build_command(false, arguments)
    }

    fn literal_command<I, S>(&self, arguments: I) -> CommandSpec
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.build_command(true, arguments)
    }

    fn build_command<I, S>(&self, literal: bool, arguments: I) -> CommandSpec
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        let mut command = if literal {
            self.repository
                .git_literal_mutation(self.worktree, SNAPSHOT_CONFIG)
        } else {
            self.repository.git_mutation(self.worktree, SNAPSHOT_CONFIG)
        }
        .output_limits(LISTING_LIMIT, DEFAULT_STDERR_LIMIT)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1");
        if let Some(index) = self.index {
            command = command.env("GIT_INDEX_FILE", index);
        }
        command.args(arguments)
    }

    fn checked(&self, command: &CommandSpec) -> Result<Vec<u8>, String> {
        self.repository
            .run_checked(command, self.cancellation)
            .map(|output| output.stdout)
            .map_err(|error| error.to_string())
    }

    fn read<I, S>(&self, arguments: I) -> Result<Vec<u8>, String>
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.checked(&self.command(arguments))
    }

    fn line<I, S>(&self, arguments: I) -> Result<String, String>
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        let output = self.read(arguments)?;
        Ok(trim_line(output))
    }

    fn answer<I, S>(&self, arguments: I) -> Result<Option<Vec<u8>>, String>
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        let command = self.command(arguments);
        let output = self
            .repository
            .run(&command, self.cancellation)
            .map_err(|error| error.to_string())?;
        if output.exit_code == Some(1) {
            return Ok(None);
        }
        if output.success {
            return Ok(Some(output.stdout));
        }
        Err(cagents::repository::git_failure(&command, output).to_string())
    }

    fn diff_tree_names(&self, from: &str, to: &str) -> Result<Vec<Vec<u8>>, String> {
        let output = self.read([
            "diff-tree",
            "-r",
            "-z",
            "--name-only",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=none",
            from,
            to,
        ])?;
        Ok(nul_records(&output).map(<[u8]>::to_vec).collect())
    }

    /// What `tree` holds, by path: the mode and the object.
    fn tree_entries(&self, tree: &str) -> Result<HashMap<Vec<u8>, IndexEntry>, String> {
        parse_ls_tree_raw(&self.read(["ls-tree", "-r", "-z", "--full-tree", tree])?)
    }

    fn update_index(&self, updates: Vec<u8>) -> Result<(), String> {
        self.checked(
            &self
                .command(["update-index", "-z", "--index-info"])
                .stdin(updates),
        )
        .map(drop)
    }

    fn add_paths<'p>(&self, paths: impl IntoIterator<Item = &'p Vec<u8>>) -> Result<(), String> {
        self.checked(
            &self
                .literal_command([
                    "add",
                    "-f",
                    "--sparse",
                    "--pathspec-from-file=-",
                    "--pathspec-file-nul",
                ])
                .stdin(nul_joined(paths)),
        )
        .map(drop)
    }

    /// A tree of only `paths`, each as the first of `trees` that has it does.
    fn tree_of(
        &self,
        paths: &[Vec<u8>],
        trees: [&str; 2],
        oid_length: usize,
    ) -> Result<String, String> {
        let [first, second] = [self.tree_entries(trees[0])?, self.tree_entries(trees[1])?];
        let scratch = tempfile::tempdir().map_err(|error| error.to_string())?;
        let index = scratch.path().join("index");
        let only = Git {
            repository: self.repository,
            worktree: self.worktree,
            index: Some(&index),
            cancellation: self.cancellation,
        };
        only.read(["read-tree", "--empty"])?;
        let mut updates = Vec::new();
        for path in paths {
            let entry = first.get(path).or_else(|| second.get(path));
            push_index_update(&mut updates, path, entry, oid_length);
        }
        only.update_index(updates)?;
        only.line(["write-tree"])
    }

    fn commit_tree(&self, tree: &str, parents: &[&str], message: &str) -> Result<String, String> {
        let mut command = self.command(["commit-tree", tree]);
        for parent in parents {
            command = command.args(["-p", parent]);
        }
        for (name, value) in IDENTITY {
            command = command.env(name, value);
        }
        let output = self.checked(&command.args(["-m", message]))?;
        Ok(trim_line(output))
    }
}

/// The mode and the object of a path in an index or a tree.
type IndexEntry = (Vec<u8>, Vec<u8>);

/// Adds to `input`, for `git update-index -z --index-info`, that `path` is
/// `entry`, or is gone.
fn push_index_update(
    input: &mut Vec<u8>,
    path: &[u8],
    entry: Option<&IndexEntry>,
    oid_length: usize,
) {
    match entry {
        Some((mode, oid)) => {
            input.extend_from_slice(mode);
            input.push(b' ');
            input.extend_from_slice(oid);
        }
        None => {
            input.extend_from_slice(b"0 ");
            input.resize(input.len() + oid_length, b'0');
        }
    }
    input.push(b'\t');
    input.extend_from_slice(path);
    input.push(0);
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TreeObj {
    mode: String,
    oid: String,
}

impl TreeObj {
    fn is_regular_file(&self) -> bool {
        self.mode == "100644" || self.mode == "100755"
    }

    fn is_executable(&self) -> bool {
        self.mode == "100755"
    }

    fn is_symlink(&self) -> bool {
        self.mode == "120000"
    }
}

fn is_submodule(entry: Option<&TreeObj>) -> bool {
    entry.is_some_and(|entry| entry.mode == "160000")
}

#[derive(PartialEq, Eq)]
enum DiskEntry {
    Absent,
    Directory,
    Symlink(Vec<u8>),
    File { bytes: Vec<u8>, executable: bool },
}

enum WtWrite {
    Object(TreeObj),
    Merged { bytes: Vec<u8>, executable: bool },
    Delete,
}

fn rejected(reason: impl Into<String>) -> MutationOutcome {
    MutationOutcome::NotApplied {
        failure: MutationFailure::Rejected {
            reason: reason.into(),
        },
    }
}

fn snapshot_error(error: String) -> RepositoryError {
    ValidationError::Io(error).into()
}

fn is_valid_snapshot_ref(name: &str) -> bool {
    name.strip_prefix(SNAPSHOT_REFS)
        .is_some_and(|rest| !rest.is_empty() && !name.chars().any(char::is_control))
}

fn nul_records(output: &[u8]) -> impl Iterator<Item = &[u8]> {
    output
        .strip_suffix(b"\0")
        .unwrap_or(output)
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
}

fn nul_joined<'a>(paths: impl IntoIterator<Item = &'a Vec<u8>>) -> Vec<u8> {
    paths.into_iter().fold(Vec::new(), |mut input, path| {
        input.extend_from_slice(path);
        input.push(0);
        input
    })
}

fn trim_line(bytes: Vec<u8>) -> String {
    String::from_utf8_lossy(bytes.trim_ascii_end()).into_owned()
}

fn copy_index(source: &Path, destination: &Path) -> io::Result<()> {
    let mut original = match fs::File::open(source) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let modified = original.metadata()?.modified()?;
    let mut copy = fs::File::create(destination)?;
    io::copy(&mut original, &mut copy)?;
    copy.set_modified(modified)?;
    Ok(())
}

fn parse_ls_tree_raw(listed: &[u8]) -> Result<HashMap<Vec<u8>, IndexEntry>, String> {
    let mut entries = HashMap::new();
    for record in nul_records(listed) {
        let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
            return Err("unexpected ls-tree output".into());
        };
        let (meta, path) = (&record[..tab], &record[tab + 1..]);
        let mut parts = meta.split(|byte| *byte == b' ');
        let (Some(mode), Some(_kind), Some(oid)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err("unexpected ls-tree metadata".into());
        };
        entries.insert(path.to_vec(), (mode.to_vec(), oid.to_vec()));
    }
    Ok(entries)
}

fn parse_ls_tree(
    listed: &[u8],
    filter: Option<&BTreeSet<RepoPath>>,
) -> Result<BTreeMap<RepoPath, TreeObj>, String> {
    let mut entries = BTreeMap::new();
    for record in nul_records(listed) {
        let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
            return Err("unexpected ls-tree output".into());
        };
        let (meta, raw_path) = (&record[..tab], &record[tab + 1..]);
        let Ok(path) = RepoPath::from_bytes(raw_path) else {
            continue;
        };
        if let Some(filter) = filter
            && !filter.contains(&path)
        {
            continue;
        }
        let mut parts = meta.split(|byte| *byte == b' ');
        let (Some(mode), Some(_kind), Some(oid)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err("unexpected ls-tree metadata".into());
        };
        entries.insert(
            path,
            TreeObj {
                mode: String::from_utf8_lossy(mode).into_owned(),
                oid: String::from_utf8_lossy(oid).into_owned(),
            },
        );
    }
    Ok(entries)
}

fn parse_ls_files_stage(
    listed: &[u8],
    filter: &BTreeSet<RepoPath>,
) -> Result<BTreeMap<RepoPath, TreeObj>, String> {
    let mut entries = BTreeMap::new();
    for record in nul_records(listed) {
        let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
            return Err("unexpected ls-files output".into());
        };
        let (meta, raw_path) = (&record[..tab], &record[tab + 1..]);
        let Ok(path) = RepoPath::from_bytes(raw_path) else {
            continue;
        };
        if !filter.contains(&path) {
            continue;
        }
        let mut parts = meta.split(|byte| *byte == b' ');
        let (Some(mode), Some(oid), Some(stage)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err("unexpected ls-files metadata".into());
        };
        if stage != b"0" {
            return Err(format!("{path} is unmerged"));
        }
        entries.insert(
            path,
            TreeObj {
                mode: String::from_utf8_lossy(mode).into_owned(),
                oid: String::from_utf8_lossy(oid).into_owned(),
            },
        );
    }
    Ok(entries)
}

fn parse_repo_paths(raw: &[Vec<u8>]) -> BTreeSet<RepoPath> {
    raw.iter()
        .filter_map(|path| RepoPath::from_bytes(path).ok())
        .collect()
}

/// Verifies no ancestor folder inside `worktree` is an unexpected symlink or
/// non-directory. Returns `Ok(true)` if an ancestor is a non-directory that is
/// scheduled for deletion in `deleted_paths` (meaning `path` cannot currently
/// exist on disk and will become writable once that file is deleted).
fn check_ancestors(
    worktree: &Path,
    path: &RepoPath,
    deleted_paths: &BTreeSet<PathBuf>,
) -> io::Result<bool> {
    let mut cursor = worktree.to_path_buf();
    let mut relative = PathBuf::new();
    if let Some(parent) = path.as_path().parent() {
        for component in parent.components() {
            cursor.push(component);
            relative.push(component);
            match fs::symlink_metadata(&cursor) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    if deleted_paths.contains(&relative) {
                        return Ok(true);
                    }
                    return Err(io::Error::other("a symlink stands in the path's folder"));
                }
                Ok(metadata) if !metadata.is_dir() => {
                    if deleted_paths.contains(&relative) {
                        return Ok(true);
                    }
                    return Err(io::Error::other("a file stands in the path's folder"));
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(error) => return Err(error),
            }
        }
    }
    Ok(false)
}

fn read_disk(
    worktree: &Path,
    path: &RepoPath,
    deleted_paths: &BTreeSet<PathBuf>,
) -> io::Result<DiskEntry> {
    if check_ancestors(worktree, path, deleted_paths)? {
        return Ok(DiskEntry::Absent);
    }
    let full = worktree.join(path.as_path());
    let metadata = match fs::symlink_metadata(&full) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(DiskEntry::Absent),
        Err(error) => return Err(error),
    };
    let kind = metadata.file_type();
    if kind.is_symlink() {
        let target = fs::read_link(&full)?;
        return Ok(DiskEntry::Symlink(target.as_os_str().as_bytes().to_vec()));
    }
    if kind.is_dir() {
        return Ok(DiskEntry::Directory);
    }
    if kind.is_file() {
        let bytes = fs::read(&full)?;
        let executable = metadata.permissions().mode() & 0o111 != 0;
        return Ok(DiskEntry::File { bytes, executable });
    }
    Err(io::Error::other("unsupported file type"))
}

fn read_blob<E: ProcessExecutor>(
    helper: &Git<'_, E>,
    cache: &mut HashMap<String, Vec<u8>>,
    oid: &str,
) -> Result<Vec<u8>, String> {
    if let Some(bytes) = cache.get(oid) {
        return Ok(bytes.clone());
    }
    let bytes = helper.read(["cat-file", "blob", oid])?;
    cache.insert(oid.to_owned(), bytes.clone());
    Ok(bytes)
}

/// What checking `object` out at `path` writes, after line endings and filters
/// such as LFS.
fn checked_out<E: ProcessExecutor>(
    helper: &Git<'_, E>,
    path: &RepoPath,
    object: &TreeObj,
) -> Result<Vec<u8>, String> {
    let mut named = OsString::from("--path=");
    named.push(path.as_path());
    helper.read([
        OsStr::new("cat-file"),
        OsStr::new("--filters"),
        &named,
        OsStr::new(&object.oid),
    ])
}

impl DiskEntry {
    /// What Git would add for this at `path`. A checked-out file needn't hold
    /// the bytes of its blob, so the two are compared as Git does.
    fn object<E: ProcessExecutor>(
        &self,
        helper: &Git<'_, E>,
        path: &RepoPath,
    ) -> Result<Option<TreeObj>, String> {
        let (mode, bytes, named) = match self {
            Self::Absent | Self::Directory => return Ok(None),
            Self::Symlink(target) => ("120000", target, OsString::from("--no-filters")),
            Self::File { bytes, executable } => {
                let mut named = OsString::from("--path=");
                named.push(path.as_path());
                (if *executable { "100755" } else { "100644" }, bytes, named)
            }
        };
        let oid = helper.checked(
            &helper
                .command([OsStr::new("hash-object"), OsStr::new("--stdin"), &named])
                .stdin(bytes.clone()),
        )?;
        Ok(Some(TreeObj {
            mode: mode.to_owned(),
            oid: trim_line(oid),
        }))
    }

    /// Whether this, of which Git makes `found`, is `expected`.
    fn is(&self, found: Option<&TreeObj>, expected: Option<&TreeObj>) -> bool {
        match expected {
            None => matches!(self, Self::Absent),
            Some(_) => found == expected,
        }
    }

    /// Whether this is `expected` just as Git checks it out, so that replacing
    /// it loses nothing. A filter may keep part of a file out of Git.
    fn is_checked_out<E: ProcessExecutor>(
        &self,
        helper: &Git<'_, E>,
        path: &RepoPath,
        found: Option<&TreeObj>,
        expected: Option<&TreeObj>,
    ) -> Result<bool, String> {
        if !self.is(found, expected) {
            return Ok(false);
        }
        match (self, expected) {
            (Self::File { bytes, .. }, Some(object)) => {
                Ok(*bytes == checked_out(helper, path, object)?)
            }
            _ => Ok(true),
        }
    }
}

fn merge_file<E: ProcessExecutor>(
    helper: &Git<'_, E>,
    current: &[u8],
    base: &[u8],
    other: &[u8],
) -> Result<Option<Vec<u8>>, String> {
    let dir = tempfile::Builder::new()
        .prefix("cagents-abort-merge-")
        .tempdir()
        .map_err(|error| error.to_string())?;
    let current_path = dir.path().join("current");
    let base_path = dir.path().join("base");
    let other_path = dir.path().join("other");
    fs::write(&current_path, current).map_err(|error| error.to_string())?;
    fs::write(&base_path, base).map_err(|error| error.to_string())?;
    fs::write(&other_path, other).map_err(|error| error.to_string())?;
    let command = helper.command([
        OsStr::new("merge-file"),
        OsStr::new("-p"),
        current_path.as_os_str(),
        base_path.as_os_str(),
        other_path.as_os_str(),
    ]);
    let output = helper
        .repository
        .run(&command, helper.cancellation)
        .map_err(|error| error.to_string())?;
    Ok((output.exit_code == Some(0)).then_some(output.stdout))
}

fn hash_blob<E: ProcessExecutor>(helper: &Git<'_, E>, bytes: &[u8]) -> Result<String, String> {
    let output = helper.checked(
        &helper
            .command(["hash-object", "-w", "--stdin"])
            .stdin(bytes.to_vec()),
    )?;
    Ok(trim_line(output))
}

/// Puts `write` at `path`, unless that no longer holds what was `found` there.
///
/// A file is written whole beside the old one and then takes its place, so a
/// full disk or a crash leaves the old one.
fn apply_wt_write<E: ProcessExecutor>(
    helper: &Git<'_, E>,
    worktree: &Path,
    path: &RepoPath,
    found: &DiskEntry,
    write: WtWrite,
) -> Result<bool, String> {
    let still_found = || read_disk(worktree, path, &BTreeSet::new()).is_ok_and(|now| now == *found);
    if !still_found() {
        return Ok(false);
    }
    let full = worktree.join(path.as_path());
    let file = match write {
        WtWrite::Delete => {
            fs::remove_file(&full).map_err(|error| error.to_string())?;
            prune_empty_parents(worktree, &full);
            return Ok(true);
        }
        WtWrite::Object(obj) if obj.is_symlink() => {
            let target = helper.read(["cat-file", "blob", &obj.oid])?;
            beside(&full, |temporary| {
                std::os::unix::fs::symlink(OsStr::from_bytes(&target), temporary)
            })
        }
        WtWrite::Object(obj) => {
            let bytes = checked_out(helper, path, &obj)?;
            regular_file_beside(&full, &bytes, obj.is_executable())
        }
        WtWrite::Merged { bytes, executable } => regular_file_beside(&full, &bytes, executable),
    }
    .map_err(|error| error.to_string())?;
    if !still_found() {
        return Ok(false);
    }
    file.persist(&full).map_err(|error| error.to_string())?;
    Ok(true)
}

/// Makes something in the folder of `full` that is deleted unless it is
/// renamed.
fn beside(
    full: &Path,
    make: impl FnMut(&Path) -> io::Result<()>,
) -> io::Result<tempfile::TempPath> {
    let folder = full
        .parent()
        .ok_or_else(|| io::Error::other("the path has no folder"))?;
    fs::create_dir_all(folder)?;
    tempfile::Builder::new()
        .prefix(".cagents-restore-")
        .make_in(folder, make)
        .map(tempfile::NamedTempFile::into_temp_path)
}

fn regular_file_beside(
    full: &Path,
    bytes: &[u8],
    executable: bool,
) -> io::Result<tempfile::TempPath> {
    // One that isn't there yet gets what the umask leaves.
    let replaced = full
        .symlink_metadata()
        .ok()
        .filter(fs::Metadata::is_file)
        .map(|metadata| metadata.permissions());
    let temporary = beside(full, |temporary| {
        let mut file = fs::File::create_new(temporary)?;
        file.write_all(bytes)?;
        file.sync_all()
    })?;
    let mut permissions = match replaced {
        Some(permissions) => permissions,
        None => fs::metadata(&temporary)?.permissions(),
    };
    let mode = permissions.mode();
    permissions.set_mode(if executable {
        mode | ((mode & 0o444) >> 2)
    } else {
        mode & !0o111
    });
    fs::set_permissions(&temporary, permissions)?;
    Ok(temporary)
}

fn prune_empty_parents(worktree: &Path, file: &Path) {
    let mut cursor = file.parent();
    while let Some(dir) = cursor {
        if dir == worktree || !dir.starts_with(worktree) {
            break;
        }
        if fs::remove_dir(dir).is_err() {
            break;
        }
        cursor = dir.parent();
    }
}

fn format_paths(paths: &[RepoPath]) -> String {
    match paths {
        [one] => one.display().into_owned(),
        [first, second] => format!("{} and {}", first.display(), second.display()),
        [first, second, rest @ ..] => {
            format!(
                "{}, {}, and {} more",
                first.display(),
                second.display(),
                rest.len()
            )
        }
        [] => "some files".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cagents::repository::test_fixture::git::{git, service};

    /// A file changed again after it was read and merged keeps that change, and
    /// one that is replaced is never truncated: whoever has it open or linked
    /// still reads all of the old one.
    #[test]
    fn a_restored_file_takes_the_place_of_only_what_was_read() {
        let directory = tempfile::tempdir().unwrap();
        let work = directory.path();
        git(work, &["init", "--quiet"]);
        let file = work.join("a.sh");
        let old = work.join("old");
        fs::write(&file, "read\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        fs::hard_link(&file, &old).unwrap();

        let repository = service();
        let cancellation = CancellationToken::new();
        let helper = Git {
            repository: &repository,
            worktree: work,
            index: None,
            cancellation: &cancellation,
        };
        let path = RepoPath::parse("a.sh").unwrap();
        let restore = |found: &str| {
            let found = DiskEntry::File {
                bytes: found.into(),
                executable: false,
            };
            let write = WtWrite::Merged {
                bytes: b"merged\n".to_vec(),
                executable: true,
            };
            apply_wt_write(&helper, work, &path, &found, write)
        };

        assert_eq!(restore("read before that\n"), Ok(false));
        assert_eq!(fs::read(&file).unwrap(), b"read\n");
        assert_eq!(restore("read\n"), Ok(true));
        assert_eq!(fs::read(&file).unwrap(), b"merged\n");
        assert_eq!(fs::read(&old).unwrap(), b"read\n");
        let mode = file.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o750);
        let left = fs::read_dir(work).unwrap().count();
        assert_eq!(left, 3, "`.git`, `a.sh` and `old`");
    }
}
