//! A device file opened in this computer's app that saves back to the device.
//!
//! [`super::file_download`] keeps the copy. [`prepare`] makes it writable from
//! the version of the file the device has, its [`Base`], and the window
//! watches it: each save there goes to the device, which refuses it when its
//! file no longer is that base. Text the device's editor can save goes
//! through the editor's fenced write, which every device with fenced saves
//! has; anything else is known by its digest, and goes through
//! [`super::file_replace`].
//!
//! A writable copy's folder keeps a [`Record`] of the device file and its
//! base from the moment it becomes writable, so a save made where no window
//! watches, after the window closed or before it noticed, is still known to
//! be unsent: the copy differs from its base. The window holds a lock on the
//! folder while it watches it. A running window on the same device takes
//! over a copy with an unsent edit once its lock is released.
use crate::digest::sha256_hex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use super::editor::Loaded;
use crate::fs_safety::FileRevision;
use crate::repository::editor_file::FileFingerprint;

/// What a file holds: text the device's editor saves, itself, or anything
/// else, by its lowercase SHA-256.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Content {
    #[serde(rename = "text")]
    Text(String),
    #[serde(rename = "sha256")]
    File(String),
}

impl Content {
    /// The lowercase SHA-256 of what this stands for.
    pub fn digest(&self) -> String {
        match self {
            Self::Text(text) => digest(text),
            Self::File(sha256) => sha256.clone(),
        }
    }

    /// What `bytes` hold.
    pub fn of(bytes: Vec<u8>) -> Self {
        // Taken first, since reading them as text gives them up.
        let sha256 = sha256_hex(&bytes);
        super::decode_editor_text(bytes).map_or(Self::File(sha256), Self::Text)
    }

    /// What the file at `path` holds, never holding a large one in memory.
    pub fn read(path: &Path) -> std::io::Result<Self> {
        use crate::digest::{DigestWriter, hex};
        use sha2::Digest as _;
        use std::io::Read as _;
        let mut file = std::fs::File::open(path)?;
        let mut start = Vec::new();
        (&mut file)
            .take(super::MAX_TEXT_BYTES + 1)
            .read_to_end(&mut start)?;
        if start.len() as u64 <= super::MAX_TEXT_BYTES {
            return Ok(Self::of(start));
        }
        let mut hasher = DigestWriter(sha2::Sha256::new_with_prefix(&start));
        drop(start);
        std::io::copy(&mut file, &mut hasher)?;
        Ok(Self::File(hex(&hasher.0.finalize())))
    }
}

/// The same content, however each side knows it.
impl PartialEq for Content {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Text(one), Self::Text(other)) => one == other,
            (one, other) => one.digest() == other.digest(),
        }
    }
}

impl Eq for Content {}

impl From<String> for Content {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

impl From<&str> for Content {
    fn from(text: &str) -> Self {
        Self::Text(text.into())
    }
}

/// The device file a copy derives from: what it held when the copy was taken
/// or last saved, and that file's revision, which a save must still find.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Base {
    /// Beside the revision, as `text` or `sha256`: a window from before
    /// `sha256` reads the former as ever, and leaves copies with the latter
    /// alone.
    #[serde(flatten)]
    pub content: Content,
    pub revision: FileRevision,
}

/// The device file as it is now. One from a device too old to fence a save
/// has no revision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Observed {
    pub content: Content,
    pub revision: Option<FileRevision>,
}

impl From<Loaded> for Observed {
    fn from(loaded: Loaded) -> Self {
        Self {
            content: loaded.text.into(),
            revision: loaded.revision,
        }
    }
}

/// What a writable copy's folder records of the device file it saves to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// The device's name, as the window on it knows the device.
    pub device: String,
    /// The device folder and the file's name in it, as the device's editor
    /// reads and writes them.
    pub root: PathBuf,
    pub path: PathBuf,
    pub base: Base,
    /// The [`digest`]s of contents sent from this base whose answer hasn't come:
    /// the device may hold one of them, after a window that sent it closed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub submitted: Vec<String>,
    /// The [`digest`] of the content the person set aside for the device's
    /// version: an app still holding it may save it back, which asks again
    /// rather than sending it over the version kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set_aside: Option<String>,
    /// The copy file as it was made writable, holding the base: one still
    /// this needs no reading to know it has no edit. Kept only for a copy
    /// that may be large.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unedited: Option<FileFingerprint>,
}

/// What [`Record::submitted`] keeps of a text sent to the device.
pub fn digest(text: &str) -> String {
    sha256_hex(text.as_bytes())
}

/// The record's name in its copy's folder.
const RECORD: &str = ".cagents-device-file.json";

/// Why a copy stays read-only, for the person who opened it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadOnly {
    /// Not text the device's editor saves, being binary, not UTF-8, or too
    /// large, and the device runs a cagents that saves nothing else.
    NotText,
    /// The device runs a cagents that can't fence a save.
    Outdated,
    /// The device couldn't read the file as its editor would.
    Unreadable(String),
    /// This computer couldn't make the copy writable or lock it.
    Local(String),
}

/// A copy made writable, its record, and the lock on its folder that keeps
/// other windows away while this window watches it.
#[derive(Debug)]
pub struct Editable {
    pub record: Record,
    pub hold: std::fs::File,
}

/// The device folder and name the device's editor knows the file `path` by,
/// for a path whose every component is a name. One with `.` or `..` could
/// resolve on the device to another file than the one these name.
pub fn editor_path(path: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut components = path.components();
    if components.next() != Some(Component::RootDir)
        || !components.all(|component| matches!(component, Component::Normal(_)))
    {
        return None;
    }
    Some((path.parent()?.to_owned(), PathBuf::from(path.file_name()?)))
}

/// Makes `copy` of the device file `path` on `device` writable when the
/// device can save that file. `read` says what it holds now, with its
/// revision. Text that changed since the copy was taken is what the copy
/// then holds, since nothing has opened it yet.
pub fn prepare(
    copy: &Path,
    device: &str,
    path: &Path,
    read: impl FnOnce(&Path, &Path) -> Result<Observed, ReadOnly>,
) -> Result<Editable, ReadOnly> {
    use std::os::unix::fs::PermissionsExt;
    let local = |error: std::io::Error| ReadOnly::Local(error.to_string());
    let held = Content::read(copy).map_err(local)?;
    let (root, name) = editor_path(path).ok_or_else(|| {
        ReadOnly::Unreadable("its path has `.` or `..` in it, so open it from its folder".into())
    })?;
    let observed = read(&root, &name)?;
    let revision = observed.revision.ok_or(ReadOnly::Outdated)?;
    if observed.content != held && matches!(observed.content, Content::File(_)) {
        return Err(ReadOnly::Unreadable(
            "it changed while it was opened, so open it again".into(),
        ));
    }
    let folder = copy
        .parent()
        .ok_or_else(|| ReadOnly::Local("the copy has no folder".into()))?;
    let hold = hold(folder).map_err(local)?;
    if let Content::Text(text) = &observed.content
        && observed.content != held
    {
        replace(copy, text.as_bytes()).map_err(local)?;
    }
    std::fs::set_permissions(copy, std::fs::Permissions::from_mode(0o600)).map_err(local)?;
    let unedited = match observed.content {
        Content::File(_) => fingerprint(copy),
        Content::Text(_) => None,
    };
    let record = Record {
        device: device.to_owned(),
        root,
        path: name,
        base: Base {
            content: observed.content,
            revision,
        },
        submitted: Vec::new(),
        set_aside: None,
        unedited,
    };
    // Until the refreshed copy is writable, an interrupted preparation
    // must never make the downloaded bytes look like an unsent edit.
    if let Err(error) = save_record(folder, &record) {
        let _ = std::fs::set_permissions(copy, std::fs::Permissions::from_mode(0o400));
        return Err(local(error));
    }
    Ok(Editable { record, hold })
}

/// Writes `bytes` to a new file beside `path`, whole and on disk, and names it.
fn stage(path: &Path, bytes: &[u8]) -> std::io::Result<PathBuf> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let folder = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    let staged = folder.join(format!(".cagents-{}", uuid::Uuid::new_v4().simple()));
    let written = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&staged)?;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    match written {
        Ok(()) => Ok(staged),
        Err(error) => {
            let _ = std::fs::remove_file(&staged);
            Err(error)
        }
    }
}

/// Flushes directory entries in `folder` to disk so a rename or unlink inside
/// it survives power loss.
fn sync_folder(folder: &Path) -> std::io::Result<()> {
    let target = if folder.as_os_str().is_empty() {
        Path::new(".")
    } else {
        folder
    };
    let directory = crate::fs_safety::Root::open_local(target)?;
    crate::fs_safety::sync_directory(&directory)
}

