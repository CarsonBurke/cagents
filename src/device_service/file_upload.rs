//! Files other than images that a device window sends from the computer
//! displaying it.
//!
//! A local window attaches such a file by its path, and the provider reads it
//! there. A device's provider can't read this computer's files, so the window
//! sends a copy in parts of at most [`PART_BYTES`], each its own device
//! operation on one connection, as [`super::image_upload`] sends an image.
//! Unlike an image, the device writes each part to a private partial file as
//! it arrives rather than holding the file in memory, and once the last part
//! arrives and its digest matches, it moves the file into a folder of its
//! own in its upload store and answers the attachment by that path.
//!
//! A file of any size is sent: no part of it is ever held whole in memory.
//! The store keeps every upload for [`RETENTION`]. It takes a file while the
//! device's disk has room for it and still keeps [`free_reserve`] free, and
//! holds at most [`MAX_STORED`] files: past either it refuses a new file
//! rather than removing one a draft may still name.
use serde::{Deserialize, Serialize};

/// The most file bytes one part carries, within the device's client frame.
pub const PART_BYTES: usize = super::image_upload::PART_BYTES;

/// The longest name the device keeps for a file, in bytes.
pub const MAX_NAME_BYTES: usize = super::image_upload::MAX_NAME_BYTES;

/// The most files the device's upload store holds, which bounds the walk
/// each new upload makes of it.
pub const MAX_STORED: usize = 4096;

/// What the device's disk keeps free beside the files it is sent, out of
/// `size` in all: a twentieth of it, and at most 1 GiB.
pub const fn free_reserve(size: u64) -> u64 {
    let most = 1024 * 1024 * 1024;
    if size / 20 < most { size / 20 } else { most }
}

/// A size as a person reads it, in GB to a tenth past 1 GiB.
#[cfg(any(feature = "host", feature = "ui"))]
pub(super) fn size_label(bytes: u64) -> String {
    const GIB: u64 = 1024 * 1024 * 1024;
    if bytes < GIB {
        return crate::artifact::size_label(bytes);
    }
    let tenths = (bytes / (GIB / 10)).max(10);
    match tenths % 10 {
        0 => format!("{} GB", tenths / 10),
        tenth => format!("{}.{tenth} GB", tenths / 10),
    }
}

/// The bytes the file system holding `path` can still take while keeping its
/// [`free_reserve`] free.
#[cfg(any(feature = "host", feature = "ui"))]
pub(super) fn disk_room(path: &std::path::Path) -> Result<u64, String> {
    use std::os::unix::ffi::OsStrExt as _;
    let path =
        std::ffi::CString::new(path.as_os_str().as_bytes()).map_err(|error| error.to_string())?;
    let (unit, blocks, free, available) = crate::device_stats::block_counts(&path)
        .ok_or_else(|| "its disk's free space couldn't be read".to_owned())?;
    let size = blocks
        .saturating_sub(free)
        .saturating_add(available)
        .saturating_mul(unit);
    Ok(available
        .saturating_mul(unit)
        .saturating_sub(free_reserve(size)))
}

/// How long the device keeps a file it was sent.
pub const RETENTION: std::time::Duration = std::time::Duration::from_secs(30 * 24 * 60 * 60);

/// Whose upload a file is: a chat attachment, named by its provider, or a
/// file sent to a terminal.
#[cfg(any(feature = "ui", feature = "host"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rule {
    Chat(crate::agent::Provider),
    Terminal,
}

#[cfg(any(feature = "ui", feature = "host"))]
impl Rule {
    fn retry(self) -> &'static str {
        match self {
            Self::Chat(_) => "Attach the file again.",
            Self::Terminal => "Paste or drop the file again.",
        }
    }
}

/// One part of a file on its way to the device.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FilePart {
    /// Names this transfer among the device's uploads; a fresh one per file.
    pub upload: uuid::Uuid,
    /// Whose size rule the file is staged under.
    pub provider: crate::agent::Provider,
    /// What the file was called on the computer sending it.
    pub name: String,
    /// The whole file's length and lowercase SHA-256 digest.
    pub total: u64,
    pub sha256: String,
    /// Where these bytes start in the file.
    pub offset: u64,
    pub bytes: Vec<u8>,
}

/// A terminal upload part on a connection that negotiated terminal file uploads.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TerminalFilePart {
    pub upload: uuid::Uuid,
    pub name: String,
    pub total: u64,
    pub sha256: String,
    pub offset: u64,
    pub bytes: Vec<u8>,
}

impl crate::terminal_ipc::named::Operation for TerminalFilePart {
    const CAPABILITY: crate::terminal_ipc::capabilities::Capability =
        crate::terminal_ipc::capabilities::Capability::DeviceTerminalFilePart;
    type Reply = StagedFile;
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StagedFile {
    pub received: u64,
    pub path: Option<std::path::PathBuf>,
}

#[cfg(any(feature = "ui", feature = "host"))]
impl TerminalFilePart {
    pub fn legacy(self, provider: crate::agent::Provider) -> FilePart {
        let Self {
            upload,
            name,
            total,
            sha256,
            offset,
            bytes,
        } = self;
        FilePart {
            upload,
            provider,
            name,
            total,
            sha256,
            offset,
            bytes,
        }
    }
}

const STORE_DIRECTORY: &str = "chat-file-uploads";

/// Where this installation's daemon keeps the files it is sent.
pub fn store_directory() -> Option<std::path::PathBuf> {
    Some(
        crate::instance::project_dirs()?
            .data_dir()
            .join(STORE_DIRECTORY),
    )
}

/// Removes the file a daemon answered it keeps at `path`, and the folder of
/// its own it has there. Nothing but such a file of `store`, which is
/// [`store_directory`] outside tests, is touched. For a file no draft or
/// message names, by whoever sent it.
pub fn remove(store: &std::path::Path, path: &std::path::Path) -> std::io::Result<()> {
    use crate::fs_safety;
    let (store, folder, held, name) = stored(store, path)?;
    fs_safety::unlink_within(&held, name).map_err(std::io::Error::other)?;
    fs_safety::remove_directory_within(&store, folder).map_err(std::io::Error::other)?;
    fs_safety::sync_directory(&store)
}

/// Opens the file a daemon answered it keeps at `path` in `store`, refusing
/// any other as [`remove`] does.
#[cfg(feature = "host")]
pub(super) fn open_stored(
    store: &std::path::Path,
    path: &std::path::Path,
) -> std::io::Result<std::fs::File> {
    let (_, _, held, name) = stored(store, path)?;
    let file =
        crate::fs_safety::open_beneath(&held, name.as_ref()).map_err(std::io::Error::other)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    Ok(file)
}

/// The store, and the name and descriptor of the folder of its own that a
/// file kept at `path` in it has there, with the file's name.
fn stored<'a>(
    store: &std::path::Path,
    path: &'a std::path::Path,
) -> std::io::Result<(
    crate::fs_safety::Root,
    &'a std::ffi::OsStr,
    crate::fs_safety::Root,
    &'a std::ffi::OsStr,
)> {
    use crate::fs_safety::{self, Root};
    let elsewhere = || std::io::Error::from(std::io::ErrorKind::InvalidInput);
    let name = path.file_name().ok_or_else(elsewhere)?;
    let folder = path
        .parent()
        .filter(|folder| folder.parent() == Some(store))
        .and_then(std::path::Path::file_name)
        .filter(|folder| {
            // Named as the store names them, which nothing else in it is.
            folder.to_str().is_some_and(|folder| {
                uuid::Uuid::try_parse(folder)
                    .is_ok_and(|upload| upload.simple().to_string() == folder)
            })
        })
        .ok_or_else(elsewhere)?;
    let store = Root::open(store)?;
    let held = fs_safety::open_directory_beneath(&store, folder.as_ref())
        .map_err(std::io::Error::other)?;
    Ok((store, folder, held, name))
}

