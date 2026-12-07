//! Private copies of worktree indexes, so polling status stays cheap.
//!
//! Status reads never take `.git/index.lock` (see
//! [`crate::repository::read_options`]), so Git can never write back stat data
//! it had to verify by reading file contents. Right after a checkout, such as
//! `git worktree add`, every entry shares the index file's mtime second, Git
//! treats each one as racily clean, and every status hashes the whole tree
//! again: 35 MB and 150 ms per read of a cagents worktree, against 12 ms once
//! refreshed. That lasts until something else rewrites the index.
//!
//! A status instead reads a copy of the index that the daemon owns, and may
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
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// A copy not read for this long is dropped; reading it again only costs one
/// copy and, at worst, one full status.
const UNUSED_FOR: Duration = Duration::from_secs(60 * 60);
/// Larger than any index this daemon should copy on each change.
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
pub(super) struct IndexCopy {
    path: PathBuf,
    identity: Identity,
}

impl IndexCopy {
    pub(super) fn path(&self) -> &Path {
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

pub(super) struct PrivateIndexes {
    root: PathBuf,
    directory: PathBuf,
    next: AtomicU64,
    state: Mutex<State>,
}

struct State {
    slots: HashMap<PathBuf, Slot>,
    swept: Instant,
}

impl PrivateIndexes {
    /// The daemon's copies, under its instance's cache directory.
    pub(super) fn shared() -> Option<&'static Self> {
        static SHARED: OnceLock<Option<PrivateIndexes>> = OnceLock::new();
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
            })
            .as_ref()
    }

    /// Copies in a directory of this process's own under `root`. A daemon
    /// handing over to its successor keeps reading its copies, so only the
    /// directories of processes that have exited are removed.
    pub(super) fn at(root: &Path) -> io::Result<Self> {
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
                swept: Instant::now(),
            }),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// A copy of `worktree`'s current index, made when the index has changed
    /// since the last one. `None` when the index cannot be copied; the caller
    /// then reads the real index.
    pub(super) fn copy(&self, worktree: &Path) -> Option<Arc<IndexCopy>> {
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
                slot.used = now;
                let copy = slot.copy.clone();
                drop(state);
                release_abandoned_lock(copy.path());
                return Some(copy);
            }
            // A predecessor that exited after this daemon started leaves its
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

/// Removes the copies of daemons that have exited.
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