/// Writes `bytes` to `path` in one step, as an editor saving it would, so
/// nothing reading it sees half of them.
fn write_whole(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let folder = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    let staged = stage(path, bytes)?;
    if let Err(error) = std::fs::rename(&staged, path) {
        let _ = std::fs::remove_file(&staged);
        return Err(error);
    }
    sync_folder(folder)
}

/// Replaces the copy's content with `bytes`, for the app showing it to read
/// whole.
pub fn replace(copy: &Path, bytes: &[u8]) -> std::io::Result<()> {
    write_whole(copy, bytes)
}

/// Swaps the files `one` and `other` name, in one step.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn exchange(one: &Path, other: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let one = std::ffi::CString::new(one.as_os_str().as_bytes())?;
    let other = std::ffi::CString::new(other.as_os_str().as_bytes())?;
    // SAFETY: both paths are NUL-terminated and outlive the call.
    #[cfg(target_os = "linux")]
    let exchanged = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            one.as_ptr(),
            libc::AT_FDCWD,
            other.as_ptr(),
            libc::RENAME_EXCHANGE,
        )
    };
    // SAFETY: as above; RENAME_SWAP is Darwin's atomic exchange.
    #[cfg(target_os = "macos")]
    let exchanged = unsafe {
        libc::renameatx_np(
            libc::AT_FDCWD,
            one.as_ptr(),
            libc::AT_FDCWD,
            other.as_ptr(),
            libc::RENAME_SWAP,
        )
    };
    if exchanged == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn exchange(_: &Path, _: &Path) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Replaces the copy's content with `bytes` only while it holds what `holds`
/// accepts, or answers what it holds instead and leaves it be. A save the
/// app makes up to the moment the copy is replaced is never lost: the copy
/// swaps with the new content in one step, and when `holds` refuses what it
/// held, the newest save goes back in its place. A file that holds the
/// person's content is only removed once another holds it, and a failure
/// after the first swap names where it is.
pub fn replace_holding(
    copy: &Path,
    bytes: &[u8],
    holds: impl Fn(&Content) -> bool,
) -> std::io::Result<Result<(), Content>> {
    swap_holding(copy, stage(copy, bytes)?, holds)
}

const SWAP1_PREFIX: &str = ".cagents-swap1-";
const SWAP2_PREFIX: &str = ".cagents-swap2-";

enum SwapTag {
    Swap1 { new: String },
    Swap2 { new: String, displaced: String },
}

fn is_lower_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn parse_swap_tag(name: &str) -> Option<SwapTag> {
    if let Some(rest) = name.strip_prefix(SWAP1_PREFIX) {
        let (new, id) = rest.split_once('-')?;
        if is_lower_hex(new, 64) && is_lower_hex(id, 32) {
            return Some(SwapTag::Swap1 {
                new: new.to_owned(),
            });
        }
        return None;
    }
    if let Some(rest) = name.strip_prefix(SWAP2_PREFIX) {
        let (new, rest) = rest.split_once('-')?;
        let (displaced, id) = rest.split_once('-')?;
        if is_lower_hex(new, 64)
            && is_lower_hex(displaced, 64)
            && new != displaced
            && is_lower_hex(id, 32)
        {
            return Some(SwapTag::Swap2 {
                new: new.to_owned(),
                displaced: displaced.to_owned(),
            });
        }
    }
    None
}

/// [`replace_holding`] with what the file `fetched` holds, which this takes:
/// it is on the copy's file system, and nothing else names it.
pub fn replace_holding_with(
    copy: &Path,
    fetched: &Path,
    holds: impl Fn(&Content) -> bool,
) -> std::io::Result<Result<(), Content>> {
    use std::os::unix::fs::PermissionsExt as _;
    let folder = copy.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    let staged = folder.join(format!(".cagents-{}", uuid::Uuid::new_v4().simple()));
    std::fs::set_permissions(fetched, std::fs::Permissions::from_mode(0o600))?;
    std::fs::File::open(fetched)?.sync_all()?;
    std::fs::rename(fetched, &staged)?;
    swap_holding(copy, staged, holds)
}

/// Puts the file `staged`, beside `copy`, in its place as
/// [`replace_holding`] says.
fn swap_holding(
    copy: &Path,
    staged: PathBuf,
    holds: impl Fn(&Content) -> bool,
) -> std::io::Result<Result<(), Content>> {
    let Some(folder) = copy.parent() else {
        let _ = std::fs::remove_file(&staged);
        return Err(std::io::ErrorKind::InvalidInput.into());
    };
    let new = match Content::read(&staged) {
        Ok(new) => new,
        Err(error) => {
            let _ = std::fs::remove_file(&staged);
            return Err(error);
        }
    };
    let new_digest = new.digest();
    let id = uuid::Uuid::new_v4().simple().to_string();
    let swap1 = folder.join(format!("{SWAP1_PREFIX}{new_digest}-{id}"));
    if let Err(error) = std::fs::rename(&staged, &swap1) {
        let _ = std::fs::remove_file(&staged);
        return Err(error);
    }
    let discard = |path: &Path, answer| {
        let _ = std::fs::remove_file(path);
        if let Err(error) = sync_folder(folder) {
            tracing::warn!(
                folder = %folder.display(),
                %error,
                "could not sync a device file copy's folder"
            );
        }
        answer
    };
    if let Err(error) = sync_folder(folder) {
        let _ = std::fs::remove_file(&swap1);
        return Err(error);
    }
    match exchange(&swap1, copy) {
        Ok(()) => {}
        // A file system that can't swap two files: look, then replace.
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::InvalidInput | std::io::ErrorKind::Unsupported
            ) =>
        {
            let now = match Content::read(copy) {
                Ok(now) => now,
                Err(error) => return discard(&swap1, Err(error)),
            };
            if !holds(&now) {
                return discard(&swap1, Ok(Err(now)));
            }
            return match std::fs::rename(&swap1, copy) {
                Ok(()) => sync_folder(folder).map(|()| Ok(())),
                Err(error) => discard(&swap1, Err(error)),
            };
        }
        Err(error) => return discard(&swap1, Err(error)),
    }
    // From here the swap file may hold the person's content: it stays on failure.
    let kept = |path: &Path| {
        let path = path.to_owned();
        move |error: std::io::Error| {
            tracing::warn!(
                staged = %path.display(),
                %error,
                "kept a device file copy's content beside it"
            );
            std::io::Error::new(
                error.kind(),
                format!("{error}; what the copy held is kept in {}", path.display()),
            )
        }
    };
    let displaced = Content::read(&swap1).map_err(kept(&swap1))?;
    if holds(&displaced) {
        return discard(&swap1, Ok(Ok(())));
    }
    let displaced_digest = displaced.digest();
    let swap2 = if displaced_digest == new_digest {
        swap1
    } else {
        let swap2 = folder.join(format!(
            "{SWAP2_PREFIX}{new_digest}-{displaced_digest}-{id}"
        ));
        std::fs::rename(&swap1, &swap2).map_err(kept(&swap1))?;
        sync_folder(folder).map_err(kept(&swap2))?;
        swap2
    };
    exchange(&swap2, copy).map_err(kept(&swap2))?;
    // `swap2` now holds what the copy held after the first swap: `new`,
    // or a save made since, which is newer than `displaced` and goes back.
    let since = Content::read(&swap2).map_err(kept(&swap2))?;
    if since == new {
        return discard(&swap2, Ok(Err(displaced)));
    }
    if since == displaced {
        return discard(&swap2, Ok(Err(since)));
    }
    exchange(&swap2, copy).map_err(kept(&swap2))?;
    discard(&swap2, Ok(Err(since)))
}

/// Completes or rolls back any interrupted [`swap_holding`] in `folder` so a
/// newer save buried in a tagged swap file is restored to `copy` before the
/// copy is inspected. Legacy untagged `.cagents-<uuid>` files are left alone.
/// The caller holds `folder`'s lock.
fn recover_swap(folder: &Path, copy: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return false;
    };
    let mut tagged = Vec::new();
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if let Some(tag) = parse_swap_tag(name_str) {
            tagged.push((entry.path(), tag));
        }
    }
    tagged.sort_by(|(left, _), (right, _)| left.cmp(right));
    let mut all_resolved = true;
    for (staged, tag) in tagged {
        if !recover_swap_file(folder, copy, &staged, tag) {
            all_resolved = false;
        }
    }
    all_resolved
}

