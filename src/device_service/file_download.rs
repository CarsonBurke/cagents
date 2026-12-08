//! Files a device window opens in the computer displaying it: a PDF, an
//! image or any other file an agent made on the device, handed to the
//! application this computer opens it with.
//!
//! The window asks for the file in parts of at most [`PART_BYTES`], each its
//! own device operation on one connection, as [`super::file_upload`] sends
//! one the other way. On the first part the device copies the file into a
//! private snapshot, a temporary file with no name, and answers every part
//! from it with the snapshot's length and SHA-256 digest, so a file the agent
//! rewrites meanwhile still arrives whole, as it was when the window asked.
//! The window writes the parts to a private, read-only copy here and checks
//! the digest before handing the copy to the system's opener. A text copy
//! the device's editor can save becomes writable, and its saves go back to
//! the device: see [`super::copy_edits`].
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// The most file bytes one part carries, within the device's frame.
pub const PART_BYTES: usize = super::file_upload::PART_BYTES;

/// The largest file a device window opens on the computer displaying it.
pub const MAX_FILE_BYTES: u64 = super::file_upload::MAX_FILE_BYTES;

/// One part of a device file the window asks for.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PartRequest {
    /// Names this transfer among the connection's; a fresh one per file.
    pub download: uuid::Uuid,
    /// The conversation's working directory, which a relative `path` is
    /// read against, as [`super::Operation::ReadImage`] reads one.
    pub root: PathBuf,
    pub path: PathBuf,
    /// Where the part starts in the file. The first part, at 0, takes the
    /// snapshot every later one is read from.
    pub offset: u64,
}

