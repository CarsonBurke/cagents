//! Read-only recovery data. A cache never contains review mutation authority.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::{
    github::{PullRequest, PullRequestKey, ReviewDiffSide, pull_request_number},
    repository::{DiffEntry, Oid, PullRequestRange, RepoPath},
};

pub const MAX_CACHED_REVIEWS: usize = 32;
pub const MAX_CACHED_FILES: usize = 10_000;
pub const MAX_CACHE_BYTES: u64 = 32 * 1024 * 1024;

/// An ordering observation captured before a cache task enters the blocking pool.
/// Updated clients on the same kernel boot and Linux time namespace share this
/// clock domain. Cross-container clocks and older SQLite writers are outside
/// this ordering contract. JsonStore separately fences older version-one JSON
/// writers after committing a version-two document. The boot identity and clock
/// observation are inseparable.
/// Equal clock ticks keep the already committed snapshot; clock resolution
/// bounds ordering precision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteOrder {
    pub(crate) epoch: String,
    pub(crate) tick: u64,
}

impl WriteOrder {
    pub fn capture() -> Result<Self, String> {
        static EPOCH: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        let epoch = if let Some(epoch) = EPOCH.get() {
            epoch
        } else {
            let boot = crate::model::current_boot_id()
                .map_err(|error| format!("Cannot identify the review-cache clock: {error}"))?;
            let boot = uuid::Uuid::parse_str(boot.as_str())
                .map_err(|error| format!("Invalid review-cache boot identity: {error}"))?;
            EPOCH.get_or_init(|| format!("boottime-v1:{boot}"))
        };
        let since_boot = crate::process::clock::since_boot()
            .map_err(|error| format!("Cannot read the review-cache clock: {error}"))?;
        Ok(Self {
            epoch: epoch.clone(),
            tick: Self::checked_tick(since_boot)?,
        })
    }

    fn checked_tick(since_boot: std::time::Duration) -> Result<u64, String> {
        u64::try_from(since_boot.as_nanos())
            .ok()
            .filter(|tick| *tick <= i64::MAX as u64)
            .ok_or_else(|| "Review-cache clock is outside its supported range".into())
    }

    #[doc(hidden)]
    pub fn superseded_by(&self, epoch: &str, tick: u64) -> bool {
        epoch == self.epoch && tick >= self.tick
    }

    /// Serialize the clock observation together, retaining its comparison domain.
    pub fn clock_observation(&self) -> (&str, u64) {
        (&self.epoch, self.tick)
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn fixture(tick: u64) -> Self {
        Self::fixture_with_epoch("boottime-v1:fixture", tick)
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn fixture_with_epoch(epoch: impl Into<String>, tick: u64) -> Self {
        Self {
            epoch: epoch.into(),
            tick,
        }
    }
}

/// A review comment's place in the diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Anchor {
    pub path: String,
    pub side: ReviewDiffSide,
    pub start_line: u64,
    pub line: u64,
}

/// Where a draft comment will be posted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Destination {
    Line(Anchor),
    File(String),
    Reply(String),
    Edit(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct File {
    pub entry: DiffEntry,
    pub viewed: bool,
    /// An optimistic mark whose acknowledgement was not saved before exit.
    pub unverified: bool,
}

/// Files that were at one version of the pull request when they were marked
/// viewed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewedAt {
    pub head: Oid,
    pub merge_base: Oid,
    pub paths: Vec<RepoPath>,
}

/// Local text is recovery data, never permission to mutate the remote review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Draft {
    pub context: crate::github::ReviewContext,
    pub range: Option<PullRequestRange>,
    pub destination: Destination,
    pub body: String,
    /// The text an edited comment had on GitHub when `body` was begun from it.
    /// Absent for other drafts, and for one a version without this saved.
    #[serde(default)]
    pub original: Option<String>,
}
/// Which of the [`Drafts`] a write to GitHub carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Sent {
    Composer,
    Summary,
    Comment,
}

/// By whom, and when, a write was sent to GitHub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sending {
    /// The account on GitHub.
    pub by: String,
    /// In milliseconds since the Unix epoch, by this computer's clock.
    pub at_ms: u64,
    /// It may have been any time before that: an older version sent it, which
    /// didn't keep when.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub undated: bool,
}

