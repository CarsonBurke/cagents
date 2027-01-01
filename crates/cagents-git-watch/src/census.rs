//! What each worktree's index tracks, status-read evidence, and worktree metadata.

use std::hash::{DefaultHasher, Hash, Hasher};

use super::*;

/// Names in the order of their bytes, kept in one allocation.
#[derive(PartialEq, Eq, Hash)]
struct Names {
    text: Box<[u8]>,
    /// Where each name ends in `text`.
    ends: Box<[usize]>,
}

impl Names {
    fn new(names: &[&[u8]]) -> Self {
        let mut end = 0;
        Self {
            text: names.concat().into(),
            ends: names
                .iter()
                .map(|name| {
                    end += name.len();
                    end
                })
                .collect(),
        }
    }

    fn get(&self, index: usize) -> &[u8] {
        let start = index
            .checked_sub(1)
            .map_or(0, |previous| self.ends[previous]);
        &self.text[start..self.ends[index]]
    }

    fn iter(&self) -> impl Iterator<Item = &[u8]> {
        (0..self.ends.len()).map(|index| self.get(index))
    }

    fn contains(&self, name: &[u8]) -> bool {
        let (mut low, mut high) = (0, self.ends.len());
        while low < high {
            let middle = low + (high - low) / 2;
            match self.get(middle).cmp(name) {
                Ordering::Less => low = middle + 1,
                Ordering::Equal => return true,
                Ordering::Greater => high = middle,
            }
        }
        false
    }
}

/// What an index tracks in one directory and below.
#[derive(PartialEq, Eq)]
pub(super) struct Directory {
    /// Of the names and of what is inside, so that directories that differ
    /// mostly show it at once.
    digest: u64,
    /// In the index's order, for which a directory's name ends in a slash.
    names: Names,
    /// The directories in it, by the place of their names.
    inside: Box<[(usize, Arc<Directory>)]>,
}

impl Directory {
    fn new(names: Names, inside: Box<[(usize, Arc<Self>)]>) -> Self {
        let mut hasher = DefaultHasher::new();
        (&names, &inside).hash(&mut hasher);
        Self {
            digest: hasher.finish(),
            names,
            inside,
        }
    }

    /// Each directory in it, with its name.
    pub(super) fn directories(&self) -> impl DoubleEndedIterator<Item = (&OsStr, &Self)> {
        self.inside.iter().map(|(index, directory)| {
            let name = self.names.get(*index);
            (OsStr::from_bytes(&name[..name.len() - 1]), &**directory)
        })
    }

    fn directory(&self, name: &[u8]) -> Option<&Self> {
        let place = self.inside.binary_search_by(|(index, _)| {
            let known = self.names.get(*index);
            let (start, rest) = known.split_at(name.len().min(known.len()));
            start.cmp(name).then_with(|| rest.cmp(b"/"))
        });
        Some(&self.inside[place.ok()?].1)
    }

    /// All names in it, with what is in those that are directories.
    fn entries(&self) -> impl Iterator<Item = (&[u8], Option<&Self>)> {
        let mut inside = self.inside.iter().peekable();
        self.names.iter().enumerate().map(move |(index, name)| {
            let directory = inside.next_if(|(place, _)| *place == index);
            (name, directory.map(|(_, directory)| &**directory))
        })
    }
}

impl Hash for Directory {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.digest.hash(state);
    }
}

impl std::fmt::Debug for Directory {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "Directory({} names)", self.names.ends.len())
    }
}

/// Finds a directory by all that is tracked in it, so that worktrees which
/// track the same there hold it once.
#[derive(Default)]
pub(super) struct Directories(HashSet<Arc<Directory>>);

