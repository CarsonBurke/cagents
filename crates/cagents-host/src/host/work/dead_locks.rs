//! Git's lock files that a crash or a power loss left behind.
//!
//! Git makes `NAME.lock` beside a file it is about to replace and removes it
//! when done. A computer that stops in between keeps the lock, and Git then
//! refuses every push, fetch or commit that needs the file until someone
//! deletes it by hand. Only what was in the middle of being written is in a
//! lock file: the file it stands beside still has its last whole contents.
//!
//! Two locks are proven to have no owner. One made before the computer started,
//! since no process outlives that, if it is on a disk of this computer: on a
//! network disk it can be another computer's, and stays. And one that [this
//! program made](git_lock), once nobody holds it: that is looked for on every
//! scan, as the app or the daemon can be killed at any time. A lock that is
//! merely old stays, as `git commit` holds one for as long as its editor is
//! open.
use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    fs, io,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant, SystemTime},
};

use crate::{
    fs_safety::{self, FileRevision, Root},
    git_lock, project_location,
};

/// How long before the computer started a lock has to have been made. It is
/// short, as a computer can be back within seconds of losing power: it only
/// covers how exactly the start is known. A clock that was corrected by more
/// since the start is what [`holder`] is for.
const MARGIN: Duration = Duration::from_secs(2);

/// How long after a lock was kept for a process that may hold it, or after
/// every branch was looked through, the next scan looks again.
const AGAIN: Duration = Duration::from_secs(60);

/// Locks on files that every worktree of a repository shares.
///
/// `objects/maintenance.lock` is not among them. Without it Git's automatic
/// maintenance starts again, and that deletes commits no branch has held for
/// two weeks. Someone who lost a branch in the crash may still want those.
const SHARED: &[&str] = &[
    "config.lock",
    "packed-refs.lock",
    "shallow.lock",
    "info/exclude.lock",
];

/// Locks on files each worktree has its own of.
const PRIVATE: &[&str] = &[
    "index.lock",
    "HEAD.lock",
    "config.worktree.lock",
    "info/sparse-checkout.lock",
    "reftable/tables.list.lock",
];

/// Directory entries read in search of locks on single branches, which a
/// repository can have any number of.
const MOST_REFERENCES: usize = 50_000;

/// What a lock is judged against.
struct Computer<'a> {
    started: SystemTime,
    processes: &'a Path,
}

#[derive(Default)]
pub(super) struct Held {
    /// The repositories whose locks were kept for a process that may hold them.
    kept: Mutex<HashMap<PathBuf, Instant>>,
    /// When the locks on single branches were last looked for.
    walked: Mutex<HashMap<PathBuf, Instant>>,
}

impl Held {
    /// Removes the locks in the repository of `checkout` that a killed cagents
    /// left, and those that were made before this computer started. Whatever
    /// cannot be proven stays, for Git to report. A scan that isn't the `first`
    /// of a project has none of the second kind to look for, as no such lock
    /// can appear while the computer runs, unless the first one kept some.
    pub(super) fn clear(&self, checkout: &Path, first: bool) {
        self.clear_abandoned(checkout, first);
        let held = || self.kept.lock().unwrap_or_else(|p| p.into_inner());
        if !first
            && held()
                .get(checkout)
                .is_none_or(|kept| kept.elapsed() < AGAIN)
        {
            return;
        }
        let started = crate::process::clock::since_boot()
            .ok()
            .and_then(|uptime| SystemTime::now().checked_sub(uptime));
        let Some(started) = started else { return };
        let computer = Computer {
            started,
            processes: Path::new("/proc"),
        };
        let kept = matches!(clear_on(&computer, checkout), Outcome::Held(_));
        let mut held = held();
        if kept {
            held.insert(checkout.to_owned(), Instant::now());
        } else {
            held.remove(checkout);
        }
    }

