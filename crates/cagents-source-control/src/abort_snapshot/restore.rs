//! Restoring uncommitted edits from a snapshot taken before an abort.
//!
//! Nothing is written before all that can be known to stand in the way is, and
//! what can't be restored stops only itself and what depends on it: a folder
//! and the file that replaces it change places together or not at all. Files
//! are compared and written on disk, so none is too large.

use super::{
    ABORT_BASE_TRAILER, ABORT_CONFLICTS_TRAILER, Git, TreeObj, format_paths, is_submodule,
    nul_records, parse_ls_files_stage, parse_ls_tree, parse_repo_paths, push_index_update,
    same_bytes, take_with_replaced, trim_line,
};
use cagents::{
    repository::{
        CancellationToken, MutationFailure, MutationOutcome, ProcessExecutor, RepoPath,
        RepositoryError, RepositoryService, ValidationError,
    },
    worktree_cleanup,
    worktree_content::SNAPSHOT_REFS,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs, io,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
};

/// What is at a path of the worktree.
#[derive(Clone, PartialEq, Eq)]
enum Found {
    Nothing,
    /// Nothing, because a file is where it needs a folder.
    Below(RepoPath),
    Folder,
    Link(PathBuf),
    File {
        executable: bool,
    },
}

enum Write {
    Delete,
    /// Moves the file or link at `source` here. `None` keeps whether the file
    /// it replaces is executable.
    Put {
        source: PathBuf,
        executable: Option<bool>,
    },
}

struct DiskChange {
    found: Found,
    /// A copy of what a file held when this was decided.
    content: Option<PathBuf>,
    write: Write,
}

/// What restoring one path does.
#[derive(Default)]
struct Plan {
    disk: Option<DiskChange>,
    /// The new entry in the index, or `None` to remove it.
    index: Option<Option<TreeObj>>,
    /// Files that have to be deleted for this one to fit.
    room_on_disk: Vec<RepoPath>,
    /// Entries that have to leave the index for this one to fit.
    room_in_index: Vec<RepoPath>,
}

impl Plan {
    fn deletes(&self) -> bool {
        self.disk
            .as_ref()
            .is_some_and(|change| matches!(change.write, Write::Delete))
    }

    fn removes_entry(&self) -> bool {
        matches!(self.index, Some(None))
    }
}

/// Adds to `blocked` every path that can't be restored without one already in
/// it: those that need its room, and those that make room for it.
fn settle(plans: &BTreeMap<RepoPath, Plan>, blocked: &mut BTreeSet<RepoPath>) {
    loop {
        let before = blocked.len();
        for (path, plan) in plans {
            let is_free = |needed: &RepoPath, gives: fn(&Plan) -> bool| {
                !blocked.contains(needed) && plans.get(needed).is_some_and(gives)
            };
            let fits = plan
                .room_on_disk
                .iter()
                .all(|needed| is_free(needed, Plan::deletes))
                && plan
                    .room_in_index
                    .iter()
                    .all(|needed| is_free(needed, Plan::removes_entry));
            if !fits || blocked.contains(path) {
                blocked.insert(path.clone());
                blocked.extend(
                    plan.room_on_disk
                        .iter()
                        .chain(&plan.room_in_index)
                        .filter(|needed| plans.contains_key(*needed))
                        .cloned(),
                );
            }
        }
        if blocked.len() == before {
            return;
        }
    }
}

