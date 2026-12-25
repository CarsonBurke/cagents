//! Deleting a worktree's folder all at once.
//!
//! Deleting the files of a large worktree takes minutes, and whatever stops it
//! halfway leaves a folder that looks like a worktree someone emptied. So the
//! folder is first renamed to a hidden name beside where it was, in one step.
//! Until its files go, renaming it back undoes everything.
//!
//! A record in the repository says how far that got. While its removal runs,
//! the record is locked. One that nobody holds is from a daemon that stopped,
//! and [`recover`] then puts the worktree back or finishes deleting it.
use std::{
    collections::{BTreeMap, VecDeque},
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, Read, Seek, Write},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::{OsStrExt, OsStringExt},
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        },
    },
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    fs_safety::{self, Root},
    git_lock::GitFileLock,
};

/// Below a repository's common directory.
const RECORDS: &str = "cagents/removals";
const HIDDEN: &str = ".cagents-deleted-";
/// What Git says of a worktree that is on its way out.
const HELD: &str = "cagents is deleting this worktree";
const VERSION: u32 = 1;
/// Follows the record once its files may go.
const DECIDED: &[u8] = b"delete\n";
/// No record is near as long.
const RECORD_LIMIT: u64 = 1024 * 1024;

/// The removals that could not be ended, and when that was last tried.
static LEFT: Mutex<BTreeMap<uuid::Uuid, Instant>> = Mutex::new(BTreeMap::new());
const RETRY: Duration = Duration::from_secs(5 * 60);

fn leave(id: uuid::Uuid) {
    LEFT.lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(id, Instant::now());
}

fn waits(id: uuid::Uuid) -> bool {
    LEFT.lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&id)
        .is_some_and(|tried| tried.elapsed() < RETRY)
}

#[derive(Debug, Serialize, Deserialize)]
struct Record {
    version: u32,
    /// Where the worktree was, in bytes, as a path need not be text.
    path: Vec<u8>,
    /// Git's own directory for the worktree, and which one of that name.
    admin: Vec<u8>,
    made: Made,
    /// Git's locks that the removal holds until it is over.
    locks: Vec<Lock>,
}

/// Tells a directory from a later one at the same path, which can get the same
/// inode.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Made {
    inode: u64,
    /// `None` where the file system doesn't keep it.
    at: Option<(u64, u32)>,
}

