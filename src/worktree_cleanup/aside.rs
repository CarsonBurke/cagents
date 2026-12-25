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
//!
//! [`make_whole`] makes a worktree the same way backwards: until all of its
//! files are there, it is one on its way out. Git locks it for that very record
//! from the moment it makes it, and nothing without that lock is taken for it.
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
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
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

mod missing;

pub use missing::MissingRecord;

use super::progress::{DECIDED, HELD, MADE, RECORD_LIMIT, hidden, records};
use crate::{
    fs_safety::{self, Root},
    git_lock::GitFileLock,
    process::CancellationToken,
};

const VERSION: u32 = 1;
/// Follows the record of a worktree being made until its folder is out of
/// sight and known to hold nothing of anyone's. As long as [`DECIDED`], which
/// is written over it.
const UNCHECKED: &[u8] = b"unused\n";

/// The removals that could not be ended, and when that was last tried.
static LEFT: Mutex<BTreeMap<uuid::Uuid, Instant>> = Mutex::new(BTreeMap::new());
const RETRY: Duration = Duration::from_secs(5 * 60);
/// Ends the name under which Git's directory for a worktree is stored while it
/// is deleted, after the id of the record that says so.
const ADMIN: &str = ".admin";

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
    /// Whether the worktree is being made rather than removed.
    #[serde(default)]
    being_made: bool,
    /// Git's own directory for the worktree, and which one of that name. One
    /// being made has none yet when this is written; see [`Removal::adopt`].
    admin: Vec<u8>,
    made: Made,
    /// Git's locks that the removal holds until it is over.
    locks: Vec<Lock>,
    /// The device and the directory the worktree lies in, where the file
    /// system tells directories apart for good; see [`Removal::is_lost`].
    #[serde(default)]
    within: Option<(u64, Made)>,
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

    /// Removes the lock if it is still the one the removal made. An error
    /// means that it may still be there.
    fn release(&self) -> io::Result<()> {
        let path = Path::new(OsStr::from_bytes(&self.path));
        if path.extension() != Some(OsStr::new("lock")) {
            return Ok(());
        }
        let removed = fs::symlink_metadata(path).and_then(|metadata| {
            let ours = metadata.is_file()
                && metadata.ino() == self.inode
                && (metadata.ctime(), metadata.ctime_nsec()) == self.changed;
            if ours { fs::remove_file(path) } else { Ok(()) }
        });
        match removed {
            Err(error) if !is_absent(&error) => {
                tracing::warn!(path = %path.display(), %error, "the lock of an interrupted worktree removal was kept");
                Err(error)
            }
            _ => Ok(()),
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
    /// Whether the record ends in [`UNCHECKED`].
    unchecked: bool,
    /// Whether the record says that the files go, or may, as writing that was
    /// begun.
    decided: bool,
    common: PathBuf,
    parent: Root,
    name: OsString,
    keep: bool,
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

/// Whether `error` says that the file system has no such call. Network file
/// systems and those run by a program lack some.
fn is_unsupported(error: &io::Error) -> bool {
    // The last two are one number on Linux.
    error.raw_os_error().is_some_and(|code| {
        [libc::EINVAL, libc::ENOSYS, libc::ENOTSUP, libc::EOPNOTSUPP].contains(&code)
    })
}

/// Whether `error` leaves open what became of the call, as one that got lost on
/// its way to a server or back does.
fn is_unanswered(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(
            libc::EIO
                | libc::ETIMEDOUT
                | libc::ESTALE
                | libc::EINTR
                | libc::ENOTCONN
                | libc::ECONNABORTED
                | libc::EHOSTDOWN
        )
    )
}

/// The result of waiting until something is on the disk. A file system that
/// can't say so keeps nothing any safer for whoever insists.
fn synced(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(error) if is_unsupported(&error) => {
            tracing::debug!(%error, "a file system can't say what would outlast a power loss");
            Ok(())
        }
        result => result,
    }
}

fn sync_directory(directory: &Root) -> io::Result<()> {
    synced(fs_safety::sync_directory(directory))
}

/// Gives the file `from` in `directory` the name `to`, unless something has it.
fn take_name(directory: &Root, from: &OsStr, to: &OsStr) -> io::Result<()> {
    match fs_safety::rename_new_within(directory, from, to) {
        Ok(()) => Ok(()),
        Err(error) if error.is_already_exists() => Err(io::Error::other("it has been locked")),
        Err(error) => {
            tracing::debug!(%error, "a file is linked, as it can't be renamed without replacing");
            link_name(directory, from, to)
        }
    }
}

/// [`take_name`] where a rename can't be told to replace nothing. A link never
/// does. The file keeps its other name.
fn link_name(directory: &Root, from: &OsStr, to: &OsStr) -> io::Result<()> {
    let directory = directory.path();
    fs::hard_link(directory.join(from), directory.join(to)).map_err(|error| {
        if error.kind() == io::ErrorKind::AlreadyExists {
            io::Error::other("it has been locked")
        } else if is_unsupported(&error) || error.raw_os_error() == Some(libc::EPERM) {
            io::Error::other(
                "the file system the repository is on has no safe way to lock the worktree for Git. Use `git worktree remove` instead",
            )
        } else {
            error
        }
    })
}