/// Restores staged and unstaged edits saved in `snapshot_ref` before an abort.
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
    let mut staged_paths = parse_repo_paths(
        &helper
            .diff_tree_names(&base_tree, &index_tree)
            .map_err(snapshot_error)?,
    );
    let mut work_paths = parse_repo_paths(
        &helper
            .diff_tree_names(&base_tree, &work_tree)
            .map_err(snapshot_error)?,
    );
    let bytes = |path: &RepoPath| path.as_bytes().to_vec();
    let mut kept: BTreeSet<Vec<u8>> = staged_paths.iter().chain(&work_paths).map(bytes).collect();
    take_with_replaced(&mut kept, conflicted.iter().map(bytes).collect());
    for paths in [&mut staged_paths, &mut work_paths] {
        paths.retain(|path| kept.contains(path.as_bytes()));
    }
    let changed: BTreeSet<RepoPath> = staged_paths.iter().chain(&work_paths).cloned().collect();
    if changed.is_empty() && conflicted.is_empty() {
        return Ok(MutationOutcome::Applied { paths: Vec::new() });
    }
    let entries = |tree: &str| {
        helper
            .read(["ls-tree", "-r", "-z", "--full-tree", tree])
            .and_then(|listed| parse_ls_tree(&listed, Some(&changed)))
            .map_err(snapshot_error)
    };
    let saved = Saved {
        base: entries(&base_tree)?,
        index: entries(&index_tree)?,
        work: entries(&work_tree)?,
        work_tree,
        staged_paths,
        work_paths,
        changed,
    };
    let scratch = helper.scratch().map_err(snapshot_error)?;
    let mut restoring = plan(&helper, scratch.path(), &saved).map_err(snapshot_error)?;
    restoring.write_files(worktree);
    let mut applied: Vec<RepoPath> = restoring
        .open()
        .filter(|(_, plan)| plan.disk.is_some() || plan.index.is_some())
        .map(|(path, _)| path.clone())
        .collect();

    let mut failures = Vec::new();
    // Entries that make room go first.
    let (removed, added): (Vec<_>, Vec<_>) = restoring
        .open()
        .filter_map(|(path, plan)| Some((path, plan.index.as_ref()?)))
        .partition(|(_, entry)| entry.is_none());
    if !removed.is_empty() || !added.is_empty() {
        let mut input = Vec::new();
        for (path, entry) in removed.into_iter().chain(added) {
            let entry = entry.as_ref().map(TreeObj::indexed);
            push_index_update(&mut input, path.as_bytes(), entry.as_ref(), base_tree.len());
        }
        // The files are restored, so this isn't a failure of it all.
        if let Err(error) = helper.update_index(input) {
            applied.retain(|path| restoring.plans[path].disk.is_some());
            failures.push(MutationFailure::Rejected {
                reason: format!(
                    "The files are restored, but not staged as they were. Restore again to stage them. {error}"
                ),
            });
        }
    }

    let Restoring {
        plans,
        mut blocked,
        unreadable,
        failed,
    } = restoring;
    blocked.retain(|path| {
        plans.contains_key(path) && !unreadable.contains(path) && !failed.contains_key(path)
    });
    failures.extend(
        failed
            .into_iter()
            .map(|(path, reason)| MutationFailure::Path { path, reason }),
    );
    let mut reasons = Vec::new();
    for (paths, before, after) in [
        (
            blocked,
            "Couldn't restore",
            " without overwriting changes made since aborting",
        ),
        (
            unreadable,
            "Couldn't restore",
            ", which Git can't check out",
        ),
        (
            conflicted,
            "Left out",
            ", which had conflicts before aborting",
        ),
    ] {
        if !paths.is_empty() {
            reasons.push(format!(
                "{before} {}{after}.",
                format_paths(&Vec::from_iter(paths))
            ));
        }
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

/// What a snapshot holds of the paths that differ from its base.
struct Saved {
    base: BTreeMap<RepoPath, TreeObj>,
    index: BTreeMap<RepoPath, TreeObj>,
    work: BTreeMap<RepoPath, TreeObj>,
    work_tree: String,
    staged_paths: BTreeSet<RepoPath>,
    work_paths: BTreeSet<RepoPath>,
    changed: BTreeSet<RepoPath>,
}

struct Restoring {
    plans: BTreeMap<RepoPath, Plan>,
    /// Paths that are left as they are, for this or the reasons below.
    blocked: BTreeSet<RepoPath>,
    /// Those with a version that Git couldn't read or check out.
    unreadable: BTreeSet<RepoPath>,
    /// Those that couldn't be written, and why.
    failed: BTreeMap<RepoPath, String>,
}

impl Restoring {
    /// What isn't blocked.
    fn open(&self) -> impl Iterator<Item = (&RepoPath, &Plan)> {
        self.plans
            .iter()
            .filter(|(path, _)| !self.blocked.contains(*path))
    }

    fn block(&mut self, paths: impl IntoIterator<Item = RepoPath>) {
        self.blocked.extend(paths);
        settle(&self.plans, &mut self.blocked);
    }

    fn fail(&mut self, failed: BTreeMap<RepoPath, String>) {
        self.block(failed.keys().cloned().collect::<Vec<_>>());
        self.failed.extend(failed);
    }

    /// Writes the files. Each is first moved whole beside where it goes, and
    /// all are checked again, so that what a full disk or someone else's
    /// change stops is stopped before anything is deleted to make room for it.
    /// A file takes the place of the old one in one step.
    fn write_files(&mut self, worktree: &Path) {
        let mut ready = BTreeMap::new();
        let mut failed = BTreeMap::new();
        for (path, plan) in self.open() {
            if let Some(DiskChange {
                found,
                write: Write::Put { source, executable },
                ..
            }) = &plan.disk
            {
                match bring(worktree, path, found, source, *executable) {
                    Ok(file) => {
                        ready.insert(path.clone(), file);
                    }
                    Err(error) => {
                        failed.insert(path.clone(), error.to_string());
                    }
                }
            }
        }
        self.fail(failed);
        let changed: Vec<RepoPath> = self
            .open()
            .filter(|(path, plan)| {
                plan.disk
                    .as_ref()
                    .is_some_and(|change| !change.still_holds(worktree, path))
            })
            .map(|(path, _)| path.clone())
            .collect();
        self.block(changed);

        let mut failed = BTreeMap::new();
        for (path, _) in self.open().filter(|(_, plan)| plan.deletes()) {
            let full = worktree.join(path.as_path());
            match fs::remove_file(&full) {
                Ok(()) => prune_empty_parents(worktree, &full),
                Err(error) => {
                    failed.insert(path.clone(), error.to_string());
                }
            }
        }
        self.fail(failed);
        let mut failed = BTreeMap::new();
        let mut changed = Vec::new();
        for (path, file) in ready {
            if self.blocked.contains(&path) {
                continue;
            }
            let Some(change) = &self.plans[&path].disk else {
                continue;
            };
            match change.put(worktree, &path, file) {
                Ok(true) => {}
                Ok(false) => changed.push(path),
                Err(error) => {
                    failed.insert(path, error.to_string());
                }
            }
        }
        // What isn't on disk isn't staged either.
        self.fail(failed);
        self.block(changed);
    }
}

/// Decides what restoring `saved` changes. Writes only in `scratch`.
fn plan<E: ProcessExecutor>(
    helper: &Git<'_, E>,
    scratch: &Path,
    saved: &Saved,
) -> Result<Restoring, String> {
    let worktree = helper.worktree;
    // Where Git doesn't, whether a file is executable is no change.
    let heeds_modes = helper
        .answer(["config", "--type=bool", "--get", "core.fileMode"])?
        .is_none_or(|value| trim_line(value) != "false");
    let is = |have: &TreeObj, wanted: &TreeObj| {
        have.oid == wanted.oid
            && (have.mode == wanted.mode
                || !heeds_modes && have.is_regular_file() && wanted.is_regular_file())
    };
    let current = parse_ls_files_stage(&helper.read(["ls-files", "-s", "-z"])?)?;
    let current_names: BTreeSet<&[u8]> = current.keys().map(RepoPath::as_bytes).collect();

    let mut plans = BTreeMap::new();
    let mut blocked = BTreeSet::new();
    let mut unreadable = BTreeSet::new();
    let mut on_disk = BTreeMap::new();
    for path in &saved.changed {
        plans.insert(path.clone(), Plan::default());
        if !saved.work_paths.contains(path) {
            continue;
        }
        match (
            is_submodule(saved.base.get(path)),
            is_submodule(saved.work.get(path)),
        ) {
            // Aborting leaves submodules on disk, so only the index has to
            // change.
            (true, true) => continue,
            (true, false) if !saved.work.contains_key(path) => continue,
            (false, true) if !saved.base.contains_key(path) => continue,
            (true, false) | (false, true) => {
                blocked.insert(path.clone());
                continue;
            }
            (false, false) => {}
        }
        match find(worktree, path) {
            Ok(found) => {
                on_disk.insert(path, found);
            }
            Err(_) => {
                blocked.insert(path.clone());
            }
        }
    }
    let there: Vec<&RepoPath> = on_disk
        .iter()
        .filter(|(_, found)| matches!(found, Found::Link(_) | Found::File { .. }))
        .map(|(path, _)| *path)
        .collect();
    let (objects, unhashed) = objects_on_disk(helper, scratch, &there)?;
    for path in unhashed {
        on_disk.remove(&path);
        blocked.insert(path.clone());
        unreadable.insert(path);
    }
    on_disk.retain(
        |path, _| match (objects.get(*path), saved.work.get(*path)) {
            (Some(have), Some(wanted)) => !is(have, wanted),
            (None, None) => false,
            _ => true,
        },
    );

    let wanted = |version: &BTreeMap<RepoPath, TreeObj>, only_files: bool| {
        on_disk
            .iter()
            .filter(|(_, found)| !only_files || matches!(found, Found::File { .. }))
            .filter_map(|(path, _)| Some(((*path).clone(), version.get(*path)?.clone())))
            .filter(|(_, entry)| !only_files || entry.is_regular_file())
            .collect::<BTreeMap<_, _>>()
    };
    let base_files = helper.check_out(scratch, "base", &wanted(&saved.base, true), None)?;
    let work_files = helper.check_out(
        scratch,
        "work",
        &wanted(&saved.work, false),
        // Where these are saved too, the worktree doesn't have them yet.
        Some(&saved.work_tree),
    )?;

    for (path, found) in &on_disk {
        let path = *path;
        let (base, work) = (saved.base.get(path), saved.work.get(path));
        let [base_file, work_file] =
            [&base_files, &work_files].map(|files| files.join(path.as_path()));
        let checked_out = |file: &Path| file.symlink_metadata().is_ok();
        let plan = plans.entry(path.clone()).or_default();
        if work.is_some() {
            match found {
                Found::Below(file) => plan.room_on_disk.push(file.clone()),
                Found::Folder => match files_in(worktree, path, &saved.changed) {
                    Ok(files) => plan.room_on_disk = files,
                    Err(_) => {
                        blocked.insert(path.clone());
                    }
                },
                Found::Nothing | Found::Link(_) | Found::File { .. } => {}
            }
        }
        let is_base = match (objects.get(path), base) {
            (Some(have), Some(base)) => is(have, base),
            (None, None) => true,
            _ => false,
        };
        let is_file = matches!(found, Found::File { .. });
        let needs_base = is_file && base.is_some_and(TreeObj::is_regular_file);
        if work.is_some() && !checked_out(&work_file) || needs_base && !checked_out(&base_file) {
            blocked.insert(path.clone());
            unreadable.insert(path.clone());
            continue;
        }
        let write = match work {
            Some(work) => Write::Put {
                source: work_file.clone(),
                executable: heeds_modes.then(|| work.is_executable()),
            },
            None => Write::Delete,
        };
        let full = worktree.join(path.as_path());
        // A filter may keep part of a file out of Git, which replacing it
        // would lose.
        if is_base && (!is_file || same_bytes(&full, &base_file).unwrap_or(false)) {
            plan.disk = Some(DiskChange {
                found: found.clone(),
                content: is_file.then_some(base_file),
                write,
            });
            continue;
        }
        let merged = match (base, work) {
            (Some(base), Some(work)) if needs_base && work.is_regular_file() => {
                merge_files(helper, scratch, &full, &base_file, &work_file)?
                    .map(|merged| (merged, base.mode != work.mode))
            }
            _ => None,
        };
        let Some(((content, source), changes_mode)) = merged else {
            blocked.insert(path.clone());
            continue;
        };
        plan.disk = Some(DiskChange {
            found: found.clone(),
            content: Some(content),
            write: Write::Put {
                source,
                executable: work
                    .filter(|_| heeds_modes && changes_mode)
                    .map(TreeObj::is_executable),
            },
        });
    }

    for path in &saved.staged_paths {
        let (base, index) = (saved.base.get(path), saved.index.get(path));
        let now = current.get(path);
        if now == index {
            continue;
        }
        let entry = if now == base {
            index.cloned()
        } else {
            let files = [now, base, index].map(|entry| entry.filter(|e| e.is_regular_file()));
            let [Some(now), Some(base), Some(index)] = files else {
                blocked.insert(path.clone());
                continue;
            };
            match merge_blobs(helper, scratch, [now, base, index])? {
                Some(oid) => Some(TreeObj {
                    mode: if index.mode == base.mode {
                        now.mode.clone()
                    } else {
                        index.mode.clone()
                    },
                    oid,
                }),
                None => {
                    blocked.insert(path.clone());
                    continue;
                }
            }
        };
        let plan = plans.entry(path.clone()).or_default();
        if entry.is_some() && now.is_none() {
            let above = path.as_path().ancestors().skip(1);
            let beneath = [path.as_bytes(), b"/"].concat();
            plan.room_in_index = above
                .filter_map(|folder| RepoPath::parse(folder).ok())
                .filter(|folder| current.contains_key(folder))
                .chain(
                    current_names
                        .range(beneath.as_slice()..)
                        .take_while(|name| name.starts_with(&beneath))
                        .filter_map(|name| RepoPath::from_bytes(name).ok()),
                )
                .collect();
        }
        plan.index = Some(entry);
    }

    settle(&plans, &mut blocked);
    Ok(Restoring {
        plans,
        blocked,
        unreadable,
        failed: BTreeMap::new(),
    })
}

/// What Git would add for the files and links at `paths`, and those it can't
/// read. The two are told apart as Git does: a checked-out file needn't hold
/// the bytes of its blob.
fn objects_on_disk<E: ProcessExecutor>(
    helper: &Git<'_, E>,
    scratch: &Path,
    paths: &[&RepoPath],
) -> Result<(BTreeMap<RepoPath, TreeObj>, Vec<RepoPath>), String> {
    if paths.is_empty() {
        return Ok(Default::default());
    }
    let index = scratch.join("disk-index");
    helper.copy_index(&index)?;
    let indexed = Git {
        index: Some(&index),
        ..*helper
    };
    let all: Vec<Vec<u8>> = paths.iter().map(|path| path.as_bytes().to_vec()).collect();
    if indexed.add_paths(&all).is_ok() {
        let mut objects = parse_ls_files_stage(&indexed.read(["ls-files", "-s", "-z"])?)?;
        let paths: BTreeSet<&RepoPath> = paths.iter().copied().collect();
        objects.retain(|path, _| paths.contains(path));
        return Ok((objects, Vec::new()));
    }
    // Git adds none when it can't read one. It may read the others in an index
    // again to add to it, so each has its own.
    let mut objects = BTreeMap::new();
    let mut unread = Vec::new();
    for (number, (path, name)) in paths.iter().zip(&all).enumerate() {
        if helper.cancellation.is_cancelled() {
            return Err("cancelled".to_owned());
        }
        let index = scratch.join(format!("disk-index-{number}"));
        let alone = Git {
            index: Some(&index),
            ..*helper
        };
        let added = alone
            .add_paths([name])
            .and_then(|()| alone.read(["ls-files", "-s", "-z"]))
            .and_then(|listed| parse_ls_files_stage(&listed));
        match added {
            Ok(added) => objects.extend(added),
            Err(_) => unread.push((*path).clone()),
        }
    }
    Ok((objects, unread))
}

/// Looks at `path` without following links.
fn find(worktree: &Path, path: &RepoPath) -> io::Result<Found> {
    let mut reached = PathBuf::new();
    if let Some(folder) = path.as_path().parent() {
        for part in folder.components() {
            reached.push(part);
            match worktree.join(&reached).symlink_metadata() {
                Ok(found) if found.is_dir() => {}
                Ok(_) => {
                    return RepoPath::parse(&reached)
                        .map(Found::Below)
                        .map_err(io::Error::other);
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Found::Nothing),
                Err(error) => return Err(error),
            }
        }
    }
    let full = worktree.join(path.as_path());
    let found = match full.symlink_metadata() {
        Ok(found) => found,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Found::Nothing),
        Err(error) => return Err(error),
    };
    if found.is_symlink() {
        Ok(Found::Link(fs::read_link(&full)?))
    } else if found.is_dir() {
        Ok(Found::Folder)
    } else if found.is_file() {
        let executable = found.permissions().mode() & 0o111 != 0;
        Ok(Found::File { executable })
    } else {
        Err(io::Error::other("unsupported file type"))
    }
}

