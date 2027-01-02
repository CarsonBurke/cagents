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
mod missing_worktree;
pub use ignored_worktree_files::{
    default_disposable_ignored_directories, ignored_beyond, is_disposable,
};
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use isolated_git::IsolatedGitChild;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use managed_worktrees::{isolated_git_test, retained_managed_fixture_directory};
#[cfg(feature = "host")]
pub use missing_worktree::may_be_disconnected;
pub use missing_worktree::{MissingWorktree, RecordedWork};
mod operation_store;
mod parse;
#[cfg(target_os = "macos")]
use parse::split_once_space;
use parse::{
    BatchObject, MAX_STREAMED_STATUS_BYTES, SYMLINK_MODE, SubmoduleCheck, classify_bytes,
    file_inventory_digest, measure_untracked, merge_diff_numstat, nul_fields, parse_batch_blobs,
    parse_index_paths, push_may_have_sent, push_never_connected, push_refused_everywhere,
    push_refused_for_submodules, read_worktree_side, remote_records, repo_path_field,
    snapshot_digest,
};
pub use parse::{
    GITLINK_MODE, IndexEntry, IndexTag, NumstatRecord, StatusStreamParser, TreeEntry,
    line_change_counts, merge_numstat, nul_terminated_lines, parse_ahead_behind_counts,
    parse_history, parse_index_entries, parse_name_status, parse_numstat, parse_path_list,
    parse_refs, parse_remote_config, parse_status, parse_tagged_index_paths, parse_tree_entries,
    parse_working_files, parse_worktree_list, physical_worktree,
};
#[cfg(test)]
use parse::{
    HISTORY_FIELDS, change_kind_from_code, parse_conflict_kind, parse_timezone_offset,
    untracked_line_count,
};
mod remedy;
pub use remedy::git_remedy;
#[cfg(any(feature = "ui", feature = "host"))]
pub use remedy::{bring_over_command, force_push_command, upstream_log_command};
mod service;
pub use service::GitQuery;
mod worktree_journal;
pub use operation_store::{
    PendingOperation, PendingOperationStatus, WorktreeJournalViolation, WorktreeOperationStore,
};
#[cfg(all(test, feature = "ui"))]
use worktree_journal::worktree_lease;
pub use worktree_journal::{
    RemovedWorktree, WorktreeOperationReport, WorktreeOperationState, WorktreeProgress,
    WorktreeProgressEvent, WorktreeProgressStage, release_deleted_worktree_creations,
};
use worktree_journal::{
    WorktreeJournal, canonical_future_path, canonical_managed_directory,
    destination_within_managed_root, inherited_worktree_lease, journal_identity,
};
#[cfg(any(feature = "ui", feature = "host"))]
use worktree_journal::{
    is_recorded_lease, lease_file_identity, lock_worktree_lease, open_worktree_lease,
};
mod private_index;
pub use private_index::{IndexCopy, PrivateIndexes};
#[cfg(any(feature = "ui", feature = "host"))]
mod stale_worktree_lock;
#[cfg(any(feature = "ui", feature = "host"))]
pub use stale_worktree_lock::WorktreeLockStatus;
mod stashed_work;
mod worktree_setup_intent;
pub use worktree_setup_intent::{WorktreeSetupIntent, WorktreeSetupPlan};
mod worktree_preview;
pub use worktree_preview::{LocalCopy, WorktreeOutcome, WorktreeRefs, WorktreeStart};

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
mod created_base;
mod default_branch;
pub use default_branch::{KEEPING_REFS, is_ref_of_branch};
pub mod conflict;
pub use conflict::{Conflict, ConflictSide, IndexVersion, ResolveConflictRequest, ShownConflict};
mod discard_checkout;
pub use discard_checkout::DiscardCheckout;
#[cfg(feature = "host")]
pub use discard_checkout::check_checkout_location;
mod base_refresh;
mod publishing;
pub use publishing::{NoPushPlace, PushPlace, push_place, remote_branch, split_remote};
mod push_preview;
pub use push_preview::{PushPreview, RemoteBranch, submodules_unpushed};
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
mod sent_reply;
mod side_reads;
pub use crate::git_lock::GitFileLock;
pub use request::{
    AbortedOperation, Discarded, GitHubRead, KeptDiscards, RepositoryReply, RepositoryRequest,
    SavedDiscard, Stash, StrandedDiscard, UNREADABLE_REQUEST, predates_request,
};
pub use review::{PictureBytes, PullRequestGit, ReviewAnswer, ReviewFailure, ReviewOperation};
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
pub use cagents_repository::git::{
    RemoteRecord, ValidatedBranchName, ValidationError, preferred_remote, preferred_remote_name,
};
#[doc(hidden)]
pub use cagents_repository::git_read;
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
    ProcessFailureKind, ProcessOutput, StreamControl, StreamedProcessOutput, SystemProcessExecutor,
};

