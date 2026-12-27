//! Keeps what a discard takes away, on the checkout's own filesystem, so it
//! can be put back.
//!
//! An untracked file is moved here, which is atomic and covers a symlink or a
//! non-UTF-8 name. A tracked file is copied here before Git replaces it. For
//! those, a second receipt records what Git will write at the path, so undoing
//! never overwrites a change made since.

use crate::index::DiscardedFile;

use cagents::{
    fs_safety::{self, FileRevision, Root},
    repository::{
        ConflictSide, RepoPath, SavedDiscard, ShownConflict,
        conflict::{ABSENT, fingerprint},
    },
};
use std::{
    collections::{BTreeSet, HashMap},
    ffi::{CString, OsStr, OsString},
    fs::{File, Metadata, TryLockError},
    io::{self, Read, Write},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const MAX_BATCHES: usize = 512;
const MAX_FILES: usize = 32_768;
const MAX_BYTES: u64 = 512 * 1024 * 1024;
const MAX_MANIFEST: u64 = 8 * 1024 * 1024;
const RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const MANIFEST: &str = "original-paths";
const PENDING: &str = "pending";
const LEFT: &str = "left-by-git";
/// Marks a batch whose undo the person no longer wants offered.
const DISMISSED: &str = "dismissed";
/// Prefixes a checkout of what Git is about to write, only ever read back.
const EXPORT: &str = "export-";
/// Prefixes the file an undo took away from a slot's path to make room.
const ASIDE: &str = "replaced-";
/// The conflict a batch chose a side of, by its [`ConflictRecord`].
const CONFLICT: &str = "conflict";
/// What a manifest starts with when the folder's creation time was not kept.
const FORMAT: &str = "cagents-discard-v1";
/// The same for a batch with a [`CONFLICT`]. An older version would put its
/// file back and leave the path resolved, so it is to pass this over.
const CONFLICT_FORMAT: &str = "cagents-discard-v2";
/// What a manifest starts with when its [`FolderStamp`] keeps when the folder
/// was made.
const FORMAT_WITH_BIRTH: &str = "cagents-discard-v3";
/// The same for a batch with a [`CONFLICT`].
const CONFLICT_FORMAT_WITH_BIRTH: &str = "cagents-discard-v4";
/// What a batch holds besides one entry for each path.
const RECORDS: usize = 5;
/// More copies than this are flushed together rather than one by one.
#[cfg(target_os = "linux")]
const FLUSH_TOGETHER: usize = 64;

pub(super) struct Store {
    directory: Root,
    _lock: File,
}

impl Store {
    /// `admin` is the checkout's own Git directory: `.git`, or a linked
    /// worktree's folder in the main repository.
    pub(super) fn open(checkout: &Root, admin: &Root) -> io::Result<Self> {
        if let Some(store) = Self::locate(checkout, true, None)?.pop() {
            return Ok(store);
        }
        Self::in_repository(checkout, admin, true, None)?.ok_or_else(|| {
            io::Error::other("no safe recovery directory on the checkout's filesystem")
        })
    }

    /// Every store that may hold a discard of this checkout. One that another
    /// checkout is using is waited for, but not beyond `until`.
    pub(super) fn existing(
        checkout: &Root,
        admin: &Root,
        until: Option<Instant>,
    ) -> io::Result<Vec<Self>> {
        let mut stores = Self::locate(checkout, false, until)?;
        stores.extend(Self::in_repository(checkout, admin, false, until)?);
        Ok(stores)
    }

    fn name() -> String {
        // SAFETY: geteuid has no arguments or memory preconditions.
        format!(".cagents-discard-{}", unsafe { libc::geteuid() })
    }

    /// The store inside the checkout's own Git directory, for a checkout with
    /// nowhere to save above it: one mounted by itself, as in a container, in
    /// a folder the person can't write, or inside another repository, which
    /// would list the store as a change.
    pub(super) fn in_repository(
        checkout: &Root,
        admin: &Root,
        create: bool,
        until: Option<Instant>,
    ) -> io::Result<Option<Self>> {
        if admin.metadata()?.dev() != checkout.metadata()?.dev() {
            return Ok(None);
        }
        Self::open_in(&Self::canonical(admin)?, create, until)
    }

    /// `parent` under a stable name, for the private store's path-based setup.
    fn canonical(parent: &Root) -> io::Result<Root> {
        let canonical = Root::open_local(&parent.path().canonicalize()?)?;
        if identity(&canonical.metadata()?) != identity(&parent.metadata()?) {
            return Err(io::Error::other("the recovery directory's parent changed"));
        }
        Ok(canonical)
    }

    /// The store in `parent`, or `None` when there is none to open.
    fn open_in(parent: &Root, create: bool, until: Option<Instant>) -> io::Result<Option<Self>> {
        let name = Self::name();
        let name = Path::new(&name);
        let directory = if create {
            fs_safety::create_directories_beneath(parent, name, 0o700).map_err(io::Error::other)?
        } else {
            match fs_safety::open_directory_beneath(parent, name) {
                Ok(directory) => directory,
                Err(error) if error.is_not_found() => return Ok(None),
                Err(error) => return Err(io::Error::other(error)),
            }
        };
        if create && directory.metadata()?.mode() & 0o7777 == 0o2700 {
            // A new folder takes the setgid bit from its parent, as in a
            // repository shared by a group.
            fs_safety::set_directory_permissions(&directory, 0o700)?;
        }
        fs_safety::verify_recovery_directory_private(&directory, &directory.metadata()?)?;
        fs_safety::DirectoryNamespace::acquire(&directory)?;
        let lock = fs_safety::open_or_create_within(&directory, OsStr::new("lock"), 0o600)
            .map_err(io::Error::other)?;
        // Listing opens every store up the ancestor chain, and an ancestor's
        // store (in a shared folder such as /tmp) can be held by another
        // checkout's discard for a moment. Wait for it rather than failing;
        // stores are always taken nearest first.
        lock_until(&lock, until)?;
        if create {
            fs_safety::sync_directory(parent)?;
        }
        Ok(Some(Self {
            directory,
            _lock: lock,
        }))
    }

    fn locate(checkout: &Root, create: bool, until: Option<Instant>) -> io::Result<Vec<Self>> {
        let mut stores = Vec::new();
        for parent in fs_safety::RecoveryParentCandidates::new(Arc::new(checkout.try_clone()?))? {
            let parent = parent?;
            if fs_safety::validate_recovery_parent(&parent, checkout, &[]).is_err() {
                continue;
            }
            // Ancestor discovery keeps ".." in its diagnostic path.
            let Some(store) = Self::open_in(&Self::canonical(&parent)?, create, until)? else {
                continue;
            };
            fs_safety::validate_recovery_parent(&store.directory, checkout, &[])?;
            stores.push(store);
            if create {
                break;
            }
        }
        Ok(stores)
    }

    fn batches(&self) -> io::Result<Vec<OsString>> {
        let names =
            // Room for the lock, a batch in progress and leftover exports.
            fs_safety::directory_entries_beneath(&self.directory, Path::new(""), MAX_BATCHES + 32)
                .map_err(io::Error::other)?;
        Ok(names.into_iter().filter(|name| is_batch_id(name)).collect())
    }

    /// A private directory on the checkout's filesystem for [`Batch::expect`].
    pub(super) fn export_directory(&self) -> io::Result<tempfile::TempDir> {
        // This holds the store's lock, so any other export was interrupted.
        for entry in std::fs::read_dir(self.directory.path())? {
            let entry = entry?;
            if entry.file_name().as_bytes().starts_with(EXPORT.as_bytes()) {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
        tempfile::Builder::new()
            .prefix(EXPORT)
            .tempdir_in(self.directory.path())
    }

    fn batch(&self, id: &OsStr) -> io::Result<Root> {
        if !is_batch_id(id) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid discard recovery ID",
            ));
        }
        fs_safety::open_directory_beneath(&self.directory, Path::new(id)).map_err(io::Error::other)
    }

    pub(super) fn begin(&self, checkout: &Root, paths: &[RepoPath]) -> io::Result<Batch> {
        self.begin_batch(checkout, paths, None)
    }

    /// A batch for the one `path` whose conflict `record` is.
    pub(super) fn begin_conflict(
        &self,
        checkout: &Root,
        path: &RepoPath,
        record: &ConflictRecord,
    ) -> io::Result<Batch> {
        self.begin_batch(checkout, std::slice::from_ref(path), Some(record))
    }

    fn begin_batch(
        &self,
        checkout: &Root,
        paths: &[RepoPath],
        conflict: Option<&ConflictRecord>,
    ) -> io::Result<Batch> {
        let manifest = encode_manifest(conflict.is_some(), checkout, paths)?;
        let mut held = Vec::new();
        for id in self.batches()? {
            let batch = self.batch(&id)?;
            let modified = batch.metadata()?.modified()?;
            if expired(modified) {
                // One that can't go must not stop every later discard.
                let _ = remove_batch(&self.directory, &batch);
                continue;
            }
            let mut size = Size::default();
            for name in
                fs_safety::directory_entries_beneath(&batch, Path::new(""), MAX_FILES + RECORDS)
                    .map_err(io::Error::other)?
            {
                size.files += 1;
                size.bytes += fs_safety::metadata_beneath(&batch, Path::new(&name))
                    .map_err(io::Error::other)?
                    .len();
            }
            held.push(Held { modified, id, size });
        }
        held.sort_by(|a, b| b.modified.cmp(&a.modified));
        let mut remaining = Quota {
            held,
            own: Size::default(),
        };
        remaining.reserve(manifest.len() as u64)?;
        remaining.reserve(0)?; // The placeholder used to reject directories atomically.

        // The temporary directory owns setup cleanup until the receipt is durable.
        // Once a source can move, only expiry or restore may retire its record.
        let staging = tempfile::Builder::new()
            .prefix("discard-")
            .rand_bytes(16)
            .tempdir_in(self.directory.path())?;
        let directory = Root::open_local(staging.path())?;
        let mut receipt = fs_safety::open_or_create_within(&directory, OsStr::new(MANIFEST), 0o600)
            .map_err(io::Error::other)?;
        receipt.write_all(&manifest)?;
        receipt.sync_all()?;
        if let Some(record) = conflict {
            write_record(&directory, CONFLICT, &serde_json::to_vec(record)?)?;
        }
        fs_safety::open_or_create_within(&directory, OsStr::new(PENDING), 0o600)
            .map_err(io::Error::other)?;
        fs_safety::sync_directory(&directory)?;
        fs_safety::sync_directory(&self.directory)?;
        let _ = staging.keep();

        Ok(Batch {
            directory,
            remaining,
            kept: false,
        })
    }

    /// The saved discards of this checkout, and those that seem to be its but
    /// can't be put back into it.
    pub(super) fn list(&self, checkout: &Root) -> io::Result<Vec<Listed>> {
        let mut listed = Vec::new();
        for id in self.batches()? {
            match self.look_at(&id, checkout) {
                Ok(found) => listed.extend(found),
                // A damaged one must not hide the others.
                Err(error) => {
                    tracing::warn!(batch = ?id, %error, "skipped an unreadable saved discard");
                }
            }
        }
        Ok(listed)
    }

    fn look_at(&self, id: &OsStr, checkout: &Root) -> io::Result<Option<Listed>> {
        let batch = self.batch(id)?;
        let Some(Retained { here, mut paths }) = Retained::read(&batch, checkout)? else {
            return Ok(None);
        };
        if !here {
            // Of a file that was deleted there is no copy to point to.
            paths.retain(|(slot, _)| fs_safety::metadata_beneath(&batch, Path::new(slot)).is_ok());
        }
        if paths.is_empty() {
            return Ok(None);
        }
        let changed = batch.metadata()?.modified()?;
        let dismissed = fs_safety::metadata_beneath(&batch, Path::new(DISMISSED)).is_ok();
        let (slots, paths) = paths
            .into_iter()
            .map(|(slot, path)| (slot.to_string_lossy().into_owned(), path))
            .unzip();
        Ok(Some(Listed {
            changed,
            offered: !dismissed && !expired(changed),
            here,
            folder: batch.path().to_path_buf(),
            slots,
            saved: SavedDiscard {
                recovery: id.to_string_lossy().into_owned(),
                paths,
                // One this can't read is still listed, and says so when it is
                // to be put back.
                conflict: fs_safety::metadata_beneath(&batch, Path::new(CONFLICT)).is_ok(),
            },
        }))
    }

    /// Marks the batch `id` names, if this store has it. That moves and
    /// deletes nothing, so it doesn't matter which checkout asks.
    pub(super) fn dismiss(&self, id: &str) -> io::Result<bool> {
        let Some(batch) = self.batch_named(id)? else {
            return Ok(false);
        };
        let changed = batch.metadata()?.modified()?;
        fs_safety::open_or_create_within(&batch, OsStr::new(DISMISSED), 0o600)
            .map_err(io::Error::other)?;
        // The date says when the batch expires and which one goes first.
        File::open(batch.path())?.set_modified(changed)?;
        Ok(true)
    }

    /// The files saved from this checkout that aren't due to go. One batch that
    /// can't be read is an error, unless it is another checkout's.
    pub(super) fn files(&self, checkout: &Root) -> io::Result<Vec<DiscardedFile>> {
        let mut files = Vec::new();
        for id in self.batches()? {
            let saved = fs_safety::metadata_beneath(&self.directory, Path::new(&id))
                .map_err(io::Error::other)?;
            if expired(saved.modified()?) {
                continue;
            }
            let folder = self.directory.path().join(&id);
            let retained = self
                .batch(&id)
                .and_then(|batch| Ok(Retained::read(&batch, checkout)?.map(|found| (batch, found))))
                .map_err(|error| io::Error::other(format!("{}: {error}", folder.display())))?;
            let Some((batch, Retained { here: true, paths })) = retained else {
                continue;
            };
            files.extend(
                paths
                    .into_iter()
                    // There is no copy of a file that had been deleted.
                    .filter(|(slot, _)| {
                        fs_safety::metadata_beneath(&batch, Path::new(&absence(slot))).is_err()
                    })
                    .map(|(slot, path)| DiscardedFile {
                        path,
                        copy: folder.join(slot),
                    }),
            );
        }
        Ok(files)
    }

    pub(super) fn remove_batch(&self, batch: &Root) -> io::Result<()> {
        remove_batch(&self.directory, batch)?;
        fs_safety::sync_directory(&self.directory)
    }

    /// Whether the batch was worth keeping. Only then does it take the place
    /// of the oldest ones.
    pub(super) fn finish(&self, mut batch: Batch) -> io::Result<bool> {
        if batch.kept {
            fs_safety::sync_directory(&batch.directory)?;
            for id in batch.remaining.outgrown() {
                if let Ok(oldest) = self.batch(&id) {
                    let _ = remove_batch(&self.directory, &oldest);
                }
            }
        } else {
            self.remove_batch(&batch.directory)?;
        }
        Ok(batch.kept)
    }

    /// The batch `id` names, or `None` when this store doesn't have it.
    fn batch_named(&self, id: &str) -> io::Result<Option<Root>> {
        if !is_batch_id(OsStr::new(id)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid discard recovery ID",
            ));
        }
        match fs_safety::open_directory_beneath(&self.directory, Path::new(id)) {
            Ok(batch) => Ok(Some(batch)),
            Err(error) if error.is_not_found() => Ok(None),
            Err(error) => Err(io::Error::other(error)),
        }
    }

    pub(super) fn for_restore(
        &self,
        checkout: &Root,
        id: &str,
    ) -> io::Result<Option<(Root, Vec<(OsString, RepoPath)>)>> {
        let Some(batch) = self.batch_named(id)? else {
            return Ok(None);
        };
        Ok(Retained::read(&batch, checkout)?
            .filter(|retained| retained.here)
            .map(|retained| (batch, retained.paths)))
    }
}