/// The name the device stores a file under: the last component of what it
/// was called, if that is a usable file name, and `attachment` otherwise.
#[cfg(feature = "host")]
fn stored_name(name: &str) -> String {
    let leaf = name.rsplit('/').next().unwrap_or_default();
    if leaf.is_empty()
        || leaf == "."
        || leaf == ".."
        || leaf.len() > MAX_NAME_BYTES
        || leaf.chars().any(char::is_control)
    {
        "attachment".into()
    } else {
        leaf.into()
    }
}

#[cfg(feature = "host")]
pub use receive::{expire_idle, forget_connection, receive, receive_terminal};

#[cfg(feature = "host")]
mod receive {
    use super::{FilePart, MAX_STORED, PART_BYTES, RETENTION, Rule, StagedFile, TerminalFilePart};
    use crate::digest::hex;
    use crate::fs_safety::{self, Root};
    use sha2::Digest;
    use std::{
        collections::HashMap,
        ffi::{OsStr, OsString},
        fs::File,
        io::Write,
        os::unix::fs::MetadataExt,
        path::{Path, PathBuf},
        sync::{Mutex, PoisonError},
        time::{Duration, Instant, SystemTime},
    };

    /// Files the device receives at once, from every window sending to it.
    const MAX_UPLOADS: usize = 4;
    /// An upload whose next part has not come by then was abandoned; see
    /// [`super::super::image_upload`].
    pub(super) const IDLE: Duration =
        crate::control::DEVICE_OPERATION_DEADLINE.saturating_add(Duration::from_secs(30));
    const PARTIAL: &str = ".partial";

    const INTERRUPTED: &str = "The file transfer was interrupted.";
    fn full(store: &Path, rule: Rule) -> String {
        format!(
            "The device's store of files sent to it is full ({MAX_STORED} files). Files are kept \
             for 30 days. Remove some from {} on the device or wait. {}",
            store.display(),
            rule.retry()
        )
    }

    fn no_room(name: &str, size: u64, room: u64, rule: Rule) -> String {
        format!(
            "The device doesn't have room for {name} ({} needed, {} free). Free some space on \
             the device. {}",
            super::size_label(size),
            super::size_label(room),
            rule.retry()
        )
    }

    /// The bytes the store's file system can still take while keeping its
    /// [`super::free_reserve`] free.
    fn room(store: &Root) -> Result<u64, String> {
        #[cfg(test)]
        if let Some(room) = TEST_ROOM.with(std::cell::Cell::get) {
            return Ok(room);
        }
        super::disk_room(store.path()).map_err(storage_error)
    }

    /// The device's upload store, private to its account.
    pub(super) struct Store {
        root: Root,
        partial: Root,
    }

    impl Store {
        fn open() -> Result<Self, String> {
            let path = super::store_directory()
                .ok_or("This device has no application data folder for files sent to it.")?;
            Self::at(&path)
        }

        pub(super) fn at(path: &Path) -> Result<Self, String> {
            crate::secure_file::prepare_private_directory(path).map_err(storage_error)?;
            crate::secure_file::reject_symlink_components(path).map_err(storage_error)?;
            crate::secure_file::validate_owned_directory(path).map_err(storage_error)?;
            let root = Root::open(path).map_err(storage_error)?;
            if root.metadata().map_err(storage_error)?.mode() & 0o077 != 0 {
                return Err("The device's store of files sent to it isn't private.".into());
            }
            let partial = fs_safety::create_directories_beneath(&root, Path::new(PARTIAL), 0o700)
                .map_err(storage_error)?;
            Ok(Self { root, partial })
        }

        /// Removes what has outlived [`RETENTION`], partial files or staged
        /// folders left by a daemon that stopped mid-transfer, and aged empty
        /// upload folders, then answers how many files the store holds. A
        /// partial entry still being written was touched within [`IDLE`], or
        /// its upload has expired.
        pub(super) fn sweep(&self, now: SystemTime) -> Result<usize, String> {
            let older = |modified: i64, age: Duration| {
                let modified = SystemTime::UNIX_EPOCH
                    + Duration::from_secs(u64::try_from(modified).unwrap_or_default());
                now.duration_since(modified).unwrap_or_default() >= age
            };
            for name in self.entries(&self.partial)? {
                let Ok(metadata) = fs_safety::metadata_beneath(&self.partial, Path::new(&name))
                else {
                    continue;
                };
                if !older(metadata.mtime(), IDLE * 2) {
                    continue;
                }
                if !metadata.is_dir() {
                    let _ = fs_safety::unlink_within(&self.partial, &name);
                    continue;
                }
                let Ok(staged) = fs_safety::open_directory_beneath(&self.partial, Path::new(&name))
                else {
                    continue;
                };
                if let Ok(leaves) = self.entries(&staged) {
                    for leaf in &leaves {
                        let _ = fs_safety::unlink_within(&staged, leaf);
                    }
                }
                let _ = fs_safety::remove_directory_within(&self.partial, &name);
            }
            let mut files = 0usize;
            for name in self.entries(&self.root)? {
                if name == PARTIAL || uuid::Uuid::try_parse(&name.to_string_lossy()).is_err() {
                    continue;
                }
                let Ok(folder) = fs_safety::open_directory_beneath(&self.root, Path::new(&name))
                else {
                    continue;
                };
                let modified = folder.metadata().map_err(storage_error)?.mtime();
                if older(modified, RETENTION) {
                    for leaf in &self.entries(&folder)? {
                        let _ = fs_safety::unlink_within(&folder, leaf);
                    }
                    let _ = fs_safety::remove_directory_within(&self.root, &name);
                    continue;
                }
                if older(modified, IDLE * 2)
                    && fs_safety::first_entries_within(&folder, 1)
                        .is_ok_and(|(entries, _)| entries.is_empty())
                    && fs_safety::remove_directory_within(&self.root, &name).is_ok()
                {
                    continue;
                }
                files += 1;
            }
            Ok(files)
        }