/// A write that turned out not to be on GitHub, whose draft is still here.
/// GitHub is asked for it once more before the draft is sent again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Missed {
    pub sent: Sent,
    pub sending: Sending,
    /// Whether the person said so, where GitHub didn't tell.
    #[serde(default)]
    pub told: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Drafts {
    pub composer: Option<Draft>,
    pub summary: String,
    pub event: crate::github::ReviewEvent,
    /// Why it isn't known whether a write reached GitHub. Saved before each
    /// write that carries a draft, until GitHub answers it.
    #[serde(default)]
    pub unknown: Option<String>,
    /// The draft the write in `unknown` carried, if it did and is known.
    #[serde(default)]
    pub sent: Option<Sent>,
    /// Of the write in `unknown`. Absent for one a version without this sent.
    #[serde(default)]
    pub sending: Option<Sending>,
    /// One of each draft at most, kept while that says what was sent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missed: Vec<Missed>,
    /// What is written in the comment box beneath the description.
    #[serde(default)]
    pub comment: String,
    /// The account `summary` was written as, unless it was saved before that
    /// was kept.
    #[serde(default)]
    pub summary_by: Option<String>,
    /// The same of `comment`.
    #[serde(default)]
    pub comment_by: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub key: PullRequestKey,
    pub viewer: String,
    pub pull_request: PullRequest,
    pub range: PullRequestRange,
    pub files: Vec<File>,
    #[serde(default)]
    pub unknown_paths: BTreeSet<RepoPath>,
    /// What `viewer` saw of each file marked viewed, for a later comparison.
    #[serde(default)]
    pub viewed_at: Vec<ViewedAt>,
    /// Files that changed since `viewer` marked them viewed.
    #[serde(default)]
    pub updated: BTreeSet<RepoPath>,
    pub selected: Option<RepoPath>,
    #[serde(default)]
    pub drafts: Option<Drafts>,
    /// Explicit local edits replace drafts; ordinary cache refreshes preserve them.
    #[serde(default)]
    pub drafts_changed: bool,
    #[serde(default)]
    pub drafts_owner: Option<String>,
    #[serde(default)]
    pub drafts_version: Option<String>,
    /// Version of the drafts this window's text comes from: the one it last
    /// loaded or saved, if that held any.
    #[serde(skip)]
    pub drafts_basis: Option<String>,
    pub saved_ms: u64,
}

impl Snapshot {
    #[doc(hidden)]
    pub fn merge_drafts(&mut self, previous: &Self) -> Result<(), String> {
        if self.drafts_changed
            && self.drafts_owner != previous.drafts_owner
            && (previous.drafts.is_some() || self.drafts_basis.is_some())
            && self.drafts_basis != previous.drafts_version
        {
            if self.drafts.is_some() {
                if previous.drafts.is_none() {
                    return Err("This draft was sent or cleared in another window, so it can't be sent from here too. Your text is still here; copy it, clear it, then write it again if it's still needed.".into());
                }
                return Err("Draft changed in another window. Your text is still here; copy it, then cancel and reopen this review to load the saved draft.".into());
            }
            // Cancelling local input must not erase another window's saved draft.
            self.drafts_changed = false;
        }
        if !self.drafts_changed {
            self.drafts = previous.drafts.clone();
            self.drafts_owner = previous.drafts_owner.clone();
            self.drafts_version = previous.drafts_version.clone();
        }
        self.drafts_basis = None;
        Ok(())
    }

    pub fn validate(&self) -> Result<(), String> {
        self.key.validate().map_err(|error| error.to_string())?;
        if self.drafts.as_ref().is_some_and(|drafts| {
            drafts.summary.len() > 65536
                || drafts.comment.len() > 65536
                || drafts
                    .unknown
                    .as_ref()
                    .is_some_and(|receipt| receipt.len() > 65536)
                || drafts.composer.as_ref().is_some_and(|draft| {
                    draft.body.len() > 65536
                        || (draft.original.as_ref()).is_some_and(|original| original.len() > 65536)
                })
        }) {
            return Err("Cached review draft exceeds its text limit".into());
        }
        if self.viewer.is_empty()
            || self.viewer.len() > 256
            || self.pull_request.number != self.key.number
            || self.range.number != self.key.number
            || self.pull_request.head_ref_oid != self.range.head.as_str()
            || pull_request_number(&self.pull_request.url, &self.key.repository)
                .map_err(|error| error.to_string())?
                != self.key.number
            || self.files.len() > MAX_CACHED_FILES
            || self
                .viewed_at
                .iter()
                .map(|at| at.paths.len())
                .sum::<usize>()
                > MAX_CACHED_FILES
        {
            return Err("Invalid cached pull request identity or range".into());
        }
        let paths: BTreeSet<_> = self.files.iter().map(|file| &file.entry.path).collect();
        if self
            .unknown_paths
            .iter()
            .chain(&self.updated)
            .any(|path| !paths.contains(path))
            || paths.len() != self.files.len()
            || self
                .selected
                .as_ref()
                .is_some_and(|path| !paths.contains(path))
        {
            return Err("Invalid cached pull request file selection".into());
        }
        Ok(())
    }
}