/// The files in the folder at `path`, up to the first that isn't one of
/// `known`.
fn files_in(
    worktree: &Path,
    path: &RepoPath,
    known: &BTreeSet<RepoPath>,
) -> io::Result<Vec<RepoPath>> {
    let mut files = Vec::new();
    let mut folders = vec![path.as_path().to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in worktree.join(&folder).read_dir()? {
            let entry = entry?;
            let inside = folder.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                folders.push(inside);
                continue;
            }
            let file = RepoPath::parse(inside).map_err(io::Error::other)?;
            let is_known = known.contains(&file);
            files.push(file);
            if !is_known {
                return Ok(files);
            }
        }
    }
    Ok(files)
}

/// Merges into a copy of the file at `current` what `other` changed of `base`,
/// unless that conflicts. Returns a copy of what was read and the result.
fn merge_files<E: ProcessExecutor>(
    helper: &Git<'_, E>,
    scratch: &Path,
    current: &Path,
    base: &Path,
    other: &Path,
) -> Result<Option<(PathBuf, PathBuf)>, String> {
    let folder = tempfile::Builder::new()
        .prefix("merge-")
        .tempdir_in(scratch)
        .map_err(|error| error.to_string())?
        // The whole of `scratch` is deleted.
        .keep();
    let (read, merged) = (folder.join("read"), folder.join("merged"));
    // One that can't be read is left as it is.
    if fs::copy(current, &read).is_err() || fs::copy(&read, &merged).is_err() {
        return Ok(None);
    }
    let command = helper.command([
        OsStr::new("merge-file"),
        OsStr::new("--quiet"),
        merged.as_os_str(),
        base.as_os_str(),
        other.as_os_str(),
    ]);
    // Git merges no binary or very large files.
    let output = helper
        .repository
        .run(&command, helper.cancellation)
        .map_err(|error| error.to_string())?;
    Ok((output.exit_code == Some(0)).then_some((read, merged)))
}