/// Tells the directory `parent` from any other that is ever at its path, such
/// as the one a disk is mounted on.
fn identity(parent: &Root) -> Option<(u64, Made)> {
    let metadata = fs::symlink_metadata(parent.path()).ok()?;
    let made = Made::of(&metadata);
    made.at.is_some().then(|| (metadata.dev(), made))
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
        return synced(Err(io::Error::last_os_error()));
    }
    #[cfg(not(target_os = "linux"))]
    {
        // SAFETY: it takes nothing and always succeeds.
        unsafe { libc::sync() };
        synced(directory.sync_all())?;
    }
    Ok(())
}

/// Writes `line` to the record `name` in the repository, locked for as long as
/// the file is open.
fn publish(
    common: &Path,
    id: uuid::Uuid,
    name: &str,
    line: &[u8],
    being_made: bool,
) -> io::Result<File> {
    let directory = records(common);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)?;
    // Under this name nobody takes it for the record of a stopped daemon
    // before it is locked and written.
    let unfinished = directory.join(format!("{id}.new"));
    write_record(&unfinished, line, being_made)
        .and_then(|file| {
            fs::rename(&unfinished, directory.join(name))?;
            Ok(file)
        })
        .inspect_err(|_| {
            let _ = fs::remove_file(&unfinished);
        })
}

fn write_record(path: &Path, line: &[u8], being_made: bool) -> io::Result<File> {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    match try_lock(&file) {
        Ok(true) => {}
        Ok(false) => return Err(io::Error::other("its record is in use")),
        // Another daemon would take a running one for one cut short.
        Err(error) if is_unsupported(&error) || error.raw_os_error() == Some(libc::ENOLCK) => {
            return Err(io::Error::other(if being_made {
                "cagents can't restore worktrees safely on this file system"
            } else {
                "cagents can't delete worktrees safely on this file system, and saved nothing of this one. Before you use `git worktree remove`, put commits that are on no branch on one with `git branch NAME COMMIT`, and move ignored files that you need elsewhere, as Git deletes those too"
            }));
        }
        Err(error) => return Err(error),
    }
    file.write_all(line)?;
    synced(file.sync_all())?;
    Ok(file)
}

impl Removal {
    /// Records that `checkout` is about to be removed under `locks`.
    pub(super) fn begin(
        common: &Path,
        checkout: &Root,
        admin: &Root,
        locks: &[&GitFileLock],
    ) -> io::Result<Self> {
        let record = Record {
            version: VERSION,
            being_made: false,
            path: checkout.path().as_os_str().as_bytes().to_vec(),
            made: Made::of(&fs::symlink_metadata(admin.path())?),
            // As the folder's own marker is resolved, to compare them.
            admin: fs::canonicalize(admin.path())?.into_os_string().into_vec(),
            locks: locks
                .iter()
                .map(|lock| Lock::of(lock))
                .collect::<Result<_, _>>()?,
            within: None,
        };
        Self::write(common, checkout.path(), record, b"")
    }

    /// Records `record`, which is about the worktree at `path`. `decision` is
    /// empty or [`UNCHECKED`].
    fn write(common: &Path, path: &Path, mut record: Record, decision: &[u8]) -> io::Result<Self> {
        let (parent, name) = place(path)?;
        record.within = identity(&parent);
        let mut line = serde_json::to_vec(&record)?;
        line.push(b'\n');
        let undecided = line.len() as u64;
        line.extend_from_slice(decision);
        let id = uuid::Uuid::new_v4();
        let file = publish(common, id, &id.to_string(), &line, record.being_made)?;
        let removal = Self {
            id,
            record,
            file,
            undecided,
            unchecked: decision == UNCHECKED,
            decided: false,
            common: common.to_owned(),
            parent,
            name,
            keep: false,
        };
        sync_directory(&Root::open(&records(common))?)?;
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
        if let Err(error) = self.hold() {
            self.keep = self.let_go().is_err();
            return Err(refused(&error));
        }
        // From here on, only the record and the lock may lead to the folder.
        self.keep = true;
        let Err((error, whereabouts)) = self.hide() else {
            return Ok(());
        };
        if whereabouts == Whereabouts::Kept {
            self.keep = self.let_go().is_err();
            return Err(refused(&error));
        }
        // By then, nobody answers from memory any more.
        leave(self.id);
        Err(format!(
            "It isn't certain whether the worktree's folder was taken away: {error}. If it isn't {}, it is {}. cagents looks again in a few minutes and puts it back. None of its files were deleted.",
            self.place().display(),
            self.aside().display()
        ))
    }

    /// Where the folder belongs.
    fn place(&self) -> PathBuf {
        self.parent.path().join(&self.name)
    }

    /// Gives the folder its hidden name. An error comes with where it is then.
    fn hide(&self) -> Result<(), (io::Error, Whereabouts)> {
        let place = self.place();
        let folder = |metadata: &fs::Metadata| (metadata.dev(), Made::of(metadata));
        let before = look(&place).ok().flatten().as_ref().map(folder);
        // Nothing can be replaced: the name is this record's own and free.
        // Some network file systems refuse a rename that is told not to.
        let Err(error) =
            fs_safety::rename_within_or_errno(&self.parent, &self.name, &hidden(self.id))
        else {
            return Ok(());
        };
        // Over a network, the answer alone can get lost.
        let at_place = match look(&place) {
            Ok(Some(now)) => before.map(|before| before == folder(&now)),
            Ok(None) => Some(false),
            Err(_) => None,
        };
        let at_hidden = look(&self.aside()).ok().map(|there| there.is_some());
        match whereabouts(at_place, at_hidden) {
            Whereabouts::Moved => Ok(()),
            // The looks may show what this computer remembers from before.
            Whereabouts::Kept if is_unanswered(&error) => Err((error, Whereabouts::Unknown)),
            whereabouts => Err((error, whereabouts)),
        }
    }