/// Shell-specific persistence runs on the blocking pool. The write order is
/// captured on the UI thread; stores reject older writes for the same PR even
/// when their tasks finish later, including writes from other UI processes on
/// the same boot. Legacy epochs and earlier boots remain readable.
pub trait Store: Send + Sync {
    fn load(&self, key: &PullRequestKey) -> Result<Option<Snapshot>, String>;
    /// Whether what the snapshot changes in the drafts was kept. Clearing
    /// them leaves those another window has saved since.
    fn save(&self, snapshot: &Snapshot, order: &WriteOrder) -> Result<bool, String>;
}

/// A valid one-file snapshot of pull request 1 in `github.com/o/r`.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn fixture() -> Snapshot {
    use crate::repository::{ChangeKind, ValidatedBranchName, ValidatedRefName};
    let entry = DiffEntry {
        path: RepoPath::parse("src/main.rs").unwrap(),
        old_path: None,
        kind: ChangeKind::Modified,
        added_lines: Some(1),
        removed_lines: None,
    };
    let repository = crate::github::GitHubRepoKey::new("github.com", None, "o", "r").unwrap();
    Snapshot {
        key: PullRequestKey::new(repository, 1).unwrap(),
        viewer: "me".into(),
        pull_request: crate::github::fixture_pull_request(1),
        range: PullRequestRange {
            number: 1,
            base_branch: ValidatedBranchName::parse("main").unwrap(),
            head_mirror: ValidatedRefName::parse("refs/cagents/pull/1/head").unwrap(),
            base_mirror: ValidatedRefName::parse("refs/cagents/pull/1/base").unwrap(),
            head: Oid::parse("a".repeat(40)).unwrap(),
            base_tip: Oid::parse("b".repeat(40)).unwrap(),
            merge_base: Oid::parse("c".repeat(40)).unwrap(),
        },
        unknown_paths: BTreeSet::new(),
        viewed_at: Vec::new(),
        updated: BTreeSet::new(),
        drafts: None,
        drafts_changed: false,
        drafts_owner: None,
        drafts_version: None,
        drafts_basis: None,
        selected: Some(entry.path.clone()),
        files: vec![File {
            entry,
            viewed: true,
            unverified: true,
        }],
        saved_ms: 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_lock_releases_despite_a_copied_descriptor() {
        let directory = tempfile::tempdir().unwrap();
        let store = JsonStore::new(directory.path().join("review.json"));
        let lock = store.lock().unwrap();
        let copied = lock.try_clone().unwrap();
        drop(lock);
        let probe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(store.path.with_extension("json.lock"))
            .unwrap();
        assert!(crate::instance::owned_file_lock(probe, libc::LOCK_EX | libc::LOCK_NB).is_ok());
        drop(copied);
    }

    #[test]
    fn write_order_checked_tick_bounds() {
        let at =
            |seconds, nanos| WriteOrder::checked_tick(std::time::Duration::new(seconds, nanos));
        assert_eq!(at(1, 3).unwrap(), 1_000_000_003);
        assert_eq!(at(9_223_372_036, 854_775_807).unwrap(), i64::MAX as u64);
        assert!(at(9_223_372_036, 854_775_808).is_err());
        assert!(WriteOrder::checked_tick(std::time::Duration::MAX).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn review_cache_order_recovers_from_a_temporary_boot_id_read_failure() {
        const CHILD: &str = "CAGENTS_TEST_REVIEW_CACHE_BOOT_ID_RETRY";
        if std::env::var_os(CHILD).is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "review_cache::tests::review_cache_order_recovers_from_a_temporary_boot_id_read_failure",
                ])
                .env(CHILD, "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }

        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: each pointer refers to a live rlimit. Only this isolated
        // test process changes its soft limit, then restores it before asserting.
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) },
            0
        );
        let limited = libc::rlimit {
            rlim_cur: 0,
            rlim_max: limit.rlim_max,
        };
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limited) }, 0);
        let first = WriteOrder::capture();
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);

        assert!(
            first
                .unwrap_err()
                .contains("Cannot identify the review-cache clock")
        );
        let recovered =
            WriteOrder::capture().expect("cache writes can recover after the limit is restored");
        assert_eq!(recovered.epoch, WriteOrder::capture().unwrap().epoch);
    }

    #[test]
    fn json_reopen_retains_selection_and_rejects_stale_same_key_writes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("review.json");
        let store = JsonStore::new(path.clone());
        let mut current = fixture();
        store.save(&current, &WriteOrder::fixture(2)).unwrap();
        let saved = current.clone();
        current.files[0].viewed = false;
        store.save(&current, &WriteOrder::fixture(1)).unwrap();
        assert_eq!(
            JsonStore::new(path.clone()).load(&saved.key).unwrap(),
            Some(saved.clone())
        );
        current.key.number = 2;
        current.pull_request = crate::github::fixture_pull_request(2);
        current.range.number = 2;
        store.save(&current, &WriteOrder::fixture(1)).unwrap();
        assert_eq!(store.load(&current.key).unwrap(), Some(current));
        assert_eq!(store.load(&saved.key).unwrap(), Some(saved));
        std::fs::write(&path, br#"{"version":999,"reviews":[]}"#).unwrap();
        assert!(store.save(&fixture(), &WriteOrder::fixture(3)).is_err());
        assert!(std::fs::read_to_string(path).unwrap().contains("999"));
    }

    #[test]
    fn json_cache_reads_legacy_records_and_commits_the_new_writer_gate() {
        let directory = tempfile::tempdir().unwrap();
        crate::secure_file::prepare_private_directory(directory.path()).unwrap();
        let path = directory.path().join("review.json");
        let legacy = fixture();
        let document = Document {
            version: 1,
            reviews: vec![Record {
                snapshot: legacy.clone(),
                epoch: uuid::Uuid::new_v4().to_string(),
                order: 99,
            }],
        };
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        file.write_all(&serde_json::to_vec(&document).unwrap())
            .unwrap();
        drop(file);
        let store = JsonStore::new(path.clone());
        assert_eq!(store.load(&legacy.key).unwrap(), Some(legacy.clone()));
        let mut current = legacy;
        current.files[0].viewed = false;
        store.save(&current, &WriteOrder::fixture(1)).unwrap();
        let written: Document = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(
            written.version, 2,
            "the old reader's version != 1 gate refuses subsequent writes"
        );
        assert_eq!(written.reviews.len(), 1);
        assert_eq!(written.reviews[0].snapshot, current);
        assert_eq!(store.load(&current.key).unwrap(), Some(current));
    }

    #[test]
    fn invalid_identity_and_selection_are_not_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let store = JsonStore::new(dir.path().join("review.json"));
        let mut snapshot = fixture();
        snapshot.pull_request.head_ref_oid = "d".repeat(40);
        assert!(store.save(&snapshot, &WriteOrder::fixture(1)).is_err());
        let mut snapshot = fixture();
        snapshot.selected = Some(RepoPath::parse("missing.rs").unwrap());
        assert!(store.save(&snapshot, &WriteOrder::fixture(2)).is_err());
    }

    #[test]
    fn a_comment_is_limited_as_the_other_drafts_are() {
        let mut snapshot = fixture();
        let mut commented = |length: usize| {
            snapshot.drafts = Some(Drafts {
                composer: None,
                summary: String::new(),
                event: crate::github::ReviewEvent::Comment,
                unknown: None,
                sent: None,
                sending: None,
                missed: Vec::new(),
                comment: "a".repeat(length),
                summary_by: None,
                comment_by: None,
            });
            snapshot.validate()
        };
        assert!(commented(65536).is_ok());
        assert!(commented(65537).is_err());
    }

    #[test]
    fn an_edits_original_text_is_bounded() {
        let mut snapshot = fixture();
        let mut edited = |length: usize| {
            snapshot.drafts = Some(Drafts {
                composer: Some(Draft {
                    context: crate::github::ReviewContext {
                        pull_request_id: "PR_1".into(),
                        head_oid: "a".repeat(40),
                        base_oid: "b".repeat(40),
                        viewer: "me".into(),
                        viewer_is_author: false,
                        pending: None,
                    },
                    range: None,
                    destination: Destination::Edit("comment".into()),
                    body: "Rename this".into(),
                    original: Some("a".repeat(length)),
                }),
                summary: String::new(),
                event: crate::github::ReviewEvent::Comment,
                unknown: None,
                sent: None,
                sending: None,
                missed: Vec::new(),
                comment: String::new(),
                summary_by: None,
                comment_by: None,
            });
            snapshot.validate()
        };
        assert!(edited(65536).is_ok());
        assert!(edited(65537).is_err());
    }
}

