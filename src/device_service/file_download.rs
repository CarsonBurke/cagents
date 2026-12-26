//! Files a device window opens in the computer displaying it: a PDF, an
//! image or any other file an agent made on the device, handed to the
//! application this computer opens it with.
//!
//! The window asks for the file in parts of at most [`PART_BYTES`], each its
//! own device operation on one connection, as [`super::file_upload`] sends
//! one the other way. On the first part the device opens the file in its
//! helper reader process (keeping data descriptors out of the daemon so
//! SQLite POSIX record locks stay intact), hashes it from that descriptor,
//! and streams each part straight from it without writing a whole-file
//! snapshot on the device. Atomic replacements leave the opened inode intact,
//! while in-place rewrites fail cleanly instead of serving mixed bytes. The
//! window waits longer for that part than for others, since a large file on a
//! slow disk takes minutes to hash.
//!
//! A file of any size opens while this computer's disk has room for it and
//! still keeps [`super::file_upload::free_reserve`] free. The window writes
//! parts into a private partial file, checks the SHA-256 digest, and moves
//! the finished read-only copy into its own folder before handing it to the
//! system's opener. A text copy the device's editor can save becomes
//! writable, and its saves go back to the device: see [`super::copy_edits`].
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// The most file bytes one part carries, within the device's frame.
pub const PART_BYTES: usize = super::file_upload::PART_BYTES;

/// One part of a device file the window asks for.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PartRequest {
    /// Names this transfer among the connection's; a fresh one per file.
    pub download: uuid::Uuid,
    /// The conversation's working directory, which a relative `path` is
    /// read against, as [`super::Operation::ReadImage`] reads one.
    pub root: PathBuf,
    pub path: PathBuf,
    /// Where the part starts in the file. The first part, at 0, opens and
    /// hashes the file every later part is streamed from.
    pub offset: u64,
}

/// One part of a device file, streamed from the opened descriptor.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Part {
    /// The whole file's length and lowercase SHA-256 digest.
    pub total: u64,
    pub sha256: String,
    /// Up to [`PART_BYTES`] from the requested offset; empty only for an
    /// empty file.
    pub bytes: Vec<u8>,
}