    /// Puts the folder back, after `reason` stopped the removal.
    pub(super) fn put_back(mut self, reason: &str) -> String {
        // Someone may have unlocked it.
        if matches!(self.is_known(), Ok(true))
            && !matches!(self.holds(), Ok(true))
            && let Err(error) = self.hold()
        {
            tracing::warn!(%error, "a worktree couldn't be locked while its folder is put back");
        }
        // Were this written after the folder is back, a power loss in between
        // could bring back the decision to delete it alone.
        let undecided = match self.undecide() {
            // Such a record never lets files go, so it may stay as it is.
            Err(error) if !self.decided => {
                tracing::debug!(%error, "the record of a worktree being made was left as it is");
                Ok(())
            }
            undecided => undecided,
        };
        let (place, error) = match self.return_folder() {
            // The record has to outlast what it says.
            Ok(()) => match sync_directory(&self.parent) {
                Ok(()) => {
                    self.keep = self.let_go().is_err() && undecided.is_ok();
                    return reason.to_owned();
                }
                Err(error) => (
                    "Its folder is back, but may not outlast a power loss".to_owned(),
                    error.to_string(),
                ),
            },
            Err(error) => {
                let aside = self.aside();
                let place = if matches!(look(&aside), Ok(Some(_))) {
                    format!(
                        "Its folder couldn't be put back and is now {}",
                        aside.display()
                    )
                } else {
                    format!(
                        "It isn't certain whether its folder was put back. If it isn't {}, it is {}",
                        self.place().display(),
                        aside.display()
                    )
                };
                (place, error.to_string())
            }
        };
        if let Err(error) = undecided {
            // It still says that the files go. Without it, they stay.
            tracing::warn!(%error, "the record of a worktree removal couldn't be changed");
            self.keep = false;
        }
        format!("{}. {place}: {error}", reason.trim_end_matches('.'))
    }

    /// Whether Git still has the very record of the worktree that this is
    /// about, and not a later one of the same name.
    fn is_known(&self) -> io::Result<bool> {
        match fs::symlink_metadata(self.admin()) {
            Ok(metadata) => Ok(Made::of(&metadata) == self.record.made),
            Err(error) if is_absent(&error) => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn admin(&self) -> &Path {
        Path::new(OsStr::from_bytes(&self.record.admin))
    }

    /// Whatever has come to be at its place stays: a folder can't replace a
    /// file, nor a folder with anything in it.
    fn return_folder(&self) -> Result<(), fs_safety::ResolveError> {
        fs_safety::rename_within(&self.parent, &hidden(self.id), &self.name).or_else(|error| {
            // As in [`Self::hide`].
            if is_free(&self.aside()) && matches!(self.is_back(&self.place()), Ok(true)) {
                Ok(())
            } else {
                Err(error)
            }
        })
    }

    /// Whether the folder is gone for good, rather than on a disk that is
    /// away: it isn't in the very directory it was in.
    fn is_lost(&self) -> bool {
        let there = || self.record.within.is_some() && identity(&self.parent) == self.record.within;
        // A disk can come or go between two looks.
        there() && is_free(&self.aside()) && is_free(&self.stored()) && there()
    }

    fn mark(&self) -> PathBuf {
        self.admin().join("locked")
    }

    fn reason(&self) -> String {
        lock_reason(if self.record.being_made { MADE } else { HELD }, self.id)
    }

    fn holds(&self) -> io::Result<bool> {
        self.is_mark(&self.mark())
    }

    /// Whether the lock at `path` is the one of this very record.
    fn is_mark(&self, path: &Path) -> io::Result<bool> {
        match fs::read(path) {
            Ok(reason) => Ok(reason == self.reason().as_bytes()),
            Err(error) if is_absent(&error) || error.kind() == io::ErrorKind::IsADirectory => {
                Ok(false)
            }
            Err(error) => Err(error),
        }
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
                synced(file.sync_all())
            })
            .and_then(|()| take_name(&admin, OsStr::new(&unfinished), OsStr::new("locked")));
        // A rename has taken this name away already.
        let _ = fs::remove_file(&path);
        // The answer can get lost over a network, but not whose lock it is.
        let holds = self.holds();
        if !matches!(holds, Ok(true)) {
            held?;
            return Err(holds
                .err()
                .unwrap_or_else(|| io::Error::other("it has been locked")));
        }
        sync_directory(&admin)
    }