        fn entries(&self, directory: &Root) -> Result<Vec<OsString>, String> {
            fs_safety::directory_entries_beneath(directory, Path::new(""), MAX_STORED * 2)
                .map_err(storage_error)
        }

        /// Moves a whole, synced partial file into its own folder, named as
        /// it was sent, and answers its path.
        pub(super) fn keep(
            &self,
            temporary: &OsStr,
            upload: uuid::Uuid,
            name: &str,
        ) -> Result<PathBuf, String> {
            let folder = upload.simple().to_string();
            let folder_name = OsStr::new(&folder);
            let file_name = OsStr::new(name);
            let directory =
                fs_safety::create_directories_beneath(&self.partial, Path::new(&folder), 0o700)
                    .map_err(storage_error)?;
            if let Err(error) =
                fs_safety::rename_new_between(&self.partial, temporary, &directory, file_name)
            {
                let _ = fs_safety::remove_directory_within(&self.partial, folder_name);
                return Err(storage_error(error));
            }
            let cleanup_staged = || {
                let _ = fs_safety::unlink_within(&directory, file_name);
                let _ = fs_safety::remove_directory_within(&self.partial, folder_name);
            };
            if let Err(error) = fs_safety::sync_directory(&directory) {
                cleanup_staged();
                return Err(storage_error(error));
            }
            if let Err(error) =
                fs_safety::rename_new_between(&self.partial, folder_name, &self.root, folder_name)
            {
                cleanup_staged();
                return Err(storage_error(error));
            }
            fs_safety::sync_directory(&self.root).map_err(storage_error)?;
            fs_safety::sync_directory(&self.partial).map_err(storage_error)?;
            Ok(self.root.path().join(folder).join(name))
        }
    }

    fn storage_error(error: impl std::fmt::Display) -> String {
        format!("The device couldn't store the file it was sent: {error}")
    }

    struct Upload {
        rule: Rule,
        name: String,
        total: u64,
        sha256: String,
        hasher: sha2::Sha256,
        file: File,
        /// The partial file's name in the store's partial folder, removed
        /// with the upload unless it was kept.
        temporary: Option<OsString>,
        store: std::sync::Arc<Store>,
        written: u64,
        touched: Instant,
    }

    impl Drop for Upload {
        fn drop(&mut self) {
            if let Some(temporary) = self.temporary.take() {
                let _ = fs_safety::unlink_within(&self.store.partial, &temporary);
            }
        }
    }

    /// A transfer is its connection's: another connection can't continue it,
    /// and it ends with that connection.
    type Key = (u64, uuid::Uuid);

    #[derive(Default)]
    pub(super) struct Uploads {
        held: HashMap<Key, Upload>,
        /// Uploads a part is being written to outside the lock, and the
        /// bytes each has yet to write, which admission reserves on disk.
        busy: HashMap<Key, u64>,
    }

    static UPLOADS: Mutex<Option<Uploads>> = Mutex::new(None);
    static STORE: Mutex<Option<std::sync::Arc<Store>>> = Mutex::new(None);

    #[cfg(test)]
    thread_local! {
        pub(super) static TEST_STORE: std::cell::RefCell<Option<PathBuf>> =
            const { std::cell::RefCell::new(None) };
        /// The room a test's disk has, in place of what it really has.
        pub(super) static TEST_ROOM: std::cell::Cell<Option<u64>> =
            const { std::cell::Cell::new(None) };
    }

    fn store() -> Result<std::sync::Arc<Store>, String> {
        #[cfg(test)]
        if let Some(path) = TEST_STORE.with(|path| path.borrow().clone()) {
            return Store::at(&path).map(std::sync::Arc::new);
        }
        let mut store = STORE.lock().unwrap_or_else(PoisonError::into_inner);
        // Someone may have removed the folder to make room; open it afresh
        // rather than failing every later upload until the daemon restarts.
        if let Some(held) = store.as_ref()
            && held
                .partial
                .metadata()
                .is_ok_and(|metadata| metadata.nlink() > 0)
            && held
                .root
                .metadata()
                .is_ok_and(|metadata| metadata.nlink() > 0)
        {
            return Ok(held.clone());
        }
        let opened = std::sync::Arc::new(Store::open()?);
        *store = Some(opened.clone());
        Ok(opened)
    }

    fn malformed(part: &TerminalFilePart) -> bool {
        let end = part.offset.checked_add(part.bytes.len() as u64);
        part.bytes.is_empty()
            || part.bytes.len() > PART_BYTES
            || end.is_none_or(|end| end > part.total)
            || part.name.len() > super::MAX_NAME_BYTES
            || part.sha256.len() != 64
            || !part
                .sha256
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    }

    /// Takes one part sent on `connection`, and keeps the file once it is
    /// whole.
    pub fn receive(
        connection: u64,
        part: FilePart,
    ) -> Result<crate::device_service::Reply, String> {
        let FilePart {
            upload,
            provider,
            name,
            total,
            sha256,
            offset,
            bytes,
        } = part;
        let StagedFile { received, path } = receive_with_rule(
            connection,
            Rule::Chat(provider),
            TerminalFilePart {
                upload,
                name,
                total,
                sha256,
                offset,
                bytes,
            },
        )?;
        Ok(crate::device_service::Reply::FileStaging {
            received,
            attachment: path.map(crate::chat::Attachment::file),
        })
    }

    pub fn receive_terminal(connection: u64, part: TerminalFilePart) -> Result<StagedFile, String> {
        receive_with_rule(connection, Rule::Terminal, part)
    }

    fn receive_with_rule(
        connection: u64,
        rule: Rule,
        part: TerminalFilePart,
    ) -> Result<StagedFile, String> {
        let key = (connection, part.upload);
        let retry = rule.retry();
        if part.total == 0 {
            discard(key);
            return Err(format!(
                "{} is empty. {}",
                super::stored_name(&part.name),
                rule.retry()
            ));
        }
        if malformed(&part) {
            discard(key);
            return Err(format!(
                "The device couldn't read the file it was sent. {retry}"
            ));
        }
        let mut upload = if part.offset == 0 {
            discard(key);
            begin(key, rule, &part)?
        } else {
            take(key).ok_or_else(|| format!("{INTERRUPTED} {retry}"))?
        };
        if upload.rule != rule
            || upload.name != part.name
            || upload.total != part.total
            || upload.sha256 != part.sha256
            || upload.written != part.offset
        {
            release(key);
            return Err(format!("{INTERRUPTED} {retry}"));
        }
        // Written outside the lock, so other uploads go on meanwhile.
        let written = upload.file.write_all(&part.bytes).map_err(storage_error);
        if let Err(error) = written {
            release(key);
            return Err(error);
        }
        upload.hasher.update(&part.bytes);
        upload.written += part.bytes.len() as u64;
        upload.touched = Instant::now();
        if upload.written < upload.total {
            let received = upload.written;
            restore(key, upload);
            if received == part.bytes.len() as u64 {
                // Later parts only move an existing deadline forward.
                crate::daemon::wake();
            }
            return Ok(StagedFile {
                received,
                path: None,
            });
        }
        // The whole file stays reserved until it is in the store.
        let kept = finish(upload);
        release(key);
        kept.map(|path| StagedFile {
            received: part.total,
            path: Some(path),
        })
    }