/// Maximum untracked entries materialized from a single `git status` stream.
/// Beyond this cap, remaining untracked entries are counted without allocating
/// paths so huge untracked trees never hide tracked changes or fail on stdout
/// limits (#1118).
pub const MAX_UNTRACKED_ENTRIES: usize = 10_000;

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

/// The most commits a [`WorkRange`] lists.
pub const WORK_RANGE_COMMITS: usize = 100;

/// The most commits counted of a [`WorkRange`] that has more than it lists.
const WORK_RANGE_COUNTED: usize = 10_000;

/// What one commit adds to another, read by
/// [`RepositoryService::work_range`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkRange {
    pub head: Oid,
    /// Where the two parted, which the files are compared with.
    pub merge_base: Oid,
    pub entries: Vec<DiffEntry>,
    /// Newest first, without merges: at most [`WORK_RANGE_COMMITS`].
    pub commits: Vec<CommitSummary>,
    /// There are more commits than `commits` lists.
    pub more_commits: bool,
    /// How many more, unless there are too many to count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earlier_commits: Option<u32>,
}

/// The endpoints of a pull request to fetch from `remote`, as the forge
/// records them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestFetch {
    pub remote: String,
    pub number: u64,
    /// The base branch by the name the forge and the user know it, e.g. `main`.
    pub base_branch: ValidatedBranchName,
    /// The base commit the forge records for the pull request. The forge's
    /// diff, and the lines its review comments name, are against this commit.
    /// The base branch moves on past it with every other pull request, and
    /// may be deleted once this one merges.
    ///
    /// `None` only from a window that predates the field, whose range is
    /// against the branch's tip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<Oid>,
    /// The head commit the forge records.
    pub head: Oid,
}

impl PullRequestFetch {
    /// What Git asks the remote for as the base: the commit, or the branch.
    fn base_source(&self) -> String {
        self.base
            .as_ref()
            .map_or_else(|| self.base_branch.full_ref(), Oid::to_string)
    }

    /// The base as a person knows it.
    fn base_label(&self) -> String {
        let branch = self.base_branch.as_str();
        match &self.base {
            Some(base) => format!("commit {} of {branch}", base.short()),
            None => format!("branch {branch}"),
        }
    }
}

/// A pull request's endpoints, fetched into the private ref namespace so the
/// comparison can be read without checking anything out.
///
/// `head` is the commit the caller asked for, proven equal to what the remote
/// served; `merge_base` is computed locally against `base_tip`. The two refs
/// are display handles only: every comparison built from this range names the
/// object ids.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestRange {
    pub number: u64,
    /// The base branch by the name the forge and the user know it, e.g. `main`.
    pub base_branch: ValidatedBranchName,
    /// The private mirror of `refs/pull/<number>/head`.
    pub head_mirror: ValidatedRefName,
    /// The private ref that keeps `base_tip` here.
    pub base_mirror: ValidatedRefName,
    pub head: Oid,
    /// [`PullRequestFetch::base`], or the base branch's tip at fetch time when
    /// the fetch named no commit.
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

