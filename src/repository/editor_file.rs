//! A worktree file as an editor pane reads and saves it, wherever the
//! worktree is.
//!
//! A pane on this computer reads its worktree directly; a device window's
//! pane asks the device with [`super::RepositoryRequest::ReadFile`] and
//! [`super::RepositoryRequest::WriteFile`], which its daemon answers with the
//! same link resolution, so a link the editor refuses here is refused there.

use crate::fs_safety::{self, FileRevision, ResolveError, Root};
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

/// The most symbolic links a load follows before giving up on the chain.
///
/// The kernel's own limit (`SYMLOOP_MAX`, 40 on Linux) is the number above
/// which a path is a loop rather than a chain, and matching it means a link
/// the shell can open is a link the editor can open. Each step here is one
/// `readlinkat` and one lexical join, so the bound is about loops, not cost.
pub const MAX_FOLLOWED_LINKS: usize = 40;

/// The most file bytes one [`FileReadReply::Part`] carries. Encoded as
/// base64 in JSON it is under 5.4 MiB, well inside one device reply.
pub const FILE_PART_BYTES: usize = 4 * 1024 * 1024;

/// Files above this size are never loaded into an editable buffer.
pub const MAX_EDITABLE_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// Why a symbolic link was presented instead of followed.
///
/// A link is followed only while everything it names stays inside the
/// worktree, because the worktree is the boundary every read and write here
/// is held to: a link is exactly how a repository would otherwise turn an
/// ordinary open into a read of `/etc/passwd` or a save over `~/.ssh/config`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LinkRefusal {
    /// The target lies outside the worktree, or reaches its file through a
    /// directory that is itself a link, which resolution never traverses.
    LeavesWorktree,
    /// Nothing exists at the target.
    Dangling,
    /// The chain of links is longer than [`MAX_FOLLOWED_LINKS`], which in
    /// practice means it loops.
    TooManyLinks,
}

/// What a worktree-relative path names once its links are followed.
#[derive(Debug)]
pub enum EditorSource {
    /// Something other than a link at `source`, the requested path or the
    /// file a chain of links inside the worktree led to.
    Found {
        source: PathBuf,
        metadata: std::fs::Metadata,
    },
    /// The link at `link`, holding `target`, which is not followed.
    Refused {
        link: PathBuf,
        target: PathBuf,
        refusal: LinkRefusal,
    },
    /// A link at `source` that names the worktree itself, a directory.
    WorktreeItself { source: PathBuf },
}

/// Follows `relative`'s links while they stay beneath `root`.
///
/// A symlink is the one classification that has to be made from the name
/// without opening it, because opening it is exactly what must not happen:
/// the kernel would follow it wherever it points, and only a lexical
/// reading of the target can say whether that is still inside the tree.
/// The caller has validated `relative` as normal components only.
pub fn resolve_editor_source(root: &Root, relative: &Path) -> Result<EditorSource, ResolveError> {
    let mut source = relative.to_path_buf();
    // The link `source` was reached through, with the target it holds, so a
    // target that turns out to name nothing usable is reported against the
    // link the reader can repair rather than against a path they never typed.
    let mut reached_through: Option<(PathBuf, PathBuf)> = None;
    let mut followed = 0;
    loop {
        let metadata = match fs_safety::metadata_beneath(root, &source) {
            Ok(metadata) => metadata,
            Err(error) => {
                // The requested path itself failing to resolve is a failure;
                // a link's target failing to resolve is a fact about the link.
                let Some((link, target)) = reached_through else {
                    return Err(error);
                };
                let refusal = if error.is_not_found() {
                    LinkRefusal::Dangling
                } else if matches!(error, ResolveError::Escaped { .. }) {
                    LinkRefusal::LeavesWorktree
                } else {
                    return Err(error);
                };
                return Ok(EditorSource::Refused {
                    link,
                    target,
                    refusal,
                });
            }
        };
        if !metadata.file_type().is_symlink() {
            return Ok(EditorSource::Found { source, metadata });
        }
        let target = match fs_safety::read_link_beneath(root, &source) {
            Ok(target) => target,
            // The link a previous hop led to was removed between being
            // classified and being read: a fact about that hop, reported
            // as the dangling link it now is.
            Err(error) if error.is_not_found() && reached_through.is_some() => {
                let (link, target) = reached_through.expect("checked above");
                return Ok(EditorSource::Refused {
                    link,
                    target,
                    refusal: LinkRefusal::Dangling,
                });
            }
            Err(error) => return Err(error),
        };
        if followed == MAX_FOLLOWED_LINKS {
            return Ok(EditorSource::Refused {
                link: source,
                target,
                refusal: LinkRefusal::TooManyLinks,
            });
        }
        let Some(resolved) = link_target_beneath(root, &source, &target) else {
            return Ok(EditorSource::Refused {
                link: source,
                target,
                refusal: LinkRefusal::LeavesWorktree,
            });
        };
        let Some(resolved) = resolved else {
            return Ok(EditorSource::WorktreeItself { source });
        };
        followed += 1;
        reached_through = Some((source, target));
        source = resolved;
    }
}