    fn clear_abandoned(&self, checkout: &Path, first: bool) {
        let Some(common) = project_location::find_common_directory(checkout) else {
            return;
        };
        let mut locks = candidates(&common);
        let branches = {
            let mut walked = self.walked.lock().unwrap_or_else(|p| p.into_inner());
            let due = first || walked.get(checkout).is_none_or(|at| at.elapsed() >= AGAIN);
            if due {
                walked.insert(checkout.to_owned(), Instant::now());
            }
            due
        };
        if branches {
            locks.extend(on_branches(&common));
        }
        for path in locks {
            if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
                && let Ok(parent) = Root::open(parent)
            {
                git_lock::clear_abandoned(&parent, name);
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Removed(Vec<PathBuf>),
    /// This process may hold one of them.
    Held(u32),
}

fn clear_on(computer: &Computer<'_>, checkout: &Path) -> Outcome {
    let Some(common) = project_location::find_common_directory(checkout) else {
        return Outcome::Removed(Vec::new());
    };
    let mut dead = candidates(&common)
        .into_iter()
        .chain(on_branches(&common))
        .filter(|path| {
            fs::symlink_metadata(path).is_ok_and(|metadata| computer.made_before(&metadata))
        })
        .collect::<Vec<_>>();
    if dead.is_empty() {
        return Outcome::Removed(dead);
    }
    // The clock may have been set far ahead since the computer started, as
    // when it started without knowing the time. A lock made in between then
    // looks older than the start, so what runs now is asked too.
    match holder(computer.processes, &common, &dead) {
        Ok(None) => {}
        Ok(Some(pid)) => {
            tracing::info!(
                repository = %common.display(),
                pid,
                "Git lock files from before the computer started were kept: a process may hold them"
            );
            return Outcome::Held(pid);
        }
        Err(error) => {
            tracing::warn!(repository = %common.display(), %error, "Git lock files were kept: the running processes cannot be read");
            return Outcome::Removed(Vec::new());
        }
    }
    dead.retain(|path| match remove(computer, path) {
        Ok(()) => {
            tracing::info!(path = %path.display(), "removed a Git lock file from before the computer started");
            true
        }
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "a Git lock file from before the computer started was kept");
            false
        }
    });
    Outcome::Removed(dead)
}

impl Computer<'_> {
    /// Whether nothing running can have made this lock. Its change time says
    /// so too, which no program can set.
    fn made_before(&self, metadata: &fs::Metadata) -> bool {
        let Some(limit) = self.started.checked_sub(MARGIN) else {
            return false;
        };
        let before = |seconds: i64| {
            u64::try_from(seconds)
                .ok()
                .and_then(|seconds| {
                    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
                })
                .is_some_and(|at| at < limit)
        };
        metadata.is_file()
            && metadata.nlink() == 1
            && metadata.uid() == crate::daemon::current_uid()
            && before(metadata.mtime())
            && before(metadata.ctime())
    }
}

/// Every lock file of the two kinds above that exists in a repository.
fn candidates(common: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut look = |directory: &Path, names: &[&str]| {
        found.extend(
            names
                .iter()
                .map(|name| directory.join(name))
                .filter(|path| fs::symlink_metadata(path).is_ok()),
        );
    };
    look(common, SHARED);
    look(common, PRIVATE);
    if let Ok(worktrees) = fs::read_dir(common.join("worktrees")) {
        for worktree in worktrees.flatten() {
            if worktree.file_type().is_ok_and(|kind| kind.is_dir()) {
                look(&worktree.path(), PRIVATE);
            }
        }
    }
    found
}

/// Every lock file on a single branch or another reference.
fn on_branches(common: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut directories = vec![common.join("refs")];
    let mut left = MOST_REFERENCES;
    while let Some(directory) = directories.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            if left == 0 {
                return found;
            }
            left -= 1;
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                directories.push(entry.path());
            } else if kind.is_file()
                // Git allows no branch or tag a name that ends so.
                && entry.path().extension() == Some(OsStr::new("lock"))
            {
                found.push(entry.path());
            }
        }
    }
    found
}

