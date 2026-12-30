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
//!
//! Few indexes are like that. Most were written well after the files they
//! record, and a status reads the same through a copy as through the index
//! itself. Copying each index that is read would make up most of what a daemon
//! with a thousand worktrees writes to disk, so one is copied only where
//! refreshing it spares every later status more reading than the copy costs.
use std::{
    collections::HashMap,
    ffi::OsStr,
    fs,
    io::{self, Read, Write},
    ops::RangeInclusive,
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// A copy not read for this long is dropped; reading it again only costs one
/// copy and, at worst, one full status. An index read in place is looked at
/// again after as long, in case its files were replaced meanwhile.
const UNUSED_FOR: Duration = Duration::from_secs(60 * 60);
/// Larger than any index worth copying on each change.
const MAX_INDEX_BYTES: u64 = 256 * 1024 * 1024;
/// How many files are compared with what the index recorded of them.
const SAMPLED_FILES: u32 = 64;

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
    /// Indexes read as they are, without a copy.
    in_place: HashMap<PathBuf, InPlace>,
    swept: Instant,
}

impl State {
    fn copy(&mut self, real: &Path, identity: Identity, now: Instant) -> Option<Arc<IndexCopy>> {
        let slot = self.slots.get_mut(real)?;
        if slot.copy.identity != identity {
            return None;
        }
        // Git reads a missing index as an empty one, so a copy something
        // else deleted must never be handed out.
        if !slot.copy.path().is_file() {
            self.slots.remove(real);
            return None;
        }
        slot.used = now;
        Some(slot.copy.clone())
    }
}

struct InPlace {
    identity: Identity,
    used: Instant,
    /// What a refresh would spare, and when that was looked at: at the second
    /// read of the index as it is.
    refresh: Option<(Refresh, Instant)>,
}

/// What Git gains from refreshing an index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Refresh {
    /// Later reads are spared more than the copy costs.
    pays: bool,
    gitlinks: bool,
}

impl Refresh {
    fn of(index: &[u8], modified: SystemTime, worktree: &Path) -> Self {
        let Some(entries) = Entries::read(index, modified) else {
            return Self {
                pays: false,
                gitlinks: true,
            };
        };
        // The index is written twice: as the copy, and by Git's refresh.
        let written = 2 * index.len() as u64;
        Self {
            // A split index doesn't say what it leaves out.
            pays: entries.split || entries.read_at_each_status(worktree) >= written,
            gitlinks: entries.gitlinks,
        }
    }