    /// Starts an upload: checks the store has room for the whole file, and
    /// opens its partial file.
    fn begin(key: Key, rule: Rule, part: &TerminalFilePart) -> Result<Upload, String> {
        let store = store()?;
        // Walking the store happens before taking the lock, so other uploads'
        // parts don't wait on it. An upload keeps its reservation until its
        // file is in the store, so one finishing meanwhile is still counted.
        let files = store.sweep(SystemTime::now())?;
        let room = room(&store.root)?;
        let mut uploads = UPLOADS.lock().unwrap_or_else(PoisonError::into_inner);
        let uploads = uploads.get_or_insert_with(Uploads::default);
        if uploads.held.len() + uploads.busy.len() >= MAX_UPLOADS {
            return Err(format!(
                "The device is already receiving other files. Wait for them to finish. {}",
                rule.retry()
            ));
        }
        // What the uploads under way have still to write is spoken for.
        let reserved = uploads
            .held
            .values()
            .map(|upload| upload.total - upload.written)
            .chain(uploads.busy.values().copied())
            .fold(0, u64::saturating_add);
        if files + uploads.held.len() + uploads.busy.len() >= MAX_STORED {
            return Err(full(store.root.path(), rule));
        }
        let room = room.saturating_sub(reserved);
        if part.total > room {
            return Err(no_room(
                &super::stored_name(&part.name),
                part.total,
                room,
                rule,
            ));
        }
        let (file, temporary) =
            fs_safety::create_temporary_in(&store.partial, 0o600).map_err(storage_error)?;
        uploads.busy.insert(key, part.total);
        Ok(Upload {
            rule,
            name: part.name.clone(),
            total: part.total,
            sha256: part.sha256.clone(),
            hasher: sha2::Sha256::new(),
            file,
            temporary: Some(temporary),
            store,
            written: 0,
            touched: Instant::now(),
        })
    }

    /// Ends whatever this transfer held, removing its partial file.
    fn discard(key: Key) {
        let mut uploads = UPLOADS.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(uploads) = uploads.as_mut() {
            uploads.busy.remove(&key);
            drop(uploads.held.remove(&key));
        }
    }

    /// Takes an upload out of the lock while a part is written to it.
    fn take(key: Key) -> Option<Upload> {
        let mut uploads = UPLOADS.lock().unwrap_or_else(PoisonError::into_inner);
        let uploads = uploads.as_mut()?;
        let upload = uploads.held.remove(&key)?;
        uploads.busy.insert(key, upload.total - upload.written);
        Some(upload)
    }

    fn restore(key: Key, upload: Upload) {
        let mut uploads = UPLOADS.lock().unwrap_or_else(PoisonError::into_inner);
        let uploads = uploads.get_or_insert_with(Uploads::default);
        uploads.busy.remove(&key);
        uploads.held.insert(key, upload);
    }

    fn release(key: Key) {
        if let Some(uploads) = UPLOADS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            uploads.busy.remove(&key);
        }
    }

    /// Keeps a whole file whose bytes match the digest it was sent with.
    fn finish(mut upload: Upload) -> Result<PathBuf, String> {
        let digest = hex(&std::mem::take(&mut upload.hasher).finalize());
        if digest != upload.sha256 {
            return Err(format!(
                "The file changed on its way to the device. {}",
                upload.rule.retry()
            ));
        }
        upload.file.sync_all().map_err(storage_error)?;
        let temporary = upload.temporary.clone().ok_or(INTERRUPTED)?;
        let path = upload.store.keep(
            &temporary,
            uuid::Uuid::new_v4(),
            &super::stored_name(&upload.name),
        )?;
        upload.temporary = None;
        Ok(path)
    }

    /// Releases abandoned uploads and returns the next deadline, if any.
    pub fn expire_idle(now: Instant) -> Option<Instant> {
        let mut uploads = UPLOADS.lock().unwrap_or_else(PoisonError::into_inner);
        let uploads = uploads.as_mut()?;
        uploads
            .held
            .retain(|_, upload| now.saturating_duration_since(upload.touched) < IDLE);
        uploads
            .held
            .values()
            .map(|upload| upload.touched + IDLE)
            .min()
    }

    /// Drops what an ended connection was sending.
    pub fn forget_connection(connection: u64) {
        if let Some(uploads) = UPLOADS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            uploads.held.retain(|(owner, _), _| *owner != connection);
        }
    }
}

/// Why a file did not reach the device, in words for the person sending it.
#[cfg(any(feature = "ui", all(test, feature = "host")))]
pub use super::image_upload::SendError;

/// Sends the file at `path` on this computer to the selected device in parts,
/// and answers the attachment the device kept. `sent` hears how many bytes
/// the device holds after each part, and stops the transfer by returning an
/// error, as `active` does between reads.
#[cfg(feature = "ui")]
pub fn send(
    path: &std::path::Path,
    provider: crate::agent::Provider,
    mut sent: impl FnMut(u64) -> Result<(), String>,
    active: &dyn Fn() -> Result<(), String>,
    cancellation: &Cancellation,
) -> Result<crate::chat::Attachment, SendError> {
    send_file(
        path,
        Rule::Chat(provider),
        |received, _| sent(received),
        active,
        cancellation,
    )
    .map(crate::chat::Attachment::file)
}

/// Cancellation shared by one transfer and its UI owner: a terminal's, or a
/// chat attachment's. Each file uses its own connection, which cancelling
/// hangs up, so a device still being reached is given up at once, a part the
/// device is slow to take ends at once, and the device releases its partial.
#[cfg(feature = "ui")]
#[derive(Debug, Default)]
pub struct Cancellation(pub(super) crate::process::CancellationToken);

#[cfg(feature = "ui")]
impl Cancellation {
    pub fn cancel(&self) {
        self.0.cancel();
    }

    pub fn check(&self) -> Result<(), String> {
        if self.0.is_cancelled() {
            Err("The terminal closed or restarted.".into())
        } else {
            Ok(())
        }
    }
}

/// Sends a file for a terminal, reporting accepted bytes and the full size.
#[cfg(feature = "ui")]
pub fn send_terminal(
    path: &std::path::Path,
    mut sent: impl FnMut(u64, u64),
    cancellation: &Cancellation,
) -> Result<std::path::PathBuf, SendError> {
    send_file(
        path,
        Rule::Terminal,
        |received, total| {
            sent(received, total);
            Ok(())
        },
        &|| cancellation.check(),
        cancellation,
    )
}