/// What a device file is called, for a person reading a message about it.
#[cfg(any(feature = "host", feature = "ui"))]
fn display_name(path: &std::path::Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

#[cfg(feature = "host")]
pub use serve::{expire_idle, forget_connection, serve};

#[cfg(feature = "host")]
mod serve {
    use super::{PART_BYTES, Part, PartRequest, display_name};
    use std::{
        collections::{HashMap, HashSet},
        io,
        path::PathBuf,
        time::{Duration, Instant},
    };

    /// Transfers one connection holds open at once. A window opens a
    /// connection per file, so this bounds a client that asks for several on
    /// one.
    pub(super) const MAX_PER_CONNECTION: usize = 2;
    /// Transfers the device holds open at once, across every window.
    pub(super) const MAX_TRANSFERS: usize = 6;
    /// A transfer whose next part has not been asked for by then was
    /// abandoned, as an upload is in [`super::super::file_upload`].
    pub(super) const IDLE: Duration =
        crate::control::DEVICE_OPERATION_DEADLINE.saturating_add(Duration::from_secs(30));

    const INTERRUPTED: &str = "The file transfer was interrupted. Open the file again.";

    struct Transfer {
        root: PathBuf,
        path: PathBuf,
        reader: crate::file_read::Reader,
        total: u64,
        sha256: String,
        touched: Instant,
    }

    /// A transfer is its connection's: another connection can't continue it,
    /// and it ends with that connection.
    pub(super) type Key = (u64, uuid::Uuid);

    #[derive(Default)]
    struct Transfers {
        held: HashMap<Key, Transfer>,
        /// Transfers hashing or reading a chunk outside the lock.
        active: HashSet<Key>,
        /// Those of `active` whose connection has ended: still counted
        /// until their current step finishes, then dropped instead of kept.
        abandoned: HashSet<Key>,
    }

    impl Transfers {
        fn count(&self, connection: u64) -> usize {
            self.held
                .keys()
                .chain(self.active.iter())
                .filter(|(owner, _)| *owner == connection)
                .count()
        }

        /// Ends `key`'s in-flight reservation, answering whether its
        /// connection ended while that step was running.
        fn finish_active(&mut self, key: Key) -> bool {
            self.active.remove(&key);
            self.abandoned.remove(&key)
        }
    }

    #[cfg(not(test))]
    static TRANSFERS: std::sync::Mutex<Option<Transfers>> = std::sync::Mutex::new(None);

    #[cfg(test)]
    thread_local! {
        /// Each test's own transfers, so one test's expiry or limits can't
        /// reach another's running beside it.
        static TEST_TRANSFERS: std::cell::RefCell<Transfers> = std::cell::RefCell::default();
    }

    fn with_transfers<T>(change: impl FnOnce(&mut Transfers) -> T) -> T {
        #[cfg(test)]
        return TEST_TRANSFERS.with(|transfers| change(&mut transfers.borrow_mut()));
        #[cfg(not(test))]
        change(
            TRANSFERS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_or_insert_with(Transfers::default),
        )
    }

    /// Ensures an in-flight `active` entry is cleared even if a step unwinds.
    struct ActiveGuard {
        key: Key,
        armed: bool,
    }

    impl ActiveGuard {
        fn new(key: Key) -> Self {
            Self { key, armed: true }
        }

        fn finish(mut self, transfers: &mut Transfers) -> bool {
            self.armed = false;
            transfers.finish_active(self.key)
        }
    }

    impl Drop for ActiveGuard {
        fn drop(&mut self) {
            if self.armed {
                with_transfers(|transfers| {
                    transfers.finish_active(self.key);
                });
            }
        }
    }

    /// Answers one part asked for on `connection`, opening and hashing the
    /// file on the first part and streaming subsequent parts from the same
    /// helper reader.
    pub fn serve(
        connection: u64,
        request: PartRequest,
    ) -> Result<crate::device_service::Reply, String> {
        let key = (connection, request.download);
        if request.offset == 0 {
            serve_first(key, request)
        } else {
            serve_next(key, request)
        }
    }

    fn busy(name: &str) -> String {
        format!(
            "The device is already sending other files. Wait for them to open, then open {name} again."
        )
    }

    fn read_error(name: &str, error: io::Error) -> String {
        if error.kind() == io::ErrorKind::WouldBlock {
            format!("{name} changed while it was being read. Open it again.")
        } else {
            format!("The device couldn't read {name}: {error}")
        }
    }

    fn copy_error(name: &str, error: io::Error) -> String {
        if error.kind() == io::ErrorKind::WouldBlock {
            format!("{name} changed while it was being copied. Open it again.")
        } else {
            format!("The device couldn't read {name}: {error}")
        }
    }

    fn serve_first(key: Key, request: PartRequest) -> Result<crate::device_service::Reply, String> {
        let name = display_name(&request.path);
        discard(key);
        if !request.path.is_absolute() && !request.root.is_absolute() {
            return Err(format!(
                "Couldn't open {name}: the conversation's working directory on the device isn't known. Ask for an absolute file link."
            ));
        }
        // As an image is read: kernel symlink and `..` rules, no searching.
        let path = request.root.join(&request.path);
        let mut reader = crate::file_read::Reader::open_nonblocking(&path).map_err(|error| {
            match error.kind() {
                io::ErrorKind::NotFound => format!(
                    "{name} isn't on the device any more. It may have been moved or removed."
                ),
                io::ErrorKind::PermissionDenied => {
                    format!("The device doesn't let cagents read {name}.")
                }
                _ => format!("Couldn't open {name} on the device: {error}"),
            }
        })?;
        if reader.info.directory {
            return Err(format!(
                "{name} is a folder. Open it in Device files, or open a file inside it."
            ));
        }
        if !reader.info.regular {
            return Err(format!(
                "{name} isn't a regular file, so it can't be opened on another computer."
            ));
        }
        let guard = with_transfers(|transfers| {
            if transfers.active.contains(&key)
                || transfers.held.contains_key(&key)
                || transfers.count(key.0) >= MAX_PER_CONNECTION
                || transfers.held.len() + transfers.active.len() >= MAX_TRANSFERS
            {
                return Err(busy(&name));
            }
            transfers.active.insert(key);
            Ok(ActiveGuard::new(key))
        })?;
        // Hash and read the first part outside the lock so other transfers go on.
        let total = reader.info.bytes;
        let first = (|| {
            let sha256 = reader.digest().map_err(|error| read_error(&name, error))?;
            let length = total.min(PART_BYTES as u64) as u32;
            let bytes = if length == 0 {
                Vec::new()
            } else {
                reader
                    .read_chunk(0, length)
                    .map_err(|error| copy_error(&name, error))?
            };
            Ok((sha256, bytes))
        })();
        let (result, wake, drop_reader, drop_replaced) = with_transfers(|transfers| {
            let abandoned = guard.finish(transfers);
            match first {
                Ok((sha256, bytes)) => {
                    let (wake, drop_reader, drop_replaced) =
                        if (bytes.len() as u64) < total && !abandoned {
                            let replaced = transfers.held.insert(
                                key,
                                Transfer {
                                    root: request.root,
                                    path: request.path,
                                    reader,
                                    total,
                                    sha256: sha256.clone(),
                                    touched: Instant::now(),
                                },
                            );
                            (true, None, replaced)
                        } else {
                            (false, Some(reader), None)
                        };
                    (
                        Ok(crate::device_service::Reply::FilePart(Part {
                            total,
                            sha256,
                            bytes,
                        })),
                        wake,
                        drop_reader,
                        drop_replaced,
                    )
                }
                Err(error) => (Err(error), false, Some(reader), None),
            }
        });
        drop(drop_reader);
        drop(drop_replaced);
        if wake {
            // The next deadline for [`expire_idle`].
            crate::daemon::wake();
        }
        result
    }

    fn serve_next(key: Key, request: PartRequest) -> Result<crate::device_service::Reply, String> {
        let name = display_name(&request.path);
        let taken = with_transfers(|transfers| {
            let matches = transfers
                .held
                .get(&key)
                .is_some_and(|held| held.root == request.root && held.path == request.path);
            let removed = transfers.held.remove(&key);
            if matches && let Some(transfer) = removed {
                transfers.active.insert(key);
                Ok((transfer, ActiveGuard::new(key)))
            } else {
                Err(removed)
            }
        });
        let (mut transfer, guard) = match taken {
            Ok(pair) => pair,
            Err(mismatched) => {
                drop(mismatched);
                return Err(INTERRUPTED.to_owned());
            }
        };
        if request.offset >= transfer.total {
            with_transfers(|transfers| {
                guard.finish(transfers);
            });
            drop(transfer);
            return Err(INTERRUPTED.to_owned());
        }
        let length = (transfer.total - request.offset).min(PART_BYTES as u64) as u32;
        let chunk = transfer
            .reader
            .read_chunk(request.offset, length)
            .map_err(|error| copy_error(&name, error));
        let (result, wake, drop_transfer, drop_replaced) = with_transfers(|transfers| {
            let abandoned = guard.finish(transfers);
            match chunk {
                Ok(bytes) => {
                    let total = transfer.total;
                    let sha256 = transfer.sha256.clone();
                    let more = request.offset.saturating_add(bytes.len() as u64) < total;
                    let (wake, drop_transfer, drop_replaced) = if more && !abandoned {
                        let was_empty = transfers.held.is_empty();
                        transfer.touched = Instant::now();
                        let replaced = transfers.held.insert(key, transfer);
                        (was_empty, None, replaced)
                    } else {
                        (false, Some(transfer), None)
                    };
                    (
                        Ok(crate::device_service::Reply::FilePart(Part {
                            total,
                            sha256,
                            bytes,
                        })),
                        wake,
                        drop_transfer,
                        drop_replaced,
                    )
                }
                Err(error) => (Err(error), false, Some(transfer), None),
            }
        });
        drop(drop_transfer);
        drop(drop_replaced);
        if wake {
            crate::daemon::wake();
        }
        result
    }

    fn discard(key: Key) {
        let dropped = with_transfers(|transfers| transfers.held.remove(&key));
        drop(dropped);
    }

    /// Drops abandoned transfers and returns the next deadline, if any.
    pub fn expire_idle(now: Instant) -> Option<Instant> {
        let (next, expired) = with_transfers(|transfers| {
            let keys: Vec<Key> = transfers
                .held
                .iter()
                .filter(|(_, transfer)| now.saturating_duration_since(transfer.touched) >= IDLE)
                .map(|(key, _)| *key)
                .collect();
            let expired: Vec<Transfer> = keys
                .into_iter()
                .filter_map(|key| transfers.held.remove(&key))
                .collect();
            let next = transfers
                .held
                .values()
                .map(|transfer| transfer.touched + IDLE)
                .chain((!transfers.active.is_empty()).then_some(now + IDLE))
                .min();
            (next, expired)
        });
        drop(expired);
        next
    }

    /// Drops what an ended connection was being sent.
    pub fn forget_connection(connection: u64) {
        let dropped = with_transfers(|transfers| {
            let keys: Vec<Key> = transfers
                .held
                .keys()
                .filter(|(owner, _)| *owner == connection)
                .copied()
                .collect();
            let dropped: Vec<Transfer> = keys
                .into_iter()
                .filter_map(|key| transfers.held.remove(&key))
                .collect();
            let Transfers {
                active, abandoned, ..
            } = transfers;
            abandoned.extend(
                active
                    .iter()
                    .filter(|(owner, _)| *owner == connection)
                    .copied(),
            );
            dropped
        });
        drop(dropped);
    }

    #[cfg(test)]
    pub(super) fn mark_taking(key: Key) {
        with_transfers(|transfers| {
            transfers.active.insert(key);
        });
    }

    #[cfg(test)]
    pub(super) fn finish_taking(key: Key) -> bool {
        with_transfers(|transfers| transfers.finish_active(key))
    }

    #[cfg(test)]
    pub(super) fn held(connection: u64) -> usize {
        with_transfers(|transfers| transfers.count(connection))
    }
}

/// Where this computer keeps the copies of device files it opened, in a
/// private folder of its cache.
#[cfg(any(feature = "ui", all(test, feature = "host")))]
pub const LOCAL_DIRECTORY: &str = "device-files";

/// Subdirectory for copies handed to an external app. The app may save by
/// replacing the path long after the device window has closed.
#[cfg(any(feature = "ui", all(test, feature = "host")))]
pub(super) const EXTERNAL_COPIES: &str = "open";

/// How long this computer keeps a copy used to render a preview.
#[cfg(any(feature = "ui", all(test, feature = "host")))]
pub const LOCAL_RETENTION: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Subdirectory for in-flight external downloads, moved into [`EXTERNAL_COPIES`]
/// once complete and verified.
#[cfg(any(feature = "ui", all(test, feature = "host")))]
const PARTIAL: &str = "partial";

/// How long an inactive partial file lingers after a crash before being swept.
#[cfg(any(feature = "ui", all(test, feature = "host")))]
const PARTIAL_RETENTION: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// The name a copy is kept under: the device file's own, so the app that
/// opens it shows it, or `file` when that isn't a usable name.
#[cfg(any(feature = "ui", all(test, feature = "host")))]
pub(super) fn local_name(path: &std::path::Path) -> std::ffi::OsString {
    use std::os::unix::ffi::OsStrExt;
    match path.file_name() {
        Some(name)
            if name.len() <= super::image_upload::MAX_NAME_BYTES
                && !name.as_bytes().iter().any(u8::is_ascii_control) =>
        {
            name.to_owned()
        }
        _ => "file".into(),
    }
}

#[cfg(any(feature = "ui", all(test, feature = "host")))]
const PREVIEWS: &str = "previews";

#[cfg(all(feature = "ui", not(test)))]
static LOCAL_RESERVATIONS: std::sync::Mutex<Option<std::collections::HashMap<uuid::Uuid, u64>>> =
    std::sync::Mutex::new(None);

#[cfg(all(test, any(feature = "ui", feature = "host")))]
thread_local! {
    static TEST_LOCAL_RESERVATIONS: std::cell::RefCell<std::collections::HashMap<uuid::Uuid, u64>> =
        std::cell::RefCell::default();
    static TEST_LOCAL_ROOM: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

#[cfg(any(feature = "ui", all(test, feature = "host")))]
fn with_local_reservations<T>(
    change: impl FnOnce(&mut std::collections::HashMap<uuid::Uuid, u64>) -> T,
) -> T {
    #[cfg(test)]
    return TEST_LOCAL_RESERVATIONS.with(|reservations| change(&mut reservations.borrow_mut()));
    #[cfg(not(test))]
    change(
        LOCAL_RESERVATIONS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert_with(std::collections::HashMap::new),
    )
}

#[cfg(any(feature = "ui", all(test, feature = "host")))]
struct LocalReservation {
    id: uuid::Uuid,
}

#[cfg(any(feature = "ui", all(test, feature = "host")))]
impl LocalReservation {
    fn reserve(
        directory: &std::path::Path,
        id: uuid::Uuid,
        name: &str,
        total: u64,
    ) -> Result<Self, String> {
        with_local_reservations(|reservations| {
            let room = local_room(directory, name)?;
            let reserved = reservations
                .values()
                .copied()
                .fold(0u64, u64::saturating_add);
            let free = room.saturating_sub(reserved);
            if total > free {
                return Err(format!(
                    "This computer doesn't have room for {name} ({} needed, {} free). Free some space on this computer, then open {name} again.",
                    super::file_upload::size_label(total),
                    super::file_upload::size_label(free),
                ));
            }
            reservations.insert(id, total);
            Ok(Self { id })
        })
    }

    fn advance(&self, written: u64) {
        with_local_reservations(|reservations| {
            if let Some(remaining) = reservations.get_mut(&self.id) {
                *remaining = remaining.saturating_sub(written);
            }
        });
    }
}

#[cfg(any(feature = "ui", all(test, feature = "host")))]
impl Drop for LocalReservation {
    fn drop(&mut self) {
        with_local_reservations(|reservations| {
            reservations.remove(&self.id);
        });
    }
}

#[cfg(any(feature = "ui", all(test, feature = "host")))]
fn local_room(directory: &std::path::Path, name: &str) -> Result<u64, String> {
    #[cfg(test)]
    if let Some(room) = TEST_LOCAL_ROOM.with(std::cell::Cell::get) {
        return Ok(room);
    }
    super::file_upload::disk_room(directory).map_err(|error| {
        format!(
            "Couldn't check free space for {name} in {}: {error}",
            directory.display()
        )
    })
}

/// Removes abandoned partial downloads and staged folders older than
/// [`PARTIAL_RETENTION`] that are not owned by an active local reservation.
#[cfg(any(feature = "ui", all(test, feature = "host")))]
fn sweep_partials(directory: &std::path::Path, now: std::time::SystemTime) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let active: std::collections::HashSet<uuid::Uuid> =
        with_local_reservations(|reservations| reservations.keys().copied().collect());
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Ok(id) = uuid::Uuid::try_parse(&name.to_string_lossy()) else {
            continue;
        };
        if active.contains(&id) {
            continue;
        }
        // Not followed: the folder is this computer's, its entries ours.
        let Ok(metadata) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        let expired = metadata.modified().is_ok_and(|modified| {
            now.duration_since(modified).unwrap_or_default() >= PARTIAL_RETENTION
        });
        if !expired {
            continue;
        }
        if metadata.is_file() {
            let _ = std::fs::remove_file(entry.path());
        } else if metadata.is_dir() {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// External copies, including older ones in the cache root, never enter
/// this sweep. An external editor can still save to an apparently idle path.
#[cfg(any(feature = "ui", all(test, feature = "host")))]
fn sweep(directory: &std::path::Path, now: std::time::SystemTime) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if uuid::Uuid::try_parse(&name.to_string_lossy()).is_err() {
            continue;
        }
        // Not followed: the folder is this computer's, its entries ours.
        let Ok(metadata) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        let expired = metadata.modified().is_ok_and(|modified| {
            now.duration_since(modified).unwrap_or_default() >= LOCAL_RETENTION
        });
        if metadata.is_dir() && expired {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Keeps the read-only copy of the device file `path` that `fill` writes
/// in a private folder of its own under `directory`, and answers its path.
/// A copy `fill` fails to write is removed.
#[cfg(any(feature = "ui", all(test, feature = "host")))]
fn keep_copy_in(
    directory: &std::path::Path,
    path: &std::path::Path,
    preview_at: Option<std::time::SystemTime>,
    fill: impl FnOnce(&mut std::fs::File) -> Result<(), String>,
) -> Result<PathBuf, String> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let name = display_name(path);
    let storage = |error: std::io::Error| {
        format!(
            "Couldn't keep a copy of {name} in {}: {error}",
            directory.display()
        )
    };
    crate::secure_file::prepare_private_directory(directory).map_err(storage)?;
    if let Some(now) = preview_at {
        sweep(directory, now);
    }
    let folder = directory.join(uuid::Uuid::new_v4().simple().to_string());
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&folder)
        .map_err(storage)?;
    let copy = folder.join(local_name(path));
    let kept = (|| {
        // Read-only from the start: only a copy the device can take edits
        // back from becomes writable, through `copy_edits::prepare`.
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o400)
            .open(&copy)
            .map_err(storage)?;
        fill(&mut file)?;
        file.sync_all().map_err(storage)
    })();
    match kept {
        Ok(()) => Ok(copy),
        Err(error) => {
            let _ = std::fs::remove_dir_all(&folder);
            Err(error)
        }
    }
}

/// Keeps a copy whose pages a pane renders and clears expired previews.
#[cfg(feature = "ui")]
pub fn keep_copy(
    path: &std::path::Path,
    fill: impl FnOnce(&mut std::fs::File) -> Result<(), String>,
) -> Result<PathBuf, String> {
    keep_preview_in(
        &local_directory()?,
        path,
        std::time::SystemTime::now(),
        fill,
    )
}

#[cfg(any(feature = "ui", all(test, feature = "host")))]
fn keep_preview_in(
    cache: &std::path::Path,
    path: &std::path::Path,
    now: std::time::SystemTime,
    fill: impl FnOnce(&mut std::fs::File) -> Result<(), String>,
) -> Result<PathBuf, String> {
    keep_copy_in(&cache.join(PREVIEWS), path, Some(now), fill)
}

#[cfg(feature = "ui")]
pub(super) fn local_directory() -> Result<PathBuf, String> {
    Ok(crate::instance::project_dirs()
        .ok_or("This computer has no cache folder to keep the file in.")?
        .cache_dir()
        .join(LOCAL_DIRECTORY))
}

#[cfg(any(feature = "ui", all(test, feature = "host")))]
struct PartialGuard {
    path: PathBuf,
    armed: bool,
}

#[cfg(any(feature = "ui", all(test, feature = "host")))]
impl PartialGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(any(feature = "ui", all(test, feature = "host")))]
impl Drop for PartialGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Moves a whole, synced partial file into a private folder staged inside
/// `partial_directory`, syncs that folder, then atomically publishes the folder
/// into `directory` and syncs both parents.
#[cfg(any(feature = "ui", all(test, feature = "host")))]
fn publish_partial(
    partial_directory: &std::path::Path,
    partial_name: &str,
    directory: &std::path::Path,
    folder_name: &str,
    file_name: &std::ffi::OsStr,
    partial_guard: &mut Option<PartialGuard>,
    name: &str,
) -> Result<PathBuf, String> {
    use crate::fs_safety;
    use std::ffi::OsStr;
    use std::path::Path;

    let storage = |target: &Path, error: std::io::Error| {
        format!(
            "Couldn't keep a copy of {name} in {}: {error}",
            target.display()
        )
    };
    let resolve = |target: &Path, error: fs_safety::ResolveError| {
        storage(target, std::io::Error::other(error))
    };
    let partial_err = |error: std::io::Error| storage(partial_directory, error);
    let directory_err = |error: std::io::Error| storage(directory, error);
    let partial_root = fs_safety::Root::open_local(partial_directory).map_err(partial_err)?;
    let directory_root = fs_safety::Root::open_local(directory).map_err(directory_err)?;
    let staged_root =
        fs_safety::create_directories_beneath(&partial_root, Path::new(folder_name), 0o700)
            .map_err(|error| resolve(partial_directory, error))?;
    let folder_os = OsStr::new(folder_name);
    if let Err(error) = fs_safety::rename_new_between(
        &partial_root,
        OsStr::new(partial_name),
        &staged_root,
        file_name,
    ) {
        let _ = fs_safety::remove_directory_within(&partial_root, folder_os);
        return Err(resolve(partial_directory, error));
    }
    if let Some(guard) = partial_guard.as_mut() {
        guard.disarm();
    }
    let cleanup_staged = || {
        let _ = fs_safety::unlink_within(&staged_root, file_name);
        let _ = fs_safety::remove_directory_within(&partial_root, folder_os);
    };
    if let Err(error) = fs_safety::sync_directory(&staged_root) {
        cleanup_staged();
        return Err(partial_err(error));
    }
    if let Err(error) =
        fs_safety::rename_new_between(&partial_root, folder_os, &directory_root, folder_os)
    {
        cleanup_staged();
        return Err(resolve(directory, error));
    }
    fs_safety::sync_directory(&directory_root).map_err(directory_err)?;
    fs_safety::sync_directory(&partial_root).map_err(partial_err)?;
    Ok(directory.join(folder_name).join(file_name))
}