/// Whether a refused fetch says the remote has no `source`, a ref or a commit,
/// as opposed to lacking another refspec's or a network, authentication or
/// signal failure. Git reports a missing ref itself; the server reports a
/// missing commit, or Git does for a server that serves only what its refs
/// name. Git translates its own, so the fetch must run in the C locale.
fn fetch_lacks(failure: &ProcessFailure, source: &str) -> bool {
    let stderr = String::from_utf8_lossy(&failure.stderr);
    failure.kind == ProcessFailureKind::Exit
        && [
            "couldn't find remote ref",
            "not our ref",
            "unadvertised object",
        ]
        .iter()
        .any(|refusal| {
            let refusal = format!("{refusal} {source}");
            stderr
                .lines()
                .any(|line| line.trim_end().ends_with(&refusal))
        })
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
    /// They were asked for, and there are more than [`MAX_UNTRACKED_ENTRIES`]
    /// (or the listing exceeded its output limit).
    #[serde(default)]
    pub untracked_overflow: bool,
    /// Number of untracked entries omitted beyond [`MAX_UNTRACKED_ENTRIES`].
    /// Zero when all untracked entries were listed or when untracked files
    /// were skipped altogether (`untracked_omitted == true`).
    #[serde(default)]
    pub untracked_overflow_count: u64,
    /// True when the untracked stream stopped early at its byte cap before
    /// reaching EOF, so [`Self::untracked_overflow_count`] is a lower bound
    /// (`N+ more`).
    #[serde(default)]
    pub untracked_overflow_at_least: bool,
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
    /// For a run of folders that [`build_change_tree`] put on one row, the
    /// outermost: it has a row however far the run reaches as changes come and
    /// go.
    pub path: RepoPath,
    /// The innermost folder of that run, or `path` again.
    pub innermost: RepoPath,
    /// What the row says: its own name, or the run of folders it stands for.
    pub label: String,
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

/// The tree of a list of changes: [`build_file_tree`], but a folder that holds
/// nothing except one other folder shares that folder's row. A change deep in
/// a repository then takes one folder row rather than one for every level.
pub fn build_change_tree(paths: &[RepoPath]) -> Vec<FileTreeEntry> {
    let mut rows = Vec::with_capacity(paths.len());
    emit_file_tree(
        &file_tree(paths, &[]),
        &mut Vec::new(),
        0,
        FolderRuns::Joined,
        &mut rows,
    );
    rows
}

/// Same tree as [`build_file_tree`], plus directory-only leaves that have no
/// files listed yet. Used by shallow folder listings so collapsed trees can
/// show a folder before its children have been read.
pub fn build_file_tree_with_directories(
    files: &[RepoPath],
    directories: &[RepoPath],
) -> Vec<FileTreeEntry> {
    let mut rows = Vec::with_capacity(files.len() + directories.len());
    emit_file_tree(
        &file_tree(files, directories),
        &mut Vec::new(),
        0,
        FolderRuns::Separate,
        &mut rows,
    );
    rows
}

fn file_tree(files: &[RepoPath], directories: &[RepoPath]) -> FileTreeNode {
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
    root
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

/// Whether folders that hold only one another each take a row.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FolderRuns {
    Separate,
    Joined,
}

fn emit_file_tree(
    node: &FileTreeNode,
    prefix: &mut Vec<u8>,
    depth: usize,
    runs: FolderRuns,
    rows: &mut Vec<FileTreeEntry>,
) {
    let mut children: Vec<_> = node.children.iter().collect();
    children.sort_unstable_by(|(left, _), (right, _)| natural_name_order(left, right));
    for directory in [true, false] {
        // A file replaced by a folder of its name, both in one list of
        // changes, is both: a row for the file and a folder for the rest.
        for &(name, mut child) in children.iter().filter(|(_, child)| {
            if directory {
                !child.file || !child.children.is_empty()
            } else {
                child.file
            }
        }) {
            let restore = prefix.len();
            if !prefix.is_empty() {
                prefix.push(b'/');
            }
            let start = prefix.len();
            prefix.extend_from_slice(name);
            // Every component came from an already validated `RepoPath`, so a
            // rejection here is impossible; skipping rather than panicking
            // keeps a future validation change from taking the tree down.
            let path = RepoPath::from_bytes(prefix);
            if directory && runs == FolderRuns::Joined {
                while child.children.len() == 1
                    && let Some((name, only)) = child.children.first_key_value()
                    && !only.file
                {
                    prefix.push(b'/');
                    prefix.extend_from_slice(name);
                    child = only;
                }
            }
            if let (Ok(path), Ok(innermost)) = (path, RepoPath::from_bytes(prefix)) {
                rows.push(FileTreeEntry {
                    path,
                    innermost,
                    label: String::from_utf8_lossy(&prefix[start..]).into_owned(),
                    depth,
                    directory,
                });
            }
            if directory {
                emit_file_tree(child, prefix, depth + 1, runs, rows);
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
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RefListing {
    pub local: Vec<LocalRefRecord>,
    pub remote: Vec<RemoteRefRecord>,
    pub remote_heads: Vec<RemoteHead>,
    /// The refs under `refs/remotes/` that are no branches to offer: names
    /// that stand for another ref, and those without a remote in them. A
    /// branch can still have one as its upstream. A listing that came from
    /// another computer has none.
    #[serde(skip)]
    pub unoffered: Vec<(ValidatedRefName, Oid)>,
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
    /// Where in `paths` the untracked ones are, in order: a file browser marks
    /// them even when the status read beside it left untracked files out.
    #[serde(default)]
    pub untracked: Vec<u32>,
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

/// Either the raw output of `git ls-files`, or just the tracked count read
/// directly from `.git/index` when the caller did not ask for file paths.
enum SnapshotFiles {
    Listed(ProcessOutput),
    TrackedCount(usize),
}

/// The reads [`RepositoryService::snapshot_if_changed`] decides on.
struct SnapshotListing {
    status: StatusSnapshot,
    status_hash: [u8; 32],
    files: SnapshotFiles,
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

/// Commits an upstream has that its branch never had, against the copies the
/// branch has of them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpstreamOthers {
    /// Those without a copy, oldest first.
    pub missing: Vec<Oid>,
    /// Whether any other counts as copied only because a commit of the branch
    /// says so, as `git cherry-pick -x` writes. Its changes may differ.
    pub noted: bool,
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
    /// How many of the commits the branch is behind by are ones it had and
    /// replaced, as amending or rebasing after a push does. Joining the two
    /// brings them back.
    #[serde(default)]
    pub upstream_replaced: u64,
    /// The commits the upstream has beside those. `None` where that wasn't
    /// read, or where they are not a few plain commits to bring over one by
    /// one.
    #[serde(default)]
    pub upstream_others: Option<UpstreamOthers>,
    /// What the checked-out branch was started from, where that says more
    /// about its changes than the default branch does.
    #[serde(default)]
    pub created_base: Option<ValidatedRefName>,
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

    /// The branch comparison base to open with: what the branch was started
    /// from, or [`Self::default_branch_base`].
    #[must_use]
    pub fn comparison_base(&self) -> Option<&ValidatedRefName> {
        self.created_base
            .as_ref()
            .or_else(|| self.default_branch_base())
    }

    /// The default branch to compare with, or `None` when nothing resolves.
    ///
    /// The upstream's symbolic remote HEAD is tried first, then
    /// `refs/remotes/origin/HEAD`. A name is never guessed: without a
    /// resolvable symbolic HEAD the caller must show the ref selector.
    #[must_use]
    pub fn default_branch_base(&self) -> Option<&ValidatedRefName> {
        let upstream = self
            .local_refs
            .iter()
            .find(|record| record.head)
            .and_then(|record| record.upstream.as_ref());
        default_base(upstream, &self.remote_refs, &self.remote_heads)
    }
}

/// [`RepositorySnapshot::default_branch_base`] for a branch whose upstream is
/// `upstream`.
fn default_base<'a>(
    upstream: Option<&ValidatedRefName>,
    remote_refs: &[RemoteRefRecord],
    remote_heads: &'a [RemoteHead],
) -> Option<&'a ValidatedRefName> {
    let head_of = |remote: &str| {
        remote_heads
            .iter()
            .find(|head| head.remote == remote)
            .map(|head| &head.target)
    };
    upstream
        .and_then(|upstream| remote_refs.iter().find(|record| record.name == *upstream))
        .and_then(|record| head_of(&record.remote))
        .or_else(|| head_of("origin"))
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

    /// The short status phrase naming this in-progress operation, such as
    /// `"Merge in progress"`.
    pub const fn in_progress(self) -> &'static str {
        match self {
            Self::Merge => "Merge in progress",
            Self::Rebase => "Rebase in progress",
            Self::CherryPick => "Cherry-pick in progress",
            Self::Revert => "Revert in progress",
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
    /// Files with staged or unstaged changes beyond the operation's own, or
    /// beyond `HEAD` where the two can't be told apart ([`OperationBase`]).
    #[serde(default)]
    pub extra_changed_files: u32,
}

/// What the changes in a worktree stopped in an operation are compared with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationBase {
    pub tree: String,
    /// Whether this is the tree the operation left when it stopped. Otherwise
    /// it is `HEAD`'s, and the operation's own changes are beyond it too.
    pub left_by_operation: bool,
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
    /// What a pull request changed in a file between the head it was viewed
    /// at and the current one. It names the pull request for the chrome only;
    /// Git is asked for it as [`Self::CommitToParent`], see [`Self::to_read`].
    PullRequestSince { number: u64, head: Oid, viewed: Oid },
}

impl DiffBasis {
    /// The comparison to ask Git, or a device's older cagents, for.
    #[must_use]
    pub fn to_read(&self) -> Self {
        match self {
            Self::PullRequestSince { head, viewed, .. } => Self::CommitToParent {
                oid: head.clone(),
                parent: Some(viewed.clone()),
            },
            basis => basis.clone(),
        }
    }

    /// Whether the comparison names immutable objects, so a working-tree
    /// mutation or a background refresh can neither change nor invalidate it.
    pub fn is_immutable(&self) -> bool {
        match self {
            Self::IndexToWorktree | Self::HeadToIndex => false,
            Self::MergeBaseToHead { .. }
            | Self::CommitToParent { .. }
            | Self::PullRequest { .. }
            | Self::PullRequestSince { .. } => true,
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
        /// Its mode lets it be run.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        executable: bool,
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
        /// What choosing a side takes, read before the sides. `None` when it
        /// couldn't be read, or from a device that predates it.
        #[serde(default)]
        conflict: Option<Box<Conflict>>,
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

/// What a person saw checked out, and what it was in the middle of.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShownCheckout {
    pub head: HeadState,
    pub operation: Option<OperationKind>,
}

/// Where a stopped rebase, cherry-pick or revert was as a person saw it. Each
/// step it commits moves `HEAD`; one a rebase drops only moves its count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShownStep {
    pub head: Option<String>,
    pub progress: Option<(u32, u32)>,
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

/// How a pull joins a branch with an upstream that has moved on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullHow {
    /// The branch has nothing of its own, so it moves to its upstream. Git
    /// refuses if that is no longer so.
    FastForward,
    /// Replays the branch's own commits on top of its upstream.
    Rebase,
    /// Records a merge of the upstream into the branch.
    Merge,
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

impl MutationOutcome {
    /// The paths Git is known to have acted on.
    pub fn applied_paths(&self) -> &[RepoPath] {
        match self {
            Self::Applied { paths } | Self::PartiallyApplied { paths, .. } => paths,
            Self::NotApplied { .. } | Self::OutcomeUnknown { .. } => &[],
        }
    }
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
        /// What didn't work around the push, which itself did: the branch
        /// was to follow the remote's, and Git couldn't record that.
        #[serde(default)]
        warnings: Vec<MutationFailure>,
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

impl KeyedLock {
    fn lock(&self) -> MutexGuard<'_, bool> {
        self.held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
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

/// Fetches of tracking branches running in this process. Two of one
/// repository would update the same ones, and Git fails the one that comes
/// second.
#[doc(hidden)]
pub static REMOTE_FETCHES: LazyLock<MutationLocks> = LazyLock::new(MutationLocks::new);

impl MutationLocks {
    pub fn new() -> Self {
        Self::default()
    }

    /// Blocks until no other holder owns `common_dir`, then returns the guard
    /// that must be held for the whole mutation.
    pub fn lock(&self, common_dir: &Path) -> MutationGuard {
        let waiter = self.waiter(common_dir);
        let mut held = waiter.entry.lock();
        while *held {
            held = waiter
                .entry
                .released
                .wait(held)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        *held = true;
        drop(held);
        MutationGuard(waiter)
    }

    /// [`Self::lock`], unless `cancellation` comes first.
    pub fn lock_unless_cancelled(
        &self,
        common_dir: &Path,
        cancellation: &CancellationToken,
    ) -> Option<MutationGuard> {
        self.lock_until(common_dir, None, cancellation)
    }

    /// [`Self::lock_unless_cancelled`], waiting no longer than `limit`.
    pub fn lock_within(
        &self,
        common_dir: &Path,
        limit: Duration,
        cancellation: &CancellationToken,
    ) -> Option<MutationGuard> {
        self.lock_until(common_dir, Some(Instant::now() + limit), cancellation)
    }

    fn lock_until(
        &self,
        common_dir: &Path,
        deadline: Option<Instant>,
        cancellation: &CancellationToken,
    ) -> Option<MutationGuard> {
        /// How soon a waiter notices that it was cancelled, or is late.
        const RECHECK: Duration = Duration::from_millis(50);
        let given_up = || {
            cancellation.is_cancelled()
                || deadline.is_some_and(|deadline| Instant::now() >= deadline)
        };
        let waiter = self.waiter(common_dir);
        let mut held = waiter.entry.lock();
        while *held && !given_up() {
            held = waiter
                .entry
                .released
                .wait_timeout(held, RECHECK)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
        if *held {
            // The release may have woken only this waiter.
            drop(held);
            waiter.entry.released.notify_one();
            return None;
        }
        *held = true;
        drop(held);
        Some(MutationGuard(waiter))
    }

    fn waiter(&self, common_dir: &Path) -> LockUser {
        let mut registry = lock_registry(&self.0);
        let registered = registry.entry(common_dir.to_path_buf()).or_default();
        registered.users += 1;
        LockUser {
            registry: Arc::clone(&self.0),
            key: common_dir.to_path_buf(),
            entry: Arc::clone(&registered.lock),
        }
    }

    /// Number of tracked keys, for tests.
    #[cfg(test)]
    fn tracked_keys(&self) -> usize {
        lock_registry(&self.0).len()
    }
}

/// One of a key's guards or waiters.
#[derive(Debug)]
struct LockUser {
    registry: Registry,
    key: PathBuf,
    entry: Arc<KeyedLock>,
}

impl Drop for LockUser {
    fn drop(&mut self) {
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

/// Held for the duration of one mutation; releasing it wakes one waiter.
#[derive(Debug)]
pub struct MutationGuard(LockUser);

impl Drop for MutationGuard {
    fn drop(&mut self) {
        *self.0.entry.lock() = false;
        self.0.entry.released.notify_one();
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

impl CreateWorktreeRequest {
    /// Whether it checks out a branch that exists, here or on a remote, rather
    /// than making one. A new branch neither tracks nor starts from itself.
    pub fn checks_out_existing(&self) -> bool {
        self.track || matches!(&self.base, BaseRevision::LocalBranch(base) if *base == self.branch)
    }
}

/// How the refusal of a base for an existing branch goes on after its name. A
/// form knows the refusal by it.
pub const BASE_OF_EXISTING_BRANCH: &str = " already exists, and Base branch is only for a new branch; clear Base branch or enter a new name";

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
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeInput {
    pub repository: PathBuf,
    pub input: String,
    pub base: String,
    pub managed_directory: String,
    /// Optional final destination, absolute or relative to the repository root.
    pub destination: String,
    pub operation_id: OperationId,
}

/// The branch a worktree request names: the input itself, with hyphens for
/// the spaces Git refuses, or the branch a Linear issue URL implies. Pure, so
/// a form can check it as the user types; what the repository already holds is
/// settled by `resolve_worktree_request`.
pub fn worktree_branch_input(input: &str) -> Result<String, ValidationError> {
    let input = input.trim();
    if !input.contains("://") {
        let name = input.split_whitespace().collect::<Vec<_>>().join("-");
        return ValidatedBranchName::parse(&name).map(String::from);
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
    /// A new worktree would need the record of a missing one gone that may
    /// hold work, in words for the person who asked.
    #[error("{0}")]
    ReplacesWork(String),
    /// An editor pane's file could not be read or saved, in words for the
    /// person who asked.
    #[error("{0}")]
    File(String),
    /// The remote serves the pull request but not `base`, the commit or branch
    /// it is compared with, so there is nothing to compute a merge base
    /// against. Nothing was fetched.
    #[error("the remote no longer has {base}, which the pull request is compared with: {failure}")]
    PullRequestBaseUnavailable {
        base: String,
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
    /// See [`RepositoryService::waits_for_hooks`].
    waits_for_hooks: bool,
    /// See [`RepositoryService::with_shell_tools`]. Asked for each command, as
    /// the shell may answer after a long-lived service was made.
    tool_path: fn() -> Option<OsString>,
    /// Whether a directory given to a read may itself be the repository's Git
    /// directory; see [`RepositoryService::discover_file_worktree_root`].
    accepts_git_directories: bool,
}

/// The ten NUL-separated fields [`parse_history`] expects, in order.
const HISTORY_FORMAT: &str = "%H%x00%P%x00%an%x00%ae%x00%ad%x00%cn%x00%ce%x00%cd%x00%s%x00%b";

/// What every `git log` read with [`parse_history`] starts with.
fn log_arguments() -> Vec<OsString> {
    vec![
        OsString::from("log"),
        OsString::from("--no-color"),
        OsString::from(git_read::NO_SIGNATURES),
        OsString::from("-z"),
        format!("--format={HISTORY_FORMAT}").into(),
        OsString::from("--date=raw"),
    ]
}

/// Room for one `cat-file --batch` header above the content limit, so an
/// oversize object still reports its true size before being rejected.
const BATCH_HEADER_SLACK: usize = 4096;

/// Characters of a failed Git command's standard error carried into the log. Room
/// for Git's own `fatal:` line and the hint under it, far short of the
/// megabytes a failing command is allowed to print.
const LOG_STDERR_EXCERPT: usize = 512;

/// The failure for a Git command that ran and exited non-zero.
///
/// Every caller that reads a non-zero exit as a real failure goes through here
/// so that the argv behind it is recorded exactly once. Without that record,
/// `git: fatal: bad revision 'HEAD'` on a banner is unattributable:
/// identifying which command of a repository load returned it needed a shim on
/// `PATH`.
#[doc(hidden)]
pub fn git_failure(command: &CommandSpec, output: ProcessOutput) -> ProcessFailure {
    let failure = output
        .require_success(&command.program)
        .expect_err("a command that did not succeed is a failure");
    log_git_failure(command, &failure);
    // An older Git's own words are its usage, which names no remedy.
    match crate::git_requirement::explains(&failure.program, failure.exit_code) {
        Some(message) => ProcessFailure {
            kind: ProcessFailureKind::Refused,
            message,
            ..failure
        },
        None => failure,
    }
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
    tracing::warn!(
        argv = %argv,
        kind = ?failure.kind,
        status = ?failure.exit_code,
        signal = ?failure.signal,
        stderr = %failure.stderr_excerpt(LOG_STDERR_EXCERPT),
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
/// than trusting the stat cache. Only `--name-only`, `--name-status` and
/// `--raw` don't: against the working tree they also name files that were
/// written again with the same content.
///
/// [`git_read`] says what the rest is for.
#[doc(hidden)]
pub fn read_options(command: CommandSpec) -> CommandSpec {
    command
        .args([
            "--no-optional-locks",
            "-c",
            "diff.autoRefreshIndex=false",
            "-c",
            git_read::NO_FOUND_BARE_REPOSITORY,
        ])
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

/// How a Git repository stores its references.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefStorage {
    Files,
    Reftable,
    Unsupported,
}

impl RefStorage {
    /// Classifies the output of `git config --get extensions.refStorage`.
    pub fn from_config_value(value: Option<&[u8]>) -> Self {
        match value.map(trim_one_line_ending) {
            None | Some(b"files") => Self::Files,
            Some(b"reftable") => Self::Reftable,
            Some(_) => Self::Unsupported,
        }
    }
}

/// A cooperative lock for the linked checkout's HEAD.
pub struct WorktreeHeadLock(GitFileLock);

impl WorktreeHeadLock {
    pub fn check(&self) -> Result<(), String> {
        self.0.check()
    }

    #[cfg(feature = "host")]
    pub(crate) fn file(&self) -> &GitFileLock {
        &self.0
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
/// What goes to `destination`: `commit`, or whatever `branch` is at when Git
/// reads it.
fn push_refspec(
    branch: &ValidatedBranchName,
    commit: Option<&Oid>,
    destination: &RemoteSideRef,
) -> String {
    match commit {
        Some(commit) => format!("{}:{destination}", commit.as_str()),
        None => format!("{}:{destination}", branch.full_ref()),
    }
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

#[cfg(all(test, feature = "ui"))]
mod worktree_journal_tests;