    /// Whether to copy the index for a status that Git can refresh it in,
    /// which it can't in one that also reads nested repositories.
    fn earns_a_copy(self, skips_nested: bool) -> bool {
        self.pays && (skips_nested || !self.gitlinks)
    }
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
                in_place: HashMap::new(),
                swept: Instant::now(),
            }),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// The copy that stands for `worktree`'s index as it is now, if there is
    /// one. A read that can't refresh a copy has no use for a new one.
    pub fn copy(&self, worktree: &Path) -> Option<Arc<IndexCopy>> {
        let real = index_of(worktree)?;
        let identity = Identity::of(&fs::metadata(&real).ok()?);
        self.state().copy(&real, identity, Instant::now())
    }

    /// A copy of `worktree`'s index as it is now for a status that may refresh
    /// it, `skips_nested` when that status leaves submodules' files alone.
    /// `None` when the index can't be copied or a copy wouldn't pay; the
    /// caller then reads the real index.
    ///
    /// Only an index read again unchanged is copied. Loading a project reads
    /// every worktree's status once, and a refresh pays off only for those
    /// read repeatedly, as an active worktree's are.
    pub fn copy_to_refresh(&self, worktree: &Path, skips_nested: bool) -> Option<Arc<IndexCopy>> {
        let real = index_of(worktree)?;
        let mut source = fs::File::open(&real).ok()?;
        let metadata = source.metadata().ok()?;
        let modified = metadata.modified().ok()?;
        if !metadata.is_file() || metadata.size() > MAX_INDEX_BYTES {
            return None;
        }
        let identity = Identity::of(&metadata);
        let now = Instant::now();
        let known = {
            let mut state = self.state();
            if let Some(copy) = state.copy(&real, identity, now) {
                drop(state);
                release_abandoned_lock(copy.path());
                return Some(copy);
            }
            match state.in_place.get_mut(&real) {
                Some(read) if read.identity == identity => {
                    read.used = now;
                    read.refresh
                        .filter(|(_, looked)| now.duration_since(*looked) < UNUSED_FOR)
                }
                _ => {
                    let read = InPlace {
                        identity,
                        used: now,
                        refresh: None,
                    };
                    let superseded = state.slots.remove(&real);
                    state.in_place.insert(real, read);
                    // Deleted outside the lock.
                    drop(state);
                    drop(superseded);
                    return None;
                }
            }
        };
        if known.is_some_and(|(refresh, _)| !refresh.earns_a_copy(skips_nested)) {
            return None;
        }
        let index = read_whole(&mut source, &metadata)
            .inspect_err(|error| {
                tracing::debug!(%error, index = %real.display(), "Could not read a worktree index");
            })
            .ok()?;
        let refresh = known.map_or_else(
            || Refresh::of(&index, modified, worktree),
            |(refresh, _)| refresh,
        );
        self.drop_unused(now);
        if !refresh.earns_a_copy(skips_nested) {
            if let Some(read) = self.state().in_place.get_mut(&real)
                && read.identity == identity
            {
                read.refresh = Some((refresh, now));
            }
            return None;
        }
        self.make_copy(real, &index, &metadata, refresh.gitlinks)
    }

    /// Forgets what no read has asked for in a while, and removes the copies
    /// of a predecessor that exited after this process started.
    fn drop_unused(&self, now: Instant) {
        let mut state = self.state();
        let sweeps = now.duration_since(state.swept) >= UNUSED_FOR;
        if sweeps {
            state.swept = now;
        }
        let mut unused = Vec::new();
        state.slots.retain(|_, slot| {
            let keep = now.duration_since(slot.used) < UNUSED_FOR;
            if !keep {
                unused.push(slot.copy.clone());
            }
            keep
        });
        state
            .in_place
            .retain(|_, read| now.duration_since(read.used) < UNUSED_FOR);
        // Files are deleted outside the lock.
        drop(state);
        drop(unused);
        if sweeps {
            sweep_exited(&self.root);
        }
    }

    fn make_copy(
        &self,
        real: PathBuf,
        index: &[u8],
        metadata: &fs::Metadata,
        gitlinks: bool,
    ) -> Option<Arc<IndexCopy>> {
        let identity = Identity::of(metadata);
        let path = self.directory.join(format!(
            "{}.index",
            self.next.fetch_add(1, Ordering::Relaxed)
        ));
        if let Err(error) = write_copy(index, metadata, &path) {
            tracing::debug!(%error, index = %real.display(), "Could not copy a worktree index");
            return None;
        }
        let copy = Arc::new(IndexCopy {
            path,
            identity,
            gitlinks,
        });
        // Another scan may have copied this index first, or a newer one.
        let current = fs::metadata(&real)
            .ok()
            .map(|metadata| Identity::of(&metadata));
        let now = Instant::now();
        let mut state = self.state();
        state.in_place.remove(&real);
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

/// The index Git reads for the checkout at `worktree`.
fn index_of(worktree: &Path) -> Option<PathBuf> {
    let directories = crate::project_location::git_directories(worktree)?;
    Some(directories.private.join("index"))
}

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

fn read_whole(source: &mut fs::File, metadata: &fs::Metadata) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(metadata.size() as usize);
    source.take(metadata.size() + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != metadata.size() {
        return Err(io::Error::other("the index changed size while read"));
    }
    Ok(bytes)
}

/// Writes `index` with the mtime of the file it was read from: the copy must
/// look exactly as old to Git as the index it stands for.
fn write_copy(index: &[u8], metadata: &fs::Metadata, path: &Path) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    let written = file
        .write_all(index)
        .and_then(|()| file.set_modified(metadata.modified()?));
    if written.is_err() {
        let _ = fs::remove_file(path);
    }
    written
}

/// What the entries of an index say about the files they record.
/// See <https://git-scm.com/docs/gitformat-index>.
#[derive(Debug, Default)]
struct Entries {
    /// It lists only changes to a shared index that it does not contain.
    split: bool,
    /// It contains a gitlink (mode 160000), or may, being split.
    gitlinks: bool,
    /// Bytes in files last written no earlier than the index. Git reads each
    /// of them at every status, as a write within that second could have left
    /// the file's size and time as they were. A refresh doesn't help with one
    /// dated in the future, which isn't counted.
    racy: u64,
    /// Files last written before the index, and the bytes recorded for them.
    settled_files: u64,
    settled: u64,
    /// A few of those, spread over the tree.
    sample: Vec<Recorded>,
}