impl Directories {
    /// Those that `censuses` hold.
    pub(super) fn of<'a>(censuses: impl IntoIterator<Item = &'a Census>) -> Self {
        let mut known = Self::default();
        let mut next = censuses
            .into_iter()
            .filter_map(|census| census.root.as_ref())
            .collect::<Vec<_>>();
        while let Some(directory) = next.pop() {
            // With one that is known already, so is all that is inside.
            if known.0.insert(directory.clone()) {
                next.extend(directory.inside.iter().map(|(_, directory)| directory));
            }
        }
        known
    }

    /// The directory that has all of `files` in it or below. They are in the
    /// index's order, and its own path is the first `start` bytes of each.
    fn holding(&mut self, files: &[&[u8]], start: usize) -> Arc<Directory> {
        let mut names = Vec::new();
        let mut inside = Vec::new();
        let mut rest = files;
        while let Some((file, others)) = rest.split_first() {
            let name = &file[start..];
            let Some(slash) = name.iter().position(|byte| *byte == b'/') else {
                names.push(name);
                rest = others;
                continue;
            };
            let name = &name[..=slash];
            // The index lists what is in a directory in one piece.
            let count = rest.partition_point(|file| file[start..].starts_with(name));
            let (files, others) = rest.split_at(count);
            inside.push((names.len(), self.holding(files, start + name.len())));
            names.push(name);
            rest = others;
        }
        let directory = Directory::new(Names::new(&names), inside.into());
        if let Some(known) = self.0.get(&directory) {
            return known.clone();
        }
        let directory = Arc::new(directory);
        self.0.insert(directory.clone());
        directory
    }
}

/// What a worktree's index tracks. A branch adds or removes files in a few
/// directories, and has all others, and what they hold, in common with the
/// repository's other worktrees.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Census {
    /// None for a worktree whose files are not watched: its index is not read.
    pub(super) root: Option<Arc<Directory>>,
    /// How many files there are.
    pub(super) files: usize,
    pub(super) submodules: bool,
}

impl Census {
    pub(super) fn new<'a>(
        files: impl IntoIterator<Item = &'a [u8]>,
        submodules: bool,
        known: &mut Directories,
    ) -> Self {
        let mut files = files
            .into_iter()
            // Nothing can open or watch a longer path. This also bounds how
            // deep directories nest, whatever a repository tracks.
            .filter(|file| file.len() < libc::PATH_MAX as usize)
            .collect::<Vec<_>>();
        files.sort_unstable();
        files.dedup();
        Self {
            root: Some(known.holding(&files, 0)),
            files: files.len(),
            submodules,
        }
    }

    /// Calls `visit` with the path of each file, in the index's order, for as
    /// long as it returns `Some`.
    pub(super) fn each_file(&self, mut visit: impl FnMut(&[u8]) -> Option<()>) -> Option<()> {
        let mut path = Vec::new();
        let mut open = Vec::from_iter(self.root.iter().map(|root| (0, root.entries())));
        while let Some((start, entries)) = open.last_mut() {
            let Some((name, directory)) = entries.next() else {
                open.pop();
                continue;
            };
            path.truncate(*start);
            path.extend_from_slice(name);
            match directory {
                Some(directory) => open.push((path.len(), directory.entries())),
                None => visit(&path)?,
            }
        }
        Some(())
    }

    /// Whether `path`, relative to the root, is a file or a directory on the
    /// way to one.
    fn tracks(&self, path: &Path) -> Option<Tracked> {
        let mut directory = self.root.as_deref()?;
        let mut names = path
            .as_os_str()
            .as_bytes()
            .split(|byte| *byte == b'/')
            .filter(|name| !name.is_empty());
        while let Some(name) = names.next() {
            match directory.directory(name) {
                Some(inside) => directory = inside,
                None => {
                    let file = names.next().is_none() && directory.names.contains(name);
                    return file.then_some(Tracked::File);
                }
            }
        }
        Some(Tracked::Directory)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Tracked {
    File,
    Directory,
}

/// Which version of a file Git read. Git replaces the index and configuration
/// by renaming new files over them, so a write gives them a new inode and
/// times. Only a filesystem that `reports_rewrites` can keep a cached read
/// by this identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FileIdentity {
    pub(super) device: u64,
    pub(super) inode: u64,
    pub(super) size: u64,
    pub(super) modified: (i64, i64),
    pub(super) changed: (i64, i64),
}

impl FileIdentity {
    pub(super) fn of(path: &Path) -> Option<Self> {
        let metadata = std::fs::symlink_metadata(path).ok()?;
        Self::from_metadata(&metadata)
    }

