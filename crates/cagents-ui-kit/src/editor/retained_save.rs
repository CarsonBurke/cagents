//! Conditional pathname publication for ordinary Save and workspace edits.
//!
//! The new text is written and synced in a private folder first, then swapped
//! with the file in one step, so the name always opens and holds the whole old
//! or the whole new text, also when the app or the machine stops. What came out
//! is removed only once it is verified as the text the save was made against.
//! Otherwise it is swapped back, unless a newer version has the name by then.
//! When more than one arrives during the way back, the name may not get the
//! newest. A version that can't have the name stays in the private folder, and
//! so does what can't be read to compare it. Until a refused save is swapped
//! back its text can be read at the name, whole. A program that opens it there
//! and writes into it later loses that write.
//!
//! A filesystem without such a swap gets the older two steps: the file is moved
//! to the private folder and verified there, then the new text takes the name
//! with RENAME_NOREPLACE. That loses no version either, but the name is missing
//! between the two, and stays so when the app stops there; the text is then in
//! the private folder.
//!
//! What a stop leaves in the private folder, named `.cagents-save-*`, is found
//! again at the next start: see the `left_behind` module.
//!
//! Neither path can exclude a noncooperating writer holding an already-open file
//! descriptor after the final content/metadata fence. The protected INTERNAL
//! namespace assumption applies to the complete transaction/retry lifetime of
//! the freshly owned0700 original directory and its private entries. Its public
//! directory name, ancestors and reconstructed lookalikes are not trusted.
//! Existing-FD content/version mutations remain in scope up to the final fence;
//! this does not claim a universal atomic content compare-and-swap protocol.
use super::*;
use crate::{
    filesystem_recovery_context::FilesystemRecoveryContext,
    recovery_authority::{RecoveryAuthority, RecoverySlot},
    repository::editor_file::KEPT_ANOTHER_VERSION,
};

/// Why text past [`MAX_EDITABLE_FILE_BYTES`] isn't saved.
const TOO_LARGE: &str = "the text is larger than 8 MiB, the most the editor can save";

mod left_behind;
#[cfg(any(test, feature = "test-support"))]
pub use left_behind::leave_for_test;
pub(super) use left_behind::settle;

#[derive(Debug, Clone, thiserror::Error)]
pub enum RetainedSaveError {
    #[error("{0}")]
    Io(String),
    /// Nothing is at the save target's path; see [`recreate_file_at`].
    #[error("{0}")]
    Missing(String),
    /// The file's permissions let nobody write it; see [`write_protected`].
    #[error("The file is read-only, so your text was not saved.")]
    WriteProtected,
    #[error("{message}")]
    Recovery {
        message: String,
        authority: RecoveryAuthority,
    },
}
impl RetainedSaveError {
    pub fn recovery_authority(&self) -> Option<&RecoveryAuthority> {
        match self {
            Self::Recovery { authority, .. } => Some(authority),
            Self::Io(_) | Self::Missing(_) | Self::WriteProtected => None,
        }
    }
}
type FileIoError = RetainedSaveError;

#[derive(Debug, Clone)]
enum SaveDurability {
    Durable,
    Unconfirmed {
        error: String,
    },
    Recovery {
        error: String,
        authority: RecoveryAuthority,
    },
}

/// Keep the actual cleanup authority until the window has accepted it, even
/// when the logical document or request is already stale.
#[derive(Debug, Clone)]
pub struct RetainedSaveOutcome {
    outcome: SaveOutcome,
    recovery: Option<RecoveryAuthority>,
    pub(crate) published_revision: Option<fs_safety::FileRevision>,
}
impl RetainedSaveOutcome {
    pub fn outcome(&self) -> &SaveOutcome {
        &self.outcome
    }
    pub fn recovery_authority(&self) -> Option<&RecoveryAuthority> {
        self.recovery.as_ref()
    }
    pub(crate) fn into_parts(self) -> (SaveOutcome, Option<RecoveryAuthority>) {
        (self.outcome, self.recovery)
    }
}
/// Settle an operation-owned bootstrap only after its leaf cleanup. Pending
/// leaf authority is carried by the bootstrap retry before the empty sibling
/// can be removed, preserving both custody phases in the window result.
pub(crate) fn finish_context(
    context: &FilesystemRecoveryContext,
    result: Result<RetainedSaveOutcome, RetainedSaveError>,
) -> Result<RetainedSaveOutcome, RetainedSaveError> {
    let leaf = match &result {
        Ok(outcome) => outcome.recovery_authority(),
        Err(error) => error.recovery_authority(),
    }
    .cloned();
    let authority = context.finish(leaf);
    let mut warnings = context.take_directory_warnings();
    if authority.is_some() {
        warnings.push(
            "Private recovery parent cleanup remains pending; directory durability is unconfirmed"
                .into(),
        );
    }
    if warnings.is_empty() && authority.is_none() {
        return result;
    }
    let warning = warnings.join("; ");
    match result {
        Ok(mut outcome) => {
            if !warning.is_empty()
                && let SaveOutcome::Saved { durability, .. } = &mut outcome.outcome
            {
                match durability {
                    super::SaveDurability::Durable => {
                        *durability = super::SaveDurability::Unconfirmed { error: warning }
                    }
                    super::SaveDurability::Unconfirmed { error } => {
                        error.push_str("; ");
                        error.push_str(&warning);
                    }
                }
            }
            if let Some(authority) = authority {
                outcome.recovery = Some(authority);
            }
            Ok(outcome)
        }
        Err(error) => {
            let authority = authority.or_else(|| error.recovery_authority().cloned());
            let message = if warning.is_empty() {
                error.to_string()
            } else {
                format!("{error}; {warning}")
            };
            match authority {
                Some(authority) => Err(RetainedSaveError::Recovery { message, authority }),
                None => Err(RetainedSaveError::Io(message)),
            }
        }
    }
}

/// Why a file isn't saved where the filesystem can't rename without the risk
/// of replacing an entry. Making do with links would not be safe: a newer
/// file could be removed along with the one being replaced.
const NO_SAFE_REPLACEMENT: &str = "This folder's filesystem can't guarantee that a save won't \
    replace a newer version of the file; some network folders and older ZFS can't. Nothing was \
    written, and your text is still here. Copy it and save it with another editor, or work on a \
    copy of the project on a local disk.";

fn io_error(error: impl std::fmt::Display) -> FileIoError {
    FileIoError::Io(error.to_string())
}
fn resolve_error(error: ResolveError) -> FileIoError {
    io_error(error)
}

/// The blocking worker supplies the ORIGINAL read root and a real local
/// qualified context: outside placement or Save-only actual-parent
/// custody. No path recapture or unprotected fallback exists.
pub(crate) fn save_file_at(
    root: &Root,
    relative_path: &Path,
    text: &str,
    expected_disk_hash: blake3::Hash,
    overwrite: bool,
    context: &FilesystemRecoveryContext,
) -> Result<RetainedSaveOutcome, RetainedSaveError> {
    save_file_with_hooks(
        root,
        relative_path,
        text,
        expected_disk_hash,
        overwrite,
        context,
        || Ok(()),
        fs_safety::sync_directory,
    )
}

/// Whether nothing is at `relative_path` beneath the original read root, so
/// that a save which failed can be answered by [`recreate_file_at`].
pub(crate) fn target_is_missing(root: &Root, relative_path: &Path) -> bool {
    root.is_current()
        && fs_safety::metadata_beneath(root, relative_path).is_err_and(|error| error.is_not_found())
}

/// Whether the save target's own permissions let nobody write it. A save
/// replaces the file rather than writing into it, which those permissions
/// would not stop, so the reader is asked first.
pub(crate) fn write_protected(root: &Root, relative_path: &Path) -> bool {
    fs_safety::metadata_beneath(root, relative_path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().readonly())
}

/// Whether the save target has other names. Replacing one of them changes the
/// file's version under a save of another, so they are saved one by one.
pub(crate) fn hard_linked(root: &Root, relative_path: &Path) -> bool {
    fs_safety::metadata_beneath(root, relative_path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.nlink() > 1)
}