impl Entries {
    /// Reads `index`, last written at `modified`, with each object ID width
    /// Git uses. `None` when it doesn't parse at either.
    fn read(index: &[u8], modified: SystemTime) -> Option<Self> {
        let racy = seconds(modified)..=seconds(SystemTime::now());
        [20, 32]
            .into_iter()
            .filter_map(|oid_bytes| Self::read_with(index, &racy, oid_bytes))
            .reduce(|one, other| Self {
                split: one.split || other.split,
                gitlinks: one.gitlinks || other.gitlinks,
                ..one
            })
    }

    fn read_with(index: &[u8], racy: &RangeInclusive<u32>, oid_bytes: usize) -> Option<Self> {
        let data = index.get(..index.len().checked_sub(oid_bytes)?)?;
        let (header, mut rest) = data.split_first_chunk::<12>()?;
        let version = u32::from_be_bytes(header[4..8].try_into().ok()?);
        let count = u32::from_be_bytes(header[8..12].try_into().ok()?);
        if &header[..4] != b"DIRC" || !matches!(version, 2..=4) {
            return None;
        }
        let every = count.div_ceil(SAMPLED_FILES).max(1);
        let mut entries = Self::default();
        let mut path = Vec::new();
        for number in 0..count {
            let field =
                |at: usize| Some(u32::from_be_bytes(rest.get(at..at + 4)?.try_into().ok()?));
            let mode = field(24)?;
            let recorded = |path: &[u8]| {
                Some(Recorded {
                    path: PathBuf::from(OsStr::from_bytes(path)),
                    changed: field(0)?,
                    modified: field(8)?,
                    inode: field(20)?,
                    user: field(28)?,
                    group: field(32)?,
                    size: field(36)?,
                })
            };
            let flags_at = 40 + oid_bytes;
            let flags = u16::from_be_bytes(rest.get(flags_at..flags_at + 2)?.try_into().ok()?);
            // A file assumed unchanged, or left out of a sparse checkout.
            let mut unread = flags & 0x8000 != 0;
            let mut path_at = flags_at + 2;
            if flags & 0x4000 != 0 {
                if version < 3 {
                    return None;
                }
                let more = u16::from_be_bytes(rest.get(path_at..path_at + 2)?.try_into().ok()?);
                unread |= more & 0x4000 != 0;
                path_at += 2;
            }
            let named = rest.get(path_at..)?;
            let entry_end = if version == 4 {
                // How much of the previous path to drop, then the rest of
                // this one up to a NUL, with no padding.
                let (dropped, suffix) = varint(named)?;
                path.truncate(path.len().checked_sub(dropped)?);
                let length = suffix.iter().position(|byte| *byte == 0)?;
                path.extend_from_slice(&suffix[..length]);
                rest.len() - suffix.len() + length + 1
            } else {
                let length = named.iter().position(|byte| *byte == 0)?;
                path.clear();
                path.extend_from_slice(&named[..length]);
                // Padded with 1 to 8 NULs to a multiple of 8 bytes.
                (path_at + length + 1).next_multiple_of(8)
            };
            if path.len() > libc::PATH_MAX as usize {
                return None;
            }
            if mode & 0o170000 == 0o160000 {
                entries.gitlinks = true;
            } else if !unread {
                let modified = field(8)?;
                let size = u64::from(field(36)?);
                if racy.contains(&modified) {
                    entries.racy += size;
                } else if modified < *racy.start() {
                    entries.settled_files += 1;
                    entries.settled += size;
                    if number % every == every / 2 {
                        entries.sample.push(recorded(&path)?);
                    }
                }
            }
            rest = rest.get(entry_end..)?;
        }
        while !rest.is_empty() {
            let (extension, payload) = rest.split_first_chunk::<8>()?;
            if &extension[..4] == b"link" {
                entries.split = true;
                entries.gitlinks = true;
                return Some(entries);
            }
            let length = u32::from_be_bytes(extension[4..].try_into().ok()?) as usize;
            rest = payload.get(length..)?;
        }
        Some(entries)
    }

