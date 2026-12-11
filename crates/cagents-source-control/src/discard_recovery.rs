//! Retains untracked files on their original filesystem so discard can move
//! the directory entry atomically, including a symlink or a non-UTF-8 name.

use cagents::{
    fs_safety::{self, FileRevision, Root},
    repository::RepoPath,
};
use std::{
    ffi::{CString, OsStr, OsString},
    fs::{File, Metadata},
    io::{self, Read, Write},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
    sync::Arc,
    time::Duration,
};

const MAX_BATCHES: usize = 512;
const MAX_FILES: usize = 32_768;
const MAX_BYTES: u64 = 512 * 1024 * 1024;
const MAX_MANIFEST: u64 = 8 * 1024 * 1024;
const RETENTION: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const MANIFEST: &str = "original-paths";
const PENDING: &str = "pending";

/// One preserved discard in the selected checkout. The batch ID is opaque.
#[derive(Debug, PartialEq, Eq)]
pub struct DiscardRecovery {
    pub id: String,
    pub paths: Vec<RepoPath>,
}

pub(super) struct Store {
    directory: Root,
    _lock: File,
}

impl Store {
    pub(super) fn open(checkout: &Root) -> io::Result<Self> {
        Self::locate(checkout, true)?.pop().ok_or_else(|| {
            io::Error::other("no safe recovery directory on the checkout's filesystem")
        })
    }

    pub(super) fn existing(checkout: &Root) -> io::Result<Vec<Self>> {
        Self::locate(checkout, false)
    }

    fn locate(checkout: &Root, create: bool) -> io::Result<Vec<Self>> {
        // SAFETY: geteuid has no arguments or memory preconditions.
        let uid = unsafe { libc::geteuid() };
        let name = format!(".cagents-discard-{uid}");
        let name = Path::new(&name);
        let mut stores = Vec::new();
        for parent in fs_safety::RecoveryParentCandidates::new(Arc::new(checkout.try_clone()?))? {
            let parent = parent?;
            if fs_safety::validate_recovery_parent(&parent, checkout, &[]).is_err() {
                continue;
            }
            // Ancestor discovery keeps ".." in its diagnostic path. Use a
            // stable location for the private store's path-based setup.
            let canonical = Root::open_local(&parent.path().canonicalize()?)?;
            if identity(&canonical.metadata()?) != identity(&parent.metadata()?) {
                return Err(io::Error::other("the recovery directory's parent changed"));
            }
            let parent = canonical;
            let directory = if create {
                fs_safety::create_directories_beneath(&parent, name, 0o700)
                    .map_err(io::Error::other)?
            } else {
                match fs_safety::open_directory_beneath(&parent, name) {
                    Ok(directory) => directory,
                    Err(error) if error.is_not_found() => continue,
                    Err(error) => return Err(io::Error::other(error)),
                }
            };
            fs_safety::verify_recovery_directory_private(&directory, &directory.metadata()?)?;
            fs_safety::DirectoryNamespace::acquire(&directory)?;
            fs_safety::validate_recovery_parent(&directory, checkout, &[])?;
            let lock = fs_safety::open_or_create_within(&directory, OsStr::new("lock"), 0o600)
                .map_err(io::Error::other)?;
            // Listing opens every store up the ancestor chain, and an
            // ancestor's store (in a shared folder such as /tmp) can be held
            // by another checkout's discard for a moment. Wait for it rather
            // than failing; stores are always taken nearest first.
            lock.lock()?;
            if create {
                fs_safety::sync_directory(&parent)?;
            }
            stores.push(Self {
                directory,
                _lock: lock,
            });
            if create {
                break;
            }
        }
        Ok(stores)
    }

    fn batches(&self) -> io::Result<Vec<OsString>> {
        let names =
            fs_safety::directory_entries_beneath(&self.directory, Path::new(""), MAX_BATCHES + 1)
                .map_err(io::Error::other)?;
        Ok(names.into_iter().filter(|name| is_batch_id(name)).collect())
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
        let manifest = encode_manifest(checkout, paths)?;
        let mut remaining = Quota {
            files: MAX_FILES,
            bytes: MAX_BYTES,
        };
        let mut batch_count = 0;
        for id in self.batches()? {
            let batch = self.batch(&id)?;
            if batch
                .metadata()?
                .modified()?
                .elapsed()
                .is_ok_and(|elapsed| elapsed >= RETENTION)
            {
                remove_batch(&self.directory, &batch)?;
                continue;
            }
            batch_count += 1;
            for name in fs_safety::directory_entries_beneath(&batch, Path::new(""), MAX_FILES + 2)
                .map_err(io::Error::other)?
            {
                let metadata = fs_safety::metadata_beneath(&batch, Path::new(&name))
                    .map_err(io::Error::other)?;
                remaining.reserve(metadata.len())?;
            }
        }
        if batch_count >= MAX_BATCHES {
            return Err(io::Error::other(
                "discard recovery has reached its batch limit",
            ));
        }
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
        fs_safety::open_or_create_within(&directory, OsStr::new(PENDING), 0o600)
            .map_err(io::Error::other)?;
        fs_safety::sync_directory(&directory)?;
        fs_safety::sync_directory(&self.directory)?;
        let _ = staging.keep();

        Ok(Batch {
            directory,
            remaining,
            moved: false,
        })
    }

