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
//! The snapshot holds every tracked file as Git would add it. It is deleted only
//! when `HEAD` holds the same, or when the abort is seen to have changed
//! nothing. What Git would delete or overwrite and the snapshot can't hold is a
//! reason to refuse: untracked and ignored files in the way
//! ([`crate::replaced_folders::untracked_in_the_way`]) and what filters leave
//! out ([`kept_out_of_git`]). Files inside submodules are left alone.

use crate::stash::LISTING_LIMIT;
use cagents::{
    process::{CommandSpec, DEFAULT_STDERR_LIMIT},
    repository::{
        CancellationToken, Oid, OperationBase, OperationKind, ProcessExecutor, RepoPath,
        RepositoryService,
    },
    worktree_content::{SNAPSHOT_ABORT_TRAILER, SNAPSHOT_REFS, Snapshot},
    worktree_snapshot::IDENTITY,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    ffi::{OsStr, OsString},
    fs,
    io::{self, BufRead as _, BufReader, Read as _},
    os::unix::ffi::OsStrExt as _,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

mod restore;

pub(crate) use restore::restore;

/// A snapshot saved right before `git <operation> --abort`.
pub(crate) struct SavedAbort {
    pub(crate) snapshot: Snapshot,
    /// How many files [`restore`] puts back: those with staged or unstaged
    /// changes beyond the operation's base.
    pub(crate) restorable_files: u32,
    /// Files that were in conflict and hold something beyond the base. They may
    /// hold a resolution or only Git's conflict markers, and aborting puts back
    /// neither, so [`restore`] leaves them in the snapshot.
    pub(crate) conflicted: Vec<RepoPath>,
    /// Whether everything in it is in `HEAD` too. Nothing else shows that
    /// deleting it loses nothing: what differs from `HEAD` may have been
    /// resolved by hand to just what the base has.
    pub(crate) holds_nothing: bool,
    base: OperationBase,
    captured: Captured,
}

/// The state of a worktree that an abort can take away.
#[derive(PartialEq, Eq)]
struct Captured {
    head: String,
    index_tree: String,
    work_tree: String,
    unmerged: BTreeSet<Vec<u8>>,
    /// Paths whose conflict was resolved and staged.
    resolved: BTreeSet<Vec<u8>>,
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

/// Reads the worktree's staged and unstaged state into trees. Untracked files
/// stay where they are, however many or large, so they aren't read.
///
/// Works on a temporary copy of the index so the worktree's real index,
/// working files and in-progress operation state are untouched.
fn capture<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    base_tree: &str,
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
    let scratch = helper.scratch()?;
    let temp_index = scratch.path().join("index");
    helper.copy_index(&temp_index)?;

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
    let mut merged = BTreeSet::new();
    for record in nul_records(&listed) {
        let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
            return Err("unexpected ls-files output".into());
        };
        let (meta, path) = (&record[..tab], &record[tab + 1..]);
        let mut parts = meta.split(|byte| *byte == b' ');
        let (tag, _, _, stage) = (parts.next(), parts.next(), parts.next(), parts.next());
        if stage != Some(b"0".as_slice()) {
            unmerged.insert(path.to_vec());
        } else {
            merged.insert(path.to_vec());
        }
        if tag
            .and_then(|tag| tag.first())
            .is_some_and(u8::is_ascii_lowercase)
        {
            assumed.push(path.to_vec());
        }
    }
    let resolved = nul_records(&indexed.read(["ls-files", "-z", "--resolve-undo"])?)
        .filter_map(|record| {
            let tab = record.iter().position(|byte| *byte == b'\t')?;
            Some(record[tab + 1..].to_vec())
        })
        .collect();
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
    // change stays intact in `index_tree`. An entry takes the place of those
    // beneath it and of one above it, so there is no room for it where the user
    // staged a folder instead of the file in conflict, or a file instead of
    // its folder.
    let mut not_put = Vec::new();
    if !unmerged.is_empty() {
        let base_entries = indexed.tree_entries(base_tree)?;
        let mut updates = Vec::new();
        for path in &unmerged {
            push_index_update(&mut updates, path, None, head.len());
            match base_entries.get(path) {
                Some(entry) if !is_above_or_beneath(path, &merged) => {
                    push_index_update(&mut updates, path, Some(entry), head.len());
                }
                _ => not_put.push(path),
            }
        }
        indexed.update_index(updates)?;
        let listed = indexed.read(["ls-files", "-z"])?;
        let kept: HashSet<&[u8]> = nul_records(&listed).collect();
        if let Some(lost) = merged.iter().find(|path| !kept.contains(path.as_slice())) {
            return Err(format!(
                "{} is staged, but the copy of the index lost it",
                String::from_utf8_lossy(lost)
            ));
        }
    }

    let index_tree = indexed.line(["write-tree"])?;
    indexed.read(["add", "-u", "--sparse"])?;
    // `add -u` skips an unmerged path that wasn't put there (for example a
    // both-deleted conflict recreated on disk); add regular files and symlinks
    // back explicitly. `-f` ensures an ignored one never fails snapshotting.
    not_put.retain(|path| {
        worktree
            .join(OsStr::from_bytes(path))
            .symlink_metadata()
            .is_ok_and(|metadata| !metadata.is_dir())
    });
    if !not_put.is_empty() {
        indexed.add_paths(not_put)?;
    }
    let work_tree = indexed.line(["write-tree"])?;

    Ok(Captured {
        head,
        index_tree,
        work_tree,
        unmerged,
        resolved,
    })
}