/// A saved discard, as one checkout sees it.
pub(super) struct Listed {
    pub(super) changed: SystemTime,
    pub(super) saved: SavedDiscard,
    /// Whether to bring it up unasked: it is neither dismissed nor due to go.
    pub(super) offered: bool,
    /// Whether it can be put back into this checkout.
    pub(super) here: bool,
    /// Where its copies are.
    pub(super) folder: PathBuf,
    /// What the copy of each of its paths is called there.
    pub(super) slots: Vec<String>,
}

fn lock_until(lock: &File, until: Option<Instant>) -> io::Result<()> {
    let Some(until) = until else {
        return lock.lock();
    };
    loop {
        match lock.try_lock() {
            Err(TryLockError::WouldBlock) if Instant::now() < until => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(TryLockError::WouldBlock) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "a discard or an undo is still running; try again once it is done",
                ));
            }
            taken => return taken.map_err(io::Error::from),
        }
    }
}

/// Whether a batch that last changed then goes with the next discard.
fn expired(changed: SystemTime) -> bool {
    changed.elapsed().is_ok_and(|elapsed| elapsed >= RETENTION)
}

pub(super) struct Batch {
    directory: Root,
    remaining: Quota,
    /// Whether the batch holds anything a person could want back.
    kept: bool,
}

#[derive(Clone, Copy, Default)]
struct Size {
    files: usize,
    bytes: u64,
}

/// An earlier discard's saved files.
struct Held {
    modified: SystemTime,
    id: OsString,
    size: Size,
}

/// What this discard may still save. The newest discard is the likeliest to
/// be a mistake, so it takes the space of the oldest ones rather than being
/// refused until they expire.
struct Quota {
    /// Newest first.
    held: Vec<Held>,
    own: Size,
}

impl Quota {
    fn reserve(&mut self, bytes: u64) -> io::Result<()> {
        let own = Size {
            files: self.own.files + 1,
            bytes: self.own.bytes.saturating_add(bytes),
        };
        if own.files > MAX_FILES || own.bytes > MAX_BYTES {
            return Err(past_limit());
        }
        self.own = own;
        Ok(())
    }

    /// The oldest batches that no longer fit beside this one.
    fn outgrown(&mut self) -> Vec<OsString> {
        let mut outgrown = Vec::new();
        loop {
            let used = self.held.iter().fold(self.own, |used, held| Size {
                files: used.files + held.size.files,
                bytes: used.bytes.saturating_add(held.size.bytes),
            });
            if used.files <= MAX_FILES && used.bytes <= MAX_BYTES && self.held.len() < MAX_BATCHES {
                return outgrown;
            }
            match self.held.pop() {
                Some(oldest) => outgrown.push(oldest.id),
                None => return outgrown,
            }
        }
    }
}

fn past_limit() -> io::Error {
    io::Error::other(format!(
        "one discard can save at most {} MB in {MAX_FILES} files for undo, and this would pass \
         that storage limit; take fewer files at once, or use Git in a terminal, which can't be \
         undone",
        MAX_BYTES / (1024 * 1024)
    ))
}

/// What stands at a tracked path before Git restores it.
pub(super) enum TrackedEntry {
    Absent {
        /// The filesystem its folder is on, or would be made on.
        device: u64,
    },
    File {
        parent: Root,
        name: OsString,
        metadata: Box<Metadata>,
    },
    Directory,
}

/// Tells a tracked path's entry apart from a later one, without holding its
/// folder open: a discard may cover more files than a process may open.
#[derive(PartialEq)]
pub(super) enum TrackedStamp {
    Absent,
    File((u64, u64), FileRevision),
    Directory,
}

impl TrackedEntry {
    pub(super) fn stamp(&self) -> TrackedStamp {
        match self {
            Self::Absent { .. } => TrackedStamp::Absent,
            Self::File { metadata, .. } => {
                TrackedStamp::File(identity(metadata), FileRevision::from_metadata(metadata))
            }
            Self::Directory => TrackedStamp::Directory,
        }
    }