/// The hash of what is at `relative_path` now, unless it is no file the
/// editor would open.
pub(crate) fn content_hash(root: &Root, relative_path: &Path) -> Option<blake3::Hash> {
    let mut file = fs_safety::open_beneath(root, relative_path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let bytes = fs_safety::read_bounded(&mut file, MAX_EDITABLE_FILE_BYTES).ok()?;
    Some(blake3::hash(&bytes))
}

/// Creates the save target again after it was deleted, with the folders
/// above it that went with it. `executable` holds the bits of the mode it
/// had that let it run; the rest are a new file's.
///
/// Nothing is replaced, so there is no earlier content to take recovery
/// custody of: a file that has appeared at the path meanwhile is a conflict,
/// and stays as it is.
pub(crate) fn recreate_file_at(
    root: &Root,
    relative_path: &Path,
    text: &str,
    executable: u32,
) -> Result<RetainedSaveOutcome, RetainedSaveError> {
    let _protection = crate::worktree_cleanup::protect(root.path()).map_err(io_error)?;
    validate_repo_path(relative_path).map_err(io_error)?;
    if text.len() as u64 > MAX_EDITABLE_FILE_BYTES {
        return Err(io_error(TOO_LARGE));
    }
    if !root.is_current() {
        return Err(io_error(
            "The folder this file was opened from no longer exists, so the file can't be created again there.",
        ));
    }
    let parent = create_parents(root, relative_path).map_err(io_error)?;
    let name = relative_path
        .file_name()
        .expect("a validated path has a final name");
    let (mut temporary, temporary_name) =
        fs_safety::create_temporary_in(&parent, 0o666 | (executable & 0o111))
            .map_err(resolve_error)?;
    let published = temporary
        .write_all(text.as_bytes())
        .and_then(|()| temporary.sync_all())
        .map_err(|error| ResolveError::io(&parent.path().join(name), &error))
        .and_then(|()| fs_safety::publish_new_between(&parent, &temporary_name, &parent, name));
    if let Err(error) = published {
        let cleanup = fs_safety::unlink_within(&parent, &temporary_name);
        if error.is_already_exists()
            && cleanup.is_ok()
            && let Ok(mut file) = fs_safety::open_beneath(&parent, Path::new(name))
            && let Ok(bytes) = fs_safety::read_bounded(&mut file, MAX_EDITABLE_FILE_BYTES)
        {
            return Ok(RetainedSaveOutcome {
                outcome: SaveOutcome::Conflict {
                    disk_hash: blake3::hash(&bytes),
                },
                recovery: None,
                published_revision: None,
            });
        }
        return Err(io_error(match cleanup {
            Ok(()) if error.lacks_exclusive_rename() => NO_SAFE_REPLACEMENT.to_owned(),
            Ok(()) => error.to_string(),
            Err(cleanup) => format!("{error}; could not remove partial save: {cleanup}"),
        }));
    }
    Ok(RetainedSaveOutcome {
        outcome: SaveOutcome::Saved {
            content_hash: blake3::hash(text.as_bytes()),
            durability: match fs_safety::sync_directory(&parent) {
                Ok(()) => super::SaveDurability::Durable,
                Err(error) => super::SaveDurability::Unconfirmed {
                    error: error.to_string(),
                },
            },
        },
        recovery: None,
        published_revision: fs_safety::FileRevision::of(&temporary).ok(),
    })
}

fn save_file_with_hooks(
    root: &Root,
    relative_path: &Path,
    text: &str,
    expected_disk_hash: blake3::Hash,
    overwrite: bool,
    context: &FilesystemRecoveryContext,
    before_publish: impl FnOnce() -> io::Result<()>,
    sync_parent: impl FnOnce(&Root) -> io::Result<()>,
) -> Result<RetainedSaveOutcome, RetainedSaveError> {
    save_file_with_read_hook(
        root,
        relative_path,
        text,
        expected_disk_hash,
        overwrite,
        context,
        || Ok(()),
        before_publish,
        sync_parent,
    )
}
fn save_file_with_read_hook(
    root: &Root,
    relative_path: &Path,
    text: &str,
    expected_disk_hash: blake3::Hash,
    overwrite: bool,
    context: &FilesystemRecoveryContext,
    after_read: impl FnOnce() -> io::Result<()>,
    before_publish: impl FnOnce() -> io::Result<()>,
    sync_parent: impl FnOnce(&Root) -> io::Result<()>,
) -> Result<RetainedSaveOutcome, RetainedSaveError> {
    save_file_with_pipeline_hooks(
        root,
        relative_path,
        text,
        expected_disk_hash,
        overwrite,
        context,
        after_read,
        before_publish,
        |_, _| Ok(()),
        sync_parent,
    )
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn save_file_with_cleanup_warning_at(
    root: &Root,
    relative_path: &Path,
    text: &str,
    expected_disk_hash: blake3::Hash,
    overwrite: bool,
    context: &FilesystemRecoveryContext,
    after_publish: impl FnOnce(&Root, &Root) -> io::Result<()>,
) -> Result<RetainedSaveOutcome, RetainedSaveError> {
    save_file_with_pipeline_hooks(
        root,
        relative_path,
        text,
        expected_disk_hash,
        overwrite,
        context,
        || Ok(()),
        || Ok(()),
        after_publish,
        |_| {
            Err(io::Error::other(
                "injected source-parent directory sync failure",
            ))
        },
    )
}

fn save_file_with_pipeline_hooks(
    root: &Root,
    relative_path: &Path,
    text: &str,
    expected_disk_hash: blake3::Hash,
    overwrite: bool,
    context: &FilesystemRecoveryContext,
    after_read: impl FnOnce() -> io::Result<()>,
    before_publish: impl FnOnce() -> io::Result<()>,
    after_publish: impl FnOnce(&Root, &Root) -> io::Result<()>,
    sync_parent: impl FnOnce(&Root) -> io::Result<()>,
) -> Result<RetainedSaveOutcome, RetainedSaveError> {
    validate_repo_path(relative_path).map_err(io_error)?;
    context.validate_for_source(root).map_err(io_error)?;
    let named = Root::open(root.path()).map_err(io_error)?;
    context.validate_for_source(&named).map_err(io_error)?;
    drop(named);
    if text.len() as u64 > MAX_EDITABLE_FILE_BYTES {
        return Err(io_error(TOO_LARGE));
    }
    let (parent, name) =
        fs_safety::open_parent_beneath(root, relative_path).map_err(resolve_error)?;
    context
        .validate_save_parent(&parent, relative_path, &name)
        .map_err(io_error)?;
    let name = Path::new(&name);
    let listed = fs_safety::metadata_beneath(&parent, name).map_err(resolve_error)?;
    if !listed.is_file() {
        return Err(io_error("The save target is no longer a regular file"));
    }
    let mut destination = fs_safety::open_beneath(&parent, name).map_err(resolve_error)?;
    let metadata = destination.metadata().map_err(io_error)?;
    if !same_file(&listed, &metadata) {
        return Err(changed());
    }
    if !overwrite {
        let bytes =
            fs_safety::read_bounded(&mut destination, MAX_EDITABLE_FILE_BYTES).map_err(io_error)?;
        let disk_hash = blake3::hash(&bytes);
        if disk_hash != expected_disk_hash {
            return Ok(RetainedSaveOutcome {
                outcome: SaveOutcome::Conflict { disk_hash },
                recovery: None,
                published_revision: None,
            });
        }
    }
    after_read().map_err(io_error)?;
    let baseline = SaveBaseline::capture(&destination, (!overwrite).then_some(expected_disk_hash))?;
    // The policy captured before hashing must still be the coherent baseline;
    // otherwise an intervening chmod could be accepted and then overwritten.
    baseline.ensure_initial(&metadata)?;
    validate_target_parent(root, relative_path, &parent).map_err(io_error)?;
    let (durability, published_revision) = publish_with_hooks(
        &parent,
        name,
        &destination,
        text.as_bytes(),
        metadata.permissions(),
        &baseline,
        context,
        || {
            before_publish()?;
            let named = Root::open(root.path())?;
            context.validate_for_source(&named)?;
            validate_target_parent(root, relative_path, &parent)
        },
        |parent, _| validate_target_parent(root, relative_path, parent),
        after_publish,
        sync_parent,
    )?;
    let (durability, recovery) = match durability {
        SaveDurability::Durable => (super::SaveDurability::Durable, None),
        SaveDurability::Unconfirmed { error } => {
            (super::SaveDurability::Unconfirmed { error }, None)
        }
        SaveDurability::Recovery { error, authority } => (
            super::SaveDurability::Unconfirmed { error },
            Some(authority),
        ),
    };
    Ok(RetainedSaveOutcome {
        outcome: SaveOutcome::Saved {
            content_hash: blake3::hash(text.as_bytes()),
            durability,
        },
        recovery,
        published_revision,
    })
}

fn validate_target_parent(root: &Root, relative: &Path, parent: &Root) -> io::Result<()> {
    let (named_parent, _) = fs_safety::open_parent_beneath(root, relative)
        .map_err(|error| io::Error::other(error.to_string()))?;
    if fs_safety::recovery_directory_stamp(&named_parent)?
        != fs_safety::recovery_directory_stamp(parent)?
    {
        return Err(io::Error::other(
            "The original save parent moved outside the selected path",
        ));
    }
    Ok(())
}

use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    os::unix::fs::{MetadataExt, PermissionsExt},
};

fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    a.is_file() && b.is_file() && a.dev() == b.dev() && a.ino() == b.ino()
}

fn stable_version(m: &fs::Metadata) -> (u64, u32, u32, u32, i64, i64) {
    (
        m.len(),
        m.mode(),
        m.uid(),
        m.gid(),
        m.mtime(),
        m.mtime_nsec(),
    )
}
fn full_version(m: &fs::Metadata) -> ((u64, u32, u32, u32, i64, i64), i64, i64) {
    (stable_version(m), m.ctime(), m.ctime_nsec())
}