/// Whether one of `others` is a folder of `path`, or in `path` as a folder.
fn is_above_or_beneath(path: &[u8], others: &BTreeSet<Vec<u8>>) -> bool {
    let above = path
        .iter()
        .enumerate()
        .filter(|(_, byte)| **byte == b'/')
        .any(|(end, _)| others.contains(&path[..end]));
    let beneath = [path, b"/"].concat();
    above
        || others
            .range(beneath.clone()..)
            .next()
            .is_some_and(|other| other.starts_with(&beneath))
}

/// Takes `wanted` out of `changed`, with every path that can't be there beside
/// one that is taken: a folder and the file it replaces go together.
fn take_with_replaced(
    changed: &mut BTreeSet<Vec<u8>>,
    mut wanted: BTreeSet<Vec<u8>>,
) -> BTreeSet<Vec<u8>> {
    let mut taken = BTreeSet::new();
    loop {
        let more: BTreeSet<Vec<u8>> = changed
            .extract_if(.., |path| {
                wanted.contains(path) || is_above_or_beneath(path, &wanted)
            })
            .collect();
        if more.is_empty() {
            return taken;
        }
        wanted.extend(more.iter().cloned());
        taken.extend(more);
    }
}

/// Saves what [`capture`] reads to a `refs/cagents/snapshots/` ref before
/// `git <operation> --abort` runs.
pub(crate) fn save<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    operation: OperationKind,
    begun_at: &Oid,
    cancellation: &CancellationToken,
) -> Result<SavedAbort, String> {
    let base = repository
        .operation_base(worktree, operation, cancellation)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| "HEAD has no commits, so the worktree can't be saved first".to_owned())?;
    let captured = capture(repository, worktree, &base.tree, cancellation)?;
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

    let mut restorable: BTreeSet<Vec<u8>> = helper
        .diff_tree_names(&base.tree, &captured.work_tree)?
        .into_iter()
        .chain(helper.diff_tree_names(&base.tree, &captured.index_tree)?)
        .collect();
    // Beyond `HEAD`, the change of a file in conflict can be the markers Git
    // wrote. Beyond the operation's own stopped tree it is the user's, but made
    // to a file with those markers. Aborting takes that away, unless it is
    // already what aborting goes back to.
    let conflicts: BTreeSet<Vec<u8>> = if base.left_by_operation {
        let put_back = helper.diff_tree_names(&base.tree, begun_at.as_str())?;
        put_back
            .into_iter()
            .filter(|path| captured.unmerged.contains(path) || captured.resolved.contains(path))
            .collect()
    } else {
        captured.unmerged.clone()
    };
    let conflicted = take_with_replaced(&mut restorable, conflicts);
    let restorable_files = u32::try_from(restorable.len()).unwrap_or(u32::MAX);

    let head_tree = helper.line(["rev-parse", "--verify", &format!("{head}^{{tree}}")])?;
    let holds_nothing = [&captured.index_tree, &captured.work_tree]
        .into_iter()
        .all(|tree| *tree == head_tree);

    let short = &head[..12.min(head.len())];
    let subject = format!("{}: {short}", branch.as_deref().unwrap_or("(no branch)"));
    let base_commit = helper.commit_tree(
        &base.tree,
        &[head.as_str()],
        &format!("operation base on {subject}"),
    )?;
    let saved_files = if conflicted.is_empty() {
        HashMap::new()
    } else {
        helper.tree_entries(&captured.work_tree)?
    };
    let conflicts_commit = if conflicted.is_empty() {
        None
    } else {
        let tree = helper.tree_of(
            &conflicted,
            [&captured.work_tree, &captured.index_tree, &base.tree],
            head.len(),
        )?;
        Some(helper.commit_tree(&tree, &[], &format!("conflicts on {subject}"))?)
    };
    let mut index_parents = vec![head.as_str(), base_commit.as_str()];
    index_parents.extend(conflicts_commit.as_deref());
    let index_commit = helper.commit_tree(
        &captured.index_tree,
        &index_parents,
        &format!("index on {subject}"),
    )?;
    let parents = [head.as_str(), index_commit.as_str()];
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
        // What was resolved by deleting it isn't there to be read.
        conflicted: conflicted
            .iter()
            .filter(|path| saved_files.contains_key(*path))
            .map(|path| RepoPath::from_bytes(path).map_err(|error| error.to_string()))
            .collect::<Result<_, _>>()?,
        holds_nothing,
        base,
        captured,
    })
}