    pub(super) fn list(&self, checkout: &Root) -> io::Result<Vec<DiscardRecovery>> {
        let mut recoveries = Vec::new();
        for id in self.batches()? {
            let batch = self.batch(&id)?;
            let Some(paths) = retained_paths(&batch, checkout)? else {
                continue;
            };
            if !paths.is_empty() {
                recoveries.push(DiscardRecovery {
                    id: id.into_string().expect("validated ASCII batch ID"),
                    paths: paths.into_iter().map(|(_, path)| path).collect(),
                });
            }
        }
        Ok(recoveries)
    }

    pub(super) fn remove_batch(&self, batch: &Root) -> io::Result<()> {
        remove_batch(&self.directory, batch)?;
        fs_safety::sync_directory(&self.directory)
    }

    pub(super) fn finish(&self, batch: Batch) -> io::Result<()> {
        if batch.moved {
            fs_safety::sync_directory(&batch.directory)
        } else {
            self.remove_batch(&batch.directory)
        }
    }

    pub(super) fn for_restore(
        &self,
        checkout: &Root,
        id: &str,
    ) -> io::Result<Option<(Root, Vec<(OsString, RepoPath)>)>> {
        if !is_batch_id(OsStr::new(id)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid discard recovery ID",
            ));
        }
        let batch = match fs_safety::open_directory_beneath(&self.directory, Path::new(id)) {
            Ok(batch) => batch,
            Err(error) if error.is_not_found() => return Ok(None),
            Err(error) => return Err(io::Error::other(error)),
        };
        Ok(retained_paths(&batch, checkout)?.map(|paths| (batch, paths)))
    }
}

pub(super) struct Batch {
    directory: Root,
    remaining: Quota,
    moved: bool,
}

struct Quota {
    files: usize,
    bytes: u64,
}

impl Quota {
    fn reserve(&mut self, bytes: u64) -> io::Result<()> {
        if self.files == 0 || bytes > self.bytes {
            return Err(io::Error::other(
                "discard recovery has reached its storage limit",
            ));
        }
        self.files -= 1;
        self.bytes -= bytes;
        Ok(())
    }
}

impl Batch {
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
            let error = io::Error::last_os_error();
            fs_safety::unlink_within(&self.directory, OsStr::new(&slot))
                .map_err(io::Error::other)?;
            return Err(error);
        }
        let slot = OsStr::new(&slot);
        let preserved = self.seal(slot, metadata);
        if let Err(error) = preserved {
            match fs_safety::rename_new_between(&self.directory, slot, parent, name) {
                Ok(()) => return Err(error),
                Err(rollback) => {
                    // Another entry may now occupy the original name. Keep
                    // the moved file rather than replacing that entry.
                    self.moved = true;
                    return Ok(Some(format!(
                        "{error}; the file remains in discard recovery because it could not be put back: {rollback}"
                    )));
                }
            }
        }
        self.moved = true;
        Ok(None)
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
        let revision = FileRevision::from_metadata(&saved);
        let (mut copy, temporary) =
            fs_safety::create_temporary_in(&self.directory, 0o600).map_err(io::Error::other)?;
        let result = (|| {
            let written = io::copy(&mut (&input).take(saved.len() + 1), &mut copy)?;
            fs_safety::copy_ownership(&input, &copy)?;
            copy.set_permissions(saved.permissions())?;
            fs_safety::copy_access_acl(&input, &copy)?;
            if copy.metadata()?.mode() != saved.mode() {
                return Err(io::Error::other(
                    "the filesystem could not preserve the original file mode",
                ));
            }
            if written != saved.len() || FileRevision::of(&input)? != revision {
                return Err(io::Error::other(
                    "the file changed while it was being copied",
                ));
            }
            copy.sync_all()?;
            fs_safety::rename_within(&self.directory, &temporary, slot).map_err(io::Error::other)
        })();
        if result.is_err() {
            let _ = fs_safety::unlink_within(&self.directory, &temporary);
        }
        result
    }
}