/// Fetches the device file `path` in parts through `request`, and keeps a
/// read-only copy for an external app. `received` hears the bytes held
/// of how many after each part. Answers the copy's path.
#[cfg(any(feature = "ui", all(test, feature = "host")))]
fn fetch_with(
    cache: &std::path::Path,
    root: &std::path::Path,
    path: &std::path::Path,
    mut received: impl FnMut(u64, u64),
    mut request: impl FnMut(super::Operation) -> Result<super::Reply, String>,
) -> Result<PathBuf, String> {
    use crate::digest::hex;
    use sha2::Digest;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let name = display_name(path);
    let download = uuid::Uuid::new_v4();
    let directory = cache.join(EXTERNAL_COPIES);
    let partial_directory = cache.join(PARTIAL);
    let storage = |target: &std::path::Path| {
        let display = target.display().to_string();
        let name = name.clone();
        move |error: std::io::Error| format!("Couldn't keep a copy of {name} in {display}: {error}")
    };
    crate::secure_file::prepare_private_directory(cache).map_err(storage(cache))?;
    crate::secure_file::prepare_private_directory(&directory).map_err(storage(&directory))?;
    crate::secure_file::prepare_private_directory(&partial_directory)
        .map_err(storage(&partial_directory))?;
    sweep_partials(&partial_directory, std::time::SystemTime::now());

    let mut hasher = sha2::Sha256::new();
    let mut offset = 0u64;
    let mut whole: Option<(u64, String)> = None;
    let mut reservation: Option<LocalReservation> = None;
    let partial_name = download.simple().to_string();
    let partial_path = partial_directory.join(&partial_name);
    let mut partial_guard: Option<PartialGuard> = None;
    let mut partial_file: Option<std::fs::File> = None;

    loop {
        let reply = request(super::Operation::ReadFilePart(PartRequest {
            download,
            root: root.to_owned(),
            path: path.to_owned(),
            offset,
        }))?;
        let super::Reply::FilePart(part) = reply else {
            return Err(format!(
                "The device answered with something other than {name}. Open it again."
            ));
        };
        let expected = whole.get_or_insert_with(|| (part.total, part.sha256.clone()));
        let end = offset.checked_add(part.bytes.len() as u64);
        if expected.0 != part.total
            || expected.1 != part.sha256
            || part.bytes.len() > PART_BYTES
            || (part.bytes.is_empty() && offset < part.total)
            || end.is_none_or(|end| end > part.total)
        {
            return Err(format!("{name} arrived incomplete. Open it again."));
        }
        if reservation.is_none() {
            let reserved =
                LocalReservation::reserve(&partial_directory, download, &name, part.total)?;
            // Read-only from the start: only a copy the device can take edits
            // back from becomes writable, through `copy_edits::prepare`.
            let file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o400)
                .open(&partial_path)
                .map_err(storage(&partial_directory))?;
            partial_guard = Some(PartialGuard::new(partial_path.clone()));
            partial_file = Some(file);
            reservation = Some(reserved);
        }
        let file = partial_file
            .as_mut()
            .expect("partial file opened on part 0");
        file.write_all(&part.bytes)
            .map_err(storage(&partial_directory))?;
        if let Some(reserved) = reservation.as_ref() {
            reserved.advance(part.bytes.len() as u64);
        }
        hasher.update(&part.bytes);
        offset += part.bytes.len() as u64;
        received(offset, part.total);
        if offset == part.total {
            break;
        }
    }
    let (_, sha256) = whole.expect("a part was received");
    if hex(&hasher.finalize()) != sha256 {
        return Err(format!("{name} changed on its way here. Open it again."));
    }
    if let Some(file) = partial_file.take() {
        file.sync_all().map_err(storage(&partial_directory))?;
    }

    let folder_name = uuid::Uuid::new_v4().simple().to_string();
    let file_name = local_name(path);
    publish_partial(
        &partial_directory,
        &partial_name,
        &directory,
        &folder_name,
        &file_name,
        &mut partial_guard,
        &name,
    )
}