    pub(super) fn read(checkout: &Root, path: &RepoPath) -> io::Result<Self> {
        let (parent, name) = match fs_safety::open_parent_beneath(checkout, path.as_path()) {
            Ok(found) => found,
            Err(error) if error.is_not_found() => {
                return Ok(Self::Absent {
                    device: nearest_folder(checkout, path)?.metadata()?.dev(),
                });
            }
            // Git would delete whatever took the folder's place.
            Err(error) => {
                return Err(io::Error::other(format!(
                    "something else has taken the place of its folder: {error}"
                )));
            }
        };
        match fs_safety::metadata_beneath(&parent, Path::new(&name)) {
            Ok(metadata) if metadata.is_dir() => Ok(Self::Directory),
            Ok(metadata) if metadata.is_file() || metadata.is_symlink() => Ok(Self::File {
                parent,
                name,
                metadata: Box::new(metadata),
            }),
            Ok(_) => Err(io::Error::other(
                "only regular files and symlinks can be discarded",
            )),
            Err(error) if error.is_not_found() => Ok(Self::Absent {
                device: parent.metadata()?.dev(),
            }),
            Err(error) => Err(io::Error::other(error)),
        }
    }
}

/// The deepest folder above `path` that exists.
fn nearest_folder(checkout: &Root, path: &RepoPath) -> io::Result<Root> {
    for folder in path.as_path().ancestors().skip(1) {
        if folder.as_os_str().is_empty() {
            break;
        }
        match fs_safety::open_directory_beneath(checkout, folder) {
            Err(error) if error.is_not_found() => {}
            found => return found.map_err(io::Error::other),
        }
    }
    checkout.try_clone()
}

impl Batch {
    /// Removes the folders that preserving `path` emptied.
    pub(super) fn prune_empty_parents(&self, checkout: &Root, path: &RepoPath) {
        prune_empty_parents(&self.directory, checkout, path);
    }

    pub(super) fn id(&self) -> String {
        self.directory
            .path()
            .file_name()
            .and_then(OsStr::to_str)
            .expect("validated ASCII batch ID")
            .to_owned()
    }

    /// Copies a tracked path's working contents here, leaving the original
    /// for Git to replace.
    pub(super) fn save(&mut self, position: usize, entry: &TrackedEntry) -> io::Result<()> {
        let slot = position.to_string();
        // A folder's, since a file in an overlay can report another one's.
        let device = match entry {
            TrackedEntry::Absent { device } => Some(*device),
            TrackedEntry::File { parent, .. } => Some(parent.metadata()?.dev()),
            TrackedEntry::Directory => None,
        };
        if let Some(device) = device
            && device != self.directory.metadata()?.dev()
        {
            return Err(io::Error::other(
                "its folder is on another filesystem, where undo could not put it back",
            ));
        }
        match entry {
            TrackedEntry::Absent { .. } => {
                self.remaining.reserve(0)?;
                fs_safety::open_or_create_within(
                    &self.directory,
                    OsStr::new(&absence(OsStr::new(&slot))),
                    0o600,
                )
                .map_err(io::Error::other)?;
            }
            TrackedEntry::File {
                parent,
                name,
                metadata,
            } if metadata.is_symlink() => {
                self.remaining.reserve(metadata.len())?;
                let target = fs_safety::read_link_beneath(parent, Path::new(name))
                    .map_err(io::Error::other)?;
                let target = CString::new(target.into_os_string().into_encoded_bytes())?;
                let slot = CString::new(slot)?;
                // SAFETY: both strings and the retained directory descriptor
                // outlive symlinkat, and the slot is a single component.
                if unsafe {
                    libc::symlinkat(target.as_ptr(), self.directory.descriptor(), slot.as_ptr())
                } != 0
                {
                    return Err(io::Error::last_os_error());
                }
            }
            TrackedEntry::File {
                parent,
                name,
                metadata,
            } => {
                self.remaining.reserve(metadata.len())?;
                let input =
                    fs_safety::open_beneath(parent, Path::new(name)).map_err(io::Error::other)?;
                if FileRevision::of(&input)? != FileRevision::from_metadata(metadata) {
                    return Err(changed_while_saving());
                }
                // Git gives the file it writes the user's own ownership, so
                // a group this copy cannot take is no reason to refuse.
                self.publish_copy(&input, metadata, OsStr::new(&slot), Original::Left)?;
            }
            TrackedEntry::Directory => {
                return Err(io::Error::other("a folder has taken the file's place"));
            }
        }
        self.kept = true;
        Ok(())
    }

    /// Names a path whose file stays as it is, for a batch that holds only
    /// its [`ConflictRecord`]. [`forget_nothing`] takes the name back.
    pub(super) fn save_nothing(&mut self, position: usize) -> io::Result<()> {
        self.remaining.reserve(0)?;
        let slot = OsString::from(position.to_string());
        fs_safety::open_or_create_within(&self.directory, &absence(&slot), 0o600)
            .map_err(io::Error::other)?;
        self.kept = true;
        Ok(())
    }

    /// Drops the copy of a path the discard will not touch after all.
    pub(super) fn forget(&self, position: usize) -> io::Result<()> {
        let slot = OsString::from(position.to_string());
        for name in [absence(&slot), slot] {
            match fs_safety::unlink_within(&self.directory, &name) {
                Ok(()) => {}
                Err(error) if error.is_not_found() => {}
                Err(error) => return Err(io::Error::other(error)),
            }
        }
        Ok(())
    }

    /// Leaves nothing to undo, for a discard that changed nothing.
    pub(super) fn abandon(&mut self) {
        self.kept = false;
    }

    /// Records what Git will write at each saved tracked path, by position,
    /// before it does. Undo replaces exactly that, so it needs no word from a
    /// discard that was interrupted, and takes nobody else's write for Git's.
    pub(super) fn expect(&self, written: &[(usize, String)]) -> io::Result<()> {
        self.flush(written.iter().map(|(position, _)| *position))?;
        let receipt = written
            .iter()
            .map(|(position, written)| format!("{position} {written}\n"))
            .collect::<String>();
        write_record(&self.directory, LEFT, receipt.as_bytes())
    }

    /// The [`fingerprint`] of what was saved for `position`.
    pub(super) fn saved(&self, position: usize) -> io::Result<String> {
        fingerprint(&self.directory, Path::new(&position.to_string()))
    }

    /// Puts back what [`Self::preserve`] took from `path`, unless something
    /// stands there by now, and leaves nothing to undo.
    pub(super) fn put_back(
        &mut self,
        checkout: &Root,
        position: usize,
        path: &RepoPath,
    ) -> io::Result<()> {
        let slot = OsString::from(position.to_string());
        move_into_place(&self.directory, &slot, checkout, path)?;
        // The file is back whether or not the disk says so.
        let _ = sync_restored(&self.directory, checkout, std::slice::from_ref(path));
        self.kept = false;
        Ok(())
    }

