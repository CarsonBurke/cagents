//! Snapshots taken before aborting a stopped Git operation, and restoring
//! uncommitted edits from them afterwards.
//!
//! Snapshots use the same stash-shaped format under `refs/cagents/snapshots/`
//! that worktree removal writes, with the operation's stopped tree (`AUTO_MERGE`
//! when present, else `HEAD^{tree}`) kept as a second parent of the index commit
//! and named by `Cagents-Abort-Base`. Unmerged entries in the index are
//! normalized to that base tree inside a temporary index copy so `git write-tree`
//! succeeds without touching the worktree's real index.

use crate::stash::LISTING_LIMIT;
use cagents::{
    process::{CommandSpec, DEFAULT_STDERR_LIMIT},
    repository::{
        CancellationToken, MutationFailure, MutationOutcome, OperationKind, ProcessExecutor,
        RepoPath, RepositoryError, RepositoryService, ValidationError,
    },
    worktree_cleanup,
    worktree_content::{SNAPSHOT_REFS, Snapshot},
    worktree_snapshot::IDENTITY,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    ffi::{OsStr, OsString},
    fs, io,
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

/// A snapshot saved right before `git <operation> --abort`.
pub(crate) struct SavedAbort {
    pub(crate) snapshot: Snapshot,
    /// Distinct files with staged or unstaged edits beyond the operation's
    /// stopped tree (`AUTO_MERGE`, or `HEAD^{tree}` when absent).
    pub(crate) restorable_files: u32,
}

/// Snapshot options that avoid mutating or consulting optional caches and
/// keep path handling consistent with [`cagents::worktree_snapshot`].
const SNAPSHOT_CONFIG: [&str; 12] = [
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
];

/// Trailer naming the commit whose tree is the operation's own stopped state.
const ABORT_BASE_TRAILER: &str = "Cagents-Abort-Base";

/// Saves the worktree's staged, unstaged and untracked state to a
/// `refs/cagents/snapshots/` ref before `git <operation> --abort` runs.
///
/// Works on a temporary copy of the index so the worktree's real index,
/// working files and in-progress operation state are untouched.
pub(crate) fn save<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    operation: OperationKind,
    cancellation: &CancellationToken,
) -> Result<SavedAbort, String> {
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
    let branch = helper
        .answer(["symbolic-ref", "-q", "HEAD"])?
        .map(trim_line)
        .filter(|name| !name.is_empty())
        .map(|name| match name.strip_prefix("refs/heads/") {
            Some(short) => short.to_owned(),
            None => name,
        });
    let head_tree = helper.line(["rev-parse", "--verify", &format!("{head}^{{tree}}")])?;
    let (base_tree, has_auto_merge) = match helper
        .answer(["rev-parse", "-q", "--verify", "AUTO_MERGE^{tree}"])?
        .map(trim_line)
        .filter(|oid| !oid.is_empty())
    {
        Some(auto_merge) => (auto_merge, true),
        None => (head_tree, false),
    };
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
    for record in nul_records(&listed) {
        let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
            return Err("unexpected ls-files output".into());
        };
        let (meta, path) = (&record[..tab], &record[tab + 1..]);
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
    let mut unmerged_absent_from_base = Vec::new();
    let mut unmerged_reset_updates = Vec::new();
    if !unmerged.is_empty() {
        let base_entries = parse_ls_tree_raw(&indexed.read([
            "ls-tree",
            "-r",
            "-z",
            "--full-tree",
            &base_tree,
        ])?)?;
        let zeros = "0".repeat(head.len());
        for path in &unmerged {
            unmerged_reset_updates.extend_from_slice(b"0 ");
            unmerged_reset_updates.extend_from_slice(zeros.as_bytes());
            unmerged_reset_updates.push(b'\t');
            unmerged_reset_updates.extend_from_slice(path);
            unmerged_reset_updates.push(0);
            if let Some((mode, oid)) = base_entries.get(path) {
                unmerged_reset_updates.extend_from_slice(mode);
                unmerged_reset_updates.push(b' ');
                unmerged_reset_updates.extend_from_slice(oid);
                unmerged_reset_updates.push(b'\t');
                unmerged_reset_updates.extend_from_slice(path);
                unmerged_reset_updates.push(0);
            } else {
                unmerged_absent_from_base.push(path.clone());
            }
        }
        indexed.checked(
            &indexed
                .command(["update-index", "-z", "--index-info"])
                .stdin(unmerged_reset_updates.clone()),
        )?;
    }

    let index_tree = indexed.line(["write-tree"])?;
    indexed.read(["add", "-u", "--sparse"])?;
    if !has_auto_merge && !unmerged.is_empty() {
        // Without `AUTO_MERGE`, `base_tree` is `HEAD^{tree}` and `add -u`
        // just captured unmerged files' conflict markers. Reset them back to
        // `base_tree` so restoring never writes conflict markers back onto disk.
        indexed.checked(
            &indexed
                .command(["update-index", "-z", "--index-info"])
                .stdin(unmerged_reset_updates),
        )?;
    } else {
        // An unmerged path absent from `base_tree` (for example a both-deleted
        // conflict recreated on disk) was removed from the temporary index above,
        // so `add -u` skips it; add regular files and symlinks back explicitly.
        // `-f` ensures an ignored unmerged path never fails snapshotting.
        let present_unmerged: Vec<Vec<u8>> = unmerged_absent_from_base
            .into_iter()
            .filter(|path| {
                worktree
                    .join(OsStr::from_bytes(path))
                    .symlink_metadata()
                    .is_ok_and(|metadata| !metadata.is_dir())
            })
            .collect();
        if !present_unmerged.is_empty() {
            indexed.checked(
                &indexed
                    .literal_command([
                        "add",
                        "-f",
                        "--sparse",
                        "--pathspec-from-file=-",
                        "--pathspec-file-nul",
                    ])
                    .stdin(nul_joined(&present_unmerged)),
            )?;
        }
    }
    let work_tree = indexed.line(["write-tree"])?;

    let others = indexed.read(["ls-files", "-z", "--others", "--exclude-standard"])?;
    let mut pathspecs = b":/\0".to_vec();
    for nested in nul_records(&others).filter(|entry| entry.ends_with(b"/")) {
        pathspecs.extend_from_slice(b":(top,literal,exclude)");
        pathspecs.extend_from_slice(&nested[..nested.len() - 1]);
        pathspecs.push(0);
    }
    indexed.checked(
        &indexed
            .command([
                "add",
                "-A",
                "--sparse",
                "--pathspec-from-file=-",
                "--pathspec-file-nul",
            ])
            .stdin(pathspecs),
    )?;
    let full_tree = indexed.line(["write-tree"])?;
    let mut untracked_paths =
        indexed.diff_tree_names(&work_tree, &full_tree, Some("--diff-filter=A"))?;
    // Unmerged index paths (e.g. AA/UA without `AUTO_MERGE`) are never untracked.
    untracked_paths.retain(|path| !unmerged.contains(path));
    let untracked_tree = if untracked_paths.is_empty() {
        None
    } else {
        let untracked_index = scratch.path().join("untracked-index");
        let only = Git {
            repository,
            worktree,
            index: Some(&untracked_index),
            cancellation,
        };
        let wanted: BTreeSet<&[u8]> = untracked_paths.iter().map(Vec::as_slice).collect();
        let full_listing = only.read(["ls-tree", "-r", "-z", "--full-tree", &full_tree])?;
        let mut input = Vec::new();
        for record in nul_records(&full_listing) {
            if let Some(tab) = record.iter().position(|byte| *byte == b'\t')
                && wanted.contains(&record[tab + 1..])
            {
                input.extend_from_slice(record);
                input.push(0);
            }
        }
        only.read(["read-tree", "--empty"])?;
        only.checked(
            &only
                .command(["update-index", "-z", "--index-info"])
                .stdin(input),
        )?;
        Some(only.line(["write-tree"])?)
    };

    let mut restorable: BTreeSet<Vec<u8>> = indexed
        .diff_tree_names(&base_tree, &index_tree, None)?
        .into_iter()
        .collect();
    for path in indexed.diff_tree_names(&base_tree, &work_tree, None)? {
        if has_auto_merge || !unmerged.contains(&path) {
            restorable.insert(path);
        }
    }
    let restorable_files = u32::try_from(restorable.len()).unwrap_or(u32::MAX);

    let short = &head[..12.min(head.len())];
    let subject = format!("{}: {short}", branch.as_deref().unwrap_or("(no branch)"));
    let base_commit = helper.commit_tree(
        &base_tree,
        &[head.as_str()],
        &format!("operation base on {subject}"),
    )?;
    let index_commit = helper.commit_tree(
        &index_tree,
        &[head.as_str(), base_commit.as_str()],
        &format!("index on {subject}"),
    )?;
    let untracked_commit = untracked_tree
        .as_deref()
        .map(|tree| helper.commit_tree(tree, &[], &format!("untracked files on {subject}")))
        .transpose()?;
    let mut parents = vec![head.as_str(), index_commit.as_str()];
    if let Some(untracked) = untracked_commit.as_deref() {
        parents.push(untracked);
    }
    let message = format!(
        "WIP on {subject}\n\nCagents-Worktree: {}\nCagents-Abort-Operation: {}\n{ABORT_BASE_TRAILER}: {base_commit}\n",
        worktree.display(),
        operation.command(),
    );
    let oid = helper.commit_tree(&work_tree, &parents, &message)?;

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
    })
}