fn remove_batch(store: &Root, batch: &Root) -> io::Result<()> {
    for name in fs_safety::directory_entries_beneath(batch, Path::new(""), MAX_FILES + 2)
        .map_err(io::Error::other)?
    {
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

pub(super) fn restore_path(
    batch: &Root,
    slot: &OsStr,
    checkout: &Root,
    path: &RepoPath,
) -> io::Result<Option<String>> {
    let destination = path.as_path();
    let relative_parent = destination.parent().expect("validated repository path");
    let parent = fs_safety::create_directories_beneath(checkout, relative_parent, 0o700)
        .map_err(io::Error::other)?;
    let name = destination.file_name().expect("validated repository path");
    fs_safety::rename_new_between(batch, slot, &parent, name).map_err(|error| {
        if error.is_already_exists() {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "a file already exists at the original path",
            )
        } else {
            io::Error::other(error)
        }
    })?;
    let synced = (|| {
        fs_safety::sync_directory(&parent)?;
        // Persist any recreated directory entries before retiring the receipt.
        for ancestor in relative_parent.ancestors().skip(1) {
            if ancestor.as_os_str().is_empty() {
                fs_safety::sync_directory(checkout)?;
            } else {
                let directory = fs_safety::open_directory_beneath(checkout, ancestor)
                    .map_err(io::Error::other)?;
                fs_safety::sync_directory(&directory)?;
            }
        }
        fs_safety::sync_directory(batch)
    })();
    Ok(synced
        .err()
        .map(|error| format!("the file was restored but could not be synced: {error}")))
}

fn identity(metadata: &Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

fn is_batch_id(name: &OsStr) -> bool {
    name.as_bytes()
        .strip_prefix(b"discard-")
        .is_some_and(|suffix| !suffix.is_empty() && suffix.iter().all(u8::is_ascii_alphanumeric))
}

fn encode_manifest(checkout: &Root, paths: &[RepoPath]) -> io::Result<Vec<u8>> {
    if paths.len() > MAX_FILES {
        return Err(io::Error::other("discard recovery path list is too large"));
    }
    let metadata = checkout.metadata()?;
    let mut bytes =
        format!("cagents-discard-v1 {} {}\0", metadata.dev(), metadata.ino()).into_bytes();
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

fn retained_paths(batch: &Root, checkout: &Root) -> io::Result<Option<Vec<(OsString, RepoPath)>>> {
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
    let bytes = bytes
        .strip_suffix(&[0])
        .ok_or_else(|| io::Error::other("incomplete discard recovery manifest"))?;
    let mut fields = bytes.split(|byte| *byte == 0);
    let metadata = checkout.metadata()?;
    let stamp = format!("cagents-discard-v1 {} {}", metadata.dev(), metadata.ino());
    if fields.next() != Some(stamp.as_bytes())
        || fields.next().map(OsStr::from_bytes) != Some(checkout.path().as_os_str())
    {
        return Ok(None);
    }
    let mut paths = Vec::new();
    for (position, name) in fields.enumerate() {
        let slot = OsString::from(position.to_string());
        match fs_safety::metadata_beneath(batch, Path::new(&slot)) {
            Ok(metadata) if identity(&metadata) != identity(&marker) => {
                let path = RepoPath::from_bytes(name).map_err(io::Error::other)?;
                paths.push((slot, path));
            }
            Ok(_) => {}
            Err(error) if error.is_not_found() => {}
            Err(error) => return Err(io::Error::other(error)),
        }
    }
    Ok(Some(paths))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, time::SystemTime};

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
        let held = Store::open(&first).unwrap();
        let shared = identity(&held.directory.metadata().unwrap());
        let (released, waiting) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                released.send(()).unwrap();
                drop(held);
            });
            // Stores come nearest first; a shared temporary directory above
            // the fixture may hold an unrelated one.
            let stores = Store::existing(&second).unwrap();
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
        let store = Store::open(&checkout).unwrap();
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

    #[test]
    fn recovery_move_refuses_a_directory_swapped_in_for_a_file() {
        let fixture = tempfile::tempdir().unwrap();
        let checkout = fixture.path().join("checkout");
        fs::create_dir(&checkout).unwrap();
        let checkout = Root::open(&checkout).unwrap();
        let store = Store::open(&checkout).unwrap();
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
}