/// Sends what a copy of a device file holds, for the device to save over that
/// file, and answers where its store keeps it. The device takes it as it does
/// a file for a terminal.
#[cfg(feature = "ui")]
pub(super) fn send_saved(
    path: &std::path::Path,
    sha256: &str,
    mut sent: impl FnMut(u64, u64),
) -> Result<std::path::PathBuf, String> {
    send_source(
        || {
            let source = Source::snapshot(path, Rule::Terminal, &|| Ok(()))?;
            if source.sha256 == sha256 {
                Ok(source)
            } else {
                Err(SendError::Refused(
                    "this computer's copy changed before it was sent".into(),
                ))
            }
        },
        Rule::Terminal,
        |received, total| {
            sent(received, total);
            Ok(())
        },
        &|| Ok(()),
        &Cancellation::default(),
    )
    .map_err(|error| {
        let (SendError::Refused(message) | SendError::Failed(message)) = error;
        // The person saved a file rather than pasting one, and the notice
        // offers to try again.
        message
            .strip_suffix(Rule::Terminal.retry())
            .map_or(message.clone(), |message| message.trim_end().to_owned())
    })
}

#[cfg(feature = "ui")]
fn send_file(
    path: &std::path::Path,
    rule: Rule,
    sent: impl FnMut(u64, u64) -> Result<(), String>,
    active: &dyn Fn() -> Result<(), String>,
    cancellation: &Cancellation,
) -> Result<std::path::PathBuf, SendError> {
    send_source(
        || Source::open(path, rule, active),
        rule,
        sent,
        active,
        cancellation,
    )
}

#[cfg(feature = "ui")]
fn send_source(
    open: impl FnOnce() -> Result<Source, SendError>,
    rule: Rule,
    mut sent: impl FnMut(u64, u64) -> Result<(), String>,
    active: &dyn Fn() -> Result<(), String>,
    cancellation: &Cancellation,
) -> Result<std::path::PathBuf, SendError> {
    use crate::terminal_ipc::named::Operation as _;
    let device = crate::device::selected().map_or("the device", |device| device.name.as_str());
    active().map_err(SendError::Refused)?;
    if cancellation.0.is_cancelled() {
        return Err(SendError::Refused("The transfer was cancelled.".into()));
    }
    let mut source = open()?;
    active().map_err(SendError::Refused)?;
    let (mut client, _connection) =
        super::image_upload::connect_for_transfer(device, cancellation, |failure, device| {
            failure_message(failure, device, rule)
        })?;
    let legacy = match rule {
        Rule::Chat(provider) => Some(provider),
        Rule::Terminal if !client.supports(TerminalFilePart::CAPABILITY) => {
            Some(crate::agent::Provider::Codex)
        }
        Rule::Terminal => None,
    };
    let total = source.total;
    send_with(
        &mut source,
        rule,
        device,
        |received| sent(received, total),
        active,
        |part| {
            if cancellation.0.is_cancelled() {
                return Err(SendError::Refused("The transfer was cancelled.".into()));
            }
            let until = std::time::Instant::now() + patience(&part);
            let result = match legacy {
                Some(provider) => client
                    .device_operation_until(
                        crate::device_service::Operation::StageFilePart(part.legacy(provider)),
                        until,
                    )
                    .map_err(|error| part_failure(error, device, rule))
                    .and_then(|reply| legacy_reply(reply, device, rule)),
                None => client
                    .request_named_until(part, until)
                    .map_err(|error| part_failure(error, device, rule))
                    .and_then(|reply| reply.ok_or_else(|| unexpected_reply(device, rule))),
            };
            result.map_err(|error| {
                if cancellation.0.is_cancelled() {
                    SendError::Refused("The transfer was cancelled.".into())
                } else {
                    error
                }
            })
        },
    )
}

/// How long the device may take over `part`. The last one is answered once
/// the whole file is on its disk, which takes longer than a stalled link.
#[cfg(any(feature = "ui", all(test, feature = "host")))]
fn patience(part: &TerminalFilePart) -> std::time::Duration {
    super::image_upload::TRANSFER_STALL + last_part_extra(part.offset, part.total)
}

/// How much longer than any other part the one after `received` bytes of
/// `total` may take: nothing, unless it is the last.
#[cfg(any(feature = "ui", all(test, feature = "host")))]
pub fn last_part_extra(received: u64, total: u64) -> std::time::Duration {
    let left = total.saturating_sub(received);
    if (1..=super::image_upload::TRANSFER_PART_BYTES as u64).contains(&left) {
        crate::control::DEVICE_OPERATION_DEADLINE
            .saturating_sub(super::image_upload::TRANSFER_STALL)
    } else {
        std::time::Duration::ZERO
    }
}

#[cfg(feature = "ui")]
fn part_failure(error: crate::control::ControlError, device: &str, rule: Rule) -> SendError {
    super::image_upload::part_failure(error, device, "file", |failure, device| {
        failure_message(failure, device, rule)
    })
}

#[cfg(any(feature = "ui", all(test, feature = "host")))]
fn legacy_reply(
    reply: crate::device_service::Reply,
    device: &str,
    rule: Rule,
) -> Result<StagedFile, SendError> {
    match reply {
        crate::device_service::Reply::FileStaging {
            received,
            attachment,
        } if attachment
            .as_ref()
            .is_none_or(|file| file.reference.is_none()) =>
        {
            Ok(StagedFile {
                received,
                path: attachment.map(|file| file.path),
            })
        }
        _ => Err(unexpected_reply(device, rule)),
    }
}

#[cfg(any(feature = "ui", all(test, feature = "host")))]
fn unexpected_reply(device: &str, rule: Rule) -> SendError {
    SendError::Failed(format!(
        "{device} gave an unexpected reply to the file transfer. {}",
        rule.retry()
    ))
}

/// A file on this computer, opened once and read twice: for its digest, then
/// for its parts. A file changed in between fails the device's digest check.
#[cfg(any(feature = "ui", all(test, feature = "host")))]
struct Source {
    file: std::fs::File,
    name: String,
    total: u64,
    sha256: String,
}

#[cfg(any(feature = "ui", all(test, feature = "host")))]
impl Source {
    fn open(
        path: &std::path::Path,
        rule: Rule,
        active: &dyn Fn() -> Result<(), String>,
    ) -> Result<Self, SendError> {
        Self::of(path, rule, active, false)
    }

    /// What `path` holds now, kept apart from what is written to it while it
    /// is sent, where this computer has room for that.
    #[cfg(feature = "ui")]
    fn snapshot(
        path: &std::path::Path,
        rule: Rule,
        active: &dyn Fn() -> Result<(), String>,
    ) -> Result<Self, SendError> {
        Self::of(path, rule, active, true)
    }