/// Where the link at `link` points, as a worktree-relative path, or `None`
/// when the target cannot be inside the worktree.
///
/// The resolution is lexical: an absolute target has to start with the root,
/// a relative one is taken from the link's own directory, and `..` climbs out
/// of that but never above the root. What the resolved path then turns out to
/// contain — a further link, a directory that is a link, nothing at all — is
/// for the beneath-root open that follows to decide. `Some(None)` is the root
/// itself, which is a path this module's resolution has no name for.
fn link_target_beneath(root: &Root, link: &Path, target: &Path) -> Option<Option<PathBuf>> {
    let mut resolved: Vec<&std::ffi::OsStr> = Vec::new();
    let base = if target.is_absolute() {
        // The root was canonicalized when it was opened, so a target spelled
        // through a symlinked ancestor of the worktree is refused rather than
        // guessed at: deciding that it lands inside would take following
        // links outside the tree, which is the one thing never done here.
        target.strip_prefix(root.path()).ok()?
    } else {
        // The caller admitted only normal components, so the link's
        // directory is exactly its leading components.
        resolved.extend(
            link.parent()
                .into_iter()
                .flat_map(Path::components)
                .map(|component| component.as_os_str()),
        );
        target
    };
    for component in base.components() {
        match component {
            Component::Normal(name) => resolved.push(name),
            Component::CurDir => {}
            // Climbing past the root is leaving the worktree, however the
            // path is spelled afterwards.
            Component::ParentDir => {
                resolved.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if resolved.is_empty() {
        return Some(None);
    }
    Some(Some(resolved.into_iter().collect()))
}

/// The installed descriptor and any durability failure after publication.
pub struct PublishedReplacement {
    pub file: std::fs::File,
    pub durability_error: Option<String>,
}

/// Why [`publish_replacement`] didn't save.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplaceRefusal {
    /// The file isn't the version to replace, and is as it was.
    Changed,
    Failed(String),
}

impl From<String> for ReplaceRefusal {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

/// The words in a finished save's warning that tell a version kept elsewhere
/// from a disk that didn't confirm the save. A device's warning reaches the
/// window as text, so the window knows it by these.
pub const KEPT_ANOTHER_VERSION: &str = "another version of the file was kept";

/// Whether `warning`, from a finished save, is about a version kept elsewhere.
pub fn kept_another_version(warning: &str) -> bool {
    warning.contains(KEPT_ANOTHER_VERSION)
}

/// The words with which a save on a device names a version it left beside the
/// file. Nothing else tells the person where that version is.
const KEPT_BESIDE: &str = "kept beside";

/// Whether `message`, from a device's save, names a version left there.
pub fn names_kept_version(message: &str) -> bool {
    message.contains(KEPT_BESIDE)
}

/// Replaces the regular file at `path` beneath `root` with what `content`
/// reads, keeping its owner, mode, access ACL and extended attributes.
///
/// The replacement is written and synced privately beside the file, then
/// `unchanged` is asked whether the file still holds what the caller
/// expects, and only then the two are exchanged, in one step. What came out
/// must be the version that was there at first, with content that `holds`
/// accepts given its folder and name. Otherwise it gets its name back, and the
/// save is refused. A version that arrives meanwhile and can't have the name
/// stays beside the file, as the refusal says.
///
/// Where the filesystem can't exchange two names, the replacement is renamed
/// over the file, and a write after `unchanged` is overwritten.
///
/// Answers the directory-sync failure, if any, once the new content is
/// published: a failure there can't undo the publication, and the caller must
/// take the new content as the file's while saying it may not survive a crash.
/// It also says so there when another version was kept beside a saved file.
pub fn publish_replacement<E: Into<ReplaceRefusal>>(
    root: &Root,
    path: &Path,
    mut content: impl std::io::Read,
    unchanged: impl FnOnce() -> Result<(), E>,
    holds: impl FnOnce(&Root, &Path) -> bool,
    sync_parent: impl FnOnce(&Root) -> std::io::Result<()>,
) -> Result<PublishedReplacement, ReplaceRefusal> {
    let original = fs_safety::open_beneath(root, path).map_err(|error| error.to_string())?;
    let metadata = original.metadata().map_err(|error| error.to_string())?;
    let (parent, target) =
        fs_safety::open_parent_beneath(root, path).map_err(|error| error.to_string())?;
    let (mut file, temporary) =
        fs_safety::create_temporary_in(&parent, 0o600).map_err(|error| error.to_string())?;
    let published = (|| -> Result<Option<std::fs::Metadata>, ReplaceRefusal> {
        // Keep the replacement private until the source's access rules
        // are installed, before writing any sensitive content.
        fs_safety::copy_ownership(&original, &file).map_err(|error| error.to_string())?;
        fs_safety::copy_access_acl(&original, &file).map_err(|error| error.to_string())?;
        std::io::copy(&mut content, &mut file).map_err(|error| error.to_string())?;
        // Creation applies the umask and writing can clear set-ID bits.
        // Restore the exact source mode after writing, then its ACL because
        // chmod rewrites the ACL mask.
        file.set_permissions(metadata.permissions())
            .map_err(|error| error.to_string())?;
        fs_safety::copy_access_acl(&original, &file).map_err(|error| error.to_string())?;
        if !fs_safety::copy_extended_attributes(&original, &file).is_empty() {
            return Err(ReplaceRefusal::Failed(
                "the file's extended attributes can't be kept, so it wasn't replaced".into(),
            ));
        }
        file.sync_all().map_err(|error| error.to_string())?;
        let written = file.metadata().map_err(|error| error.to_string())?;
        unchanged().map_err(Into::<ReplaceRefusal>::into)?;
        #[cfg(any(test, feature = "test-support"))]
        if let Some(act) = BEFORE_EXCHANGE.take() {
            act();
        }
        match fs_safety::exchange_between(&parent, &target, &parent, &temporary) {
            Ok(()) => {
                #[cfg(any(test, feature = "test-support"))]
                if let Some(act) = AFTER_EXCHANGE.take() {
                    act();
                }
                Ok(Some(written))
            }
            Err(error) if fs_safety::lacks_exchange(&error) => {
                fs_safety::rename_within(&parent, &temporary, &target)
                    .map_err(|error| error.to_string())?;
                Ok(None)
            }
            Err(error) => Err(ReplaceRefusal::Failed(
                ResolveError::io(&parent.path().join(&target), &error).to_string(),
            )),
        }
    })();
    let exchanged = match published {
        Ok(exchanged) => exchanged,
        Err(refusal) => {
            let _ = fs_safety::unlink_within(&parent, &temporary);
            return Err(refusal);
        }
    };
    // From here `temporary` may hold somebody's version: only what is known to
    // be the replacement or the version it replaced is removed.
    let mut warnings = Vec::new();
    let mut displaced = None;
    if let Some(written) = exchanged {
        let name = Path::new(&temporary);
        displaced = fs_safety::metadata_beneath(&parent, name)
            .ok()
            .filter(|found| {
                fs_safety::lasting_version(found) == fs_safety::lasting_version(&metadata)
            })
            .filter(|_| holds(&parent, name));
        if displaced.is_none() {
            warnings.push(take_back(&parent, &target, &temporary, &written)?);
        }
    }
    // Before the old version goes, so that a power cut can't leave neither.
    if let Err(error) = sync_parent(&parent) {
        warnings.push(error.to_string());
    }
    if let Some(displaced) = displaced {
        // A program that had it open may have written into it since. A coarse
        // clock can give that write the change time the exchange left.
        let untouched =
            fs_safety::metadata_beneath(&parent, Path::new(&temporary)).is_ok_and(|now| {
                FileRevision::from_metadata(&now) == FileRevision::from_metadata(&displaced)
                    && fs_safety::lasting_version(&now) == fs_safety::lasting_version(&displaced)
            });
        if !untouched {
            warnings.push(format!(
                "{KEPT_ANOTHER_VERSION} beside it as {}: a program wrote into it as it was replaced",
                temporary.display()
            ));
        } else if let Err(error) = fs_safety::unlink_within(&parent, &temporary) {
            tracing::warn!(%error, "could not remove the version a save replaced");
        }
    }
    Ok(PublishedReplacement {
        file,
        durability_error: (!warnings.is_empty()).then(|| warnings.join("; ")),
    })
}

/// Undoes the exchange that put the replacement, as `written`, at `target`.
/// Answers the refusal, or what to say when the replacement stays.
fn take_back(
    parent: &Root,
    target: &OsStr,
    temporary: &OsStr,
    written: &std::fs::Metadata,
) -> Result<String, ReplaceRefusal> {
    use fs_safety::UndoneExchange;

    let undone = fs_safety::undo_exchange(parent, target, parent, temporary, |folder, name| {
        fs_safety::metadata_beneath(folder, Path::new(name))
            .map(|found| fs_safety::lasting_version(&found) == fs_safety::lasting_version(written))
    });
    let kept = temporary.display();
    match undone {
        UndoneExchange::Restored { replacement_left } => {
            // Before the replacement goes, so that a power cut can't leave
            // neither.
            if let Err(error) = fs_safety::sync_directory(parent) {
                tracing::warn!(%error, "could not sync the folder of a refused save");
            }
            if replacement_left && let Err(error) = fs_safety::unlink_within(parent, temporary) {
                tracing::warn!(%error, "could not remove a refused save's text");
            }
            Err(ReplaceRefusal::Changed)
        }
        UndoneExchange::Newer { may_be_newer: true } => Err(ReplaceRefusal::Failed(format!(
            "the file kept changing as it was being saved; one version is in place, and another, which may be newer, is {KEPT_BESIDE} it as {kept}"
        ))),
        UndoneExchange::Unchecked {
            restored: false,
            error,
        } => Err(ReplaceRefusal::Failed(format!(
            "the file changed as it was being saved, and could not be checked after that ({error}), so it may hold your text; what it held before is {KEPT_BESIDE} it as {kept}"
        ))),
        UndoneExchange::Unchecked {
            restored: true,
            error,
        } => Err(ReplaceRefusal::Failed(format!(
            "the file changed as it was being saved, and that version is in place; what the save took out again could not be checked ({error}) and is {KEPT_BESIDE} it as {kept}"
        ))),
        UndoneExchange::Newer {
            may_be_newer: false,
        } => Err(ReplaceRefusal::Failed(format!(
            "the file changed twice as it was being saved; the newest version is in place, and the one before it is {KEPT_BESIDE} it as {kept}"
        ))),
        UndoneExchange::Stuck(error) => Err(ReplaceRefusal::Failed(format!(
            "the file changed as it was being saved, and that version could not be put back ({error}); it is {KEPT_BESIDE} the file as {kept}"
        ))),
        UndoneExchange::Published(error) => Ok(format!(
            "{KEPT_ANOTHER_VERSION} beside it as {kept}: it arrived as the file was being saved, and the save could not be undone ({error})"
        )),
    }
}

#[cfg(any(test, feature = "test-support"))]
std::thread_local! {
    static BEFORE_EXCHANGE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    static AFTER_EXCHANGE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Runs `act` in this thread's next replacement, as another program would
/// between the last look at the file and the moment it is replaced.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn fixture_before_exchange(act: impl FnOnce() + 'static) {
    BEFORE_EXCHANGE.set(Some(Box::new(act)));
}

/// Runs `act` in this thread's next replacement once the two files are
/// exchanged, before what came out is looked at.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn fixture_after_exchange(act: impl FnOnce() + 'static) {
    AFTER_EXCHANGE.set(Some(Box::new(act)));
}

/// Which version of a file a read saw: a different value means the file
/// was replaced or written since.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileFingerprint {
    pub device: u64,
    pub inode: u64,
    pub length: u64,
    /// Nanoseconds since the epoch of the last content and status changes.
    pub modified: i64,
    pub changed: i64,
}

impl FileFingerprint {
    pub fn of(metadata: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        let nanoseconds = |seconds: i64, nanoseconds: i64| {
            seconds
                .saturating_mul(1_000_000_000)
                .saturating_add(nanoseconds)
        };
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            length: metadata.len(),
            modified: nanoseconds(metadata.mtime(), metadata.mtime_nsec()),
            changed: nanoseconds(metadata.ctime(), metadata.ctime_nsec()),
        }
    }
}