impl Made {
    fn of(metadata: &fs::Metadata) -> Self {
        Self {
            inode: metadata.ino(),
            at: metadata
                .created()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|time| (time.as_secs(), time.subsec_nanos())),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Lock {
    path: Vec<u8>,
    inode: u64,
    /// Another lock of this name can get the same inode.
    changed: (i64, i64),
}

impl Lock {
    fn of(lock: &GitFileLock) -> io::Result<Self> {
        let metadata = lock.file.metadata()?;
        Ok(Self {
            path: lock
                .parent
                .path()
                .join(&lock.name)
                .into_os_string()
                .into_vec(),
            inode: metadata.ino(),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }

    /// Removes the lock if it is still the one the removal made.
    fn release(&self) {
        let path = Path::new(OsStr::from_bytes(&self.path));
        if path.extension() != Some(OsStr::new("lock")) {
            return;
        }
        let ours = fs::symlink_metadata(path).is_ok_and(|metadata| {
            metadata.is_file()
                && metadata.ino() == self.inode
                && (metadata.ctime(), metadata.ctime_nsec()) == self.changed
        });
        if ours && let Err(error) = fs::remove_file(path) {
            tracing::warn!(path = %path.display(), %error, "the lock of an interrupted worktree removal was kept");
        }
    }
}

/// The removal of one worktree's folder. Dropping it before
/// [`Self::set_aside`] leaves everything as it was.
pub(super) struct Removal {
    id: uuid::Uuid,
    record: Record,
    /// Open and locked for as long as the removal runs.
    file: File,
    /// Where the record without its decision ends.
    undecided: u64,
    common: PathBuf,
    parent: Root,
    name: OsString,
    keep: bool,
}

fn records(common: &Path) -> PathBuf {
    common.join(RECORDS)
}

fn hidden(id: uuid::Uuid) -> OsString {
    format!("{HIDDEN}{}", id.simple()).into()
}

fn try_lock(file: &File) -> io::Result<bool> {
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

/// The directory `path` lies in, and its name there.
fn place(path: &Path) -> io::Result<(Root, OsString)> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::other("the worktree is in no directory"));
    };
    Ok((Root::open(parent)?, name.to_owned()))
}

/// Makes everything written so far to the file system of `directory` last a
/// power loss.
fn sync_file_system(directory: &Path) -> io::Result<()> {
    let directory = File::open(directory)?;
    #[cfg(target_os = "linux")]
    // SAFETY: the descriptor is open for the whole call.
    if unsafe { libc::syncfs(directory.as_raw_fd()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    #[cfg(not(target_os = "linux"))]
    {
        // SAFETY: it takes nothing and always succeeds.
        unsafe { libc::sync() };
        directory.sync_all()?;
    }
    Ok(())
}

impl Removal {
    /// Records that `checkout` is about to be removed under `locks`.
    pub(super) fn begin(
        common: &Path,
        checkout: &Root,
        admin: &Root,
        locks: &[&GitFileLock],
    ) -> io::Result<Self> {
        let (parent, name) = place(checkout.path())?;
        let record = Record {
            version: VERSION,
            path: checkout.path().as_os_str().as_bytes().to_vec(),
            made: Made::of(&fs::symlink_metadata(admin.path())?),
            // As the folder's own marker is resolved, to compare them.
            admin: fs::canonicalize(admin.path())?.into_os_string().into_vec(),
            locks: locks
                .iter()
                .map(|lock| Lock::of(lock))
                .collect::<Result<_, _>>()?,
        };
        let mut line = serde_json::to_vec(&record)?;
        line.push(b'\n');
        let directory = records(common);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&directory)?;
        let id = uuid::Uuid::new_v4();
        // Under this name nobody takes it for the record of a stopped daemon
        // before it is locked and written.
        let unfinished = directory.join(format!("{id}.new"));
        let file = Self::write_record(&unfinished, &line)
            .and_then(|file| {
                fs::rename(&unfinished, directory.join(id.to_string()))?;
                Ok(file)
            })
            .inspect_err(|_| {
                let _ = fs::remove_file(&unfinished);
            })?;
        let removal = Self {
            id,
            record,
            file,
            undecided: line.len() as u64,
            common: common.to_owned(),
            parent,
            name,
            keep: false,
        };
        fs_safety::sync_directory(&Root::open(&directory)?)?;
        Ok(removal)
    }

    fn write_record(path: &Path, line: &[u8]) -> io::Result<File> {
        let mut file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?;
        if !try_lock(&file)? {
            return Err(io::Error::other("its record is in use"));
        }
        file.write_all(line)?;
        file.sync_all()?;
        Ok(file)
    }

    /// Where the folder is while it is set aside.
    pub(super) fn aside(&self) -> PathBuf {
        self.parent.path().join(hidden(self.id))
    }

    /// Takes the folder away from where it was.
    pub(super) fn set_aside(&mut self) -> Result<(), String> {
        let refused = |error: &dyn std::fmt::Display| {
            format!("The worktree's folder can't be taken away: {error}. Nothing was deleted.")
        };
        self.hold().map_err(|error| refused(&error))?;
        if let Err(error) = fs_safety::rename_within(&self.parent, &self.name, &hidden(self.id)) {
            self.let_go();
            return Err(refused(&error));
        }
        self.keep = true;
        Ok(())
    }

    /// Puts the folder back, after `reason` stopped the removal.
    pub(super) fn put_back(mut self, reason: &str) -> String {
        // It is let go of before Git's record goes, which may have failed.
        if self.is_known()
            && !self.holds()
            && let Err(error) = self.hold()
        {
            tracing::warn!(%error, "a worktree couldn't be locked while its folder is put back");
        }
        // Were this written after the folder is back, a power loss in between
        // could bring back the decision to delete it alone.
        let undecided = self.undecide();
        let returned = self
            .return_folder()
            .map_err(|error| error.to_string())
            .and_then(|()| {
                // The record has to outlast what it says.
                fs_safety::sync_directory(&self.parent).map_err(|error| error.to_string())
            });
        match returned {
            Ok(()) => {
                self.let_go();
                self.keep = false;
                reason.to_owned()
            }
            Err(error) => {
                if let Err(error) = undecided {
                    tracing::warn!(%error, "the record of a worktree removal couldn't be changed");
                }
                let aside = self.aside();
                let place = if aside.exists() {
                    format!(
                        "Its folder couldn't be put back and is now {}",
                        aside.display()
                    )
                } else {
                    "Its folder is back, but may not outlast a power loss".to_owned()
                };
                format!("{}. {place}: {error}", reason.trim_end_matches('.'))
            }
        }
    }

    /// Whether Git still has the very record of the worktree that this is
    /// about, and not a later one of the same name.
    fn is_known(&self) -> bool {
        fs::symlink_metadata(self.admin())
            .is_ok_and(|metadata| Made::of(&metadata) == self.record.made)
    }

    fn admin(&self) -> &Path {
        Path::new(OsStr::from_bytes(&self.record.admin))
    }

    /// Whatever has come to be at its place stays: a folder can't replace a
    /// file, nor a folder with anything in it.
    fn return_folder(&self) -> Result<(), fs_safety::ResolveError> {
        fs_safety::rename_within(&self.parent, &hidden(self.id), &self.name)
    }

    fn mark(&self) -> PathBuf {
        self.admin().join("locked")
    }

    fn reason(&self) -> String {
        format!("{HELD} ({})\n", self.id)
    }

    fn holds(&self) -> bool {
        fs::read(self.mark()).is_ok_and(|reason| reason == self.reason().as_bytes())
    }

    /// Locks the worktree as `git worktree lock` does. Git would otherwise
    /// take it for one whose folder is gone, and prune what puts it back.
    fn hold(&self) -> io::Result<()> {
        let admin = Root::open(self.admin())?;
        let unfinished = format!("cagents-{}", self.id);
        let path = admin.path().join(&unfinished);
        let held = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .and_then(|mut file| {
                file.write_all(self.reason().as_bytes())?;
                file.sync_all()
            })
            .and_then(|()| {
                fs_safety::rename_new_within(&admin, OsStr::new(&unfinished), OsStr::new("locked"))
                    .map_err(|error| {
                        if error.is_already_exists() {
                            io::Error::other("it has been locked")
                        } else {
                            io::Error::other(error)
                        }
                    })
            })
            .inspect_err(|_| {
                let _ = fs::remove_file(&path);
            });
        held?;
        fs_safety::sync_directory(&admin)
    }

    /// Takes back [`Self::hold`], and no lock of anyone else.
    pub(super) fn let_go(&self) {
        let mark = self.mark();
        if self.holds()
            && let Err(error) = fs::remove_file(&mark)
        {
            tracing::warn!(path = %mark.display(), %error, "a worktree whose removal is over stays locked");
        }
    }

    /// Decides that the files go, once everything the repository keeps of
    /// them would outlast a power loss.
    pub(super) fn decide(&mut self) -> io::Result<()> {
        sync_file_system(&self.common)?;
        // Where the folder is has to be known for as long as its files go.
        fs_safety::sync_directory(&self.parent)?;
        self.file.seek(io::SeekFrom::Start(self.undecided))?;
        self.file.write_all(DECIDED)?;
        self.file.sync_all()
    }

    fn undecide(&mut self) -> io::Result<()> {
        self.file.set_len(self.undecided)?;
        self.file.sync_all()
    }

    /// Deletes the files behind the caller's back, one worktree at a time.
    pub(super) fn delete_in_background(self) {
        static WAITING: Mutex<(VecDeque<Removal>, bool)> = Mutex::new((VecDeque::new(), false));
        let waiting = || WAITING.lock().unwrap_or_else(|p| p.into_inner());
        let mut queue = waiting();
        queue.0.push_back(self);
        if std::mem::replace(&mut queue.1, true) {
            return;
        }
        drop(queue);
        let started = std::thread::Builder::new()
            .name("worktree-files".into())
            .spawn(move || {
                yield_to_others();
                loop {
                    let mut queue = waiting();
                    let Some(removal) = queue.0.pop_front() else {
                        queue.1 = false;
                        return;
                    };
                    drop(queue);
                    removal.delete();
                }
            });
        if let Err(error) = started {
            // Their records stay, for the next start of the daemon.
            tracing::warn!(%error, "the files of deleted worktrees are kept until the daemon starts again");
            let mut queue = waiting();
            queue.0.clear();
            queue.1 = false;
        }
    }

    /// Where the files are while they go: with the repository, if they can be
    /// moved there, where neither Git nor anyone looking at the folders beside
    /// the worktree comes across them.
    fn stored(&self) -> PathBuf {
        records(&self.common).join(format!("{}.files", self.id))
    }

    /// Deletes the files of a decided removal, and then its record.
    fn delete(mut self) {
        let aside = self.aside();
        let stored = self.stored();
        if is_free(&stored)
            && let Err(error) = fs::rename(&aside, &stored)
        {
            tracing::debug!(path = %aside.display(), %error, "a deleted worktree's files go where they are");
        }
        for place in [stored, aside] {
            if is_free(&place) {
                continue;
            }
            if let Err(error) = remove_tree(&place) {
                leave(self.id);
                tracing::warn!(path = %place.display(), %error, "files of a deleted worktree are left; the daemon tries again later");
                return;
            }
        }
        self.keep = false;
    }
}

/// Whether nothing at all is at `path`.
fn is_free(path: &Path) -> bool {
    matches!(fs::symlink_metadata(path), Err(error) if error.kind() == io::ErrorKind::NotFound)
}

impl Drop for Removal {
    fn drop(&mut self) {
        // While the folder is elsewhere, only the record says so.
        if self.keep {
            return;
        }
        let path = records(&self.common).join(self.id.to_string());
        if let Err(error) = fs::remove_file(&path) {
            tracing::warn!(path = %path.display(), %error, "the record of a worktree removal was kept");
        }
    }
}

/// Lets everything else on the computer go first.
fn yield_to_others() {
    #[cfg(target_os = "linux")]
    // SAFETY: both calls take plain numbers and concern this thread alone.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
        libc::syscall(libc::SYS_ioprio_set, 1, 0, 3 << 13);
    }
}

/// Deletes the folder at `path` and all it holds. What can't go keeps nothing
/// else from going.
fn remove_tree(path: &Path) -> io::Result<()> {
    if fs::remove_dir_all(path).is_ok() {
        return Ok(());
    }
    // A folder can forbid its own user to change what is in it, as the ones
    // some package managers keep their downloads in do.
    let mut directories = vec![path.to_owned()];
    while let Some(directory) = directories.pop() {
        let Ok(metadata) = fs::symlink_metadata(&directory) else {
            continue;
        };
        if metadata.permissions().mode() & 0o700 != 0o700 {
            let _ = fs::set_permissions(
                &directory,
                fs::Permissions::from_mode(metadata.permissions().mode() | 0o700),
            );
        }
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        directories.extend(
            entries
                .flatten()
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                .map(|entry| entry.path()),
        );
    }
    let mut left = Ok(());
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let removed = if entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())
        } else {
            fs::remove_file(entry.path())
        };
        if left.is_ok() {
            left = removed;
        }
    }
    left?;
    fs::remove_dir(path)
}