    fn of(
        path: &std::path::Path,
        rule: Rule,
        active: &dyn Fn() -> Result<(), String>,
        apart: bool,
    ) -> Result<Self, SendError> {
        use crate::digest::hex;
        use sha2::Digest;
        use std::{io::Read, os::unix::fs::OpenOptionsExt};
        let name = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy()
            .into_owned();
        let cannot = |error: std::io::Error| {
            SendError::Failed(format!("Cannot read {}: {error}", path.display()))
        };
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
            .map_err(cannot)?;
        let metadata = file.metadata().map_err(cannot)?;
        if !metadata.is_file() {
            return Err(SendError::Refused(format!(
                "{name} isn't a regular file, so it can't be sent to another computer."
            )));
        }
        let total = metadata.len();
        if total == 0 {
            return Err(SendError::Refused(format!("{name} is empty.")));
        }
        if apart {
            // Beside it, where a filesystem that can shares its blocks.
            let taken = path
                .parent()
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))
                .and_then(tempfile::tempfile_in)
                .and_then(|mut taken| std::io::copy(&mut file, &mut taken).map(|_| taken));
            match taken {
                Ok(taken) => file = taken,
                Err(error) => {
                    tracing::debug!(%error, "a file is sent as it changes, not from a snapshot");
                }
            }
            std::io::Seek::rewind(&mut file).map_err(cannot)?;
        }
        let mut hasher = sha2::Sha256::new();
        let mut buffer = vec![0; PART_BYTES];
        let mut read = 0u64;
        loop {
            active().map_err(SendError::Refused)?;
            let count = file.read(&mut buffer).map_err(cannot)?;
            if count == 0 {
                break;
            }
            read += count as u64;
            if read > total {
                break;
            }
            hasher.update(&buffer[..count]);
        }
        if read != total {
            return Err(SendError::Refused(format!(
                "{name} changed while it was read. {}",
                rule.retry()
            )));
        }
        std::io::Seek::rewind(&mut file).map_err(cannot)?;
        Ok(Self {
            file,
            name,
            total,
            sha256: hex(&hasher.finalize()),
        })
    }
}

#[cfg(any(feature = "ui", all(test, feature = "host")))]
fn send_with(
    source: &mut Source,
    rule: Rule,
    device: &str,
    mut sent: impl FnMut(u64) -> Result<(), String>,
    active: &dyn Fn() -> Result<(), String>,
    mut request: impl FnMut(TerminalFilePart) -> Result<StagedFile, SendError>,
) -> Result<std::path::PathBuf, SendError> {
    use std::io::Read;
    let name = super::image_upload::within(&source.name, MAX_NAME_BYTES).to_owned();
    let upload = uuid::Uuid::new_v4();
    let retry = rule.retry();
    let mut offset = 0u64;
    let mut buffer = vec![0; super::image_upload::TRANSFER_PART_BYTES];
    while offset < source.total {
        active().map_err(SendError::Refused)?;
        let want =
            (source.total - offset).min(super::image_upload::TRANSFER_PART_BYTES as u64) as usize;
        source.file.read_exact(&mut buffer[..want]).map_err(|_| {
            SendError::Refused(format!(
                "{} changed while it was sent. {retry}",
                source.name
            ))
        })?;
        active().map_err(SendError::Refused)?;
        let reply = request(TerminalFilePart {
            upload,
            name: name.clone(),
            total: source.total,
            sha256: source.sha256.clone(),
            offset,
            bytes: buffer[..want].to_vec(),
        })?;
        offset += want as u64;
        if reply.received != offset || reply.path.is_some() != (offset == source.total) {
            return Err(unexpected_reply(device, rule));
        }
        active().map_err(SendError::Refused)?;
        sent(reply.received).map_err(SendError::Refused)?;
        if let Some(path) = reply.path {
            return Ok(path);
        }
    }
    Err(unexpected_reply(device, rule))
}

#[cfg(feature = "ui")]
fn failure_message(failure: crate::device_service::Failure, device: &str, rule: Rule) -> SendError {
    use crate::device_service::Failure;
    let retry = rule.retry();
    match failure {
        Failure::Refused(message) => {
            // Old devices answer with the composer wording.
            let message = if rule == Rule::Terminal {
                message
                    .strip_suffix("Attach the file again.")
                    .or_else(|| message.strip_suffix("then attach this one again."))
                    .map_or(message.clone(), |prefix| {
                        format!(
                            "{}{} {retry}",
                            prefix.trim_end().trim_end_matches(','),
                            if prefix.trim_end().ends_with('.') {
                                ""
                            } else {
                                "."
                            }
                        )
                    })
            } else {
                message
            };
            SendError::Refused(message)
        }
        Failure::Incompatible(actual) if actual < crate::terminal::ipc::PROTOCOL_VERSION => {
            SendError::Refused(format!(
                "{device} runs an older version of cagents that can't receive files from this window. Update it from the device banner or run `cagents device update {device}`. {retry}"
            ))
        }
        Failure::Incompatible(_) => SendError::Refused(format!(
            "{device} runs a newer version of cagents than this computer. Update cagents here. {retry}"
        )),
        Failure::Failed(error) => {
            SendError::Failed(format!("Couldn't send the file to {device}: {error}"))
        }
    }
}

#[cfg(all(test, feature = "host"))]
mod tests {
    use super::{receive::*, *};
    use crate::digest::sha256_hex;
    use crate::{agent::Provider, device_service::Reply};

    fn digest(bytes: &[u8]) -> String {
        sha256_hex(bytes)
    }

    fn parts(bytes: &[u8], name: &str, provider: Provider) -> Vec<FilePart> {
        let upload = uuid::Uuid::new_v4();
        let mut offset = 0;
        bytes
            .chunks(PART_BYTES)
            .map(|chunk| {
                let part = FilePart {
                    upload,
                    provider,
                    name: name.into(),
                    total: bytes.len() as u64,
                    sha256: digest(bytes),
                    offset,
                    bytes: chunk.to_vec(),
                };
                offset += chunk.len() as u64;
                part
            })
            .collect()
    }

    fn with_store<T>(test: impl FnOnce(&std::path::Path) -> T) -> T {
        let directory = tempfile::tempdir().unwrap();
        let store = directory.path().join("uploads");
        TEST_STORE.with(|path| *path.borrow_mut() = Some(store.clone()));
        let result = test(&store);
        TEST_STORE.with(|path| *path.borrow_mut() = None);
        result
    }

    fn partials(store: &std::path::Path) -> usize {
        std::fs::read_dir(store.join(".partial")).unwrap().count()
    }

    #[test]
    fn only_the_last_part_waits_for_the_devices_disk() {
        use super::super::image_upload::{TRANSFER_PART_BYTES, TRANSFER_STALL};
        let whole = TRANSFER_PART_BYTES as u64;
        let part = |offset| {
            super::patience(&TerminalFilePart {
                upload: uuid::Uuid::nil(),
                name: "handbook.pdf".into(),
                total: whole + 4,
                sha256: String::new(),
                offset,
                bytes: Vec::new(),
            })
        };
        assert_eq!(part(0), TRANSFER_STALL);
        assert_eq!(part(whole), crate::control::DEVICE_OPERATION_DEADLINE);
        assert!(super::last_part_extra(whole + 4, whole + 4).is_zero());
    }