/// Ceditor's bounded, atomic review.json lane. A private advisory lock
/// serializes read/modify/write across editor processes as well as tabs.
/// Version-one documents remain readable. Accepted writes publish version two:
/// older version-one readers refuse that format before modifying the cache, so
/// they cannot replace an already committed boot-ordered document.
pub struct JsonStore {
    path: std::path::PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Document {
    version: u32,
    reviews: Vec<Record>,
}

#[derive(Serialize, Deserialize)]
struct Record {
    snapshot: Snapshot,
    epoch: String,
    order: u64,
}

impl JsonStore {
    fn lock(&self) -> Result<crate::instance::OwnedLock, String> {
        use std::{fs::OpenOptions, os::unix::fs::OpenOptionsExt};
        let parent = self
            .path
            .parent()
            .ok_or("Review cache has no parent directory")?;
        crate::secure_file::prepare_private_directory(parent).map_err(|e| e.to_string())?;
        let lock_path = self.path.with_extension("json.lock");
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(&lock_path)
            .map_err(|e| e.to_string())?;
        crate::secure_file::validate_and_privatize_open_file(&lock_path, &lock)
            .map_err(|e| e.to_string())?;
        // The lock unlocks as this save ends, even if a concurrent fork
        // copied the descriptor before exec; closing the file alone would not.
        let lock =
            crate::instance::owned_file_lock(lock, libc::LOCK_EX).map_err(|e| e.to_string())?;
        Ok(lock)
    }