/// One part of a worktree file, asked of the worktree's device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileReadRequest {
    pub worktree: PathBuf,
    /// Relative to the worktree, normal components only. A part after the
    /// first names the `source` the first answered with.
    pub path: PathBuf,
    pub offset: u64,
    /// The version the first part came from; a later part from any other
    /// is answered with [`FileReadReply::Changed`].
    pub expected: Option<FileFingerprint>,
}

/// The answer to a [`FileReadRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileReadReply {
    /// The path is a link that is not followed; see [`LinkRefusal`].
    Refused {
        link: PathBuf,
        target: PathBuf,
        refusal: LinkRefusal,
    },
    /// What `source` names is not a regular file.
    NotRegular { source: PathBuf },
    /// Up to [`FILE_PART_BYTES`] of the regular file at `source` from the
    /// requested offset, and the whole file's length.
    Part {
        source: PathBuf,
        fingerprint: FileFingerprint,
        /// Save authority from the same descriptor as the returned bytes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<FileRevision>,
        /// The file's own permissions let nobody write it. A device from
        /// before this was said leaves it out.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        read_only: bool,
        total: u64,
        #[serde(with = "base64_bytes")]
        bytes: Vec<u8>,
    },
    /// The file is no longer the version `expected` named; read it again
    /// from the start.
    Changed,
}