/// The blob that merges into the first of `entries` what the third changed of
/// the second, unless that conflicts or one can't be read.
fn merge_blobs<E: ProcessExecutor>(
    helper: &Git<'_, E>,
    scratch: &Path,
    entries: [&TreeObj; 3],
) -> Result<Option<String>, String> {
    let folder = tempfile::Builder::new()
        .prefix("blobs-")
        .tempdir_in(scratch)
        .map_err(|error| error.to_string())?;
    let files = ["current", "base", "other"].map(|name| folder.path().join(name));
    for (entry, file) in entries.into_iter().zip(&files) {
        match helper.read(["cat-file", "blob", &entry.oid]) {
            Ok(blob) => fs::write(file, blob).map_err(|error| error.to_string())?,
            Err(error) if helper.cancellation.is_cancelled() => return Err(error),
            Err(_) => return Ok(None),
        }
    }
    let [current, base, other] = &files;
    let Some((_, merged)) = merge_files(helper, scratch, current, base, other)? else {
        return Ok(None);
    };
    let oid = helper.read([
        OsStr::new("hash-object"),
        OsStr::new("-w"),
        OsStr::new("--no-filters"),
        OsStr::new("--"),
        merged.as_os_str(),
    ])?;
    Ok(Some(trim_line(oid)))
}

