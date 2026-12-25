//! A worktree file as an editor pane reads and saves it, wherever the
//! worktree is.
//!
//! A pane on this computer reads its worktree directly; a device window's
//! pane asks the device with [`super::RepositoryRequest::ReadFile`] and
//! [`super::RepositoryRequest::WriteFile`], which its daemon answers with the
//! same link resolution, so a link the editor refuses here is refused there.

use crate::fs_safety::{self, FileRevision, ResolveError, Root};
use serde::{Deserialize, Serialize};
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

/// Replaces the regular file at `path` beneath `root` with what `content`
/// reads, keeping its owner, mode, access ACL and extended attributes.
///
/// The replacement is written and synced privately beside the file, then
/// `unchanged` is asked whether the file still holds what the caller
/// expects, and only then renamed over it. Answers the directory-sync
/// failure, if any, once the new content is published: a failure there
/// can't undo the publication, and the caller must take the new content
/// as the file's while saying it may not survive a crash.
pub fn publish_replacement(
    root: &Root,
    path: &Path,
    mut content: impl std::io::Read,
    unchanged: impl FnOnce() -> Result<(), String>,
    sync_parent: impl FnOnce(&Root) -> std::io::Result<()>,
) -> Result<PublishedReplacement, String> {
    let original = fs_safety::open_beneath(root, path).map_err(|error| error.to_string())?;
    let metadata = original.metadata().map_err(|error| error.to_string())?;
    let (parent, target) =
        fs_safety::open_parent_beneath(root, path).map_err(|error| error.to_string())?;
    let (mut file, temporary) =
        fs_safety::create_temporary_in(&parent, 0o600).map_err(|error| error.to_string())?;
    let published = (|| {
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
            return Err("This file has extended attributes that a new copy can't keep, so it was left as it was.".into());
        }
        file.sync_all().map_err(|error| error.to_string())?;
        unchanged()?;
        fs_safety::rename_within(&parent, &temporary, &target).map_err(|error| error.to_string())
    })();
    if let Err(error) = published {
        let _ = fs_safety::unlink_within(&parent, &temporary);
        return Err(error);
    }
    Ok(PublishedReplacement {
        file,
        durability_error: sync_parent(&parent).err().map(|error| error.to_string()),
    })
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