/// What a folder holds, told from its entries alone. Two equal ones mean that
/// nothing in it was written, added or taken away in between: the system
/// changes an entry's change time by itself, and no program can set it back.
/// A file with other hard links goes without that time, as whoever adds or
/// removes one of those, elsewhere, changes it too.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Survey(u128);

/// Reads every entry of the folder at `path`, and refuses one whose files
/// could not all be deleted.
///
/// # Errors
///
/// Returns what stands in the way, for a person.
pub fn survey(path: &Path) -> Result<Survey, String> {
    let unreadable = |path: &Path, error: io::Error| {
        format!(
            "{} can't be read: {error}. Nothing was deleted.",
            path.display()
        )
    };
    let user = crate::daemon::current_uid();
    let root = fs::symlink_metadata(path).map_err(|error| unreadable(path, error))?;
    // Moving the folder itself changes it.
    let mut sum = 0u128;
    let mut directories = vec![(path.to_owned(), root.ino(), root.uid())];
    while let Some((directory, inode, owner)) = directories.pop() {
        let mut empty = true;
        for entry in fs::read_dir(&directory).map_err(|error| unreadable(&directory, error))? {
            let entry = entry.map_err(|error| unreadable(&directory, error))?;
            let metadata = entry
                .metadata()
                .map_err(|error| unreadable(&entry.path(), error))?;
            empty = false;
            if metadata.is_dir() {
                if metadata.dev() != root.dev() {
                    return Err(format!(
                        "{} is a disk or volume of its own. Unmount or delete it first. Nothing was deleted.",
                        entry.path().display()
                    ));
                }
                directories.push((entry.path(), metadata.ino(), metadata.uid()));
            }
            let changed = if metadata.is_file() && metadata.nlink() > 1 {
                (0, 0)
            } else {
                (metadata.ctime(), metadata.ctime_nsec())
            };
            let mut hash = Sha256::new();
            hash.update(inode.to_le_bytes());
            for number in [
                metadata.ino(),
                metadata.size(),
                u64::from(metadata.mode()),
                metadata.mtime().cast_unsigned(),
                metadata.mtime_nsec().cast_unsigned(),
                changed.0.cast_unsigned(),
                changed.1.cast_unsigned(),
            ] {
                hash.update(number.to_le_bytes());
            }
            hash.update(entry.file_name().as_bytes());
            let hash: [u8; 32] = hash.finalize().into();
            // The order in which a folder lists its entries means nothing.
            sum = sum.wrapping_add(u128::from_le_bytes(
                *hash.first_chunk().expect("a digest is longer"),
            ));
        }
        if !empty && owner != user && !may_change(&directory) {
            return Err(format!(
                "{} belongs to another user, so what is in it can't be deleted. Nothing was deleted.",
                directory.display()
            ));
        }
    }
    Ok(Survey(sum))
}