/// Fetches the device file `path` from the selected device into a private,
/// read-only copy in this computer's cache, for the system's opener, and
/// answers the copy's path, or why there is none in words for the person
/// opening it. `received` hears the bytes held of how many after each part.
/// `cancel` ends the wait for the device or a part, however long it takes.
#[cfg(feature = "ui")]
pub fn fetch(
    root: &std::path::Path,
    path: &std::path::Path,
    cancel: &crate::process::CancellationToken,
    received: impl FnMut(u64, u64),
) -> Result<PathBuf, String> {
    let name = display_name(path);
    let directory = local_directory()?;
    let (connection, _hang_up) = super::ReadConnection::open_unless(
        crate::terminal_ipc::FILE_DOWNLOAD_PROTOCOL,
        |device| {
            let (device, command) = match device {
                Some(device) => (device, format!(", or run `cagents device update {device}`")),
                None => ("The device", String::new()),
            };
            format!(
                "{device} runs an older version of cagents that can't send its files to this computer. Update it from the device banner{command}, then open {name} again."
            )
        },
        cancel,
    )
    .map_err(|failure| fetch_failure(failure, &name))?;
    fetch_over(connection, &directory, root, path, received)
}

/// [`fetch`] over an open `connection`, into `directory`.
#[cfg(feature = "ui")]
pub(super) fn fetch_over(
    mut connection: super::ReadConnection,
    directory: &std::path::Path,
    root: &std::path::Path,
    path: &std::path::Path,
    received: impl FnMut(u64, u64),
) -> Result<PathBuf, String> {
    let name = display_name(path);
    fetch_with(directory, root, path, received, |operation| {
        connection
            .request(operation)
            .map_err(|failure| fetch_failure(failure, &name))
    })
}