    pub fn new(path: std::path::PathBuf) -> Self {
        Self { path }
    }

    fn read(&self) -> Result<Document, String> {
        use std::io::Read;
        let file = match crate::secure_file::open_existing_private_file(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Document {
                    version: 2,
                    reviews: Vec::new(),
                });
            }
            Err(error) => return Err(error.to_string()),
        };
        let mut bytes = Vec::new();
        file.take(MAX_CACHE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes.len() as u64 > MAX_CACHE_BYTES {
            return Err("Review cache exceeds the size limit".into());
        }
        let document: Document = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        if !matches!(document.version, 1 | 2) || document.reviews.len() > MAX_CACHED_REVIEWS {
            return Err("Unsupported review cache format or size".into());
        }
        for record in &document.reviews {
            record.snapshot.validate()?;
        }
        Ok(document)
    }
}

impl Store for JsonStore {
    fn load(&self, key: &PullRequestKey) -> Result<Option<Snapshot>, String> {
        key.validate().map_err(|e| e.to_string())?;
        Ok(self
            .read()?
            .reviews
            .into_iter()
            .find(|record| {
                record.snapshot.key.number == key.number
                    && record
                        .snapshot
                        .key
                        .repository
                        .same_repository(&key.repository)
            })
            .map(|record| record.snapshot))
    }