/// One part of a device file, as the device's snapshot holds it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Part {
    /// The whole snapshot's length and lowercase SHA-256 digest.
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
    use super::{MAX_FILE_BYTES, PART_BYTES, Part, PartRequest, display_name};
    use sha2::Digest;
    use std::{
        collections::{HashMap, HashSet},
        fs::File,
        os::unix::fs::FileExt,
        path::PathBuf,
        sync::Arc,
        time::{Duration, Instant},
    };

    /// Snapshots one connection holds at once. A window opens a connection
    /// per file, so this bounds a client that asks for several on one.
    pub(super) const MAX_PER_CONNECTION: usize = 2;
    /// Snapshots the device holds at once, for every window, and their
    /// combined size, so a few windows can't fill its disk.
    pub(super) const MAX_SNAPSHOTS: usize = 6;
    pub(super) const MAX_SNAPSHOT_BYTES: u64 = 1024 * 1024 * 1024;
    /// A snapshot whose next part has not been asked for by then was
    /// abandoned, as an upload is in [`super::super::file_upload`].
    pub(super) const IDLE: Duration =
        crate::control::DEVICE_OPERATION_DEADLINE.saturating_add(Duration::from_secs(30));
    const DIRECTORY: &str = "device-file-snapshots";

    const INTERRUPTED: &str = "The file transfer was interrupted. Open the file again.";

    struct Snapshot {
        root: PathBuf,
        path: PathBuf,
        /// Unlinked when it was made, so it goes with the last handle to it,
        /// a daemon that stopped included.
        file: Arc<File>,
        total: u64,
        sha256: String,
        touched: Instant,
    }

    /// A transfer is its connection's: another connection can't continue it,
    /// and it ends with that connection.
    pub(super) type Key = (u64, uuid::Uuid);

    #[derive(Default)]
    struct Snapshots {
        held: HashMap<Key, Snapshot>,
        /// Snapshots being taken outside the lock, and the bytes reserved
        /// for each.
        taking: HashMap<Key, u64>,
        /// Those of `taking` whose connection has ended: still counted
        /// until their copy stops, then never kept.
        abandoned: HashSet<Key>,
    }

    impl Snapshots {
        fn count(&self, connection: u64) -> usize {
            self.held
                .keys()
                .chain(self.taking.keys())
                .filter(|(owner, _)| *owner == connection)
                .count()
        }

        /// Ends `key`'s reservation, answering whether its connection
        /// ended while it was taken.
        fn finish_taking(&mut self, key: Key) -> bool {
            self.taking.remove(&key);
            self.abandoned.remove(&key)
        }

        fn bytes(&self) -> u64 {
            self.held
                .values()
                .map(|snapshot| snapshot.total)
                .chain(self.taking.values().copied())
                .fold(0, u64::saturating_add)
        }
    }

    #[cfg(not(test))]
    static SNAPSHOTS: std::sync::Mutex<Option<Snapshots>> = std::sync::Mutex::new(None);

    #[cfg(test)]
    thread_local! {
        /// Each test's own snapshots, so one test's expiry or limits can't
        /// reach another's running beside it.
        static TEST_SNAPSHOTS: std::cell::RefCell<Snapshots> = std::cell::RefCell::default();
    }

    fn with_snapshots<T>(change: impl FnOnce(&mut Snapshots) -> T) -> T {
        #[cfg(test)]
        return TEST_SNAPSHOTS.with(|snapshots| change(&mut snapshots.borrow_mut()));
        #[cfg(not(test))]
        change(
            SNAPSHOTS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get_or_insert_with(Snapshots::default),
        )
    }

    #[cfg(test)]
    thread_local! {
        pub(super) static TEST_DIRECTORY: std::cell::RefCell<Option<PathBuf>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Where snapshots are made: a private folder in the device's cache,
    /// on disk rather than in memory, which holds no names once they are.
    fn directory() -> Result<PathBuf, String> {
        #[cfg(test)]
        if let Some(path) = TEST_DIRECTORY.with(|path| path.borrow().clone()) {
            return Ok(path);
        }
        Ok(crate::instance::project_dirs()
            .ok_or("This device has no cache folder to prepare files in.")?
            .cache_dir()
            .join(DIRECTORY))
    }

    /// Answers one part asked for on `connection`, taking the file's
    /// snapshot on the first.
    pub fn serve(
        connection: u64,
        request: PartRequest,
    ) -> Result<crate::device_service::Reply, String> {
        let key = (connection, request.download);
        let (file, total, sha256) = if request.offset == 0 {
            discard(key);
            take(key, &request)?
        } else {
            let held = with_snapshots(|snapshots| {
                let snapshot = snapshots
                    .held
                    .get_mut(&key)
                    .filter(|held| held.root == request.root && held.path == request.path)?;
                snapshot.touched = Instant::now();
                Some((
                    snapshot.file.clone(),
                    snapshot.total,
                    snapshot.sha256.clone(),
                ))
            });
            held.ok_or_else(|| {
                discard(key);
                INTERRUPTED.to_owned()
            })?
        };
        if request.offset > total {
            discard(key);
            return Err(INTERRUPTED.into());
        }
        let length = (total - request.offset).min(PART_BYTES as u64) as usize;
        if request.offset + length as u64 == total {
            // The last part: nothing more will be asked of this snapshot.
            discard(key);
        }
        let mut bytes = vec![0; length];
        file.read_exact_at(&mut bytes, request.offset)
            .map_err(|error| format!("The device couldn't read its copy of the file: {error}"))?;
        Ok(crate::device_service::Reply::FilePart(Part {
            total,
            sha256,
            bytes,
        }))
    }

    type Taken = (Arc<File>, u64, String);

    fn busy(name: &str) -> String {
        format!(
            "The device is already sending other files. Wait for them to open, then open {name} again."
        )
    }

    /// Opens the file the window asks for and copies it into a snapshot,
    /// within the device's limits.
    fn take(key: Key, request: &PartRequest) -> Result<Taken, String> {
        let name = display_name(&request.path);
        if !request.path.is_absolute() && !request.root.is_absolute() {
            return Err(format!(
                "Couldn't open {name}: the conversation's working directory on the device isn't known. Ask for an absolute file link."
            ));
        }
        // As an image is read: kernel symlink and `..` rules, no searching.
        let path = request.root.join(&request.path);
        let reader =
            crate::file_read::Reader::open_nonblocking(&path).map_err(|error| {
                match error.kind() {
                    std::io::ErrorKind::NotFound => format!(
                        "{name} isn't on the device any more. It may have been moved or removed."
                    ),
                    std::io::ErrorKind::PermissionDenied => {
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
        let too_large = || {
            format!(
                "{name} is larger than the {} MiB a device window opens on this computer.",
                MAX_FILE_BYTES / (1024 * 1024)
            )
        };
        if reader.info.bytes > MAX_FILE_BYTES {
            return Err(too_large());
        }
        let reserved = reader.info.bytes;
        with_snapshots(|snapshots| {
            if snapshots.count(key.0) >= MAX_PER_CONNECTION
                || snapshots.held.len() + snapshots.taking.len() >= MAX_SNAPSHOTS
                || snapshots.bytes().saturating_add(reserved) > MAX_SNAPSHOT_BYTES
            {
                return Err(busy(&name));
            }
            snapshots.taking.insert(key, reserved);
            Ok(())
        })?;
        // Copied and hashed outside the lock, so other transfers go on.
        let taken = snapshot(reader, &name).and_then(|(file, total)| {
            if total > MAX_FILE_BYTES {
                return Err(too_large());
            }
            let sha256 = digest(&file, total)?;
            Ok((file, total, sha256))
        });
        with_snapshots(|snapshots| {
            let abandoned = snapshots.finish_taking(key);
            let (file, total, sha256) = taken?;
            let file = Arc::new(file);
            // A file of one part is answered whole; there is nothing to keep,
            // nor for a connection that has ended.
            if total > PART_BYTES as u64 && !abandoned {
                // A file that grew while it was copied may not fit after all.
                if snapshots.bytes().saturating_add(total) > MAX_SNAPSHOT_BYTES {
                    return Err(busy(&name));
                }
                snapshots.held.insert(
                    key,
                    Snapshot {
                        root: request.root.clone(),
                        path: request.path.clone(),
                        file: file.clone(),
                        total,
                        sha256: sha256.clone(),
                        touched: Instant::now(),
                    },
                );
                // The next deadline for [`expire_idle`].
                crate::daemon::wake();
            }
            Ok((file, total, sha256))
        })
    }

    /// Copies the open file, at most one byte past the limit, into a new
    /// nameless file in the snapshot folder.
    fn snapshot(reader: crate::file_read::Reader, name: &str) -> Result<(File, u64), String> {
        let failed =
            |error: std::io::Error| format!("The device couldn't prepare {name} to send: {error}");
        let directory = directory()?;
        crate::secure_file::prepare_private_directory(&directory).map_err(failed)?;
        let file = tempfile::tempfile_in(&directory).map_err(failed)?;
        let copied = reader
            .copy_up_to(&file, MAX_FILE_BYTES + 1)
            .map_err(failed)?;
        Ok((file, copied))
    }

    fn digest(file: &File, total: u64) -> Result<String, String> {
        let mut hasher = sha2::Sha256::new();
        let mut buffer = vec![0; PART_BYTES];
        let mut offset = 0;
        while offset < total {
            let want = (total - offset).min(PART_BYTES as u64) as usize;
            file.read_exact_at(&mut buffer[..want], offset)
                .map_err(|error| {
                    format!("The device couldn't read its copy of the file: {error}")
                })?;
            hasher.update(&buffer[..want]);
            offset += want as u64;
        }
        Ok(format!("{:x}", hasher.finalize()))
    }

    fn discard(key: Key) {
        with_snapshots(|snapshots| snapshots.held.remove(&key));
    }

    /// Drops abandoned snapshots and returns the next deadline, if any.
    pub fn expire_idle(now: Instant) -> Option<Instant> {
        with_snapshots(|snapshots| {
            snapshots
                .held
                .retain(|_, snapshot| now.saturating_duration_since(snapshot.touched) < IDLE);
            snapshots
                .held
                .values()
                .map(|snapshot| snapshot.touched + IDLE)
                .min()
        })
    }

    /// Drops what an ended connection was being sent.
    pub fn forget_connection(connection: u64) {
        with_snapshots(|snapshots| {
            snapshots.held.retain(|(owner, _), _| *owner != connection);
            let Snapshots {
                taking, abandoned, ..
            } = snapshots;
            abandoned.extend(
                taking
                    .keys()
                    .filter(|(owner, _)| *owner == connection)
                    .copied(),
            );
        });
    }

    #[cfg(test)]
    pub(super) fn mark_taking(key: Key) {
        with_snapshots(|snapshots| {
            snapshots.taking.insert(key, 0);
        });
    }

    #[cfg(test)]
    pub(super) fn finish_taking(key: Key) -> bool {
        with_snapshots(|snapshots| snapshots.finish_taking(key))
    }

    #[cfg(test)]
    pub(super) fn held(connection: u64) -> usize {
        with_snapshots(|snapshots| snapshots.count(connection))
    }

    #[cfg(test)]
    pub(super) fn snapshot_folder(path: &std::path::Path) {
        TEST_DIRECTORY.with(|directory| *directory.borrow_mut() = Some(path.to_owned()));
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
    use sha2::Digest;
    use std::io::Write;
    let name = display_name(path);
    let download = uuid::Uuid::new_v4();
    let directory = cache.join(EXTERNAL_COPIES);
    keep_copy_in(&directory, path, None, |file| {
        let mut hasher = sha2::Sha256::new();
        let mut offset = 0u64;
        let mut whole: Option<(u64, String)> = None;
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
            if *expected != (part.total, part.sha256.clone())
                || part.total > MAX_FILE_BYTES
                || part.bytes.len() > PART_BYTES
                || (part.bytes.is_empty() && offset < part.total)
                || end.is_none_or(|end| end > part.total)
            {
                return Err(format!("{name} arrived incomplete. Open it again."));
            }
            file.write_all(&part.bytes).map_err(|error| {
                format!(
                    "Couldn't keep a copy of {name} in {}: {error}",
                    directory.display()
                )
            })?;
            hasher.update(&part.bytes);
            offset += part.bytes.len() as u64;
            received(offset, part.total);
            if offset == part.total {
                break;
            }
        }
        let (_, sha256) = whole.expect("a part was received");
        if format!("{:x}", hasher.finalize()) != sha256 {
            return Err(format!("{name} changed on its way here. Open it again."));
        }
        Ok(())
    })
}

/// Fetches the device file `path` from the selected device into a private,
/// read-only copy in this computer's cache, for the system's opener, and
/// answers the copy's path, or why there is none in words for the person
/// opening it. `received` hears the bytes held of how many after each part.
#[cfg(feature = "ui")]
pub fn fetch(
    root: &std::path::Path,
    path: &std::path::Path,
    received: impl FnMut(u64, u64),
) -> Result<PathBuf, String> {
    use super::ReadFailure;
    let name = display_name(path);
    let directory = local_directory()?;
    let failure = |failure: ReadFailure| match failure {
        ReadFailure::Disconnected { device, .. } => format!(
            "Lost the connection to {device} while opening {name}. Open it again once {device} is back."
        ),
        ReadFailure::Failed(message) => message,
    };
    let mut connection = super::ReadConnection::open(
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
    )
    .map_err(failure)?;
    fetch_with(&directory, root, path, received, |operation| {
        connection.request(operation).map_err(failure)
    })
}

#[cfg(all(test, feature = "host"))]
mod tests {
    use super::{serve::*, *};
    use crate::device_service::{Operation, Reply};
    use std::path::Path;

    fn digest(bytes: &[u8]) -> String {
        use sha2::Digest;
        format!("{:x}", sha2::Sha256::digest(bytes))
    }

    /// Runs `test` with snapshots made in a folder of its own, and a local
    /// folder for the copies.
    fn with_folders<T>(test: impl FnOnce(&Path, &Path) -> T) -> T {
        let directory = tempfile::tempdir().unwrap();
        let snapshots = directory.path().join("snapshots");
        snapshot_folder(&snapshots);
        let result = test(&snapshots, &directory.path().join("local"));
        TEST_DIRECTORY.with(|path| *path.borrow_mut() = None);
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
        with_folders(|snapshots, local| {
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
            assert_eq!(held(7_001), 0, "the last part drops the snapshot");
            assert_eq!(
                std::fs::read_dir(snapshots).unwrap().count(),
                0,
                "a snapshot has no name on disk"
            );
        });
    }

    #[test]
    fn a_file_changed_after_the_first_part_arrives_as_it_was_snapshotted() {
        with_folders(|_, _| {
            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("build.log");
            let bytes = vec![b'a'; PART_BYTES + 10];
            std::fs::write(&path, &bytes).unwrap();
            let download = uuid::Uuid::new_v4();
            let first = part(serve(7_002, request(download, &path, 0)).unwrap());
            assert_eq!(first.total, bytes.len() as u64);
            assert_eq!(first.sha256, digest(&bytes));
            std::fs::write(&path, b"rewritten").unwrap();
            let second = part(serve(7_002, request(download, &path, PART_BYTES as u64)).unwrap());
            assert_eq!(second.sha256, first.sha256);
            assert_eq!([first.bytes, second.bytes].concat(), bytes);
        });
    }

    #[test]
    fn directories_fifos_and_oversized_files_are_refused() {
        with_folders(|_, _| {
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

            let large = source.path().join("disk.img");
            std::fs::File::create(&large)
                .unwrap()
                .set_len(MAX_FILE_BYTES + 1)
                .unwrap();
            let error = serve(7_003, request(uuid::Uuid::new_v4(), &large, 0)).unwrap_err();
            assert!(
                error.contains("disk.img is larger than the 256 MiB"),
                "{error}"
            );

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
    fn idle_expiry_and_an_ended_connection_drop_snapshots() {
        with_folders(|_, _| {
            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("a.bin");
            std::fs::write(&path, vec![1u8; PART_BYTES + 1]).unwrap();
            let download = uuid::Uuid::new_v4();
            serve(7_004, request(download, &path, 0)).unwrap();
            assert_eq!(held(7_004), 1);
            expire_idle(std::time::Instant::now());
            assert_eq!(held(7_004), 1, "a fresh snapshot stays");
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
    fn a_connection_holds_a_bounded_number_of_snapshots() {
        with_folders(|_, _| {
            let source = tempfile::tempdir().unwrap();
            let path = source.path().join("a.bin");
            std::fs::write(&path, vec![1u8; PART_BYTES + 1]).unwrap();
            for _ in 0..MAX_PER_CONNECTION {
                serve(7_006, request(uuid::Uuid::new_v4(), &path, 0)).unwrap();
            }
            let error = serve(7_006, request(uuid::Uuid::new_v4(), &path, 0)).unwrap_err();
            assert!(error.contains("already sending other files"), "{error}");
            // Another part of a held snapshot isn't another snapshot, and
            // another connection has its own allowance.
            serve(7_007, request(uuid::Uuid::new_v4(), &path, 0)).unwrap();
            forget_connection(7_006);
            forget_connection(7_007);

            // The device holds at most so many across its connections.
            for connection in 0..MAX_SNAPSHOTS as u64 {
                serve(7_100 + connection, request(uuid::Uuid::new_v4(), &path, 0)).unwrap();
            }
            let error = serve(7_200, request(uuid::Uuid::new_v4(), &path, 0)).unwrap_err();
            assert!(error.contains("already sending other files"), "{error}");
            for connection in 0..MAX_SNAPSHOTS as u64 {
                forget_connection(7_100 + connection);
            }
            serve(7_200, request(uuid::Uuid::new_v4(), &path, 0)).unwrap();
            forget_connection(7_200);
        });
    }

    #[test]
    fn a_snapshot_still_being_taken_when_its_connection_ends_is_not_kept() {
        with_folders(|_, _| {
            let key = (7_300, uuid::Uuid::new_v4());
            mark_taking(key);
            forget_connection(key.0);
            assert!(
                finish_taking(key),
                "its connection ended while it was taken"
            );
            mark_taking(key);
            assert!(!finish_taking(key), "a live connection's is kept");
        });
    }

    #[test]
    fn a_failed_transfer_keeps_no_copy() {
        with_folders(|_, local| {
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
        });
    }

    #[test]
    fn the_preview_sweep_leaves_external_copies_at_their_original_paths() {
        use std::time::SystemTime;
        with_folders(|_, cache| {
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
                Ok(super::super::editor::Loaded {
                    text: String::new(),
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
}