struct SaveBaseline {
    metadata: fs::Metadata,
    attributes: BTreeMap<OsString, Vec<u8>>,
    hash: blake3::Hash,
    hash_limit: u64,
}
impl SaveBaseline {
    fn capture(file: &File, hash: Option<blake3::Hash>) -> Result<Self, FileIoError> {
        let metadata = file.metadata().map_err(io_error)?;
        if metadata.len() > MAX_EDITABLE_FILE_BYTES {
            return Err(io_error(
                "The current save target exceeds the editable file size limit; reopen or reduce it before overwriting.",
            ));
        }
        let attributes = fs_safety::content_attributes(file).map_err(io_error)?;
        // Forced Save ignores the old loaded hash, not a concurrent writer.
        // Capture the current descriptor's coherent bytes within the same
        // finite read budget used by ordinary editor file loading.
        let hash_limit = MAX_EDITABLE_FILE_BYTES;
        let hash = match hash {
            Some(hash) => hash,
            None => hash_file(file, hash_limit)
                .map_err(io_error)?
                .ok_or_else(changed)?,
        };
        let after = file.metadata().map_err(io_error)?;
        if !same_file(&metadata, &after) || full_version(&metadata) != full_version(&after) {
            return Err(changed());
        }
        Ok(Self {
            metadata,
            attributes,
            hash,
            hash_limit,
        })
    }
    fn ensure_initial(&self, metadata: &fs::Metadata) -> Result<(), FileIoError> {
        if !same_file(&self.metadata, metadata)
            || full_version(&self.metadata) != full_version(metadata)
        {
            return Err(changed());
        }
        Ok(())
    }
    fn verify(&self, file: &File, renamed: bool) -> Result<(), FileIoError> {
        if self.matches(file, renamed).map_err(io_error)? {
            Ok(())
        } else {
            Err(changed())
        }
    }
    /// Whether `file` is the one captured, still as it was, or why it couldn't
    /// be read to tell.
    fn matches(&self, file: &File, renamed: bool) -> io::Result<bool> {
        #[cfg(test)]
        if FAIL_COMPARISON.with(|flag| flag.replace(false)) {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
        let before = file.metadata()?;
        if !same_file(&self.metadata, &before)
            || stable_version(&self.metadata) != stable_version(&before)
            || (!renamed && full_version(&self.metadata) != full_version(&before))
        {
            return Ok(false);
        }
        Ok(fs_safety::content_attributes(file)? == self.attributes
            && hash_file(file, self.hash_limit)? == Some(self.hash)
            && full_version(&before) == full_version(&file.metadata()?))
    }
}
#[cfg(test)]
std::thread_local! {
    static FAIL_COMPARISON: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
/// The hash of what `file` holds, unless that is more than `limit` bytes.
fn hash_file(file: &File, limit: u64) -> io::Result<Option<blake3::Hash>> {
    let mut reader = file.try_clone()?;
    reader.rewind()?;
    let mut hasher = blake3::Hasher::new();
    let mut remaining = limit;
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let capacity = (remaining.min(buffer.len() as u64 - 1) + 1) as usize;
        let count = reader.read(&mut buffer[..capacity])?;
        if count == 0 {
            break;
        }
        if count as u64 > remaining {
            return Ok(None);
        }
        remaining -= count as u64;
        hasher.update(&buffer[..count]);
    }
    Ok(Some(hasher.finalize()))
}
fn changed() -> FileIoError {
    FileIoError::Io("The save target identity, contents or access metadata changed.".into())
}

fn directory_error(error: fs_safety::RecoveryDirectoryError) -> FileIoError {
    match error {
        fs_safety::RecoveryDirectoryError::Rejected(error)
            if error
                .get_ref()
                .and_then(|source| source.downcast_ref::<ResolveError>())
                .is_some_and(ResolveError::lacks_exclusive_rename) =>
        {
            io_error(NO_SAFE_REPLACEMENT)
        }
        fs_safety::RecoveryDirectoryError::Rejected(error) => io_error(error),
        fs_safety::RecoveryDirectoryError::Retained { cause, recovery } => FileIoError::Recovery {
            message: cause.to_string(),
            authority: recovery,
        },
    }
}

/// Owns the actual published private directory and its bounded recovery slot.
/// The receipt, rather than a diagnostic path, survives unresolved outcomes.
struct Holding {
    parent: Root,
    publication: fs_safety::DirectoryPublication,
    private_metadata: fs::Metadata,
    // Keep authenticated file identities alive with an unresolved holding.
    // This producer retains at most four file FDs plus the receipt's bounded
    // directory handles, below MAX_RECOVERY_DESCRIPTORS (16).
    files: Vec<File>,
    context: FilesystemRecoveryContext,
    // Native owners above close before their creation/private charge releases.
    slot: Option<RecoverySlot>,
    // Directory durability is an observation, separate from live namespace
    // and content custody. Only unresolved artifacts retain authority.
    directory_warnings: Vec<String>,
    /// Tells the next start of this folder, for as long as it is there.
    record: Option<left_behind::SaveRecord>,
}
impl Holding {
    fn create(
        parent: &Root,
        source: &File,
        context: &FilesystemRecoveryContext,
    ) -> Result<Self, FileIoError> {
        // These authenticated originals precede every factory effect. The
        // factory retains this WHOLE owner even if preparation/enrollment or
        // post-publication setup fails, using the SAME reserved context/slot.
        let owner = (
            parent.try_clone().map_err(io_error)?,
            source.try_clone().map_err(io_error)?,
        );
        let admission = context.reserve_directory().map_err(FileIoError::Io)?;
        let name = OsString::from(format!(".cagents-save-{}", uuid::Uuid::new_v4()));
        let (directory, preparation) = fs_safety::prepare_save_recovery_directory_with_owner(
            admission,
            &name,
            || false,
            owner,
        )
        .map_err(directory_error)?;
        let directory_warnings = match preparation {
            fs_safety::SavePreparationDurability::Confirmed => Vec::new(),
            fs_safety::SavePreparationDurability::Unconfirmed(error) => vec![format!(
                "private holding preparation durability unconfirmed: {error}"
            )],
        };
        let (publication, (parent, source), private_metadata, context, slot) =
            directory.into_parts();
        // The factory established actual owner-only700 on this retained inode
        // before returning. Use its receipt directly, without
        // another fallible descriptor clone or a fresh mode baseline.
        Ok(Self {
            parent,
            publication,
            private_metadata,
            context,
            slot: Some(slot),
            files: vec![source],
            directory_warnings,
            record: None,
        })
    }
    fn root(&self) -> &Root {
        self.publication.directory()
    }
    fn validate_payload(&self) -> io::Result<()> {
        fs_safety::verify_recovery_directory_private(self.root(), &self.private_metadata)?;
        self.context.validate_payload_root(self.root())?;
        fs_safety::verify_recovery_directory_private(self.root(), &self.private_metadata)
    }
    fn keep_file(&mut self, file: File) -> Result<File, FileIoError> {
        match file.try_clone() {
            Ok(retained) => {
                self.files.push(retained);
                Ok(file)
            }
            Err(error) => {
                // Even descriptor exhaustion must not drop the actual newly
                // created/acquired file before returning its recovery carrier.
                self.files.push(file);
                Err(io_error(error))
            }
        }
    }
    // All fallible authentication precedes the first writer release. The
    // caller drops its last local writer immediately after this succeeds.
    fn release_writer_pins(
        &mut self,
        writer: &File,
        readable: &File,
        baseline: &SaveBaseline,
    ) -> Result<(), FileIoError> {
        use std::os::fd::AsRawFd;
        self.validate_payload().map_err(io_error)?;
        let flags = unsafe { libc::fcntl(readable.as_raw_fd(), libc::F_GETFL) };
        if flags < 0 {
            return Err(io_error(io::Error::last_os_error()));
        }
        if flags & libc::O_ACCMODE != libc::O_RDONLY {
            return Err(changed());
        }
        baseline.ensure_initial(&writer.metadata().map_err(io_error)?)?;
        baseline.verify(readable, false)?;
        let mut release = Vec::new();
        for (index, file) in self.files.iter().enumerate() {
            let metadata = file.metadata().map_err(io_error)?;
            if same_file(&baseline.metadata, &metadata) {
                baseline.ensure_initial(&metadata)?;
                let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
                if flags < 0 {
                    return Err(io_error(io::Error::last_os_error()));
                }
                if flags & libc::O_ACCMODE != libc::O_RDONLY {
                    release.push(index);
                }
            }
        }
        baseline.ensure_initial(&writer.metadata().map_err(io_error)?)?;
        // The already-retained readable pin keeps this SAME authenticated
        // inode alive; no named content/version baseline is recaptured.
        for index in release.into_iter().rev() {
            self.files.remove(index);
        }
        Ok(())
    }
    fn remove_empty(&mut self, _parent: &Root) -> Result<(), FileIoError> {
        if !self.publication.is_removed() {
            self.validate_payload().map_err(io_error)?;
            self.publication.cleanup_empty().map_err(resolve_error)?;
        } else {
            self.context.placement().validate().map_err(io_error)?;
        }
        if let Err(error) = sync_cleanup_parent(self.context.placement().directory()) {
            self.directory_warnings
                .push(format!("removed holding durability unconfirmed: {error}"));
        }
        Ok(())
    }
    fn retain(mut self) -> RecoveryAuthority {
        let description = self.location();
        let slot = self
            .slot
            .take()
            .expect("a holding reserves recovery capacity before creation");
        // A method receiver deliberately captures the WHOLE owned state.
        // Disjoint-field closure capture must not drop authenticated file FDs.
        slot.retain(description, move || self.retry_cleanup())
    }
    fn retry_cleanup(&mut self) -> Result<(), String> {
        if !self.publication.is_removed() {
            self.validate_payload().map_err(|error| error.to_string())?;
            self.publication
                .resolve_recovery()
                .map_err(|error| error.to_string())?;
            // Unknown private contents remain retained for explicit resolution.
            self.publication
                .cleanup_empty()
                .map_err(|error| error.to_string())?;
        }
        // At this point the exact receipt has removed the holding and no
        // namespace/content work remains. Failed directory sync is honest
        // durability uncertainty, not perpetual live recovery authority.
        if let Err(error) = fs_safety::sync_directory(self.context.placement().directory()) {
            tracing::warn!(%error, "Save recovery namespace is removed but directory durability is unconfirmed");
            self.directory_warnings
                .push(format!("removed holding durability unconfirmed: {error}"));
        }
        if let Err(error) = fs_safety::sync_directory(&self.parent) {
            tracing::warn!(%error, "Save recovery content is settled but source directory durability is unconfirmed");
            self.directory_warnings
                .push(format!("source directory durability unconfirmed: {error}"));
        }
        self.forget_record();
        Ok(())
    }
    /// Once the folder is gone.
    fn forget_record(&mut self) {
        if let Some(record) = self.record.take() {
            record.forget();
        }
    }
    fn location(&self) -> String {
        format!(
            "the held private directory originally named {}",
            self.root().path().display()
        )
    }
}

// Only the holding-removal durability boundary is injected in tests. Ordinary
// source-parent Saved(Unconfirmed) handling remains independent.
fn sync_cleanup_parent(parent: &Root) -> io::Result<()> {
    #[cfg(test)]
    if FAIL_CLEANUP_PARENT_SYNC.with(|flag| flag.replace(false)) {
        return Err(io::Error::other(
            "injected outside holding parent sync failure",
        ));
    }
    fs_safety::sync_directory(parent)
}
#[cfg(test)]
std::thread_local! {
    static FAIL_CLEANUP_PARENT_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn sync_acquired_directory(directory: &Root) -> io::Result<()> {
    #[cfg(test)]
    if FAIL_ACQUIRED_DIRECTORY_SYNC.with(|flag| flag.replace(false)) {
        return Err(io::Error::other("injected acquired directory sync failure"));
    }
    fs_safety::sync_directory(directory)
}
#[cfg(test)]
std::thread_local! {
    static FAIL_ACQUIRED_DIRECTORY_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The replacement is prepared privately, then takes the name as the module
/// says. Publication and error restoration never remove an entry another
/// writer installed at the destination.
fn publish_with_hooks(
    parent: &Root,
    name: &Path,
    destination: &File,
    bytes: &[u8],
    permissions: Permissions,
    baseline: &SaveBaseline,
    context: &FilesystemRecoveryContext,
    before_publish: impl FnOnce() -> io::Result<()>,
    after_acquire: impl FnOnce(&Root, &Root) -> io::Result<()>,
    after_publish: impl FnOnce(&Root, &Root) -> io::Result<()>,
    sync_parent: impl FnOnce(&Root) -> io::Result<()>,
) -> Result<(SaveDurability, Option<fs_safety::FileRevision>), FileIoError> {
    let mut holding = Holding::create(parent, destination, context)?;
    let mut published_revision = None;
    let result = publish_in_holding(
        &mut holding,
        parent,
        name,
        destination,
        bytes,
        permissions,
        baseline,
        before_publish,
        after_acquire,
        after_publish,
        sync_parent,
        &mut published_revision,
    );
    let result = with_directory_warnings(result, std::mem::take(&mut holding.directory_warnings));
    if holding.publication.is_removed() {
        holding.forget_record();
        return result.map(|durability| (durability, published_revision));
    }
    // Publication cleanup may have acquired an unexpected entry. Preserve the
    // live receipt through the exact caller result, never only its old spelling.
    let authority = holding.retain();
    let durability = match result {
        Err(error) => {
            let authority = if let Some(previous) = error.recovery_authority() {
                authority.combine(previous.clone())
            } else {
                authority
            };
            Err(FileIoError::Recovery {
                message: error.to_string(),
                authority,
            })
        }
        Ok(SaveDurability::Durable) => Ok(SaveDurability::Recovery {
            error: "Save completed, but private recovery cleanup remains unresolved.".into(),
            authority,
        }),
        Ok(SaveDurability::Unconfirmed { error }) => {
            Ok(SaveDurability::Recovery { error, authority })
        }
        Ok(SaveDurability::Recovery {
            error,
            authority: previous,
        }) => Ok(SaveDurability::Recovery {
            error,
            authority: authority.combine(previous),
        }),
    }?;
    Ok((durability, published_revision))
}

fn publish_in_holding(
    holding: &mut Holding,
    parent: &Root,
    name: &Path,
    destination: &File,
    bytes: &[u8],
    permissions: Permissions,
    baseline: &SaveBaseline,
    before_publish: impl FnOnce() -> io::Result<()>,
    after_acquire: impl FnOnce(&Root, &Root) -> io::Result<()>,
    after_publish: impl FnOnce(&Root, &Root) -> io::Result<()>,
    sync_parent: impl FnOnce(&Root) -> io::Result<()>,
    published_revision: &mut Option<fs_safety::FileRevision>,
) -> Result<SaveDurability, FileIoError> {
    holding.validate_payload().map_err(io_error)?;
    let (temporary, temporary_name) = match fs_safety::create_temporary_in(holding.root(), 0o600) {
        Ok(value) => value,
        Err(error) => {
            let cleanup = holding.remove_empty(parent);
            return Err(append_cleanup(resolve_error(error), cleanup));
        }
    };
    // Pin the actual O_WRONLY created inode before ownership/ACL/write/sync or
    // readable-open can fail. Never depend on later successful preparation.
    let mut temporary = holding.keep_file(temporary)?;
    let new = blake3::hash(bytes);
    // Before the text goes in, so that a stop can't leave any unrecorded.
    holding.record =
        left_behind::SaveRecord::keep(holding, parent, name, &temporary_name, baseline.hash, new);
    let mut temporary_baseline = None;
    let mut readable_temporary = None;
    let prepare = (|| {
        // Establish and pin read access on the exact empty creator BEFORE
        // archived ownership/mode/ACL can remove owner read (0111 or000).
        let created = temporary.metadata().map_err(io_error)?;
        if !created.is_file() || created.uid() != unsafe { libc::geteuid() } || created.len() != 0 {
            return Err(changed());
        }
        temporary
            .set_permissions(Permissions::from_mode(0o600))
            .map_err(io_error)?;
        let ready = temporary.metadata().map_err(io_error)?;
        if !same_file(&created, &ready)
            || (ready.uid(), ready.gid(), ready.len(), ready.mode() & 0o7777)
                != (created.uid(), created.gid(), 0, 0o600)
        {
            return Err(changed());
        }
        holding.validate_payload().map_err(io_error)?;
        let readable = fs_safety::open_beneath(holding.root(), Path::new(&temporary_name))
            .map_err(resolve_error)?;
        let readable = holding.keep_file(readable)?;
        readable_temporary = Some(readable);
        let opened = readable_temporary
            .as_ref()
            .unwrap()
            .metadata()
            .map_err(io_error)?;
        if !same_file(&ready, &opened)
            || full_version(&ready) != full_version(&opened)
            || full_version(&ready) != full_version(&temporary.metadata().map_err(io_error)?)
        {
            return Err(changed());
        }
        fs_safety::copy_ownership(destination, &temporary).map_err(io_error)?;
        fs_safety::copy_access_acl(destination, &temporary).map_err(io_error)?;
        holding.validate_payload().map_err(io_error)?;
        temporary.write_all(bytes).map_err(io_error)?;
        holding.validate_payload().map_err(io_error)?;
        temporary.set_permissions(permissions).map_err(io_error)?;
        fs_safety::copy_access_acl(destination, &temporary).map_err(io_error)?;
        let lost = fs_safety::copy_extended_attributes(destination, &temporary);
        temporary.sync_all().map_err(io_error)?;
        // Reverify the SAME early read pin after the known policy changes;
        // never reopen/adopt bytes after mode000 or execute-only restoration.
        let readable = readable_temporary
            .as_ref()
            .expect("early authenticated read pin");
        let written = temporary.metadata().map_err(io_error)?;
        let opened = readable.metadata().map_err(io_error)?;
        if !same_file(&written, &opened) || full_version(&written) != full_version(&opened) {
            return Err(changed());
        }
        let mut prepared = SaveBaseline::capture(readable, Some(new))?;
        prepared.hash_limit = bytes.len() as u64;
        prepared.verify(readable, false)?;
        temporary_baseline = Some(prepared);
        before_publish().map_err(io_error)?;
        // This coherency check is supplementary: the atomic rename below,
        // followed by verification of what it ACTUALLY moved, owns the name.
        baseline.verify(destination, false)?;
        Ok(lost)
    })();
    let lost = match prepare {
        Ok(lost) => lost,
        Err(error) => {
            return Err(clean_before_acquire(
                parent,
                holding,
                &temporary_name,
                readable_temporary.as_ref().unwrap_or(&temporary),
                temporary_baseline.as_ref(),
                error,
            ));
        }
    };
    if let Err(error) = holding.release_writer_pins(
        &temporary,
        readable_temporary
            .as_ref()
            .expect("authenticated readable temporary"),
        temporary_baseline
            .as_ref()
            .expect("authenticated temporary baseline"),
    ) {
        return Err(clean_before_acquire(
            parent,
            holding,
            &temporary_name,
            readable_temporary.as_ref().unwrap_or(&temporary),
            temporary_baseline.as_ref(),
            error,
        ));
    }
    // Dropping a duplicate does not downgrade it: close BOTH the retained and
    // local O_WRONLY owners before publishing an executable pathname.
    drop(temporary);
    let temporary = readable_temporary
        .take()
        .expect("authenticated read-only custody");
    let temporary_baseline = temporary_baseline.expect("authenticated temporary baseline");
    if let Err(error) = holding.validate_payload() {
        return Err(clean_before_acquire(
            parent,
            holding,
            &temporary_name,
            &temporary,
            Some(&temporary_baseline),
            io_error(error),
        ));
    }
    let replacement = Replacement {
        name: &temporary_name,
        file: &temporary,
        baseline: &temporary_baseline,
    };
    reached(Step::Exchange);
    let displaced = match fs_safety::exchange_between(
        parent,
        name.as_os_str(),
        holding.root(),
        &temporary_name,
    ) {
        Ok(()) => {
            reached(Step::Exchanged);
            match verify_exchanged(
                holding,
                parent,
                &replacement,
                destination,
                baseline,
                after_acquire,
            ) {
                Ok(version) => Displaced::Original {
                    name: &temporary_name,
                    version,
                },
                Err(error) => undo_exchange(holding, parent, name, &replacement, error)?,
            }
        }
        Err(error) if fs_safety::lacks_exchange(&error) => {
            move_then_publish(holding, parent, name, &replacement, baseline, after_acquire)?
        }
        Err(error) => {
            return Err(clean_before_acquire(
                parent,
                holding,
                &temporary_name,
                &temporary,
                Some(&temporary_baseline),
                resolve_error(ResolveError::io(&parent.path().join(name), &error)),
            ));
        }
    };
    // From here publication really succeeded. Every later failure is a saved
    // baseline with an explicit warning, including retained acquired contents.
    // Use the file we published, even if another writer already replaced its name.
    *published_revision = fs_safety::FileRevision::of(&temporary).ok();
    let mut warnings = Vec::new();
    if let Err(error) = after_publish(parent, holding.root()) {
        warnings.push(error.to_string());
    }
    // Before the original goes, so that a power cut can't leave neither.
    if let Err(error) = sync_parent(parent) {
        warnings.push(format!("replacement durability unconfirmed: {error}"));
    }
    match displaced {
        Displaced::Original {
            name: displaced,
            version,
        } => {
            let cleanup = (|| {
                let named = fs_safety::metadata_beneath(holding.root(), Path::new(displaced))
                    .map_err(resolve_error)?;
                let found = destination.metadata().map_err(io_error)?;
                if !same_file(&version, &named)
                    || full_version(&version) != full_version(&named)
                    || full_version(&version) != full_version(&found)
                    || !baseline.matches(destination, true).map_err(io_error)?
                {
                    return Err(FileIoError::Io(format!(
                        "{KEPT_ANOTHER_VERSION}: it was written to as it was replaced"
                    )));
                }
                holding.validate_payload().map_err(io_error)?;
                fs_safety::unlink_within(holding.root(), displaced).map_err(resolve_error)?;
                holding.remove_empty(parent)
            })();
            if let Err(error) = cleanup {
                warnings.push(format!(
                    "{error}; what was left is in {}; {SAVES_WAIT}",
                    holding.location()
                ));
            }
        }
        Displaced::Kept(why) => warnings.push(why),
    }
    for attribute in lost {
        tracing::warn!(path = %parent.path().join(name).display(), %attribute, "saved file did not receive one of its extended attributes");
    }
    if warnings.is_empty() {
        Ok(SaveDurability::Durable)
    } else {
        Ok(SaveDurability::Unconfirmed {
            error: warnings.join("; "),
        })
    }
}

/// The new text, prepared under `name` in the holding.
struct Replacement<'a> {
    name: &'a OsStr,
    file: &'a File,
    baseline: &'a SaveBaseline,
}
impl Replacement<'_> {
    /// Whether `name` in `directory` is the replacement, exactly as written.
    fn is_at(&self, directory: &Root, name: &OsStr) -> Result<bool, ResolveError> {
        let named = fs_safety::metadata_beneath(directory, Path::new(name))?;
        Ok(same_file(&named, &self.baseline.metadata)
            && self
                .baseline
                .matches(self.file, true)
                .map_err(|error| ResolveError::io(&directory.path().join(name), &error))?)
    }
}

/// What a published save left in the holding.
enum Displaced<'a> {
    /// The verified original, which is to be removed.
    Original {
        name: &'a OsStr,
        version: fs::Metadata,
    },
    /// Something the save couldn't accept, nor put back. It stays.
    Kept(String),
}

