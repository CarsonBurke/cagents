//! Which ignored files of a worktree are mere copies of the main checkout's,
//! such as a `.env` that setup copied, so that nothing is lost with them.
use std::{
    collections::BTreeMap,
    fs::{File, Metadata},
    io::Read,
    os::unix::fs::MetadataExt,
    path::Path,
    sync::{Mutex, MutexGuard, PoisonError},
    time::{SystemTime, UNIX_EPOCH},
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
/// Seconds since a file last changed before a comparison of it is remembered.
/// A file system's clock may tick so slowly that a write right after the
/// reading leaves the same change time.
const SETTLED: i64 = 3;
/// Comparisons remembered at once.
const REMEMBERED: usize = 10_000;

/// Comparisons of a main checkout's file with a worktree's, as both were then.
static COMPARED: Mutex<BTreeMap<[Stamp; 2], Compared>> = Mutex::new(BTreeMap::new());

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Compared {
    same: bool,
    /// Bytes read to find that out. Remembering it costs a look as much, so
    /// that it stops at the same file as one that reads.
    read: u64,
}

fn compared() -> MutexGuard<'static, BTreeMap<[Stamp; 2], Compared>> {
    COMPARED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Compares a worktree's files with those at the same paths in the project's
/// main checkout, which no removal takes. Whatever can't be read, changes
/// meanwhile, or is past what one look may cost counts as no copy.
pub struct UnchangedCopies {
    worktree: Root,
    main: Root,
    bytes: u64,
    entries: usize,
    /// How many seconds ago both files must have changed for a comparison to be
    /// remembered, if this look may use and add to what is.
    remembers: Option<i64>,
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
            remembers: None,
        })
    }

    /// Doesn't read files again that haven't changed since an earlier look.
    /// Only for telling a person: what decides a deletion reads them.
    pub(super) fn remembering(mut self) -> Self {
        self.remembers = Some(SETTLED);
        self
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
        let files = [Stamp::of(&kept_before), Stamp::of(&copy_before)];
        if self.remembers.is_some()
            && let Some(earlier) = compared().get(&files).copied()
        {
            self.bytes = self.bytes.saturating_sub(earlier.read);
            return Some(earlier.same);
        }
        let settled = self.remembers.is_some_and(|age| {
            now().is_some_and(|now| files.iter().all(|file| now - file.changed.0 >= age))
        });
        let before = self.bytes;
        let same = self.same_bytes(&mut kept, &mut copy, length)?;
        if [
            Stamp::of(&kept.metadata().ok()?),
            Stamp::of(&copy.metadata().ok()?),
        ] != files
        {
            return Some(false);
        }
        if settled {
            let read = before - self.bytes;
            let mut compared = compared();
            if compared.len() >= REMEMBERED {
                compared.clear();
            }
            compared.insert(files, Compared { same, read });
        }
        Some(same)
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

/// Seconds since 1970, as change times count them.
fn now() -> Option<i64> {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(since.as_secs()).ok()
}

/// Which file it is and when it last changed. Any write, rename or change of
/// permissions moves the change time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Stamp {
    identity: (u64, u64),
    length: u64,
    changed: (i64, i64),
}

impl Stamp {
    fn of(metadata: &Metadata) -> Self {
        Self {
            identity: identity(metadata),
            length: metadata.len(),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_comparison_is_remembered_until_a_file_changes_and_only_where_asked() {
        let folder = crate::test_fixture::tempdir().unwrap();
        let file = |checkout: &str| folder.path().join(checkout).join(".env");
        for checkout in ["main", "linked"] {
            fs::create_dir(folder.path().join(checkout)).unwrap();
            fs::write(file(checkout), "secret").unwrap();
        }
        let holds = |remembers| {
            UnchangedCopies {
                worktree: Root::open(&folder.path().join("linked")).unwrap(),
                main: Root::open(&folder.path().join("main")).unwrap(),
                bytes: BYTES,
                entries: ENTRIES,
                remembers,
            }
            .holds(Path::new(".env"), &CancellationToken::new())
        };
        let files = ["main", "linked"].map(|name| Stamp::of(&fs::metadata(file(name)).unwrap()));

        assert!(holds(None));
        assert!(holds(Some(3600)));
        assert_eq!(compared().get(&files), None, "they changed just now");

        assert!(holds(Some(0)));
        let same = Compared {
            same: true,
            read: 6,
        };
        // A wrong answer in its place shows who goes by it.
        let wrong = Compared {
            same: false,
            ..same
        };
        assert_eq!(compared().insert(files, wrong), Some(same));
        assert!(!holds(Some(0)), "remembered");
        assert!(holds(None), "read afresh");

        compared().insert(files, same);
        fs::write(file("linked").with_file_name("edit"), "edited").unwrap();
        fs::rename(file("linked").with_file_name("edit"), file("linked")).unwrap();
        assert!(!holds(Some(0)));
    }
}
