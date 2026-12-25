//! Shared Git process helpers and atomic lockfile ownership available across
//! every lane (CLI, host, and UI).

use std::{
    collections::BTreeMap,
    ffi::{CString, OsStr, OsString},
    fs,
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt, PermissionsExt},
        },
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use cagents_os::credentials::lines_without_credentials;
use cagents_repository::git_read;

use crate::{
    fs_safety,
    process::{CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor},
    project_location,
};

/// Builds a Git command with inherited repository-redirection environment
/// variables stripped and interactive prompts disabled.
pub(crate) fn git_base(
    program: impl Into<PathBuf>,
    repository: &Path,
    literal_pathspecs: bool,
) -> CommandSpec {
    let mut command = CommandSpec::new(program);
    if literal_pathspecs {
        command = command.arg("--literal-pathspecs");
    }
    command = command
        .args([OsStr::new("-C"), repository.as_os_str()])
        .args(["-c", git_read::NO_MONITOR])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_PAGER", "cat");
    for variable in project_location::GIT_REPOSITORY_ENVIRONMENT {
        command = command.env_remove(variable);
    }
    command
}

/// [`git_base`] for a command that only reads `repository`.
pub(crate) fn git_reading(
    program: impl Into<PathBuf>,
    repository: &Path,
    literal_pathspecs: bool,
) -> CommandSpec {
    git_base(program, repository, literal_pathspecs)
        .args(["-c", git_read::bare_repositories(repository)])
}

#[cfg_attr(
    not(any(target_os = "macos", feature = "ui", feature = "host")),
    allow(dead_code)
)]
pub(crate) fn resolved_git_executable(program: &Path) -> Result<PathBuf, String> {
    if program.is_absolute() || program.components().count() > 1 {
        return fs::canonicalize(program).map_err(|error| error.to_string());
    }
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|directory| directory.join(program))
        .find(|path| {
            fs::metadata(path).is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        })
        .ok_or_else(|| "Git executable could not be resolved".into())
        .and_then(|path| fs::canonicalize(path).map_err(|error| error.to_string()))
}

fn parse_single_path_line(stdout: &[u8], field: &str) -> Result<PathBuf, String> {
    let text = std::str::from_utf8(stdout)
        .map_err(|_| format!("Git {field} output was not valid UTF-8"))?;
    let line = text
        .lines()
        .next()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .ok_or_else(|| format!("Git {field} returned empty output"))?;
    Ok(PathBuf::from(line))
}

/// Resolves the canonical Git common directory for `repository`.
pub(crate) fn common_dir(
    repository: &Path,
    cancellation: &CancellationToken,
) -> Result<PathBuf, String> {
    let spec = git_reading("git", repository, false).args([
        "-c",
        "core.hooksPath=/dev/null",
        "rev-parse",
        "--path-format=absolute",
        "--git-common-dir",
    ]);
    let output = SystemProcessExecutor
        .execute(&spec, cancellation)
        .map_err(|error| error.to_string())?;
    if !output.success {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "git rev-parse --git-common-dir failed: {}",
            lines_without_credentials(stderr.trim())
        ));
    }
    let path = parse_single_path_line(&output.stdout, "common_dir")?;
    fs::canonicalize(path).map_err(|error| error.to_string())
}

/// Resolves the canonical Git directory for `worktree`.
#[cfg(test)]
pub(crate) fn git_dir(
    worktree: &Path,
    cancellation: &CancellationToken,
) -> Result<PathBuf, String> {
    let spec = git_reading("git", worktree, false).args([
        "-c",
        "core.hooksPath=/dev/null",
        "rev-parse",
        "--path-format=absolute",
        "--git-dir",
    ]);
    let output = SystemProcessExecutor
        .execute(&spec, cancellation)
        .map_err(|error| error.to_string())?;
    if !output.success {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git rev-parse --git-dir failed: {}", stderr.trim()));
    }
    let path = parse_single_path_line(&output.stdout, "git_dir")?;
    fs::canonicalize(path).map_err(|error| error.to_string())
}

/// Resolves the primary checkout of the Git repository containing `path`.
/// `None` for a bare repository, which has none.
pub(crate) fn primary_checkout(
    path: &Path,
    cancellation: &CancellationToken,
) -> Result<Option<PathBuf>, String> {
    let spec = git_reading("git", path, false).args([
        "-c",
        "core.hooksPath=/dev/null",
        "worktree",
        "list",
        "--porcelain",
    ]);
    let output = SystemProcessExecutor
        .execute(&spec, cancellation)
        .map_err(|error| error.to_string())?;
    if !output.success {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "Not a Git repository: {}",
            lines_without_credentials(stderr.trim())
        ));
    }
    let text = std::str::from_utf8(&output.stdout)
        .map_err(|_| "Git worktree list output was not valid UTF-8".to_owned())?;
    let mut first_path: Option<PathBuf> = None;
    let mut first_bare = false;
    for line in text.lines() {
        if line.is_empty() {
            if first_path.is_some() {
                break;
            }
            continue;
        }
        if let Some(worktree) = line.strip_prefix("worktree ") {
            if first_path.is_none() {
                first_path = Some(PathBuf::from(worktree));
            }
        } else if line == "bare" && first_path.is_some() {
            first_bare = true;
        }
    }
    if first_bare {
        return Ok(None);
    }
    let primary = first_path.ok_or_else(|| "Git listed no worktrees".to_owned())?;
    let primary = fs::canonicalize(primary).map_err(|error| error.to_string())?;
    if project_location::git_directories(&primary).is_some() {
        return Ok(Some(primary));
    }
    // Git lists the main checkout of a submodule, or of a repository made
    // with `--separate-git-dir`, as the directory holding its own data.
    project_location::primary_git_checkout(path, &primary, cancellation)
        .map(Some)
        .ok_or_else(|| {
            "cagents can't find this project's main folder, only the one where Git keeps its data"
                .to_owned()
        })
}