/// Whether this process may add and remove entries of `directory`.
fn may_change(directory: &Path) -> bool {
    std::ffi::CString::new(directory.as_os_str().as_bytes()).is_ok_and(|directory| {
        // SAFETY: the name is NUL-terminated and outlives the call.
        unsafe { libc::access(directory.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
    })
}

/// Ends the removals in the repository of `project` that a stopped daemon
/// left: a worktree whose files were still whole is put back, and the rest of
/// one that was being deleted goes. Costs next to nothing where there are none.
pub fn recover(project: &Path) {
    let Some(common) = crate::project_location::find_common_directory(project) else {
        return;
    };
    let Ok(entries) = fs::read_dir(records(&common)) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(|name| uuid::Uuid::try_parse(name).ok())
        else {
            continue;
        };
        if waits(id) {
            continue;
        }
        if let Err(error) = resume(&common, id) {
            leave(id);
            tracing::warn!(record = %entry.path().display(), %error, "an interrupted worktree removal was left as it is; the daemon tries again later");
        }
    }
}

fn resume(common: &Path, id: uuid::Uuid) -> io::Result<()> {
    let name = records(common).join(id.to_string());
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&name)?;
    if !try_lock(&file)? {
        return Ok(());
    }
    // Whoever held it may have finished just now.
    if !fs::symlink_metadata(&name).is_ok_and(|named| {
        file.metadata()
            .is_ok_and(|open| (open.dev(), open.ino()) == (named.dev(), named.ino()))
    }) {
        return Ok(());
    }
    let mut text = Vec::new();
    (&mut file).take(RECORD_LIMIT).read_to_end(&mut text)?;
    let Some(end) = text.iter().position(|byte| *byte == b'\n') else {
        return Err(io::Error::other("it can't be read"));
    };
    let record: Record = serde_json::from_slice(&text[..end])?;
    if record.version != VERSION {
        return Err(io::Error::other("it is from another version of cagents"));
    }
    let path = PathBuf::from(OsString::from_vec(record.path.clone()));
    let (parent, place) = place(&path)?;
    let removal = Removal {
        id,
        record,
        file,
        undecided: end as u64 + 1,
        common: common.to_owned(),
        parent,
        name: place,
        keep: true,
    };
    if &text[end + 1..] == DECIDED {
        removal.finish(&path)
    } else {
        removal.undo(&path)
    }
}