fn recover_swap_file(folder: &Path, copy: &Path, staged: &Path, tag: SwapTag) -> bool {
    let Ok(staged_content) = Content::read(staged) else {
        return false;
    };
    let staged_digest = staged_content.digest();
    match tag {
        SwapTag::Swap1 { new } => {
            if staged_digest == new {
                return discard_recovered(folder, staged);
            }
            let Ok(current) = Content::read(copy) else {
                return false;
            };
            if current.digest() != new {
                return discard_recovered(folder, staged);
            }
            // Promote to swap2 before exchanging so even a crash mid-recovery
            // after a concurrent external save leaves enough context to keep
            // that save.
            let swap2 = folder.join(format!(
                "{SWAP2_PREFIX}{new}-{staged_digest}-{}",
                uuid::Uuid::new_v4().simple()
            ));
            if let Err(error) = std::fs::rename(staged, &swap2) {
                tracing::warn!(
                    staged = %staged.display(),
                    %error,
                    "could not tag an interrupted device file copy swap for recovery"
                );
                return false;
            }
            if let Err(error) = sync_folder(folder) {
                tracing::warn!(
                    folder = %folder.display(),
                    %error,
                    "could not sync a device file copy's folder during recovery"
                );
                return false;
            }
            restore_if_expected(folder, copy, &swap2, &new, &staged_digest)
        }
        SwapTag::Swap2 { new, displaced } => {
            if staged_digest == new {
                discard_recovered(folder, staged)
            } else if staged_digest == displaced {
                restore_if_expected(folder, copy, staged, &new, &displaced)
            } else {
                let Ok(current) = Content::read(copy) else {
                    return false;
                };
                if current.digest() != displaced {
                    return discard_recovered(folder, staged);
                }
                let swap2 = folder.join(format!(
                    "{SWAP2_PREFIX}{displaced}-{staged_digest}-{}",
                    uuid::Uuid::new_v4().simple()
                ));
                if let Err(error) = std::fs::rename(staged, &swap2) {
                    tracing::warn!(
                        staged = %staged.display(),
                        %error,
                        "could not tag an interrupted device file copy swap for recovery"
                    );
                    return false;
                }
                if let Err(error) = sync_folder(folder) {
                    tracing::warn!(
                        folder = %folder.display(),
                        %error,
                        "could not sync a device file copy's folder during recovery"
                    );
                    return false;
                }
                restore_if_expected(folder, copy, &swap2, &displaced, &staged_digest)
            }
        }
    }
}

/// Atomically replaces `copy` with `staged` (whose digest is `restored_digest`)
/// only while `copy` still holds `expected_in_copy`. Uses [`exchange`] so a
/// save landing concurrently on `copy` is never clobbered.
fn restore_if_expected(
    folder: &Path,
    copy: &Path,
    staged: &Path,
    expected_in_copy: &str,
    restored_digest: &str,
) -> bool {
    let Ok(current) = Content::read(copy) else {
        return false;
    };
    if current.digest() != expected_in_copy {
        return discard_recovered(folder, staged);
    }
    if let Err(error) = exchange(staged, copy) {
        tracing::warn!(
            staged = %staged.display(),
            %error,
            "could not restore a device file copy from an interrupted swap"
        );
        return false;
    }
    let Ok(since) = Content::read(staged) else {
        return false;
    };
    let since_digest = since.digest();
    if since_digest != expected_in_copy
        && since_digest != restored_digest
        && let Err(error) = exchange(staged, copy)
    {
        tracing::warn!(
            staged = %staged.display(),
            %error,
            "could not keep a concurrent save while recovering a device file copy"
        );
        return false;
    }
    discard_recovered(folder, staged)
}

fn discard_recovered(folder: &Path, staged: &Path) -> bool {
    let removed = match std::fs::remove_file(staged) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    };
    if let Err(error) = sync_folder(folder) {
        tracing::warn!(
            folder = %folder.display(),
            %error,
            "could not sync a device file copy's folder after recovery"
        );
        return false;
    }
    removed
}

/// Keeps `record` in `folder`, a copy's, as what its device file now is.
pub fn save_record(folder: &Path, record: &Record) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(record).map_err(std::io::Error::other)?;
    write_whole(&folder.join(RECORD), &bytes)
}

fn read_record(folder: &Path) -> Option<Record> {
    let bytes = std::fs::read(folder.join(RECORD)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Locks `folder`, a copy's, for as long as the answer is held, or says why
/// it can't: another window holds it, or the folder is gone.
pub fn hold(folder: &Path) -> std::io::Result<std::fs::File> {
    let file = std::fs::File::open(folder)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => Err(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "another window is watching this copy",
        )),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

/// The copy `record` describes in `folder`.
fn copy_in(folder: &Path, record: &Record) -> PathBuf {
    folder.join(super::file_download::local_name(&record.path))
}

/// Whether the device may hold something other than `copy` does: the copy isn't
/// the base `record` gives it, or a save whose answer was lost may have left
/// another version there, which a copy back at its base still replaces. Text
/// is compared without reading an unbounded file; anything else is read whole
/// unless it's still the file that was made writable.
fn unsent(copy: &Path, record: &Record) -> Option<bool> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(copy)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    if !record.submitted.is_empty() {
        return Some(true);
    }
    let base = match &record.base.content {
        Content::Text(text) => text,
        Content::File(_) if record.unedited == Some(FileFingerprint::of(&metadata)) => {
            return Some(false);
        }
        content @ Content::File(_) => return Some(Content::read(copy).ok()? != *content),
    };
    let len = base.len() as u64;
    if metadata.len() != len {
        return Some(true);
    }
    let mut bytes = Vec::with_capacity(base.len());
    file.take(len + 1).read_to_end(&mut bytes).ok()?;
    Some(bytes != base.as_bytes())
}

/// Deletes `copy` and its record for good, so no window takes its edit over,
/// then its folder, unless something else was saved there, as a person
/// rescuing the edit would beside it: that stays. Answers whether the
/// folder stays. Fails only when the copy stays. The caller holds the
/// folder.
pub fn discard(copy: &Path) -> std::io::Result<bool> {
    let folder = copy
        .parent()
        .ok_or_else(|| std::io::Error::other("the copy has no folder"))?;
    match std::fs::remove_file(copy) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    // A record without its copy describes nothing to take over, so one left
    // behind only keeps the folder.
    let _ = std::fs::remove_file(folder.join(RECORD));
    // The copy is gone, so whatever keeps the folder keeps no edit.
    Ok(
        std::fs::remove_dir(folder)
            .is_err_and(|error| error.kind() != std::io::ErrorKind::NotFound),
    )
}

/// A copy a window that closed left with an edit its device file doesn't
/// hold.
#[derive(Debug)]
pub struct Left {
    pub copy: PathBuf,
    pub record: Record,
    pub hold: std::fs::File,
}

struct CheckedCopy {
    record: FileFingerprint,
    /// Only copies on this device need their content checked.
    clean_file: Option<(PathBuf, FileFingerprint)>,
}

fn fingerprint(path: &Path) -> Option<FileFingerprint> {
    let metadata = path.metadata().ok()?;
    metadata.is_file().then(|| FileFingerprint::of(&metadata))
}

/// Finds copies that need a window. Clean copies only need another content
/// read after either the copy or its record changes.
pub struct Recovery {
    device: String,
    checked: HashMap<PathBuf, CheckedCopy>,
}

impl Recovery {
    pub fn new(device: &str) -> Self {
        Self {
            device: device.to_owned(),
            checked: HashMap::new(),
        }
    }

    /// Claims abandoned edits in the cache, including copies made before
    /// external apps and previews used separate directories.
    pub fn scan(&mut self, cache: &Path) -> Vec<Left> {
        let mut previous = std::mem::take(&mut self.checked);
        self.checked.reserve(previous.len());
        let mut left = Vec::new();
        for directory in [
            cache.to_owned(),
            cache.join(super::file_download::EXTERNAL_COPIES),
        ] {
            let Ok(entries) = std::fs::read_dir(directory) else {
                continue;
            };
            for entry in entries.flatten() {
                if uuid::Uuid::try_parse(&entry.file_name().to_string_lossy()).is_err()
                    || !entry.file_type().is_ok_and(|kind| kind.is_dir())
                {
                    continue;
                }
                let folder = entry.path();
                // Downloads have no record until preparation finishes. Don't
                // contend with the window trying to make them writable.
                let Some(record_stamp) = fingerprint(&folder.join(RECORD)) else {
                    continue;
                };
                if let Some(checked) = previous.remove(&folder)
                    && checked.record == record_stamp
                    && checked
                        .clean_file
                        .as_ref()
                        .is_none_or(|(path, stamp)| fingerprint(path) == Some(*stamp))
                {
                    self.checked.insert(folder, checked);
                    continue;
                }
                let Ok(hold) = hold(&folder) else {
                    continue;
                };
                // The owner may have accepted a new base before releasing the lock.
                let Some(record) = read_record(&folder) else {
                    let _ = hold.unlock();
                    continue;
                };
                if record.device != self.device {
                    let _ = hold.unlock();
                    self.checked.insert(
                        folder,
                        CheckedCopy {
                            record: record_stamp,
                            clean_file: None,
                        },
                    );
                    continue;
                }
                let copy = copy_in(&folder, &record);
                let swaps_resolved = recover_swap(&folder, &copy);
                let Some(file) = fingerprint(&copy) else {
                    let _ = hold.unlock();
                    continue;
                };
                match unsent(&copy, &record) {
                    Some(true) => left.push(Left { copy, record, hold }),
                    Some(false) => {
                        let _ = hold.unlock();
                        if swaps_resolved {
                            self.checked.insert(
                                folder,
                                CheckedCopy {
                                    record: record_stamp,
                                    clean_file: Some((copy, file)),
                                },
                            );
                        }
                    }
                    None => {
                        let _ = hold.unlock();
                    }
                }
            }
        }
        left
    }

    #[cfg(feature = "ui")]
    pub fn scan_local(&mut self) -> Vec<Left> {
        super::file_download::local_directory()
            .map(|directory| self.scan(&directory))
            .unwrap_or_default()
    }
}

#[cfg(test)]
pub fn left_in(cache: &Path, device: &str) -> Vec<Left> {
    Recovery::new(device).scan(cache)
}

/// What of a device file's path is no longer on the device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Gone {
    File,
    /// This folder above it, by its path on the device.
    Folder(PathBuf),
}