/// Below a repository's common directory.
const LOCK_JOURNALS: &str = "cagents/locks";
/// No lock journal is near as long.
const JOURNAL_LIMIT: u64 = 1024 * 1024;
/// How old an abandoned `<uuid>.new` staging file must be before recovery
/// unlinks it, avoiding any race with a concurrent `GitLockJournal::open`
/// between `openat(O_CREAT|O_EXCL)` and `flock(LOCK_EX|LOCK_NB)`.
const STAGING_GRACE: Duration = Duration::from_secs(60);

fn lock_journals_dir(common_dir: &Path) -> PathBuf {
    common_dir.join(LOCK_JOURNALS)
}

fn is_unsupported(error: &io::Error) -> bool {
    error.raw_os_error().is_some_and(|code| {
        [libc::EINVAL, libc::ENOSYS, libc::ENOTSUP, libc::EOPNOTSUPP].contains(&code)
    })
}

fn synced(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if is_unsupported(&error) => {
            tracing::debug!(%error, "a file system can't sync Git lock journal writes");
            Ok(())
        }
        result => result,
    }
}

fn is_absent(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

fn try_lock_exclusive(file: &fs::File) -> io::Result<bool> {
    // SAFETY: the descriptor is open for the whole call.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    match error.kind() {
        io::ErrorKind::WouldBlock => Ok(false),
        _ => Err(error),
    }
}