/// The content a save may replace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SaveExpectation {
    /// Whatever is there. Sent only by windows from before revision checks,
    /// which a device now refuses.
    Any,
    /// Only content with one of these BLAKE3 hashes. Sent only by windows
    /// from before revision checks, which a device now refuses: content
    /// alone can't tell a delayed save from a newer one that restored it.
    OneOf(Vec<[u8; 32]>),
    /// Only the observed revision. An ordinary save checks its content
    /// too. An explicit overwrite uses the revision it chose to replace.
    Observed {
        revision: FileRevision,
        content_hash: Option<[u8; 32]>,
    },
}

/// A buffer saved over a worktree file on the worktree's device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileWriteRequest {
    pub worktree: PathBuf,
    /// The file the buffer was read from, relative to the worktree.
    pub path: PathBuf,
    pub expected: SaveExpectation,
    /// Answer [`FileWriteOutcome::ReadOnly`] rather than replace a file whose
    /// permissions let nobody write it. A device from before this was asked
    /// saves over it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unless_read_only: bool,
    pub content: String,
}

/// The answer to a [`FileWriteRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileWriteOutcome {
    /// The new content replaced the file, keeping its permissions, owner,
    /// ACL and extended attributes.
    Saved,
    /// Replaced, but its folder could not be synced, so the save may not
    /// survive the device losing power.
    SavedUnconfirmed { error: String },
    /// The file holds other content than the save expected, with this
    /// BLAKE3 hash; nothing was written.
    Conflict { disk_hash: [u8; 32] },
    /// The file's permissions let nobody write it, and the save asked to be
    /// told; nothing was written.
    ReadOnly,
    /// An observed save published its exact replacement descriptor. If its
    /// revision could not be read, the client must verify before saving again.
    SavedObserved {
        revision: Option<FileRevision>,
        durability_error: Option<String>,
    },
}