/// What a save came to, judged on the device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Sent {
    Saved {
        base: Base,
        durability: Option<String>,
    },
    Resend(Base),
    /// The device refused it or was never asked: it holds nothing of this
    /// save.
    Failed(String),
    /// The device didn't say how it went, and what it holds since doesn't
    /// tell: it may hold what was sent, now or in a moment.
    Unconfirmed(String),
    /// Not sent: it isn't text the device's editor saves, and the device's
    /// cagents saves nothing else.
    Outdated,
    /// Refused, and the device file is no longer where the copy was
    /// taken from.
    Gone(Gone),
    Conflict(Base),
}

/// A save of a copy, as its device takes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Save {
    /// Text over text, which the device's editor saves.
    Text(super::editor::Request),
    /// What the copy holds, which has the digest `sha256`, over the version
    /// `expected` of `path` in `root`.
    File {
        root: PathBuf,
        path: PathBuf,
        expected: super::file_replace::Looked,
        sha256: String,
    },
}

/// Why a [`Save`] gave no answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveFailure {
    /// See [`Sent::Outdated`].
    Outdated,
    /// Nothing was written.
    Failed(String),
    /// It may have been written.
    Unanswered(String),
}

#[cfg(feature = "ui")]
impl From<super::FileSaveFailure> for SaveFailure {
    fn from(failure: super::FileSaveFailure) -> Self {
        if failure.outcome_unknown {
            Self::Unanswered(failure.message)
        } else {
            Self::Failed(failure.message)
        }
    }
}

/// Saves `content`, which `copy` holds, from `record`, as it was before this
/// save. The submission is recorded before the write, an incomplete or missing
/// reply is reconciled with a fresh device revision, and the submission stays
/// recorded only while the device may still hold it. The caller holds the copy
/// lock.
pub fn send(
    copy: &Path,
    record: &Record,
    content: &Content,
    write: impl FnOnce(Save) -> Result<super::editor::Saved, SaveFailure>,
    read: impl FnOnce(&Path, &Path) -> Result<Observed, ReadOnly>,
    listed: impl FnMut(&Path) -> Option<Vec<String>>,
) -> Sent {
    let folder = copy.parent().unwrap_or(copy);
    let keep = |record: &Record| {
        if let Err(error) = save_record(folder, record) {
            tracing::warn!(%error, "could not record a device file copy's saves");
        }
    };
    let digest = content.digest();
    let mut submitting = record.clone();
    if !submitting.submitted.contains(&digest) {
        submitting.submitted.push(digest);
    }
    if let Err(error) = save_record(folder, &submitting) {
        tracing::warn!(%error, "could not record a device file copy's submission");
        return Sent::Failed(format!(
            "Could not record the save locally before sending it: {error}"
        ));
    }
    // Nothing sent since `base` can still be on the device.
    let settle = |base: &Base| {
        keep(&Record {
            base: base.clone(),
            submitted: Vec::new(),
            ..record.clone()
        });
    };
    let (root, path) = (record.root.clone(), record.path.clone());
    let save = match (&record.base.content, content) {
        (Content::Text(expected), Content::Text(content)) => {
            Save::Text(super::editor::Request::Write {
                root,
                path,
                expected: expected.clone(),
                revision: record.base.revision,
                content: content.clone(),
            })
        }
        (base, content) => Save::File {
            root,
            path,
            expected: super::file_replace::Looked {
                sha256: base.digest(),
                revision: record.base.revision,
            },
            sha256: content.digest(),
        },
    };
    let (unsaved, durability) = match write(save) {
        Ok(saved) => {
            if let Some(revision) = saved.revision {
                let base = Base {
                    content: content.clone(),
                    revision,
                };
                settle(&base);
                return Sent::Saved {
                    base,
                    durability: saved.durability_error,
                };
            }
            let failure = saved.durability_error.clone().unwrap_or_else(|| {
                "Could not confirm the revision after saving on the device.".into()
            });
            (Sent::Unconfirmed(failure), saved.durability_error)
        }
        Err(SaveFailure::Outdated) => {
            keep(record);
            return Sent::Outdated;
        }
        Err(SaveFailure::Failed(failure)) => (Sent::Failed(failure), None),
        Err(SaveFailure::Unanswered(failure)) => (Sent::Unconfirmed(failure), None),
    };
    // Earlier submissions stay recorded: this save says nothing of them.
    let unsaved = || {
        if matches!(unsaved, Sent::Failed(_)) {
            keep(record);
        }
        unsaved
    };
    let observed = match read(&record.root, &record.path) {
        Ok(Observed {
            content,
            revision: Some(revision),
        }) => Base { content, revision },
        Ok(_) => return unsaved(),
        // Told apart from a refusal only once the file can't be read back.
        Err(_) => {
            return match gone(&record.root.join(&record.path), listed) {
                Some(gone) => {
                    settle(&record.base);
                    Sent::Gone(gone)
                }
                None => unsaved(),
            };
        }
    };
    match reconcile(
        &record.base,
        content,
        |content| submitting.submitted.contains(&content.digest()),
        observed,
    ) {
        Outcome::Saved(base) => {
            settle(&base);
            Sent::Saved { base, durability }
        }
        Outcome::Resend(base) => {
            settle(&base);
            Sent::Resend(base)
        }
        Outcome::Unsaved => unsaved(),
        Outcome::Conflict(theirs) => {
            settle(&record.base);
            Sent::Conflict(theirs)
        }
    }
}

/// What of the device file `file`, an absolute path, is no longer there,
/// judged by `listed`, which names what a device folder holds: the file, or
/// the folder above it whose parent is the nearest that lists. `None` when
/// it's all there, or when nothing above it lists, as when the device can't
/// be reached.
fn gone(file: &Path, mut listed: impl FnMut(&Path) -> Option<Vec<String>>) -> Option<Gone> {
    if !file.is_absolute()
        || file
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return None;
    }
    let mut child = file;
    while let Some(folder) = child.parent() {
        if let Some(names) = listed(folder) {
            let name = child.file_name()?.to_str()?;
            if names.iter().any(|listed| listed == name) {
                return None;
            }
            return Some(if child == file {
                Gone::File
            } else {
                Gone::Folder(child.to_owned())
            });
        }
        child = folder;
    }
    None
}

/// What a save the device refused, or didn't answer, came to, judged by the
/// device file as the device reads it afterwards.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The device file holds what was sent: the save happened.
    Saved(Base),
    /// The device file changed in a way that loses nothing when the copy's
    /// edit is written over it: only its revision changed, or it holds an
    /// earlier save of this copy whose answer was lost. Send again from it.
    Resend(Base),
    /// The device file is still the base: the save didn't happen, even one of
    /// the base's own content, which would have given it a new revision. An
    /// earlier save that went unanswered may still.
    Unsaved,
    /// Something else changed the device file.
    Conflict(Base),
}