    /// Takes back [`Self::hold`], and no lock of anyone else. While that
    /// fails the record has to stay, as nothing else will ever try again.
    fn let_go(&self) -> io::Result<()> {
        let mark = self.mark();
        let removed = self.holds().and_then(|holds| {
            if holds {
                fs::remove_file(&mark)
            } else {
                Ok(())
            }
        });
        match removed {
            Err(error) if !is_absent(&error) => {
                tracing::warn!(path = %mark.display(), %error, "a worktree whose removal is over stays locked");
                Err(error)
            }
            _ => Ok(()),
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
        sync_directory(&self.parent)?;
        self.decided = true;
        self.file.seek(io::SeekFrom::Start(self.undecided))?;
        self.file.write_all(DECIDED)?;
        synced(self.file.sync_all())?;
        self.unchecked = false;
        Ok(())
    }

    fn undecide(&mut self) -> io::Result<()> {
        if !self.decided && !self.unchecked {
            return Ok(());
        }
        self.file.set_len(self.undecided)?;
        synced(self.file.sync_all())?;
        self.decided = false;
        self.unchecked = false;
        Ok(())
    }

    /// Takes Git's record of the worktree away, once its files may go. The
    /// lock of this removal keeps Git from making another worktree there or
    /// changing this one until then. Returns whether the files can go now, or
    /// only once [`recover`] has found out where Git's record is.
    ///
    /// # Errors
    ///
    /// Returns why Git still has it.
    pub(super) fn retire(&self) -> io::Result<bool> {
        if self.is_known()? {
            if !self.holds()? {
                return Err(io::Error::other("it has been unlocked"));
            }
            let place = self.place();
            if !is_free(&place) && self.is_back(&place)? {
                return Err(io::Error::other("its folder is back"));
            }
        }
        match self.store_admin() {
            Ok(()) => Ok(true),
            Err((error, Whereabouts::Unknown)) => {
                leave(self.id);
                tracing::warn!(path = %self.place().display(), %error, "it isn't certain whether Git still has its record of a deleted worktree; the daemon looks again later");
                Ok(false)
            }
            Err((error, _)) => Err(error),
        }
    }

    /// Moves Git's own directory for the worktree to where it is deleted, in
    /// one step and with its lock. `git worktree remove` goes by path, so it
    /// could take a worktree that was made there in between. Whatever else it
    /// would delete is in that directory, such as the repositories of
    /// submodules. An error comes with where the directory is then.
    fn store_admin(&self) -> Result<(), (io::Error, Whereabouts)> {
        let (admin, stored) = (self.admin(), self.stored_admin());
        let known = self
            .is_known()
            .map_err(|error| (error, Whereabouts::Kept))?;
        if !known {
            // Something else removed it.
            return Ok(());
        }
        if let Err((error, whereabouts)) = missing::carry(admin, &stored) {
            if !is_unanswered(&error) && is_free(admin) && is_free(&stored) {
                return Ok(());
            }
            return Err((error, whereabouts));
        }
        match look(&stored) {
            Ok(Some(found)) if Made::of(&found) == self.record.made => {}
            // The name went to another worktree since it was looked at.
            Ok(Some(_)) => {
                return missing::carry_back(&stored, admin).map_err(|(error, _)| {
                    let error = format!(
                        "Git's record of a later worktree is in {} and couldn't be put back to {}: {error}",
                        stored.display(),
                        admin.display()
                    );
                    (io::Error::other(error), Whereabouts::Kept)
                });
            }
            Ok(None) => {
                let error = io::Error::other("Git's record can't be found again");
                return Err((error, Whereabouts::Unknown));
            }
            Err(error) => return Err((error, Whereabouts::Unknown)),
        }
        if let Err(error) =
            Root::open(&records(&self.common)).and_then(|directory| sync_directory(&directory))
        {
            // The record of the removal says how to go on in either case.
            tracing::debug!(%error, "Git's record of a deleted worktree may be back after a power loss");
        }
        Ok(())
    }

    /// Whether what is stored as Git's directory is that of this worktree. One
    /// being made is only known by its lock, which its record doesn't name.
    fn is_own_admin(&self) -> bool {
        self.record.being_made
            || matches!(look(&self.stored_admin()), Ok(Some(found)) if Made::of(&found) == self.record.made)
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

    /// Where Git's directory for a worktree that goes, or isn't to be made
    /// after all, is moved in one step, so that its lock is there for as long
    /// as it is.
    fn stored_admin(&self) -> PathBuf {
        records(&self.common).join(format!("{}{ADMIN}", self.id))
    }

    /// Whether there is nothing left to delete.
    fn is_gone(&self) -> bool {
        [self.aside(), self.stored(), self.stored_admin()]
            .iter()
            .all(|place| is_free(place))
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
        for place in [stored, aside, self.stored_admin()] {
            if is_free(&place) {
                continue;
            }
            let removed = if place == self.stored_admin() && !self.is_own_admin() {
                Err(io::Error::other("it is Git's record of another worktree"))
            } else {
                remove_tree(&place)
            };
            if let Err(error) = removed {
                leave(self.id);
                tracing::warn!(path = %place.display(), %error, "files of a deleted worktree are left; the daemon tries again later");
                return;
            }
        }
        self.keep = false;
    }
}

/// What the lock on a worktree says while the record `id` is about it.
fn lock_reason(doing: &str, id: uuid::Uuid) -> String {
    format!("{doing} ({id})\n")
}

/// What is at `path`, if anything. An error leaves that open.
fn look(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Whether nothing at all is at `path`, for certain.
fn is_free(path: &Path) -> bool {
    matches!(look(path), Ok(None))
}

/// Whether `error` says that a file isn't there, rather than leaving it open.
fn is_absent(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    )
}

/// Where a folder is after a rename that was answered with an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Whereabouts {
    Kept,
    Moved,
    Unknown,
}

/// Tells that from whether the very folder is seen where it was, and whether
/// anything is at its hidden name. `None` is for what couldn't be looked at.
fn whereabouts(at_place: Option<bool>, at_hidden: Option<bool>) -> Whereabouts {
    match (at_place, at_hidden) {
        (Some(true), Some(false)) => Whereabouts::Kept,
        (Some(false), Some(true)) => Whereabouts::Moved,
        _ => Whereabouts::Unknown,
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
/// A file with hard links outside the folder goes without that time, as whoever
/// adds or removes one of those changes it too.
#[derive(Debug, Clone, Copy)]
pub struct Survey {
    sum: u128,
    /// In seconds and nanoseconds, as the system gives it.
    newest: (i64, i64),
}

impl PartialEq for Survey {
    fn eq(&self, other: &Self) -> bool {
        self.sum == other.sum
    }
}

impl Eq for Survey {}

impl Survey {
    /// When anything in the folder last changed, by the same times.
    pub fn newest(&self) -> SystemTime {
        let (seconds, nanoseconds) = self.newest;
        match (u64::try_from(seconds), u32::try_from(nanoseconds)) {
            (Ok(seconds), Ok(nanoseconds)) => UNIX_EPOCH + Duration::new(seconds, nanoseconds),
            // Before 1970.
            _ => UNIX_EPOCH,
        }
    }
}

/// Reads every entry of the folder at `path`, and refuses one whose files
/// could not all be deleted.
///
/// # Errors
///
/// Returns what stands in the way, for a person.
pub fn survey(path: &Path) -> Result<Survey, String> {
    survey_unless(path, SystemTime::now(), &CancellationToken::new())
}

/// [`survey`], given up once `cancellation` says so: a large folder takes a
/// while. A modification time after `now` is one that a program made up, so it
/// doesn't count as the newest if the change time can tell.
///
/// # Errors
///
/// As [`survey`], and when it was given up.
pub fn survey_unless(
    path: &Path,
    now: SystemTime,
    cancellation: &CancellationToken,
) -> Result<Survey, String> {
    let unreadable = |path: &Path, error: io::Error| {
        format!(
            "{} can't be read: {error}. Nothing was deleted.",
            path.display()
        )
    };
    let user = crate::daemon::current_uid();
    let root = fs::symlink_metadata(path).map_err(|error| unreadable(path, error))?;
    // Moving the folder itself changes its change time, so that one is left
    // out, and the folder is no part of the sum.
    let mut newest = (root.mtime(), root.mtime_nsec());
    let now = now.duration_since(UNIX_EPOCH).map_or((0, 0), |now| {
        (now.as_secs().cast_signed(), now.subsec_nanos().into())
    });
    let latest = |modified: (i64, i64), changed: (i64, i64)| {
        if modified > now && changed != (0, 0) {
            changed
        } else {
            modified.max(changed)
        }
    };
    // Each file with several links: how many of them are in here and in all,
    // and its times.
    let mut linked = HashMap::new();
    let mut sum = 0u128;
    let mut directories = vec![(path.to_owned(), root.ino(), root.uid())];
    while let Some((directory, inode, owner)) = directories.pop() {
        if cancellation.is_cancelled() {
            return Err("Reading the worktree was stopped. Nothing was deleted.".into());
        }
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
            let modified = (metadata.mtime(), metadata.mtime_nsec());
            let mut changed = (metadata.ctime(), metadata.ctime_nsec());
            if metadata.is_file() && metadata.nlink() > 1 {
                linked
                    .entry((metadata.dev(), metadata.ino()))
                    .or_insert((0, metadata.nlink(), modified, changed))
                    .0 += 1;
                changed = (0, 0);
            } else {
                newest = newest.max(latest(modified, changed));
            }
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
    for ((_, inode), (seen, links, modified, changed)) in linked {
        let changed = if seen == links { changed } else { (0, 0) };
        newest = newest.max(latest(modified, changed));
        let mut hash = Sha256::new();
        for number in [inode, changed.0.cast_unsigned(), changed.1.cast_unsigned()] {
            hash.update(number.to_le_bytes());
        }
        let hash: [u8; 32] = hash.finalize().into();
        sum = sum.wrapping_add(u128::from_le_bytes(
            *hash.first_chunk().expect("a digest is longer"),
        ));
    }
    Ok(Survey { sum, newest })
}

/// Whether this process may add and remove entries of `directory`.
fn may_change(directory: &Path) -> bool {
    std::ffi::CString::new(directory.as_os_str().as_bytes()).is_ok_and(|directory| {
        // SAFETY: the name is NUL-terminated and outlives the call.
        unsafe { libc::access(directory.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
    })
}

/// Whether nothing has been put into the worktree at `path` since Git made it
/// without its files.
fn is_empty_worktree(path: &Path) -> io::Result<bool> {
    for entry in fs::read_dir(path)? {
        if entry?.file_name() != ".git" {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Makes a worktree at `path`, where nothing is, that is there with all of its
/// files or not at all, whatever happens meanwhile. `make` has Git make it
/// without files and locked for the reason it is given, and `fill` writes them
/// in the folder it is given. That one takes its place once they are all there.
///
/// # Errors
///
/// Returns why the worktree isn't there.
pub fn make_whole(
    project: &Path,
    path: &Path,
    make: impl FnOnce(&str) -> Result<(), String>,
    fill: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<(), String> {
    let text = |error: io::Error| error.to_string();
    let common = crate::project_location::common_directory(project)
        .ok_or("The project's repository can't be found")?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(text)?;
    }
    let record = Record {
        version: VERSION,
        being_made: true,
        path: path.as_os_str().as_bytes().to_vec(),
        admin: Vec::new(),
        made: Made { inode: 0, at: None },
        locks: Vec::new(),
        within: None,
    };
    // Until it is whole, it is a worktree on its way out.
    let mut removal = Removal::write(&common, path, record, UNCHECKED).map_err(text)?;
    // Were a lock unreadable only once there is something to find, every try
    // would leave some behind.
    removal.adopt().map_err(text)?;
    removal.keep = true;
    let taken = make(removal.reason().trim_end())
        .and_then(|()| removal.adopt().map_err(text))
        .and_then(|()| removal.take_unused(path).map_err(text))
        .and_then(|()| {
            if is_free(&removal.aside()) {
                return Err(format!(
                    "The worktree Git made at {} can't be found again",
                    path.display()
                ));
            }
            Ok(())
        });
    if let Err(error) = taken {
        return Err(removal.give_up(path, error));
    }
    let whole = fill(&removal.aside())
        // Its index is with the repository, which can be on another disk.
        .and_then(|()| sync_file_system(&removal.common).map_err(text))
        .and_then(|()| sync_file_system(removal.parent.path()).map_err(text))
        .and_then(|()| removal.undecide().map_err(text))
        .and_then(|()| removal.return_folder().map_err(|error| error.to_string()));
    if let Err(error) = whole {
        return Err(removal.give_up(path, error));
    }
    if let Err(error) = sync_directory(&removal.parent) {
        tracing::warn!(path = %path.display(), %error, "a worktree just made may not outlast a power loss");
    }
    removal.keep = removal.let_go().is_err();
    Ok(())
}

/// Ends the removals in the repository of `project` that a stopped daemon
/// left: a worktree whose files were still whole is put back, and the rest of
/// one that was being deleted goes. Costs next to nothing where there are none.
///
/// One that couldn't be ended is only tried again after a while.
pub fn recover(project: &Path) {
    recover_those(project, |id| !waits(id));
}

/// [`recover`], also trying again what couldn't be ended just now, for someone
/// who waits for it.
pub fn recover_now(project: &Path) {
    recover_those(project, |_| true);
}

fn recover_those(project: &Path, due: impl Fn(uuid::Uuid) -> bool) {
    let Some(common) = crate::project_location::common_directory(project) else {
        return;
    };
    let Ok(entries) = fs::read_dir(records(&common)) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let (name, end): (_, fn(&Path, uuid::Uuid) -> io::Result<()>) =
            if let Some(name) = name.strip_suffix(missing::NOTE) {
                (name, missing::resume)
            } else if let Some(name) = name.strip_suffix(ADMIN) {
                (name, clear_unrecorded)
            } else {
                (name, resume)
            };
        let Ok(id) = uuid::Uuid::try_parse(name) else {
            continue;
        };
        if !due(id) {
            continue;
        }
        if let Err(error) = end(&common, id) {
            leave(id);
            tracing::warn!(record = %entry.path().display(), %error, "an interrupted worktree removal was left as it is; the daemon tries again later");
        }
    }
}

/// Opens the record at `name` and reads it, unless whoever wrote it still holds
/// it or has just finished.
fn open_left(name: &Path) -> io::Result<Option<(File, Vec<u8>)>> {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(name)?;
    if !try_lock(&file)? {
        return Ok(None);
    }
    // Whoever held it may have finished just now.
    if !fs::symlink_metadata(name).is_ok_and(|named| {
        file.metadata()
            .is_ok_and(|open| (open.dev(), open.ino()) == (named.dev(), named.ino()))
    }) {
        return Ok(None);
    }
    let mut text = Vec::new();
    (&mut file).take(RECORD_LIMIT).read_to_end(&mut text)?;
    Ok(Some((file, text)))
}

/// The first line of a record, and what was decided after it.
fn split(text: &[u8]) -> io::Result<(&[u8], &[u8])> {
    let end = text.iter().position(|byte| *byte == b'\n');
    let end = end.ok_or_else(|| io::Error::other("it can't be read"))?;
    Ok((&text[..end], &text[end + 1..]))
}

fn ensure_version(version: u32) -> io::Result<()> {
    if version == VERSION {
        Ok(())
    } else {
        Err(io::Error::other("it is from another version of cagents"))
    }
}

fn resume(common: &Path, id: uuid::Uuid) -> io::Result<()> {
    let name = records(common).join(id.to_string());
    let Some((file, text)) = open_left(&name)? else {
        return Ok(());
    };
    let (line, decision) = split(&text)?;
    let record: Record = serde_json::from_slice(line)?;
    ensure_version(record.version)?;
    let path = PathBuf::from(OsString::from_vec(record.path.clone()));
    let (parent, place) = place(&path)?;
    let removal = Removal {
        id,
        record,
        file,
        undecided: line.len() as u64 + 1,
        unchecked: decision == UNCHECKED,
        decided: !decision.is_empty() && decision != UNCHECKED,
        common: common.to_owned(),
        parent,
        name: place,
        keep: true,
    };
    if removal.unchecked || decision == DECIDED {
        removal.finish(&path)
    } else {
        removal.undo(&path)
    }
}

/// Deletes Git's directory for a worktree that was to go, if the record `id`
/// is gone. A daemon that doesn't know of the directory ends the record alone.
///
/// The lock of that very record in it says whose it is: it is only moved there
/// once the files go. Without that lock it could be a later worktree's, or one
/// to put back, and stays.
fn clear_unrecorded(common: &Path, id: uuid::Uuid) -> io::Result<()> {
    let records = records(common);
    // Such a record only goes after the directory, so this has to come first.
    if ![id.to_string(), format!("{id}{}", missing::NOTE)]
        .iter()
        .all(|record| is_free(&records.join(record)))
    {
        return Ok(());
    }
    let stored = records.join(format!("{id}{ADMIN}"));
    if !look(&stored)?.is_some_and(|found| found.is_dir()) {
        return Ok(());
    }
    let lock = match fs::read(stored.join("locked")) {
        Err(error) if is_absent(&error) => return Ok(()),
        lock => lock?,
    };
    if ![HELD, MADE]
        .iter()
        .any(|doing| lock == lock_reason(doing, id).as_bytes())
    {
        return Ok(());
    }
    // The lock goes last, as a remainder without it would stay for good.
    for entry in fs::read_dir(&stored)? {
        let entry = entry?;
        if entry.file_name() == "locked" {
            continue;
        }
        if entry.file_type()?.is_dir() {
            remove_tree(&entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    remove_tree(&stored)?;
    tracing::info!(path = %stored.display(), "deleted what Git kept of a worktree whose removal an older daemon ended");
    Ok(())
}

impl Removal {
    /// Whether the worktree's own folder is where it was: the one that leads
    /// to Git's directory for it.
    fn is_back(&self, path: &Path) -> io::Result<bool> {
        if let Some(directories) = crate::project_location::git_directories(path) {
            return Ok(directories.private == self.admin());
        }
        // Nothing leads anywhere, or that couldn't be read.
        let marker = path.join(".git");
        let led = fs::metadata(&marker).and_then(|metadata| {
            if !metadata.is_file() {
                return Ok(false);
            }
            let text = fs::read(&marker)?;
            let Some(led) = text.strip_prefix(b"gitdir: ") else {
                return Ok(false);
            };
            let led = OsStr::from_bytes(led.trim_ascii_end());
            Ok(fs::canonicalize(path.join(led))? == self.admin())
        });
        match led {
            Err(error) if is_absent(&error) => Ok(false),
            led => led,
        }
    }

    /// Learns which directory of Git's belongs to the worktree being made, now
    /// that there may be one: the one locked for this record, as Git does
    /// before it writes anything else there. A path or a folder can lead to
    /// that of a later worktree, which is someone else's.
    fn adopt(&mut self) -> io::Result<()> {
        let entries = match fs::read_dir(self.common.join("worktrees")) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            entries => entries?,
        };
        let mut unread = Ok(());
        for entry in entries {
            let admin = entry?.path();
            let mark = admin.join("locked");
            let ours = self.is_mark(&mark).unwrap_or_else(|error| {
                unread = Err(io::Error::new(
                    error.kind(),
                    format!("{} can't be read: {error}", mark.display()),
                ));
                false
            });
            if ours {
                // As a folder's own marker is resolved, to compare them.
                let admin = fs::canonicalize(admin)?;
                // Git doesn't make it last a power loss, after which nothing
                // else would tell whose this is.
                synced(File::open(&mark)?.sync_all())?;
                sync_directory(&Root::open(&admin)?)?;
                if let Some(worktrees) = admin.parent() {
                    sync_directory(&Root::open(worktrees)?)?;
                }
                self.record.made = Made::of(&fs::symlink_metadata(&admin)?);
                self.record.admin = admin.into_os_string().into_vec();
                return Ok(());
            }
        }
        // It may be the one that couldn't be read.
        unread
    }

    /// Takes the folder Git just made at `path`, if it did, out of sight, and
    /// makes sure that nobody has put anything into it. Until that is known,
    /// the record doesn't let its files go.
    fn take_unused(&mut self, path: &Path) -> io::Result<()> {
        if is_free(&self.aside()) {
            if !is_free(&self.stored()) || !self.is_known()? || !self.is_back(path)? {
                return Ok(());
            }
            self.hide().map_err(|(error, _)| error)?;
        }
        // Nobody can reach it by its path any more, so this stays true.
        if !is_empty_worktree(&self.aside())? {
            return Err(io::Error::other(format!(
                "Something wrote in {} before it was filled",
                path.display()
            )));
        }
        self.mark_decided()
    }

    /// Takes back a worktree that couldn't be made because of `error`, and
    /// returns what to say.
    fn give_up(mut self, path: &Path, error: String) -> String {
        // The record may say that the folder is whole. Some of its files must
        // not go before it says otherwise.
        if !self.unchecked
            && let Err(undecided) = self.mark_decided()
        {
            leave(self.id);
            return format!(
                "{error}. What was made is left in {}: {undecided}",
                self.aside().display()
            );
        }
        let id = self.id;
        match self.withdraw(path) {
            Ok(None) => error,
            // It says the same, and where the folder is if that isn't back.
            Ok(Some(told)) if told.starts_with(error.trim_end_matches('.')) => told,
            Ok(Some(told)) => format!("{}. {told}", error.trim_end_matches('.')),
            Err(left) => {
                leave(id);
                tracing::warn!(path = %path.display(), error = %left, "a worktree that couldn't be made was left; the daemon tries again later");
                format!(
                    "{}. What was made of it couldn't be removed yet: {left}",
                    error.trim_end_matches('.')
                )
            }
        }
    }

    /// Tries every lock, whatever becomes of the others.
    fn release_locks(&self) -> io::Result<()> {
        let mut all = Ok(());
        for lock in &self.record.locks {
            all = all.and(lock.release());
        }
        all
    }

    fn undo(mut self, path: &Path) -> io::Result<()> {
        if self.record.being_made {
            self.adopt()?;
        }
        // Whoever took them is gone, whatever has become of the folder.
        let released = self.release_locks();
        if !is_free(&self.aside()) {
            self.return_folder().map_err(io::Error::other)?;
            sync_directory(&self.parent)?;
            tracing::info!(path = %path.display(), "put back a worktree whose removal was interrupted");
        } else if !self.is_back(path)? && (self.is_known()? || self.holds()?) {
            if !self.is_lost() {
                // The disk it is on may not be there yet. Nothing else than
                // this record knows its name.
                return Err(io::Error::other(format!(
                    "the worktree is neither at {} nor at {}",
                    path.display(),
                    self.aside().display()
                )));
            }
            // What Git keeps of it is left to the person.
            self.tell_lost(path);
        }
        released?;
        self.let_go()?;
        self.keep = false;
        Ok(())
    }

    fn tell_lost(&self, path: &Path) {
        tracing::info!(path = %path.display(), folder = %self.aside().display(), "stopped waiting for a worktree's folder, which someone deleted or moved while it was set aside");
    }

    fn finish(mut self, path: &Path) -> io::Result<()> {
        if self.record.being_made {
            return self.withdraw(path).map(drop);
        }
        self.keep = true;
        self.release_locks()?;
        if self.is_known()? {
            if self.is_gone() && !self.is_lost() {
                self.let_go()?;
                // Files only go once Git's record has, so they are on a disk
                // that isn't there yet.
                return Err(io::Error::other(format!(
                    "the files of the worktree at {} can't be found",
                    path.display()
                )));
            }
            // Git doesn't remove its record of a worktree while something else
            // is in its place, and would hold on to the branch. A later
            // worktree's record can have the same inode, and an older daemon
            // took the lock away before Git's record went.
            if crate::workspace_model::names_checkout(self.admin(), path)
                && (is_free(path) || !self.is_back(path)?)
            {
                // Someone unlocked it and has locked it for a reason of their
                // own since.
                if !is_free(&self.mark()) && !self.holds()? {
                    return Err(io::Error::other(format!(
                        "the worktree at {} has been locked",
                        path.display()
                    )));
                }
                self.store_admin().map_err(|(error, _)| error)?;
            }
        }
        // Whatever stays isn't on its way out any more.
        self.let_go()?;
        self.delete_rest(path);
        Ok(())
    }

    /// Takes back a worktree that was being made and isn't whole. Returns what
    /// to say about one that someone uses as it is.
    fn withdraw(mut self, path: &Path) -> io::Result<Option<String>> {
        self.keep = true;
        if !self.is_known()? {
            self.adopt()?;
        }
        if self.unchecked
            && let Err(error) = self.take_unused(path)
        {
            // One that can't be looked at isn't known to hold anything.
            if is_free(&self.aside()) || is_empty_worktree(&self.aside()).is_err() {
                return Err(error);
            }
            let told = self.put_back(&error.to_string());
            tracing::info!(path = %path.display(), %told, "left a worktree that wasn't filled");
            return Ok(Some(told));
        }
        if self.is_known()? {
            if self.is_back(path)? {
                // Someone copied the folder there, and uses that.
                self.let_go()?;
            } else {
                let nowhere = is_free(&self.aside()) && is_free(&self.stored());
                // Git writes this once it has made the folder, which stays
                // where it was until it is checked.
                let missing = nowhere
                    && (!self.unchecked || is_free(path) && !is_free(&self.admin().join("gitdir")));
                if missing {
                    if !self.is_lost() {
                        // The disk it is on may not be there yet.
                        return Err(io::Error::other(format!(
                            "the folder made for the worktree at {} can't be found",
                            path.display()
                        )));
                    }
                    // Whoever moved it away may need what Git keeps of it.
                    self.tell_lost(path);
                    self.let_go()?;
                } else {
                    // Git may have stopped before it could remove this itself.
                    fs::rename(self.admin(), self.stored_admin())?;
                    sync_directory(&Root::open(&records(&self.common))?)?;
                    if nowhere {
                        // It also makes the folder before it writes anything
                        // there. This only ever removes an empty one.
                        let _ = fs::remove_dir(path);
                    }
                }
            }
        }
        self.delete_rest(path);
        Ok(None)
    }

    fn delete_rest(mut self, path: &Path) {
        if self.is_gone() {
            self.keep = false;
        } else {
            tracing::info!(path = %path.display(), "deleting the rest of a worktree whose removal was interrupted");
            self.delete_in_background();
        }
    }
}

#[cfg(test)]
mod tests;