    /// About how many bytes of `worktree` Git reads at each status until the
    /// index is refreshed: the racy files, and as large a part of the others
    /// as looks different on disk from what the index recorded. That is the
    /// whole tree after a checkout was copied or restored.
    fn read_at_each_status(&self, worktree: &Path) -> u64 {
        let (mut replaced, mut found) = (0u64, 0u64);
        for file in &self.sample {
            if let Some(size) = file.size_if_replaced(worktree) {
                replaced += 1;
                found = found.saturating_add(size);
            }
        }
        // Recorded sizes are of every file, but `git read-tree` records none.
        let settled = (self.settled * replaced).max(self.settled_files.saturating_mul(found));
        let settled = settled / self.sample.len().max(1) as u64;
        self.racy.saturating_add(settled)
    }
}

/// What an index keeps of a file to tell whether it has changed since.
#[derive(Debug)]
struct Recorded {
    path: PathBuf,
    changed: u32,
    modified: u32,
    inode: u32,
    user: u32,
    group: u32,
    size: u32,
}

impl Recorded {
    /// The size of the file if Git must read it to tell whether it still has
    /// the recorded contents. One of another size has changed and isn't read,
    /// unless no size was recorded.
    fn size_if_replaced(&self, worktree: &Path) -> Option<u64> {
        let file = fs::symlink_metadata(worktree.join(&self.path)).ok()?;
        let same = self.changed == file.ctime() as u32
            && self.modified == file.mtime() as u32
            && self.inode == file.ino() as u32
            && self.user == file.uid()
            && self.group == file.gid();
        let replaced = !same && (self.size == 0 || self.size == file.size() as u32);
        replaced.then_some(file.size())
    }
}

/// `time` as Git keeps it in an index.
fn seconds(time: SystemTime) -> u32 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as u32)
}

