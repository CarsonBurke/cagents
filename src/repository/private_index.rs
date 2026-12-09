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
    io::{self, Write},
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
}

impl IndexCopy {
    pub fn path(&self) -> &Path {
        &self.path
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
        let copy = Arc::new(IndexCopy { path, identity });
        if let Err(error) = write_copy(&mut source, &metadata, copy.path()) {
            tracing::debug!(%error, index = %real.display(), "Could not copy a worktree index");
            return None;
        }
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
fn write_copy(source: &mut fs::File, metadata: &fs::Metadata, path: &Path) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    let copied = io::copy(source, &mut file).and_then(|copied| {
        file.flush()?;
        if copied != metadata.size() {
            return Err(io::Error::other("the index changed size while copied"));
        }
        file.set_modified(metadata.modified()?)
    });
    if copied.is_err() {
        let _ = fs::remove_file(path);
    }
    copied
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
        for untracked in [false, true] {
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

    #[test]
    fn status_never_refreshes_a_submodules_real_index() {
        use crate::{process::CancellationToken, repository::RepositoryService};

        let module = repository();
        let root = repository();
        git(
            root.path(),
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                module.path().to_str().unwrap(),
                "module",
            ],
        );
        git(root.path(), &["commit", "-qm", "module"]);
        let index = root.path().join(".git/modules/module/index");
        let checkout = fs::metadata(root.path().join("module/tracked"))
            .unwrap()
            .modified()
            .unwrap();
        fs::File::options()
            .write(true)
            .open(&index)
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
        let before = identity(&index);

        let cache = tempfile::tempdir().unwrap();
        let indexes = Arc::new(PrivateIndexes::at(cache.path()).unwrap());
        let service = RepositoryService::system("git").with_private_indexes(indexes);
        let cancellation = CancellationToken::new();
        for _ in 0..2 {
            let status = service
                .status_with_untracked(root.path(), true, &cancellation)
                .unwrap();
            assert!(status.entries.is_empty(), "{:?}", status.entries);
        }
        assert_eq!(identity(&index), before);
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
