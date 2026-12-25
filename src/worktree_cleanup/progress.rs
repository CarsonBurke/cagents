//! What a lock that cagents put on a worktree says of its deletion or restore.
use std::{
    ffi::OsString,
    fs,
    io::{self, Read},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::{Path, PathBuf},
};

use crate::{
    process::shell_quote,
    repository::{ON_ANOTHER_DEVICE, unlock_command},
};

/// Below a repository's common directory.
const RECORDS: &str = "cagents/removals";
pub(super) const HIDDEN: &str = ".cagents-deleted-";
/// What Git says of a worktree that is on its way out.
pub(super) const HELD: &str = cagents_repository::git::REMOVAL_LOCK;
pub(super) const MADE: &str = cagents_repository::git::RESTORE_LOCK;
/// Follows the record once its files may go.
pub(super) const DECIDED: &[u8] = b"delete\n";
/// No record is near as long.
pub(super) const RECORD_LIMIT: u64 = 1024 * 1024;

pub(super) fn records(common: &Path) -> PathBuf {
    common.join(RECORDS)
}

pub(super) fn hidden(id: uuid::Uuid) -> OsString {
    format!("{HIDDEN}{}", id.simple()).into()
}

/// How far the removal or the making that locked a worktree is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    Running,
    /// Its record is still there, so `recover` has yet to end the removal.
    /// The worktree's folder may be this one, which only the record knows.
    Unfinished(PathBuf),
    /// The same, but it was decided that the files in that folder go.
    Decided(PathBuf),
    /// As [`Self::Unfinished`], but the worktree was being made there, and may
    /// lack files.
    Unmade(PathBuf),
    /// Without a record nothing will ever take the lock back. The files of a
    /// worktree that was being deleted may still be in this folder. Those of one
    /// being made came from a snapshot, which stays.
    Abandoned(Option<PathBuf>),
}

/// What has become of whatever locked the worktree at `path` for `reason`.
/// `None` if that was no removal or making of a worktree.
#[must_use]
pub fn underway(project: &Path, path: &Path, reason: &str) -> Option<Progress> {
    let (doing, id) = reason.trim_end().strip_suffix(')')?.rsplit_once(" (")?;
    if ![HELD, MADE].contains(&doing) {
        return None;
    }
    let id = uuid::Uuid::try_parse(id).ok()?;
    let folder = path.with_file_name(hidden(id));
    let being_made = doing == MADE;
    let unfinished = if being_made {
        Progress::Unmade(folder.clone())
    } else {
        Progress::Unfinished(folder.clone())
    };
    let Some(common) = crate::project_location::common_directory(project) else {
        return Some(unfinished);
    };
    let record = match fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(records(&common).join(id.to_string()))
    {
        Ok(record) => record,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Some(Progress::Abandoned((!being_made).then_some(folder)));
        }
        Err(_) => return Some(unfinished),
    };
    // Shared, so that two who ask don't take each other for the removal.
    // SAFETY: the descriptor is open for the whole call.
    let free = unsafe { libc::flock(record.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } == 0;
    let running = !free && io::Error::last_os_error().kind() == io::ErrorKind::WouldBlock;
    if running {
        return Some(Progress::Running);
    }
    let mut text = Vec::new();
    let decided = !being_made
        && (&record).take(RECORD_LIMIT).read_to_end(&mut text).is_ok()
        && text
            .strip_suffix(DECIDED)
            .is_some_and(|line| line.ends_with(b"\n"));
    Some(if decided {
        Progress::Decided(folder)
    } else {
        unfinished
    })
}

/// What to say of the worktree at `path` whose lock is [`Progress::Abandoned`]
/// with these `files`.
#[must_use]
pub fn cut_short_advice(repository: &Path, path: &Path, files: Option<&Path>) -> String {
    let quoted = |path: &Path| shell_quote(&path.to_string_lossy());
    let files = files.and_then(|files| {
        let place = files.display();
        match files.symlink_metadata() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => Some(format!(
                "Its files may be in {place}, which can't be looked at: {error}. "
            )),
            Ok(_) => Some(match path.symlink_metadata() {
                Err(error) if error.kind() == io::ErrorKind::NotFound => format!(
                    "Its files, with any changes that weren't committed, are in {place}. To have \
                     them back, first run `mv -- {} {}`. ",
                    quoted(files),
                    quoted(path)
                ),
                // Moved there now, they would end up inside what is there.
                _ => format!("Files that were deleted from there are still in {place}. "),
            }),
        }
    });
    format!(
        "The worktree at {} is still locked by a restore or deletion that was cut short. {}Run {} \
         and try again. {ON_ANOTHER_DEVICE}",
        path.display(),
        files.unwrap_or_default(),
        unlock_command(repository, path)
    )
}
