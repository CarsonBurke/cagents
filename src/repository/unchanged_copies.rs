//! Which ignored files of a worktree are mere copies of the main checkout's,
//! such as a `.env` that setup copied, so that nothing is lost with them.
use std::{
    fs::{File, Metadata},
    io::Read,
    os::unix::fs::MetadataExt,
    path::Path,
};

use super::{CancellationToken, WorktreeRecord};
use crate::{
    fs_safety::{self, Root},
    project_location::git_directories,
};

/// Bytes one look compares. Merged worktrees are looked at every minute, and
/// what setup copies for a person is small.
const BYTES: u64 = 16 << 20;
/// Files and folders one look asks about.
const ENTRIES: usize = 10_000;
const CHUNK: usize = 64 * 1024;

/// Compares a worktree's files with those at the same paths in the project's
/// main checkout, which no removal takes. Whatever can't be read, changes
/// meanwhile, or is past what one look may cost counts as no copy.
pub struct UnchangedCopies {
    worktree: Root,
    main: Root,
    bytes: u64,
    entries: usize,
}

impl UnchangedCopies {
    /// `None` unless the first of Git's `records` is a main checkout apart
    /// from `worktree`. A bare repository has none, and Git doesn't say where
    /// the checkout of a separate Git directory is.
    pub fn between(worktree: &Path, records: &[WorktreeRecord]) -> Option<Self> {
        let record = records.first().filter(|record| !record.bare)?;
        let main = record.path.canonicalize().ok()?;
        let worktree = worktree.canonicalize().ok()?;
        let directories = git_directories(&main)?;
        if directories.private != directories.common
            || git_directories(&worktree)?.common != directories.common
            || main.starts_with(&worktree)
        {
            return None;
        }
        let (worktree, main) = (Root::open(&worktree).ok()?, Root::open(&main).ok()?);
        let apart = identity(&worktree.metadata().ok()?) != identity(&main.metadata().ok()?);
        apart.then_some(Self {
            worktree,
            main,
            bytes: BYTES,
            entries: ENTRIES,
        })
    }

    /// Whether the file at `relative` is one: a regular file reached through
    /// no link, with the same bytes and as executable as the main checkout's.
    pub fn holds(&mut self, relative: &Path, cancellation: &CancellationToken) -> bool {
        self.ask() && !cancellation.is_cancelled() && self.same(relative).unwrap_or(false)
    }

    /// Whether `folder` holds such files, in folders of such files, and
    /// nothing else.
    pub fn holds_folder(&mut self, folder: &Path, cancellation: &CancellationToken) -> bool {
        let mut pending = vec![folder.to_owned()];
        while let Some(folder) = pending.pop() {
            if !self.ask() || fs_safety::open_directory_beneath(&self.main, &folder).is_err() {
                return false;
            }
            let Ok((mut names, false)) =
                fs_safety::first_entries_beneath(&self.worktree, &folder, self.entries)
            else {
                return false;
            };
            if names.is_empty() {
                return false;
            }
            // The same ones have to fit into every look.
            names.sort();
            for name in names {
                let entry = folder.join(name);
                match fs_safety::metadata_beneath(&self.worktree, &entry) {
                    Ok(metadata) if metadata.is_dir() => pending.push(entry),
                    Ok(_) if self.holds(&entry, cancellation) => {}
                    _ => return false,
                }
            }
        }
        true
    }

    /// Whether this look may ask about one more entry.
    fn ask(&mut self) -> bool {
        let left = self.entries.checked_sub(1);
        self.entries = left.unwrap_or(0);
        left.is_some()
    }

    fn same(&mut self, relative: &Path) -> Option<bool> {
        // Most ignored files have no counterpart, which this finds out first.
        let mut kept = fs_safety::open_beneath(&self.main, relative).ok()?;
        let mut copy = fs_safety::open_beneath(&self.worktree, relative).ok()?;
        let (kept_before, copy_before) = (kept.metadata().ok()?, copy.metadata().ok()?);
        let length = copy_before.len();
        if !kept_before.is_file()
            || !copy_before.is_file()
            // A hard link is one file, which an edit here changed there too.
            || identity(&kept_before) == identity(&copy_before)
            || kept_before.len() != length
            || executable(&kept_before) != executable(&copy_before)
            || length > self.bytes
            || !self.is_mains_own(relative)
        {
            return Some(false);
        }
        Some(
            self.same_bytes(&mut kept, &mut copy, length)?
                && stamp(&kept.metadata().ok()?) == stamp(&kept_before)
                && stamp(&copy.metadata().ok()?) == stamp(&copy_before),
        )
    }

    /// Whether no other checkout inside the main one, which may be removed as
    /// well, holds its file at `relative`.
    fn is_mains_own(&self, relative: &Path) -> bool {
        relative
            .ancestors()
            .skip(1)
            .filter(|folder| !folder.as_os_str().is_empty())
            .all(|folder| {
                fs_safety::metadata_beneath(&self.main, &folder.join(".git"))
                    .is_err_and(|error| error.is_not_found())
            })
    }

    fn same_bytes(&mut self, kept: &mut File, copy: &mut File, length: u64) -> Option<bool> {
        let (mut kept_chunk, mut copy_chunk) = (vec![0; CHUNK], vec![0; CHUNK]);
        let mut left = length;
        while left > 0 {
            let size = usize::try_from(left).map_or(CHUNK, |left| left.min(CHUNK));
            left -= size as u64;
            self.bytes = self.bytes.saturating_sub(size as u64);
            kept.read_exact(&mut kept_chunk[..size]).ok()?;
            copy.read_exact(&mut copy_chunk[..size]).ok()?;
            if kept_chunk[..size] != copy_chunk[..size] {
                return Some(false);
            }
        }
        Some(true)
    }
}

fn identity(metadata: &Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

/// The one permission that Git also keeps of a file.
fn executable(metadata: &Metadata) -> bool {
    metadata.mode() & 0o100 != 0
}

/// Any write, rename or change of permissions moves the change time.
fn stamp(metadata: &Metadata) -> (u64, i64, i64) {
    (metadata.len(), metadata.ctime(), metadata.ctime_nsec())
}