/// Whether the worktree still holds just what `saved` does.
pub(crate) fn is_unchanged<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    saved: &SavedAbort,
    cancellation: &CancellationToken,
) -> Result<bool, String> {
    capture(repository, worktree, &saved.base.tree, cancellation).map(|now| now == saved.captured)
}

/// The files that aborting `operation` rewrites while they hold something a
/// filter keeps out of Git, and so out of `saved` too, such as the output that
/// `nbstripout` leaves out of a notebook. Git may not even list them as
/// changed. Line endings don't count.
pub(crate) fn kept_out_of_git<E: ProcessExecutor>(
    repository: &RepositoryService<E>,
    worktree: &Path,
    operation: OperationKind,
    begun_at: &Oid,
    autostash: Option<&Oid>,
    saved: &SavedAbort,
    cancellation: &CancellationToken,
) -> Result<Vec<RepoPath>, String> {
    let helper = Git {
        repository,
        worktree,
        index: None,
        cancellation,
    };
    let mut rewritten: BTreeSet<Vec<u8>> = nul_records(&helper.read([
        "diff-index",
        "--cached",
        "--name-only",
        "--no-renames",
        "-z",
        begun_at.as_str(),
        "--",
    ])?)
    .map(<[u8]>::to_vec)
    .collect();
    // Aborting a rebase also rewrites every file that isn't as Git wrote it,
    // even one it finds no change in.
    if operation == OperationKind::Rebase {
        let written_since = helper.read(["diff-files", "--name-only", "-z"])?;
        rewritten.extend(nul_records(&written_since).map(<[u8]>::to_vec));
    }
    // Aborting applies this last, also to a file it finds no change in.
    if let Some(stash) = autostash {
        rewritten.extend(helper.diff_tree_names(&format!("{stash}^1"), stash.as_str())?);
    }
    if rewritten.is_empty() {
        return Ok(Vec::new());
    }
    // "<path> NUL filter NUL <value> NUL"
    let attributes = helper.checked(
        &helper
            .command(["check-attr", "-z", "--stdin", "filter"])
            .stdin(nul_joined(&rewritten)),
    )?;
    let fields: Vec<&[u8]> = attributes.split(|byte| *byte == 0).collect();
    let filtered: BTreeSet<RepoPath> = fields
        .chunks_exact(3)
        .filter(|field| !matches!(field[2], b"unspecified" | b"unset"))
        .filter_map(|field| RepoPath::from_bytes(field[0]).ok())
        .filter(|path| {
            worktree
                .join(path.as_path())
                .symlink_metadata()
                .is_ok_and(|found| found.is_file())
        })
        .collect();
    if filtered.is_empty() {
        return Ok(Vec::new());
    }
    let entries = parse_ls_tree(
        &helper.read([
            "ls-tree",
            "-r",
            "-z",
            "--full-tree",
            &saved.captured.work_tree,
        ])?,
        Some(&filtered),
    )?;
    let scratch = helper.scratch()?;
    let files = helper.check_out(scratch.path(), "saved", &entries, None)?;
    Ok(filtered
        .into_iter()
        .filter(|path| {
            let (disk, saved) = (worktree.join(path.as_path()), files.join(path.as_path()));
            !same_bytes(&disk, &saved).unwrap_or(false)
                && !same_lines(&disk, &saved).unwrap_or(false)
        })
        .collect())
}

/// Whether two files hold the same bytes.
fn same_bytes(one: &Path, other: &Path) -> io::Result<bool> {
    let (one, other) = (fs::File::open(one)?, fs::File::open(other)?);
    if one.metadata()?.len() != other.metadata()?.len() {
        return Ok(false);
    }
    let (mut one, mut other) = (BufReader::new(one), BufReader::new(other));
    loop {
        let (left, right) = (one.fill_buf()?, other.fill_buf()?);
        let read = left.len().min(right.len());
        if left[..read] != right[..read] {
            return Ok(false);
        }
        if read == 0 {
            return Ok(left.len() == right.len());
        }
        one.consume(read);
        other.consume(read);
    }
}