/// The points between which another program can act on the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// The replacement is about to take the name.
    Exchange,
    /// It has the name, and what it displaced isn't verified yet.
    Exchanged,
    /// The save is refused, and nothing is looked at yet.
    Refused,
    /// The name was seen to hold the replacement, which is about to leave it.
    Undo,
    /// The way back is done, and what came out isn't compared yet.
    Undone,
}
fn reached(step: Step) {
    #[cfg(test)]
    if let Some(mut probe) = AT_STEP.take() {
        probe(step);
        AT_STEP.set(Some(probe));
    }
    #[cfg(not(test))]
    let _ = step;
}
#[cfg(test)]
std::thread_local! {
    static AT_STEP: std::cell::RefCell<Option<Box<dyn FnMut(Step)>>> =
        const { std::cell::RefCell::new(None) };
}

/// Verifies that what the exchange displaced is the file the save was made
/// against, still as it was, and answers its version.
fn verify_exchanged(
    holding: &Holding,
    parent: &Root,
    replacement: &Replacement<'_>,
    destination: &File,
    baseline: &SaveBaseline,
    after_acquire: impl FnOnce(&Root, &Root) -> io::Result<()>,
) -> Result<fs::Metadata, FileIoError> {
    after_acquire(parent, holding.root()).map_err(io_error)?;
    let displaced = fs_safety::metadata_beneath(holding.root(), Path::new(replacement.name))
        .map_err(resolve_error)?;
    if !same_file(&displaced, &baseline.metadata) {
        return Err(changed());
    }
    baseline.verify(destination, true)?;
    destination.metadata().map_err(io_error)
}

