//! Git's lock files that a crash or a power loss left behind.
//!
//! Git makes `NAME.lock` beside a file it is about to replace and removes it
//! when done. A computer that stops in between keeps the lock, and Git then
//! refuses every push, fetch or commit that needs the file until someone
//! deletes it by hand. Only what was in the middle of being written is in a
//! lock file: the file it stands beside still has its last whole contents.
//!
//! A lock made before the computer started has no owner, since no process
//! outlives that. This is the one proof accepted here. A lock that is merely
//! old stays, as `git commit` holds one for as long as its editor is open.
use std::{
    ffi::{OsStr, OsString},
    fs, io,
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use crate::{
    fs_safety::{self, FileRevision, Root},
    project_location,
};

/// How long before the computer started a lock has to have been made. The
/// clock can be corrected by a little after the start, which moves the time
/// the start is worked out to be.
const MARGIN: Duration = Duration::from_secs(10 * 60);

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
];

/// Directory entries read in search of locks on single branches, which a
/// repository can have any number of.
const MOST_REFERENCES: usize = 50_000;

/// What a lock is judged against.
struct Computer<'a> {
    started: SystemTime,
    processes: &'a Path,
}

/// Removes the locks in the repository of `checkout` that were made before
/// this computer started. Whatever cannot be proven stays, for Git to report.
pub(super) fn clear(checkout: &Path) {
    let started = crate::process::clock::since_boot()
        .ok()
        .and_then(|uptime| SystemTime::now().checked_sub(uptime));
    let Some(started) = started else { return };
    clear_on(
        &Computer {
            started,
            processes: Path::new("/proc"),
        },
        checkout,
    );
}

fn clear_on(computer: &Computer<'_>, checkout: &Path) -> Vec<PathBuf> {
    let Some(directories) = project_location::git_directories(checkout) else {
        return Vec::new();
    };
    let common = directories.common;
    let dead = candidates(&common)
        .into_iter()
        .filter(|path| {
            fs::symlink_metadata(path).is_ok_and(|metadata| computer.made_before(&metadata))
        })
        .collect::<Vec<_>>();
    if dead.is_empty() {
        return dead;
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
            return Vec::new();
        }
        Err(error) => {
            tracing::warn!(repository = %common.display(), %error, "Git lock files were kept: the running processes cannot be read");
            return Vec::new();
        }
    }
    dead.into_iter()
        .filter(|path| match remove(computer, path) {
            Ok(()) => {
                tracing::info!(path = %path.display(), "removed a Git lock file from before the computer started");
                true
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), %error, "a Git lock file from before the computer started was kept");
                false
            }
        })
        .collect()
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

/// Every lock file of the kinds above that exists in a repository.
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
        let Ok(name) = fs::read(process.join("comm")) else {
            continue;
        };
        if name.starts_with(b"git") {
            match fs::read_link(process.join("cwd")) {
                Ok(directory) => {
                    let same = directory.starts_with(common)
                        || directory.ancestors().any(|directory| {
                            project_location::git_directories(directory)
                                .is_some_and(|found| found.common == common)
                        });
                    if same {
                        return Ok(Some(pid));
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                // Someone else's, such as root's, that cannot be placed.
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
            "it is not on a disk of this computer, so another one may hold it",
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

/// Whether `file` is on a file system only this computer can have mounted.
/// One not known to be is taken to be shared.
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