/// Why the device didn't send `name`, in words for the person opening it.
#[cfg(feature = "ui")]
fn fetch_failure(failure: super::ReadFailure, name: &str) -> String {
    match failure {
        super::ReadFailure::Disconnected { device, .. } => format!(
            "Lost the connection to {device} while opening {name}. Open it again once {device} is back."
        ),
        super::ReadFailure::Failed(message) => message,
    }
}

#[cfg(all(test, feature = "host"))]
mod tests {
    use super::{serve::*, *};
    use crate::device_service::{Operation, Reply};
    use crate::digest::sha256_hex;
    use std::path::Path;

    fn digest(bytes: &[u8]) -> String {
        sha256_hex(bytes)
    }

    fn with_local<T>(test: impl FnOnce(&Path) -> T) -> T {
        let directory = tempfile::tempdir().unwrap();
        let local = directory.path().join("local");
        TEST_LOCAL_ROOM.with(|room| room.set(None));
        let result = test(&local);
        TEST_LOCAL_ROOM.with(|room| room.set(None));
        result
    }

    fn request(download: uuid::Uuid, path: &Path, offset: u64) -> PartRequest {
        PartRequest {
            download,
            root: "/".into(),
            path: path.to_owned(),
            offset,
        }
    }

    fn part(reply: Reply) -> Part {
        let Reply::FilePart(part) = reply else {
            panic!("a file part");
        };
        part
    }