/// The number at the start of `bytes` as version 4 encodes it, and what
/// follows it.
fn varint(bytes: &[u8]) -> Option<(usize, &[u8])> {
    let mut value = 0usize;
    for (at, byte) in bytes.iter().enumerate() {
        value = value
            .checked_mul(128)?
            .checked_add(usize::from(byte & 0x7f))?;
        if byte & 0x80 == 0 {
            return Some((value, &bytes[at + 1..]));
        }
        value = value.checked_add(1)?;
    }
    None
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

    fn date(file: &Path, time: SystemTime) {
        let file = fs::File::options().write(true).open(file).unwrap();
        file.set_modified(time).unwrap();
    }

    /// Dates the index like a file it records, as after a checkout: Git then
    /// reads that file at every status.
    fn date_index_like(root: &Path, name: &str) {
        let file = fs::metadata(root.join(name)).unwrap();
        date(&root.join(".git/index"), file.modified().unwrap());
    }

    fn a_minute_ago() -> SystemTime {
        SystemTime::now() - Duration::from_secs(60)
    }

    /// A commit of one file last written at `time`, with more in it than two
    /// copies of the index take.
    fn repository_written(time: SystemTime) -> tempfile::TempDir {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        git(root, &["init", "-q"]);
        fs::write(root.join("tracked"), "one\n".repeat(1024)).unwrap();
        date(&root.join("tracked"), time);
        git(root, &["add", "tracked"]);
        git(root, &["commit", "-qm", "initial"]);
        directory
    }

    fn repository() -> tempfile::TempDir {
        let directory = repository_written(SystemTime::now());
        date_index_like(directory.path(), "tracked");
        directory
    }

    #[test]
    fn a_copy_is_reused_until_the_index_changes_and_then_replaced() {
        let repository = repository();
        let cache = tempfile::tempdir().unwrap();
        let indexes = PrivateIndexes::at(cache.path()).unwrap();
        let read = || indexes.copy_to_refresh(repository.path(), false);
        assert!(read().is_none(), "an index read once is read in place");
        let first = read().unwrap();
        let real = repository.path().join(".git/index");
        assert_eq!(fs::read(first.path()).unwrap(), fs::read(&real).unwrap());
        assert_eq!(
            fs::metadata(first.path()).unwrap().modified().unwrap(),
            fs::metadata(&real).unwrap().modified().unwrap(),
            "the copy keeps the mtime Git's racy check compares against"
        );
        assert!(Arc::ptr_eq(&first, &read().unwrap()));

        fs::write(repository.path().join("staged"), "two\n".repeat(1024)).unwrap();
        git(repository.path(), &["add", "staged"]);
        date_index_like(repository.path(), "staged");
        assert!(indexes.copy(repository.path()).is_none());
        assert!(read().is_none());
        let second = read().unwrap();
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
        assert!(indexes.copy(repository.path()).is_none());
        assert!(read().is_none());
        assert!(read().unwrap().path().is_file());
    }

    #[test]
    fn an_index_written_after_its_files_is_read_in_place() {
        use crate::{process::CancellationToken, repository::RepositoryService};

        let repository = repository_written(a_minute_ago());
        let root = repository.path();
        fs::write(root.join("tracked"), "two\n".repeat(512)).unwrap();
        let cache = tempfile::tempdir().unwrap();
        let indexes = Arc::new(PrivateIndexes::at(cache.path()).unwrap());
        let service = RepositoryService::system("git").with_private_indexes(indexes.clone());
        for _ in 0..4 {
            let status = service
                .status_with_untracked(root, true, &CancellationToken::new())
                .unwrap();
            assert_eq!(status.entries.len(), 1, "{:?}", status.entries);
        }
        assert_eq!(fs::read_dir(&indexes.directory).unwrap().count(), 0);
    }

    /// As after a checkout was copied or restored from a backup.
    #[test]
    fn an_index_whose_files_were_replaced_is_copied() {
        let repository = repository_written(a_minute_ago());
        let root = repository.path();
        fs::copy(root.join("tracked"), root.join("replacement")).unwrap();
        fs::rename(root.join("replacement"), root.join("tracked")).unwrap();
        assert_copied_and_refreshed(root);
    }

    #[test]
    fn an_index_that_records_no_sizes_is_copied() {
        let repository = repository_written(a_minute_ago());
        git(repository.path(), &["read-tree", "HEAD"]);
        assert_copied_and_refreshed(repository.path());
    }

    fn assert_copied_and_refreshed(root: &Path) {
        use crate::{process::CancellationToken, repository::RepositoryService};

        let cache = tempfile::tempdir().unwrap();
        let indexes = Arc::new(PrivateIndexes::at(cache.path()).unwrap());
        assert!(indexes.copy_to_refresh(root, false).is_none());
        let copy = indexes.copy_to_refresh(root, false).unwrap();

        let copied = fs::read(copy.path()).unwrap();
        let status = RepositoryService::system("git")
            .with_private_indexes(indexes.clone())
            .status_with_untracked(root, true, &CancellationToken::new())
            .unwrap();
        assert!(status.entries.is_empty(), "{:?}", status.entries);
        assert_ne!(fs::read(copy.path()).unwrap(), copied, "Git refreshed it");
    }

    #[test]
    fn a_read_that_cannot_refresh_an_index_makes_no_copy() {
        let repository = repository();
        let root = repository.path();
        let cache = tempfile::tempdir().unwrap();
        let indexes = PrivateIndexes::at(cache.path()).unwrap();
        for _ in 0..3 {
            assert!(indexes.copy(root).is_none());
        }
        assert!(indexes.copy_to_refresh(root, false).is_none());
        let copy = indexes.copy_to_refresh(root, false).unwrap();
        assert!(Arc::ptr_eq(&copy, &indexes.copy(root).unwrap()));

        // Nor does a status that also reads nested repositories.
        let nested = repository_with_a_gitlink();
        for _ in 0..3 {
            assert!(indexes.copy_to_refresh(nested.path(), false).is_none());
        }
        let copy = indexes.copy_to_refresh(nested.path(), true).unwrap();
        assert!(copy.may_have_gitlinks());
        assert!(Arc::ptr_eq(
            &copy,
            &indexes.copy_to_refresh(nested.path(), false).unwrap()
        ));
    }

    fn repository_with_a_gitlink() -> tempfile::TempDir {
        let directory = repository();
        let root = directory.path();
        let link = format!("160000,{},nested", git(root, &["rev-parse", "HEAD"]).trim());
        git(root, &["update-index", "--add", "--cacheinfo", &link]);
        date_index_like(root, "tracked");
        directory
    }

    #[test]
    fn status_reads_refresh_only_the_copy_and_report_what_the_real_index_does() {
        use crate::{process::CancellationToken, repository::RepositoryService};

        let repository = repository();
        let root = repository.path();
        fs::write(root.join("unchanged"), "same\n".repeat(1024)).unwrap();
        git(root, &["add", "unchanged"]);
        git(root, &["commit", "-qm", "second"]);
        // As after `git worktree add`: the index is no newer than the files
        // it records, so every entry is racily clean.
        let real = root.join(".git/index");
        date_index_like(root, "unchanged");
        let checkout = fs::metadata(&real).unwrap().modified().unwrap();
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
            crate::test_fixture::write_script(path, &script).unwrap();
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
        date(&root.join(".git/index"), a_minute_ago());
        // The settings do run programs where nothing holds them back.
        git(root, &["log", "-1"]);
        assert!(ran.exists());
        fs::remove_file(&ran).unwrap();

        let cache = tempfile::tempdir().unwrap();
        let indexes = Arc::new(PrivateIndexes::at(cache.path()).unwrap());
        let service = RepositoryService::system("git").with_private_indexes(indexes.clone());
        let cancellation = CancellationToken::new();
        let before = |copy: &IndexCopy| fs::metadata(copy.path()).unwrap().modified().unwrap();
        assert!(indexes.copy_to_refresh(root, false).is_none());
        let copied = before(&indexes.copy_to_refresh(root, false).unwrap());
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
            date_index_like(root.path(), "tracked");
            status_leaves_nested_index_alone(root.path(), &index);
        }
    }

    fn status_leaves_nested_index_alone(root: &Path, index: &Path) {
        use crate::{process::CancellationToken, repository::RepositoryService};

        let checkout = fs::metadata(root.join("nested/tracked"))
            .unwrap()
            .modified()
            .unwrap();
        date(index, checkout);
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
        // A copy that a status of this repository alone would refresh.
        for _ in 0..2 {
            indexes.copy_to_refresh(root, true);
        }
        let copy = indexes.copy(root).unwrap();
        assert!(copy.may_have_gitlinks());
        for _ in 0..2 {
            let status = service
                .status_with_untracked(root, true, &cancellation)
                .unwrap();
            assert!(status.entries.is_empty(), "{:?}", status.entries);
        }
        assert_eq!(identity(index), before);
    }

    #[test]
    fn every_index_format_is_read() {
        let written = a_minute_ago();
        let read =
            |index: &Path, modified| Entries::read(&fs::read(index).unwrap(), modified).unwrap();
        for format in ["sha1", "sha256"] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            git(root, &["init", "-q", &format!("--object-format={format}")]);
            fs::create_dir(root.join("directory")).unwrap();
            // Version 4 leaves out what a path has in common with the last.
            let files = [
                ("directory/one", 1),
                ("directory/other", 20),
                ("skipped", 300),
                ("tracked", 4000),
                ("tracked too", 50000),
            ];
            for (name, size) in files {
                fs::write(root.join(name), "x".repeat(size)).unwrap();
                date(&root.join(name), written);
            }
            git(root, &["add", "."]);
            git(root, &["commit", "-qm", "initial"]);
            let index = root.join(".git/index");
            let head = git(root, &["rev-parse", "HEAD"]);
            for version in ["2", "3", "4"] {
                let format = format!("{format} v{version}");
                git(root, &["update-index", "--index-version", version]);
                git(root, &["update-index", "--no-skip-worktree", "skipped"]);
                let settled = read(&index, SystemTime::now());
                assert!(!settled.gitlinks && !settled.split, "{format}");
                assert_eq!((settled.racy, settled.settled), (0, 54321), "{format}");
                let sampled = settled.sample.iter().map(|file| file.path.as_path());
                assert!(
                    sampled.eq(files.map(|(name, _)| Path::new(name))),
                    "{format}"
                );
                assert_eq!(settled.read_at_each_status(root), 0, "{format}");

                let racy = read(&index, written);
                assert_eq!((racy.racy, racy.settled), (54321, 0), "{format}");
                assert_eq!(racy.read_at_each_status(root), 54321, "{format}");

                // Git doesn't look at a file left out of a sparse checkout.
                git(root, &["update-index", "--skip-worktree", "skipped"]);
                assert_eq!(read(&index, written).racy, 54021, "{format}");
            }
            // It reads one dated in the future whenever the index was written.
            let tomorrow = SystemTime::now() + Duration::from_secs(24 * 60 * 60);
            date(&root.join("tracked too"), tomorrow);
            git(root, &["update-index", "tracked too"]);
            let entries = read(&index, written);
            assert_eq!((entries.racy, entries.settled), (4021, 0), "{format}");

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
                let entries = read(&index, SystemTime::now());
                assert!(entries.gitlinks, "{format} v{version}");
            }
        }
        assert!(Entries::read(b"not an index", written).is_none());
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
        for _ in 0..2 {
            assert!(indexes.copy_to_refresh(directory.path(), false).is_none());
        }
    }
}
