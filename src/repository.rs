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
#[cfg(all(test, target_os = "linux"))]
#[path = "../tests/support/repository_scale.rs"]
mod scale_support;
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
use discard_checkout::DiscardCheckout;
#[cfg(feature = "host")]
pub(crate) use discard_checkout::check_checkout_location;
mod request;
#[cfg(target_os = "macos")]
pub(crate) use complete_inventory::resolved_git_executable;
pub use request::{RepositoryReply, RepositoryRequest};
mod pr_checkout;
mod pr_creation;
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod test_fixture {
    pub use crate::test_fixture::isolated_case::isolated_fixture_case;
}
pub use pr_checkout::{
    ExistingPrCheckoutPlan, ExistingPrCheckoutRequest, PrCheckoutDisposition, PrCheckoutFailure,
    PrCheckoutFailureKind, PrCheckoutTracking, VerifiedPrCheckout,
};
pub use pr_creation::PrWorktreeCreationConsent;

use crate::fs_safety;
use crate::model::{OperationId, WorktreeId};
#[cfg(test)]
use crate::persistence::StateStore;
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
/// directories first and byte-sorted within each level.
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

fn emit_file_tree(
    node: &FileTreeNode,
    prefix: &mut Vec<u8>,
    depth: usize,
    rows: &mut Vec<FileTreeEntry>,
) {
    for directory in [true, false] {
        for (name, child) in
            node.children.iter().filter(
                |(_, child)| {
                    if directory { !child.file } else { child.file }
                },
            )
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
pub struct RemoteRecord {
    pub name: String,
    pub fetch_url: Option<String>,
    /// Set only when `remote.<name>.pushurl` overrides the fetch URL.
    pub push_url: Option<String>,
    /// `remote.<name>.gh-resolved`, which `gh repo set-default` writes and
    /// which decides the repository gh commands in this checkout name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gh_resolved: Option<String>,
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
#[derive(Debug, Clone, PartialEq, Eq)]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileInventoryDigest([u8; 32]);

/// What one [`RepositoryService::file_inventory`] read found.
#[derive(Debug, Clone, PartialEq, Eq)]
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

/// Hunks of one file's diff, for [`RepositoryService::apply_index_patch`].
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
    /// still hold conflict markers. Nothing was staged;
    /// [`RepositoryService::stage_with_conflict_markers`] stages them once
    /// the user confirms.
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
enum MutationScope {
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
    path: &'a [u8],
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
    for (code, area) in [
        (record.xy[0], ChangeArea::Staged),
        (record.xy[1], ChangeArea::Unstaged),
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
fn parse_tagged_index_paths(output: &[u8]) -> Result<Vec<(RepoPath, bool)>, GitParseError> {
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
const GITLINK_MODE: u32 = 0o160_000;
/// Git's file mode for a symbolic link blob.
const SYMLINK_MODE: u32 = 0o120_000;

/// One index entry from `git ls-files -s -z`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct IndexEntry {
    mode: u32,
    oid: Oid,
    /// 0 for a merged path, 1/2/3 for base/ours/theirs of a conflict.
    stage: u8,
    path: RepoPath,
}

fn parse_index_entries(output: &[u8]) -> Result<Vec<IndexEntry>, GitParseError> {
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
struct TreeEntry {
    mode: u32,
    oid: Oid,
    path: RepoPath,
}

fn parse_tree_entries(output: &[u8]) -> Result<Vec<TreeEntry>, GitParseError> {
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

/// Checks that `body` is only `@@` sections whose lines match the counts in
/// their headers, as [`RepositoryService::apply_index_patch`] needs: nothing
/// after them may reach `git apply` as a further file's patch.
fn validate_hunks(body: &str) -> Result<(), &'static str> {
    fn counts(header: &str) -> Option<(u64, u64)> {
        let (ranges, _) = header.strip_prefix("@@ -")?.split_once(" @@")?;
        let (old, new) = ranges.split_once(" +")?;
        let number = |digits: &str| {
            digits
                .bytes()
                .all(|byte| byte.is_ascii_digit())
                .then(|| digits.parse::<u64>().ok())
                .flatten()
        };
        let count = |range: &str| {
            let (start, count) = range.split_once(',').unwrap_or((range, "1"));
            number(start).and(number(count))
        };
        Some((count(old)?, count(new)?))
    }
    let mut lines = body.split_inclusive('\n').peekable();
    if lines.peek().is_none() {
        return Err("the patch has no hunks");
    }
    while let Some(header) = lines.next() {
        let (mut old, mut new) = counts(header).ok_or("the patch has a malformed hunk header")?;
        if old == 0 && new == 0 {
            return Err("the patch has an empty hunk");
        }
        while old > 0 || new > 0 {
            let line = lines
                .next()
                .filter(|line| line.ends_with('\n'))
                .ok_or("a hunk is shorter than its header says")?;
            match line.as_bytes()[0] {
                b' ' if old > 0 && new > 0 => (old, new) = (old - 1, new - 1),
                b'-' if old > 0 => old -= 1,
                b'+' if new > 0 => new -= 1,
                _ => return Err("a hunk line does not match its header"),
            }
            // The line before it has no final newline.
            lines.next_if(|line| line.starts_with("\\ ") && line.ends_with('\n'));
        }
    }
    Ok(())
}

/// A patch file name as Git writes one: bare when it is plain printable
/// ASCII, otherwise C-quoted, which `git apply` reads back exactly.
fn quote_patch_name(name: &[u8]) -> Vec<u8> {
    if name
        .iter()
        .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'"' | b'\\'))
    {
        return name.to_vec();
    }
    let mut quoted = vec![b'"'];
    for &byte in name {
        match byte {
            b'"' | b'\\' => quoted.extend_from_slice(&[b'\\', byte]),
            b'\t' => quoted.extend_from_slice(b"\\t"),
            b'\n' => quoted.extend_from_slice(b"\\n"),
            b' ' => quoted.push(b' '),
            byte if byte.is_ascii_graphic() => quoted.push(byte),
            byte => quoted.extend_from_slice(format!("\\{byte:03o}").as_bytes()),
        }
    }
    quoted.push(b'"');
    quoted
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
        if cancellation.is_cancelled() || remaining == 0 {
            break;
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
fn physical_worktree(worktree: &Path) -> Cow<'_, Path> {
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

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ValidationError {
    #[error("branch name is invalid: {0}")]
    InvalidBranch(String),
    #[error("base revision is invalid: {0}")]
    InvalidBase(String),
    #[error("tracking requires a local or remote branch base")]
    TrackingRequiresBranch,
    #[error("destination root is not a directory")]
    InvalidDestinationRoot,
    #[error("destination must have an existing parent beneath the managed root")]
    DestinationOutsideRoot,
    #[error("destination already exists")]
    DestinationOccupied,
    #[error("destination leaf may not be a symlink")]
    DestinationSymlink,
    #[error("path validation failed: {0}")]
    Io(String),
    #[error("no paths were selected")]
    EmptySelection,
    #[error("commit message is empty")]
    EmptyCommitMessage,
    #[error("remote name is invalid: {0}")]
    InvalidRemote(String),
    #[error("discarding changes requires explicit confirmation")]
    ConfirmationRequired,
    #[error("worktree path must be absolute: {0}")]
    InvalidWorktree(String),
    #[error("repository path is invalid: {0}")]
    InvalidPath(String),
    #[error("{reference} is not a ref remote {remote} knows")]
    ForeignTrackingRef { remote: String, reference: String },
    #[error("{0} names no ref on a remote")]
    NotARemoteSideRef(String),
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
#[serde(try_from = "String", into = "String")]
pub struct ValidatedBranchName(String);

impl ValidatedBranchName {
    pub fn parse(value: impl Into<String>) -> Result<Self, ValidationError> {
        let value = value.into();
        let invalid_component = value.split('/').any(|component| {
            component.is_empty()
                || component.starts_with('.')
                || component == ".."
                || component.ends_with(".lock")
                || component.ends_with('.')
        });
        let forbidden = value.bytes().any(|byte| {
            byte.is_ascii_control()
                || byte == b' '
                || matches!(byte, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
        });
        if value.is_empty()
            || value.starts_with('-')
            || value.ends_with('/')
            || value.contains("..")
            || value.contains("@{")
            || value == "@"
            || invalid_component
            || forbidden
        {
            Err(ValidationError::InvalidBranch(value))
        } else {
            Ok(Self(value))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn full_ref(&self) -> String {
        format!("refs/heads/{}", self.0)
    }
}

impl TryFrom<String> for ValidatedBranchName {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(value)
    }
}

impl From<ValidatedBranchName> for String {
    fn from(value: ValidatedBranchName) -> Self {
        value.0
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
        return ValidatedBranchName::parse(input).map(|branch| branch.0);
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
    .map(|branch| branch.0)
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
    /// The remote's pull request head is no longer the commit the caller was
    /// reviewing. The private ref now names `actual`; nothing else moved.
    #[error("pull request head moved from {expected} to {actual}")]
    PullRequestHeadMoved { expected: Oid, actual: Oid },
    /// The pull request head fetched, but the remote no longer serves its base
    /// branch — deleted after a merge, or living only on a fork — so there is
    /// no tip to compute a merge base against.
    #[error("the remote no longer serves base branch {}: {failure}", base_branch.as_str())]
    PullRequestBaseUnavailable {
        base_branch: ValidatedBranchName,
        failure: Box<ProcessFailure>,
    },
}

#[derive(Clone)]
pub struct RepositoryService<E = SystemProcessExecutor> {
    git: PathBuf,
    executor: Arc<E>,
}

impl RepositoryService<SystemProcessExecutor> {
    pub fn system(git: impl Into<PathBuf>) -> Self {
        Self::new(git, Arc::new(SystemProcessExecutor))
    }
}

/// A Git read with the same command environment and failure diagnostics as
/// [`RepositoryService`]. Callers supply the query they own.
pub struct GitQuery<'a, E> {
    service: &'a RepositoryService<E>,
    command: CommandSpec,
}

impl<E: ProcessExecutor> GitQuery<'_, E> {
    /// Read only objects already present in a partial clone.
    pub fn local_objects(mut self) -> Self {
        self.command = self.command.env("GIT_NO_LAZY_FETCH", "1");
        self
    }

    pub fn run(self, cancellation: &CancellationToken) -> Result<ProcessOutput, ProcessFailure> {
        self.service.run_checked(&self.command, cancellation)
    }

    /// For Git predicates, exit status 1 means there was no match.
    pub fn matching(
        self,
        cancellation: &CancellationToken,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        let output = self.service.run(&self.command, cancellation)?;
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
        }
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
                        .and_then(|metadata| metadata.created())
                        .ok()
                        .and_then(|created| created.duration_since(std::time::UNIX_EPOCH).ok())
                        .and_then(|duration| i64::try_from(duration.as_millis()).ok());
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
        let status_output = self.run_checked(
            &self
                .git_read(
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
                .output_limits(MAX_FILE_INVENTORY_OUTPUT_BYTES, DEFAULT_STDERR_LIMIT),
            cancellation,
        )?;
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
        let command = self.status_command_with_untracked(worktree, untracked);
        let output = self.run_checked(&command, cancellation)?;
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
            let output = self.run_checked(&self.numstat_command(worktree, staged), cancellation)?;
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

    fn git_pathspec_mutation<'a>(
        &self,
        worktree: &Path,
        leading: impl IntoIterator<Item = &'a str>,
        paths: &[RepoPath],
    ) -> CommandSpec {
        self.git_literal_mutation(worktree, leading)
            .args(["--pathspec-from-file=-", "--pathspec-file-nul"])
            .stdin(pathspec_input(paths))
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

    /// Stages the selected paths, including the deletion half of a rename the
    /// index still has.
    ///
    /// A conflicted path whose file still holds conflict markers is refused
    /// with [`MutationFailure::ConflictMarkers`], and nothing is staged:
    /// staging it is how Git is told the conflict is resolved, and the
    /// markers would then be committed. See
    /// [`Self::stage_with_conflict_markers`].
    pub fn stage(
        &self,
        request: &StageRequest,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        self.stage_checked(request, true, cancellation)
    }

    /// [`Self::stage`] for a selection the user confirmed should be marked
    /// resolved although its files still hold conflict markers.
    pub fn stage_with_conflict_markers(
        &self,
        request: &StageRequest,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        self.stage_checked(request, false, cancellation)
    }

    fn stage_checked(
        &self,
        request: &StageRequest,
        refuse_markers: bool,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        let worktree = physical_worktree(&request.worktree);
        let worktree = worktree.as_ref();
        // Keep the actual mutation protected even if its UI task is dropped.
        let _protection = crate::worktree_cleanup::protect(worktree)
            .map_err(|error| ValidationError::Io(error.to_string()))?;
        if refuse_markers {
            let paths =
                self.scan_worktree_conflict_markers(worktree, &request.selection, cancellation)?;
            if !paths.is_empty() {
                return Ok(MutationOutcome::NotApplied {
                    failure: MutationFailure::ConflictMarkers { paths },
                });
            }
        }
        let paths = self.matchable_pathspecs(
            &self.git_literal_read(worktree, ["ls-files", "-t", "-z"]),
            &request.selection,
            cancellation,
        )?;
        if paths.is_empty() {
            return Err(ValidationError::EmptySelection.into());
        }
        // `git add` matches every path against every index entry, so the
        // checks below avoid it except where only Git itself can decide.
        let add_all = |paths: Vec<RepoPath>| -> Result<MutationOutcome, RepositoryError> {
            let command = self.git_pathspec_mutation(worktree, ["add", "-A"], &paths);
            Ok(self.run_mutation(&command, paths, MutationScope::Incremental, cancellation))
        };
        if self.sparse_checkout(worktree, cancellation)? {
            // `git add` refuses paths outside the sparse checkout, which
            // update-index would stage, along with present files whose
            // skip-worktree Git clears on reading the index.
            return add_all(paths);
        }
        let indexed: HashSet<_> = self
            .indexed_paths(worktree, &paths, cancellation)?
            .into_iter()
            .collect();
        let untracked: Vec<_> = paths
            .iter()
            .filter(|path| !indexed.contains(*path))
            .cloned()
            .collect();
        if !untracked.is_empty() {
            let gitlinks = if untracked.iter().any(|path| path.as_bytes().contains(&b'/')) {
                match self.index_gitlinks(worktree, cancellation)? {
                    Some(gitlinks) => gitlinks,
                    // The index is too large to list within the output bound.
                    None => return add_all(paths),
                }
            } else {
                HashSet::new()
            };
            if let Some(reason) =
                self.untracked_refusal(worktree, &untracked, &gitlinks, cancellation)?
            {
                return Ok(MutationOutcome::NotApplied {
                    failure: MutationFailure::Rejected { reason },
                });
            }
        }
        // update-index only removes a tracked file that has become a nested
        // repository; naming it again adds the repository's gitlink.
        let mut input = paths.clone();
        input.extend(
            paths
                .iter()
                .filter(|path| {
                    indexed.contains(*path)
                        && crate::git_marker::present(&worktree.join(path.as_os_str()).join(".git"))
                            .unwrap_or(false)
                })
                .cloned(),
        );
        let command = self.stage_command(worktree, &input)?;
        Ok(self.run_mutation(&command, paths, MutationScope::AllOrNothing, cancellation))
    }

    /// Why `git add` would refuse one of these untracked paths, which
    /// `update-index` would add or report staged regardless: it no longer
    /// exists, it is ignored, perhaps only since status listed it, or it lies
    /// inside a submodule, one of `gitlinks`, which `--replace` would
    /// overwrite.
    fn untracked_refusal(
        &self,
        worktree: &Path,
        untracked: &[RepoPath],
        gitlinks: &HashSet<Vec<u8>>,
        cancellation: &CancellationToken,
    ) -> Result<Option<String>, RepositoryError> {
        // `git add` refuses the whole request for a path that matches
        // nothing; update-index would report it staged.
        if let Some(ghost) = untracked.iter().find(|path| {
            fs::symlink_metadata(worktree.join(path.as_os_str()))
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        }) {
            return Ok(Some(format!(
                "{ghost}: path does not match anything known to git"
            )));
        }
        // check-ignore rejects --literal-pathspecs. Git reads magic only at
        // the start of a pathspec, so a "./" prefix keeps ":(top)x" literal.
        // --no-index skips matching each path against the whole index, which
        // these paths are not in; a path beyond a symlink still fails here.
        let mut input = Vec::new();
        for path in untracked {
            input.extend_from_slice(b"./");
            input.extend_from_slice(path.as_bytes());
            input.push(0);
        }
        let command = self
            .git_read(worktree, ["check-ignore", "--no-index", "-z", "--stdin"])
            .stdin(input);
        let output = self.run(&command, cancellation)?;
        match output.exit_code {
            // No path is ignored.
            Some(1) => {}
            Some(0) => {
                let first = output.stdout.split(|byte| *byte == 0).next();
                let ignored = first
                    .and_then(|name| name.strip_prefix(b"./"))
                    .and_then(|name| RepoPath::from_bytes(name).ok());
                return match ignored {
                    Some(path) => Ok(Some(format!("{path}: path is ignored"))),
                    None => Err(RepositoryError::InvalidOutput {
                        field: "check_ignore",
                        reason: "an ignored path was not one this sent".into(),
                    }),
                };
            }
            _ => return Err(git_failure(&command, output).into()),
        }

        // A file at an enclosing directory is a legitimate replacement; a
        // gitlink there, whether or not its commit is present, is a submodule.
        for path in untracked {
            let bytes = path.as_bytes();
            let submodule = bytes
                .iter()
                .enumerate()
                .filter(|(_, byte)| **byte == b'/')
                .map(|(end, _)| &bytes[..end])
                .find(|directory| gitlinks.contains(*directory));
            if let Some(directory) = submodule {
                let directory = String::from_utf8_lossy(directory);
                return Ok(Some(format!("{path}: path is in submodule '{directory}'")));
            }
        }
        Ok(None)
    }

    /// The index's gitlinks, from one listing of the whole index, or `None`
    /// when that listing exceeds the normal output bound. Git before 2.51
    /// cannot report a single entry's mode through `cat-file`, and a
    /// path-limited `ls-files` would list every entry under each directory.
    fn index_gitlinks(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<Option<HashSet<Vec<u8>>>, RepositoryError> {
        let command = self.git_literal_read(worktree, ["ls-files", "-s", "-z"]);
        Ok(self
            .membership_census(
                &command,
                |output| parse_index_entries(&output.stdout),
                cancellation,
            )?
            .map(|entries| {
                entries
                    .into_iter()
                    .filter(|entry| entry.mode == GITLINK_MODE)
                    .map(|entry| entry.path.as_bytes().to_vec())
                    .collect()
            }))
    }

    /// The pathspecs a worktree-side mutation can actually match.
    ///
    /// `git restore --worktree` resolves a pathspec against the index and the
    /// working tree, never against HEAD. The source half of a *staged* rename
    /// is in neither — only HEAD still has that name — so listing it makes
    /// `restore` exit 1 having restored nothing, for the whole selection, and
    /// staging it would do nothing while reporting it staged. Whether the source
    /// is matchable is a property of the index at this moment rather than of
    /// the selection, which is why it is asked here and not at the point the
    /// selection was built: the same [`PathSelection`] names an unmatchable
    /// source while the rename is staged and a matchable one once it is not,
    /// and the unstaged rename genuinely has to be staged as a pair.
    fn matchable_pathspecs(
        &self,
        index_listing: &CommandSpec,
        selection: &[PathSelection],
        cancellation: &CancellationToken,
    ) -> Result<Vec<RepoPath>, RepositoryError> {
        let sources: Vec<RepoPath> = selection
            .iter()
            .filter_map(|entry| entry.old_path.clone())
            .collect();
        let indexed = if sources.is_empty() {
            HashSet::new()
        } else {
            self.index_membership(index_listing, &sources, false, cancellation)?
                .into_iter()
                .map(|(path, _)| path)
                .collect()
        };
        let mut paths = Vec::with_capacity(selection.len() + indexed.len());
        let mut seen = HashSet::new();
        for entry in selection {
            let source = entry
                .old_path
                .as_ref()
                .filter(|source| indexed.contains(*source));
            for path in [source, Some(&entry.path)].into_iter().flatten() {
                if seen.insert(path.clone()) {
                    paths.push(path.clone());
                }
            }
        }
        Ok(paths)
    }

    pub fn unstage(
        &self,
        request: &UnstageRequest,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        // Keep the actual mutation protected even if its UI task is dropped.
        let _protection = crate::worktree_cleanup::protect(&request.worktree)
            .map_err(|error| ValidationError::Io(error.to_string()))?;
        let paths = selection_pathspecs(&request.selection);
        if paths.is_empty() {
            return Err(ValidationError::EmptySelection.into());
        }
        if let Some(head) = self.resolve_head(&request.worktree, cancellation)? {
            // Refuse the whole request up front when any selected path
            // matches nothing git knows — the index, or the HEAD tree for
            // renamed-away sources — rather than reporting a ghost as applied.
            let membership = self.index_membership(
                &self.git_literal_read(&request.worktree, ["ls-files", "-t", "-z"]),
                &paths,
                false,
                cancellation,
            )?;
            let skip_worktree = membership.iter().any(|(_, skip)| *skip);
            let indexed: HashSet<_> = membership.into_iter().map(|(path, _)| path).collect();
            let in_head: HashMap<_, _> = self
                .head_tree_entries(&request.worktree, &head, &paths, cancellation)?
                .into_iter()
                .map(|entry| (entry.path.clone(), entry))
                .collect();
            if let Some(ghost) = paths
                .iter()
                .find(|path| !indexed.contains(*path) && !in_head.contains_key(*path))
            {
                return Ok(MutationOutcome::NotApplied {
                    failure: MutationFailure::Rejected {
                        reason: format!("{ghost}: path does not match anything known to git"),
                    },
                });
            }
            let command = if skip_worktree
                || self.sparse_checkout(&request.worktree, cancellation)?
            {
                // `reset` keeps skip-worktree on an entry and sets it on one
                // it restores outside the sparse checkout. Without it the
                // next stage would record that absent file as deleted. This
                // path costs selected paths times index entries.
                self.git_pathspec_mutation(
                    &request.worktree,
                    ["reset", "--no-refresh", "--quiet", head.as_str()],
                    &paths,
                )
            } else {
                // Put back each path's HEAD entry, or drop one HEAD lacks, in
                // one index write, looking each path up directly. Like
                // `reset --no-refresh`, this leaves stat data for the next
                // status to refresh.
                let absent = "0".repeat(head.as_str().len());
                let mut input = Vec::new();
                for path in &paths {
                    let entry = match in_head.get(path) {
                        Some(entry) => format!("{:o} {}\t", entry.mode, entry.oid.as_str()),
                        None => format!("0 {absent}\t"),
                    };
                    input.extend_from_slice(entry.as_bytes());
                    input.extend_from_slice(path.as_bytes());
                    input.push(0);
                }
                self.git_literal_mutation(&request.worktree, ["update-index", "-z", "--index-info"])
                    .stdin(input)
            };
            return Ok(self.run_mutation(
                &command,
                paths,
                MutationScope::AllOrNothing,
                cancellation,
            ));
        }
        // An unborn branch has no HEAD to restore from. Remove only selected
        // indexed paths without inspecting working files (`rm --cached` would
        // refresh their stat data and refuse a file edited since staging).
        let indexed = self.indexed_paths(&request.worktree, &paths, cancellation)?;
        if indexed.is_empty() {
            return Ok(MutationOutcome::Applied { paths: Vec::new() });
        }
        let command = self
            .git_literal_mutation(
                &request.worktree,
                ["update-index", "--force-remove", "-z", "--stdin"],
            )
            .stdin(pathspec_input(&indexed));
        Ok(self.run_mutation(&command, indexed, MutationScope::AllOrNothing, cancellation))
    }

    /// Applies hunks of one file's diff to its index entry, leaving the
    /// working tree alone: staging or unstaging part of a file.
    ///
    /// The request carries only the `@@` sections; the header naming the
    /// file is written here, from the validated path, so a patch can never
    /// reach another one. `git apply` checks every context line against the
    /// index and writes it once or not at all, so a hunk built from a
    /// comparison the index has since moved past is refused, not misapplied.
    pub fn apply_index_patch(
        &self,
        request: &IndexPatchRequest,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        // Keep the actual mutation protected even if its UI task is dropped.
        let _protection = crate::worktree_cleanup::protect(&request.worktree)
            .map_err(|error| ValidationError::Io(error.to_string()))?;
        let worktree = request.worktree.as_path();
        let path = &request.path;
        let rejected = |reason: String| {
            Ok(MutationOutcome::NotApplied {
                failure: MutationFailure::Rejected { reason },
            })
        };
        if let Err(problem) = validate_hunks(&request.hunks) {
            return rejected(format!("{path}: {problem}"));
        }
        if let Some(text) = &request.worktree_text {
            // The new lines are the working file's bytes, as shown. Where
            // Git's clean filters would change those bytes on staging, as
            // autocrlf, an eol attribute or LFS do, they are not what
            // staging the file would record.
            let hash = |filter: OsString| {
                let arguments = [OsString::from("hash-object"), filter, "--stdin".into()];
                self.run_checked(
                    &self
                        .git_literal_read(worktree, arguments)
                        .stdin(text.as_bytes()),
                    cancellation,
                )
                .map(|output| output.stdout)
            };
            let mut filtered = OsString::from("--path=");
            filtered.push(path.as_os_str());
            if hash(filtered)? != hash("--no-filters".into())? {
                return rejected(format!(
                    "{path}: Git converts this file when staging it, so stage the whole file"
                ));
            }
        }
        let mut entry = OsString::from(":0:");
        entry.push(path.as_os_str());
        let index = self.run(
            &self.git_literal_read(worktree, [OsString::from("cat-file"), "blob".into(), entry]),
            cancellation,
        )?;
        if !index.success || index.stdout != request.index.as_bytes() {
            return rejected(format!(
                "{path} changed in the index since this diff was read; try again once it refreshes"
            ));
        }
        let name = |side: &[u8]| {
            let mut name = side.to_vec();
            name.extend_from_slice(path.as_bytes());
            quote_patch_name(&name)
        };
        let (old, new) = (name(b"a/"), name(b"b/"));
        let mut patch = b"diff --git ".to_vec();
        for (part, separator) in [(&old, &b" "[..]), (&new, b"\n--- "), (&old, b"\n+++ ")] {
            patch.extend_from_slice(part);
            patch.extend_from_slice(separator);
        }
        patch.extend_from_slice(&new);
        patch.push(b'\n');
        patch.extend_from_slice(request.hunks.as_bytes());
        let command = self
            .git_mutation(worktree, ["apply", "--cached", "--whitespace=nowarn", "-"])
            .stdin(patch);
        Ok(self.run_mutation(
            &command,
            vec![path.clone()],
            MutationScope::AllOrNothing,
            cancellation,
        ))
    }

    /// Whether `core.sparseCheckout` is on for this worktree.
    fn sparse_checkout(
        &self,
        worktree: &Path,
        cancellation: &CancellationToken,
    ) -> Result<bool, RepositoryError> {
        let command = self.git_read(
            worktree,
            ["config", "--type=bool", "--get", "core.sparseCheckout"],
        );
        let output = self.run(&command, cancellation)?;
        match output.exit_code {
            // Unset.
            Some(1) => Ok(false),
            Some(0) => Ok(output.stdout.trim_ascii() == b"true"),
            _ => Err(git_failure(&command, output).into()),
        }
    }

    /// Filters a selection down to the paths the index actually contains,
    /// preserving the caller's order.
    fn indexed_paths(
        &self,
        worktree: &Path,
        paths: &[RepoPath],
        cancellation: &CancellationToken,
    ) -> Result<Vec<RepoPath>, RepositoryError> {
        Ok(self
            .index_membership(
                &self.git_literal_read(worktree, ["ls-files", "-t", "-z"]),
                paths,
                false,
                cancellation,
            )?
            .into_iter()
            .map(|(path, _)| path)
            .collect())
    }

    /// The selected paths the index contains, in the caller's order, each
    /// with whether its entry is skip-worktree.
    fn index_membership(
        &self,
        index_listing: &CommandSpec,
        paths: &[RepoPath],
        require_complete: bool,
        cancellation: &CancellationToken,
    ) -> Result<Vec<(RepoPath, bool)>, RepositoryError> {
        let parse = |output: &ProcessOutput| {
            if require_complete && !output.stderr.is_empty() {
                return Err(GitParseError::IndexListingDiagnostics);
            }
            parse_tagged_index_paths(&output.stdout)
        };
        let mut listed = HashMap::new();
        let mut census = None;
        if bounded_pathspec_batches(paths).nth(1).is_some() {
            // Matching many literal pathspecs makes Git compare every index
            // entry against the selection, once again for each argv batch.
            // A single bounded census avoids that quadratic matching cost.
            census = self.membership_census(index_listing, parse, cancellation)?;
        }
        if let Some(entries) = census {
            listed.extend(entries);
        } else {
            // ls-files has no stdin pathspec support. Bound both argv and
            // stdout by querying selected literal paths in small batches; a
            // one-file operation must not enumerate a large repository index.
            for batch in bounded_pathspec_batches(paths) {
                let command = index_listing
                    .clone()
                    .arg("--")
                    .args(batch.iter().map(|path| path.as_os_str()));
                let output = self.run_checked(&command, cancellation)?;
                let parsed = parse(&output);
                listed.extend(invalid_output(parsed, output)?);
            }
        }
        Ok(paths
            .iter()
            .filter_map(|path| Some((path.clone(), *listed.get(path)?)))
            .collect())
    }

    /// The selected paths' entries in a commit's tree, in the caller's order.
    /// Renamed-away sources live here even after leaving the index, so this
    /// is the second half of "matches something git knows".
    fn head_tree_entries(
        &self,
        worktree: &Path,
        revision: &Oid,
        paths: &[RepoPath],
        cancellation: &CancellationToken,
    ) -> Result<Vec<TreeEntry>, RepositoryError> {
        let mut listed = HashMap::new();
        let mut census = None;
        if bounded_pathspec_batches(paths).nth(1).is_some() {
            let command =
                self.git_literal_read(worktree, ["ls-tree", "-r", "-z", revision.as_str()]);
            census = self.membership_census(
                &command,
                |output| parse_tree_entries(&output.stdout),
                cancellation,
            )?;
        }
        if let Some(entries) = census {
            listed.extend(entries.into_iter().map(|entry| (entry.path.clone(), entry)));
        } else {
            for batch in bounded_pathspec_batches(paths) {
                let mut arguments = vec![
                    OsString::from("ls-tree"),
                    OsString::from("-r"),
                    OsString::from("-z"),
                    OsString::from(revision.as_str()),
                    OsString::from("--"),
                ];
                arguments.extend(batch.iter().map(|path| path.as_os_str().to_owned()));
                let command = self.git_literal_read(worktree, arguments);
                let output = self.run_checked(&command, cancellation)?;
                let parsed = parse_tree_entries(&output.stdout);
                let entries = invalid_output(parsed, output)?;
                listed.extend(entries.into_iter().map(|entry| (entry.path.clone(), entry)));
            }
        }
        Ok(paths
            .iter()
            .filter_map(|path| listed.get(path).cloned())
            .collect())
    }

    /// A large selection can use one name census while it fits the normal
    /// process-output bound. Never use a truncated census to decide absence:
    /// an oversized repository falls back to selected-path queries instead.
    /// Membership of a small selection skips the census, so selecting one
    /// file does not enumerate hundreds of thousands of unrelated names.
    fn membership_census<T>(
        &self,
        command: &CommandSpec,
        parse: impl FnOnce(&ProcessOutput) -> Result<Vec<T>, GitParseError>,
        cancellation: &CancellationToken,
    ) -> Result<Option<Vec<T>>, RepositoryError> {
        let output = match self.executor.execute(command, cancellation) {
            Ok(output) if output.success => output,
            Ok(output) => return Err(git_failure(command, output).into()),
            Err(failure)
                if failure.kind == ProcessFailureKind::OutputLimit
                    && !cancellation.is_cancelled() =>
            {
                return Ok(None);
            }
            Err(failure) => {
                log_git_failure(command, &failure);
                return Err(failure.into());
            }
        };
        let parsed = parse(&output);
        Ok(Some(invalid_output(parsed, output)?))
    }

    /// Restores tracked paths from the index and deletes untracked files.
    ///
    /// This destroys work that exists nowhere else, so it refuses to run
    /// without the caller's confirmation and never removes a directory.
    pub fn discard(
        &self,
        request: &DiscardRequest,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        self.discard_in(request, None, cancellation)
    }

    pub(crate) fn discard_in(
        &self,
        request: &DiscardRequest,
        selected: Option<&fs_safety::Root>,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        if !request.confirmed {
            return Err(ValidationError::ConfirmationRequired.into());
        }
        if !request.worktree.is_absolute() {
            return Err(
                ValidationError::InvalidWorktree(request.worktree.display().to_string()).into(),
            );
        }
        if request.tracked.is_empty() && request.untracked.is_empty() {
            return Err(ValidationError::EmptySelection.into());
        }
        let checkout = DiscardCheckout::open(&request.worktree, selected)?;
        checkout.validate_repository(self, cancellation)?;
        let _protection = crate::worktree_cleanup::protect(checkout.root.path())
            .map_err(|error| ValidationError::Io(error.to_string()))?;
        if let Some(protection) = &_protection
            && !protection
                .protects_root(&checkout.root)
                .map_err(|error| ValidationError::Io(error.to_string()))?
        {
            return Err(ValidationError::Io("the checkout changed during discard".into()).into());
        }
        let mut seen = HashSet::new();
        let untracked: Vec<_> = request
            .untracked
            .iter()
            .filter(|path| seen.insert(*path))
            .cloned()
            .collect();
        let mut applied = Vec::new();

        let mut index_lock = match checkout.lock_index() {
            Ok(lock) => lock,
            Err(error) if request.tracked.is_empty() => {
                return Ok(report_discard(
                    applied,
                    discard_failures(&untracked, format!("cannot protect the index: {error}")),
                ));
            }
            Err(error) => {
                return Ok(MutationOutcome::NotApplied {
                    failure: MutationFailure::Rejected { reason: error },
                });
            }
        };
        let scratch =
            tempfile::tempdir().map_err(|error| ValidationError::Io(error.to_string()))?;
        let index = scratch.path().join("index");
        checkout.copy_index(&index)?;
        let git = checkout.git(self, &index, &request.tracked, cancellation)?;
        let index_listing = read_options(git.clone()).args([
            "-c",
            "advice.sparseIndexExpanded=false",
            "ls-files",
            "-t",
            "-z",
        ]);
        let tracked = self.matchable_pathspecs(&index_listing, &request.tracked, cancellation)?;
        if !tracked.is_empty() {
            if let Err(reason) = index_lock.check() {
                return Ok(MutationOutcome::NotApplied {
                    failure: MutationFailure::Rejected { reason },
                });
            }
            checkout.check_locations()?;
            let command = checkout.restore(git, scratch.path(), &tracked)?;
            // A failed restore can leave an unknown subset applied. Never
            // unlink the untracked half when Git did not confirm success.
            match self.run_mutation(
                &command,
                tracked,
                MutationScope::AtomicRefusal,
                cancellation,
            ) {
                MutationOutcome::Applied { mut paths } => applied.append(&mut paths),
                outcome => return Ok(outcome),
            }
        }

        let mut failures = (|| {
            // The confirmation may have outlived the snapshot. Re-establish
            // tracking under the lock, before deleting any untracked file.
            if untracked.is_empty() {
                return Vec::new();
            }
            if let Err(error) = checkout.check_locations() {
                return discard_failures(&untracked, error.to_string());
            }
            // Older Git can exit successfully after an index expansion
            // error and leave tracked names out of the listing.
            let tracked_now =
                match self.index_membership(&index_listing, &untracked, true, cancellation) {
                    Ok(paths) => paths
                        .into_iter()
                        .map(|(path, _)| path)
                        .collect::<HashSet<_>>(),
                    Err(error) => {
                        return discard_failures(
                            &untracked,
                            format!("could not verify that the path is still untracked: {error}"),
                        );
                    }
                };
            if let Err(error) = checkout.check_locations() {
                return discard_failures(&untracked, error.to_string());
            }
            // A refused directory does not prevent independent selected files
            // being attempted. Cancellation or loss of the index lock ends the
            // remaining batch, whose paths are still known untouched.
            let mut failures = Vec::new();
            for (position, path) in untracked.iter().enumerate() {
                let protected = if cancellation.is_cancelled() {
                    Err("discard cancelled before deletion".to_owned())
                } else {
                    checkout
                        .check_locators()
                        .map_err(|error| error.to_string())
                        .and_then(|()| index_lock.check())
                };
                if let Err(reason) = protected {
                    failures.extend(discard_failures(&untracked[position..], reason));
                    break;
                }
                if tracked_now.contains(path) {
                    failures.push(MutationFailure::Path {
                        path: path.clone(),
                        reason: "the path is tracked now but was untracked when it was selected"
                            .into(),
                    });
                    continue;
                }
                match delete_untracked(&checkout.root, path) {
                    Ok(()) => applied.push(path.clone()),
                    Err(failure) => failures.push(failure),
                }
            }
            failures
        })();
        if let Err(reason) = index_lock.release() {
            let cleanup = format!("could not release the discard index lock: {reason}");
            if applied.is_empty()
                && let Some(MutationFailure::Path { reason, .. }) = failures.first_mut()
            {
                // A wholly refused discard presents its first path failure.
                // Keep lock cleanup diagnostics visible there as well.
                reason.push_str("; ");
                reason.push_str(&cleanup);
            } else {
                failures.push(MutationFailure::Rejected { reason: cleanup });
            }
        }
        Ok(report_discard(applied, failures))
    }

    pub fn commit_command(&self, request: &CommitRequest) -> Result<CommandSpec, ValidationError> {
        if request.message.trim().is_empty() {
            return Err(ValidationError::EmptyCommitMessage);
        }
        Ok(self
            .git_mutation(
                &request.worktree,
                // The message travels on stdin so that no length limit,
                // quoting rule, or temporary file is involved.
                //
                // `whitespace`, not `strip`, and for the same reason Git itself
                // defaults `--file` to it: `strip` removes every line beginning
                // with `core.commentChar`, which is what an editor session
                // needs and is silent data loss for a message that was never in
                // an editor. A message beginning `#42 fix the thing` would be
                // committed without its first line, and one written entirely in
                // such lines would be committed as empty.
                ["commit", "--file=-", "--cleanup=whitespace"],
            )
            .stdin(request.message.clone().into_bytes()))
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

    fn scan_worktree_conflict_markers(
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

    /// Abandons the operation the worktree stopped in, restoring what it
    /// held before the operation began. Resolutions already made are lost,
    /// which is why the panel asks first.
    ///
    /// `expected` is the operation the user saw; a worktree that has since
    /// moved on to a different one, or finished, is refused rather than
    /// having whatever it is in now abandoned.
    pub fn abort_operation(
        &self,
        worktree: &Path,
        expected: OperationKind,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        let _protection = crate::worktree_cleanup::protect(worktree)
            .map_err(|error| ValidationError::Io(error.to_string()))?;
        if let Some(refusal) = self.operation_refusal(worktree, expected, cancellation)? {
            return Ok(refusal);
        }
        let command = self.git_mutation(worktree, [expected.command(), "--abort"]);
        Ok(self.run_mutation(
            &command,
            Vec::new(),
            MutationScope::AllOrNothing,
            cancellation,
        ))
    }

    /// Resumes the operation the worktree stopped in, once its conflicts are
    /// resolved and staged: `git <operation> --continue`, which commits the
    /// staged step and applies the rest.
    ///
    /// Git asks an editor for the message of the step it commits, and there
    /// is no terminal to show one in. The editor given instead writes
    /// `message` once, when there is one, so the first commit records what
    /// the user wrote and any later step, such as a `reword`, keeps the
    /// message Git prepared for it.
    ///
    /// A step that commits and then stops at the next conflict exits
    /// non-zero, yet HEAD has moved on: that is progress, and is reported as
    /// applied rather than as a failure.
    pub fn continue_operation(
        &self,
        worktree: &Path,
        expected: OperationKind,
        message: Option<&str>,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        let _protection = crate::worktree_cleanup::protect(worktree)
            .map_err(|error| ValidationError::Io(error.to_string()))?;
        if let Some(refusal) = self.operation_refusal(worktree, expected, cancellation)? {
            return Ok(refusal);
        }
        // The message goes to the first commit Git opens an editor for,
        // which is this step's only when something is staged for it. With
        // nothing staged Git commits nothing here, or drops the step, and
        // the first editor would be a later reword or squash step's.
        let message = match message
            .map(str::trim_end)
            .filter(|message| !message.is_empty())
        {
            Some(message) if self.has_staged_changes(worktree, cancellation)? => Some(message),
            _ => None,
        };
        let staging = message
            .map(|message| -> Result<_, RepositoryError> {
                let directory =
                    tempfile::tempdir().map_err(|error| ValidationError::Io(error.to_string()))?;
                let path = directory.path().join("message");
                fs::write(&path, format!("{message}\n"))
                    .map_err(|error| ValidationError::Io(error.to_string()))?;
                Ok((directory, path))
            })
            .transpose()?;
        let mut command = self
            .git_mutation(worktree, [expected.command(), "--continue"])
            .env("GIT_SEQUENCE_EDITOR", "true");
        command = match &staging {
            // Git runs an editor containing shell syntax as `sh -c '<editor>
            // "$@"'`, so `$1` is the file it asks to have edited.
            Some((_, path)) => command
                .env(
                    "GIT_EDITOR",
                    r#"m=$CAGENTS_CONTINUE_MESSAGE; if test -f "$m"; then mv -f "$m" "$1"; fi; :"#,
                )
                .env("CAGENTS_CONTINUE_MESSAGE", path.as_os_str()),
            None => command.env("GIT_EDITOR", "true"),
        };
        self.run_step(worktree, &command, cancellation)
    }

    /// Drops the step a cherry-pick, revert or rebase stopped at and goes on
    /// with the rest: `git <operation> --skip`. This is how a pick whose
    /// changes are already present, so that nothing is left to commit, is
    /// concluded; Git refuses to commit it empty.
    pub fn skip_operation(
        &self,
        worktree: &Path,
        expected: OperationKind,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        let _protection = crate::worktree_cleanup::protect(worktree)
            .map_err(|error| ValidationError::Io(error.to_string()))?;
        if expected == OperationKind::Merge {
            return Ok(MutationOutcome::NotApplied {
                failure: MutationFailure::Rejected {
                    reason: "a merge has no step to skip".into(),
                },
            });
        }
        if let Some(refusal) = self.operation_refusal(worktree, expected, cancellation)? {
            return Ok(refusal);
        }
        let command = self
            .git_mutation(worktree, [expected.command(), "--skip"])
            .env("GIT_EDITOR", "true")
            .env("GIT_SEQUENCE_EDITOR", "true");
        self.run_step(worktree, &command, cancellation)
    }

    /// Runs a command that advances a stopped operation. One that exits
    /// non-zero after moving HEAD stopped at a later step's conflict, which
    /// the next snapshot shows; only one that left HEAD where it was failed.
    fn run_step(
        &self,
        worktree: &Path,
        command: &CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<MutationOutcome, RepositoryError> {
        let before = self.resolve_head(worktree, cancellation)?;
        let outcome = self.run_mutation(
            command,
            Vec::new(),
            MutationScope::AllOrNothing,
            cancellation,
        );
        if matches!(outcome, MutationOutcome::Applied { .. }) {
            return Ok(outcome);
        }
        if !matches!(self.resolve_head(worktree, cancellation), Ok(after) if after != before) {
            return Ok(outcome);
        }
        // HEAD moved, so at least one step was committed. Stopping at the
        // next step's conflict is how a sequence asks for help, not a
        // failure; anything else that stopped it is reported with the
        // progress.
        let unmerged = self.run_checked(
            &self.git_literal_read(worktree, ["ls-files", "--unmerged", "-z"]),
            cancellation,
        );
        Ok(match (outcome, unmerged) {
            (_, Ok(output)) if !output.stdout.is_empty() => {
                MutationOutcome::Applied { paths: Vec::new() }
            }
            (
                MutationOutcome::NotApplied { failure }
                | MutationOutcome::OutcomeUnknown { failure },
                _,
            ) => MutationOutcome::PartiallyApplied {
                paths: Vec::new(),
                failures: vec![failure],
            },
            (outcome, _) => outcome,
        })
    }

    /// A refusal when the worktree is not in the `expected` operation.
    fn operation_refusal(
        &self,
        worktree: &Path,
        expected: OperationKind,
        cancellation: &CancellationToken,
    ) -> Result<Option<MutationOutcome>, RepositoryError> {
        let current = self.operation_state(worktree, false, cancellation)?;
        if current
            .as_ref()
            .is_some_and(|current| current.kind == expected)
        {
            return Ok(None);
        }
        let reason = match current {
            Some(current) => format!(
                "the worktree is in a {} now, not a {}",
                current.kind.noun(),
                expected.noun()
            ),
            None => format!("there is no {} in progress", expected.noun()),
        };
        Ok(Some(MutationOutcome::NotApplied {
            failure: MutationFailure::Rejected { reason },
        }))
    }

    /// Commits the index, reconciling the outcome against HEAD.
    pub fn commit(
        &self,
        request: &CommitRequest,
        cancellation: &CancellationToken,
    ) -> Result<CommitOutcome, RepositoryError> {
        self.commit_with_amend(request, false, cancellation)
    }

    pub fn commit_with_amend(
        &self,
        request: &CommitRequest,
        amend: bool,
        cancellation: &CancellationToken,
    ) -> Result<CommitOutcome, RepositoryError> {
        // Keep the actual mutation protected even if its UI task is dropped.
        let _protection = crate::worktree_cleanup::protect(&request.worktree)
            .map_err(|error| ValidationError::Io(error.to_string()))?;
        let mut command = self.commit_command(request)?;
        if amend {
            command = command.arg("--amend");
        }
        if !amend
            && !self.has_staged_changes(&request.worktree, cancellation)?
            && !self.has_pending_merge(&request.worktree, cancellation)?
        {
            return Ok(CommitOutcome::NotCreated {
                failure: MutationFailure::Rejected {
                    reason: "there are no staged changes to commit".into(),
                },
            });
        }
        let before = self.resolve_head(&request.worktree, cancellation)?;
        let failure = match self.run(&command, cancellation) {
            Ok(output) if output.success => None,
            Ok(output) => Some(MutationFailure::from(git_failure(&command, output))),
            // A process that never started cannot have committed.
            Err(failure) if !failure.started => {
                return Ok(CommitOutcome::NotCreated {
                    failure: failure.into(),
                });
            }
            Err(failure) => Some(MutationFailure::from(failure)),
        };
        // HEAD is the only authority on whether the commit exists: a failing
        // post-commit hook, or a cancellation after `git commit` already wrote
        // the object, both leave a real commit behind. The reconciliation runs
        // under a fresh token so a cancelled operation still learns the truth.
        let reconciliation = CancellationToken::new();
        let after = match self.resolve_head(&request.worktree, &reconciliation) {
            Ok(after) => after,
            Err(error) => {
                return Ok(CommitOutcome::OutcomeUnknown {
                    failure: failure.unwrap_or_else(|| {
                        MutationFailure::Process(repository_warning(&self.git, error))
                    }),
                });
            }
        };
        let moved = match &after {
            Some(oid) if Some(oid) != before.as_ref() => Some(oid),
            // An identical amend can produce the same object within one second.
            Some(oid) if amend && failure.is_none() => Some(oid),
            _ => None,
        };
        let Some(oid) = moved else {
            return Ok(match failure {
                Some(failure) => CommitOutcome::NotCreated { failure },
                None => CommitOutcome::OutcomeUnknown {
                    failure: MutationFailure::Rejected {
                        reason: "git reported success but HEAD did not move".into(),
                    },
                },
            });
        };
        let Some(failure) = failure else {
            // Git exited 0, which is Git saying it made this commit, and the
            // ref it moved is the one it made. A hook is entitled to rewrite
            // the message Git stored — prepending a ticket prefix is the whole
            // purpose of `prepare-commit-msg`, and reflowing one is a
            // `commit-msg` hook's — so no comparison against the message this
            // call sent can be the authority here. Making one the authority
            // reported every commit in such a repository as a failure.
            return Ok(CommitOutcome::Created {
                oid: oid.clone(),
                warnings: Vec::new(),
            });
        };
        // Git failed and HEAD moved anyway. Either this call's commit object
        // was written before whatever failed — a cancellation arriving after
        // `git commit` had already updated the ref — or the user's own
        // terminal committed in this worktree, which `MutationLocks` cannot
        // exclude, and claiming that object id would attribute a stranger's
        // commit, with a stranger's message and contents, to this call.
        //
        // The stored message is the only evidence there is, and it points one
        // way only: finding the message this call sent identifies the commit
        // as this call's, while not finding it establishes nothing, because a
        // hook may have rewritten it. So a match is reported as created with
        // the failure demoted to a warning, and everything else — a mismatch,
        // or a reconciliation read that failed itself — is the unknown outcome
        // it really is, rather than a claim in either direction. A read is
        // never allowed to turn a mutation that completed into an error.
        if matches!(
            self.carries_sent_message(&request.worktree, oid, &request.message, &reconciliation),
            Ok(true)
        ) {
            return Ok(CommitOutcome::Created {
                oid: oid.clone(),
                warnings: vec![failure],
            });
        }
        Ok(CommitOutcome::OutcomeUnknown { failure })
    }

    /// True when the commit at `oid` carries the message this call sent.
    ///
    /// Positive evidence of authorship and nothing more. A `commit-msg` hook
    /// may append to a message — a `Change-Id` trailer is the common case — so
    /// the sent message is looked for as a prefix rather than as an equal, and
    /// both sides are cleaned the way `--cleanup=whitespace` cleaned the one
    /// Git stored. A hook that *prepends*, *reflows* or replaces the message
    /// makes this false for a commit this call did write, which is why a false
    /// answer is never read as "someone else wrote it".
    fn carries_sent_message(
        &self,
        worktree: &Path,
        oid: &Oid,
        message: &str,
        cancellation: &CancellationToken,
    ) -> Result<bool, RepositoryError> {
        let command = self.git_read(
            worktree,
            [
                OsString::from("log"),
                OsString::from("-z"),
                OsString::from("--max-count=1"),
                OsString::from("--format=%B"),
                OsString::from("--end-of-options"),
                OsString::from(oid.as_str()),
            ],
        );
        let output = self.run_checked(&command, cancellation)?;
        // `-z` terminates the record, so the stored message is exactly what
        // precedes the NUL and no trailing newline has to be guessed at.
        let stored = output.stdout.strip_suffix(&[0]).unwrap_or(&output.stdout);
        Ok(cleanup_whitespace(&String::from_utf8_lossy(stored))
            .starts_with(&cleanup_whitespace(message)))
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
    fn run_mutation(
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

    /// Runs one Git command, recording a failure to *launch* it. The exit code
    /// is left to the caller, because several Git commands answer a question
    /// with a non-zero exit rather than by failing.
    fn run(
        &self,
        command: &CommandSpec,
        cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        self.executor
            .execute(command, cancellation)
            .inspect_err(|failure| log_git_failure(command, failure))
    }

    fn run_checked(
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

    fn git_read<I, S>(&self, repository: &Path, arguments: I) -> CommandSpec
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        read_options(self.git_base(repository, false)).args(arguments)
    }

    /// A read that receives a [`RepoPath`].
    fn git_literal_read<I, S>(&self, repository: &Path, arguments: I) -> CommandSpec
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        read_options(self.git_base(repository, true)).args(arguments)
    }

    fn git_mutation<I, S>(&self, repository: &Path, arguments: I) -> CommandSpec
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.git_base(repository, false).args(arguments)
    }

    /// A mutation that receives a [`RepoPath`].
    fn git_literal_mutation<I, S>(&self, repository: &Path, arguments: I) -> CommandSpec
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
        command
            .args(["-c", "core.fsmonitor=false"])
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_PAGER", "cat")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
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
fn git_failure(command: &CommandSpec, output: ProcessOutput) -> ProcessFailure {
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
fn log_git_failure(command: &CommandSpec, failure: &ProcessFailure) {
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
fn read_options(command: CommandSpec) -> CommandSpec {
    command
        .args(["--no-optional-locks", "-c", "diff.autoRefreshIndex=false"])
        .env("GIT_OPTIONAL_LOCKS", "0")
}

/// Git read commands lack stdin pathspec support. Keep each argv far below
/// ARG_MAX including argument-pointer overhead; preserve order between batches.
fn bounded_pathspec_batches(paths: &[RepoPath]) -> impl Iterator<Item = &[RepoPath]> {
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
fn pathspec_input(paths: &[RepoPath]) -> Vec<u8> {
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
/// Never publish file bytes or remove a foreign/stale lock. A crash leaves
/// the same stale-lock evidence Git itself leaves, requiring explicit recovery.
pub struct GitFileLock {
    parent: fs_safety::Root,
    name: OsString,
    file: fs::File,
    version: (u64, u64, u64, i64, i64, i64, i64),
    active: bool,
}

impl GitFileLock {
    /// Git removed the containing administrative directory itself.
    pub(crate) fn retired_with_directory(&mut self) {
        self.active = false;
    }

    #[cfg(any(test, feature = "host"))]
    pub(crate) fn acquire(index: &Path) -> Result<Self, String> {
        if !index.is_absolute() {
            return Err("Git reported a relative index path".into());
        }
        let parent = index.parent().ok_or("Git reported no index parent")?;
        let parent = fs_safety::Root::open(parent).map_err(|error| error.to_string())?;
        let name = index.file_name().ok_or("Git reported no index name")?;
        Self::acquire_in(parent, name)
    }

    /// Lock an actual registered administrative directory already retained by
    /// its common namespace, without reopening a mutable checkout locator.
    pub fn acquire_beneath(parent: &fs_safety::Root, name: &OsStr) -> Result<Self, String> {
        if !matches!(
            (
                Path::new(name).components().next(),
                Path::new(name).components().count()
            ),
            (Some(std::path::Component::Normal(_)), 1)
        ) {
            return Err("Git lock name must be one ordinary component".into());
        }
        Self::acquire_in(parent.try_clone().map_err(|error| error.to_string())?, name)
    }

    /// Acquire through the same retained admin directory as the Git reader.
    /// Share the canonical one-component guard and retained-root writer.
    pub(crate) fn acquire_at(
        parent: &fs_safety::Root,
        index: &std::ffi::OsStr,
    ) -> Result<Self, String> {
        if Path::new(index).components().count() != 1 || index == "." || index == ".." {
            return Err("Git reported an invalid index name".into());
        }
        Self::acquire_beneath(parent, index)
    }

    fn acquire_in(parent: fs_safety::Root, name: &OsStr) -> Result<Self, String> {
        let mut name = name.to_owned();
        name.push(".lock");
        let (file, temporary) =
            fs_safety::create_temporary_in(&parent, 0o600).map_err(|error| error.to_string())?;
        if let Err(error) = fs_safety::rename_new_within(&parent, &temporary, &name) {
            let reason = format!(
                "cannot acquire {}: {error}",
                parent.path().join(&name).display()
            );
            let cleanup = fs_safety::unlink_within(&parent, &temporary);
            return Err(match cleanup {
                Ok(()) => reason,
                Err(cleanup) => format!("{reason}; temporary cleanup failed: {cleanup}"),
            });
        }
        let metadata = file.metadata().map_err(|error| {
            format!(
                "index lock acquired but its metadata is unavailable; left {} untouched: {error}",
                parent.path().join(&name).display()
            )
        })?;
        Ok(Self {
            parent,
            name,
            version: Self::version(&metadata),
            file,
            active: true,
        })
    }

    /// Returns the retained lock's device and inode while its name still
    /// resolves to it.
    pub fn retained_identity(&self) -> Result<(u64, u64), String> {
        use std::os::unix::fs::MetadataExt;
        self.owns_lock()?;
        let metadata = self.file.metadata().map_err(|error| error.to_string())?;
        Ok((metadata.dev(), metadata.ino()))
    }

    fn version(metadata: &fs::Metadata) -> (u64, u64, u64, i64, i64, i64, i64) {
        use std::os::unix::fs::MetadataExt;
        (
            metadata.dev(),
            metadata.ino(),
            metadata.len(),
            metadata.mtime(),
            metadata.mtime_nsec(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        )
    }

    fn owns_lock(&self) -> Result<(), String> {
        let opened = self.file.metadata().map_err(|error| error.to_string())?;
        let named = fs_safety::metadata_beneath(&self.parent, Path::new(&self.name))
            .map_err(|error| error.to_string())?;
        if Self::version(&opened) != self.version || Self::version(&named) != self.version {
            return Err(
                "index lock was replaced or modified; foreign evidence was preserved".into(),
            );
        }
        Ok(())
    }

    /// Verifies that the lock and its parent directory still name the retained files.
    pub fn check(&self) -> Result<(), String> {
        use std::os::unix::fs::MetadataExt;
        let opened = self.parent.metadata().map_err(|error| error.to_string())?;
        let named = fs::metadata(self.parent.path()).map_err(|error| error.to_string())?;
        if (opened.dev(), opened.ino()) != (named.dev(), named.ino()) {
            return Err("the index directory was replaced; no further files were deleted".into());
        }
        self.owns_lock()
    }

    fn release(&mut self) -> Result<(), String> {
        if !std::mem::take(&mut self.active) {
            return Ok(());
        }
        self.owns_lock()?;
        fs_safety::unlink_within(&self.parent, &self.name).map_err(|error| error.to_string())
    }
}

impl Drop for GitFileLock {
    fn drop(&mut self) {
        if self.active
            && let Err(reason) = self.release()
        {
            tracing::warn!(path = %self.parent.path().join(&self.name).display(), %reason, "discard index lock cleanup failed");
        }
    }
}

fn discard_failures(paths: &[RepoPath], reason: String) -> Vec<MutationFailure> {
    paths
        .iter()
        .map(|path| MutationFailure::Path {
            path: path.clone(),
            reason: reason.clone(),
        })
        .collect()
}

/// Names exactly what a discard deleted and what it refused.
fn report_discard(paths: Vec<RepoPath>, mut failures: Vec<MutationFailure>) -> MutationOutcome {
    if failures.is_empty() {
        return MutationOutcome::Applied { paths };
    }
    if paths.is_empty() {
        // Nothing was deleted, so the request is retried whole and the first
        // reason is the one the caller acts on.
        return MutationOutcome::NotApplied {
            failure: failures.swap_remove(0),
        };
    }
    MutationOutcome::PartiallyApplied { paths, failures }
}

/// Applies Git's `--cleanup=whitespace` to a commit message.
///
/// Trailing whitespace goes from every line, leading and trailing empty lines
/// go, and a run of empty lines becomes one. Comment lines are kept, which is
/// the whole difference from `strip`. Used to compare a message this service
/// sent against the one Git stored, so both sides are reduced by the same rule
/// that Git already applied to one of them — which is why "whitespace" has to
/// mean exactly what `git stripspace` means by it, and no more:
/// `strbuf_stripspace` right-trims each line with Git's own `isspace`, whose
/// `sane_ctype` table holds space, tab, LF and CR and deliberately leaves out
/// vertical tab and form feed, so `is_ascii_whitespace` is the wrong set.
/// `str::lines` takes one CR as part of a CRLF terminator and leaves any
/// others, so a line ending `\r\r\n` needs the second one taken here.
fn cleanup_whitespace(message: &str) -> String {
    let mut cleaned = String::with_capacity(message.len());
    let mut pending_blank = false;
    for line in message.lines() {
        let line = line.trim_end_matches([' ', '\t', '\r']);
        if line.is_empty() {
            // Only remembered, so leading and trailing runs never reach the
            // output and an interior run collapses to one.
            pending_blank = !cleaned.is_empty();
            continue;
        }
        if !cleaned.is_empty() {
            cleaned.push('\n');
        }
        if pending_blank {
            cleaned.push('\n');
            pending_blank = false;
        }
        cleaned.push_str(line);
    }
    cleaned
}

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
fn delete_untracked(root: &fs_safety::Root, path: &RepoPath) -> Result<(), MutationFailure> {
    let reject = |reason: String| MutationFailure::Path {
        path: path.clone(),
        reason,
    };
    let (parent, name) = fs_safety::open_parent_beneath(root, path.as_path())
        .map_err(|error| reject(error.to_string()))?;
    match fs_safety::metadata_beneath(&parent, Path::new(&name)) {
        Ok(metadata) if metadata.file_type().is_symlink() || metadata.is_file() => {
            fs_safety::unlink_within(&parent, &name).map_err(|error| reject(error.to_string()))
        }
        Ok(_) => Err(reject("only regular files and symlinks are deleted".into())),
        // Already gone: the requested end state is the current state.
        Err(error) if error.is_not_found() => Ok(()),
        Err(error) => Err(reject(error.to_string())),
    }
}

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
fn invalid_output<T>(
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

fn repository_warning(program: &Path, error: RepositoryError) -> ProcessFailure {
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
mod tests {
    use super::*;
    use std::{ffi::OsStr, sync::Mutex};

    /// Markers open and close a block at a line's start, in every style and
    /// line ending Git writes; a setext heading's `=======` or a longer run
    /// of `<` is not one, and a marker split across read chunks is still
    /// found.
    #[test]
    fn conflict_marker_scan_finds_block_edges_only() {
        let scan = |bytes: &[u8]| {
            scan_conflict_markers(
                &mut io::Cursor::new(bytes),
                DEFAULT_CONFLICT_MARKER_SIZE,
                &CancellationToken::new(),
            )
            .unwrap()
        };
        assert!(scan(
            b"a\n<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> side\n"
        ));
        assert!(scan(b"<<<<<<< HEAD\r\nours\r\n"));
        assert!(scan(b"x\n>>>>>>> side"));
        assert!(scan(b"x\n<<<<<<<\n"));
        assert!(scan(b"x\n>>>>>>>"));
        assert!(!scan(b"Title\n=======\n"));
        assert!(!scan(b"<<<<<<<< eight\n"));
        assert!(!scan(b"  <<<<<<< indented\n"));
        assert!(!scan(b"<<<<<<"));
        assert!(!scan(b""));
        // Git merges a file holding NUL as binary and writes no markers.
        assert!(!scan(b"\0\n<<<<<<< HEAD\n"));
        // A `conflict-marker-size` attribute widens the markers Git writes.
        let wide = |bytes: &[u8]| {
            scan_conflict_markers(&mut io::Cursor::new(bytes), 10, &CancellationToken::new())
                .unwrap()
        };
        assert!(wide(b"<<<<<<<<<< HEAD\n"));
        assert!(!wide(b"<<<<<<< HEAD\n"));

        // A reader that hands back one byte at a time splits every line.
        struct Trickle<'a>(&'a [u8]);
        impl Read for Trickle<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                let Some((first, rest)) = self.0.split_first() else {
                    return Ok(0);
                };
                buffer[0] = *first;
                self.0 = rest;
                Ok(1)
            }
        }
        let mut long = vec![b'x'; 100_000];
        long.extend_from_slice(b"\n>>>>>>> side\n");
        assert!(
            scan_conflict_markers(
                &mut Trickle(&long),
                DEFAULT_CONFLICT_MARKER_SIZE,
                &CancellationToken::new()
            )
            .unwrap()
        );
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(
            scan_conflict_markers(
                &mut Trickle(&long),
                DEFAULT_CONFLICT_MARKER_SIZE,
                &cancelled
            )
            .is_err()
        );
    }

    #[derive(Default)]
    struct FakeExecutor {
        commands: Mutex<Vec<CommandSpec>>,
        outputs: Mutex<Vec<Result<ProcessOutput, ProcessFailure>>>,
    }

    impl FakeExecutor {
        fn with_outputs(outputs: Vec<Result<ProcessOutput, ProcessFailure>>) -> Self {
            Self {
                commands: Mutex::new(Vec::new()),
                outputs: Mutex::new(outputs.into_iter().rev().collect()),
            }
        }
    }

    impl ProcessExecutor for FakeExecutor {
        fn execute(
            &self,
            command: &CommandSpec,
            _cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            self.commands.lock().unwrap().push(command.clone());
            self.outputs.lock().unwrap().pop().unwrap()
        }
    }

    fn success(stdout: &[u8]) -> Result<ProcessOutput, ProcessFailure> {
        Ok(ProcessOutput {
            exit_code: Some(0),
            signal: None,
            success: true,
            stdout: stdout.to_vec(),
            stderr: Vec::new(),
        })
    }

    /// `ls-files --unmerged` in a worktree with nothing unmerged, which
    /// [`RepositoryService::stage`] reads before it stages anything.
    fn no_conflicts() -> Result<ProcessOutput, ProcessFailure> {
        success(b"")
    }

    /// The `rev-parse --git-path` locating operation state that a snapshot
    /// reads last, for a worktree in no merge, rebase, cherry-pick or revert.
    fn no_operation() -> Result<ProcessOutput, ProcessFailure> {
        let mut paths = Vec::new();
        for state in OPERATION_STATE_PATHS {
            paths.extend_from_slice(format!(".git/{state}\n").as_bytes());
        }
        success(&paths)
    }

    mod file_inventory {
        use super::*;

        fn read_since(
            files: &[u8],
            status: &[u8],
            previous: Option<FileInventoryDigest>,
        ) -> FileInventoryRead {
            fake_service(vec![success(files), success(status)])
                .file_inventory(Path::new("/repo"), previous, &CancellationToken::new())
                .unwrap()
        }

        fn read(files: &[u8], status: &[u8]) -> FileInventory {
            match read_since(files, status, None) {
                FileInventoryRead::Changed(inventory) => *inventory,
                FileInventoryRead::Unchanged => panic!("a read without a digest always lists"),
            }
        }

        #[test]
        fn preserves_byte_exact_paths_and_both_change_areas() {
            let mut status = status_headers();
            status.extend_from_slice(
                b"1 MM N... 100644 100644 100644 a b odd \xfe name\0? untracked \xff\t\nname\0",
            );
            let inventory = read(
                b"H with spaces.txt\0? untracked \xff\t\nname\0H odd \xfe name\0",
                &status,
            );
            assert_eq!(
                inventory
                    .files
                    .paths
                    .iter()
                    .map(RepoPath::as_bytes)
                    .collect::<Vec<_>>(),
                vec![
                    &b"odd \xfe name"[..],
                    b"untracked \xff\t\nname",
                    b"with spaces.txt"
                ]
            );
            assert_eq!(inventory.files.tracked_count, 2);
            let entries = &inventory.status.entries;
            assert_eq!(entries.len(), 3);
            assert_eq!(entries[0].path.as_bytes(), b"odd \xfe name");
            assert_eq!(entries[0].area, ChangeArea::Staged);
            assert_eq!(entries[1].path, entries[0].path);
            assert_eq!(entries[1].area, ChangeArea::Unstaged);
            assert_eq!(entries[0].kind, ChangeKind::Modified);
            assert_eq!(entries[1].kind, ChangeKind::Modified);
            assert_eq!(entries[2].path.as_bytes(), b"untracked \xff\t\nname");
            assert_eq!(entries[2].area, ChangeArea::Untracked);
            assert_eq!(inventory.status.dirty.staged, 1);
            assert_eq!(inventory.status.dirty.unstaged, 1);
            assert_eq!(inventory.status.dirty.untracked, 1);
        }

        #[test]
        fn retains_conflicts_and_both_deletion_areas() {
            let conflicts = [
                ("DD", ConflictKind::BothDeleted),
                ("AU", ConflictKind::AddedByUs),
                ("UD", ConflictKind::DeletedByThem),
                ("UA", ConflictKind::AddedByThem),
                ("DU", ConflictKind::DeletedByUs),
                ("AA", ConflictKind::BothAdded),
                ("UU", ConflictKind::BothModified),
            ];
            let mut files = b"H unstaged deletion\0".to_vec();
            let mut status = status_headers();
            for (xy, _) in conflicts {
                // An unmerged index can list three stages of the same path.
                for _ in 0..3 {
                    files.extend_from_slice(format!("M conflict {xy}\0").as_bytes());
                }
                status.extend_from_slice(
                    format!("u {xy} N... 100644 100644 100644 100644 a b c conflict {xy}\0")
                        .as_bytes(),
                );
            }
            status.extend_from_slice(b"1 D. N... 100644 000000 000000 a b staged deletion\0\x31 .D N... 100644 100644 000000 a b unstaged deletion\0");
            let inventory = read(&files, &status);
            assert_eq!(inventory.files.paths.len(), 8);
            assert_eq!(inventory.files.tracked_count, 8);
            assert!(!inventory.files.paths.contains(&path("staged deletion")));
            assert!(inventory.files.paths.contains(&path("unstaged deletion")));
            for (entry, (xy, kind)) in inventory.status.entries.iter().zip(conflicts) {
                assert_eq!(entry.path, path(&format!("conflict {xy}")));
                assert_eq!(entry.area, ChangeArea::Conflict);
                assert_eq!(entry.kind, ChangeKind::Unmerged);
                assert_eq!(entry.conflict, Some(kind));
            }
            let deleted = &inventory.status.entries[7..];
            assert_eq!(deleted.len(), 2);
            assert_eq!(deleted[0].path, path("staged deletion"));
            assert_eq!(deleted[0].area, ChangeArea::Staged);
            assert_eq!(deleted[1].path, path("unstaged deletion"));
            assert_eq!(deleted[1].area, ChangeArea::Unstaged);
            assert!(
                deleted
                    .iter()
                    .all(|entry| entry.kind == ChangeKind::Deleted)
            );
            assert_eq!(inventory.status.dirty.conflicted, 7);
        }

        #[test]
        fn distinguishes_copy_and_rename_sources_in_each_area() {
            for (xy, score, area, kind) in [
                ("RM", "R100", ChangeArea::Staged, ChangeKind::Renamed),
                ("CM", "C100", ChangeArea::Staged, ChangeKind::Copied),
                (".R", "R100", ChangeArea::Unstaged, ChangeKind::Renamed),
                (".C", "C100", ChangeArea::Unstaged, ChangeKind::Copied),
            ] {
                let mut files = b"H new \xfe name\0".to_vec();
                // Copies retain their source. An unstaged rename still has
                // its source in the index; the row converter handles that.
                if kind == ChangeKind::Copied || area == ChangeArea::Unstaged {
                    files.extend_from_slice(b"H old \xff name\0");
                }
                let mut status = status_headers();
                status.extend_from_slice(
                    format!("2 {xy} N... 100644 100644 100644 a b {score} ").as_bytes(),
                );
                status.extend_from_slice(b"new \xfe name\0old \xff name\0");
                let inventory = read(&files, &status);
                let entry = &inventory.status.entries[0];
                assert_eq!(entry.path.as_bytes(), b"new \xfe name");
                assert_eq!(
                    entry.old_path.as_ref().unwrap().as_bytes(),
                    b"old \xff name"
                );
                assert_eq!(entry.area, area);
                assert_eq!(entry.kind, kind);
                assert_eq!(inventory.files.paths.len(), if xy == "RM" { 1 } else { 2 });
                if area == ChangeArea::Staged {
                    let modified = &inventory.status.entries[1];
                    assert_eq!(modified.path, entry.path);
                    assert_eq!(modified.area, ChangeArea::Unstaged);
                    assert_eq!(modified.kind, ChangeKind::Modified);
                    assert_eq!(modified.old_path, None);
                }
            }
        }

        #[test]
        fn digest_detects_unchanged_reads_and_changes_to_either_output() {
            let status = status_headers();
            let first = read(b"H file\0", &status);
            let same = read(b"H file\0", &status);
            assert_eq!(first.digest, same.digest);
            assert_eq!(first, same);
            assert_ne!(first.digest, read(b"H file\0? other\0", &status).digest);
            let mut modified = status;
            modified.extend_from_slice(b"1 .M N... 100644 100644 100644 a b file\0");
            assert_ne!(first.digest, read(b"H file\0", &modified).digest);
            // Both names display as the same replacement character, but the
            // inventory identity must retain the different underlying bytes.
            assert_ne!(
                read(b"H \xff\0", &modified).digest,
                read(b"H \xfe\0", &modified).digest
            );
            assert_ne!(
                file_inventory_digest(b"a", b"bc"),
                file_inventory_digest(b"ab", b"c")
            );
        }

        #[test]
        fn status_codes_round_trip_through_their_kinds() {
            for code in *b"MTADRCU?!X" {
                assert_eq!(change_kind_from_code(code).code(), code);
            }
            for xy in [b"DD", b"AU", b"UD", b"UA", b"DU", b"AA", b"UU"] {
                assert_eq!(parse_conflict_kind(xy, 0).unwrap().code(), *xy);
            }
        }

        #[test]
        fn skips_parsing_only_when_both_outputs_match_the_previous_digest() {
            let status = status_headers();
            let first = read(b"H file\0", &status);
            assert_eq!(
                read_since(b"H file\0", &status, Some(first.digest)),
                FileInventoryRead::Unchanged
            );
            assert!(matches!(
                read_since(b"H file\0? new\0", &status, Some(first.digest)),
                FileInventoryRead::Changed(inventory) if inventory.files.paths.len() == 2
            ));
            let error = fake_service(vec![success(b"H truncated"), success(&status)])
                .file_inventory(
                    Path::new("/repo"),
                    Some(first.digest),
                    &CancellationToken::new(),
                )
                .unwrap_err();
            assert!(matches!(error, RepositoryError::InvalidGitOutput { .. }));
        }

        #[test]
        fn uses_two_read_only_commands_with_explicit_output_budgets() {
            let service = fake_service(vec![success(b""), success(&status_headers())]);
            service
                .file_inventory(Path::new("/repo"), None, &CancellationToken::new())
                .unwrap();
            let commands = service.executor.commands.lock().unwrap();
            assert_eq!(commands.len(), 2);
            assert!(commands[0].arguments.contains(&OsString::from("-tco")));
            assert!(
                commands[0]
                    .arguments
                    .contains(&OsString::from("--exclude-standard"))
            );
            assert!(
                commands[1]
                    .arguments
                    .contains(&OsString::from("--porcelain=v2"))
            );
            assert!(
                commands[1]
                    .arguments
                    .contains(&OsString::from("--untracked-files=all"))
            );
            assert!(
                commands[1]
                    .arguments
                    .contains(&OsString::from("--no-ahead-behind"))
            );
            for command in commands.iter() {
                assert_eq!(command.stdout_limit, MAX_FILE_INVENTORY_OUTPUT_BYTES);
                assert_eq!(command.stderr_limit, DEFAULT_STDERR_LIMIT);
                assert!(command.timeout.is_some());
                assert!(command.arguments.contains(&OsString::from("-z")));
                assert!(
                    command
                        .arguments
                        .contains(&OsString::from("--no-optional-locks"))
                );
                assert!(
                    command
                        .arguments
                        .contains(&OsString::from("diff.autoRefreshIndex=false"))
                );
                assert!(
                    command
                        .arguments
                        .contains(&OsString::from("core.fsmonitor=false"))
                );
                assert_eq!(
                    command.environment.get(OsStr::new("GIT_OPTIONAL_LOCKS")),
                    Some(&OsString::from("0"))
                );
                for name in [
                    "GIT_DIR",
                    "GIT_WORK_TREE",
                    "GIT_INDEX_FILE",
                    "GIT_COMMON_DIR",
                ] {
                    assert!(command.removed_environment.contains(&OsString::from(name)));
                }
            }
        }

        #[test]
        fn propagates_executor_failures_without_returning_a_partial_inventory() {
            for kind in [
                ProcessFailureKind::OutputLimit,
                ProcessFailureKind::TimedOut,
                ProcessFailureKind::Cancelled,
            ] {
                for failing_read in 0..2 {
                    let failure = ProcessFailure {
                        kind,
                        program: PathBuf::from("git"),
                        exit_code: None,
                        signal: None,
                        stdout: b"truncated excerpt".to_vec(),
                        stderr: Vec::new(),
                        message: "inventory read failed".into(),
                        started: true,
                    };
                    let mut outputs = Vec::new();
                    if failing_read == 1 {
                        outputs.push(success(b"H file\0"));
                    }
                    outputs.push(Err(failure));
                    let service = fake_service(outputs);
                    let error = service
                        .file_inventory(Path::new("/repo"), None, &CancellationToken::new())
                        .unwrap_err();
                    assert!(
                        matches!(error, RepositoryError::Process(failure) if failure.kind == kind)
                    );
                    assert_eq!(
                        service.executor.commands.lock().unwrap().len(),
                        failing_read + 1
                    );
                }
            }
        }

        #[test]
        fn preserves_parse_failure_diagnostics_for_either_read() {
            for (files, status) in [
                (&b"H truncated"[..], status_headers()),
                (&b"H file\0"[..], b"? truncated".to_vec()),
            ] {
                let service = fake_service(vec![success(files), success(&status)]);
                let error = service
                    .file_inventory(Path::new("/repo"), None, &CancellationToken::new())
                    .unwrap_err();
                let RepositoryError::InvalidGitOutput { process, .. } = error else {
                    panic!("expected parse failure, got {error:?}");
                };
                assert_eq!(
                    process.stdout,
                    if files.ends_with(&[0]) {
                        &status
                    } else {
                        files
                    }
                );
            }
        }
    }

    #[test]
    fn parses_worktree_porcelain_and_ignores_future_fields() {
        let input = b"worktree /repo\0HEAD 0123456789012345678901234567890123456789\0branch refs/heads/main\0locked reason\0future value\0\0worktree /repo/wt\0HEAD aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\0detached\0prunable missing\0\0";
        let records = parse_worktree_list(input).unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].path, PathBuf::from("/repo"));
        assert_eq!(records[0].branch.as_deref(), Some("refs/heads/main"));
        assert_eq!(records[0].lock.reason.as_deref(), Some("reason"));
        assert!(records[1].detached);
        assert_eq!(records[1].prunable_reason.as_deref(), Some("missing"));
    }

    #[test]
    fn rejects_truncated_worktree_porcelain() {
        assert!(matches!(
            parse_worktree_list(b"worktree /repo"),
            Err(GitParseError::Truncated { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn preserves_non_utf8_worktree_paths() {
        use std::os::unix::ffi::OsStrExt;

        let mut input = b"worktree /repo/".to_vec();
        input.push(0xff);
        input.extend_from_slice(b"\0HEAD 0123456789012345678901234567890123456789\0\0");
        let records = parse_worktree_list(&input).unwrap();
        assert_eq!(records[0].path.as_os_str().as_bytes().last(), Some(&0xff));
    }

    /// The branch a worktree is on is a label. Requiring it to decode made one
    /// worktree checked out on a branch Git accepts fail the whole listing —
    /// the very degradation the status parser already applies to the same
    /// value under a different name.
    #[cfg(unix)]
    #[test]
    fn a_worktree_branch_that_is_not_utf8_costs_nothing_but_its_own_label() {
        let mut input =
            b"worktree /repo\0HEAD 0123456789012345678901234567890123456789\0branch refs/heads/b"
                .to_vec();
        input.push(0xff);
        input.extend_from_slice(b"ad\0\0worktree /repo/wt\0HEAD aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\0branch refs/heads/main\0\0");
        let records = parse_worktree_list(&input).expect("a label is not a framing failure");

        assert_eq!(records.len(), 2);
        assert_eq!(
            records[0].branch.as_deref(),
            Some(String::from_utf8_lossy(b"refs/heads/b\xffad").as_ref())
        );
        // The worktree that shares the listing is unharmed, which is the whole
        // point: `list_worktrees` is what a project load depends on.
        assert_eq!(records[1].branch.as_deref(), Some("refs/heads/main"));
        // A `branch` field with no value at all is still framing, not a label.
        assert!(matches!(
            parse_worktree_list(b"worktree /repo\0branch\0\0"),
            Err(GitParseError::Malformed { .. })
        ));
    }

    #[test]
    fn parses_status_headers_changes_conflict_and_rename_source() {
        let input = b"# branch.oid 0123456789012345678901234567890123456789\0# branch.head feature\0# branch.upstream origin/feature\0# branch.ab +2 -3\x001 M. N... 100644 100644 100644 a b file\x002 .M S... 100644 100644 100644 a b R100 new name\0old name\0u UU N... 100644 100644 100644 100644 a b c conflict\0? untracked\0";
        let status = parse_status(input).unwrap();
        assert!(matches!(status.head, HeadState::Branch { ref name, .. } if name == "feature"));
        assert_eq!(status.dirty.staged, 1);
        assert_eq!(status.dirty.unstaged, 1);
        assert_eq!(status.dirty.conflicted, 1);
        assert_eq!(status.dirty.untracked, 1);
        assert_eq!(status.dirty.submodule, 1);
        assert!(matches!(
            status.tracking,
            TrackingState::Compared {
                ahead: 2,
                behind: 3,
                ..
            }
        ));
    }

    #[test]
    fn a_tracked_change_names_what_the_index_holds() {
        let staged = "1111111111111111111111111111111111111111";
        let restaged = "2222222222222222222222222222222222222222";
        let none = "0000000000000000000000000000000000000000";
        let input = format!(
            "# branch.oid {staged}\0# branch.head main\x001 MM N... 100644 100644 100644 {staged} {restaged} file\x001 D. N... 100644 000000 000000 {staged} {none} gone\0"
        );
        let status = parse_status(input.as_bytes()).unwrap();
        let oids = status
            .entries
            .iter()
            .map(|entry| {
                (
                    entry.path.as_path().to_str().unwrap(),
                    entry.index_oid.as_deref(),
                )
            })
            .collect::<Vec<_>>();
        // Both halves of a staged and modified file compare against the same
        // index object, and a staged deletion leaves none.
        assert_eq!(
            oids,
            [
                ("file", Some(restaged)),
                ("file", Some(restaged)),
                ("gone", None)
            ]
        );
    }

    #[test]
    fn rejects_missing_rename_source_and_malformed_ab() {
        assert!(parse_status(b"2 R. N... 100644 100644 100644 a b R100 path\0").is_err());
        assert!(parse_status(b"# branch.ab +x -2\0").is_err());
        assert_eq!(
            parse_status(b"# branch.oid 0123456789012345678901234567890123456789\0# branch.head feature\0# branch.upstream origin/feature\0# branch.ab +? -?\0")
                .unwrap()
                .tracking,
            TrackingState::Unknown {
                upstream: Some("origin/feature".into())
            }
        );
        assert!(matches!(
            parse_status(b"? path"),
            Err(GitParseError::Truncated { .. })
        ));
        assert!(parse_status(&[]).is_err());
    }

    #[test]
    fn status_command_is_shell_free_and_explicit() {
        let service = RepositoryService::new("/usr/bin/git", Arc::new(FakeExecutor::default()));
        let command = service.status_command(Path::new("/tmp/repo; touch /tmp/pwned"));
        assert_eq!(command.program, PathBuf::from("/usr/bin/git"));
        assert_eq!(command.arguments[0], OsString::from("-C"));
        assert_eq!(
            command.arguments[1],
            OsString::from("/tmp/repo; touch /tmp/pwned")
        );
        assert!(
            !command
                .arguments
                .iter()
                .any(|argument| argument == OsStr::new("sh"))
        );
    }

    mod git_contracts {
        use super::*;

        struct IsolatedExecutor;

        impl ProcessExecutor for IsolatedExecutor {
            fn execute(
                &self,
                command: &CommandSpec,
                cancellation: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                SystemProcessExecutor.execute(
                    &command
                        .clone()
                        .env("GIT_CONFIG_GLOBAL", "/dev/null")
                        .env("GIT_CONFIG_SYSTEM", "/dev/null")
                        .env("GIT_CONFIG_NOSYSTEM", "1")
                        .env("GIT_AUTHOR_NAME", "Cagents Contract")
                        .env("GIT_AUTHOR_EMAIL", "contract@example.invalid")
                        .env("GIT_COMMITTER_NAME", "Cagents Contract")
                        .env("GIT_COMMITTER_EMAIL", "contract@example.invalid"),
                    cancellation,
                )
            }
        }

        fn service() -> RepositoryService<IsolatedExecutor> {
            RepositoryService::new("git", Arc::new(IsolatedExecutor))
        }

        #[cfg(target_os = "linux")]
        use scale_support::isolated_large_pathspec_test;

        #[cfg(target_os = "linux")] // Beneath a private subreaper, which only Linux has.
        #[test]
        fn small_membership_queries_do_not_enumerate_large_index_or_head_tree() {
            isolated_large_pathspec_test(
                concat!(
                    module_path!(),
                    "::small_membership_queries_do_not_enumerate_large_index_or_head_tree"
                ),
                |root| {
                    git(root, &["init", "-b", "main"]);
                    fs::write(root.join("selected.txt"), "base").unwrap();
                    git(root, &["add", "selected.txt"]);
                    let blob = String::from_utf8(git_output(root, &["rev-parse", ":selected.txt"]))
                        .unwrap();
                    let mut input = Vec::new();
                    // Over 17 MB of index names, plus substantially larger ls-tree
                    // records, reproduced the default 16 MiB process-output failure.
                    for index in 0..250_000 {
                        input.extend_from_slice(format!("100644 {}\tgenerated_component_file_with_an_extraordinarily_long_name_{index:06}.txt\0", blob.trim()).as_bytes());
                    }
                    let service = service();
                    let cancel = CancellationToken::new();
                    let command = service
                        .git_mutation(root, ["update-index", "-z", "--index-info"])
                        .stdin(input);
                    service.run_checked(&command, &cancel).unwrap();
                    git(root, &["commit", "--quiet", "-m", "large sparse fixture"]);
                    fs::write(root.join("selected.txt"), "modified").unwrap();
                    assert!(matches!(
                        service
                            .stage(
                                &StageRequest {
                                    worktree: root.into(),
                                    selection: vec![PathSelection {
                                        path: path("selected.txt"),
                                        old_path: None
                                    }]
                                },
                                &cancel
                            )
                            .unwrap(),
                        MutationOutcome::Applied { .. }
                    ));
                    assert!(matches!(
                        service
                            .unstage(
                                &UnstageRequest {
                                    worktree: root.into(),
                                    selection: vec![PathSelection {
                                        path: path("selected.txt"),
                                        old_path: None
                                    }]
                                },
                                &cancel
                            )
                            .unwrap(),
                        MutationOutcome::Applied { .. }
                    ));
                    let head = service.resolve_head(root, &cancel).unwrap().unwrap();
                    assert_eq!(
                        tree_paths(
                            service
                                .head_tree_entries(root, &head, &[path("selected.txt")], &cancel)
                                .unwrap()
                        ),
                        vec![path("selected.txt")]
                    );
                },
            );
        }

        #[cfg(unix)]
        #[test]
        fn large_membership_census_preserves_real_git_entry_kinds_and_byte_paths() {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            git(root, &["init", "-b", "main"]);
            fs::write(root.join("seed"), b"binary\0content\n").unwrap();
            git(root, &["add", "seed"]);
            let blob = String::from_utf8(git_output(root, &["rev-parse", ":seed"])).unwrap();
            let mut expected: Vec<_> = large_membership_paths().into_iter().take(600).collect();
            expected.extend([
                RepoPath::from_bytes(b":(glob)*\n\xff").unwrap(),
                path("vendor/gitlink"),
                path("symlink"),
            ]);
            let mut input = Vec::new();
            for name in expected
                .iter()
                .chain(std::iter::once(&path("directory/child")))
            {
                let (mode, object) = match name.as_bytes() {
                    b"vendor/gitlink" => ("160000", oid(7).to_string()),
                    b"symlink" => ("120000", blob.trim().to_owned()),
                    _ => ("100644", blob.trim().to_owned()),
                };
                input.extend_from_slice(format!("{mode} {object}\t").as_bytes());
                input.extend_from_slice(name.as_bytes());
                input.push(0);
            }
            let service = service();
            let cancel = CancellationToken::new();
            let command = service.git_mutation(root, ["update-index", "-z", "--index-info"]);
            service
                .run_checked(&command.clone().stdin(input), &cancel)
                .unwrap();
            git(root, &["commit", "--quiet", "-m", "entry kinds"]);
            let head = service.resolve_head(root, &cancel).unwrap().unwrap();

            // Membership describes the index entry, even if its object is
            // unavailable locally; conflict stages likewise all name one path.
            let mut input = format!("100644 {}\tmissing-blob\0", oid(8)).into_bytes();
            for stage in 1..=3 {
                input.extend_from_slice(
                    format!("100644 {} {stage}\tconflict\0", blob.trim()).as_bytes(),
                );
            }
            service.run_checked(&command.stdin(input), &cancel).unwrap();
            let mut paths = expected.clone();
            paths.extend([
                path("directory"),
                path("missing-blob"),
                path("conflict"),
                path("ghost"),
            ]);
            assert_eq!(bounded_pathspec_batches(&paths).count(), 2);
            let mut indexed = expected.clone();
            indexed.extend([path("missing-blob"), path("conflict")]);
            assert_eq!(
                service.indexed_paths(root, &paths, &cancel).unwrap(),
                indexed
            );
            assert_eq!(
                tree_paths(
                    service
                        .head_tree_entries(root, &head, &paths, &cancel)
                        .unwrap()
                ),
                expected
            );
        }

        #[test]
        fn ignored_file_listing_preserves_collapsed_folders_and_git_rules() {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            git(root, &["init", "-b", "main"]);
            fs::write(
                root.join(".gitignore"),
                "build/\nempty/\n*.log\n!keep.log\n",
            )
            .unwrap();
            fs::create_dir_all(root.join("build/nested")).unwrap();
            fs::create_dir(root.join("empty")).unwrap();
            fs::write(root.join("build/nested/artifact"), "generated").unwrap();
            fs::write(root.join("build/tracked"), "tracked").unwrap();
            git(root, &["add", "-f", "build/tracked"]);
            fs::write(root.join("ignored #1.log"), "ignored").unwrap();
            fs::write(root.join("keep.log"), "included").unwrap();
            fs::write(root.join("private.txt"), "local ignore").unwrap();
            fs::create_dir_all(root.join(".git/info")).unwrap();
            fs::write(root.join(".git/info/exclude"), "private.txt\n").unwrap();
            let files = service()
                .ignored_files(
                    root,
                    &[path("build/tracked")],
                    &CancellationToken::default(),
                )
                .unwrap();
            assert_eq!(
                files.ignored,
                vec![path("ignored #1.log"), path("private.txt")]
            );
            assert_eq!(
                files.ignored_directories,
                vec![path("build"), path("build/nested"), path("empty")]
            );
            assert!(
                !files
                    .ignored
                    .iter()
                    .any(|path| path.display().contains("artifact")),
                "collapsed folders must not enumerate descendants"
            );
            fs::remove_dir_all(root.join("build/nested")).unwrap();
            let files = service()
                .ignored_files(
                    root,
                    &[path("build/tracked")],
                    &CancellationToken::default(),
                )
                .unwrap();
            assert!(
                files.ignored_directories.contains(&path("build")),
                "an ignored folder with only tracked children still has ignored styling"
            );
        }

        #[test]
        fn amend_changes_the_message_without_requiring_staged_changes() {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            git(root, &["init", "-b", "main"]);
            fs::write(root.join("file.txt"), "original\n").unwrap();
            git(root, &["add", "file.txt"]);
            git(root, &["commit", "-m", "original"]);
            let before = git_output(root, &["rev-parse", "HEAD"]);
            let request = CommitRequest {
                worktree: root.into(),
                message: "New subject\n\nA full description\n".into(),
            };
            let result = service()
                .commit_with_amend(&request, true, &CancellationToken::new())
                .unwrap();
            assert!(
                matches!(result, CommitOutcome::Created { .. }),
                "{result:?}"
            );
            assert_ne!(git_output(root, &["rev-parse", "HEAD"]), before);
            assert_eq!(
                git_output(root, &["log", "-1", "--format=%B"]).as_slice(),
                b"New subject\n\nA full description\n\n"
            );
            assert_eq!(git_output(root, &["rev-list", "--count", "HEAD"]), b"1\n");
            let repeated = service()
                .commit_with_amend(&request, true, &CancellationToken::new())
                .unwrap();
            assert!(
                matches!(repeated, CommitOutcome::Created { .. }),
                "{repeated:?}"
            );
        }

        #[test]
        fn a_snapshot_reads_unchanged_until_anything_it_shows_changes() {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            git(root, &["init", "-b", "main"]);
            fs::write(root.join("tracked.txt"), "one\n").unwrap();
            git(root, &["add", "tracked.txt"]);
            git(root, &["commit", "-m", "base"]);
            fs::write(root.join("tracked.txt"), "one\ntwo\n").unwrap();
            fs::write(root.join("untracked.txt"), "a\n").unwrap();
            let cancel = CancellationToken::new();
            // Every write below finished before its read began, so none is
            // racy; the window itself has its own test.
            let read_with = |options: SnapshotOptions, previous: Option<&SnapshotDigest>| {
                service()
                    .snapshot_settled_before(
                        root,
                        options,
                        previous,
                        std::time::SystemTime::now(),
                        &cancel,
                    )
                    .unwrap()
            };
            let read = |previous| read_with(SnapshotOptions::default(), previous);
            let changed = |read: SnapshotRead| match read {
                SnapshotRead::Changed { snapshot, digest } => {
                    (*snapshot, digest.expect("no write is racy"))
                }
                SnapshotRead::Unchanged => panic!("the read should have seen a change"),
            };
            let added = |snapshot: &RepositorySnapshot, area: ChangeArea| {
                snapshot.status.area(area).next().unwrap().added_lines
            };

            let (first, digest) = changed(read(None));
            assert_eq!(added(&first, ChangeArea::Unstaged), Some(1));
            assert_eq!(read(Some(&digest)), SnapshotRead::Unchanged);

            // Editing a file that is already modified leaves its status line
            // as it was; only the line counts move.
            fs::write(root.join("tracked.txt"), "one\ntwo\nthree\n").unwrap();
            let (edited, digest) = changed(read(Some(&digest)));
            assert_eq!(edited.status.entries.len(), first.status.entries.len());
            assert_eq!(added(&edited, ChangeArea::Unstaged), Some(2));

            // A rewrite of the same size is told apart by its times alone.
            // Two writes this close can share a coarse timestamp, which the
            // racy window exists for, so this one names its own mtime.
            fs::write(root.join("tracked.txt"), "one\nTWO\nthree\n").unwrap();
            fs::File::options()
                .write(true)
                .open(root.join("tracked.txt"))
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000))
                .unwrap();
            let (_, digest) = changed(read(Some(&digest)));

            // An untracked file's status line is only its name.
            fs::write(root.join("untracked.txt"), "a\nb\nc\n").unwrap();
            let (grown, digest) = changed(read(Some(&digest)));
            assert_eq!(added(&grown, ChangeArea::Untracked), Some(3));

            // Staging changes the index and nothing in the worktree.
            git(root, &["add", "tracked.txt"]);
            let (staged, digest) = changed(read(Some(&digest)));
            assert_eq!(added(&staged, ChangeArea::Staged), Some(2));

            // A new branch or remote moves no file but is listed.
            git(root, &["branch", "topic"]);
            let (branched, digest) = changed(read(Some(&digest)));
            assert_eq!(branched.local_refs.len(), 2);
            git(
                root,
                &["remote", "add", "origin", "https://example.invalid/r"],
            );
            let (remote, digest) = changed(read(Some(&digest)));
            assert_eq!(remote.remotes.len(), 1);

            // A read the caller asks for differently is a different read.
            let collapsed = SnapshotOptions {
                untracked_changes: false,
                untracked_files: true,
            };
            assert!(matches!(
                read_with(collapsed, Some(&digest)),
                SnapshotRead::Changed { .. }
            ));
            assert_eq!(read(Some(&digest)), SnapshotRead::Unchanged);
        }

        /// A file written just now could be written again within the same
        /// timestamp tick, so its identity is not trusted to stand for it.
        #[test]
        fn a_freshly_written_change_is_never_reported_unchanged() {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            git(root, &["init", "-b", "main"]);
            fs::write(root.join("fresh.txt"), "one\n").unwrap();
            let cancel = CancellationToken::new();
            let SnapshotRead::Changed { digest, .. } = service()
                .snapshot_if_changed(root, SnapshotOptions::default(), None, &cancel)
                .unwrap()
            else {
                panic!("a read without a digest always reads in full");
            };
            assert_eq!(digest, None);
            // The same file is trusted once it was written before the cutoff.
            let SnapshotRead::Changed { digest, .. } = service()
                .snapshot_settled_before(
                    root,
                    SnapshotOptions::default(),
                    None,
                    std::time::SystemTime::now(),
                    &cancel,
                )
                .unwrap()
            else {
                panic!("a read without a digest always reads in full");
            };
            assert!(digest.is_some());
        }

        #[test]
        fn collapsed_untracked_snapshot_skips_untracked_status_and_file_listing() {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            git(root, &["init", "-b", "main"]);
            fs::write(root.join("tracked.txt"), "tracked\n").unwrap();
            fs::write(root.join(".gitignore"), "ignored.txt\nignored-dir/\n").unwrap();
            git(root, &["add", "tracked.txt", ".gitignore"]);
            fs::write(root.join("untracked.txt"), "one\ntwo\n").unwrap();
            fs::write(root.join("ignored.txt"), "ignored\n").unwrap();
            fs::create_dir(root.join("ignored-dir")).unwrap();
            fs::write(root.join("ignored-dir/nested.txt"), "ignored\n").unwrap();
            fs::create_dir_all(root.join(".git/info")).unwrap();
            fs::write(root.join(".git/info/exclude"), "private.txt\n").unwrap();
            fs::write(root.join("private.txt"), "ignored\n").unwrap();
            let cancel = CancellationToken::new();
            let collapsed = service()
                .snapshot_with_options(
                    root,
                    SnapshotOptions {
                        untracked_changes: false,
                        untracked_files: false,
                    },
                    &cancel,
                )
                .unwrap();
            assert_eq!(collapsed.status.dirty.untracked, 0);
            assert_eq!(
                collapsed.files.paths,
                vec![path(".gitignore"), path("tracked.txt")]
            );
            assert!(
                collapsed
                    .status
                    .entries
                    .iter()
                    .all(|entry| entry.area != ChangeArea::Untracked)
            );
            let expanded = service()
                .snapshot_with_options(root, SnapshotOptions::default(), &cancel)
                .unwrap();
            assert_eq!(expanded.status.dirty.untracked, 1);
            assert_eq!(
                expanded.files.paths,
                vec![
                    path(".gitignore"),
                    path("tracked.txt"),
                    path("untracked.txt")
                ]
            );
            assert_eq!(
                expanded
                    .status
                    .area(ChangeArea::Untracked)
                    .next()
                    .unwrap()
                    .added_lines,
                Some(2)
            );
            let command = service().status_command_with_untracked(root, false);
            assert!(
                command
                    .arguments
                    .contains(&OsString::from("--untracked-files=no"))
            );
        }

        #[test]
        fn commit_navigation_reads_root_renames_and_deletions_from_immutable_objects() {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            git(root, &["init", "-b", "main"]);
            fs::write(root.join("old.txt"), "original\n").unwrap();
            git(root, &["add", "-A"]);
            git(root, &["commit", "-m", "initial"]);
            let cancel = CancellationToken::new();
            let first = service().resolve_head(root, &cancel).unwrap().unwrap();
            let entries = service()
                .commit_diff_entries(root, &first, None, &cancel)
                .unwrap();
            assert_eq!(entries[0].kind, ChangeKind::Added);
            git(root, &["mv", "old.txt", "new.txt"]);
            git(root, &["commit", "-m", "rename"]);
            let renamed = service().resolve_head(root, &cancel).unwrap().unwrap();
            git(root, &["rm", "new.txt"]);
            git(root, &["commit", "-m", "delete"]);
            let deleted = service().resolve_head(root, &cancel).unwrap().unwrap();
            let entries = service()
                .commit_diff_entries(root, &renamed, Some(&first), &cancel)
                .unwrap();
            assert_eq!(entries[0].kind, ChangeKind::Renamed);
            assert_eq!(entries[0].old_path, Some(path("old.txt")));
            let entries = service()
                .commit_diff_entries(root, &deleted, Some(&renamed), &cancel)
                .unwrap();
            assert_eq!(entries[0].kind, ChangeKind::Deleted);
            assert!(!root.join("new.txt").exists());
            // A historical rename remains readable after both names disappeared.
            let diff = service()
                .diff(
                    &DiffRequest {
                        worktree: root.into(),
                        path: path("new.txt"),
                        old_path: Some(path("old.txt")),
                        basis: DiffBasis::CommitToParent {
                            oid: renamed,
                            parent: Some(first),
                        },
                    },
                    &cancel,
                )
                .unwrap();
            assert!(matches!(
                diff,
                DiffContent::Comparison {
                    old: DiffSide::Text { .. },
                    new: DiffSide::Text { .. },
                    ..
                }
            ));
        }

        fn git(directory: &Path, arguments: &[&str]) {
            let service = service();
            service
                .run_checked(
                    &service.git_read(directory, arguments.iter().copied()),
                    &CancellationToken::new(),
                )
                .expect("Git fixture command succeeds");
        }

        fn git_output(directory: &Path, arguments: &[&str]) -> Vec<u8> {
            let service = service();
            service
                .run_checked(
                    &service.git_read(directory, arguments.iter().copied()),
                    &CancellationToken::new(),
                )
                .expect("Git fixture read succeeds")
                .stdout
        }

        #[cfg(unix)]
        #[test]
        fn unstage_preserves_worktree_head_and_unselected_index_entries() {
            use std::os::unix::fs::PermissionsExt;

            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            git(root, &["init", "-b", "feature"]);
            #[cfg(target_os = "linux")]
            let unusual = RepoPath::from_bytes(b":(glob)*\n\xff").unwrap();
            #[cfg(target_os = "macos")] // APFS requires valid UTF-8.
            let unusual = RepoPath::from_bytes(":(glob)*\n雪".as_bytes()).unwrap();
            for name in ["old.txt", "deleted.txt", "unselected.txt"] {
                fs::write(root.join(name), b"base\n").unwrap();
            }
            fs::write(root.join(unusual.as_os_str()), b"base\n").unwrap();
            git(root, &["add", "-A"]);
            git(root, &["commit", "-m", "base"]);
            let original_head = git_output(root, &["rev-parse", "HEAD"]);
            fs::rename(root.join("old.txt"), root.join("new.txt")).unwrap();
            fs::remove_file(root.join("deleted.txt")).unwrap();
            fs::write(root.join(unusual.as_os_str()), b"staged\n").unwrap();
            fs::write(root.join("unselected.txt"), b"keep staged\n").unwrap();
            git(root, &["add", "-A"]);
            fs::write(root.join("new.txt"), b"working rename\n").unwrap();
            fs::write(root.join(unusual.as_os_str()), b"working unusual\n").unwrap();
            fs::create_dir_all(root.join(".git/hooks")).unwrap();
            let hook = root.join(".git/hooks/post-checkout");
            fs::write(&hook, b"#!/bin/sh\nprintf invoked > hook-ran\nexit 1\n").unwrap();
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

            let outcome = service()
                .unstage(
                    &UnstageRequest {
                        worktree: root.into(),
                        selection: vec![
                            PathSelection {
                                path: path("new.txt"),
                                old_path: Some(path("old.txt")),
                            },
                            PathSelection::new(path("deleted.txt")),
                            PathSelection::new(unusual.clone()),
                        ],
                    },
                    &CancellationToken::new(),
                )
                .unwrap();

            assert!(matches!(outcome, MutationOutcome::Applied { .. }));
            assert_eq!(git_output(root, &["rev-parse", "HEAD"]), original_head);
            assert_eq!(
                git_output(root, &["diff", "--cached", "--name-only", "-z"]),
                b"unselected.txt\0"
            );
            assert_eq!(fs::read(root.join("new.txt")).unwrap(), b"working rename\n");
            assert_eq!(
                fs::read(root.join(unusual.as_os_str())).unwrap(),
                b"working unusual\n"
            );
            assert!(!root.join("old.txt").exists());
            assert!(!root.join("deleted.txt").exists());
            assert!(!root.join("hook-ran").exists());
        }

        #[test]
        fn unborn_unstage_does_not_require_worktree_to_match_staged_content() {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            git(root, &["init", "-b", "feature"]);
            fs::write(root.join("selected.txt"), b"staged\n").unwrap();
            fs::write(root.join("unselected.txt"), b"keep\n").unwrap();
            git(root, &["add", "-A"]);
            fs::write(root.join("selected.txt"), b"working\n").unwrap();

            let outcome = service()
                .unstage(
                    &UnstageRequest {
                        worktree: root.into(),
                        selection: vec![
                            PathSelection::new(path("selected.txt")),
                            PathSelection::new(path("absent.txt")),
                        ],
                    },
                    &CancellationToken::new(),
                )
                .unwrap();

            assert_eq!(
                outcome,
                MutationOutcome::Applied {
                    paths: vec![path("selected.txt")]
                }
            );
            assert_eq!(git_output(root, &["ls-files", "-z"]), b"unselected.txt\0");
            assert_eq!(fs::read(root.join("selected.txt")).unwrap(), b"working\n");
            assert_eq!(
                service()
                    .resolve_head(root, &CancellationToken::new())
                    .unwrap(),
                None
            );
        }

        #[test]
        fn unstage_index_lock_refusal_preserves_staged_content() {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            git(root, &["init", "-b", "feature"]);
            fs::write(root.join("file.txt"), b"base\n").unwrap();
            git(root, &["add", "-A"]);
            git(root, &["commit", "-m", "base"]);
            fs::write(root.join("file.txt"), b"staged\n").unwrap();
            git(root, &["add", "-A"]);
            let index = fs::read(root.join(".git/index")).unwrap();
            fs::write(root.join(".git/index.lock"), b"another writer").unwrap();

            let outcome = service()
                .unstage(
                    &UnstageRequest {
                        worktree: root.into(),
                        selection: vec![PathSelection::new(path("file.txt"))],
                    },
                    &CancellationToken::new(),
                )
                .unwrap();

            assert!(matches!(outcome, MutationOutcome::NotApplied { .. }));
            assert_eq!(fs::read(root.join(".git/index")).unwrap(), index);
            assert_eq!(fs::read(root.join("file.txt")).unwrap(), b"staged\n");
        }

        #[test]
        fn index_to_worktree_diff_keeps_original_root_after_index_read() {
            struct ReplaceAfterIndex {
                root: PathBuf,
                parked: PathBuf,
            }

            impl ProcessExecutor for ReplaceAfterIndex {
                fn execute(
                    &self,
                    command: &CommandSpec,
                    cancellation: &CancellationToken,
                ) -> Result<ProcessOutput, ProcessFailure> {
                    let output = IsolatedExecutor.execute(command, cancellation)?;
                    if command
                        .arguments
                        .iter()
                        .any(|argument| argument == "ls-files")
                    {
                        assert!(output.success);
                        assert!(output.stdout.is_empty(), "the original index is empty");
                        fs::rename(&self.root, &self.parked).unwrap();
                        fs::create_dir(&self.root).unwrap();
                        git(&self.root, &["init", "-b", "main"]);
                        fs::write(self.root.join("file"), b"foreign work\n").unwrap();
                    }
                    Ok(output)
                }
            }

            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().join("worktree");
            let parked = directory.path().join("original");
            fs::create_dir(&root).unwrap();
            git(&root, &["init", "-b", "main"]);
            fs::write(root.join("file"), b"original work\n").unwrap();
            let service = RepositoryService::new(
                "git",
                Arc::new(ReplaceAfterIndex {
                    root: root.clone(),
                    parked: parked.clone(),
                }),
            );
            let content = service
                .diff(
                    &DiffRequest {
                        worktree: root.clone(),
                        path: path("file"),
                        old_path: None,
                        basis: DiffBasis::IndexToWorktree,
                    },
                    &CancellationToken::new(),
                )
                .unwrap();
            assert!(matches!(
                content,
                DiffContent::Comparison {
                    old: DiffSide::Absent,
                    new: DiffSide::Text { ref text, .. },
                    ..
                } if text == "original work\n"
            ));
            assert_eq!(fs::read(root.join("file")).unwrap(), b"foreign work\n");
            assert_eq!(fs::read(parked.join("file")).unwrap(), b"original work\n");
        }

        #[test]
        fn branch_comparison_remains_pinned_when_refs_move_between_git_reads() {
            struct AdvancingExecutor {
                root: PathBuf,
                next: Oid,
            }

            impl ProcessExecutor for AdvancingExecutor {
                fn execute(
                    &self,
                    command: &CommandSpec,
                    cancellation: &CancellationToken,
                ) -> Result<ProcessOutput, ProcessFailure> {
                    if command
                        .arguments
                        .iter()
                        .any(|argument| argument == "show-ref")
                    {
                        assert_eq!(
                            command.environment.get(OsStr::new("GIT_NO_LAZY_FETCH")),
                            Some(&OsString::from("1")),
                            "selected-base reads must not fetch missing promisor objects"
                        );
                    }
                    let output = IsolatedExecutor.execute(command, cancellation)?;
                    if command
                        .arguments
                        .iter()
                        .any(|argument| argument == "merge-base")
                    {
                        git(&self.root, &["update-ref", "HEAD", self.next.as_str()]);
                        git(
                            &self.root,
                            &["update-ref", "refs/heads/base", self.next.as_str()],
                        );
                    }
                    Ok(output)
                }
            }

            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            let cancellation = CancellationToken::new();
            git(root, &["init", "-b", "base"]);
            fs::write(root.join("old.txt"), b"rename contents\n").unwrap();
            fs::write(root.join("deleted.txt"), b"removed\n").unwrap();
            git(root, &["add", "-A"]);
            git(root, &["commit", "-m", "ancestor"]);
            let ancestor = service()
                .resolve_head(root, &cancellation)
                .unwrap()
                .unwrap();
            git(root, &["checkout", "-b", "feature"]);
            fs::rename(root.join("old.txt"), root.join("new\nname.txt")).unwrap();
            fs::remove_file(root.join("deleted.txt")).unwrap();
            git(root, &["add", "-A"]);
            git(root, &["commit", "-m", "branch changes"]);
            let compared = service()
                .resolve_head(root, &cancellation)
                .unwrap()
                .unwrap();
            fs::write(root.join("later.txt"), b"not in comparison\n").unwrap();
            git(root, &["add", "-A"]);
            git(root, &["commit", "-m", "later"]);
            let next = service()
                .resolve_head(root, &cancellation)
                .unwrap()
                .unwrap();
            git(root, &["checkout", "base"]);
            fs::write(root.join("base-only.txt"), b"not a branch change\n").unwrap();
            git(root, &["add", "-A"]);
            git(root, &["commit", "-m", "base advanced"]);
            git(root, &["checkout", "feature"]);
            git(root, &["update-ref", "HEAD", compared.as_str()]);
            let base_ref = ValidatedRefName::parse("refs/heads/base").unwrap();
            let advancing = RepositoryService::new(
                "git",
                Arc::new(AdvancingExecutor {
                    root: root.into(),
                    next,
                }),
            );

            let comparison = advancing
                .branch_comparison(root, &base_ref, &cancellation)
                .unwrap();

            assert_eq!(comparison.head, compared);
            assert_eq!(comparison.merge_base, ancestor);
            assert_eq!(
                comparison.entries,
                vec![
                    DiffEntry {
                        path: path("deleted.txt"),
                        old_path: None,
                        kind: ChangeKind::Deleted,
                        added_lines: Some(0),
                        removed_lines: Some(1),
                    },
                    DiffEntry {
                        path: path("new\nname.txt"),
                        old_path: Some(path("old.txt")),
                        kind: ChangeKind::Renamed,
                        added_lines: Some(0),
                        removed_lines: Some(0),
                    },
                ]
            );
            let content = advancing
                .diff(
                    &DiffRequest {
                        worktree: root.into(),
                        basis: DiffBasis::MergeBaseToHead {
                            base_ref,
                            head: comparison.head,
                            merge_base: comparison.merge_base,
                        },
                        path: path("new\nname.txt"),
                        old_path: Some(path("old.txt")),
                    },
                    &cancellation,
                )
                .unwrap();
            let DiffContent::Comparison { old, new, .. } = content else {
                panic!("committed range must be a comparison");
            };
            assert_eq!(old.text(), Some("rename contents\n"));
            assert_eq!(new.text(), Some("rename contents\n"));

            // A base offered by the loaded snapshot can disappear before the
            // selected comparison runs. Its full spelling must not select a tag.
            let mut unexpected_comparisons = Vec::new();
            for reference in ["refs/heads/selected", "refs/remotes/origin/selected"] {
                let directory = tempfile::tempdir().unwrap();
                let root = directory.path();
                git(root, &["init", "-b", "main"]);
                if reference.starts_with("refs/remotes/") {
                    git(root, &["remote", "add", "origin", root.to_str().unwrap()]);
                }
                fs::write(root.join("tracked.txt"), b"selected base\n").unwrap();
                git(root, &["add", "tracked.txt"]);
                git(root, &["commit", "-m", "selected base"]);
                let comparison_service = service();
                let base = comparison_service
                    .resolve_head(root, &cancellation)
                    .unwrap()
                    .unwrap();
                git(root, &["update-ref", reference, base.as_str()]);
                fs::write(root.join("tracked.txt"), b"head change\n").unwrap();
                git(root, &["add", "tracked.txt"]);
                git(root, &["commit", "-m", "head change"]);
                let head = comparison_service
                    .resolve_head(root, &cancellation)
                    .unwrap()
                    .unwrap();
                assert_ne!(head, base);
                let snapshot = comparison_service.snapshot(root, &cancellation).unwrap();
                let selected = snapshot
                    .local_refs
                    .iter()
                    .map(|record| &record.name)
                    .chain(snapshot.remote_refs.iter().map(|record| &record.name))
                    .find(|name| name.as_str() == reference)
                    .cloned()
                    .expect("the real snapshot offers this branch comparison base");
                let original = comparison_service
                    .branch_comparison(root, &selected, &cancellation)
                    .unwrap();
                assert_eq!(original.base_oid, base);
                assert_eq!(original.merge_base, base);
                assert!(!original.entries.is_empty());

                // The decoy is HEAD, so falling back to it would silently erase
                // the branch's changes from the comparison instead of failing.
                let decoy = format!("refs/tags/{reference}");
                git(root, &["update-ref", &decoy, head.as_str()]);
                git(root, &["update-ref", "-d", reference]);
                let result = comparison_service.branch_comparison(root, &selected, &cancellation);
                if !matches!(
                    &result,
                    Err(RepositoryError::InvalidOutput {
                        field: "base_ref",
                        ..
                    })
                ) {
                    unexpected_comparisons.push((reference, result));
                }
                assert_eq!(
                    String::from_utf8(git_output(
                        root,
                        &["show-ref", "--verify", "--hash", "--", &decoy]
                    ))
                    .unwrap()
                    .trim(),
                    head.as_str()
                );
                assert_eq!(
                    comparison_service
                        .resolve_head(root, &cancellation)
                        .unwrap(),
                    Some(head)
                );
                assert_eq!(
                    fs::read(root.join("tracked.txt")).unwrap(),
                    b"head change\n"
                );
            }
            assert!(
                unexpected_comparisons.is_empty(),
                "an absent selected ref must not produce a tag-based comparison: {unexpected_comparisons:?}"
            );
        }

        #[test]
        fn explicit_local_worktree_base_never_falls_back_to_a_tag_or_remote() {
            let Some(_git_fixture) = isolated_git_test(concat!(
                module_path!(),
                "::explicit_local_worktree_base_never_falls_back_to_a_tag_or_remote"
            )) else {
                return;
            };

            let mut unexpected_fallbacks = Vec::new();
            for decoy in ["tag", "remote"] {
                let directory = retained_managed_fixture_directory();
                let root = directory.path();
                git(root, &["init", "-b", "main"]);
                git(root, &["commit", "--allow-empty", "-m", "initial"]);
                let head = String::from_utf8(git_output(root, &["rev-parse", "HEAD"]))
                    .unwrap()
                    .trim()
                    .to_owned();
                git(root, &["update-ref", "refs/heads/existing", "HEAD"]);
                git(root, &["update-ref", "refs/tags/release", "HEAD"]);

                if decoy == "tag" {
                    git(
                        root,
                        &["update-ref", "refs/tags/refs/heads/missing", "HEAD"],
                    );
                } else {
                    let unavailable = root.join("unavailable-local-remote.git");
                    git(
                        root,
                        &["remote", "add", "refs", unavailable.to_str().unwrap()],
                    );
                    git(
                        root,
                        &["update-ref", "refs/remotes/refs/heads/missing", "HEAD"],
                    );
                }

                let service = service();
                let cancellation = CancellationToken::new();
                let input = |base: &str| WorktreeInput {
                    repository: root.into(),
                    input: "new-from-base".into(),
                    base: base.into(),
                    managed_directory: ".worktrees/".into(),
                    destination: String::new(),
                    operation_id: OperationId::new(),
                };
                let resolve =
                    |base: &str| service.resolve_worktree_request(&input(base), &cancellation);

                let local = resolve("refs/heads/existing").unwrap();
                assert_eq!(
                    local.base,
                    BaseRevision::LocalBranch(ValidatedBranchName::parse("existing").unwrap()),
                    "an existing explicitly qualified local branch remains local"
                );
                assert!(!local.track);
                assert_eq!(
                    resolve("release").unwrap().base,
                    BaseRevision::object_id(head.clone()).unwrap(),
                    "unqualified tag bases retain their existing meaning"
                );
                if decoy == "tag" {
                    assert_eq!(
                        resolve("refs/tags/refs/heads/missing").unwrap().base,
                        BaseRevision::object_id(head.clone()).unwrap(),
                        "the decoy tag remains available through its own explicit namespace"
                    );
                } else {
                    for base in ["heads/missing", "refs/remotes/refs/heads/missing"] {
                        let request = resolve(base).unwrap();
                        assert_eq!(
                            request.base,
                            BaseRevision::remote_ref("refs/remotes/refs/heads/missing").unwrap(),
                            "cached remote base {base} retains its existing meaning"
                        );
                        assert!(!request.track, "a base override creates local history");
                    }
                }

                // Neither a tag with this spelling nor a cached branch on the remote
                // named `refs` can satisfy a request for this absent local branch.
                let result = resolve("refs/heads/missing");
                if !matches!(
                    &result,
                    Err(RepositoryError::Validation(ValidationError::InvalidBase(_)))
                ) {
                    unexpected_fallbacks.push((decoy, result));
                }
                assert!(
                    !root.join(".worktrees").exists(),
                    "resolving a base must not create the worktree destination"
                );
            }
            assert!(
                unexpected_fallbacks.is_empty(),
                "an explicitly qualified missing local branch must fail instead of selecting a decoy: {unexpected_fallbacks:?}"
            );
        }

        #[test]
        fn worktree_base_uses_the_longest_configured_remote_prefix() {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            git(root, &["init", "-b", "main"]);
            git(
                root,
                &[
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "--allow-empty",
                    "-m",
                    "initial",
                ],
            );
            // Git 2.56 refuses `remote add` for a name nested under an existing
            // remote, but clones configured earlier, or by hand, still carry
            // both; configure them directly as such a clone would.
            for name in ["team", "team/nested"] {
                let unavailable = root.join(format!("missing-{}.git", name.replace('/', "-")));
                git(
                    root,
                    &[
                        "config",
                        &format!("remote.{name}.url"),
                        unavailable.to_str().unwrap(),
                    ],
                );
                git(
                    root,
                    &[
                        "config",
                        &format!("remote.{name}.fetch"),
                        &format!("+refs/heads/*:refs/remotes/{name}/*"),
                    ],
                );
            }
            // No fetch or symbolic remote HEAD: the configured remote names
            // must disambiguate this shared remote-tracking namespace.
            git(
                root,
                &["update-ref", "refs/remotes/team/nested/topic", "HEAD"],
            );
            let service = service();
            let cancellation = CancellationToken::new();
            let input = |base: &str| WorktreeInput {
                repository: root.into(),
                input: "from-cached-topic".into(),
                base: base.into(),
                managed_directory: ".worktrees/".into(),
                destination: String::new(),
                operation_id: OperationId::new(),
            };
            let result = service.resolve_worktree_request(&input("nested/topic"), &cancellation);
            assert!(
                matches!(
                    &result,
                    Err(RepositoryError::Validation(ValidationError::InvalidBase(_)))
                ),
                "topic on team/nested must not masquerade as nested/topic on team: {result:?}"
            );
            let expected = BaseRevision::remote_ref("refs/remotes/team/nested/topic").unwrap();
            for base in ["topic", "team/nested/topic"] {
                let request = service
                    .resolve_worktree_request(&input(base), &cancellation)
                    .unwrap();
                assert_eq!(request.base, expected, "base {base}");
                assert!(!request.track, "a base override creates local history");
            }
        }

        #[test]
        fn persisted_common_directory_preserves_identity_and_main_worktree() {
            let directory = tempfile::tempdir().unwrap();
            git(directory.path(), &["init", "-b", "main", "checkout"]);
            let root = directory.path().join("checkout").canonicalize().unwrap();
            let nested = root.join("nested");
            fs::create_dir(&nested).unwrap();
            let service = service();
            let cancellation = CancellationToken::new();
            let initial = service.discover(&nested, &cancellation).unwrap();
            let reopened = service
                .discover(&initial.common_dir, &cancellation)
                .unwrap();
            assert_eq!(initial.worktree_root.as_deref(), Some(root.as_path()));
            assert_eq!(reopened.worktree_root, initial.worktree_root);
            assert_eq!(reopened.id, initial.id);
            assert_eq!(reopened.common_dir, initial.common_dir);
            assert!(!reopened.is_bare);

            git(&root, &["commit", "--allow-empty", "-m", "initial"]);
            git(&root, &["worktree", "add", "-b", "linked", "../linked"]);
            let linked = directory.path().join("linked").canonicalize().unwrap();
            let linked_info = service.discover(&linked, &cancellation).unwrap();
            let linked_reopened = service
                .discover(&linked_info.git_dir, &cancellation)
                .unwrap();
            assert_eq!(
                linked_reopened.worktree_root.as_deref(),
                Some(linked.as_path())
            );
            assert_eq!(linked_reopened.id, initial.id);
            assert_eq!(linked_reopened.common_dir, initial.common_dir);
            let project_reopened = service
                .discover(&linked_info.common_dir, &cancellation)
                .unwrap();
            assert_eq!(
                project_reopened.worktree_root.as_deref(),
                Some(root.as_path())
            );
            assert_eq!(project_reopened.id, initial.id);
        }

        #[test]
        fn custom_git_directory_resolves_configured_worktree_not_metadata() {
            let directory = tempfile::tempdir().unwrap();
            git(
                directory.path(),
                &[
                    "init",
                    "-b",
                    "main",
                    "--separate-git-dir",
                    "metadata",
                    "checkout",
                ],
            );
            let root = directory.path().join("checkout").canonicalize().unwrap();
            let metadata = directory.path().join("metadata").canonicalize().unwrap();
            git(&root, &["config", "core.worktree", "../checkout"]);
            let service = service();
            let cancellation = CancellationToken::new();
            let initial = service.discover(&root, &cancellation).unwrap();
            let reopened = service
                .discover(&initial.common_dir, &cancellation)
                .unwrap();
            assert_eq!(reopened.common_dir, metadata);
            assert_eq!(reopened.worktree_root.as_deref(), Some(root.as_path()));
            assert_eq!(reopened.id, initial.id);
            assert!(!reopened.is_bare);
        }

        #[test]
        fn separate_git_directory_without_worktree_backlink_is_not_a_root() {
            let directory = tempfile::tempdir().unwrap();
            git(
                directory.path(),
                &[
                    "init",
                    "-b",
                    "main",
                    "--separate-git-dir",
                    "metadata",
                    "checkout",
                ],
            );
            let root = directory.path().join("checkout").canonicalize().unwrap();
            let metadata = directory.path().join("metadata").canonicalize().unwrap();
            let service = service();
            let cancellation = CancellationToken::new();
            assert_eq!(
                service
                    .discover(&root, &cancellation)
                    .unwrap()
                    .worktree_root,
                Some(root),
            );
            let error = service.discover(&metadata, &cancellation).unwrap_err();
            assert!(
                matches!(&error, RepositoryError::NoWorkTree { git_dir } if git_dir == &metadata),
                "{error:?}"
            );
        }

        #[test]
        fn bare_repository_preserves_identity_without_a_worktree() {
            let directory = tempfile::tempdir().unwrap();
            git(
                directory.path(),
                &["init", "--bare", "-b", "main", "bare.git"],
            );
            let root = directory.path().join("bare.git").canonicalize().unwrap();
            let service = service();
            let cancellation = CancellationToken::new();
            let initial = service.discover(&root, &cancellation).unwrap();
            let reopened = service
                .discover(&initial.common_dir, &cancellation)
                .unwrap();
            assert!(reopened.is_bare);
            assert_eq!(reopened.worktree_root, None);
            assert_eq!(reopened.common_dir, root);
            assert_eq!(reopened.id, initial.id);
        }
    }

    #[test]
    fn validates_branch_names_without_normalizing_them() {
        assert_eq!(
            ValidatedBranchName::parse("feature/safe").unwrap().as_str(),
            "feature/safe"
        );
        let encoded = r#""feature/safe""#;
        let branch = serde_json::from_str::<ValidatedBranchName>(encoded).unwrap();
        assert_eq!(serde_json::to_string(&branch).unwrap(), encoded);

        for invalid in [
            "-force",
            "bad name",
            "a..b",
            "a.lock",
            "a@{b",
            "a//b",
            ".hidden",
            "feature/.hidden",
        ] {
            assert!(ValidatedBranchName::parse(invalid).is_err(), "{invalid}");
            let encoded = serde_json::to_string(invalid).unwrap();
            assert!(
                serde_json::from_str::<ValidatedBranchName>(&encoded).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn create_command_keeps_untrusted_values_in_single_arguments() {
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("feature; echo nope");
        let request = CreateWorktreeRequest {
            resolution_warnings: Vec::new(),
            replaces_missing: false,
            setup_intent: None,
            repository: PathBuf::from("/repo"),
            managed_root: root.path().into(),
            managed_ignore_root: None,
            destination: destination.clone(),
            branch: ValidatedBranchName::parse("feature/safe").unwrap(),
            base: BaseRevision::object_id("a".repeat(40)).unwrap(),
            track: false,
            operation_id: OperationId::from_uuid(Uuid::nil()),
        };
        let service = RepositoryService::new("git", Arc::new(FakeExecutor::default()));
        let plan = service.plan_worktree_creation(&request).unwrap();
        assert_eq!(
            plan.resolve_base.arguments.last().unwrap(),
            &OsString::from(format!("{}^{{commit}}", "a".repeat(40)))
        );
        let command = service
            .create_worktree_command(&request, &"a".repeat(40))
            .unwrap();
        assert!(command.arguments.contains(&destination.into_os_string()));
        assert!(
            !command
                .arguments
                .iter()
                .any(|argument| argument == OsStr::new("sh"))
        );
    }

    #[test]
    fn tracking_is_configured_after_creation_from_the_validated_ref() {
        let root = tempfile::tempdir().unwrap();
        let request = CreateWorktreeRequest {
            resolution_warnings: Vec::new(),
            replaces_missing: false,
            setup_intent: None,
            repository: PathBuf::from("/repo"),
            managed_root: root.path().into(),
            managed_ignore_root: None,
            destination: root.path().join("feature"),
            branch: ValidatedBranchName::parse("feature").unwrap(),
            base: BaseRevision::remote_ref("refs/remotes/origin/main").unwrap(),
            track: true,
            operation_id: OperationId::from_uuid(Uuid::nil()),
        };
        let service = RepositoryService::new("git", Arc::new(FakeExecutor::default()));
        let create = service
            .create_worktree_command(&request, &"a".repeat(40))
            .unwrap();
        assert!(create.arguments.contains(&OsString::from("--no-track")));

        let tracking = service.set_upstream_command(&request).unwrap();
        assert!(tracking.arguments.contains(&OsString::from(
            "--set-upstream-to=refs/remotes/origin/main"
        )));
        assert_eq!(tracking.arguments.last(), Some(&OsString::from("feature")));
    }

    fn exit(code: i32, stdout: &[u8]) -> Result<ProcessOutput, ProcessFailure> {
        Ok(ProcessOutput {
            exit_code: Some(code),
            signal: None,
            success: code == 0,
            stdout: stdout.to_vec(),
            stderr: Vec::new(),
        })
    }

    fn launched_failure(stdout: &[u8]) -> ProcessFailure {
        ProcessFailure {
            kind: ProcessFailureKind::Cancelled,
            program: "git".into(),
            exit_code: None,
            signal: None,
            stdout: stdout.to_vec(),
            stderr: b"cancelled".to_vec(),
            message: "cancelled".into(),
            started: true,
        }
    }

    fn unstarted_failure() -> ProcessFailure {
        ProcessFailure {
            kind: ProcessFailureKind::Spawn,
            program: "git".into(),
            exit_code: None,
            signal: None,
            stdout: Vec::new(),
            stderr: Vec::new(),
            message: "no such file".into(),
            started: false,
        }
    }

    fn oid(seed: u8) -> Oid {
        Oid::parse(format!("{:02x}", seed).repeat(20)).unwrap()
    }

    fn path(value: &str) -> RepoPath {
        RepoPath::parse(value).unwrap()
    }

    fn fake_service(
        outputs: Vec<Result<ProcessOutput, ProcessFailure>>,
    ) -> RepositoryService<FakeExecutor> {
        RepositoryService::new("git", Arc::new(FakeExecutor::with_outputs(outputs)))
    }

    fn status_headers() -> Vec<u8> {
        let mut input = b"# branch.oid ".to_vec();
        input.extend_from_slice(oid(1).as_str().as_bytes());
        input.extend_from_slice(b"\0# branch.head main\0");
        input
    }

    #[test]
    fn repo_path_rejects_traversal_absolute_and_empty_paths() {
        assert!(matches!(RepoPath::parse(""), Err(RepoPathError::Empty)));
        assert!(matches!(
            RepoPath::parse("/etc/passwd"),
            Err(RepoPathError::NotRelative { .. })
        ));
        assert!(matches!(
            RepoPath::parse("../outside"),
            Err(RepoPathError::InvalidComponent { .. })
        ));
        assert!(matches!(
            RepoPath::parse("src/../../etc"),
            Err(RepoPathError::InvalidComponent { .. })
        ));
        assert!(matches!(
            RepoPath::parse("./here"),
            Err(RepoPathError::InvalidComponent { .. })
        ));
        assert!(matches!(
            RepoPath::parse("src//main.rs"),
            Err(RepoPathError::EmptyComponent { .. })
        ));
        // Git names a directory with one trailing separator, which is
        // canonicalized rather than refused; a second one is still an empty
        // component.
        assert_eq!(RepoPath::parse("src/").unwrap(), path("src"));
        assert!(matches!(
            RepoPath::parse("src//"),
            Err(RepoPathError::EmptyComponent { .. })
        ));
        assert!(matches!(RepoPath::parse("/"), Err(RepoPathError::Empty)));
        assert!(matches!(
            RepoPath::from_bytes(b"src/\0main.rs"),
            Err(RepoPathError::InteriorNul)
        ));

        let valid = path("src/deep/main.rs");
        assert_eq!(valid.extension().as_deref(), Some("rs"));
        assert_eq!(valid.file_name(), "main.rs");
        assert_eq!(valid.parent(), Some(path("src/deep")));
        assert_eq!(path("main.rs").parent(), None);
        assert_eq!(
            valid.resolve(Path::new("/work/tree")),
            PathBuf::from("/work/tree/src/deep/main.rs")
        );
        // A name that looks like pathspec magic is an ordinary path here; only
        // `--literal-pathspecs` keeps Git from reinterpreting it.
        assert_eq!(path(":(top)odd").display(), ":(top)odd");
    }

    #[cfg(unix)]
    #[test]
    fn repo_path_round_trips_non_utf8_bytes_through_serde() {
        let raw = b"src/\xffbroken.rs";
        let path = RepoPath::from_bytes(raw).unwrap();
        assert_eq!(path.as_bytes(), raw);
        // Lossy display must not be what is stored.
        assert_ne!(path.display().as_bytes(), raw);

        let encoded = serde_json::to_string(&path).unwrap();
        let decoded: RepoPath = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.as_bytes(), raw);
        assert!(
            serde_json::from_str::<RepoPath>("[47, 101, 116, 99]").is_err(),
            "deserialization must re-validate the path"
        );
    }

    #[test]
    fn oid_requires_lowercase_hex_and_rejects_the_null_id() {
        assert!(Oid::parse("a".repeat(40)).is_ok());
        assert!(Oid::parse("a".repeat(64)).is_ok());
        assert!(Oid::parse("A".repeat(40)).is_err());
        assert!(Oid::parse("a".repeat(39)).is_err());
        assert!(Oid::parse("z".repeat(40)).is_err());
        assert!(Oid::parse(ZERO_SHA1).is_ok());
        assert!(matches!(Oid::parse_object(ZERO_SHA1), Err(OidError::Null)));
    }

    #[test]
    fn status_command_lists_every_untracked_file() {
        let service = fake_service(Vec::new());
        let command = service.status_command(Path::new("/repo"));
        assert!(
            command
                .arguments
                .contains(&OsString::from("--untracked-files=all"))
        );
        assert!(
            !command
                .arguments
                .contains(&OsString::from("--untracked-files=normal"))
        );
    }

    #[test]
    fn status_reports_simultaneous_staged_and_unstaged_work_as_two_entries() {
        let mut input = status_headers();
        input.extend_from_slice(
            b"1 MM N... 100644 100644 100644 1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 src/main.rs\0",
        );
        let status = parse_status(&input).unwrap();

        assert_eq!(status.entries.len(), 2);
        assert_eq!(status.entries[0].area, ChangeArea::Staged);
        assert_eq!(status.entries[0].kind, ChangeKind::Modified);
        assert_eq!(status.entries[1].area, ChangeArea::Unstaged);
        assert_eq!(status.entries[1].kind, ChangeKind::Modified);
        assert_eq!(status.entries[0].path, path("src/main.rs"));
        assert_eq!(status.entries[0].path, status.entries[1].path);
        // The badge counts must not change because entries now exist.
        assert_eq!(status.dirty.staged, 1);
        assert_eq!(status.dirty.unstaged, 1);
        assert_eq!(status.area(ChangeArea::Staged).count(), 1);
    }

    #[test]
    fn status_keeps_the_rename_source_on_the_renaming_half_only() {
        let mut input = status_headers();
        input.extend_from_slice(
            b"2 RM N... 100644 100644 100644 1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 R100 new name.txt\0old name.txt\0",
        );
        let status = parse_status(&input).unwrap();

        assert_eq!(status.entries.len(), 2);
        assert_eq!(status.entries[0].kind, ChangeKind::Renamed);
        assert_eq!(status.entries[0].old_path, Some(path("old name.txt")));
        assert_eq!(status.entries[0].path, path("new name.txt"));
        // The worktree half is a modification of the destination, so the source
        // is not part of it.
        assert_eq!(status.entries[1].kind, ChangeKind::Modified);
        assert_eq!(status.entries[1].old_path, None);
    }

    #[test]
    fn status_maps_every_unmerged_code_to_its_conflict_kind() {
        let expected = [
            (&b"DD"[..], ConflictKind::BothDeleted),
            (b"AU", ConflictKind::AddedByUs),
            (b"UD", ConflictKind::DeletedByThem),
            (b"UA", ConflictKind::AddedByThem),
            (b"DU", ConflictKind::DeletedByUs),
            (b"AA", ConflictKind::BothAdded),
            (b"UU", ConflictKind::BothModified),
        ];
        let mut input = status_headers();
        for (code, _) in expected {
            input.extend_from_slice(b"u ");
            input.extend_from_slice(code);
            input.extend_from_slice(b" N... 100644 100644 100644 100644 1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 3333333333333333333333333333333333333333 conflict/");
            input.extend_from_slice(code);
            input.push(0);
        }
        let status = parse_status(&input).unwrap();

        assert_eq!(status.entries.len(), expected.len());
        assert_eq!(status.dirty.conflicted, expected.len() as u32);
        for (entry, (code, kind)) in status.entries.iter().zip(expected) {
            assert_eq!(entry.area, ChangeArea::Conflict, "{:?}", entry.path);
            assert_eq!(entry.kind, ChangeKind::Unmerged);
            assert_eq!(entry.conflict, Some(kind), "{code:?}");
            assert_eq!(entry.added_lines, None);
        }

        let mut invalid = status_headers();
        invalid.extend_from_slice(b"u XY N... 100644 100644 100644 100644 1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 3333333333333333333333333333333333333333 odd\0");
        assert!(parse_status(&invalid).is_err());
    }

    #[test]
    fn status_marks_submodule_entries_and_untracked_files() {
        let mut input = status_headers();
        input.extend_from_slice(
            b"1 .M SC.. 160000 160000 160000 1111111111111111111111111111111111111111 1111111111111111111111111111111111111111 vendor/dep\0",
        );
        input.extend_from_slice(b"? build/output.log\0");
        let status = parse_status(&input).unwrap();

        assert!(status.entries[0].submodule);
        assert_eq!(status.dirty.submodule, 1);
        assert_eq!(status.entries[1].area, ChangeArea::Untracked);
        assert_eq!(status.entries[1].kind, ChangeKind::Untracked);
        assert!(!status.entries[1].submodule);
        assert_eq!(status.dirty.untracked, 1);
    }

    /// `--untracked-files=all` still reports an untracked nested repository as
    /// a directory, because Git will not look inside another repository. That
    /// must not fail the whole snapshot.
    #[test]
    fn a_nested_repository_is_reported_as_its_directory() {
        let mut input = status_headers();
        input.extend_from_slice(b"? subclone/\0");
        input.extend_from_slice(b"? plain/deep/file.txt\0");
        let status = parse_status(&input).unwrap();

        assert_eq!(status.entries[0].path, path("subclone"));
        assert_eq!(status.entries[0].area, ChangeArea::Untracked);
        assert_eq!(status.entries[1].path, path("plain/deep/file.txt"));

        // `ls-files -co` interleaves cached and other entries, so the list is
        // sorted for a stable file tree.
        let listed = parse_path_list(b"subclone/\0a.txt\0", "git ls-files").unwrap();
        assert_eq!(listed, vec![path("a.txt"), path("subclone")]);
    }

    #[cfg(unix)]
    #[test]
    fn status_preserves_newline_and_non_utf8_paths() {
        let mut input = status_headers();
        input.extend_from_slice(b"? two\nlines.txt\0");
        input.extend_from_slice(b"? broken-\xff.txt\0");
        input.extend_from_slice(
            b"1 A. N... 000000 100644 100644 0000000000000000000000000000000000000000 2222222222222222222222222222222222222222 odd \xfe name\0",
        );
        let status = parse_status(&input).unwrap();

        assert_eq!(status.entries[0].path.as_bytes(), b"two\nlines.txt");
        assert_eq!(status.entries[1].path.as_bytes(), b"broken-\xff.txt");
        assert_eq!(status.entries[2].path.as_bytes(), b"odd \xfe name");
    }

    #[test]
    fn status_reports_an_unborn_head_with_its_branch() {
        let input = b"# branch.oid (initial)\0# branch.head main\0? first.txt\0";
        let status = parse_status(input).unwrap();

        assert_eq!(
            status.head,
            HeadState::Unborn {
                branch: Some("main".into())
            }
        );
        assert_eq!(status.branch(), Some("main"));
        assert_eq!(status.entries.len(), 1);
    }

    #[test]
    fn numstat_merging_fills_text_counts_and_leaves_binary_counts_unset() {
        let mut input = status_headers();
        input.extend_from_slice(
            b"1 M. N... 100644 100644 100644 1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 src/main.rs\0",
        );
        input.extend_from_slice(
            b"1 A. N... 000000 100644 100644 0000000000000000000000000000000000000000 2222222222222222222222222222222222222222 art/logo.png\0",
        );
        input.extend_from_slice(
            b"2 R. N... 100644 100644 100644 1111111111111111111111111111111111111111 1111111111111111111111111111111111111111 R100 renamed.txt\0original.txt\0",
        );
        input.extend_from_slice(b"? untracked.txt\0");
        let mut status = parse_status(&input).unwrap();

        let records = parse_numstat(
            b"7\t2\tsrc/main.rs\0-\t-\tart/logo.png\x000\t0\t\0original.txt\0renamed.txt\0",
        )
        .unwrap();
        assert_eq!(records.len(), 3);
        assert_eq!(records[2].path, path("renamed.txt"));
        assert_eq!(records[2].old_path, Some(path("original.txt")));

        merge_numstat(&mut status.entries, ChangeArea::Staged, &records);
        let by_path = |name: &str| {
            status
                .entries
                .iter()
                .find(|entry| entry.path == path(name))
                .unwrap()
        };
        assert_eq!(by_path("src/main.rs").added_lines, Some(7));
        assert_eq!(by_path("src/main.rs").removed_lines, Some(2));
        // Binary files have no line counts, and a `-` must not become zero.
        assert_eq!(by_path("art/logo.png").added_lines, None);
        assert_eq!(by_path("renamed.txt").added_lines, Some(0));
        assert_eq!(by_path("untracked.txt").added_lines, None);
    }

    #[test]
    fn numstat_rejects_a_truncated_rename_record() {
        assert!(matches!(
            parse_numstat(b"0\t0\t\0original.txt\0"),
            Err(GitParseError::Truncated { .. })
        ));
        assert!(parse_numstat(b"x\t1\tfile\0").is_err());
    }

    #[test]
    fn name_status_keeps_rename_pairs_and_merges_counts() {
        let mut entries =
            parse_name_status(b"M\0src/main.rs\0R100\0old.txt\0new.txt\0A\0added.txt\0").unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[1].kind, ChangeKind::Renamed);
        assert_eq!(entries[1].old_path, Some(path("old.txt")));
        assert_eq!(entries[1].path, path("new.txt"));

        let records = parse_numstat(b"3\t1\tsrc/main.rs\0").unwrap();
        merge_diff_numstat(&mut entries, &records);
        assert_eq!(entries[0].added_lines, Some(3));
        assert_eq!(entries[0].removed_lines, Some(1));
        assert_eq!(entries[2].added_lines, None);
    }

    #[test]
    fn history_parses_identities_offsets_and_bodies() {
        let mut input = Vec::new();
        input.extend_from_slice(oid(0x0a).as_str().as_bytes());
        input.push(0);
        input.extend_from_slice(oid(0x0b).as_str().as_bytes());
        input.push(b' ');
        input.extend_from_slice(oid(0x0c).as_str().as_bytes());
        input.extend_from_slice(
            b"\0Ada\0ada@example.invalid\x001700000000 +0230\0Grace\0grace@example.invalid\x001700000900 -0500\0merge branch\0body line\n\n\0",
        );
        let commits = parse_history(&input).unwrap();

        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].oid, oid(0x0a));
        assert_eq!(commits[0].parents, vec![oid(0x0b), oid(0x0c)]);
        assert_eq!(commits[0].author.name, "Ada");
        assert_eq!(commits[0].author.timestamp, 1_700_000_000);
        assert_eq!(commits[0].author.offset_minutes, 150);
        assert_eq!(commits[0].committer.offset_minutes, -300);
        assert_eq!(commits[0].subject, "merge branch");
        assert_eq!(commits[0].body, "body line");
    }

    #[test]
    fn history_rejects_malformed_records_instead_of_skipping_them() {
        // One field short of a record.
        let mut short = Vec::new();
        short.extend_from_slice(oid(1).as_str().as_bytes());
        short.extend_from_slice(b"\0\0Ada\0ada@example.invalid\x001700000000 +0000\0Ada\0ada@example.invalid\x001700000000 +0000\0subject\0");
        assert!(matches!(
            parse_history(&short),
            Err(GitParseError::Malformed { .. })
        ));

        let mut bad_oid = Vec::new();
        bad_oid.extend_from_slice(b"nothex\0\0Ada\0ada@example.invalid\x001700000000 +0000\0Ada\0ada@example.invalid\x001700000000 +0000\0subject\0\0");
        assert!(parse_history(&bad_oid).is_err());
        assert!(matches!(
            parse_history(b"missing terminator"),
            Err(GitParseError::Truncated { .. })
        ));
    }

    /// Git splits the offset field as `N / 100` hours plus `N % 100` minutes
    /// with no range check, so these are the offsets it really reports for
    /// commit objects imported from CVS and Subversion — and a rendered
    /// timestamp has to agree with `git log` on them rather than merely
    /// survive them. The commit objects themselves are pinned against real
    /// Git in `tests/shared_contracts/repository_git_contract.rs`.
    #[test]
    fn a_commit_offset_is_read_exactly_as_git_reads_it() {
        assert_eq!(parse_timezone_offset("+0230"), Some(150));
        assert_eq!(parse_timezone_offset("-0500"), Some(-300));
        // Minutes are not capped at 60: `+0060` displays an hour east of UTC.
        assert_eq!(parse_timezone_offset("+0060"), Some(60));
        // Five digits, which the old four-digit length check rejected.
        assert_eq!(parse_timezone_offset("+51800"), Some(518 * 60));
        assert_eq!(parse_timezone_offset("+9999"), Some(99 * 60 + 99));
        assert_eq!(parse_timezone_offset(""), None);
        assert_eq!(parse_timezone_offset("0230"), None);
        assert_eq!(parse_timezone_offset("+garbage"), None);
        assert_eq!(parse_timezone_offset("+99999999999999"), None);
    }

    /// A date this cannot read costs its own commit its timestamp and nothing
    /// else. The whole 200-commit page used to be discarded instead.
    #[test]
    fn one_unreadable_commit_date_does_not_discard_the_page() {
        let mut input = Vec::new();
        for date in [&b"1700000000 0230"[..], b"", b"1700000000 +0060"] {
            input.extend_from_slice(oid(1).as_str().as_bytes());
            input.extend_from_slice(b"\0\0Ada\0ada@example.invalid\0");
            input.extend_from_slice(date);
            input.extend_from_slice(b"\0Ada\0ada@example.invalid\x001700000000 +0000\0subject\0\0");
        }
        let commits = parse_history(&input).unwrap();

        assert_eq!(commits.len(), 3);
        // An offset with no sign, then no date at all: both degrade to the
        // epoch in UTC without taking the record with them.
        assert_eq!(commits[0].author.timestamp, 1_700_000_000);
        assert_eq!(commits[0].author.offset_minutes, 0);
        assert_eq!(commits[1].author.timestamp, 0);
        assert_eq!(commits[1].author.offset_minutes, 0);
        assert_eq!(commits[2].author.offset_minutes, 60);
        // The committer half of every record was readable and is unaffected.
        assert!(
            commits
                .iter()
                .all(|commit| commit.committer.timestamp == 1_700_000_000)
        );
    }

    #[test]
    fn refs_and_remotes_retain_full_names() {
        let mut input = Vec::new();
        input.extend_from_slice(b"refs/heads/main\0");
        input.extend_from_slice(oid(1).as_str().as_bytes());
        input.extend_from_slice(b"\0\0refs/remotes/origin/main\0*\n");
        input.extend_from_slice(b"refs/remotes/origin/main\0");
        input.extend_from_slice(oid(1).as_str().as_bytes());
        input.extend_from_slice(b"\0\0\0 \n");
        input.extend_from_slice(b"refs/remotes/origin/HEAD\0");
        input.extend_from_slice(oid(1).as_str().as_bytes());
        input.extend_from_slice(b"\0refs/remotes/origin/main\0\0 \n");
        let refs = parse_refs(&input).unwrap();

        assert_eq!(refs.local.len(), 1);
        assert_eq!(refs.local[0].name.as_str(), "refs/heads/main");
        assert_eq!(refs.local[0].name.short_name(), "main");
        assert!(refs.local[0].head);
        assert_eq!(
            refs.local[0]
                .upstream
                .as_ref()
                .map(ValidatedRefName::as_str),
            Some("refs/remotes/origin/main")
        );
        // `refs/remotes/origin/HEAD` is a symbolic ref, so it is the remote's
        // default-branch pointer and not a branch named `HEAD`.
        assert_eq!(refs.remote.len(), 1);
        assert_eq!(refs.remote[0].remote, "origin");
        assert_eq!(refs.remote[0].branch, "main");
        assert_eq!(refs.remote_heads.len(), 1);
        assert_eq!(refs.remote_heads[0].remote, "origin");
        assert_eq!(
            refs.remote_heads[0].target.as_str(),
            "refs/remotes/origin/main"
        );

        let remotes = parse_remote_config(
            b"remote.origin.url\nssh://git@example.invalid/repo.git\0remote.origin.fetch\n+refs/heads/*\0remote.with.dots.pushurl\nhttps://example.invalid/other.git\0remote.origin.gh-resolved\nbase\0remote.stray.gh-resolved\nbase\0",
        )
        .unwrap();
        assert_eq!(remotes.len(), 2);
        assert_eq!(remotes[0].gh_resolved.as_deref(), Some("base"));
        assert_eq!(remotes[1].gh_resolved, None);
        assert_eq!(remotes[0].name, "origin");
        assert_eq!(
            remotes[0].fetch_url.as_deref(),
            Some("ssh://git@example.invalid/repo.git")
        );
        assert_eq!(remotes[0].push_url, None);
        assert_eq!(remotes[1].name, "with.dots");
        assert_eq!(
            remotes[1].push_url.as_deref(),
            Some("https://example.invalid/other.git")
        );
    }

    /// A ref nobody asked about is not evidence that Git's answer to the
    /// question that *was* asked is untrustworthy. Each of these used to
    /// return `Malformed` and take the entire snapshot — every changed path,
    /// every count — with it.
    #[test]
    fn an_unclassifiable_ref_is_skipped_rather_than_fatal() {
        let mut input = Vec::new();
        // Legal, and some tools create it: a ref directly under refs/remotes/
        // with no branch component.
        input.extend_from_slice(b"refs/remotes/weird\0");
        input.extend_from_slice(oid(1).as_str().as_bytes());
        input.extend_from_slice(b"\0\0\0 \n");
        // A branch name Git accepts and no encoding decodes.
        input.extend_from_slice(b"refs/heads/b\xffad\0");
        input.extend_from_slice(oid(2).as_str().as_bytes());
        input.extend_from_slice(b"\0\0\0 \n");
        // A tag, which this format never asks for but a caller could.
        input.extend_from_slice(b"refs/tags/v1\0");
        input.extend_from_slice(oid(3).as_str().as_bytes());
        input.extend_from_slice(b"\0\0\0 \n");
        // A symbolic remote ref that is not a HEAD pointer.
        input.extend_from_slice(b"refs/remotes/origin/alias\0");
        input.extend_from_slice(oid(4).as_str().as_bytes());
        input.extend_from_slice(b"\0refs/remotes/origin/main\0\0 \n");
        input.extend_from_slice(b"refs/heads/main\0");
        input.extend_from_slice(oid(5).as_str().as_bytes());
        input.extend_from_slice(b"\0\0\0*\n");
        let refs = parse_refs(&input).unwrap();

        assert_eq!(refs.local.len(), 1);
        assert_eq!(refs.local[0].oid, oid(5));
        assert!(refs.remote.is_empty());
        assert!(refs.remote_heads.is_empty());

        // The framing itself is still a hard requirement: a record with the
        // wrong field count means the output cannot be walked at all.
        assert!(parse_refs(b"refs/heads/main\0\0\n").is_err());
    }

    #[test]
    fn ahead_behind_counts_read_left_then_right() {
        assert_eq!(parse_ahead_behind_counts(b"3\t2\n").unwrap(), (3, 2));
        assert_eq!(parse_ahead_behind_counts(b"0\t0\n").unwrap(), (0, 0));
        assert!(parse_ahead_behind_counts(b"3\n").is_err());
        assert!(parse_ahead_behind_counts(b"3\t2\t1\n").is_err());
        assert!(parse_ahead_behind_counts(b"ahead\t2\n").is_err());
        assert!(parse_ahead_behind_counts(b"").is_err());
    }

    /// `git remote add te/am` is legal, so `refs/remotes/te/am/main` is `main`
    /// on `te/am` or `am/main` on `te` and the ref name alone cannot say
    /// which. The remote's symbolic `HEAD` is where the boundary is
    /// unambiguous. Both halves of the listing must be split there, because
    /// they exist to be joined on that field: naming the remote `te/am` in one
    /// and `te` in the other silently lost every remote-head lookup.
    #[test]
    fn both_halves_of_a_ref_listing_name_a_remote_the_same_way() {
        let mut input = Vec::new();
        input.extend_from_slice(b"refs/remotes/te/am/HEAD\0");
        input.extend_from_slice(oid(1).as_str().as_bytes());
        input.extend_from_slice(b"\0refs/remotes/te/am/main\0\0 \n");
        input.extend_from_slice(b"refs/remotes/te/am/main\0");
        input.extend_from_slice(oid(2).as_str().as_bytes());
        input.extend_from_slice(b"\0\0\0 \n");
        // A branch whose own name contains a slash, on a remote whose pointer
        // arrives *after* it: the split is against the whole listing, not
        // against whatever has been read so far.
        input.extend_from_slice(b"refs/remotes/origin/feature/x\0");
        input.extend_from_slice(oid(3).as_str().as_bytes());
        input.extend_from_slice(b"\0\0\0 \n");
        input.extend_from_slice(b"refs/remotes/origin/HEAD\0");
        input.extend_from_slice(oid(4).as_str().as_bytes());
        input.extend_from_slice(b"\0refs/remotes/origin/main\0\0 \n");
        // A remote added by hand rather than cloned has no `HEAD` pointer, so
        // there is nothing to split against and the first component is the
        // only reading available — which is also the one Git's own default
        // refspec produces.
        input.extend_from_slice(b"refs/remotes/bare/main\0");
        input.extend_from_slice(oid(5).as_str().as_bytes());
        input.extend_from_slice(b"\0\0\0 \n");
        let refs = parse_refs(&input).unwrap();

        assert_eq!(refs.remote_heads.len(), 2);
        assert_eq!(refs.remote_heads[0].remote, "te/am");
        let named = |name: &str| {
            refs.remote
                .iter()
                .find(|record| record.name.as_str() == name)
                .unwrap_or_else(|| panic!("{name} is missing from {:?}", refs.remote))
        };
        assert_eq!(named("refs/remotes/te/am/main").remote, "te/am");
        assert_eq!(named("refs/remotes/te/am/main").branch, "main");
        assert_eq!(named("refs/remotes/origin/feature/x").remote, "origin");
        assert_eq!(named("refs/remotes/origin/feature/x").branch, "feature/x");
        assert_eq!(named("refs/remotes/bare/main").remote, "bare");
        assert_eq!(named("refs/remotes/bare/main").branch, "main");

        // The join the two fields exist for: every branch of a remote that has
        // a pointer finds that remote's own pointer, and never another's.
        let snapshot = RepositorySnapshot {
            status: StatusSnapshot::default(),
            files: WorkingFiles::default(),
            remotes: Vec::new(),
            local_refs: refs.local.clone(),
            remote_refs: refs.remote.clone(),
            remote_heads: refs.remote_heads.clone(),
            operation: None,
        };
        assert_eq!(
            snapshot
                .remote_head(&named("refs/remotes/te/am/main").remote)
                .map(ValidatedRefName::as_str),
            Some("refs/remotes/te/am/main")
        );
        assert_eq!(
            snapshot
                .remote_head(&named("refs/remotes/origin/feature/x").remote)
                .map(ValidatedRefName::as_str),
            Some("refs/remotes/origin/main")
        );
        assert_eq!(
            snapshot.remote_head(&named("refs/remotes/bare/main").remote),
            None
        );
    }

    /// `cleanup_whitespace` reduces a message this service sent by the rule
    /// Git already applied to the one it stored, so any divergence makes an
    /// identical message compare unequal. Differential against the tool
    /// itself, because `git stripspace` with no arguments *is*
    /// `--cleanup=whitespace`: it right-trims with Git's own `isspace`, which
    /// takes CR but leaves vertical tab and form feed alone.
    #[test]
    fn cleanup_whitespace_agrees_with_git_stripspace() {
        const MESSAGES: [&str; 8] = [
            "a\r\r\n",
            "subject\r\n\r\n\r\nbody  \t\r\n",
            "  a leading space is kept\n#a comment is kept\n\n",
            "\n\n\nsubject\n\n\n\nbody\n\n\n",
            "a vertical tab \x0b\nand a form feed \x0c\n",
            "\t \t \n",
            "",
            "one line, no newline",
        ];
        for message in MESSAGES {
            let Some(expected) = git_stripspace(message) else {
                eprintln!("skipping: `git` is not available on PATH");
                return;
            };
            assert_eq!(cleanup_whitespace(message), expected, "message {message:?}");
        }
    }

    /// The real `git stripspace`'s answer, with the trailing newline it always
    /// appends removed, or `None` when Git is not installed.
    fn git_stripspace(message: &str) -> Option<String> {
        use std::io::Write;

        let mut child = std::process::Command::new("git")
            .arg("stripspace")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .ok()?;
        child
            .stdin
            .take()
            .expect("piped stdin")
            .write_all(message.as_bytes())
            .expect("the message reaches git");
        let output = child.wait_with_output().expect("git stripspace runs");
        assert!(output.status.success(), "git stripspace failed");
        let stdout = String::from_utf8(output.stdout).expect("UTF-8 from a UTF-8 message");
        Some(stdout.strip_suffix('\n').unwrap_or(&stdout).to_owned())
    }

    #[test]
    fn file_tree_synthesizes_directories_without_touching_the_filesystem() {
        let paths = vec![
            path("src/app/main.rs"),
            path("src/lib.rs"),
            path("Cargo.toml"),
            path("src/app/ui/view.rs"),
        ];
        let rows = build_file_tree(&paths);
        let rendered: Vec<_> = rows
            .iter()
            .map(|row| (row.path.display().into_owned(), row.depth, row.directory))
            .collect();

        assert_eq!(
            rendered,
            vec![
                ("src".to_owned(), 0, true),
                ("src/app".to_owned(), 1, true),
                ("src/app/ui".to_owned(), 2, true),
                ("src/app/ui/view.rs".to_owned(), 3, false),
                ("src/app/main.rs".to_owned(), 2, false),
                ("src/lib.rs".to_owned(), 1, false),
                ("Cargo.toml".to_owned(), 0, false),
            ]
        );
    }

    #[test]
    fn path_lists_deduplicate_unmerged_index_stages() {
        let paths =
            parse_path_list(b"src/main.rs\0src/main.rs\0Cargo.toml\0", "git ls-files").unwrap();
        assert_eq!(paths, vec![path("Cargo.toml"), path("src/main.rs")]);
    }

    #[test]
    fn selection_expands_renames_and_removes_duplicates() {
        let selection = vec![
            PathSelection {
                path: path("new.txt"),
                old_path: Some(path("old.txt")),
            },
            PathSelection::new(path("old.txt")),
            PathSelection::new(path("new.txt")),
        ];
        assert_eq!(
            selection_pathspecs(&selection),
            vec![path("old.txt"), path("new.txt")]
        );
    }

    #[test]
    fn pathspec_commands_place_literal_pathspecs_before_the_repository() {
        let service = fake_service(Vec::new());
        let command = service
            .stage_command(
                Path::new("/repo"),
                &[path(":(top)old.txt"), path("new name.txt")],
            )
            .unwrap();

        assert_eq!(command.program, PathBuf::from("git"));
        assert_eq!(
            command.arguments,
            vec![
                OsString::from("--literal-pathspecs"),
                OsString::from("-C"),
                OsString::from("/repo"),
                OsString::from("-c"),
                OsString::from("core.fsmonitor=false"),
                OsString::from("update-index"),
                OsString::from("--add"),
                OsString::from("--remove"),
                OsString::from("--replace"),
                OsString::from("--ignore-skip-worktree-entries"),
                OsString::from("-z"),
                OsString::from("--stdin"),
            ]
        );
        assert_eq!(
            command.stdin.as_deref(),
            Some(b":(top)old.txt\0new name.txt\0".as_slice())
        );
        // A mutation must not disable optional locks: it needs the index lock.
        assert!(
            !command
                .environment
                .contains_key(OsStr::new("GIT_OPTIONAL_LOCKS"))
        );
        assert_eq!(
            command.environment.get(OsStr::new("GIT_TERMINAL_PROMPT")),
            Some(&OsString::from("0"))
        );

        let empty = service.stage_command(Path::new("/repo"), &[]);
        assert!(matches!(empty, Err(ValidationError::EmptySelection)));
    }

    /// NUL-terminated names as `git ls-files -t -z` lists cached entries.
    fn tagged(names: &[u8]) -> Vec<u8> {
        names
            .split_inclusive(|byte| *byte == 0)
            .flat_map(|name| [b"H ".as_slice(), name].concat())
            .collect()
    }

    fn tree_paths(entries: Vec<TreeEntry>) -> Vec<RepoPath> {
        entries.into_iter().map(|entry| entry.path).collect()
    }

    fn large_membership_paths() -> Vec<RepoPath> {
        (0..40_000)
            .map(|index| {
                path(&format!(
                    "generated_component_file_with_an_extraordinarily_long_name_{index:05}.txt"
                ))
            })
            .collect()
    }

    #[test]
    fn large_membership_queries_use_one_census_and_keep_exact_selected_paths() {
        let mut paths = large_membership_paths();
        assert_eq!(bounded_pathspec_batches(&paths).count(), 95);
        let mut expected = vec![paths[0].clone(), paths[39_999].clone()];
        let special = [
            path(":(glob)magic"),
            path("line\nname"),
            RepoPath::from_bytes(b"non-utf8-\xff").unwrap(),
            path("conflict"),
            path("vendor/gitlink"),
        ];
        paths.extend(special.iter().cloned());
        paths.push(path("directory"));
        expected.extend(special);
        let mut census = pathspec_input(&expected);
        // An unmerged index lists one name per stage. Directory descendants
        // and unrelated names must never validate the directory itself.
        census.extend_from_slice(b"conflict\0conflict\0directory/child\0unselected\0");
        let mut tree = Vec::new();
        for name in census.split_inclusive(|byte| *byte == 0) {
            tree.extend_from_slice(format!("100644 blob {}\t", oid(1)).as_bytes());
            tree.extend_from_slice(name);
        }
        let service = fake_service(vec![success(&tagged(&census)), success(&tree)]);
        let cancel = CancellationToken::new();
        assert_eq!(
            service
                .indexed_paths(Path::new("/repo"), &paths, &cancel)
                .unwrap(),
            expected
        );
        assert_eq!(
            tree_paths(
                service
                    .head_tree_entries(Path::new("/repo"), &oid(1), &paths, &cancel)
                    .unwrap()
            ),
            expected
        );
        let commands = service.executor.commands.lock().unwrap();
        assert_eq!(commands.len(), 2, "one census per membership query");
        for command in commands.iter() {
            assert_eq!(command.stdout_limit, 16 * 1024 * 1024);
            assert!(!command.arguments.contains(&paths[0].as_os_str().to_owned()));
        }
    }

    #[test]
    fn large_membership_census_output_limit_retries_every_selected_batch() {
        let expected = large_membership_paths();
        let mut paths = expected.clone();
        paths.push(path("ghost"));
        let mut capped = launched_failure(b"ghost\0");
        capped.kind = ProcessFailureKind::OutputLimit;
        for tree in [false, true] {
            let mut outputs = vec![Err(capped.clone())];
            for batch in bounded_pathspec_batches(&paths) {
                let mut output = Vec::new();
                for path in batch.iter().filter(|path| path.as_bytes() != b"ghost") {
                    if tree {
                        output.extend_from_slice(format!("100644 blob {}\t", oid(1)).as_bytes());
                    } else {
                        output.extend_from_slice(b"H ");
                    }
                    output.extend_from_slice(path.as_bytes());
                    output.push(0);
                }
                outputs.push(success(&output));
            }
            let service = fake_service(outputs);
            let cancel = CancellationToken::new();
            let listed = if tree {
                service
                    .head_tree_entries(Path::new("/repo"), &oid(1), &paths, &cancel)
                    .map(tree_paths)
            } else {
                service.indexed_paths(Path::new("/repo"), &paths, &cancel)
            };
            assert_eq!(
                listed.unwrap(),
                expected,
                "discard the entire capped census"
            );
            let commands = service.executor.commands.lock().unwrap();
            assert_eq!(
                commands.len(),
                96,
                "one capped census plus 95 bounded reads"
            );
            for command in commands.iter() {
                assert_eq!(command.stdout_limit, 16 * 1024 * 1024);
            }
        }
    }

    #[test]
    fn large_membership_census_errors_never_fall_back_or_start_a_mutation() {
        let paths = large_membership_paths();
        for response in [
            Err(launched_failure(b"partial\0")),
            Err(unstarted_failure()),
            exit(128, b""),
            success(b"truncated"),
            success(b"../outside\0"),
        ] {
            let service = fake_service(vec![success(oid(1).as_str().as_bytes()), response]);
            assert!(
                service
                    .unstage(
                        &UnstageRequest {
                            worktree: PathBuf::from("/repo"),
                            selection: paths.iter().cloned().map(PathSelection::new).collect(),
                        },
                        &CancellationToken::new(),
                    )
                    .is_err()
            );
            assert_eq!(service.executor.commands.lock().unwrap().len(), 2);
        }
        let cancellation = CancellationToken::new();
        cancellation.cancel();
        let mut capped = launched_failure(b"partial\0");
        capped.kind = ProcessFailureKind::OutputLimit;
        let service = fake_service(vec![Err(capped)]);
        assert!(
            service
                .indexed_paths(Path::new("/repo"), &paths, &cancellation)
                .is_err()
        );
        assert_eq!(service.executor.commands.lock().unwrap().len(), 1);
    }

    #[test]
    fn large_unstage_with_a_ghost_refuses_the_whole_selection() {
        let indexed = large_membership_paths();
        let mut selection: Vec<_> = indexed.iter().cloned().map(PathSelection::new).collect();
        selection.push(PathSelection::new(path("ghost")));
        let service = fake_service(vec![
            success(oid(1).as_str().as_bytes()),
            success(&tagged(&pathspec_input(&indexed))),
            success(b""),
        ]);
        assert!(matches!(
            service
                .unstage(
                    &UnstageRequest {
                        worktree: PathBuf::from("/repo"),
                        selection
                    },
                    &CancellationToken::new(),
                )
                .unwrap(),
            MutationOutcome::NotApplied {
                failure: MutationFailure::Rejected { .. }
            }
        ));
        assert_eq!(service.executor.commands.lock().unwrap().len(), 3);
    }

    /// `git add` and `git restore --worktree` match a pathspec against the
    /// index and the working tree. The source half of a staged rename is in
    /// neither, so listing it made the whole invocation fatal — exit 128,
    /// nothing staged — and reported as maybe-partial.
    #[test]
    fn a_rename_source_the_index_has_lost_is_not_sent_as_a_pathspec() {
        let selection = vec![PathSelection {
            path: path("new name.txt"),
            old_path: Some(path("old name.txt")),
        }];
        let worktree = tempfile::tempdir().unwrap();
        fs::write(worktree.path().join("new name.txt"), b"renamed").unwrap();
        // Sources, sparse checkout, index, ignore rules, then update-index.
        let unset = exit(1, b"");

        // The index no longer has the source: only HEAD does.
        let service = fake_service(vec![
            no_conflicts(),
            success(b""),
            unset.clone(),
            success(b""),
            exit(1, b""),
            success(b""),
        ]);
        let outcome = service
            .stage(
                &StageRequest {
                    worktree: worktree.path().into(),
                    selection: selection.clone(),
                },
                &CancellationToken::new(),
            )
            .unwrap();
        assert_eq!(
            outcome,
            MutationOutcome::Applied {
                paths: vec![path("new name.txt")]
            }
        );
        let commands = service.executor.commands.lock().unwrap();
        assert_eq!(
            commands[5].stdin.as_deref(),
            Some(b"new name.txt\0".as_slice())
        );
        drop(commands);

        // The index still has it, which is the unstaged rename this
        // application also has to stage as a pair.
        let service = fake_service(vec![
            no_conflicts(),
            success(b"H old name.txt\0"),
            unset,
            success(b"H old name.txt\0"),
            exit(1, b""),
            success(b""),
        ]);
        let outcome = service
            .stage(
                &StageRequest {
                    worktree: worktree.path().into(),
                    selection,
                },
                &CancellationToken::new(),
            )
            .unwrap();
        assert_eq!(
            outcome,
            MutationOutcome::Applied {
                paths: vec![path("old name.txt"), path("new name.txt")]
            }
        );
    }

    /// Matching paths against the whole index is what made `git add` and
    /// `git check-ignore` cost selected paths times index entries, so
    /// tracked paths skip the untracked checks entirely.
    #[test]
    fn stage_checks_only_untracked_paths_and_refuses_a_path_inside_a_gitlink() {
        let worktree = tempfile::tempdir().unwrap();
        let root = worktree.path();
        // `b` was a tracked file and is now a nested repository.
        fs::create_dir_all(root.join("b/.git")).unwrap();
        fs::write(root.join("b/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::create_dir_all(root.join("dir/sub")).unwrap();
        fs::write(root.join("dir/new"), b"new").unwrap();
        fs::write(root.join("dir/sub/new"), b"new").unwrap();
        let request = |names: &[&str]| StageRequest {
            worktree: root.into(),
            selection: names
                .iter()
                .map(|name| PathSelection::new(path(name)))
                .collect(),
        };
        let selected = request(&["a", "b", "dir/new", "dir/sub/new"]);
        let cancel = CancellationToken::new();
        let unset = exit(1, b"");
        let index = success(b"H a\0H b\0");
        let listing = |entries: &[(&str, &str)]| {
            let mut listing = Vec::new();
            for (mode, name) in entries {
                listing.extend_from_slice(format!("{mode} {} 0\t{name}\0", oid(1)).as_bytes());
            }
            success(&listing)
        };
        let files = listing(&[("100644", "a"), ("100644", "b"), ("100644", "dir")]);
        let service = fake_service(vec![
            no_conflicts(),
            unset.clone(),
            index.clone(),
            files,
            exit(1, b""),
            success(b""),
        ]);
        assert!(matches!(
            service.stage(&selected, &cancel).unwrap(),
            MutationOutcome::Applied { .. }
        ));
        let commands = service.executor.commands.lock().unwrap();
        assert!(commands[3].arguments.contains(&OsString::from("-s")));
        assert!(
            commands[4]
                .arguments
                .contains(&OsString::from("--no-index"))
        );
        assert_eq!(
            commands[4].stdin.as_deref(),
            Some(b"./dir/new\0./dir/sub/new\0".as_slice())
        );
        // Naming `b` again adds the gitlink after its file entry is removed.
        assert_eq!(
            commands[5].stdin.as_deref(),
            Some(b"a\0b\0dir/new\0dir/sub/new\0b\0".as_slice())
        );
        drop(commands);

        // A gitlink at an enclosing directory is a submodule.
        let gitlink = listing(&[("100644", "a"), ("100644", "b"), ("160000", "dir/sub")]);
        let service = fake_service(vec![
            no_conflicts(),
            unset.clone(),
            index.clone(),
            gitlink,
            exit(1, b""),
        ]);
        let MutationOutcome::NotApplied {
            failure: MutationFailure::Rejected { reason },
        } = service.stage(&selected, &cancel).unwrap()
        else {
            panic!("a path inside a submodule must not be staged");
        };
        assert_eq!(reason, "dir/sub/new: path is in submodule 'dir/sub'");
        assert_eq!(service.executor.commands.lock().unwrap().len(), 5);

        // An index too large to list leaves the checks to `git add`.
        let mut capped = launched_failure(b"");
        capped.kind = ProcessFailureKind::OutputLimit;
        let service = fake_service(vec![
            no_conflicts(),
            unset.clone(),
            index.clone(),
            Err(capped),
            success(b""),
        ]);
        assert!(matches!(
            service.stage(&selected, &cancel).unwrap(),
            MutationOutcome::Applied { .. }
        ));
        let commands = service.executor.commands.lock().unwrap();
        assert_eq!(commands.len(), 5);
        assert!(commands[4].arguments.contains(&OsString::from("add")));
        drop(commands);

        // Only an untracked path inside a directory needs the index listing.
        let service = fake_service(vec![
            no_conflicts(),
            unset.clone(),
            success(b""),
            exit(1, b""),
            success(b""),
        ]);
        fs::write(root.join("top"), b"new").unwrap();
        assert!(matches!(
            service.stage(&request(&["top"]), &cancel).unwrap(),
            MutationOutcome::Applied { .. }
        ));
        assert_eq!(service.executor.commands.lock().unwrap().len(), 5);

        // An untracked path that no longer exists is refused before Git
        // checks ignores or writes anything.
        let service = fake_service(vec![
            no_conflicts(),
            unset.clone(),
            success(b""),
            listing(&[]),
        ]);
        let MutationOutcome::NotApplied {
            failure: MutationFailure::Rejected { reason },
        } = service
            .stage(&request(&["dir/new", "gone"]), &cancel)
            .unwrap()
        else {
            panic!("a ghost must not be reported staged");
        };
        assert_eq!(reason, "gone: path does not match anything known to git");
        assert_eq!(service.executor.commands.lock().unwrap().len(), 4);

        // A sparse checkout keeps `git add`, which refuses paths outside it.
        let service = fake_service(vec![no_conflicts(), success(b"true\n"), success(b"")]);
        assert!(matches!(
            service.stage(&selected, &cancel).unwrap(),
            MutationOutcome::Applied { .. }
        ));
        let commands = service.executor.commands.lock().unwrap();
        assert_eq!(commands.len(), 3);
        assert!(commands[2].arguments.contains(&OsString::from("add")));
    }

    /// `core.fsmonitor` set to a non-boolean value names a program Git runs
    /// whenever it refreshes the index, and `add`, `restore`, `rm --cached` and
    /// `commit` all refresh the index. Disabling it on reads alone would let a
    /// repository that arrived as an archive run code of its own choosing the
    /// first time the user staged a file, so every invocation is checked here.
    #[test]
    fn every_git_invocation_disables_the_repository_filesystem_monitor() {
        let service = fake_service(Vec::new());
        let worktree = PathBuf::from("/repo");
        let mutations = [
            service
                .stage_command(&worktree, &[path("new.txt")])
                .unwrap(),
            service
                .commit_command(&CommitRequest {
                    worktree: worktree.clone(),
                    message: "subject".into(),
                })
                .unwrap(),
            service.push_command(&publish_request()).unwrap(),
            service.git_literal_mutation(&worktree, ["update-index", "-z", "--index-info"]),
            service.git_literal_mutation(
                &worktree,
                pathspec_arguments(["update-index", "--force-remove"], &[path("new.txt")]),
            ),
            service.git_literal_mutation(
                &worktree,
                pathspec_arguments(["restore", "--worktree"], &[path("new.txt")]),
            ),
        ];
        let reads = [
            service.status_command(&worktree),
            service.remotes_command(&worktree),
        ];

        for command in mutations.iter().chain(reads.iter()) {
            let position = command
                .arguments
                .iter()
                .position(|argument| argument == OsStr::new("core.fsmonitor=false"))
                .unwrap_or_else(|| {
                    panic!("{:?} does not disable core.fsmonitor", command.arguments)
                });
            // Git only accepts `-c` ahead of the subcommand, so the flag has to
            // sit in the global option block rather than anywhere in the argv.
            assert_eq!(command.arguments[position - 1], OsString::from("-c"));
            assert!(
                position <= 4,
                "core.fsmonitor=false is not in the global option block: {:?}",
                command.arguments
            );
        }

        // The read-only lock suppression stays read-only: a mutation needs the
        // index lock it would otherwise be denied.
        for command in &mutations {
            assert!(
                !command
                    .environment
                    .contains_key(OsStr::new("GIT_OPTIONAL_LOCKS"))
            );
        }
        for command in &reads {
            assert_eq!(
                command.environment.get(OsStr::new("GIT_OPTIONAL_LOCKS")),
                Some(&OsString::from("0"))
            );
        }
    }

    #[test]
    fn history_command_pages_two_hundred_commits_from_a_resolved_start() {
        let service = fake_service(Vec::new());
        let command =
            service.history_command(Path::new("/repo"), &oid(2), 3, Some(&path("src/main.rs")));

        assert_eq!(command.arguments[0], OsString::from("--literal-pathspecs"));
        assert_eq!(command.arguments[1], OsString::from("-C"));
        assert!(command.arguments.contains(&OsString::from("--skip=600")));
        assert!(
            command
                .arguments
                .contains(&OsString::from("--max-count=200"))
        );
        assert!(command.arguments.contains(&OsString::from("--date=raw")));
        assert!(
            command
                .arguments
                .contains(&OsString::from(format!("--format={HISTORY_FORMAT}")))
        );
        assert_eq!(
            command.arguments.last(),
            Some(&OsString::from("src/main.rs"))
        );
        assert_eq!(HISTORY_FORMAT.matches("%x00").count() + 1, HISTORY_FIELDS);
    }

    #[test]
    fn history_of_an_unborn_branch_is_empty_without_running_git_log() {
        let service = fake_service(vec![exit(1, b"")]);
        let commits = service
            .history(
                &HistoryRequest {
                    worktree: PathBuf::from("/repo"),
                    revision: HistoryRevision::Head,
                    page: 0,
                    path: None,
                },
                &CancellationToken::new(),
            )
            .unwrap();

        assert!(commits.is_empty());
        assert_eq!(service.executor.commands.lock().unwrap().len(), 1);
    }

    #[test]
    fn unstage_on_an_unborn_head_with_no_indexed_paths_runs_no_mutation() {
        let service = fake_service(vec![exit(1, b""), success(b"")]);
        let outcome = service
            .unstage(
                &UnstageRequest {
                    worktree: PathBuf::from("/repo"),
                    selection: vec![PathSelection::new(path("absent.txt"))],
                },
                &CancellationToken::new(),
            )
            .unwrap();

        assert_eq!(outcome, MutationOutcome::Applied { paths: Vec::new() });
        assert_eq!(service.executor.commands.lock().unwrap().len(), 2);
    }

    #[test]
    fn stage_that_never_started_is_definitively_not_applied() {
        let service = fake_service(vec![
            no_conflicts(),
            exit(1, b""),
            success(b"H a.txt\0"),
            Err(unstarted_failure()),
        ]);
        let outcome = service
            .stage(
                &StageRequest {
                    worktree: PathBuf::from("/repo"),
                    selection: vec![PathSelection::new(path("a.txt"))],
                },
                &CancellationToken::new(),
            )
            .unwrap();
        assert!(matches!(outcome, MutationOutcome::NotApplied { .. }));

        let service = fake_service(vec![
            no_conflicts(),
            exit(1, b""),
            success(b"H a.txt\0"),
            Err(launched_failure(b"")),
        ]);
        let outcome = service
            .stage(
                &StageRequest {
                    worktree: PathBuf::from("/repo"),
                    selection: vec![PathSelection::new(path("a.txt"))],
                },
                &CancellationToken::new(),
            )
            .unwrap();
        assert!(matches!(outcome, MutationOutcome::OutcomeUnknown { .. }));
    }

    #[test]
    fn discard_index_guard_preserves_foreign_or_modified_evidence() {
        for replace in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let index = directory.path().join("index");
            let lock = directory.path().join("index.lock");
            let mut guard = GitFileLock::acquire(&index).unwrap();
            if replace {
                fs::remove_file(&lock).unwrap();
            }
            fs::write(&lock, b"foreign evidence").unwrap();
            assert!(guard.check().is_err());
            assert!(guard.release().is_err());
            drop(guard);
            assert_eq!(fs::read(&lock).unwrap(), b"foreign evidence");
            assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn discard_index_guard_releases_through_its_open_directory_after_a_move() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("metadata");
        let moved = root.path().join("moved");
        fs::create_dir(&directory).unwrap();
        let mut guard = GitFileLock::acquire(&directory.join("index")).unwrap();
        fs::rename(&directory, &moved).unwrap();
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("index.lock"), b"replacement writer").unwrap();
        assert!(guard.check().is_err());
        guard.release().unwrap();
        assert!(!moved.join("index.lock").exists());
        assert_eq!(
            fs::read(directory.join("index.lock")).unwrap(),
            b"replacement writer"
        );
    }

    #[test]
    fn discard_index_guard_releases_owned_lock_during_unwind() {
        let directory = tempfile::tempdir().unwrap();
        let result = std::panic::catch_unwind(|| {
            let _guard = GitFileLock::acquire(&directory.path().join("index")).unwrap();
            panic!("injected discard worker panic");
        });
        assert!(result.is_err());
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    fn fake_discard_service(
        worktree: &Path,
        classifications: Vec<Result<ProcessOutput, ProcessFailure>>,
    ) -> RepositoryService<FakeExecutor> {
        fs::create_dir_all(worktree.join(".git")).unwrap();
        let mut results = Vec::new();
        for classification in classifications {
            results.push(success(b"true\n\n"));
            #[cfg(target_os = "macos")]
            results.push(success(b""));
            results.push(classification);
        }
        fake_service(results)
    }

    #[test]
    fn discard_requires_confirmation_and_never_removes_a_directory() {
        let worktree = tempfile::tempdir().unwrap();
        fs::create_dir(worktree.path().join("keep")).unwrap();
        fs::write(worktree.path().join("keep/file.txt"), b"data").unwrap();

        // Resolve the index and classify the selection once per request,
        // while holding the index lock against external Git writers.
        let service = fake_discard_service(worktree.path(), vec![success(b""), success(b"")]);
        let unconfirmed = service.discard(
            &DiscardRequest {
                worktree: worktree.path().to_path_buf(),
                tracked: Vec::new(),
                untracked: vec![path("keep/file.txt")],
                confirmed: false,
            },
            &CancellationToken::new(),
        );
        assert!(matches!(
            unconfirmed,
            Err(RepositoryError::Validation(
                ValidationError::ConfirmationRequired
            ))
        ));
        assert!(worktree.path().join("keep/file.txt").exists());

        let directory = service
            .discard(
                &DiscardRequest {
                    worktree: worktree.path().to_path_buf(),
                    tracked: Vec::new(),
                    untracked: vec![path("keep")],
                    confirmed: true,
                },
                &CancellationToken::new(),
            )
            .unwrap();
        assert!(matches!(directory, MutationOutcome::NotApplied { .. }));
        assert!(worktree.path().join("keep/file.txt").exists());

        let removed = service
            .discard(
                &DiscardRequest {
                    worktree: worktree.path().to_path_buf(),
                    tracked: Vec::new(),
                    untracked: vec![path("keep/file.txt"), path("keep/file.txt")],
                    confirmed: true,
                },
                &CancellationToken::new(),
            )
            .unwrap();
        assert_eq!(
            removed,
            MutationOutcome::Applied {
                paths: vec![path("keep/file.txt")]
            }
        );
        assert!(!worktree.path().join("keep/file.txt").exists());
        assert!(worktree.path().join("keep").is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn discard_refuses_to_follow_a_symlinked_directory_out_of_the_worktree() {
        let worktree = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), b"secret").unwrap();
        std::os::unix::fs::symlink(outside.path(), worktree.path().join("link")).unwrap();

        let service = fake_discard_service(worktree.path(), vec![success(b"")]);
        let outcome = service
            .discard(
                &DiscardRequest {
                    worktree: worktree.path().to_path_buf(),
                    tracked: Vec::new(),
                    untracked: vec![path("link/secret.txt")],
                    confirmed: true,
                },
                &CancellationToken::new(),
            )
            .unwrap();

        assert!(matches!(
            outcome,
            MutationOutcome::NotApplied {
                failure: MutationFailure::Path { .. }
            }
        ));
        assert!(outside.path().join("secret.txt").exists());
    }

    /// The ancestor check and the unlink used to be two independent path
    /// resolutions, so a directory that was a real directory when it was
    /// checked could be a symlink by the time `remove_file` followed it. The
    /// unlink is now relative to the descriptor the check verified, which makes
    /// the window unexploitable rather than merely narrow.
    ///
    /// The swap runs concurrently because that is the only way to exercise an
    /// atomicity defect at all; the assertion is one-sided, so this can fail
    /// only when a path outside the worktree really was deleted.
    #[cfg(unix)]
    #[test]
    fn discard_never_unlinks_outside_the_worktree_while_an_ancestor_is_swapped() {
        const ROUNDS: usize = 400;

        let worktree = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let hostage = outside.path().join("victim.txt");
        fs::write(&hostage, b"outside").unwrap();

        let parked_directory = worktree.path().join("parked-directory");
        let parked_link = worktree.path().join("parked-link");
        let active = worktree.path().join("sub");
        fs::create_dir(&parked_directory).unwrap();
        std::os::unix::fs::symlink(outside.path(), &parked_link).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let swapper = {
            let stop = Arc::clone(&stop);
            let parked_directory = parked_directory.clone();
            let parked_link = parked_link.clone();
            let active = active.clone();
            thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    for parked in [&parked_directory, &parked_link] {
                        let _ = fs::rename(parked, &active);
                        let _ = fs::rename(&active, parked);
                    }
                }
            })
        };

        let request = DiscardRequest {
            worktree: worktree.path().to_path_buf(),
            tracked: Vec::new(),
            untracked: vec![path("sub/victim.txt")],
            confirmed: true,
        };
        let service = fake_discard_service(
            worktree.path(),
            (0..=ROUNDS).map(|_| success(b"")).collect(),
        );
        for _ in 0..ROUNDS {
            let _ = fs::write(parked_directory.join("victim.txt"), b"inside");
            let _ = fs::write(active.join("victim.txt"), b"inside");
            let _ = service.discard(&request, &CancellationToken::new());
            assert!(
                hostage.exists(),
                "discard followed a swapped ancestor out of the worktree"
            );
        }

        stop.store(true, Ordering::Relaxed);
        swapper.join().unwrap();

        // Each swap is balanced, so the swapper leaves `active` absent and both
        // prepared entries where they started. This quiescent round proves the
        // deletion the loop above was racing really happens, rather than being
        // refused every time.
        fs::rename(&parked_directory, &active).unwrap();
        fs::write(active.join("victim.txt"), b"inside").unwrap();
        let outcome = service
            .discard(&request, &CancellationToken::new())
            .unwrap();
        assert_eq!(
            outcome,
            MutationOutcome::Applied {
                paths: vec![path("sub/victim.txt")]
            }
        );
        assert!(!active.join("victim.txt").exists());
        assert!(hostage.exists());
    }

    /// `symlink_metadata` refuses to follow only the *final* component, so
    /// classifying `link/secret.txt` by name reported the file the link's target
    /// contains and the read that followed happily returned its bytes. Every
    /// component is now resolved beneath the worktree, so a link anywhere in the
    /// path is a refusal rather than a redirect.
    #[cfg(unix)]
    #[test]
    fn a_worktree_side_is_never_read_through_a_symlinked_directory() {
        let worktree = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), b"secret").unwrap();
        std::os::unix::fs::symlink(outside.path(), worktree.path().join("link")).unwrap();

        // An empty index listing leaves the old side absent, so the comparison
        // is decided entirely by what the worktree side reads.
        let service = fake_service(vec![success(b"")]);
        let content = service
            .diff(
                &DiffRequest {
                    worktree: worktree.path().to_path_buf(),
                    basis: DiffBasis::IndexToWorktree,
                    path: path("link/secret.txt"),
                    old_path: None,
                },
                &CancellationToken::new(),
            )
            .unwrap();

        let DiffContent::Comparison { new, .. } = content else {
            panic!("expected a comparison, got {content:?}");
        };
        assert!(
            matches!(new, DiffSide::Unreadable { .. }),
            "the worktree side was read through a symlinked directory: {new:?}"
        );
    }

    /// `--cleanup=strip` removes every line starting with `core.commentChar`,
    /// which is why Git's own default for `-F`/`--file` is `whitespace`: a
    /// message that was never shown in an editor has no commentary in it, so
    /// a subject like `#42 fix the thing` is content, not a comment.
    #[test]
    fn commit_sends_the_message_on_stdin_without_stripping_comment_lines() {
        let service = fake_service(Vec::new());
        let command = service
            .commit_command(&CommitRequest {
                worktree: PathBuf::from("/repo"),
                message: "#42 fix the thing\n\nbody\n".into(),
            })
            .unwrap();

        assert_eq!(
            command.arguments,
            vec![
                OsString::from("-C"),
                OsString::from("/repo"),
                OsString::from("-c"),
                OsString::from("core.fsmonitor=false"),
                OsString::from("commit"),
                OsString::from("--file=-"),
                OsString::from("--cleanup=whitespace"),
            ]
        );
        assert_eq!(
            command.stdin.as_deref(),
            Some(&b"#42 fix the thing\n\nbody\n"[..])
        );
        assert!(matches!(
            service.commit_command(&CommitRequest {
                worktree: PathBuf::from("/repo"),
                message: "   \n".into(),
            }),
            Err(ValidationError::EmptyCommitMessage)
        ));
    }

    #[test]
    fn commit_without_staged_changes_is_not_created() {
        let service = fake_service(vec![
            // Nothing staged, and no sequencer state waiting to be concluded.
            exit(0, b""),
            success(b".git/MERGE_HEAD\n.git/CHERRY_PICK_HEAD\n.git/REVERT_HEAD\n"),
        ]);
        let outcome = service
            .commit(
                &CommitRequest {
                    worktree: PathBuf::from("/repo"),
                    message: "subject".into(),
                },
                &CancellationToken::new(),
            )
            .unwrap();

        assert!(matches!(
            outcome,
            CommitOutcome::NotCreated {
                failure: MutationFailure::Rejected { .. }
            }
        ));
        // Nothing beyond the two questions ran: no commit was attempted.
        assert_eq!(service.executor.commands.lock().unwrap().len(), 2);
    }

    /// A `git commit` that exits 0 made the commit HEAD now names, and that is
    /// the end of the question. A `prepare-commit-msg` hook prepending a
    /// ticket prefix is the ordinary furniture of a corporate repository, and
    /// a message comparison that outranked Git's own exit code reported every
    /// commit in one as "git reported success but HEAD names a commit this did
    /// not write".
    #[test]
    fn a_hook_that_rewrote_the_message_does_not_unmake_a_successful_commit() {
        let service = fake_service(vec![
            // Staged changes exist.
            exit(1, b""),
            success(format!("{}\n", oid(1)).as_bytes()),
            // `git commit` succeeded.
            success(b""),
            success(format!("{}\n", oid(2)).as_bytes()),
        ]);
        let outcome = service
            .commit(
                &CommitRequest {
                    worktree: PathBuf::from("/repo"),
                    message: "subject".into(),
                },
                &CancellationToken::new(),
            )
            .unwrap();

        match outcome {
            CommitOutcome::Created {
                oid: created,
                warnings,
            } => {
                assert_eq!(created, oid(2));
                assert!(warnings.is_empty(), "nothing failed: {warnings:?}");
            }
            other => panic!("expected a created commit, got {other:?}"),
        }
        // No fifth command: the message the hook stored was never read, so no
        // canned answer for it had to exist. Reading it could only produce a
        // worse answer than the one Git already gave.
        assert_eq!(service.executor.commands.lock().unwrap().len(), 4);
    }

    #[test]
    fn commit_that_moved_head_despite_a_failure_is_created_with_a_warning() {
        let service = fake_service(vec![
            // Staged changes exist.
            exit(1, b""),
            success(format!("{}\n", oid(1)).as_bytes()),
            // The commit itself failed, e.g. a cancellation that arrived after
            // `git commit` had already moved the ref.
            exit(1, b""),
            success(format!("{}\n", oid(2)).as_bytes()),
            // The commit at the new HEAD carries this call's message, with the
            // `Change-Id` trailer a `commit-msg` hook is allowed to append.
            success(b"subject\n\nChange-Id: I0\n\0"),
        ]);
        let outcome = service
            .commit(
                &CommitRequest {
                    worktree: PathBuf::from("/repo"),
                    message: "subject".into(),
                },
                &CancellationToken::new(),
            )
            .unwrap();

        match outcome {
            CommitOutcome::Created {
                oid: created,
                warnings,
            } => {
                assert_eq!(created, oid(2));
                assert_eq!(warnings.len(), 1);
            }
            other => panic!("expected a created commit, got {other:?}"),
        }
        // The message really was consulted, and it was consulted about the
        // commit HEAD moved to: on this path the message is the only evidence
        // of authorship there is, so a version of this that reached the same
        // verdict without asking would be reaching it by assumption.
        let commands = service.executor.commands.lock().unwrap();
        assert_eq!(commands.len(), 5);
        assert!(
            commands[4].arguments.ends_with(&[
                OsString::from("log"),
                OsString::from("-z"),
                OsString::from("--max-count=1"),
                OsString::from("--format=%B"),
                OsString::from("--end-of-options"),
                OsString::from(oid(2).as_str()),
            ]),
            "{:?}",
            commands[4].arguments
        );
    }

    /// The embedded terminals share this worktree and `MutationLocks` cannot
    /// exclude them, so HEAD moving while this commit failed may be the user's
    /// own `git commit` landing. Claiming that object id attributed a
    /// stranger's commit — a stranger's message, a stranger's contents — to
    /// this call. Denying it is no better, because the hook that rewrites a
    /// message is entitled to make the same evidence disappear for a commit
    /// this call did write. Unknown is the only honest answer, and a
    /// reconciliation read that fails itself lands in the same place rather
    /// than becoming an error.
    #[test]
    fn a_commit_this_call_did_not_write_is_never_claimed_or_denied() {
        let service = fake_service(vec![
            exit(1, b""),
            success(format!("{}\n", oid(1)).as_bytes()),
            exit(1, b"the hook said no\n"),
            success(format!("{}\n", oid(2)).as_bytes()),
            success(b"someone else's work\n\0"),
        ]);
        let outcome = service
            .commit(
                &CommitRequest {
                    worktree: PathBuf::from("/repo"),
                    message: "subject".into(),
                },
                &CancellationToken::new(),
            )
            .unwrap();
        assert!(
            matches!(outcome, CommitOutcome::OutcomeUnknown { .. }),
            "got {outcome:?}"
        );

        // The authorship read is a read, and a read never downgrades a
        // mutation that may have completed into a hard error.
        let service = fake_service(vec![
            exit(1, b""),
            success(format!("{}\n", oid(1)).as_bytes()),
            exit(1, b"the hook said no\n"),
            success(format!("{}\n", oid(2)).as_bytes()),
            exit(128, b""),
        ]);
        let outcome = service
            .commit(
                &CommitRequest {
                    worktree: PathBuf::from("/repo"),
                    message: "subject".into(),
                },
                &CancellationToken::new(),
            )
            .expect("a failed reconciliation read is an outcome, not an error");
        assert!(
            matches!(outcome, CommitOutcome::OutcomeUnknown { .. }),
            "got {outcome:?}"
        );
    }

    #[test]
    fn commit_that_left_head_alone_is_not_created() {
        let service = fake_service(vec![
            exit(1, b""),
            success(format!("{}\n", oid(1)).as_bytes()),
            Err(launched_failure(b"")),
            success(format!("{}\n", oid(1)).as_bytes()),
        ]);
        let outcome = service
            .commit(
                &CommitRequest {
                    worktree: PathBuf::from("/repo"),
                    message: "subject".into(),
                },
                &CancellationToken::new(),
            )
            .unwrap();

        assert!(matches!(outcome, CommitOutcome::NotCreated { .. }));
    }

    #[test]
    fn commit_is_unknown_when_head_cannot_be_read_afterwards() {
        let service = fake_service(vec![
            exit(1, b""),
            success(format!("{}\n", oid(1)).as_bytes()),
            success(b""),
            // Reconciliation itself failed.
            exit(128, b""),
        ]);
        let outcome = service
            .commit(
                &CommitRequest {
                    worktree: PathBuf::from("/repo"),
                    message: "subject".into(),
                },
                &CancellationToken::new(),
            )
            .unwrap();

        assert!(matches!(outcome, CommitOutcome::OutcomeUnknown { .. }));
    }

    #[test]
    fn commit_that_reported_success_without_moving_head_is_unknown() {
        let service = fake_service(vec![
            exit(1, b""),
            success(format!("{}\n", oid(1)).as_bytes()),
            success(b""),
            success(format!("{}\n", oid(1)).as_bytes()),
        ]);
        let outcome = service
            .commit(
                &CommitRequest {
                    worktree: PathBuf::from("/repo"),
                    message: "subject".into(),
                },
                &CancellationToken::new(),
            )
            .unwrap();

        assert!(matches!(
            outcome,
            CommitOutcome::OutcomeUnknown {
                failure: MutationFailure::Rejected { .. }
            }
        ));
    }

    fn publish_request() -> PushRequest {
        PushRequest {
            worktree: PathBuf::from("/repo"),
            branch: ValidatedBranchName::parse("feature").unwrap(),
            target: PushTarget::SetUpstream {
                remote: "origin".into(),
                remote_branch: ValidatedBranchName::parse("feature").unwrap(),
            },
        }
    }

    #[test]
    fn push_command_sets_upstream_with_an_explicit_refspec_and_never_forces() {
        let service = fake_service(Vec::new());
        let command = service.push_command(&publish_request()).unwrap();

        assert_eq!(
            command.arguments,
            vec![
                OsString::from("-C"),
                OsString::from("/repo"),
                OsString::from("-c"),
                OsString::from("core.fsmonitor=false"),
                OsString::from("push"),
                OsString::from("--porcelain"),
                OsString::from("--set-upstream"),
                OsString::from("origin"),
                OsString::from("refs/heads/feature:refs/heads/feature"),
            ]
        );
        assert!(
            !command
                .arguments
                .iter()
                .any(|argument| argument.to_string_lossy().contains("force"))
        );

        let existing = service
            .push_command(&PushRequest {
                worktree: PathBuf::from("/repo"),
                branch: ValidatedBranchName::parse("feature").unwrap(),
                target: PushTarget::Upstream {
                    remote: "upstream".into(),
                    remote_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
                },
            })
            .unwrap();
        assert!(
            !existing
                .arguments
                .contains(&OsString::from("--set-upstream"))
        );
        assert_eq!(
            existing.arguments.last(),
            Some(&OsString::from("refs/heads/feature:refs/heads/main"))
        );

        assert!(matches!(
            service.push_command(&PushRequest {
                worktree: PathBuf::from("/repo"),
                branch: ValidatedBranchName::parse("feature").unwrap(),
                target: PushTarget::Upstream {
                    remote: "--upload-pack=evil".into(),
                    remote_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
                },
            }),
            Err(ValidationError::InvalidRemote(_))
        ));
    }

    /// The refspec's destination is what the *remote* calls the branch, whether
    /// the upstream arrived as a remote-tracking ref or out of
    /// `branch.<name>.merge`.
    #[test]
    fn a_refspec_destination_is_never_a_remote_tracking_ref() {
        let service = fake_service(Vec::new());
        let refspec = |remote: &str, upstream: &str| {
            service
                .push_command(&PushRequest {
                    worktree: PathBuf::from("/repo"),
                    branch: ValidatedBranchName::parse("feature").unwrap(),
                    target: PushTarget::Upstream {
                        remote: remote.into(),
                        remote_ref: ValidatedRefName::parse(upstream).unwrap(),
                    },
                })
                .map(|command| command.arguments.last().unwrap().clone())
        };

        // What a snapshot's `%(upstream)` gives, which is the spelling the
        // sidebar carries. Pushing this one verbatim created a literal
        // `refs/remotes/origin/main` in the remote and left the branch alone.
        assert_eq!(
            refspec("origin", "refs/remotes/origin/main").unwrap(),
            OsString::from("refs/heads/feature:refs/heads/main")
        );
        // A branch published under another name follows the upstream's name.
        assert_eq!(
            refspec("origin", "refs/remotes/origin/published").unwrap(),
            OsString::from("refs/heads/feature:refs/heads/published")
        );
        // A slash in the branch name is not a second boundary to guess at.
        assert_eq!(
            refspec("origin", "refs/remotes/origin/topic/one").unwrap(),
            OsString::from("refs/heads/feature:refs/heads/topic/one")
        );
        // Split at the remote name that is known, not at the first slash: with
        // a remote called `te`, this ref tracks the branch `am/main`.
        assert_eq!(
            refspec("te", "refs/remotes/te/am/main").unwrap(),
            OsString::from("refs/heads/feature:refs/heads/am/main")
        );
        // What `branch.<name>.merge` holds is already the remote's own name.
        assert_eq!(
            refspec("origin", "refs/heads/main").unwrap(),
            OsString::from("refs/heads/feature:refs/heads/main")
        );
        // A tracking ref under a different remote names no branch on this one,
        // and which branch it meant is not something to guess on the wire.
        assert!(matches!(
            refspec("origin", "refs/remotes/upstream/main"),
            Err(ValidationError::ForeignTrackingRef { .. })
        ));
        // Nor can the wire-side type be spelled with a tracking ref directly,
        // which is also what keeps a deserialized outcome honest.
        assert!(matches!(
            RemoteSideRef::parse("refs/remotes/origin/main"),
            Err(ValidationError::NotARemoteSideRef(_))
        ));
        assert!(matches!(
            RemoteSideRef::parse("main"),
            Err(ValidationError::NotARemoteSideRef(_))
        ));
    }

    #[test]
    fn push_validates_the_remote_branch_name_with_git() {
        let service = fake_service(vec![exit(1, b"")]);
        let outcome = service
            .push(&publish_request(), &CancellationToken::new())
            .unwrap();

        assert!(matches!(
            outcome,
            PushOutcome::NotPushed {
                failure: MutationFailure::Rejected { .. }
            }
        ));
        let commands = service.executor.commands.lock().unwrap();
        assert_eq!(
            commands[0].arguments,
            vec![
                OsString::from("-C"),
                OsString::from("/repo"),
                OsString::from("-c"),
                OsString::from("core.fsmonitor=false"),
                OsString::from("--no-optional-locks"),
                OsString::from("-c"),
                OsString::from("diff.autoRefreshIndex=false"),
                OsString::from("check-ref-format"),
                OsString::from("refs/heads/feature"),
            ]
        );
    }

    /// The two `check-ref-format` invocations answer the same question about
    /// the same kind of argument and touch no repository state, so they are
    /// both reads. One of them used to be built as a mutation, which took the
    /// index lock and refreshed the index to inspect a string.
    #[test]
    fn every_command_that_plans_a_worktree_is_classified_as_a_read() {
        let service = fake_service(Vec::new());
        // The destination is validated against a real directory before any
        // command is built.
        let managed = tempfile::tempdir().unwrap();
        let plan = service
            .plan_worktree_creation(&CreateWorktreeRequest {
                resolution_warnings: Vec::new(),
                replaces_missing: false,
                setup_intent: None,
                repository: PathBuf::from("/repo"),
                managed_root: managed.path().to_path_buf(),
                managed_ignore_root: None,
                destination: managed.path().join("feature"),
                branch: ValidatedBranchName::parse("feature").unwrap(),
                base: BaseRevision::LocalBranch(ValidatedBranchName::parse("main").unwrap()),
                track: false,
                operation_id: OperationId::new(),
            })
            .unwrap();

        assert_eq!(
            plan.check_branch_absent
                .environment
                .get(OsStr::new("GIT_NO_LAZY_FETCH")),
            Some(&OsString::from("1")),
            "checking a new branch name must not fetch missing promisor objects"
        );

        for command in [
            &plan.validate_branch,
            &plan.resolve_base,
            &plan.check_branch_absent,
        ] {
            assert!(
                command
                    .arguments
                    .contains(&OsString::from("--no-optional-locks")),
                "{:?} must decline the index lock",
                command.arguments
            );
            assert!(
                command
                    .arguments
                    .contains(&OsString::from("diff.autoRefreshIndex=false")),
                "{:?} must not refresh the index",
                command.arguments
            );
        }
    }

    #[test]
    fn a_successful_push_reports_the_pushed_commit() {
        let service = fake_service(vec![
            success(b""),
            success(b""),
            success(format!("{}\n", oid(4)).as_bytes()),
            success(format!("{}\n", oid(4)).as_bytes()),
            success(b"/origin\0"),
            success(b""),
            success(b"/origin\n"),
            success(b"To /origin\n*\trefs/heads/feature:refs/heads/feature\t[new branch]\nDone\n"),
            success(b""),
            success(format!("{}\n", oid(4)).as_bytes()),
            success(format!("{}\n", oid(4)).as_bytes()),
        ]);
        let outcome = service
            .push(&publish_request(), &CancellationToken::new())
            .unwrap();

        assert_eq!(
            outcome,
            PushOutcome::Pushed {
                remote: "origin".into(),
                remote_ref: RemoteSideRef::parse("refs/heads/feature").unwrap(),
                oid: oid(4),
            }
        );
    }

    #[test]
    fn a_rejected_push_is_definitively_not_pushed() {
        let service = fake_service(vec![
            success(b""),
            success(b""),
            success(format!("{}\n", oid(4)).as_bytes()),
            success(format!("{}\n", oid(4)).as_bytes()),
            success(b"/origin\0"),
            success(b""),
            success(b"/origin\n"),
            exit(
                1,
                b"To /origin\n!\trefs/heads/feature:refs/heads/feature\t[rejected] (fetch first)\nDone\n",
            ),
        ]);
        let outcome = service
            .push(&publish_request(), &CancellationToken::new())
            .unwrap();

        assert!(matches!(outcome, PushOutcome::NotPushed { .. }));
        // No endpoint lookup follows rejection; only private preflight configuration reads run.
        assert_eq!(service.executor.commands.lock().unwrap().len(), 8);
    }

    #[test]
    fn a_push_is_refused_only_when_every_destination_refused_it() {
        let refspec = "refs/heads/main:refs/heads/main";
        let refused = |url: &str| {
            format!("To {url}\n!\t{refspec}\t[rejected] (fetch first)\nDone\n").into_bytes()
        };
        let accepted =
            |url: &str| format!("To {url}\n \t{refspec}\taaaa..bbbb\nDone\n").into_bytes();
        let one = [OsString::from("/a")];
        let two = [OsString::from("/a"), OsString::from("/b")];

        assert!(push_refused_everywhere(&refused("/a"), refspec, Some(&one)));
        assert!(push_refused_everywhere(
            &[refused("/a"), refused("/b")].concat(),
            refspec,
            Some(&two)
        ));
        // The second destination took the branch.
        assert!(!push_refused_everywhere(
            &[refused("/a"), accepted("/b")].concat(),
            refspec,
            Some(&two)
        ));
        // The second destination reported nothing, so it may or may not have.
        assert!(!push_refused_everywhere(
            &refused("/a"),
            refspec,
            Some(&two)
        ));
        // A refusal of some other ref says nothing about this one.
        assert!(!push_refused_everywhere(
            b"To /a\n!\trefs/heads/x:refs/heads/x\t[rejected]\nDone\n",
            refspec,
            Some(&one)
        ));
        // Without the destinations Git pushed to, nothing can be counted.
        assert!(!push_refused_everywhere(&refused("/a"), refspec, None));
    }

    #[test]
    fn a_push_that_never_started_is_not_pushed() {
        let service = fake_service(vec![
            success(b""),
            success(b""),
            success(format!("{}\n", oid(4)).as_bytes()),
            success(format!("{}\n", oid(4)).as_bytes()),
            success(b"/origin\0"),
            success(b""),
            success(b"/origin\n"),
            Err(unstarted_failure()),
        ]);
        let outcome = service
            .push(&publish_request(), &CancellationToken::new())
            .unwrap();

        assert!(matches!(outcome, PushOutcome::NotPushed { .. }));
        assert_eq!(service.executor.commands.lock().unwrap().len(), 8);
    }

    #[test]
    fn an_uncertain_push_whose_remote_matches_is_reconciled_as_pushed() {
        let service = fake_service(vec![
            success(b""),
            success(b""),
            success(format!("{}\n", oid(4)).as_bytes()),
            success(format!("{}\n", oid(4)).as_bytes()),
            success(b"/origin\0"),
            success(b""),
            success(b"/origin\n"),
            Err(launched_failure(b"To /origin\n")),
            success(b"/origin\0"),
            success(b""),
            success(b"/origin\n"),
            success(format!("{}\trefs/heads/feature\n", oid(4)).as_bytes()),
        ]);
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let outcome = service.push(&publish_request(), &cancelled).unwrap();

        assert_eq!(
            outcome,
            PushOutcome::Pushed {
                remote: "origin".into(),
                remote_ref: RemoteSideRef::parse("refs/heads/feature").unwrap(),
                oid: oid(4),
            }
        );
        let commands = service.executor.commands.lock().unwrap();
        let count: u32 = commands[11].environment[OsStr::new("GIT_CONFIG_COUNT")]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        let marker = commands[11].environment
            [OsStr::new(&format!("GIT_CONFIG_VALUE_{}", count - 1))]
        .clone();
        assert_eq!(
            commands[11].environment[OsStr::new(&format!("GIT_CONFIG_KEY_{}", count - 1))],
            OsString::from("url./origin.insteadOf")
        );
        assert_eq!(
            commands[11].arguments,
            vec![
                OsString::from("-C"),
                OsString::from("/repo"),
                OsString::from("-c"),
                OsString::from("core.fsmonitor=false"),
                OsString::from("--no-optional-locks"),
                OsString::from("-c"),
                OsString::from("diff.autoRefreshIndex=false"),
                OsString::from("ls-remote"),
                OsString::from("--refs"),
                OsString::from("--exit-code"),
                OsString::from("--"),
                marker,
                OsString::from("refs/heads/feature"),
            ]
        );
    }

    #[test]
    fn an_uncertain_push_whose_remote_differs_stays_unknown() {
        let service = fake_service(vec![
            success(b""),
            success(b""),
            success(format!("{}\n", oid(4)).as_bytes()),
            success(format!("{}\n", oid(4)).as_bytes()),
            success(b"/origin\0"),
            success(b""),
            success(b"/origin\n"),
            Err(launched_failure(b"")),
            success(b"/origin\0"),
            success(b""),
            success(b"/origin\n"),
            success(format!("{}\trefs/heads/feature\n", oid(5)).as_bytes()),
        ]);
        let outcome = service
            .push(&publish_request(), &CancellationToken::new())
            .unwrap();
        assert!(matches!(outcome, PushOutcome::OutcomeUnknown { .. }));

        // An absent remote ref is also not proof that the push landed.
        let service = fake_service(vec![
            success(b""),
            success(b""),
            success(format!("{}\n", oid(4)).as_bytes()),
            success(format!("{}\n", oid(4)).as_bytes()),
            success(b"/origin\0"),
            success(b""),
            success(b"/origin\n"),
            Err(launched_failure(b"")),
            success(b"/origin\0"),
            success(b""),
            success(b"/origin\n"),
            exit(2, b""),
        ]);
        let outcome = service
            .push(&publish_request(), &CancellationToken::new())
            .unwrap();
        assert!(matches!(outcome, PushOutcome::OutcomeUnknown { .. }));

        // Neither is a failed reconciliation lookup.
        let service = fake_service(vec![
            success(b""),
            success(b""),
            success(format!("{}\n", oid(4)).as_bytes()),
            success(format!("{}\n", oid(4)).as_bytes()),
            success(b"/origin\0"),
            success(b""),
            success(b"/origin\n"),
            Err(launched_failure(b"")),
            success(b"/origin\0"),
            success(b""),
            success(b"/origin\n"),
            exit(128, b""),
        ]);
        let outcome = service
            .push(&publish_request(), &CancellationToken::new())
            .unwrap();
        assert!(matches!(outcome, PushOutcome::OutcomeUnknown { .. }));
    }

    #[test]
    fn failed_push_destination_capture_preserves_definitive_results_and_refuses_reconciliation() {
        for definite_success in [true, false] {
            let result = if definite_success {
                success(
                    b"To /origin\n*\trefs/heads/feature:refs/heads/feature\t[new branch]\nDone\n",
                )
            } else {
                Err(launched_failure(b""))
            };
            let mut responses = vec![
                success(b""),
                success(b""),
                success(format!("{}\n", oid(4)).as_bytes()),
                success(format!("{}\n", oid(4)).as_bytes()),
                Err(unstarted_failure()),
                result,
            ];
            if definite_success {
                responses.extend([
                    success(b""),
                    success(format!("{}\n", oid(4)).as_bytes()),
                    success(format!("{}\n", oid(4)).as_bytes()),
                ]);
            }
            let service = fake_service(responses);
            let outcome = service
                .push(&publish_request(), &CancellationToken::new())
                .unwrap();
            assert!(if definite_success {
                matches!(outcome, PushOutcome::Pushed { .. })
            } else {
                matches!(outcome, PushOutcome::OutcomeUnknown { .. })
            });
            let commands = service.executor.commands.lock().unwrap();
            assert_eq!(commands.len(), if definite_success { 9 } else { 6 });
            assert!(
                commands[5]
                    .arguments
                    .iter()
                    .any(|argument| argument == "push")
            );
            assert!(!commands.iter().any(|command| {
                command
                    .arguments
                    .iter()
                    .any(|argument| argument == "ls-remote")
            }));
        }
    }

    #[test]
    fn successful_push_requires_a_readable_unchanged_source_observation() {
        for (after, reads, peeled) in [
            (
                vec![
                    success(b""),
                    success(format!("{}\n", oid(5)).as_bytes()),
                    success(format!("{}\n", oid(5)).as_bytes()),
                ],
                3,
                Some(oid(5)),
            ),
            (vec![exit(1, b"")], 1, None),
            (vec![Err(unstarted_failure())], 1, None),
            (vec![success(b""), Err(unstarted_failure())], 2, None),
            (
                vec![
                    success(b""),
                    success(format!("{}\n", oid(4)).as_bytes()),
                    Err(unstarted_failure()),
                ],
                3,
                Some(oid(4)),
            ),
        ] {
            let mut responses = vec![
                success(b""),
                success(b""),
                success(format!("{}\n", oid(4)).as_bytes()),
                success(format!("{}\n", oid(4)).as_bytes()),
                success(b"/origin\0"),
                success(b""),
                success(b"/origin\n"),
                success(
                    b"To /origin\n*\trefs/heads/feature:refs/heads/feature\t[new branch]\nDone\n",
                ),
            ];
            responses.extend(after);
            let service = fake_service(responses);
            let outcome = service
                .push(&publish_request(), &CancellationToken::new())
                .unwrap();
            assert!(matches!(
                outcome,
                PushOutcome::OutcomeUnknown {
                    failure: MutationFailure::Reconciliation { .. }
                }
            ));
            let commands = service.executor.commands.lock().unwrap();
            assert_eq!(commands.len(), 8 + reads);
            assert!(
                commands[8].arguments.ends_with(
                    &[
                        "show-ref",
                        "--verify",
                        "--quiet",
                        "--",
                        "refs/heads/feature"
                    ]
                    .map(OsString::from)
                )
            );
            if reads >= 2 {
                assert!(
                    commands[9].arguments.ends_with(
                        &["show-ref", "--verify", "--hash", "--", "refs/heads/feature"]
                            .map(OsString::from)
                    )
                );
            }
            if let Some(oid) = peeled {
                assert!(
                    commands[10]
                        .arguments
                        .iter()
                        .any(|argument| argument == "rev-parse")
                );
                assert!(
                    commands[10]
                        .arguments
                        .contains(&OsString::from(format!("{oid}^{{commit}}")))
                );
            }
        }
    }

    #[test]
    fn remote_ref_parser_refuses_malformed_or_duplicate_exact_records() {
        let requested = RemoteSideRef::parse("refs/heads/main").unwrap();
        for bytes in [
            b"missing-tab\n".to_vec(),
            format!("{}\t\n", oid(1)).into_bytes(),
            b"not-an-object\trefs/heads/main\n".to_vec(),
            format!("{}\trefs/heads/main\textra\n", oid(1)).into_bytes(),
            format!("{}\trefs/heads/main\n{}\trefs/heads/main\n", oid(1), oid(2)).into_bytes(),
        ] {
            assert!(matches!(
                parse_remote_ref_oid(&bytes, &requested),
                Err(RepositoryError::InvalidOutput { .. })
            ));
        }
        assert_eq!(parse_remote_ref_oid(b"", &requested).unwrap(), None);
    }

    #[test]
    fn push_destination_resolution_refuses_ambiguous_framing_and_preserves_path_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let service = fake_service(vec![
            exit(1, b""),
            success(b"/first\0/second\0"),
            success(b""),
            success(b"/rewritten-first\n/rewritten-second\n"),
        ]);
        assert_eq!(
            service.push_destinations(Path::new("/repo"), "origin", &CancellationToken::new()),
            Some(vec![
                OsString::from("/rewritten-first"),
                OsString::from("/rewritten-second")
            ])
        );
        for responses in [
            vec![success(b"/first\n/second\0")],
            vec![
                success(b"/original\0"),
                success(b""),
                success(b"/first\n/second\n"),
            ],
            vec![success(b"\0")],
            vec![
                success(b"/original\0"),
                success(b"UrL./bad\nbase.PushInsteadOf\0"),
            ],
            vec![success(b"/original\0"), success(b"malformed-key-list")],
            vec![
                success(b"/original\0"),
                success(b""),
                success(b"/embedded\0nul\n"),
            ],
        ] {
            let service = fake_service(responses);
            assert!(
                service
                    .push_destinations(Path::new("/repo"), "origin", &CancellationToken::new())
                    .is_none()
            );
        }
        let service = fake_service(vec![
            success(b"/original\0"),
            success(b""),
            success(b"/non-utf8-\xff\n"),
        ]);
        let destinations = service
            .push_destinations(Path::new("/repo"), "origin", &CancellationToken::new())
            .unwrap();
        assert_eq!(destinations[0].as_os_str().as_bytes(), b"/non-utf8-\xff");
    }

    #[test]
    fn push_endpoint_alias_preserves_bytes_and_appends_bounded_config_entries() {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        let service = fake_service(vec![]);
        let endpoint = OsString::from_vec(b"/private=endpoint-\xff.git".to_vec());
        let reference = RemoteSideRef::parse("refs/heads/main").unwrap();
        let command = service
            .push_endpoint_command(
                Path::new("/repo"),
                &endpoint,
                &reference,
                Some(OsStr::new("2")),
            )
            .unwrap();
        assert_eq!(
            command.environment[OsStr::new("GIT_CONFIG_COUNT")],
            OsString::from("3")
        );
        assert_eq!(
            command.environment[OsStr::new("GIT_CONFIG_KEY_2")].as_bytes(),
            b"url./private=endpoint-\xff.git.insteadOf"
        );
        let marker = &command.environment[OsStr::new("GIT_CONFIG_VALUE_2")];
        assert!(command.arguments.contains(marker));
        assert!(!command.arguments.iter().any(|argument| {
            argument
                .as_bytes()
                .windows(b"private=endpoint".len())
                .any(|part| part == b"private=endpoint")
        }));
        assert!(
            !command
                .environment
                .contains_key(OsStr::new("GIT_CONFIG_KEY_0"))
        );
        assert!(
            !command
                .environment
                .contains_key(OsStr::new("GIT_CONFIG_KEY_1"))
        );
        assert!(
            !command
                .removed_environment
                .iter()
                .any(|name| name.as_bytes().starts_with(b"GIT_CONFIG_"))
        );
        for invalid in [
            OsString::from("-1"),
            OsString::from("not-a-count"),
            OsString::from("2147483647"),
            OsString::from("4294967296"),
            OsString::from_vec(vec![0xff]),
        ] {
            assert!(
                service
                    .push_endpoint_command(
                        Path::new("/repo"),
                        &endpoint,
                        &reference,
                        Some(&invalid)
                    )
                    .is_none()
            );
        }
        let default = service
            .push_endpoint_command(Path::new("/repo"), &endpoint, &reference, None)
            .unwrap();
        assert_eq!(
            default.environment[OsStr::new("GIT_CONFIG_COUNT")],
            OsString::from("1")
        );
    }

    #[test]
    fn push_reconciliation_never_logs_resolved_credentials_or_lookup_stderr() {
        if isolated_logging_test(
            "push_reconciliation_never_logs_resolved_credentials_or_lookup_stderr",
        ) {
            return;
        }
        const SECRET: &str = "synthetic-secret-for-reconciliation-test";
        let endpoint = format!("https://alice:{SECRET}@example.invalid/repository.git");
        let sensitive_failure = || {
            let mut failure = launched_failure(b"");
            failure.kind = ProcessFailureKind::TimedOut;
            failure.stderr = format!("lookup refused {endpoint}").into_bytes();
            failure.message = endpoint.clone();
            Err(failure)
        };
        let logs = captured_logs(|| {
            for responses in [
                vec![sensitive_failure()],
                vec![
                    success(format!("{endpoint}\0").as_bytes()),
                    sensitive_failure(),
                ],
                vec![
                    success(format!("{endpoint}\0").as_bytes()),
                    success(b""),
                    sensitive_failure(),
                ],
                vec![
                    success(format!("{endpoint}\0").as_bytes()),
                    success(b""),
                    success(format!("{endpoint}\n").as_bytes()),
                    sensitive_failure(),
                ],
                vec![
                    success(format!("{endpoint}\0").as_bytes()),
                    success(b""),
                    success(format!("{endpoint}\n").as_bytes()),
                    Ok(ProcessOutput {
                        exit_code: Some(128),
                        signal: None,
                        success: false,
                        stdout: Vec::new(),
                        stderr: endpoint.as_bytes().to_vec(),
                    }),
                ],
            ] {
                let service = fake_service(responses);
                assert!(!service.push_destinations_match(
                    Path::new("/repo"),
                    "origin",
                    &[OsString::from(&endpoint)],
                    &RemoteSideRef::parse("refs/heads/main").unwrap(),
                    &oid(4),
                    &CancellationToken::new()
                ));
            }
        });
        assert!(
            !logs.contains(SECRET),
            "resolved credentials must not appear in diagnostics"
        );
        assert!(
            logs.is_empty(),
            "lookup failures remain unknown without exposing their argv or stderr"
        );
    }

    #[test]
    fn a_push_of_a_missing_local_branch_is_not_pushed() {
        let service = fake_service(vec![success(b""), exit(1, b"")]);
        let outcome = service
            .push(&publish_request(), &CancellationToken::new())
            .unwrap();

        assert!(matches!(
            outcome,
            PushOutcome::NotPushed {
                failure: MutationFailure::Rejected { .. }
            }
        ));
    }

    #[test]
    fn branch_publication_remote_honors_explicit_targets_and_never_guesses_between_forks() {
        let branch = ValidatedBranchName::parse("master").unwrap();
        let remote_config = b"remote.origin.url\nhttps://github.com/local/repo.git\0remote.upstream.url\nhttps://github.com/upstream/repo.git\0";
        for (push, default, tracking, expected) in [
            (
                Some("origin"),
                Some("upstream"),
                Some("upstream"),
                Some("origin"),
            ),
            (None, Some("origin"), Some("upstream"), Some("origin")),
            (None, None, Some("upstream"), Some("upstream")),
            (None, None, None, Some("origin")),
            (Some("missing"), None, Some("origin"), None),
            (None, None, Some("."), None),
        ] {
            let mut config = remote_config.to_vec();
            for (key, value) in [
                ("branch.master.pushremote", push),
                ("remote.pushdefault", default),
                ("branch.master.remote", tracking),
            ] {
                if let Some(value) = value {
                    config.extend_from_slice(format!("{key}\n{value}\0").as_bytes());
                }
            }
            let service = fake_service(vec![success(&config)]);
            let remote = service
                .branch_remote(Path::new("/repo"), &branch, &CancellationToken::new())
                .unwrap();
            assert_eq!(remote.as_ref().map(|remote| remote.name.as_str()), expected);
        }
        let service = fake_service(vec![success(b"remote.one.url\nhttps://github.com/one/repo.git\0remote.two.url\nhttps://github.com/two/repo.git\0")]);
        assert!(
            service
                .branch_remote(Path::new("/repo"), &branch, &CancellationToken::new())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn the_upstream_push_target_comes_from_branch_configuration() {
        let service = fake_service(vec![success(b"origin\0"), success(b"refs/heads/main\0")]);
        let target = service
            .upstream_push_target(
                Path::new("/repo"),
                &ValidatedBranchName::parse("feature").unwrap(),
                &CancellationToken::new(),
            )
            .unwrap();

        assert_eq!(
            target,
            Some(PushTarget::Upstream {
                remote: "origin".into(),
                remote_ref: ValidatedRefName::parse("refs/heads/main").unwrap(),
            })
        );

        let service = fake_service(vec![exit(1, b""), exit(1, b"")]);
        assert_eq!(
            service
                .upstream_push_target(
                    Path::new("/repo"),
                    &ValidatedBranchName::parse("feature").unwrap(),
                    &CancellationToken::new(),
                )
                .unwrap(),
            None
        );
    }

    #[test]
    fn an_unmerged_path_reports_its_index_stages_rather_than_an_added_file() {
        let worktree = tempfile::tempdir().unwrap();
        fs::write(worktree.path().join("conflict.txt"), b"merged by hand\n").unwrap();
        let stages = format!(
            "100644 {} 1\tconflict.txt\0100644 {} 2\tconflict.txt\0100644 {} 3\tconflict.txt\0",
            oid(1),
            oid(2),
            oid(3)
        );
        let service = fake_service(vec![
            success(stages.as_bytes()),
            success(format!("{} blob 5\nbase\n\n", oid(1)).as_bytes()),
            success(format!("{} blob 5\nours\n\n", oid(2)).as_bytes()),
            success(format!("{} blob 7\ntheirs\n\n", oid(3)).as_bytes()),
        ]);
        let content = service
            .diff(
                &DiffRequest {
                    worktree: worktree.path().to_path_buf(),
                    basis: DiffBasis::IndexToWorktree,
                    path: path("conflict.txt"),
                    old_path: None,
                },
                &CancellationToken::new(),
            )
            .unwrap();

        match content {
            DiffContent::Unmerged {
                base,
                ours,
                theirs,
                worktree: working,
            } => {
                assert_eq!(base.text(), Some("base\n"));
                assert_eq!(ours.text(), Some("ours\n"));
                assert_eq!(theirs.text(), Some("theirs\n"));
                assert_eq!(working.text(), Some("merged by hand\n"));
            }
            other => panic!("expected an unmerged comparison, got {other:?}"),
        }
    }

    #[test]
    fn an_untracked_file_compares_against_an_absent_index_side() {
        let worktree = tempfile::tempdir().unwrap();
        fs::write(worktree.path().join("new.txt"), b"fresh\n").unwrap();
        let service = fake_service(vec![success(b"")]);
        let content = service
            .diff(
                &DiffRequest {
                    worktree: worktree.path().to_path_buf(),
                    basis: DiffBasis::IndexToWorktree,
                    path: path("new.txt"),
                    old_path: None,
                },
                &CancellationToken::new(),
            )
            .unwrap();

        assert_eq!(
            content,
            DiffContent::Comparison {
                old: DiffSide::Absent,
                new: DiffSide::Text {
                    text: "fresh\n".into(),
                    bytes: 6
                },
                old_label: "Index".into(),
                new_label: "Working tree".into(),
            }
        );
    }

    #[test]
    fn binary_and_submodule_sides_are_reported_as_metadata() {
        let worktree = tempfile::tempdir().unwrap();
        let service = fake_service(vec![success(
            format!("160000 commit {}\tvendor/dep\0", oid(7)).as_bytes(),
        )]);
        let content = service
            .diff(
                &DiffRequest {
                    worktree: worktree.path().to_path_buf(),
                    basis: DiffBasis::CommitToParent {
                        oid: oid(8),
                        parent: None,
                    },
                    path: path("vendor/dep"),
                    old_path: None,
                },
                &CancellationToken::new(),
            )
            .unwrap();

        match content {
            DiffContent::Comparison {
                old,
                new,
                old_label,
                ..
            } => {
                // A root commit has no parent side at all.
                assert_eq!(old, DiffSide::Absent);
                assert_eq!(old_label, "root commit");
                // The gitlink's object is never read as a blob.
                assert_eq!(new, DiffSide::Submodule { oid: Some(oid(7)) });
            }
            other => panic!("expected a comparison, got {other:?}"),
        }
        assert_eq!(service.executor.commands.lock().unwrap().len(), 1);

        assert_eq!(
            classify_bytes(b"text\n".to_vec()),
            DiffSide::Text {
                text: "text\n".into(),
                bytes: 5
            }
        );
        assert_eq!(
            classify_bytes(b"bin\0ary".to_vec()),
            DiffSide::Binary { bytes: 7 }
        );
        assert_eq!(
            classify_bytes(b"invalid \xff utf8".to_vec()),
            DiffSide::InvalidUtf8 { bytes: 14 }
        );
    }

    #[test]
    fn a_head_to_index_diff_uses_the_rename_source_for_the_old_side() {
        let worktree = tempfile::tempdir().unwrap();
        let service = fake_service(vec![
            success(format!("{}\n", oid(9)).as_bytes()),
            success(format!("100644 blob {}\told.txt\0", oid(1)).as_bytes()),
            success(format!("{} blob 4\nold\n\n", oid(1)).as_bytes()),
            success(format!("100644 {} 0\tnew.txt\0", oid(2)).as_bytes()),
            success(format!("{} blob 4\nnew\n\n", oid(2)).as_bytes()),
        ]);
        let content = service
            .diff(
                &DiffRequest {
                    worktree: worktree.path().to_path_buf(),
                    basis: DiffBasis::HeadToIndex,
                    path: path("new.txt"),
                    old_path: Some(path("old.txt")),
                },
                &CancellationToken::new(),
            )
            .unwrap();

        let commands = service.executor.commands.lock().unwrap();
        assert_eq!(
            commands[1].arguments,
            vec![
                OsString::from("--literal-pathspecs"),
                OsString::from("-C"),
                OsString::from(worktree.path()),
                OsString::from("-c"),
                OsString::from("core.fsmonitor=false"),
                OsString::from("--no-optional-locks"),
                OsString::from("-c"),
                OsString::from("diff.autoRefreshIndex=false"),
                OsString::from("ls-tree"),
                OsString::from("-z"),
                OsString::from(oid(9).as_str()),
                OsString::from("--"),
                OsString::from("old.txt"),
            ]
        );
        match content {
            DiffContent::Comparison {
                old_label,
                new_label,
                ..
            } => {
                assert_eq!(old_label, "HEAD");
                assert_eq!(new_label, "Index");
            }
            other => panic!("expected a comparison, got {other:?}"),
        }
    }

    #[test]
    fn an_oversize_object_reports_its_size_without_being_read() {
        let service = fake_service(vec![Err(ProcessFailure {
            kind: ProcessFailureKind::OutputLimit,
            program: "git".into(),
            exit_code: None,
            signal: None,
            stdout: format!("{} blob 99999999\npartial", oid(1)).into_bytes(),
            stderr: Vec::new(),
            message: "stdout exceeded its limit".into(),
            started: true,
        })]);
        let side = service
            .object_side(
                Path::new("/repo"),
                0o100_644,
                &oid(1),
                &CancellationToken::new(),
            )
            .unwrap();

        assert_eq!(side, DiffSide::Oversize { bytes: 99_999_999 });
    }

    #[test]
    fn batch_blobs_survive_newlines_and_nul_bytes_in_content() {
        let payload = format!("{} blob 6\na\0b\nc\n\n{} blob 0\n\n", oid(1), oid(2));
        let blobs = parse_batch_blobs(payload.as_bytes(), "git cat-file --batch").unwrap();
        assert_eq!(
            blobs,
            vec![
                BatchObject::Content(b"a\0b\nc\n".to_vec()),
                BatchObject::Content(Vec::new())
            ]
        );
        assert!(matches!(
            parse_batch_blobs(b"deadbeef blob 10\nshort", "git cat-file --batch"),
            Err(GitParseError::Truncated { .. })
        ));
        assert_eq!(batch_header_size(b"abc blob 42\nxx"), Some(42));
    }

    /// A blobless or partial clone whose promisor remote is unreachable
    /// answers `<oid> missing`, which is Git telling the truth rather than
    /// Git malfunctioning. It used to surface as a parse error over the whole
    /// read.
    #[test]
    fn a_missing_object_is_reported_as_unavailable_not_as_malformed_output() {
        let payload = format!("{} missing\n{} blob 2\nhi\n", oid(1), oid(2));
        let objects = parse_batch_blobs(payload.as_bytes(), "git cat-file --batch").unwrap();
        assert_eq!(
            objects,
            vec![BatchObject::Missing, BatchObject::Content(b"hi".to_vec())]
        );

        // A path whose blob Git cannot produce is unreadable, not empty: an
        // empty side would render as a whole-file deletion.
        let service = fake_service(vec![success(format!("{} missing\n", oid(1)).as_bytes())]);
        let side = service
            .object_side(
                Path::new("/repo"),
                0o100_644,
                &oid(1),
                &CancellationToken::new(),
            )
            .unwrap();
        assert!(matches!(side, DiffSide::Unreadable { .. }));
    }

    #[test]
    fn mutation_locks_serialize_one_common_directory_and_release_it() {
        let locks = MutationLocks::new();
        let first = locks.lock(Path::new("/repo/.git"));
        // A different repository never waits on this one.
        let other = locks.lock(Path::new("/other/.git"));
        assert_eq!(locks.tracked_keys(), 2);
        drop(other);

        let contender = locks.clone();
        let entered = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&entered);
        let waiter = thread::spawn(move || {
            let guard = contender.lock(Path::new("/repo/.git"));
            flag.store(true, Ordering::Release);
            drop(guard);
        });
        thread::sleep(Duration::from_millis(50));
        assert!(
            !entered.load(Ordering::Acquire),
            "a second mutation on one common directory must wait"
        );
        drop(first);
        waiter.join().unwrap();
        assert!(entered.load(Ordering::Acquire));
        // Released keys are not retained for the life of the session.
        assert_eq!(locks.tracked_keys(), 0);
    }

    #[test]
    fn compact_line_counts_only_display_measured_nonzero_sides() {
        assert_eq!(line_change_counts(Some(881), Some(0)), "+881");
        assert_eq!(line_change_counts(Some(0), Some(3)), "−3");
        assert_eq!(line_change_counts(Some(12), Some(4)), "+12 −4");
        assert_eq!(line_change_counts(Some(0), Some(0)), "");
        assert_eq!(line_change_counts(None, None), "");
        assert_eq!(line_change_counts(Some(7), None), "+7");
    }

    #[test]
    fn snapshot_collects_status_counts_files_remotes_and_refs() {
        let worktree = tempfile::tempdir().unwrap();
        let mut status = status_headers();
        status.extend_from_slice(
            b"1 M. N... 100644 100644 100644 1111111111111111111111111111111111111111 2222222222222222222222222222222222222222 src/main.rs\0",
        );
        let untracked: &[(&str, &[u8], Option<u64>)] = &[
            ("empty.txt", b"", Some(0)),
            ("lines.txt", b"first\nsecond\n", Some(2)),
            ("unterminated.txt", b"first\nsecond", Some(2)),
            ("binary.dat", b"first\0second\n", None),
            ("invalid.txt", b"\xff\n", None),
        ];
        for (name, content, _) in untracked {
            fs::write(worktree.path().join(name), content).unwrap();
            status.extend_from_slice(format!("? {name}\0").as_bytes());
        }
        let mut refs = Vec::new();
        refs.extend_from_slice(b"refs/heads/main\0");
        refs.extend_from_slice(oid(1).as_str().as_bytes());
        refs.extend_from_slice(b"\0\0\0*\n");
        let service = fake_service(vec![
            success(&status),
            success(b"H src/main.rs\0H Cargo.toml\0"),
            // No remotes configured.
            exit(1, b""),
            success(&refs),
            no_operation(),
            success(b"4\t1\tsrc/main.rs\0"),
            success(b""),
        ]);
        let snapshot = service
            .snapshot(worktree.path(), &CancellationToken::new())
            .unwrap();

        assert_eq!(snapshot.status.entries[0].added_lines, Some(4));
        assert_eq!(snapshot.status.entries[0].removed_lines, Some(1));
        for (name, _, added) in untracked {
            let entry = snapshot
                .status
                .entries
                .iter()
                .find(|entry| entry.path == path(name))
                .unwrap();
            assert_eq!(entry.added_lines, *added, "{name}");
            assert_eq!(entry.removed_lines, added.map(|_| 0), "{name}");
        }
        assert_eq!(
            snapshot.files.paths,
            vec![path("Cargo.toml"), path("src/main.rs")]
        );
        assert_eq!(snapshot.files.tracked_count, 2);
        assert!(snapshot.remotes.is_empty());
        assert_eq!(snapshot.local_refs.len(), 1);
        let commands = service.executor.commands.lock().unwrap();
        assert_eq!(commands[1].arguments.last(), Some(&OsString::from("-z")));
        assert!(commands[5].arguments.contains(&OsString::from("--cached")));
        assert!(!commands[6].arguments.contains(&OsString::from("--cached")));
    }

    #[test]
    fn untracked_counts_refuse_unsafe_nonregular_and_oversize_paths() {
        use std::os::unix::fs::symlink;

        let worktree = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), b"secret\n").unwrap();
        symlink(outside.path(), worktree.path().join("link")).unwrap();
        symlink(
            outside.path().join("secret.txt"),
            worktree.path().join("direct"),
        )
        .unwrap();
        fs::create_dir(worktree.path().join("nested-repository")).unwrap();
        fs::File::create(worktree.path().join("large"))
            .unwrap()
            .set_len(MAX_DIFF_SIDE_BYTES + 1)
            .unwrap();
        let mut status = parse_status(
            b"# branch.oid (initial)\0# branch.head main\0? link/secret.txt\0? direct\0? nested-repository/\0? large\0? vanished\0",
        )
        .unwrap();
        measure_untracked(
            worktree.path(),
            &mut status.entries,
            &CancellationToken::new(),
        );
        for entry in status.entries {
            assert_eq!(entry.added_lines, None, "{}", entry.path);
            assert_eq!(entry.removed_lines, None, "{}", entry.path);
        }
    }

    #[test]
    fn untracked_counts_obey_read_budget_and_cancellation() {
        let worktree = tempfile::tempdir().unwrap();
        fs::write(worktree.path().join("text"), b"one\ntwo").unwrap();
        let root = fs_safety::Root::open(worktree.path()).unwrap();
        let cancellation = CancellationToken::new();
        let mut bytes = Vec::new();
        let mut remaining = 4;
        assert_eq!(
            untracked_line_count(
                &root,
                &path("text"),
                &cancellation,
                &mut remaining,
                &mut bytes
            ),
            None
        );
        remaining = 16;
        assert_eq!(
            untracked_line_count(
                &root,
                &path("text"),
                &cancellation,
                &mut remaining,
                &mut bytes
            ),
            Some(2)
        );
        assert_eq!(remaining, 9);
        cancellation.cancel();
        assert_eq!(
            untracked_line_count(
                &root,
                &path("text"),
                &cancellation,
                &mut remaining,
                &mut bytes
            ),
            None
        );
        assert_eq!(remaining, 9);
    }

    /// `git ls-files -o` lists *others*, i.e. untracked files. The combined
    /// listing is what the file tree wants — it shows untracked files — but
    /// counting all of it as tracked claimed one extra tracked file for every
    /// untracked one, which is how "6 files tracked" appeared beside a
    /// `git ls-files` that returned five.
    #[test]
    fn a_snapshot_counts_only_the_files_git_tracks() {
        let mut status = status_headers();
        status.extend_from_slice(b"? new.txt\0");
        let service = fake_service(vec![
            success(&status),
            success(b"? new.txt\0H Cargo.toml\0H src/main.rs\0"),
            // No remotes configured.
            exit(1, b""),
            success(b""),
            no_operation(),
            success(b""),
            success(b""),
        ]);
        let snapshot = service
            .snapshot(Path::new("/repo"), &CancellationToken::new())
            .unwrap();

        // The tree still shows the untracked file.
        assert_eq!(
            snapshot.files.paths,
            vec![path("Cargo.toml"), path("new.txt"), path("src/main.rs")]
        );
        assert_eq!(snapshot.files.tracked_count, 2);
        assert_eq!(snapshot.status.dirty.untracked, 1);
    }

    /// The reads past the listing are what an unchanged worktree is spared:
    /// both numstat walks, and with them every untracked file's contents.
    #[test]
    fn an_unchanged_snapshot_runs_only_the_listing_reads() {
        let mut status = status_headers();
        status.extend_from_slice(b"? new.txt\0");
        let listing = || {
            vec![
                success(&status),
                success(b"? new.txt\0H Cargo.toml\0"),
                exit(1, b""),
                success(b""),
                // No operation in progress.
                no_operation(),
            ]
        };
        // An empty worktree: the listed file is absent, so nothing is racy.
        let worktree = tempfile::tempdir().unwrap();
        let mut outputs = listing();
        outputs.extend([success(b""), success(b"")]);
        let read = fake_service(outputs)
            .snapshot_if_changed(
                worktree.path(),
                SnapshotOptions::default(),
                None,
                &CancellationToken::new(),
            )
            .unwrap();
        let SnapshotRead::Changed {
            digest: Some(digest),
            ..
        } = read
        else {
            panic!("an absent path is not racy: {read:?}");
        };

        let executor = Arc::new(FakeExecutor::with_outputs(listing()));
        let read = RepositoryService::new("git", Arc::clone(&executor))
            .snapshot_if_changed(
                worktree.path(),
                SnapshotOptions::default(),
                Some(&digest),
                &CancellationToken::new(),
            )
            .unwrap();
        assert_eq!(read, SnapshotRead::Unchanged);
        let commands = executor.commands.lock().unwrap();
        assert_eq!(commands.len(), 5);
        assert!(
            commands
                .iter()
                .all(|command| !command.arguments.contains(&OsString::from("--numstat"))),
            "{commands:?}"
        );
    }

    #[test]
    fn working_files_are_classified_by_tag_and_counted_once_per_path() {
        // An unmerged path arrives once per index stage, and `S` is an index
        // entry marked skip-worktree, which is tracked like any other.
        let files =
            parse_working_files(b"M c.txt\0M c.txt\0M c.txt\0? u.txt\0S skipped.txt\0").unwrap();

        assert_eq!(
            files.paths,
            vec![path("c.txt"), path("skipped.txt"), path("u.txt")]
        );
        assert_eq!(files.tracked_count, 2);
    }

    #[test]
    fn a_working_file_record_without_a_status_tag_is_rejected() {
        // Without `-t` the record is the bare path, and reading its first byte
        // as a tag would silently truncate every filename by two characters.
        assert!(parse_working_files(b"untagged.txt\0").is_err());
        assert!(parse_working_files(b"H\0").is_err());
        assert!(parse_working_files(b"H \0").is_err());

        // Only the tag and its separator are stripped; the path stays exact.
        let files = parse_working_files(b"H sp ace.txt\0").unwrap();
        assert_eq!(files.paths, vec![path("sp ace.txt")]);
        assert_eq!(files.tracked_count, 1);
    }

    #[test]
    fn index_paths_collapse_conflict_stages_and_flag_gitlinks() {
        let blob = "0123456789012345678901234567890123456789";
        let index = [
            format!("100644 {blob} 1\tconflict.rs"),
            format!("100644 {blob} 2\tconflict.rs"),
            format!("100644 {blob} 3\tconflict.rs"),
            format!("100644 {blob} 0\tsrc/main.rs"),
            format!("160000 {blob} 0\tvendor/library"),
        ]
        .map(|entry| entry + "\0")
        .concat();
        let index = parse_index_paths(index.as_bytes()).unwrap();
        assert_eq!(
            index.paths,
            ["conflict.rs", "src/main.rs", "vendor/library"]
                .map(|path| RepoPath::from_bytes(path.as_bytes()).unwrap())
        );
        assert!(index.gitlinks);
        assert!(!parse_index_paths(b"").unwrap().gitlinks);
    }

    /// `git status` rewrites `.git/index` whenever it finds the stat cache
    /// stale, and `git diff` against the working tree rewrites it whatever the
    /// optional-lock setting says. The card's freshness poll sees either write
    /// as a change and asks for another state read, which runs both commands
    /// again: an idle window spinning Git processes by the hundred. Both
    /// suppressions therefore belong on every read — and on no mutation, which
    /// is entitled to the index lock and to the refresh.
    #[test]
    fn every_read_declines_the_index_lock_and_the_index_refresh() {
        let service = fake_service(Vec::new());
        let worktree = PathBuf::from("/repo");
        let reads = [
            service.status_command(&worktree),
            service.numstat_command(&worktree, false),
            service.numstat_command(&worktree, true),
            service.working_files_command(&worktree),
            service.remotes_command(&worktree),
            service.refs_command(&worktree),
            service.worktree_list_command(&worktree),
            service.worktree_root_command(&worktree),
            service.history_command(&worktree, &oid(2), 0, None),
        ];
        let mutations = [
            service
                .stage_command(&worktree, &[path("new.txt")])
                .unwrap(),
            service
                .commit_command(&CommitRequest {
                    worktree: worktree.clone(),
                    message: "subject".into(),
                })
                .unwrap(),
            service.push_command(&publish_request()).unwrap(),
        ];

        for command in &reads {
            let lock = command
                .arguments
                .iter()
                .position(|argument| argument == OsStr::new("--no-optional-locks"))
                .unwrap_or_else(|| panic!("{:?} takes the index lock", command.arguments));
            let refresh = command
                .arguments
                .iter()
                .position(|argument| argument == OsStr::new("diff.autoRefreshIndex=false"))
                .unwrap_or_else(|| panic!("{:?} refreshes the index", command.arguments));
            // Git accepts a global option only ahead of the subcommand, so both
            // have to sit in the global option block rather than anywhere in
            // the argv.
            assert_eq!(command.arguments[refresh - 1], OsString::from("-c"));
            assert!(lock < refresh);
            assert!(
                refresh <= 7,
                "the index-refresh suppression left the global option block: {:?}",
                command.arguments
            );
        }
        for command in &mutations {
            assert!(
                !command
                    .arguments
                    .contains(&OsString::from("--no-optional-locks")),
                "{:?} must be allowed the index lock",
                command.arguments
            );
            assert!(
                !command
                    .arguments
                    .contains(&OsString::from("diff.autoRefreshIndex=false")),
                "{:?} must be allowed to refresh the index",
                command.arguments
            );
        }
    }

    /// Subscriber interest is cached across threads. Give logging assertions
    /// their own process so other tests cannot change the active dispatcher set.
    fn isolated_logging_test(name: &str) -> bool {
        const CHILD: &str = "CAGENTS_REPOSITORY_LOGGING_TEST";
        if std::env::var(CHILD).as_deref() == Ok(name) {
            return false;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("repository::tests::{name}"),
                "--nocapture",
            ])
            .env(CHILD, name)
            .output()
            .expect("start isolated logging test");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "isolated logging test {name} failed: {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        );
        true
    }

    /// Collects one subscriber's output so a test can read what was logged.
    #[derive(Clone)]
    struct LogSink(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for LogSink {
        fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Runs `body` with every log line captured, on this thread only.
    fn captured_logs(body: impl FnOnce()) -> String {
        let sink = Arc::new(Mutex::new(Vec::new()));
        let writer = sink.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || LogSink(writer.clone()))
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .finish();
        crate::test_tracing::with_thread_subscriber(subscriber, body);
        String::from_utf8(sink.lock().unwrap().clone()).expect("UTF-8 log output")
    }

    /// A whole run under `RUST_LOG=cagents=trace` produced no `cagents::` line
    /// at all, so the `git: process exited with status 128` banner named
    /// neither the command that failed nor Git's own reason for failing.
    /// Attributing it needed a shim on `PATH`. Every failure now carries its
    /// argv, its status and Git's message.
    #[test]
    fn a_failing_git_command_is_logged_with_its_argv_status_and_reason() {
        if isolated_logging_test("a_failing_git_command_is_logged_with_its_argv_status_and_reason")
        {
            return;
        }
        let refusal = Ok(ProcessOutput {
            exit_code: Some(128),
            signal: None,
            success: false,
            stdout: Vec::new(),
            stderr: b"fatal: this operation must be run in a work tree\n".to_vec(),
        });
        let logs = captured_logs(|| {
            let service = fake_service(vec![refusal]);
            service
                .discover(Path::new("/repo/.git"), &CancellationToken::new())
                .expect_err("a refused query is a failure");
        });

        assert!(logs.contains("git command failed"), "{logs}");
        assert!(logs.contains("--is-bare-repository"), "{logs}");
        assert!(logs.contains("128"), "{logs}");
        assert!(logs.contains("must be run in a work tree"), "{logs}");
    }

    /// Superseding an in-flight read is how this application refreshes, so a
    /// cancellation is routine rather than a fault. Logging one would bury the
    /// failures worth reading under the noise of ordinary typing.
    #[test]
    fn a_cancelled_git_command_is_not_logged_as_a_failure() {
        if isolated_logging_test("a_cancelled_git_command_is_not_logged_as_a_failure") {
            return;
        }
        let cancelled = ProcessFailure {
            kind: ProcessFailureKind::Cancelled,
            program: "git".into(),
            exit_code: None,
            signal: None,
            stdout: Vec::new(),
            stderr: b"cancelled".into(),
            message: "cancelled".into(),
            started: true,
        };
        let logs = captured_logs(|| {
            let service = fake_service(vec![Err(cancelled)]);
            service
                .discover(Path::new("/repo"), &CancellationToken::new())
                .expect_err("a cancelled query is an error");
        });

        assert!(logs.is_empty(), "{logs}");
    }
}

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
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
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
        let destination = &journal.request.destination;
        if fs::canonicalize(destination).ok().as_ref() != Some(destination) {
            return None;
        }
        let git_dir = self.git_dir(destination, &token).ok()?;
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
                        destination,
                        ["status", "--porcelain=v2", "-z", "--untracked-files=all"],
                    ),
                    &token,
                )
                .is_ok_and(|output| output.stdout.is_empty());
        clean.then_some(git_dir)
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
            let parsed = serde_json::from_value::<WorktreeJournal>(operation.payload.clone());
            let mut journal = match parsed {
                Ok(journal)
                    if journal.version == 1
                        && operation.action == "create"
                        && match operation.status {
                            PendingOperationStatus::Applied => {
                                journal.state == WorktreeOperationState::Created
                                    && matches!(
                                        &journal.outcome,
                                        Some(WorktreeCreationOutcome::Created { .. })
                                    )
                            }
                            PendingOperationStatus::RolledBack => {
                                journal.state == WorktreeOperationState::NotCreated
                                    && matches!(
                                        &journal.outcome,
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
                        }
                        && journal.request.operation_id == operation.id
                        && journal.generation == operation.base_generation
                        && operation.entity_id
                            == journal_identity(&journal.common_dir, &journal.request)
                        && journal.lease_path
                            == journal
                                .common_dir
                                .join(format!("cagents-operation-{}.lease", operation.id))
                        && destination_within_managed_root(
                            &journal.request.destination,
                            &journal.request.managed_root,
                        )
                        && journal.common_dir.is_absolute()
                        && journal.request.managed_root.is_absolute()
                        && journal.request.destination.is_absolute()
                        && [
                            &journal.common_dir,
                            &journal.request.managed_root,
                            &journal.request.destination,
                        ]
                        .iter()
                        .all(|path| {
                            !path
                                .components()
                                .any(|part| matches!(part, std::path::Component::ParentDir))
                        })
                        // Fetch can start before the checkout target is resolved.
                        // A missing target cannot establish Created ownership.
                        && journal.base_oid.as_ref().is_none_or(|oid| is_hex_oid(oid))
                        && journal
                            .existing_branch_oid
                            .as_ref()
                            .is_none_or(|oid| is_hex_oid(oid))
                        && (!journal.checkout_completed
                            || (journal.effects_started && journal.base_oid.is_some()))
                        && ValidatedBranchName::parse(journal.request.branch.as_str()).is_ok()
                        && journal.request.base.validate().is_ok()
                        && journal.valid_pr_checkout_evidence() =>
                {
                    journal
                }
                _ => {
                    reports.push(WorktreeOperationReport {
                        operation_id: operation.id, generation: operation.base_generation, request: None,
                        state: WorktreeOperationState::MalformedPayload, outcome: None,
                        detail: "Unsupported, malformed or identity-mismatched worktree journal; no mutation performed".into(),
                        created_at_unix_ms: operation.created_at_unix_ms,
                    });
                    continue;
                }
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