    #[test]
    fn parts_reassemble_into_a_read_only_copy_named_as_the_device_file() {
        with_local(|local| {
            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("quarterly report.pdf");
            let bytes: Vec<u8> = (0..PART_BYTES * 2 + 17).map(|n| (n % 251) as u8).collect();
            std::fs::write(&path, &bytes).unwrap();
            let mut progress = Vec::new();
            let copy = fetch_with(
                local,
                Path::new("/"),
                &path,
                |received, total| progress.push((received, total)),
                |operation| {
                    let Operation::ReadFilePart(request) = operation else {
                        panic!("file parts only");
                    };
                    serve(7_001, request)
                },
            )
            .unwrap();
            assert_eq!(std::fs::read(&copy).unwrap(), bytes);
            assert_eq!(copy.file_name().unwrap(), "quarterly report.pdf");
            let total = bytes.len() as u64;
            assert_eq!(
                progress,
                [
                    (PART_BYTES as u64, total),
                    (PART_BYTES as u64 * 2, total),
                    (total, total)
                ]
            );
            use std::os::unix::fs::PermissionsExt;
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&copy), 0o400, "the copy is read-only");
            assert_eq!(mode(copy.parent().unwrap()), 0o700, "in a private folder");
            assert_eq!(mode(local), 0o700);
            assert_eq!(held(7_001), 0, "the last part drops the transfer");
            assert_eq!(
                std::fs::read_dir(local.join(PARTIAL)).unwrap().count(),
                0,
                "finished transfers leave no partial files behind"
            );
        });
    }

    #[test]
    fn an_atomically_replaced_file_after_the_first_part_arrives_intact() {
        with_local(|_| {
            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("build.log");
            let bytes = vec![b'a'; PART_BYTES + 10];
            std::fs::write(&path, &bytes).unwrap();
            let download = uuid::Uuid::new_v4();
            let first = part(serve(7_002, request(download, &path, 0)).unwrap());
            assert_eq!(first.total, bytes.len() as u64);
            assert_eq!(first.sha256, digest(&bytes));

            std::thread::sleep(std::time::Duration::from_millis(20));
            let replacement = source.path().join("build.log.tmp");
            std::fs::write(&replacement, b"rewritten").unwrap();
            std::fs::rename(&replacement, &path).unwrap();

            let second = part(serve(7_002, request(download, &path, PART_BYTES as u64)).unwrap());
            assert_eq!(second.sha256, first.sha256);
            assert_eq!([first.bytes, second.bytes].concat(), bytes);
            assert_eq!(held(7_002), 0);
        });
    }

    #[test]
    fn an_in_place_modified_file_fails_cleanly_and_keeps_no_copy() {
        with_local(|local| {
            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("build.log");
            let bytes = vec![b'a'; PART_BYTES + 10];
            std::fs::write(&path, &bytes).unwrap();
            let mut part_count = 0usize;
            let error = fetch_with(
                local,
                Path::new("/"),
                &path,
                |_, _| {},
                |operation| {
                    let Operation::ReadFilePart(request) = operation else {
                        panic!("file parts only");
                    };
                    if part_count == 1 {
                        std::fs::write(&path, b"rewritten").unwrap();
                    }
                    part_count += 1;
                    serve(7_012, request)
                },
            )
            .unwrap_err();
            assert!(
                error.contains("changed while it was being copied"),
                "{error}"
            );
            assert_eq!(held(7_012), 0);
            assert_eq!(
                std::fs::read_dir(local.join(EXTERNAL_COPIES))
                    .unwrap()
                    .count(),
                0
            );
            assert_eq!(std::fs::read_dir(local.join(PARTIAL)).unwrap().count(), 0);
        });
    }

    #[test]
    fn directories_fifos_and_relative_roots_are_refused() {
        with_local(|_| {
            let source = tempfile::tempdir().unwrap();
            let error = serve(7_003, request(uuid::Uuid::new_v4(), source.path(), 0)).unwrap_err();
            assert!(
                error.contains("is a folder. Open it in Device files"),
                "{error}"
            );

            let gone = source.path().join("report.pdf");
            let error = serve(7_003, request(uuid::Uuid::new_v4(), &gone, 0)).unwrap_err();
            assert_eq!(
                error,
                "report.pdf isn't on the device any more. It may have been moved or removed."
            );

            let fifo = source.path().join("pipe");
            let name = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
            // SAFETY: `name` is a valid NUL-terminated path.
            assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            let error = serve(7_003, request(uuid::Uuid::new_v4(), &fifo, 0)).unwrap_err();
            assert!(error.contains("pipe isn't a regular file"), "{error}");

            let error = serve(
                7_003,
                PartRequest {
                    root: "relative".into(),
                    ..request(uuid::Uuid::new_v4(), Path::new("a.txt"), 0)
                },
            )
            .unwrap_err();
            assert!(error.contains("working directory"), "{error}");
            assert_eq!(held(7_003), 0);
        });
    }

    #[test]
    fn a_sparse_file_past_256_mib_is_admitted_and_streamed() {
        with_local(|_| {
            const OVER_OLD_CAP: u64 = 256 * 1024 * 1024 + 1;
            let source = tempfile::tempdir().unwrap();
            let large = source.path().join("disk.img");
            std::fs::File::create(&large)
                .unwrap()
                .set_len(OVER_OLD_CAP)
                .unwrap();

            let download = uuid::Uuid::new_v4();
            let first = part(serve(7_013, request(download, &large, 0)).unwrap());
            assert_eq!(first.total, OVER_OLD_CAP);
            assert_eq!(first.bytes.len(), PART_BYTES);
            assert_eq!(held(7_013), 1);

            let tail = part(serve(7_013, request(download, &large, OVER_OLD_CAP - 1)).unwrap());
            assert_eq!(tail.total, OVER_OLD_CAP);
            assert_eq!(tail.sha256, first.sha256);
            assert_eq!(tail.bytes, [0u8]);
            assert_eq!(held(7_013), 0);
        });
    }

    #[test]
    fn local_disk_room_refuses_file_and_accounts_for_concurrent_downloads() {
        const GIB: u64 = 1024 * 1024 * 1024;
        with_local(|local| {
            TEST_LOCAL_ROOM.with(|room| room.set(Some(4 * GIB)));
            let partial = local.join(PARTIAL);
            crate::secure_file::prepare_private_directory(&partial).unwrap();

            // A 5 GiB file exceeds the 4 GiB available room and is refused on
            // part 0 before writing anything to disk.
            let error = fetch_with(
                local,
                Path::new("/"),
                Path::new("/device/archive.tar"),
                |_, _| {},
                |_| {
                    Ok(Reply::FilePart(Part {
                        total: 5 * GIB,
                        sha256: digest(b"placeholder"),
                        bytes: vec![0u8; PART_BYTES],
                    }))
                },
            )
            .unwrap_err();
            assert!(
                error.contains(
                    "This computer doesn't have room for archive.tar (5 GB needed, 4 GB free)"
                ),
                "{error}"
            );
            assert_eq!(std::fs::read_dir(&partial).unwrap().count(), 0);

            // An active 3 GiB reservation leaves 1 GiB free, refusing a 2 GiB
            // concurrent download until the first reservation releases.
            let active =
                LocalReservation::reserve(&partial, uuid::Uuid::new_v4(), "first.bin", 3 * GIB)
                    .unwrap();
            let error =
                LocalReservation::reserve(&partial, uuid::Uuid::new_v4(), "second.bin", 2 * GIB)
                    .err()
                    .expect("2 GiB must not fit beside 3 GiB in 4 GiB room");
            assert!(
                error.contains(
                    "This computer doesn't have room for second.bin (2 GB needed, 1 GB free)"
                ),
                "{error}"
            );

            // As the first download writes 2 GiB to disk, OS room falls by
            // 2 GiB while its remaining reservation drops by 2 GiB, keeping
            // free room conserved at 1 GiB (refusing 2 GiB, admitting 1 GiB).
            TEST_LOCAL_ROOM.with(|room| room.set(Some(2 * GIB)));
            active.advance(2 * GIB);
            let still_too_big =
                LocalReservation::reserve(&partial, uuid::Uuid::new_v4(), "second.bin", 2 * GIB)
                    .err()
                    .expect("2 GiB still must not fit beside 1 GiB remaining in 2 GiB room");
            assert!(
                still_too_big.contains(
                    "This computer doesn't have room for second.bin (2 GB needed, 1 GB free)"
                ),
                "{still_too_big}"
            );
            let second =
                LocalReservation::reserve(&partial, uuid::Uuid::new_v4(), "second.bin", GIB)
                    .unwrap();
            drop(second);
            drop(active);

            // After both drop and room is restored, all 4 GiB are available again.
            TEST_LOCAL_ROOM.with(|room| room.set(Some(4 * GIB)));
            let full =
                LocalReservation::reserve(&partial, uuid::Uuid::new_v4(), "full.bin", 4 * GIB)
                    .unwrap();
            drop(full);
        });
    }

    #[test]
    fn abandoned_local_partials_are_swept_without_touching_active_or_kept_copies() {
        use std::time::SystemTime;
        with_local(|cache| {
            let partial = cache.join(PARTIAL);
            let external = cache.join(EXTERNAL_COPIES);
            crate::secure_file::prepare_private_directory(&partial).unwrap();
            crate::secure_file::prepare_private_directory(&external).unwrap();

            let stale_id = uuid::Uuid::new_v4();
            let active_id = uuid::Uuid::new_v4();
            let stale = partial.join(stale_id.simple().to_string());
            let active = partial.join(active_id.simple().to_string());
            std::fs::write(&stale, b"crashed").unwrap();
            std::fs::write(&active, b"in-flight").unwrap();
            let kept =
                keep_copy_in(&external, Path::new("/device/kept.bin"), None, |_| Ok(())).unwrap();

            let _reservation =
                LocalReservation::reserve(&partial, active_id, "active.bin", 9).unwrap();

            // Before PARTIAL_RETENTION, neither partial is swept.
            sweep_partials(&partial, SystemTime::now());
            assert!(stale.exists());
            assert!(active.exists());

            // Past PARTIAL_RETENTION, only the unreserved stale partial goes;
            // the active reservation and kept external copy stay intact.
            sweep_partials(&partial, SystemTime::now() + PARTIAL_RETENTION * 2);
            assert!(!stale.exists(), "abandoned partial must be swept");
            assert!(active.exists(), "active download partial must stay");
            assert!(kept.exists(), "kept external copy must stay");
        });
    }

    #[test]
    fn idle_expiry_and_an_ended_connection_drop_transfers() {
        with_local(|_| {
            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("a.bin");
            std::fs::write(&path, vec![1u8; PART_BYTES + 1]).unwrap();
            let download = uuid::Uuid::new_v4();
            serve(7_004, request(download, &path, 0)).unwrap();
            assert_eq!(held(7_004), 1);
            expire_idle(std::time::Instant::now());
            assert_eq!(held(7_004), 1, "a fresh transfer stays");
            expire_idle(std::time::Instant::now() + IDLE);
            assert_eq!(held(7_004), 0, "an abandoned one goes");
            let error = serve(7_004, request(download, &path, PART_BYTES as u64)).unwrap_err();
            assert!(error.contains("interrupted"), "{error}");

            serve(7_005, request(uuid::Uuid::new_v4(), &path, 0)).unwrap();
            assert_eq!(held(7_005), 1);
            forget_connection(7_005);
            assert_eq!(held(7_005), 0);
        });
    }

    #[test]
    fn a_connection_holds_a_bounded_number_of_transfers() {
        with_local(|_| {
            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("a.bin");
            std::fs::write(&path, vec![1u8; PART_BYTES + 1]).unwrap();
            for _ in 0..MAX_PER_CONNECTION {
                serve(7_006, request(uuid::Uuid::new_v4(), &path, 0)).unwrap();
            }
            let error = serve(7_006, request(uuid::Uuid::new_v4(), &path, 0)).unwrap_err();
            assert!(error.contains("already sending other files"), "{error}");
            // Another part of a held transfer isn't another transfer, and
            // another connection has its own allowance.
            serve(7_007, request(uuid::Uuid::new_v4(), &path, 0)).unwrap();
            forget_connection(7_006);
            forget_connection(7_007);

            // The device holds at most so many across its connections.
            for connection in 0..MAX_TRANSFERS as u64 {
                serve(7_100 + connection, request(uuid::Uuid::new_v4(), &path, 0)).unwrap();
            }
            let error = serve(7_200, request(uuid::Uuid::new_v4(), &path, 0)).unwrap_err();
            assert!(error.contains("already sending other files"), "{error}");
            for connection in 0..MAX_TRANSFERS as u64 {
                forget_connection(7_100 + connection);
            }
            serve(7_200, request(uuid::Uuid::new_v4(), &path, 0)).unwrap();
            forget_connection(7_200);
        });
    }

    #[test]
    fn a_transfer_still_active_when_its_connection_ends_is_not_kept() {
        with_local(|_| {
            let key = (7_300, uuid::Uuid::new_v4());
            mark_taking(key);
            forget_connection(key.0);
            assert!(
                finish_taking(key),
                "its connection ended while it was active"
            );
            mark_taking(key);
            assert!(!finish_taking(key), "a live connection's is kept");
        });
    }

    #[test]
    fn a_failed_transfer_keeps_no_copy() {
        with_local(|local| {
            let error = fetch_with(
                local,
                Path::new("/"),
                Path::new("/device/a.txt"),
                |_, _| {},
                |_| {
                    Ok(Reply::FilePart(Part {
                        total: 6,
                        sha256: digest(b"other!"),
                        bytes: b"abcdef".to_vec(),
                    }))
                },
            )
            .unwrap_err();
            assert!(error.contains("a.txt changed on its way"), "{error}");
            assert_eq!(
                std::fs::read_dir(local.join(EXTERNAL_COPIES))
                    .unwrap()
                    .count(),
                0
            );
            assert_eq!(std::fs::read_dir(local.join(PARTIAL)).unwrap().count(), 0);
        });
    }

    #[test]
    fn the_preview_sweep_leaves_external_copies_at_their_original_paths() {
        use std::time::SystemTime;
        with_local(|cache| {
            let path = Path::new("/device/notes.md");
            let now = SystemTime::now();
            let legacy = keep_copy_in(cache, path, None, |_| Ok(())).unwrap();
            let external = fetch_with(
                cache,
                Path::new("/"),
                path,
                |_, _| {},
                |_| {
                    Ok(Reply::FilePart(Part {
                        total: 0,
                        sha256: digest(b""),
                        bytes: Vec::new(),
                    }))
                },
            )
            .unwrap();
            assert_eq!(
                external.parent().unwrap().parent().unwrap(),
                cache.join(EXTERNAL_COPIES)
            );
            let revision =
                crate::fs_safety::FileRevision::of(&std::fs::File::open(&external).unwrap())
                    .unwrap();
            let owner = super::super::copy_edits::prepare(&external, "fixture", path, |_, _| {
                Ok(super::super::copy_edits::Observed {
                    content: "".into(),
                    revision: Some(revision),
                })
            })
            .unwrap();
            drop(owner);
            let preview = keep_preview_in(cache, path, now, |_| Ok(())).unwrap();
            let unrelated = cache.join(PREVIEWS).join("notes");
            std::fs::create_dir(&unrelated).unwrap();

            keep_preview_in(cache, path, now + LOCAL_RETENTION * 2, |_| Ok(())).unwrap();

            assert!(!preview.exists(), "an expired preview goes");
            assert!(unrelated.exists(), "the sweep only removes previews");
            for copy in [legacy, external] {
                assert!(copy.exists(), "an external app can still use its path");
                // An app that saves by replacing its file needs the original folder.
                std::fs::rename(&copy, copy.with_file_name("saved.md")).unwrap();
            }
        });
    }

    #[test]
    fn a_copy_is_named_by_one_usable_component() {
        assert_eq!(local_name(Path::new("/w/report.pdf")), "report.pdf");
        assert_eq!(local_name(Path::new("/")), "file");
        assert_eq!(local_name(Path::new("/w/bad\nname")), "file");
    }

    #[test]
    fn abandoned_staged_download_directories_are_swept_after_retention() {
        use std::time::SystemTime;
        with_local(|cache| {
            let partial = cache.join(PARTIAL);
            crate::secure_file::prepare_private_directory(&partial).unwrap();

            let stale_dir = partial.join(uuid::Uuid::new_v4().simple().to_string());
            std::fs::create_dir(&stale_dir).unwrap();
            std::fs::write(stale_dir.join("notes.pdf"), b"crashed").unwrap();
            let stale_empty = partial.join(uuid::Uuid::new_v4().simple().to_string());
            std::fs::create_dir(&stale_empty).unwrap();

            sweep_partials(&partial, SystemTime::now());
            assert!(stale_dir.exists(), "a fresh staged directory stays");
            assert!(stale_empty.exists(), "a fresh empty staged directory stays");

            sweep_partials(&partial, SystemTime::now() + PARTIAL_RETENTION * 2);
            assert!(!stale_dir.exists(), "an expired staged directory is swept");
            assert!(
                !stale_empty.exists(),
                "an expired empty staged directory is swept"
            );
        });
    }

    #[test]
    fn publish_partial_stages_in_partial_and_cleans_up_on_publish_collision() {
        use std::ffi::OsStr;
        use std::os::unix::fs::PermissionsExt;
        with_local(|cache| {
            let partial = cache.join(PARTIAL);
            let external = cache.join(EXTERNAL_COPIES);
            crate::secure_file::prepare_private_directory(&partial).unwrap();
            crate::secure_file::prepare_private_directory(&external).unwrap();

            let collision = uuid::Uuid::new_v4().simple().to_string();
            let existing = external.join(&collision);
            std::fs::create_dir(&existing).unwrap();
            std::fs::write(existing.join("existing.bin"), b"keep").unwrap();

            let partial_name = uuid::Uuid::new_v4().simple().to_string();
            let partial_path = partial.join(&partial_name);
            std::fs::write(&partial_path, b"downloaded").unwrap();
            std::fs::set_permissions(&partial_path, std::fs::Permissions::from_mode(0o400))
                .unwrap();
            let mut guard = Some(PartialGuard::new(partial_path));
            let error = publish_partial(
                &partial,
                &partial_name,
                &external,
                &collision,
                OsStr::new("report.pdf"),
                &mut guard,
                "report.pdf",
            )
            .unwrap_err();
            drop(guard);
            assert!(!error.is_empty());
            assert_eq!(std::fs::read_dir(&partial).unwrap().count(), 0);
            assert_eq!(
                std::fs::read(existing.join("existing.bin")).unwrap(),
                b"keep"
            );
            assert!(!existing.join("report.pdf").exists());

            let fresh_partial = uuid::Uuid::new_v4().simple().to_string();
            let fresh_path = partial.join(&fresh_partial);
            std::fs::write(&fresh_path, b"downloaded").unwrap();
            std::fs::set_permissions(&fresh_path, std::fs::Permissions::from_mode(0o400)).unwrap();
            let mut guard = Some(PartialGuard::new(fresh_path));
            let fresh_folder = uuid::Uuid::new_v4().simple().to_string();
            let copy = publish_partial(
                &partial,
                &fresh_partial,
                &external,
                &fresh_folder,
                OsStr::new("report.pdf"),
                &mut guard,
                "report.pdf",
            )
            .unwrap();
            drop(guard);
            assert_eq!(std::fs::read(&copy).unwrap(), b"downloaded");
            assert_eq!(
                std::fs::metadata(&copy).unwrap().permissions().mode() & 0o777,
                0o400
            );
            assert_eq!(std::fs::read_dir(&partial).unwrap().count(), 0);
        });
    }
}