    #[test]
    fn a_file_arrives_whole_across_parts_in_a_folder_of_its_own() {
        with_store(|store| {
            let bytes: Vec<u8> = (0..PART_BYTES * 2 + 17).map(|n| (n % 251) as u8).collect();
            let connection = 9_001;
            let mut answers = Vec::new();
            for part in parts(&bytes, "logs/build output.txt", Provider::Omp) {
                answers.push(receive(connection, part).unwrap());
            }
            let Some(Reply::FileStaging {
                received,
                attachment: Some(attachment),
            }) = answers.pop()
            else {
                panic!("the last part keeps the file");
            };
            assert_eq!(received, bytes.len() as u64);
            assert_eq!(
                answers,
                [1, 2].map(|n| Reply::FileStaging {
                    received: (PART_BYTES * n) as u64,
                    attachment: None,
                })
            );
            assert!(attachment.reference.is_none());
            assert!(attachment.path.starts_with(store));
            assert_eq!(attachment.path.file_name().unwrap(), "build output.txt");
            assert_eq!(std::fs::read(&attachment.path).unwrap(), bytes);
            assert_eq!(partials(store), 0);
        });
    }

    #[test]
    fn a_digest_mismatch_or_a_lost_part_keeps_nothing() {
        with_store(|store| {
            let bytes = vec![3u8; PART_BYTES + 5];
            let mut sent = parts(&bytes, "a.bin", Provider::Omp);
            for part in &mut sent {
                part.sha256 = digest(b"other");
            }
            receive(9_002, sent[0].clone()).unwrap();
            let error = receive(9_002, sent[1].clone()).unwrap_err();
            assert!(error.contains("changed on its way"), "{error}");
            let sent = parts(&bytes, "a.bin", Provider::Omp);
            let error = receive(9_002, sent[1].clone()).unwrap_err();
            assert!(error.contains("interrupted"), "{error}");
            assert_eq!(partials(store), 0);
            assert_eq!(
                std::fs::read_dir(store).unwrap().count(),
                1,
                "only the partial folder"
            );
        });
    }

    #[test]
    fn an_ended_connection_removes_its_partial_file() {
        with_store(|store| {
            let bytes = vec![1u8; PART_BYTES + 1];
            receive(9_003, parts(&bytes, "a.bin", Provider::Omp).remove(0)).unwrap();
            assert_eq!(partials(store), 1);
            forget_connection(9_003);
            assert_eq!(partials(store), 0);
        });
    }