impl DiskChange {
    /// Whether `path` is as it was when this was decided.
    fn still_holds(&self, worktree: &Path, path: &RepoPath) -> bool {
        find(worktree, path).is_ok_and(|now| now == self.found)
            && self.content.as_ref().is_none_or(|content| {
                same_bytes(&worktree.join(path.as_path()), content).unwrap_or(false)
            })
    }

    /// Gives `file` its place at `path`, unless something else is there now.
    fn put(&self, worktree: &Path, path: &RepoPath, file: tempfile::TempPath) -> io::Result<bool> {
        let full = worktree.join(path.as_path());
        if matches!(self.found, Found::Link(_) | Found::File { .. }) {
            if !self.still_holds(worktree, path) {
                return Ok(false);
            }
            file.persist(&full).map_err(|error| error.error)?;
            return Ok(true);
        }
        if self.found == Found::Folder {
            remove_empty_folders(&full);
        }
        if let Some(folder) = full.parent() {
            fs::create_dir_all(folder)?;
        }
        match file.persist_noclobber(&full) {
            Ok(()) => Ok(true),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(error.error),
        }
    }
}

/// Moves `source` to the nearest folder there is to where `path` goes, with
/// the permissions it will have. It is deleted unless it is moved on.
fn bring(
    worktree: &Path,
    path: &RepoPath,
    found: &Found,
    source: &Path,
    executable: Option<bool>,
) -> io::Result<tempfile::TempPath> {
    let full = worktree.join(path.as_path());
    let folder = full
        .ancestors()
        .skip(1)
        .find(|folder| folder.symlink_metadata().is_ok_and(|found| found.is_dir()))
        .ok_or_else(|| io::Error::other("the path has no folder"))?;
    let link = source.symlink_metadata()?.is_symlink();
    let file = tempfile::Builder::new()
        .prefix(".cagents-restore-")
        .make_in(folder, |temporary| {
            if link {
                return std::os::unix::fs::symlink(fs::read_link(source)?, temporary);
            }
            // The worktree may be on another disk than the repository.
            fs::rename(source, temporary).or_else(|_| fs::copy(source, temporary).map(drop))
        })?
        .into_temp_path();
    if link {
        return Ok(file);
    }
    // One that isn't there yet keeps what the umask leaves.
    let replaces_file = matches!(found, Found::File { .. });
    let shown: &Path = if replaces_file { &full } else { &file };
    let mut permissions = shown.metadata()?.permissions();
    let mode = permissions.mode();
    permissions.set_mode(match executable {
        Some(true) => mode | ((mode & 0o444) >> 2),
        Some(false) => mode & !0o111,
        None => mode,
    });
    fs::set_permissions(&file, permissions)?;
    Ok(file)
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

/// Removes `folder` and those in it, as far as they are empty.
fn remove_empty_folders(folder: &Path) {
    for entry in folder.read_dir().into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            remove_empty_folders(&entry.path());
        }
    }
    let _ = fs::remove_dir(folder);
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A file changed again after it was read keeps that change, and one that
    /// is replaced is never truncated: whoever has it open or linked still
    /// reads all of the old one.
    #[test]
    fn a_restored_file_takes_the_place_of_only_what_was_read() {
        let directory = tempfile::tempdir().unwrap();
        let (work, scratch) = (
            directory.path().join("work"),
            directory.path().join("scratch"),
        );
        fs::create_dir(&work).unwrap();
        fs::create_dir(&scratch).unwrap();
        let (file, old) = (work.join("a.sh"), work.join("old"));
        fs::write(&file, "read\n").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        fs::hard_link(&file, &old).unwrap();
        let path = RepoPath::parse("a.sh").unwrap();
        let restore = |read: &str| {
            let (content, source) = (scratch.join("read"), scratch.join("merged"));
            fs::write(&content, read).unwrap();
            fs::write(&source, "merged\n").unwrap();
            let mut restoring = Restoring {
                plans: BTreeMap::from([(
                    path.clone(),
                    Plan {
                        disk: Some(DiskChange {
                            found: Found::File { executable: false },
                            content: Some(content),
                            write: Write::Put {
                                source,
                                executable: Some(true),
                            },
                        }),
                        ..Plan::default()
                    },
                )]),
                blocked: BTreeSet::new(),
                unreadable: BTreeSet::new(),
                failed: BTreeMap::new(),
            };
            restoring.write_files(&work);
            assert!(restoring.failed.is_empty());
            restoring.blocked.is_empty()
        };

        assert!(!restore("read before that\n"));
        assert_eq!(fs::read(&file).unwrap(), b"read\n");
        assert!(restore("read\n"));
        assert_eq!(fs::read(&file).unwrap(), b"merged\n");
        assert_eq!(fs::read(&old).unwrap(), b"read\n");
        let mode = file.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o750);
        assert_eq!(fs::read_dir(&work).unwrap().count(), 2, "`a.sh` and `old`");
    }
}