/// What a version kept in the holding asks of the person: the window refuses to
/// save there until Retry file recovery finds the holding empty.
const SAVES_WAIT: &str = "to save here again, move it out of there and choose Retry file recovery";

/// Gives the name back after an exchange that displaced something else than the
/// save was made against, or couldn't verify it. Answers the refusal, or what
/// was kept when the replacement has the name for good.
fn undo_exchange(
    holding: &mut Holding,
    parent: &Root,
    name: &Path,
    replacement: &Replacement<'_>,
    refusal: FileIoError,
) -> Result<Displaced<'static>, FileIoError> {
    let location = holding.location();
    let refused = |outcome: String| Err(FileIoError::Io(format!("{refusal}; {outcome}")));
    reached(Step::Refused);
    let undone = fs_safety::undo_exchange(
        parent,
        name.as_os_str(),
        holding.root(),
        replacement.name,
        |directory, entry| {
            let at_name = std::ptr::eq(directory, parent);
            if !at_name {
                reached(Step::Undone);
            }
            let found = replacement.is_at(directory, entry);
            if at_name && matches!(found, Ok(true)) {
                reached(Step::Undo);
            }
            found
        },
    );
    let replacement_left = match undone {
        fs_safety::UndoneExchange::Restored { replacement_left } => replacement_left,
        fs_safety::UndoneExchange::Newer { may_be_newer: true } => {
            return refused(format!(
                "other versions arrived meanwhile: one has the file's name, and another, which may be newer, is kept in {location}; {SAVES_WAIT}"
            ));
        }
        fs_safety::UndoneExchange::Unchecked {
            restored: false,
            error,
        } => {
            return refused(format!(
                "the file could not be checked after that ({error}), so it may hold your text, and what the save displaced is kept in {location}; {SAVES_WAIT}"
            ));
        }
        fs_safety::UndoneExchange::Unchecked {
            restored: true,
            error,
        } => {
            return refused(format!(
                "what the file held has its name again, and what the save took out could not be checked ({error}) and is kept in {location}; {SAVES_WAIT}"
            ));
        }
        fs_safety::UndoneExchange::Newer {
            may_be_newer: false,
        } => {
            return refused(format!(
                "a newer version has the file's name, and what the save displaced is kept in {location}; {SAVES_WAIT}"
            ));
        }
        fs_safety::UndoneExchange::Published(error) => {
            return Ok(Displaced::Kept(format!(
                "{KEPT_ANOTHER_VERSION} in {location}: {refusal}; the save could not be undone ({error}); {SAVES_WAIT}"
            )));
        }
        fs_safety::UndoneExchange::Stuck(error) => {
            return refused(format!(
                "another version could not be put back ({error}) and is kept in {location}; {SAVES_WAIT}"
            ));
        }
    };
    let mut message = "what the file held has its name again".to_owned();
    // Before the replacement goes, so that a power cut can't leave neither.
    if let Err(error) = fs_safety::sync_directory(parent) {
        message.push_str(&format!("; restoration durability unconfirmed: {error}"));
    }
    let cleanup = if replacement_left {
        fs_safety::unlink_within(holding.root(), replacement.name).map_err(resolve_error)
    } else {
        Ok(())
    };
    if let Err(error) = cleanup.and_then(|()| holding.remove_empty(parent)) {
        message.push_str(&format!("; {error}"));
    }
    refused(message)
}

/// Publishes where the filesystem can't exchange two names: moves the file to
/// the holding, verifies it there, and gives the free name to the replacement.
fn move_then_publish(
    holding: &mut Holding,
    parent: &Root,
    name: &Path,
    replacement: &Replacement<'_>,
    baseline: &SaveBaseline,
    after_acquire: impl FnOnce(&Root, &Root) -> io::Result<()>,
) -> Result<Displaced<'static>, FileIoError> {
    let previous = OsStr::new(left_behind::PREVIOUS);
    if let Err(error) =
        fs_safety::rename_new_between(parent, name.as_os_str(), holding.root(), previous)
    {
        return Err(clean_before_acquire(
            parent,
            holding,
            replacement.name,
            replacement.file,
            Some(replacement.baseline),
            resolve_error(error),
        ));
    }
    let acquired_identity = fs_safety::metadata_beneath(holding.root(), Path::new(previous));
    let verify: Result<fs::Metadata, FileIoError> = (|| {
        acquired_identity
            .as_ref()
            .map_err(|error| FileIoError::Io(error.to_string()))?;
        after_acquire(parent, holding.root()).map_err(io_error)?;
        let acquired =
            fs_safety::open_beneath(holding.root(), Path::new(previous)).map_err(resolve_error)?;
        let acquired = holding.keep_file(acquired)?;
        baseline.verify(&acquired, true)?;
        let acquired_version = acquired.metadata().map_err(io_error)?;
        // Directory confirmation affects crash durability, not the verified
        // live acquisition. Keep regular-file sync and every identity fence
        // strict while carrying this observation to the final Save warning.
        if let Err(error) = sync_acquired_directory(holding.root()) {
            holding.directory_warnings.push(format!(
                "acquired original directory durability unconfirmed: {error}"
            ));
        }
        verify_temporary(
            holding,
            replacement.name,
            replacement.file,
            Some(replacement.baseline),
        )?;
        holding.validate_payload().map_err(io_error)?;
        fs_safety::rename_new_between(holding.root(), replacement.name, parent, name.as_os_str())
            .map_err(resolve_error)?;
        Ok(acquired_version)
    })();
    let error = match verify {
        Ok(version) => {
            return Ok(Displaced::Original {
                name: previous,
                version,
            });
        }
        Err(error) => error,
    };
    let put_back = (|| {
        let first = acquired_identity
            .as_ref()
            .map_err(|error| FileIoError::Io(error.to_string()))?;
        let current = fs_safety::metadata_beneath(holding.root(), Path::new(previous))
            .map_err(resolve_error)?;
        if first.dev() != current.dev()
            || first.ino() != current.ino()
            || first.file_type() != current.file_type()
        {
            return Err(FileIoError::Io(
                "The acquired entry was replaced; unknown recovery entry retained.".into(),
            ));
        }
        holding.validate_payload().map_err(io_error)?;
        fs_safety::rename_new_between(holding.root(), previous, parent, name.as_os_str())
            .map_err(resolve_error)
    })();
    let cleanup_temp = remove_temporary(
        holding,
        replacement.name,
        replacement.file,
        Some(replacement.baseline),
    );
    let mut message = format!("{error}; ");
    match put_back {
        Ok(()) => {
            message.push_str("the acquired entry was restored without replacing newer work");
            if let Err(error) = fs_safety::sync_directory(parent) {
                message.push_str(&format!("; restoration durability unconfirmed: {error}"));
            }
            if let Err(error) = holding.remove_empty(parent) {
                message.push_str(&format!("; {error}"));
            }
        }
        Err(error) => message.push_str(&format!(
            "the recovery entry remains as previous in {}; destination left intact: {error}",
            holding.location()
        )),
    }
    if let Err(error) = cleanup_temp {
        message.push_str(&format!("; partial replacement cleanup failed: {error}"));
    }
    Err(FileIoError::Io(message))
}