    /// A file of any size is taken while the device's disk has room for
    /// it beside what it keeps free; one past that is refused before any
    /// byte of it is kept, and says how much room there is.
    #[test]
    fn a_file_of_any_size_is_taken_while_the_disk_has_room() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let begin = |connection, name: &str, total| {
            let mut part = parts(b"x", name, Provider::Claude).remove(0);
            part.total = total;
            receive(connection, part)
        };
        with_store(|store| {
            TEST_ROOM.with(|room| room.set(Some(4 * GIB)));
            // Far past what a device window once sent at most.
            assert!(begin(9_005, "big.xlsx", 3 * GIB).is_ok());
            // What that upload has yet to write is spoken for.
            let error = begin(9_004, "big.pdf", 2 * GIB).unwrap_err();
            assert!(error.contains("doesn't have room for big.pdf"), "{error}");
            assert!(error.contains(" free)"), "{error}");
            forget_connection(9_005);
            assert!(begin(9_004, "big.pdf", 2 * GIB).is_ok());
            forget_connection(9_004);
            TEST_ROOM.with(|room| room.set(None));
            assert!(!store.join(".partial").exists() || partials(store) == 0);
        });
        assert_eq!(free_reserve(10 * GIB), 512 * 1024 * 1024);
        assert_eq!(free_reserve(1 << 40), GIB);
    }

    fn age(path: &std::path::Path, by: std::time::Duration) {
        std::fs::File::open(path)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - by)
            .unwrap();
    }

    fn keep_one(connection: u64, name: &str) -> std::path::PathBuf {
        let mut answer = None;
        for part in parts(b"kept", name, Provider::Omp) {
            answer = Some(receive(connection, part).unwrap());
        }
        let Some(Reply::FileStaging {
            attachment: Some(attachment),
            ..
        }) = answer
        else {
            panic!("a one-part file is kept at once");
        };
        attachment.path
    }

    #[test]
    fn a_new_upload_clears_expired_files_and_abandoned_partials() {
        with_store(|store| {
            let old = keep_one(9_005, "old.txt");
            let folder = old.parent().unwrap().to_owned();
            age(&folder, RETENTION + std::time::Duration::from_secs(60));
            let fresh = keep_one(9_005, "fresh.txt");
            let abandoned = store.join(".partial").join("abandoned");
            std::fs::write(&abandoned, b"half").unwrap();
            age(&abandoned, IDLE * 2 + std::time::Duration::from_secs(60));

            keep_one(9_005, "next.txt");
            assert!(!folder.exists(), "a folder past retention goes");
            assert!(fresh.exists(), "a recent one stays");
            assert!(!abandoned.exists(), "an abandoned partial file goes");
        });
    }

    #[test]
    fn a_full_store_refuses_a_file_and_says_where_it_is() {
        with_store(|store| {
            keep_one(9_006, "first.txt");
            for _ in 1..MAX_STORED {
                std::fs::create_dir(store.join(uuid::Uuid::new_v4().simple().to_string())).unwrap();
            }
            let error = receive(
                9_006,
                parts(b"one more", "more.txt", Provider::Omp).remove(0),
            )
            .unwrap_err();
            assert!(error.contains("is full"), "{error}");
            assert!(error.contains(&store.display().to_string()), "{error}");
            assert_eq!(partials(store), 0);
        });
    }

    #[test]
    fn terminal_uploads_take_any_size_the_disk_has_room_for() {
        with_store(|store| {
            let connection = 9_008;
            let part = TerminalFilePart {
                upload: uuid::Uuid::new_v4(),
                name: "trace.log".into(),
                total: 2,
                sha256: digest(b"incomplete"),
                offset: 0,
                bytes: vec![b'x'],
            };
            assert_eq!(
                receive_terminal(connection, part.clone()).unwrap(),
                StagedFile {
                    received: 1,
                    path: None,
                }
            );
            assert_eq!(partials(store), 1);
            let oversized = TerminalFilePart {
                total: u64::MAX / 2,
                ..part
            };
            let error = receive_terminal(connection, oversized).unwrap_err();
            assert!(error.contains("doesn't have room for trace.log"), "{error}");
            assert!(error.ends_with("Paste or drop the file again."), "{error}");
            assert_eq!(partials(store), 0);
        });
    }

    #[test]
    fn cancelling_after_one_part_never_sends_the_next_part() {
        use std::cell::Cell;

        with_store(|store| {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("trace.log");
            std::fs::write(
                &path,
                vec![0; crate::device_service::image_upload::TRANSFER_PART_BYTES + 1],
            )
            .unwrap();
            let cancelled = Cell::new(false);
            let active = || {
                if cancelled.get() {
                    Err("terminal ended".into())
                } else {
                    Ok(())
                }
            };
            let mut source = Source::open(&path, Rule::Terminal, &active).unwrap();
            let connection = 9_009;
            let result = send_with(
                &mut source,
                Rule::Terminal,
                "build-server",
                |received| {
                    assert_eq!(
                        received,
                        crate::device_service::image_upload::TRANSFER_PART_BYTES as u64
                    );
                    cancelled.set(true);
                    Ok(())
                },
                &active,
                |part| {
                    assert_eq!(part.offset, 0);
                    receive_terminal(connection, part).map_err(SendError::Refused)
                },
            );
            assert!(
                matches!(result, Err(SendError::Refused(message)) if message == "terminal ended")
            );
            assert_eq!(partials(store), 1);
            forget_connection(connection);
            assert_eq!(partials(store), 0);
        });
    }

    #[test]
    fn a_file_no_message_took_is_removed_with_its_folder_and_nothing_else() {
        with_store(|store| {
            let mut kept = Vec::new();
            for name in ["build.log", "notes.pdf"] {
                let part = parts(b"fixture", name, Provider::Codex).remove(0);
                let Reply::FileStaging {
                    attachment: Some(attachment),
                    ..
                } = receive(9_011, part).unwrap()
                else {
                    panic!("a whole file is attached");
                };
                kept.push(attachment.path);
            }
            // A folder that only looks like the store's, and one of the store
            // that isn't a file's own.
            let elsewhere = store.with_file_name("elsewhere");
            let alike = elsewhere.join(uuid::Uuid::new_v4().simple().to_string());
            std::fs::create_dir_all(&alike).unwrap();
            for path in [alike.join("build.log"), store.join(".partial/build.log")] {
                std::fs::write(&path, b"fixture").unwrap();
                assert!(remove(store, &path).is_err());
                assert!(path.exists());
            }

            remove(store, &kept[0]).unwrap();
            assert!(!kept[0].parent().unwrap().exists());
            assert!(kept[1].exists());
        });
    }

    #[test]
    fn stored_names_are_one_usable_component() {
        assert_eq!(stored_name("../../etc/passwd"), "passwd");
        assert_eq!(stored_name("notes.md"), "notes.md");
        assert_eq!(stored_name(".."), "attachment");
        assert_eq!(stored_name("a/"), "attachment");
        assert_eq!(stored_name("bad\nname"), "attachment");
    }

    #[test]
    fn sending_reads_a_local_file_in_parts_and_takes_the_devices_attachment() {
        with_store(|_| {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("report.csv");
            let part = crate::device_service::image_upload::TRANSFER_PART_BYTES;
            let bytes: Vec<u8> = (0..part * 2 + 99).map(|n| (n % 13) as u8).collect();
            std::fs::write(&path, &bytes).unwrap();
            let active = || Ok(());
            let rule = Rule::Chat(Provider::Omp);
            let mut source = Source::open(&path, rule, &active).unwrap();
            let mut progress = Vec::new();
            let attachment = send_with(
                &mut source,
                rule,
                "build-server",
                |received| {
                    progress.push(received);
                    Ok(())
                },
                &active,
                |part| {
                    let reply =
                        receive(9_007, part.legacy(Provider::Omp)).map_err(SendError::Refused)?;
                    legacy_reply(reply, "build-server", rule)
                },
            )
            .unwrap();
            assert_eq!(progress, [part as u64, part as u64 * 2, bytes.len() as u64]);
            assert_eq!(std::fs::read(attachment).unwrap(), bytes);
        });
    }

    #[test]
    fn sweep_clears_aged_empty_folders_and_staged_partial_directories() {
        with_store(|store_path| {
            let store = Store::at(store_path).unwrap();
            let expired = IDLE * 2 + std::time::Duration::from_secs(60);

            let fresh_empty = store_path.join(uuid::Uuid::new_v4().simple().to_string());
            std::fs::create_dir(&fresh_empty).unwrap();

            let aged_empty = store_path.join(uuid::Uuid::new_v4().simple().to_string());
            std::fs::create_dir(&aged_empty).unwrap();
            age(&aged_empty, expired);

            let aged_kept = store_path.join(uuid::Uuid::new_v4().simple().to_string());
            std::fs::create_dir(&aged_kept).unwrap();
            std::fs::write(aged_kept.join("kept.txt"), b"hello").unwrap();
            age(&aged_kept, expired);

            let partial = store_path.join(".partial");
            let fresh_staged = partial.join(uuid::Uuid::new_v4().simple().to_string());
            std::fs::create_dir(&fresh_staged).unwrap();
            std::fs::write(fresh_staged.join("active.bin"), b"live").unwrap();

            let aged_staged = partial.join(uuid::Uuid::new_v4().simple().to_string());
            std::fs::create_dir(&aged_staged).unwrap();
            std::fs::write(aged_staged.join("crashed.bin"), b"partial").unwrap();
            age(&aged_staged, expired);

            let aged_staged_empty = partial.join(uuid::Uuid::new_v4().simple().to_string());
            std::fs::create_dir(&aged_staged_empty).unwrap();
            age(&aged_staged_empty, expired);

            let count = store.sweep(std::time::SystemTime::now()).unwrap();
            assert_eq!(count, 2);
            assert!(fresh_empty.exists(), "a fresh empty folder stays");
            assert!(!aged_empty.exists(), "an aged empty folder is swept");
            assert!(aged_kept.join("kept.txt").exists());
            assert!(fresh_staged.exists(), "a fresh staged directory stays");
            assert!(!aged_staged.exists(), "an aged staged directory is swept");
            assert!(
                !aged_staged_empty.exists(),
                "an aged empty staged directory is swept"
            );
        });
    }

    #[test]
    fn keep_stages_in_partial_and_cleans_up_on_publish_collision() {
        with_store(|store_path| {
            let store = Store::at(store_path).unwrap();
            let partial = store_path.join(".partial");

            let collision = uuid::Uuid::new_v4();
            let existing = store_path.join(collision.simple().to_string());
            std::fs::create_dir(&existing).unwrap();
            std::fs::write(existing.join("existing.txt"), b"original").unwrap();

            std::fs::write(partial.join("staged-part"), b"incoming").unwrap();
            let error = store
                .keep(std::ffi::OsStr::new("staged-part"), collision, "report.txt")
                .unwrap_err();
            assert!(!error.is_empty());
            assert_eq!(partials(store_path), 0);
            assert_eq!(
                std::fs::read(existing.join("existing.txt")).unwrap(),
                b"original"
            );
            assert!(!existing.join("report.txt").exists());

            std::fs::write(partial.join("fresh-part"), b"fresh payload").unwrap();
            let kept = store
                .keep(
                    std::ffi::OsStr::new("fresh-part"),
                    uuid::Uuid::new_v4(),
                    "report.txt",
                )
                .unwrap();
            assert_eq!(std::fs::read(&kept).unwrap(), b"fresh payload");
            assert_eq!(partials(store_path), 0);
        });
    }
}