    /// Makes the copies [`Self::save`] took durable, before Git replaces the
    /// originals.
    fn flush(&self, positions: impl ExactSizeIterator<Item = usize>) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        if positions.len() > FLUSH_TOGETHER {
            use std::os::fd::AsRawFd;
            let directory = File::open(self.directory.path())?;
            // SAFETY: the descriptor stays open through the call.
            return match unsafe { libc::syncfs(directory.as_raw_fd()) } {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            };
        }
        for position in positions {
            let slot = position.to_string();
            let slot = Path::new(&slot);
            match fs_safety::metadata_beneath(&self.directory, slot) {
                Ok(metadata) if metadata.is_file() => {
                    fs_safety::open_beneath(&self.directory, slot)
                        .map_err(io::Error::other)?
                        .sync_all()?;
                }
                Ok(_) => {}
                Err(error) if error.is_not_found() => {}
                Err(error) => return Err(io::Error::other(error)),
            }
        }
        Ok(())
    }

    /// Forgets the saved paths that still hold what was saved now that Git
    /// has run, because it refused or had nothing to do there.
    pub(super) fn settle<'a>(
        &mut self,
        checkout: &Root,
        saved: impl IntoIterator<Item = (usize, &'a RepoPath)>,
    ) -> io::Result<()> {
        let mut kept = false;
        for (position, path) in saved {
            let copy = self.saved(position)?;
            // One that can't be read is no reason to give up its copy.
            if fingerprint(checkout, path.as_path()).is_ok_and(|now| now == copy) {
                self.forget(position)?;
            } else {
                kept = true;
            }
        }
        self.kept = kept;
        Ok(())
    }

    pub(super) fn preserve(
        &mut self,
        parent: &Root,
        name: &OsStr,
        position: usize,
        metadata: &Metadata,
    ) -> io::Result<Option<String>> {
        self.remaining.reserve(metadata.len())?;
        let slot = position.to_string();
        let old = CString::new(name.as_bytes())?;
        let new = CString::new(slot.as_bytes())?;
        // A regular placeholder makes rename refuse a directory atomically.
        // A crash before rename leaves a hard link to "pending", which restore
        // skips. Both operations use the same held destination directory.
        let recovery = self.directory.descriptor();
        // SAFETY: the call takes no arguments and can't fail.
        if metadata.is_file() && metadata.uid() != unsafe { libc::geteuid() } {
            // Putting a file back can take a hard link, which another user's
            // file may refuse. That is found out while it is still in place.
            // SAFETY: both names are single components and both directory
            // descriptors stay open.
            let linked = unsafe {
                libc::linkat(parent.descriptor(), old.as_ptr(), recovery, new.as_ptr(), 0)
            };
            if linked != 0 {
                let error = io::Error::last_os_error();
                return Err(io::Error::new(
                    error.kind(),
                    format!("it belongs to another user and can't be kept for undo: {error}"),
                ));
            }
            fs_safety::unlink_within(&self.directory, OsStr::new(&slot))
                .map_err(io::Error::other)?;
        }
        // SAFETY: both names are single components and the retained directory
        // descriptor stays open through linkat.
        if unsafe { libc::linkat(recovery, c"pending".as_ptr(), recovery, new.as_ptr(), 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: both names are single components and both directory descriptors
        // stay open. The destination belongs solely to this locked private batch.
        let result =
            unsafe { libc::renameat(parent.descriptor(), old.as_ptr(), recovery, new.as_ptr()) };
        if result != 0 {
            return self.not_taken(OsStr::new(&slot), io::Error::last_os_error());
        }
        let slot = OsStr::new(&slot);
        let preserved = self.seal(slot, metadata);
        if let Err(error) = preserved {
            match fs_safety::publish_new_between(&self.directory, slot, parent, name) {
                Ok(()) => return Err(error),
                Err(rollback) => {
                    // Another entry may now occupy the original name. Keep
                    // the moved file rather than replacing that entry.
                    self.kept = true;
                    return Ok(Some(format!(
                        "{error}; the file remains in discard recovery because it could not be put back: {rollback}"
                    )));
                }
            }
        }
        self.kept = true;
        Ok(None)
    }

    /// Settles a move into `slot` that failed with `error`. On a network folder
    /// it may have happened all the same, and then the slot has the only copy.
    fn not_taken(&mut self, slot: &OsStr, error: io::Error) -> io::Result<Option<String>> {
        // Opened, since a network folder may remember an entry that is gone.
        let placeholder = fs_safety::open_beneath(&self.directory, Path::new(slot))
            .map_err(io::Error::other)
            .and_then(|file| file.metadata())
            .and_then(|slot| {
                fs_safety::metadata_beneath(&self.directory, Path::new(PENDING))
                    .map(|pending| identity(&pending) == identity(&slot))
                    .map_err(io::Error::other)
            });
        if matches!(placeholder, Ok(true)) {
            // Left behind, it restores nothing.
            let _ = fs_safety::unlink_within(&self.directory, slot);
            return Err(error);
        }
        self.kept = true;
        Ok(Some(format!(
            "{error}; if the file is gone, it is kept in {}, copy it from there",
            self.directory.path().join(slot).display()
        )))
    }

    fn seal(&self, slot: &OsStr, selected: &Metadata) -> io::Result<()> {
        let path = Path::new(slot);
        let saved = fs_safety::metadata_beneath(&self.directory, path).map_err(io::Error::other)?;
        if identity(&saved) != identity(selected)
            || saved.len() != selected.len()
            || saved.mode() != selected.mode()
            || saved.mtime() != selected.mtime()
            || saved.mtime_nsec() != selected.mtime_nsec()
        {
            return Err(io::Error::other(
                "the file changed while it was being preserved",
            ));
        }
        if saved.is_symlink() {
            return Ok(());
        }

        // An open writer or another hard link could still change the moved
        // inode. Publish an independent copy while retaining the moved file
        // until the copy contains a complete, stable revision.
        let input = fs_safety::open_beneath(&self.directory, path).map_err(io::Error::other)?;
        self.publish_copy(&input, &saved, slot, Original::Taken)
    }

    /// Publishes a complete, stable copy of `input` in `slot`.
    fn publish_copy(
        &self,
        input: &File,
        saved: &Metadata,
        slot: &OsStr,
        original: Original,
    ) -> io::Result<()> {
        let revision = FileRevision::from_metadata(saved);
        let (mut copy, temporary) =
            fs_safety::create_temporary_in(&self.directory, 0o600).map_err(io::Error::other)?;
        let result = (|| {
            let written = io::copy(&mut input.take(saved.len() + 1), &mut copy)?;
            match fs_safety::copy_ownership(input, &copy) {
                Err(error) if original == Original::Taken => return Err(error),
                _ => {}
            }
            copy.set_permissions(saved.permissions())?;
            fs_safety::copy_access_acl(input, &copy)?;
            if copy.metadata()?.mode() != saved.mode() {
                return Err(io::Error::other(
                    "the filesystem could not preserve the original file mode",
                ));
            }
            if written != saved.len() || FileRevision::of(input)? != revision {
                return Err(changed_while_saving());
            }
            if original == Original::Taken {
                copy.sync_all()?;
            }
            fs_safety::rename_within(&self.directory, &temporary, slot).map_err(io::Error::other)
        })();
        if result.is_err() {
            let _ = fs_safety::unlink_within(&self.directory, &temporary);
        }
        result
    }
}

/// Writes a record that is there whole or not at all.
fn write_record(batch: &Root, name: &str, contents: &[u8]) -> io::Result<()> {
    let (mut file, temporary) =
        fs_safety::create_temporary_in(batch, 0o600).map_err(io::Error::other)?;
    file.write_all(contents)?;
    file.sync_all()?;
    fs_safety::rename_within(batch, &temporary, OsStr::new(name)).map_err(io::Error::other)?;
    fs_safety::sync_directory(batch)
}

/// Where a copy's original is.
#[derive(Clone, Copy, PartialEq)]
enum Original {
    /// Already moved out of the checkout: the copy has to be complete and
    /// durable before it replaces it.
    Taken,
    /// Still in the checkout until Git replaces it, after [`Batch::flush`].
    Left,
}

fn changed_while_saving() -> io::Error {
    io::Error::other("the file changed while it was being copied")
}

/// The entry that says a tracked path had no file when it was discarded.
fn absence(slot: &OsStr) -> OsString {
    let mut name = OsString::from("absent-");
    name.push(slot);
    name
}

/// Removes the folders above `path` that are now empty, never the checkout
/// itself. Git shows no empty folder, so nothing else would say they remain.
///
/// One whose permissions or owner a new folder there would not get stays: what
/// is put back later makes its folders anew, and could not give those back.
fn prune_empty_parents(batch: &Root, checkout: &Root, path: &RepoPath) {
    let Ok(plain) = plain_access(batch) else {
        return;
    };
    let mut directory = path.as_path().parent();
    while let Some(empty) = directory.filter(|path| !path.as_os_str().is_empty()) {
        let removed = fs_safety::open_parent_beneath(checkout, empty)
            .map_err(io::Error::other)
            .and_then(|(parent, name)| {
                let folder = fs_safety::metadata_beneath(&parent, Path::new(&name))
                    .map_err(io::Error::other)?;
                if Access::of(&folder) != plain.inherit(&parent.metadata()?) {
                    return Err(io::Error::other("the folder has permissions of its own"));
                }
                fs_safety::remove_directory_within(&parent, &name).map_err(io::Error::other)
            });
        if removed.is_err() {
            return;
        }
        directory = empty.parent();
    }
}

/// Who may use a file or folder.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Access {
    mode: u32,
    owner: u32,
    group: u32,
}

impl Access {
    const SETGID: u32 = 0o2000;

    fn of(metadata: &Metadata) -> Self {
        Self {
            mode: metadata.mode() & 0o7777,
            owner: metadata.uid(),
            group: metadata.gid(),
        }
    }

    /// What a folder made in `parent` gets when one made elsewhere gets this.
    /// Darwin always takes the parent's group; Linux only from a setgid
    /// folder, with the bit.
    fn inherit(self, parent: &Metadata) -> Self {
        let setgid = parent.mode() & Self::SETGID;
        Self {
            mode: self.mode | if cfg!(target_os = "macos") { 0 } else { setgid },
            group: if cfg!(target_os = "macos") || setgid != 0 {
                parent.gid()
            } else {
                self.group
            },
            ..self
        }
    }
}

/// What a new folder gets from this process. Its umask can be read only by
/// changing it for every thread, so a file made in the private batch shows it.
fn plain_access(batch: &Root) -> io::Result<Access> {
    const SAMPLE: &str = "sample";
    let sample = fs_safety::open_or_create_within(batch, OsStr::new(SAMPLE), 0o777)
        .map_err(io::Error::other)?;
    fs_safety::unlink_within(batch, OsStr::new(SAMPLE)).map_err(io::Error::other)?;
    Ok(Access::of(&sample.metadata()?))
}

/// Deletes a batch, unless it holds the only copy of a write that an undo set
/// aside and could not return. See [`return_newer`].
fn remove_batch(store: &Root, batch: &Root) -> io::Result<()> {
    let names = fs_safety::directory_entries_beneath(batch, Path::new(""), MAX_FILES + RECORDS)
        .map_err(io::Error::other)?;
    let slot = |name: &OsString| {
        let slot = name.as_bytes().strip_prefix(ASIDE.as_bytes())?;
        Some(OsStr::from_bytes(slot).to_owned())
    };
    if names.iter().any(|name| slot(name).is_some()) {
        let left = left_by_git(batch)?;
        for name in &names {
            if let Some(slot) = slot(name)
                && left.get(&slot) != Some(&fingerprint(batch, Path::new(name))?)
            {
                return Err(newer_kept(batch, name, "copy it from there if you need it"));
            }
        }
    }
    for name in names {
        fs_safety::unlink_within(batch, &name).map_err(io::Error::other)?;
    }
    let name = batch
        .path()
        .file_name()
        .expect("batch is a child of the store");
    let named = fs_safety::metadata_beneath(store, Path::new(name)).map_err(io::Error::other)?;
    if identity(&named) != identity(&batch.metadata()?) {
        return Err(io::Error::other("the discard recovery directory changed"));
    }
    fs_safety::remove_directory_within(store, name).map_err(io::Error::other)
}

/// Puts one saved path back. `left` is what Git wrote there when the path was
/// tracked: only exactly that is replaced. [`sync_restored`] makes it durable.
pub(super) fn restore_path(
    batch: &Root,
    slot: &OsStr,
    left: Option<&str>,
    checkout: &Root,
    path: &RepoPath,
) -> io::Result<()> {
    check_folders(checkout, path)?;
    let Some(left) = left else {
        return return_file(batch, slot, checkout, path);
    };
    let mut aside = OsString::from(ASIDE);
    aside.push(slot);
    return_newer(batch, &aside, left, checkout, path)?;
    let current = fingerprint(checkout, path.as_path())?;
    if current == fingerprint(batch, Path::new(slot))? {
        // The discard was interrupted before Git got here, or someone has put
        // the same thing back.
        for name in [&absence(slot), &slot.to_owned()] {
            match fs_safety::unlink_within(batch, name) {
                Err(error) if !error.is_not_found() => return Err(io::Error::other(error)),
                _ => {}
            }
        }
    } else if current == ABSENT {
        // With nothing at the path there is nothing to lose there: the discard
        // or an earlier undo was interrupted, or the file has been deleted
        // since.
        return_file(batch, slot, checkout, path)?;
    } else if current == left {
        replace(batch, slot, &aside, left, checkout, path)?;
    } else {
        return Err(changed());
    }
    Ok(())
}