impl Removal {
    /// Whether the worktree's own folder is where it was: the one that leads
    /// to Git's directory for it.
    fn is_back(&self, path: &Path) -> bool {
        crate::project_location::git_directories(path)
            .is_some_and(|directories| directories.private == self.admin())
    }

    fn release_locks(&self) {
        self.record.locks.iter().for_each(Lock::release);
    }

    fn undo(mut self, path: &Path) -> io::Result<()> {
        if !is_free(&self.aside()) {
            self.return_folder().map_err(io::Error::other)?;
            fs_safety::sync_directory(&self.parent)?;
            tracing::info!(path = %path.display(), "put back a worktree whose removal was interrupted");
        } else if !self.is_back(path) && self.is_known() {
            // The disk it is on may not be there yet. Nothing else than this
            // record knows its name.
            return Err(io::Error::other(format!(
                "the worktree is neither at {} nor at {}",
                path.display(),
                self.aside().display()
            )));
        }
        self.release_locks();
        self.let_go();
        self.keep = false;
        Ok(())
    }

    fn finish(mut self, path: &Path) -> io::Result<()> {
        self.release_locks();
        self.let_go();
        let gone = is_free(&self.aside()) && is_free(&self.stored());
        // Git would delete a folder someone has made there since.
        if self.is_known() && is_free(path) {
            let service = crate::repository::RepositoryService::system("git");
            super::retire(&service, &self.common, path).map_err(io::Error::other)?;
        }
        if gone {
            self.keep = false;
        } else {
            tracing::info!(path = %path.display(), "deleting the rest of a worktree whose removal was interrupted");
            self.delete_in_background();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
