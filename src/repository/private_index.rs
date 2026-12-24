//! Private copies of worktree indexes, so reading status stays cheap.
//!
//! Status reads never take `.git/index.lock` (see [`super::read_options`]), so
//! Git can never write back stat data it had to verify by reading file
//! contents. Right after a checkout, such as `git worktree add`, every entry
//! shares the index file's mtime second, Git treats each one as racily clean,
//! and every status hashes the whole tree again: 35 MB and 150 ms per read of
//! a cagents worktree, against 12 ms once refreshed. That lasts until
//! something else rewrites the index, and the work board's poll, the
//! sidebar's status after each edit and the Repository pane all pay it.
//!
//! A status instead reads a copy of the index that this process owns, and may
//! refresh and rewrite that copy under the copy's own lock. The copy keeps the
//! real index's mtime, so Git judges racy entries exactly as it would in the
//! real index. A changed real index gets a new copy. A superseded copy is
//! deleted once no read still uses it, because Git reads a missing index file
//! as an empty one.
use std::{
    collections::HashMap,
    fs,
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// A copy not read for this long is dropped; reading it again only costs one
/// copy and, at worst, one full status.
const UNUSED_FOR: Duration = Duration::from_secs(60 * 60);
/// Larger than any index worth copying on each change.
const MAX_INDEX_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Identity {
    device: u64,
    inode: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Identity {
    fn of(metadata: &fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.size(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }
}

/// One copy of one real index. Dropping the last handle deletes it.
#[derive(Debug)]
pub struct IndexCopy {
    path: PathBuf,
    identity: Identity,
    gitlinks: bool,
}

impl IndexCopy {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether the index may record a submodule or another nested
    /// repository. Git runs a status of its own in each one it finds checked
    /// out, and that status inherits the optional locks but not the copy, so
    /// it would refresh the nested repository's real index.
    pub fn may_have_gitlinks(&self) -> bool {
        self.gitlinks
    }
}

impl Drop for IndexCopy {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
        let mut lock = self.path.clone().into_os_string();
        lock.push(".lock");
        let _ = fs::remove_file(lock);
    }
}

struct Slot {
    copy: Arc<IndexCopy>,
    used: Instant,
}

pub struct PrivateIndexes {
    root: PathBuf,
    directory: PathBuf,
    next: AtomicU64,
    state: Mutex<State>,
}

struct State {
    slots: HashMap<PathBuf, Slot>,
    /// Indexes read once, through the real file, as they are now: a second
    /// read of the same index is what earns a copy.
    seen: HashMap<PathBuf, (Identity, Instant)>,
    swept: Instant,
}

impl PrivateIndexes {
    /// Lets every [`super::RepositoryService::system`] in this process read
    /// status through copies under the instance's cache directory. Only a
    /// long-running process that reads status repeatedly, the daemon or a
    /// window, should: the directory is created on first use, and a test that
    /// never calls this never writes into the user's cache.
    pub fn enable() {
        ENABLED.store(true, Ordering::Relaxed);
    }

    /// This process's copies, if [`Self::enable`] was called and the cache
    /// directory is usable.
    pub(super) fn enabled() -> Option<Arc<Self>> {
        static SHARED: OnceLock<Option<Arc<PrivateIndexes>>> = OnceLock::new();
        if !ENABLED.load(Ordering::Relaxed) {
            return None;
        }
        SHARED
            .get_or_init(|| {
                let root = crate::instance::project_dirs()?
                    .cache_dir()
                    .join("git-index");
                Self::at(&root)
                    .inspect_err(|error| {
                        tracing::debug!(%error, "Private index copies are unavailable");
                    })
                    .ok()
                    .map(Arc::new)
            })
            .clone()
    }

    /// Copies in a directory of this process's own under `root`. A daemon
    /// handing over to its successor keeps reading its copies, and windows
    /// share the root with the daemon, so only the directories of processes
    /// that have exited are removed.
    #[doc(hidden)]
    pub fn at(root: &Path) -> io::Result<Self> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder.create(root)?;
        sweep_exited(root);
        let directory = root.join(std::process::id().to_string());
        let _ = fs::remove_dir_all(&directory);
        builder.create(&directory)?;
        Ok(Self {
            root: root.to_owned(),
            directory,
            next: AtomicU64::new(0),
            state: Mutex::new(State {
                slots: HashMap::new(),
                seen: HashMap::new(),
                swept: Instant::now(),
            }),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// A copy of `worktree`'s current index, made when the index has changed
    /// since the last one. `None` when the index cannot be copied, or on the
    /// first read of an index as it is now; the caller then reads the real
    /// index.
    ///
    /// Only an index read again unchanged is copied. Loading a project reads
    /// every worktree's status once, and a project can have a thousand
    /// worktrees with indexes of over half a megabyte each; a refresh pays
    /// off only for those read repeatedly, as an active worktree's are. An
    /// index Git has just rewritten is seldom racy anyway.
    pub fn copy(&self, worktree: &Path) -> Option<Arc<IndexCopy>> {
        let real = crate::project_location::git_directories(worktree)?
            .private
            .join("index");
        let mut source = fs::File::open(&real).ok()?;
        let metadata = source.metadata().ok()?;
        if !metadata.is_file() || metadata.size() > MAX_INDEX_BYTES {
            return None;
        }
        let identity = Identity::of(&metadata);
        let now = Instant::now();
        let evicted = {
            let mut state = self.state();
            if let Some(slot) = state.slots.get_mut(&real)
                && slot.copy.identity == identity
            {
                // Git reads a missing index as an empty one, so a copy
                // something else deleted must never be handed out.
                if slot.copy.path().is_file() {
                    slot.used = now;
                    let copy = slot.copy.clone();
                    drop(state);
                    release_abandoned_lock(copy.path());
                    return Some(copy);
                }
                state.slots.remove(&real);
            } else if state
                .seen
                .get(&real)
                .is_none_or(|(seen, _)| *seen != identity)
            {
                state.seen.insert(real, (identity, now));
                return None;
            }
            state.seen.remove(&real);
            // A predecessor that exited after this process started leaves its
            // copies behind until someone sweeps.
            if now.duration_since(state.swept) >= UNUSED_FOR {
                state.swept = now;
                sweep_exited(&self.root);
            }
            let mut evicted = Vec::new();
            state.slots.retain(|_, slot| {
                let keep = now.duration_since(slot.used) < UNUSED_FOR;
                if !keep {
                    evicted.push(slot.copy.clone());
                }
                keep
            });
            state
                .seen
                .retain(|_, (_, seen)| now.duration_since(*seen) < UNUSED_FOR);
            evicted
        };
        // Deleted outside the lock, like the copy below is written.
        drop(evicted);
        let path = self.directory.join(format!(
            "{}.index",
            self.next.fetch_add(1, Ordering::Relaxed)
        ));
        let gitlinks = match write_copy(&mut source, &metadata, &path) {
            Ok(bytes) => may_have_gitlinks(&bytes),
            Err(error) => {
                tracing::debug!(%error, index = %real.display(), "Could not copy a worktree index");
                return None;
            }
        };
        let copy = Arc::new(IndexCopy {
            path,
            identity,
            gitlinks,
        });
        // Another scan may have copied this index first, or a newer one.
        let current = fs::metadata(&real)
            .ok()
            .map(|metadata| Identity::of(&metadata));
        let mut state = self.state();
        let slot = state.slots.entry(real).or_insert_with(|| Slot {
            copy: copy.clone(),
            used: now,
        });
        slot.used = now;
        if slot.copy.identity == identity {
            return Some(slot.copy.clone());
        }
        if current == Some(identity) {
            // The superseded copy goes once the reads still using it finish.
            slot.copy = copy.clone();
        }
        Some(copy)
    }
}

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Removes the copies of processes that have exited.
fn sweep_exited(root: &Path) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let exited = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
            .is_some_and(|pid| !process_exists(pid));
        if exited {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// A Git killed while it rewrote the copy leaves its lock behind, and every
/// later status would then skip the refresh. No refresh takes this long.
fn release_abandoned_lock(copy: &Path) {
    const ABANDONED_AFTER: Duration = Duration::from_secs(5 * 60);
    let mut lock = copy.to_owned().into_os_string();
    lock.push(".lock");
    let abandoned = fs::symlink_metadata(&lock)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| modified.elapsed().ok())
        .is_some_and(|age| age >= ABANDONED_AFTER);
    if abandoned {
        let _ = fs::remove_file(lock);
    }
}

/// The bytes of the open index, with its mtime: the copy must look exactly as
/// old to Git as the index it stands for.
fn write_copy(source: &mut fs::File, metadata: &fs::Metadata, path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(metadata.size() as usize);
    source.take(metadata.size() + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != metadata.size() {
        return Err(io::Error::other("the index changed size while copied"));
    }
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    let written = file
        .write_all(&bytes)
        .and_then(|()| file.set_modified(metadata.modified()?));
    if let Err(error) = written {
        let _ = fs::remove_file(path);
        return Err(error);
    }
    Ok(bytes)
}

/// Whether `index` may contain a gitlink (mode 160000) entry. It reads the
/// entries with each object ID width Git uses and answers no only when a
/// width that parses the whole file finds none. A split index lists only
/// changes to a shared index it does not contain, so it always may.
/// See <https://git-scm.com/docs/gitformat-index>.
fn may_have_gitlinks(index: &[u8]) -> bool {
    [20, 32]
        .into_iter()
        .filter_map(|oid_bytes| gitlinks_in(index, oid_bytes))
        .reduce(|one, other| one || other)
        .unwrap_or(true)
}

/// Whether the entries of `index`, read with `oid_bytes` wide object IDs,
/// include a gitlink; `None` when they don't parse at that width.
fn gitlinks_in(index: &[u8], oid_bytes: usize) -> Option<bool> {
    let data = index.get(..index.len().checked_sub(oid_bytes)?)?;
    let (header, mut entries) = data.split_first_chunk::<12>()?;
    let version = u32::from_be_bytes(header[4..8].try_into().ok()?);
    let count = u32::from_be_bytes(header[8..12].try_into().ok()?);
    if &header[..4] != b"DIRC" || !matches!(version, 2..=4) {
        return None;
    }
    let mut gitlinks = false;
    for _ in 0..count {
        let mode = u32::from_be_bytes(entries.get(24..28)?.try_into().ok()?);
        gitlinks |= mode & 0o170000 == 0o160000;
        let flags_at = 40 + oid_bytes;
        let flags = u16::from_be_bytes(entries.get(flags_at..flags_at + 2)?.try_into().ok()?);
        let mut path_at = flags_at + 2;
        if flags & 0x4000 != 0 {
            if version < 3 {
                return None;
            }
            path_at += 2;
        }
        let rest = entries.get(path_at..)?;
        entries = if version == 4 {
            // A varint of how much of the previous path to drop, then the
            // rest of this one up to a NUL, with no padding.
            let prefix = rest.iter().position(|byte| byte & 0x80 == 0)? + 1;
            let suffix = rest.get(prefix..)?;
            suffix.get(suffix.iter().position(|byte| *byte == 0)? + 1..)?
        } else {
            let length = rest.iter().position(|byte| *byte == 0)?;
            // Entries are padded with 1 to 8 NULs to a multiple of 8 bytes.
            let entry_end = (path_at + length + 1).next_multiple_of(8);
            entries.get(entry_end..)?
        };
    }
    while !entries.is_empty() {
        let (extension, payload) = entries.split_first_chunk::<8>()?;
        if &extension[..4] == b"link" {
            return Some(true);
        }
        let length = u32::from_be_bytes(extension[4..].try_into().ok()?) as usize;
        entries = payload.get(length..)?;
    }
    Some(gitlinks)
}

fn process_exists(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    let signalled = unsafe { libc::kill(pid, 0) } == 0;
    signalled || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(directory: &Path, arguments: &[&str]) -> String {
        let mut command = Command::new("git");
        for variable in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_INDEX_FILE",
        ] {
            command.env_remove(variable);
        }
        let output = command
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .arg("-C")
            .arg(directory)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(arguments)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn repository() -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        git(directory.path(), &["init", "-q"]);
        fs::write(directory.path().join("tracked"), "one\n").unwrap();
        git(directory.path(), &["add", "tracked"]);
        git(directory.path(), &["commit", "-qm", "initial"]);
        directory
    }

    #[test]
    fn a_copy_is_reused_until_the_index_changes_and_then_replaced() {
        let repository = repository();
        let cache = tempfile::tempdir().unwrap();
        let indexes = PrivateIndexes::at(cache.path()).unwrap();
        assert!(
            indexes.copy(repository.path()).is_none(),
            "an index read once is read in place"
        );
        let first = indexes.copy(repository.path()).unwrap();
        let real = repository.path().join(".git/index");
        assert_eq!(fs::read(first.path()).unwrap(), fs::read(&real).unwrap());
        assert_eq!(
            fs::metadata(first.path()).unwrap().modified().unwrap(),
            fs::metadata(&real).unwrap().modified().unwrap(),
            "the copy keeps the mtime Git's racy check compares against"
        );
        assert!(Arc::ptr_eq(
            &first,
            &indexes.copy(repository.path()).unwrap()
        ));

        fs::write(repository.path().join("staged"), "two\n").unwrap();
        git(repository.path(), &["add", "staged"]);
        assert!(indexes.copy(repository.path()).is_none());
        let second = indexes.copy(repository.path()).unwrap();
        assert_ne!(first.path(), second.path());
        assert!(
            first.path().exists(),
            "a read still holding the old copy keeps it"
        );
        let old = first.path().to_owned();
        drop(first);
        assert!(!old.exists(), "the superseded copy goes with its last read");
        assert!(second.path().exists());

        // Git reads a missing index as an empty one.
        fs::remove_file(second.path()).unwrap();
        let third = indexes.copy(repository.path()).unwrap();
        assert!(third.path().is_file());
    }

    #[test]
    fn status_reads_refresh_only_the_copy_and_report_what_the_real_index_does() {
        use crate::{process::CancellationToken, repository::RepositoryService};

        let repository = repository();
        let root = repository.path();
        fs::write(root.join("unchanged"), "same\n").unwrap();
        git(root, &["add", "unchanged"]);
        git(root, &["commit", "-qm", "second"]);
        // As after `git worktree add`: the index is no newer than the files
        // it records, so every entry is racily clean.
        let real = root.join(".git/index");
        let checkout = fs::metadata(root.join("unchanged"))
            .unwrap()
            .modified()
            .unwrap();
        fs::File::options()
            .write(true)
            .open(&real)
            .unwrap()
            .set_modified(checkout)
            .unwrap();
        fs::write(root.join("tracked"), "one\ntwo\n").unwrap();
        fs::write(root.join("untracked"), "new\n").unwrap();
        let before = fs::read(&real).unwrap();

        let cache = tempfile::tempdir().unwrap();
        let indexes = Arc::new(PrivateIndexes::at(cache.path()).unwrap());
        let plain = RepositoryService::system("git");
        let private = RepositoryService::system("git").with_private_indexes(indexes.clone());
        let cancellation = CancellationToken::new();
        // The first read of an index uses it in place, the second a copy.
        for untracked in [false, false, true, true] {
            assert_eq!(
                private
                    .status_with_untracked(root, untracked, &cancellation)
                    .unwrap(),
                plain
                    .status_with_untracked(root, untracked, &cancellation)
                    .unwrap(),
            );
        }
        let copy = indexes.copy(root).unwrap();
        assert!(
            fs::metadata(copy.path()).unwrap().modified().unwrap() > checkout,
            "Git rewrote the racy copy"
        );
        drop(copy);
        assert_eq!(
            private.snapshot(root, &cancellation).unwrap(),
            plain.snapshot(root, &cancellation).unwrap(),
            "line counts read the copy"
        );
        assert_eq!(
            private.file_inventory(root, None, &cancellation).unwrap(),
            plain.file_inventory(root, None, &cancellation).unwrap(),
        );
        assert_eq!(
            fs::read(&real).unwrap(),
            before,
            "the real index is untouched"
        );
        assert_eq!(fs::metadata(&real).unwrap().modified().unwrap(), checkout);
    }

    /// A repository names programs in every setting a read could follow, and
    /// none of them runs.
    #[test]
    fn reads_run_nothing_that_the_repository_configures() {
        use crate::{
            process::CancellationToken,
            repository::{HistoryRequest, HistoryRevision, RepositoryService},
        };
        use std::os::unix::fs::PermissionsExt;

        let repository = repository();
        let root = repository.path();
        let outside = tempfile::tempdir().unwrap();
        let ran = outside.path().join("ran");
        let program = |path: &Path| {
            // Signs too, so that history has a signature to check.
            let script = format!(
                "#!/bin/sh\necho \"$0\" >> '{}'\ncat >/dev/null\necho '[GNUPG:] SIG_CREATED ' >&2\n\
                 printf -- '-----BEGIN PGP SIGNATURE-----\\n\\nx\\n-----END PGP SIGNATURE-----\\n'\n",
                ran.display()
            );
            fs::write(path, script).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        };
        let tool = outside.path().join("tool");
        program(&tool);
        let hooks = outside.path().join("hooks");
        fs::create_dir(&hooks).unwrap();
        program(&hooks.join("post-index-change"));
        let tool = tool.to_str().unwrap();

        fs::write(root.join(".gitattributes"), "tracked diff=shown\n").unwrap();
        git(root, &["add", ".gitattributes"]);
        git(
            root,
            &[
                "-c",
                &format!("gpg.program={tool}"),
                "commit",
                "-qS",
                "-m",
                "signed",
            ],
        );
        for (setting, value) in [
            ("core.hooksPath", hooks.to_str().unwrap()),
            ("core.fsmonitor", tool),
            ("diff.external", tool),
            ("diff.shown.textconv", tool),
            ("gpg.program", tool),
            ("log.showSignature", "true"),
        ] {
            git(root, &["config", setting, value]);
        }
        fs::write(root.join("tracked"), "one\ntwo\n").unwrap();
        // Older than the files it records, so that Git refreshes the copy.
        let index = fs::File::options()
            .write(true)
            .open(root.join(".git/index"))
            .unwrap();
        index
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(60))
            .unwrap();
        drop(index);
        // The settings do run programs where nothing holds them back.
        git(root, &["log", "-1"]);
        assert!(ran.exists());
        fs::remove_file(&ran).unwrap();

        let cache = tempfile::tempdir().unwrap();
        let indexes = Arc::new(PrivateIndexes::at(cache.path()).unwrap());
        let service = RepositoryService::system("git").with_private_indexes(indexes.clone());
        let cancellation = CancellationToken::new();
        let before = |copy: &IndexCopy| fs::metadata(copy.path()).unwrap().modified().unwrap();
        assert!(indexes.copy(root).is_none());
        let copied = before(&indexes.copy(root).unwrap());
        for _ in 0..3 {
            let status = service
                .status_with_untracked(root, true, &cancellation)
                .unwrap();
            assert_eq!(status.entries.len(), 1, "{:?}", status.entries);
        }
        assert!(
            before(&indexes.copy(root).unwrap()) > copied,
            "Git rewrote the copy, which is when it runs the hook"
        );
        service.snapshot(root, &cancellation).unwrap();
        let history = service
            .history(
                &HistoryRequest {
                    worktree: root.to_owned(),
                    revision: HistoryRevision::Head,
                    page: 0,
                    path: None,
                },
                &cancellation,
            )
            .unwrap();
        assert_eq!(history.len(), 2);
        assert!(
            !ran.exists(),
            "ran {}",
            fs::read_to_string(&ran).unwrap_or_default()
        );
    }

    #[test]
    fn status_never_refreshes_a_nested_repositorys_real_index() {
        // A submodule, and a clone added as a bare gitlink with no
        // `.gitmodules`, as an agent adding a nested checkout does.
        for submodule in [true, false] {
            let module = repository();
            let root = repository();
            let index = if submodule {
                git(
                    root.path(),
                    &[
                        "-c",
                        "protocol.file.allow=always",
                        "submodule",
                        "add",
                        "-q",
                        module.path().to_str().unwrap(),
                        "nested",
                    ],
                );
                root.path().join(".git/modules/nested/index")
            } else {
                git(
                    root.path(),
                    &["clone", "-q", module.path().to_str().unwrap(), "nested"],
                );
                git(root.path(), &["add", "nested"]);
                root.path().join("nested/.git/index")
            };
            git(root.path(), &["commit", "-qm", "nested"]);
            status_leaves_nested_index_alone(root.path(), &index);
        }
    }

    fn status_leaves_nested_index_alone(root: &Path, index: &Path) {
        use crate::{process::CancellationToken, repository::RepositoryService};

        let checkout = fs::metadata(root.join("nested/tracked"))
            .unwrap()
            .modified()
            .unwrap();
        fs::File::options()
            .write(true)
            .open(index)
            .unwrap()
            .set_modified(checkout)
            .unwrap();
        let identity = |path: &Path| {
            let metadata = fs::metadata(path).unwrap();
            (
                metadata.ino(),
                metadata.modified().unwrap(),
                fs::read(path).unwrap(),
            )
        };
        let before = identity(index);

        let cache = tempfile::tempdir().unwrap();
        let indexes = Arc::new(PrivateIndexes::at(cache.path()).unwrap());
        let service = RepositoryService::system("git").with_private_indexes(indexes.clone());
        let cancellation = CancellationToken::new();
        for _ in 0..2 {
            let status = service
                .status_with_untracked(root, true, &cancellation)
                .unwrap();
            assert!(status.entries.is_empty(), "{:?}", status.entries);
        }
        assert!(indexes.copy(root).unwrap().may_have_gitlinks());
        assert_eq!(identity(index), before);
    }

    #[test]
    fn gitlinks_are_found_in_every_index_format() {
        for format in ["sha1", "sha256"] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            git(root, &["init", "-q", &format!("--object-format={format}")]);
            fs::write(root.join("tracked"), "one\n").unwrap();
            git(root, &["add", "tracked"]);
            git(root, &["commit", "-qm", "initial"]);
            let index = root.join(".git/index");
            let head = git(root, &["rev-parse", "HEAD"]);
            for version in ["2", "3", "4"] {
                git(root, &["update-index", "--index-version", version]);
                assert!(
                    !may_have_gitlinks(&fs::read(&index).unwrap()),
                    "{format} v{version}"
                );
            }
            git(
                root,
                &[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("160000,{},nested", head.trim()),
                ],
            );
            for version in ["2", "3", "4"] {
                git(root, &["update-index", "--index-version", version]);
                assert!(
                    may_have_gitlinks(&fs::read(&index).unwrap()),
                    "{format} v{version}"
                );
            }
        }
        assert!(may_have_gitlinks(b"not an index"));
    }

    #[test]
    fn only_exited_processes_lose_their_copies() {
        let cache = tempfile::tempdir().unwrap();
        // The test runner is alive; no pid reaches `i32::MAX`.
        let live = cache
            .path()
            .join(std::os::unix::process::parent_id().to_string());
        let exited = cache.path().join(i32::MAX.to_string());
        fs::create_dir(&live).unwrap();
        fs::create_dir(&exited).unwrap();
        let indexes = PrivateIndexes::at(cache.path()).unwrap();
        assert!(live.exists());
        assert!(!exited.exists());
        assert!(indexes.directory.exists());
    }

    #[test]
    fn a_checkout_without_an_index_reads_the_real_one() {
        let directory = tempfile::tempdir().unwrap();
        git(directory.path(), &["init", "-q"]);
        let cache = tempfile::tempdir().unwrap();
        let indexes = PrivateIndexes::at(cache.path()).unwrap();
        assert!(indexes.copy(directory.path()).is_none());
    }
}