/// Removes a snapshot ref when `git <operation> --abort` itself did not run
/// or was refused without changing the worktree.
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
    let base_trailer = helper
        .read([
            "log",
            "--no-walk",
            "--no-patch",
            "--no-diff-merges",
            "--no-show-signature",
            &format!("--format=%(trailers:key={ABORT_BASE_TRAILER},valueonly,separator=%x00)"),
            snapshot_ref,
            "--",
        ])
        .map_err(snapshot_error)?;
    let base_commit = nul_records(&base_trailer)
        .next()
        .map(|value| String::from_utf8_lossy(value).trim().to_owned())
        .filter(|value| !value.is_empty());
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
            .diff_tree_names(&base_tree, &index_tree, None)
            .map_err(snapshot_error)?,
    );
    let work_paths = parse_repo_paths(
        &helper
            .diff_tree_names(&base_tree, &work_tree, None)
            .map_err(snapshot_error)?,
    );
    let tracked_paths: BTreeSet<RepoPath> =
        staged_paths.iter().chain(&work_paths).cloned().collect();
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
    if tracked_paths.is_empty() && untracked_entries.is_empty() {
        return Ok(MutationOutcome::Applied { paths: Vec::new() });
    }

    let (base_map, index_map, work_map, cur_idx) = if tracked_paths.is_empty() {
        (
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
            BTreeMap::new(),
        )
    } else {
        let base_map = parse_ls_tree(
            &helper
                .read(["ls-tree", "-r", "-z", "--full-tree", &base_tree])
                .map_err(snapshot_error)?,
            Some(&tracked_paths),
        )
        .map_err(snapshot_error)?;
        let index_map = parse_ls_tree(
            &helper
                .read(["ls-tree", "-r", "-z", "--full-tree", &index_tree])
                .map_err(snapshot_error)?,
            Some(&tracked_paths),
        )
        .map_err(snapshot_error)?;
        let work_map = parse_ls_tree(
            &helper
                .read(["ls-tree", "-r", "-z", "--full-tree", &work_tree])
                .map_err(snapshot_error)?,
            Some(&tracked_paths),
        )
        .map_err(snapshot_error)?;
        let cur_idx = parse_ls_files_stage(
            &helper
                .read(["ls-files", "-s", "-z"])
                .map_err(snapshot_error)?,
            &tracked_paths,
        )
        .map_err(snapshot_error)?;
        (base_map, index_map, work_map, cur_idx)
    };

    let mut blobs = HashMap::<String, Vec<u8>>::new();
    let mut applied = Vec::<RepoPath>::new();
    let mut conflicts = Vec::<RepoPath>::new();
    let mut idx_updates = Vec::<(RepoPath, Option<TreeObj>)>::new();
    let mut wt_writes = Vec::<(RepoPath, WtWrite)>::new();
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
                    if disk_matches(&helper, &mut blobs, &disk, work).map_err(snapshot_error)? {
                        // Already matches the saved working-tree state.
                    } else if disk_matches(&helper, &mut blobs, &disk, base)
                        .map_err(snapshot_error)?
                    {
                        wt_action = Some(match work {
                            Some(obj) => WtWrite::Object(obj.clone()),
                            None => WtWrite::Delete,
                        });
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
                        let base_bytes = read_blob(&helper, &mut blobs, &base_obj.oid)
                            .map_err(snapshot_error)?;
                        let work_bytes = read_blob(&helper, &mut blobs, &work_obj.oid)
                            .map_err(snapshot_error)?;
                        match merge_file(&helper, cur_bytes, &base_bytes, &work_bytes)
                            .map_err(snapshot_error)?
                        {
                            Some(merged) => {
                                let executable = if work_obj.mode != base_obj.mode {
                                    work_obj.is_executable()
                                } else {
                                    *cur_exec
                                };
                                wt_action = Some(WtWrite::Merged {
                                    bytes: merged,
                                    executable,
                                });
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
        if let Some(write) = wt_action {
            if matches!(write, WtWrite::Delete) {
                deleted_wt_paths.insert(path.as_path().to_path_buf());
            }
            wt_writes.push((path.clone(), write));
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
                if disk_matches(&helper, &mut blobs, &disk, Some(obj)).map_err(snapshot_error)? {
                    continue;
                }
                if matches!(disk, DiskEntry::Absent) {
                    wt_writes.push((path.clone(), WtWrite::Object(obj.clone())));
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
        .partition(|(_, write)| matches!(write, WtWrite::Delete));
    for (path, write) in deletes.into_iter().chain(creates) {
        apply_wt_write(&helper, &mut blobs, worktree, &path, write).map_err(snapshot_error)?;
    }
    if !idx_updates.is_empty() {
        let zeros = "0".repeat(base_tree.len());
        let mut input = Vec::new();
        for (path, entry) in idx_updates {
            match entry {
                Some(obj) => {
                    input.extend_from_slice(obj.mode.as_bytes());
                    input.push(b' ');
                    input.extend_from_slice(obj.oid.as_bytes());
                    input.push(b'\t');
                }
                None => {
                    input.extend_from_slice(b"0 ");
                    input.extend_from_slice(zeros.as_bytes());
                    input.push(b'\t');
                }
            }
            input.extend_from_slice(path.as_bytes());
            input.push(0);
        }
        helper
            .checked(
                &helper
                    .command(["update-index", "-z", "--index-info"])
                    .stdin(input),
            )
            .map_err(snapshot_error)?;
    }

    if conflicts.is_empty() {
        Ok(MutationOutcome::Applied { paths: applied })
    } else {
        let reason = format!(
            "Couldn't restore {} without overwriting changes made since aborting. The snapshot is still kept in {snapshot_ref}.",
            format_paths(&conflicts)
        );
        if applied.is_empty() {
            Ok(rejected(reason))
        } else {
            Ok(MutationOutcome::PartiallyApplied {
                paths: applied,
                failures: vec![MutationFailure::Rejected { reason }],
            })
        }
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

    fn diff_tree_names(
        &self,
        from: &str,
        to: &str,
        filter: Option<&str>,
    ) -> Result<Vec<Vec<u8>>, String> {
        let mut args = vec![
            "diff-tree",
            "-r",
            "-z",
            "--name-only",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=none",
        ];
        if let Some(filter) = filter {
            args.push(filter);
        }
        args.extend([from, to]);
        let output = self.read(args)?;
        Ok(nul_records(&output).map(<[u8]>::to_vec).collect())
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

fn nul_joined(paths: &[Vec<u8>]) -> Vec<u8> {
    paths.iter().fold(Vec::new(), |mut input, path| {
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

fn parse_ls_tree_raw(listed: &[u8]) -> Result<HashMap<Vec<u8>, (Vec<u8>, Vec<u8>)>, String> {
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

fn disk_matches<E: ProcessExecutor>(
    helper: &Git<'_, E>,
    blobs: &mut HashMap<String, Vec<u8>>,
    disk: &DiskEntry,
    expected: Option<&TreeObj>,
) -> Result<bool, String> {
    match (disk, expected) {
        (DiskEntry::Absent, None) => Ok(true),
        (DiskEntry::Symlink(target), Some(obj)) if obj.is_symlink() => {
            Ok(*target == read_blob(helper, blobs, &obj.oid)?)
        }
        (DiskEntry::File { bytes, executable }, Some(obj)) if obj.is_regular_file() => {
            Ok(*executable == obj.is_executable() && *bytes == read_blob(helper, blobs, &obj.oid)?)
        }
        _ => Ok(false),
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

fn apply_wt_write<E: ProcessExecutor>(
    helper: &Git<'_, E>,
    blobs: &mut HashMap<String, Vec<u8>>,
    worktree: &Path,
    path: &RepoPath,
    write: WtWrite,
) -> Result<(), String> {
    check_ancestors(worktree, path, &BTreeSet::new()).map_err(|error| error.to_string())?;
    let full = worktree.join(path.as_path());
    match write {
        WtWrite::Delete => {
            match fs::remove_file(&full) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.to_string()),
            }
            prune_empty_parents(worktree, &full);
        }
        WtWrite::Object(obj) if obj.is_symlink() => {
            let target = read_blob(helper, blobs, &obj.oid)?;
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            }
            let _ = fs::remove_file(&full);
            std::os::unix::fs::symlink(OsStr::from_bytes(&target), &full)
                .map_err(|error| error.to_string())?;
        }
        WtWrite::Object(obj) => {
            let bytes = read_blob(helper, blobs, &obj.oid)?;
            write_regular_file(&full, &bytes, obj.is_executable())
                .map_err(|error| error.to_string())?;
        }
        WtWrite::Merged { bytes, executable } => {
            write_regular_file(&full, &bytes, executable).map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

fn write_regular_file(full: &Path, bytes: &[u8], executable: bool) -> io::Result<()> {
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent)?;
    }
    if full
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.file_type().is_symlink())
    {
        fs::remove_file(full)?;
    }
    fs::write(full, bytes)?;
    let mut permissions = fs::metadata(full)?.permissions();
    let mode = permissions.mode();
    let next = if executable {
        mode | ((mode & 0o444) >> 2)
    } else {
        mode & !0o111
    };
    if next != mode {
        permissions.set_mode(next);
        fs::set_permissions(full, permissions)?;
    }
    Ok(())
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