/// Ends the undo of a [`Batch::save_nothing`].
pub(super) fn forget_nothing(batch: &Root, slot: &OsStr) -> io::Result<()> {
    fs_safety::unlink_within(batch, &absence(slot)).map_err(io::Error::other)
}

/// Says what to do about a file or link that has taken the place of a folder
/// above `path`. Undo never goes through one, whatever this sees.
fn check_folders(checkout: &Root, path: &RepoPath) -> io::Result<()> {
    for folder in path.as_path().ancestors().skip(1) {
        if folder.as_os_str().is_empty() {
            break;
        }
        // Beneath the one in the way there is only an error to read.
        if fs_safety::metadata_beneath(checkout, folder).is_ok_and(|found| !found.is_dir()) {
            return Err(io::Error::other(format!(
                "{} is no longer a folder; move or rename it, then undo again",
                folder.display()
            )));
        }
    }
    Ok(())
}

/// Replaces what Git left at `path`, which has just been seen there, with the
/// saved copy. The file is taken away first and looked at again, so that a
/// write in between is noticed rather than lost.
fn replace(
    batch: &Root,
    slot: &OsStr,
    aside: &OsStr,
    left: &str,
    checkout: &Root,
    path: &RepoPath,
) -> io::Result<()> {
    let (parent, name) =
        fs_safety::open_parent_beneath(checkout, path.as_path()).map_err(io::Error::other)?;
    fs_safety::take_into_private(&parent, &name, batch, aside)
        .map_err(|error| not_moved(error, batch, slot))?;
    let put_back = || fs_safety::publish_new_between(batch, aside, &parent, &name);
    let taken = fingerprint(batch, Path::new(aside));
    if !taken.as_ref().is_ok_and(|taken| taken == left) {
        return Err(match put_back() {
            Ok(()) => taken.err().unwrap_or_else(changed),
            Err(_) => newer_kept(batch, aside, MAKE_ROOM),
        });
    }
    let restored = match fs_safety::metadata_beneath(batch, Path::new(slot)) {
        Ok(_) => return_file(batch, slot, checkout, path),
        // The file had been deleted, so taking Git's away is the undo.
        Err(error) if error.is_not_found() => {
            prune_empty_parents(batch, checkout, path);
            fs_safety::unlink_within(batch, &absence(slot)).map_err(io::Error::other)
        }
        Err(error) => Err(io::Error::other(error)),
    };
    if let Err(error) = restored {
        // Something else may stand at the path by now. Git has this file
        // anyway.
        let _ = put_back();
        return Err(error);
    }
    drop_gits(batch, aside, left)
}

/// Deletes the file set aside while it is still what Git wrote, and has.
fn drop_gits(batch: &Root, aside: &OsStr, left: &str) -> io::Result<()> {
    // Where nothing was left there is nothing to have set aside.
    if left != ABSENT && fingerprint(batch, Path::new(aside))? == left {
        fs_safety::unlink_within(batch, aside).map_err(io::Error::other)?;
    }
    Ok(())
}

/// Returns a file an earlier undo took away that turned out not to be Git's,
/// when something stood in its place by then or the undo was cut short. The
/// saved copy waits for that, so that undoing again still settles both.
fn return_newer(
    batch: &Root,
    aside: &OsStr,
    left: &str,
    checkout: &Root,
    path: &RepoPath,
) -> io::Result<()> {
    drop_gits(batch, aside, left)?;
    if fingerprint(batch, Path::new(aside))? == ABSENT {
        return Ok(());
    }
    move_into_place(batch, aside, checkout, path).map_err(|error| {
        if error.kind() == io::ErrorKind::AlreadyExists {
            newer_kept(batch, aside, MAKE_ROOM)
        } else {
            error
        }
    })
}

fn changed() -> io::Error {
    io::Error::other("the file changed after it was discarded; move or rename it, then undo again")
}

const MAKE_ROOM: &str = "move or rename what is in its place, then undo again";

fn newer_kept(batch: &Root, aside: &OsStr, remedy: &str) -> io::Error {
    io::Error::other(format!(
        "a newer version of the file is kept in {}; {remedy}",
        batch.path().join(aside).display()
    ))
}

/// `reason`, with where the saved file is, for one that can't be put back any
/// more.
pub(super) fn still_kept(batch: &Root, slot: &OsStr, reason: &str) -> String {
    match fs_safety::metadata_beneath(batch, Path::new(slot)) {
        Ok(_) => format!(
            "{reason}. The file as it was is kept in {}; copy it from there if you need it",
            batch.path().join(slot).display()
        ),
        Err(_) => reason.to_owned(),
    }
}

fn return_file(batch: &Root, slot: &OsStr, checkout: &Root, path: &RepoPath) -> io::Result<()> {
    touch(batch, slot);
    move_into_place(batch, slot, checkout, path)
}

/// Moves a file of the batch to `path`, never over anything there.
fn move_into_place(
    batch: &Root,
    entry: &OsStr,
    checkout: &Root,
    path: &RepoPath,
) -> io::Result<()> {
    let destination = path.as_path();
    let relative_parent = destination.parent().expect("validated repository path");
    let parent = fs_safety::create_directories_beneath(checkout, relative_parent, 0o777)
        .map_err(io::Error::other)?;
    let name = destination.file_name().expect("validated repository path");
    fs_safety::publish_new_between(batch, entry, &parent, name).map_err(|error| {
        if error.is_already_exists() {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "a file already exists at the original path; move or rename it, then undo again",
            )
        } else {
            not_moved(error, batch, entry)
        }
    })
}

/// Says where `entry` of the batch is, when the filesystem has no safe way to
/// put it back and undoing again would fail the same.
fn not_moved(error: fs_safety::ResolveError, batch: &Root, entry: &OsStr) -> io::Error {
    if error.lacks_exclusive_rename()
        && fs_safety::metadata_beneath(batch, Path::new(entry)).is_ok()
    {
        return io::Error::other(format!(
            "this folder's filesystem can't put the file back without the risk of replacing a \
             newer one; it is kept in {}, copy it from there",
            batch.path().join(entry).display()
        ));
    }
    io::Error::other(error)
}

/// Moves the file Git wrote for `path` in `export` to the checkout, never over
/// anything there.
pub(super) fn place(export: &Root, checkout: &Root, path: &RepoPath) -> io::Result<()> {
    let (folder, name) =
        fs_safety::open_parent_beneath(export, path.as_path()).map_err(io::Error::other)?;
    let written =
        fs_safety::metadata_beneath(&folder, Path::new(&name)).map_err(io::Error::other)?;
    if written.is_file() {
        let file = fs_safety::open_beneath(&folder, Path::new(&name)).map_err(io::Error::other)?;
        let around = nearest_folder(checkout, path)?.metadata()?;
        if around.mode() & 0o2000 != 0 {
            // A file made in a folder shared by a group is the group's. The
            // file matters more than that.
            let _ = std::os::unix::fs::fchown(&file, None, Some(around.gid()));
        }
        file.sync_all()?;
    }
    let destination = path.as_path();
    let parent = destination.parent().expect("validated repository path");
    let parent =
        fs_safety::create_directories_beneath(checkout, parent, 0o777).map_err(io::Error::other)?;
    let to = destination.file_name().expect("validated repository path");
    fs_safety::publish_new_between(&folder, &name, &parent, to).map_err(io::Error::other)
}