/// File bytes as base64 text in JSON, a third larger rather than the four
/// times an array of numbers takes.
pub(super) mod base64_bytes {
    use base64::Engine;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&base64::engine::general_purpose::STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        base64::engine::general_purpose::STANDARD
            .decode(text)
            .map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file that holds "base", and everything in its folder.
    struct Edited {
        folder: tempfile::TempDir,
        root: Root,
        file: PathBuf,
    }

    impl Edited {
        fn new() -> Self {
            let folder = tempfile::tempdir().unwrap();
            let file = folder.path().join("file");
            std::fs::write(&file, "base").unwrap();
            Self {
                root: Root::open(folder.path()).unwrap(),
                folder,
                file,
            }
        }

        /// Saves "mine", with what others do once the file was looked at, and
        /// whether what came out still holds what was expected.
        fn save(
            &self,
            others: impl FnOnce(),
            holds: impl FnOnce() -> bool,
            sync: impl FnOnce(),
        ) -> Result<Option<String>, ReplaceRefusal> {
            publish_replacement(
                &self.root,
                Path::new("file"),
                b"mine".as_slice(),
                || {
                    others();
                    Ok::<_, String>(())
                },
                |_, _| holds(),
                |_| {
                    sync();
                    Ok(())
                },
            )
            .map(|published| published.durability_error)
        }