/// A process that has one of `locks` open, or a Git command that may be
/// working in the repository. Git closes a lock it has written and keeps it
/// until it is done, so an open file alone is not enough to go by.
///
/// Only this user's processes count: the locks are this user's, so nobody
/// else's process made them.
fn holder(processes: &Path, common: &Path, locks: &[PathBuf]) -> io::Result<Option<u32>> {
    for entry in fs::read_dir(processes)? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let process = entry.path();
        // A process that has ended since holds nothing.
        if !entry
            .metadata()
            .is_ok_and(|metadata| metadata.uid() == crate::daemon::current_uid())
        {
            continue;
        }
        let Ok(name) = fs::read(process.join("comm")) else {
            continue;
        };
        if is_git(&name) {
            match fs::read_link(process.join("cwd")) {
                Ok(directory) if !works_elsewhere(&directory, common) => return Ok(Some(pid)),
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(_) => return Ok(Some(pid)),
            }
        }
        let Ok(descriptors) = fs::read_dir(process.join("fd")) else {
            continue;
        };
        if descriptors
            .flatten()
            .filter_map(|descriptor| fs::read_link(descriptor.path()).ok())
            .any(|target| locks.contains(&target))
        {
            return Ok(Some(pid));
        }
    }
    Ok(None)
}

/// Whether a process of this name is Git, and not one of the many programs
/// named after it. A password helper stays for hours and touches no
/// repository; the system cuts its name to 15 bytes.
fn is_git(name: &[u8]) -> bool {
    let name = name.trim_ascii_end();
    name == b"git" || name.starts_with(b"git-") && !name.starts_with(b"git-credential-")
}

/// Whether a Git command in `directory` works in another repository than the
/// one at `common`. In no repository at all, it was told which one to use.
fn works_elsewhere(directory: &Path, common: &Path) -> bool {
    !directory.starts_with(common)
        && directory
            .ancestors()
            .find_map(project_location::git_directories)
            .is_some_and(|found| found.common != common)
}

/// Removes the lock at `path` if it is still one from before the start.
fn remove(computer: &Computer<'_>, path: &Path) -> io::Result<()> {
    let changed = || io::Error::other("it changed while it was looked at");
    let (Some(parent), Some(name)) = (path.parent(), path.file_name().map(OsString::from)) else {
        return Err(changed());
    };
    let parent = Root::open(parent)?;
    let file = fs_safety::open_beneath(&parent, Path::new(&name)).map_err(io::Error::other)?;
    if !on_local_disk(&file)? {
        return Err(io::Error::other(
            "it may be on another computer's disk, so that one may hold it",
        ));
    }
    // Two daemons can find the same lock. Whoever removes it holds this for
    // as long as its name is checked and removed, so the other never removes
    // the lock that a Git command makes under that name right afterwards.
    // SAFETY: the descriptor is open for the whole call.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let named = fs_safety::metadata_beneath(&parent, Path::new(&name)).map_err(io::Error::other)?;
    if FileRevision::of(&file)? != FileRevision::from_metadata(&named)
        || !computer.made_before(&named)
        || !parent.is_current()
    {
        return Err(changed());
    }
    fs_safety::unlink_within(&parent, &name).map_err(io::Error::other)
}

/// Whether `file` is on a file system of this computer. One not known to be is
/// taken to be another's. A computer that serves its own disk to others can't
/// tell that one of them holds a lock there.
fn on_local_disk(file: &fs::File) -> io::Result<bool> {
    const F2FS: u64 = 0xF2F5_2010;
    const ZFS: u64 = 0x2FC1_2FC1;
    const BCACHEFS: u64 = 0xCA45_1A4E;
    let mut stats = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: the descriptor is held open, and stats is writable.
    if unsafe { libc::fstatfs(file.as_raw_fd(), stats.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fstatfs initialized the struct on success.
    let kind = unsafe { stats.assume_init() }.f_type as u64;
    Ok([
        libc::BTRFS_SUPER_MAGIC as u64,
        libc::EXT4_SUPER_MAGIC as u64,
        libc::XFS_SUPER_MAGIC as u64,
        libc::TMPFS_MAGIC as u64,
        F2FS,
        ZFS,
        BCACHEFS,
    ]
    .contains(&kind))
}

#[cfg(test)]
mod tests;
