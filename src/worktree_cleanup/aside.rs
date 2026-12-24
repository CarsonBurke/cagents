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
    collections::{BTreeSet, VecDeque},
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
const VERSION: u32 = 1;
/// Follows the record once its files may go.
const DECIDED: &[u8] = b"delete\n";
/// No record is near as long.
const RECORD_LIMIT: u64 = 1024 * 1024;

/// The removals this process could not end. The next one tries again.
static LEFT: Mutex<BTreeSet<uuid::Uuid>> = Mutex::new(BTreeSet::new());

fn leave(id: uuid::Uuid) {
    LEFT.lock().unwrap_or_else(|p| p.into_inner()).insert(id);
}

#[derive(Debug, Serialize, Deserialize)]
struct Record {
    version: u32,
    /// Where the worktree was, in bytes, as a path need not be text.
    path: Vec<u8>,
    /// The folder's inode. Its device can have another number after a restart.
    folder: u64,
    /// Git's own directory for the worktree.
    admin: Vec<u8>,
    /// Git's locks that the removal holds until it is over.
    locks: Vec<Lock>,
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
            folder: checkout.metadata()?.ino(),
            admin: admin.path().as_os_str().as_bytes().to_vec(),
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
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(directory.join(id.to_string()))?;
        let mut removal = Self {
            id,
            record,
            file,
            undecided: line.len() as u64,
            common: common.to_owned(),
            parent,
            name,
            keep: false,
        };
        if !try_lock(&removal.file)? {
            return Err(io::Error::other("its record is in use"));
        }
        removal.file.write_all(&line)?;
        removal.file.sync_all()?;
        fs_safety::sync_directory(&Root::open(&directory)?)?;
        Ok(removal)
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
        let Err(error) = self.return_folder() else {
            self.let_go();
            self.keep = false;
            return reason.to_owned();
        };
        // The next start is to put it back, not to delete it.
        if let Err(error) = self.undecide() {
            tracing::warn!(%error, "the record of a worktree removal couldn't be changed");
        }
        format!(
            "{}. Its folder couldn't be put back and is now {}: {error}",
            reason.trim_end_matches('.'),
            self.aside().display()
        )
    }

    /// Whatever has come to be at its place stays: a folder can't replace a
    /// file, nor a folder with anything in it.
    fn return_folder(&self) -> Result<(), fs_safety::ResolveError> {
        fs_safety::rename_within(&self.parent, &hidden(self.id), &self.name)
    }

    fn mark(&self) -> PathBuf {
        Path::new(OsStr::from_bytes(&self.record.admin)).join("locked")
    }

    fn reason(&self) -> String {
        format!("cagents is deleting this worktree ({})\n", self.id)
    }

    /// Locks the worktree as `git worktree lock` does. Git would otherwise
    /// take it for one whose folder is gone, and prune what puts it back.
    fn hold(&self) -> io::Result<()> {
        let mark = self.mark();
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&mark)
            .map_err(|error| match error.kind() {
                io::ErrorKind::AlreadyExists => io::Error::other("it has been locked"),
                _ => error,
            })?;
        file.write_all(self.reason().as_bytes()).inspect_err(|_| {
            let _ = fs::remove_file(&mark);
        })
    }

    /// Takes back [`Self::hold`], and no lock of anyone else.
    pub(super) fn let_go(&self) {
        let mark = self.mark();
        if fs::read(&mark).is_ok_and(|reason| reason == self.reason().as_bytes())
            && let Err(error) = fs::remove_file(&mark)
        {
            tracing::warn!(path = %mark.display(), %error, "a worktree whose removal is over stays locked");
        }
    }

    /// Decides that the files go, once everything the repository keeps of
    /// them would outlast a power loss.
    pub(super) fn decide(&mut self) -> io::Result<()> {
        sync_file_system(&self.common)?;
        self.mark_decided()
    }

    fn mark_decided(&mut self) -> io::Result<()> {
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

    /// Deletes the files of a decided removal, and then its record.
    fn delete(mut self) {
        let aside = self.aside();
        match remove_tree(&aside) {
            Ok(()) => self.keep = false,
            Err(error) => {
                leave(self.id);
                tracing::warn!(path = %aside.display(), %error, "files of a deleted worktree are left; the daemon tries again when it starts");
            }
        }
    }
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Survey(u128);

/// Reads every entry of the folder at `path`, and refuses one whose files
/// could not all be deleted.
pub(super) fn survey(path: &Path) -> Result<Survey, String> {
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
            let mut hash = Sha256::new();
            hash.update(inode.to_le_bytes());
            for number in [
                metadata.ino(),
                metadata.size(),
                u64::from(metadata.mode()),
                metadata.mtime().cast_unsigned(),
                metadata.mtime_nsec().cast_unsigned(),
                metadata.ctime().cast_unsigned(),
                metadata.ctime_nsec().cast_unsigned(),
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

/// Lets `fill` write the files of the worktree just made at `path`, which has
/// none yet, in a hidden folder that takes the worktree's place once they are
/// all there. If that fails or is cut short, no trace of the worktree is left.
///
/// # Errors
///
/// Returns why the worktree isn't there.
pub fn fill_aside(
    repository: &Path,
    path: &Path,
    fill: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    let text = |error: io::Error| error.to_string();
    let directories = crate::project_location::git_directories(path)
        .ok_or("Git's directory for the worktree can't be found")?;
    let checkout = Root::open(path).map_err(text)?;
    let admin = Root::open(&directories.private).map_err(text)?;
    let mut removal = Removal::begin(&directories.common, &checkout, &admin, &[]).map_err(text)?;
    removal.set_aside()?;
    // Until it is whole, it is a worktree on its way out.
    let filled = removal
        .mark_decided()
        .map_err(text)
        .and_then(|()| fill(&removal.aside()))
        .and_then(|()| sync_file_system(removal.parent.path()).map_err(text))
        .and_then(|()| removal.undecide().map_err(text))
        .and_then(|()| {
            removal.return_folder().map_err(|error| {
                // From here on it goes, as it would have before.
                match removal.mark_decided() {
                    Ok(()) => error.to_string(),
                    Err(undecided) => format!("{error}; {undecided}"),
                }
            })
        });
    removal.let_go();
    if let Err(error) = filled {
        // Git would delete a folder someone has made there since.
        if is_free(path)
            && let Err(left) = super::retire(
                &crate::repository::RepositoryService::system("git"),
                repository,
                path,
            )
        {
            tracing::warn!(path = %path.display(), error = %left, "Git still lists a worktree that couldn't be made");
        }
        removal.delete_in_background();
        return Err(error);
    }
    removal.keep = false;
    if let Err(error) = fs_safety::sync_directory(&removal.parent) {
        tracing::warn!(path = %path.display(), %error, "a worktree just made may not outlast a power loss");
    }
    Ok(())
}

fn is_free(path: &Path) -> bool {
    matches!(fs::symlink_metadata(path), Err(error) if error.kind() == io::ErrorKind::NotFound)
}

/// Ends the removals in the repository of `checkout` that a stopped daemon
/// left: a worktree whose files were still whole is put back, and the rest of
/// one that was being deleted goes. Costs next to nothing where there are none.
pub fn recover(checkout: &Path) {
    let Some(directories) = crate::project_location::git_directories(checkout) else {
        return;
    };
    let common = directories.common;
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
        if LEFT.lock().unwrap_or_else(|p| p.into_inner()).contains(&id) {
            continue;
        }
        if let Err(error) = resume(checkout, &common, id) {
            leave(id);
            tracing::warn!(record = %entry.path().display(), %error, "an interrupted worktree removal was left as it is");
        }
    }
}

fn resume(repository: &Path, common: &Path, id: uuid::Uuid) -> io::Result<()> {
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
        // Cut short, so nothing had been moved yet.
        return fs::remove_file(&name);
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
        removal.finish(repository, &path)
    } else {
        removal.undo(&path)
    }
}

impl Removal {
    /// Whether the folder this removal is about is at `path`.
    fn is_at(&self, path: &Path) -> io::Result<bool> {
        match fs::symlink_metadata(path) {
            Ok(metadata) => Ok(metadata.is_dir()
                && metadata.ino() == self.record.folder
                && metadata.uid() == crate::daemon::current_uid()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn release_locks(&self) {
        self.record.locks.iter().for_each(Lock::release);
    }

    fn undo(mut self, path: &Path) -> io::Result<()> {
        self.release_locks();
        if self.is_at(&self.aside())? {
            self.return_folder().map_err(io::Error::other)?;
            fs_safety::sync_directory(&self.parent)?;
            tracing::info!(path = %path.display(), "put back a worktree whose removal was interrupted");
        }
        self.let_go();
        self.keep = false;
        Ok(())
    }

    fn finish(mut self, repository: &Path, path: &Path) -> io::Result<()> {
        self.release_locks();
        self.let_go();
        // Git would delete a folder someone has made there since.
        if is_free(path) {
            let service = crate::repository::RepositoryService::system("git");
            super::retire(&service, repository, path).map_err(io::Error::other)?;
        }
        if self.is_at(&self.aside())? {
            survey(&self.aside()).map_err(io::Error::other)?;
            tracing::info!(path = %path.display(), "deleting the rest of a worktree whose removal was interrupted");
            self.delete_in_background();
        } else {
            self.keep = false;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