fn is_single_normal_component(name: &OsStr) -> bool {
    matches!(
        (
            Path::new(name).components().next(),
            Path::new(name).components().count()
        ),
        (Some(std::path::Component::Normal(_)), 1)
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
enum JournalPhase {
    Acquiring,
    Acquired,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct JournalEntry {
    phase: JournalPhase,
    parent: Vec<u8>,
    name: Vec<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    temp: Option<Vec<u8>>,
    dev: u64,
    ino: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

/// Inheritable handle to a [`GitLockJournal`]'s exclusive flock, attached to
/// spawned Git children so recovery waits until every child exits.
#[derive(Clone)]
pub struct GitLockLease(Arc<fs::File>);

impl GitLockLease {
    pub fn attach(&self, command: CommandSpec) -> io::Result<CommandSpec> {
        command.inherit_file(Arc::clone(&self.0))
    }
}

/// Crash-recoverable journal of Git `.lock` files acquired by a single
/// operation.
///
/// The journal holds an exclusive `flock` on `<common_dir>/cagents/locks/<uuid>`
/// for as long as the operation (and any spawned Git child inheriting
/// [`Self::lease`]) runs. Always drop all [`GitFileLock`]s acquired through a
/// journal before dropping the journal itself: declare `GitLockJournal` before
/// local locks, and declare struct lock fields before `Option<GitLockJournal>`.
pub struct GitLockJournal {
    directory: fs_safety::Root,
    id: uuid::Uuid,
    file: Arc<fs::File>,
    keep_on_drop: AtomicBool,
}

impl GitLockJournal {
    /// Opens a fresh exclusively-locked journal beneath `<common_dir>/cagents/locks/`.
    pub fn open(common_dir: &Path) -> Result<Self, String> {
        let dir = lock_journals_dir(common_dir);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
        let directory = fs_safety::Root::open(&dir).map_err(|error| error.to_string())?;
        if !directory.is_current() {
            return Err(format!(
                "lock journal directory {} changed while opening",
                dir.display()
            ));
        }
        let id = uuid::Uuid::new_v4();
        let unfinished = OsString::from(format!("{id}.new"));
        let final_name = OsString::from(id.to_string());
        let unfinished_cstr =
            CString::new(unfinished.as_bytes()).map_err(|error| error.to_string())?;
        let flags = libc::O_RDWR
            | libc::O_APPEND
            | libc::O_CREAT
            | libc::O_EXCL
            | libc::O_NOFOLLOW
            | libc::O_CLOEXEC;
        let fd = crate::descriptor::openat(directory.descriptor(), &unfinished_cstr, flags, 0o600)
            .map_err(|error| {
                format!(
                    "cannot create {}: {error}",
                    directory.path().join(&unfinished).display()
                )
            })?;
        let file = fs::File::from(fd);
        let locked = match try_lock_exclusive(&file) {
            Ok(true) => Ok(()),
            Ok(false) => Err(io::Error::other("Git lock journal is already locked")),
            Err(error) => Err(error),
        };
        if let Err(error) = locked {
            let _ = fs_safety::unlink_within(&directory, &unfinished);
            return Err(format!(
                "cannot lock {}: {error}",
                directory.path().join(&unfinished).display()
            ));
        }
        if !directory.is_current() {
            let _ = fs_safety::unlink_within(&directory, &unfinished);
            return Err(format!(
                "lock journal directory {} changed before publishing",
                dir.display()
            ));
        }
        if let Err(error) = fs_safety::rename_within(&directory, &unfinished, &final_name) {
            let _ = fs_safety::unlink_within(&directory, &unfinished);
            return Err(error.to_string());
        }
        synced(fs_safety::sync_directory(&directory)).map_err(|error| error.to_string())?;
        Ok(Self {
            directory,
            id,
            file: Arc::new(file),
            keep_on_drop: AtomicBool::new(false),
        })
    }

    /// Returns a cloneable lease handle to attach to spawned Git children.
    pub fn lease(&self) -> GitLockLease {
        GitLockLease(Arc::clone(&self.file))
    }

    fn append(&self, entry: &JournalEntry) -> Result<(), String> {
        let mut line = serde_json::to_vec(entry).map_err(|error| error.to_string())?;
        line.push(b'\n');
        (&*self.file)
            .write_all(&line)
            .and_then(|()| synced(self.file.sync_all()))
            .map_err(|error| format!("cannot write Git lock journal: {error}"))
    }

    /// Acquires `<index>.lock` and records it in this journal.
    pub fn acquire(&self, index: &Path) -> Result<GitFileLock, String> {
        if !index.is_absolute() {
            return Err("Git reported a relative index path".into());
        }
        let parent = index.parent().ok_or("Git reported no index parent")?;
        let parent = fs_safety::Root::open(parent).map_err(|error| error.to_string())?;
        let name = index.file_name().ok_or("Git reported no index name")?;
        self.acquire_in(parent, name)
    }

    /// Acquires `<parent>/<name>.lock` beneath an already-retained directory
    /// and records it in this journal.
    pub fn acquire_beneath(
        &self,
        parent: &fs_safety::Root,
        name: &OsStr,
    ) -> Result<GitFileLock, String> {
        if !is_single_normal_component(name) {
            return Err("Git lock name must be one ordinary component".into());
        }
        self.acquire_in(parent.try_clone().map_err(|error| error.to_string())?, name)
    }

    /// Acquires `<parent>/<index>.lock` through the retained admin directory
    /// and records it in this journal.
    pub fn acquire_at(
        &self,
        parent: &fs_safety::Root,
        index: &OsStr,
    ) -> Result<GitFileLock, String> {
        if Path::new(index).components().count() != 1 || index == "." || index == ".." {
            return Err("Git reported an invalid index name".into());
        }
        self.acquire_beneath(parent, index)
    }

    fn acquire_in(&self, parent: fs_safety::Root, name: &OsStr) -> Result<GitFileLock, String> {
        let mut lock_name = name.to_owned();
        lock_name.push(".lock");
        let (file, temporary) =
            fs_safety::create_temporary_in(&parent, 0o600).map_err(|error| error.to_string())?;
        let pre_meta = match file.metadata() {
            Ok(metadata) => metadata,
            Err(error) => {
                let _ = fs_safety::unlink_within(&parent, &temporary);
                return Err(format!(
                    "cannot inspect temporary lock in {}: {error}",
                    parent.path().display()
                ));
            }
        };
        let parent_bytes = parent.path().as_os_str().as_bytes().to_vec();
        let name_bytes = lock_name.as_bytes().to_vec();
        let acquiring = JournalEntry {
            phase: JournalPhase::Acquiring,
            parent: parent_bytes.clone(),
            name: name_bytes.clone(),
            temp: Some(temporary.as_bytes().to_vec()),
            dev: pre_meta.dev(),
            ino: pre_meta.ino(),
            mtime: (pre_meta.mtime(), pre_meta.mtime_nsec()),
            ctime: (pre_meta.ctime(), pre_meta.ctime_nsec()),
        };
        if let Err(error) = self.append(&acquiring) {
            let _ = fs_safety::unlink_within(&parent, &temporary);
            return Err(error);
        }
        if let Err(error) = fs_safety::publish_new_between(&parent, &temporary, &parent, &lock_name)
        {
            let mut reason = format!(
                "cannot acquire {}: {error}",
                parent.path().join(&lock_name).display()
            );
            if error.is_already_exists() {
                reason.push_str(
                    "; another Git command is using it, or one that was cut short left it \
                     behind and it has to be deleted",
                );
            }
            let cleanup = fs_safety::unlink_within(&parent, &temporary);
            return Err(match cleanup {
                Ok(()) => reason,
                Err(cleanup) => format!("{reason}; temporary cleanup failed: {cleanup}"),
            });
        }
        let metadata = match file.metadata() {
            Ok(metadata) => metadata,
            Err(error) => {
                // Keep the journal on disk so recovery can clean up the
                // published lock via the durable Acquiring record.
                self.keep_on_drop.store(true, Ordering::Release);
                return Err(format!(
                    "index lock acquired but its metadata is unavailable; left {} untouched: {error}",
                    parent.path().join(&lock_name).display()
                ));
            }
        };
        let acquired = JournalEntry {
            phase: JournalPhase::Acquired,
            parent: parent_bytes,
            name: name_bytes,
            temp: None,
            dev: metadata.dev(),
            ino: metadata.ino(),
            mtime: (metadata.mtime(), metadata.mtime_nsec()),
            ctime: (metadata.ctime(), metadata.ctime_nsec()),
        };
        let mut lock = GitFileLock {
            parent,
            name: lock_name,
            version: GitFileLock::version(&metadata),
            file,
            active: true,
        };
        if let Err(error) = self.append(&acquired) {
            if lock.release().is_err() {
                self.keep_on_drop.store(true, Ordering::Release);
            }
            return Err(error);
        }
        Ok(lock)
    }

    #[cfg(test)]
    fn simulate_crash(self) {
        self.keep_on_drop.store(true, Ordering::Release);
    }
}

impl Drop for GitLockJournal {
    fn drop(&mut self) {
        if self.keep_on_drop.load(Ordering::Acquire) || !self.directory.is_current() {
            return;
        }
        let name = OsString::from(self.id.to_string());
        if let Err(error) = fs_safety::unlink_within(&self.directory, &name)
            && !error.is_not_found()
        {
            tracing::warn!(
                path = %self.directory.path().join(&name).display(),
                %error,
                "could not remove Git lock journal"
            );
        }
    }
}

/// Cleans up Git `.lock` files recorded in abandoned lock journals beneath
/// `<common_dir>/cagents/locks/`. Active journals (held by a live owner or a
/// spawned Git child inheriting its lease) are skipped untouched.
pub fn recover_git_locks(common_dir: &Path) {
    let dir = lock_journals_dir(common_dir);
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    let Ok(dir_root) = fs_safety::Root::open(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if let Some(stem) = name_str.strip_suffix(".new")
            && uuid::Uuid::try_parse(stem).is_ok()
        {
            let Ok(file) = fs_safety::open_beneath(&dir_root, Path::new(&file_name)) else {
                continue;
            };
            if !matches!(try_lock_exclusive(&file), Ok(true)) {
                continue;
            }
            let Ok(opened_rev) = fs_safety::FileRevision::of(&file) else {
                continue;
            };
            let Ok(named) = fs_safety::metadata_beneath(&dir_root, Path::new(&file_name)) else {
                continue;
            };
            let stale = named
                .modified()
                .ok()
                .and_then(|mtime| mtime.elapsed().ok())
                .is_some_and(|age| age >= STAGING_GRACE);
            if stale
                && opened_rev == fs_safety::FileRevision::from_metadata(&named)
                && dir_root.is_current()
                && let Err(error) = fs_safety::unlink_within(&dir_root, &file_name)
                && !error.is_not_found()
            {
                tracing::warn!(
                    path = %dir.join(&file_name).display(),
                    %error,
                    "could not remove abandoned Git lock journal staging file"
                );
            }
            continue;
        }
        if uuid::Uuid::try_parse(name_str).is_err() {
            continue;
        }
        let Ok(file) = fs_safety::open_beneath(&dir_root, Path::new(&file_name)) else {
            continue;
        };
        if !matches!(try_lock_exclusive(&file), Ok(true)) {
            continue;
        }
        // Whoever held it may have finished just now.
        let Ok(opened_rev) = fs_safety::FileRevision::of(&file) else {
            continue;
        };
        let Ok(named) = fs_safety::metadata_beneath(&dir_root, Path::new(&file_name)) else {
            continue;
        };
        if opened_rev != fs_safety::FileRevision::from_metadata(&named) || !dir_root.is_current() {
            continue;
        }
        let mut bytes = Vec::new();
        if (&file).take(JOURNAL_LIMIT).read_to_end(&mut bytes).is_err() {
            continue;
        }
        let mut latest: BTreeMap<(Vec<u8>, Vec<u8>, u64, u64), JournalEntry> = BTreeMap::new();
        let mut rest = bytes.as_slice();
        while let Some(pos) = rest.iter().position(|byte| *byte == b'\n') {
            let line = &rest[..pos];
            rest = &rest[pos + 1..];
            if line.is_empty() {
                continue;
            }
            if let Ok(parsed) = serde_json::from_slice::<JournalEntry>(line) {
                latest.insert(
                    (
                        parsed.parent.clone(),
                        parsed.name.clone(),
                        parsed.dev,
                        parsed.ino,
                    ),
                    parsed,
                );
            }
        }
        let mut all_settled = true;
        for record in latest.values() {
            if !settle_journal_entry(record) {
                all_settled = false;
            }
        }
        if all_settled
            && dir_root.is_current()
            && let Err(error) = fs_safety::unlink_within(&dir_root, &file_name)
            && !error.is_not_found()
        {
            tracing::warn!(
                path = %dir.join(&file_name).display(),
                %error,
                "could not remove recovered Git lock journal"
            );
        }
    }
}

/// Removes an `Acquiring` entry's temporary file if it still matches `(dev, ino, mtime)`.
/// Returns `true` to proceed to settling `<name>`, or `false` to retry later.
fn settle_temp_entry(
    parent: &fs_safety::Root,
    temp_bytes: &[u8],
    entry: &JournalEntry,
    uid: u32,
) -> bool {
    let temp = OsStr::from_bytes(temp_bytes);
    if !is_single_normal_component(temp) {
        return true;
    }
    let file = match fs_safety::open_beneath(parent, Path::new(temp)) {
        Ok(file) => file,
        Err(error) if error.is_not_found() => return true,
        Err(fs_safety::ResolveError::Escaped { .. }) => return true,
        Err(_) => return false,
    };
    if !matches!(try_lock_exclusive(&file), Ok(true)) {
        return false;
    }
    let Ok(opened_rev) = fs_safety::FileRevision::of(&file) else {
        return false;
    };
    let named = match fs_safety::metadata_beneath(parent, Path::new(temp)) {
        Ok(metadata) => metadata,
        Err(error) if error.is_not_found() => return true,
        Err(fs_safety::ResolveError::Escaped { .. }) => return true,
        Err(_) => return false,
    };
    let matches_temp = opened_rev == fs_safety::FileRevision::from_metadata(&named)
        && parent.is_current()
        && named.is_file()
        && named.len() == 0
        && named.uid() == uid
        && named.dev() == entry.dev
        && named.ino() == entry.ino
        && (named.mtime(), named.mtime_nsec()) == entry.mtime;
    if !matches_temp {
        return true;
    }
    match fs_safety::unlink_within(parent, temp) {
        Ok(()) => true,
        Err(error) if error.is_not_found() => true,
        Err(_) => false,
    }
}

/// Attempts to settle one journaled lock entry. Returns `true` when the entry
/// is settled (removed, already absent, or replaced by a foreign file), and
/// `false` when recovery should retry later.
fn settle_journal_entry(entry: &JournalEntry) -> bool {
    let parent_path = Path::new(OsStr::from_bytes(&entry.parent));
    let name = OsStr::from_bytes(&entry.name);
    if !parent_path.is_absolute()
        || !is_single_normal_component(name)
        || !name.as_bytes().ends_with(b".lock")
    {
        return true;
    }
    let parent = match fs_safety::Root::open(parent_path) {
        Ok(root) => root,
        Err(error) if is_absent(&error) || fs_safety::names_no_directory(&error) => return true,
        Err(_) => return false,
    };
    let uid = cagents_os::user_runtime::current_uid();
    if entry.phase == JournalPhase::Acquiring
        && let Some(temp_bytes) = &entry.temp
        && !settle_temp_entry(&parent, temp_bytes, entry, uid)
    {
        return false;
    }
    let file = match fs_safety::open_beneath(&parent, Path::new(name)) {
        Ok(file) => file,
        Err(error) if error.is_not_found() => return true,
        Err(fs_safety::ResolveError::Escaped { .. }) => return true,
        Err(_) => return false,
    };
    if !matches!(try_lock_exclusive(&file), Ok(true)) {
        return false;
    }
    let Ok(opened_rev) = fs_safety::FileRevision::of(&file) else {
        return false;
    };
    let named = match fs_safety::metadata_beneath(&parent, Path::new(name)) {
        Ok(metadata) => metadata,
        Err(error) if error.is_not_found() => return true,
        Err(fs_safety::ResolveError::Escaped { .. }) => return true,
        Err(_) => return false,
    };
    let ctime = (named.ctime(), named.ctime_nsec());
    let phase_matches = match entry.phase {
        JournalPhase::Acquired => ctime == entry.ctime,
        JournalPhase::Acquiring => named.len() == 0 && ctime >= entry.ctime,
    };
    let ours = opened_rev == fs_safety::FileRevision::from_metadata(&named)
        && parent.is_current()
        && named.is_file()
        && named.nlink() == 1
        && named.uid() == uid
        && named.dev() == entry.dev
        && named.ino() == entry.ino
        && (named.mtime(), named.mtime_nsec()) == entry.mtime
        && phase_matches;
    if !ours {
        return true;
    }
    match fs_safety::unlink_within(&parent, name) {
        Ok(()) => {
            tracing::info!(
                path = %parent.path().join(name).display(),
                "removed a Git lock file left by an interrupted operation"
            );
            true
        }
        Err(error) if error.is_not_found() => true,
        Err(error) => {
            tracing::warn!(
                path = %parent.path().join(name).display(),
                %error,
                "could not remove an interrupted Git lock file"
            );
            false
        }
    }
}

/// Never publish file bytes or remove a foreign/stale lock. A crash leaves
/// the same lock file Git itself leaves. Lock files acquired through
/// [`GitLockJournal`] are recovered automatically once their owner and any
/// child holding its lease have exited.
pub struct GitFileLock {
    pub(crate) parent: fs_safety::Root,
    pub(crate) name: OsString,
    pub(crate) file: fs::File,
    pub(crate) version: (u64, u64, u64, i64, i64, i64, i64),
    pub(crate) active: bool,
}

impl GitFileLock {
    /// Git removed the containing administrative directory itself.
    #[cfg(any(feature = "ui", feature = "host", not(test)))]
    pub(crate) fn retired_with_directory(&mut self) {
        self.active = false;
    }

    #[cfg(test)]
    fn simulate_crash(mut self) {
        self.active = false;
    }

    #[cfg(all(test, any(feature = "ui", feature = "host")))]
    pub(crate) fn acquire(index: &Path) -> Result<Self, String> {
        if !index.is_absolute() {
            return Err("Git reported a relative index path".into());
        }
        let parent = index.parent().ok_or("Git reported no index parent")?;
        let parent = fs_safety::Root::open(parent).map_err(|error| error.to_string())?;
        let name = index.file_name().ok_or("Git reported no index name")?;
        Self::acquire_in(parent, name)
    }

    /// Lock an actual registered administrative directory already retained by
    /// its common namespace, without reopening a mutable checkout locator.
    pub fn acquire_beneath(parent: &fs_safety::Root, name: &OsStr) -> Result<Self, String> {
        if !is_single_normal_component(name) {
            return Err("Git lock name must be one ordinary component".into());
        }
        Self::acquire_in(parent.try_clone().map_err(|error| error.to_string())?, name)
    }

    fn acquire_in(parent: fs_safety::Root, name: &OsStr) -> Result<Self, String> {
        let mut name = name.to_owned();
        name.push(".lock");
        let (file, temporary) =
            fs_safety::create_temporary_in(&parent, 0o600).map_err(|error| error.to_string())?;
        if let Err(error) = fs_safety::publish_new_between(&parent, &temporary, &parent, &name) {
            let mut reason = format!(
                "cannot acquire {}: {error}",
                parent.path().join(&name).display()
            );
            if error.is_already_exists() {
                reason.push_str(
                    "; another Git command is using it, or one that was cut short left it \
                     behind and it has to be deleted",
                );
            }
            let cleanup = fs_safety::unlink_within(&parent, &temporary);
            return Err(match cleanup {
                Ok(()) => reason,
                Err(cleanup) => format!("{reason}; temporary cleanup failed: {cleanup}"),
            });
        }
        let metadata = file.metadata().map_err(|error| {
            format!(
                "index lock acquired but its metadata is unavailable; left {} untouched: {error}",
                parent.path().join(&name).display()
            )
        })?;
        Ok(Self {
            parent,
            name,
            version: Self::version(&metadata),
            file,
            active: true,
        })
    }

    /// Returns the retained lock's device and inode while its name still
    /// resolves to it.
    pub fn retained_identity(&self) -> Result<(u64, u64), String> {
        self.owns_lock()?;
        let metadata = self.file.metadata().map_err(|error| error.to_string())?;
        Ok((metadata.dev(), metadata.ino()))
    }

    pub(crate) fn version(metadata: &fs::Metadata) -> (u64, u64, u64, i64, i64, i64, i64) {
        (
            metadata.dev(),
            metadata.ino(),
            metadata.len(),
            metadata.mtime(),
            metadata.mtime_nsec(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        )
    }

    fn owns_lock(&self) -> Result<(), String> {
        let opened = self.file.metadata().map_err(|error| error.to_string())?;
        let named = fs_safety::metadata_beneath(&self.parent, Path::new(&self.name))
            .map_err(|error| error.to_string())?;
        if Self::version(&opened) != self.version || Self::version(&named) != self.version {
            return Err(
                "index lock was replaced or modified; foreign evidence was preserved".into(),
            );
        }
        Ok(())
    }

    /// Verifies that the lock and its parent directory still name the retained files.
    pub fn check(&self) -> Result<(), String> {
        let opened = self.parent.metadata().map_err(|error| error.to_string())?;
        let named = fs::metadata(self.parent.path()).map_err(|error| error.to_string())?;
        if (opened.dev(), opened.ino()) != (named.dev(), named.ino()) {
            return Err("the index directory was replaced; no further files were deleted".into());
        }
        self.owns_lock()
    }

    /// Replaces the file this locks with a copy of `contents`, as Git
    /// publishes an index: written to the lock, which then takes the file's
    /// name and so is held no longer. The copy keeps its modification time,
    /// which Git compares with the files it records.
    #[cfg(any(feature = "ui", feature = "host"))]
    pub fn publish(&mut self, contents: &Path) -> Result<(), String> {
        self.check()?;
        let name = self
            .name
            .as_bytes()
            .strip_suffix(b".lock")
            .map(|name| OsStr::from_bytes(name).to_owned())
            .ok_or("the Git lock has no file to replace")?;
        let written = (|| {
            let mut source = fs::File::open(contents)?;
            let metadata = source.metadata()?;
            std::io::copy(&mut source, &mut self.file)?;
            let mode = fs_safety::metadata_beneath(&self.parent, Path::new(&name))
                .map_err(std::io::Error::other)?
                .permissions();
            self.file.set_permissions(mode)?;
            self.file
                .set_times(fs::FileTimes::new().set_modified(metadata.modified()?))?;
            self.file.sync_all()
        })();
        // The lock is still this one, and still to be removed, after a write
        // that failed half-way.
        self.version = Self::version(&self.file.metadata().map_err(|error| error.to_string())?);
        written.map_err(|error| format!("cannot write the index: {error}"))?;
        self.check()?;
        fs_safety::rename_within(&self.parent, &self.name, &name)
            .map_err(|error| error.to_string())?;
        self.active = false;
        if let Err(error) = fs_safety::sync_directory(&self.parent) {
            // Published all the same; only a power cut could still undo it.
            tracing::warn!(%error, "could not sync the index's folder");
        }
        Ok(())
    }

    pub fn release(&mut self) -> Result<(), String> {
        if !std::mem::take(&mut self.active) {
            return Ok(());
        }
        self.owns_lock()?;
        fs_safety::unlink_within(&self.parent, &self.name).map_err(|error| error.to_string())
    }
}

impl Drop for GitFileLock {
    fn drop(&mut self) {
        if self.active
            && let Err(reason) = self.release()
        {
            tracing::warn!(path = %self.parent.path().join(&self.name).display(), %reason, "discard index lock cleanup failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    fn journal_files(common: &Path) -> Vec<OsString> {
        let dir = lock_journals_dir(common);
        let Ok(entries) = fs::read_dir(dir) else {
            return Vec::new();
        };
        entries.flatten().map(|entry| entry.file_name()).collect()
    }

    #[test]
    fn crash_in_acquired_phase_recovers_lock_on_same_boot() {
        let dir = tempfile::tempdir().unwrap();
        let common = dir.path();
        let journal = GitLockJournal::open(common).unwrap();
        let head_lock = journal.acquire(&common.join("HEAD")).unwrap();
        let config_lock = journal.acquire(&common.join("config")).unwrap();
        assert!(common.join("HEAD.lock").is_file());
        assert!(common.join("config.lock").is_file());

        head_lock.simulate_crash();
        config_lock.simulate_crash();
        journal.simulate_crash();

        assert_eq!(journal_files(common).len(), 1);
        recover_git_locks(common);
        assert!(!common.join("HEAD.lock").exists());
        assert!(!common.join("config.lock").exists());
        assert!(journal_files(common).is_empty());
    }

    #[test]
    fn crash_in_acquiring_phase_recovers_temp_and_published_lock() {
        let dir = tempfile::tempdir().unwrap();
        let common = dir.path();
        let parent = fs_safety::Root::open(common).unwrap();

        // Case 1: crashed after Acquiring was written and temp was published to
        // HEAD.lock, before Acquired was written.
        let journal = GitLockJournal::open(common).unwrap();
        let (file, temporary) = fs_safety::create_temporary_in(&parent, 0o600).unwrap();
        let pre_meta = file.metadata().unwrap();
        journal
            .append(&JournalEntry {
                phase: JournalPhase::Acquiring,
                parent: parent.path().as_os_str().as_bytes().to_vec(),
                name: b"HEAD.lock".to_vec(),
                temp: Some(temporary.as_bytes().to_vec()),
                dev: pre_meta.dev(),
                ino: pre_meta.ino(),
                mtime: (pre_meta.mtime(), pre_meta.mtime_nsec()),
                ctime: (pre_meta.ctime(), pre_meta.ctime_nsec()),
            })
            .unwrap();
        fs_safety::publish_new_between(&parent, &temporary, &parent, OsStr::new("HEAD.lock"))
            .unwrap();
        drop(file);
        journal.simulate_crash();

        assert!(common.join("HEAD.lock").is_file());
        recover_git_locks(common);
        assert!(!common.join("HEAD.lock").exists());
        assert!(journal_files(common).is_empty());

        // Case 2: crashed after Acquiring was written, before publish_new_between.
        let journal = GitLockJournal::open(common).unwrap();
        let (file, temporary) = fs_safety::create_temporary_in(&parent, 0o600).unwrap();
        let pre_meta = file.metadata().unwrap();
        journal
            .append(&JournalEntry {
                phase: JournalPhase::Acquiring,
                parent: parent.path().as_os_str().as_bytes().to_vec(),
                name: b"index.lock".to_vec(),
                temp: Some(temporary.as_bytes().to_vec()),
                dev: pre_meta.dev(),
                ino: pre_meta.ino(),
                mtime: (pre_meta.mtime(), pre_meta.mtime_nsec()),
                ctime: (pre_meta.ctime(), pre_meta.ctime_nsec()),
            })
            .unwrap();
        drop(file);
        journal.simulate_crash();

        assert!(common.join(&temporary).is_file());
        recover_git_locks(common);
        assert!(!common.join(&temporary).exists());
        assert!(journal_files(common).is_empty());
    }

    #[test]
    fn live_journal_and_inherited_child_lease_block_recovery_until_exit() {
        let dir = tempfile::tempdir().unwrap();
        let common = dir.path();
        let journal = GitLockJournal::open(common).unwrap();
        let lock = journal.acquire(&common.join("HEAD")).unwrap();

        // While the live journal owner holds LOCK_EX, recovery leaves it alone.
        recover_git_locks(common);
        assert!(common.join("HEAD.lock").is_file());
        assert_eq!(journal_files(common).len(), 1);

        // Spawn a child inheriting the journal's exclusive flock, then crash
        // the parent owner. Recovery must still wait until the child exits.
        let spec = journal
            .lease()
            .attach(CommandSpec::new("/bin/sh").args(["-c", "read line"]))
            .unwrap();
        let mut child_command = spec.to_command();
        child_command.stdin(Stdio::piped());
        let mut child = child_command.spawn().unwrap();

        lock.simulate_crash();
        journal.simulate_crash();

        recover_git_locks(common);
        assert!(common.join("HEAD.lock").is_file());
        assert_eq!(journal_files(common).len(), 1);

        child.stdin.take().unwrap().write_all(b"exit\n").unwrap();
        assert!(child.wait().unwrap().success());

        recover_git_locks(common);
        assert!(!common.join("HEAD.lock").exists());
        assert!(journal_files(common).is_empty());
    }

    #[test]
    fn replaced_foreign_lock_is_left_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let common = dir.path();
        let journal = GitLockJournal::open(common).unwrap();
        let lock = journal.acquire(&common.join("HEAD")).unwrap();
        lock.simulate_crash();
        journal.simulate_crash();

        // Replace with a foreign lock file (keeping the original inode alive
        // so the filesystem cannot reuse it).
        let lock_path = common.join("HEAD.lock");
        let kept_inode = common.join("kept-inode");
        fs::rename(&lock_path, &kept_inode).unwrap();
        fs::write(&lock_path, b"foreign git lock").unwrap();

        recover_git_locks(common);
        assert_eq!(fs::read(&lock_path).unwrap(), b"foreign git lock");
        assert!(journal_files(common).is_empty());
    }

    #[test]
    fn truncated_acquired_line_still_recovers_from_synced_acquiring_line() {
        let dir = tempfile::tempdir().unwrap();
        let common = dir.path();
        let parent = fs_safety::Root::open(common).unwrap();
        let journal = GitLockJournal::open(common).unwrap();
        let (file, temporary) = fs_safety::create_temporary_in(&parent, 0o600).unwrap();
        let pre_meta = file.metadata().unwrap();
        journal
            .append(&JournalEntry {
                phase: JournalPhase::Acquiring,
                parent: parent.path().as_os_str().as_bytes().to_vec(),
                name: b"HEAD.lock".to_vec(),
                temp: Some(temporary.as_bytes().to_vec()),
                dev: pre_meta.dev(),
                ino: pre_meta.ino(),
                mtime: (pre_meta.mtime(), pre_meta.mtime_nsec()),
                ctime: (pre_meta.ctime(), pre_meta.ctime_nsec()),
            })
            .unwrap();
        fs_safety::publish_new_between(&parent, &temporary, &parent, OsStr::new("HEAD.lock"))
            .unwrap();
        // Simulate a crash mid-write of the Acquired NDJSON line (no trailing newline).
        (&*journal.file)
            .write_all(br#"{"phase":"acquired","parent":[47,116"#)
            .unwrap();
        journal.file.sync_all().unwrap();
        drop(file);
        journal.simulate_crash();

        assert!(common.join("HEAD.lock").is_file());
        recover_git_locks(common);
        assert!(!common.join("HEAD.lock").exists());
        assert!(journal_files(common).is_empty());
    }

    #[test]
    fn recover_git_locks_does_not_create_locks_dir_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        let common = dir.path();
        assert!(!common.join("cagents").exists());
        recover_git_locks(common);
        assert!(!common.join("cagents").exists());
        assert!(!lock_journals_dir(common).exists());
    }

    #[test]
    fn failed_reacquire_of_held_lock_in_same_journal_still_recovers_original_lock() {
        let dir = tempfile::tempdir().unwrap();
        let common = dir.path();
        let journal = GitLockJournal::open(common).unwrap();
        let head_lock = journal.acquire(&common.join("HEAD")).unwrap();
        // A second acquire for the same lock name writes a new Acquiring entry
        // with a different inode, fails publish_new_between with EEXIST, and
        // must not clobber the live Acquired entry.
        assert!(journal.acquire(&common.join("HEAD")).is_err());

        head_lock.simulate_crash();
        journal.simulate_crash();

        assert!(common.join("HEAD.lock").is_file());
        recover_git_locks(common);
        assert!(!common.join("HEAD.lock").exists());
        assert!(journal_files(common).is_empty());
    }
}