/// Whether two files differ in no more than carriage returns.
fn same_lines(one: &Path, other: &Path) -> io::Result<bool> {
    let read = |file: &Path| {
        Ok::<_, io::Error>(
            BufReader::new(fs::File::open(file)?)
                .bytes()
                .filter(|byte| !matches!(byte, Ok(b'\r'))),
        )
    };
    let (mut one, mut other) = (read(one)?, read(other)?);
    loop {
        match (one.next().transpose()?, other.next().transpose()?) {
            (None, None) => return Ok(true),
            (left, right) if left == right => {}
            _ => return Ok(false),
        }
    }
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

    /// A folder for what one of these takes, deleted with it. It is beside the
    /// repository's objects: what goes in may be large, and `/tmp` in memory.
    fn scratch(&self) -> Result<tempfile::TempDir, String> {
        let common = self.read(["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
        tempfile::Builder::new()
            .prefix("cagents-abort-")
            .tempdir_in(OsStr::from_bytes(common.trim_ascii_end()))
            .map_err(|error| error.to_string())
    }

    /// Copies the worktree's index to `copy`.
    fn copy_index(&self, copy: &Path) -> Result<(), String> {
        let admin = self.read(["rev-parse", "--path-format=absolute", "--git-dir"])?;
        let index = Path::new(OsStr::from_bytes(admin.trim_ascii_end())).join("index");
        copy_index(&index, copy).map_err(|error| error.to_string())
    }

    /// Checks `entries` out in a new folder `name` of `scratch`, with the line
    /// endings and filters that `attributes`, a tree, gives them, or else the
    /// worktree. A file that Git can't check out, as when Git LFS lacks it, is
    /// missing there; the others aren't.
    fn check_out<'e>(
        &self,
        scratch: &Path,
        name: &str,
        entries: impl IntoIterator<Item = (&'e RepoPath, &'e TreeObj)>,
        attributes: Option<&str>,
    ) -> Result<PathBuf, String> {
        let files = scratch.join(name);
        fs::create_dir(&files).map_err(|error| error.to_string())?;
        let mut updates = Vec::new();
        let mut paths = Vec::new();
        for (path, entry) in entries {
            push_index_update(&mut updates, path.as_bytes(), Some(&entry.indexed()), 0);
            paths.push(path);
        }
        if updates.is_empty() {
            return Ok(files);
        }
        let index = scratch.join(format!("{name}-index"));
        let only = Git {
            index: Some(&index),
            ..*self
        };
        only.update_index(updates)?;
        let mut prefix = OsString::from("--prefix=");
        prefix.push(&files);
        prefix.push("/");
        let check_out = |which: &[&OsStr]| {
            let mut command = only
                .command(["checkout-index", "--quiet"])
                .args([&prefix])
                .args(which)
                .keep_output_ends();
            if let Some(tree) = attributes {
                command = command.env("GIT_ATTR_SOURCE", tree);
            }
            self.repository
                .run(&command, self.cancellation)
                .map(|output| output.success)
                .map_err(|error| error.to_string())
        };
        if !check_out(&[OsStr::new("--all")])? {
            // Git stops at the first file that a required filter fails for.
            for path in paths {
                if files.join(path.as_path()).symlink_metadata().is_err() {
                    check_out(&[OsStr::new("--"), path.as_os_str()])?;
                }
            }
        }
        Ok(files)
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
    /// Of a folder and a file in its place, it has the one in the earlier tree.
    fn tree_of(
        &self,
        paths: &BTreeSet<Vec<u8>>,
        trees: [&str; 3],
        oid_length: usize,
    ) -> Result<String, String> {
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
        // An entry replaces those that came before it.
        for tree in trees.into_iter().rev() {
            let entries = self.tree_entries(tree)?;
            for path in paths {
                if let Some(entry) = entries.get(path) {
                    push_index_update(&mut updates, path, Some(entry), oid_length);
                }
            }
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
    fn indexed(&self) -> IndexEntry {
        (
            self.mode.clone().into_bytes(),
            self.oid.clone().into_bytes(),
        )
    }

    fn is_regular_file(&self) -> bool {
        self.mode == "100644" || self.mode == "100755"
    }

    fn is_executable(&self) -> bool {
        self.mode == "100755"
    }
}

fn is_submodule(entry: Option<&TreeObj>) -> bool {
    entry.is_some_and(|entry| entry.mode == "160000")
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

/// What the index holds, by path. `listed` is of `ls-files -s -z`.
fn parse_ls_files_stage(listed: &[u8]) -> Result<BTreeMap<RepoPath, TreeObj>, String> {
    let mut entries = BTreeMap::new();
    for record in nul_records(listed) {
        let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
            return Err("unexpected ls-files output".into());
        };
        let (meta, raw_path) = (&record[..tab], &record[tab + 1..]);
        let Ok(path) = RepoPath::from_bytes(raw_path) else {
            continue;
        };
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

pub(crate) fn format_paths(paths: &[RepoPath]) -> String {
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