/// Judges a save of `sent` from `base` by `observed`, the device file read
/// after it. `submitted` says whether a content is one this copy sent earlier
/// without hearing back since its last confirmed save.
pub fn reconcile(
    base: &Base,
    sent: &Content,
    submitted: impl Fn(&Content) -> bool,
    observed: Base,
) -> Outcome {
    if observed == *base {
        Outcome::Unsaved
    } else if observed.content == *sent {
        Outcome::Saved(observed)
    } else if observed.content == base.content || submitted(&observed.content) {
        Outcome::Resend(observed)
    } else {
        Outcome::Conflict(observed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn revision(path: &Path) -> FileRevision {
        FileRevision::of(&std::fs::File::open(path).unwrap()).unwrap()
    }

    fn copy_in_new_folder(directory: &Path, text: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let folder = directory.join(uuid::Uuid::new_v4().simple().to_string());
        std::fs::create_dir(&folder).unwrap();
        let copy = folder.join("notes.md");
        std::fs::write(&copy, text).unwrap();
        std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o400)).unwrap();
        copy
    }

    fn loaded(text: &str, revision: Option<FileRevision>) -> Observed {
        Observed {
            content: text.into(),
            revision,
        }
    }

    #[test]
    fn a_text_copy_becomes_writable_from_what_the_device_reads_now() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let copy = copy_in_new_folder(directory.path(), "as snapshotted");
        let at = revision(&copy);
        let editable = prepare(&copy, "fw16", Path::new("/w/notes.md"), |root, path| {
            assert_eq!((root, path), (Path::new("/w"), Path::new("notes.md")));
            Ok(loaded("changed since", Some(at)))
        })
        .unwrap();
        assert_eq!(editable.record.base.content, "changed since".into());
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "changed since");
        let mode = std::fs::metadata(&copy).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let folder = copy.parent().unwrap();
        assert!(hold(folder).is_err(), "the window holds a watched copy");
        drop(editable);
        drop(settled(|| hold(folder).ok()));
    }

    #[test]
    fn a_failed_copy_refresh_leaves_no_write_back_record() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let copy = copy_in_new_folder(directory.path(), "stale download");
        let at = revision(&copy);
        let result = prepare(&copy, "fw16", Path::new("/w/notes.md"), |_, _| {
            // A directory at the destination prevents atomic replacement.
            std::fs::remove_file(&copy).unwrap();
            std::fs::create_dir(&copy).unwrap();
            Ok(loaded("device text", Some(at)))
        });
        assert!(matches!(result, Err(ReadOnly::Local(_))));
        assert!(!copy.parent().unwrap().join(RECORD).exists());
    }

    #[test]
    fn recovery_rechecks_a_clean_copy_after_it_changes() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let copy = copy_in_new_folder(directory.path(), "original");
        let at = revision(&copy);
        let owner = prepare(&copy, "fw16", Path::new("/w/notes.md"), |_, _| {
            Ok(loaded("original", Some(at)))
        })
        .unwrap();
        drop(owner);

        let mut recovery = Recovery::new("fw16");
        settled(|| {
            assert!(recovery.scan(directory.path()).is_empty());
            (!recovery.checked.is_empty()).then_some(())
        });
        replace(&copy, b"new text").unwrap();
        let claimed = settled(|| {
            let claimed = recovery.scan(directory.path());
            (!claimed.is_empty()).then_some(claimed)
        });
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].copy, copy);
    }

    #[test]
    fn copies_the_device_cant_save_stay_read_only() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let device = Path::new("/w/notes.md");
        let binary = copy_in_new_folder(directory.path(), "a\0b");
        let unread = |_: &Path, _: &Path| -> Result<Observed, ReadOnly> { panic!("not read") };
        let unsaved = prepare(&binary, "fw16", device, |_, _| Err(ReadOnly::NotText));
        assert_eq!(unsaved.unwrap_err(), ReadOnly::NotText);
        let text = copy_in_new_folder(directory.path(), "text");
        let old = prepare(&text, "fw16", device, |_, _| Ok(loaded("text", None)));
        assert_eq!(old.unwrap_err(), ReadOnly::Outdated);
        let refused = prepare(&text, "fw16", device, |_, _| {
            Err(ReadOnly::Unreadable("not a regular file".into()))
        });
        assert_eq!(
            refused.unwrap_err(),
            ReadOnly::Unreadable("not a regular file".into())
        );
        let dotted = prepare(&text, "fw16", Path::new("/w/link/../notes.md"), unread);
        assert!(matches!(dotted, Err(ReadOnly::Unreadable(_))));
        assert!(std::fs::OpenOptions::new().write(true).open(&text).is_err());
    }

    #[test]
    fn only_one_window_claims_a_left_behind_edit_on_its_device() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let external = directory
            .path()
            .join(super::super::file_download::EXTERNAL_COPIES);
        std::fs::create_dir(&external).unwrap();
        let copy = copy_in_new_folder(&external, "original");
        let at = revision(&copy);
        let editable = prepare(&copy, "fw16", Path::new("/w/notes.md"), |_, _| {
            Ok(loaded("original", Some(at)))
        })
        .unwrap();

        std::fs::write(&copy, "modified").unwrap();
        assert!(
            left_in(directory.path(), "fw16").is_empty(),
            "a window still owns it"
        );
        drop(editable);

        assert!(left_in(directory.path(), "other").is_empty());
        let left = settled(|| {
            let left = left_in(directory.path(), "fw16");
            (!left.is_empty()).then_some(left)
        });
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].copy, copy);
        assert_eq!(left[0].record.base.content, "original".into());
        assert!(left_in(directory.path(), "fw16").is_empty());
    }

    #[test]
    fn replacing_a_copy_renames_new_content_into_place() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let copy = copy_in_new_folder(directory.path(), "old");
        replace(&copy, b"new").unwrap();
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "new");
        assert_eq!(
            std::fs::read_dir(copy.parent().unwrap()).unwrap().count(),
            1
        );
    }

    /// The device's version takes the copy's place only while the copy
    /// holds what the person chose against; a save made before then stays.
    #[test]
    fn replacing_a_copy_keeps_a_save_it_was_not_chosen_against() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let copy = copy_in_new_folder(directory.path(), "mine");
        let folder = copy.parent().unwrap();
        assert_eq!(
            replace_holding(&copy, b"theirs", |held| *held == "mine".into()).unwrap(),
            Ok(())
        );
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "theirs");
        assert_eq!(std::fs::read_dir(folder).unwrap().count(), 1);

        std::fs::write(&copy, "saved since").unwrap();
        assert_eq!(
            replace_holding(&copy, b"newer", |held| *held == "theirs".into()).unwrap(),
            Err("saved since".into())
        );
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "saved since");
        assert_eq!(std::fs::read_dir(folder).unwrap().count(), 1);

        // A save landing while the device's version is in place, the
        // newest, is what the copy keeps.
        let saved_during = |_: &Content| {
            std::fs::write(&copy, "saved during").unwrap();
            false
        };
        assert_eq!(
            replace_holding(&copy, b"newest", saved_during).unwrap(),
            Err("saved during".into())
        );
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "saved during");
        assert_eq!(std::fs::read_dir(folder).unwrap().count(), 1);
    }

    #[test]
    fn a_missing_copy_is_skipped_and_records_without_submissions_still_read() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let copy = copy_in_new_folder(directory.path(), "original");
        let at = revision(&copy);
        let editable = prepare(&copy, "fw16", Path::new("/w/notes.md"), |_, _| {
            Ok(loaded("original", Some(at)))
        })
        .unwrap();
        let folder = copy.parent().unwrap().to_owned();
        let mut stored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(folder.join(RECORD)).unwrap()).unwrap();
        assert!(stored.get("submitted").is_none());
        stored["submitted"] = serde_json::json!([digest("sent")]);
        let record: Record = serde_json::from_value(stored).unwrap();
        assert_eq!(record.submitted, [digest("sent")]);
        drop(editable);

        std::fs::remove_file(&copy).unwrap();
        assert!(left_in(directory.path(), "fw16").is_empty());
    }

    /// A child another test forks shares a copy's lock until it execs, so a
    /// lock just let go can still be taken for a moment.
    fn settled<T>(mut attempt: impl FnMut() -> Option<T>) -> T {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Some(value) = attempt() {
                return value;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the copy's lock stayed taken"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn a_copy_with_an_unreadable_record_is_left_alone() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let copy = copy_in_new_folder(directory.path(), "edited");
        let folder = copy.parent().unwrap();
        std::fs::write(folder.join(RECORD), br#"{"version":2,"device":"fw16"}"#).unwrap();
        assert!(left_in(directory.path(), "fw16").is_empty());
        assert_eq!(std::fs::read_to_string(copy).unwrap(), "edited");
    }

    /// Discarding deletes the copy and its record, and their folder only when
    /// nothing else was saved in it.
    #[test]
    fn discarding_keeps_what_else_was_saved_beside_the_copy() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let copy = copy_in_new_folder(directory.path(), "edited");
        let folder = copy.parent().unwrap().to_owned();
        std::fs::write(folder.join(RECORD), b"{}").unwrap();
        let rescued = folder.join("notes (copy).md");
        std::fs::write(&rescued, "edited").unwrap();
        assert!(discard(&copy).unwrap(), "the rescued file keeps the folder");
        assert!(!copy.exists() && !folder.join(RECORD).exists());
        assert!(rescued.exists());

        let copy = copy_in_new_folder(directory.path(), "edited");
        let folder = copy.parent().unwrap().to_owned();
        assert!(!discard(&copy).unwrap(), "a record that's gone is fine");
        assert!(!folder.exists());
    }

    /// Where a device file went is told from listing the folders above it,
    /// nearest first: the file, or the folder above it that the nearest
    /// folder that lists no longer holds. A folder that's missing doesn't
    /// list, and neither does any when the device can't be reached.
    #[test]
    fn a_gone_device_file_names_what_went_missing() {
        let device = |folder: &Path| -> Option<Vec<String>> {
            let names: &[&str] = match folder.to_str()? {
                "/" => &["home"],
                "/home" => &["me"],
                "/home/me" => &["docs", "notes.md", "locked"],
                "/home/me/docs" => &["plans"],
                "/home/me/docs/plans" => &["june.md"],
                _ => return None,
            };
            Some(names.iter().map(|name| (*name).to_owned()).collect())
        };
        let gone = |path: &str| gone(Path::new(path), device);
        assert_eq!(gone("/home/me/notes.md"), None, "it's there");
        assert_eq!(gone("/home/me/docs/plans/june.md"), None);
        assert_eq!(gone("/home/me/todo.md"), Some(Gone::File));
        assert_eq!(gone("/home/me/docs/plans/july.md"), Some(Gone::File));
        assert_eq!(
            gone("/home/me/docs/drafts/2026/july.md"),
            Some(Gone::Folder("/home/me/docs/drafts".into()))
        );
        assert_eq!(
            gone("/home/me/old/notes.md"),
            Some(Gone::Folder("/home/me/old".into()))
        );
        // A folder that's there but doesn't list says nothing of what's in
        // it, and neither does a device that lists nothing.
        assert_eq!(gone("/home/me/locked/notes.md"), None);
        assert_eq!(gone_from("/home/me/todo.md", |_| None), None);
        assert_eq!(gone("relative/notes.md"), None);
        assert_eq!(gone("/home/me/docs/../todo.md"), None);
    }

    fn gone_from(path: &str, listed: impl FnMut(&Path) -> Option<Vec<String>>) -> Option<Gone> {
        gone(Path::new(path), listed)
    }

    #[test]
    fn the_editor_knows_a_file_by_its_folder_and_name() {
        assert_eq!(
            editor_path(Path::new("/w/project/notes.md")),
            Some(("/w/project".into(), "notes.md".into()))
        );
        assert_eq!(editor_path(Path::new("/")), None);
        assert_eq!(editor_path(Path::new("relative.md")), None);
        assert_eq!(
            editor_path(Path::new("/w/./notes.md")),
            Some(("/w".into(), "notes.md".into())),
            "Path drops a `.` mid-path"
        );
        assert_eq!(editor_path(Path::new("/w/x/../notes.md")), None);
    }

    #[cfg(feature = "host")]
    fn read_device(root: &Path, path: &Path) -> Result<Observed, ReadOnly> {
        use super::super::editor::{Reply, Request, execute};
        let (root, path) = (root.to_owned(), path.to_owned());
        match execute(Request::Read { root, path }).map_err(ReadOnly::Unreadable)? {
            Reply::Read(loaded) => Ok(loaded.into()),
            Reply::Saved(_) => panic!("expected an editor read reply"),
        }
    }

    #[cfg(feature = "host")]
    fn write_device(save: Save) -> Result<super::super::editor::Saved, SaveFailure> {
        use super::super::editor::{Reply, execute};
        let Save::Text(request) = save else {
            panic!("text goes through the editor");
        };
        let Reply::Saved(saved) = execute(request).map_err(SaveFailure::Failed)? else {
            panic!("expected an editor save reply");
        };
        Ok(saved)
    }

    #[cfg(feature = "host")]
    #[test]
    fn send_reconciles_real_device_files_and_preserves_the_copy_record() {
        #[derive(Clone, Copy, Debug)]
        enum ReplyCase {
            LostAfterSave,
            PublishedWithoutRevision,
            EarlierSubmission,
            Unsaved,
            Conflict,
        }
        for case in [
            ReplyCase::LostAfterSave,
            ReplyCase::PublishedWithoutRevision,
            ReplyCase::EarlierSubmission,
            ReplyCase::Unsaved,
            ReplyCase::Conflict,
        ] {
            let device = tempfile::tempdir_in("/var/tmp").unwrap();
            let path = device.path().join("notes.md");
            std::fs::write(&path, "original").unwrap();
            let cache = tempfile::tempdir_in("/var/tmp").unwrap();
            let copy = copy_in_new_folder(cache.path(), "original");
            let Editable {
                mut record,
                hold: _hold,
            } = prepare(&copy, "fixture", &path, read_device).unwrap();
            let folder = copy.parent().unwrap();
            let failure = "the device did not answer the save";
            let warning = "the parent directory did not sync";
            let content = "latest draft";
            std::fs::write(&copy, content).unwrap();
            record.submitted = vec![digest("earlier draft"), digest(content)];
            let outcome = send(
                &copy,
                &record,
                &content.into(),
                |save| {
                    assert_eq!(read_record(folder).unwrap(), record, "{case:?}");
                    match case {
                        ReplyCase::LostAfterSave => {
                            write_device(save)?;
                        }
                        ReplyCase::PublishedWithoutRevision => {
                            let mut saved = write_device(save)?;
                            saved.revision = None;
                            saved.durability_error = Some(warning.into());
                            return Ok(saved);
                        }
                        ReplyCase::EarlierSubmission => {
                            std::fs::write(&path, "earlier draft").unwrap()
                        }
                        ReplyCase::Unsaved => {}
                        ReplyCase::Conflict => std::fs::write(&path, "other editor").unwrap(),
                    }
                    Err(SaveFailure::Failed(failure.into()))
                },
                read_device,
                |_| None,
            );

            let observed = |text: &str| Base {
                content: text.into(),
                revision: revision(&path),
            };
            let expected = match case {
                ReplyCase::LostAfterSave => Sent::Saved {
                    base: observed(content),
                    durability: None,
                },
                ReplyCase::PublishedWithoutRevision => Sent::Saved {
                    base: observed(content),
                    durability: Some(warning.into()),
                },
                ReplyCase::EarlierSubmission => Sent::Resend(observed("earlier draft")),
                ReplyCase::Unsaved => Sent::Failed(failure.into()),
                ReplyCase::Conflict => Sent::Conflict(observed("other editor")),
            };
            assert_eq!(outcome, expected, "{case:?}");
            let mut persisted = record;
            if let Sent::Saved { base, .. } | Sent::Resend(base) = outcome {
                persisted.base = base;
                persisted.submitted.clear();
            } else if matches!(case, ReplyCase::Conflict) {
                persisted.submitted.clear();
            }
            assert_eq!(read_record(folder).unwrap(), persisted, "{case:?}");
            assert_eq!(std::fs::read_to_string(&copy).unwrap(), content);
        }
    }

    #[cfg(feature = "host")]
    #[test]
    fn a_left_behind_copy_can_write_through_its_recovered_record() {
        let device = tempfile::tempdir_in("/var/tmp").unwrap();
        let path = device.path().join("notes.md");
        std::fs::write(&path, "original").unwrap();
        let cache = tempfile::tempdir_in("/var/tmp").unwrap();
        let copy = copy_in_new_folder(cache.path(), "original");
        let owner = prepare(&copy, "fixture", &path, read_device).unwrap();
        drop(owner);
        std::fs::write(&copy, "draft from the closed window").unwrap();

        let mut abandoned = settled(|| {
            let left = left_in(cache.path(), "fixture");
            (!left.is_empty()).then_some(left)
        });
        assert_eq!(abandoned.len(), 1);
        let mut claimed = abandoned.pop().unwrap();
        assert_eq!(claimed.copy, copy);
        let content = std::fs::read_to_string(&claimed.copy).unwrap();
        claimed.record.submitted.push(digest(&content));
        let result = send(
            &claimed.copy,
            &claimed.record,
            &content.as_str().into(),
            write_device,
            read_device,
            |_| None,
        );
        assert!(
            matches!(
                result,
                Sent::Saved {
                    durability: None,
                    ..
                }
            ),
            "{result:?}"
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), content);
        let folder = copy.parent().unwrap();
        let persisted = read_record(folder).unwrap();
        assert_eq!(persisted.base.content, content.into());
        assert!(persisted.submitted.is_empty());
        drop(claimed);
        settled(|| hold(folder).ok());
        assert!(
            left_in(cache.path(), "fixture").is_empty(),
            "a completed copy needs no further handoff"
        );
    }

    /// A save whose answer was lost may have left its edit on the device, so
    /// the copy is still unsent once the edit is undone, until something else
    /// settles what the device holds. A refused save left nothing there.
    #[test]
    fn an_undone_copy_is_unsent_while_a_save_may_have_reached_the_device() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let copy = copy_in_new_folder(directory.path(), "original");
        let folder = copy.parent().unwrap();
        let at = revision(&copy);
        let Editable { record, hold } = prepare(&copy, "fw16", Path::new("/w/notes.md"), |_, _| {
            Ok(loaded("original", Some(at)))
        })
        .unwrap();
        let away = |_: &Path, _: &Path| Err(ReadOnly::Unreadable("away".into()));
        let save = |record: &Record, content: &str, failure: SaveFailure| {
            send(
                &copy,
                record,
                &content.into(),
                |_| {
                    let submitted = read_record(folder).unwrap().submitted;
                    assert!(submitted.contains(&digest(content)), "recorded first");
                    Err(failure)
                },
                away,
                |_| None,
            )
        };

        let refused = save(&record, "edit", SaveFailure::Failed("refused".into()));
        assert_eq!(refused, Sent::Failed("refused".into()));
        assert_eq!(read_record(folder).unwrap(), record);
        assert_eq!(unsent(&copy, &record), Some(false));

        let lost = save(&record, "edit", SaveFailure::Unanswered("lost".into()));
        assert_eq!(lost, Sent::Unconfirmed("lost".into()));
        let unanswered = read_record(folder).unwrap();
        assert_eq!(unanswered.submitted, [digest("edit")]);
        assert_eq!(unsent(&copy, &unanswered), Some(true));

        // Sending the original back fails too: the edit may still be there.
        let refused = save(
            &unanswered,
            "original",
            SaveFailure::Failed("refused".into()),
        );
        assert_eq!(refused, Sent::Failed("refused".into()));
        assert_eq!(read_record(folder).unwrap(), unanswered);

        // So it may while the device's file is still the version the edit
        // was sent over, though that holds the original.
        let refused = send(
            &copy,
            &unanswered,
            &"original".into(),
            |_| Err(SaveFailure::Failed("refused".into())),
            |_, _| Ok(loaded("original", Some(at))),
            |_| None,
        );
        assert_eq!(refused, Sent::Failed("refused".into()));
        assert_eq!(read_record(folder).unwrap(), unanswered);
        drop(hold);
    }

    /// The edit a save left on the device without an answer is taken back
    /// when the copy it was undone in is sent.
    #[cfg(feature = "host")]
    #[test]
    fn an_undone_edit_leaves_a_device_that_never_answered_its_save() {
        let device = tempfile::tempdir_in("/var/tmp").unwrap();
        let path = device.path().join("notes.md");
        std::fs::write(&path, "original").unwrap();
        let cache = tempfile::tempdir_in("/var/tmp").unwrap();
        let copy = copy_in_new_folder(cache.path(), "original");
        let Editable { record, hold } = prepare(&copy, "fixture", &path, read_device).unwrap();
        let folder = copy.parent().unwrap();
        let lost = send(
            &copy,
            &record,
            &"edit".into(),
            |save| {
                write_device(save)?;
                Err(SaveFailure::Unanswered("lost".into()))
            },
            |_, _| Err(ReadOnly::Unreadable("away".into())),
            |_| None,
        );
        assert_eq!(lost, Sent::Unconfirmed("lost".into()));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "edit");

        let mut record = read_record(folder).unwrap();
        let undo = |record: &Record| {
            send(
                &copy,
                record,
                &"original".into(),
                write_device,
                read_device,
                |_| None,
            )
        };
        let Sent::Resend(base) = undo(&record) else {
            panic!("the device holds the edit this copy sent");
        };
        assert_eq!(base.content, "edit".into());
        record.base = base;
        record.submitted.clear();
        assert!(matches!(undo(&record), Sent::Saved { .. }));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "original");
        assert!(read_record(folder).unwrap().submitted.is_empty());
        drop(hold);
    }

    #[test]
    fn a_refused_or_unanswered_save_is_judged_by_the_device_file_after_it() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let first = directory.path().join("first");
        let second = directory.path().join("second");
        std::fs::write(&first, "").unwrap();
        std::fs::write(&second, "").unwrap();
        let (at, later) = (revision(&first), revision(&second));
        let base = Base {
            content: "base".into(),
            revision: at,
        };
        let observed = |text: &str, revision| Base {
            content: text.into(),
            revision,
        };
        let never = |_: &Content| false;
        assert_eq!(
            reconcile(&base, &"edit".into(), never, observed("edit", later)),
            Outcome::Saved(observed("edit", later))
        );
        assert_eq!(
            reconcile(&base, &"edit".into(), never, observed("base", at)),
            Outcome::Unsaved
        );
        assert_eq!(
            reconcile(&base, &"edit".into(), never, observed("base", later)),
            Outcome::Resend(observed("base", later)),
            "a change to its revision alone loses nothing"
        );
        let edit = |content: &Content| *content == "edit".into();
        assert_eq!(
            reconcile(&base, &"base".into(), edit, observed("base", at)),
            Outcome::Unsaved,
            "the edit it takes back can still be published over this version"
        );
        assert_eq!(
            reconcile(&base, &"base".into(), edit, observed("base", later)),
            Outcome::Saved(observed("base", later))
        );
        assert_eq!(
            reconcile(
                &base,
                &"edit 2".into(),
                |content| *content == "edit".into(),
                observed("edit", later)
            ),
            Outcome::Resend(observed("edit", later)),
            "an earlier save whose answer was lost"
        );
        assert_eq!(
            reconcile(&base, &"edit".into(), never, observed("theirs", later)),
            Outcome::Conflict(observed("theirs", later))
        );
    }

    /// Anything the device's editor doesn't save is known by its digest, and
    /// its record says so in a field windows from before that don't read.
    #[test]
    fn a_copy_that_is_not_text_becomes_writable_and_is_known_by_its_digest() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let copy = copy_in_new_folder(directory.path(), "\0image");
        let folder = copy.parent().unwrap().to_owned();
        let at = revision(&copy);
        let device = |held: &str| {
            let content = Content::File(sha256_hex(held));
            move |_: &Path, _: &Path| -> Result<Observed, ReadOnly> {
                Ok(Observed {
                    content,
                    revision: Some(at),
                })
            }
        };
        let changed = prepare(&copy, "fw16", Path::new("/w/notes.md"), device("\0newer"));
        assert!(matches!(changed, Err(ReadOnly::Unreadable(_))));
        assert!(!folder.join(RECORD).exists(), "it stays read-only");

        let editable = prepare(&copy, "fw16", Path::new("/w/notes.md"), device("\0image")).unwrap();
        let mode = std::fs::metadata(&copy).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let stored: serde_json::Value =
            serde_json::from_slice(&std::fs::read(folder.join(RECORD)).unwrap()).unwrap();
        assert_eq!(stored["base"]["sha256"], sha256_hex("\0image"));
        assert!(stored["base"].get("text").is_none());
        assert_eq!(read_record(&folder).unwrap(), editable.record);

        assert_eq!(unsent(&copy, &editable.record), Some(false));
        // Written again with the same content, it's read to know that.
        std::fs::write(&copy, "\0image").unwrap();
        assert_eq!(unsent(&copy, &editable.record), Some(false));
        std::fs::write(&copy, "\0drawn").unwrap();
        assert_eq!(unsent(&copy, &editable.record), Some(true));
    }

    #[test]
    fn content_past_the_text_limit_is_its_digest() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let path = directory.path().join("notes.md");
        let most = vec![b'a'; super::super::MAX_TEXT_BYTES as usize];
        std::fs::write(&path, &most).unwrap();
        assert!(matches!(Content::read(&path).unwrap(), Content::Text(_)));
        let more = [most.as_slice(), b"and more"].concat();
        std::fs::write(&path, &more).unwrap();
        let Content::File(sha256) = Content::read(&path).unwrap() else {
            panic!("the editor saves no text this long");
        };
        assert_eq!(sha256, sha256_hex(&more));
    }

    /// Content that isn't text on either side goes over the exact version it
    /// was taken from; a device that can't take it says so without a save.
    #[test]
    fn a_save_to_or_from_content_that_is_not_text_goes_by_digest() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let copy = copy_in_new_folder(directory.path(), "original");
        let at = revision(&copy);
        let Editable { record, hold } = prepare(&copy, "fw16", Path::new("/w/notes.md"), |_, _| {
            Ok(loaded("original", Some(at)))
        })
        .unwrap();
        let drawn = Content::File(sha256_hex("\0drawn"));
        let sent = send(
            &copy,
            &record,
            &drawn,
            |save| {
                assert_eq!(
                    save,
                    Save::File {
                        root: "/w".into(),
                        path: "notes.md".into(),
                        expected: super::super::file_replace::Looked {
                            sha256: sha256_hex("original"),
                            revision: at,
                        },
                        sha256: sha256_hex("\0drawn"),
                    }
                );
                Ok(super::super::editor::Saved {
                    revision: Some(at),
                    durability_error: None,
                })
            },
            |_, _| panic!("an answered save needs no look"),
            |_| None,
        );
        let base = Base {
            content: drawn,
            revision: at,
        };
        assert_eq!(
            sent,
            Sent::Saved {
                base: base.clone(),
                durability: None
            }
        );
        let folder = copy.parent().unwrap();
        assert_eq!(read_record(folder).unwrap().base, base);

        let outdated = send(
            &copy,
            &Record { base, ..record },
            &"text again".into(),
            |save| {
                assert!(matches!(save, Save::File { .. }));
                Err(SaveFailure::Outdated)
            },
            |_, _| panic!("nothing was sent"),
            |_| None,
        );
        assert_eq!(outdated, Sent::Outdated);
        drop(hold);
    }

    #[test]
    fn a_fetched_version_takes_the_copys_place() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let copy = copy_in_new_folder(directory.path(), "\0mine");
        let fetched = copy_in_new_folder(directory.path(), "\0theirs");
        let mine = Content::File(sha256_hex("\0mine"));
        let swapped = replace_holding_with(&copy, &fetched, |held| *held == mine);
        assert_eq!(swapped.unwrap(), Ok(()));
        assert_eq!(std::fs::read(&copy).unwrap(), b"\0theirs");
        assert!(!fetched.exists());
        assert!(std::fs::OpenOptions::new().write(true).open(&copy).is_ok());
        assert_eq!(
            std::fs::read_dir(copy.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[test]
    fn recovery_restores_an_interrupted_swap1_without_touching_legacy_temps() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let copy = copy_in_new_folder(directory.path(), "device version");
        let folder = copy.parent().unwrap().to_owned();
        let at = revision(&copy);
        let owner = prepare(&copy, "fw16", Path::new("/w/notes.md"), |_, _| {
            Ok(loaded("device version", Some(at)))
        })
        .unwrap();
        drop(owner);
        settled(|| hold(&folder).ok());

        // Check that `swap_holding` names the staged file with the swap1 tag before Swap 1.
        let saw_swap1_tag = std::cell::Cell::new(false);
        let expected_prefix = format!("{SWAP1_PREFIX}{}-", digest("device version"));
        assert_eq!(
            replace_holding(&copy, b"device version", |_| {
                saw_swap1_tag.set(std::fs::read_dir(&folder).unwrap().flatten().any(|entry| {
                    entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with(&expected_prefix)
                }));
                true
            })
            .unwrap(),
            Ok(())
        );
        assert!(saw_swap1_tag.get());

        // Crashed right after Swap 1: `copy` holds the device version (matching base)
        // while the user's newest edit is buried inside the swap1 temp file. A legacy
        // untagged `.cagents-<uuid>` beside it must stay untouched.
        let legacy = folder.join(format!(".cagents-{}", uuid::Uuid::new_v4().simple()));
        std::fs::write(&legacy, "legacy backup").unwrap();
        let swap1 = folder.join(format!(
            "{SWAP1_PREFIX}{}-{}",
            digest("device version"),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::write(&swap1, "newest edit").unwrap();

        let claimed = settled(|| {
            let left = left_in(directory.path(), "fw16");
            (!left.is_empty()).then_some(left)
        });
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].copy, copy);
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "newest edit");
        assert!(!swap1.exists());
        assert_eq!(std::fs::read_to_string(&legacy).unwrap(), "legacy backup");
        drop(claimed);
        settled(|| hold(&folder).ok());

        // Crashed before Swap 1: swap1 still holds `new`, so `copy` keeps its local edit.
        std::fs::write(&copy, "local edit").unwrap();
        let swap1_before = folder.join(format!(
            "{SWAP1_PREFIX}{}-{}",
            digest("device version"),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::write(&swap1_before, "device version").unwrap();
        let claimed = settled(|| {
            let left = left_in(directory.path(), "fw16");
            (!left.is_empty()).then_some(left)
        });
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "local edit");
        assert!(!swap1_before.exists());
        drop(claimed);
        settled(|| hold(&folder).ok());

        // Crashed after Swap 1, and an external app saved a newer edit before recovery:
        // that newer save stays and the older buried version is discarded.
        std::fs::write(&copy, "after crash").unwrap();
        let swap1_superseded = folder.join(format!(
            "{SWAP1_PREFIX}{}-{}",
            digest("device version"),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::write(&swap1_superseded, "buried earlier").unwrap();
        let claimed = settled(|| {
            let left = left_in(directory.path(), "fw16");
            (!left.is_empty()).then_some(left)
        });
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "after crash");
        assert!(!swap1_superseded.exists());
        assert_eq!(std::fs::read_to_string(&legacy).unwrap(), "legacy backup");
        drop(claimed);
    }

    #[test]
    fn recovery_restores_an_interrupted_swap2_buried_save() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let copy = copy_in_new_folder(directory.path(), "base");
        let folder = copy.parent().unwrap().to_owned();
        let at = revision(&copy);
        let owner = prepare(&copy, "fw16", Path::new("/w/notes.md"), |_, _| {
            Ok(loaded("base", Some(at)))
        })
        .unwrap();
        drop(owner);
        settled(|| hold(&folder).ok());

        let new_digest = digest("device version");
        let displaced_digest = digest("earlier edit");
        let swap2_path = || {
            folder.join(format!(
                "{SWAP2_PREFIX}{new_digest}-{displaced_digest}-{}",
                uuid::Uuid::new_v4().simple()
            ))
        };

        // Crashed after Swap 2, before Swap 3: `copy` holds `displaced` and the
        // concurrent save made during Swap 1..2 is buried in the swap2 temp file.
        std::fs::write(&copy, "earlier edit").unwrap();
        let swap2 = swap2_path();
        std::fs::write(&swap2, "saved during").unwrap();
        let claimed = settled(|| {
            let left = left_in(directory.path(), "fw16");
            (!left.is_empty()).then_some(left)
        });
        assert_eq!(claimed.len(), 1);
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "saved during");
        assert!(!swap2.exists());
        drop(claimed);
        settled(|| hold(&folder).ok());

        // Crashed after Swap 2 with no concurrent save: swap2 holds `new`, so
        // `copy` keeps `displaced` and swap2 is removed.
        std::fs::write(&copy, "earlier edit").unwrap();
        let swap2_clean = swap2_path();
        std::fs::write(&swap2_clean, "device version").unwrap();
        let claimed = settled(|| {
            let left = left_in(directory.path(), "fw16");
            (!left.is_empty()).then_some(left)
        });
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "earlier edit");
        assert!(!swap2_clean.exists());
        drop(claimed);
        settled(|| hold(&folder).ok());

        // Crashed after renaming to swap2, before Swap 2 ran: `copy` still holds `new`
        // and swap2 holds `displaced`, so `displaced` is restored.
        std::fs::write(&copy, "device version").unwrap();
        let swap2_before = swap2_path();
        std::fs::write(&swap2_before, "earlier edit").unwrap();
        let claimed = settled(|| {
            let left = left_in(directory.path(), "fw16");
            (!left.is_empty()).then_some(left)
        });
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "earlier edit");
        assert!(!swap2_before.exists());
        drop(claimed);
        settled(|| hold(&folder).ok());

        // Crashed after Swap 2, and a newer save landed on `copy` before recovery:
        // that newer save stays and the superseded swap2 file is removed.
        std::fs::write(&copy, "saved after").unwrap();
        let swap2_superseded = swap2_path();
        std::fs::write(&swap2_superseded, "saved during").unwrap();
        let claimed = settled(|| {
            let left = left_in(directory.path(), "fw16");
            (!left.is_empty()).then_some(left)
        });
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "saved after");
        assert!(!swap2_superseded.exists());
        drop(claimed);
    }

    #[test]
    fn send_fails_without_writing_when_recording_the_submission_fails() {
        let directory = tempfile::tempdir_in("/var/tmp").unwrap();
        let copy = copy_in_new_folder(directory.path(), "original");
        let folder = copy.parent().unwrap().to_owned();
        let at = revision(&copy);
        let Editable { record, hold } = prepare(&copy, "fw16", Path::new("/w/notes.md"), |_, _| {
            Ok(loaded("original", Some(at)))
        })
        .unwrap();

        // A directory at the record path makes pre-write `save_record` fail reliably.
        let record_path = folder.join(RECORD);
        std::fs::remove_file(&record_path).unwrap();
        std::fs::create_dir(&record_path).unwrap();

        let outcome = send(
            &copy,
            &record,
            &"edit".into(),
            |_| panic!("device must not be written before the submission is recorded"),
            |_, _| panic!("device must not be read when nothing was sent"),
            |_| panic!("device must not be listed when nothing was sent"),
        );
        assert!(matches!(outcome, Sent::Failed(_)), "{outcome:?}");
        assert_eq!(
            std::fs::read_dir(&folder).unwrap().count(),
            2,
            "no staged temp file stays behind"
        );
        drop(hold);
    }
}