fn with_directory_warnings(
    result: Result<SaveDurability, FileIoError>,
    warnings: Vec<String>,
) -> Result<SaveDurability, FileIoError> {
    if warnings.is_empty() {
        return result;
    }
    let warning = warnings.join("; ");
    match result {
        Ok(SaveDurability::Durable) => Ok(SaveDurability::Unconfirmed { error: warning }),
        Ok(SaveDurability::Unconfirmed { error }) => Ok(SaveDurability::Unconfirmed {
            error: format!("{error}; {warning}"),
        }),
        Ok(SaveDurability::Recovery { error, authority }) => Ok(SaveDurability::Recovery {
            error: format!("{error}; {warning}"),
            authority,
        }),
        Err(error) => {
            let message = format!("{error}; {warning}");
            match error.recovery_authority().cloned() {
                Some(authority) => Err(FileIoError::Recovery { message, authority }),
                None => Err(FileIoError::Io(message)),
            }
        }
    }
}

fn append_cleanup(error: FileIoError, cleanup: Result<(), FileIoError>) -> FileIoError {
    match cleanup {
        Ok(()) => error,
        Err(cleanup) => FileIoError::Io(format!("{error}; {cleanup}")),
    }
}
fn verify_temporary(
    holding: &Holding,
    name: &OsStr,
    file: &File,
    baseline: Option<&SaveBaseline>,
) -> Result<(), FileIoError> {
    let named =
        fs_safety::metadata_beneath(holding.root(), Path::new(name)).map_err(resolve_error)?;
    if !same_file(&named, &file.metadata().map_err(io_error)?) {
        return Err(FileIoError::Io(format!(
            "The partial replacement name changed; unknown entry preserved in {}.",
            holding.location()
        )));
    }
    if let Some(baseline) = baseline {
        baseline.verify(file, false)?;
    }
    Ok(())
}
fn remove_temporary(
    holding: &Holding,
    name: &OsStr,
    file: &File,
    baseline: Option<&SaveBaseline>,
) -> Result<(), FileIoError> {
    holding.validate_payload().map_err(io_error)?;
    verify_temporary(holding, name, file, baseline)?;
    fs_safety::unlink_within(holding.root(), name).map_err(resolve_error)
}
fn clean_before_acquire(
    parent: &Root,
    holding: &mut Holding,
    name: &OsStr,
    file: &File,
    baseline: Option<&SaveBaseline>,
    error: FileIoError,
) -> FileIoError {
    let cleanup =
        remove_temporary(holding, name, file, baseline).and_then(|()| holding.remove_empty(parent));
    append_cleanup(error, cleanup)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::filesystem_recovery_context::fixtures::{
        fixture_context, fixture_context_with_guard,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    #[test]
    fn the_size_refusal_names_the_limit() {
        let limit = format!("{} MiB,", MAX_EDITABLE_FILE_BYTES / (1024 * 1024));
        assert!(TOO_LARGE.contains(&limit), "{TOO_LARGE}");
    }

    struct ResetSync;
    impl Drop for ResetSync {
        fn drop(&mut self) {
            FAIL_CLEANUP_PARENT_SYNC.with(|flag| flag.set(false));
        }
    }
    struct Closed(Arc<AtomicBool>);
    impl Drop for Closed {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }
    fn fixture() -> (tempfile::TempDir, Root) {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("file"), b"base").unwrap();
        let root = Root::open(directory.path()).unwrap();
        (directory, root)
    }
    #[test]
    fn acquired_directory_sync_failure_still_publishes_with_explicit_warning() {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                FAIL_ACQUIRED_DIRECTORY_SYNC.with(|flag| flag.set(false));
            }
        }
        let (directory, root) = fixture();
        let context = fixture_context(&root).unwrap();
        // Only the two-step path takes the original from its name first.
        let _fault = fs_safety::fixture_no_exchange();
        FAIL_ACQUIRED_DIRECTORY_SYNC.with(|flag| flag.set(true));
        let _reset = Reset;
        let result = save_file_at(
            &root,
            Path::new("file"),
            "mine",
            blake3::hash(b"base"),
            false,
            &context,
        )
        .unwrap();
        assert!(!FAIL_ACQUIRED_DIRECTORY_SYNC.with(|flag| flag.get()));
        assert_eq!(fs::read(directory.path().join("file")).unwrap(), b"mine");
        assert!(result.recovery_authority().is_none());
        assert!(matches!(result.outcome(), SaveOutcome::Saved {
            durability: super::super::SaveDurability::Unconfirmed { error }, ..
        } if error.contains("acquired original directory durability unconfirmed")));
    }

    #[test]
    fn the_file_opens_and_is_whole_at_every_step_of_a_save() {
        let (directory, root) = fixture();
        let context = fixture_context(&root).unwrap();
        let path = directory.path().join("file");
        let destination = fs_safety::open_beneath(&root, Path::new("file")).unwrap();
        let baseline = SaveBaseline::capture(&destination, Some(blake3::hash(b"base"))).unwrap();
        let seen = std::cell::RefCell::new(Vec::new());
        let look = || -> io::Result<()> {
            seen.borrow_mut().push(fs::read_to_string(&path)?);
            Ok(())
        };
        let (durability, _) = publish_with_hooks(
            &root,
            Path::new("file"),
            &destination,
            b"mine",
            Permissions::from_mode(0o644),
            &baseline,
            &context,
            look,
            |_, _| look(),
            |_, _| look(),
            |_| look(),
        )
        .unwrap();
        assert!(matches!(durability, SaveDurability::Durable));
        assert_eq!(*seen.borrow(), ["base", "mine", "mine", "mine"]);
        assert!(left_in(&context).is_empty());
    }

    struct AtStep;
    impl Drop for AtStep {
        fn drop(&mut self) {
            AT_STEP.set(None);
        }
    }
    /// Runs `probe` at every step of this thread's saves until dropped.
    fn at_step(probe: impl FnMut(Step) + 'static) -> AtStep {
        AT_STEP.set(Some(Box::new(probe)));
        AtStep
    }
    /// The text of every file saves have left in their private folders.
    fn left_in(context: &FilesystemRecoveryContext) -> Vec<String> {
        fs::read_dir(context.placement().directory().path())
            .unwrap()
            .flat_map(|holding| fs::read_dir(holding.unwrap().path()).unwrap())
            .map(|file| fs::read_to_string(file.unwrap().path()).unwrap())
            .collect()
    }

    /// What another program does to the file at one step of a save.
    #[derive(Debug, Clone, Copy)]
    enum Other {
        Replaces(&'static str),
        WritesInPlace(&'static str),
        Deletes,
    }
    impl Other {
        fn act(self, path: &Path) {
            match self {
                Self::Replaces(text) => {
                    let staged = path.with_file_name("staged");
                    fs::write(&staged, text).unwrap();
                    fs::rename(staged, path).unwrap();
                }
                Self::WritesInPlace(text) => fs::write(path, text).unwrap(),
                Self::Deletes => fs::remove_file(path).unwrap(),
            }
        }
    }

    #[test]
    fn another_programs_version_is_never_lost_whenever_it_arrives() {
        use Other::{Deletes, Replaces, WritesInPlace};
        /// What others do, whether it is saved, what the file holds then, and
        /// what stays in the private folder.
        type Case = (
            &'static [(Step, Other)],
            bool,
            Option<&'static str>,
            &'static [&'static str],
        );
        const NEWER: (Step, Other) = (Step::Exchange, Replaces("newer"));
        let cases: [Case; 13] = [
            (&[NEWER], false, Some("newer"), &[]),
            (
                &[(Step::Exchange, WritesInPlace("newer"))],
                false,
                Some("newer"),
                &[],
            ),
            (&[(Step::Exchange, Deletes)], false, None, &[]),
            (
                &[(Step::Exchange, Deletes), NEWER],
                false,
                Some("newer"),
                &[],
            ),
            (
                &[(Step::Exchanged, Replaces("newest"))],
                true,
                Some("newest"),
                &[],
            ),
            (&[(Step::Exchanged, Deletes)], true, None, &[]),
            (
                &[NEWER, (Step::Refused, Replaces("newest"))],
                false,
                Some("newest"),
                &["newer"],
            ),
            (
                &[NEWER, (Step::Refused, WritesInPlace("newest"))],
                false,
                Some("newest"),
                &["newer"],
            ),
            (
                &[NEWER, (Step::Refused, Deletes)],
                false,
                Some("newer"),
                &[],
            ),
            (
                &[NEWER, (Step::Undo, Replaces("newest"))],
                false,
                Some("newest"),
                &["newer"],
            ),
            (
                &[NEWER, (Step::Undo, WritesInPlace("newest"))],
                false,
                Some("newest"),
                &["newer"],
            ),
            (&[NEWER, (Step::Undo, Deletes)], false, Some("newer"), &[]),
            (
                &[
                    NEWER,
                    (Step::Undo, Deletes),
                    (Step::Undo, Replaces("newest")),
                ],
                false,
                Some("newest"),
                &["newer"],
            ),
        ];
        for (others, saved, held, left) in cases {
            let (directory, root) = fixture();
            let context = fixture_context(&root).unwrap();
            let path = directory.path().join("file");
            let (at, others_then) = (path.clone(), others.to_vec());
            let _probe = at_step(move |step| {
                assert!(fs::read(&at).is_ok(), "the file is missing at {step:?}");
                for (_, other) in others_then.iter().filter(|(when, _)| *when == step) {
                    other.act(&at);
                }
            });
            let result = save_file_at(
                &root,
                Path::new("file"),
                "mine",
                blake3::hash(b"base"),
                false,
                &context,
            );
            assert_eq!(result.is_ok(), saved, "{others:?}: {result:?}");
            assert_eq!(
                fs::read_to_string(&path).ok().as_deref(),
                held,
                "{others:?}"
            );
            assert_eq!(left_in(&context), left, "{others:?}");
            let kept = match &result {
                Ok(outcome) => outcome.recovery_authority().is_some(),
                Err(error) => error.recovery_authority().is_some(),
            };
            assert_eq!(kept, !left.is_empty(), "{others:?}");
        }
    }

    #[test]
    fn a_version_overtaken_on_the_way_back_is_told_as_maybe_the_newest() {
        let (directory, root) = fixture();
        let context = fixture_context(&root).unwrap();
        let path = directory.path().join("file");
        let at = path.clone();
        let _probe = at_step(move |step| match step {
            Step::Exchange => Other::Replaces("newer").act(&at),
            Step::Undo => Other::Replaces("newest").act(&at),
            Step::Undone => Other::Replaces("last").act(&at),
            Step::Exchanged | Step::Refused => {}
        });
        let error = save_file_at(
            &root,
            Path::new("file"),
            "mine",
            blake3::hash(b"base"),
            false,
            &context,
        )
        .unwrap_err();
        assert!(error.to_string().contains("may be newer"), "{error}");
        assert!(error.recovery_authority().is_some());
        assert_eq!(fs::read(&path).unwrap(), b"newest");
        assert_eq!(left_in(&context), ["last"]);
    }

    /// A file that can't be read isn't one somebody else wrote.
    #[test]
    fn a_failed_read_on_the_way_back_moves_nothing_and_says_so() {
        for (failing, held, left, said) in [
            (Step::Refused, "mine", "newer", "it may hold your text"),
            (Step::Undone, "newer", "mine", "has its name again"),
        ] {
            let (directory, root) = fixture();
            let context = fixture_context(&root).unwrap();
            let path = directory.path().join("file");
            let at = path.clone();
            let _probe = at_step(move |step| {
                if step == Step::Exchange {
                    Other::Replaces("newer").act(&at);
                }
                if step == failing {
                    FAIL_COMPARISON.with(|flag| flag.set(true));
                }
            });
            let error = save_file_at(
                &root,
                Path::new("file"),
                "mine",
                blake3::hash(b"base"),
                false,
                &context,
            )
            .unwrap_err();
            let message = error.to_string();
            assert!(message.contains("could not be checked"), "{message}");
            assert!(message.contains(said), "{message}");
            assert!(error.recovery_authority().is_some());
            assert_eq!(fs::read_to_string(&path).unwrap(), held);
            assert_eq!(left_in(&context), [left]);
        }
    }

    #[test]
    fn a_link_put_at_the_name_gets_it_back() {
        let (directory, root) = fixture();
        let context = fixture_context(&root).unwrap();
        let path = directory.path().join("file");
        let target = directory.path().join("target");
        fs::write(&target, "theirs").unwrap();
        let at = path.clone();
        let _probe = at_step(move |step| {
            if step == Step::Exchange {
                fs::remove_file(&at).unwrap();
                std::os::unix::fs::symlink("target", &at).unwrap();
            }
        });
        let result = save_file_at(
            &root,
            Path::new("file"),
            "mine",
            blake3::hash(b"base"),
            false,
            &context,
        );
        assert!(result.is_err());
        assert_eq!(fs::read_link(&path).unwrap(), Path::new("target"));
        assert_eq!(fs::read(&target).unwrap(), b"theirs");
        assert!(left_in(&context).is_empty());
    }

    /// The program that has the file open keeps writing into it.
    #[test]
    fn a_write_into_the_displaced_file_gets_the_name_back() {
        let (directory, root) = fixture();
        let context = fixture_context(&root).unwrap();
        let path = directory.path().join("file");
        let mut open = File::options().append(true).open(&path).unwrap();
        let _probe = at_step(move |step| {
            if step == Step::Exchanged {
                open.write_all(b" and more").unwrap();
            }
        });
        let result = save_file_at(
            &root,
            Path::new("file"),
            "mine",
            blake3::hash(b"base"),
            false,
            &context,
        );
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"base and more");
        assert!(left_in(&context).is_empty());
    }

    #[test]
    fn a_folder_moved_away_after_the_exchange_gets_its_file_back() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        let nested = source.join("nested");
        let moved = directory.path().join("moved");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("file"), b"base").unwrap();
        let root = Root::open(&source).unwrap();
        let context = fixture_context(&root).unwrap();
        let (from, to) = (nested, moved.clone());
        let _probe = at_step(move |step| {
            if step == Step::Exchanged {
                fs::rename(&from, &to).unwrap();
            }
        });
        let error = save_file_at(
            &root,
            Path::new("nested/file"),
            "mine",
            blake3::hash(b"base"),
            false,
            &context,
        )
        .unwrap_err();
        assert!(error.recovery_authority().is_none(), "{error}");
        assert_eq!(fs::read(moved.join("file")).unwrap(), b"base");
        assert!(left_in(&context).is_empty());
    }

    #[test]
    fn a_save_that_cannot_be_undone_is_saved_and_keeps_the_other_version() {
        let (directory, root) = fixture();
        let context = fixture_context(&root).unwrap();
        let path = directory.path().join("file");
        let at = path.clone();
        let mut fault = None;
        let _probe = at_step(move |step| match step {
            Step::Exchange => Other::Replaces("newer").act(&at),
            Step::Undo => {
                fault.get_or_insert_with(fs_safety::fixture_no_exchange);
            }
            Step::Exchanged | Step::Refused | Step::Undone => {}
        });
        let saved = save_file_at(
            &root,
            Path::new("file"),
            "mine",
            blake3::hash(b"base"),
            false,
            &context,
        )
        .unwrap();
        assert!(
            matches!(saved.outcome(), SaveOutcome::Saved { durability: super::super::SaveDurability::Unconfirmed { error }, .. } if crate::repository::editor_file::kept_another_version(error))
        );
        assert!(saved.recovery_authority().is_some());
        assert_eq!(fs::read(&path).unwrap(), b"mine");
        assert_eq!(left_in(&context), ["newer"]);
    }

    #[test]
    fn a_filesystem_without_an_exchange_still_saves_and_keeps_newer_work() {
        for newer in [false, true] {
            let (directory, root) = fixture();
            let context = fixture_context(&root).unwrap();
            let path = directory.path().join("file");
            let at = path.clone();
            let _fault = fs_safety::fixture_no_exchange();
            let _probe = at_step(move |step| {
                if newer && step == Step::Exchange {
                    Other::Replaces("newer").act(&at);
                }
            });
            let result = save_file_at(
                &root,
                Path::new("file"),
                "mine",
                blake3::hash(b"base"),
                false,
                &context,
            );
            assert_eq!(result.is_ok(), !newer, "{result:?}");
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                if newer { "newer" } else { "mine" }
            );
            assert!(left_in(&context).is_empty());
        }
    }

    /// As on NFS, sshfs and older ZFS.
    #[test]
    fn a_save_without_an_exclusive_rename_says_why_and_leaves_the_file() {
        let (directory, root) = fixture();
        let context = fixture_context(&root).unwrap();
        let _fault = fs_safety::fixture_no_exclusive_rename();
        let Err(error) = save_file_at(
            &root,
            Path::new("file"),
            "mine",
            blake3::hash(b"base"),
            false,
            &context,
        ) else {
            panic!("the save could have replaced a newer file");
        };
        assert!(error.to_string().contains("on a local disk"), "{error}");
        assert!(error.recovery_authority().is_none());
        assert_eq!(fs::read(directory.path().join("file")).unwrap(), b"base");
        for folder in [directory.path(), context.placement().directory().path()] {
            let left = fs::read_dir(folder)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .filter(|name| name != "file")
                .collect::<Vec<_>>();
            assert!(left.is_empty(), "{left:?}");
        }
    }

    #[test]
    fn a_deleted_file_is_saved_again_without_an_exclusive_rename() {
        let (directory, root) = fixture();
        let file = directory.path().join("file");
        fs::remove_file(&file).unwrap();
        let _fault = fs_safety::fixture_no_exclusive_rename();
        let saved = recreate_file_at(&root, Path::new("file"), "mine", 0).unwrap();
        assert!(matches!(saved.outcome(), SaveOutcome::Saved { .. }));
        assert_eq!(fs::read(&file).unwrap(), b"mine");

        // One that has appeared meanwhile stays.
        fs::write(&file, "newer").unwrap();
        let refused = recreate_file_at(&root, Path::new("file"), "mine", 0).unwrap();
        assert!(matches!(refused.outcome(), SaveOutcome::Conflict { .. }));
        assert_eq!(fs::read(&file).unwrap(), b"newer");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn preparation_directory_warning_survives_a_complete_real_save() {
        let (directory, root) = fixture();
        let context = fixture_context(&root).unwrap();
        let _fault = fs_safety::fixture_fail_next_save_preparation_sync();
        let result = save_file_at(
            &root,
            Path::new("file"),
            "mine",
            blake3::hash(b"base"),
            false,
            &context,
        )
        .unwrap();
        assert_eq!(fs::read(directory.path().join("file")).unwrap(), b"mine");
        assert!(result.recovery_authority().is_none());
        assert!(matches!(result.outcome(), SaveOutcome::Saved {
            durability: super::super::SaveDurability::Unconfirmed { error }, ..
        } if error.contains("private holding preparation durability unconfirmed")));
        assert!(
            fs::read_dir(context.placement().directory().path())
                .unwrap()
                .next()
                .is_none()
        );
    }

    #[test]
    fn forced_save_refuses_an_oversized_current_target_before_publication() {
        let (directory, root) = fixture();
        let context = fixture_context(&root).unwrap();
        let length = MAX_EDITABLE_FILE_BYTES + 1;
        File::options()
            .write(true)
            .open(directory.path().join("file"))
            .unwrap()
            .set_len(length)
            .unwrap();
        let published = std::cell::Cell::new(false);
        let result = save_file_with_hooks(
            &root,
            Path::new("file"),
            "mine",
            blake3::hash(b"base"),
            true,
            &context,
            || {
                published.set(true);
                Ok(())
            },
            fs_safety::sync_directory,
        );
        assert!(
            result
                .as_ref()
                .is_err_and(|error| error.to_string().contains("current save target exceeds"))
        );
        assert!(!published.get());
        assert_eq!(
            fs::metadata(directory.path().join("file")).unwrap().len(),
            length
        );
        assert!(
            fs::read_dir(context.placement().directory().path())
                .unwrap()
                .next()
                .is_none()
        );
    }

    #[test]
    fn newer_destination_replaced_before_publication_is_preserved() {
        let (directory, root) = fixture();
        let context = fixture_context(&root).unwrap();
        let result = save_file_with_hooks(
            &root,
            Path::new("file"),
            "mine",
            blake3::hash(b"base"),
            false,
            &context,
            || {
                let replacement = directory.path().join("newer");
                fs::write(&replacement, b"newer writer")?;
                fs::rename(replacement, directory.path().join("file"))
            },
            fs_safety::sync_directory,
        );
        assert!(
            result.is_err(),
            "a newer pathname owner must refuse publication"
        );
        assert_eq!(
            fs::read(directory.path().join("file")).unwrap(),
            b"newer writer"
        );
        if let Err(error) = &result
            && let Some(authority) = error.recovery_authority()
        {
            authority.retry().unwrap();
            assert!(authority.is_resolved());
            assert_eq!(
                fs::read(directory.path().join("file")).unwrap(),
                b"newer writer"
            );
        }
    }

    #[test]
    fn original_root_save_preserves_mode_and_disk_cas() {
        let (directory, root) = fixture();
        fs::set_permissions(directory.path().join("file"), Permissions::from_mode(0o640)).unwrap();
        let context = fixture_context(&root).unwrap();
        let result = save_file_at(
            &root,
            Path::new("file"),
            "mine",
            blake3::hash(b"wrong"),
            false,
            &context,
        )
        .unwrap();
        assert!(matches!(result.outcome, SaveOutcome::Conflict { .. }));
        assert_eq!(fs::read(directory.path().join("file")).unwrap(), b"base");
        let result = save_file_at(
            &root,
            Path::new("file"),
            "mine",
            blake3::hash(b"base"),
            false,
            &context,
        )
        .unwrap();
        assert!(matches!(
            result.outcome,
            SaveOutcome::Saved {
                durability: super::super::SaveDurability::Durable,
                ..
            }
        ));
        assert!(result.recovery_authority().is_none());
        assert_eq!(fs::read(directory.path().join("file")).unwrap(), b"mine");
        assert_eq!(
            fs::metadata(directory.path().join("file")).unwrap().mode() & 0o7777,
            0o640
        );
        assert!(
            fs::read_dir(context.placement().directory().path())
                .unwrap()
                .next()
                .is_none()
        );
    }
    #[test]
    fn chmod_during_hash_read_cannot_be_adopted_then_overwritten_by_old_permissions() {
        let (directory, root) = fixture();
        let path = directory.path().join("file");
        fs::set_permissions(&path, Permissions::from_mode(0o640)).unwrap();
        let context = fixture_context(&root).unwrap();
        let result = save_file_with_read_hook(
            &root,
            Path::new("file"),
            "mine",
            blake3::hash(b"base"),
            false,
            &context,
            || fs::set_permissions(&path, Permissions::from_mode(0o600)),
            || Ok(()),
            fs_safety::sync_directory,
        );
        assert!(result.is_err());
        assert!(
            result.unwrap_err().recovery_authority().is_none(),
            "refusal precedes holding effects"
        );
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o600);
        assert_eq!(fs::read(&path).unwrap(), b"base");
        assert!(
            fs::read_dir(context.placement().directory().path())
                .unwrap()
                .next()
                .is_none()
        );
    }
    #[test]
    fn moved_nested_parent_cannot_publish_outside_original_root_or_into_lookalike() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        let nested = source.join("nested");
        let moved = directory.path().join("moved-parent");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("file"), b"base").unwrap();
        let root = Root::open(&source).unwrap();
        let context = fixture_context(&root).unwrap();
        let result = save_file_with_hooks(
            &root,
            Path::new("nested/file"),
            "mine",
            blake3::hash(b"base"),
            false,
            &context,
            || {
                fs::rename(&nested, &moved)?;
                fs::create_dir(&nested)?;
                fs::write(nested.join("file"), b"replacement")
            },
            fs_safety::sync_directory,
        );
        assert!(result.is_err());
        assert_eq!(fs::read(moved.join("file")).unwrap(), b"base");
        assert_eq!(fs::read(nested.join("file")).unwrap(), b"replacement");
        assert!(
            fs::read_dir(context.placement().directory().path())
                .unwrap()
                .next()
                .is_none()
        );
    }
    #[test]
    fn original_root_save_refuses_same_name_replacement_before_effects() {
        let parent = tempfile::tempdir().unwrap();
        let named = parent.path().join("checkout");
        let moved = parent.path().join("original");
        fs::create_dir(&named).unwrap();
        fs::write(named.join("file"), b"base").unwrap();
        let root = Root::open(&named).unwrap();
        let context = fixture_context(&root).unwrap();
        fs::rename(&named, &moved).unwrap();
        fs::create_dir(&named).unwrap();
        fs::write(named.join("file"), b"newer").unwrap();
        assert!(
            save_file_at(
                &root,
                Path::new("file"),
                "mine",
                blake3::hash(b"base"),
                true,
                &context
            )
            .is_err()
        );
        assert_eq!(fs::read(moved.join("file")).unwrap(), b"base");
        assert_eq!(fs::read(named.join("file")).unwrap(), b"newer");
        assert!(
            fs::read_dir(context.placement().directory().path())
                .unwrap()
                .next()
                .is_none()
        );
    }
    #[test]
    fn removed_holding_sync_failure_warns_without_false_live_authority_in_both_results() {
        for committed in [false, true] {
            let (directory, root) = fixture();
            let released = Arc::new(AtomicBool::new(false));
            let context = fixture_context_with_guard(&root, Closed(released.clone())).unwrap();
            let outside = context.placement().directory().path().to_owned();
            FAIL_CLEANUP_PARENT_SYNC.with(|flag| flag.set(true));
            let _reset = ResetSync;
            let result = save_file_with_hooks(
                &root,
                Path::new("file"),
                "mine",
                blake3::hash(b"base"),
                false,
                &context,
                || {
                    if committed {
                        Ok(())
                    } else {
                        Err(io::Error::other("prepublication refusal"))
                    }
                },
                fs_safety::sync_directory,
            );
            match result {
                Ok(result) if committed => {
                    assert!(result.recovery_authority().is_none());
                    assert!(
                        matches!(result.outcome(), SaveOutcome::Saved { durability: super::super::SaveDurability::Unconfirmed { error }, .. } if error.contains("removed holding durability unconfirmed"))
                    );
                }
                Err(error) if !committed => {
                    assert!(error.recovery_authority().is_none());
                    assert!(
                        error
                            .to_string()
                            .contains("removed holding durability unconfirmed")
                    );
                }
                other => panic!("whole outer typed result required: {other:?}"),
            }
            assert!(!FAIL_CLEANUP_PARENT_SYNC.with(|flag| flag.get()));
            assert!(fs::read_dir(&outside).unwrap().next().is_none());
            drop(context);
            assert!(released.load(Ordering::Acquire));
            assert_eq!(
                fs::read(directory.path().join("file")).unwrap(),
                if committed {
                    &b"mine"[..]
                } else {
                    &b"base"[..]
                }
            );
        }
    }
    #[test]
    fn source_parent_sync_failure_is_saved_unconfirmed_without_live_artifacts() {
        let (directory, root) = fixture();
        let released = Arc::new(AtomicBool::new(false));
        let context = fixture_context_with_guard(&root, Closed(released.clone())).unwrap();
        let result = save_file_with_hooks(
            &root,
            Path::new("file"),
            "mine",
            blake3::hash(b"base"),
            false,
            &context,
            || Ok(()),
            |_| Err(io::Error::other("source parent sync refused")),
        )
        .unwrap();
        assert_eq!(fs::read(directory.path().join("file")).unwrap(), b"mine");
        assert!(result.recovery_authority().is_none());
        assert!(
            matches!(result.outcome(), SaveOutcome::Saved { durability: super::super::SaveDurability::Unconfirmed { error }, .. } if error.contains("source parent sync refused"))
        );
        assert!(
            fs::read_dir(context.placement().directory().path())
                .unwrap()
                .next()
                .is_none()
        );
        drop(context);
        assert!(released.load(Ordering::Acquire));
    }
    #[test]
    fn saved_executable_runs_while_cleanup_authority_is_still_pending() {
        // A parallel test's fork can inherit the staging file's writable FD
        // before exec, even with CLOEXEC, and make direct execution fail with
        // ETXTBSY. Stage and execute in the same isolated test process.
        if crate::repository::test_fixture::isolated_fixture_case(concat!(
            module_path!(),
            "::saved_executable_runs_while_cleanup_authority_is_still_pending"
        )) {
            return;
        }
        use crate::process::{
            CancellationToken, CommandSpec, ProcessExecutor, SystemProcessExecutor,
        };
        let (directory, root) = fixture();
        fs::set_permissions(directory.path().join("file"), Permissions::from_mode(0o700)).unwrap();
        let context = fixture_context(&root).unwrap();
        let destination = fs_safety::open_beneath(&root, Path::new("file")).unwrap();
        let baseline = SaveBaseline::capture(&destination, Some(blake3::hash(b"base"))).unwrap();
        let extra = std::cell::RefCell::new(None);
        let (result, _) = publish_with_hooks(
            &root,
            Path::new("file"),
            &destination,
            b"#!/bin/sh\nprintf retained-save",
            Permissions::from_mode(0o700),
            &baseline,
            &context,
            || Ok(()),
            |_, _| Ok(()),
            |_, holding| {
                let (file, name) =
                    fs_safety::create_temporary_in(holding, 0o600).map_err(io::Error::other)?;
                *extra.borrow_mut() = Some((holding.try_clone()?, name, file));
                Ok(())
            },
            fs_safety::sync_directory,
        )
        .unwrap();
        let authority = match result {
            SaveDurability::Recovery { authority, .. } => authority,
            other => panic!("an actual unknown private entry retains custody: {other:?}"),
        };
        let output = SystemProcessExecutor
            .execute(
                &CommandSpec::new(directory.path().join("file"))
                    .timeout(std::time::Duration::from_secs(5)),
                &CancellationToken::new(),
            )
            .unwrap();
        assert!(
            output.success,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout, b"retained-save");
        assert!(!authority.is_resolved());
        assert!(authority.retry().is_err());
        let (holding, name, file) = extra.into_inner().unwrap();
        drop(file);
        fs_safety::unlink_within(&holding, &name).unwrap();
        authority.retry().unwrap();
        assert!(authority.is_resolved());
    }
}