    pub(super) fn from_metadata(metadata: &std::fs::Metadata) -> Option<Self> {
        metadata.is_file().then(|| Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            size: metadata.size(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StatusFile {
    Present(FileIdentity),
    Missing { device: u64, inode: u64 },
}

impl StatusFile {
    pub(super) fn of(directory: &Path, name: &str) -> Option<Self> {
        let path = directory.join(name);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) => {
                let identity = FileIdentity::from_metadata(&metadata)?;
                Filesystem::of(&path)
                    .is_ok_and(Filesystem::reports_rewrites)
                    .then_some(Self::Present(identity))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if !Filesystem::of(directory).is_ok_and(Filesystem::reports_rewrites) {
                    return None;
                }
                let directory = std::fs::metadata(directory).ok()?;
                directory.is_dir().then_some(Self::Missing {
                    device: directory.dev(),
                    inode: directory.ino(),
                })
            }
            Err(_) => None,
        }
    }

    /// Adds what tells this version of the file from others to `hasher`, all
    /// but the number of its device: that may be another one each time the
    /// computer starts.
    fn digest(&self, hasher: &mut impl Hasher) {
        match self {
            Self::Present(FileIdentity {
                device: _,
                inode,
                size,
                modified,
                changed,
            }) => (true, inode, size, modified, changed).hash(hasher),
            Self::Missing { device: _, inode } => (false, inode).hash(hasher),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct StatusMetadata {
    pub(super) directories: GitDirectories,
    pub(super) index: StatusFile,
    pub(super) config: StatusFile,
    pub(super) worktree_config: StatusFile,
}

impl StatusMetadata {
    pub(super) fn of(worktree: &Path) -> Option<Self> {
        let directories = git_directories(worktree)?;
        Some(Self {
            index: StatusFile::of(&directories.private, "index")?,
            config: StatusFile::of(&directories.common, "config")?,
            worktree_config: StatusFile::of(&directories.private, "config.worktree")?,
            directories,
        })
    }
}

/// The settings a checkout's status depends on, in the configuration file all
/// worktrees share.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(super) struct CheckoutSettings {
    /// Empty when the head is detached.
    branch: Vec<u8>,
    bearing: Bearing,
}

impl CheckoutSettings {
    /// The settings in the version of the file that `metadata` names. `None`
    /// where that version is gone or does not settle what they are.
    fn of(metadata: &StatusMetadata) -> Option<Self> {
        let StatusFile::Present(config) = metadata.config else {
            return None;
        };
        let GitDirectories { private, common } = &metadata.directories;
        let settings = Settings::at(&common.join("config"), config)?;
        // A worktree's own configuration can include another file as well.
        let complete = settings.complete()
            && match metadata.worktree_config {
                StatusFile::Missing { .. } => true,
                StatusFile::Present(_) => std::fs::read(private.join("config.worktree"))
                    .is_ok_and(|text| Settings::parse(&text).complete()),
            };
        if !complete {
            return None;
        }
        let branch = configuration::checked_out(private, common)?;
        Some(Self {
            bearing: settings.bearing(&branch),
            branch,
        })
    }
}

/// Evidence supplied by a successful status read. It is taken before invoking
/// Git so that a write during the read still invalidates it.
#[derive(Debug, Clone)]
pub struct StatusRead {
    evidence: Evidence,
    pub completed_at: Instant,
}

/// What tells whether Git would read the same again.
#[derive(Debug, Clone)]
enum Evidence {
    Read {
        /// `None` where the files' versions can't be told apart.
        metadata: Option<Arc<StatusMetadata>>,
        /// What to go by once the configuration file is another one. `None`
        /// where Git may have read something else, or it could not be told.
        settings: Option<Arc<CheckoutSettings>>,
    },
    /// The [`digest`] of what another process read.
    Kept(u64),
}

/// A hash of the versions of the files that a status was read from. It counts
/// the settings, where they are known, in place of the file that holds them,
/// which Git replaces for each branch it creates. Another release of Rust may
/// hash otherwise, which only has each status read again.
fn digest(metadata: &StatusMetadata, settings: Option<&CheckoutSettings>) -> u64 {
    let StatusMetadata {
        directories: GitDirectories { private, common },
        index,
        config,
        worktree_config,
    } = metadata;
    let mut hasher = DefaultHasher::new();
    (private, common).hash(&mut hasher);
    index.digest(&mut hasher);
    worktree_config.digest(&mut hasher);
    settings.hash(&mut hasher);
    if settings.is_none() {
        config.digest(&mut hasher);
    }
    hasher.finish()
}

impl StatusRead {
    pub fn read<T, E>(
        worktree: &Path,
        read: impl FnOnce() -> Result<T, E>,
    ) -> Result<(T, Self), E> {
        let metadata = StatusMetadata::of(worktree).map(Arc::new);
        let settings = || metadata.as_deref().and_then(CheckoutSettings::of);
        let before = settings();
        let status = read()?;
        let completed_at = Instant::now();
        // Settings that changed during the read and later changed back would
        // look the same as these, so the file must have stayed the same one.
        let settings = before
            .filter(|before| settings().as_ref() == Some(before))
            .map(Arc::new);
        Ok((
            status,
            Self {
                evidence: Evidence::Read { metadata, settings },
                completed_at,
            },
        ))
    }

    /// What to write down with the status that was read, for another process to
    /// go by with [`Self::kept`]. `None` where no later look at the files could
    /// tell that the status still holds.
    pub fn digest(&self) -> Option<u64> {
        match &self.evidence {
            Evidence::Read { metadata, settings } => {
                Some(digest(metadata.as_deref()?, settings.as_deref()))
            }
            Evidence::Kept(digest) => Some(*digest),
        }
    }

    /// The evidence for a status that another process read, from its
    /// [`digest`](Self::digest), for a caller that compares it with the files
    /// now.
    pub fn kept(digest: u64) -> Self {
        Self {
            evidence: Evidence::Kept(digest),
            completed_at: Instant::now(),
        }
    }

    /// Whether the index, or a setting that bears on this checkout, may have
    /// changed since the last status read. The worktree listing checks HEAD
    /// separately.
    ///
    /// Git replaces the shared configuration for each branch created or pushed
    /// with an upstream, so another file there is compared by its settings.
    /// Anything they don't settle counts as a change.
    pub fn metadata_changed(&self, worktree: &Path) -> bool {
        let Some(now) = StatusMetadata::of(worktree) else {
            return true;
        };
        let (before, known) = match &self.evidence {
            Evidence::Read {
                metadata: Some(metadata),
                settings,
            } => (metadata.as_ref(), settings.as_deref()),
            Evidence::Read { metadata: None, .. } => return true,
            Evidence::Kept(before) => {
                return *before != digest(&now, CheckoutSettings::of(&now).as_ref());
            }
        };
        if *before == now {
            return false;
        }
        let settings = CheckoutSettings::of(&now);
        settings.is_none()
            || settings.as_ref() != known
            || *before
                != StatusMetadata {
                    config: before.config,
                    ..now
                }
    }

    /// Whether a rescan must re-read status for `worktree`: either no prior
    /// status evidence exists or the checkout's Git metadata changed since it
    /// was captured, in a way that can change its status.
    pub fn needs_rescan(prior: Option<&Self>, worktree: &Path) -> bool {
        prior.is_none_or(|read| read.metadata_changed(worktree))
    }
}

/// Whether the checkout at `root` no longer has a Git marker (e.g., it was
/// removed or replaced with a non-directory), so a status read failure means
/// the checkout vanished rather than an error on its siblings.
pub fn checkout_removed(root: &Path) -> bool {
    match cagents::git_marker::present(&root.join(".git")) {
        Ok(present) => !present,
        Err(error) => error.kind() == std::io::ErrorKind::NotADirectory,
    }
}

/// How much watching a worktree's own files is worth to its owner.
///
/// Git's bookkeeping for every worktree, its index, `HEAD` and the shared
/// refs, is a handful of watches and always registered, so staging,
/// committing, switching branches and adding or removing worktrees arrive as
/// events whatever this says. An edit to a working file shows only through a
/// watch on its directory, though, and those cost one inotify watch per
/// tracked directory, an index census to plan, and a stat of each directory
/// on every registration. A repository with hundreds of worktrees cannot
/// have them all, so the shared directory budget goes in this order, and an
/// owner that only needs some worktrees current says which.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Interest {
    /// Its untracked files are on screen, as in a Changes panel: a path the
    /// index does not track that changes beside tracked ones is reported right
    /// away in [`Change::untracked`] rather than paced at [`UNTRACKED_PACE`].
    /// Otherwise watched as [`Self::Active`].
    Inspected,
    /// Someone works in it now.
    Active,
    /// Shown without anyone working in it, such as a project's own checkout.
    Shown,
    /// Watched while the budget lasts.
    #[default]
    Background,
    /// Only its Git metadata is watched: edits to its files go unseen until
    /// the owner reads it for another reason.
    Metadata,
}

impl Interest {
    pub fn watches_files(self) -> bool {
        self != Self::Metadata
    }
}

#[derive(Debug, Clone)]
pub struct Worktree {
    pub id: WorktreeId,
    pub root: PathBuf,
    pub git_dir: PathBuf,
    pub(super) metadata: WorktreeMetadata,
    pub(super) interest: Interest,
    pub(super) census: Census,
    /// The index `census` was read from, taken before reading it: a write
    /// that lands during the read changes it, so the next plan reads again.
    pub(super) index: Option<FileIdentity>,
    pub(super) polling: Option<String>,
}

/// Equal worktrees ask for the same watches, in the same order, and polling.
/// Which index file the census came from only saves its next read: an index
/// rewritten with the same paths changes nothing a watcher must re-register
/// or its owner re-read.
impl PartialEq for Worktree {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.root == other.root
            && self.git_dir == other.git_dir
            && self.metadata == other.metadata
            && self.interest == other.interest
            && self.census == other.census
            && self.polling == other.polling
    }
}

impl Eq for Worktree {}

impl Worktree {
    /// How much its owner asked for this worktree's files to be watched.
    pub fn interest(&self) -> Interest {
        self.interest
    }

    /// Whether the owner must read this worktree once it is registered in
    /// place of `before`: it is new or moved, or its files are watched by a
    /// census that changed, so an edit made before the new watches existed
    /// may not have arrived. Losing file watches, or moving within the budget
    /// order, misses nothing that was not already missed.
    pub(super) fn needs_read_after(&self, before: Option<&Self>) -> bool {
        let Some(before) = before else {
            return true;
        };
        self.root != before.root
            || self.git_dir != before.git_dir
            || self.metadata != before.metadata
            || (self.interest.watches_files()
                && (!before.interest.watches_files()
                    || self.census != before.census
                    || self.polling != before.polling))
    }

    /// Whether `path` is a tracked file or a directory on the way to one.
    pub(super) fn tracks(&self, path: &Path) -> Option<Tracked> {
        self.census.tracks(path.strip_prefix(&self.root).ok()?)
    }
}

pub(super) const WORKTREE_METADATA_DIRECTORIES: &[&str] = &[
    "refs",
    "reftable",
    "rebase-apply",
    "rebase-merge",
    "sequencer",
];

/// The directory identity distinguishes a recreated watch from the old name.
pub(super) fn directory_identity(path: &Path) -> io::Result<Option<(u64, u64)>> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(Some((metadata.dev(), metadata.ino()))),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct WorktreeMetadata {
    pub(super) root: Option<(u64, u64)>,
    pub(super) directories: BTreeMap<&'static str, (u64, u64)>,
}

impl WorktreeMetadata {
    pub(super) fn read(git_dir: &Path) -> io::Result<Self> {
        let mut directories = BTreeMap::new();
        for &name in WORKTREE_METADATA_DIRECTORIES {
            if let Some(identity) = directory_identity(&git_dir.join(name))? {
                directories.insert(name, identity);
            }
        }
        Ok(Self {
            root: directory_identity(git_dir)?,
            directories,
        })
    }
}

/// Stamp of a directory entry list on a filesystem that reports rewrites.
/// Includes `nlink` and `size` alongside modification/change timestamps so
/// subdirectory creation/removal within the same clock tick still invalidates
/// a cached directory scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DirectoryStamp {
    device: u64,
    inode: u64,
    nlink: u64,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl DirectoryStamp {
    fn from_metadata(metadata: &std::fs::Metadata) -> Option<Self> {
        metadata.is_dir().then(|| Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            nlink: metadata.nlink(),
            size: metadata.size(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }

    fn of(path: &Path) -> io::Result<Option<Self>> {
        match std::fs::symlink_metadata(path) {
            Ok(metadata) => Ok(Self::from_metadata(&metadata)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct LinkedAdministration {
    pub(super) root: (u64, u64),
    /// Metadata stamp of `<common_dir>/worktrees` at the time this scan ran,
    /// used only to skip redundant `read_dir` sweeps when nothing changed.
    pub(super) root_stamp: Option<DirectoryStamp>,
    /// A directory may appear before Git writes enough to list its checkout.
    /// Its direct children include the completion files, but not its reflogs.
    pub(super) pending: BTreeMap<PathBuf, (u64, u64)>,
    /// A registration symlink can outlive access to its target. Watching the
    /// link's parent cannot see the target return.
    pub(super) unresolved_links: BTreeMap<PathBuf, (u64, u64)>,
}

impl PartialEq for LinkedAdministration {
    fn eq(&self, other: &Self) -> bool {
        self.root == other.root
            && self.pending == other.pending
            && self.unresolved_links == other.unresolved_links
    }
}

impl Eq for LinkedAdministration {}

impl LinkedAdministration {
    /// Reuses `previous` without scanning `<common_dir>/worktrees` when the
    /// directory stamp and set of known worktree git dirs are unchanged and
    /// no pending directories or unresolved symlinks need re-probing.
    pub(super) fn read_or_reuse(
        common_dir: &Path,
        worktrees: &[Worktree],
        previous_worktrees: Option<&[Worktree]>,
        previous: Option<&Self>,
        reports_rewrites: bool,
    ) -> io::Result<Option<Self>> {
        if reports_rewrites
            && let Some(previous) = previous
            && let Some(previous_worktrees) = previous_worktrees
            && previous.pending.is_empty()
            && previous.unresolved_links.is_empty()
            && let Some(prior_stamp) = previous.root_stamp
            && same_git_dirs(worktrees, previous_worktrees)
            && DirectoryStamp::of(&common_dir.join("worktrees"))? == Some(prior_stamp)
        {
            return Ok(Some(previous.clone()));
        }
        Self::read_stamped(common_dir, worktrees, reports_rewrites)
    }

    #[cfg(test)]
    pub(super) fn read(common_dir: &Path, worktrees: &[Worktree]) -> io::Result<Option<Self>> {
        Self::read_stamped(common_dir, worktrees, false)
    }

    fn read_stamped(
        common_dir: &Path,
        worktrees: &[Worktree],
        reports_rewrites: bool,
    ) -> io::Result<Option<Self>> {
        let path = common_dir.join("worktrees");
        let Some(stamp) = DirectoryStamp::of(&path)? else {
            return Ok(None);
        };
        let root = (stamp.device, stamp.inode);
        let entries = match std::fs::read_dir(&path) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let known = worktrees
            .iter()
            .map(|tree| tree.git_dir.as_path())
            .collect::<HashSet<_>>();
        let mut pending = BTreeMap::new();
        let mut unresolved_links = BTreeMap::new();
        let mut saw_symlink = false;
        for (index, entry) in entries.enumerate() {
            if index == MAX_LINKED_ADMIN_ENTRIES {
                return Err(io::Error::other(WATCH_LIMIT));
            }
            let entry = entry?.path();
            let metadata = match std::fs::symlink_metadata(&entry) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if metadata.is_symlink() {
                // A symlink's target can disappear or become unreadable without
                // changing `<common_dir>/worktrees`'s own directory stamp, so
                // never cache `root_stamp` when any entry is a symlink.
                saw_symlink = true;
                if known.contains(entry.as_path()) {
                    continue;
                }
                // Match the canonical paths used by existing worktree watches.
                // An unlisted target that is readable can be watched directly.
                let target = entry.canonicalize().ok();
                if let Some(target) = target {
                    if known.contains(target.as_path()) {
                        continue;
                    }
                    if let Ok(Some(identity)) = directory_identity(&target) {
                        pending.insert(target, identity);
                        continue;
                    }
                }
                unresolved_links.insert(entry, (metadata.dev(), metadata.ino()));
            } else if metadata.is_dir() && !known.contains(entry.as_path()) {
                pending.insert(entry, (metadata.dev(), metadata.ino()));
            }
        }
        // Re-check the directory stamp after reading so a change that landed
        // during the scan is not cached as a clean baseline.
        let root_stamp =
            if reports_rewrites && !saw_symlink && DirectoryStamp::of(&path)? == Some(stamp) {
                Some(stamp)
            } else {
                None
            };
        Ok(Some(Self {
            root,
            root_stamp,
            pending,
            unresolved_links,
        }))
    }
}

fn same_git_dirs(current: &[Worktree], previous: &[Worktree]) -> bool {
    if current.len() != previous.len() {
        return false;
    }
    if current
        .iter()
        .zip(previous)
        .all(|(a, b)| a.git_dir == b.git_dir)
    {
        return true;
    }
    let prior = previous
        .iter()
        .map(|tree| tree.git_dir.as_path())
        .collect::<HashSet<_>>();
    current
        .iter()
        .all(|tree| prior.contains(tree.git_dir.as_path()))
}