/// Dates a file now. A build since the discard has seen the path without this
/// content, and would take a file dated before that build as already built.
fn touch(directory: &Root, name: &OsStr) {
    let Ok(name) = CString::new(name.as_bytes()) else {
        return;
    };
    // The date matters less than putting the file back, so a failure is let
    // go. SAFETY: the name is NUL-terminated and the descriptor stays open;
    // no times means the current time.
    unsafe {
        libc::utimensat(
            directory.descriptor(),
            name.as_ptr(),
            std::ptr::null(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
}

/// Makes restored paths durable, with any folders created for them, before
/// their record is retired.
pub(super) fn sync_restored(batch: &Root, checkout: &Root, paths: &[RepoPath]) -> io::Result<()> {
    let folders = paths
        .iter()
        .flat_map(|path| path.as_path().ancestors().skip(1))
        .collect::<BTreeSet<_>>();
    // Deepest first, so that a folder is durable before its own entry is.
    for folder in folders.into_iter().rev() {
        if folder.as_os_str().is_empty() {
            fs_safety::sync_directory(checkout)?;
            continue;
        }
        match fs_safety::open_directory_beneath(checkout, folder) {
            Ok(directory) => fs_safety::sync_directory(&directory)?,
            // Undoing the discard of a deletion takes away the folders that
            // leaves empty.
            Err(error) if error.is_not_found() => {}
            Err(error) => return Err(io::Error::other(error)),
        }
    }
    fs_safety::sync_directory(batch)
}

fn identity(metadata: &Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

fn is_batch_id(name: &OsStr) -> bool {
    name.as_bytes()
        .strip_prefix(b"discard-")
        .is_some_and(|suffix| !suffix.is_empty() && suffix.iter().all(u8::is_ascii_alphanumeric))
}

/// Which folder a discard was made in, as far as that can be told later.
///
/// A store is only opened on its checkout's own filesystem, so the inode in a
/// record found there is one of that same filesystem, whatever is mounted
/// where by now. The number the kernel gives the filesystem's device adds
/// nothing to that and can be another one after a reboot. An inode number can
/// be used again, though, for a folder made after this one was deleted, and
/// the time the folder was made tells those apart where the filesystem keeps
/// it. A record without that time needs the same device as well, and a folder
/// that isn't known to be younger than the record.
#[derive(Clone, Copy)]
struct FolderStamp {
    device: u64,
    inode: u64,
    /// In nanoseconds since the epoch.
    born: Option<u128>,
}

impl FolderStamp {
    fn of(folder: &Metadata) -> Self {
        Self {
            device: folder.dev(),
            inode: folder.ino(),
            born: folder
                .created()
                .ok()
                .and_then(|born| born.duration_since(UNIX_EPOCH).ok())
                .map(|born| born.as_nanos()),
        }
    }

    fn encode(self, conflict: bool) -> String {
        let Self {
            device,
            inode,
            born,
        } = self;
        match (conflict, born) {
            (false, None) => format!("{FORMAT} {device} {inode}"),
            (true, None) => format!("{CONFLICT_FORMAT} {device} {inode}"),
            (false, Some(born)) => format!("{FORMAT_WITH_BIRTH} {device} {inode} {born}"),
            (true, Some(born)) => format!("{CONFLICT_FORMAT_WITH_BIRTH} {device} {inode} {born}"),
        }
    }

    fn decode(stamp: &[u8]) -> Option<Self> {
        let mut fields = std::str::from_utf8(stamp).ok()?.split(' ');
        let version = fields.next()?;
        let device = fields.next()?.parse().ok()?;
        let inode = fields.next()?.parse().ok()?;
        let born = match version {
            FORMAT | CONFLICT_FORMAT => None,
            FORMAT_WITH_BIRTH | CONFLICT_FORMAT_WITH_BIRTH => Some(fields.next()?.parse().ok()?),
            _ => return None,
        };
        fields.next().is_none().then_some(Self {
            device,
            inode,
            born,
        })
    }

    /// Whether this folder, recorded with a file made at `recorded`, is the
    /// one `now` describes.
    fn names(self, now: Self, recorded: Option<u128>) -> bool {
        self.inode == now.inode
            && match (self.born, now.born) {
                (Some(born), now) => now == Some(born),
                (None, None) => self.device == now.device,
                (None, Some(born)) => {
                    self.device == now.device && recorded.is_some_and(|recorded| born <= recorded)
                }
            }
    }
}

fn encode_manifest(conflict: bool, checkout: &Root, paths: &[RepoPath]) -> io::Result<Vec<u8>> {
    if paths.len() > MAX_FILES {
        return Err(past_limit());
    }
    let mut bytes = FolderStamp::of(&checkout.metadata()?)
        .encode(conflict)
        .into_bytes();
    bytes.push(0);
    bytes.extend_from_slice(checkout.path().as_os_str().as_bytes());
    bytes.push(0);
    for path in paths {
        if bytes.len() as u64 + path.as_bytes().len() as u64 + 1 > MAX_MANIFEST {
            return Err(io::Error::other("discard recovery path list is too large"));
        }
        bytes.extend_from_slice(path.as_bytes());
        bytes.push(0);
    }
    Ok(bytes)
}

/// What a batch still holds, by slot, for a checkout it seems to belong to.
struct Retained {
    /// Whether it was saved from this very folder, at the path it is at now.
    /// Only then may it be put back.
    here: bool,
    paths: Vec<(OsString, RepoPath)>,
}

impl Retained {
    /// `None` if it is another checkout's, which its path tells even where the
    /// rest is damaged.
    fn read(batch: &Root, checkout: &Root) -> io::Result<Option<Self>> {
        let marker = match fs_safety::metadata_beneath(batch, Path::new(PENDING)) {
            Ok(marker) => marker,
            Err(error) if error.is_not_found() => return Ok(None),
            Err(error) => return Err(io::Error::other(error)),
        };
        let mut receipt = match fs_safety::open_beneath(batch, Path::new(MANIFEST)) {
            Ok(receipt) => receipt,
            Err(error) if error.is_not_found() => return Ok(None),
            Err(error) => return Err(io::Error::other(error)),
        };
        let bytes = fs_safety::read_bounded(&mut receipt, MAX_MANIFEST)?;
        let incomplete = || io::Error::other("incomplete discard recovery manifest");
        let mut fields = bytes.splitn(3, |byte| *byte == 0);
        let (Some(stamp), Some(path), Some(names)) = (fields.next(), fields.next(), fields.next())
        else {
            return Err(incomplete());
        };
        let same_path = path == checkout.path().as_os_str().as_bytes();
        let Some(folder) = FolderStamp::decode(stamp) else {
            if same_path {
                return Err(io::Error::other("unknown discard recovery manifest"));
            }
            return Ok(None);
        };
        let same_folder = folder.names(
            FolderStamp::of(&checkout.metadata()?),
            FolderStamp::of(&marker).born,
        );
        // Without its time, a folder at another path may only have been given
        // the same inode number.
        if !same_path && !(same_folder && folder.born.is_some()) {
            return Ok(None);
        }
        let here = same_path && same_folder;
        let mut paths = Vec::new();
        if names.is_empty() {
            return Ok(Some(Self { here, paths }));
        }
        let names = names.strip_suffix(&[0]).ok_or_else(incomplete)?;
        for (position, name) in names.split(|byte| *byte == 0).enumerate() {
            let slot = OsString::from(position.to_string());
            for entry in [slot.clone(), absence(&slot)] {
                match fs_safety::metadata_beneath(batch, Path::new(&entry)) {
                    Ok(metadata) if identity(&metadata) != identity(&marker) => {
                        let path = RepoPath::from_bytes(name).map_err(io::Error::other)?;
                        paths.push((slot, path));
                        break;
                    }
                    Ok(_) => {}
                    Err(error) if error.is_not_found() => {}
                    Err(error) => return Err(io::Error::other(error)),
                }
            }
        }
        Ok(Some(Self { here, paths }))
    }
}

/// A conflict one side of which was chosen: everything needed to tell whether
/// it can still be put back, and to do so.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct ConflictRecord {
    pub(super) shown: ShownConflict,
    pub(super) keep: ConflictSide,
    /// Whether the file was replaced or taken away, rather than only the
    /// index changed, as for a submodule.
    pub(super) file: bool,
}

pub(super) fn conflict_record(batch: &Root) -> io::Result<Option<ConflictRecord>> {
    let mut record = match fs_safety::open_beneath(batch, Path::new(CONFLICT)) {
        Ok(record) => record,
        Err(error) if error.is_not_found() => return Ok(None),
        Err(error) => return Err(io::Error::other(error)),
    };
    let bytes = fs_safety::read_bounded(&mut record, MAX_MANIFEST)?;
    Ok(Some(serde_json::from_slice(&bytes)?))
}

/// What Git wrote at each tracked path of the batch, by slot. A path without
/// a record was untracked, and putting it back refuses to replace anything.
pub(super) fn left_by_git(batch: &Root) -> io::Result<HashMap<OsString, String>> {
    let mut receipt = match fs_safety::open_beneath(batch, Path::new(LEFT)) {
        Ok(receipt) => receipt,
        Err(error) if error.is_not_found() => return Ok(HashMap::new()),
        Err(error) => return Err(io::Error::other(error)),
    };
    let bytes = fs_safety::read_bounded(&mut receipt, MAX_MANIFEST)?;
    let text = String::from_utf8(bytes).map_err(io::Error::other)?;
    text.lines()
        .map(|line| {
            let (slot, left) = line
                .split_once(' ')
                .ok_or_else(|| io::Error::other("damaged discard recovery record"))?;
            Ok((slot.into(), left.to_owned()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use cagents::repository::GitFileLock;
    use std::{
        fs::{self, Permissions},
        os::unix::fs::PermissionsExt,
    };

    /// Checkouts that share a folder share its store. Listing from one
    /// waits while another's discard holds it, rather than failing.
    #[test]
    fn listing_waits_for_a_store_another_checkout_holds() {
        let fixture = tempfile::tempdir().unwrap();
        let open = |name: &str| {
            let path = fixture.path().join(name);
            fs::create_dir(&path).unwrap();
            Root::open(&path).unwrap()
        };
        let (first, second) = (open("first"), open("second"));
        let held = Store::open(&first, &first).unwrap();
        let shared = identity(&held.directory.metadata().unwrap());
        // A removal gives up in the end, as it can't tell what is in there.
        let busy = Store::existing(&second, &second, Some(Instant::now()));
        assert_eq!(busy.err().unwrap().kind(), io::ErrorKind::TimedOut);
        let (released, waiting) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                released.send(()).unwrap();
                drop(held);
            });
            // Stores come nearest first; a shared temporary directory above
            // the fixture may hold an unrelated one.
            let stores = Store::existing(&second, &second, None).unwrap();
            assert_eq!(
                stores
                    .first()
                    .map(|store| identity(&store.directory.metadata().unwrap())),
                Some(shared)
            );
            // The listing returned only once the holder let go.
            waiting.try_recv().unwrap();
        });
    }

    #[test]
    fn recovery_refuses_an_oversized_file_and_expires_old_batches() {
        let fixture = tempfile::tempdir().unwrap();
        let checkout = fixture.path().join("checkout");
        fs::create_dir(&checkout).unwrap();
        let checkout = Root::open(&checkout).unwrap();
        let store = Store::open(&checkout, &checkout).unwrap();
        let path = RepoPath::parse("oversized").unwrap();
        let file = File::create(checkout.path().join(path.as_path())).unwrap();
        file.set_len(MAX_BYTES + 1).unwrap();
        let mut batch = store.begin(&checkout, std::slice::from_ref(&path)).unwrap();
        assert!(
            batch
                .preserve(&checkout, path.as_os_str(), 0, &file.metadata().unwrap())
                .unwrap_err()
                .to_string()
                .contains("storage limit")
        );
        store.finish(batch).unwrap();
        assert_eq!(
            fs::metadata(checkout.path().join(path.as_path()))
                .unwrap()
                .len(),
            MAX_BYTES + 1
        );

        fs::write(checkout.path().join(path.as_path()), b"small").unwrap();
        let mut batch = store.begin(&checkout, std::slice::from_ref(&path)).unwrap();
        batch
            .preserve(&checkout, path.as_os_str(), 0, &file.metadata().unwrap())
            .unwrap();
        let old_batch = batch.directory.path().to_owned();
        store.finish(batch).unwrap();
        File::open(&old_batch)
            .unwrap()
            .set_modified(SystemTime::now() - RETENTION - Duration::from_secs(1))
            .unwrap();

        let next = store.begin(&checkout, &[path]).unwrap();
        assert!(!old_batch.exists());
        store.finish(next).unwrap();
    }

    /// A full store gives up its oldest discard instead of refusing the new
    /// one, which for a week would have left no way to discard anything.
    #[test]
    fn a_full_store_drops_its_oldest_discard_for_the_newest() {
        let fixture = tempfile::tempdir().unwrap();
        let checkout = fixture.path().join("checkout");
        fs::create_dir(&checkout).unwrap();
        let checkout = Root::open(&checkout).unwrap();
        let store = Store::open(&checkout, &checkout).unwrap();
        let path = RepoPath::parse("large").unwrap();
        let discard = |age: u64| {
            let selected = checkout.path().join(path.as_path());
            fs::write(&selected, vec![b'x'; 16 * 1024]).unwrap();
            let file = File::open(&selected).unwrap();
            let mut batch = store.begin(&checkout, std::slice::from_ref(&path)).unwrap();
            batch
                .preserve(&checkout, path.as_os_str(), 0, &file.metadata().unwrap())
                .unwrap();
            let kept = batch.directory.path().to_owned();
            assert!(store.finish(batch).unwrap());
            // Stand in for a large file without writing one.
            File::options()
                .write(true)
                .open(kept.join("0"))
                .unwrap()
                .set_len(MAX_BYTES / 2 - 4096)
                .unwrap();
            File::open(&kept)
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(age))
                .unwrap();
            kept
        };
        let oldest = discard(60);
        let older = discard(30);
        // One that keeps nothing costs no earlier discard its place.
        let mut refused = store.begin(&checkout, std::slice::from_ref(&path)).unwrap();
        refused.remaining.reserve(MAX_BYTES / 2).unwrap();
        assert!(!store.finish(refused).unwrap());
        assert!(oldest.exists());
        let newest = discard(0);
        assert!(!oldest.exists());
        assert!(older.exists());
        assert!(newest.exists());
    }

    #[test]
    fn recovery_move_refuses_a_directory_swapped_in_for_a_file() {
        let fixture = tempfile::tempdir().unwrap();
        let checkout = fixture.path().join("checkout");
        fs::create_dir(&checkout).unwrap();
        let checkout = Root::open(&checkout).unwrap();
        let store = Store::open(&checkout, &checkout).unwrap();
        let path = RepoPath::parse("selected").unwrap();
        let selected = checkout.path().join(path.as_path());
        fs::write(&selected, b"file").unwrap();
        let inspected = fs::metadata(&selected).unwrap();
        let mut batch = store.begin(&checkout, std::slice::from_ref(&path)).unwrap();
        fs::remove_file(&selected).unwrap();
        fs::create_dir(&selected).unwrap();
        fs::write(selected.join("nested"), b"keep").unwrap();
        assert!(
            batch
                .preserve(&checkout, path.as_os_str(), 0, &inspected)
                .is_err()
        );
        assert_eq!(fs::read(selected.join("nested")).unwrap(), b"keep");
        store.finish(batch).unwrap();
        assert!(store.list(&checkout).unwrap().is_empty());
    }

    /// A move over a network can be reported as failed once it is done.
    #[test]
    fn a_file_that_moved_though_the_move_failed_is_kept() {
        let fixture = tempfile::tempdir().unwrap();
        let checkout = fixture.path().join("checkout");
        fs::create_dir(&checkout).unwrap();
        let checkout = Root::open(&checkout).unwrap();
        let store = Store::open(&checkout, &checkout).unwrap();
        let path = RepoPath::parse("draft").unwrap();
        let failed = || io::Error::from_raw_os_error(libc::EIO);

        let mut batch = store.begin(&checkout, std::slice::from_ref(&path)).unwrap();
        let slot = batch.directory.path().join("0");
        fs::hard_link(batch.directory.path().join(PENDING), &slot).unwrap();
        batch.not_taken(OsStr::new("0"), failed()).unwrap_err();
        assert!(!slot.exists());
        assert!(!store.finish(batch).unwrap());

        let mut batch = store.begin(&checkout, std::slice::from_ref(&path)).unwrap();
        let slot = batch.directory.path().join("0");
        fs::write(&slot, "work").unwrap();
        let said = batch.not_taken(OsStr::new("0"), failed()).unwrap().unwrap();
        assert!(said.contains(&slot.display().to_string()), "{said}");
        assert!(store.finish(batch).unwrap());
        assert_eq!(fs::read(&slot).unwrap(), b"work");
        let kept = store.list(&checkout).unwrap();
        assert_eq!(kept.len(), 1);
    }

    /// A checkout mounted by itself has nowhere above it to save into, nor
    /// has one inside another repository. A linked worktree's Git directory is
    /// in its main repository.
    #[test]
    fn a_checkout_with_nowhere_above_it_saves_in_its_own_repository() {
        saves_in_its_git_directory("checkout/.git");
        saves_in_its_git_directory("main/.git/worktrees/checkout");
    }

    fn saves_in_its_git_directory(admin: &str) {
        let fixture = tempfile::tempdir().unwrap();
        let folder = |name: &str| {
            let path = fixture.path().canonicalize().unwrap().join(name);
            fs::create_dir_all(&path).unwrap();
            Root::open(&path).unwrap()
        };
        let (checkout, admin) = (folder("checkout"), folder(admin));
        let in_repository = |create| Store::in_repository(&checkout, &admin, create, None).unwrap();
        assert!(in_repository(false).is_none());
        let store = in_repository(true).unwrap();
        assert!(store.directory.path().starts_with(admin.path()));

        let path = RepoPath::parse("draft").unwrap();
        fs::write(checkout.path().join("draft"), "unsaved").unwrap();
        let metadata = fs::metadata(checkout.path().join("draft")).unwrap();
        let mut batch = store.begin(&checkout, std::slice::from_ref(&path)).unwrap();
        batch
            .preserve(&checkout, path.as_os_str(), 0, &metadata)
            .unwrap();
        let id = batch.id();
        assert!(store.finish(batch).unwrap());
        drop(store);

        let stores = Store::existing(&checkout, &admin, None).unwrap();
        let (batch, paths) = stores
            .iter()
            .find_map(|store| store.for_restore(&checkout, &id).unwrap())
            .unwrap();
        restore_path(&batch, &paths[0].0, None, &checkout, &path).unwrap();
        assert_eq!(fs::read(checkout.path().join("draft")).unwrap(), b"unsaved");
    }

    /// The device's number can change at a reboot, and an inode number can be
    /// given to a folder made later.
    #[test]
    fn a_folder_is_known_by_its_inode_and_when_it_was_made() {
        let made = FolderStamp {
            device: 40,
            inode: 7,
            born: Some(1_790_000_000_123_456_789),
        };
        let rebooted = FolderStamp { device: 41, ..made };
        let recreated = FolderStamp {
            born: made.born.map(|born| born + 1),
            ..made
        };
        let another = FolderStamp { inode: 8, ..made };
        let recorded = FolderStamp::decode(made.encode(false).as_bytes()).unwrap();
        let then = made.born;
        assert!(recorded.names(made, then));
        assert!(recorded.names(rebooted, then));
        assert!(!recorded.names(recreated, then));
        assert!(!recorded.names(another, then));
        assert!(
            FolderStamp::decode(made.encode(true).as_bytes())
                .unwrap()
                .names(rebooted, then)
        );

        // Records from before the time was kept, and from filesystems that
        // don't keep it.
        let unborn = FolderStamp { born: None, ..made };
        assert!(!recorded.names(unborn, then));
        let recorded = FolderStamp::decode(b"cagents-discard-v1 40 7").unwrap();
        assert_eq!(unborn.encode(false), "cagents-discard-v1 40 7");
        assert_eq!(unborn.encode(true), "cagents-discard-v2 40 7");
        assert!(
            FolderStamp::decode(b"cagents-discard-v2 40 7")
                .unwrap()
                .names(made, then)
        );
        assert!(recorded.names(made, then));
        assert!(recorded.names(unborn, None));
        assert!(!recorded.names(rebooted, then));
        assert!(!recorded.names(another, then));
        // One made after the record can't be the one it was made for.
        assert!(!recorded.names(recreated, then));
        assert!(!recorded.names(made, None));

        for damaged in [
            "",
            "cagents-discard-v3 40 7",
            "cagents-discard-v4 40 7",
            "cagents-discard-v1 40 7 1",
            "cagents-discard-v2 40 7 1",
        ] {
            assert!(
                FolderStamp::decode(damaged.as_bytes()).is_none(),
                "{damaged}"
            );
        }
    }

    /// A dismissed discard still expires, and makes room, when it would have.
    #[test]
    fn dismissing_a_discard_keeps_its_copies_and_its_date() {
        let fixture = tempfile::tempdir().unwrap();
        let checkout = fixture.path().canonicalize().unwrap().join("checkout");
        fs::create_dir(&checkout).unwrap();
        let checkout = Root::open(&checkout).unwrap();
        let store = Store::open(&checkout, &checkout).unwrap();
        let path = RepoPath::parse("draft").unwrap();
        fs::write(checkout.path().join("draft"), "unsaved").unwrap();
        let metadata = fs::metadata(checkout.path().join("draft")).unwrap();
        let mut batch = store.begin(&checkout, std::slice::from_ref(&path)).unwrap();
        batch
            .preserve(&checkout, path.as_os_str(), 0, &metadata)
            .unwrap();
        let (id, kept) = (batch.id(), batch.directory.path().to_owned());
        assert!(store.finish(batch).unwrap());
        let saved = SystemTime::now() - Duration::from_secs(60 * 60);
        File::open(&kept).unwrap().set_modified(saved).unwrap();

        assert!(!store.dismiss("discard-unknown").unwrap());
        assert!(store.dismiss(&id).unwrap());
        let listed = store.list(&checkout).unwrap();
        let [listed] = listed.as_slice() else {
            panic!("expected the one discard");
        };
        assert!(listed.here && !listed.offered);
        assert_eq!(listed.changed, saved);
        assert_eq!(fs::read(kept.join("0")).unwrap(), b"unsaved");
        store
            .remove_batch(&store.batch(OsStr::new(&id)).unwrap())
            .unwrap();
        assert!(!kept.exists());
    }

    #[test]
    fn a_discard_of_too_many_files_is_refused_with_what_to_do() {
        let fixture = tempfile::tempdir().unwrap();
        let checkout = Root::open(fixture.path()).unwrap();
        let paths = (0..=MAX_FILES)
            .map(|number| RepoPath::parse(number.to_string()).unwrap())
            .collect::<Vec<_>>();
        let refused = encode_manifest(false, &checkout, &paths)
            .unwrap_err()
            .to_string();
        assert!(refused.contains("take fewer files"), "{refused}");
        assert!(encode_manifest(false, &checkout, &paths[1..]).is_ok());
    }

    #[test]
    fn an_interrupted_undo_can_be_finished() {
        let fixture = tempfile::tempdir().unwrap();
        let root = |name: &str| {
            let path = fixture.path().join(name);
            fs::create_dir(&path).unwrap();
            Root::open(&path).unwrap()
        };
        let (checkout, batch) = (root("checkout"), root("batch"));
        fs::write(checkout.path().join("file"), "committed").unwrap();
        let left = fingerprint(&checkout, Path::new("file")).unwrap();
        fs::rename(
            checkout.path().join("file"),
            batch.path().join("replaced-0"),
        )
        .unwrap();
        fs::write(batch.path().join("0"), "work").unwrap();
        let path = RepoPath::parse("file").unwrap();
        restore_path(&batch, OsStr::new("0"), Some(&left), &checkout, &path).unwrap();
        assert_eq!(fs::read(checkout.path().join("file")).unwrap(), b"work");
        assert!(!batch.path().join("replaced-0").exists());

        // Git's file can also have been put back in the meantime.
        for file in [
            checkout.path().join("file"),
            batch.path().join("replaced-0"),
        ] {
            fs::write(file, "committed").unwrap();
        }
        fs::write(batch.path().join("0"), "work").unwrap();
        restore_path(&batch, OsStr::new("0"), Some(&left), &checkout, &path).unwrap();
        assert_eq!(fs::read(checkout.path().join("file")).unwrap(), b"work");
    }

    /// A tracked `file` whose discard saved "work" and left "committed", and
    /// the batch that holds it.
    struct Interrupted {
        fixture: tempfile::TempDir,
        checkout: Root,
        batch: Root,
        left: String,
        path: RepoPath,
    }

    impl Interrupted {
        fn new() -> Self {
            let fixture = tempfile::tempdir().unwrap();
            let root = |name: &str| {
                let path = fixture.path().join(name);
                fs::create_dir(&path).unwrap();
                Root::open(&path).unwrap()
            };
            let (checkout, batch) = (root("checkout"), root("discard-1"));
            fs::write(checkout.path().join("file"), "committed").unwrap();
            let left = fingerprint(&checkout, Path::new("file")).unwrap();
            fs::write(batch.path().join("0"), "work").unwrap();
            fs::write(batch.path().join(LEFT), format!("0 {left}\n")).unwrap();
            Self {
                checkout,
                batch,
                left,
                path: RepoPath::parse("file").unwrap(),
                fixture,
            }
        }

        fn undo(&self) -> io::Result<()> {
            restore_path(
                &self.batch,
                OsStr::new("0"),
                Some(&self.left),
                &self.checkout,
                &self.path,
            )
        }

        fn remove(&self) -> io::Result<()> {
            remove_batch(&Root::open(self.fixture.path()).unwrap(), &self.batch)
        }

        fn file(&self) -> std::path::PathBuf {
            self.checkout.path().join("file")
        }

        fn aside(&self) -> std::path::PathBuf {
            self.batch.path().join("replaced-0")
        }
    }

    /// Someone can write to the file after undo has looked at it.
    #[test]
    fn undo_returns_a_newer_file_it_took_for_gits() {
        let undo = Interrupted::new();
        fs::write(undo.file(), "newer").unwrap();
        let error = replace(
            &undo.batch,
            OsStr::new("0"),
            OsStr::new("replaced-0"),
            &undo.left,
            &undo.checkout,
            &undo.path,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("move or rename it"), "{error}");
        assert_eq!(fs::read(undo.file()).unwrap(), b"newer");
        assert_eq!(fs::read(undo.batch.path().join("0")).unwrap(), b"work");
        assert!(!undo.aside().exists());
    }

    /// NFS, sshfs and older ZFS have no rename that refuses to replace.
    #[test]
    fn undo_without_an_exclusive_rename_restores_and_never_replaces() {
        let undo = Interrupted::new();
        let _fault = fs_safety::fixture_no_exclusive_rename();
        undo.undo().unwrap();
        assert_eq!(fs::read(undo.file()).unwrap(), b"work");
        assert!(!undo.aside().exists());
        let kept = undo.batch.path().join("0");
        assert!(!kept.exists());

        // An untracked file, with another at its path by now.
        fs::write(&kept, "draft").unwrap();
        let restore = || {
            restore_path(
                &undo.batch,
                OsStr::new("0"),
                None,
                &undo.checkout,
                &undo.path,
            )
        };
        let error = restore().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(undo.file()).unwrap(), b"work");
        assert_eq!(fs::read(&kept).unwrap(), b"draft");

        // Cut short once the file was back but still in the batch as well.
        fs::remove_file(undo.file()).unwrap();
        fs::hard_link(&kept, undo.file()).unwrap();
        restore().unwrap();
        assert_eq!(fs::read(undo.file()).unwrap(), b"draft");
        assert!(!kept.exists());
    }

    /// Without the index's lock, nothing there could be discarded or undone.
    #[test]
    fn the_index_is_locked_without_an_exclusive_rename() {
        let folder = tempfile::tempdir().unwrap();
        let folder = Root::open(&folder.path().canonicalize().unwrap()).unwrap();
        let _fault = fs_safety::fixture_no_exclusive_rename();
        let index = OsStr::new("index");
        let mut lock = GitFileLock::acquire_beneath(&folder, index).unwrap();
        lock.check().unwrap();
        let taken = GitFileLock::acquire_beneath(&folder, index).err().unwrap();
        assert!(taken.contains("another Git command is using it"), "{taken}");
        assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 1);
        lock.release().unwrap();
        assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 0);
    }

    /// Someone can write to the file after undo has looked at it, there too.
    #[test]
    fn undo_without_an_exclusive_rename_returns_a_newer_file() {
        let undo = Interrupted::new();
        fs::write(undo.file(), "newer").unwrap();
        let _fault = fs_safety::fixture_no_exclusive_rename();
        replace(
            &undo.batch,
            OsStr::new("0"),
            OsStr::new("replaced-0"),
            &undo.left,
            &undo.checkout,
            &undo.path,
        )
        .unwrap_err();
        assert_eq!(fs::read(undo.file()).unwrap(), b"newer");
        assert_eq!(fs::read(undo.batch.path().join("0")).unwrap(), b"work");
        assert!(!undo.aside().exists());
    }

    /// An undo that could not return a newer file, or was cut short before it
    /// did, leaves the only copy in the batch.
    #[test]
    fn a_newer_file_set_aside_goes_back_before_the_saved_copy() {
        let undo = Interrupted::new();
        fs::write(undo.aside(), "newer").unwrap();
        // Something else stands in its place, even just what Git left.
        let error = undo.undo().unwrap_err().to_string();
        assert!(
            error.contains(&undo.aside().display().to_string()),
            "{error}"
        );
        assert_eq!(fs::read(undo.file()).unwrap(), b"committed");
        assert!(undo.remove().is_err());

        fs::remove_file(undo.file()).unwrap();
        undo.undo().unwrap_err();
        assert_eq!(fs::read(undo.file()).unwrap(), b"newer");
        assert_eq!(fs::read(undo.batch.path().join("0")).unwrap(), b"work");

        fs::rename(undo.file(), undo.checkout.path().join("moved")).unwrap();
        undo.undo().unwrap();
        assert_eq!(fs::read(undo.file()).unwrap(), b"work");
        undo.remove().unwrap();
        assert!(!undo.batch.path().exists());
    }

    /// Expiry, a full store and a finished undo all delete batches.
    #[test]
    fn a_batch_is_kept_while_it_holds_a_newer_file() {
        let undo = Interrupted::new();
        fs::write(undo.aside(), "newer").unwrap();
        fs::remove_file(undo.batch.path().join("0")).unwrap();
        undo.remove().unwrap_err();
        assert_eq!(fs::read(undo.aside()).unwrap(), b"newer");
        assert!(undo.batch.path().join(LEFT).exists());

        // Git has this one.
        fs::write(undo.aside(), "committed").unwrap();
        undo.remove().unwrap();
        assert!(!undo.batch.path().exists());
    }

    /// Neither a copy nor Git's file can be moved to another filesystem and
    /// back, so undoing would fail each time.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_folder_on_another_filesystem_is_refused() {
        let fixture = tempfile::tempdir().unwrap();
        let checkout = Root::open(&fixture.path().canonicalize().unwrap()).unwrap();
        let store = Store::open_in(&checkout, true, None).unwrap().unwrap();
        let mounted = Root::open(Path::new(&format!("/proc/{}", std::process::id()))).unwrap();
        for name in ["cmdline", "deleted", "deleted/nested/file"] {
            let path = RepoPath::parse(name).unwrap();
            let mut batch = store.begin(&checkout, std::slice::from_ref(&path)).unwrap();
            let entry = TrackedEntry::read(&mounted, &path).unwrap();
            let refused = batch.save(0, &entry).unwrap_err().to_string();
            assert!(refused.contains("another filesystem"), "{name}: {refused}");
            assert!(!store.finish(batch).unwrap());
        }
    }

    /// A folder made in a setgid one is setgid too, but still private.
    #[test]
    fn a_repository_shared_by_a_group_can_hold_the_store() {
        let fixture = tempfile::tempdir().unwrap();
        let admin = fixture.path().canonicalize().unwrap().join("admin");
        fs::create_dir(&admin).unwrap();
        fs::set_permissions(&admin, Permissions::from_mode(0o2770)).unwrap();
        let admin = Root::open(&admin).unwrap();
        let store = Store::open_in(&admin, true, None).unwrap().unwrap();
        assert_eq!(store.directory.metadata().unwrap().mode() & 0o7777, 0o700);
    }
}
