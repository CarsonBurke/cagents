//! Git repository and worktree services.
//!
//! The service is deliberately synchronous: callers should place potentially slow
//! operations on `spawn_blocking`.  Commands are represented as data before they are
//! executed, which keeps argument handling shell-free and makes every operation
//! straightforward to test with a fake executor.

mod ignored_worktree_files;
#[cfg(any(test, feature = "test-support"))]
#[path = "../tests/support/isolated_git.rs"]
mod isolated_git;
mod managed_worktrees;
pub use ignored_worktree_files::default_disposable_ignored_directories;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use isolated_git::IsolatedGitChild;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use managed_worktrees::{isolated_git_test, retained_managed_fixture_directory};
mod operation_store;
pub use operation_store::{
    PendingOperation, PendingOperationStatus, WorktreeJournalViolation, WorktreeOperationStore,
};
mod private_index;
pub use private_index::{IndexCopy, PrivateIndexes};
#[cfg(feature = "ui")]
mod stale_worktree_lock;
#[cfg(feature = "ui")]
pub use stale_worktree_lock::WorktreeLockStatus;
mod worktree_setup_intent;
pub use worktree_setup_intent::{WorktreeSetupIntent, WorktreeSetupPlan};

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
    ffi::{OsStr, OsString},
    fmt, fs,
    io::{self, Read},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

mod complete_inventory;
mod default_branch;
mod discard_checkout;
pub use discard_checkout::DiscardCheckout;
#[cfg(feature = "host")]
pub use discard_checkout::check_checkout_location;
mod mention_files;
pub use mention_files::{
    MAX_MENTION_FILES_BYTES, MENTION_FILES_ARGUMENTS, MentionFilesDigest, MentionFilesRead,
    MentionFilesUnavailable, mention_files_failure, mention_paths,
};
pub mod editor_file;
#[cfg(test)]
mod fetch_tests;
mod request;
mod review;
pub use crate::git_lock::GitFileLock;
pub use request::{
    GitHubRead, RepositoryReply, RepositoryRequest, UNREADABLE_REQUEST, predates_request,
};
pub use review::{PullRequestGit, ReviewAnswer, ReviewFailure, ReviewOperation};
mod pr_checkout;
mod pr_creation;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_fixture {
    #[cfg(feature = "test-support")]
    pub use super::worktree_setup_intent::settled_setup_creation_fixture;
    pub mod git;
    pub use crate::test_fixture::isolated_case::isolated_fixture_case;
}
pub use pr_checkout::{
    ExistingPrCheckoutPlan, ExistingPrCheckoutRequest, PrCheckoutDisposition, PrCheckoutFailure,
    PrCheckoutFailureKind, PrCheckoutTracking, VerifiedPrCheckout,
};
pub use pr_creation::PrWorktreeCreationConsent;

use crate::fs_safety;
use crate::model::{OperationId, WorktreeId};
#[cfg(all(test, feature = "ui"))]
use crate::persistence::StateStore;
pub use cagents_repository::git::{RemoteRecord, ValidatedBranchName, ValidationError};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

#[cfg(all(test, not(feature = "host")))]
use crate::process::WaitEvent;
#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(all(test, not(feature = "host")))]
use std::{
    io::Write,
    process::{Command, Stdio},
    sync::mpsc,
};

pub use crate::process::{
    CLEANUP_GRACE, DEFAULT_STDERR_LIMIT, SIGKILL, SIGTERM, TERMINATION_GRACE, process_failure,
    signal_process_group,
};
pub use crate::process::{
    CancellationToken, CommandSpec, FAILURE_DETAIL_LIMIT, ProcessExecutor, ProcessFailure,
    ProcessFailureKind, ProcessOutput, SystemProcessExecutor,
};

const ZERO_SHA1: &str = "0000000000000000000000000000000000000000";

/// Commits returned by one [`RepositoryService::history`] page.
pub const HISTORY_PAGE_SIZE: u32 = 200;

/// Largest single side of a comparison that is read into memory as text.
///
/// It matches `diff_view::MAX_TEXT_DIFF_BYTES_PER_SIDE`, so a side this service
/// hands over as [`DiffSide::Text`] is always a side the diff engine will
/// actually align instead of rejecting as oversize.
pub const MAX_DIFF_SIDE_BYTES: u64 = 16 * 1024 * 1024;

/// Bytes inspected when deciding whether content is binary. Git uses the same
/// leading-window heuristic, so a file this service calls binary is a file Git
/// also refuses to diff as text.
const BINARY_SNIFF_BYTES: usize = 8000;

/// One status refresh may inspect many untracked files. Bound aggregate reads
/// and path lookups as well as each file, leaving excess entries unmeasured.
const MAX_UNTRACKED_STATUS_BYTES: u64 = 64 * 1024 * 1024;
const MAX_UNTRACKED_STATUS_FILES: usize = 4096;

/// Stdout budget for each of the two reads in [`RepositoryService::file_inventory`].
///
/// A 100,000-file checkout with 60-byte paths lists in about 6 MiB, and its
/// v2 status grows by roughly 175 bytes per changed path, so a checkout that
/// size with every file changed would pass the executor's general-purpose
/// 16 MiB default. Both reads therefore have an explicit 64 MiB budget.
/// Exceeding either aborts the read with [`ProcessFailureKind::OutputLimit`],
/// never a partial inventory.
pub const MAX_FILE_INVENTORY_OUTPUT_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RepositoryId(pub Uuid);

impl RepositoryId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for RepositoryId {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepositoryInfo {
    pub id: RepositoryId,
    pub selected_path: PathBuf,
    pub common_dir: PathBuf,
    pub git_dir: PathBuf,
    pub worktree_root: Option<PathBuf>,
    pub is_bare: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WorktreeLock {
    pub locked: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeRecord {
    pub id: WorktreeId,
    pub path: PathBuf,
    /// Filesystem birth time when available, never commit time or mtime.
    #[serde(default)]
    pub created_at_unix_ms: Option<i64>,
    pub head_oid: Option<String>,
    pub branch: Option<String>,
    pub detached: bool,
    pub bare: bool,
    pub lock: WorktreeLock,
    pub prunable_reason: Option<String>,
}

/// Filesystem creation evidence for a checkout, when the filesystem supplies it.
pub fn worktree_birth_time(metadata: &std::fs::Metadata) -> Option<i64> {
    metadata
        .created()
        .ok()
        .and_then(|created| created.duration_since(std::time::UNIX_EPOCH).ok())
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
}

/// Keep worktrees that Git would remove along with their registered parent.
/// A prunable registration can still have files on disk, so only confirmed
/// absence makes it safe to ignore.
pub fn refuse_nested_worktrees(path: &Path, records: &[WorktreeRecord]) -> Result<(), String> {
    let canonical_parent = path.canonicalize().ok();
    let nested = records
        .iter()
        .filter(|record| record.path != path)
        .any(|record| {
            if record.path.starts_with(path) {
                return record.prunable_reason.is_none()
                    || !record.path.symlink_metadata().is_err_and(|error| {
                        matches!(
                            error.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                        )
                    });
            }
            // Git can still list a checkout through an alias outside the parent
            // if the checkout directory was moved by hand.
            canonical_parent.as_ref().is_some_and(|parent| {
                record
                    .path
                    .canonicalize()
                    .is_ok_and(|checkout| checkout != *parent && checkout.starts_with(parent))
            })
        });
    if nested {
        return Err(
            "This worktree contains another registered worktree. Move or remove it first.".into(),
        );
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DirtyState {
    pub staged: u32,
    pub unstaged: u32,
    pub untracked: u32,
    pub conflicted: u32,
    pub submodule: u32,
}

impl DirtyState {
    pub fn is_dirty(&self) -> bool {
        self.staged != 0
            || self.unstaged != 0
            || self.untracked != 0
            || self.conflicted != 0
            || self.submodule != 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HeadState {
    Unborn {
        branch: Option<String>,
    },
    Branch {
        name: String,
        oid: String,
    },
    Detached {
        oid: String,
    },
    #[default]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TrackingState {
    #[default]
    NoUpstream,
    Compared {
        upstream: String,
        ahead: u64,
        behind: u64,
    },
    Unknown {
        upstream: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RepoPathError {
    #[error("repository path is empty")]
    Empty,
    #[error("repository path must be relative: {path}")]
    NotRelative { path: String },
    #[error("repository path has an empty component: {path}")]
    EmptyComponent { path: String },
    #[error("repository path may not contain a {component:?} component: {path}")]
    InvalidComponent { path: String, component: String },
    #[error("repository path contains a NUL byte")]
    InteriorNul,
    #[error("repository paths require Unix byte paths")]
    UnsupportedPlatform,
}

/// A worktree-relative path, byte-identical to what Git reported.
///
/// Git speaks bytes: a filename is an arbitrary NUL-free byte string, and the
/// same bytes must come back unchanged when the path is used as a pathspec.
/// Round-tripping through `String` would replace an undecodable byte with
/// U+FFFD and silently select a *different* file, so this type stores the
/// `OsString` and offers a lossy rendering only for display. Construction
/// rejects anything that could name something outside the worktree, which is
/// what makes [`RepoPath::resolve`] safe to hand to the filesystem.
///
/// Git marks a directory it will not look inside — an untracked nested
/// repository — with a trailing separator, in both `status` and `ls-files`.
/// That single trailing separator carries no path information, so it is
/// canonicalized away here and such an entry names the directory itself.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RepoPath(OsString);

impl RepoPath {
    /// Validates raw Git path bytes.
    #[cfg(unix)]
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, RepoPathError> {
        use std::os::unix::ffi::OsStringExt;

        let bytes = canonical_repo_path_bytes(bytes)?;
        Ok(Self(OsString::from_vec(bytes.to_vec())))
    }

    /// Non-Unix targets have no byte-exact path representation, so a path is
    /// rejected outright rather than transcoded into a different filename.
    #[cfg(not(unix))]
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, RepoPathError> {
        canonical_repo_path_bytes(bytes)?;
        Err(RepoPathError::UnsupportedPlatform)
    }

    pub fn parse(value: impl AsRef<OsStr>) -> Result<Self, RepoPathError> {
        Self::from_bytes(value.as_ref().as_encoded_bytes())
    }

    /// The exact bytes Git reported. On Unix these are the filesystem bytes;
    /// no other target can construct a `RepoPath`.
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_encoded_bytes()
    }

    pub fn as_os_str(&self) -> &OsStr {
        &self.0
    }

    pub fn as_path(&self) -> &Path {
        Path::new(&self.0)
    }

    /// A lossy rendering for labels and accessibility strings only. Never feed
    /// this back to Git or the filesystem.
    pub fn display(&self) -> Cow<'_, str> {
        self.0.to_string_lossy()
    }

    /// The final path component, lossily rendered for display.
    pub fn file_name(&self) -> Cow<'_, str> {
        self.as_path()
            .file_name()
            .map(OsStr::to_string_lossy)
            .unwrap_or(Cow::Borrowed(""))
    }

    /// The lowercase extension, or `None` when there is none or it is not
    /// UTF-8. Language selection compares against UTF-8 extension lists, so an
    /// undecodable extension must not match one by accident.
    pub fn extension(&self) -> Option<String> {
        self.as_path()
            .extension()
            .and_then(OsStr::to_str)
            .map(str::to_ascii_lowercase)
    }

    /// The absolute path of this entry inside `worktree`.
    pub fn resolve(&self, worktree: &Path) -> PathBuf {
        worktree.join(self.as_path())
    }

    /// Slash-separated components, as bytes.
    pub fn components(&self) -> impl Iterator<Item = &[u8]> {
        self.as_bytes().split(|byte| *byte == b'/')
    }

    /// The containing directory, or `None` for a top-level entry.
    pub fn parent(&self) -> Option<Self> {
        let bytes = self.as_bytes();
        let separator = bytes.iter().rposition(|byte| *byte == b'/')?;
        Self::from_bytes(&bytes[..separator]).ok()
    }
}

impl fmt::Display for RepoPath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.display())
    }
}

/// Serialized as raw bytes through `serde_bytes`, not as a `PathBuf`: a
/// `PathBuf` field would force the value through `str` in text formats and
/// corrupt any filename that is not UTF-8.
impl Serialize for RepoPath {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serde_bytes::Bytes::new(self.as_bytes()).serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for RepoPath {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let bytes = serde_bytes::ByteBuf::deserialize(deserializer)?;
        Self::from_bytes(bytes.as_ref()).map_err(serde::de::Error::custom)
    }
}

/// Validates Git path bytes and returns the canonical form: exactly one
/// trailing separator, which is how Git names a directory, is removed. A
/// second one is still an empty component and is rejected, so only the form
/// Git actually emits is accepted.
fn canonical_repo_path_bytes(bytes: &[u8]) -> Result<&[u8], RepoPathError> {
    let canonical = match bytes.split_last() {
        Some((b'/', rest)) => rest,
        _ => bytes,
    };
    if canonical.is_empty() {
        return Err(RepoPathError::Empty);
    }
    if canonical.contains(&0) {
        return Err(RepoPathError::InteriorNul);
    }
    let rendering = || String::from_utf8_lossy(canonical).into_owned();
    if canonical[0] == b'/' {
        return Err(RepoPathError::NotRelative { path: rendering() });
    }
    // Validated on raw bytes rather than through `Path::components`, which
    // normalises `.` and repeated separators away instead of reporting them.
    for component in canonical.split(|byte| *byte == b'/') {
        match component {
            b"" => return Err(RepoPathError::EmptyComponent { path: rendering() }),
            b"." | b".." => {
                return Err(RepoPathError::InvalidComponent {
                    path: rendering(),
                    component: String::from_utf8_lossy(component).into_owned(),
                });
            }
            _ => {}
        }
    }
    Ok(canonical)
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum OidError {
    #[error("object id must be 40 or 64 lowercase hexadecimal characters: {0}")]
    Invalid(String),
    #[error("the null object id does not name an object")]
    Null,
}

/// A full Git object id.
///
/// Lowercase hex of SHA-1 or SHA-256 length; Git never prints anything else for
/// `%H`, `rev-parse`, or `for-each-ref`, so accepting anything else would mean
/// passing an unvalidated string back as a revision argument.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Oid(String);

impl Oid {
    pub fn parse(value: impl Into<String>) -> Result<Self, OidError> {
        let value = value.into();
        let valid = matches!(value.len(), 40 | 64)
            && value
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase());
        if valid {
            Ok(Self(value))
        } else {
            Err(OidError::Invalid(value))
        }
    }

    /// Parses an id that must name a real object, rejecting the all-zero id
    /// Git prints for "no object".
    pub fn parse_object(value: impl Into<String>) -> Result<Self, OidError> {
        let oid = Self::parse(value)?;
        if oid.is_null() {
            Err(OidError::Null)
        } else {
            Ok(oid)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_null(&self) -> bool {
        self.0.bytes().all(|byte| byte == b'0')
    }

    /// An abbreviated id for labels. Hex is ASCII, so this never splits a
    /// character.
    pub fn short(&self) -> &str {
        &self.0[..8.min(self.0.len())]
    }
}

impl TryFrom<String> for Oid {
    type Error = OidError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<Oid> for String {
    fn from(value: Oid) -> Self {
        value.0
    }
}

impl fmt::Display for Oid {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// A fully qualified ref name such as `refs/heads/main` or
/// `refs/remotes/origin/main`.
///
/// Comparison bases arrive from GitHub metadata and user selection, so the
/// value that reaches a revision argument must be validated: an unqualified
/// name is ambiguous between a branch, a tag, and a path, and a leading `-`
/// would be read as an option.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ValidatedRefName(String);

impl ValidatedRefName {
    pub fn parse(value: impl Into<String>) -> Result<Self, ValidationError> {
        let value = value.into();
        match value.strip_prefix("refs/") {
            Some(rest) if ValidatedBranchName::parse(rest).is_ok() => Ok(Self(value)),
            _ => Err(ValidationError::InvalidBase(value)),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The name without its `refs/heads/` or `refs/remotes/` prefix, for
    /// display only.
    pub fn short_name(&self) -> &str {
        self.0
            .strip_prefix("refs/heads/")
            .or_else(|| self.0.strip_prefix("refs/remotes/"))
            .or_else(|| self.0.strip_prefix("refs/tags/"))
            .unwrap_or(&self.0)
    }
}

impl TryFrom<String> for ValidatedRefName {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<ValidatedRefName> for String {
    fn from(value: ValidatedRefName) -> Self {
        value.0
    }
}

impl fmt::Display for ValidatedRefName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Which of Git's three views of a path a change belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeArea {
    /// HEAD to index.
    Staged,
    /// Index to worktree.
    Unstaged,
    Untracked,
    Conflict,
}

/// One porcelain-v2 status code.
///
/// `Unknown` keeps a future Git status letter from failing the whole snapshot;
/// every code Git documents today has a named variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
    TypeChanged,
    Untracked,
    Ignored,
    Unmerged,
    Unknown(char),
}

/// The seven unmerged code pairs Git reports in a porcelain-v2 `u` record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictKind {
    /// `DD`
    BothDeleted,
    /// `AU`
    AddedByUs,
    /// `UD`
    DeletedByThem,
    /// `UA`
    AddedByThem,
    /// `DU`
    DeletedByUs,
    /// `AA`
    BothAdded,
    /// `UU`
    BothModified,
}

impl ChangeKind {
    /// The status letter Git reports for this kind in one half of an XY code.
    pub fn code(self) -> u8 {
        match self {
            Self::Modified => b'M',
            Self::TypeChanged => b'T',
            Self::Added => b'A',
            Self::Deleted => b'D',
            Self::Renamed => b'R',
            Self::Copied => b'C',
            Self::Unmerged => b'U',
            Self::Untracked => b'?',
            Self::Ignored => b'!',
            // `change_kind_from_code` only stores a single byte here.
            Self::Unknown(code) => u8::try_from(code).unwrap_or(b'?'),
        }
    }
}

impl ConflictKind {
    /// The XY pair Git reports for this conflict.
    pub fn code(self) -> [u8; 2] {
        match self {
            Self::BothDeleted => *b"DD",
            Self::AddedByUs => *b"AU",
            Self::DeletedByThem => *b"UD",
            Self::AddedByThem => *b"UA",
            Self::DeletedByUs => *b"DU",
            Self::BothAdded => *b"AA",
            Self::BothModified => *b"UU",
        }
    }
}

/// One changed path in one area.
///
/// A path that is modified in the index *and* again in the worktree produces
/// two of these, because staging, discarding, and diffing all act on one area
/// at a time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedPath {
    pub path: RepoPath,
    /// The rename or copy source, on the entry whose kind is a rename or copy.
    pub old_path: Option<RepoPath>,
    pub area: ChangeArea,
    pub kind: ChangeKind,
    pub conflict: Option<ConflictKind>,
    pub submodule: bool,
    /// `None` until text has actually been measured. Untracked text is measured
    /// against absence; binary, conflicted, and unreadable paths stay unmeasured.
    pub added_lines: Option<u64>,
    pub removed_lines: Option<u64>,
    /// The object the index holds for this path, on a tracked change. A
    /// path staged again with different contents keeps its status code, and
    /// this is what tells its staged and unstaged comparisons are out of date.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_oid: Option<String>,
    /// Whether a side this entry compares is a symbolic link or a
    /// submodule's commit rather than a file's contents, as Git's modes say
    /// for a tracked change and the file's own type says for an untracked
    /// one; `None` when that isn't known. An edit written through a link
    /// changed its target, not the link this entry's diff shows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<bool>,
}

/// One path in a committed comparison (branch or commit diff), which has no
/// index/worktree area and cannot be conflicted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffEntry {
    pub path: RepoPath,
    pub old_path: Option<RepoPath>,
    pub kind: ChangeKind,
    pub added_lines: Option<u64>,
    pub removed_lines: Option<u64>,
}

/// A branch comparison whose entries and endpoints belong to the same range,
/// even if HEAD or the base ref moves while Git is reading it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchComparison {
    pub base_ref: ValidatedRefName,
    pub base_oid: Oid,
    pub head: Oid,
    pub merge_base: Oid,
    pub entries: Vec<DiffEntry>,
}

/// A pull request's endpoints, fetched into the private ref namespace so the
/// comparison can be read without checking anything out.
///
/// `head` is the commit the caller asked for, proven equal to what the remote
/// served; `merge_base` is computed locally against `base_tip`, which is the
/// base branch as the remote had it at fetch time. The two refs are display
/// handles only: every comparison built from this range names the object ids.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestRange {
    pub number: u64,
    /// The base branch by the name the forge and the user know it, e.g. `main`.
    pub base_branch: ValidatedBranchName,
    /// The private mirror of `refs/pull/<number>/head`.
    pub head_mirror: ValidatedRefName,
    /// The private mirror of the base branch's remote tip.
    pub base_mirror: ValidatedRefName,
    pub head: Oid,
    pub base_tip: Oid,
    pub merge_base: Oid,
}

impl PullRequestRange {
    /// The comparison this range reviews. Its display ref is the base branch's
    /// public name, never the private mirror the fetch wrote.
    pub fn basis(&self) -> DiffBasis {
        DiffBasis::PullRequest {
            number: self.number,
            base_ref: ValidatedRefName::parse(self.base_branch.full_ref())
                .expect("a validated branch name is a valid ref name"),
            head: self.head.clone(),
            merge_base: self.merge_base.clone(),
        }
    }
}

/// The private ref namespace pull request fetches write to. It is outside
/// `refs/heads`, `refs/remotes` and `refs/tags`, so [`RepositoryService::refs_command`]
/// never lists it, no branch picker offers it, and a push cannot select it.
pub const PULL_REQUEST_REF_NAMESPACE: &str = "refs/cagents/pull";

/// The pull request number a private ref names, or `None` for anything that
/// is not a `<number>/head` or `<number>/base` ref in the namespace.
fn pull_request_ref_number(name: &str) -> Option<u64> {
    let rest = name
        .strip_prefix(PULL_REQUEST_REF_NAMESPACE)?
        .strip_prefix('/')?;
    let (number, kind) = rest.split_once('/')?;
    if !matches!(kind, "head" | "base") || number.starts_with('0') {
        return None;
    }
    number.parse().ok().filter(|number| *number != 0)
}

/// Whether a refused fetch says the remote has no such ref, as opposed to
/// a network, authentication, or signal failure that names no ref at all.
/// Git has reported a missing ref this way since long before anything this
/// application supports, and the message is not localized.
fn base_ref_is_missing(failure: &ProcessFailure) -> bool {
    failure.kind == ProcessFailureKind::Exit
        && String::from_utf8_lossy(&failure.stderr).contains("couldn't find remote ref")
}

/// The private refs one pull request's fetch owns.
pub fn pull_request_refs(
    number: u64,
) -> Result<(ValidatedRefName, ValidatedRefName), ValidationError> {
    if number == 0 {
        return Err(ValidationError::InvalidBase("pull request 0".into()));
    }
    Ok((
        ValidatedRefName::parse(format!("{PULL_REQUEST_REF_NAMESPACE}/{number}/head"))?,
        ValidatedRefName::parse(format!("{PULL_REQUEST_REF_NAMESPACE}/{number}/base"))?,
    ))
}

/// Independent source-control and file-browser demand. Neither collapsed changes
/// nor background branch/HEAD checks need an untracked scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotOptions {
    pub untracked_changes: bool,
    pub untracked_files: bool,
}

impl Default for SnapshotOptions {
    fn default() -> Self {
        Self {
            untracked_changes: true,
            untracked_files: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct StatusSnapshot {
    /// This read deliberately skipped untracked files; zero is not authoritative.
    #[serde(default)]
    pub untracked_omitted: bool,
    pub head: HeadState,
    pub tracking: TrackingState,
    pub dirty: DirtyState,
    /// Every changed path, one entry per area. `dirty` stays derived from the
    /// same records so existing badges keep counting exactly what they did
    /// before this field existed.
    #[serde(default)]
    pub entries: Vec<ChangedPath>,
}

impl StatusSnapshot {
    /// Entries in one area, in Git's reporting order.
    pub fn area(&self, area: ChangeArea) -> impl Iterator<Item = &ChangedPath> {
        self.entries.iter().filter(move |entry| entry.area == area)
    }

    /// The checked-out branch, or `None` when HEAD is detached or unknown.
    pub fn branch(&self) -> Option<&str> {
        match &self.head {
            HeadState::Branch { name, .. } => Some(name),
            HeadState::Unborn { branch } => branch.as_deref(),
            HeadState::Detached { .. } | HeadState::Unknown => None,
        }
    }
}

/// One row of the synthesized file tree.
///
/// Directory rows exist only in memory: they are derived from the paths Git
/// listed. Shallow filesystem listings can supply explicit directory leaves
/// without recursively walking their descendants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTreeEntry {
    pub path: RepoPath,
    /// Number of ancestors, for indentation in a flat virtualized list.
    pub depth: usize,
    pub directory: bool,
}

#[derive(Debug, Default)]
struct FileTreeNode {
    children: BTreeMap<Vec<u8>, FileTreeNode>,
    file: bool,
}

/// Expands a flat path list into a pre-order tree of directory and file rows,
/// directories first and in [`natural_name_order`] within each level.
pub fn build_file_tree(paths: &[RepoPath]) -> Vec<FileTreeEntry> {
    build_file_tree_with_directories(paths, &[])
}

/// Same tree as [`build_file_tree`], plus directory-only leaves that have no
/// files listed yet. Used by shallow folder listings so collapsed trees can
/// show a folder before its children have been read.
pub fn build_file_tree_with_directories(
    files: &[RepoPath],
    directories: &[RepoPath],
) -> Vec<FileTreeEntry> {
    let mut root = FileTreeNode::default();
    for path in files {
        let mut node = &mut root;
        let mut components = path.components().peekable();
        while let Some(component) = components.next() {
            node = node.children.entry(component.to_vec()).or_default();
            if components.peek().is_none() {
                node.file = true;
            }
        }
    }
    for path in directories {
        let mut node = &mut root;
        for component in path.components() {
            node = node.children.entry(component.to_vec()).or_default();
        }
    }
    let mut rows = Vec::with_capacity(files.len() + directories.len());
    emit_file_tree(&root, &mut Vec::new(), 0, &mut rows);
    rows
}

/// How a file browser orders names: ASCII letters without regard to case, and
/// runs of digits by their value, so `Note 2` comes before `Note 10` and
/// `readme.md` sits beside `README.md` rather than after every capitalized
/// name. Names that read the same (`a1` and `a01`, `Readme` and `README`) fall
/// back to their bytes, so the order is total and stable across listings.
pub fn natural_name_order(left: &[u8], right: &[u8]) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (mut i, mut j) = (0, 0);
    loop {
        let (Some(&a), Some(&b)) = (left.get(i), right.get(j)) else {
            return (left.len() - i)
                .cmp(&(right.len() - j))
                .then_with(|| left.cmp(right));
        };
        if a.is_ascii_digit() && b.is_ascii_digit() {
            fn digits(name: &[u8], start: usize) -> (&[u8], usize) {
                let end = name[start..]
                    .iter()
                    .position(|byte| !byte.is_ascii_digit())
                    .map_or(name.len(), |length| start + length);
                let value = &name[start..end];
                let leading = value.iter().take_while(|&&byte| byte == b'0').count();
                (&value[leading..], end)
            }
            let ((a, end_a), (b, end_b)) = (digits(left, i), digits(right, j));
            let order = a.len().cmp(&b.len()).then_with(|| a.cmp(b));
            if order != Ordering::Equal {
                return order;
            }
            (i, j) = (end_a, end_b);
        } else {
            let order = a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase());
            if order != Ordering::Equal {
                return order;
            }
            (i, j) = (i + 1, j + 1);
        }
    }
}

fn emit_file_tree(
    node: &FileTreeNode,
    prefix: &mut Vec<u8>,
    depth: usize,
    rows: &mut Vec<FileTreeEntry>,
) {
    let mut children: Vec<_> = node.children.iter().collect();
    children.sort_unstable_by(|(left, _), (right, _)| natural_name_order(left, right));
    for directory in [true, false] {
        for &(name, child) in children
            .iter()
            .filter(|(_, child)| if directory { !child.file } else { child.file })
        {
            let restore = prefix.len();
            if !prefix.is_empty() {
                prefix.push(b'/');
            }
            prefix.extend_from_slice(name);
            // Every component came from an already validated `RepoPath`, so a
            // rejection here is impossible; skipping rather than panicking
            // keeps a future validation change from taking the tree down.
            if let Ok(path) = RepoPath::from_bytes(prefix) {
                rows.push(FileTreeEntry {
                    path,
                    depth,
                    directory,
                });
            }
            if directory {
                emit_file_tree(child, prefix, depth + 1, rows);
            }
            prefix.truncate(restore);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalRefRecord {
    /// The full ref name, retained so it can be used as a revision argument.
    pub name: ValidatedRefName,
    pub oid: Oid,
    /// The configured upstream's full ref name, when there is one.
    pub upstream: Option<ValidatedRefName>,
    pub head: bool,
}

/// One remote-tracking branch.
///
/// A symbolic ref is never one of these: see [`RemoteHead`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteRefRecord {
    pub name: ValidatedRefName,
    pub oid: Oid,
    /// Remote name parsed out of `refs/remotes/<remote>/<branch>`, split at
    /// the same point [`RemoteHead::remote`] is, so a remote whose own name
    /// contains a slash is named identically by both and the two can be
    /// joined on this field. `git remote add te/am` is legal, and taking the
    /// first component alone gave `te` here against `te/am` there.
    pub remote: String,
    pub branch: String,
}

/// Configured remote names can contain slashes. Assign a cached ref to its
/// longest matching remote before interpreting the remaining branch name.
fn configured_remote_branch<'a>(
    reference: &'a RemoteRefRecord,
    remotes: &'a [RemoteRecord],
) -> Option<(&'a str, &'a str)> {
    remotes
        .iter()
        .filter_map(|remote| {
            reference
                .name
                .as_str()
                .strip_prefix(&format!("refs/remotes/{}/", remote.name))
                .map(|branch| (remote.name.as_str(), branch))
        })
        .max_by_key(|(remote, _)| remote.len())
}

/// A remote's default branch: the target of `refs/remotes/<remote>/HEAD`.
///
/// That ref is a symbolic ref rather than a branch — it has no commit of its
/// own and every clone has one — so it is reported here instead of among the
/// remote-tracking branches, where it would otherwise appear as a branch
/// literally named `HEAD` beside the branch it points at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteHead {
    /// The remote this pointer belongs to, taken as everything between
    /// `refs/remotes/` and the trailing `/HEAD`, so a remote whose own name
    /// contains a slash is named in full. This is the unambiguous half of the
    /// pair: `HEAD` is always the last component, while
    /// [`RemoteRefRecord::remote`] has to be split against the remote names
    /// these entries establish.
    pub remote: String,
    /// The remote-tracking ref it points at. The ref need not exist: a
    /// symbolic ref survives the deletion of its target.
    pub target: ValidatedRefName,
}

/// Everything one `for-each-ref` walk yields.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RefListing {
    pub local: Vec<LocalRefRecord>,
    pub remote: Vec<RemoteRefRecord>,
    pub remote_heads: Vec<RemoteHead>,
}

/// The files one worktree offers, split by whether Git tracks them.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WorkingFiles {
    /// Tracked and untracked paths together, excluding ignored ones,
    /// deduplicated and sorted: the file tree shows both.
    pub paths: Vec<RepoPath>,
    /// How many of `paths` Git tracks; the remainder are untracked. A count
    /// rather than a second list, because nothing needs the tracked paths on
    /// their own and duplicating the listing of a large worktree to answer one
    /// number would not be free.
    pub tracked_count: usize,
    /// Ignored entries for file browsing, read separately from source control.
    #[serde(default)]
    pub ignored: Vec<RepoPath>,
    #[serde(default)]
    pub ignored_directories: Vec<RepoPath>,
    /// Failed lazy folder reads, retained until the user explicitly retries.
    #[serde(default)]
    pub ignored_directory_errors: std::collections::BTreeMap<RepoPath, String>,
}

/// The working-file listing and status behind one repository file-list read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileInventory {
    /// Indexed and untracked files, with the same contract as [`WorkingFiles`].
    /// Status-only paths, such as staged deletions, remain in `status.entries`.
    pub files: WorkingFiles,
    pub status: StatusSnapshot,
    pub digest: FileInventoryDigest,
}

/// SHA-256 of both length-prefixed, raw NUL-delimited outputs behind one
/// [`FileInventory`]. Equal digests let a caller detect an unchanged read
/// without parsing it, comparing lossy display paths, or conflating the
/// listing with status records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileInventoryDigest([u8; 32]);

/// What one [`RepositoryService::file_inventory`] read found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileInventoryRead {
    /// Git's raw output is byte-for-byte what the caller's digest describes,
    /// so nothing was parsed.
    Unchanged,
    Changed(Box<FileInventory>),
}

/// Identifies everything one [`RepositorySnapshot`] was read from; see
/// [`RepositoryService::snapshot_if_changed`]. Opaque: it is only ever
/// compared with the digest of a later read of the same worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SnapshotDigest([u8; 32]);

#[cfg(any(test, feature = "test-support"))]
impl SnapshotDigest {
    /// A digest no read produces, for tests of what holds one.
    pub fn fixture(seed: u8) -> Self {
        Self([seed; 32])
    }
}

/// What one [`RepositoryService::snapshot_if_changed`] read found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SnapshotRead {
    /// The worktree reads exactly as the caller's digest describes, so the
    /// snapshot it holds still stands and nothing past the listing was read.
    Unchanged,
    Changed {
        snapshot: Box<RepositorySnapshot>,
        /// `None` when a changed file was written too recently to be told
        /// apart from a later write; the next read is then a full one.
        digest: Option<SnapshotDigest>,
    },
}

/// A file modified at most this long before a snapshot read began may be
/// modified again with the same timestamp, so its identity proves nothing.
/// Two seconds covers the coarsest timestamps a worktree may sit on (FAT's).
pub const SNAPSHOT_RACY_WINDOW: Duration = Duration::from_secs(2);

/// The reads [`RepositoryService::snapshot_if_changed`] decides on.
struct SnapshotListing {
    status: StatusSnapshot,
    status_output: Vec<u8>,
    files: ProcessOutput,
    remotes_command: CommandSpec,
    remotes: ProcessOutput,
    refs: ProcessOutput,
    /// Read with the listing because finishing or skipping a step need not
    /// change anything else it holds: an empty cherry-pick starts and ends
    /// on a clean tree at the same HEAD.
    operation: Option<InProgressOperation>,
}

/// The paths one worktree's index tracks, for watching them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IndexPaths {
    /// Sorted, with conflict stages collapsed into one path.
    pub paths: Vec<RepoPath>,
    /// Whether any entry is a gitlink: a submodule, whose contents the index
    /// does not list.
    pub gitlinks: bool,
}

/// Everything the source-control surfaces need about one worktree in one shot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepositorySnapshot {
    pub status: StatusSnapshot,
    pub files: WorkingFiles,
    pub remotes: Vec<RemoteRecord>,
    pub local_refs: Vec<LocalRefRecord>,
    /// Real remote-tracking branches only.
    pub remote_refs: Vec<RemoteRefRecord>,
    /// One entry per remote whose `HEAD` pointer this repository has fetched.
    pub remote_heads: Vec<RemoteHead>,
    /// The merge, rebase, cherry-pick or revert this worktree stopped in.
    #[serde(default)]
    pub operation: Option<InProgressOperation>,
}

impl RepositorySnapshot {
    /// The default branch a remote advertises, or `None` when this repository
    /// has no `refs/remotes/<remote>/HEAD` — which a remote added by hand,
    /// rather than by cloning, never gets.
    pub fn remote_head(&self, remote: &str) -> Option<&ValidatedRefName> {
        self.remote_heads
            .iter()
            .find(|head| head.remote == remote)
            .map(|head| &head.target)
    }

    /// The branch comparison base to open with, or `None` when nothing
    /// resolves.
    ///
    /// The upstream's symbolic remote HEAD is tried first, then
    /// `refs/remotes/origin/HEAD`. A name is never guessed: without a
    /// resolvable symbolic HEAD the caller must show the ref selector.
    #[must_use]
    pub fn default_branch_base(&self) -> Option<&ValidatedRefName> {
        let upstream_remote = self
            .local_refs
            .iter()
            .find(|record| record.head)
            .and_then(|record| record.upstream.as_ref())
            .and_then(|upstream| {
                self.remote_refs
                    .iter()
                    .find(|record| record.name == *upstream)
                    .map(|record| record.remote.as_str())
            });
        upstream_remote
            .and_then(|remote| self.remote_head(remote))
            .or_else(|| self.remote_head("origin"))
    }
}

/// A multi-step Git operation that stopped part-way and is waiting for the
/// user to conclude or abandon it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationKind {
    Merge,
    Rebase,
    CherryPick,
    Revert,
}

impl OperationKind {
    /// The Git subcommand that owns `--continue` and `--abort` for this
    /// operation.
    pub const fn command(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Rebase => "rebase",
            Self::CherryPick => "cherry-pick",
            Self::Revert => "revert",
        }
    }

    /// The operation as a person names it, in a sentence's middle.
    pub const fn noun(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Rebase => "rebase",
            Self::CherryPick => "cherry-pick",
            Self::Revert => "revert",
        }
    }
}

/// The operation a worktree is in the middle of, read from the state files
/// Git leaves in the worktree's administrative directory.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct InProgressOperation {
    pub kind: OperationKind,
    /// True when `MERGE_HEAD`, `CHERRY_PICK_HEAD` or `REVERT_HEAD` names the
    /// commit being brought in, so a commit concludes this step. Only a merge
    /// may be concluded with an index equal to `HEAD`'s tree; Git refuses
    /// an empty cherry-pick or revert commit, which `--skip` drops instead.
    /// Always false for a rebase, whose steps `--continue` commits.
    pub pending_commit: bool,
    /// True when a cherry-pick or revert sequence has further commits to
    /// apply after this one, so concluding it takes `--continue` rather than
    /// only a commit.
    pub sequence: bool,
    /// What the operation is bringing in: the branch a rebase is replaying,
    /// or the subject line of the commit a cherry-pick or revert applies.
    pub subject: Option<String>,
    /// The rebase step this stopped at and the number of steps, when Git
    /// recorded both.
    pub progress: Option<(u32, u32)>,
    /// The commit message Git prepared for the commit that concludes this
    /// step: `MERGE_MSG` without its comment lines for a merge, cherry-pick
    /// or revert, and the stopped commit's message for a rebase.
    pub message: Option<String>,
}

/// The longest `MERGE_MSG` adopted as a commit draft. Git writes the message
/// it prepared plus a conflict list; anything larger is not a draft anyone
/// typed and is left for the user to write.
const MERGE_MESSAGE_LIMIT: u64 = 64 * 1024;

/// A prepared commit message no longer than [`MERGE_MESSAGE_LIMIT`], or
/// `None` when it is missing, unreadable or longer.
fn read_bounded_message(path: &Path) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(MERGE_MESSAGE_LIMIT + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MERGE_MESSAGE_LIMIT)
        .then(|| String::from_utf8_lossy(&bytes).into_owned())
}

/// The state files and directories [`RepositoryService::in_progress_operation`]
/// reads, in the order it asks Git to locate them.
///
/// `CHERRY_PICK_HEAD` and `REVERT_HEAD` are not among them: the reftable
/// backend keeps those pseudo-refs in the ref store rather than as files, so
/// Git resolves them. Git still writes `MERGE_HEAD` and `MERGE_MSG` as files
/// under every backend.
const OPERATION_STATE_PATHS: [&str; 5] = [
    "MERGE_HEAD",
    "rebase-merge",
    "rebase-apply",
    "sequencer",
    "MERGE_MSG",
];

/// The marker width Git uses when no `conflict-marker-size` attribute
/// overrides it.
pub const DEFAULT_CONFLICT_MARKER_SIZE: usize = 7;

/// The widest `conflict-marker-size` scanned for, which bounds the scan's
/// line buffer. A larger attribute value is clamped to it, so markers wider
/// than this are not recognized and staging such a file is not questioned.
const MAX_CONFLICT_MARKER_SIZE: usize = 4096;

/// Whether `reader` holds a line that opens or closes a conflict block:
/// exactly `width` `<` or `>` at the start of a line, followed by a space or
/// the line's end. Git writes both around every conflict, in the merge and
/// diff3 styles alike; the `=======` separator alone is not counted, because
/// it is also a Markdown and reStructuredText heading underline.
///
/// The scan reads in bounded chunks and keeps only a line's first `width + 1`
/// bytes, so a very large or single-line file costs no more memory than a
/// small one. A NUL byte ends it with no markers found: Git does not write
/// text conflict markers into a file it merged as binary.
pub fn scan_conflict_markers(
    reader: &mut impl Read,
    width: usize,
    cancellation: &CancellationToken,
) -> io::Result<bool> {
    let width = width.clamp(1, MAX_CONFLICT_MARKER_SIZE);
    let mut chunk = [0_u8; 64 * 1024];
    // The first `width + 1` bytes of the current line.
    let mut prefix = vec![0_u8; width + 1];
    let mut used = 0;
    let marker = |prefix: &[u8], used: usize| {
        used >= width
            && (prefix[..width].iter().all(|byte| *byte == b'<')
                || prefix[..width].iter().all(|byte| *byte == b'>'))
            && (used == width || matches!(prefix[width], b' ' | b'\t' | b'\r'))
    };
    loop {
        if cancellation.is_cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "conflict marker scan cancelled",
            ));
        }
        let length = match reader.read(&mut chunk) {
            Ok(length) => length,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        if length == 0 {
            return Ok(marker(&prefix, used));
        }
        for byte in &chunk[..length] {
            match *byte {
                0 => return Ok(false),
                b'\n' => {
                    if marker(&prefix, used) {
                        return Ok(true);
                    }
                    used = 0;
                }
                byte if used < prefix.len() => {
                    prefix[used] = byte;
                    used += 1;
                    if used == prefix.len() && marker(&prefix, used) {
                        return Ok(true);
                    }
                }
                _ => {}
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HistoryRevision {
    #[default]
    Head,
    Reference {
        name: ValidatedRefName,
    },
    Object {
        oid: Oid,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryRequest {
    pub worktree: PathBuf,
    pub revision: HistoryRevision,
    /// Zero-based page; each page holds [`HISTORY_PAGE_SIZE`] commits.
    pub page: u32,
    /// Restricts the walk to one path when set.
    pub path: Option<RepoPath>,
}

/// An author or committer signature with its own recorded UTC offset, so a
/// commit renders in the timezone it was made in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitIdentity {
    pub name: String,
    pub email: String,
    /// Seconds since the Unix epoch.
    pub timestamp: i64,
    /// Offset from UTC in minutes, as recorded in the commit.
    pub offset_minutes: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitSummary {
    pub oid: Oid,
    /// First parent first; empty for a root commit.
    pub parents: Vec<Oid>,
    pub author: CommitIdentity,
    pub committer: CommitIdentity,
    pub subject: String,
    /// Message body after the subject, with trailing newlines removed.
    pub body: String,
}

/// Which pair of trees a comparison is between.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "basis", rename_all = "snake_case")]
pub enum DiffBasis {
    /// Index to worktree — the unstaged view.
    IndexToWorktree,
    /// HEAD to index — the staged view.
    HeadToIndex,
    /// An immutable merge-base-to-HEAD range; `base_ref` is its display label.
    MergeBaseToHead {
        base_ref: ValidatedRefName,
        head: Oid,
        merge_base: Oid,
    },
    /// One commit against a chosen parent; `None` for a root commit.
    CommitToParent { oid: Oid, parent: Option<Oid> },
    /// A pull request's merge base to its head, both fetched into the private
    /// namespace [`RepositoryService::fetch_pull_request_range`] owns. It is
    /// immutable like [`Self::MergeBaseToHead`], but its head is not HEAD and
    /// its chrome names the pull request rather than the checked-out branch.
    PullRequest {
        number: u64,
        base_ref: ValidatedRefName,
        head: Oid,
        merge_base: Oid,
    },
}

impl DiffBasis {
    /// Whether the comparison names immutable objects, so a working-tree
    /// mutation or a background refresh can neither change nor invalidate it.
    pub fn is_immutable(&self) -> bool {
        match self {
            Self::IndexToWorktree | Self::HeadToIndex => false,
            Self::MergeBaseToHead { .. }
            | Self::CommitToParent { .. }
            | Self::PullRequest { .. } => true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffRequest {
    pub worktree: PathBuf,
    pub basis: DiffBasis,
    pub path: RepoPath,
    /// Rename or copy source; the old side reads it instead of `path`.
    pub old_path: Option<RepoPath>,
}

/// One side of a comparison.
///
/// Only [`DiffSide::Text`] is UTF-8 content. Bytes are never decoded lossily:
/// a non-UTF-8 or binary side is reported as metadata so the UI shows what it
/// is instead of an editable buffer full of replacement characters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiffSide {
    /// The path does not exist on this side: added, deleted, or untracked.
    Absent,
    Text {
        text: String,
        bytes: u64,
    },
    Binary {
        bytes: u64,
    },
    InvalidUtf8 {
        bytes: u64,
    },
    /// Larger than [`MAX_DIFF_SIDE_BYTES`]; never partially read.
    Oversize {
        bytes: u64,
    },
    /// A gitlink: the recorded commit of a submodule, not a blob.
    Submodule {
        oid: Option<Oid>,
    },
    Symlink {
        target: PathBuf,
    },
    /// A worktree entry that is neither a regular file nor a symlink.
    NotRegularFile,
    Unreadable {
        reason: String,
    },
}

impl DiffSide {
    /// UTF-8 content, when this side has any.
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Text { text, .. } => Some(text),
            _ => None,
        }
    }

    /// True when a text diff can be computed from this side; [`Self::Absent`]
    /// counts, because an added or deleted file compares against nothing.
    pub fn is_diffable(&self) -> bool {
        matches!(self, Self::Absent | Self::Text { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiffContent {
    Comparison {
        old: DiffSide,
        new: DiffSide,
        /// Human-readable side labels, e.g. `HEAD` and `Index`.
        old_label: String,
        new_label: String,
    },
    /// An unmerged path, read from index stages 1, 2 and 3 plus the worktree.
    /// A missing stage-0 blob is never reported as an empty added side.
    Unmerged {
        base: DiffSide,
        ours: DiffSide,
        theirs: DiffSide,
        worktree: DiffSide,
    },
}

/// A path chosen for a mutation, carrying its rename source so both halves of
/// a rename are acted on together.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathSelection {
    pub path: RepoPath,
    /// The rename source. Never a copy source: a copy leaves its source in
    /// place as an independent file, whose own changes a mutation of the copy
    /// must not stage, unstage or discard.
    pub old_path: Option<RepoPath>,
}

impl PathSelection {
    pub fn new(path: RepoPath) -> Self {
        Self {
            path,
            old_path: None,
        }
    }

    /// The selection that acts on exactly this row. A copy's source stays on
    /// the row for its diff, but only a rename's source belongs to the change.
    pub fn from_changed_path(entry: &ChangedPath) -> Self {
        Self {
            path: entry.path.clone(),
            old_path: entry
                .old_path
                .clone()
                .filter(|_| entry.kind == ChangeKind::Renamed),
        }
    }
}

/// Flattens a selection into the pathspec list a Git mutation receives.
///
/// A rename contributes both halves — staging only the destination would leave
/// the source's deletion behind — and duplicates are removed so overlapping
/// selections cannot list a path twice.
pub fn selection_pathspecs(selection: &[PathSelection]) -> Vec<RepoPath> {
    let mut paths = Vec::with_capacity(selection.len() * 2);
    let mut seen = HashSet::new();
    for entry in selection {
        for path in [entry.old_path.as_ref(), Some(&entry.path)]
            .into_iter()
            .flatten()
        {
            if seen.insert(path.clone()) {
                paths.push(path.clone());
            }
        }
    }
    paths
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageRequest {
    pub worktree: PathBuf,
    pub selection: Vec<PathSelection>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnstageRequest {
    pub worktree: PathBuf,
    pub selection: Vec<PathSelection>,
}

/// Hunks of one file's diff to apply to the index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexPatchRequest {
    pub worktree: PathBuf,
    pub path: RepoPath,
    /// The index text the hunks were cut from. The patch applies only while
    /// the index entry still holds exactly these bytes, so it never lands on
    /// text the user was not shown.
    pub index: String,
    /// The patch's `@@` sections, with no file header.
    pub hunks: String,
    /// When staging, the working-tree text the added lines were read from;
    /// `None` when they come from the index or HEAD, as unstaging's do.
    pub worktree_text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscardRequest {
    pub worktree: PathBuf,
    /// Tracked paths, restored from the index.
    pub tracked: Vec<PathSelection>,
    /// Untracked paths, deleted from the worktree.
    pub untracked: Vec<RepoPath>,
    /// The user's explicit confirmation. Discard destroys work that exists
    /// nowhere else, so the service refuses to run without it.
    pub confirmed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitRequest {
    pub worktree: PathBuf,
    pub message: String,
}

/// A ref name as the *remote* knows it: the right-hand side of a push refspec,
/// and the ref argument to `git ls-remote`.
///
/// The distinction this type exists to hold is between that name and the
/// remote-tracking ref this clone keeps for the same branch.
/// `refs/remotes/origin/main` is this repository's own bookkeeping — the
/// remote calls that branch `refs/heads/main` and has never heard the other
/// name. Putting the tracking name on the wire is not a mistake Git can
/// report: `git push origin refs/heads/main:refs/remotes/origin/main` creates
/// a literal `refs/remotes/origin/main` *in the remote repository*, reports
/// the update as successful, exits 0, and leaves the branch exactly where it
/// was. Every outcome check therefore passes while nothing was published, and
/// the only symptom is that the branch stays "1 ahead" forever.
///
/// So no value of this type can be built except through a conversion that was
/// told which of the two spellings it was given, and neither `push_refspec`
/// nor [`RepositoryService::remote_ref_oid`] accepts anything else.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RemoteSideRef(String);

impl RemoteSideRef {
    /// The remote-side name of a branch named directly, as on a first publish
    /// where the user chose the name the remote will use.
    pub fn branch(branch: &ValidatedBranchName) -> Self {
        Self(branch.full_ref())
    }

    /// A name already spelled the way the remote spells it.
    pub fn parse(value: impl Into<String>) -> Result<Self, ValidationError> {
        let value = value.into();
        let qualified = value
            .strip_prefix("refs/")
            .is_some_and(|rest| ValidatedBranchName::parse(rest).is_ok());
        if !qualified || value.starts_with("refs/remotes/") {
            return Err(ValidationError::NotARemoteSideRef(value));
        }
        Ok(Self(value))
    }

    /// What `remote` calls the ref this clone names `reference`.
    ///
    /// A `refs/remotes/...` name is split at the *known* remote name rather
    /// than at its first slash, because the name alone cannot say where the
    /// boundary is: with a remote called `te`, `refs/remotes/te/am/main` is the
    /// branch `am/main`, and with one called `te/am` it is `main`. The branch
    /// name that comes out is the upstream's, never the local branch's — an
    /// upstream of `refs/remotes/origin/published` for a local `work` is what a
    /// rename on either side leaves behind, and it publishes to `published`.
    ///
    /// Anything not under `refs/remotes/` is already a remote-side name and is
    /// taken as it stands: `branch.<name>.merge`, which is what Git records and
    /// what [`RepositoryService::upstream_push_target`] reads back, is spelled
    /// `refs/heads/<branch>`.
    pub fn resolve(remote: &str, reference: &ValidatedRefName) -> Result<Self, ValidationError> {
        let Some(rest) = reference.as_str().strip_prefix("refs/remotes/") else {
            return Self::parse(reference.as_str());
        };
        // A tracking ref belonging to a different remote names no branch on
        // this one, and guessing which branch it meant is precisely how a wrong
        // ref reaches the wire.
        let branch = rest
            .strip_prefix(remote)
            .and_then(|rest| rest.strip_prefix('/'))
            .ok_or_else(|| ValidationError::ForeignTrackingRef {
                remote: remote.to_owned(),
                reference: reference.as_str().to_owned(),
            })?;
        Ok(Self::branch(&ValidatedBranchName::parse(branch)?))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for RemoteSideRef {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<RemoteSideRef> for String {
    fn from(value: RemoteSideRef) -> Self {
        value.0
    }
}

impl fmt::Display for RemoteSideRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "target", rename_all = "snake_case")]
pub enum PushTarget {
    /// The branch already has an upstream; its remote and the upstream's ref
    /// are pushed explicitly rather than relying on push defaults.
    Upstream {
        remote: String,
        /// The upstream as *this clone* names it, which is either spelling:
        /// the remote-tracking ref `refs/remotes/<remote>/<branch>` that
        /// `%(upstream)` reports and the sidebar carries, or the remote-side
        /// `refs/heads/<branch>` that `branch.<name>.merge` holds. Neither is
        /// a name to put on the wire without going through
        /// [`RemoteSideRef::resolve`].
        remote_ref: ValidatedRefName,
    },
    /// First publish: the remote branch name is chosen by the user and the
    /// upstream is set as part of the push.
    SetUpstream {
        remote: String,
        remote_branch: ValidatedBranchName,
    },
}

impl PushTarget {
    pub fn remote(&self) -> &str {
        match self {
            Self::Upstream { remote, .. } | Self::SetUpstream { remote, .. } => remote,
        }
    }

    /// The ref this push updates, named the way the remote names it.
    pub fn remote_side_ref(&self) -> Result<RemoteSideRef, ValidationError> {
        match self {
            Self::Upstream { remote, remote_ref } => RemoteSideRef::resolve(remote, remote_ref),
            Self::SetUpstream { remote_branch, .. } => Ok(RemoteSideRef::branch(remote_branch)),
        }
    }

    pub fn sets_upstream(&self) -> bool {
        matches!(self, Self::SetUpstream { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushRequest {
    pub worktree: PathBuf,
    /// The checked-out branch. A detached HEAD has none, and this service
    /// never guesses one.
    pub branch: ValidatedBranchName,
    pub target: PushTarget,
}

/// Why a mutation failed or its result could not be confirmed, keeping the raw evidence.
///
/// Tagged `failure`, not `kind`: a process failure carries its own `kind`,
/// which would otherwise be written twice and refused when read back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "failure", rename_all = "snake_case")]
pub enum MutationFailure {
    Process(ProcessFailure),
    /// A filesystem operation on one path failed, or the path failed its
    /// pre-delete validation.
    Path {
        path: RepoPath,
        reason: String,
    },
    /// Git completed the mutation, but a subsequent observation could not
    /// establish the specific repository state this operation would report.
    Reconciliation {
        reason: String,
    },
    /// The request itself was not runnable, e.g. nothing staged to commit.
    Rejected {
        reason: String,
    },
    /// Staging would mark these conflicted paths resolved while their files
    /// still hold conflict markers. Nothing was staged. A confirmed staging
    /// request can stage these paths.
    ConflictMarkers {
        paths: Vec<RepoPath>,
    },
}

impl fmt::Display for MutationFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Process(failure) => write!(formatter, "{failure}"),
            Self::Path { path, reason } => write!(formatter, "{path}: {reason}"),
            Self::Rejected { reason } | Self::Reconciliation { reason } => {
                formatter.write_str(reason)
            }
            Self::ConflictMarkers { paths } => {
                let names = paths
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                let verb = if paths.len() == 1 {
                    "contains"
                } else {
                    "contain"
                };
                write!(formatter, "{names} still {verb} conflict markers")
            }
        }
    }
}

impl From<ProcessFailure> for MutationFailure {
    fn from(failure: ProcessFailure) -> Self {
        Self::Process(failure)
    }
}

/// Outcome of a stage, unstage, or discard.
///
/// Mirrors [`WorktreeCreationOutcome`]: a failure that never started the
/// process cannot have changed anything, while a failure after launch is only
/// reported as unknown when the service could not establish what happened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum MutationOutcome {
    Applied {
        /// Paths the mutation acted on, after rename expansion and
        /// deduplication.
        paths: Vec<RepoPath>,
    },
    /// Part of the request was applied and the rest was refused, with both
    /// halves known exactly.
    ///
    /// This is not [`Self::OutcomeUnknown`]: a discard deletes each untracked
    /// path through its own syscall, so one path Git will not let go of
    /// neither hides the deletions that already happened nor makes them
    /// uncertain. The caller can retry precisely the paths in `failures`.
    PartiallyApplied {
        paths: Vec<RepoPath>,
        failures: Vec<MutationFailure>,
    },
    NotApplied {
        failure: MutationFailure,
    },
    OutcomeUnknown {
        failure: MutationFailure,
    },
}

/// What a Git command's own non-zero exit says about how much of a multi-path
/// request it applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub enum MutationScope {
    /// The command works through its pathspecs and reports the ones it could
    /// not handle at the end: `git add -A -- good outside-sparse` exits 1
    /// *having staged* `good`, so a non-zero exit leaves the split between
    /// the two halves unknown.
    Incremental,
    /// The command assembles its whole result in memory and commits it with a
    /// single write, so a non-zero exit means nothing was written at all:
    /// `git update-index` and path-limited `git reset --no-refresh` each
    /// write the index once, after the last selected path, under
    /// `index.lock`. Neither refuses a path that matches nothing, so a caller
    /// that must refuse ghosts validates the selection first (see `unstage`).
    AllOrNothing,
    /// The command resolves every pathspec before it writes anything, and
    /// then writes entry by entry.
    ///
    /// `git restore --worktree` refuses a pathspec that matches nothing, or a
    /// path that is unmerged, without having restored any of the others, in
    /// either pathspec order — that half really is all-or-nothing. Its
    /// checkout loop is not: it walks the index ORing each entry's error into
    /// one return value, so a failure raised *inside* it — an unwritable
    /// parent directory, a blob a partial clone does not have — still leaves
    /// every entry the loop had already reached overwritten, and the entry it
    /// failed on unlinked and not put back. Reporting "this did not happen"
    /// while the user's uncommitted work is gone is the one thing the one
    /// operation that destroys work must never do.
    AtomicRefusal,
}

impl MutationScope {
    /// Classifies a non-zero exit from a command of this scope.
    ///
    /// Git's own exit code separates [`Self::AtomicRefusal`]'s two modes: a
    /// refusal is an `error()` and exit 1, while a failure inside the write
    /// loop is a negative return that reaches `exit` as 255, or a `die()` as
    /// 128. Anything that is not the refusal's own 1 is therefore read as
    /// possibly-written, which is both the safe direction and one that does
    /// not tie this to the wording of a Git diagnostic.
    fn classify(self, exit_code: Option<i32>, failure: MutationFailure) -> MutationOutcome {
        match self {
            Self::Incremental => MutationOutcome::OutcomeUnknown { failure },
            Self::AllOrNothing => MutationOutcome::NotApplied { failure },
            Self::AtomicRefusal if exit_code == Some(1) => MutationOutcome::NotApplied { failure },
            Self::AtomicRefusal => MutationOutcome::OutcomeUnknown { failure },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum CommitOutcome {
    Created {
        oid: Oid,
        /// A post-commit failure, such as a failing hook, that did not prevent
        /// the commit HEAD now points at.
        warnings: Vec<MutationFailure>,
    },
    NotCreated {
        failure: MutationFailure,
    },
    OutcomeUnknown {
        failure: MutationFailure,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum PushOutcome {
    Pushed {
        remote: String,
        /// The ref the *remote* moved, named the way the remote names it —
        /// this is what the user is told was published, so a tracking ref here
        /// would be a report of something that never happened.
        remote_ref: RemoteSideRef,
        /// The local commit that is now on the remote.
        oid: Oid,
    },
    NotPushed {
        failure: MutationFailure,
    },
    OutcomeUnknown {
        failure: MutationFailure,
    },
}

#[derive(Debug, Default)]
struct KeyedLock {
    held: Mutex<bool>,
    released: Condvar,
}

/// A key's lock and how many guards and waiters use it. The count changes
/// only under the registry's own lock, so exactly the last user to leave
/// removes the key.
#[derive(Debug, Default)]
struct Registered {
    lock: Arc<KeyedLock>,
    users: usize,
}

type Registry = Arc<Mutex<BTreeMap<PathBuf, Registered>>>;

/// Serializes mutations per Git common directory.
///
/// Two `git add` runs against one index corrupt each other's `index.lock`, but
/// a read of an unrelated repository — or of the same one — has no reason to
/// wait. Keying on the common directory is what makes that distinction: every
/// linked worktree of one repository shares an index lock and therefore one
/// key, while separate repositories never contend.
#[derive(Debug, Clone, Default)]
pub struct MutationLocks(Registry);

/// Serializes [`RepositoryService::fetch_pull_request_range`] per repository.
/// The service is constructed per call, so the registry lives for the process.
static PULL_REQUEST_FETCH_LOCKS: LazyLock<MutationLocks> = LazyLock::new(MutationLocks::new);

impl MutationLocks {
    pub fn new() -> Self {
        Self::default()
    }

    /// Blocks until no other holder owns `common_dir`, then returns the guard
    /// that must be held for the whole mutation.
    pub fn lock(&self, common_dir: &Path) -> MutationGuard {
        let entry = {
            let mut registry = lock_registry(&self.0);
            let registered = registry.entry(common_dir.to_path_buf()).or_default();
            registered.users += 1;
            Arc::clone(&registered.lock)
        };
        let mut held = entry
            .held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while *held {
            held = entry
                .released
                .wait(held)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        *held = true;
        drop(held);
        MutationGuard {
            registry: Arc::clone(&self.0),
            key: common_dir.to_path_buf(),
            entry,
        }
    }

    /// Number of tracked keys, for tests.
    #[cfg(test)]
    fn tracked_keys(&self) -> usize {
        lock_registry(&self.0).len()
    }
}

/// Held for the duration of one mutation; releasing it wakes one waiter.
#[derive(Debug)]
pub struct MutationGuard {
    registry: Registry,
    key: PathBuf,
    entry: Arc<KeyedLock>,
}

impl Drop for MutationGuard {
    fn drop(&mut self) {
        let mut held = self
            .entry
            .held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *held = false;
        drop(held);
        self.entry.released.notify_one();
        // The registry entry is only worth keeping while somebody is waiting on
        // it; dropping the last one keeps a long session from accumulating a
        // key per repository it ever touched. The count is explicit because
        // the `Arc` count is not: a guard's own reference outlives this body,
        // so two guards leaving together could each see the other and both
        // keep the key.
        let mut registry = lock_registry(&self.registry);
        if let Some(registered) = registry.get_mut(&self.key) {
            registered.users -= 1;
            if registered.users == 0 {
                registry.remove(&self.key);
            }
        }
    }
}

/// A panic while holding this registry cannot leave the map inconsistent, and
/// refusing to lock afterwards would deadlock every later mutation.
fn lock_registry(
    registry: &Mutex<BTreeMap<PathBuf, Registered>>,
) -> MutexGuard<'_, BTreeMap<PathBuf, Registered>> {
    registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum GitParseError {
    #[error("truncated NUL-delimited {format} output")]
    Truncated { format: &'static str },
    #[error("malformed {format} record {record}: {reason}")]
    Malformed {
        format: &'static str,
        record: usize,
        reason: String,
    },
    #[error("counter overflow while parsing {format}")]
    CounterOverflow { format: &'static str },
    #[error("Git reported diagnostics while listing the index")]
    IndexListingDiagnostics,
}

pub fn parse_worktree_list(output: &[u8]) -> Result<Vec<WorktreeRecord>, GitParseError> {
    let fields = nul_fields(output, "git worktree list")?;
    let mut records = Vec::new();
    let mut current: Option<WorktreeRecord> = None;

    for (index, field) in fields.iter().enumerate() {
        if field.is_empty() {
            if let Some(record) = current.take() {
                records.push(record);
            }
            continue;
        }
        let (key, value) = split_once_space(field);
        match key {
            b"worktree" => {
                if current.is_some() {
                    return Err(malformed(
                        "git worktree list",
                        index,
                        "missing record separator",
                    ));
                }
                let value = value.filter(|value| !value.is_empty()).ok_or_else(|| {
                    malformed("git worktree list", index, "worktree path is missing")
                })?;
                let path = bytes_to_path(value);
                current = Some(WorktreeRecord {
                    id: stable_worktree_id(&path),
                    path,
                    created_at_unix_ms: None,
                    head_oid: None,
                    branch: None,
                    detached: false,
                    bare: false,
                    lock: WorktreeLock::default(),
                    prunable_reason: None,
                });
            }
            b"HEAD" => {
                let record = current.as_mut().ok_or_else(|| {
                    malformed("git worktree list", index, "HEAD appeared before worktree")
                })?;
                let oid = utf8_value(value, "git worktree list", index, "HEAD")?;
                if !is_hex_oid(oid) {
                    return Err(malformed(
                        "git worktree list",
                        index,
                        "invalid HEAD object id",
                    ));
                }
                if oid != ZERO_SHA1 && !oid.bytes().all(|byte| byte == b'0') {
                    record.head_oid = Some(oid.into());
                }
            }
            b"branch" => {
                let record = current.as_mut().ok_or_else(|| {
                    malformed(
                        "git worktree list",
                        index,
                        "branch appeared before worktree",
                    )
                })?;
                let value = value
                    .ok_or_else(|| malformed("git worktree list", index, "branch is missing"))?;
                // A ref name is an arbitrary byte string and this label is
                // shown, never handed back to Git — the same standing as
                // `branch.head` in `git status`. Forcing it through a
                // conversion that can fail let one worktree checked out on an
                // undecodable branch fail the entire listing, and with it the
                // project load, `discover`, and every worktree reconciliation
                // that reads the list back.
                record.branch = Some(String::from_utf8_lossy(value).into_owned());
            }
            b"detached" => current_record(&mut current, index)?.detached = true,
            b"bare" => current_record(&mut current, index)?.bare = true,
            b"locked" => {
                let record = current_record(&mut current, index)?;
                record.lock.locked = true;
                record.lock.reason = optional_utf8(value, "git worktree list", index)?;
            }
            b"prunable" => {
                current_record(&mut current, index)?.prunable_reason =
                    optional_utf8(value, "git worktree list", index)?
                        .or_else(|| Some(String::new()));
            }
            _ => {
                if current.is_none() {
                    return Err(malformed(
                        "git worktree list",
                        index,
                        "field appeared before worktree",
                    ));
                }
                // Porcelain output may gain fields. Unknown fields are scoped to the
                // current record and can be ignored safely.
            }
        }
    }
    if current.is_some() {
        return Err(GitParseError::Truncated {
            format: "git worktree list",
        });
    }
    Ok(records)
}

pub fn parse_status(output: &[u8]) -> Result<StatusSnapshot, GitParseError> {
    let fields = nul_fields(output, "git status")?;
    let mut oid: Option<String> = None;
    let mut branch: Option<String> = None;
    let mut saw_oid = false;
    let mut saw_head = false;
    let mut upstream: Option<String> = None;
    let mut ahead_behind: Option<(u64, u64)> = None;
    let mut dirty = DirtyState::default();
    let mut entries = Vec::new();
    let mut index = 0;

    while index < fields.len() {
        let field = fields[index];
        if field.is_empty() {
            index += 1;
            continue;
        }
        if let Some(header) = field.strip_prefix(b"# ") {
            if let Some(value) = header.strip_prefix(b"branch.oid ") {
                saw_oid = true;
                let value = utf8(value, "git status", index, "branch.oid")?;
                if value == "(initial)" {
                    oid = None;
                } else if is_hex_oid(value) {
                    oid = Some(value.into());
                } else {
                    return Err(malformed("git status", index, "invalid branch.oid"));
                }
            } else if let Some(value) = header.strip_prefix(b"branch.head ") {
                saw_head = true;
                // A ref name is an arbitrary NUL- and LF-free byte string, not
                // UTF-8, and `git checkout -b` accepts one that no encoding
                // decodes. These two labels are display data — the branch is
                // shown, and the upstream is shown beside its ahead/behind
                // counts — so an undecodable byte renders as U+FFFD instead of
                // discarding every changed path in the snapshot with it.
                //
                // The exact bytes are deliberately not kept alongside, because
                // acting on the label is not what stops a lossy name from
                // naming the wrong ref. `ValidatedBranchName::parse` screens
                // ASCII only — U+FFFD contains no byte it forbids, so the
                // lossy name parses — and what actually refuses it is the
                // existence check every branch operation makes first:
                // `Self::push` resolves `refs/heads/<name>` through
                // `resolve_optional_revision` and reports "does not exist"
                // before a `git push` is ever spawned, because
                // `refs/heads/b<U+FFFD>ad` is not a ref this repository has.
                // That check is load-bearing, not incidental, and
                // `a_lossy_branch_label_cannot_act_on_the_branch_it_names`
                // pins it.
                branch = Some(String::from_utf8_lossy(value).into_owned());
            } else if let Some(value) = header.strip_prefix(b"branch.upstream ") {
                upstream = Some(String::from_utf8_lossy(value).into_owned());
            } else if let Some(value) = header.strip_prefix(b"branch.ab ") {
                // `--no-ahead-behind` says only that the branch and its
                // upstream differ, which leaves the counts unknown.
                if value != b"+? -?" {
                    ahead_behind = Some(parse_ahead_behind(value, index)?);
                }
            }
            index += 1;
            continue;
        }

        match field[0] {
            b'1' => {
                let record = parse_changed_record(field, index, 9)?;
                push_changed_entries(&mut entries, &mut dirty, &record, None, index)?;
            }
            b'2' => {
                let record = parse_changed_record(field, index, 10)?;
                // The rename or copy source is its own NUL-delimited field
                // immediately after the record.
                index += 1;
                let source = fields.get(index).copied().ok_or_else(|| {
                    malformed("git status", index, "rename source path is missing")
                })?;
                if source.is_empty() {
                    return Err(malformed(
                        "git status",
                        index,
                        "rename source path is empty",
                    ));
                }
                let source = repo_path_field(source, "git status", index)?;
                push_changed_entries(&mut entries, &mut dirty, &record, Some(source), index)?;
            }
            b'u' => {
                let record = fixed_fields(field, index, 11)?;
                let xy = record[1];
                if xy.len() != 2 {
                    return Err(malformed(
                        "git status",
                        index,
                        "XY status must contain two bytes",
                    ));
                }
                increment(&mut dirty.conflicted)?;
                let submodule = record[2].first() == Some(&b'S');
                if submodule {
                    increment(&mut dirty.submodule)?;
                }
                entries.push(ChangedPath {
                    path: repo_path_field(record[10], "git status", index)?,
                    old_path: None,
                    area: ChangeArea::Conflict,
                    kind: ChangeKind::Unmerged,
                    conflict: Some(parse_conflict_kind(xy, index)?),
                    submodule,
                    added_lines: None,
                    removed_lines: None,
                    index_oid: None,
                    // Each stage's mode and the worktree's: `m1 m2 m3 mW`.
                    link: Some(record[3..7].iter().any(|mode| is_link_mode(mode))),
                });
            }
            b'?' => {
                let path = path_record(field, index)?;
                increment(&mut dirty.untracked)?;
                entries.push(ChangedPath {
                    path: repo_path_field(path, "git status", index)?,
                    old_path: None,
                    area: ChangeArea::Untracked,
                    kind: ChangeKind::Untracked,
                    conflict: None,
                    submodule: false,
                    added_lines: None,
                    removed_lines: None,
                    index_oid: None,
                    // Git reports no mode for an untracked path; measuring
                    // it reads the file's own type.
                    link: None,
                });
            }
            // Only reported with `--ignored`, which this service never passes;
            // tolerated so a caller that adds it does not fail parsing.
            b'!' => {
                path_record(field, index)?;
            }
            _ => return Err(malformed("git status", index, "unknown record type")),
        }
        index += 1;
    }

    if !saw_oid || !saw_head {
        return Err(malformed(
            "git status",
            fields.len(),
            "branch.oid and branch.head headers are required",
        ));
    }

    let head = if let Some(oid) = oid {
        match branch.as_deref() {
            Some("(detached)") | None => HeadState::Detached { oid },
            Some(name) => HeadState::Branch {
                name: name.into(),
                oid,
            },
        }
    } else {
        HeadState::Unborn {
            branch: branch.filter(|name| name != "(detached)"),
        }
    };
    let tracking = match (upstream, ahead_behind) {
        (None, None) => TrackingState::NoUpstream,
        (Some(upstream), Some((ahead, behind))) => TrackingState::Compared {
            upstream,
            ahead,
            behind,
        },
        (upstream, _) => TrackingState::Unknown { upstream },
    };
    Ok(StatusSnapshot {
        untracked_omitted: false,
        head,
        tracking,
        dirty,
        entries,
    })
}

/// The fields of a porcelain-v2 `1` or `2` record that this service uses.
struct ChangedRecord<'a> {
    xy: &'a [u8],
    submodule: bool,
    /// `hI`, absent for a deletion staged from the index.
    index_oid: Option<String>,
    /// `mH mI mW`: the file modes in `HEAD`, the index and the worktree.
    modes: [&'a [u8]; 3],
    path: &'a [u8],
}

/// Whether a Git file mode names a symbolic link or a submodule's commit.
fn is_link_mode(mode: &[u8]) -> bool {
    matches!(mode, b"120000" | b"160000")
}

fn parse_changed_record<'a>(
    field: &'a [u8],
    index: usize,
    count: usize,
) -> Result<ChangedRecord<'a>, GitParseError> {
    let fields = fixed_fields(field, index, count)?;
    let xy = fields[1];
    if xy.len() != 2 {
        return Err(malformed(
            "git status",
            index,
            "XY status must contain two bytes",
        ));
    }
    // A staged deletion has an all-zero `hI`: there is nothing in the index.
    let index_oid = std::str::from_utf8(fields[7])
        .ok()
        .filter(|oid| is_hex_oid(oid) && oid.bytes().any(|byte| byte != b'0'))
        .map(str::to_owned);
    Ok(ChangedRecord {
        xy,
        submodule: fields[2].first() == Some(&b'S'),
        index_oid,
        modes: [fields[3], fields[4], fields[5]],
        path: fields[count - 1],
    })
}

/// Emits one entry per non-`.` half of an XY status.
///
/// A path staged *and* modified again in the worktree is two separate pieces of
/// work — the staged version can be committed while the worktree version is
/// still being edited — so it becomes two entries rather than one ambiguous
/// row. `dirty` is incremented exactly as it was before entries existed, so
/// the sidebar badges keep their current counts.
fn push_changed_entries(
    entries: &mut Vec<ChangedPath>,
    dirty: &mut DirtyState,
    record: &ChangedRecord<'_>,
    source: Option<RepoPath>,
    index: usize,
) -> Result<(), GitParseError> {
    let path = repo_path_field(record.path, "git status", index)?;
    if record.xy[0] != b'.' {
        increment(&mut dirty.staged)?;
    }
    if record.xy[1] != b'.' {
        increment(&mut dirty.unstaged)?;
    }
    if record.submodule {
        increment(&mut dirty.submodule)?;
    }
    let [head, index_mode, worktree] = record.modes;
    // The staged half compares HEAD with the index; the unstaged half, the
    // index with the worktree.
    for (code, area, sides) in [
        (record.xy[0], ChangeArea::Staged, [head, index_mode]),
        (record.xy[1], ChangeArea::Unstaged, [index_mode, worktree]),
    ] {
        if code == b'.' {
            continue;
        }
        let kind = change_kind_from_code(code);
        entries.push(ChangedPath {
            path: path.clone(),
            // The source belongs to the half that actually renamed or copied:
            // for `R.` the index moved the file, and the worktree half of `RM`
            // is an ordinary modification of the destination.
            old_path: match kind {
                ChangeKind::Renamed | ChangeKind::Copied => source.clone(),
                _ => None,
            },
            area,
            kind,
            conflict: None,
            submodule: record.submodule,
            added_lines: None,
            removed_lines: None,
            index_oid: record.index_oid.clone(),
            link: Some(sides.iter().any(|mode| is_link_mode(mode))),
        });
    }
    Ok(())
}

fn change_kind_from_code(code: u8) -> ChangeKind {
    match code {
        b'M' => ChangeKind::Modified,
        b'T' => ChangeKind::TypeChanged,
        b'A' => ChangeKind::Added,
        b'D' => ChangeKind::Deleted,
        b'R' => ChangeKind::Renamed,
        b'C' => ChangeKind::Copied,
        b'U' => ChangeKind::Unmerged,
        b'?' => ChangeKind::Untracked,
        b'!' => ChangeKind::Ignored,
        other => ChangeKind::Unknown(char::from(other)),
    }
}

fn parse_conflict_kind(xy: &[u8], index: usize) -> Result<ConflictKind, GitParseError> {
    Ok(match (xy[0], xy[1]) {
        (b'D', b'D') => ConflictKind::BothDeleted,
        (b'A', b'U') => ConflictKind::AddedByUs,
        (b'U', b'D') => ConflictKind::DeletedByThem,
        (b'U', b'A') => ConflictKind::AddedByThem,
        (b'D', b'U') => ConflictKind::DeletedByUs,
        (b'A', b'A') => ConflictKind::BothAdded,
        (b'U', b'U') => ConflictKind::BothModified,
        _ => {
            return Err(malformed("git status", index, "unknown unmerged XY status"));
        }
    })
}

fn repo_path_field(
    bytes: &[u8],
    format: &'static str,
    index: usize,
) -> Result<RepoPath, GitParseError> {
    RepoPath::from_bytes(bytes).map_err(|error| malformed(format, index, error.to_string()))
}

fn parse_ahead_behind(value: &[u8], index: usize) -> Result<(u64, u64), GitParseError> {
    let value = utf8(value, "git status", index, "branch.ab")?;
    let mut parts = value.split_ascii_whitespace();
    let ahead = parts
        .next()
        .and_then(|part| part.strip_prefix('+'))
        .and_then(|part| part.parse().ok());
    let behind = parts
        .next()
        .and_then(|part| part.strip_prefix('-'))
        .and_then(|part| part.parse().ok());
    if parts.next().is_some() || ahead.is_none() || behind.is_none() {
        return Err(malformed("git status", index, "invalid branch.ab"));
    }
    Ok((ahead.unwrap(), behind.unwrap()))
}

/// Parses `git rev-list --left-right --count HEAD...UPSTREAM` output: two
/// counts, how far the left-hand commit is ahead, then behind.
pub fn parse_ahead_behind_counts(output: &[u8]) -> Result<(u64, u64), GitParseError> {
    let value = utf8(output, "git rev-list", 0, "left-right count")?;
    let mut parts = value.split_ascii_whitespace();
    let counts = (parts.next(), parts.next(), parts.next());
    match counts {
        (Some(ahead), Some(behind), None) => match (ahead.parse(), behind.parse()) {
            (Ok(ahead), Ok(behind)) => Ok((ahead, behind)),
            _ => Err(malformed("git rev-list", 0, "invalid left-right count")),
        },
        _ => Err(malformed("git rev-list", 0, "invalid left-right count")),
    }
}

fn fixed_fields(field: &[u8], index: usize, count: usize) -> Result<Vec<&[u8]>, GitParseError> {
    let fields: Vec<_> = field.splitn(count, |byte| *byte == b' ').collect();
    if fields.len() != count || fields.iter().any(|field| field.is_empty()) {
        Err(malformed(
            "git status",
            index,
            "record has missing or empty fields",
        ))
    } else {
        Ok(fields)
    }
}

/// The path of a `?` or `!` record, which is one space-separated field.
fn path_record(field: &[u8], index: usize) -> Result<&[u8], GitParseError> {
    if field.len() < 3 || field[1] != b' ' {
        Err(malformed("git status", index, "path is missing"))
    } else {
        Ok(&field[2..])
    }
}

/// One `git diff --numstat -z` record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NumstatRecord {
    pub path: RepoPath,
    pub old_path: Option<RepoPath>,
    /// `None` where Git printed `-`, which it does for binary files.
    pub added: Option<u64>,
    pub removed: Option<u64>,
}

pub fn parse_numstat(output: &[u8]) -> Result<Vec<NumstatRecord>, GitParseError> {
    const FORMAT: &str = "git diff --numstat";
    let fields = nul_fields(output, FORMAT)?;
    let mut records = Vec::new();
    let mut index = 0;
    while index < fields.len() {
        let field = fields[index];
        if field.is_empty() {
            return Err(malformed(FORMAT, index, "record is empty"));
        }
        let mut columns = field.splitn(3, |byte| *byte == b'\t');
        let added = columns
            .next()
            .ok_or_else(|| malformed(FORMAT, index, "added count is missing"))?;
        let removed = columns
            .next()
            .ok_or_else(|| malformed(FORMAT, index, "removed count is missing"))?;
        let path = columns
            .next()
            .ok_or_else(|| malformed(FORMAT, index, "path is missing"))?;
        let added = parse_numstat_count(added, FORMAT, index)?;
        let removed = parse_numstat_count(removed, FORMAT, index)?;
        let (path, old_path) = if path.is_empty() {
            // A rename or copy: the in-record path column is empty and the
            // source and destination follow as two more NUL-delimited fields.
            let source = fields
                .get(index + 1)
                .copied()
                .ok_or(GitParseError::Truncated { format: FORMAT })?;
            let destination = fields
                .get(index + 2)
                .copied()
                .ok_or(GitParseError::Truncated { format: FORMAT })?;
            index += 2;
            (
                repo_path_field(destination, FORMAT, index)?,
                Some(repo_path_field(source, FORMAT, index)?),
            )
        } else {
            (repo_path_field(path, FORMAT, index)?, None)
        };
        records.push(NumstatRecord {
            path,
            old_path,
            added,
            removed,
        });
        index += 1;
    }
    Ok(records)
}

fn parse_numstat_count(
    value: &[u8],
    format: &'static str,
    index: usize,
) -> Result<Option<u64>, GitParseError> {
    if value == b"-" {
        return Ok(None);
    }
    utf8(value, format, index, "count")?
        .parse::<u64>()
        .map(Some)
        .map_err(|_| malformed(format, index, "count is not a number"))
}

/// Compact measured line changes, omitting zero and unavailable sides.
///
/// A missing count is never promoted to zero: binary or unreadable paths can
/// remain unmeasured even when their change status is known.
pub fn line_change_counts(added: Option<u64>, removed: Option<u64>) -> String {
    match (
        added.filter(|count| *count != 0),
        removed.filter(|count| *count != 0),
    ) {
        (Some(added), Some(removed)) => format!("+{added} −{removed}"),
        (Some(added), None) => format!("+{added}"),
        (None, Some(removed)) => format!("−{removed}"),
        (None, None) => String::new(),
    }
}

/// Fills measured line counts into the entries of one area.
///
/// Counts stay `None` where Git reported none, which is every binary file.
/// Conflicts have no comparison; untracked text is measured separately from
/// the worktree because it does not appear in `git diff`.
pub fn merge_numstat(entries: &mut [ChangedPath], area: ChangeArea, records: &[NumstatRecord]) {
    let counts: BTreeMap<&[u8], (Option<u64>, Option<u64>)> = records
        .iter()
        .map(|record| (record.path.as_bytes(), (record.added, record.removed)))
        .collect();
    for entry in entries.iter_mut().filter(|entry| entry.area == area) {
        if let Some((added, removed)) = counts.get(entry.path.as_bytes()) {
            entry.added_lines = *added;
            entry.removed_lines = *removed;
        }
    }
}

fn merge_diff_numstat(entries: &mut [DiffEntry], records: &[NumstatRecord]) {
    let counts: BTreeMap<&[u8], (Option<u64>, Option<u64>)> = records
        .iter()
        .map(|record| (record.path.as_bytes(), (record.added, record.removed)))
        .collect();
    for entry in entries.iter_mut() {
        if let Some((added, removed)) = counts.get(entry.path.as_bytes()) {
            entry.added_lines = *added;
            entry.removed_lines = *removed;
        }
    }
}

pub fn parse_name_status(output: &[u8]) -> Result<Vec<DiffEntry>, GitParseError> {
    const FORMAT: &str = "git diff --name-status";
    let fields = nul_fields(output, FORMAT)?;
    let mut entries = Vec::new();
    let mut index = 0;
    while index < fields.len() {
        let status = fields[index];
        let code = *status
            .first()
            .ok_or_else(|| malformed(FORMAT, index, "status is empty"))?;
        let kind = change_kind_from_code(code);
        let path_index = index + 1;
        let path = fields
            .get(path_index)
            .copied()
            .ok_or(GitParseError::Truncated { format: FORMAT })?;
        if matches!(kind, ChangeKind::Renamed | ChangeKind::Copied) {
            let destination = fields
                .get(path_index + 1)
                .copied()
                .ok_or(GitParseError::Truncated { format: FORMAT })?;
            entries.push(DiffEntry {
                path: repo_path_field(destination, FORMAT, path_index)?,
                old_path: Some(repo_path_field(path, FORMAT, path_index)?),
                kind,
                added_lines: None,
                removed_lines: None,
            });
            index = path_index + 2;
        } else {
            entries.push(DiffEntry {
                path: repo_path_field(path, FORMAT, path_index)?,
                old_path: None,
                kind,
                added_lines: None,
                removed_lines: None,
            });
            index = path_index + 1;
        }
    }
    Ok(entries)
}

/// Fields per commit in [`RepositoryService::history_command`]'s format.
const HISTORY_FIELDS: usize = 10;

pub fn parse_history(output: &[u8]) -> Result<Vec<CommitSummary>, GitParseError> {
    const FORMAT: &str = "git log";
    let fields = nul_fields(output, FORMAT)?;
    if !fields.len().is_multiple_of(HISTORY_FIELDS) {
        return Err(malformed(
            FORMAT,
            fields.len() / HISTORY_FIELDS,
            "record does not have the requested field count",
        ));
    }
    let mut commits = Vec::with_capacity(fields.len() / HISTORY_FIELDS);
    for (record, chunk) in fields.chunks_exact(HISTORY_FIELDS).enumerate() {
        let oid = Oid::parse_object(utf8(chunk[0], FORMAT, record, "commit id")?)
            .map_err(|error| malformed(FORMAT, record, error.to_string()))?;
        let parents = utf8(chunk[1], FORMAT, record, "parents")?
            .split_ascii_whitespace()
            .map(|parent| {
                Oid::parse_object(parent)
                    .map_err(|error| malformed(FORMAT, record, error.to_string()))
            })
            .collect::<Result<Vec<_>, _>>()?;
        commits.push(CommitSummary {
            oid,
            parents,
            author: parse_identity(chunk[2], chunk[3], chunk[4]),
            committer: parse_identity(chunk[5], chunk[6], chunk[7]),
            // Message text is display data, not a protocol field: a commit
            // written in a legacy encoding still has a usable subject, so it is
            // rendered lossily instead of failing the page.
            subject: String::from_utf8_lossy(chunk[8]).into_owned(),
            body: String::from_utf8_lossy(chunk[9])
                .trim_end_matches('\n')
                .to_owned(),
        });
    }
    Ok(commits)
}

/// Builds one signature, degrading a date this cannot read rather than
/// discarding the page it belongs to.
///
/// A commit object's date line is whatever was written into it, and a history
/// imported from CVS or Subversion carries offsets Git itself will not
/// normalise: `+051800` comes back as `+51800`, `+0060` comes back verbatim,
/// and an offset that is not a number at all makes `%ad` print nothing. None
/// of that is evidence about the other 199 commits in the chunk, and a date is
/// display data — so an unreadable one becomes the epoch in UTC for that one
/// commit, which is visibly wrong in the row it belongs to instead of
/// invisibly fatal for the whole page.
fn parse_identity(name: &[u8], email: &[u8], date: &[u8]) -> CommitIdentity {
    let (timestamp, offset) = match std::str::from_utf8(date)
        .unwrap_or_default()
        .split_once(' ')
    {
        Some((timestamp, offset)) => (timestamp.parse::<i64>().unwrap_or_default(), offset),
        None => (0, ""),
    };
    CommitIdentity {
        name: String::from_utf8_lossy(name).into_owned(),
        email: String::from_utf8_lossy(email).into_owned(),
        timestamp,
        offset_minutes: parse_timezone_offset(offset).unwrap_or_default(),
    }
}

/// Parses a commit's recorded UTC offset into minutes, exactly as Git reads it.
///
/// Git treats the field as a signed decimal number `N` and splits it as
/// `N / 100` hours plus `N % 100` minutes, with no range check on either: that
/// is why `+0060` displays an hour east of UTC and `+51800` displays 518 hours
/// east of it. Reproducing the same arithmetic is what makes a rendered
/// timestamp agree with `git log` on the commits that have such an offset,
/// rather than merely not crashing on them. `None` means the field was not a
/// number, or named an offset too large to hold.
fn parse_timezone_offset(value: &str) -> Option<i32> {
    let (sign, digits) = match value.as_bytes().first()? {
        b'+' => (1, &value[1..]),
        b'-' => (-1, &value[1..]),
        _ => return None,
    };
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let value = digits.parse::<i32>().ok()?;
    (value / 100)
        .checked_mul(60)?
        .checked_add(value % 100)?
        .checked_mul(sign)
}

/// Parses the `for-each-ref` format used by
/// [`RepositoryService::refs_command`]: NUL-separated fields, one newline-
/// terminated line per ref. Ref names cannot contain either byte, so the
/// framing is unambiguous.
///
/// A ref this cannot classify is skipped rather than fatal, exactly as
/// [`parse_worktree_list`] skips a field it does not know and
/// [`ChangeKind::Unknown`] absorbs a status letter it does not know. The
/// alternative — one `git update-ref refs/remotes/weird` or one branch whose
/// name is not UTF-8 discarding every changed path in the snapshot — treats a
/// ref nobody asked about as evidence that Git's whole answer is untrustworthy.
pub fn parse_refs(output: &[u8]) -> Result<RefListing, GitParseError> {
    const FORMAT: &str = "git for-each-ref";
    const REMOTES: &str = "refs/remotes/";
    let mut listing = RefListing::default();
    // A remote name may contain a slash, so `refs/remotes/te/am/main` is
    // `main` on a remote called `te/am` or `am/main` on one called `te`, and
    // the ref name alone cannot say which. The symbolic
    // `refs/remotes/<remote>/HEAD` refs in this same output are the one place
    // the boundary is unambiguous, because `HEAD` is always the last
    // component — so the remote-tracking refs are held back until every one of
    // those has been read, and then split at the longest remote name the
    // listing actually proved exists.
    let mut pending: Vec<(ValidatedRefName, Oid)> = Vec::new();
    for (record, line) in output
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .enumerate()
    {
        let fields: Vec<_> = line.split(|byte| *byte == 0).collect();
        if fields.len() != 5 {
            return Err(malformed(
                FORMAT,
                record,
                "ref record has a wrong field count",
            ));
        }
        // The field count is the framing and stays a hard requirement; the
        // name is not, because a ref name is bytes and only a `ValidatedRefName`
        // can ever be handed back to Git as a revision.
        let Some(name) = std::str::from_utf8(fields[0])
            .ok()
            .and_then(|name| ValidatedRefName::parse(name).ok())
        else {
            continue;
        };
        let oid = Oid::parse_object(utf8(fields[1], FORMAT, record, "objectname")?)
            .map_err(|error| malformed(FORMAT, record, error.to_string()))?;
        if name.as_str().starts_with("refs/heads/") {
            listing.local.push(LocalRefRecord {
                name,
                oid,
                upstream: optional_ref(fields[3]),
                head: fields[4] == b"*",
            });
            continue;
        }
        let Some(rest) = name.as_str().strip_prefix(REMOTES) else {
            continue;
        };
        // Symbolic-ness is read from the raw field rather than from a parsed
        // target, so a target this cannot represent still keeps the ref out of
        // the branch list.
        if !fields[2].is_empty() {
            if let (Some(remote), Some(target)) =
                (rest.strip_suffix("/HEAD"), optional_ref(fields[2]))
            {
                listing.remote_heads.push(RemoteHead {
                    remote: remote.to_owned(),
                    target,
                });
            }
            continue;
        }
        pending.push((name, oid));
    }
    let remotes: Vec<&str> = listing
        .remote_heads
        .iter()
        .map(|head| head.remote.as_str())
        .collect();
    for (name, oid) in pending {
        // Guaranteed: only a name carrying this prefix reaches `pending`.
        let rest = &name.as_str()[REMOTES.len()..];
        let split = remotes
            .iter()
            .filter(|remote| {
                rest.strip_prefix(**remote)
                    .is_some_and(|branch| branch.starts_with('/'))
            })
            .max_by_key(|remote| remote.len())
            .map(|remote| ((*remote).to_owned(), rest[remote.len() + 1..].to_owned()))
            // No remote in this listing advertises a `HEAD` that covers this
            // ref, so the first component is the only reading there is — and
            // it is the one Git's own default refspec produces.
            .or_else(|| {
                rest.split_once('/')
                    .map(|(remote, branch)| (remote.to_owned(), branch.to_owned()))
            });
        let Some((remote, branch)) = split else {
            continue;
        };
        listing.remote.push(RemoteRefRecord {
            remote,
            branch,
            name,
            oid,
        });
    }
    Ok(listing)
}

/// A ref name Git reported in an optional field, or `None` when the field was
/// empty or named something this cannot hand back to Git.
fn optional_ref(value: &[u8]) -> Option<ValidatedRefName> {
    ValidatedRefName::parse(std::str::from_utf8(value).ok()?).ok()
}

/// Parses `git config -z --get-regexp ^remote\.` output, whose records are
/// `key LF value NUL`.
pub fn parse_remote_config(output: &[u8]) -> Result<Vec<RemoteRecord>, GitParseError> {
    const FORMAT: &str = "git config";
    let mut remotes: BTreeMap<String, RemoteRecord> = BTreeMap::new();
    for (record, field) in nul_fields(output, FORMAT)?.into_iter().enumerate() {
        if field.is_empty() {
            continue;
        }
        let (key, value) = match field.iter().position(|byte| *byte == b'\n') {
            Some(split) => (&field[..split], &field[split + 1..]),
            None => (field, &field[field.len()..]),
        };
        let key = utf8(key, FORMAT, record, "config key")?;
        let Some(rest) = key.strip_prefix("remote.") else {
            continue;
        };
        // A remote name may itself contain dots, so the *last* dot separates
        // the name from the variable.
        let Some((name, variable)) = rest.rsplit_once('.') else {
            continue;
        };
        if name.is_empty() || !matches!(variable, "url" | "pushurl" | "gh-resolved") {
            continue;
        }
        let entry = remotes
            .entry(name.to_owned())
            .or_insert_with(|| RemoteRecord {
                name: name.to_owned(),
                fetch_url: None,
                push_url: None,
                gh_resolved: None,
            });
        // URLs are opaque configuration text rather than a path this service
        // reopens, so an undecodable byte is rendered rather than fatal.
        let value = String::from_utf8_lossy(value).into_owned();
        // Git fetches from the first configured URL. Preserve that primary
        // destination when a remote has multiple fetch or push URLs.
        match variable {
            "url" => _ = entry.fetch_url.get_or_insert(value),
            "pushurl" => _ = entry.push_url.get_or_insert(value),
            _ => entry.gh_resolved = Some(value),
        }
    }
    // A remote is somewhere to fetch from or push to; gh's note alone is not.
    Ok(remotes
        .into_values()
        .filter(|remote| remote.fetch_url.is_some() || remote.push_url.is_some())
        .collect())
}

/// Parses a NUL-delimited path list, deduplicated and sorted.
///
/// `git ls-files -c` prints one line per index stage, so an unmerged path
/// appears up to three times; the file tree wants it once.
pub fn parse_path_list(
    output: &[u8],
    format: &'static str,
) -> Result<Vec<RepoPath>, GitParseError> {
    let mut paths = nul_fields(output, format)?
        .into_iter()
        .filter(|field| !field.is_empty())
        .enumerate()
        .map(|(index, field)| repo_path_field(field, format, index))
        .collect::<Result<Vec<_>, _>>()?;
    paths.sort();
    paths.dedup();
    Ok(paths)
}

/// Parses `git ls-files -t`, deduplicated, sorted, and counted by
/// trackedness.
///
/// `-t` puts a one-byte status tag and a space ahead of each path. `?` is an
/// "other", i.e. an untracked file; every other tag a listing of cached and
/// other files can carry — `H` cached, `S` skip-worktree, `M` unmerged —
/// describes an index entry, so anything but `?` is tracked. `git ls-files`
/// prints one record per index stage, so an unmerged path arrives three times
/// and the count is taken after deduplication.
pub fn parse_working_files(output: &[u8]) -> Result<WorkingFiles, GitParseError> {
    const FORMAT: &str = "git ls-files -t";
    let mut tagged: BTreeMap<RepoPath, bool> = BTreeMap::new();
    for (record, field) in nul_fields(output, FORMAT)?.into_iter().enumerate() {
        if field.is_empty() {
            continue;
        }
        if field.len() < 2 || field[1] != b' ' {
            return Err(malformed(FORMAT, record, "record has no status tag"));
        }
        let tracked = tagged
            .entry(repo_path_field(&field[2..], FORMAT, record)?)
            .or_default();
        *tracked |= field[0] != b'?';
    }
    let tracked_count = tagged.values().filter(|tracked| **tracked).count();
    Ok(WorkingFiles {
        paths: tagged.into_keys().collect(),
        tracked_count,
        ..WorkingFiles::default()
    })
}

fn file_inventory_digest(files: &[u8], status: &[u8]) -> FileInventoryDigest {
    use sha2::{Digest, Sha256};

    let mut hasher = Sha256::new();
    for part in [files, status] {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part);
    }
    FileInventoryDigest(hasher.finalize().into())
}

/// SHA-256 over the snapshot's options, every raw listing, and the filesystem
/// identity of every path status reports, or `None` when one of those paths
/// was modified or changed at or after `racy_after`.
///
/// Status alone cannot stand for the line counts: an unstaged file edited
/// again keeps its status line, and an untracked file's line is only its
/// name. Their contents cannot change without changing the identity hashed
/// here, except within one timestamp tick, which the racy window excludes.
/// The ctime is checked as well as the mtime because a copy that restores
/// the mtime (`cp -p`, `rsync -t`) leaves only the ctime current.
///
/// Not covered: configuration that changes line counts without changing
/// status, such as `.git/info/attributes` or a `diff` driver. A read after
/// any other change picks it up.
///
/// A path stamped in the future, as an archive or a skewed network
/// filesystem can leave it, counts as racy until the clock passes it. Every
/// read runs in full until then; none is ever wrongly reported unchanged.
fn snapshot_digest(
    worktree: &Path,
    options: SnapshotOptions,
    listing: &SnapshotListing,
    racy_after: std::time::SystemTime,
) -> Option<SnapshotDigest> {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::MetadataExt;

    let mut hasher = Sha256::new();
    let part = |hasher: &mut Sha256, bytes: &[u8]| {
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    };
    part(&mut hasher, worktree.as_os_str().as_encoded_bytes());
    part(
        &mut hasher,
        &[
            u8::from(options.untracked_changes),
            u8::from(options.untracked_files),
        ],
    );
    part(&mut hasher, &listing.status_output);
    part(&mut hasher, &listing.files.stdout);
    part(
        &mut hasher,
        &listing.remotes.exit_code.unwrap_or(-1).to_le_bytes(),
    );
    part(&mut hasher, &listing.remotes.stdout);
    part(&mut hasher, &listing.refs.stdout);
    let operation = serde_json::to_vec(&listing.operation).unwrap_or_default();
    part(&mut hasher, &operation);
    for entry in &listing.status.entries {
        let Ok(metadata) = fs::symlink_metadata(worktree.join(entry.path.as_path())) else {
            hasher.update([0]);
            continue;
        };
        let changed = std::time::UNIX_EPOCH
            + Duration::new(
                metadata.ctime().max(0) as u64,
                metadata.ctime_nsec().clamp(0, 999_999_999) as u32,
            );
        if changed >= racy_after
            || metadata
                .modified()
                .map_or(true, |modified| modified >= racy_after)
        {
            return None;
        }
        hasher.update([1]);
        for field in [
            metadata.dev(),
            metadata.ino(),
            u64::from(metadata.mode()),
            metadata.size(),
            metadata.mtime() as u64,
            metadata.mtime_nsec() as u64,
            metadata.ctime() as u64,
            metadata.ctime_nsec() as u64,
        ] {
            hasher.update(field.to_le_bytes());
        }
    }
    Some(SnapshotDigest(hasher.finalize().into()))
}

/// Parses `git config --get-regexp ^remote\.`, whose exit 1 only means the
/// repository has no remotes configured.
fn remote_records(
    command: &CommandSpec,
    output: ProcessOutput,
) -> Result<Vec<RemoteRecord>, RepositoryError> {
    if output.success {
        let parsed = parse_remote_config(&output.stdout);
        invalid_output(parsed, output)
    } else if output.exit_code == Some(1) {
        Ok(Vec::new())
    } else {
        Err(git_failure(command, output).into())
    }
}

/// Parses `git ls-files -t -z` index records into each path and whether its
/// entry is skip-worktree (`S`). Conflict stages repeat a path.
#[doc(hidden)]
pub fn parse_tagged_index_paths(output: &[u8]) -> Result<Vec<(RepoPath, bool)>, GitParseError> {
    const FORMAT: &str = "git ls-files -t";
    let mut paths = Vec::new();
    for (record, field) in nul_fields(output, FORMAT)?.into_iter().enumerate() {
        if field.is_empty() {
            continue;
        }
        if field.len() < 2 || field[1] != b' ' {
            return Err(malformed(FORMAT, record, "record has no status tag"));
        }
        paths.push((
            repo_path_field(&field[2..], FORMAT, record)?,
            field[0] == b'S',
        ));
    }
    Ok(paths)
}

/// Git's file mode for a gitlink, i.e. a submodule's recorded commit.
#[doc(hidden)]
pub const GITLINK_MODE: u32 = 0o160_000;
/// Git's file mode for a symbolic link blob.
const SYMLINK_MODE: u32 = 0o120_000;

/// One index entry from `git ls-files -s -z`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct IndexEntry {
    pub mode: u32,
    oid: Oid,
    /// 0 for a merged path, 1/2/3 for base/ours/theirs of a conflict.
    stage: u8,
    pub path: RepoPath,
}

#[doc(hidden)]
pub fn parse_index_entries(output: &[u8]) -> Result<Vec<IndexEntry>, GitParseError> {
    const FORMAT: &str = "git ls-files -s";
    let mut entries = Vec::new();
    for (record, field) in nul_fields(output, FORMAT)?.into_iter().enumerate() {
        if field.is_empty() {
            continue;
        }
        let split = field
            .iter()
            .position(|byte| *byte == b'\t')
            .ok_or_else(|| malformed(FORMAT, record, "index entry has no path separator"))?;
        let mut columns = utf8(&field[..split], FORMAT, record, "index entry")?.split(' ');
        let mode = columns
            .next()
            .and_then(|mode| u32::from_str_radix(mode, 8).ok())
            .ok_or_else(|| malformed(FORMAT, record, "index entry mode is invalid"))?;
        let oid = columns
            .next()
            .ok_or_else(|| malformed(FORMAT, record, "index entry object id is missing"))
            .and_then(|oid| {
                Oid::parse_object(oid).map_err(|error| malformed(FORMAT, record, error.to_string()))
            })?;
        let stage = columns
            .next()
            .and_then(|stage| stage.parse::<u8>().ok())
            .filter(|stage| *stage <= 3)
            .ok_or_else(|| malformed(FORMAT, record, "index entry stage is invalid"))?;
        entries.push(IndexEntry {
            mode,
            oid,
            stage,
            path: repo_path_field(&field[split + 1..], FORMAT, record)?,
        });
    }
    Ok(entries)
}

fn parse_index_paths(output: &[u8]) -> Result<IndexPaths, GitParseError> {
    let entries = parse_index_entries(output)?;
    let gitlinks = entries.iter().any(|entry| entry.mode == GITLINK_MODE);
    let mut paths = entries
        .into_iter()
        .map(|entry| entry.path)
        .collect::<Vec<_>>();
    // Git lists the index in path order, conflict stages adjacent.
    paths.dedup();
    Ok(IndexPaths { paths, gitlinks })
}

/// One tree entry from `git ls-tree -z`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[doc(hidden)]
pub struct TreeEntry {
    pub mode: u32,
    pub oid: Oid,
    pub path: RepoPath,
}

#[doc(hidden)]
pub fn parse_tree_entries(output: &[u8]) -> Result<Vec<TreeEntry>, GitParseError> {
    const FORMAT: &str = "git ls-tree";
    let mut entries = Vec::new();
    for (record, field) in nul_fields(output, FORMAT)?.into_iter().enumerate() {
        if field.is_empty() {
            continue;
        }
        let split = field
            .iter()
            .position(|byte| *byte == b'\t')
            .ok_or_else(|| malformed(FORMAT, record, "tree entry has no path separator"))?;
        let mut columns = utf8(&field[..split], FORMAT, record, "tree entry")?.split(' ');
        let mode = columns
            .next()
            .and_then(|mode| u32::from_str_radix(mode, 8).ok())
            .ok_or_else(|| malformed(FORMAT, record, "tree entry mode is invalid"))?;
        // The object type column is redundant with the mode this service acts
        // on, so it is validated for shape and then skipped.
        columns
            .next()
            .ok_or_else(|| malformed(FORMAT, record, "tree entry type is missing"))?;
        let oid = columns
            .next()
            .ok_or_else(|| malformed(FORMAT, record, "tree entry object id is missing"))
            .and_then(|oid| {
                Oid::parse_object(oid).map_err(|error| malformed(FORMAT, record, error.to_string()))
            })?;
        entries.push(TreeEntry {
            mode,
            oid,
            path: repo_path_field(&field[split + 1..], FORMAT, record)?,
        });
    }
    Ok(entries)
}

/// One object of a `git cat-file --batch` stream.
#[derive(Debug, Clone, PartialEq, Eq)]
enum BatchObject {
    Content(Vec<u8>),
    /// Git answered `<oid> missing`, which it does for an object this
    /// repository does not have — the state a blobless or otherwise partial
    /// clone is left in when its promisor remote cannot be reached.
    Missing,
}

/// Splits `git cat-file --batch` output into one payload per requested object.
///
/// Each present object is a `<oid> <type> <size>` header line, exactly `size`
/// bytes of content, and a terminating newline, so the content itself needs no
/// escaping and a NUL or newline inside a blob cannot desynchronise the
/// stream. An absent object is a bare `<oid> missing` line with no content and
/// no trailing newline of its own.
fn parse_batch_blobs(
    output: &[u8],
    format: &'static str,
) -> Result<Vec<BatchObject>, GitParseError> {
    let mut objects = Vec::new();
    let mut cursor = 0;
    while cursor < output.len() {
        let record = objects.len();
        let header_end = output[cursor..]
            .iter()
            .position(|byte| *byte == b'\n')
            .map(|offset| cursor + offset)
            .ok_or(GitParseError::Truncated { format })?;
        let header = utf8(&output[cursor..header_end], format, record, "batch header")?;
        if header.ends_with(" missing") {
            objects.push(BatchObject::Missing);
            cursor = header_end + 1;
            continue;
        }
        let size = header
            .rsplit(' ')
            .next()
            .and_then(|size| size.parse::<usize>().ok())
            .ok_or_else(|| malformed(format, record, "batch header size is invalid"))?;
        let content_start = header_end + 1;
        let content_end = content_start
            .checked_add(size)
            .filter(|end| *end < output.len())
            .ok_or(GitParseError::Truncated { format })?;
        objects.push(BatchObject::Content(
            output[content_start..content_end].to_vec(),
        ));
        // Skip the newline Git appends after the content.
        cursor = content_end + 1;
    }
    Ok(objects)
}

/// Whether Git's porcelain output proves that no destination took the update.
///
/// `--porcelain` lines are `<flag> TAB <from>:<to> TAB <summary>`, and `!`
/// means a remote refused the update, which is definitive evidence that its
/// ref did not move. A remote with several push URLs is pushed to each in
/// turn, each reporting under its own `To` header, and one can refuse what
/// another accepted. So the push was refused only when every destination it
/// was sent to reported `!`; a destination that reported nothing, perhaps
/// because it could not be reached, proves nothing either way. Without the
/// captured destination list there is no count to hold the report to.
fn push_refused_everywhere(
    output: &[u8],
    refspec: &str,
    destinations: Option<&[OsString]>,
) -> bool {
    let flags: Vec<u8> = output
        .split(|byte| *byte == b'\n')
        .filter_map(|line| {
            let mut columns = line.split(|byte| *byte == b'\t');
            let flag = columns.next()?;
            (columns.next()? == refspec.as_bytes()).then(|| flag.first().copied().unwrap_or(b' '))
        })
        .collect();
    destinations.is_some_and(|destinations| {
        !destinations.is_empty()
            && flags.len() == destinations.len()
            && flags.iter().all(|flag| *flag == b'!')
    })
}

/// Classifies raw bytes without ever decoding them lossily.
fn classify_bytes(bytes: Vec<u8>) -> DiffSide {
    let size = bytes.len() as u64;
    if bytes.iter().take(BINARY_SNIFF_BYTES).any(|byte| *byte == 0) {
        return DiffSide::Binary { bytes: size };
    }
    match String::from_utf8(bytes) {
        Ok(text) => DiffSide::Text { text, bytes: size },
        Err(_) => DiffSide::InvalidUtf8 { bytes: size },
    }
}

/// Reads one comparison side from the worktree.
///
/// Every step here is anchored to a descriptor rather than to a name, because a
/// name resolves to whatever is there at the moment it is resolved. A symlink
/// is still reported as a link with its target rather than read as though it
/// were the file itself, but no component of the path is ever followed, the
/// size comes from the same descriptor the bytes come from, and the read is
/// bounded — so a classification and the read that acts on it cannot describe
/// different objects.
fn read_worktree_side(root: &fs_safety::Root, path: &RepoPath) -> DiffSide {
    let unreadable = |error: &dyn fmt::Display| DiffSide::Unreadable {
        reason: error.to_string(),
    };
    let relative = path.as_path();
    let metadata = match fs_safety::metadata_beneath(root, relative) {
        Ok(metadata) => metadata,
        Err(error) if error.is_not_found() => return DiffSide::Absent,
        Err(error) => return unreadable(&error),
    };
    if metadata.file_type().is_symlink() {
        return match fs_safety::read_link_beneath(root, relative) {
            Ok(target) => DiffSide::Symlink { target },
            Err(error) => unreadable(&error),
        };
    }
    if !metadata.is_file() {
        return DiffSide::NotRegularFile;
    }

    let mut file = match fs_safety::open_beneath(root, relative) {
        Ok(file) => file,
        Err(error) if error.is_not_found() => return DiffSide::Absent,
        Err(error) => return unreadable(&error),
    };
    let opened = match fs_safety::metadata_of(&file) {
        Ok(metadata) => metadata,
        Err(error) => return unreadable(&error),
    };
    if !opened.is_file() {
        return DiffSide::NotRegularFile;
    }
    if opened.len() > MAX_DIFF_SIDE_BYTES {
        return DiffSide::Oversize {
            bytes: opened.len(),
        };
    }
    match fs_safety::read_bounded(&mut file, MAX_DIFF_SIDE_BYTES) {
        // `read_bounded` reads one byte past the limit precisely so that "at the
        // limit" and "over it" stay distinguishable. A file that grew after its
        // size was taken from the descriptor lands here.
        Ok(bytes) if bytes.len() as u64 > MAX_DIFF_SIDE_BYTES => DiffSide::Oversize {
            bytes: bytes.len() as u64,
        },
        Ok(bytes) => classify_bytes(bytes),
        Err(error) => unreadable(&error),
    }
}

/// Measures untracked text without one Git process (or allocation) per file.
/// The same descriptor-relative resolver and per-side limit as the diff reader
/// apply; failed, changing, and budget-exhausted reads leave honest unknowns.
fn measure_untracked(
    worktree: &Path,
    entries: &mut [ChangedPath],
    cancellation: &CancellationToken,
) {
    let mut untracked = entries
        .iter_mut()
        .filter(|entry| entry.area == ChangeArea::Untracked && !entry.submodule)
        .take(MAX_UNTRACKED_STATUS_FILES)
        .peekable();
    if cancellation.is_cancelled() || untracked.peek().is_none() {
        return;
    }
    let Ok(root) = fs_safety::Root::open(worktree) else {
        return;
    };
    let mut remaining = MAX_UNTRACKED_STATUS_BYTES;
    let mut bytes = Vec::new();
    for entry in untracked {
        if cancellation.is_cancelled() {
            break;
        }
        // Whether the path is a link, even where the byte budget leaves its
        // lines uncounted.
        entry.link = fs_safety::metadata_beneath(&root, entry.path.as_path())
            .ok()
            .map(|metadata| metadata.file_type().is_symlink());
        if remaining == 0 {
            continue;
        }
        if let Some(lines) =
            untracked_line_count(&root, &entry.path, cancellation, &mut remaining, &mut bytes)
        {
            entry.added_lines = Some(lines);
            entry.removed_lines = Some(0);
        }
    }
}

/// Resolve the checkout locator once for operations that mix Git and direct
/// file access. If resolution fails, let Git report its usual path error.
#[doc(hidden)]
pub fn physical_worktree(worktree: &Path) -> Cow<'_, Path> {
    match worktree.canonicalize() {
        Ok(path) => Cow::Owned(path),
        Err(_) => Cow::Borrowed(worktree),
    }
}

fn untracked_line_count(
    root: &fs_safety::Root,
    path: &RepoPath,
    cancellation: &CancellationToken,
    remaining: &mut u64,
    bytes: &mut Vec<u8>,
) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;

    let relative = path.as_path();
    // Refuse known nonregular objects before opening, then classify the actual
    // descriptor again: a name can change between these two calls.
    let metadata = fs_safety::metadata_beneath(root, relative).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let mut file = fs_safety::open_beneath(root, relative).ok()?;
    let opened = fs_safety::metadata_of(&file).ok()?;
    if !opened.is_file() || opened.len() > MAX_DIFF_SIDE_BYTES || opened.len() >= *remaining {
        return None;
    }
    bytes.clear();
    let mut chunk = [0; 64 * 1024];
    loop {
        if cancellation.is_cancelled() || *remaining == 0 {
            return None;
        }
        // One extra byte distinguishes a file that grew beyond the limit.
        let limit = (MAX_DIFF_SIDE_BYTES + 1 - bytes.len() as u64)
            .min(*remaining)
            .min(chunk.len() as u64) as usize;
        let read = match file.read(&mut chunk[..limit]) {
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        };
        *remaining -= read as u64;
        if read == 0 {
            break;
        }
        let sniff = read.min(BINARY_SNIFF_BYTES.saturating_sub(bytes.len()));
        if chunk[..sniff].contains(&0) {
            return None;
        }
        if bytes.len() as u64 + read as u64 > MAX_DIFF_SIDE_BYTES {
            return None;
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
    // Reject concurrent writes and replacement/unlink races rather than attach
    // counts from a different object to this path in the snapshot.
    let identity = |metadata: &fs::Metadata| {
        (
            metadata.dev(),
            metadata.ino(),
            metadata.len(),
            metadata.mtime(),
            metadata.mtime_nsec(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        )
    };
    let after = fs_safety::metadata_of(&file).ok()?;
    let named = fs_safety::metadata_beneath(root, relative).ok()?;
    if identity(&opened) != identity(&after)
        || identity(&after) != identity(&named)
        || bytes.len() as u64 != after.len()
        || cancellation.is_cancelled()
    {
        return None;
    }
    std::str::from_utf8(bytes).ok()?;
    Some(
        bytes.iter().filter(|byte| **byte == b'\n').count() as u64
            + u64::from(!bytes.is_empty() && bytes.last() != Some(&b'\n')),
    )
}

fn increment(value: &mut u32) -> Result<(), GitParseError> {
    *value = value.checked_add(1).ok_or(GitParseError::CounterOverflow {
        format: "git status",
    })?;
    Ok(())
}

/// `for-each-ref` ends every record with a newline that its fields cannot
/// separate from a newline inside a worktree path, so each format ends in a
/// NUL and records are split on the NUL-newline pair, which no path contains.
pub fn nul_terminated_lines(output: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = output;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let (record, remainder) = match rest.windows(2).position(|pair| pair == b"\0\n") {
            Some(end) => (&rest[..end], &rest[end + 2..]),
            None => (rest, &[][..]),
        };
        rest = remainder;
        Some(record)
    })
}

fn nul_fields<'a>(output: &'a [u8], format: &'static str) -> Result<Vec<&'a [u8]>, GitParseError> {
    if output.is_empty() {
        return Ok(Vec::new());
    }
    if output.last() != Some(&0) {
        return Err(GitParseError::Truncated { format });
    }
    Ok(output[..output.len() - 1]
        .split(|byte| *byte == 0)
        .collect())
}

fn split_once_space(field: &[u8]) -> (&[u8], Option<&[u8]>) {
    match field.iter().position(|byte| *byte == b' ') {
        Some(index) => (&field[..index], Some(&field[index + 1..])),
        None => (field, None),
    }
}

fn current_record(
    current: &mut Option<WorktreeRecord>,
    index: usize,
) -> Result<&mut WorktreeRecord, GitParseError> {
    current
        .as_mut()
        .ok_or_else(|| malformed("git worktree list", index, "field appeared before worktree"))
}

fn utf8_value<'a>(
    value: Option<&'a [u8]>,
    format: &'static str,
    index: usize,
    name: &str,
) -> Result<&'a str, GitParseError> {
    let value = value.ok_or_else(|| malformed(format, index, format!("{name} is missing")))?;
    utf8(value, format, index, name)
}

fn utf8<'a>(
    value: &'a [u8],
    format: &'static str,
    index: usize,
    name: &str,
) -> Result<&'a str, GitParseError> {
    std::str::from_utf8(value).map_err(|_| malformed(format, index, format!("{name} is not UTF-8")))
}

fn optional_utf8(
    value: Option<&[u8]>,
    format: &'static str,
    index: usize,
) -> Result<Option<String>, GitParseError> {
    value
        .filter(|value| !value.is_empty())
        .map(|value| utf8(value, format, index, "value").map(str::to_owned))
        .transpose()
}

fn malformed(format: &'static str, record: usize, reason: impl Into<String>) -> GitParseError {
    GitParseError::Malformed {
        format,
        record,
        reason: reason.into(),
    }
}

pub(crate) const REMOVED_WORKTREE_HEADS: &str = "refs/cagents/removed-worktree-heads/";

fn is_hex_oid(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(unix)]
fn bytes_to_path(value: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStringExt;
    PathBuf::from(OsString::from_vec(value.to_vec()))
}

pub fn stable_worktree_id(path: &Path) -> WorktreeId {
    WorktreeId::from_uuid(stable_path_uuid(path))
}

fn stable_path_uuid(path: &Path) -> Uuid {
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str().as_bytes()
    };
    #[cfg(not(unix))]
    let path_text = path.to_string_lossy();
    #[cfg(not(unix))]
    let bytes = path_text.as_bytes();

    fn fnv(bytes: &[u8], seed: u64) -> u64 {
        bytes.iter().fold(seed, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
        })
    }
    let first = fnv(bytes, 0xcbf29ce484222325);
    let second = fnv(bytes, 0x84222325cbf29ce4);
    let mut uuid = [0_u8; 16];
    uuid[..8].copy_from_slice(&first.to_be_bytes());
    uuid[8..].copy_from_slice(&second.to_be_bytes());
    uuid[6] = (uuid[6] & 0x0f) | 0x80;
    uuid[8] = (uuid[8] & 0x3f) | 0x80;
    Uuid::from_bytes(uuid)
}

#[cfg(not(unix))]
fn bytes_to_path(value: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(value).into_owned())
}

impl From<RepoPathError> for ValidationError {
    fn from(error: RepoPathError) -> Self {
        Self::InvalidPath(error.to_string())
    }
}

impl From<OidError> for ValidationError {
    fn from(error: OidError) -> Self {
        Self::InvalidBase(error.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum BaseRevision {
    ObjectId(String),
    LocalBranch(ValidatedBranchName),
    RemoteRef(String),
}

impl BaseRevision {
    pub fn object_id(value: impl Into<String>) -> Result<Self, ValidationError> {
        let value = value.into();
        if is_hex_oid(&value) {
            Ok(Self::ObjectId(value))
        } else {
            Err(ValidationError::InvalidBase(value))
        }
    }

    pub fn remote_ref(value: impl Into<String>) -> Result<Self, ValidationError> {
        let value = value.into();
        let suffix = value.strip_prefix("refs/remotes/");
        if suffix.is_some_and(|suffix| ValidatedBranchName::parse(suffix).is_ok()) {
            Ok(Self::RemoteRef(value))
        } else {
            Err(ValidationError::InvalidBase(value))
        }
    }

    pub fn revision_argument(&self) -> String {
        match self {
            Self::ObjectId(oid) => oid.clone(),
            Self::LocalBranch(branch) => branch.full_ref(),
            Self::RemoteRef(reference) => reference.clone(),
        }
    }

    fn validate(&self) -> Result<(), ValidationError> {
        match self {
            Self::ObjectId(oid) => Self::object_id(oid.clone()).map(|_| ()),
            Self::LocalBranch(branch) => ValidatedBranchName::parse(branch.as_str()).map(|_| ()),
            Self::RemoteRef(reference) => Self::remote_ref(reference.clone()).map(|_| ()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateWorktreeRequest {
    pub repository: PathBuf,
    pub managed_root: PathBuf,
    /// Directory selected by the resolver for clone-local ignore policy.
    /// Explicit destination overrides exclude only that checkout; old requests
    /// without this hint also use the exact destination, never its shared parent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_ignore_root: Option<PathBuf>,
    pub destination: PathBuf,
    pub branch: ValidatedBranchName,
    pub base: BaseRevision,
    pub track: bool,
    pub operation_id: OperationId,
    /// Exact setup choice retained through uncertain creation and restart.
    #[serde(default)]
    pub setup_intent: Option<WorktreeSetupIntent>,
    /// What resolution could not confirm, such as an unreachable remote while
    /// checking for an existing branch; reported with the created worktree.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolution_warnings: Vec<ProcessFailure>,
    /// Git still registers a worktree at `destination` whose folder was
    /// deleted, so `git worktree add` takes that registration over.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replaces_missing: bool,
}

/// Whether Git registers `worktree` at `destination` while its folder is gone.
fn missing_registration(worktree: &WorktreeRecord, destination: &Path) -> bool {
    worktree.path == destination
        && !worktree.bare
        && !worktree.lock.locked
        && matches!(
            fs::symlink_metadata(&worktree.path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        )
}

/// User intent, resolved without creating directories or changing Git refs.
#[derive(Debug, Clone)]
pub struct WorktreeInput {
    pub repository: PathBuf,
    pub input: String,
    pub base: String,
    pub managed_directory: String,
    /// Optional final destination, absolute or relative to the repository root.
    pub destination: String,
    pub operation_id: OperationId,
}

/// The branch a worktree request names: the input itself, or the branch a
/// Linear issue URL implies. Pure, so a form can check it as the user types;
/// what the repository already holds is settled by `resolve_worktree_request`.
pub fn worktree_branch_input(input: &str) -> Result<String, ValidationError> {
    let input = input.trim();
    if !input.contains("://") {
        return ValidatedBranchName::parse(input).map(String::from);
    }
    let url = url::Url::parse(input)
        .map_err(|_| ValidationError::InvalidBranch("Enter a branch or Linear issue URL".into()))?;
    if url.scheme() != "https" || url.host_str() != Some("linear.app") {
        return Err(ValidationError::InvalidBranch(
            "Expected an https://linear.app issue URL".into(),
        ));
    }
    let segments: Vec<_> = url.path_segments().into_iter().flatten().collect();
    let issue = segments
        .iter()
        .position(|segment| *segment == "issue")
        .and_then(|index| segments.get(index + 1).map(|key| (index, *key)))
        .filter(|(_, key)| linear_issue_key(key));
    let Some((index, key)) = issue else {
        return Err(ValidationError::InvalidBranch(
            "Linear URL must contain /issue/TEAM-123".into(),
        ));
    };
    let title = segments.get(index + 2).copied().unwrap_or_default();
    let mut decoded = Vec::with_capacity(title.len());
    let mut bytes = title.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let hex = bytes
                .next()
                .and_then(|high| char::from(high).to_digit(16))
                .zip(bytes.next().and_then(|low| char::from(low).to_digit(16)))
                .ok_or_else(|| {
                    ValidationError::InvalidBranch("Malformed URL title encoding".into())
                })?;
            decoded.push((hex.0 * 16 + hex.1) as u8);
        } else {
            decoded.push(byte);
        }
    }
    let title = String::from_utf8(decoded)
        .map_err(|_| ValidationError::InvalidBranch("URL title is not UTF-8".into()))?;
    // Only use the slug actually supplied in the URL, never inferred metadata.
    let slug = title
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_lowercase();
    ValidatedBranchName::parse(if slug.is_empty() {
        key.to_string()
    } else {
        format!("{key}-{slug}")
    })
    .map(String::from)
}

fn linear_issue_key(value: &str) -> bool {
    value.split_once('-').is_some_and(|(team, number)| {
        !team.is_empty()
            && team.bytes().all(|byte| byte.is_ascii_alphabetic())
            && !number.is_empty()
            && number.bytes().all(|byte| byte.is_ascii_digit())
    })
}

/// The managed directory a branch's worktree is created in, relative to the
/// managed root.
///
/// A branch is a path already: `developer/team-123-fix` names a directory
/// `team-123-fix` inside `developer`, which is how every other tool that lays
/// worktrees out by branch spells it and what a reader expects to see in a
/// file manager. Encoding the slash produced `developer%2Fteam-123-fix`, a name
/// nobody typed and nobody could read.
///
/// Every other byte a filesystem or a shell could misread is still
/// percent-encoded, and a component the branch grammar forbids anyway - empty,
/// `.` or `..` - falls back to the encoded form so a destination can never
/// leave the managed root, whatever Git accepted.
fn branch_destination_component(branch: &str) -> PathBuf {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    fn encode(component: &str, allow_dot: bool) -> String {
        let mut encoded = String::with_capacity(component.len());
        for byte in component.bytes() {
            if byte.is_ascii_alphanumeric()
                || matches!(byte, b'-' | b'_')
                || (allow_dot && byte == b'.')
            {
                encoded.push(char::from(byte));
            } else {
                encoded.push('%');
                encoded.push(char::from(HEX[(byte >> 4) as usize]));
                encoded.push(char::from(HEX[(byte & 15) as usize]));
            }
        }
        encoded
    }
    let components: Vec<&str> = branch.split('/').collect();
    let nestable = components
        .iter()
        .all(|component| !component.is_empty() && !component.starts_with('.'));
    if !nestable {
        return PathBuf::from(encode(branch, false));
    }
    components
        .iter()
        .map(|component| encode(component, true))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeCreationPlan {
    pub validate_branch: CommandSpec,
    pub resolve_base: CommandSpec,
    pub check_branch_absent: CommandSpec,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeResidualState {
    pub branch_exists: bool,
    pub registered_worktree: Option<WorktreeRecord>,
    pub destination: DestinationResidualState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DestinationResidualState {
    Absent,
    EmptyDirectory,
    NonEmptyDirectory,
    File,
    Symlink,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum WorktreeCreationOutcome {
    Created {
        worktree: WorktreeRecord,
        warnings: Vec<ProcessFailure>,
    },
    NotCreated {
        failure: ProcessFailure,
    },
    OutcomeUnknown {
        failure: ProcessFailure,
        residual: WorktreeResidualState,
    },
}

#[derive(Debug, Error)]
pub enum RepositoryError {
    #[error(transparent)]
    Validation(#[from] ValidationError),
    #[error(transparent)]
    Parse(#[from] GitParseError),
    // The process output is diagnostic and rarely built, so it is boxed to
    // keep every `Result<_, RepositoryError>` small.
    #[error("invalid Git output: {error}")]
    InvalidGitOutput {
        error: GitParseError,
        process: Box<ProcessOutput>,
    },
    #[error("invalid Git command response: {source}")]
    InvalidResponse {
        #[source]
        source: Box<RepositoryError>,
        process: Box<ProcessOutput>,
    },
    #[error(transparent)]
    Process(#[from] ProcessFailure),
    #[error("invalid git output for {field}: {reason}")]
    InvalidOutput { field: &'static str, reason: String },
    #[error("{} is a Git directory with no resolvable work tree", .git_dir.display())]
    NoWorkTree { git_dir: PathBuf },
    #[error("cannot fetch remote {remote} because a remote group uses the same name")]
    FetchRemoteIsGroup { remote: String },
    /// The remote's pull request head is no longer the commit the caller was
    /// reviewing. The private ref now names `actual`; nothing else moved.
    #[error("pull request head moved from {expected} to {actual}")]
    PullRequestHeadMoved { expected: Oid, actual: Oid },
    /// An editor pane's file could not be read or saved, in words for the
    /// person who asked.
    #[error("{0}")]
    File(String),
    /// The pull request head fetched, but the remote no longer serves its base
    /// branch — deleted after a merge, or living only on a fork — so there is
    /// no tip to compute a merge base against.
    #[error("the remote no longer serves base branch {}: {failure}", base_branch.as_str())]
    PullRequestBaseUnavailable {
        base_branch: ValidatedBranchName,
        failure: Box<ProcessFailure>,
    },
    /// What a device's daemon said of a request it answered for a window,
    /// already in words a person reads.
    #[error("{0}")]
    Device(String),
}

#[derive(Clone)]
pub struct RepositoryService<E = SystemProcessExecutor> {
    git: PathBuf,
    executor: Arc<E>,
    /// Where status reads of a local checkout get their index; see
    /// [`PrivateIndexes`]. Never set for an executor that runs Git
    /// elsewhere, whose checkouts this process cannot copy.
    indexes: Option<Arc<PrivateIndexes>>,
}

impl RepositoryService<SystemProcessExecutor> {
    /// Git on this machine. Status reads go through this process's private
    /// index copies once [`PrivateIndexes::enable`] has been called.
    pub fn system(git: impl Into<PathBuf>) -> Self {
        Self {
            indexes: PrivateIndexes::enabled(),
            ..Self::new(git, Arc::new(SystemProcessExecutor))
        }
    }

    /// Reads status through `indexes` rather than this process's own.
    #[doc(hidden)]
    pub fn with_private_indexes(self, indexes: Arc<PrivateIndexes>) -> Self {
        Self {
            indexes: Some(indexes),
            ..self
        }
    }
}

/// A Git read with the same command environment and failure diagnostics as
/// [`RepositoryService`]. Callers supply the query they own.
pub struct GitQuery<'a, E> {
    service: &'a RepositoryService<E>,
    command: CommandSpec,
    /// The index copy the command reads, kept until it has finished.
    copy: Option<Arc<IndexCopy>>,
}

impl<E: ProcessExecutor> GitQuery<'_, E> {
    /// Read only objects already present in a partial clone.
    pub fn local_objects(mut self) -> Self {
        self.command = self.command.env("GIT_NO_LAZY_FETCH", "1");
        self
    }

    /// Read through this process's private copy of `worktree`'s index, if it
    /// has one, instead of `.git/index`. With `refresh`, Git may also rewrite
    /// the copy's stale stat data under the copy's own lock, which a read of
    /// the real index must never do.
    pub fn private_index(mut self, worktree: &Path, refresh: bool) -> Self {
        let (command, copy) = self
            .service
            .through_private_index(worktree, self.command, refresh);
        self.command = command;
        self.copy = copy;
        self
    }

    pub fn output_limits(mut self, stdout: usize, stderr: usize) -> Self {
        self.command = self.command.output_limits(stdout, stderr);
        self
    }

    pub fn run(self, cancellation: &CancellationToken) -> Result<ProcessOutput, ProcessFailure> {
        let output = self.service.run_checked(&self.command, cancellation);
        drop(self.copy);
        output
    }

    /// For Git predicates, exit status 1 means there was no match.
    pub fn matching(
        self,
        cancellation: &CancellationToken,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        let output = self.service.run(&self.command, cancellation)?;
        drop(self.copy);
        match output.exit_code {
            Some(0) => Ok(Some(output)),
            Some(1) => Ok(None),
            _ => Err(git_failure(&self.command, output)),
        }
    }

    pub fn parse<T>(
        self,
        cancellation: &CancellationToken,
        parser: impl FnOnce(&[u8]) -> Result<T, GitParseError>,
    ) -> Result<T, RepositoryError> {
        let output = self.run(cancellation)?;
        invalid_output(parser(&output.stdout), output)
    }
}

impl<E: ProcessExecutor> RepositoryService<E> {
    pub fn new(git: impl Into<PathBuf>, executor: Arc<E>) -> Self {
        Self {
            git: git.into(),
            executor,
            indexes: None,
        }
    }

    /// Construct a read without optional index locks or index refreshes.
    pub fn query<I, S>(&self, repository: &Path, arguments: I) -> GitQuery<'_, E>
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        GitQuery {
            service: self,
            command: self.git_read(repository, arguments),
            copy: None,
        }
    }

    /// `command`, a read of `worktree`, pointed at this process's private
    /// copy of its index, with the copy it must hold until the command
    /// finishes. Without a copy the command reads the real index unchanged.
    ///
    /// With `refresh`, Git may rewrite the copy, so the command gets its
    /// optional locks back, unless Git would also read submodules' status. It writes the copy whole: a split index would
    /// otherwise put a new shared index file in the checkout's Git directory.
    /// The copy keeps the real index's mtime, which Git's racy-entry check
    /// compares file times against, so the output is the real index's.
    fn through_private_index(
        &self,
        worktree: &Path,
        mut command: CommandSpec,
        refresh: bool,
    ) -> (CommandSpec, Option<Arc<IndexCopy>>) {
        let Some(copy) = self
            .indexes
            .as_ref()
            .and_then(|indexes| indexes.copy(worktree))
        else {
            return (command, None);
        };
        command = command.env("GIT_INDEX_FILE", copy.path());
        // The status Git runs in each populated submodule or other nested
        // repository inherits the optional locks, but not the index file,
        // and would refresh that repository's real index under its lock.
        let refresh = refresh
            && (!copy.may_have_gitlinks()
                || command.arguments.iter().any(|argument| {
                    argument == "--ignore-submodules=dirty" || argument == "--ignore-submodules=all"
                }));
        if refresh {
            let arguments = &mut command.arguments;
            if let Some(at) = arguments
                .iter()
                .position(|argument| argument == "--no-optional-locks")
            {
                arguments.splice(
                    at..=at,
                    [
                        OsString::from("-c"),
                        OsString::from("core.splitIndex=false"),
                    ],
                );
            }
            command = command.env("GIT_OPTIONAL_LOCKS", "1");
        }
        (command, Some(copy))
    }

    /// The queries every repository load starts from, in the order
    /// [`Self::discover`] consumes them.
    ///
    /// `--show-toplevel` is deliberately absent. It is the one query that is
    /// not valid everywhere a repository can be selected from: run inside a
    /// Git directory it exits 128 with "this operation must be run in a work
    /// tree", and a reopened project hands its common directory —
    /// `<root>/.git` — straight back here, so batching it in failed a Git call
    /// on every single load. `--is-inside-work-tree` answers the same question
    /// from anywhere without failing, so discovery asks that and resolves the
    /// root separately.
    pub fn discovery_commands(&self, selected_path: &Path) -> Vec<CommandSpec> {
        [
            "--is-bare-repository",
            "--git-common-dir",
            "--git-dir",
            "--is-inside-work-tree",
        ]
        .into_iter()
        .map(|query| {
            self.git_read(
                selected_path,
                ["rev-parse", "--path-format=absolute", query],
            )
        })
        .collect()
    }

    /// The root of the work tree containing `directory`, or configured by
    /// `core.worktree` when `directory` is a Git directory.
    pub fn worktree_root_command(&self, directory: &Path) -> CommandSpec {
        self.git_read(
            directory,
            ["rev-parse", "--path-format=absolute", "--show-toplevel"],
        )
    }

    pub fn worktree_list_command(&self, repository: &Path) -> CommandSpec {
        self.git_read(repository, ["worktree", "list", "--porcelain", "-z"])
    }

    pub fn status_command(&self, worktree: &Path) -> CommandSpec {
        self.status_command_with_untracked(worktree, true)
    }

    pub fn status_command_with_untracked(&self, worktree: &Path, untracked: bool) -> CommandSpec {
        self.git_read(
            worktree,
            [
                "status",
                "--porcelain=v2",
                "--branch",
                "--ahead-behind",
                // Every untracked file individually, not just the directory
                // that contains them: staging and discarding act on files.
                if untracked {
                    "--untracked-files=all"
                } else {
                    "--untracked-files=no"
                },
                "-z",
            ],
        )
    }

    /// Every file the working tree offers: tracked entries plus untracked ones
    /// that are not ignored, which is exactly what the file tree shows.
    ///
    /// `-t` prefixes each record with a status tag, and that tag is what lets
    /// the two be told apart: `-o` is "others", i.e. untracked, so a combined
    /// list counted as tracked overstates the tracked total by exactly the
    /// number of untracked files. `-z` keeps every path byte-exact.
    pub fn working_files_command(&self, worktree: &Path) -> CommandSpec {
        self.git_read(worktree, ["ls-files", "-tco", "--exclude-standard", "-z"])
    }

    /// Lists ignored files and collapsed folders without walking build trees.
    pub fn ignored_files(
        &self,
        worktree: &Path,
        known_files: &[RepoPath],
        cancellation: &CancellationToken,
    ) -> Result<WorkingFiles, RepositoryError> {
        let output = self.run_checked(
            &self.git_read(
                worktree,
                [
                    "ls-files",
                    "--others",
                    "--ignored",
                    "--exclude-standard",
                    "--directory",
                    "-z",
                ],
            ),
            cancellation,
        )?;
        let parsed = (|| {
            let mut files = WorkingFiles::default();
            for (record, field) in nul_fields(&output.stdout, "git ls-files --ignored")?
                .into_iter()
                .enumerate()
            {
                if field.is_empty() {
                    continue;
                }
                let (name, directory) = field
                    .strip_suffix(b"/")
                    .map_or((field, false), |name| (name, true));
                let path = repo_path_field(name, "git ls-files --ignored", record)?;
                if directory {
                    files.ignored_directories.push(path);
                } else {
                    files.ignored.push(path);
                }
            }
            Ok(files)
        })();
        let mut files = invalid_output(parsed, output)?;
        // A force-tracked child makes Git list an ignored folder's contents
        // instead of the folder itself. Classify their ancestors as well so
        // the folder retains its own ignored styling.
        let candidates: std::collections::BTreeSet<_> = files
            .ignored
            .iter()
            .chain(&files.ignored_directories)
            .chain(known_files)
            .flat_map(|path| path.as_path().ancestors().skip(1))
            .filter(|path| !path.as_os_str().is_empty())
            .collect();
        if !candidates.is_empty() {
            let input: Vec<u8> = candidates
                .into_iter()
                .flat_map(|path| {
                    path.as_os_str()
                        .as_encoded_bytes()
                        .iter()
                        .copied()
                        .chain([0])
                })
                .collect();
            let command = self
                .git_read(worktree, ["check-ignore", "--no-index", "-z", "--stdin"])
                .stdin(input);
            let output = self.run(&command, cancellation)?;
            if !output.success && output.exit_code != Some(1) {
                return Err(git_failure(&command, output).into());
            }
            let parsed = parse_path_list(&output.stdout, "git check-ignore");
            files
                .ignored_directories
                .extend(invalid_output(parsed, output)?);
            files.ignored_directories.sort();
            files.ignored_directories.dedup();
        }
        Ok(files)
    }

    /// What the index of `worktree` tracks, for watching it. Entry modes tell
    /// submodules apart without a `stat` per path.
    pub fn index_paths(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<IndexPaths, RepositoryError> {
        let output = self.run_checked(
            &self.git_read(worktree, ["ls-files", "-s", "-z"]),
            cancellation,
        )?;
        let parsed = parse_index_paths(&output.stdout);
        invalid_output(parsed, output)
    }

    /// Reads remote URLs from configuration rather than parsing `git remote
    /// -v`, whose columns are ambiguous for a URL containing whitespace.
    pub fn remotes_command(&self, worktree: &Path) -> CommandSpec {
        self.git_read(worktree, ["config", "-z", "--get-regexp", r"^remote\."])
    }

    pub fn refs_command(&self, worktree: &Path) -> CommandSpec {
        self.refs_command_over(worktree, &["refs/heads", "refs/remotes"])
    }

    fn refs_command_over(&self, worktree: &Path, patterns: &[&str]) -> CommandSpec {
        let mut arguments = vec![
            "for-each-ref",
            // `%00` separates the fields; a ref name can contain neither a
            // NUL nor a newline, so record framing stays unambiguous.
            "--format=%(refname)%00%(objectname)%00%(symref)%00%(upstream)%00%(HEAD)",
        ];
        arguments.extend(patterns);
        self.git_read(worktree, arguments)
    }

    /// Every local and remote-tracking ref in one read, for a caller
    /// deciding which worktrees a shared-ref change can have moved.
    pub fn ref_listing(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<RefListing, RepositoryError> {
        let output = self.run_checked(&self.refs_command(worktree), cancellation)?;
        let parsed = parse_refs(&output.stdout);
        invalid_output(parsed, output)
    }

    /// The listing a shared-ref change is judged against, or `None` when
    /// replace refs rewrite the graph that listing would be judged from:
    /// status and rev-list both honor them, the listing cannot, so no
    /// recorded count can be trusted against it.
    pub fn change_ref_listing(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<RefListing>, RepositoryError> {
        let command =
            self.refs_command_over(worktree, &["refs/heads", "refs/remotes", "refs/replace"]);
        let output = self.run_checked(&command, cancellation)?;
        let replaced = output
            .stdout
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .any(|line| {
                line.split(|byte| *byte == 0)
                    .next()
                    .is_some_and(|name| name.starts_with(b"refs/replace/"))
            });
        if replaced {
            return Ok(None);
        }
        let parsed = parse_refs(&output.stdout);
        invalid_output(parsed, output).map(Some)
    }

    /// How far `head` is ahead of and behind `upstream`, counted once for
    /// that pair rather than as part of a whole status read.
    pub fn ahead_behind(
        &self,
        worktree: &Path,
        head: &Oid,
        upstream: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<(u64, u64), RepositoryError> {
        let range = format!("{head}...{upstream}");
        let command = self.git_read(
            worktree,
            ["rev-list", "--left-right", "--count", range.as_str()],
        );
        let output = self.run_checked(&command, cancellation)?;
        let parsed = parse_ahead_behind_counts(&output.stdout);
        invalid_output(parsed, output)
    }

    /// Refuses removing `worktree` while its detached HEAD holds commits that
    /// no branch, remote-tracking branch or tag contains. Removing the
    /// worktree drops its HEAD, the one thing that points at them, so they
    /// would be lost without a word. A worktree on a branch keeps its commits
    /// on that branch and is never refused.
    ///
    /// The count runs from `repository` against the commit Git listed, so it
    /// works for a worktree whose directory is already gone. A count that
    /// fails or times out refuses too: removal is never authorized blind.
    pub fn refuse_losing_detached_commits(
        &self,
        repository: &Path,
        worktree: &WorktreeRecord,
        cancellation: &CancellationToken,
    ) -> Result<(), String> {
        if !worktree.detached {
            return Ok(());
        }
        let Some(head) = worktree.head_oid.as_deref() else {
            return Err(
                "Git listed this worktree's HEAD as detached without a commit, \
                 so the worktree was kept."
                    .into(),
            );
        };
        let short = head.get(..12).unwrap_or(head);
        let command = self
            .git_read(
                repository,
                [
                    "rev-list",
                    "--count",
                    head,
                    "--not",
                    "--branches",
                    "--remotes",
                    "--tags",
                ],
            )
            .timeout(Duration::from_secs(30))
            .output_limits(64, 64 * 1024);
        let count = self
            .run_checked(&command, cancellation)
            .map_err(RepositoryError::from)
            .and_then(|output| {
                let parsed = parse_utf8_line(&output.stdout, "rev-list count")?;
                parsed
                    .parse::<u64>()
                    .map_err(|_| RepositoryError::InvalidOutput {
                        field: "rev-list count",
                        reason: "count is not a number".into(),
                    })
            })
            .map_err(|error| {
                format!(
                    "Could not check whether detached HEAD {short} has commits on no branch, \
                     tag or remote, so the worktree was kept: {error}"
                )
            })?;
        match count {
            0 => Ok(()),
            count => Err(format!(
                "Detached HEAD {short} has {count} commit{} on no branch, tag or remote, \
                 which deleting the worktree would lose. Keep {} on a branch first, \
                 for example with `git branch NAME {short}`.",
                if count == 1 { "" } else { "s" },
                if count == 1 { "it" } else { "them" },
            )),
        }
    }

    /// Hold the checkout's HEAD writer lock through the final removal check.
    pub fn lock_worktree_head(
        &self,
        worktree: &Path,
        admin: &fs_safety::Root,
        cancellation: &CancellationToken,
    ) -> Result<WorktreeHeadLock, String> {
        let lock = if self
            .uses_files_ref_storage(worktree, cancellation)
            .map_err(|error| error.to_string())?
        {
            GitFileLock::acquire_beneath(admin, OsStr::new("HEAD"))?
        } else {
            // The linked worktree's reftable stack owns its HEAD. Git locks
            // the stack list, while the HEAD file is only a placeholder.
            let stack = fs_safety::open_directory_beneath(admin, Path::new("reftable"))
                .map_err(|error| error.to_string())?;
            GitFileLock::acquire_beneath(&stack, OsStr::new("tables.list"))?
        };
        Ok(WorktreeHeadLock(lock))
    }

    /// The last branch or tag can disappear after the removal preflight.
    /// Keep the approved detached tip outside the checkout's administration.
    pub fn preserve_detached_removal_head(
        &self,
        repository: &Path,
        head: &str,
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> Result<(), String> {
        if !is_hex_oid(head) {
            return Err("Git reported an invalid detached worktree HEAD.".into());
        }
        let reference = format!("{REMOVED_WORKTREE_HEADS}{head}");
        let command = self
            .git_mutation(
                repository,
                [
                    "update-ref",
                    "--no-deref",
                    "-m",
                    "cagents: retain detached worktree HEAD before removal",
                    &reference,
                    head,
                ],
            )
            .timeout(timeout);
        self.run_checked(&command, cancellation)
            .map(|_| ())
            .map_err(|error| error.reported_detail())
    }

    /// Line counts for one uncommitted area. The staged form compares HEAD to
    /// the index and also works on an unborn branch, where Git compares against
    /// the empty tree.
    pub fn numstat_command(&self, worktree: &Path, staged: bool) -> CommandSpec {
        let mut arguments = vec![OsString::from("diff")];
        if staged {
            arguments.push(OsString::from("--cached"));
        }
        arguments.extend([
            OsString::from("--numstat"),
            OsString::from("-z"),
            OsString::from("--find-renames"),
            OsString::from("--no-color"),
        ]);
        self.git_read(worktree, arguments)
    }

    /// Resolve the current worktree without gathering repository metadata.
    /// Selecting the Git directory itself still uses full discovery to find
    /// its registered checkout.
    pub fn discover_worktree_root(
        &self,
        selected_path: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<PathBuf>, RepositoryError> {
        match self.invocation_worktree(selected_path, cancellation) {
            Ok(root) => Ok(Some(root)),
            Err(error) if cancellation.is_cancelled() => Err(error),
            Err(_) => Ok(self.discover(selected_path, cancellation)?.worktree_root),
        }
    }

    pub fn discover(
        &self,
        selected_path: &Path,
        cancellation: &CancellationToken,
    ) -> Result<RepositoryInfo, RepositoryError> {
        let commands = self.discovery_commands(selected_path);
        let bare_output = self.run_checked(&commands[0], cancellation)?;
        let bare =
            attach_repository_process(parse_bool_line(&bare_output.stdout, "bare"), &bare_output)?;
        let common_output = self.run_checked(&commands[1], cancellation)?;
        let common_dir = attach_repository_process(
            parse_path_line(&common_output.stdout, "common_dir"),
            &common_output,
        )?;
        let git_dir_output = self.run_checked(&commands[2], cancellation)?;
        let git_dir = attach_repository_process(
            parse_path_line(&git_dir_output.stdout, "git_dir"),
            &git_dir_output,
        )?;
        // A bare repository has no work tree, so neither of the two remaining
        // queries is asked: `--is-inside-work-tree` has nothing to report and
        // `--show-toplevel` would fail there exactly as it does inside a Git
        // directory.
        let worktree_root = if bare {
            None
        } else {
            let inside_output = self.run_checked(&commands[3], cancellation)?;
            let inside_work_tree = attach_repository_process(
                parse_bool_line(&inside_output.stdout, "inside_work_tree"),
                &inside_output,
            )?;
            Some(if inside_work_tree {
                self.invocation_worktree(selected_path, cancellation)?
            } else {
                // The selected path is the Git directory itself, which has no
                // current work tree to be asked about. The repository still
                // has one, and a non-bare repository must never be rooted at
                // its Git directory: that is what titles a reopened card
                // `.git` and points its file tree at the repository's own
                // metadata.
                self.worktree_root_of(selected_path, &git_dir, cancellation)?
            })
        };
        Ok(RepositoryInfo {
            id: RepositoryId(stable_path_uuid(&common_dir)),
            selected_path: selected_path.to_path_buf(),
            common_dir,
            git_dir,
            worktree_root,
            is_bare: bare,
        })
    }

    /// The work tree a Git directory belongs to, resolved from outside every
    /// work tree.
    ///
    /// `git worktree list` answers from inside a Git directory. Match each
    /// candidate by its Git directory, then ask Git for the actual root: the
    /// main entry can name the metadata directory for a custom Git directory,
    /// while `--show-toplevel` respects `core.worktree`. A linked work tree's
    /// Git directory is `<common>/worktrees/<id>`, and `<id>` cannot be derived
    /// from the work tree's path. Deleted candidates cannot answer and are
    /// skipped; cancellation belongs to the whole request and ends the search.
    fn worktree_root_of(
        &self,
        git_directory: &Path,
        git_dir: &Path,
        cancellation: &CancellationToken,
    ) -> Result<PathBuf, RepositoryError> {
        for candidate in self.list_worktrees(git_directory, cancellation)? {
            if candidate.bare {
                continue;
            }
            let command = self.git_read(
                &candidate.path,
                ["rev-parse", "--path-format=absolute", "--git-dir"],
            );
            let output = match self.run_checked(&command, cancellation) {
                Ok(output) => output,
                Err(failure) if failure.kind == ProcessFailureKind::Cancelled => {
                    return Err(failure.into());
                }
                Err(_) => continue,
            };
            let Ok(candidate_git_dir) = parse_path_line(&output.stdout, "git_dir") else {
                continue;
            };
            if candidate_git_dir.as_path() == git_dir {
                let command = self.worktree_root_command(&candidate.path);
                let output = match self.run_checked(&command, cancellation) {
                    Ok(output) => output,
                    Err(failure) if failure.kind == ProcessFailureKind::Cancelled => {
                        return Err(failure.into());
                    }
                    Err(_) => continue,
                };
                return attach_repository_process(
                    parse_path_line(&output.stdout, "worktree_root"),
                    &output,
                );
            }
        }
        Err(RepositoryError::NoWorkTree {
            git_dir: git_dir.to_path_buf(),
        })
    }

    pub fn list_worktrees(
        &self,
        repository: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Vec<WorktreeRecord>, RepositoryError> {
        let command = self.worktree_list_command(repository);
        let output = self.run_checked(&command, cancellation)?;
        let parsed = parse_worktree_list(&output.stdout);
        match parsed {
            Ok(mut worktrees) => {
                for worktree in &mut worktrees {
                    worktree.created_at_unix_ms = std::fs::metadata(&worktree.path)
                        .ok()
                        .and_then(|metadata| worktree_birth_time(&metadata));
                }
                Ok(worktrees)
            }
            Err(error) => Err(RepositoryError::InvalidGitOutput {
                error,
                process: Box::new(output),
            }),
        }
    }

    pub fn status(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<StatusSnapshot, RepositoryError> {
        self.status_with_untracked(worktree, true, cancellation)
    }

    /// Reads the file list and v2 status through the bounded, cancellable executor.
    ///
    /// It runs only `git ls-files` and `git status` and adds no enrichment of its
    /// own: no file contents, line counts, remote queries or ahead/behind
    /// counts. `git status` may still hash changed files to tell whether they
    /// were modified. Each Git command uses
    /// [`MAX_FILE_INVENTORY_OUTPUT_BYTES`]; a process, output-limit or parse
    /// failure returns an error rather than an incomplete inventory.
    ///
    /// When both outputs hash to `previous`, nothing is parsed and the read
    /// reports [`FileInventoryRead::Unchanged`]: a periodic refresh of an idle
    /// worktree then costs two Git reads and a hash rather than a path
    /// allocation for every file in it.
    pub fn file_inventory(
        &self,
        worktree: &Path,
        previous: Option<FileInventoryDigest>,
        cancellation: &CancellationToken,
    ) -> Result<FileInventoryRead, RepositoryError> {
        let files_output = self.run_checked(
            &self
                .working_files_command(worktree)
                .output_limits(MAX_FILE_INVENTORY_OUTPUT_BYTES, DEFAULT_STDERR_LIMIT),
            cancellation,
        )?;
        // `--no-ahead-behind`: a file list has no use for the walk that
        // counts commits against the upstream, and without the counts a
        // fetch changes the digest only when the branch starts or stops
        // matching its upstream.
        let status_output = self
            .query(
                worktree,
                [
                    "status",
                    "--porcelain=v2",
                    "--branch",
                    "--no-ahead-behind",
                    "--untracked-files=all",
                    "-z",
                ],
            )
            .output_limits(MAX_FILE_INVENTORY_OUTPUT_BYTES, DEFAULT_STDERR_LIMIT)
            .private_index(worktree, true)
            .run(cancellation)?;
        let digest = file_inventory_digest(&files_output.stdout, &status_output.stdout);
        if previous == Some(digest) {
            return Ok(FileInventoryRead::Unchanged);
        }
        let files = invalid_output(parse_working_files(&files_output.stdout), files_output)?;
        let status = invalid_output(parse_status(&status_output.stdout), status_output)?;
        Ok(FileInventoryRead::Changed(Box::new(FileInventory {
            files,
            status,
            digest,
        })))
    }

    pub fn status_with_untracked(
        &self,
        worktree: &Path,
        untracked: bool,
        cancellation: &CancellationToken,
    ) -> Result<StatusSnapshot, RepositoryError> {
        self.status_with_output(worktree, untracked, cancellation)
            .map(|(status, _)| status)
    }

    /// [`Self::status_with_untracked`] with the raw output it parsed.
    fn status_with_output(
        &self,
        worktree: &Path,
        untracked: bool,
        cancellation: &CancellationToken,
    ) -> Result<(StatusSnapshot, Vec<u8>), RepositoryError> {
        let (command, copy) = self.through_private_index(
            worktree,
            self.status_command_with_untracked(worktree, untracked),
            true,
        );
        let output = self.run_checked(&command, cancellation);
        drop(copy);
        let output = output?;
        let parsed = parse_status(&output.stdout);
        match parsed {
            Ok(mut status) => {
                status.untracked_omitted = !untracked;
                Ok((status, output.stdout))
            }
            Err(error) => Err(RepositoryError::InvalidGitOutput {
                error,
                process: Box::new(output),
            }),
        }
    }

    /// Everything the source-control surfaces need about one worktree.
    pub fn snapshot(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<RepositorySnapshot, RepositoryError> {
        self.snapshot_with_options(worktree, SnapshotOptions::default(), cancellation)
    }

    /// Collapsed source-control groups do not enumerate or read untracked files.
    /// File browsing can still request the complete working-file list separately.
    pub fn snapshot_with_options(
        &self,
        worktree: &Path,
        options: SnapshotOptions,
        cancellation: &CancellationToken,
    ) -> Result<RepositorySnapshot, RepositoryError> {
        let worktree = physical_worktree(worktree);
        let worktree = worktree.as_ref();
        let listing = self.snapshot_listing(worktree, options, cancellation)?;
        self.complete_snapshot(worktree, listing, cancellation)
    }

    /// [`Self::snapshot_with_options`] for a caller that already holds the
    /// snapshot `previous` describes.
    ///
    /// Status, the file listing, remotes and refs are always read: together
    /// with the identity of every changed file they are what decides whether
    /// anything changed. Only when something did are the two `diff --numstat`
    /// walks run and untracked files read for their line counts, which on a
    /// large change set cost several times the status read itself.
    ///
    /// The digest covers each changed path's inode, size, mode, mtime and
    /// ctime, so rewriting a file that was already modified, which leaves its
    /// status line exactly as it was, still reads as a change. A file written
    /// within [`SNAPSHOT_RACY_WINDOW`] of the read could be written again
    /// within the same timestamp tick, so such a read returns no digest and
    /// the next one is read in full. The window is measured on this
    /// machine's clock, so a network filesystem whose server runs more than
    /// that far behind can defeat it.
    pub fn snapshot_if_changed(
        &self,
        worktree: &Path,
        options: SnapshotOptions,
        previous: Option<&SnapshotDigest>,
        cancellation: &CancellationToken,
    ) -> Result<SnapshotRead, RepositoryError> {
        let racy_after = std::time::SystemTime::now()
            .checked_sub(SNAPSHOT_RACY_WINDOW)
            .unwrap_or(std::time::UNIX_EPOCH);
        self.snapshot_settled_before(worktree, options, previous, racy_after, cancellation)
    }

    /// [`Self::snapshot_if_changed`] trusting the identity of files last
    /// written before `racy_after`.
    fn snapshot_settled_before(
        &self,
        worktree: &Path,
        options: SnapshotOptions,
        previous: Option<&SnapshotDigest>,
        racy_after: std::time::SystemTime,
        cancellation: &CancellationToken,
    ) -> Result<SnapshotRead, RepositoryError> {
        let worktree = physical_worktree(worktree);
        let worktree = worktree.as_ref();
        let listing = self.snapshot_listing(worktree, options, cancellation)?;
        let digest = snapshot_digest(worktree, options, &listing, racy_after);
        if digest.is_some() && digest.as_ref() == previous {
            return Ok(SnapshotRead::Unchanged);
        }
        let snapshot = self.complete_snapshot(worktree, listing, cancellation)?;
        Ok(SnapshotRead::Changed {
            snapshot: Box::new(snapshot),
            digest,
        })
    }

    /// [`Self::snapshot_if_changed`] for a file browser, which also shows
    /// the worktree's ignored entries ([`Self::ignored_files`]). The digest
    /// leaves them out, so they are read on every call, an unchanged one
    /// too, and returned beside the read rather than in its snapshot.
    pub fn browsing_snapshot_if_changed(
        &self,
        worktree: &Path,
        options: SnapshotOptions,
        previous: Option<&SnapshotDigest>,
        cancellation: &CancellationToken,
    ) -> Result<(SnapshotRead, WorkingFiles), RepositoryError> {
        let racy_after = std::time::SystemTime::now()
            .checked_sub(SNAPSHOT_RACY_WINDOW)
            .unwrap_or(std::time::UNIX_EPOCH);
        self.browsing_snapshot_settled_before(worktree, options, previous, racy_after, cancellation)
    }

    /// [`Self::browsing_snapshot_if_changed`] trusting the identity of files
    /// last written before `racy_after`.
    fn browsing_snapshot_settled_before(
        &self,
        worktree: &Path,
        options: SnapshotOptions,
        previous: Option<&SnapshotDigest>,
        racy_after: std::time::SystemTime,
        cancellation: &CancellationToken,
    ) -> Result<(SnapshotRead, WorkingFiles), RepositoryError> {
        let worktree = physical_worktree(worktree);
        let worktree = worktree.as_ref();
        let listing = self.snapshot_listing(worktree, options, cancellation)?;
        let digest = snapshot_digest(worktree, options, &listing, racy_after);
        if digest.is_some() && digest.as_ref() == previous {
            let parsed = parse_working_files(&listing.files.stdout);
            let known = invalid_output(parsed, listing.files)?;
            let ignored = self.ignored_files(worktree, &known.paths, cancellation)?;
            return Ok((SnapshotRead::Unchanged, ignored));
        }
        let snapshot = self.complete_snapshot(worktree, listing, cancellation)?;
        let ignored = self.ignored_files(worktree, &snapshot.files.paths, cancellation)?;
        Ok((
            SnapshotRead::Changed {
                snapshot: Box::new(snapshot),
                digest,
            },
            ignored,
        ))
    }

    /// The reads that decide whether a snapshot changed, parsed only as far
    /// as finding the changed paths.
    fn snapshot_listing(
        &self,
        worktree: &Path,
        options: SnapshotOptions,
        cancellation: &CancellationToken,
    ) -> Result<SnapshotListing, RepositoryError> {
        let (status, status_output) =
            self.status_with_output(worktree, options.untracked_changes, cancellation)?;

        let files_command = if options.untracked_files {
            self.working_files_command(worktree)
        } else {
            self.git_read(worktree, ["ls-files", "-tc", "--exclude-standard", "-z"])
        };
        let files = self.run_checked(&files_command, cancellation)?;
        let remotes_command = self.remotes_command(worktree);
        let remotes = self.run(&remotes_command, cancellation)?;
        let refs = self.run_checked(&self.refs_command(worktree), cancellation)?;
        // The panel is still worth showing without it: a failure to read
        // the operation only costs its banner.
        let operation = match self.in_progress_operation(worktree, cancellation) {
            Ok(operation) => operation,
            Err(error) if cancellation.is_cancelled() => return Err(error),
            Err(error) => {
                tracing::warn!(%error, "could not read the operation in progress");
                None
            }
        };
        Ok(SnapshotListing {
            status,
            status_output,
            files,
            remotes_command,
            remotes,
            refs,
            operation,
        })
    }

    /// Everything a listing leaves out: line counts and the parsed records.
    fn complete_snapshot(
        &self,
        worktree: &Path,
        listing: SnapshotListing,
        cancellation: &CancellationToken,
    ) -> Result<RepositorySnapshot, RepositoryError> {
        let SnapshotListing {
            mut status,
            files,
            remotes_command,
            remotes,
            refs,
            operation,
            ..
        } = listing;
        for (staged, area) in [(true, ChangeArea::Staged), (false, ChangeArea::Unstaged)] {
            // The unstaged diff compares the working tree against the index,
            // so it hashes racily clean files too unless it reads the copy
            // the status above refreshed.
            let (command, copy) =
                self.through_private_index(worktree, self.numstat_command(worktree, staged), false);
            let output = self.run_checked(&command, cancellation);
            drop(copy);
            let output = output?;
            let parsed = parse_numstat(&output.stdout);
            let records = invalid_output(parsed, output)?;
            merge_numstat(&mut status.entries, area, &records);
        }
        measure_untracked(worktree, &mut status.entries, cancellation);

        let parsed = parse_working_files(&files.stdout);
        let files = invalid_output(parsed, files)?;
        let remotes = remote_records(&remotes_command, remotes)?;
        let parsed = parse_refs(&refs.stdout);
        let refs = invalid_output(parsed, refs)?;

        Ok(RepositorySnapshot {
            status,
            files,
            remotes,
            local_refs: refs.local,
            remote_refs: refs.remote,
            remote_heads: refs.remote_heads,
            operation,
        })
    }

    /// The remotes configured for one worktree.
    ///
    /// Separate from [`Self::snapshot`] because a caller that only needs to
    /// know whether a repository has a remote at all must not be made to pay
    /// for a status, two numstats, a file listing and a ref walk.
    pub fn remotes(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Vec<RemoteRecord>, RepositoryError> {
        let command = self.remotes_command(worktree);
        let output = self.run(&command, cancellation)?;
        remote_records(&command, output)
    }

    /// The commit HEAD points at, or `None` on an unborn branch.
    pub fn resolve_head(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<Oid>, RepositoryError> {
        self.resolve_optional_revision(worktree, "HEAD", cancellation)
    }

    /// The full symbolic branch named by HEAD, including on an unborn
    /// branch. Detached HEAD returns None without scanning worktree files.
    pub fn symbolic_head(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<ValidatedRefName>, RepositoryError> {
        let command = self.git_read(worktree, ["symbolic-ref", "--quiet", "HEAD"]);
        let output = self.run(&command, cancellation)?;
        if !output.success {
            return if output.exit_code == Some(1) {
                Ok(None)
            } else {
                Err(git_failure(&command, output).into())
            };
        }
        let reference = parse_utf8_line(&output.stdout, "HEAD branch")?;
        ValidatedRefName::parse(reference)
            .map(Some)
            .map_err(|error| RepositoryError::InvalidOutput {
                field: "HEAD branch",
                reason: error.to_string(),
            })
    }

    /// Resolves a revision to a commit id, or `None` when it does not exist.
    ///
    /// `--quiet` makes an unresolvable revision exit 1 with no output, which is
    /// how an unborn branch is distinguished from a broken repository.
    fn resolve_optional_revision(
        &self,
        worktree: &Path,
        revision: &str,
        cancellation: &CancellationToken,
    ) -> Result<Option<Oid>, RepositoryError> {
        let command = self
            .git_read(
                worktree,
                [
                    OsString::from("rev-parse"),
                    OsString::from("--verify"),
                    OsString::from("--quiet"),
                    OsString::from("--end-of-options"),
                    format!("{revision}^{{commit}}").into(),
                ],
            )
            .env("GIT_NO_LAZY_FETCH", "1");
        let output = self.run(&command, cancellation)?;
        if !output.success {
            return if output.exit_code == Some(1) {
                Ok(None)
            } else {
                Err(git_failure(&command, output).into())
            };
        }
        let line = parse_utf8_line(&output.stdout, "revision")?;
        Oid::parse_object(line)
            .map(Some)
            .map_err(|error| RepositoryError::InvalidOutput {
                field: "revision",
                reason: error.to_string(),
            })
    }

    /// Looks up an exact ref path without Git's revision-name fallbacks.
    fn resolve_exact_ref_oid(
        &self,
        worktree: &Path,
        reference: &str,
        cancellation: &CancellationToken,
    ) -> Result<Oid, RepositoryError> {
        let command = self
            .git_read(
                worktree,
                ["show-ref", "--verify", "--hash", "--", reference],
            )
            .env("GIT_NO_LAZY_FETCH", "1");
        let output = self.run_checked(&command, cancellation)?;
        Oid::parse_object(parse_utf8_line(&output.stdout, "reference_oid")?).map_err(|error| {
            RepositoryError::InvalidOutput {
                field: "reference_oid",
                reason: error.to_string(),
            }
        })
    }

    /// Resolves an exact ref to a commit, distinguishing absence from a Git
    /// failure. Peeling the captured object cannot select a similarly named tag
    /// if the ref disappears between these reads.
    fn resolve_optional_ref(
        &self,
        worktree: &Path,
        reference: &str,
        cancellation: &CancellationToken,
    ) -> Result<Option<Oid>, RepositoryError> {
        let command = self
            .git_read(
                worktree,
                ["show-ref", "--verify", "--quiet", "--", reference],
            )
            .env("GIT_NO_LAZY_FETCH", "1");
        let output = self.run(&command, cancellation)?;
        if !output.success {
            return if output.exit_code == Some(1) {
                Ok(None)
            } else {
                Err(git_failure(&command, output).into())
            };
        }
        let oid = self.resolve_exact_ref_oid(worktree, reference, cancellation)?;
        self.resolve_optional_revision(worktree, oid.as_str(), cancellation)
    }

    /// The `git log` page for one history request.
    pub fn history_command(
        &self,
        worktree: &Path,
        start: &Oid,
        page: u32,
        path: Option<&RepoPath>,
    ) -> CommandSpec {
        let mut arguments = vec![
            OsString::from("log"),
            OsString::from("--no-color"),
            OsString::from("-z"),
            format!("--format={HISTORY_FORMAT}").into(),
            OsString::from("--date=raw"),
            format!("--skip={}", u64::from(page) * u64::from(HISTORY_PAGE_SIZE)).into(),
            format!("--max-count={HISTORY_PAGE_SIZE}").into(),
            OsString::from(start.as_str()),
        ];
        if let Some(path) = path {
            arguments.push(OsString::from("--"));
            arguments.push(path.as_os_str().to_owned());
        }
        self.git_literal_read(worktree, arguments)
    }

    /// One page of history, newest first.
    pub fn history(
        &self,
        request: &HistoryRequest,
        cancellation: &CancellationToken,
    ) -> Result<Vec<CommitSummary>, RepositoryError> {
        let start = match &request.revision {
            // Resolved before walking so that every page of one paging session
            // is taken from the same starting commit, and so that an unborn
            // branch is an empty history rather than a `git log` failure.
            HistoryRevision::Head => match self.resolve_head(&request.worktree, cancellation)? {
                Some(oid) => oid,
                None => return Ok(Vec::new()),
            },
            HistoryRevision::Object { oid } => oid.clone(),
            HistoryRevision::Reference { name } => {
                match self.resolve_optional_revision(
                    &request.worktree,
                    name.as_str(),
                    cancellation,
                )? {
                    Some(oid) => oid,
                    None => return Ok(Vec::new()),
                }
            }
        };
        let command = self.history_command(
            &request.worktree,
            &start,
            request.page,
            request.path.as_ref(),
        );
        let output = self.run_checked(&command, cancellation)?;
        let parsed = parse_history(&output.stdout);
        invalid_output(parsed, output)
    }

    /// The merge base of `base_ref` and HEAD, which is what a branch
    /// comparison must diff against: comparing against the base tip would also
    /// show every commit the base gained since this branch left it.
    pub fn resolve_compare_base(
        &self,
        worktree: &Path,
        base_ref: &ValidatedRefName,
        cancellation: &CancellationToken,
    ) -> Result<Oid, RepositoryError> {
        self.resolve_branch_range(worktree, base_ref, cancellation)
            .map(|(_, merge_base, _)| merge_base)
    }

    /// Resolves `(head, merge_base, base_tip)` for an immutable branch diff.
    pub fn resolve_branch_range(
        &self,
        worktree: &Path,
        base_ref: &ValidatedRefName,
        cancellation: &CancellationToken,
    ) -> Result<(Oid, Oid, Oid), RepositoryError> {
        let head =
            self.resolve_head(worktree, cancellation)?
                .ok_or(RepositoryError::InvalidOutput {
                    field: "head",
                    reason: "an unborn branch has nothing to compare".into(),
                })?;
        let base = self
            .resolve_optional_ref(worktree, base_ref.as_str(), cancellation)?
            .ok_or_else(|| RepositoryError::InvalidOutput {
                field: "base_ref",
                reason: format!("{base_ref} does not resolve to a commit"),
            })?;
        let command = self
            .git_read(worktree, ["merge-base", base.as_str(), head.as_str()])
            .env("GIT_NO_LAZY_FETCH", "1");
        let output = self.run_checked(&command, cancellation)?;
        let line = parse_utf8_line(&output.stdout, "merge_base")?;
        let merge_base =
            Oid::parse_object(line).map_err(|error| RepositoryError::InvalidOutput {
                field: "merge_base",
                reason: error.to_string(),
            })?;
        Ok((head, merge_base, base))
    }

    /// Files that differ between the merge base and HEAD.
    pub fn branch_diff_entries(
        &self,
        worktree: &Path,
        base_ref: &ValidatedRefName,
        cancellation: &CancellationToken,
    ) -> Result<Vec<DiffEntry>, RepositoryError> {
        self.branch_comparison(worktree, base_ref, cancellation)
            .map(|comparison| comparison.entries)
    }

    /// Compares locally resolved immutable commits, without fetching missing
    /// objects. The returned HEAD is the one actually used by both diff reads.
    pub fn branch_comparison(
        &self,
        worktree: &Path,
        base_ref: &ValidatedRefName,
        cancellation: &CancellationToken,
    ) -> Result<BranchComparison, RepositoryError> {
        let (head, merge_base, base_oid) =
            self.resolve_branch_range(worktree, base_ref, cancellation)?;
        let entries = self.range_entries(worktree, Some(&merge_base), &head, cancellation)?;
        Ok(BranchComparison {
            base_ref: base_ref.clone(),
            base_oid,
            head,
            merge_base,
            entries,
        })
    }

    /// Updates the tracking refs of a configured remote using its fetch refspecs.
    ///
    /// Setting `prune` also asks Git to prune stale tracking refs. Otherwise
    /// Git uses its configured pruning policy. A failure or cancellation
    /// carries Git's diagnostics and may leave ref updates already made.
    /// A name shared with a remote group is refused before contacting a remote.
    pub fn fetch(
        &self,
        worktree: &Path,
        remote: &str,
        prune: bool,
        cancellation: &CancellationToken,
    ) -> Result<(), RepositoryError> {
        // A rejected argument or transport diagnostic can contain a URL with
        // credentials. Keep Git's output with the caller.
        let execute = |command: &CommandSpec| self.executor.execute(command, cancellation);
        // Require a configured remote. Fetch itself also accepts URLs, paths
        // and remote groups in this position.
        let lookup = self.git_read(worktree, ["remote", "get-url", "--", remote]);
        execute(&lookup)?.require_success(&lookup.program)?;
        // Git can expand a group even when a configured remote shares its name.
        let groups = self.git_read(
            worktree,
            [
                "config",
                "--null",
                "--name-only",
                "--get-regexp",
                r"^remotes\.",
            ],
        );
        let output = execute(&groups)?;
        if output.exit_code != Some(1) {
            let group_key = format!("remotes.{remote}");
            if output
                .require_success(&groups.program)?
                .stdout
                .split(|byte| *byte == 0)
                .any(|key| key == group_key.as_bytes())
            {
                return Err(RepositoryError::FetchRemoteIsGroup {
                    remote: remote.to_owned(),
                });
            }
        }
        // A fetch can start detached maintenance after updating refs. Keep
        // this operation within the process group the executor can cancel.
        let mut command = self.git_mutation(worktree, ["fetch", "--no-auto-maintenance"]);
        if prune {
            command = command.arg("--prune");
        }
        let command = command.args(["--", remote]);
        execute(&command)?.require_success(&command.program)?;
        Ok(())
    }

    /// Fetches one pull request's head and base branch into the private
    /// [`PULL_REQUEST_REF_NAMESPACE`] and resolves the range to review.
    ///
    /// The fetch names exactly two refspecs and forces only the private refs,
    /// with `--no-tags`, no submodule recursion and no `FETCH_HEAD` write, so
    /// no branch, tag or remote-tracking ref of the user's can move. The empty
    /// `--refmap=` is what keeps the remote-tracking refs still: given a
    /// command-line refspec, Git otherwise also applies the remote's
    /// configured fetch mapping to every ref it transferred, so fetching the
    /// base branch would advance `refs/remotes/<remote>/<base>` as well, and
    /// with it the ahead/behind counts and the expectation an implicit
    /// `--force-with-lease` checks. Fetches
    /// for one repository are serialized process-wide: two review panes
    /// opening at once would otherwise race Git's own ref lock and one of
    /// them would fail for no reason the user can see.
    ///
    /// `expected_head` is the commit the caller read from the forge. When the
    /// remote now serves a different head, the fetch has still updated the
    /// private ref, and the caller gets [`RepositoryError::PullRequestHeadMoved`]
    /// rather than a range whose line numbers no longer match the review
    /// comments it was about to anchor.
    pub fn fetch_pull_request_range(
        &self,
        worktree: &Path,
        remote: &str,
        number: u64,
        base_branch: &ValidatedBranchName,
        expected_head: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<PullRequestRange, RepositoryError> {
        let _remote = self.checked_remote(worktree, remote, cancellation)?;
        let (head_ref, base_ref) = pull_request_refs(number)?;
        let output = self.run_checked(
            &self.git_read(
                worktree,
                ["rev-parse", "--path-format=absolute", "--git-common-dir"],
            ),
            cancellation,
        )?;
        let common_dir = parse_path_line(&output.stdout, "common_dir")?;
        let _guard = PULL_REQUEST_FETCH_LOCKS.lock(&common_dir);
        let fetch = |refspec: String| {
            self.git_mutation(
                worktree,
                [
                    "fetch",
                    "--quiet",
                    "--no-tags",
                    "--no-recurse-submodules",
                    "--no-write-fetch-head",
                    "--refmap=",
                    "--end-of-options",
                    remote,
                    &refspec,
                ],
            )
        };
        let resolve = |reference: &ValidatedRefName, field: &'static str| {
            self.resolve_optional_revision(worktree, reference.as_str(), cancellation)?
                .ok_or_else(|| RepositoryError::InvalidOutput {
                    field,
                    reason: format!("{reference} was not written by the fetch"),
                })
        };
        // The head is fetched on its own first: a moved head is settled before
        // any time is spent on the base, and a base the remote no longer
        // serves cannot take the head down with it in one refused fetch.
        self.run_checked(
            &fetch(format!("+refs/pull/{number}/head:{}", head_ref.as_str())),
            cancellation,
        )?;
        let head = resolve(&head_ref, "pull_request_head")?;
        if head != *expected_head {
            return Err(RepositoryError::PullRequestHeadMoved {
                expected: expected_head.clone(),
                actual: head,
            });
        }
        let base_refspec = format!("+refs/heads/{}:{}", base_branch.as_str(), base_ref.as_str());
        match self.run_checked(&fetch(base_refspec), cancellation) {
            Ok(_) => {}
            Err(failure) if base_ref_is_missing(&failure) => {
                return Err(RepositoryError::PullRequestBaseUnavailable {
                    base_branch: base_branch.clone(),
                    failure: Box::new(failure),
                });
            }
            Err(failure) => return Err(failure.into()),
        }
        let base_tip = resolve(&base_ref, "pull_request_base")?;
        let command = self
            .git_read(worktree, ["merge-base", base_tip.as_str(), head.as_str()])
            .env("GIT_NO_LAZY_FETCH", "1");
        let output = self.run_checked(&command, cancellation)?;
        let line = parse_utf8_line(&output.stdout, "merge_base")?;
        let merge_base =
            Oid::parse_object(line).map_err(|error| RepositoryError::InvalidOutput {
                field: "merge_base",
                reason: error.to_string(),
            })?;
        Ok(PullRequestRange {
            number,
            base_branch: base_branch.clone(),
            head_mirror: head_ref,
            base_mirror: base_ref,
            head,
            base_tip,
            merge_base,
        })
    }

    /// Deletes the private pull request refs whose number `retain` rejects,
    /// returning the numbers it removed.
    ///
    /// A fetched pair pins its objects against `gc` for as long as it exists,
    /// so a caller that knows which pull requests are still worth reviewing —
    /// typically the open ones — prunes the rest. Refs outside
    /// [`PULL_REQUEST_REF_NAMESPACE`], and anything in it that is not a
    /// `<number>/head` or `<number>/base` pair this application writes, are
    /// never touched.
    pub fn prune_pull_request_refs(
        &self,
        worktree: &Path,
        retain: impl Fn(u64) -> bool,
        cancellation: &CancellationToken,
    ) -> Result<Vec<u64>, RepositoryError> {
        let output = self.run_checked(
            &self.git_read(
                worktree,
                ["rev-parse", "--path-format=absolute", "--git-common-dir"],
            ),
            cancellation,
        )?;
        let common_dir = parse_path_line(&output.stdout, "common_dir")?;
        let _guard = PULL_REQUEST_FETCH_LOCKS.lock(&common_dir);
        let listing = self.run_checked(
            &self.git_read(
                worktree,
                [
                    "for-each-ref",
                    "--format=%(refname)",
                    &format!("{PULL_REQUEST_REF_NAMESPACE}/"),
                ],
            ),
            cancellation,
        )?;
        let listing =
            String::from_utf8(listing.stdout).map_err(|error| RepositoryError::InvalidOutput {
                field: "pull_request_refs",
                reason: error.to_string(),
            })?;
        let mut pruned = Vec::new();
        for name in listing.lines() {
            let Some(number) = pull_request_ref_number(name) else {
                continue;
            };
            if retain(number) {
                continue;
            }
            let reference = ValidatedRefName::parse(name)?;
            self.run_checked(
                &self.git_mutation(
                    worktree,
                    ["update-ref", "-d", "--end-of-options", reference.as_str()],
                ),
                cancellation,
            )?;
            if !pruned.contains(&number) {
                pruned.push(number);
            }
        }
        Ok(pruned)
    }

    /// Files that differ between two commits' trees, with rename detection and
    /// line counts, in the same form the branch and commit listings use.
    pub fn range_diff_entries(
        &self,
        worktree: &Path,
        old: &Oid,
        new: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<Vec<DiffEntry>, RepositoryError> {
        self.range_entries(worktree, Some(old), new, cancellation)
    }

    /// Files a commit changed relative to `parent`, or to the empty tree when
    /// `parent` is `None`.
    pub fn commit_diff_entries(
        &self,
        worktree: &Path,
        oid: &Oid,
        parent: Option<&Oid>,
        cancellation: &CancellationToken,
    ) -> Result<Vec<DiffEntry>, RepositoryError> {
        self.range_entries(worktree, parent, oid, cancellation)
    }

    fn range_entries(
        &self,
        worktree: &Path,
        old: Option<&Oid>,
        new: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<Vec<DiffEntry>, RepositoryError> {
        let command = self.range_diff_command(worktree, old, new, "--name-status");
        let output = self.run_checked(&command, cancellation)?;
        let parsed = parse_name_status(&output.stdout);
        let mut entries = invalid_output(parsed, output)?;
        let command = self.range_diff_command(worktree, old, new, "--numstat");
        let output = self.run_checked(&command, cancellation)?;
        let parsed = parse_numstat(&output.stdout);
        let records = invalid_output(parsed, output)?;
        merge_diff_numstat(&mut entries, &records);
        Ok(entries)
    }

    fn range_diff_command(
        &self,
        worktree: &Path,
        old: Option<&Oid>,
        new: &Oid,
        format: &str,
    ) -> CommandSpec {
        let mut arguments = vec![
            OsString::from("diff-tree"),
            OsString::from("-r"),
            OsString::from("-z"),
            OsString::from("--no-commit-id"),
            OsString::from("--find-renames"),
            OsString::from("--no-color"),
            OsString::from(format),
        ];
        match old {
            Some(old) => {
                arguments.extend([OsString::from(old.as_str()), OsString::from(new.as_str())])
            }
            // `--root` compares a root commit against the empty tree without
            // this service having to know the repository's hash algorithm and
            // therefore its empty-tree id.
            None => arguments.extend([OsString::from("--root"), OsString::from(new.as_str())]),
        }
        self.git_read(worktree, arguments)
            .env("GIT_NO_LAZY_FETCH", "1")
    }

    /// Reads both sides of one path's comparison.
    ///
    /// Blobs are read lazily, one path at a time, because a repository-wide
    /// prefetch would read megabytes the user never looks at.
    pub fn diff(
        &self,
        request: &DiffRequest,
        cancellation: &CancellationToken,
    ) -> Result<DiffContent, RepositoryError> {
        let worktree = request.worktree.as_path();
        let old_path = request.old_path.as_ref().unwrap_or(&request.path);
        match &request.basis {
            DiffBasis::IndexToWorktree => {
                let worktree = physical_worktree(worktree);
                let worktree = worktree.as_ref();
                // Keep the filesystem side on the root observed before Git's
                // index read, even if that pathname is replaced afterward.
                let root = fs_safety::Root::open(worktree);
                let stages = self.index_entries(worktree, old_path, cancellation)?;
                let worktree_side = match root {
                    Ok(root) => read_worktree_side(&root, &request.path),
                    Err(error) => DiffSide::Unreadable {
                        reason: error.to_string(),
                    },
                };
                let stage = |number: u8| stages.iter().find(|entry| entry.stage == number);
                if stage(0).is_none() && (1..=3).any(|number| stage(number).is_some()) {
                    // An unmerged path has no stage 0. Treating that absence as
                    // an empty old side would claim the file was added, so the
                    // three conflict stages are reported instead.
                    return Ok(DiffContent::Unmerged {
                        base: self.entry_side(worktree, stage(1), cancellation)?,
                        ours: self.entry_side(worktree, stage(2), cancellation)?,
                        theirs: self.entry_side(worktree, stage(3), cancellation)?,
                        worktree: worktree_side,
                    });
                }
                Ok(DiffContent::Comparison {
                    old: self.entry_side(worktree, stage(0), cancellation)?,
                    new: worktree_side,
                    old_label: "Index".into(),
                    new_label: "Working tree".into(),
                })
            }
            DiffBasis::HeadToIndex => {
                let old = match self.resolve_head(worktree, cancellation)? {
                    Some(head) => self.tree_side(worktree, &head, old_path, cancellation)?,
                    None => DiffSide::Absent,
                };
                let stages = self.index_entries(worktree, &request.path, cancellation)?;
                let staged = stages.iter().find(|entry| entry.stage == 0);
                Ok(DiffContent::Comparison {
                    old,
                    new: self.entry_side(worktree, staged, cancellation)?,
                    old_label: "HEAD".into(),
                    new_label: "Index".into(),
                })
            }
            DiffBasis::MergeBaseToHead {
                base_ref,
                head,
                merge_base,
            } => Ok(DiffContent::Comparison {
                old: self.tree_side(worktree, merge_base, old_path, cancellation)?,
                new: self.tree_side(worktree, head, &request.path, cancellation)?,
                old_label: format!("{} ({})", base_ref.short_name(), merge_base.short()),
                new_label: format!("HEAD ({})", head.short()),
            }),
            DiffBasis::CommitToParent { oid, parent } => {
                let old = match parent {
                    Some(parent) => self.tree_side(worktree, parent, old_path, cancellation)?,
                    None => DiffSide::Absent,
                };
                Ok(DiffContent::Comparison {
                    old,
                    new: self.tree_side(worktree, oid, &request.path, cancellation)?,
                    old_label: match parent {
                        Some(parent) => parent.short().to_owned(),
                        None => "root commit".into(),
                    },
                    new_label: oid.short().to_owned(),
                })
            }
            DiffBasis::PullRequest {
                number,
                base_ref,
                head,
                merge_base,
            } => Ok(DiffContent::Comparison {
                old: self.tree_side(worktree, merge_base, old_path, cancellation)?,
                new: self.tree_side(worktree, head, &request.path, cancellation)?,
                old_label: format!("{} ({})", base_ref.short_name(), merge_base.short()),
                new_label: format!("#{number} ({})", head.short()),
            }),
        }
    }

    /// Index entries for exactly one path, including every conflict stage.
    fn index_entries(
        &self,
        worktree: &Path,
        path: &RepoPath,
        cancellation: &CancellationToken,
    ) -> Result<Vec<IndexEntry>, RepositoryError> {
        let command = self.git_literal_read(
            worktree,
            [
                OsString::from("ls-files"),
                OsString::from("-s"),
                OsString::from("-z"),
                OsString::from("--"),
                path.as_os_str().to_owned(),
            ],
        );
        let output = self.run_checked(&command, cancellation)?;
        let parsed = parse_index_entries(&output.stdout);
        let entries = invalid_output(parsed, output)?;
        // A pathspec also matches everything beneath a directory of the same
        // name, so only the exact path is kept.
        Ok(entries
            .into_iter()
            .filter(|entry| entry.path == *path)
            .collect())
    }

    fn entry_side(
        &self,
        worktree: &Path,
        entry: Option<&IndexEntry>,
        cancellation: &CancellationToken,
    ) -> Result<DiffSide, RepositoryError> {
        match entry {
            Some(entry) => self.object_side(worktree, entry.mode, &entry.oid, cancellation),
            None => Ok(DiffSide::Absent),
        }
    }

    fn tree_side(
        &self,
        worktree: &Path,
        revision: &Oid,
        path: &RepoPath,
        cancellation: &CancellationToken,
    ) -> Result<DiffSide, RepositoryError> {
        let command = self.git_literal_read(
            worktree,
            [
                OsString::from("ls-tree"),
                OsString::from("-z"),
                OsString::from(revision.as_str()),
                OsString::from("--"),
                path.as_os_str().to_owned(),
            ],
        );
        let output = self.run_checked(&command, cancellation)?;
        let parsed = parse_tree_entries(&output.stdout);
        let entries = invalid_output(parsed, output)?;
        match entries.into_iter().find(|entry| entry.path == *path) {
            Some(entry) => self.object_side(worktree, entry.mode, &entry.oid, cancellation),
            None => Ok(DiffSide::Absent),
        }
    }

    /// One side read from the object database, classified by its file mode.
    fn object_side(
        &self,
        worktree: &Path,
        mode: u32,
        oid: &Oid,
        cancellation: &CancellationToken,
    ) -> Result<DiffSide, RepositoryError> {
        if mode == GITLINK_MODE {
            // A gitlink's object is a commit in another repository, not
            // content this repository can read.
            return Ok(DiffSide::Submodule {
                oid: Some(oid.clone()),
            });
        }
        let command = self
            .git_read(worktree, ["cat-file", "--batch"])
            .stdin(format!("{oid}\n").into_bytes())
            // The header arrives before the content, so even a truncated read
            // still carries the true size and can report oversize precisely.
            .output_limits(
                MAX_DIFF_SIDE_BYTES as usize + BATCH_HEADER_SLACK,
                DEFAULT_STDERR_LIMIT,
            );
        let output = match self.executor.execute(&command, cancellation) {
            Ok(output) if output.success => output,
            Ok(output) => return Err(git_failure(&command, output).into()),
            // An object too large for one side of a comparison is an answer,
            // not a failure, so this one kind is deliberately not logged as
            // one.
            Err(failure) if failure.kind == ProcessFailureKind::OutputLimit => {
                return Ok(DiffSide::Oversize {
                    bytes: batch_header_size(&failure.stdout).unwrap_or(MAX_DIFF_SIDE_BYTES + 1),
                });
            }
            Err(failure) => {
                log_git_failure(&command, &failure);
                return Err(failure.into());
            }
        };
        let parsed = parse_batch_blobs(&output.stdout, "git cat-file --batch");
        let mut objects = invalid_output(parsed, output)?;
        let bytes = match objects.pop() {
            Some(BatchObject::Content(bytes)) => bytes,
            // Git understood itself perfectly well; the object simply is not
            // here. Reporting that as malformed output blamed the wrong thing
            // and hid the only actionable fact, which is that this side of the
            // comparison cannot be read from this repository.
            Some(BatchObject::Missing) => {
                return Ok(DiffSide::Unreadable {
                    reason: format!("{oid} is not in this repository"),
                });
            }
            None => {
                return Err(RepositoryError::InvalidOutput {
                    field: "cat_file_batch",
                    reason: "no object was returned".into(),
                });
            }
        };
        if bytes.len() as u64 > MAX_DIFF_SIDE_BYTES {
            return Ok(DiffSide::Oversize {
                bytes: bytes.len() as u64,
            });
        }
        if mode == SYMLINK_MODE {
            // A symlink's blob is its target, which is a path rather than file
            // content and must keep its bytes.
            return Ok(DiffSide::Symlink {
                target: bytes_to_path(&bytes),
            });
        }
        Ok(classify_bytes(bytes))
    }

    /// Stages exactly these paths with one index write.
    ///
    /// `git add` matches every pathspec against every index entry, which
    /// takes tens of seconds for tens of thousands of selected files; `update-index`
    /// looks each path up directly. `--remove` stages deletions and
    /// `--replace` a file that became a directory or the reverse, as `add -A`
    /// does. Skip-worktree entries are absent by design, so they are left
    /// alone rather than staged as deletions. A path it cannot stage,
    /// such as a plain directory or one beyond a symlink, stops it before the
    /// index is written.
    pub fn stage_command(
        &self,
        worktree: &Path,
        paths: &[RepoPath],
    ) -> Result<CommandSpec, ValidationError> {
        if paths.is_empty() {
            return Err(ValidationError::EmptySelection);
        }
        Ok(self
            .git_literal_mutation(
                worktree,
                [
                    "update-index",
                    "--add",
                    "--remove",
                    "--replace",
                    "--ignore-skip-worktree-entries",
                    "-z",
                    "--stdin",
                ],
            )
            .stdin(pathspec_input(paths)))
    }

    /// True when the index differs from HEAD.
    ///
    /// `git diff --cached --quiet` exits 1 to mean "there are differences", and
    /// works on an unborn branch because Git compares against the empty tree.
    pub fn has_staged_changes(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<bool, RepositoryError> {
        let command = self.git_read(worktree, ["diff", "--cached", "--quiet"]);
        let output = self.run(&command, cancellation)?;
        match output.exit_code {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            _ => Err(git_failure(&command, output).into()),
        }
    }

    /// True when Git has a merge waiting to be concluded by a commit.
    ///
    /// This is how `git commit` itself decides whether an index identical to
    /// HEAD's tree may still be committed: a merge conflict resolved in
    /// favour of ours leaves nothing staged, and `git status` reports nothing
    /// changed, yet the merge commit is still required and plain `git commit`
    /// still creates it. A cherry-pick or revert gets no such allowance; Git
    /// calls that commit empty and refuses it.
    ///
    /// `MERGE_HEAD` is per-worktree, so its location comes from Git rather
    /// than from an assumed `.git/` layout: a linked worktree keeps it in its
    /// own administrative directory, and every ref backend writes it as a
    /// file.
    pub fn has_pending_merge(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<bool, RepositoryError> {
        let command = self.git_read(worktree, ["rev-parse", "--git-path", "MERGE_HEAD"]);
        let output = self.run_checked(&command, cancellation)?;
        let path = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
        // `--git-path` answers relative to the working directory it ran in,
        // which is the worktree.
        Ok(!path.is_empty() && worktree.join(bytes_to_path(path)).exists())
    }

    /// The merge, rebase, cherry-pick or revert this worktree stopped in, or
    /// `None` when it is in none of them.
    ///
    /// One `rev-parse --git-path` locates the state files, since a linked
    /// worktree keeps them in its own administrative directory, and the rest
    /// is reading those few small files; Git is asked again only while a
    /// cherry-pick or revert may be stopped, to resolve its pseudo-ref. A
    /// rebase is reported ahead of the merge or pick it is replaying, because
    /// `--continue` and `--abort` belong to the rebase. `git am`, which
    /// shares `rebase-apply`, is not one of these operations and is reported
    /// as none.
    pub fn in_progress_operation(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<InProgressOperation>, RepositoryError> {
        self.operation_state(worktree, true, cancellation)
    }

    /// The current sequencer operation, without reading its commit message.
    pub fn operation_kind(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<OperationKind>, RepositoryError> {
        self.operation_state(worktree, false, cancellation)
            .map(|operation| operation.map(|operation| operation.kind))
    }

    fn operation_state(
        &self,
        worktree: &Path,
        read_message: bool,
        cancellation: &CancellationToken,
    ) -> Result<Option<InProgressOperation>, RepositoryError> {
        let mut arguments = vec![OsString::from("rev-parse")];
        for state in OPERATION_STATE_PATHS {
            arguments.push(OsString::from("--git-path"));
            arguments.push(OsString::from(state));
        }
        let command = self.git_read(worktree, arguments);
        let output = self.run_checked(&command, cancellation)?;
        let located: Vec<PathBuf> = output
            .stdout
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| worktree.join(bytes_to_path(line)))
            .collect();
        let [merge_head, rebase_merge, rebase_apply, sequencer, merge_msg] = located.as_slice()
        else {
            return Err(RepositoryError::InvalidOutput {
                field: "git-path",
                reason: format!(
                    "expected {} paths, got {}",
                    OPERATION_STATE_PATHS.len(),
                    located.len()
                ),
            });
        };
        let read_line = |path: &Path| {
            fs::read(path).ok().and_then(|bytes| {
                let line = String::from_utf8_lossy(&bytes).trim().to_owned();
                (!line.is_empty()).then_some(line)
            })
        };
        let read_number = |path: &Path| read_line(path).and_then(|line| line.parse::<u32>().ok());

        let rebase = if rebase_merge.is_dir() {
            Some((
                rebase_merge.join("msgnum"),
                rebase_merge.join("end"),
                rebase_merge,
            ))
        } else if rebase_apply.is_dir() && !rebase_apply.join("applying").exists() {
            Some((
                rebase_apply.join("next"),
                rebase_apply.join("last"),
                rebase_apply,
            ))
        } else {
            None
        };
        let merging = merge_head.exists();
        // A stopped cherry-pick or revert always leaves the message it
        // prepared, so without one there is no pseudo-ref to resolve.
        let picking = if rebase.is_none() && !merging && merge_msg.exists() {
            self.pending_pick(worktree, cancellation)?
        } else {
            None
        };
        let (kind, pending_commit, subject, progress) =
            if let Some((step, steps, directory)) = rebase {
                let subject = read_line(&directory.join("head-name")).map(|name| {
                    name.strip_prefix("refs/heads/")
                        .map_or_else(|| name.clone(), str::to_owned)
                });
                let progress = read_number(&step).zip(read_number(&steps));
                (OperationKind::Rebase, false, subject, progress)
            } else if merging {
                (OperationKind::Merge, true, None, None)
            } else if let Some(kind) = picking {
                (kind, true, None, None)
            } else if sequencer.is_dir() {
                // Between two steps of a sequence: the last pick was committed
                // and `--continue` applies the next. The to-do list says which
                // command the sequence runs; the sequencer spells `revert`
                // out, and its abbreviations are those of `pick`.
                let next = fs::read(sequencer.join("todo")).unwrap_or_default();
                let next = String::from_utf8_lossy(&next);
                let Some(command) = next
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty() && !line.starts_with('#'))
                else {
                    return Ok(None);
                };
                let kind = match command.split_whitespace().next() {
                    Some("revert") => OperationKind::Revert,
                    _ => OperationKind::CherryPick,
                };
                (kind, false, None, None)
            } else {
                return Ok(None);
            };

        let message = match (read_message, kind) {
            (false, _) => None,
            // The stopped commit's message, with the conflict list Git
            // appends to it as comments.
            (true, OperationKind::Rebase) => {
                self.prepared_message(worktree, &rebase_merge.join("message"), cancellation)?
            }
            (true, _) if pending_commit => {
                self.prepared_message(worktree, merge_msg, cancellation)?
            }
            (true, _) => None,
        };
        // A cherry-pick or revert is named by the commit it applies, whose
        // subject opens the message Git prepared from it.
        let subject = subject.or_else(|| {
            matches!(kind, OperationKind::CherryPick | OperationKind::Revert)
                .then(|| message.as_deref()?.lines().next().map(str::to_owned))
                .flatten()
        });
        Ok(Some(InProgressOperation {
            kind,
            pending_commit,
            sequence: matches!(kind, OperationKind::CherryPick | OperationKind::Revert)
                && sequencer.is_dir(),
            subject,
            progress,
            message,
        }))
    }

    /// The cherry-pick or revert whose pseudo-ref Git holds, resolved
    /// through Git so the reftable backend, which keeps no file for it, is
    /// read too.
    fn pending_pick(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<OperationKind>, RepositoryError> {
        let command = self
            .git_read(worktree, ["cat-file", "--batch-check=%(objecttype)"])
            .stdin(b"CHERRY_PICK_HEAD\nREVERT_HEAD\n".to_vec());
        let output = self.run_checked(&command, cancellation)?;
        let mut answers = output.stdout.split(|byte| *byte == b'\n');
        // Each line is the object's type, or `<name> missing`.
        let resolved = |answer: Option<&[u8]>| answer == Some(b"commit".as_slice());
        Ok(if resolved(answers.next()) {
            Some(OperationKind::CherryPick)
        } else if resolved(answers.next()) {
            Some(OperationKind::Revert)
        } else {
            None
        })
    }

    /// A message Git prepared, `MERGE_MSG` or a stopped rebase step's, as
    /// the commit it prepares would record it: Git's own `stripspace`
    /// removes the conflict list and every other comment line, honouring the
    /// repository's `core.commentChar`.
    fn prepared_message(
        &self,
        worktree: &Path,
        path: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, RepositoryError> {
        let Some(message) = read_bounded_message(path) else {
            return Ok(None);
        };
        let command = self
            .git_read(worktree, ["stripspace", "--strip-comments"])
            .stdin(message.into_bytes());
        let output = self.run_checked(&command, cancellation)?;
        let message = String::from_utf8_lossy(&output.stdout)
            .trim_end()
            .to_owned();
        Ok((!message.is_empty()).then_some(message))
    }

    /// The conflicted paths in `selection` whose working-tree file still
    /// holds a conflict marker; see [`scan_conflict_markers`].
    ///
    /// Only an unmerged path is scanned. A resolved or ordinary file may
    /// legitimately contain marker-like lines, such as a test fixture or this
    /// very documentation, and staging it is not resolving a conflict. Each
    /// is scanned for markers of the width its `conflict-marker-size`
    /// attribute gives, which is the width Git wrote.
    pub fn conflict_marker_paths(
        &self,
        worktree: &Path,
        selection: &[PathSelection],
        cancellation: &CancellationToken,
    ) -> Result<Vec<RepoPath>, RepositoryError> {
        let worktree = physical_worktree(worktree);
        self.scan_worktree_conflict_markers(&worktree, selection, cancellation)
    }

    #[doc(hidden)]
    pub fn scan_worktree_conflict_markers(
        &self,
        worktree: &Path,
        selection: &[PathSelection],
        cancellation: &CancellationToken,
    ) -> Result<Vec<RepoPath>, RepositoryError> {
        // Unmerged entries are few even in a large index, so they are listed
        // whole rather than matched against a long selection.
        let command = self.git_literal_read(worktree, ["ls-files", "--unmerged", "-z"]);
        let output = self.run_checked(&command, cancellation)?;
        if output.stdout.is_empty() {
            return Ok(Vec::new());
        }
        let unmerged: HashSet<&[u8]> = output
            .stdout
            .split(|byte| *byte == 0)
            .filter_map(|record| record.splitn(2, |byte| *byte == b'\t').nth(1))
            .collect();
        let mut candidates = Vec::new();
        let mut seen = HashSet::new();
        for entry in selection {
            let path = &entry.path;
            if unmerged.contains(path.as_bytes()) && seen.insert(path) {
                candidates.push(path);
            }
        }
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        let widths = self.conflict_marker_sizes(worktree, &candidates, cancellation)?;
        let root = fs_safety::Root::open(worktree)
            .map_err(|error| ValidationError::Io(error.to_string()))?;
        let mut marked = Vec::new();
        for path in candidates {
            // A conflict that deleted the file on one side may leave no
            // file at all, and a symlink or directory holds no text.
            let Ok(metadata) = fs_safety::metadata_beneath(&root, path.as_path()) else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            let width = widths
                .get(path.as_bytes())
                .copied()
                .unwrap_or(DEFAULT_CONFLICT_MARKER_SIZE);
            let mut file = fs_safety::open_beneath(&root, path.as_path())
                .map_err(|error| ValidationError::Io(format!("{path}: {error}")))?;
            if scan_conflict_markers(&mut file, width, cancellation)
                .map_err(|error| ValidationError::Io(format!("{path}: {error}")))?
            {
                marked.push(path.clone());
            }
        }
        Ok(marked)
    }

    /// Each path's `conflict-marker-size` attribute, where one is set to a
    /// number. The paths go on standard input, so their count is unbounded.
    fn conflict_marker_sizes(
        &self,
        worktree: &Path,
        paths: &[&RepoPath],
        cancellation: &CancellationToken,
    ) -> Result<HashMap<Vec<u8>, usize>, RepositoryError> {
        let mut input = Vec::new();
        for path in paths {
            input.extend_from_slice(path.as_bytes());
            input.push(0);
        }
        let command = self
            .git_literal_read(
                worktree,
                ["check-attr", "-z", "--stdin", "conflict-marker-size"],
            )
            .stdin(input);
        let output = self.run_checked(&command, cancellation)?;
        // Records are `<path> NUL <attribute> NUL <value> NUL`.
        let fields: Vec<&[u8]> = output.stdout.split(|byte| *byte == 0).collect();
        Ok(fields
            .chunks_exact(3)
            .filter_map(|record| {
                let width = std::str::from_utf8(record[2]).ok()?.parse::<usize>().ok()?;
                (width > 0).then(|| (record[0].to_vec(), width))
            })
            .collect())
    }

    /// The branch's configured upstream as an explicit push target, or `None`
    /// when it has no upstream and the user must choose one.
    pub fn upstream_push_target(
        &self,
        worktree: &Path,
        branch: &ValidatedBranchName,
        cancellation: &CancellationToken,
    ) -> Result<Option<PushTarget>, RepositoryError> {
        let remote = self.branch_config(worktree, branch, "remote", cancellation)?;
        let merge = self.branch_config(worktree, branch, "merge", cancellation)?;
        let (Some(remote), Some(merge)) = (remote, merge) else {
            return Ok(None);
        };
        let _remote = self.checked_remote(worktree, &remote, cancellation)?;
        Ok(Some(PushTarget::Upstream {
            remote,
            remote_ref: ValidatedRefName::parse(merge)?,
        }))
    }

    /// The repository a local branch publishes to, independent of the forge's
    /// default base repository (which can be the upstream of a fork).
    pub fn branch_remote(
        &self,
        worktree: &Path,
        branch: &ValidatedBranchName,
        cancellation: &CancellationToken,
    ) -> Result<Option<RemoteRecord>, RepositoryError> {
        let command = self.git_read(
            worktree,
            ["config", "-z", "--get-regexp", r"^(remote|branch)\."],
        );
        let output = self.run(&command, cancellation)?;
        if !output.success {
            return if output.exit_code == Some(1) {
                Ok(None)
            } else {
                Err(git_failure(&command, output).into())
            };
        }
        let config = String::from_utf8_lossy(&output.stdout).into_owned();
        let remotes = invalid_output(parse_remote_config(&output.stdout), output)?;
        let values: BTreeMap<_, _> = config
            .split('\0')
            .filter_map(|entry| entry.split_once('\n'))
            .collect();
        let selected = values
            .get(format!("branch.{}.pushremote", branch.as_str()).as_str())
            .or_else(|| values.get("remote.pushdefault"))
            .or_else(|| values.get(format!("branch.{}.remote", branch.as_str()).as_str()));
        Ok(match selected {
            Some(name) => remotes.into_iter().find(|remote| remote.name == *name),
            None => remotes
                .iter()
                .find(|remote| remote.name == "origin")
                .cloned()
                .or_else(|| (remotes.len() == 1).then(|| remotes[0].clone())),
        })
    }

    fn branch_config(
        &self,
        worktree: &Path,
        branch: &ValidatedBranchName,
        key: &str,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, RepositoryError> {
        let command = self.git_read(
            worktree,
            [
                OsString::from("config"),
                OsString::from("-z"),
                OsString::from("--get"),
                format!("branch.{}.{key}", branch.as_str()).into(),
            ],
        );
        let output = self.run(&command, cancellation)?;
        if !output.success {
            return if output.exit_code == Some(1) {
                Ok(None)
            } else {
                Err(git_failure(&command, output).into())
            };
        }
        let value = output
            .stdout
            .strip_suffix(&[0])
            .unwrap_or(&output.stdout)
            .to_vec();
        if value.is_empty() {
            return Ok(None);
        }
        Ok(Some(String::from_utf8_lossy(&value).into_owned()))
    }

    /// Validates a proposed remote branch name with Git itself.
    pub fn check_ref_format_command(&self, worktree: &Path, reference: &str) -> CommandSpec {
        self.git_read(
            worktree,
            [OsString::from("check-ref-format"), reference.into()],
        )
    }

    pub fn push_command(&self, request: &PushRequest) -> Result<CommandSpec, ValidationError> {
        let remote = CheckedRemote::simple(request.target.remote())?;
        Ok(self.push_command_to(request, &request.target.remote_side_ref()?, remote))
    }

    /// The push command for one already-resolved destination, so the ref that
    /// goes on the wire and the ref every outcome check consults are one value
    /// rather than two derivations that could drift apart.
    fn push_command_to(
        &self,
        request: &PushRequest,
        destination: &RemoteSideRef,
        remote: CheckedRemote<'_>,
    ) -> CommandSpec {
        let mut arguments = vec![OsString::from("push"), OsString::from("--porcelain")];
        if request.target.sets_upstream() {
            arguments.push(OsString::from("--set-upstream"));
        }
        arguments.push(OsString::from(remote.0));
        // An explicit refspec, never a push default: the remote-side ref this
        // updates must be the one the user was shown. `--set-upstream` records
        // this refspec's own destination as `branch.<name>.merge`, so the
        // fully qualified `refs/heads/<branch>` here is also what makes the
        // tracking configuration land in the form Git expects to read back.
        // Force is never offered.
        arguments.push(push_refspec(&request.branch, destination).into());
        self.git_mutation(&request.worktree, arguments)
    }

    /// Pushes one branch, reconciling an uncertain outcome against the remote.
    pub fn push(
        &self,
        request: &PushRequest,
        cancellation: &CancellationToken,
    ) -> Result<PushOutcome, RepositoryError> {
        // Keep the actual mutation protected even if its UI task is dropped.
        let _protection = crate::worktree_cleanup::protect(&request.worktree)
            .map_err(|error| ValidationError::Io(error.to_string()))?;
        // Resolved exactly once: the refspec Git is given, the name Git is
        // asked to validate, the ref reconciliation looks up on the remote,
        // and the ref this reports as updated are all this one value.
        let destination = request.target.remote_side_ref()?;
        let remote =
            self.checked_remote(&request.worktree, request.target.remote(), cancellation)?;
        let command = self.push_command_to(request, &destination, remote);
        if request.target.sets_upstream() {
            // The remote-side name is user text on a first publish, so Git
            // validates it before anything leaves the machine.
            let check = self.check_ref_format_command(&request.worktree, destination.as_str());
            if !self.run(&check, cancellation)?.success {
                return Ok(PushOutcome::NotPushed {
                    failure: MutationFailure::Rejected {
                        reason: format!("{destination} is not a valid ref name"),
                    },
                });
            }
        }
        // Load-bearing beyond reporting the branch's object id: this is the
        // check that stops a branch label recovered lossily from Git's own
        // output — see the `branch.head` note in `parse_status` — from ever
        // reaching a `git push`. `ValidatedBranchName::parse` screens ASCII
        // and lets U+FFFD through, so refusing a name that names no ref is
        // what keeps a name this application cannot spell out of a refspec.
        let local_ref = request.branch.full_ref();
        let Some(local_oid) =
            self.resolve_optional_ref(&request.worktree, &local_ref, cancellation)?
        else {
            return Ok(PushOutcome::NotPushed {
                failure: MutationFailure::Rejected {
                    reason: format!("{local_ref} does not exist"),
                },
            });
        };
        let refspec = push_refspec(&request.branch, &destination);
        let pushed = |oid: Oid| PushOutcome::Pushed {
            remote: request.target.remote().to_owned(),
            remote_ref: destination.clone(),
            oid,
        };
        // Capture the endpoints before Git attempts the push. External Git
        // clients may change remote configuration while the command runs;
        // evidence from a newly configured destination cannot confirm this push.
        // Capture errors do not prevent Git from returning a definitive result.
        let destinations =
            self.push_destinations(&request.worktree, request.target.remote(), cancellation);
        let failure = match self.run(&command, cancellation) {
            Ok(output) if output.success => {
                // The refspec names the branch so Git can retain first-publish
                // --set-upstream behavior. Another Git client may advance it
                // after our preflight read: never report that earlier OID as
                // published unless the observed source remains the same.
                // This observes endpoints of the attempt; it does not prevent
                // an external change or detect an A -> B -> A transition.
                let observation = CancellationToken::new();
                let reason =
                    match self.resolve_optional_ref(&request.worktree, &local_ref, &observation) {
                        Ok(Some(after)) if after == local_oid => return Ok(pushed(local_oid)),
                        Ok(_) => "The source branch changed during the push",
                        Err(_) => "The source branch could not be verified after the push",
                    };
                return Ok(PushOutcome::OutcomeUnknown {
                    failure: MutationFailure::Reconciliation {
                        reason: reason.into(),
                    },
                });
            }
            Ok(output) => {
                let rejected =
                    push_refused_everywhere(&output.stdout, &refspec, destinations.as_deref());
                let failure = git_failure(&command, output);
                if rejected {
                    // Every destination refused this exact update, so no
                    // remote ref moved and there is nothing to reconcile.
                    return Ok(PushOutcome::NotPushed {
                        failure: failure.into(),
                    });
                }
                MutationFailure::from(failure)
            }
            Err(failure) if !failure.started => {
                return Ok(PushOutcome::NotPushed {
                    failure: failure.into(),
                });
            }
            Err(failure) => {
                if push_refused_everywhere(&failure.stdout, &refspec, destinations.as_deref()) {
                    return Ok(PushOutcome::NotPushed {
                        failure: failure.into(),
                    });
                }
                MutationFailure::from(failure)
            }
        };
        // The push may have completed at the remote before the local process
        // died, so the remote's own ref is consulted under a fresh token —
        // reconciliation has to run even when the original token is cancelled.
        let reconciliation = CancellationToken::new();
        let Some(destinations) = destinations else {
            return Ok(PushOutcome::OutcomeUnknown { failure });
        };
        if self.push_destinations_match(
            &request.worktree,
            request.target.remote(),
            &destinations,
            &destination,
            &local_oid,
            &reconciliation,
        ) {
            Ok(pushed(local_oid))
        } else {
            Ok(PushOutcome::OutcomeUnknown { failure })
        }
    }

    /// A slash-containing argument can also name a local repository path.
    /// Accept it only when this repository explicitly configures that remote.
    fn checked_remote<'a>(
        &self,
        worktree: &Path,
        remote: &'a str,
        cancellation: &CancellationToken,
    ) -> Result<CheckedRemote<'a>, RepositoryError> {
        if !remote.contains('/') {
            return Ok(CheckedRemote::simple(remote)?);
        }
        ValidatedRefName::parse(format!("refs/remotes/{remote}"))
            .map_err(|_| ValidationError::InvalidRemote(remote.to_owned()))?;
        if remote.starts_with('-') || remote.starts_with('/') || remote.contains(':') {
            return Err(ValidationError::InvalidRemote(remote.to_owned()).into());
        }
        if !self
            .remotes(worktree, cancellation)?
            .iter()
            .any(|configured| {
                configured.name == remote
                    && configured
                        .fetch_url
                        .as_ref()
                        .is_some_and(|url| !url.is_empty())
            })
        {
            return Err(ValidationError::InvalidRemote(remote.to_owned()).into());
        }
        Ok(CheckedRemote(remote))
    }

    /// A configured remote may fetch from one URL and push to several others.
    /// Every push destination must provide the exact ref as evidence. Lookup
    /// errors remain unknown; their resolved URLs and stderr may contain
    /// credentials, so they are neither logged nor attached to the outcome.
    fn push_destinations_match(
        &self,
        worktree: &Path,
        remote: &str,
        captured_destinations: &[OsString],
        remote_ref: &RemoteSideRef,
        expected: &Oid,
        cancellation: &CancellationToken,
    ) -> bool {
        if self
            .push_destinations(worktree, remote, cancellation)
            .as_deref()
            != Some(captured_destinations)
        {
            return false;
        }
        let inherited_count = std::env::var_os("GIT_CONFIG_COUNT");
        captured_destinations.iter().all(|destination| {
            let Some(command) = self.push_endpoint_command(
                worktree,
                destination,
                remote_ref,
                inherited_count.as_deref(),
            ) else {
                return false;
            };
            let Ok(output) = self.executor.execute(&command, cancellation) else {
                return false;
            };
            output.success
                && matches!(parse_remote_ref_oid(&output.stdout, remote_ref),
                    Ok(Some(oid)) if oid == *expected)
        })
    }

    fn push_endpoint_command(
        &self,
        worktree: &Path,
        endpoint: &OsStr,
        remote_ref: &RemoteSideRef,
        inherited_count: Option<&OsStr>,
    ) -> Option<CommandSpec> {
        let count = match inherited_count {
            None => 0,
            Some(value) => value.to_str()?.parse::<u32>().ok()?,
        };
        // Git's environment config count is bounded by a signed int. Leave
        // existing entries inherited and append one without overflowing it.
        if count >= i32::MAX as u32 {
            return None;
        }
        let marker = format!("cagents-reconciliation-{}:", uuid::Uuid::new_v4().simple());
        let mut key = OsString::from("url.");
        key.push(endpoint);
        key.push(".insteadOf");
        // Passing an already resolved URL to ls-remote would apply insteadOf
        // a second time. A fresh full-marker alias maps directly to this URL
        // once, while retaining all inherited auth and transport configuration.
        // Environment framing also preserves '=' and non-UTF8 endpoint bytes,
        // and keeps credential-bearing URLs out of process arguments.
        Some(
            self.git_read(
                worktree,
                [
                    "ls-remote",
                    "--refs",
                    "--exit-code",
                    "--",
                    &marker,
                    remote_ref.as_str(),
                ],
            )
            .env("GIT_CONFIG_COUNT", (count + 1).to_string())
            .env(format!("GIT_CONFIG_KEY_{count}"), key)
            .env(format!("GIT_CONFIG_VALUE_{count}"), marker),
        )
    }

    fn push_destinations(
        &self,
        worktree: &Path,
        remote: &str,
        cancellation: &CancellationToken,
    ) -> Option<Vec<OsString>> {
        use std::os::unix::ffi::OsStringExt;
        let values = |variable: &str| {
            self.executor
                .execute(
                    &self.git_read(
                        worktree,
                        [
                            "config",
                            "--null",
                            "--get-all",
                            &format!("remote.{remote}.{variable}"),
                        ],
                    ),
                    cancellation,
                )
                .ok()
        };
        let mut configured = values("pushurl")?;
        if !configured.success && configured.exit_code == Some(1) {
            configured = values("url")?;
        }
        if !configured.success || !configured.stdout.ends_with(&[0]) {
            return None;
        }
        let raw = &configured.stdout[..configured.stdout.len() - 1];
        let configured_count = raw.split(|byte| *byte == 0).count();
        if raw
            .split(|byte| *byte == 0)
            .any(|value| value.is_empty() || value.contains(&b'\n'))
        {
            return None;
        }
        // Git can drop unmatched fetch URLs when pushInsteadOf produces a
        // separate push list. Certify that no rewrite replacement base contains
        // a newline, so get-url's line framing stays unambiguous even when its
        // destination count is smaller than the configured fetch URL count.
        let keys = self
            .executor
            .execute(
                &self.git_read(worktree, ["config", "--name-only", "--null", "--list"]),
                cancellation,
            )
            .ok()?;
        if !keys.success || (!keys.stdout.is_empty() && !keys.stdout.ends_with(&[0])) {
            return None;
        }
        for key in keys.stdout.split(|byte| *byte == 0) {
            if !key
                .get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"url."))
            {
                continue;
            }
            let variable = key.rsplit(|byte| *byte == b'.').next().unwrap_or_default();
            if (variable.eq_ignore_ascii_case(b"insteadOf")
                || variable.eq_ignore_ascii_case(b"pushInsteadOf"))
                && key.contains(&b'\n')
            {
                return None;
            }
        }
        // Delegate longest-prefix URL rewrites to Git; their raw keys, values,
        // resolved destinations, and lookup stderr remain private evidence.
        let output = self
            .executor
            .execute(
                &self.git_read(
                    worktree,
                    ["remote", "get-url", "--push", "--all", "--", remote],
                ),
                cancellation,
            )
            .ok()?;
        if !output.success || !output.stdout.ends_with(b"\n") {
            return None;
        }
        let resolved = &output.stdout[..output.stdout.len() - 1];
        let destinations: Vec<_> = resolved.split(|byte| *byte == b'\n').collect();
        if destinations.len() > configured_count
            || destinations
                .iter()
                .any(|value| value.is_empty() || value.contains(&0))
        {
            return None;
        }
        Some(
            destinations
                .into_iter()
                .map(|value| OsString::from_vec(value.to_vec()))
                .collect(),
        )
    }

    /// The object id a remote currently has for one ref, or `None` when the
    /// remote does not have it.
    ///
    /// The ref is named the way the remote names it. Since ls-remote arguments
    /// also match ref-name tails, only the exact advertised name is accepted;
    /// a local `refs/remotes/origin/main` is not the remote's branch name.
    pub fn remote_ref_oid(
        &self,
        worktree: &Path,
        remote: &str,
        remote_ref: &RemoteSideRef,
        cancellation: &CancellationToken,
    ) -> Result<Option<Oid>, RepositoryError> {
        let _remote = self.checked_remote(worktree, remote, cancellation)?;
        let command = self
            .git_read(
                worktree,
                [
                    OsString::from("ls-remote"),
                    OsString::from("--refs"),
                    OsString::from("--exit-code"),
                    OsString::from("--"),
                    OsString::from(remote),
                    OsString::from(remote_ref.as_str()),
                ],
            )
            .timeout(Duration::from_secs(3));
        let output = self.run(&command, cancellation)?;
        if !output.success {
            // 2 is `--exit-code`'s "no matching ref"; anything else is a
            // genuine lookup failure and must not be read as absence.
            return if output.exit_code == Some(2) {
                Ok(None)
            } else {
                Err(git_failure(&command, output).into())
            };
        }
        parse_remote_ref_oid(&output.stdout, remote_ref)
    }

    /// Runs one mutation command and classifies the outcome.
    ///
    /// A command that never started cannot have touched the repository, so it
    /// is definitively `NotApplied`. What a *non-zero exit* means depends on
    /// the command, which is what `scope` carries; a command that died after
    /// launch is `OutcomeUnknown` either way, because a killed `restore` can
    /// have written some of the files it had already validated.
    #[doc(hidden)]
    pub fn run_mutation(
        &self,
        command: &CommandSpec,
        paths: Vec<RepoPath>,
        scope: MutationScope,
        cancellation: &CancellationToken,
    ) -> MutationOutcome {
        match self.run(command, cancellation) {
            Ok(output) if output.success => MutationOutcome::Applied { paths },
            Ok(output) => {
                let exit_code = output.exit_code;
                scope.classify(exit_code, git_failure(command, output).into())
            }
            Err(failure) if !failure.started => MutationOutcome::NotApplied {
                failure: failure.into(),
            },
            Err(failure) => MutationOutcome::OutcomeUnknown {
                failure: failure.into(),
            },
        }
    }

    /// Resolve branch/ticket intent using local refs and advertised remote refs.
    /// Fetching is deferred until the durable journal owns the mutation.
    pub fn resolve_worktree_request(
        &self,
        input: &WorktreeInput,
        cancellation: &CancellationToken,
    ) -> Result<CreateWorktreeRequest, RepositoryError> {
        let discovered = self.discover(&input.repository, cancellation)?;
        let repository = discovered.worktree_root.unwrap_or(discovered.common_dir);
        let output = self.run_checked(&self.refs_command(&repository), cancellation)?;
        let refs = parse_refs(&output.stdout)?;
        let remotes = self.remotes(&repository, cancellation)?;
        let mut name = worktree_branch_input(&input.input)?;
        let explicit = remotes
            .iter()
            .filter_map(|remote| {
                name.strip_prefix(&format!("{}/", remote.name))
                    .map(|branch| (remote.name.clone(), branch.to_owned()))
            })
            .max_by_key(|(remote, _)| remote.len());
        if let Some((_, branch)) = &explicit {
            name = branch.clone();
        }
        let branch = ValidatedBranchName::parse(name)?;
        let local = refs
            .local
            .iter()
            .find(|local| local.name.as_str() == branch.full_ref());
        let mut resolution_warnings = Vec::new();
        let selected_remote = if let Some((remote, name)) = explicit {
            Some((remote, name))
        } else if local.is_some() {
            None
        } else {
            // Cached remote-tracking refs identify an existing remote branch
            // without the network. Only a name no cache knows asks each remote,
            // each lookup bounded by `remote_ref_oid`'s timeout, so a colleague's
            // unfetched branch is still tracked rather than shadowed by a new
            // unrelated one. An unreachable remote does not block creating a
            // new local branch; the user is told it could not be checked.
            let mut candidates: Vec<_> = refs
                .remote
                .iter()
                .filter_map(|reference| configured_remote_branch(reference, &remotes))
                .filter(|(_, name)| *name == branch.as_str())
                .map(|(remote, name)| (remote.to_owned(), name.to_owned()))
                .collect();
            if candidates.is_empty() {
                let remote_side = RemoteSideRef::parse(branch.full_ref())?;
                for remote in &remotes {
                    match self.remote_ref_oid(&repository, &remote.name, &remote_side, cancellation)
                    {
                        Ok(Some(_)) => {
                            candidates.push((remote.name.clone(), branch.as_str().to_owned()));
                        }
                        Ok(None) => {}
                        Err(error) if cancellation.is_cancelled() => return Err(error),
                        Err(error) => {
                            let mut warning = repository_warning(&self.git, error);
                            warning.message = format!(
                                "Could not check {} for an existing {}; created a new local branch",
                                remote.name,
                                branch.as_str()
                            );
                            resolution_warnings.push(warning);
                        }
                    }
                }
                // Another remote answered with the branch, so it is tracked
                // rather than created anew; an unreachable one changed nothing.
                if !candidates.is_empty() {
                    resolution_warnings.clear();
                }
            }
            if candidates.len() > 1 {
                return Err(ValidationError::InvalidBranch(format!(
                    "{} exists on multiple remotes; enter one of: {}",
                    branch.as_str(),
                    candidates
                        .iter()
                        .map(|(remote, branch)| format!("{remote}/{branch}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
                .into());
            }
            candidates.pop()
        };
        let existing = local.is_some() || selected_remote.is_some();
        if existing && !input.base.trim().is_empty() {
            return Err(ValidationError::InvalidBase(
                "An existing branch keeps its history; clear the base override or choose a new branch".into()
            ).into());
        }
        let listed = self.list_worktrees(&repository, cancellation)?;
        let (base, track) = if let Some((remote, name)) = selected_remote {
            (
                BaseRevision::remote_ref(format!("refs/remotes/{remote}/{name}"))?,
                true,
            )
        } else if local.is_some() {
            (BaseRevision::LocalBranch(branch.clone()), false)
        } else if !input.base.trim().is_empty() {
            (
                self.resolve_worktree_base(
                    &repository,
                    input.base.trim(),
                    &refs,
                    &remotes,
                    cancellation,
                )?,
                false,
            )
        } else {
            (
                self.default_worktree_base(&repository, &refs, &remotes, cancellation)?,
                false,
            )
        };
        let configured = input.managed_directory.trim();
        let configured = Path::new(if configured.is_empty() {
            crate::settings::DEFAULT_MANAGED_WORKTREE_DIRECTORY
        } else {
            configured
        });
        let managed = if configured.is_absolute() {
            configured.to_path_buf()
        } else {
            repository.join(configured)
        };
        let (managed_root, destination) = if input.destination.trim().is_empty() {
            let managed = canonical_managed_directory(&managed)
                .map_err(|error| ValidationError::Io(error.to_string()))?;
            let destination = managed.join(branch_destination_component(branch.as_str()));
            (managed, destination)
        } else {
            let path = Path::new(input.destination.trim());
            let path = if path.is_absolute() {
                path.to_path_buf()
            } else {
                repository.join(path)
            };
            let parent = path
                .parent()
                .ok_or(ValidationError::DestinationOutsideRoot)?;
            let root = canonical_future_path(parent)
                .map_err(|error| ValidationError::Io(error.to_string()))?;
            let leaf = path
                .file_name()
                .ok_or(ValidationError::DestinationOutsideRoot)?;
            (root.clone(), root.join(leaf))
        };
        if inspect_destination(&destination) != DestinationResidualState::Absent {
            return Err(ValidationError::DestinationOccupied.into());
        }
        // A worktree deleted without Git stays registered at its missing
        // folder, still holding its branch. Recreating it in that same folder
        // takes the registration over; any other checkout of the branch, or a
        // registration elsewhere, still refuses.
        let replaces_missing = listed
            .iter()
            .any(|worktree| missing_registration(worktree, &destination));
        if let Some(worktree) = listed.iter().find(|worktree| {
            worktree.branch.as_deref() == Some(branch.full_ref().as_str())
                && !missing_registration(worktree, &destination)
        }) {
            return Err(ValidationError::InvalidBranch(format!(
                "{} is already checked out at {}; use that worktree or switch its branch first",
                branch.as_str(),
                worktree.path.display()
            ))
            .into());
        }
        Ok(CreateWorktreeRequest {
            replaces_missing,
            setup_intent: None,
            // Preserve the project identity used to restore operation rows.
            // Only relative destination resolution uses its worktree root.
            repository: input.repository.clone(),
            managed_ignore_root: Some(if input.destination.trim().is_empty() {
                managed_root.clone()
            } else {
                destination.clone()
            }),
            managed_root,
            destination,
            branch,
            base,
            track,
            operation_id: input.operation_id,
            resolution_warnings,
        })
    }

    fn resolve_worktree_base(
        &self,
        repository: &Path,
        name: &str,
        refs: &RefListing,
        remotes: &[RemoteRecord],
        cancellation: &CancellationToken,
    ) -> Result<BaseRevision, RepositoryError> {
        if is_hex_oid(name) {
            return Ok(BaseRevision::object_id(name)?);
        }
        if name.starts_with("refs/tags/") {
            ValidatedRefName::parse(name.to_owned())?;
            return match self.resolve_optional_ref(repository, name, cancellation)? {
                Some(oid) => Ok(BaseRevision::object_id(oid.to_string())?),
                None => Err(ValidationError::InvalidBase(format!(
                    "Tag {name} does not exist; choose another base"
                ))
                .into()),
            };
        }
        let local_name = name.strip_prefix("refs/heads/").unwrap_or(name);
        let explicit_remote = name.strip_prefix("refs/remotes/");
        if explicit_remote.is_none()
            && refs
                .local
                .iter()
                .any(|local| local.name.as_str() == format!("refs/heads/{local_name}"))
        {
            return Ok(BaseRevision::LocalBranch(ValidatedBranchName::parse(
                local_name,
            )?));
        }
        if name.starts_with("refs/heads/") {
            return Err(ValidationError::InvalidBase(format!(
                "Local branch {local_name} does not exist; choose another base"
            ))
            .into());
        }
        let tag = format!("refs/tags/{name}");
        if explicit_remote.is_none()
            && ValidatedRefName::parse(tag.clone()).is_ok()
            && let Some(oid) = self.resolve_optional_ref(repository, &tag, cancellation)?
        {
            return Ok(BaseRevision::object_id(oid.to_string())?);
        }
        let remote_name = explicit_remote.unwrap_or(name);
        if let Some((remote, branch)) = remotes
            .iter()
            .filter_map(|remote| {
                remote_name
                    .strip_prefix(&format!("{}/", remote.name))
                    .map(|branch| (&remote.name, branch))
            })
            .max_by_key(|(remote, _)| remote.len())
        {
            ValidatedBranchName::parse(branch)?;
            return Ok(BaseRevision::remote_ref(format!(
                "refs/remotes/{remote}/{branch}"
            ))?);
        }
        if explicit_remote.is_some() {
            return Err(ValidationError::InvalidBase(format!(
                "Remote ref {name} has no configured remote; choose another base"
            ))
            .into());
        }
        let branch = ValidatedBranchName::parse(name)?;
        let mut candidates: Vec<_> = refs
            .remote
            .iter()
            .filter(|reference| {
                configured_remote_branch(reference, remotes)
                    .is_some_and(|(_, name)| name == branch.as_str())
            })
            .map(|reference| reference.name.as_str().to_owned())
            .collect();
        if candidates.len() == 1 {
            return Ok(BaseRevision::remote_ref(candidates.remove(0))?);
        }
        Err(ValidationError::InvalidBase(format!(
            "Cannot uniquely resolve {name}; use a local branch, remote/branch, or full commit ID"
        ))
        .into())
    }

    fn default_worktree_base(
        &self,
        repository: &Path,
        refs: &RefListing,
        remotes: &[RemoteRecord],
        cancellation: &CancellationToken,
    ) -> Result<BaseRevision, RepositoryError> {
        let remote = remotes
            .iter()
            .find(|remote| remote.name == "origin")
            .or_else(|| (remotes.len() == 1).then(|| &remotes[0]));
        if let Some(remote) = remote {
            if let Some(head) = refs
                .remote_heads
                .iter()
                .find(|head| head.remote == remote.name)
                && refs
                    .remote
                    .iter()
                    .any(|reference| reference.name == head.target)
            {
                return Ok(BaseRevision::remote_ref(head.target.as_str())?);
            }
            for branch in ["main", "master"] {
                if let Some(reference) = refs.remote.iter().find(|reference| {
                    reference.name.as_str() == format!("refs/remotes/{}/{branch}", remote.name)
                }) {
                    return Ok(BaseRevision::remote_ref(reference.name.as_str())?);
                }
            }
        }
        // The checked-out branch is a proven ref. A repository whose default
        // is not `main` must not be silently based on a local branch of that
        // name, and a missing symbolic remote HEAD is not a reason to guess.
        if let Some(current) = refs.local.iter().find(|record| record.head) {
            return Ok(BaseRevision::LocalBranch(ValidatedBranchName::parse(
                current.name.short_name(),
            )?));
        }
        if let Some(head) = self.resolve_head(repository, cancellation)? {
            return Ok(BaseRevision::object_id(head.to_string())?);
        }
        Err(ValidationError::InvalidBase(
            "No default branch or commit exists; create an initial commit or specify a base".into(),
        )
        .into())
    }

    pub fn plan_worktree_creation(
        &self,
        request: &CreateWorktreeRequest,
    ) -> Result<WorktreeCreationPlan, ValidationError> {
        ValidatedBranchName::parse(request.branch.as_str())?;
        request.base.validate()?;
        if request.track && matches!(&request.base, BaseRevision::ObjectId(_)) {
            return Err(ValidationError::TrackingRequiresBranch);
        }
        validate_destination(&request.managed_root, &request.destination)?;
        let branch = request.branch.as_str();
        let base = format!("{}^{{commit}}", request.base.revision_argument());
        Ok(WorktreeCreationPlan {
            // A read: `check-ref-format` inspects a name and touches no
            // repository state at all.
            validate_branch: self.git_read(
                &request.repository,
                [
                    OsString::from("check-ref-format"),
                    OsString::from("--branch"),
                    branch.into(),
                ],
            ),
            resolve_base: self.git_read(
                &request.repository,
                [
                    OsString::from("rev-parse"),
                    OsString::from("--verify"),
                    OsString::from("--end-of-options"),
                    base.into(),
                ],
            ),
            check_branch_absent: self
                .git_read(
                    &request.repository,
                    [
                        OsString::from("show-ref"),
                        OsString::from("--verify"),
                        OsString::from("--quiet"),
                        request.branch.full_ref().into(),
                    ],
                )
                .env("GIT_NO_LAZY_FETCH", "1"),
        })
    }

    pub fn create_worktree_command(
        &self,
        request: &CreateWorktreeRequest,
        base_oid: &str,
    ) -> Result<CommandSpec, ValidationError> {
        ValidatedBranchName::parse(request.branch.as_str())?;
        request.base.validate()?;
        validate_destination(&request.managed_root, &request.destination)?;
        if !is_hex_oid(base_oid) {
            return Err(ValidationError::InvalidBase(base_oid.into()));
        }
        Ok(self.git_mutation(
            &request.repository,
            [
                OsString::from("worktree"),
                OsString::from("add"),
                OsString::from("--lock"),
                OsString::from("--reason"),
                format!("cagents:{}", request.operation_id).into(),
            ]
            .into_iter()
            // As for an existing branch: only a missing folder's registration.
            .chain(request.replaces_missing.then(|| OsString::from("--force")))
            .chain([
                OsString::from("--no-track"),
                OsString::from("-b"),
                request.branch.as_str().into(),
                request.destination.as_os_str().to_owned(),
                base_oid.into(),
            ]),
        ))
    }

    pub fn set_upstream_command(
        &self,
        request: &CreateWorktreeRequest,
    ) -> Result<CommandSpec, ValidationError> {
        request.base.validate()?;
        let upstream = match &request.base {
            BaseRevision::LocalBranch(branch) => branch.full_ref(),
            BaseRevision::RemoteRef(reference) => reference.clone(),
            BaseRevision::ObjectId(_) => return Err(ValidationError::TrackingRequiresBranch),
        };
        Ok(self.git_mutation(
            &request.repository,
            [
                OsString::from("branch"),
                format!("--set-upstream-to={upstream}").into(),
                request.branch.as_str().into(),
            ],
        ))
    }

    fn reconcile_worktree(
        &self,
        request: &CreateWorktreeRequest,
        cancellation: &CancellationToken,
    ) -> Result<WorktreeResidualState, RepositoryError> {
        let worktrees = self.list_worktrees(&request.repository, cancellation)?;
        let command = self
            .git_read(
                &request.repository,
                [
                    OsString::from("show-ref"),
                    OsString::from("--verify"),
                    OsString::from("--quiet"),
                    request.branch.full_ref().into(),
                ],
            )
            .env("GIT_NO_LAZY_FETCH", "1");
        let branch_output = self.run(&command, cancellation)?;
        let branch_exists = match branch_output.exit_code {
            _ if branch_output.success => true,
            Some(1) => false,
            _ => return Err(git_failure(&command, branch_output).into()),
        };
        Ok(WorktreeResidualState {
            branch_exists,
            registered_worktree: worktrees
                .into_iter()
                .find(|worktree| worktree.path == request.destination),
            destination: inspect_destination(&request.destination),
        })
    }

    /// The executor configured for this repository's Git commands.
    #[doc(hidden)]
    pub fn executor(&self) -> &E {
        &self.executor
    }

    /// A GitHub CLI service whose commands run under this service's
    /// executor, and so under its limits.
    pub fn github(&self, gh: impl Into<PathBuf>) -> crate::github::GitHubService<E> {
        crate::github::GitHubService::new(gh, Arc::clone(&self.executor))
    }

    /// Runs one Git command, recording a failure to *launch* it. The exit code
    /// is left to the caller, because several Git commands answer a question
    /// with a non-zero exit rather than by failing.
    #[doc(hidden)]
    pub fn run(
        &self,
        command: &CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        self.executor
            .execute(command, cancellation)
            .inspect_err(|failure| log_git_failure(command, failure))
    }

    #[doc(hidden)]
    pub fn run_checked(
        &self,
        command: &CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        let output = self.run(command, cancellation)?;
        if output.success {
            Ok(output)
        } else {
            Err(git_failure(command, output))
        }
    }

    #[doc(hidden)]
    pub fn git_read<I, S>(&self, repository: &Path, arguments: I) -> CommandSpec
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        read_options(self.git_base(repository, false)).args(arguments)
    }

    /// A read that receives a [`RepoPath`].
    #[doc(hidden)]
    pub fn git_literal_read<I, S>(&self, repository: &Path, arguments: I) -> CommandSpec
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        read_options(self.git_base(repository, true)).args(arguments)
    }

    #[doc(hidden)]
    pub fn git_mutation<I, S>(&self, repository: &Path, arguments: I) -> CommandSpec
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.git_base(repository, false).args(arguments)
    }

    /// A mutation that receives a [`RepoPath`].
    #[doc(hidden)]
    pub fn git_literal_mutation<I, S>(&self, repository: &Path, arguments: I) -> CommandSpec
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.git_base(repository, true).args(arguments)
    }

    /// `--literal-pathspecs` is placed before `-C` because Git only accepts
    /// its global options ahead of the subcommand's. It is required, not
    /// belt-and-braces: `--` stops option parsing but not pathspec magic, so
    /// without it a file literally named `:(top)x` or `:x` would be read as a
    /// magic pathspec and could select a different set of files than the one
    /// the user picked.
    ///
    /// `core.fsmonitor=false` is set here, for *every* invocation, because it
    /// is a trust boundary rather than a latency measure. Configured to
    /// anything other than a boolean, `core.fsmonitor` names a program Git
    /// executes whenever it refreshes the index — and `add`, `restore`,
    /// `rm --cached` and `commit` all refresh the index. A repository that
    /// arrived as an archive carries its own `.git/config`, so without this a
    /// single click on Stage would run code the repository chose.
    pub fn git_base(&self, repository: &Path, literal_pathspecs: bool) -> CommandSpec {
        self.git_options(Some(repository), literal_pathspecs)
    }

    fn git_options(&self, repository: Option<&Path>, literal_pathspecs: bool) -> CommandSpec {
        let mut command = CommandSpec::new(&self.git);
        if literal_pathspecs {
            command = command.arg("--literal-pathspecs");
        }
        if let Some(repository) = repository {
            command = command.args([OsStr::new("-C"), repository.as_os_str()]);
        }
        command = command
            .args(["-c", "core.fsmonitor=false"])
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_PAGER", "cat");
        for variable in crate::project_location::GIT_REPOSITORY_ENVIRONMENT {
            command = command.env_remove(variable);
        }
        command
    }
}

/// The ten NUL-separated fields [`parse_history`] expects, in order.
const HISTORY_FORMAT: &str = "%H%x00%P%x00%an%x00%ae%x00%ad%x00%cn%x00%ce%x00%cd%x00%s%x00%b";

/// Room for one `cat-file --batch` header above the content limit, so an
/// oversize object still reports its true size before being rejected.
const BATCH_HEADER_SLACK: usize = 4096;

/// Bytes of a failed Git command's standard error carried into the log. Room
/// for Git's own `fatal:` line and the hint under it, far short of the
/// megabytes a failing command is allowed to print.
const LOG_STDERR_EXCERPT: usize = 512;

/// The failure for a Git command that ran and exited non-zero.
///
/// Every caller that reads a non-zero exit as a real failure goes through here
/// so that the argv behind it is recorded exactly once. Without that record,
/// `git: process exited with status 128` on a banner is unattributable:
/// identifying which command of a repository load returned it needed a shim on
/// `PATH`.
#[doc(hidden)]
pub fn git_failure(command: &CommandSpec, output: ProcessOutput) -> ProcessFailure {
    let failure = output
        .require_success(&command.program)
        .expect_err("a command that did not succeed is a failure");
    log_git_failure(command, &failure);
    failure
}

/// Records one failed Git invocation.
///
/// A cancellation is not a failure: superseding an in-flight request is how
/// this application refreshes, and logging every superseded read would bury
/// the failures that matter.
#[doc(hidden)]
pub fn log_git_failure(command: &CommandSpec, failure: &ProcessFailure) {
    if failure.kind == ProcessFailureKind::Cancelled {
        return;
    }
    let argv = argv_summary(command);
    let excerpt =
        String::from_utf8_lossy(&failure.stderr[..failure.stderr.len().min(LOG_STDERR_EXCERPT)]);
    tracing::warn!(
        argv = %argv,
        kind = ?failure.kind,
        status = ?failure.exit_code,
        signal = ?failure.signal,
        stderr = %excerpt.trim_end(),
        "git command failed"
    );
}

/// One log line's worth of argv, rendered lossily because a path need not be
/// UTF-8. Only a failure pays for the allocation.
fn argv_summary(command: &CommandSpec) -> String {
    let mut summary = command.program.display().to_string();
    for argument in &command.arguments {
        summary.push(' ');
        summary.push_str(&argument.to_string_lossy());
    }
    summary
}

/// The options only a read may carry. A mutation is entitled to the index lock
/// and to refreshing the index, so it must never be given any of these.
///
/// `--no-optional-locks` is Git's own answer for a tool that polls status. It
/// stops a read from taking `.git/index.lock`, so a background refresh can
/// never block a user action — and, the reason it is spelled out on the
/// command line rather than left to the environment variable alone, it stops
/// `git status` from rewriting `.git/index` when it finds the stat cache
/// stale. The environment variable stays beside it so that any Git this one
/// re-executes inherits the same rule.
///
/// `diff.autoRefreshIndex=false` closes the hole the option leaves open.
/// `git diff` against the working tree finishes by refreshing the index under
/// the index lock, and it does that whatever the optional-lock setting says.
/// Because the card re-reads state on a periodic freshness poll, that write is
/// seen as a change, which schedules another state read, which runs another
/// `git diff`: a refresh loop that spins Git processes for as long as the
/// window is open.
/// The comparison itself is unaffected, because a diff reads content rather
/// than trusting the stat cache.
#[doc(hidden)]
pub fn read_options(command: CommandSpec) -> CommandSpec {
    command
        .args(["--no-optional-locks", "-c", "diff.autoRefreshIndex=false"])
        .env("GIT_OPTIONAL_LOCKS", "0")
}

/// Git read commands lack stdin pathspec support. Keep each argv far below
/// ARG_MAX including argument-pointer overhead; preserve order between batches.
#[doc(hidden)]
pub fn bounded_pathspec_batches(paths: &[RepoPath]) -> impl Iterator<Item = &[RepoPath]> {
    use std::os::unix::ffi::OsStrExt;
    const BUDGET: usize = 32 * 1024;
    let mut remaining = paths;
    std::iter::from_fn(move || {
        if remaining.is_empty() {
            return None;
        }
        let mut bytes = 0usize;
        let count = remaining
            .iter()
            .take_while(|path| {
                let next = path.as_os_str().as_bytes().len() + 1 + std::mem::size_of::<usize>();
                if bytes != 0 && bytes.saturating_add(next) > BUDGET {
                    return false;
                }
                bytes = bytes.saturating_add(next);
                true
            })
            .count();
        let (batch, rest) = remaining.split_at(count);
        remaining = rest;
        Some(batch)
    })
}

/// NUL-delimited literal paths preserve arbitrary Unix names without argv limits.
#[doc(hidden)]
pub fn pathspec_input(paths: &[RepoPath]) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    let mut input = Vec::new();
    for path in paths {
        input.extend_from_slice(path.as_os_str().as_bytes());
        input.push(0);
    }
    input
}

#[cfg(test)]
/// Subcommand arguments followed by `--` and the selected paths.
fn pathspec_arguments<'a>(
    leading: impl IntoIterator<Item = &'a str>,
    paths: &[RepoPath],
) -> Vec<OsString> {
    let mut arguments: Vec<OsString> = leading.into_iter().map(OsString::from).collect();
    arguments.push(OsString::from("--"));
    arguments.extend(paths.iter().map(|path| path.as_os_str().to_owned()));
    arguments
}

/// A cooperative lock for the linked checkout's HEAD.
pub struct WorktreeHeadLock(GitFileLock);

impl WorktreeHeadLock {
    pub fn check(&self) -> Result<(), String> {
        self.0.check()
    }

    /// Successful removal already took the containing directory.
    pub fn retired_with_directory(&mut self) {
        self.0.retired_with_directory();
    }
}

/// A cooperative Git file guard. Git writers respect lock files; clients
/// that deliberately replace another writer's lock violate that protocol.
/// ls-remote arguments are suffix patterns, even when fully qualified. Only
/// the exact advertised name proves presence; a matching tail in another ref
/// must not select a branch or establish that a push reached its destination.
fn parse_remote_ref_oid(
    bytes: &[u8],
    requested: &RemoteSideRef,
) -> Result<Option<Oid>, RepositoryError> {
    let invalid = |reason: &str| RepositoryError::InvalidOutput {
        field: "ls_remote_oid",
        reason: reason.to_owned(),
    };
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    if bytes.is_empty() {
        return Ok(None);
    }
    let mut matched = None;
    for line in bytes.split(|byte| *byte == b'\n') {
        let mut fields = line.split(|byte| *byte == b'\t');
        let object = fields.next().unwrap_or_default();
        let name = fields
            .next()
            .ok_or_else(|| invalid("missing advertised ref name"))?;
        if name.is_empty() || fields.next().is_some() {
            return Err(invalid("malformed advertised ref record"));
        }
        let object = std::str::from_utf8(object).map_err(|_| invalid("object id is not UTF-8"))?;
        let oid = Oid::parse_object(object).map_err(|_| invalid("invalid advertised object id"))?;
        if name == requested.as_str().as_bytes() {
            if matched.is_some() {
                return Err(invalid("duplicate exact advertised ref"));
            }
            matched = Some(oid);
        }
    }
    Ok(matched)
}

/// `<local ref>:<remote-side ref>`, both fully qualified.
///
/// The destination is a [`RemoteSideRef`] rather than a string so that this
/// cannot be handed the remote-tracking ref for the same branch, which Git
/// would push to happily and to no effect.
fn push_refspec(branch: &ValidatedBranchName, destination: &RemoteSideRef) -> String {
    format!("{}:{destination}", branch.full_ref())
}

/// A remote argument whose path-like spelling has been checked against the
/// repository configuration, or which meets the existing simple-name rules.
struct CheckedRemote<'a>(&'a str);

impl<'a> CheckedRemote<'a> {
    fn simple(remote: &'a str) -> Result<Self, ValidationError> {
        validate_remote_name(remote)?;
        Ok(Self(remote))
    }
}

/// Remote names reach both a configuration key and a command line, so a name
/// that could be read as an option, a path, or a refspec is rejected here
/// rather than handed to Git.
fn validate_remote_name(name: &str) -> Result<(), ValidationError> {
    let invalid = name.is_empty()
        || name.starts_with('-')
        || name.starts_with('.')
        || name.contains('/')
        || name.contains(':')
        || name.contains("..")
        || name.bytes().any(|byte| {
            byte.is_ascii_control()
                || byte == b' '
                || matches!(byte, b'~' | b'^' | b'?' | b'*' | b'[' | b'\\')
        });
    if invalid {
        Err(ValidationError::InvalidRemote(name.to_owned()))
    } else {
        Ok(())
    }
}

/// Deletes one untracked entry, resolving it only beneath the worktree root.
///
/// The hazard a discard has to close is the *second* path resolution: checking
/// the ancestors by name and then unlinking by name lets a concurrent writer
/// swap a checked directory for a symlink in between, after which the unlink
/// lands on a same-named file outside the worktree. So the parent directory is
/// opened beneath `root` following no symlink in any component, and both the
/// classification and the unlink go through *that* descriptor — the name is
/// never resolved from the worktree a second time, and neither step can reach
/// outside the directory the other one verified.
///
/// A directory is never removed, and by construction rather than by inspection:
/// [`fs_safety::unlink_within`] unlinks without `AT_REMOVEDIR`, which the
/// kernel refuses for a directory.
/// The object size from a `cat-file --batch` header, even when the content that
/// followed it was truncated.
fn batch_header_size(output: &[u8]) -> Option<u64> {
    let line = output.split(|byte| *byte == b'\n').next()?;
    std::str::from_utf8(line)
        .ok()?
        .rsplit(' ')
        .next()?
        .parse()
        .ok()
}

/// Attaches the raw process output to a parse failure, so a report always
/// carries the bytes that could not be understood.
#[doc(hidden)]
pub fn invalid_output<T>(
    result: Result<T, GitParseError>,
    process: ProcessOutput,
) -> Result<T, RepositoryError> {
    result.map_err(|error| RepositoryError::InvalidGitOutput {
        error,
        process: Box::new(process),
    })
}

fn validate_destination(root: &Path, destination: &Path) -> Result<(), ValidationError> {
    let root = fs::canonicalize(root).map_err(|error| ValidationError::Io(error.to_string()))?;
    if !root.is_dir() {
        return Err(ValidationError::InvalidDestinationRoot);
    }
    if !destination.is_absolute() {
        return Err(ValidationError::DestinationOutsideRoot);
    }
    match fs::symlink_metadata(destination) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(ValidationError::DestinationSymlink);
            }
            return Err(ValidationError::DestinationOccupied);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(ValidationError::Io(error.to_string())),
    }
    let parent = destination
        .parent()
        .ok_or(ValidationError::DestinationOutsideRoot)?;
    // A slash-separated branch nests its worktree under directories that
    // `git worktree add` creates on the way; they need not exist yet.
    let parent =
        canonical_future_path(parent).map_err(|_| ValidationError::DestinationOutsideRoot)?;
    if parent != root && !parent.starts_with(&root) {
        return Err(ValidationError::DestinationOutsideRoot);
    }
    if destination.file_name().is_none() {
        return Err(ValidationError::DestinationOutsideRoot);
    }
    Ok(())
}

fn inspect_destination(destination: &Path) -> DestinationResidualState {
    match fs::symlink_metadata(destination) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => DestinationResidualState::Absent,
        Err(_) => DestinationResidualState::Unknown,
        Ok(metadata) if metadata.file_type().is_symlink() => DestinationResidualState::Symlink,
        Ok(metadata) if metadata.is_file() => DestinationResidualState::File,
        Ok(metadata) if metadata.is_dir() => match fs::read_dir(destination) {
            Ok(mut entries) => {
                if entries.next().is_none() {
                    DestinationResidualState::EmptyDirectory
                } else {
                    DestinationResidualState::NonEmptyDirectory
                }
            }
            Err(_) => DestinationResidualState::Unknown,
        },
        Ok(_) => DestinationResidualState::Unknown,
    }
}

fn parse_bool_line(output: &[u8], field: &'static str) -> Result<bool, RepositoryError> {
    match parse_utf8_line(output, field)?.as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        value => Err(RepositoryError::InvalidOutput {
            field,
            reason: format!("expected true or false, got {value:?}"),
        }),
    }
}

fn parse_path_line(output: &[u8], field: &'static str) -> Result<PathBuf, RepositoryError> {
    let value = trim_one_line_ending(output);
    if value.is_empty() {
        return Err(RepositoryError::InvalidOutput {
            field,
            reason: "path was empty".into(),
        });
    }
    Ok(bytes_to_path(value))
}

fn parse_utf8_line(output: &[u8], field: &'static str) -> Result<String, RepositoryError> {
    let output = trim_one_line_ending(output);
    std::str::from_utf8(output)
        .map(str::to_owned)
        .map_err(|error| RepositoryError::InvalidOutput {
            field,
            reason: error.to_string(),
        })
}

fn trim_one_line_ending(output: &[u8]) -> &[u8] {
    output
        .strip_suffix(b"\r\n")
        .or_else(|| output.strip_suffix(b"\n"))
        .unwrap_or(output)
}

fn attach_repository_process<T>(
    result: Result<T, RepositoryError>,
    process: &ProcessOutput,
) -> Result<T, RepositoryError> {
    result.map_err(|source| RepositoryError::InvalidResponse {
        source: Box::new(source),
        process: Box::new(process.clone()),
    })
}

/// Preserves process evidence when a follow-up Git read becomes a warning.
pub fn repository_warning(program: &Path, error: RepositoryError) -> ProcessFailure {
    match error {
        RepositoryError::Process(failure) => failure,
        RepositoryError::InvalidGitOutput { error, process } => ProcessFailure {
            kind: ProcessFailureKind::Io,
            program: program.to_path_buf(),
            exit_code: process.exit_code,
            signal: process.signal,
            stdout: process.stdout,
            stderr: process.stderr,
            message: error.to_string(),
            started: true,
        },
        RepositoryError::InvalidResponse { source, process } => ProcessFailure {
            kind: ProcessFailureKind::Io,
            program: program.to_path_buf(),
            exit_code: process.exit_code,
            signal: process.signal,
            stdout: process.stdout,
            stderr: process.stderr,
            message: source.to_string(),
            started: true,
        },
        error => ProcessFailure {
            kind: ProcessFailureKind::Io,
            program: program.to_path_buf(),
            exit_code: None,
            signal: None,
            stdout: Vec::new(),
            stderr: Vec::new(),
            message: error.to_string(),
            started: true,
        },
    }
}

#[cfg(test)]
mod tests;

/// These states map to the generic journal: Prepared/Running => Pending,
/// Created => Applied, NotCreated => RolledBack, all unresolved recovery
/// states => NeedsReconciliation. Unknown never releases the identity lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeOperationState {
    Prepared,
    Running,
    ReconcileRequired,
    Created,
    NotCreated,
    OutcomeUnknown,
    MalformedPayload,
    JournalWriteFailed,
    LeaseConflict,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorktreeProgressStage {
    Validating,
    ResolvingBase,
    RunningGit,
    Reconciling,
    Finished,
}

#[derive(Debug, Clone)]
pub struct WorktreeProgressEvent {
    pub operation_id: OperationId,
    pub generation: u64,
    pub stage: WorktreeProgressStage,
}

#[derive(Debug, Clone)]
pub struct WorktreeOperationReport {
    pub operation_id: OperationId,
    pub generation: u64,
    pub request: Option<CreateWorktreeRequest>,
    pub state: WorktreeOperationState,
    pub outcome: Option<WorktreeCreationOutcome>,
    pub detail: String,
    pub created_at_unix_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorktreeJournal {
    version: u32,
    request: CreateWorktreeRequest,
    common_dir: PathBuf,
    generation: u64,
    state: WorktreeOperationState,
    // Held across every filesystem/Git effect and inherited by child processes.
    // Unlike a pid, the kernel lease cannot be confused by pid reuse or reboot.
    lease_path: PathBuf,
    lease_identity: Option<(u64, u64)>,
    effects_started: bool,
    checkout_completed: bool,
    base_oid: Option<String>,
    #[serde(default)]
    existing_branch_oid: Option<String>,
    /// Exact PR consent is durable before fetching. Ordinary payloads stay unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pr_checkout: Option<PrWorktreeCreationConsent>,
    /// The administrative directory Git keeps for the created worktree,
    /// `<common dir>/worktrees/<name>`. Unlike its path, it stays with the
    /// worktree when the worktree is moved, and no two live worktrees share
    /// one. Absent until the worktree is known to be created, and in
    /// journals written before it was recorded.
    #[serde(default)]
    admin_dir: Option<PathBuf>,
    outcome: Option<WorktreeCreationOutcome>,
    warnings: Vec<ProcessFailure>,
    detail: String,
}

#[cfg(feature = "ui")]
fn operation_timestamp() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or_default()
}

/// A managed destination lies strictly inside the managed root. A branch with
/// slashes nests its directory under intermediate ones, so the destination
/// need not be the root's direct child, but it can never be the root itself
/// or leave it.
fn destination_within_managed_root(destination: &Path, managed_root: &Path) -> bool {
    destination != managed_root && destination.starts_with(managed_root)
}

fn journal_identity(common: &Path, request: &CreateWorktreeRequest) -> String {
    use std::os::unix::ffi::OsStrExt;
    // Length-delimited raw path bytes avoid aliases from lossy UTF-8 or separators.
    serde_json::to_string(&(
        common.as_os_str().as_bytes(),
        request.branch.as_str(),
        request.destination.as_os_str().as_bytes(),
    ))
    .expect("byte slices and strings serialize")
}

pub use crate::worktree_cleanup::RemovedWorktree;

/// The worktree Git still has registered at `destination` although its folder
/// is gone, found by the administrative directory whose `gitdir` names it.
#[cfg(feature = "ui")]
fn missing_registration_at(common_dir: &Path, destination: &Path) -> Option<RemovedWorktree> {
    if !matches!(fs::symlink_metadata(destination), Err(error) if error.kind() == io::ErrorKind::NotFound)
    {
        return None;
    }
    let named = destination.join(".git");
    let admin_dir = fs::read_dir(common_dir.join("worktrees"))
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|admin| {
            fs::read_to_string(admin.join("gitdir"))
                .is_ok_and(|line| Path::new(line.trim_end()) == named)
        })?;
    let branch = fs::read_to_string(admin_dir.join("HEAD"))
        .ok()
        .and_then(|head| head.trim_end().strip_prefix("ref: ").map(str::to_owned));
    Some(RemovedWorktree {
        common_dir: common_dir.to_path_buf(),
        admin_dir: fs::canonicalize(&admin_dir).ok()?,
        path: destination.to_path_buf(),
        branch,
    })
}

/// Releases the identities held by the applied creations of `removed`.
///
/// An applied creation keeps its identity so that a replay of the request
/// cannot run while what it made exists. Once the user has deleted the
/// worktree there is nothing left to protect, and holding on would refuse
/// creating the same worktree again for good (#269).
///
/// A creation is known to have made `removed` by the administrative
/// directory it recorded, which follows the worktree wherever it was moved
/// and is never shared by two live worktrees, so a creation whose worktree
/// still exists is never released. A creation recorded before that directory
/// was must have been made at the removed path on the branch the removed
/// worktree had checked out; Git refuses checking a branch out twice, so its
/// worktree cannot be live elsewhere on that branch. A worktree removed
/// outside the app keeps its creation's identity: nothing here saw the user
/// ask for that.
///
/// Every matching creation is attempted; the failures are returned.
pub fn release_deleted_worktree_creations<S: WorktreeOperationStore>(
    store: &S,
    removed: &RemovedWorktree,
) -> Result<(), Vec<S::Error>> {
    let mut failures = Vec::new();
    let creations = applied_worktree_creations(store, removed).map_err(|error| vec![error])?;
    for operation in creations {
        if let Err(error) = store.release_worktree_creation(operation.id) {
            failures.push(error);
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures)
    }
}

fn applied_worktree_creations<S: WorktreeOperationStore>(
    store: &S,
    removed: &RemovedWorktree,
) -> Result<Vec<PendingOperation>, S::Error> {
    Ok(store
        .journaled_worktree_operations()?
        .into_iter()
        .filter(|operation| {
            operation.status == PendingOperationStatus::Applied
                && WorktreeJournal::deserialize(&operation.payload)
                    .is_ok_and(|journal| journal.created(removed))
        })
        .collect())
}

// Configured roots may intentionally be siblings (../worktrees). Resolve
// symlinks before each parent step, then hand the journal an absolute path
// without traversal components. Explicit destinations keep the strict guard.
fn canonical_managed_directory(path: &Path) -> io::Result<PathBuf> {
    let mut resolved = PathBuf::new();
    for component in path.components() {
        if component == std::path::Component::ParentDir {
            resolved = canonical_future_path(&resolved)?;
            resolved.pop();
        } else {
            resolved.push(component.as_os_str());
        }
    }
    canonical_future_path(&resolved)
}

fn canonical_future_path(path: &Path) -> io::Result<PathBuf> {
    use std::path::Component;
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path must be absolute without parent traversal",
        ));
    }
    match fs::canonicalize(path) {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let parent = path.parent().ok_or(error)?;
            let name = path
                .file_name()
                .ok_or_else(|| io::Error::other("missing path name"))?;
            Ok(canonical_future_path(parent)?.join(name))
        }
        Err(error) => Err(error),
    }
}

#[cfg(feature = "ui")]
fn worktree_lease(path: &Path, create: bool) -> io::Result<crate::instance::OwnedLock> {
    worktree_lease_with_grace(path, create, Duration::ZERO)
}

fn worktree_lease_with_grace(
    path: &Path,
    create: bool,
    grace: Duration,
) -> io::Result<crate::instance::OwnedLock> {
    lock_worktree_lease(open_worktree_lease(path, create)?, grace)
}

fn open_worktree_lease(path: &Path, create: bool) -> io::Result<fs::File> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    // SAFETY: geteuid has no preconditions.
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.nlink() != 1
        || metadata.mode() & 0o077 != 0
    {
        return Err(io::Error::other("unsafe worktree operation lease file"));
    }
    Ok(file)
}

fn lock_worktree_lease(file: fs::File, grace: Duration) -> io::Result<crate::instance::OwnedLock> {
    let deadline = Instant::now() + grace;
    loop {
        match crate::instance::owned_file_lock(file.try_clone()?, libc::LOCK_EX | libc::LOCK_NB) {
            Ok(guard) => return Ok(guard),
            Err(error) => {
                if error.kind() != io::ErrorKind::WouldBlock || Instant::now() >= deadline {
                    return Err(error);
                }
                // Only a live owner or independently locked child now contends.
                thread::sleep(
                    Duration::from_millis(2)
                        .min(deadline.saturating_duration_since(Instant::now())),
                );
            }
        }
    }
}

/// Prepare a child handoff while retaining the parent's scoped ownership.
/// Settlement always requests EX, so SH still fences it. The process opens its
/// independent SH description only after fork: unrelated parent forks can copy
/// this guard, but cannot inherit an intended child's independent lock.
#[cfg(feature = "ui")]
fn inherited_worktree_lease(lease: &fs::File) -> Result<i32, RepositoryError> {
    // flock conversion is not atomic. On contention the caller must abort the
    // operation before executing another command, even if EX was lost.
    if unsafe { libc::flock(lease.as_raw_fd(), libc::LOCK_SH | libc::LOCK_NB) } != 0 {
        return Err(ValidationError::Io(format!(
            "cannot prepare child lease: {}",
            io::Error::last_os_error()
        ))
        .into());
    }
    Ok(lease.as_raw_fd())
}

/// Git lock files are evidence, never debris this service is entitled to remove.
fn git_locks_present(common: &Path) -> io::Result<bool> {
    fn walk(path: &Path, depth: usize) -> io::Result<bool> {
        if depth > 64 {
            return Err(io::Error::other("Git lock inspection depth exceeded"));
        }
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if entry.file_name().as_encoded_bytes().ends_with(b".lock") {
                return Ok(true);
            }
            if kind.is_dir() && walk(&entry.path(), depth + 1)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
    for entry in fs::read_dir(common)? {
        let entry = entry?;
        if entry.file_name().as_encoded_bytes().ends_with(b".lock") {
            return Ok(true);
        }
    }
    for subtree in ["refs", "worktrees"] {
        let path = common.join(subtree);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                if walk(&path, 0)? {
                    return Ok(true);
                }
            }
            Ok(_) => return Err(io::Error::other("unsafe Git lock directory")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

impl WorktreeJournal {
    /// Validates a row before its payload can be used as ownership evidence.
    fn decode(operation: &PendingOperation) -> Option<Self> {
        let journal = Self::deserialize(&operation.payload).ok()?;
        let status_matches = match operation.status {
            PendingOperationStatus::Applied => {
                journal.state == WorktreeOperationState::Created
                    && matches!(
                        journal.outcome,
                        Some(WorktreeCreationOutcome::Created { .. })
                    )
            }
            PendingOperationStatus::RolledBack => {
                journal.state == WorktreeOperationState::NotCreated
                    && matches!(
                        journal.outcome,
                        Some(WorktreeCreationOutcome::NotCreated { .. })
                    )
            }
            _ => matches!(
                journal.state,
                WorktreeOperationState::Prepared
                    | WorktreeOperationState::Running
                    | WorktreeOperationState::ReconcileRequired
                    | WorktreeOperationState::OutcomeUnknown
            ),
        };
        let valid_paths = [
            &journal.common_dir,
            &journal.request.managed_root,
            &journal.request.destination,
        ]
        .iter()
        .all(|path| {
            path.is_absolute()
                && !path
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
        });
        let valid = journal.version == 1
            && operation.entity_kind == "worktree_creation"
            && operation.action == "create"
            && status_matches
            && valid_paths
            && journal.request.operation_id == operation.id
            && journal.generation == operation.base_generation
            && operation.entity_id == journal_identity(&journal.common_dir, &journal.request)
            && journal.lease_path == journal.common_dir.join(format!("cagents-operation-{}.lease", operation.id))
            && destination_within_managed_root(&journal.request.destination, &journal.request.managed_root)
            // Fetch can start before the checkout target is resolved.
            && journal.base_oid.as_ref().is_none_or(|oid| is_hex_oid(oid))
            && journal.existing_branch_oid.as_ref().is_none_or(|oid| is_hex_oid(oid))
            && (!journal.checkout_completed || (journal.effects_started && journal.base_oid.is_some()))
            && ValidatedBranchName::parse(journal.request.branch.as_str()).is_ok()
            && journal.request.base.validate().is_ok()
            && journal.valid_pr_checkout_evidence();
        valid.then_some(journal)
    }

    /// Whether this creation made `removed`; see
    /// [`release_deleted_worktree_creations`].
    fn created(&self, removed: &RemovedWorktree) -> bool {
        if self.common_dir != removed.common_dir {
            return false;
        }
        match &self.admin_dir {
            Some(admin_dir) => *admin_dir == removed.admin_dir,
            None => {
                self.request.destination == removed.path
                    && removed.branch.as_deref() == Some(self.request.branch.full_ref().as_str())
            }
        }
    }

    fn report(&self, created_at_unix_ms: i64) -> WorktreeOperationReport {
        let mut outcome = self.outcome.clone();
        // A worktree this operation created must never be reported without
        // its creation time. The record carries the destination's filesystem
        // birth time, which several filesystems - overlay and network mounts
        // among them - do not keep, and a caller that orders worktrees by
        // creation can only put a timeless row last. This journal already
        // holds the instant the operation began, which is the creation
        // instant to within the seconds Git spent on it, so fill the gap from
        // the record this operation owns rather than by re-stating a
        // filesystem that has already answered.
        if let Some(WorktreeCreationOutcome::Created { worktree, .. }) = &mut outcome {
            worktree
                .created_at_unix_ms
                .get_or_insert(created_at_unix_ms);
        }
        WorktreeOperationReport {
            operation_id: self.request.operation_id,
            generation: self.generation,
            request: Some(self.request.clone()),
            state: self.state,
            outcome,
            detail: self.detail.clone(),
            created_at_unix_ms,
        }
    }

    fn persist<S: WorktreeOperationStore>(
        &self,
        store: &S,
        prior: &serde_json::Value,
    ) -> Result<serde_json::Value, S::Error> {
        let payload = serde_json::to_value(self)?;
        let status = match self.state {
            WorktreeOperationState::Prepared | WorktreeOperationState::Running => {
                PendingOperationStatus::Pending
            }
            WorktreeOperationState::Created => PendingOperationStatus::Applied,
            WorktreeOperationState::NotCreated => PendingOperationStatus::RolledBack,
            _ => PendingOperationStatus::NeedsReconciliation,
        };
        store.update_operation(self.request.operation_id, prior, &payload, status)?;
        Ok(payload)
    }
}

impl<E: ProcessExecutor> RepositoryService<E> {
    /// Resolve only the currently authorized invocation's checkout. Callers
    /// still bind its physical marker to retained metadata before using it.
    pub fn invocation_worktree(
        &self,
        repository: &Path,
        cancellation: &CancellationToken,
    ) -> Result<PathBuf, RepositoryError> {
        let command = self.worktree_root_command(repository);
        let output = self.run_checked(&command, cancellation)?;
        attach_repository_process(parse_path_line(&output.stdout, "worktree_root"), &output)
    }

    /// A separate primary Git directory has no portable checkout backlink.
    /// Read its explicit common-local worktree setting through this service's
    /// existing executor; a linked-worktree invocation must not rediscover or
    /// grant command authority to a foreign checkout just to resolve it.
    pub fn configured_primary_worktree(
        &self,
        repository: &Path,
        cancellation: &CancellationToken,
    ) -> Result<PathBuf, RepositoryError> {
        let command = self.git_read(
            repository,
            ["config", "--local", "--path", "--get", "core.worktree"],
        );
        let output = self.run_checked(&command, cancellation)?;
        attach_repository_process(parse_path_line(&output.stdout, "primary_worktree"), &output)
    }

    /// Checks that the repository uses Git's loose and packed files backend.
    pub fn uses_files_ref_storage(
        &self,
        repository: &Path,
        cancellation: &CancellationToken,
    ) -> Result<bool, RepositoryError> {
        let command = self.git_read(
            repository,
            ["config", "--local", "--get", "extensions.refStorage"],
        );
        let output = self.run(&command, cancellation)?;
        if output.exit_code == Some(1) {
            return Ok(true);
        }
        if output.success {
            return Ok(trim_one_line_ending(&output.stdout) == b"files");
        }
        Err(git_failure(&command, output).into())
    }

    /// The canonical common directory of `repository`, the one a creation
    /// journal records and its identity is keyed by.
    pub fn common_dir(
        &self,
        repository: &Path,
        cancellation: &CancellationToken,
    ) -> Result<PathBuf, RepositoryError> {
        let output = self.run_checked(
            &self.git_read(
                repository,
                ["rev-parse", "--path-format=absolute", "--git-common-dir"],
            ),
            cancellation,
        )?;
        Ok(
            fs::canonicalize(parse_path_line(&output.stdout, "common_dir")?)
                .map_err(|e| ValidationError::Io(e.to_string()))?,
        )
    }

    /// The canonical Git directory of `worktree`: for a linked worktree, the
    /// administrative directory Git keeps for it in the common directory.
    pub fn git_dir(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<PathBuf, RepositoryError> {
        let output = self.run_checked(
            &self.git_read(
                worktree,
                ["rev-parse", "--path-format=absolute", "--git-dir"],
            ),
            cancellation,
        )?;
        Ok(
            fs::canonicalize(parse_path_line(&output.stdout, "git_dir")?)
                .map_err(|e| ValidationError::Io(e.to_string()))?,
        )
    }

    /// The production entrypoint. No caller may create the managed root first.
    /// The retained token and generation belong to the UI; this emits at most
    /// five events, so a per-operation bounded(8) channel cannot drop a stage.
    #[cfg(feature = "ui")]
    pub fn create_worktree_journaled(
        &self,
        store: &impl WorktreeOperationStore,
        request: &CreateWorktreeRequest,
        generation: u64,
        cancellation: &CancellationToken,
        progress: &async_channel::Sender<WorktreeProgressEvent>,
    ) -> WorktreeOperationReport {
        self.create_worktree_journaled_with_pr_consent(
            store,
            request,
            None,
            generation,
            cancellation,
            progress,
        )
    }

    /// Create the reviewed PR commit and source through the ordinary durable
    /// creation, tracking, setup and settlement pipeline.
    #[cfg(feature = "ui")]
    pub fn create_worktree_journaled_for_pr(
        &self,
        store: &impl WorktreeOperationStore,
        request: &CreateWorktreeRequest,
        consent: &PrWorktreeCreationConsent,
        generation: u64,
        cancellation: &CancellationToken,
        progress: &async_channel::Sender<WorktreeProgressEvent>,
    ) -> WorktreeOperationReport {
        self.create_worktree_journaled_with_pr_consent(
            store,
            request,
            Some(consent),
            generation,
            cancellation,
            progress,
        )
    }

    #[cfg(feature = "ui")]
    fn create_worktree_journaled_with_pr_consent(
        &self,
        store: &impl WorktreeOperationStore,
        request: &CreateWorktreeRequest,
        consent: Option<&PrWorktreeCreationConsent>,
        generation: u64,
        cancellation: &CancellationToken,
        progress: &async_channel::Sender<WorktreeProgressEvent>,
    ) -> WorktreeOperationReport {
        let created_at = operation_timestamp();
        let emit = |stage| {
            let _ = progress.try_send(WorktreeProgressEvent {
                operation_id: request.operation_id,
                generation,
                stage,
            });
        };
        emit(WorktreeProgressStage::Validating);
        let failure_report = |state, detail: String| WorktreeOperationReport {
            operation_id: request.operation_id,
            generation,
            request: Some(request.clone()),
            state,
            outcome: None,
            detail,
            created_at_unix_ms: created_at,
        };
        let mut journal = match self.prepare_worktree_journal(request, generation, cancellation) {
            Ok(journal) => journal,
            Err(error) => {
                if cancellation.is_cancelled() {
                    // Discovery is read-only and begin_operation has not run:
                    // service control flow proves that no mutation was attempted.
                    emit(WorktreeProgressStage::Reconciling);
                    emit(WorktreeProgressStage::Finished);
                    let mut report = failure_report(
                        WorktreeOperationState::NotCreated,
                        "Cancelled during read-only validation; no mutation was accepted".into(),
                    );
                    report.outcome = Some(WorktreeCreationOutcome::NotCreated {
                        failure: repository_warning(&self.git, error),
                    });
                    return report;
                }
                emit(WorktreeProgressStage::Finished);
                return failure_report(WorktreeOperationState::MalformedPayload, error.to_string());
            }
        };
        if let Some(consent) = consent {
            if let Err(error) = consent.validate_request(&journal.request) {
                emit(WorktreeProgressStage::Finished);
                let detail =
                    format!("PR checkout consent changed: {error}; prepare checkout again");
                let failure = process_failure(
                    &CommandSpec::new(&self.git),
                    ProcessFailureKind::Io,
                    &detail,
                    false,
                );
                let mut report = failure_report(WorktreeOperationState::NotCreated, detail);
                report.outcome = Some(WorktreeCreationOutcome::NotCreated { failure });
                return report;
            }
            journal.pr_checkout = Some(consent.clone());
        }
        let mut payload = match serde_json::to_value(&journal) {
            Ok(payload) => payload,
            Err(error) => {
                return failure_report(WorktreeOperationState::MalformedPayload, error.to_string());
            }
        };
        let operation = PendingOperation {
            id: request.operation_id,
            entity_kind: "worktree_creation".into(),
            entity_id: journal_identity(&journal.common_dir, &journal.request),
            action: "create".into(),
            base_generation: generation,
            payload: payload.clone(),
            status: PendingOperationStatus::Pending,
            created_at_unix_ms: created_at,
            updated_at_unix_ms: created_at,
        };
        // Recreating a missing worktree takes over its identity only once
        // the replacement operation can be recorded.
        let admission = if journal.request.replaces_missing
            && let Some(removed) =
                missing_registration_at(&journal.common_dir, &journal.request.destination)
        {
            applied_worktree_creations(store, &removed).and_then(|creations| {
                store.begin_operation_replacing_worktree_creations(&operation, &creations)
            })
        } else {
            store.begin_operation(&operation)
        };
        if let Err(error) = admission {
            emit(WorktreeProgressStage::Finished);
            let state = if error.to_string().contains("lease is occupied") {
                WorktreeOperationState::LeaseConflict
            } else {
                WorktreeOperationState::JournalWriteFailed
            };
            return failure_report(state, error.to_string());
        }
        // From this commit onward every effect is recoverable through this row.
        let lease = match worktree_lease(&journal.lease_path, true) {
            Ok(lease) => lease,
            Err(error) => {
                journal.state = WorktreeOperationState::OutcomeUnknown;
                journal.detail = format!("Cannot establish process lease: {error}");
                return finish_worktree_journal(store, &journal, &payload, created_at, &emit);
            }
        };
        journal.lease_identity = match lease_file_identity(&lease) {
            Ok(identity) => Some(identity),
            Err(error) => {
                emit(WorktreeProgressStage::Finished);
                return failure_report(
                    WorktreeOperationState::JournalWriteFailed,
                    error.to_string(),
                );
            }
        };
        journal.state = WorktreeOperationState::Running;
        if let Err(error) = journal.persist(store, &payload).map(|next| payload = next) {
            emit(WorktreeProgressStage::Finished);
            return failure_report(
                WorktreeOperationState::JournalWriteFailed,
                error.to_string(),
            );
        }
        emit(WorktreeProgressStage::ResolvingBase);
        let mut journal_write_failed = false;
        let mut remote_refresh_warning = None;
        let attempt = (|| -> Result<(), RepositoryError> {
            if cancellation.is_cancelled() {
                return Err(process_failure(
                    &CommandSpec::new(&self.git),
                    ProcessFailureKind::Cancelled,
                    "termination requested before Git",
                    false,
                )
                .into());
            }
            if let Some(consent) = &journal.pr_checkout
                && journal
                    .existing_branch_oid
                    .as_deref()
                    .is_some_and(|oid| oid != consent.expected_head().as_str())
            {
                return Err(ValidationError::InvalidBranch(
                        "The existing local branch is not at the reviewed PR commit. Its history was preserved; choose another branch or explicitly open the local work instead".into(),
                    ).into());
            }
            // The durable identity lease must win over changed repository state:
            // a replay is still a conflict after an earlier attempt made a branch.
            if journal.existing_branch_oid.is_some()
                && !(matches!(&journal.request.base, BaseRevision::LocalBranch(branch) if branch == &journal.request.branch)
                    || (journal.request.track
                        && matches!(&journal.request.base, BaseRevision::RemoteRef(_)))
                    || journal.pr_checkout.as_ref().is_some_and(|consent| {
                        !consent.tracks_remote()
                            && journal.existing_branch_oid.as_deref() == Some(consent.expected_head().as_str())
                            && matches!(&journal.request.base, BaseRevision::ObjectId(oid) if oid == consent.expected_head().as_str())
                    }))
            {
                return Err(ValidationError::InvalidBranch(
                    "Branch already exists; resolve it as an existing branch instead of overriding its base".into()
                ).into());
            }
            if let Some(worktree) = self
                .list_worktrees(&journal.request.repository, cancellation)?
                .iter()
                .find(|worktree| {
                    worktree.branch.as_deref() == Some(journal.request.branch.full_ref().as_str())
                        && !(journal.request.replaces_missing
                            && missing_registration(worktree, &journal.request.destination))
                })
            {
                return Err(ValidationError::InvalidBranch(format!(
                    "Branch is already checked out at {}; no branch was changed",
                    worktree.path.display()
                ))
                .into());
            }
            // Fetch is a mutation too: journal its intention before updating any
            // remote-tracking ref. Force only that cache, never a local branch.
            journal.effects_started = true;
            journal
                .persist(store, &payload)
                .map(|next| payload = next)
                .map_err(|error| {
                    journal_write_failed = true;
                    ValidationError::Io(format!("journal write failed: {error}"))
                })?;
            if let Some(consent) = &journal.pr_checkout {
                self.fetch_reviewed_pr_creation_head(
                    &journal.request,
                    consent,
                    &lease,
                    cancellation,
                )?;
            } else if let BaseRevision::RemoteRef(reference) = &journal.request.base {
                // A tag with a remote ref's spelling is not a cached branch.
                let cache_check = self
                    .git_read(
                        &journal.request.repository,
                        ["show-ref", "--verify", "--quiet", "--", reference.as_str()],
                    )
                    .env("GIT_NO_LAZY_FETCH", "1");
                let cache_output = self.run(&cache_check, cancellation)?;
                let cached = if cache_output.success {
                    true
                } else if cache_output.exit_code == Some(1) {
                    false
                } else {
                    return Err(git_failure(&cache_check, cache_output).into());
                };
                if journal.request.track || !cached {
                    let remotes = self.remotes(&journal.request.repository, cancellation)?;
                    let (remote, branch) = remotes
                        .iter()
                        .filter_map(|remote| {
                            reference
                                .strip_prefix(&format!("refs/remotes/{}/", remote.name))
                                .map(|branch| (&remote.name, branch))
                        })
                        .max_by_key(|(remote, _)| remote.len())
                        .ok_or_else(|| {
                            ValidationError::InvalidBase(format!(
                                "No configured remote owns {reference}"
                            ))
                        })?;
                    let _remote =
                        self.checked_remote(&journal.request.repository, remote, cancellation)?;
                    ValidatedBranchName::parse(branch)?;
                    // `--refmap=`: the refspec names the one cache this
                    // creation reads, and the remote's configured mapping
                    // must not also rewrite whatever other refs it routes the
                    // fetched branch to.
                    let mut fetch = self.git_mutation(
                        &journal.request.repository,
                        [
                            "fetch",
                            "--no-tags",
                            "--no-recurse-submodules",
                            "--refmap=",
                            "--end-of-options",
                            remote.as_str(),
                            &format!("+refs/heads/{branch}:{reference}"),
                        ],
                    );
                    fetch.inherited_lease = Some(inherited_worktree_lease(&lease)?);
                    if let Err(failure) = self.run_checked(&fetch, cancellation) {
                        if !cached || cancellation.is_cancelled() {
                            return Err(failure.into());
                        }
                        remote_refresh_warning = Some(format!(
                            "Remote refresh failed; using cached {reference}: {}",
                            failure.reported_detail()
                        ));
                        // The outcome's warnings are what the app shows, so
                        // say which ref the worktree was created from.
                        let mut warning = failure;
                        warning.message = format!(
                            "Could not refresh {reference}; created from its last fetched commit"
                        );
                        journal.warnings.push(warning);
                    }
                }
            }
            // Resolve exact typed refs before peeling their objects. A full ref
            // passed to rev-parse can still fall through to a similarly named
            // tag or remote if the branch disappeared after input resolution.
            let exact_ref = match &journal.request.base {
                BaseRevision::LocalBranch(branch) => Some(branch.full_ref()),
                BaseRevision::RemoteRef(reference) => Some(reference.clone()),
                BaseRevision::ObjectId(_) => None,
            };
            let base_revision = if let Some(reference) = exact_ref {
                self.resolve_exact_ref_oid(&journal.request.repository, &reference, cancellation)?
                    .to_string()
            } else {
                journal.request.base.revision_argument()
            };
            let resolve = self.git_read(
                &journal.request.repository,
                [
                    OsString::from("rev-parse"),
                    OsString::from("--verify"),
                    OsString::from("--end-of-options"),
                    format!("{base_revision}^{{commit}}").into(),
                ],
            );
            let output = self.run_checked(&resolve, cancellation)?;
            let mut oid = parse_utf8_line(&output.stdout, "base_oid")?;
            if !is_hex_oid(&oid) {
                return Err(ValidationError::InvalidBase(oid).into());
            }
            if let Some(existing) = &journal.existing_branch_oid {
                let current = self.resolve_optional_ref(
                    &journal.request.repository,
                    &journal.request.branch.full_ref(),
                    cancellation,
                )?;
                if current.as_ref().map(Oid::as_str) != Some(existing.as_str()) {
                    return Err(ValidationError::InvalidBranch(
                        "Branch changed while preparing; submit again".into(),
                    )
                    .into());
                }
                if existing != &oid {
                    let ahead = self.git_read(
                        &journal.request.repository,
                        [
                            "merge-base",
                            "--is-ancestor",
                            oid.as_str(),
                            existing.as_str(),
                        ],
                    );
                    let output = self.run(&ahead, cancellation)?;
                    if output.success {
                        // Locally ahead: keep every local commit.
                        oid.clone_from(existing);
                    } else if output.exit_code == Some(1) {
                        self.run_checked(&self.git_read(&journal.request.repository,
                            ["merge-base", "--is-ancestor", existing.as_str(), oid.as_str()]), cancellation)
                            .map_err(|_| ValidationError::InvalidBranch(
                                "Local and upstream branches diverged; reconcile them before creating a worktree".into()))?;
                    } else {
                        return Err(git_failure(&ahead, output).into());
                    }
                }
            }
            if journal
                .pr_checkout
                .as_ref()
                .is_some_and(|consent| oid != consent.expected_head().as_str())
            {
                return Err(ValidationError::InvalidBase(
                    "The PR branch no longer serves the reviewed commit; refresh the review. No worktree was created".into(),
                ).into());
            }
            journal.base_oid = Some(oid.clone());
            // Persist intention before the first managed-directory or Git effect.
            journal.effects_started = true;
            journal
                .persist(store, &payload)
                .map(|next| payload = next)
                .map_err(|error| {
                    journal_write_failed = true;
                    ValidationError::Io(format!("journal write failed: {error}"))
                })?;
            if cancellation.is_cancelled() {
                return Err(process_failure(
                    &resolve,
                    ProcessFailureKind::Cancelled,
                    "termination requested before Git",
                    false,
                )
                .into());
            }
            if git_locks_present(&journal.common_dir)
                .map_err(|e| ValidationError::Io(e.to_string()))?
            {
                return Err(ValidationError::Io(
                    "Git lock contention; no mutation launched".into(),
                )
                .into());
            }
            self.ensure_creation_destination_ignored(&journal.request, cancellation)?;
            self.ignore_legacy_managed_worktrees(&journal.request.repository, cancellation)?;
            fs::create_dir_all(&journal.request.managed_root)
                .map_err(|e| ValidationError::Io(e.to_string()))?;
            let plan = self.plan_worktree_creation(&journal.request)?;
            self.run_checked(&plan.validate_branch, cancellation)?;
            let branch = self.run(&plan.check_branch_absent, cancellation)?;
            let mut command = if journal.existing_branch_oid.is_some() {
                if !branch.success {
                    return Err(ValidationError::InvalidBranch(
                        "Existing branch disappeared; submit again".into(),
                    )
                    .into());
                }
                self.git_mutation(
                    &journal.request.repository,
                    [
                        OsString::from("worktree"),
                        OsString::from("add"),
                        OsString::from("--lock"),
                        OsString::from("--reason"),
                        format!("cagents:{}", journal.request.operation_id).into(),
                    ]
                    .into_iter()
                    // Takes over only the missing folder's registration:
                    // resolution refused every other checkout of the branch.
                    .chain(
                        journal
                            .request
                            .replaces_missing
                            .then(|| OsString::from("--force")),
                    )
                    .chain([
                        OsString::from("--"),
                        journal.request.destination.as_os_str().to_owned(),
                        journal.request.branch.as_str().into(),
                    ]),
                )
            } else {
                if branch.exit_code != Some(1) {
                    return Err(ValidationError::InvalidBranch(
                        "Branch appeared during creation; submit again".into(),
                    )
                    .into());
                }
                self.create_worktree_command(&journal.request, &oid)?
            };
            command.inherited_lease = Some(inherited_worktree_lease(&lease)?);
            emit(WorktreeProgressStage::RunningGit);
            self.run_checked(&command, cancellation)?;
            if journal
                .existing_branch_oid
                .as_ref()
                .is_some_and(|existing| existing != &oid)
            {
                let mut advance = self.git_mutation(
                    &journal.request.destination,
                    ["merge", "--ff-only", "--no-edit", oid.as_str()],
                );
                advance.inherited_lease = Some(inherited_worktree_lease(&lease)?);
                self.run_checked(&advance, cancellation)?;
            }
            journal.checkout_completed = true;
            journal
                .persist(store, &payload)
                .map(|next| payload = next)
                .map_err(|error| {
                    journal_write_failed = true;
                    ValidationError::Io(format!("journal write failed: {error}"))
                })?;
            if journal.request.track && !cancellation.is_cancelled() {
                if let Some(consent) = &journal.pr_checkout {
                    // Preserve an upstream selected by a post-checkout hook or
                    // another admitted product action instead of overwriting it.
                    self.reviewed_pr_creation_endpoint_at(
                        &journal.request,
                        consent,
                        &journal.request.destination,
                        cancellation,
                    )?;
                    self.validate_pr_creation_tracking_at(
                        &journal.request,
                        consent,
                        &journal.request.destination,
                        false,
                        cancellation,
                    )?;
                }
                let mut upstream = self.set_upstream_command(&journal.request)?;
                upstream.inherited_lease = Some(inherited_worktree_lease(&lease)?);
                self.run_checked(&upstream, cancellation)?;
            }
            // Keep Git's operation-id lock until after durable settlement. It is
            // ownership evidence, not permission to replay or mutate on restart.
            Ok(())
        })();
        journal.detail = match attempt {
            Ok(()) => remote_refresh_warning
                .unwrap_or_else(|| "Git exited; reconciling durable outcome".into()),
            Err(error) => {
                let detail = error.to_string();
                journal.warnings.push(repository_warning(&self.git, error));
                detail
            }
        };
        if journal_write_failed {
            emit(WorktreeProgressStage::Finished);
            return failure_report(WorktreeOperationState::JournalWriteFailed, journal.detail);
        }
        emit(WorktreeProgressStage::Reconciling);
        journal.state = WorktreeOperationState::ReconcileRequired;
        if let Err(error) = journal.persist(store, &payload).map(|next| payload = next) {
            emit(WorktreeProgressStage::Finished);
            return failure_report(
                WorktreeOperationState::JournalWriteFailed,
                error.to_string(),
            );
        }
        // Closing our reference allows a fresh independent flock to prove that
        // no inherited child/escaped hook reference is still live.
        drop(lease);
        self.settle_worktree_journal(&mut journal, CLEANUP_GRACE);
        if journal.state == WorktreeOperationState::Created {
            // Never discard the ownership marker before success is durable.
            if let Err(error) = journal.persist(store, &payload).map(|next| payload = next) {
                emit(WorktreeProgressStage::Finished);
                return failure_report(
                    WorktreeOperationState::JournalWriteFailed,
                    error.to_string(),
                );
            }
            self.unlock_created_worktree(&mut journal);
        }
        let report = finish_worktree_journal(store, &journal, &payload, created_at, &emit);
        self.guard_created_pr_checkout_report(&journal, report)
    }

    #[cfg(feature = "ui")]
    fn prepare_worktree_journal(
        &self,
        request: &CreateWorktreeRequest,
        generation: u64,
        cancellation: &CancellationToken,
    ) -> Result<WorktreeJournal, RepositoryError> {
        ValidatedBranchName::parse(request.branch.as_str())?;
        request.base.validate()?;
        if request.track && matches!(request.base, BaseRevision::ObjectId(_)) {
            return Err(ValidationError::TrackingRequiresBranch.into());
        }
        let common_dir = self.common_dir(&request.repository, cancellation)?;
        let mut request = request.clone();
        request.managed_root = canonical_future_path(&request.managed_root)
            .map_err(|e| ValidationError::Io(e.to_string()))?;
        request.destination = canonical_future_path(&request.destination)
            .map_err(|e| ValidationError::Io(e.to_string()))?;
        if let Some(ignore_root) = &mut request.managed_ignore_root {
            *ignore_root = canonical_future_path(ignore_root)
                .map_err(|error| ValidationError::Io(error.to_string()))?;
            if *ignore_root != request.managed_root && *ignore_root != request.destination {
                return Err(ValidationError::DestinationOutsideRoot.into());
            }
        }
        if !destination_within_managed_root(&request.destination, &request.managed_root) {
            return Err(ValidationError::DestinationOutsideRoot.into());
        }
        let lease_path =
            common_dir.join(format!("cagents-operation-{}.lease", request.operation_id));
        let existing_branch_oid = self
            .resolve_optional_ref(
                &request.repository,
                &request.branch.full_ref(),
                cancellation,
            )?
            .map(|oid| oid.to_string());
        let warnings = request.resolution_warnings.clone();
        Ok(WorktreeJournal {
            version: 1,
            request,
            common_dir,
            generation,
            state: WorktreeOperationState::Prepared,
            lease_path,
            lease_identity: None,
            effects_started: false,
            checkout_completed: false,
            base_oid: None,
            existing_branch_oid,
            pr_checkout: None,
            admin_dir: None,
            outcome: None,
            warnings,
            detail: "Prepared durable worktree request".into(),
        })
    }

    fn settle_worktree_journal(&self, journal: &mut WorktreeJournal, lease_grace: Duration) {
        journal.outcome = None;
        let evidence = worktree_lease_with_grace(&journal.lease_path, false, lease_grace);
        let _lease = match evidence {
            Ok(lease) => {
                if journal.lease_identity.is_some()
                    && lease_file_identity(&lease).ok() != journal.lease_identity
                {
                    journal.state = WorktreeOperationState::OutcomeUnknown;
                    journal.detail =
                        "Process lease identity changed; a prior child may still be live".into();
                    return;
                }
                Some(lease)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound && !journal.effects_started => {
                None
            }
            Err(error) => {
                journal.state = WorktreeOperationState::OutcomeUnknown;
                journal.detail = format!(
                    "A live/orphaned child or unavailable lease prevents settlement: {error}"
                );
                return;
            }
        };
        self.reconcile_quiescent_worktree_journal(journal);
    }

    /// Reconciles while the caller excludes the operation's Git effects.
    fn reconcile_quiescent_worktree_journal(&self, journal: &mut WorktreeJournal) {
        match git_locks_present(&journal.common_dir) {
            Ok(false) => {}
            result => {
                journal.state = WorktreeOperationState::OutcomeUnknown;
                journal.detail = format!("Git lock evidence prevents settlement: {result:?}");
                return;
            }
        }
        // A `rev-parse` that could not run says nothing about the repository:
        // a spawn refused under load, or a Git that is gone, leaves the
        // outcome unknown until the next settlement, and is reported as that
        // rather than as evidence that the repository moved.
        let current_common = match self.run_checked(
            &self.git_read(
                &journal.request.repository,
                ["rev-parse", "--path-format=absolute", "--git-common-dir"],
            ),
            &CancellationToken::new(),
        ) {
            Ok(output) => parse_path_line(&output.stdout, "common_dir")
                .ok()
                .and_then(|path| fs::canonicalize(path).ok()),
            Err(failure) => {
                journal.state = WorktreeOperationState::OutcomeUnknown;
                journal.detail = format!(
                    "Could not read the repository's common directory; settlement will be \
                     retried: {failure}"
                );
                return;
            }
        };
        if current_common.as_ref() != Some(&journal.common_dir)
            || canonical_future_path(&journal.request.managed_root)
                .ok()
                .as_ref()
                != Some(&journal.request.managed_root)
            || canonical_future_path(&journal.request.destination)
                .ok()
                .as_ref()
                != Some(&journal.request.destination)
        {
            journal.state = WorktreeOperationState::OutcomeUnknown;
            journal.detail =
                "Canonical repository or destination identity changed; no mutation performed"
                    .into();
            return;
        }
        let failure = process_failure(
            &CommandSpec::new(&self.git),
            ProcessFailureKind::Io,
            &journal.detail,
            journal.effects_started,
        );
        let residual = match self.reconcile_worktree(&journal.request, &CancellationToken::new()) {
            Ok(residual) => residual,
            Err(error) => {
                journal.state = WorktreeOperationState::OutcomeUnknown;
                journal.detail = format!("Read-only reconciliation failed: {error}");
                return;
            }
        };
        // Canonical paths and the .git backlink must agree, not just the list entry.
        let owned = residual
            .registered_worktree
            .as_ref()
            .is_some_and(|worktree| {
                worktree.branch.as_deref() == Some(journal.request.branch.full_ref().as_str())
                    && journal
                        .base_oid
                        .as_ref()
                        .is_some_and(|oid| worktree.head_oid.as_ref() == Some(oid))
                    && worktree.lock.reason.as_deref()
                        == Some(format!("cagents:{}", journal.request.operation_id).as_str())
            });
        let admin_dir = self.created_admin_dir(journal);
        if residual.branch_exists && owned && admin_dir.is_some() {
            if let Some(consent) = &journal.pr_checkout {
                let token = CancellationToken::new();
                let source = self
                    .reviewed_pr_creation_endpoint(&journal.request, consent, &token)
                    .and_then(|_| {
                        self.reviewed_pr_creation_endpoint_at(
                            &journal.request,
                            consent,
                            &journal.request.destination,
                            &token,
                        )
                    })
                    .and_then(|_| {
                        self.validate_pr_creation_tracking(&journal.request, consent, true, &token)
                    });
                if let Err(error) = source {
                    journal.state = WorktreeOperationState::OutcomeUnknown;
                    journal.detail = format!(
                        "PR checkout source changed before settlement: {error}; inspect the retained worktree"
                    );
                    journal.outcome =
                        Some(WorktreeCreationOutcome::OutcomeUnknown { failure, residual });
                    return;
                }
            }
            journal.admin_dir = admin_dir;
            journal.state = WorktreeOperationState::Created;
            journal.outcome = Some(WorktreeCreationOutcome::Created {
                worktree: residual.registered_worktree.expect("ownership checked"),
                warnings: journal.warnings.clone(),
            });
            journal.detail = if journal.warnings.is_empty() {
                "Created; branch, registration, destination and process lease reconciled".into()
            } else {
                format!("Created with warning: {}", journal.detail)
            };
        } else if (!residual.branch_exists
            || journal.existing_branch_oid.as_ref().is_some_and(|before| {
                self.resolve_optional_ref(
                    &journal.request.repository,
                    &journal.request.branch.full_ref(),
                    &CancellationToken::new(),
                )
                .ok()
                .flatten()
                .is_some_and(|current| current.as_str() == before)
            }))
            && residual.registered_worktree.is_none()
            && residual.destination == DestinationResidualState::Absent
        {
            journal.state = WorktreeOperationState::NotCreated;
            journal.outcome = Some(WorktreeCreationOutcome::NotCreated { failure });
        } else {
            journal.state = WorktreeOperationState::OutcomeUnknown;
            journal.outcome = Some(WorktreeCreationOutcome::OutcomeUnknown { failure, residual });
            journal.detail = "Partial or unowned state; inspect manually, do not retry".into();
        }
    }

    /// The created worktree's administrative directory, when the destination
    /// is evidently the worktree this journal created.
    fn created_admin_dir(&self, journal: &WorktreeJournal) -> Option<PathBuf> {
        let token = CancellationToken::new();
        let git_dir = self.registered_worktree_admin_dir(journal, &token)?;
        if journal.checkout_completed {
            return Some(git_dir);
        }
        // HEAD and backlinks precede checkout in Git. Without a recorded
        // successful exit, require a real index and a clean index/worktree
        // comparison; partial checkout and subsequent edits remain unknown.
        let clean = fs::symlink_metadata(git_dir.join("index"))
            .is_ok_and(|metadata| metadata.is_file())
            && self
                .run_checked(
                    &self.git_read(
                        &journal.request.destination,
                        ["status", "--porcelain=v2", "-z", "--untracked-files=all"],
                    ),
                    &token,
                )
                .is_ok_and(|output| output.stdout.is_empty());
        clean.then_some(git_dir)
    }

    fn registered_worktree_admin_dir(
        &self,
        journal: &WorktreeJournal,
        cancellation: &CancellationToken,
    ) -> Option<PathBuf> {
        let destination = &journal.request.destination;
        if fs::canonicalize(destination).ok().as_ref() != Some(destination) {
            return None;
        }
        let git_dir = self.git_dir(destination, cancellation).ok()?;
        // A linked worktree must resolve to its own administrative directory,
        // whose backlink names exactly this destination's .git file.
        if git_dir.parent() != Some(journal.common_dir.join("worktrees").as_path())
            || fs::read(git_dir.join("gitdir"))
                .ok()
                .map(|bytes| bytes_to_path(trim_one_line_ending(&bytes)))
                .as_ref()
                != Some(&destination.join(".git"))
            || fs::read(git_dir.join("commondir"))
                .ok()
                .map(|bytes| git_dir.join(bytes_to_path(trim_one_line_ending(&bytes))))
                .and_then(|path| fs::canonicalize(path).ok())
                .as_ref()
                != Some(&journal.common_dir)
        {
            return None;
        }
        Some(git_dir)
    }

    /// Only the original live request may clean up its own Git lock. Startup
    /// reconciliation deliberately never calls this mutating helper.
    #[cfg(feature = "ui")]
    fn unlock_created_worktree(&self, journal: &mut WorktreeJournal) {
        let cleanup = (|| -> Result<(), RepositoryError> {
            let lease = worktree_lease_with_grace(&journal.lease_path, false, CLEANUP_GRACE)
                .map_err(|error| ValidationError::Io(error.to_string()))?;
            if lease_file_identity(&lease).ok() != journal.lease_identity {
                return Err(ValidationError::Io(
                    "operation lease identity changed; left worktree locked".into(),
                )
                .into());
            }
            let worktree = self
                .list_worktrees(&journal.request.repository, &CancellationToken::new())?
                .into_iter()
                .find(|worktree| worktree.path == journal.request.destination)
                .ok_or_else(|| {
                    ValidationError::Io("created worktree is no longer registered".into())
                })?;
            if worktree.lock.reason.as_deref()
                != Some(format!("cagents:{}", journal.request.operation_id).as_str())
                || worktree.branch.as_deref() != Some(journal.request.branch.full_ref().as_str())
            {
                return Err(ValidationError::Io(
                    "worktree lock ownership changed; left lock untouched".into(),
                )
                .into());
            }
            let mut unlock = self.git_mutation(
                &journal.request.repository,
                [
                    OsString::from("worktree"),
                    OsString::from("unlock"),
                    journal.request.destination.as_os_str().to_owned(),
                ],
            );
            unlock.inherited_lease = Some(inherited_worktree_lease(&lease)?);
            self.run_checked(&unlock, &CancellationToken::new())?;
            if let Some(WorktreeCreationOutcome::Created { worktree, .. }) = &mut journal.outcome {
                worktree.lock = WorktreeLock::default();
            }
            Ok(())
        })();
        if let Err(error) = cleanup {
            journal.detail = format!("{}; worktree unlock warning: {error}", journal.detail);
            journal.warnings.push(repository_warning(&self.git, error));
        }
        if let Some(WorktreeCreationOutcome::Created { warnings, .. }) = &mut journal.outcome {
            warnings.clone_from(&journal.warnings);
        }
    }

    /// Rehydrates all journaled rows, including durable terminal results. Only
    /// unresolved well-formed rows are inspected; nothing is ever replayed.
    pub fn rehydrate_worktree_operations<S: WorktreeOperationStore>(
        &self,
        store: &S,
    ) -> Result<Vec<WorktreeOperationReport>, S::Error> {
        let mut reports = Vec::new();
        for operation in store.journaled_worktree_operations()? {
            let Some(mut journal) = WorktreeJournal::decode(&operation) else {
                reports.push(WorktreeOperationReport {
                    operation_id: operation.id, generation: operation.base_generation, request: None,
                    state: WorktreeOperationState::MalformedPayload, outcome: None,
                    detail: "Unsupported, malformed or identity-mismatched worktree journal; no mutation performed".into(),
                    created_at_unix_ms: operation.created_at_unix_ms,
                });
                continue;
            };
            if matches!(
                operation.status,
                PendingOperationStatus::Pending | PendingOperationStatus::NeedsReconciliation
            ) {
                // Settlement at launch races every process the daemon is
                // starting - restored terminals, status polls - and each of
                // those briefly holds a copy of this lease between fork and
                // exec. Read without grace, that copy was "a live child" and
                // an operation that had in fact settled was handed to the
                // user to reconcile by hand. The grace is the same bound the
                // in-process path accepts, and costs nothing uncontended.
                self.settle_worktree_journal(&mut journal, CLEANUP_GRACE);
                reports.push(finish_worktree_journal(
                    store,
                    &journal,
                    &operation.payload,
                    operation.created_at_unix_ms,
                    &|_| {},
                ));
            } else {
                reports.push(self.guard_created_pr_checkout_report(
                    &journal,
                    journal.report(operation.created_at_unix_ms),
                ));
            }
        }
        Ok(reports)
    }
}

fn finish_worktree_journal(
    store: &impl WorktreeOperationStore,
    journal: &WorktreeJournal,
    prior: &serde_json::Value,
    created: i64,
    emit: &impl Fn(WorktreeProgressStage),
) -> WorktreeOperationReport {
    let mut report = journal.report(created);
    if let Err(error) = journal.persist(store, prior) {
        report.state = WorktreeOperationState::JournalWriteFailed;
        report.outcome = None;
        report.detail = format!("Journal settlement failed; durable recovery is required: {error}");
    }
    emit(WorktreeProgressStage::Finished);
    report
}

#[cfg(all(test, feature = "ui"))]
mod worktree_journal_tests {
    use super::*;
    use crate::model::BootId;

    struct Fixture {
        directory: tempfile::TempDir,
        store: StateStore,
        request: CreateWorktreeRequest,
        service: RepositoryService,
    }

    impl Fixture {
        fn new() -> Self {
            let directory = crate::test_fixture::tempdir().unwrap();
            let repository = directory.path().join("repo");
            fs::create_dir(&repository).unwrap();
            let git = |arguments: &[&str]| {
                let output = Command::new("git")
                    .arg("-C")
                    .arg(&repository)
                    .args(arguments)
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
            };
            git(&["init", "-b", "main"]);
            fs::write(repository.join("tracked.txt"), b"committed content\n").unwrap();
            git(&["add", "tracked.txt"]);
            git(&[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "--allow-empty",
                "-m",
                "base",
            ]);
            let store = StateStore::open(
                directory.path().join("state.sqlite"),
                BootId::new("journal-test-boot"),
            )
            .unwrap();
            let root = directory.path().join("managed");
            let request = CreateWorktreeRequest {
                resolution_warnings: Vec::new(),
                replaces_missing: false,
                setup_intent: None,
                repository,
                managed_root: root.clone(),
                managed_ignore_root: None,
                destination: root.join("feature"),
                branch: ValidatedBranchName::parse("feature").unwrap(),
                base: BaseRevision::LocalBranch(ValidatedBranchName::parse("main").unwrap()),
                track: false,
                operation_id: OperationId::new(),
            };
            Self {
                directory,
                store,
                request,
                service: RepositoryService::system("git"),
            }
        }

        /// The worktree at `path` as the app describes it before deleting it.
        fn removal(&self, path: &Path) -> RemovedWorktree {
            let cancellation = CancellationToken::new();
            let branch = self
                .service
                .list_worktrees(&self.request.repository, &cancellation)
                .unwrap()
                .into_iter()
                .find(|record| record.path == path)
                .unwrap()
                .branch;
            RemovedWorktree {
                common_dir: self
                    .service
                    .common_dir(&self.request.repository, &cancellation)
                    .unwrap(),
                admin_dir: self.service.git_dir(path, &cancellation).unwrap(),
                path: path.to_path_buf(),
                branch,
            }
        }

        /// The journal of the creation `id`.
        fn journal(&self, id: OperationId) -> WorktreeJournal {
            let operation = self
                .store
                .journaled_worktree_operations()
                .unwrap()
                .into_iter()
                .find(|operation| operation.id == id)
                .unwrap();
            serde_json::from_value(operation.payload).unwrap()
        }

        /// Whether the creation `id` still holds its identity.
        fn holds(&self, id: OperationId) -> bool {
            self.store
                .journaled_worktree_operations()
                .unwrap()
                .iter()
                .any(|operation| operation.id == id)
        }

        fn git(&self, arguments: &[&str]) -> String {
            let output = Command::new("git")
                .arg("-C")
                .arg(&self.request.repository)
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(arguments)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        }

        fn input(&self, name: &str) -> WorktreeInput {
            WorktreeInput {
                repository: self.request.repository.clone(),
                input: name.into(),
                base: String::new(),
                managed_directory: "worktrees/".into(),
                destination: String::new(),
                operation_id: OperationId::new(),
            }
        }

        fn resolve(&mut self, input: WorktreeInput) {
            self.request = self
                .service
                .resolve_worktree_request(&input, &CancellationToken::new())
                .unwrap();
        }

        fn add_remote(&self, name: &str, remote: &Fixture) {
            self.git(&[
                "remote",
                "add",
                name,
                remote.request.repository.to_str().unwrap(),
            ]);
        }

        fn prepare(&self) -> (WorktreeJournal, serde_json::Value) {
            let journal = self
                .service
                .prepare_worktree_journal(&self.request, 7, &CancellationToken::new())
                .unwrap();
            let payload = serde_json::to_value(&journal).unwrap();
            self.store
                .begin_operation(&PendingOperation {
                    id: self.request.operation_id,
                    entity_kind: "worktree_creation".into(),
                    entity_id: journal_identity(&journal.common_dir, &journal.request),
                    action: "create".into(),
                    base_generation: 7,
                    payload: payload.clone(),
                    status: PendingOperationStatus::Pending,
                    created_at_unix_ms: 1,
                    updated_at_unix_ms: 1,
                })
                .unwrap();
            (journal, payload)
        }

        fn run(&self, cancellation: &CancellationToken) -> WorktreeOperationReport {
            let (sender, _) = async_channel::bounded(8);
            self.service.create_worktree_journaled(
                &self.store,
                &self.request,
                7,
                cancellation,
                &sender,
            )
        }

        fn interrupted_locked_checkout(&self) -> (WorktreeJournal, crate::instance::OwnedLock) {
            let (mut journal, payload) = self.prepare();
            let lease = worktree_lease(&journal.lease_path, true).unwrap();
            let oid = self.git(&["rev-parse", "HEAD"]);
            journal.lease_identity = Some(lease_file_identity(&lease).unwrap());
            journal.state = WorktreeOperationState::Running;
            journal.effects_started = true;
            journal.base_oid = Some(oid.clone());
            journal.persist(&self.store, &payload).unwrap();

            fs::create_dir(&self.request.managed_root).unwrap();
            let mut command = self
                .service
                .create_worktree_command(&journal.request, &oid)
                .unwrap();
            command.inherited_lease = Some(inherited_worktree_lease(&lease).unwrap());
            self.service
                .run_checked(&command, &CancellationToken::new())
                .unwrap();
            (journal, lease)
        }

        fn lock_status(&self) -> WorktreeLockStatus {
            self.service
                .classify_worktree_lock(
                    &self.store,
                    &self.request.repository,
                    &self.request.destination,
                    &CancellationToken::new(),
                )
                .unwrap()
        }

        fn unlock_stale_lock(&self, id: OperationId) -> Result<(), RepositoryError> {
            self.service.unlock_stale_worktree(
                &self.store,
                &self.request.repository,
                &self.request.destination,
                id,
                &CancellationToken::new(),
            )
        }

        fn lock_marker(&self) -> PathBuf {
            self.service
                .git_dir(&self.request.destination, &CancellationToken::new())
                .unwrap()
                .join("locked")
        }
    }

    #[test]
    fn creation_lock_can_be_recovered_after_the_owner_and_its_child_exit() {
        let fixture = Fixture::new();
        let (journal, lease) = fixture.interrupted_locked_checkout();
        let id = fixture.request.operation_id;
        assert_eq!(fixture.lock_status(), WorktreeLockStatus::Active);
        assert!(fixture.unlock_stale_lock(id).is_err());

        let mut command = CommandSpec::new("/bin/sh").args(["-c", "read line"]);
        command.inherited_lease = Some(inherited_worktree_lease(&lease).unwrap());
        let mut child = command.to_command().stdin(Stdio::piped()).spawn().unwrap();
        drop(lease);
        let child_status = fixture.lock_status();
        let child_unlock = fixture.unlock_stale_lock(id);
        child.stdin.take().unwrap().write_all(b"exit\n").unwrap();
        assert!(child.wait().unwrap().success());
        assert_eq!(child_status, WorktreeLockStatus::Active);
        assert!(child_unlock.is_err());

        assert_eq!(fixture.lock_status(), WorktreeLockStatus::Stale(id));
        assert!(fixture.unlock_stale_lock(OperationId::new()).is_err());
        fixture.unlock_stale_lock(id).unwrap();
        assert_eq!(fixture.lock_status(), WorktreeLockStatus::Unlocked);
        assert_eq!(fixture.journal(id).state, WorktreeOperationState::Created);
        assert!(fixture.request.destination.join("tracked.txt").is_file());
        assert_eq!(
            fixture.git(&["rev-parse", "feature"]),
            journal.base_oid.unwrap()
        );
    }

    #[test]
    fn reconciled_creation_lock_can_be_recovered_without_replaying_creation() {
        let fixture = Fixture::new();
        let (mut journal, lease) = fixture.interrupted_locked_checkout();
        let id = fixture.request.operation_id;
        let operation = fixture
            .store
            .journaled_worktree_operation(id)
            .unwrap()
            .unwrap();
        journal.state = WorktreeOperationState::ReconcileRequired;
        journal.persist(&fixture.store, &operation.payload).unwrap();
        drop(lease);

        assert_eq!(fixture.lock_status(), WorktreeLockStatus::Unknown);
        let reports = fixture
            .service
            .rehydrate_worktree_operations(&fixture.store)
            .unwrap();
        assert_eq!(reports[0].state, WorktreeOperationState::Created);
        assert_eq!(fixture.lock_status(), WorktreeLockStatus::Stale(id));

        // The user may have edited the worktree since startup reconciliation.
        let edited = fixture.request.destination.join("tracked.txt");
        fs::write(&edited, "new work").unwrap();
        fixture.unlock_stale_lock(id).unwrap();
        assert_eq!(fixture.lock_status(), WorktreeLockStatus::Unlocked);
        assert_eq!(fs::read_to_string(edited).unwrap(), "new work");
    }

    #[test]
    fn missing_or_replaced_creation_lease_keeps_the_lock_unknown() {
        let fixture = Fixture::new();
        let (journal, lease) = fixture.interrupted_locked_checkout();
        let marker = fixture.lock_marker();
        let original = fs::read(&marker).unwrap();
        // Keep the original inode allocated so its identity cannot be recycled.
        fs::rename(
            &journal.lease_path,
            journal.lease_path.with_extension("old"),
        )
        .unwrap();
        assert_eq!(fixture.lock_status(), WorktreeLockStatus::Unknown);
        let replacement = worktree_lease(&journal.lease_path, true).unwrap();
        assert_eq!(fixture.lock_status(), WorktreeLockStatus::Unknown);
        drop(replacement);
        drop(lease);
        assert_eq!(fixture.lock_status(), WorktreeLockStatus::Unknown);
        assert!(
            fixture
                .unlock_stale_lock(fixture.request.operation_id)
                .is_err()
        );
        assert_eq!(fs::read(marker).unwrap(), original);
    }

    #[test]
    fn a_foreign_reason_or_unjournaled_operation_cannot_authorize_unlock() {
        let fixture = Fixture::new();
        let (_, lease) = fixture.interrupted_locked_checkout();
        drop(lease);
        let marker = fixture.lock_marker();
        let id = fixture.request.operation_id;
        assert_eq!(fixture.lock_status(), WorktreeLockStatus::Stale(id));
        let unknown = format!("cagents:{}", OperationId::new());
        for (reason, status) in [
            (unknown.as_str(), WorktreeLockStatus::Unknown),
            ("manual maintenance", WorktreeLockStatus::Foreign),
        ] {
            fs::write(&marker, reason).unwrap();
            assert_eq!(fixture.lock_status(), status);
            assert!(fixture.unlock_stale_lock(id).is_err());
            assert_eq!(fs::read_to_string(&marker).unwrap(), reason);
        }
    }

    #[test]
    fn an_unlocked_creation_does_not_own_a_new_lock() {
        for recover in [false, true] {
            let fixture = Fixture::new();
            let id = fixture.request.operation_id;
            if recover {
                let (_, lease) = fixture.interrupted_locked_checkout();
                drop(lease);
                fixture.unlock_stale_lock(id).unwrap();
            } else {
                let report = fixture.run(&CancellationToken::new());
                assert_eq!(report.state, WorktreeOperationState::Created);
            }
            fixture.git(&[
                "worktree",
                "lock",
                "--reason",
                &format!("cagents:{id}"),
                fixture.request.destination.to_str().unwrap(),
            ]);

            assert_eq!(fixture.lock_status(), WorktreeLockStatus::Unknown);
            assert!(fixture.unlock_stale_lock(id).is_err());
            assert!(fixture.lock_marker().is_file());
        }
    }

    /// Deleting a created worktree in the app frees its identity, so the same
    /// worktree can be created again on the branch the deletion kept (#269).
    #[test]
    fn a_deleted_worktree_can_be_created_again_on_its_kept_branch() {
        let mut fixture = Fixture::new();
        fixture.resolve(fixture.input("foo"));
        let report = fixture.run(&CancellationToken::new());
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        let destination = fixture.request.destination.clone();
        let removed = fixture.removal(&destination);
        fixture.git(&["worktree", "remove", destination.to_str().unwrap()]);

        release_deleted_worktree_creations(&fixture.store, &removed).unwrap();
        assert!(
            !fixture.holds(report.operation_id),
            "the applied creation still holds its identity"
        );

        fixture.resolve(fixture.input("foo"));
        assert_eq!(
            fixture.request.base,
            BaseRevision::LocalBranch(ValidatedBranchName::parse("foo").unwrap()),
            "the kept branch is checked out as it is"
        );
        let report = fixture.run(&CancellationToken::new());
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        assert!(destination.join("tracked.txt").is_file());
    }

    /// A worktree whose folder was deleted without Git is still registered
    /// there, holding its branch. Recreating it in the same folder takes that
    /// registration over, while another folder for the branch still refuses.
    #[test]
    fn a_worktree_deleted_without_git_can_be_created_again_where_it_was() {
        let mut fixture = Fixture::new();
        fixture.resolve(fixture.input("foo"));
        let report = fixture.run(&CancellationToken::new());
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        let destination = fixture.request.destination.clone();
        fs::remove_dir_all(&destination).unwrap();

        let mut elsewhere = fixture.input("foo");
        elsewhere.destination = destination
            .with_file_name("foo-elsewhere")
            .display()
            .to_string();
        let error = fixture
            .service
            .resolve_worktree_request(&elsewhere, &CancellationToken::new())
            .unwrap_err();
        assert!(error.to_string().contains("already checked out"), "{error}");

        let mut again = fixture.input("foo");
        again.destination = destination.display().to_string();
        fixture.resolve(again);
        assert!(fixture.request.replaces_missing);
        let report = fixture.run(&CancellationToken::new());
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        assert!(destination.join("tracked.txt").is_file());
    }

    #[test]
    fn a_rejected_worktree_recreation_preserves_the_original_journal() {
        let mut fixture = Fixture::new();
        fixture.resolve(fixture.input("foo"));
        let original = fixture.run(&CancellationToken::new());
        assert_eq!(
            original.state,
            WorktreeOperationState::Created,
            "{original:?}"
        );
        let destination = fixture.request.destination.clone();
        fs::remove_dir_all(&destination).unwrap();

        fixture.resolve(fixture.input("bar"));
        fixture.prepare();
        let another_operation = fixture.request.operation_id;

        let mut recreate = fixture.input("foo");
        recreate.destination = destination.display().to_string();
        fixture.resolve(recreate);
        assert!(fixture.request.replaces_missing);
        let replacement_id = fixture.request.operation_id;

        fixture.request.operation_id = another_operation;
        let rejected = fixture.run(&CancellationToken::new());
        assert_eq!(
            rejected.state,
            WorktreeOperationState::JournalWriteFailed,
            "{rejected:?}"
        );
        assert!(fixture.holds(original.operation_id));
        assert!(fixture.holds(another_operation));
        assert!(!destination.exists());

        fixture.request.operation_id = original.operation_id;
        let replay = fixture.run(&CancellationToken::new());
        assert_eq!(
            replay.state,
            WorktreeOperationState::LeaseConflict,
            "{replay:?}"
        );
        assert!(fixture.holds(original.operation_id));
        assert!(!destination.exists());

        fixture.request.operation_id = replacement_id;
        let recreated = fixture.run(&CancellationToken::new());
        assert_eq!(
            recreated.state,
            WorktreeOperationState::Created,
            "{recreated:?}"
        );
        assert!(!fixture.holds(original.operation_id));
        assert!(fixture.holds(another_operation));
        assert!(destination.join("tracked.txt").is_file());
    }

    /// Only the creation that made the deleted worktree is released: not one
    /// of another repository, nor one whose worktree was moved away from the
    /// deleted path and is still live, while one moved and then deleted is.
    #[test]
    fn a_deletion_releases_only_the_creation_of_the_worktree_it_removed() {
        let mut fixture = Fixture::new();
        fixture.resolve(fixture.input("foo"));
        let doomed = fixture.run(&CancellationToken::new());
        assert_eq!(doomed.state, WorktreeOperationState::Created, "{doomed:?}");
        let destination = fixture.request.destination.clone();
        fixture.resolve(fixture.input("bar"));
        let moved = fixture.run(&CancellationToken::new());
        assert_eq!(moved.state, WorktreeOperationState::Created, "{moved:?}");
        let moved_from = fixture.request.destination.clone();

        let mut other_repository = fixture.removal(&destination);
        other_repository.common_dir = PathBuf::from("/elsewhere/.git");
        release_deleted_worktree_creations(&fixture.store, &other_repository).unwrap();
        assert!(
            fixture.holds(doomed.operation_id),
            "another repository's deletion released this creation"
        );

        // `bar` is moved outside the app, and another worktree takes its old
        // path. Deleting that one leaves the live `bar`'s identity alone.
        let moved_to = moved_from.with_file_name("moved");
        fixture.git(&[
            "worktree",
            "move",
            moved_from.to_str().unwrap(),
            moved_to.to_str().unwrap(),
        ]);
        fixture.git(&[
            "worktree",
            "add",
            "-b",
            "squatter",
            moved_from.to_str().unwrap(),
        ]);
        let squatter = fixture.removal(&moved_from);
        fixture.git(&["worktree", "remove", moved_from.to_str().unwrap()]);
        release_deleted_worktree_creations(&fixture.store, &squatter).unwrap();
        assert!(
            fixture.holds(moved.operation_id),
            "deleting the worktree at its old path released the live creation"
        );

        let removed = fixture.removal(&destination);
        fixture.git(&["worktree", "remove", destination.to_str().unwrap()]);
        release_deleted_worktree_creations(&fixture.store, &removed).unwrap();
        assert!(!fixture.holds(doomed.operation_id));
        assert!(fixture.holds(moved.operation_id));

        let removed = fixture.removal(&moved_to);
        fixture.git(&["worktree", "remove", moved_to.to_str().unwrap()]);
        release_deleted_worktree_creations(&fixture.store, &removed).unwrap();
        assert!(
            !fixture.holds(moved.operation_id),
            "deleting the moved worktree kept its creation's identity"
        );
    }

    /// A creation journaled before administrative directories were recorded
    /// is the removed worktree's only at the same path on the same branch.
    #[test]
    fn a_creation_without_its_admin_dir_is_matched_by_path_and_branch() {
        let mut fixture = Fixture::new();
        fixture.resolve(fixture.input("foo"));
        let report = fixture.run(&CancellationToken::new());
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        let destination = fixture.request.destination.clone();
        let mut journal = fixture.journal(report.operation_id);
        let removed = fixture.removal(&destination);
        assert_eq!(journal.admin_dir.as_ref(), Some(&removed.admin_dir));

        journal.admin_dir = None;
        assert!(journal.created(&removed));
        let mut elsewhere = removed.clone();
        elsewhere.admin_dir = PathBuf::from("/nonexistent");
        elsewhere.branch = Some("refs/heads/squatter".into());
        assert!(
            !journal.created(&elsewhere),
            "another branch at the same path was taken for this creation"
        );
    }

    #[test]
    fn creation_from_project_common_directory_keeps_project_identity() {
        let mut fixture = Fixture::new();
        let root = fixture.request.repository.clone();
        let common = root.join(".git");
        let mut input = fixture.input("feature/from-sidebar");
        input.repository = common.clone();
        fixture.resolve(input);
        assert_eq!(fixture.request.repository, common);
        assert_eq!(fixture.request.managed_root, root.join("worktrees"));
        let report = fixture.run(&CancellationToken::new());
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        assert_eq!(
            fs::read_to_string(fixture.request.destination.join("tracked.txt")).unwrap(),
            fs::read_to_string(root.join("tracked.txt")).unwrap(),
        );
    }

    #[test]
    fn managed_directory_can_create_a_sibling_worktree() {
        let mut fixture = Fixture::new();
        let mut input = fixture.input("feature/sibling");
        input.managed_directory = "../managed trees/".into();
        fixture.resolve(input);
        let expected = fixture
            .request
            .repository
            .parent()
            .unwrap()
            .join("managed trees");
        assert_eq!(fixture.request.managed_root, expected);
        let report = fixture.run(&CancellationToken::new());
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        assert_eq!(
            fs::read_to_string(fixture.request.destination.join("tracked.txt")).unwrap(),
            fs::read_to_string(fixture.request.repository.join("tracked.txt")).unwrap(),
        );
    }

    #[test]
    fn a_new_worktree_uses_the_checked_out_branch_when_nothing_advertises_a_default() {
        let mut fixture = Fixture::new();
        fixture.git(&["switch", "-c", "develop"]);
        fixture.resolve(fixture.input("feature/from-develop"));
        assert!(
            matches!(
                &fixture.request.base,
                BaseRevision::LocalBranch(branch) if branch.as_str() == "develop"
            ),
            "a local branch named main must not win over the checked-out branch: {:?}",
            fixture.request.base
        );

        fixture.git(&["switch", "--detach"]);
        fixture.resolve(fixture.input("feature/from-detached"));
        assert!(
            matches!(&fixture.request.base, BaseRevision::ObjectId(_)),
            "a detached HEAD must not fall back to a guessed branch name: {:?}",
            fixture.request.base
        );
    }

    #[test]
    fn offline_creation_uses_last_fetched_remote_default_and_hides_managed_trees() {
        let mut fixture = Fixture::new();
        let remote = Fixture::new();
        remote.git(&["commit", "--allow-empty", "-m", "remote advanced"]);
        let bare = fixture.directory.path().join("bare.git");
        fixture.git(&[
            "clone",
            "--bare",
            remote.request.repository.to_str().unwrap(),
            bare.to_str().unwrap(),
        ]);
        fixture.git(&["remote", "add", "origin", bare.to_str().unwrap()]);
        fixture.git(&["fetch", "origin"]);
        fixture.git(&[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ]);
        let cached = fixture.git(&["rev-parse", "origin/main"]);
        // An unreachable remote represents both offline and expired-credential
        // operation: creating local history must never try authentication.
        fixture.git(&[
            "remote",
            "set-url",
            "origin",
            "/nonexistent/cagents-offline-remote.git",
        ]);
        let mut input = fixture.input("offline/new");
        input.managed_directory.clear();
        fixture.resolve(input);
        assert!(
            matches!(&fixture.request.base, BaseRevision::RemoteRef(reference) if reference == "refs/remotes/origin/main")
        );
        assert_eq!(
            fixture.request.managed_root,
            fixture.request.repository.join(".worktrees")
        );
        let report = fixture.run(&CancellationToken::new());
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        assert_eq!(fixture.git(&["rev-parse", "offline/new"]), cached);
        assert!(fixture.git(&["status", "--porcelain", "-uall"]).is_empty());
    }

    #[test]
    fn plain_name_tracks_an_unfetched_remote_branch_and_reports_an_unreachable_remote() {
        let mut fixture = Fixture::new();
        let remote = Fixture::new();
        remote.git(&["switch", "-c", "colleague"]);
        remote.git(&["commit", "--allow-empty", "-m", "colleague work"]);
        // Never fetched: no remote-tracking ref names `colleague`.
        fixture.add_remote("origin", &remote);
        fixture.resolve(fixture.input("colleague"));
        assert!(fixture.request.track, "{:?}", fixture.request);
        assert!(fixture.request.resolution_warnings.is_empty());
        let report = fixture.run(&CancellationToken::new());
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        assert_eq!(
            fixture.git(&["rev-parse", "colleague"]),
            remote.git(&["rev-parse", "colleague"])
        );
        assert_eq!(
            fixture.git(&["config", "branch.colleague.remote"]),
            "origin"
        );

        let mut offline = Fixture::new();
        offline.git(&[
            "remote",
            "add",
            "origin",
            "/nonexistent/cagents-offline-remote.git",
        ]);
        let head = offline.git(&["rev-parse", "HEAD"]);
        offline.resolve(offline.input("solo"));
        assert!(!offline.request.track);
        let report = offline.run(&CancellationToken::new());
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        assert_eq!(offline.git(&["rev-parse", "solo"]), head);
        assert!(
            matches!(&report.outcome, Some(WorktreeCreationOutcome::Created { warnings, .. })
                if warnings.len() == 1
                    && warnings[0].message
                        == "Could not check origin for an existing solo; created a new local branch"),
            "{report:?}"
        );
    }

    #[test]
    fn explicit_remote_creation_follows_force_push_without_overwriting_local_history() {
        let mut fixture = Fixture::new();
        let remote = Fixture::new();
        let base = remote.git(&["rev-parse", "HEAD"]);
        remote.git(&["switch", "-c", "topic"]);
        remote.git(&["commit", "--allow-empty", "-m", "old remote tip"]);
        let bare = fixture.directory.path().join("bare.git");
        fixture.git(&[
            "clone",
            "--bare",
            remote.request.repository.to_str().unwrap(),
            bare.to_str().unwrap(),
        ]);
        fixture.git(&["remote", "add", "origin", bare.to_str().unwrap()]);
        fixture.git(&["fetch", "origin"]);
        let old = fixture.git(&["rev-parse", "origin/topic"]);
        remote.git(&["reset", "--hard", &base]);
        remote.git(&["commit", "--allow-empty", "-m", "rewritten remote tip"]);
        remote.git(&["push", "--force", bare.to_str().unwrap(), "topic"]);
        fixture.resolve(fixture.input("origin/topic"));
        let report = fixture.run(&CancellationToken::new());
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        assert_ne!(fixture.git(&["rev-parse", "topic"]), old);
        assert_eq!(
            fixture.git(&["rev-parse", "topic"]),
            remote.git(&["rev-parse", "topic"])
        );
        assert_eq!(fixture.git(&["config", "branch.topic.remote"]), "origin");
    }

    #[test]
    fn uncached_remote_branch_fetch_allows_successful_transfers_longer_than_discovery_timeout() {
        use std::os::unix::fs::PermissionsExt;
        let mut fixture = Fixture::new();
        let remote = Fixture::new();
        remote.git(&["branch", "topic"]);
        let bare = fixture.directory.path().join("bare.git");
        fixture.git(&[
            "clone",
            "--bare",
            remote.request.repository.to_str().unwrap(),
            bare.to_str().unwrap(),
        ]);
        fixture.git(&["remote", "add", "origin", bare.to_str().unwrap()]);
        let upload_pack = fixture.directory.path().join("slow-upload-pack");
        fs::write(
            &upload_pack,
            "#!/bin/sh\ntouch \"$0.ran\"\nsleep 4\nexec git-upload-pack \"$@\"\n",
        )
        .unwrap();
        fs::set_permissions(&upload_pack, fs::Permissions::from_mode(0o755)).unwrap();
        fixture.git(&[
            "config",
            "remote.origin.uploadpack",
            upload_pack.to_str().unwrap(),
        ]);
        fixture.resolve(fixture.input("origin/topic"));
        let report = fixture.run(&CancellationToken::new());
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        assert!(upload_pack.with_file_name("slow-upload-pack.ran").exists());
        assert_eq!(
            fixture.git(&["rev-parse", "topic"]),
            remote.git(&["rev-parse", "topic"])
        );
    }

    /// The refresh names the one tracking ref the creation reads. A remote
    /// whose configuration routes its branches to more than one place must not
    /// have those other refs rewritten by a fetch the user never ran.
    #[test]
    fn remote_branch_refresh_writes_only_the_tracking_ref_it_names() {
        let mut fixture = Fixture::new();
        let remote = Fixture::new();
        remote.git(&["branch", "topic"]);
        fixture.add_remote("origin", &remote);
        fixture.git(&[
            "config",
            "--add",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/mirror/*",
        ]);
        fixture.resolve(fixture.input("origin/topic"));
        let report = fixture.run(&CancellationToken::new());
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        assert_eq!(
            fixture.git(&["rev-parse", "refs/remotes/origin/topic"]),
            remote.git(&["rev-parse", "topic"])
        );
        assert_eq!(
            fixture.git(&[
                "for-each-ref",
                "--format=%(refname)",
                "refs/remotes/mirror/"
            ]),
            ""
        );
    }

    #[test]
    fn unavailable_remote_branch_refresh_falls_back_to_cached_ref_with_warning() {
        let mut fixture = Fixture::new();
        let remote = Fixture::new();
        remote.git(&["branch", "topic"]);
        fixture.add_remote("origin", &remote);
        fixture.git(&["fetch", "origin"]);
        let cached = fixture.git(&["rev-parse", "origin/topic"]);
        fixture.git(&[
            "remote",
            "set-url",
            "origin",
            "/nonexistent/cagents-offline-remote.git",
        ]);
        fixture.resolve(fixture.input("origin/topic"));
        let report = fixture.run(&CancellationToken::new());
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        assert!(
            report
                .detail
                .contains("using cached refs/remotes/origin/topic"),
            "{report:?}"
        );
        assert_eq!(fixture.git(&["rev-parse", "topic"]), cached);
        assert!(
            matches!(&report.outcome, Some(WorktreeCreationOutcome::Created {warnings, ..})
                if warnings.len() == 1
                    && warnings[0].message
                        == "Could not refresh refs/remotes/origin/topic; created from its last fetched commit")
        );
    }

    #[test]
    fn cached_remote_resolution_preserves_configured_remote_names_containing_slashes() {
        let mut fixture = Fixture::new();
        let remote = Fixture::new();
        remote.git(&["branch", "topic"]);
        fixture.add_remote("team/nested", &remote);
        fixture.git(&["fetch", "team/nested"]);
        fixture.resolve(fixture.input("topic"));
        assert!(
            matches!(&fixture.request.base, BaseRevision::RemoteRef(reference) if reference == "refs/remotes/team/nested/topic")
        );
        assert_eq!(
            fixture.run(&CancellationToken::new()).state,
            WorktreeOperationState::Created
        );
        assert_eq!(
            fixture.git(&["config", "branch.topic.remote"]),
            "team/nested"
        );
        // The created local `topic` now takes precedence over the shorthand,
        // so name the remote explicitly: its slash must not split it as
        // remote `team`, branch `nested/topic`.
        let mut input = fixture.input("from-cached-topic");
        input.base = "team/nested/topic".into();
        fixture.resolve(input);
        assert!(
            matches!(&fixture.request.base, BaseRevision::RemoteRef(reference) if reference == "refs/remotes/team/nested/topic")
        );
    }

    #[test]
    fn explicit_tag_base_resolves_to_its_commit_without_remote_lookup() {
        let mut fixture = Fixture::new();
        let original = fixture.git(&["rev-parse", "HEAD"]);
        fixture.git(&["tag", "-a", "v1", "-m", "release"]);
        fixture.git(&["commit", "--allow-empty", "-m", "later work"]);
        let mut input = fixture.input("from-tag");
        input.base = "v1".into();
        fixture.resolve(input);
        assert!(matches!(&fixture.request.base, BaseRevision::ObjectId(oid) if oid == &original));
        assert_eq!(
            fixture.run(&CancellationToken::new()).state,
            WorktreeOperationState::Created
        );
        assert_eq!(fixture.git(&["rev-parse", "from-tag"]), original);
    }

    #[test]
    fn qualified_remote_bases_keep_their_namespace_and_missing_cache_policy() {
        struct RecordingFetch(Arc<std::sync::atomic::AtomicUsize>);
        impl ProcessExecutor for RecordingFetch {
            fn execute(
                &self,
                command: &CommandSpec,
                token: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                if command.arguments.iter().any(|argument| argument == "fetch") {
                    self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                SystemProcessExecutor.execute(command, token)
            }
        }

        for cached in [true, false] {
            let mut fixture = Fixture::new();
            let original = fixture.git(&["rev-parse", "HEAD"]);
            fixture.git(&["commit", "--allow-empty", "-m", "decoy"]);
            let decoy = fixture.git(&["rev-parse", "HEAD"]);
            assert_ne!(original, decoy);
            let unavailable = fixture.directory.path().join("unavailable.git");
            fixture.git(&["remote", "add", "origin", unavailable.to_str().unwrap()]);
            for reference in [
                "refs/tags/refs/remotes/origin/topic",
                "refs/heads/refs/remotes/origin/topic",
                "refs/tags/refs/remotes/unconfigured/topic",
                "refs/heads/refs/remotes/unconfigured/topic",
            ] {
                fixture.git(&["update-ref", reference, &decoy]);
            }
            if cached {
                fixture.git(&["update-ref", "refs/remotes/origin/topic", &original]);
            }
            let repository = fixture.request.repository.clone();
            let index = fs::read(repository.join(".git/index")).unwrap();
            let tracked = fs::read(repository.join("tracked.txt")).unwrap();
            let fetches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let service = RepositoryService::new("git", Arc::new(RecordingFetch(fetches.clone())));
            let cancellation = CancellationToken::new();
            let mut input = fixture.input("from-qualified-remote");
            input.base = "refs/remotes/origin/topic".into();
            fixture.request = service
                .resolve_worktree_request(&input, &cancellation)
                .unwrap();
            assert_eq!(
                fixture.request.base,
                BaseRevision::remote_ref("refs/remotes/origin/topic").unwrap(),
                "qualified remote identity must survive both tag and local-branch decoys"
            );
            assert!(!fixture.request.track);
            let (sender, _) = async_channel::bounded(8);
            let report = service.create_worktree_journaled(
                &fixture.store,
                &fixture.request,
                7,
                &cancellation,
                &sender,
            );
            if cached {
                assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
                assert_eq!(
                    fixture.git(&["rev-parse", "from-qualified-remote"]),
                    original
                );
                assert_eq!(fetches.load(std::sync::atomic::Ordering::SeqCst), 0);
            } else {
                assert_eq!(
                    report.state,
                    WorktreeOperationState::NotCreated,
                    "{report:?}"
                );
                assert!(matches!(
                    report.outcome,
                    Some(WorktreeCreationOutcome::NotCreated { .. })
                ));
                assert_eq!(fetches.load(std::sync::atomic::Ordering::SeqCst), 1);
                assert!(!fixture.request.destination.exists());
                assert_eq!(
                    fixture.git(&[
                        "for-each-ref",
                        "--format=%(refname)",
                        "refs/heads/from-qualified-remote"
                    ]),
                    ""
                );
                let recovered = service
                    .rehydrate_worktree_operations(&fixture.store)
                    .unwrap();
                assert_eq!(recovered.len(), 1);
                assert_eq!(recovered[0].state, WorktreeOperationState::NotCreated);
                assert_eq!(
                    recovered[0].request.as_ref().unwrap().base,
                    fixture.request.base
                );
            }
            let mut unknown = fixture.input("from-unconfigured");
            unknown.base = "refs/remotes/unconfigured/topic".into();
            assert!(matches!(
                service.resolve_worktree_request(&unknown, &cancellation),
                Err(RepositoryError::Validation(ValidationError::InvalidBase(_)))
            ));
            assert_eq!(fixture.git(&["rev-parse", "HEAD"]), decoy);
            assert_eq!(fs::read(repository.join(".git/index")).unwrap(), index);
            assert_eq!(fs::read(repository.join("tracked.txt")).unwrap(), tracked);
            assert_eq!(
                fixture.git(&[
                    "show-ref",
                    "--verify",
                    "--hash",
                    "refs/tags/refs/remotes/origin/topic"
                ]),
                decoy
            );
            assert_eq!(
                fixture.git(&[
                    "show-ref",
                    "--verify",
                    "--hash",
                    "refs/heads/refs/remotes/origin/topic"
                ]),
                decoy
            );
        }
    }

    #[test]
    fn qualified_tags_are_exact_and_shorthand_keeps_local_tag_remote_precedence() {
        for annotated in [false, true] {
            let mut fixture = Fixture::new();
            let tagged = fixture.git(&["rev-parse", "HEAD"]);
            if annotated {
                fixture.git(&["tag", "-a", "refs/remotes/origin/topic", "-m", "release"]);
            } else {
                fixture.git(&["tag", "refs/remotes/origin/topic"]);
            }
            fixture.git(&["tag", "origin/topic"]);
            fixture.git(&["commit", "--allow-empty", "-m", "local branch"]);
            let local = fixture.git(&["rev-parse", "HEAD"]);
            assert_ne!(local, tagged);
            let unavailable = fixture.directory.path().join("unavailable.git");
            fixture.git(&["remote", "add", "origin", unavailable.to_str().unwrap()]);
            fixture.git(&["update-ref", "refs/remotes/origin/topic", &local]);
            fixture.git(&["update-ref", "refs/heads/origin/topic", &local]);
            fixture.git(&[
                "update-ref",
                "refs/heads/refs/tags/refs/remotes/origin/topic",
                &local,
            ]);
            let mut input = fixture.input("from-qualified-tag");
            input.base = "refs/tags/refs/remotes/origin/topic".into();
            fixture.resolve(input.clone());
            assert_eq!(
                fixture.request.base,
                BaseRevision::object_id(tagged.clone()).unwrap()
            );
            assert!(!fixture.request.track);
            let report = fixture.run(&CancellationToken::new());
            assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
            assert_eq!(fixture.git(&["rev-parse", "from-qualified-tag"]), tagged);

            input.input = "shorthand".into();
            input.base = "origin/topic".into();
            let resolve = |input: &WorktreeInput| {
                fixture
                    .service
                    .resolve_worktree_request(input, &CancellationToken::new())
            };
            assert_eq!(
                resolve(&input).unwrap().base,
                BaseRevision::LocalBranch(ValidatedBranchName::parse("origin/topic").unwrap())
            );
            fixture.git(&["update-ref", "-d", "refs/heads/origin/topic"]);
            assert_eq!(
                resolve(&input).unwrap().base,
                BaseRevision::object_id(tagged.clone()).unwrap()
            );
            fixture.git(&["update-ref", "-d", "refs/tags/origin/topic"]);
            fixture.git(&["update-ref", "refs/tags/refs/tags/origin/topic", &tagged]);
            assert_eq!(
                resolve(&input).unwrap().base,
                BaseRevision::remote_ref("refs/remotes/origin/topic").unwrap()
            );
            input.base = "refs/remotes/origin/topic".into();
            assert_eq!(
                resolve(&input).unwrap().base,
                BaseRevision::remote_ref("refs/remotes/origin/topic").unwrap()
            );

            input.base = "refs/tags/refs/remotes/origin/topic".into();
            fixture.git(&["update-ref", "-d", &input.base]);
            let nested = format!("refs/tags/{}", input.base);
            fixture.git(&["update-ref", &nested, &local]);
            assert!(matches!(
                resolve(&input),
                Err(RepositoryError::Validation(ValidationError::InvalidBase(_)))
            ));
            assert_eq!(
                fixture.git(&["show-ref", "--verify", "--hash", &nested]),
                local
            );
            assert_eq!(fixture.git(&["rev-parse", "HEAD"]), local);
            assert!(
                !fixture
                    .request
                    .repository
                    .join("worktrees/shorthand")
                    .exists()
            );
        }
    }

    #[test]
    fn intelligent_creation_uses_cached_default_branch_and_keeps_source_changes() {
        let mut fixture = Fixture::new();
        let remote = Fixture::new();
        remote.git(&["commit", "--allow-empty", "-m", "remote default advanced"]);
        fixture.add_remote("origin", &remote);
        fixture.git(&["fetch", "origin"]);
        fs::write(
            fixture.request.repository.join("tracked.txt"),
            "local dirty content",
        )
        .unwrap();
        fixture.resolve(fixture.input("feature/new"));
        let report = fixture.run(&CancellationToken::new());
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        assert_eq!(
            fixture.git(&["rev-parse", "feature/new"]),
            remote.git(&["rev-parse", "main"])
        );
        assert_eq!(
            fs::read_to_string(fixture.request.repository.join("tracked.txt")).unwrap(),
            "local dirty content"
        );
        // A branch named with a slash lives under the directory its prefix
        // names, so `feature/new` is next to `feature/other` rather than
        // beside every other branch with the separator escaped.
        assert_eq!(
            fixture.request.destination,
            fixture.request.repository.join("worktrees/feature/new")
        );
        assert_eq!(
            fixture.git(&[
                "for-each-ref",
                "--format=%(upstream)",
                "refs/heads/feature/new"
            ]),
            ""
        );
    }

    #[test]
    fn intelligent_creation_keeps_local_branch_without_refreshing_upstream() {
        let mut fixture = Fixture::new();
        let remote = Fixture::new();
        remote.git(&["branch", "topic"]);
        fixture.add_remote("origin", &remote);
        fixture.git(&["fetch", "origin"]);
        fixture.git(&["branch", "--track", "topic", "origin/topic"]);
        remote.git(&["switch", "topic"]);
        let cached = fixture.git(&["rev-parse", "topic"]);
        remote.git(&["commit", "--allow-empty", "-m", "new upstream work"]);
        fixture.resolve(fixture.input("topic"));
        let report = fixture.run(&CancellationToken::new());
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        assert_eq!(fixture.git(&["rev-parse", "topic"]), cached);
        assert_eq!(fixture.git(&["rev-parse", "topic@{upstream}"]), cached);
    }

    #[test]
    fn intelligent_creation_preserves_ahead_branch_and_rejects_divergence() {
        let mut fixture = Fixture::new();
        let remote = Fixture::new();
        remote.git(&["branch", "topic"]);
        fixture.add_remote("origin", &remote);
        fixture.git(&["fetch", "origin"]);
        fixture.git(&["switch", "-c", "topic", "--track", "origin/topic"]);
        fixture.git(&["commit", "--allow-empty", "-m", "local work"]);
        let local = fixture.git(&["rev-parse", "topic"]);
        fixture.git(&["switch", "main"]);
        fixture.resolve(fixture.input("topic"));
        let report = fixture.run(&CancellationToken::new());
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        assert_eq!(fixture.git(&["rev-parse", "topic"]), local);
        fixture.git(&[
            "worktree",
            "remove",
            fixture.request.destination.to_str().unwrap(),
        ]);
        remote.git(&["switch", "topic"]);
        remote.git(&["commit", "--allow-empty", "-m", "different remote work"]);
        fixture.resolve(fixture.input("topic"));
        assert_eq!(
            fixture.run(&CancellationToken::new()).state,
            WorktreeOperationState::LeaseConflict
        );
        // Removing a created worktree outside the app does not release its
        // replay-proof identity; only a deletion the user asked the app for does.
        // A distinct destination permits an independent divergence attempt.
        let mut input = fixture.input("origin/topic");
        input.destination = "worktrees/topic-diverged".into();
        fixture.resolve(input);
        let report = fixture.run(&CancellationToken::new());
        assert_eq!(
            report.state,
            WorktreeOperationState::NotCreated,
            "{report:?}"
        );
        assert!(report.detail.contains("diverged"), "{report:?}");
        assert_eq!(fixture.git(&["rev-parse", "topic"]), local);
        assert!(!fixture.request.destination.exists());
    }

    #[test]
    fn intelligent_creation_rejects_checked_out_dirty_branch_without_reset() {
        let mut fixture = Fixture::new();
        fixture.git(&["branch", "topic"]);
        fixture.resolve(fixture.input("topic"));
        // A checkout after resolution must also be caught by the journaled service.
        fixture.git(&["switch", "topic"]);
        let before = fixture.git(&["rev-parse", "topic"]);
        fs::write(
            fixture.request.repository.join("tracked.txt"),
            "unsaved work",
        )
        .unwrap();
        let report = fixture.run(&CancellationToken::new());
        assert_eq!(
            report.state,
            WorktreeOperationState::NotCreated,
            "{report:?}"
        );
        assert!(report.detail.contains("already checked out"), "{report:?}");
        assert_eq!(fixture.git(&["rev-parse", "topic"]), before);
        assert_eq!(
            fs::read_to_string(fixture.request.repository.join("tracked.txt")).unwrap(),
            "unsaved work"
        );
        assert!(!fixture.request.destination.exists());
    }

    #[test]
    fn intelligent_creation_disambiguates_remotes_before_fetching() {
        let mut fixture = Fixture::new();
        let first = Fixture::new();
        let second = Fixture::new();
        first.git(&["branch", "topic"]);
        second.git(&["branch", "topic"]);
        second.git(&["switch", "topic"]);
        second.git(&["commit", "--allow-empty", "-m", "second remote"]);
        fixture.add_remote("first", &first);
        fixture.add_remote("second", &second);
        fixture.git(&["fetch", "first"]);
        fixture.git(&["fetch", "second"]);
        let error = fixture
            .service
            .resolve_worktree_request(&fixture.input("topic"), &CancellationToken::new())
            .unwrap_err();
        assert!(error.to_string().contains("first/topic"));
        assert!(error.to_string().contains("second/topic"));
        fixture.resolve(fixture.input("second/topic"));
        let report = fixture.run(&CancellationToken::new());
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        assert_eq!(
            fixture.git(&["rev-parse", "topic"]),
            second.git(&["rev-parse", "topic"])
        );
        assert_eq!(fixture.git(&["config", "branch.topic.remote"]), "second");
    }

    #[test]
    fn intelligent_creation_accepts_linear_and_safe_managed_path_overrides() {
        let mut fixture = Fixture::new();
        let mut input =
            fixture.input("https://linear.app/team/issue/APP-42/fix-worktree-paths?view=all");
        input.managed_directory = fixture
            .directory
            .path()
            .join("absolute managed")
            .to_str()
            .unwrap()
            .into();
        fixture.resolve(input);
        let report = fixture.run(&CancellationToken::new());
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        assert_eq!(
            fixture.git(&["rev-parse", "APP-42-fix-worktree-paths"]),
            fixture.git(&["rev-parse", "main"])
        );
        let mut input = fixture.input("APP-43");
        input.destination = "custom destination/ticket".into();
        input.base = "main".into();
        fixture.resolve(input);
        let report = fixture.run(&CancellationToken::new());
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        assert_eq!(
            fixture.request.destination,
            fixture.request.repository.join("custom destination/ticket")
        );
        assert_eq!(
            fixture.git(&["rev-parse", "APP-43"]),
            fixture.git(&["rev-parse", "main"])
        );
        let mut input = fixture.input("APP-44");
        input.destination = fixture.request.destination.to_str().unwrap().into();
        assert!(matches!(
            fixture
                .service
                .resolve_worktree_request(&input, &CancellationToken::new()),
            Err(RepositoryError::Validation(
                ValidationError::DestinationOccupied
            ))
        ));
        input.destination = "../escape".into();
        assert!(
            fixture
                .service
                .resolve_worktree_request(&input, &CancellationToken::new())
                .is_err()
        );
        assert_ne!(
            branch_destination_component("a/b"),
            branch_destination_component("a%2Fb")
        );
        assert_eq!(
            branch_destination_component("developer/team-123-fix"),
            Path::new("developer").join("team-123-fix")
        );
        assert_eq!(
            branch_destination_component("release/v1.2"),
            Path::new("release").join("v1.2")
        );
        assert_eq!(
            branch_destination_component("odd name"),
            PathBuf::from("odd%20name")
        );
        // Git refuses these, and the fallback refuses them again so a
        // destination can never climb out of the managed root.
        assert_eq!(
            branch_destination_component("a//b"),
            PathBuf::from("a%2F%2Fb")
        );
        assert_eq!(
            branch_destination_component("a/../b"),
            PathBuf::from("a%2F%2E%2E%2Fb")
        );
    }

    #[test]
    fn prepared_interruption_rehydrates_not_created_and_retry_needs_fresh_id() {
        let mut fixture = Fixture::new();
        fixture.prepare();
        assert!(!fixture.request.managed_root.exists());
        let reopened = StateStore::open(
            fixture.directory.path().join("state.sqlite"),
            BootId::new("journal-test-boot"),
        )
        .unwrap();
        let reports = fixture
            .service
            .rehydrate_worktree_operations(&reopened)
            .unwrap();
        assert_eq!(reports[0].state, WorktreeOperationState::NotCreated);
        assert!(!fixture.request.managed_root.exists());
        assert_eq!(
            fixture.run(&CancellationToken::new()).state,
            WorktreeOperationState::JournalWriteFailed
        );
        fixture.request.operation_id = OperationId::new();
        let report = fixture.run(&CancellationToken::new());
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
    }

    #[test]
    fn interrupted_base_resolution_requires_quiescence_and_unchanged_branch_identity() {
        for (existing, moved, expected) in [
            (false, false, WorktreeOperationState::NotCreated),
            (true, false, WorktreeOperationState::NotCreated),
            (true, true, WorktreeOperationState::OutcomeUnknown),
        ] {
            let mut fixture = Fixture::new();
            if existing {
                fixture.git(&["branch", "feature"]);
                fixture.request.base = BaseRevision::LocalBranch(fixture.request.branch.clone());
            }
            let (mut journal, payload) = fixture.prepare();
            let lease = worktree_lease(&journal.lease_path, true).unwrap();
            journal.lease_identity = Some(lease_file_identity(&lease).unwrap());
            journal.state = WorktreeOperationState::Running;
            // Fetch intention is durable before base_oid is known.
            journal.effects_started = true;
            journal.persist(&fixture.store, &payload).unwrap();
            if moved {
                fixture.git(&["commit", "--allow-empty", "-m", "concurrent branch work"]);
                fixture.git(&["branch", "-f", "feature", "main"]);
            }
            let branch_tip = fixture.git(&[
                "for-each-ref",
                "--format=%(objectname)",
                "refs/heads/feature",
            ]);
            let report = fixture
                .service
                .rehydrate_worktree_operations(&fixture.store)
                .unwrap()
                .remove(0);
            assert_eq!(
                report.state,
                WorktreeOperationState::OutcomeUnknown,
                "{report:?}"
            );
            drop(lease);
            // Other suite cases deliberately pause unrelated forks before exec.
            // Wait for their CLOEXEC references before checking branch evidence.
            fixture
                .service
                .settle_worktree_journal(&mut journal, Duration::from_secs(5));
            assert_eq!(journal.state, expected, "{journal:?}");
            assert_eq!(
                fixture.git(&[
                    "for-each-ref",
                    "--format=%(objectname)",
                    "refs/heads/feature"
                ]),
                branch_tip
            );
            assert!(!fixture.request.managed_root.exists());
        }
    }

    #[test]
    fn active_duplicate_and_stale_payload_cannot_mutate() {
        let fixture = Fixture::new();
        let (mut journal, payload) = fixture.prepare();
        assert_eq!(
            fixture.run(&CancellationToken::new()).state,
            WorktreeOperationState::LeaseConflict
        );
        assert!(!fixture.request.managed_root.exists());
        journal.state = WorktreeOperationState::Running;
        journal.persist(&fixture.store, &payload).unwrap();
        journal.state = WorktreeOperationState::NotCreated;
        assert!(journal.persist(&fixture.store, &payload).is_err());
        assert_eq!(
            fixture
                .store
                .operations_requiring_reconciliation()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn live_lease_and_orphaned_child_prevent_false_not_created() {
        let fixture = Fixture::new();
        let (mut journal, payload) = fixture.prepare();
        let lease = worktree_lease(&journal.lease_path, true).unwrap();
        journal.lease_identity = Some(lease_file_identity(&lease).unwrap());
        journal.state = WorktreeOperationState::Running;
        journal.effects_started = true;
        journal.base_oid = Some("a".repeat(40));
        journal.persist(&fixture.store, &payload).unwrap();
        let mut command = CommandSpec::new("/bin/sh").args(["-c", "read line"]);
        command.inherited_lease = Some(inherited_worktree_lease(&lease).unwrap());
        let mut child_command = command.to_command();
        child_command.stdin(Stdio::piped());
        let mut child = child_command.spawn().unwrap();
        drop(lease);
        let reports = fixture
            .service
            .rehydrate_worktree_operations(&fixture.store)
            .unwrap();
        assert_eq!(
            reports[0].state,
            WorktreeOperationState::OutcomeUnknown,
            "{}",
            reports[0].detail
        );
        assert!(
            reports[0]
                .detail
                .starts_with("A live/orphaned child or unavailable lease prevents settlement"),
            "the child's inherited lease is what stops settlement, not {:?}",
            reports[0].detail
        );
        child.stdin.take().unwrap().write_all(b"exit\n").unwrap();
        assert!(child.wait().unwrap().success());
        let reports = fixture
            .service
            .rehydrate_worktree_operations(&fixture.store)
            .unwrap();
        // Every branch that leaves the outcome unknown writes its own detail,
        // so a failure here names which one fired rather than only the state.
        assert_eq!(
            reports[0].state,
            WorktreeOperationState::NotCreated,
            "{}",
            reports[0].detail
        );
    }

    #[test]
    fn git_lock_contention_is_unknown_and_never_deleted_or_replayed() {
        let fixture = Fixture::new();
        let (journal, _) = fixture.prepare();
        let lock = journal.common_dir.join("index.lock");
        fs::write(&lock, b"external writer").unwrap();
        let report = fixture
            .service
            .rehydrate_worktree_operations(&fixture.store)
            .unwrap()
            .remove(0);
        assert_eq!(report.state, WorktreeOperationState::OutcomeUnknown);
        assert_eq!(fs::read(lock).unwrap(), b"external writer");
        assert!(!fixture.request.managed_root.exists());
    }

    #[test]
    fn git_success_before_resolution_is_reconciled_after_restart() {
        let fixture = Fixture::new();
        let (mut journal, payload) = fixture.prepare();
        let lease = worktree_lease(&journal.lease_path, true).unwrap();
        journal.lease_identity = Some(lease_file_identity(&lease).unwrap());
        let output = Command::new("git")
            .arg("-C")
            .arg(&fixture.request.repository)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap();
        let oid = String::from_utf8(output.stdout).unwrap().trim().to_owned();
        journal.state = WorktreeOperationState::Running;
        journal.effects_started = true;
        journal.base_oid = Some(oid.clone());
        journal.persist(&fixture.store, &payload).unwrap();
        fs::create_dir(&fixture.request.managed_root).unwrap();
        let mut command = fixture
            .service
            .create_worktree_command(&fixture.request, &oid)
            .unwrap();
        command.inherited_lease = Some(inherited_worktree_lease(&lease).unwrap());
        assert!(
            SystemProcessExecutor
                .execute(&command, &CancellationToken::new())
                .unwrap()
                .success
        );
        drop(lease);
        let reopened = StateStore::open(
            fixture.directory.path().join("state.sqlite"),
            BootId::new("journal-test-boot"),
        )
        .unwrap();
        let report = fixture
            .service
            .rehydrate_worktree_operations(&reopened)
            .unwrap()
            .remove(0);
        assert_eq!(report.state, WorktreeOperationState::Created);
        assert_eq!(
            fixture.run(&CancellationToken::new()).state,
            WorktreeOperationState::LeaseConflict
        );
        assert_eq!(
            fixture
                .service
                .rehydrate_worktree_operations(&reopened)
                .unwrap()[0]
                .state,
            WorktreeOperationState::Created
        );
    }

    #[test]
    fn malformed_or_legacy_journal_payload_is_inspectable_without_effects() {
        let fixture = Fixture::new();
        let (_, payload) = fixture.prepare();
        fixture
            .store
            .update_operation(
                fixture.request.operation_id,
                &payload,
                &serde_json::json!({"version": 0}),
                PendingOperationStatus::NeedsReconciliation,
            )
            .unwrap();
        let report = fixture
            .service
            .rehydrate_worktree_operations(&fixture.store)
            .unwrap()
            .remove(0);
        assert_eq!(report.state, WorktreeOperationState::MalformedPayload);
        assert!(report.request.is_none());
        assert!(!fixture.request.managed_root.exists());
    }

    #[test]
    fn failed_begin_does_not_create_managed_root() {
        let fixture = Fixture::new();
        fixture.store.shutdown().unwrap();
        assert_eq!(
            fixture.run(&CancellationToken::new()).state,
            WorktreeOperationState::JournalWriteFailed
        );
        assert!(!fixture.request.managed_root.exists());
    }

    #[test]
    fn cancelled_before_git_is_reconciled_and_cancellation_is_pushed_once() {
        let fixture = Fixture::new();
        let cancellation = CancellationToken::new();
        let (sender, receiver) = mpsc::channel();
        let _waker = cancellation.register(sender);
        cancellation.cancel();
        cancellation.cancel();
        assert!(matches!(receiver.try_recv(), Ok(WaitEvent::Cancelled)));
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        let (progress, stages) = async_channel::bounded(8);
        let report = fixture.service.create_worktree_journaled(
            &fixture.store,
            &fixture.request,
            7,
            &cancellation,
            &progress,
        );
        assert_eq!(report.state, WorktreeOperationState::NotCreated);
        let events: Vec<_> = std::iter::from_fn(|| stages.try_recv().ok()).collect();
        assert!(
            events
                .iter()
                .all(|event| event.operation_id == report.operation_id && event.generation == 7)
        );
        assert!(
            !events
                .iter()
                .any(|event| event.stage == WorktreeProgressStage::RunningGit)
        );
        assert!(
            events
                .iter()
                .any(|event| event.stage == WorktreeProgressStage::Reconciling)
        );
        assert_eq!(
            events.last().unwrap().stage,
            WorktreeProgressStage::Finished
        );
        assert!(!fixture.request.managed_root.exists());
    }

    struct CancelAtGit {
        after_exit: bool,
    }

    impl ProcessExecutor for CancelAtGit {
        fn execute(
            &self,
            command: &CommandSpec,
            token: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let is_creation = command
                .arguments
                .windows(2)
                .any(|pair| pair[0] == "worktree" && pair[1] == "add");
            if is_creation && !self.after_exit {
                token.cancel();
            }
            let result = SystemProcessExecutor.execute(command, token);
            if is_creation && self.after_exit {
                token.cancel();
            }
            result
        }
    }

    #[test]
    fn cancel_at_git_and_after_exit_both_reconcile_instead_of_promising_rollback() {
        for (after_exit, expected) in [
            (false, WorktreeOperationState::NotCreated),
            (true, WorktreeOperationState::Created),
        ] {
            let fixture = Fixture::new();
            let service = RepositoryService::new("git", Arc::new(CancelAtGit { after_exit }));
            let (sender, _) = async_channel::bounded(8);
            let report = service.create_worktree_journaled(
                &fixture.store,
                &fixture.request,
                7,
                &CancellationToken::new(),
                &sender,
            );
            assert_eq!(report.state, expected);
            assert_eq!(
                service
                    .rehydrate_worktree_operations(&fixture.store)
                    .unwrap()[0]
                    .state,
                expected
            );
        }
    }
    #[test]
    fn a_partial_branch_is_never_a_retryable_not_created() {
        let fixture = Fixture::new();
        fixture.prepare();
        let output = Command::new("git")
            .arg("-C")
            .arg(&fixture.request.repository)
            .args(["branch", "feature"])
            .output()
            .unwrap();
        assert!(output.status.success());
        let report = fixture
            .service
            .rehydrate_worktree_operations(&fixture.store)
            .unwrap()
            .remove(0);
        assert_eq!(report.state, WorktreeOperationState::OutcomeUnknown);
        assert_eq!(
            fixture.run(&CancellationToken::new()).state,
            WorktreeOperationState::LeaseConflict
        );
    }

    #[test]
    fn concurrent_store_connections_only_accept_one_identity_lease() {
        let fixture = Fixture::new();
        let journal = fixture
            .service
            .prepare_worktree_journal(&fixture.request, 7, &CancellationToken::new())
            .unwrap();
        let second = StateStore::open(
            fixture.directory.path().join("state.sqlite"),
            BootId::new("journal-test-boot"),
        )
        .unwrap();
        let barrier = std::sync::Barrier::new(2);
        let submit = |store: &StateStore, mut journal: WorktreeJournal| {
            journal.request.operation_id = OperationId::new();
            journal.lease_path = journal.common_dir.join(format!(
                "cagents-operation-{}.lease",
                journal.request.operation_id
            ));
            let operation = PendingOperation {
                id: journal.request.operation_id,
                entity_kind: "worktree_creation".into(),
                entity_id: journal_identity(&journal.common_dir, &journal.request),
                action: "create".into(),
                base_generation: 7,
                payload: serde_json::to_value(journal).unwrap(),
                status: PendingOperationStatus::Pending,
                created_at_unix_ms: 1,
                updated_at_unix_ms: 1,
            };
            barrier.wait();
            store.begin_operation(&operation).is_ok()
        };
        let accepted = thread::scope(|scope| {
            let first = scope.spawn(|| submit(&fixture.store, journal.clone()));
            let second = scope.spawn(|| submit(&second, journal.clone()));
            usize::from(first.join().unwrap()) + usize::from(second.join().unwrap())
        });
        assert_eq!(accepted, 1);
        assert!(!fixture.request.managed_root.exists());
    }

    #[test]
    fn cancellation_during_real_git_hook_preserves_reconciled_created_worktree() {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let fixture = Fixture::new();
        let marker = fixture.directory.path().join("hook-running");
        let name = std::ffi::CString::new(marker.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: name is NUL-terminated and belongs to this isolated test fixture.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let ready = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(&marker)
            .unwrap();
        fs::create_dir_all(fixture.request.repository.join(".git/hooks")).unwrap();
        let hook = fixture.request.repository.join(".git/hooks/post-checkout");
        fs::write(
            &hook,
            format!(
                "#!/bin/sh\nprintf ready > '{}'\nsleep 30\n",
                marker.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
        let cancellation = CancellationToken::new();
        let cancel = cancellation.clone();
        let waiter = thread::spawn(move || {
            let mut descriptor = libc::pollfd {
                fd: ready.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: descriptor points to one initialized entry; ready owns its fd.
            let signalled = unsafe { libc::poll(&mut descriptor, 1, 10_000) };
            cancel.cancel();
            assert!(
                signalled > 0 && descriptor.revents & libc::POLLIN != 0,
                "Git never entered its checkout hook"
            );
        });
        let report = fixture.run(&cancellation);
        waiter.join().unwrap();
        assert!(cancellation.is_cancelled());
        assert_eq!(report.state, WorktreeOperationState::Created, "{report:?}");
        assert_eq!(
            fixture
                .service
                .rehydrate_worktree_operations(&fixture.store)
                .unwrap()[0]
                .state,
            WorktreeOperationState::Created
        );
    }

    struct FailCreationFollowup {
        unlock: bool,
    }

    impl ProcessExecutor for FailCreationFollowup {
        fn execute(
            &self,
            command: &CommandSpec,
            token: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let fail = if self.unlock {
                command
                    .arguments
                    .windows(2)
                    .any(|pair| pair[0] == "worktree" && pair[1] == "unlock")
            } else {
                command
                    .arguments
                    .iter()
                    .any(|arg| arg.as_encoded_bytes().starts_with(b"--set-upstream-to="))
            };
            if fail {
                return Err(process_failure(
                    command,
                    ProcessFailureKind::Spawn,
                    "injected followup failure",
                    false,
                ));
            }
            SystemProcessExecutor.execute(command, token)
        }
    }

    #[test]
    fn created_followup_failures_remain_durable_visible_warnings() {
        for unlock in [false, true] {
            let mut fixture = Fixture::new();
            fixture.request.track = true;
            let service = RepositoryService::new("git", Arc::new(FailCreationFollowup { unlock }));
            let (sender, _) = async_channel::bounded(8);
            let report = service.create_worktree_journaled(
                &fixture.store,
                &fixture.request,
                7,
                &CancellationToken::new(),
                &sender,
            );
            assert_eq!(report.state, WorktreeOperationState::Created);
            let Some(WorktreeCreationOutcome::Created { worktree, warnings }) = &report.outcome
            else {
                panic!("missing created outcome");
            };
            assert_eq!(worktree.lock.locked, unlock);
            assert!(
                warnings
                    .iter()
                    .any(|warning| warning.message == "injected followup failure")
            );
            let restored = service
                .rehydrate_worktree_operations(&fixture.store)
                .unwrap()
                .remove(0);
            assert_eq!(restored.outcome, report.outcome);
        }
    }

    #[test]
    fn incomplete_checkout_and_replaced_destination_never_rehydrate_created() {
        for replace_destination in [false, true] {
            let fixture = Fixture::new();
            let (mut journal, payload) = fixture.prepare();
            let lease = worktree_lease(&journal.lease_path, true).unwrap();
            journal.lease_identity = Some(lease_file_identity(&lease).unwrap());
            journal.state = WorktreeOperationState::Running;
            journal.effects_started = true;
            let output = Command::new("git")
                .arg("-C")
                .arg(&fixture.request.repository)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap();
            let oid = String::from_utf8(output.stdout).unwrap().trim().to_owned();
            journal.base_oid = Some(oid.clone());
            journal.persist(&fixture.store, &payload).unwrap();
            fs::create_dir(&fixture.request.managed_root).unwrap();
            let mut command = fixture
                .service
                .create_worktree_command(&fixture.request, &oid)
                .unwrap();
            if !replace_destination {
                let add = command
                    .arguments
                    .iter()
                    .position(|arg| arg == "add")
                    .unwrap();
                command.arguments.insert(add + 1, "--no-checkout".into());
            }
            command.inherited_lease = Some(inherited_worktree_lease(&lease).unwrap());
            assert!(
                SystemProcessExecutor
                    .execute(&command, &CancellationToken::new())
                    .unwrap()
                    .success
            );
            if replace_destination {
                fs::rename(
                    &fixture.request.destination,
                    fixture.directory.path().join("original"),
                )
                .unwrap();
                fs::create_dir(&fixture.request.destination).unwrap();
                fs::write(
                    fixture.request.destination.join(".git"),
                    format!("gitdir: {}\n", journal.common_dir.display()),
                )
                .unwrap();
            }
            drop(lease);
            let report = fixture
                .service
                .rehydrate_worktree_operations(&fixture.store)
                .unwrap()
                .remove(0);
            assert_eq!(report.state, WorktreeOperationState::OutcomeUnknown);
            assert_eq!(
                fixture.run(&CancellationToken::new()).state,
                WorktreeOperationState::LeaseConflict
            );
        }
    }

    #[test]
    fn child_lease_outlives_owner_but_not_an_unrelated_pre_exec_fork() {
        use std::os::unix::{net::UnixStream, process::CommandExt};
        let fixture = Fixture::new();
        let (journal, _) = fixture.prepare();
        let lease = worktree_lease(&journal.lease_path, true).unwrap();
        let mut intended = CommandSpec::new("/bin/sh").args(["-c", "read line"]);
        intended.inherited_lease = Some(inherited_worktree_lease(&lease).unwrap());
        let mut intended_command = intended.to_command();
        intended_command.stdin(Stdio::piped());
        let mut intended_child = intended_command.spawn().unwrap();
        let (ready_write, mut ready_read) = UnixStream::pair().unwrap();
        let (gate_read, mut gate_write) = UnixStream::pair().unwrap();
        let mut unrelated = Command::new("true");
        // SAFETY: only async-signal-safe read/write on live inherited fds.
        unsafe {
            unrelated.pre_exec(move || {
                let byte = [1_u8];
                if libc::write(ready_write.as_raw_fd(), byte.as_ptr().cast(), 1) != 1 {
                    return Err(io::Error::last_os_error());
                }
                let mut released = [0_u8];
                if libc::read(gate_read.as_raw_fd(), released.as_mut_ptr().cast(), 1) != 1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let unrelated_child = thread::spawn(move || unrelated.status().unwrap());
        ready_read.read_exact(&mut [0_u8]).unwrap();
        drop(lease);
        let while_intended_lives = worktree_lease(&journal.lease_path, false);
        intended_child
            .stdin
            .take()
            .unwrap()
            .write_all(b"exit\n")
            .unwrap();
        let intended_status = intended_child.wait().unwrap();
        // Keep the unrelated child paused until after this acquisition.
        let after_intended_exits = worktree_lease(&journal.lease_path, false);
        gate_write.write_all(&[1]).unwrap();
        assert!(unrelated_child.join().unwrap().success());
        assert!(intended_status.success());
        assert_eq!(
            while_intended_lives.unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(after_intended_exits.is_ok(), "{after_intended_exits:?}");
    }
}

fn lease_file_identity(file: &fs::File) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}