        fn replace(&self, text: &str) {
            let staged = self.folder.path().join("staged");
            std::fs::write(&staged, text).unwrap();
            std::fs::rename(staged, &self.file).unwrap();
        }

        fn text(&self) -> Option<String> {
            std::fs::read_to_string(&self.file).ok()
        }

        /// The texts kept beside the file.
        fn kept(&self) -> Vec<String> {
            std::fs::read_dir(self.folder.path())
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| *path != self.file)
                .map(|path| std::fs::read_to_string(path).unwrap())
                .collect()
        }
    }

    #[test]
    fn a_version_that_arrives_after_the_last_look_keeps_its_name() {
        let edited = Edited::new();
        let replaced = edited.save(|| edited.replace("newer"), || true, || {});
        assert_eq!(replaced, Err(ReplaceRefusal::Changed));
        assert_eq!(edited.text().as_deref(), Some("newer"));
        assert!(edited.kept().is_empty());

        let edited = Edited::new();
        let write = || std::fs::write(&edited.file, "newer").unwrap();
        assert_eq!(
            edited.save(write, || true, || {}),
            Err(ReplaceRefusal::Changed)
        );
        assert_eq!(edited.text().as_deref(), Some("newer"));
        assert!(edited.kept().is_empty());
    }

    #[test]
    fn a_file_deleted_after_the_last_look_stays_deleted() {
        let edited = Edited::new();
        let delete = || std::fs::remove_file(&edited.file).unwrap();
        assert!(matches!(
            edited.save(delete, || true, || {}),
            Err(ReplaceRefusal::Failed(_))
        ));
        assert_eq!(edited.text(), None);
        assert!(edited.kept().is_empty());
    }

    #[test]
    fn a_version_the_caller_refuses_goes_back_unless_a_newer_one_came() {
        let edited = Edited::new();
        assert_eq!(
            edited.save(|| {}, || false, || {}),
            Err(ReplaceRefusal::Changed)
        );
        assert_eq!(edited.text().as_deref(), Some("base"));
        assert!(edited.kept().is_empty());

        let edited = Edited::new();
        let refuse = || {
            edited.replace("newest");
            false
        };
        let refused = edited.save(|| {}, refuse, || {});
        assert!(
            matches!(&refused, Err(ReplaceRefusal::Failed(why)) if names_kept_version(why)),
            "{refused:?}"
        );
        assert_eq!(edited.text().as_deref(), Some("newest"));
        assert_eq!(edited.kept(), ["base"]);
    }

    #[test]
    fn a_write_into_the_replaced_version_is_kept_and_told() {
        use std::io::Write as _;

        let edited = Edited::new();
        let mut open = std::fs::OpenOptions::new()
            .append(true)
            .open(&edited.file)
            .unwrap();
        let saved = edited.save(|| {}, || true, || open.write_all(b" and more").unwrap());
        assert!(
            matches!(&saved, Ok(Some(why)) if kept_another_version(why)),
            "{saved:?}"
        );
        assert_eq!(edited.text().as_deref(), Some("mine"));
        assert_eq!(edited.kept(), ["base and more"]);
    }

    #[test]
    fn a_save_that_cannot_be_undone_says_it_is_saved_and_keeps_the_other_version() {
        let edited = Edited::new();
        let mut fault = None;
        let refuse = || {
            fault = Some(fs_safety::fixture_no_exchange());
            false
        };
        let saved = edited.save(|| {}, refuse, || {});
        drop(fault);
        assert!(
            matches!(&saved, Ok(Some(why)) if kept_another_version(why)),
            "{saved:?}"
        );
        assert_eq!(edited.text().as_deref(), Some("mine"));
        assert_eq!(edited.kept(), ["base"]);
    }

    #[test]
    fn a_filesystem_without_an_exchange_still_saves() {
        let edited = Edited::new();
        let _fault = fs_safety::fixture_no_exchange();
        assert_eq!(edited.save(|| {}, || true, || {}), Ok(None));
        assert_eq!(edited.text().as_deref(), Some("mine"));
        assert!(edited.kept().is_empty());
    }

    #[test]
    fn a_part_travels_as_base64_and_comes_back_whole() {
        let reply = FileReadReply::Part {
            source: "src/main.rs".into(),
            fingerprint: FileFingerprint {
                device: 1,
                inode: 2,
                length: 3,
                modified: 4,
                changed: 5,
            },
            revision: None,
            read_only: false,
            total: 3,
            bytes: vec![0, 255, b'"'],
        };
        let encoded = serde_json::to_string(&reply).unwrap();
        assert!(encoded.contains("\"AP8i\""), "{encoded}");
        assert_eq!(
            serde_json::from_str::<FileReadReply>(&encoded).unwrap(),
            reply
        );
    }

    /// Another version may be at either end of a save, so what it adds is left
    /// out unless asked for, and passed over where it isn't known.
    #[test]
    fn asking_about_a_read_only_file_is_understood_by_versions_before_it() {
        #[derive(Deserialize)]
        struct Before {
            path: PathBuf,
            expected: SaveExpectation,
            content: String,
        }
        let mut request = FileWriteRequest {
            worktree: "/worktree".into(),
            path: "a".into(),
            expected: SaveExpectation::Any,
            unless_read_only: true,
            content: "text".into(),
        };
        let asking = serde_json::to_string(&request).unwrap();
        let before: Before = serde_json::from_str(&asking).unwrap();
        assert_eq!(before.path, request.path);
        assert_eq!(before.expected, request.expected);
        assert_eq!(before.content, request.content);

        request.unless_read_only = false;
        let plain = serde_json::to_string(&request).unwrap();
        assert!(!plain.contains("read_only"), "{plain}");
        assert_eq!(
            serde_json::from_str::<FileWriteRequest>(&plain).unwrap(),
            request
        );
    }

    #[test]
    fn a_whole_part_fits_one_device_reply() {
        let reply = FileReadReply::Part {
            source: "a".repeat(4096).into(),
            fingerprint: FileFingerprint {
                device: u64::MAX,
                inode: u64::MAX,
                length: u64::MAX,
                modified: i64::MIN,
                changed: i64::MIN,
            },
            revision: None,
            read_only: true,
            total: u64::MAX,
            bytes: vec![0xff; FILE_PART_BYTES],
        };
        let encoded = serde_json::to_string(&super::super::RepositoryReply::File(reply)).unwrap();
        assert!(encoded.len() < crate::terminal::ipc::MAX_FRAME_BYTES - 64 * 1024);
    }

    #[test]
    fn links_are_followed_only_inside_the_worktree() {
        let directory = tempfile::tempdir().unwrap();
        let worktree = directory.path().join("worktree");
        std::fs::create_dir_all(worktree.join("docs")).unwrap();
        std::fs::write(worktree.join("docs/guide.md"), "guide").unwrap();
        std::fs::write(directory.path().join("secret"), "secret").unwrap();
        std::os::unix::fs::symlink("docs/guide.md", worktree.join("guide")).unwrap();
        std::os::unix::fs::symlink("../secret", worktree.join("outside")).unwrap();
        std::os::unix::fs::symlink("missing", worktree.join("dangling")).unwrap();
        std::os::unix::fs::symlink(".", worktree.join("itself")).unwrap();
        let root = Root::open(&worktree).unwrap();

        assert!(matches!(
            resolve_editor_source(&root, Path::new("guide")).unwrap(),
            EditorSource::Found { source, .. } if source == Path::new("docs/guide.md")
        ));
        assert!(matches!(
            resolve_editor_source(&root, Path::new("outside")).unwrap(),
            EditorSource::Refused {
                refusal: LinkRefusal::LeavesWorktree,
                ..
            }
        ));
        assert!(matches!(
            resolve_editor_source(&root, Path::new("dangling")).unwrap(),
            EditorSource::Refused {
                refusal: LinkRefusal::Dangling,
                ..
            }
        ));
        assert!(matches!(
            resolve_editor_source(&root, Path::new("itself")).unwrap(),
            EditorSource::WorktreeItself { .. }
        ));
        assert!(resolve_editor_source(&root, Path::new("absent")).is_err());
    }
}