    fn save(&self, snapshot: &Snapshot, order: &WriteOrder) -> Result<bool, String> {
        use std::{
            fs::{File, OpenOptions},
            io::Write,
            os::unix::fs::OpenOptionsExt,
        };
        snapshot.validate()?;
        let parent = self
            .path
            .parent()
            .ok_or("Review cache has no parent directory")?;
        let _lock = self.lock()?;
        let mut document = self.read()?;
        let same_key = |record: &Record| {
            record.snapshot.key.number == snapshot.key.number
                && record
                    .snapshot
                    .key
                    .repository
                    .same_repository(&snapshot.key.repository)
        };
        let previous = document.reviews.iter().find(|record| same_key(record));
        if previous.is_some_and(|record| order.superseded_by(&record.epoch, record.order)) {
            return if snapshot.drafts_changed {
                Err("A newer local review save finished first. Your draft is not saved yet; retry saving it.".into())
            } else {
                Ok(true)
            };
        }
        let mut effective = snapshot.clone();
        if let Some(previous) = previous {
            effective.merge_drafts(&previous.snapshot)?;
        }
        effective.drafts_basis = None;
        let kept = effective.drafts_changed == snapshot.drafts_changed;
        document.version = 2;
        document.reviews.retain(|record| !same_key(record));
        document.reviews.insert(
            0,
            Record {
                snapshot: effective,
                epoch: order.epoch.clone(),
                order: order.tick,
            },
        );
        while document.reviews.len() > MAX_CACHED_REVIEWS {
            let index = document.reviews.iter().rposition(|record| record.snapshot.drafts.is_none())
                .ok_or("Local review storage is full of saved drafts. Finish or cancel a saved draft before saving another.")?;
            document.reviews.remove(index);
        }
        let bytes = loop {
            let bytes = serde_json::to_vec(&document).map_err(|e| e.to_string())?;
            if bytes.len() as u64 <= MAX_CACHE_BYTES {
                break bytes;
            }
            if document.reviews.len() <= 1 {
                return Err("Review cache exceeds the size limit; saved drafts were kept and this write was not saved".into());
            }
            let index = document.reviews.iter().rposition(|record| record.snapshot.drafts.is_none())
                .ok_or("Local review storage is full. Saved drafts were kept; this draft has not been saved.")?;
            document.reviews.remove(index);
        };
        let temporary = parent.join(format!(".review-{}.tmp", uuid::Uuid::new_v4()));
        let result = (|| -> std::io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&temporary)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            std::fs::rename(&temporary, &self.path)?;
            File::open(parent)?.sync_all()
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        result.map(|()| kept).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod draft_durability_tests {
    use super::*;
    use crate::review_cache as cache;
    #[test]
    fn json_recovery_text_has_order_conflict_and_eviction_protection() {
        let directory = tempfile::tempdir().unwrap();
        let store = JsonStore::new(directory.path().join("review.json"));
        assert_draft_protection(&store);
    }

    /// Once another window has sent its draft, what was written apart from it
    /// can be saved, and a copy of it can't.
    #[test]
    fn a_draft_sent_elsewhere_refuses_only_its_copies() {
        let directory = tempfile::tempdir().unwrap();
        let store = JsonStore::new(directory.path().join("review.json"));
        let window = |owner: &str, version: &str, basis: Option<&str>, text: Option<&str>| {
            let mut snapshot = cache::fixture();
            snapshot.drafts = text.map(|text| cache::Drafts {
                composer: None,
                summary: String::new(),
                event: crate::github::ReviewEvent::Comment,
                unknown: None,
                sent: None,
                sending: None,
                missed: Vec::new(),
                comment: text.into(),
                summary_by: None,
                comment_by: None,
            });
            snapshot.drafts_changed = true;
            snapshot.drafts_owner = Some(owner.into());
            snapshot.drafts_version = Some(version.into());
            snapshot.drafts_basis = basis.map(str::to_owned);
            snapshot
        };
        let save = |snapshot, tick| store.save(&snapshot, &cache::WriteOrder::fixture(tick));
        save(window("a", "v1", None, Some("Reads well.")), 1).unwrap();
        assert!(save(window("a", "v2", Some("v1"), None), 2).unwrap());

        let copy = || window("b", "v3", Some("v1"), Some("Reads well."));
        let refusal = save(copy(), 3).unwrap_err();
        assert!(refusal.contains("sent or cleared"), "{refusal}");
        // Clearing the copy doesn't make it this window's to send.
        assert!(!save(window("b", "v4", Some("v1"), None), 4).unwrap());
        assert!(save(copy(), 5).is_err());

        save(window("b", "v5", None, Some("One more thing.")), 6).unwrap();
        let saved = store.load(&cache::fixture().key).unwrap().unwrap();
        assert_eq!(saved.drafts.unwrap().comment, "One more thing.");
    }

    #[test]
    fn unrelated_snapshot_preserves_draft_but_explicit_local_cancel_clears_it() {
        let directory = tempfile::tempdir().unwrap();
        let store = JsonStore::new(directory.path().join("review.json"));
        let mut draft = cache::fixture();
        draft.drafts = Some(cache::Drafts {
            composer: None,
            summary: "Keep my draft".into(),
            event: crate::github::ReviewEvent::Comment,
            unknown: Some("unresolved receipt".into()),
            sent: None,
            sending: None,
            missed: Vec::new(),
            comment: String::new(),
            summary_by: None,
            comment_by: None,
        });
        draft.drafts_changed = true;
        store.save(&draft, &cache::WriteOrder::fixture(1)).unwrap();
        let mut background = cache::fixture();
        background.files[0].viewed = false;
        store
            .save(&background, &cache::WriteOrder::fixture(2))
            .unwrap();
        let restored = store.load(&background.key).unwrap().unwrap();
        assert_eq!(restored.drafts, draft.drafts);
        assert!(!restored.files[0].viewed);
        background.drafts_changed = true;
        store
            .save(&background, &cache::WriteOrder::fixture(3))
            .unwrap();
        assert!(
            store
                .load(&background.key)
                .unwrap()
                .unwrap()
                .drafts
                .is_none()
        );
    }
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn assert_draft_protection(store: &dyn Store) {
    fn local(snapshot: &mut Snapshot, owner: &str, version: &str, basis: Option<&str>, body: &str) {
        snapshot.drafts = Some(Drafts {
            composer: None,
            summary: body.into(),
            event: crate::github::ReviewEvent::Comment,
            unknown: Some("unresolved receipt".into()),
            sent: None,
            sending: None,
            missed: Vec::new(),
            comment: String::new(),
            summary_by: None,
            comment_by: None,
        });
        snapshot.drafts_changed = true;
        snapshot.drafts_owner = Some(owner.into());
        snapshot.drafts_version = Some(version.into());
        snapshot.drafts_basis = basis.map(str::to_owned);
    }
    let mut original = fixture();
    store.save(&original, &WriteOrder::fixture(11)).unwrap();
    local(&mut original, "window-a", "v1", None, "Unacknowledged text");
    assert!(
        store.save(&original, &WriteOrder::fixture(10)).is_err(),
        "superseded draft must never receive a false successful receipt"
    );
    assert!(store.load(&original.key).unwrap().unwrap().drafts.is_none());
    store.save(&original, &WriteOrder::fixture(12)).unwrap();
    let mut other = original.clone();
    local(&mut other, "window-b", "v2", Some("v1"), "New saved text");
    store.save(&other, &WriteOrder::fixture(13)).unwrap();
    local(
        &mut original,
        "window-a",
        "v3",
        Some("v1"),
        "Concurrent unsaved text",
    );
    assert!(
        store.save(&original, &WriteOrder::fixture(14)).is_err(),
        "another window's changed draft requires a visible conflict"
    );
    assert_eq!(
        store.load(&original.key).unwrap().unwrap().drafts,
        other.drafts
    );
    original.drafts = None;
    store.save(&original, &WriteOrder::fixture(15)).unwrap();
    assert_eq!(
        store.load(&original.key).unwrap().unwrap().drafts,
        other.drafts,
        "cancelling local input preserves the other window's draft"
    );
    // Put an acknowledged draft/unknown receipt beyond ordinary LRU rank32.
    for number in 2..=34 {
        let mut snapshot = fixture();
        snapshot.key.number = number;
        snapshot.range.number = number;
        snapshot.pull_request = crate::github::fixture_pull_request(number);
        store
            .save(&snapshot, &WriteOrder::fixture(100 + number))
            .unwrap();
    }
    assert_eq!(
        store.load(&original.key).unwrap().unwrap().drafts,
        other.drafts
    );
    // Fill every available record with recovery text. Further draft writes
    // fail atomically rather than evicting somebody's acknowledged input.
    for number in 2..=32 {
        let mut snapshot = fixture();
        snapshot.key.number = number;
        snapshot.range.number = number;
        snapshot.pull_request = crate::github::fixture_pull_request(number);
        local(
            &mut snapshot,
            "window-unit",
            &format!("v-{number}"),
            None,
            "Keep saved text",
        );
        store
            .save(&snapshot, &WriteOrder::fixture(200 + number))
            .unwrap();
    }
    let mut extra = fixture();
    extra.key.number = 99;
    extra.range.number = 99;
    extra.pull_request = crate::github::fixture_pull_request(99);
    local(&mut extra, "window-extra", "extra-v", None, "Not saved yet");
    assert!(store.save(&extra, &WriteOrder::fixture(400)).is_err());
    assert!(store.load(&extra.key).unwrap().is_none());
    for number in 1..=32 {
        let key = PullRequestKey::new(extra.key.repository.clone(), number).unwrap();
        assert!(store.load(&key).unwrap().unwrap().drafts.is_some());
    }
}
