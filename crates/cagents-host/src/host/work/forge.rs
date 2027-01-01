//! The user's pull requests in each GitHub repository, read by bounded `gh`
//! calls on a thread of their own, so a slow or failing GitHub never delays a
//! local scan. One GraphQL document serves every card of a repository, read
//! only when a free conditional probe says it may have changed; a checked-out
//! branch whose pull request someone else opened costs one cached lookup.
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use super::{removal::several_repositories, scan::ForgeHints};
use crate::{
    github::{
        GitHubError, GitHubRepoKey, GitHubService, ProbeOutcome, ProbeState as Probe, PullRequest,
        RemoteValue, issues_probe_path, polling,
    },
    repository::{CancellationToken, RemoteRecord, RepositoryService},
    work::{
        Read,
        next_step::{FRESH_FOR_MS, turns_on_checks},
    },
};

/// The user's most recently updated pull requests, in any state.
const AUTHORED: u16 = 100;
/// Their open pull requests, read again with review and check state, which
/// GitHub computes per pull request and so is asked for only where it shows.
const OPEN: u16 = 50;
/// How long one request for the checks of someone else's open pull requests
/// may take.
const OTHERS_CHECKS_TIMEOUT: Duration = Duration::from_secs(15);
/// How long one whose checks went unread waits to be asked about again.
const OTHERS_UNREAD_FOR: Duration = Duration::from_secs(5 * 60);
/// How old the checks of someone else's open pull request may get while
/// someone reads the project and the next step turns on them. They are read
/// again a poll or two before the board would call them unread.
const OTHERS_CHECKS_STAND_FOR_MS: u64 = FRESH_FOR_MS - 60 * 1000;
/// How old they are when they take room another read leaves. Of two read out
/// of step, one is always this old when the other is due, so they fall into
/// step and share their requests from then on.
const OTHERS_CHECKS_JOIN_AFTER_MS: u64 = OTHERS_CHECKS_STAND_FOR_MS / 2;
/// How long GitHub is given to work out whether someone else's pull request
/// merges before it is asked again: usually it knows within seconds.
const OTHERS_MERGE_KNOWN_AFTER: Duration = Duration::from_secs(10);
/// How long someone else's open pull request stands. A merged one stands
/// while its branch stays at the commit it was found for.
const OTHERS_FOUND_FOR: Duration = Duration::from_secs(15 * 60);
/// How long someone else's closed pull request stands, since it can be
/// reopened without a push.
const OTHERS_CLOSED_FOR: Duration = Duration::from_secs(6 * 60 * 60);
const OTHERS_MISSING_FOR: Duration = Duration::from_secs(30 * 60);
const REPOSITORY_FOR: Duration = Duration::from_secs(60 * 60);
/// Checks GitHub doesn't date are read again at least this often while
/// someone reads the project, such as a rerun of a finished check.
const RELIST_WATCHED: Duration = Duration::from_secs(5 * 60);
/// How many readings in a row wait for GitHub to say whether a pull request
/// merges cleanly.
const MERGES_SETTLE_IN: u8 = 3;
/// Also how often one with nothing open is read while someone reads the
/// project: every change to a finished pull request is one GitHub dates.
const RELIST_UNWATCHED: Duration = Duration::from_secs(30 * 60);
/// How long a listing is only compared with GitHub's counts of its checks
/// before each is listed again: two run again can trade places between reads,
/// and one run again to the same end leaves a link to the run before.
const RELIST_CHECKS: Duration = Duration::from_secs(15 * 60);
/// How old the last reading may be to compare with. After a longer gap more
/// than one thing can have happened to a check, which the counts may hide.
const COMPARE_WITHIN: Duration = Duration::from_secs(2 * RELIST_WATCHED.as_secs());
/// A probe GitHub refused, such as for a repository with issues disabled, is
/// asked again after this.
const PROBE_UNAVAILABLE_FOR: Duration = Duration::from_secs(10 * 60);
/// How long GitHub's search, which the listing reads, may take to show a
/// change its REST API, which the probe reads, already does.
const SEARCH_LAG: Duration = Duration::from_secs(60);
/// How many of the viewer's latest changes the probe names. Unchanged, a
/// larger answer is as free; changed, it costs the same one request.
const PROBE_PAGE: usize = 20;
/// Projects which name the same GitHub repository are normally polled in one
/// forge pass. Keep their conditional revalidation together too: otherwise
/// each checkout spends a REST request to learn the same ETag has not moved.
/// It equals the watched interval, and a poll stamps the probe before it
/// schedules the next one, so a lone project still probes every interval.
const PROBE_FOR: Duration = WATCHED_INTERVAL;

/// Conditional REST revalidation metadata persisted alongside a forge
/// snapshot so a restarted daemon can confirm the snapshot via a free
/// `304 Not Modified` probe instead of issuing a cold GraphQL listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ListingValidator {
    pub viewer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Snapshot {
    pub repository: GitHubRepoKey,
    /// The repositories the project's remotes name. A pull request belongs
    /// to a local branch only when it comes from one of them.
    pub remotes: Vec<GitHubRepoKey>,
    /// The user's pull requests, newest first; open ones carry review and
    /// check state.
    pub pull_requests: Vec<PullRequest>,
    /// Pull requests for checked-out branches that someone else opened.
    pub others: BTreeMap<String, PullRequest>,
    /// When and as whom `pull_requests` was read.
    #[serde(default)]
    pub read: Option<Read>,
    /// When and as whom each of `others` was.
    #[serde(default)]
    pub others_read: BTreeMap<String, Read>,
    /// Viewer login and REST ETag validator for `pull_requests`, persisted so
    /// restarts revalidate via conditional probe while the listing is fresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validator: Option<Box<ListingValidator>>,
}

impl Snapshot {
    /// Whether two snapshots represent the same board-visible facts, ignoring
    /// persisted REST probe validator metadata.
    pub(super) fn same_content(&self, other: &Self) -> bool {
        self.repository == other.repository
            && self.remotes == other.remotes
            && self.pull_requests == other.pull_requests
            && self.others == other.others
            && self.read == other.read
            && self.others_read == other.others_read
    }

    /// Whether both are of the same remotes and list the same pull requests,
    /// of the same branches and in the same states. What a daemon can't take
    /// back goes by these: a pin it drops, a merge it tells of, and a queued
    /// pull request it finds gone.
    pub(super) fn same_pull_requests(&self, other: &Self) -> bool {
        self.repository == other.repository
            && self.remotes == other.remotes
            && self.states() == other.states()
    }

    /// Each pull request's number, branch and state, and whether it's a draft.
    fn states(&self) -> BTreeSet<(u64, &str, &str, bool)> {
        self.pull_requests
            .iter()
            .chain(self.others.values())
            .map(|listed| {
                (
                    listed.number,
                    listed.head_ref_name.as_str(),
                    listed.state.0.as_str(),
                    listed.is_draft,
                )
            })
            .collect()
    }

    /// One of these pull requests, as a board or list shows it.
    pub fn to_work(
        &self,
        pull_request: &PullRequest,
        contains_local_head: bool,
    ) -> crate::work::PullRequest {
        crate::work::PullRequest {
            read: self.read_of(pull_request),
            ..pull_request.to_work(contains_local_head)
        }
    }

    /// When and as whom one of these pull requests was read, and when its
    /// checks were: another process's answer can have older ones.
    pub fn read_of(&self, pull_request: &PullRequest) -> Option<Read> {
        let read = if self.is_other(pull_request) {
            self.others_read.get(&pull_request.head_ref_name).copied()
        } else {
            self.read
        };
        read.map(|read| pull_request.read_with_checks(read))
    }

    /// Whether one of these pull requests was looked up by its branch rather
    /// than listed, so a later listing that skips the lookup doesn't confirm it.
    pub fn is_other(&self, pull_request: &PullRequest) -> bool {
        self.others
            .get(&pull_request.head_ref_name)
            .is_some_and(|other| std::ptr::eq(other, pull_request))
    }

    /// The pull request a local branch is for: the one at its exact commit,
    /// else an open one, else the most recently updated.
    pub fn for_branch(&self, branch: &str, local_oid: Option<&str>) -> Option<&PullRequest> {
        let candidates = || self.of_branch(branch);
        candidates()
            .find(|pull_request| local_oid.is_some_and(|oid| pull_request.head_ref_oid == oid))
            .or_else(|| candidates().find(|pull_request| pull_request.state.0 == "OPEN"))
            .or_else(|| candidates().next())
    }

    /// Builds an O(1)-lookup index of pull requests belonging to this
    /// project's remotes, grouped by `head_ref_name`.
    pub(super) fn branch_index(&self) -> BranchIndex<'_> {
        let mut by_branch: HashMap<&str, Vec<&PullRequest>> =
            HashMap::with_capacity(self.pull_requests.len() + self.others.len());
        let belongs = |pull_request: &PullRequest| {
            self.remotes
                .iter()
                .any(|remote| pull_request.belongs_to_head(remote))
        };
        for pull_request in &self.pull_requests {
            if belongs(pull_request) {
                by_branch
                    .entry(pull_request.head_ref_name.as_str())
                    .or_default()
                    .push(pull_request);
            }
        }
        for (branch, pull_request) in &self.others {
            if pull_request.head_ref_name == *branch && belongs(pull_request) {
                by_branch
                    .entry(branch.as_str())
                    .or_default()
                    .push(pull_request);
            }
        }
        BranchIndex { by_branch }
    }

    /// The pull requests opened from `branch` of one of the project's remotes.
    pub fn of_branch<'a>(&'a self, branch: &str) -> impl Iterator<Item = &'a PullRequest> {
        self.pull_requests
            .iter()
            .chain(self.others.get(branch))
            .filter(move |pull_request| {
                pull_request.head_ref_name == branch
                    && self
                        .remotes
                        .iter()
                        .any(|remote| pull_request.belongs_to_head(remote))
            })
    }

    /// Someone else's pull request for a checked-out branch, as read.
    fn insert_other(&mut self, branch: &str, pull_request: PullRequest, read: Option<Read>) {
        self.others.insert(branch.to_owned(), pull_request);
        if let Some(read) = read {
            self.others_read.insert(branch.to_owned(), read);
        }
    }

    /// Forgets a pull request GitHub no longer has for a branch.
    fn remove_other(&mut self, branch: &str) {
        self.others.remove(branch);
        self.others_read.remove(branch);
    }

    pub fn hints(&self) -> ForgeHints {
        let mut hints = ForgeHints::default();
        // Only a pull request from a repository the remotes name can be a
        // local branch's, as `for_branch` says.
        for (pull_request, repository) in self
            .pull_requests
            .iter()
            .chain(self.others.values())
            .filter_map(|pull_request| {
                let repository = self
                    .remotes
                    .iter()
                    .find(|remote| pull_request.belongs_to_head(remote))?;
                Some((pull_request, repository))
            })
        {
            hints.branches.insert(pull_request.head_ref_name.clone());
            if pull_request.head_ref_oid.is_empty() {
                continue;
            }
            match pull_request.state.0.as_str() {
                "MERGED" => {
                    hints
                        .merged
                        .entry(pull_request.head_ref_name.clone())
                        .or_default()
                        .insert(pull_request.head_ref_oid.clone());
                }
                "OPEN" => {
                    hints
                        .open
                        .entry(pull_request.head_ref_name.clone())
                        .or_default()
                        .insert(pull_request.head_ref_oid.clone(), repository.clone());
                }
                _ => {}
            }
        }
        hints
    }
}

/// Pre-filtered per-branch index of pull requests belonging to a project's
/// remotes, built once in O(P) so assembling a board with thousands of
/// worktrees and branches avoids repeated linear scans of `pull_requests`.
pub(super) struct BranchIndex<'a> {
    by_branch: HashMap<&'a str, Vec<&'a PullRequest>>,
}

impl<'a> BranchIndex<'a> {
    pub(super) fn of_branch(&self, branch: &str) -> &[&'a PullRequest] {
        self.by_branch.get(branch).map_or(&[], Vec::as_slice)
    }

    pub(super) fn for_branch(
        &self,
        branch: &str,
        local_oid: Option<&str>,
    ) -> Option<&'a PullRequest> {
        let candidates = self.of_branch(branch);
        let mut first_open = None;
        for &pull_request in candidates {
            if local_oid.is_some_and(|oid| pull_request.head_ref_oid == oid) {
                return Some(pull_request);
            }
            if first_open.is_none() && pull_request.state.0 == "OPEN" {
                first_open = Some(pull_request);
            }
        }
        first_open.or_else(|| candidates.first().copied())
    }
}

/// How current a poll must make the listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Freshness {
    /// Nobody reads the project: merges and pins only.
    Unwatched,
    /// Someone reads the project.
    Watched,
    /// Someone asked for a refresh: read the listing whatever the probe says.
    Fresh,
}

/// What a poll needs to know about the project.
#[derive(Debug, Clone)]
pub(super) struct Target {
    pub repository: PathBuf,
    /// A checkout `gh` can resolve the repository from.
    pub root: Option<PathBuf>,
    /// Checked-out branches: worktree, branch and head commit.
    pub checked_out: Vec<(PathBuf, String, String)>,
}

/// When a branch's pull request was looked up, at which head, and what was
/// found, with the read that found it.
type OtherLookup = (Instant, String, Option<(PullRequest, Option<Read>)>);

/// When each pull request last read as still being worked out, and how often
/// it was asked about again.
type Unsettled = BTreeMap<u64, (Instant, u8)>;

/// Facts a poll reuses from earlier ones.
#[derive(Debug)]
pub(super) struct Memory {
    /// The repository `gh` resolved, from which remotes, and when.
    repository: Option<(GitHubRepoKey, Vec<RemoteRecord>, Instant)>,
    /// Branch to when someone else's pull request was last looked up, at
    /// which head, and what was found.
    others: BTreeMap<String, OtherLookup>,
    /// Branches GitHub left unanswered, at which head, when, and among how
    /// many. Each waits its turn again in a batch half that size, so one it
    /// never answers ends up asked about alone and holds up no other.
    unanswered: BTreeMap<String, (Instant, String, usize)>,
    /// Branches whose merged pull request was asked about again for the
    /// repository it merged into, at which head. An older GitHub never says.
    asked_where_merged: BTreeMap<String, String>,
    /// Which of those pull requests' checks went unread, and when.
    unread: BTreeMap<u64, Instant>,
    /// Reading some that weren't due with the last batch failed it, so the
    /// next has only those that are.
    only_due: bool,
    /// Those GitHub was still working out the merging of. Asking is what sets
    /// it to work, so each is asked about up to `MERGES_SETTLE_IN` times
    /// more, `OTHERS_MERGE_KNOWN_AFTER` apart.
    unsettled: Unsettled,
    /// The repository `others` was restored for, until one is resolved.
    restored_for: Option<GitHubRepoKey>,
    /// Checked-out branches no lookup has answered at their commit wait for
    /// a later poll, and this one answered some.
    catching_up: bool,
    listings: Listings,
    listing: Option<ListingLease>,
}

impl Memory {
    pub(super) fn with_listings(listings: Listings) -> Self {
        Self {
            repository: None,
            others: BTreeMap::new(),
            unanswered: BTreeMap::new(),
            asked_where_merged: BTreeMap::new(),
            unread: BTreeMap::new(),
            only_due: false,
            unsettled: BTreeMap::new(),
            restored_for: None,
            catching_up: false,
            listings,
            listing: None,
        }
    }

    /// The repository resolved from exactly these remotes, while it is fresh:
    /// changing `origin`, or `gh repo set-default`, asks `gh` again.
    fn repository_for(&self, remotes: &[RemoteRecord]) -> Option<&GitHubRepoKey> {
        self.repository
            .as_ref()
            .filter(|(_, from, at)| from == remotes && at.elapsed() < REPOSITORY_FOR)
            .map(|(repository, _, _)| repository)
    }

    /// Branch lookups made in another repository don't carry over.
    fn remember_repository(&mut self, repository: GitHubRepoKey, remotes: Vec<RemoteRecord>) {
        let restored = self.restored_for.take();
        if self
            .repository
            .as_ref()
            .map(|(previous, _, _)| previous)
            .or(restored.as_ref())
            .is_some_and(|previous| *previous != repository)
        {
            self.others.clear();
            self.unanswered.clear();
            self.asked_where_merged.clear();
            self.unread.clear();
            self.unsettled.clear();
            self.listing = None;
        }
        self.repository = Some((repository, remotes, Instant::now()));
    }

    /// Whether the next poll should come soon, to go on looking up branches
    /// whose pull requests nobody has asked about yet.
    pub(super) fn catching_up(&self) -> bool {
        self.catching_up
    }

    /// Keeps the merged pull requests an earlier daemon knew of. Each stands
    /// while its branch stays at the commit that merged, so a restart doesn't
    /// ask about every finished branch again, a batch per poll, and call it
    /// unmerged until its turn comes.
    pub(super) fn restore_merged(&mut self, snapshot: &Snapshot) {
        self.restored_for = Some(snapshot.repository.clone());
        // One still in the listing may have left it by the next poll. Of
        // several for one branch, the newest stands.
        let mut listed = snapshot
            .pull_requests
            .iter()
            .map(|found| (&found.head_ref_name, found, snapshot.read))
            .collect::<Vec<_>>();
        listed.sort_by_key(|(_, found, _)| found.number);
        let looked_up = snapshot.others.iter().map(|(branch, found)| {
            let read = snapshot.others_read.get(branch).copied();
            (branch, found, read)
        });
        for (branch, found, read) in listed.into_iter().chain(looked_up) {
            if found.state.0 == "MERGED" && !found.head_ref_oid.is_empty() {
                self.others.insert(
                    branch.clone(),
                    (
                        Instant::now(),
                        found.head_ref_oid.clone(),
                        Some((found.clone(), read)),
                    ),
                );
            }
        }
    }

    /// Seeds the shared in-memory listing cache from a persisted snapshot on
    /// startup so the first poll after a daemon restart can revalidate via
    /// conditional REST probe instead of issuing a cold GraphQL listing.
    pub(super) fn seed_from_snapshot(&mut self, snapshot: &Snapshot) {
        let (Some(read), Some(validator)) = (snapshot.read, snapshot.validator.as_deref()) else {
            return;
        };
        if validator.viewer.is_empty() {
            return;
        }
        let Ok(credential) = crate::github_status::credential_fingerprint() else {
            return;
        };
        if Read::new(&credential, read.at_unix_ms).reader != read.reader {
            return;
        }
        let Ok(at_ms) = i64::try_from(read.at_unix_ms) else {
            return;
        };
        let Ok(read_at) = jiff::Timestamp::from_millisecond(at_ms) else {
            return;
        };
        let now = jiff::Timestamp::now();
        let Ok(age) = Duration::try_from(now.duration_since(read_at)) else {
            return;
        };
        if age >= RELIST_UNWATCHED {
            return;
        }
        let Some(at) = Instant::now().checked_sub(age) else {
            return;
        };
        let key = ListingKey {
            repository: snapshot.repository.clone(),
            credential,
        };
        if self.listing.as_ref().is_none_or(|lease| lease.key != key) {
            self.listing = Some(self.listings.lease(key.clone()));
        }
        if self.listings.get(&key).is_some() {
            return;
        }
        self.listings.put(
            &key,
            CachedListing::Ready(Box::new(Listing {
                at,
                read_at,
                checks_listed_at: None,
                compare_failed_at: None,
                pull_requests: snapshot.pull_requests.clone(),
                failed_check_pages: HashSet::new(),
                unsettled_merges: unsettled_merges(&snapshot.pull_requests),
                viewer: validator.viewer.clone(),
                probe: Probe::from_etag(validator.etag.clone()),
                probed_at: None,
                failed: None,
            })),
        );
    }
}

#[cfg(test)]
impl Default for Memory {
    fn default() -> Self {
        Self::with_listings(Listings::default())
    }
}

/// Pull-request listings are facts about a GitHub repository and the active
/// GitHub account, not a local checkout. The work service gives every tracked
/// project this cache, so clones and worktree descriptors sharing a remote
/// make one GraphQL listing and one conditional REST probe per period.
#[derive(Debug, Clone, Default)]
pub(super) struct Listings(Arc<Mutex<HashMap<ListingKey, ListingEntry>>>);

#[derive(Debug, Default)]
struct ListingEntry {
    users: usize,
    cached: Option<CachedListing>,
}

/// Keeps a listing and its validator available while a project uses this key.
#[derive(Debug)]
struct ListingLease {
    listings: Listings,
    key: ListingKey,
}

impl Drop for ListingLease {
    fn drop(&mut self) {
        let mut entries = self.listings.entries();
        if let Some(entry) = entries.get_mut(&self.key) {
            entry.users -= 1;
            if entry.users == 0 {
                entries.remove(&self.key);
            }
        }
    }
}

#[derive(Debug, Clone)]
enum CachedListing {
    Ready(Box<Listing>),
    InitialFailure { at: Instant, error: Failure },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ListingKey {
    repository: GitHubRepoKey,
    credential: String,
}

impl Listings {
    fn entries(&self) -> std::sync::MutexGuard<'_, HashMap<ListingKey, ListingEntry>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lease(&self, key: ListingKey) -> ListingLease {
        self.entries().entry(key.clone()).or_default().users += 1;
        ListingLease {
            listings: self.clone(),
            key,
        }
    }

    fn get(&self, key: &ListingKey) -> Option<CachedListing> {
        self.entries().get(key)?.cached.clone()
    }

    fn put(&self, key: &ListingKey, listing: CachedListing) {
        if let Some(entry) = self.entries().get_mut(key) {
            entry.cached = Some(listing);
        }
    }

    #[cfg(test)]
    fn listing_mut(&self, key: &ListingKey, change: impl FnOnce(&mut Listing)) {
        if let Some(CachedListing::Ready(listing)) = self
            .entries()
            .get_mut(key)
            .and_then(|entry| entry.cached.as_mut())
        {
            change(listing);
        }
    }
}

/// The last listing read, and how to ask whether it is still current.
#[derive(Debug, Clone)]
struct Listing {
    at: Instant,
    /// When it was read by this clock, to compare with GitHub's dates.
    read_at: jiff::Timestamp,
    /// When every check was last listed rather than compared, by this process.
    checks_listed_at: Option<Instant>,
    /// When GitHub last failed to answer a comparison. It may take too long
    /// to count this repository's checks together, so they are listed a few
    /// pull requests at a time for a while.
    compare_failed_at: Option<Instant>,
    pull_requests: Vec<PullRequest>,
    /// Page failures inform refresh cadence only and are never persisted.
    failed_check_pages: HashSet<u64>,
    /// The open pull requests GitHub was still working out whether they merge
    /// cleanly, each with how many readings in a row at the same commit.
    /// Reading that is what sets it to work, and the answer moves nothing the
    /// probe watches.
    unsettled_merges: BTreeMap<u64, u8>,
    /// Who `@me` was, whose pull requests the probe asks about.
    viewer: String,
    probe: Probe,
    /// The last REST revalidation. It is separate from `at`: several local
    /// projects can share a listing, and only the first should spend a probe
    /// in this cadence. `None` when restored from disk so the first poll
    /// after restart revalidates immediately via conditional probe.
    probed_at: Option<Instant>,
    /// Why that revalidation failed, which a project sharing the listing in
    /// the same cadence reports too rather than showing it as current.
    failed: Option<Failure>,
}

impl Listing {
    fn read(&self, key: &ListingKey) -> Read {
        let at = u64::try_from(self.read_at.as_millisecond()).unwrap_or(0);
        Read::new(&key.credential, at)
    }

    fn validator(&self) -> Option<ListingValidator> {
        (!self.viewer.is_empty()).then(|| ListingValidator {
            viewer: self.viewer.clone(),
            etag: self.probe.etag().map(str::to_owned),
        })
    }

    /// How old it may get while GitHub says nothing changed.
    fn relist_after(&self, freshness: Freshness) -> Duration {
        let open = self
            .pull_requests
            .iter()
            .any(|pull_request| pull_request.state.0 == "OPEN");
        match freshness {
            Freshness::Watched | Freshness::Fresh if open => RELIST_WATCHED,
            _ => RELIST_UNWATCHED,
        }
    }

    /// Whether the next reading may compare with this one rather than list
    /// every check again.
    fn comparable(&self) -> bool {
        self.at.elapsed() < COMPARE_WITHIN
            && self
                .checks_listed_at
                .is_some_and(|at| at.elapsed() < RELIST_CHECKS)
            && self
                .compare_failed_at
                .is_none_or(|at| at.elapsed() >= RELIST_UNWATCHED)
    }

    fn checks_settling(&self) -> bool {
        self.pull_requests.iter().any(|pull_request| {
            pull_request.checks_settling(!self.failed_check_pages.contains(&pull_request.number))
        })
    }

    /// Whether GitHub should know by the next poll what it was still working
    /// out of some pull request. One it never says that of is not waited for
    /// before the listing is old.
    fn merges_settling(&self) -> bool {
        self.unsettled_merges
            .values()
            .any(|readings| *readings <= MERGES_SETTLE_IN)
    }

    /// Follows `previous`, whose answers on merging stand for the same commits
    /// while GitHub works them out again, as it does once the base moves.
    fn follow(&mut self, previous: &Self) {
        if self.unsettled_merges.is_empty() {
            return;
        }
        let known = previous
            .pull_requests
            .iter()
            .map(|known| (known.number, known))
            .collect::<BTreeMap<_, _>>();
        for pull_request in &mut self.pull_requests {
            let Some(known) = known.get(&pull_request.number) else {
                continue;
            };
            if known.head_ref_oid == pull_request.head_ref_oid
                && let Some(readings) = self.unsettled_merges.get_mut(&pull_request.number)
                && let Some(before) = previous.unsettled_merges.get(&pull_request.number)
            {
                *readings = before.saturating_add(1);
            }
            keep_merge(pull_request, known);
        }
    }
}

/// Those of `pull_requests` GitHub is still working out, as read once.
fn unsettled_merges(pull_requests: &[PullRequest]) -> BTreeMap<u64, u8> {
    pull_requests
        .iter()
        .filter(|pull_request| merge_unsettled(pull_request))
        .map(|pull_request| (pull_request.number, 1))
        .collect()
}

/// Whether GitHub is still working out if a pull request merges cleanly.
fn merge_unsettled(pull_request: &PullRequest) -> bool {
    pull_request.state.0 == "OPEN"
        && pull_request.merges_cleanly().is_none()
        && pull_request
            .mergeable
            .as_ref()
            .is_some_and(|mergeable| mergeable.0 == "UNKNOWN")
}

/// Leaves `found` the answer on merging `held` has for the same commit while
/// GitHub works it out again.
fn keep_merge(found: &mut PullRequest, held: &PullRequest) {
    if merge_unsettled(found)
        && held.number == found.number
        && held.head_ref_oid == found.head_ref_oid
        && let Some(clean) = held.merges_cleanly()
    {
        found.mergeable = Some(RemoteValue(
            if clean { "MERGEABLE" } else { "CONFLICTING" }.into(),
        ));
    }
}

impl Listing {
    /// Whether this listing already shows the changes the probe saw. The
    /// probe's REST answer can be ahead of the search the listing reads,
    /// which fills in the fields of the pull requests it returns live but can
    /// be slow to return a new one at all. So every pull request the probe
    /// names must be listed as it is now, unless it changed so long before
    /// this listing was read that search has had time to show it, and an
    /// answer of only such recent changes may have more beyond it.
    fn reflects(&self, recent: &Recent) -> bool {
        // When this listing was read, by GitHub's clock, less the lag.
        let Some(settled) = jiff::SignedDuration::try_from(SEARCH_LAG)
            .ok()
            .and_then(|lag| {
                self.read_at
                    .checked_add(recent.skew)
                    .ok()?
                    .checked_sub(lag)
                    .ok()
            })
        else {
            return false;
        };
        if recent.rows.is_empty() {
            return self.pull_requests.is_empty();
        }
        let full = recent.rows.len() >= PROBE_PAGE;
        if full && recent.rows.iter().all(|row| row.updated >= settled) {
            return false;
        }
        recent.rows.iter().all(|row| {
            let Some(number) = row.pull_request else {
                return true;
            };
            // Search has had time to show an older change, however it dates
            // it.
            row.updated < settled
                || self.pull_requests.iter().any(|listed| {
                    listed.number == number
                        && listed.updated_at.parse::<jiff::Timestamp>().ok() == Some(row.updated)
                })
        })
    }
}

/// The viewer's most recently updated issues and pull requests in the
/// repository, newest first, as the probe's answer names them, and how far
/// GitHub's clock is ahead of this one's.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Recent {
    rows: Vec<Row>,
    skew: jiff::SignedDuration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    /// The pull request's number; an issue has none.
    pull_request: Option<u64>,
    updated: jiff::Timestamp,
}

impl Recent {
    fn of(body: &[u8], skew: jiff::SignedDuration) -> Option<Self> {
        let rows: Vec<serde_json::Value> = serde_json::from_slice(body).ok()?;
        rows.iter()
            .map(|row| {
                Some(Row {
                    pull_request: match row.get("pull_request") {
                        Some(_) => Some(row.get("number")?.as_u64()?),
                        None => None,
                    },
                    updated: row.get("updated_at")?.as_str()?.parse().ok()?,
                })
            })
            .collect::<Option<_>>()
            .map(|rows| Self { rows, skew })
    }
}

/// A repository's pull requests, when they were read and by what validator.
type Listed = (Vec<PullRequest>, Option<Read>, Option<ListingValidator>);

/// What the probe said about the last listing.
enum Answer {
    /// It is still current; keep this validator with it.
    Current(Probe),
    /// It may not be: read it again, and keep this validator.
    Unknown(Probe),
    /// Something changed: read it again, and keep `probe` only if that read
    /// shows what the probe saw, so search lag can't hide behind a new
    /// validator.
    Changed { probe: Probe, recent: Recent },
}

#[derive(Debug)]
pub(super) enum Outcome {
    NotGitHub,
    Synced(Snapshot),
    Failed(Failure),
}

/// Why a poll could not read GitHub, and, when a rate limit refused it, when
/// GitHub said to ask again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Failure {
    pub message: String,
    /// The Unix second the refusing limit resets. Every project read with
    /// the same account shares it, so none asks before then.
    pub retry_at: Option<u64>,
    /// Whether GitHub answered for another repository than the one asked
    /// about, as it does once that has been renamed.
    pub renamed: bool,
    /// Whether GitHub failed, or took too long, to answer what was asked.
    pub unanswered: bool,
}

impl Failure {
    fn retry_due(&self) -> bool {
        self.retry_at
            .is_some_and(|retry_at| crate::github::polling::now() >= retry_at)
    }
}

impl From<GitHubError> for Failure {
    fn from(error: GitHubError) -> Self {
        Self {
            retry_at: error.rate_limit().map(|limit| limit.retry_at),
            renamed: error.answers_another_repository(),
            unanswered: error.is_unanswered(),
            message: error.reported_detail(),
        }
    }
}

impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self {
            message,
            retry_at: None,
            renamed: false,
            unanswered: false,
        }
    }
}

pub(super) fn poll(
    target: &Target,
    memory: &mut Memory,
    freshness: Freshness,
    cancellation: &CancellationToken,
) -> Outcome {
    // Set again only by a poll that gets answers, so an outage waits out the
    // ordinary interval.
    memory.catching_up = false;
    match read(target, memory, freshness, cancellation) {
        Ok(Some(snapshot)) => Outcome::Synced(snapshot),
        Ok(None) => Outcome::NotGitHub,
        Err(error) => Outcome::Failed(error),
    }
}

fn read(
    target: &Target,
    memory: &mut Memory,
    freshness: Freshness,
    cancellation: &CancellationToken,
) -> Result<Option<Snapshot>, Failure> {
    let git = RepositoryService::system("git");
    let gh = GitHubService::system("gh");
    // From a folder without a `.git`, Git would read the repository around it,
    // whose pull requests would replace this project's.
    let common = super::git_directory(&target.repository)?;
    let remotes = git
        .remotes(&common, cancellation)
        .map_err(|error| Failure::from(error.to_string()))?;
    let from = target.root.as_deref().unwrap_or(&target.repository);
    if !gh.has_associated_remote(from, &remotes, cancellation)? {
        memory.listing = None;
        memory.others.clear();
        memory.repository = None;
        return Ok(None);
    }
    let mut keys = Vec::<GitHubRepoKey>::new();
    for key in remotes
        .iter()
        .flat_map(|remote| [remote.fetch_url.as_deref(), remote.push_url.as_deref()])
        .flatten()
        .filter_map(|url| gh.remote_repository(from, url, cancellation))
    {
        if !keys.iter().any(|known| known.same_repository(&key)) {
            keys.push(key);
        }
    }
    let (repository, (pull_requests, read, validator)) =
        current_listing(&gh, from, &remotes, memory, freshness, cancellation)?;
    if !keys.iter().any(|key| key.same_repository(&repository)) {
        keys.push(repository.clone());
    }

    let mut snapshot = Snapshot {
        repository: repository.clone(),
        remotes: keys,
        pull_requests,
        others: BTreeMap::new(),
        read,
        others_read: BTreeMap::new(),
        validator: validator.map(Box::new),
    };
    look_up_others(
        &gh,
        &target.checked_out,
        memory,
        freshness,
        &mut snapshot,
        |worktree, branch| crate::github::worktree_head_repository(worktree, branch, cancellation),
        cancellation,
    );
    Ok(Some(snapshot))
}

/// The repository `remotes` name and its listing. One renamed since it was
/// resolved is resolved again.
fn current_listing<E: crate::repository::ProcessExecutor>(
    gh: &GitHubService<E>,
    checkout: &std::path::Path,
    remotes: &[RemoteRecord],
    memory: &mut Memory,
    freshness: Freshness,
    cancellation: &CancellationToken,
) -> Result<(GitHubRepoKey, Listed), Failure> {
    let mut reuse = true;
    loop {
        let known = memory.repository_for(remotes).filter(|_| reuse).cloned();
        let repository = match known {
            Some(repository) => repository,
            None => {
                let repository =
                    gh.resolve_repository_cached(checkout, remotes, reuse, cancellation)?;
                memory.remember_repository(repository.clone(), remotes.to_vec());
                repository
            }
        };
        match listing(gh, &repository, memory, freshness, cancellation) {
            Ok(listed) => return Ok((repository, listed)),
            Err(error) if reuse && error.renamed => reuse = false,
            Err(error) => return Err(error),
        }
    }
}

/// Looks up the pull request of each checked-out branch the listing doesn't
/// cover, which someone else opened, a batch of branches per poll. A merged
/// or closed one stands while its branch stays at the commit it was found
/// for, so a project's finished branches cost one lookup each, ever. Where the
/// remotes name several repositories, a merged one that doesn't say whether it
/// merged into a fork costs one more, after all others had their turn. Branches
/// never asked about at their commit go first, then those asked longest ago:
/// a project with more branches without a pull request than a few polls can
/// ask about would otherwise ask about the first of them forever. A refresh
/// asks again about all but what merged at the very commit, which nothing
/// undoes, those shown with an open pull request first and those GitHub left
/// unanswered last.
fn look_up_others<E: crate::repository::ProcessExecutor>(
    gh: &GitHubService<E>,
    checked_out: &[(PathBuf, String, String)],
    memory: &mut Memory,
    freshness: Freshness,
    snapshot: &mut Snapshot,
    head_repository: impl Fn(&std::path::Path, &str) -> Option<GitHubRepoKey>,
    cancellation: &CancellationToken,
) {
    memory
        .others
        .retain(|branch, _| checked_out.iter().any(|(_, name, _)| name == branch));
    memory.unanswered.retain(|branch, (_, head, _)| {
        checked_out
            .iter()
            .any(|(_, name, oid)| name == branch && oid == head)
    });
    memory.asked_where_merged.retain(|branch, head| {
        checked_out
            .iter()
            .any(|(_, name, oid)| name == branch && oid == head)
    });
    let several = memory.repository.as_ref().is_some_and(|(_, remotes, _)| {
        several_repositories(
            remotes
                .iter()
                .filter_map(|remote| remote.fetch_url.as_deref()),
        )
    });
    let mut unsettled = std::mem::take(&mut memory.unsettled);
    let refresh = freshness == Freshness::Fresh;
    // Branches the listing doesn't cover and no standing lookup answers, a
    // batch of them per poll; the rest wait their turn.
    let mut due = Vec::new();
    for (worktree, branch, oid) in checked_out {
        if let Some(listed) = snapshot.for_branch(branch, Some(oid)) {
            // The listing holds only the latest pull requests. One that
            // merged leaves it for newer ones, and still stands then.
            if listed.state.0 == "MERGED" && listed.head_ref_oid == *oid {
                let kept = Some((listed.clone(), snapshot.read));
                memory
                    .others
                    .insert(branch.clone(), (Instant::now(), oid.clone(), kept));
                continue;
            }
            // Nor does a later pull request of the same branch name undo one
            // that merged at this very commit.
            let merged = memory.others.get(branch).is_some_and(|(_, head, found)| {
                head == oid
                    && found
                        .as_ref()
                        .is_some_and(|(found, _)| found.state.0 == "MERGED")
            });
            if !merged {
                memory.others.remove(branch);
                continue;
            }
        }
        let fresh = memory.others.get(branch).filter(|(at, head, found)| {
            let found = found.as_ref().map(|(found, _)| found);
            head == oid
                && match found.map(|found| (found.state.0.as_str(), found)) {
                    Some(("MERGED", found)) => {
                        (!refresh || found.head_ref_oid == *oid)
                            && (!several
                                || found.base_repository.is_some()
                                || memory.asked_where_merged.contains_key(branch)
                                || (!refresh && at.elapsed() < OTHERS_CLOSED_FOR))
                    }
                    _ if refresh => false,
                    Some(("CLOSED", _)) => at.elapsed() < OTHERS_CLOSED_FOR,
                    Some(_) => at.elapsed() < OTHERS_FOUND_FOR,
                    None => at.elapsed() < OTHERS_MISSING_FOR,
                }
        });
        match fresh {
            Some((_, _, found)) => {
                if let Some((found, read)) = found.clone() {
                    snapshot.insert_other(branch, found, read);
                }
            }
            None => {
                let held = memory.others.get(branch).filter(|(_, head, _)| head == oid);
                let asked = held.map(|(at, _, _)| *at);
                let unanswered = memory.unanswered.get(branch).map(|(at, ..)| *at);
                // What was found stands until it is asked about again, with
                // the time it was read.
                let mut merged = false;
                if let Some((_, _, Some((found, read)))) = held {
                    merged = found.state.0 == "MERGED";
                    snapshot.insert_other(branch, found.clone(), *read);
                }
                due.push((merged, asked.max(unanswered), worktree, branch, oid));
            }
        }
    }
    // Stable, so branches alike keep the order of their worktrees.
    due.sort_by_key(|(merged, asked, _, branch, _)| {
        let shown_open = snapshot
            .others
            .get(*branch)
            .is_some_and(|found| found.state.0 == "OPEN");
        // Asked about apart, one GitHub keeps failing on would take every
        // refresh for itself. Those wait their turn among themselves.
        let unanswered = memory.unanswered.contains_key(*branch);
        (
            refresh && unanswered,
            !refresh && *merged,
            refresh && !unanswered && !shown_open,
            *asked,
        )
    });
    let mut ask = Vec::new();
    let mut waiting = false;
    // One branch GitHub can't answer fails its whole batch, so those it left
    // unanswered are asked about apart from the others, and in ever smaller
    // batches.
    let mut again = None;
    let mut room = crate::github::BRANCH_HEAD_BATCH;
    for (merged, asked, worktree, branch, oid) in due {
        let among = memory.unanswered.get(branch).map(|(.., among)| *among);
        let unanswered = among.is_some();
        room = room.min(among.map_or(room, |among| (among / 2).max(1)));
        if ask.len() >= room || again.is_some_and(|again| again != unanswered) {
            waiting = asked.is_none();
            break;
        }
        let Some(head_repository) = head_repository(worktree, branch) else {
            if merged {
                memory
                    .asked_where_merged
                    .insert(branch.clone(), oid.clone());
                continue;
            }
            memory
                .others
                .insert(branch.clone(), (Instant::now(), oid.clone(), None));
            continue;
        };
        again = Some(unanswered);
        ask.push(crate::github::BranchHead {
            head_repository,
            branch: branch.clone(),
            head_oid: oid.clone(),
        });
    }
    if !ask.is_empty() {
        let reading = crate::github::Reading::start();
        let among = ask.len();
        let answers = if refresh {
            gh.refresh_branch_heads(&snapshot.repository, &ask, cancellation)
        } else {
            gh.resolve_changed_branch_heads(&snapshot.repository, &ask, &[], cancellation)
        };
        let read = reading.finish();
        for (head, (answer, shared_at)) in ask.into_iter().zip(answers) {
            let mut read = shared_at.map_or(read, |at| read.map(|read| read.shared_at(at)));
            let merged = memory
                .others
                .get(&head.branch)
                .filter(|(_, oid, _)| *oid == head.head_oid)
                .and_then(|(_, _, found)| found.as_ref())
                .filter(|(found, _)| found.state.0 == "MERGED")
                .map(|(found, _)| (found.number, found.head_ref_oid == head.head_oid));
            if let Some((merged, at_this_commit)) = merged
                && !matches!(answer, crate::github::BranchPullRequest::Unanswered)
            {
                memory
                    .asked_where_merged
                    .insert(head.branch.clone(), head.head_oid.clone());
                // Nothing undoes a merge, so any other answer changes nothing,
                // unless a refresh asked about one of other commits.
                if (at_this_commit || !refresh)
                    && !matches!(
                        &answer,
                        crate::github::BranchPullRequest::Found(found) if found.number == merged
                    )
                {
                    memory.unanswered.remove(&head.branch);
                    continue;
                }
            }
            let found = match answer {
                crate::github::BranchPullRequest::Found(mut found) => {
                    found.summarize();
                    unsettled.remove(&found.number);
                    if merge_unsettled(&found) {
                        memory.unsettled.insert(found.number, (Instant::now(), 0));
                    }
                    if let Some((_, _, Some((held, held_read)))) = memory.others.get(&head.branch) {
                        // Another process can have asked before this one last
                        // read the checks.
                        if found.take_newer_checks(read, held, *held_read)
                            && let (Some(read), Some(at)) = (&mut read, found.checks_read_at)
                        {
                            read.checks_at_unix_ms = at;
                        }
                        keep_details(&mut found, held);
                    }
                    Some((*found, read))
                }
                crate::github::BranchPullRequest::Missing => {
                    snapshot.remove_other(&head.branch);
                    None
                }
                // Asked again in its turn; the cards stand.
                crate::github::BranchPullRequest::Unanswered => {
                    memory
                        .unanswered
                        .insert(head.branch, (Instant::now(), head.head_oid, among));
                    continue;
                }
            };
            memory.unanswered.remove(&head.branch);
            // Waits out the ordinary interval when GitHub answers nothing.
            memory.catching_up = waiting;
            // Another process's answer stands for what is left of its time.
            let now = Instant::now();
            let answered = shared_at.map_or(now, |at| {
                polling::shared_instant(now, super::now_unix_ms(), at)
            });
            memory.others.insert(
                head.branch.clone(),
                (answered, head.head_oid, found.clone()),
            );
            if let Some((found, read)) = found {
                snapshot.insert_other(&head.branch, found, read);
            }
        }
    }
    list_other_checks(gh, memory, freshness, snapshot, unsettled, cancellation);
}

/// Reads each check of someone else's open pull requests, which the board
/// counts and a branch's answer only sums up: a batch of them per poll, and
/// one whose checks went unread before, alone, since it may be what fails a
/// batch. Until read, each shows what its branch's answer said. Those an
/// earlier poll left `unsettled` are read in the room left, a few times each
/// and those read least first. Last come those whose checks are about to be
/// too old for the next step, which only someone reading the project sees, so
/// they wait while nobody does or little of GitHub's quota is left. The next
/// oldest of those fill the batch, if there is one. Should it fail, they may
/// be why: only they count as unread, and the others are read without them at
/// the next poll.
fn list_other_checks<E: crate::repository::ProcessExecutor>(
    gh: &GitHubService<E>,
    memory: &mut Memory,
    freshness: Freshness,
    snapshot: &mut Snapshot,
    mut unsettled: Unsettled,
    cancellation: &CancellationToken,
) {
    let numbers = |wanted: &dyn Fn(&PullRequest) -> bool| {
        snapshot
            .others
            .values()
            .filter(|found| wanted(found))
            .map(|found| found.number)
            .collect::<BTreeSet<_>>()
    };
    let lacking = numbers(&lacks_checks);
    let listed = numbers(&|found| found.state.0 == "OPEN" && !lacks_checks(found));
    let now_unix_ms = super::now_unix_ms();
    let oldest_first = aging_checks(snapshot, now_unix_ms, OTHERS_CHECKS_STAND_FOR_MS);
    let next_oldest = aging_checks(snapshot, now_unix_ms, OTHERS_CHECKS_JOIN_AFTER_MS);
    let aging = next_oldest
        .iter()
        .map(|(_, number)| *number)
        .collect::<BTreeSet<_>>();
    let rereads =
        freshness != Freshness::Unwatched && !polling::runs_low(&snapshot.repository.authority());
    unsettled.retain(|number, _| listed.contains(number));
    memory.unread.retain(|number, _| {
        lacking.contains(number) || unsettled.contains_key(number) || aging.contains(number)
    });
    let mut settled = unsettled
        .iter()
        .filter(|(_, (at, _))| at.elapsed() >= OTHERS_MERGE_KNOWN_AFTER)
        .map(|(number, (_, again))| (*again, *number))
        .collect::<Vec<_>>();
    settled.sort_unstable();
    let mut wanted = BTreeSet::new();
    let mut first = lacking
        .iter()
        .copied()
        .chain(settled.into_iter().map(|(_, number)| number))
        .chain(
            oldest_first
                .into_iter()
                .filter(|_| rereads)
                .map(|(_, number)| number),
        )
        .filter(|number| !memory.unread.contains_key(number) && wanted.insert(*number))
        .take(crate::github::PULL_REQUEST_CHECKS_BATCH)
        .collect::<Vec<_>>();
    let mut along = BTreeSet::new();
    if !first.is_empty() && !std::mem::take(&mut memory.only_due) && rereads {
        let room = crate::github::PULL_REQUEST_CHECKS_BATCH - first.len();
        along = next_oldest
            .into_iter()
            .map(|(_, number)| number)
            .filter(|number| !memory.unread.contains_key(number) && !wanted.contains(number))
            .take(room)
            .collect();
        first.extend(&along);
    }
    let again = memory
        .unread
        .iter()
        .filter(|&(number, _)| {
            rereads || lacking.contains(number) || unsettled.contains_key(number)
        })
        .min_by_key(|(_, at)| **at)
        .filter(|(_, at)| at.elapsed() >= OTHERS_UNREAD_FOR)
        .map(|(number, _)| *number)
        .into_iter()
        .collect::<Vec<_>>();
    for numbers in [first, again] {
        if numbers.is_empty() || cancellation.is_cancelled() {
            continue;
        }
        let reading = crate::github::Reading::start();
        let (answers, _) = gh.view_numbered_with_checks(
            &snapshot.repository,
            &numbers,
            OTHERS_CHECKS_TIMEOUT,
            cancellation,
        );
        let read = reading.finish();
        let failed = answers
            .iter()
            .all(|answer| matches!(answer, crate::github::Numbered::Unanswered));
        let blames_along = failed && numbers.iter().any(|number| along.contains(number));
        memory.only_due |= blames_along;
        for (number, answer) in numbers.into_iter().zip(answers) {
            let crate::github::Numbered::PullRequest(mut full) = answer else {
                if !blames_along || along.contains(&number) {
                    memory.unread.insert(number, Instant::now());
                }
                continue;
            };
            memory.unread.remove(&number);
            let looked_up = memory.unsettled.remove(&number).is_some();
            let again = match unsettled.remove(&number) {
                Some((_, again)) => again + 1,
                // Read only for its checks, it had its turns for the merge.
                None if !lacking.contains(&number) && !looked_up => MERGES_SETTLE_IN,
                None => 0,
            };
            if again < MERGES_SETTLE_IN && merge_unsettled(&full) {
                memory.unsettled.insert(number, (Instant::now(), again));
            }
            for (branch, (_, _, found)) in &mut memory.others {
                if let Some((held, _)) = found
                    && held.number == number
                {
                    keep_merge(&mut full, held);
                    *found = Some(((*full).clone(), read));
                    snapshot.insert_other(branch, (*full).clone(), read);
                }
            }
        }
    }
    // The rest wait their turn, or to be asked about again.
    memory.unsettled.append(&mut unsettled);
}

/// Someone else's pull requests whose next step turns on checks that are at
/// least `age_ms` old at `now_unix_ms`, by when those were read. One whose
/// checks were never listed is asked about apart.
fn aging_checks(snapshot: &Snapshot, now_unix_ms: u64, age_ms: u64) -> BTreeSet<(u64, u64)> {
    snapshot
        .others
        .values()
        .filter(|found| !lacks_checks(found))
        .filter_map(|found| {
            let shown = snapshot.to_work(found, false);
            let read_at = shown.read?.checks_at_unix_ms;
            let old = now_unix_ms.saturating_sub(read_at) >= age_ms;
            (old && turns_on_checks(&shown)).then_some((read_at, found.number))
        })
        .collect()
}

/// Leaves `found`, a branch's answer, what `held` has beyond it until that is
/// read again: what its description says, whether the same commit merges, and
/// the list of its checks while they are that commit's and come to the same.
/// A list that lacks some could lack the one that failed, which only the
/// summary would then say, as it would what a list that doesn't show why they
/// come to that leaves out.
fn keep_details(found: &mut PullRequest, held: &PullRequest) {
    if found.number != held.number {
        return;
    }
    if found.summary.is_none() {
        found.summary.clone_from(&held.summary);
    }
    keep_merge(found, held);
    let summed = found
        .check_summaries()
        .first()
        .map(|check| check.state.clone());
    if lacks_checks(found)
        && found.head_ref_oid == held.head_ref_oid
        && summed.is_some()
        && summed == held.status_check_state
        && !held.has_unlisted_checks()
        && held.lists_its_verdict()
    {
        found
            .status_check_rollup
            .clone_from(&held.status_check_rollup);
    }
}

/// Whether `found` is open and says at most what its checks come to, as a
/// branch's answer does. An answer that names them has their state too, or an
/// empty list when there are none.
fn lacks_checks(found: &PullRequest) -> bool {
    found.state.0 == "OPEN"
        && found.status_check_state.is_none()
        && found
            .status_check_rollup
            .as_ref()
            .is_none_or(|checks| !checks.is_empty())
}

/// The user's pull requests, read again only when GitHub says they may have
/// changed. A pull request's `updatedAt`, which the probe watches, moves with
/// pushes, reviews, comments, edits, merges and closes, but not with its
/// checks, so a listing whose checks are still settling is read every poll,
/// and any listing is read again once it is `relist_after` old.
fn listing<E: crate::repository::ProcessExecutor>(
    gh: &GitHubService<E>,
    repository: &GitHubRepoKey,
    memory: &mut Memory,
    freshness: Freshness,
    cancellation: &CancellationToken,
) -> Result<Listed, Failure> {
    use crate::github_status::credential_fingerprint;

    let Ok(credential) = credential_fingerprint() else {
        memory.listing = None;
        // Without a credential identity the response cannot be shared.
        return read_listing(gh, repository, Probe::Unknown, None, cancellation)
            .map(|listing| (listing.pull_requests, None, None));
    };
    let key = ListingKey {
        repository: repository.clone(),
        credential,
    };
    if memory.listing.as_ref().is_none_or(|lease| lease.key != key) {
        memory.listing = Some(memory.listings.lease(key.clone()));
    }
    let mut previous = match memory.listings.get(&key) {
        Some(CachedListing::Ready(listing)) => *listing,
        Some(CachedListing::InitialFailure { at, error })
            if freshness != Freshness::Fresh && at.elapsed() < PROBE_FOR && !error.retry_due() =>
        {
            return Err(error);
        }
        _ => {
            let result = read_listing(gh, repository, Probe::Unknown, None, cancellation);
            if !cancellation.is_cancelled()
                && credential_fingerprint().is_ok_and(|current| current == key.credential)
            {
                let cached = match &result {
                    Ok(listing) => CachedListing::Ready(Box::new(listing.clone())),
                    Err(error) => CachedListing::InitialFailure {
                        at: Instant::now(),
                        error: error.clone(),
                    },
                };
                memory.listings.put(&key, cached);
            }
            return result.map(|listing| {
                let same = credential_fingerprint().is_ok_and(|current| current == key.credential);
                let read = same.then(|| listing.read(&key));
                let validator = same.then(|| listing.validator()).flatten();
                (listing.pull_requests, read, validator)
            });
        }
    };
    if freshness != Freshness::Fresh
        && previous
            .probed_at
            .is_some_and(|probed_at| probed_at.elapsed() < PROBE_FOR)
        && previous
            .failed
            .as_ref()
            .is_none_or(|error| !error.retry_due())
    {
        return match previous.failed {
            Some(error) => Err(error),
            None => {
                let read = previous.read(&key);
                let validator = previous.validator();
                Ok((previous.pull_requests, Some(read), validator))
            }
        };
    }
    // Asked before the listing is read, so a change landing between the two
    // shows as a change next time rather than hiding under a new validator.
    let answer = ask(gh, repository, &previous, cancellation);
    // Do not let another local checkout immediately repeat an unavailable or
    // failed revalidation. It can reuse this listing until the next cadence.
    previous.probed_at = Some(Instant::now());
    previous.failed = None;
    if let Answer::Current(probe) = &answer
        && freshness != Freshness::Fresh
        && previous.at.elapsed() < previous.relist_after(freshness)
        && !previous.checks_settling()
        && !previous.merges_settling()
    {
        previous.probe = probe.clone();
        let pull_requests = previous.pull_requests.clone();
        let read = previous.read(&key);
        let validator = previous.validator();
        memory
            .listings
            .put(&key, CachedListing::Ready(Box::new(previous)));
        return Ok((pull_requests, Some(read), validator));
    }
    let (probe, recent) = match answer {
        Answer::Current(probe) | Answer::Unknown(probe) => {
            // What the probe learned holds for the last listing too, such as
            // that GitHub refuses it, should this read fail.
            previous.probe = probe.clone();
            (probe, None)
        }
        Answer::Changed { probe, recent } => (probe, Some(recent)),
    };
    // Someone who asks for a refresh gets every check as it is.
    let compares = freshness != Freshness::Fresh && previous.comparable();
    let mut result = read_listing(
        gh,
        repository,
        probe.clone(),
        compares.then_some(&previous),
        cancellation,
    );
    if compares
        && !cancellation.is_cancelled()
        && result.as_ref().is_err_and(|error| error.unanswered)
    {
        previous.compare_failed_at = Some(Instant::now());
        result = read_listing(gh, repository, probe, None, cancellation);
    }
    match result {
        // Read as another account than it would be kept for.
        Ok(read) if !credential_fingerprint().is_ok_and(|current| current == key.credential) => {
            Ok((read.pull_requests, None, None))
        }
        Ok(mut read) => {
            read.follow(&previous);
            read.compare_failed_at = previous.compare_failed_at;
            // A validator is for one viewer's pull requests, and one read
            // that shows what the probe saw.
            if read.viewer != previous.viewer
                || recent.is_some_and(|recent| !read.reflects(&recent))
            {
                read.probe = Probe::Unknown;
            }
            let pull_requests = read.pull_requests.clone();
            let dated = read.read(&key);
            let validator = read.validator();
            memory
                .listings
                .put(&key, CachedListing::Ready(Box::new(read)));
            Ok((pull_requests, Some(dated), validator))
        }
        Err(error) => {
            if !cancellation.is_cancelled()
                && credential_fingerprint().is_ok_and(|current| current == key.credential)
            {
                // Keep the validator and start the retry window when the
                // relist returns, even if it ran longer than a poll interval.
                previous.probed_at = Some(Instant::now());
                previous.failed = Some(error.clone());
                memory
                    .listings
                    .put(&key, CachedListing::Ready(Box::new(previous)));
            }
            Err(error)
        }
    }
}

/// Asks about the viewer's most recently updated issues and pull requests in
/// the repository. Unlike a pull request listing, whose rows embed the
/// repository and change with any push to it, an issue row changes only
/// with the issue or pull request itself.
fn ask<E: crate::repository::ProcessExecutor>(
    gh: &GitHubService<E>,
    repository: &GitHubRepoKey,
    listing: &Listing,
    cancellation: &CancellationToken,
) -> Answer {
    let path = issues_probe_path(repository, Some(&listing.viewer), PROBE_PAGE);
    let asked = jiff::Timestamp::now();
    match gh.probe_conditional(
        repository,
        &path,
        &listing.probe,
        PROBE_UNAVAILABLE_FOR,
        cancellation,
    ) {
        ProbeOutcome::NotModified(probe) => Answer::Current(probe),
        ProbeOutcome::Modified {
            state: probe,
            body,
            date,
            ..
        } => match Recent::of(
            &body,
            date.map_or(jiff::SignedDuration::ZERO, |date| {
                date.duration_since(asked)
            }),
        ) {
            // Unchanged in effect, such as the first validator after a read.
            Some(recent) if listing.reflects(&recent) => Answer::Current(probe),
            Some(recent) => Answer::Changed { probe, recent },
            None => Answer::Unknown(Probe::Unknown),
        },
        ProbeOutcome::Unavailable { state: probe, .. } | ProbeOutcome::Failed(probe) => {
            Answer::Unknown(probe)
        }
    }
}

/// Reads the listing, only comparing its checks with those `known` has, if
/// that is given.
fn read_listing<E: crate::repository::ProcessExecutor>(
    gh: &GitHubService<E>,
    repository: &GitHubRepoKey,
    probe: Probe,
    known: Option<&Listing>,
    cancellation: &CancellationToken,
) -> Result<Listing, Failure> {
    let read_at = jiff::Timestamp::now();
    let read = match known {
        Some(known) => gh.authored_pull_requests_since(
            repository,
            OPEN,
            AUTHORED,
            &known.pull_requests,
            cancellation,
        ),
        None => gh.authored_pull_requests(repository, OPEN, AUTHORED, cancellation),
    }?;
    // Check pagination can stop at the first page on cancellation. The
    // daemon must keep its last completed listing in that case.
    if cancellation.is_cancelled() {
        return Err("GitHub listing was cancelled".to_owned().into());
    }
    let pull_requests = merge(read.all, read.open);
    Ok(Listing {
        at: Instant::now(),
        read_at,
        checks_listed_at: known
            .map_or_else(|| Some(Instant::now()), |known| known.checks_listed_at),
        compare_failed_at: None,
        unsettled_merges: unsettled_merges(&pull_requests),
        pull_requests,
        failed_check_pages: read.failed_check_pages,
        viewer: read.viewer,
        probe,
        probed_at: Some(Instant::now()),
        failed: None,
    })
}

/// One list, newest first, in which an open pull request's entry carries the
/// review and check state its second search read.
fn merge(authored: Vec<PullRequest>, open: Vec<PullRequest>) -> Vec<PullRequest> {
    let mut open = open
        .into_iter()
        .map(|pull_request| (pull_request.number, pull_request))
        .collect::<BTreeMap<_, _>>();
    let mut merged = authored
        .into_iter()
        .map(|pull_request| open.remove(&pull_request.number).unwrap_or(pull_request))
        .collect::<Vec<_>>();
    // An open pull request beyond the first hundred still has its card.
    merged.extend(open.into_values());
    merged.sort_by(|left, right| right.updated_at.cmp(&left.updated_at));
    merged
}

/// Whether a pull request keeps its branch in flight: open, or a draft
/// closed without merging.
pub(super) fn in_flight(pull_request: &PullRequest) -> bool {
    match pull_request.state.0.as_str() {
        "OPEN" => true,
        "CLOSED" => pull_request.is_draft,
        _ => false,
    }
}

/// How stale a listing may be while someone reads its project.
pub(super) const WATCHED_INTERVAL: Duration = Duration::from_secs(30);
/// Unread, a listing only keeps merge state and pins current.
const UNWATCHED_INTERVAL: Duration = Duration::from_secs(10 * 60);
/// A project without a GitHub remote is asked again this rarely; adding one
/// is rare and the next read of the board notices it within the hour.
pub(super) const NOT_GITHUB_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// The longest a failing poll waits while someone reads its project, so the
/// board stops showing an outage within minutes of its end without a retry
/// button. One request per project per two minutes is a quarter of a healthy
/// watched project's.
const WATCHED_BACKOFF_CAP: Duration = Duration::from_secs(2 * 60);
/// The longest a failing poll waits while nobody reads its project.
const UNWATCHED_BACKOFF_CAP: Duration = Duration::from_secs(30 * 60);

/// When the next poll is due: sooner while someone is reading the project,
/// later after each consecutive failure.
pub(super) fn interval(watched: bool, failures: u32) -> Duration {
    let (base, cap) = if watched {
        (WATCHED_INTERVAL, WATCHED_BACKOFF_CAP)
    } else {
        (UNWATCHED_INTERVAL, UNWATCHED_BACKOFF_CAP)
    };
    (base * 2u32.saturating_pow(failures.min(6))).min(cap)
}

#[cfg(test)]
mod tests {

    use std::sync::Arc;

    use super::*;
    use crate::repository::{CommandSpec, ProcessExecutor, ProcessFailure, ProcessOutput};

    fn pull_request(
        number: u64,
        branch: &str,
        oid: &str,
        state: &str,
        updated: &str,
    ) -> PullRequest {
        serde_json::from_value(serde_json::json!({
            "number": number,
            "title": format!("PR {number}"),
            "state": state,
            "isDraft": false,
            "headRefName": branch,
            "headRefOid": oid,
            "headRepository": {"name": "repo"},
            "headRepositoryOwner": {"login": "me"},
            "baseRefName": "main",
            "updatedAt": updated,
            "url": format!("https://github.com/me/repo/pull/{number}"),
        }))
        .unwrap()
    }

    fn key(owner: &str) -> GitHubRepoKey {
        GitHubRepoKey::new("github.com", None, owner, "repo").unwrap()
    }

    /// Answers branch lookups from merged pull request 1 on `merged-*`
    /// branches and an open pull request on each `open-*`, with what its
    /// checks come to, and a read by number with each check, unless it asks
    /// about 90, naming each request. Every open one merges as `mergeable`
    /// has it.
    #[derive(Default)]
    struct Others {
        requests: Mutex<Vec<String>>,
        mergeable: Mutex<Option<&'static str>>,
        /// What every open one's checks come to, unless they fail.
        verdict: Mutex<Option<&'static str>>,
        /// Whether reads by number fail.
        unreadable: Mutex<bool>,
        /// Whether lookups say what each merged into.
        placed: Mutex<bool>,
    }

    impl ProcessExecutor for Others {
        fn execute(
            &self,
            command: &CommandSpec,
            _: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            let arguments = command
                .arguments
                .iter()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            let node = |number: u64, branch: &str, state: &str| {
                serde_json::json!({
                    "number": number, "title": "t", "state": state, "isDraft": false,
                    "headRefName": branch, "headRefOid": "a", "baseRefName": "main",
                    "createdAt": "2026-09-30T00:00:00Z",
                    "updatedAt": "2026-10-01T00:00:00Z",
                    "url": format!("https://github.com/me/repo/pull/{number}"),
                    "headRepository": {"name": "repo", "owner": {"login": "me"}},
                    "mergeable": *self.mergeable.lock().unwrap(),
                    "baseRepository": self.placed.lock().unwrap().then(|| serde_json::json!({
                        "isFork": false, "defaultBranchRef": {"name": "main"},
                    })),
                })
            };
            let verdict = self.verdict.lock().unwrap().unwrap_or("FAILURE");
            let checks = arguments
                .iter()
                .any(|argument| argument.contains("contexts("));
            let mut repository = serde_json::Map::new();
            for (name, value) in arguments.iter().filter_map(|argument| {
                let (name, value) = argument.split_once('=')?;
                name[1..].parse::<usize>().is_ok().then_some((name, value))
            }) {
                let answer = if checks {
                    let mut open = node(value.parse().unwrap(), &format!("open-{value}"), "OPEN");
                    open["__typename"] = "PullRequest".into();
                    open["body"] = "What it does. The rest of it.".into();
                    open["commits"] = serde_json::json!({"nodes": [{"commit": {"statusCheckRollup": {
                    "state": verdict, "contexts": {
                        "totalCount": 2, "pageInfo": {"hasNextPage": false}, "nodes": [
                            {"__typename": "StatusContext", "context": "a", "state": "SUCCESS"},
                            {"__typename": "StatusContext", "context": "b", "state": verdict},
                        ]}}}}]});
                    open
                } else if let Some(number) = value.strip_prefix("open-") {
                    let mut open = node(number.parse().unwrap(), value, "OPEN");
                    open["headRef"] = serde_json::json!({"target": {
                        "oid": "a", "statusCheckRollup": {"state": verdict}}});
                    serde_json::json!({"nodes": [open]})
                } else if value.starts_with("merged-") {
                    serde_json::json!({"nodes": [node(1, value, "MERGED")]})
                } else {
                    serde_json::json!({"nodes": []})
                };
                repository.insert(name.into(), answer);
            }
            self.requests.lock().unwrap().push(format!(
                "{} {}",
                if checks { "checks" } else { "lookup" },
                repository.len()
            ));
            if checks
                && (*self.unreadable.lock().unwrap()
                    || arguments.iter().any(|argument| argument.ends_with("=90")))
                || !checks
                    && arguments
                        .iter()
                        .any(|argument| argument.contains("=stuck-"))
            {
                return Ok(ProcessOutput {
                    success: false,
                    exit_code: Some(1),
                    signal: None,
                    stdout: vec![],
                    stderr: b"HTTP 502".to_vec(),
                });
            }
            let stdout = serde_json::json!({"data": {"repository": repository}});
            Ok(ProcessOutput {
                success: true,
                exit_code: Some(0),
                signal: None,
                stdout: stdout.to_string().into_bytes(),
                stderr: vec![],
            })
        }
    }

    #[test]
    fn checked_out_branches_are_looked_up_in_batches_and_finished_ones_once() {
        let executor = Arc::new(Others::default());
        let gh = GitHubService::new("gh", executor.clone());
        let cancellation = CancellationToken::new();
        let mut checked_out = (0..60)
            .map(|index| {
                (
                    PathBuf::from(format!("/w/{index}")),
                    format!("merged-{index}"),
                    "a".to_owned(),
                )
            })
            .collect::<Vec<_>>();
        for number in 2..8 {
            let branch = format!("open-{number}");
            checked_out.push((format!("/w/{branch}").into(), branch, "a".into()));
        }
        checked_out.push(("/w/none".into(), "none".into(), "a".into()));
        let mut memory = Memory::default();
        let poll = |memory: &mut Memory| {
            let mut snapshot = Snapshot {
                repository: key("me"),
                remotes: vec![key("me")],
                pull_requests: vec![],
                others: BTreeMap::new(),
                read: None,
                others_read: BTreeMap::new(),
                validator: None,
            };
            look_up_others(
                &gh,
                &checked_out,
                memory,
                Freshness::Watched,
                &mut snapshot,
                |_, _| Some(key("me")),
                &cancellation,
            );
            (
                std::mem::take(&mut *executor.requests.lock().unwrap()),
                snapshot,
            )
        };
        // A batch per poll, where each branch was a lookup of its own and
        // four were asked a poll.
        let (requests, snapshot) = poll(&mut memory);
        assert_eq!(requests, ["lookup 50"]);
        assert_eq!(snapshot.others.len(), 50);
        let (requests, snapshot) = poll(&mut memory);
        assert_eq!(requests, ["lookup 17", "checks 6"]);
        assert_eq!(snapshot.others.len(), 66);
        // The open ones are read with each of their checks, together, though
        // their branches' answers say what those come to.
        for number in 2..8 {
            let open = &snapshot.others[&format!("open-{number}")];
            assert_eq!(open.check_summaries().len(), 2);
            // Of its description, only what a card says is kept.
            assert_eq!(open.summary.as_deref(), Some("What it does."));
            assert_eq!(open.body, None);
        }
        // Finished ones stand however long; the open ones and the branch
        // without one are asked again once theirs expire.
        for (at, ..) in memory.others.values_mut() {
            *at = at.checked_sub(OTHERS_MISSING_FOR).unwrap_or(*at);
        }
        let (requests, snapshot) = poll(&mut memory);
        assert_eq!(requests, ["lookup 7", "checks 6"]);
        assert_eq!(snapshot.others.len(), 66);
        assert!(poll(&mut memory).0.is_empty());
    }

    /// Polls `checked_out` once, with `listed` as the listing.
    fn look_up(
        gh: &GitHubService<Others>,
        checked_out: &[(PathBuf, String, String)],
        memory: &mut Memory,
        listed: Vec<PullRequest>,
    ) -> Snapshot {
        look_up_as(gh, checked_out, memory, Freshness::Watched, listed)
    }

    fn look_up_as(
        gh: &GitHubService<Others>,
        checked_out: &[(PathBuf, String, String)],
        memory: &mut Memory,
        freshness: Freshness,
        listed: Vec<PullRequest>,
    ) -> Snapshot {
        let mut snapshot = Snapshot {
            repository: key("me"),
            remotes: vec![key("me")],
            pull_requests: listed,
            others: BTreeMap::new(),
            read: None,
            others_read: BTreeMap::new(),
            validator: None,
        };
        look_up_others(
            gh,
            checked_out,
            memory,
            freshness,
            &mut snapshot,
            |_, _| Some(key("me")),
            &CancellationToken::new(),
        );
        snapshot
    }

    fn checkouts(branches: impl IntoIterator<Item = String>) -> Vec<(PathBuf, String, String)> {
        branches
            .into_iter()
            .map(|branch| (format!("/w/{branch}").into(), branch, "a".to_owned()))
            .collect()
    }

    /// Where a clone's remotes name several repositories, whether a merge went
    /// into a fork decides what may go with its worktree.
    #[test]
    fn a_merged_one_that_does_not_say_where_is_asked_about_once_more() {
        let executor = Arc::new(Others::default());
        let gh = GitHubService::new("gh", executor.clone());
        let requests = || std::mem::take(&mut *executor.requests.lock().unwrap());
        let remote = |name: &str, owner: &str| RemoteRecord {
            name: name.into(),
            fetch_url: Some(format!("https://github.com/{owner}/repo.git")),
            push_url: None,
            gh_resolved: None,
        };
        let several = || vec![remote("origin", "me"), remote("upstream", "acme")];
        let age = |memory: &mut Memory| {
            for (at, ..) in memory.others.values_mut() {
                *at = at.checked_sub(OTHERS_CLOSED_FOR).unwrap();
            }
        };
        let checked_out = checkouts((0..60).map(|index| format!("merged-{index}")));
        let known = |remotes| {
            let mut memory = Memory::default();
            memory.remember_repository(key("me"), remotes);
            for _ in 0..2 {
                look_up(&gh, &checked_out, &mut memory, vec![]);
            }
            requests();
            age(&mut memory);
            memory
        };

        // One repository leaves nothing to ask.
        let mut memory = known(vec![remote("origin", "me")]);
        look_up(&gh, &checked_out, &mut memory, vec![]);
        assert!(requests().is_empty());

        // An older GitHub doesn't say, however often it is asked.
        let mut memory = known(several());
        for expected in [&["lookup 50"] as &[&str], &["lookup 10"], &[]] {
            let snapshot = look_up(&gh, &checked_out, &mut memory, vec![]);
            assert_eq!(snapshot.others.len(), 60);
            assert!(!memory.catching_up(), "nothing waits for these");
            assert_eq!(requests(), expected);
        }
        age(&mut memory);
        look_up(&gh, &checked_out, &mut memory, vec![]);
        assert!(requests().is_empty());

        // Others that are due go first.
        let mut memory = known(several());
        *executor.placed.lock().unwrap() = true;
        let mut crowded = checked_out.clone();
        crowded.extend(checkouts(["open-2".to_owned()]));
        let snapshot = look_up(&gh, &crowded, &mut memory, vec![]);
        assert!(snapshot.others.contains_key("open-2"));
        let placed = |snapshot: &Snapshot| {
            let found = snapshot.others.values();
            found
                .filter(|found| found.base_repository.is_some())
                .count()
        };
        assert_eq!(placed(&snapshot), crate::github::BRANCH_HEAD_BATCH);
        let snapshot = look_up(&gh, &crowded, &mut memory, vec![]);
        assert_eq!(placed(&snapshot), 61);
        age(&mut memory);
        requests();
        look_up(&gh, &checked_out, &mut memory, vec![]);
        assert!(requests().is_empty());

        // It stands though GitHub finds none for the branch any more.
        *executor.placed.lock().unwrap() = false;
        let mut memory = known(several());
        let merged = memory.others.remove("merged-0").unwrap();
        memory.others.insert("none-0".into(), merged);
        for expected in [&["lookup 1"] as &[&str], &[]] {
            let gone = checkouts(["none-0".to_owned()]);
            let snapshot = look_up(&gh, &gone, &mut memory, vec![]);
            assert!(snapshot.others.contains_key("none-0"));
            assert_eq!(requests(), expected);
        }
    }

    /// Lookups of branches without a pull request expire before a project
    /// with hundreds of them has asked about each.
    #[test]
    fn branches_without_a_pull_request_never_keep_a_merged_one_from_its_turn() {
        let gh = GitHubService::new("gh", Arc::new(Others::default()));
        let checked_out = checkouts(
            (0..60)
                .map(|index| format!("none-{index}"))
                .chain(["merged-last".to_owned()]),
        );
        let mut memory = Memory::default();
        assert!(
            look_up(&gh, &checked_out, &mut memory, vec![])
                .others
                .is_empty()
        );
        assert!(memory.catching_up(), "eleven were never asked about");
        for (at, ..) in memory.others.values_mut() {
            *at -= OTHERS_MISSING_FOR;
        }
        let snapshot = look_up(&gh, &checked_out, &mut memory, vec![]);
        assert!(snapshot.others.contains_key("merged-last"));
        assert!(!memory.catching_up(), "the rest were only asked before");
    }

    #[test]
    fn branches_github_never_answers_hold_up_no_other() {
        let gh = GitHubService::new("gh", Arc::new(Others::default()));
        let checked_out = checkouts(
            (0..crate::github::BRANCH_HEAD_BATCH)
                .map(|index| format!("stuck-{index}"))
                .chain(["merged-last".to_owned()]),
        );
        let mut memory = Memory::default();
        let snapshot = look_up(&gh, &checked_out, &mut memory, vec![]);
        assert!(snapshot.others.is_empty());
        assert!(!memory.catching_up(), "GitHub answered nothing");
        let snapshot = look_up(&gh, &checked_out, &mut memory, vec![]);
        assert!(snapshot.others.contains_key("merged-last"));

        // Nor those it was first asked about with.
        let batch = crate::github::BRANCH_HEAD_BATCH;
        let checked_out = checkouts((0..batch).map(|index| match index {
            7 => "stuck-7".to_owned(),
            index => format!("merged-{index}"),
        }));
        let mut memory = Memory::default();
        let mut found = 0;
        for _ in 0..20 {
            found = look_up(&gh, &checked_out, &mut memory, vec![]).others.len();
        }
        assert_eq!(found, batch - 1);
        assert_eq!(memory.unanswered["stuck-7"].2, 1, "asked about alone");
    }

    /// A finished branch stands at the commit that merged, though its name was
    /// used again since.
    #[test]
    fn a_later_pull_request_does_not_undo_what_merged() {
        let gh = GitHubService::new("gh", Arc::new(Others::default()));
        let checked_out = checkouts(["merged-1".to_owned()]);
        let mut memory = Memory::default();
        let snapshot = look_up(&gh, &checked_out, &mut memory, vec![]);
        let merged = snapshot.others["merged-1"].clone();
        let mut later = merged.clone();
        later.number += 1000;
        later.state = crate::github::RemoteValue("OPEN".into());
        later.head_ref_oid = "b".into();
        for _ in 0..2 {
            let snapshot = look_up(&gh, &checked_out, &mut memory, vec![later.clone()]);
            assert_eq!(
                snapshot
                    .for_branch("merged-1", Some("a"))
                    .map(|found| found.number),
                Some(merged.number)
            );
        }
    }

    /// An open pull request stays on its card while its branch waits to be
    /// asked about again, and goes once GitHub has none for it.
    #[test]
    fn what_was_found_stands_until_the_branch_has_its_turn() {
        let gh = GitHubService::new("gh", Arc::new(Others::default()));
        let mut memory = Memory::default();
        let open = checkouts(["open-2".to_owned()]);
        look_up(&gh, &open, &mut memory, vec![]);
        for (at, ..) in memory.others.values_mut() {
            *at -= OTHERS_FOUND_FOR;
        }
        let crowded = checkouts(
            ["open-2".to_owned()]
                .into_iter()
                .chain((0..crate::github::BRANCH_HEAD_BATCH).map(|index| format!("none-{index}"))),
        );
        let snapshot = look_up(&gh, &crowded, &mut memory, vec![]);
        assert!(snapshot.others.contains_key("open-2"));

        let found = memory.others.remove("open-2").unwrap();
        memory.others.insert("none-0".into(), found);
        let gone = look_up(&gh, &checkouts(["none-0".to_owned()]), &mut memory, vec![]);
        assert!(gone.others.is_empty() && gone.others_read.is_empty());
    }

    /// A directory of answers this process shares with others, for this
    /// thread until it is dropped.
    struct SharedAnswers {
        directory: tempfile::TempDir,
        before: Option<PathBuf>,
    }

    impl SharedAnswers {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().join("gh-shared");
            Self {
                directory,
                before: polling::set_test_shared_root(Some(root)),
            }
        }

        /// Makes every branch's answer another window's from `answered`, with
        /// one check in `state` that it read at `checks_at`, in Unix seconds.
        fn answered_elsewhere(&self, answered: u64, state: &str, checks_at: u64) {
            let path = self.directory.path().join("gh-shared/branch-heads.json");
            let mut cache: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            for entry in cache["entries"].as_object_mut().unwrap().values_mut() {
                entry["recorded_at"] = answered.into();
                // As long as an open one's answer is shared.
                entry["expires_at"] = (answered + 5 * 60).into();
                let found = &mut entry["pull_request"];
                found["statusCheckState"] = state.into();
                found["statusCheckRollup"] = serde_json::json!([
                    {"__typename": "StatusContext", "context": "b", "state": state},
                ]);
                found["checksReadAt"] = (checks_at * 1000).into();
            }
            std::fs::write(&path, cache.to_string()).unwrap();
        }
    }

    impl Drop for SharedAnswers {
        fn drop(&mut self) {
            polling::set_test_shared_root(self.before.take());
        }
    }

    /// Another process's answer for a branch can have checks from an earlier
    /// read of its own. They count as that old, and aren't asked for on every
    /// poll because of it.
    #[test]
    fn a_shared_answers_checks_are_as_old_as_their_own_read() {
        let shared = SharedAnswers::new();
        let executor = Arc::new(Others::default());
        let gh = GitHubService::new("gh", executor.clone());
        let checked_out = checkouts(["open-2".to_owned()]);
        look_up(&gh, &checked_out, &mut Memory::default(), vec![]);
        // Another window's listing, a minute old, with checks it had read
        // nine minutes before.
        let answered = polling::now() - 60;
        let checks_at = answered - 9 * 60;
        shared.answered_elsewhere(answered, "FAILURE", checks_at);
        executor.requests.lock().unwrap().clear();

        let mut memory = Memory::default();
        for _ in 0..3 {
            let snapshot = look_up(&gh, &checked_out, &mut memory, vec![]);
            let shown = snapshot.to_work(&snapshot.others["open-2"], false);
            let read = shown.read.unwrap();
            assert_eq!(read.at_unix_ms, answered * 1000);
            assert_eq!(read.checks_at_unix_ms, checks_at * 1000);
        }
        assert!(executor.requests.lock().unwrap().is_empty());
    }

    /// It stands for as long as if this process had asked when the other did.
    #[test]
    fn a_shared_answer_expires_by_when_it_was_given() {
        let shared = SharedAnswers::new();
        let executor = Arc::new(Others::default());
        let gh = GitHubService::new("gh", executor.clone());
        let checked_out = checkouts(["open-2".to_owned()]);
        look_up(&gh, &checked_out, &mut Memory::default(), vec![]);
        let age = Duration::from_secs(4 * 60);
        let now = polling::now();
        let answered = now - age.as_secs();
        shared.answered_elsewhere(answered, "FAILURE", answered);
        executor.requests.lock().unwrap().clear();
        let mut memory = Memory::default();
        look_up(&gh, &checked_out, &mut memory, vec![]);
        assert!(executor.requests.lock().unwrap().is_empty());

        // Its fifteen minutes are over eleven after this process took it.
        for (at, ..) in memory.others.values_mut() {
            *at = at.checked_sub(OTHERS_FOUND_FOR - age).unwrap();
        }
        let expired = now - OTHERS_FOUND_FOR.as_secs();
        shared.answered_elsewhere(expired, "FAILURE", expired);
        look_up(&gh, &checked_out, &mut memory, vec![]);
        let requests = executor.requests.lock().unwrap();
        assert_eq!(requests.first().map(String::as_str), Some("lookup 1"));
    }

    /// The board calls checks unread once they are eight minutes old, while a
    /// branch's answer stands for fifteen.
    #[test]
    fn checks_the_next_step_turns_on_are_read_again_before_they_are_too_old() {
        let shared = SharedAnswers::new();
        let executor = Arc::new(Others::default());
        *executor.verdict.lock().unwrap() = Some("SUCCESS");
        let gh = GitHubService::new("gh", executor.clone());
        let checked_out = checkouts((2..14).map(|number| format!("open-{number}")));
        look_up(&gh, &checked_out, &mut Memory::default(), vec![]);
        let answered = polling::now() - 60;
        shared.answered_elsewhere(answered, "SUCCESS", answered - 9 * 60);
        let requests = || std::mem::take(&mut *executor.requests.lock().unwrap());
        requests();
        let old = |snapshot: &Snapshot| {
            let now = crate::host::work::now_unix_ms();
            aging_checks(snapshot, now, OTHERS_CHECKS_STAND_FOR_MS)
        };

        // Nobody would see them.
        let mut memory = Memory::default();
        let unwatched = Freshness::Unwatched;
        let snapshot = look_up_as(&gh, &checked_out, &mut memory, unwatched, vec![]);
        assert_eq!(old(&snapshot).len(), 12);
        assert!(requests().is_empty());

        // A batch a poll, each once.
        for (expected, left) in [(vec!["checks 10"], 2), (vec!["checks 2"], 0), (vec![], 0)] {
            let snapshot = look_up(&gh, &checked_out, &mut memory, vec![]);
            assert_eq!(requests(), expected);
            assert_eq!(old(&snapshot).len(), left);
        }

        // One that can't be read waits as any other does. Those reads were
        // shared too.
        shared.answered_elsewhere(answered, "SUCCESS", answered - 9 * 60);
        *executor.unreadable.lock().unwrap() = true;
        let one = &checked_out[..1];
        let mut memory = Memory::default();
        let mut poll = || {
            look_up(&gh, one, &mut memory, vec![]);
            for at in memory.unread.values_mut() {
                *at = at.checked_sub(OTHERS_UNREAD_FOR / 2).unwrap();
            }
            requests()
        };
        assert_eq!(poll(), ["checks 1"]);
        assert!(poll().is_empty());
        assert_eq!(poll(), ["checks 1"]);
    }

    /// Makes the checks held for `branch` that much older, and says when they
    /// then were read.
    fn age_checks(memory: &mut Memory, branch: &str, minutes: u64) -> u64 {
        let (.., found) = memory.others.get_mut(branch).unwrap();
        let read = found.as_mut().unwrap().1.as_mut().unwrap();
        read.checks_at_unix_ms -= minutes * 60 * 1000;
        read.checks_at_unix_ms
    }

    /// Those read a little apart would otherwise each cost a request of their
    /// own every few minutes.
    #[test]
    fn checks_read_again_take_along_the_next_oldest() {
        let _shared = SharedAnswers::new();
        let executor = Arc::new(Others::default());
        *executor.verdict.lock().unwrap() = Some("SUCCESS");
        let gh = GitHubService::new("gh", executor.clone());
        let checked_out = checkouts((2..5).map(|number| format!("open-{number}")));
        let mut memory = Memory::default();
        let poll = |memory: &mut Memory| {
            let snapshot = look_up(&gh, &checked_out, memory, vec![]);
            let requests = std::mem::take(&mut *executor.requests.lock().unwrap());
            (requests, snapshot)
        };
        assert_eq!(poll(&mut memory).0, ["lookup 3", "checks 3"]);
        // None is due yet.
        let halfway = age_checks(&mut memory, "open-3", 4);
        let lately = age_checks(&mut memory, "open-4", 1);
        assert!(poll(&mut memory).0.is_empty());
        age_checks(&mut memory, "open-2", 7);
        let (requests, snapshot) = poll(&mut memory);
        assert_eq!(requests, ["checks 2"]);
        let read_at = |branch: &str| snapshot.others_read[branch].checks_at_unix_ms;
        assert!(read_at("open-2") > halfway && read_at("open-3") > halfway);
        assert_eq!(read_at("open-4"), lately);
        assert!(poll(&mut memory).0.is_empty());
    }

    /// One that wasn't due and can't be read holds up none that is.
    #[test]
    fn a_failed_read_is_blamed_on_those_it_took_along() {
        let shared = SharedAnswers::new();
        let executor = Arc::new(Others::default());
        *executor.verdict.lock().unwrap() = Some("SUCCESS");
        let gh = GitHubService::new("gh", executor.clone());
        let poll = |memory: &mut Memory, checked_out: &[(PathBuf, String, String)]| {
            look_up(&gh, checked_out, memory, vec![]);
            std::mem::take(&mut *executor.requests.lock().unwrap())
        };
        // Another window has just read the checks of each.
        let read_elsewhere = |checked_out: &[(PathBuf, String, String)]| {
            poll(&mut Memory::default(), checked_out);
            let now = polling::now();
            shared.answered_elsewhere(now, "SUCCESS", now);
            let mut memory = Memory::default();
            assert!(poll(&mut memory, checked_out).is_empty());
            memory
        };

        let some = checkouts([2, 3, 90].map(|number| format!("open-{number}")));
        let mut memory = read_elsewhere(&some);
        age_checks(&mut memory, "open-2", 7);
        age_checks(&mut memory, "open-90", 4);
        assert_eq!(poll(&mut memory, &some), ["checks 2"]);
        assert_eq!(poll(&mut memory, &some), ["checks 1"]);
        assert!(poll(&mut memory, &some).is_empty());
        // Nor does it fail the next.
        age_checks(&mut memory, "open-2", 7);
        age_checks(&mut memory, "open-3", 4);
        assert_eq!(poll(&mut memory, &some), ["checks 2"]);
        assert_eq!(memory.unread.keys().copied().collect::<Vec<_>>(), [90]);

        // While GitHub answers nothing, one more goes out, however many could
        // be taken along, and then none until the wait is over.
        let many = checkouts((2..22).map(|number| format!("open-{number}")));
        let mut memory = read_elsewhere(&many);
        age_checks(&mut memory, "open-2", 7);
        for number in 3..22 {
            age_checks(&mut memory, &format!("open-{number}"), 4);
        }
        *executor.unreadable.lock().unwrap() = true;
        assert_eq!(poll(&mut memory, &many), ["checks 10"]);
        assert_eq!(poll(&mut memory, &many), ["checks 1"]);
        for _ in 0..3 {
            assert!(poll(&mut memory, &many).is_empty());
        }
    }

    /// Another window's answer can be from before this process last read the
    /// checks, which a branch's answer outlives.
    #[test]
    fn a_shared_answer_leaves_checks_read_after_it() {
        let shared = SharedAnswers::new();
        let executor = Arc::new(Others::default());
        *executor.verdict.lock().unwrap() = Some("SUCCESS");
        let gh = GitHubService::new("gh", executor.clone());
        let checked_out = checkouts(["open-2".to_owned()]);
        let mut memory = Memory::default();
        let before = look_up(&gh, &checked_out, &mut memory, vec![]);
        let answered = polling::now() - 4 * 60;
        shared.answered_elsewhere(answered, "FAILURE", answered);
        for (at, ..) in memory.others.values_mut() {
            *at = at.checked_sub(OTHERS_FOUND_FOR).unwrap();
        }
        executor.requests.lock().unwrap().clear();
        let after = look_up(&gh, &checked_out, &mut memory, vec![]);
        assert!(executor.requests.lock().unwrap().is_empty());
        let shown = after.to_work(&after.others["open-2"], false);
        let read = shown.read.unwrap();
        assert_eq!(read.at_unix_ms, answered * 1000);
        assert_eq!(
            read.checks_at_unix_ms,
            before.others_read["open-2"].checks_at_unix_ms
        );
        assert_eq!(
            after.others["open-2"].check_outcome(),
            Some(crate::work::CheckOutcome::Passing)
        );
    }

    /// Reading its checks again doesn't start over asking whether it merges.
    #[test]
    fn checks_read_again_leave_a_merge_github_never_answers() {
        let _shared = SharedAnswers::new();
        let executor = Arc::new(Others::default());
        *executor.verdict.lock().unwrap() = Some("SUCCESS");
        *executor.mergeable.lock().unwrap() = Some("UNKNOWN");
        let gh = GitHubService::new("gh", executor.clone());
        let checked_out = checkouts(["open-2".to_owned()]);
        let mut memory = Memory::default();
        let polls = |memory: &mut Memory| {
            for _ in 0..6 {
                look_up(&gh, &checked_out, memory, vec![]);
                for (at, _) in memory.unsettled.values_mut() {
                    *at = at.checked_sub(OTHERS_MERGE_KNOWN_AFTER).unwrap();
                }
            }
            std::mem::take(&mut *executor.requests.lock().unwrap())
        };
        assert_eq!(
            polls(&mut memory),
            ["lookup 1", "checks 1", "checks 1", "checks 1", "checks 1"]
        );
        let (.., found) = memory.others.get_mut("open-2").unwrap();
        let read = found.as_mut().unwrap().1.as_mut().unwrap();
        read.checks_at_unix_ms -= FRESH_FOR_MS;
        assert_eq!(polls(&mut memory), ["checks 1"]);
    }

    /// What someone merged, reopened or opened since shows on a refresh,
    /// however lately its branch was asked about, and an open one's branch
    /// isn't kept waiting by any number without a pull request.
    #[test]
    fn a_refresh_asks_again_about_all_but_what_merged() {
        let executor = Arc::new(Others::default());
        let gh = GitHubService::new("gh", executor.clone());
        let batch = crate::github::BRANCH_HEAD_BATCH;
        let checked_out = checkouts(
            (0..batch)
                .map(|index| format!("none-{index}"))
                .chain(["merged-1".to_owned()]),
        );
        let mut memory = Memory::default();
        for _ in 0..2 {
            look_up(&gh, &checked_out, &mut memory, vec![]);
        }
        // It was still open when it was asked about.
        let (.., found) = memory.others.get_mut("merged-1").unwrap();
        found.as_mut().unwrap().0.state = RemoteValue("OPEN".into());
        let state = |snapshot: Snapshot| snapshot.others["merged-1"].state.0.clone();
        assert_eq!(
            state(look_up(&gh, &checked_out, &mut memory, vec![])),
            "OPEN"
        );
        executor.requests.lock().unwrap().clear();
        let refresh = |memory: &mut Memory, branches: &[(PathBuf, String, String)]| {
            let snapshot = look_up_as(&gh, branches, memory, Freshness::Fresh, vec![]);
            let requests = std::mem::take(&mut *executor.requests.lock().unwrap());
            (snapshot, requests)
        };
        let (snapshot, requests) = refresh(&mut memory, &checked_out);
        assert_eq!(state(snapshot), "MERGED");
        assert_eq!(requests, [format!("lookup {batch}")]);

        let merged = checkouts(["merged-1".to_owned()]);
        assert!(refresh(&mut memory, &merged).1.is_empty());

        // Neither one that was closed, nor none at all, stands.
        for closed in [true, false] {
            let open = checkouts(["open-2".to_owned()]);
            let mut memory = Memory::default();
            look_up(&gh, &open, &mut memory, vec![]);
            let (.., found) = memory.others.get_mut("open-2").unwrap();
            if closed {
                found.as_mut().unwrap().0.state = RemoteValue("CLOSED".into());
            } else {
                *found = None;
            }
            let (snapshot, _) = refresh(&mut memory, &open);
            assert_eq!(snapshot.others["open-2"].state.0, "OPEN");
        }
    }

    #[test]
    fn a_branch_github_keeps_failing_on_does_not_take_every_refresh() {
        let gh = GitHubService::new("gh", Arc::new(Others::default()));
        let mut open = look_up(
            &gh,
            &checkouts(["open-2".to_owned()]),
            &mut Memory::default(),
            vec![],
        );
        let shown = open.others.remove("open-2").unwrap();
        let checked_out = checkouts(["stuck-1", "merged-1"].map(str::to_owned));
        let mut memory = Memory::default();
        memory.others.insert(
            "stuck-1".into(),
            (Instant::now(), "a".into(), Some((shown, None))),
        );
        let mut refresh = || look_up_as(&gh, &checked_out, &mut memory, Freshness::Fresh, vec![]);
        // Together, then the one that fails alone, then the other.
        for _ in 0..2 {
            assert!(!refresh().others.contains_key("merged-1"));
        }
        let snapshot = refresh();
        assert_eq!(snapshot.others["merged-1"].state.0, "MERGED");
        assert_eq!(snapshot.others["stuck-1"].state.0, "OPEN");
    }

    #[test]
    fn an_outage_ends_the_quick_polls() {
        let mut memory = Memory {
            catching_up: true,
            ..Memory::default()
        };
        let target = Target {
            repository: "/nonexistent".into(),
            root: None,
            checked_out: Vec::new(),
        };
        let outcome = poll(
            &target,
            &mut memory,
            Freshness::Unwatched,
            &CancellationToken::new(),
        );
        assert!(matches!(outcome, Outcome::Failed(_)), "{outcome:?}");
        assert!(!memory.catching_up());
    }

    #[test]
    fn a_merged_branch_is_not_asked_about_again_after_a_restart_or_leaving_the_listing() {
        let executor = Arc::new(Others::default());
        let gh = GitHubService::new("gh", executor.clone());
        let checked_out = checkouts(["merged-1".to_owned(), "open-2".to_owned()]);
        let mut memory = Memory::default();
        let snapshot = look_up(&gh, &checked_out, &mut memory, vec![]);
        assert_eq!(snapshot.others.len(), 2);

        let restored: Snapshot =
            serde_json::from_str(&serde_json::to_string(&snapshot).unwrap()).unwrap();
        let mut restarted = Memory::default();
        restarted.restore_merged(&restored);
        restarted.remember_repository(key("me"), vec![]);
        executor.requests.lock().unwrap().clear();
        let again = look_up(&gh, &checked_out, &mut restarted, vec![]);
        assert_eq!(again.others.len(), 2);
        assert_eq!(executor.requests.lock().unwrap()[0], "lookup 1");
        // The listing it was in may have moved on while the daemon was down.
        let mut listed = restored.clone();
        listed.pull_requests = std::mem::take(&mut listed.others).into_values().collect();
        let mut restarted_from_listing = Memory::default();
        restarted_from_listing.restore_merged(&listed);
        assert_eq!(
            restarted_from_listing.others.keys().collect::<Vec<_>>(),
            ["merged-1"]
        );
        // At another commit, what merged says nothing of it.
        let mut moved = checked_out.clone();
        moved[0].2 = "b".into();
        executor.requests.lock().unwrap().clear();
        look_up(&gh, &moved, &mut restarted, vec![]);
        assert_eq!(*executor.requests.lock().unwrap(), ["lookup 1"]);

        // What was restored for another repository is dropped.
        let mut elsewhere = Memory::default();
        elsewhere.restore_merged(&restored);
        elsewhere.remember_repository(key("other"), vec![]);
        assert!(elsewhere.others.is_empty());

        // Listed as merged, then pushed out of the listing by newer ones.
        let mut memory = Memory::default();
        let merged = pull_request(1, "merged-1", "a", "MERGED", "2026-10-01T00:00:00Z");
        executor.requests.lock().unwrap().clear();
        look_up(&gh, &checked_out[..1], &mut memory, vec![merged]);
        let later = look_up(&gh, &checked_out[..1], &mut memory, vec![]);
        assert!(later.others.contains_key("merged-1"));
        assert!(executor.requests.lock().unwrap().is_empty());
    }

    /// One pull request GitHub can't list the checks of keeps no other's from
    /// being listed, and is not asked about every poll.
    #[test]
    fn checks_that_cannot_be_read_hold_up_no_others() {
        let executor = Arc::new(Others::default());
        let gh = GitHubService::new("gh", executor.clone());
        let checked_out = [2, 3, 90].map(|number| {
            let branch = format!("open-{number}");
            (
                PathBuf::from(format!("/w/{branch}")),
                branch,
                "a".to_owned(),
            )
        });
        let mut memory = Memory::default();
        let mut poll = |waited: bool| {
            if waited {
                for at in memory.unread.values_mut() {
                    *at -= OTHERS_UNREAD_FOR;
                }
            }
            let mut snapshot = Snapshot {
                repository: key("me"),
                remotes: vec![key("me")],
                pull_requests: vec![],
                others: BTreeMap::new(),
                read: None,
                others_read: BTreeMap::new(),
                validator: None,
            };
            look_up_others(
                &gh,
                &checked_out,
                &mut memory,
                Freshness::Watched,
                &mut snapshot,
                |_, _| Some(key("me")),
                &CancellationToken::new(),
            );
            let counts = [2, 3, 90].map(|number| {
                snapshot.others[&format!("open-{number}")]
                    .check_summaries()
                    .len()
            });
            (
                std::mem::take(&mut *executor.requests.lock().unwrap()),
                counts,
            )
        };
        // Each still shows what its checks come to.
        assert_eq!(
            poll(false),
            (vec!["lookup 3".into(), "checks 3".into()], [1, 1, 1])
        );
        assert_eq!(poll(false), (vec![], [1, 1, 1]));
        assert_eq!(poll(true), (vec!["checks 1".into()], [2, 1, 1]));
        assert_eq!(poll(true), (vec!["checks 1".into()], [2, 2, 1]));
        assert_eq!(poll(true), (vec!["checks 1".into()], [2, 2, 1]));
        assert_eq!(poll(false), (vec![], [2, 2, 1]));
    }

    /// Reading someone else's pull request is what sets GitHub to work out
    /// whether it conflicts, so later polls ask a few times more rather than
    /// leaving that unsaid for as long as the lookup stands.
    #[test]
    fn a_merge_of_someone_elses_is_asked_about_again_a_few_times() {
        let executor = Arc::new(Others::default());
        let gh = GitHubService::new("gh", executor.clone());
        let mut memory = Memory::default();
        let poll = |memory: &mut Memory, head: &str| {
            let mut snapshot = Snapshot {
                repository: key("me"),
                remotes: vec![key("me")],
                pull_requests: vec![],
                others: BTreeMap::new(),
                read: None,
                others_read: BTreeMap::new(),
                validator: None,
            };
            look_up_others(
                &gh,
                &[("/w/open-2".into(), "open-2".into(), head.into())],
                memory,
                Freshness::Watched,
                &mut snapshot,
                |_, _| Some(key("me")),
                &CancellationToken::new(),
            );
            let shown = snapshot.others["open-2"].to_work(true);
            (
                std::mem::take(&mut *executor.requests.lock().unwrap()),
                shown.mergeable,
                shown.awaits_merge_answer(),
            )
        };
        let says = |mergeable| *executor.mergeable.lock().unwrap() = Some(mergeable);
        let expire = |memory: &mut Memory| {
            for (at, ..) in memory.others.values_mut() {
                *at = at.checked_sub(OTHERS_FOUND_FOR).unwrap();
            }
        };
        let wait = |memory: &mut Memory| {
            for (at, _) in memory.unsettled.values_mut() {
                *at = at.checked_sub(OTHERS_MERGE_KNOWN_AFTER).unwrap();
            }
        };
        let both = || vec!["lookup 1".to_owned(), "checks 1".into()];
        let once = || vec!["checks 1".to_owned()];

        says("UNKNOWN");
        assert_eq!(poll(&mut memory, "a"), (both(), None, true));
        // A refresh before GitHub can know asks nothing.
        assert_eq!(poll(&mut memory, "a"), (vec![], None, true));
        wait(&mut memory);
        // Nor does one that fails, which waits as any that went unread.
        *executor.unreadable.lock().unwrap() = true;
        assert_eq!(poll(&mut memory, "a"), (once(), None, true));
        *executor.unreadable.lock().unwrap() = false;
        says("CONFLICTING");
        assert_eq!(poll(&mut memory, "a"), (vec![], None, true));
        for at in memory.unread.values_mut() {
            *at -= OTHERS_UNREAD_FOR;
        }
        assert_eq!(poll(&mut memory, "a"), (once(), Some(false), false));
        assert_eq!(poll(&mut memory, "a"), (vec![], Some(false), false));

        // Its last answer stands while GitHub works it out again, which it
        // does once the base moves.
        says("UNKNOWN");
        expire(&mut memory);
        assert_eq!(poll(&mut memory, "a"), (both(), Some(false), false));
        says("MERGEABLE");
        wait(&mut memory);
        assert_eq!(poll(&mut memory, "a"), (once(), Some(true), false));

        // GitHub can take longer than until the next poll.
        memory = Memory::default();
        says("UNKNOWN");
        assert_eq!(poll(&mut memory, "a"), (both(), None, true));
        wait(&mut memory);
        assert_eq!(poll(&mut memory, "a"), (once(), None, true));
        says("CONFLICTING");
        wait(&mut memory);
        assert_eq!(poll(&mut memory, "a"), (once(), Some(false), false));

        // One that never comes costs a few requests for as long as the lookup
        // stands, and says that it is awaited.
        memory = Memory::default();
        says("UNKNOWN");
        let asked = (0..30)
            .flat_map(|_| {
                wait(&mut memory);
                let (requests, merges, awaited) = poll(&mut memory, "a");
                assert_eq!((merges, awaited), (None, true));
                requests
            })
            .collect::<Vec<_>>();
        assert_eq!(asked, [both(), once(), once(), once()].concat());

        // One GitHub answers at once is asked about no more.
        says("MERGEABLE");
        expire(&mut memory);
        assert_eq!(poll(&mut memory, "a"), (both(), Some(true), false));
        assert_eq!(poll(&mut memory, "a"), (vec![], Some(true), false));
    }

    /// Asking again about merges holds up no pull request's first full read.
    #[test]
    fn a_first_read_goes_before_asking_about_merges_again() {
        let executor = Arc::new(Others::default());
        *executor.mergeable.lock().unwrap() = Some("UNKNOWN");
        let gh = GitHubService::new("gh", executor.clone());
        let checked_out = (2..17)
            .map(|number| {
                let branch = format!("open-{number}");
                (format!("/w/{branch}").into(), branch, "a".to_owned())
            })
            .collect::<Vec<_>>();
        let mut memory = Memory::default();
        let mut poll = || {
            for (at, _) in memory.unsettled.values_mut() {
                *at = at.checked_sub(OTHERS_MERGE_KNOWN_AFTER).unwrap();
            }
            let mut snapshot = Snapshot {
                repository: key("me"),
                remotes: vec![key("me")],
                pull_requests: vec![],
                others: BTreeMap::new(),
                read: None,
                others_read: BTreeMap::new(),
                validator: None,
            };
            look_up_others(
                &gh,
                &checked_out,
                &mut memory,
                Freshness::Watched,
                &mut snapshot,
                |_, _| Some(key("me")),
                &CancellationToken::new(),
            );
            let listed = snapshot
                .others
                .values()
                .filter(|found| !lacks_checks(found))
                .count();
            (
                std::mem::take(&mut *executor.requests.lock().unwrap()).join(", "),
                listed,
            )
        };
        assert_eq!(poll(), ("lookup 15, checks 10".into(), 10));
        // The last five, and five of the ten to ask about again.
        assert_eq!(poll(), ("checks 10".into(), 15));
        // Each of the fifteen is asked about three times.
        for _ in 0..4 {
            assert_eq!(poll(), ("checks 10".into(), 15));
        }
        assert_eq!(poll(), (String::new(), 15));
    }

    #[test]
    fn a_branch_takes_its_exact_commit_then_an_open_pull_request() {
        let snapshot = Snapshot {
            repository: key("me"),
            remotes: vec![key("me")],
            pull_requests: vec![
                pull_request(3, "feature", "c", "OPEN", "2026-10-03T00:00:00Z"),
                pull_request(2, "feature", "b", "MERGED", "2026-10-02T00:00:00Z"),
                pull_request(1, "elsewhere", "a", "CLOSED", "2026-10-01T00:00:00Z"),
            ],
            others: BTreeMap::new(),
            read: None,
            others_read: BTreeMap::new(),
            validator: None,
        };
        assert_eq!(snapshot.for_branch("feature", Some("b")).unwrap().number, 2);
        assert_eq!(snapshot.for_branch("feature", Some("z")).unwrap().number, 3);
        assert_eq!(snapshot.for_branch("elsewhere", None).unwrap().number, 1);
        assert!(snapshot.for_branch("missing", None).is_none());
        let hints = snapshot.hints();
        assert_eq!(
            hints.branches,
            BTreeSet::from(["elsewhere".to_owned(), "feature".to_owned()])
        );
        assert_eq!(
            hints.merged,
            BTreeMap::from([("feature".to_owned(), BTreeSet::from(["b".to_owned()]))])
        );
        assert_eq!(
            hints.open,
            BTreeMap::from([(
                "feature".to_owned(),
                BTreeMap::from([("c".to_owned(), key("me"))])
            )])
        );

        let fork = Snapshot {
            remotes: vec![key("someone")],
            ..snapshot
        };
        assert!(
            fork.for_branch("feature", Some("b")).is_none(),
            "a same-named branch from an unrelated repository is not this one"
        );
        assert_eq!(
            fork.hints(),
            ForgeHints::default(),
            "nor does the scan measure it for one"
        );
    }

    #[test]
    fn open_listing_entries_replace_their_plain_ones_and_extend_the_list() {
        let mut reviewed = pull_request(2, "b", "b", "OPEN", "2026-10-02T00:00:00Z");
        reviewed.review_decision = Some(RemoteValue("APPROVED".into()));
        let merged = merge(
            vec![
                pull_request(2, "b", "b", "OPEN", "2026-10-02T00:00:00Z"),
                pull_request(1, "a", "a", "MERGED", "2026-10-01T00:00:00Z"),
            ],
            vec![
                reviewed.clone(),
                pull_request(9, "old", "o", "OPEN", "2025-01-01T00:00:00Z"),
            ],
        );
        assert_eq!(
            merged.iter().map(|pr| pr.number).collect::<Vec<_>>(),
            [2, 1, 9]
        );
        assert_eq!(merged[0], reviewed);
    }

    /// A forge answering the probe and the authored listing, counting each.
    /// The probe sees `updated` at once; the listing's search sees it unless
    /// it lags.
    struct Forge {
        etag: std::sync::Mutex<String>,
        updated: std::sync::Mutex<String>,
        lagging: std::sync::atomic::AtomicBool,
        pending: std::sync::atomic::AtomicBool,
        /// Whether the pull request merges, as GitHub puts it.
        mergeable: std::sync::Mutex<&'static str>,
        /// How the probe fails, if it does: a status line.
        probe_fails: std::sync::Mutex<Option<&'static str>>,
        listing_fails: std::sync::atomic::AtomicBool,
        /// What gh prints and what it says when a comparison is to fail.
        comparison_fails: Mutex<Option<(&'static str, &'static str)>>,
        cancel_after_listing: std::sync::atomic::AtomicBool,
        check_page_fails: std::sync::atomic::AtomicBool,
        listing_failed_at: std::sync::Mutex<Option<Instant>>,
        /// When the listing's GraphQL quota resets, while it is spent.
        graphql_exhausted_until: std::sync::Mutex<Option<u64>>,
        listed: std::sync::Mutex<String>,
        calls: std::sync::Mutex<Vec<&'static str>>,
    }

    const FIRST: &str = "2026-01-01T00:00:00Z";
    const SECOND: &str = "2026-01-02T00:00:00Z";
    const THIRD: &str = "2026-01-03T00:00:00Z";

    impl Forge {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                etag: std::sync::Mutex::new("W/\"1\"".into()),
                updated: std::sync::Mutex::new(FIRST.into()),
                lagging: false.into(),
                pending: false.into(),
                mergeable: std::sync::Mutex::new("MERGEABLE"),
                probe_fails: Default::default(),
                listing_fails: false.into(),
                comparison_fails: Mutex::default(),
                cancel_after_listing: false.into(),
                check_page_fails: false.into(),
                listing_failed_at: Default::default(),
                graphql_exhausted_until: Default::default(),
                listed: std::sync::Mutex::new(FIRST.into()),
                calls: Default::default(),
            })
        }

        fn take(&self) -> Vec<&'static str> {
            std::mem::take(&mut self.calls.lock().unwrap())
        }

        /// The pull request changes: GitHub dates it and its validator moves.
        fn change(&self, updated: &str, etag: &str) {
            *self.updated.lock().unwrap() = updated.into();
            *self.etag.lock().unwrap() = etag.into();
        }
    }

    impl ProcessExecutor for Forge {
        fn execute(
            &self,
            command: &CommandSpec,
            cancellation: &CancellationToken,
        ) -> Result<ProcessOutput, ProcessFailure> {
            use std::sync::atomic::Ordering;
            let arguments = command
                .arguments
                .iter()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            let output = |success, stdout: String| {
                Ok(ProcessOutput {
                    success,
                    exit_code: Some(if success { 0 } else { 1 }),
                    signal: None,
                    stdout: stdout.into_bytes(),
                    stderr: vec![],
                })
            };
            if arguments
                .iter()
                .any(|argument| argument.starts_with("query=query CagentsPullRequestChecks("))
            {
                self.calls.lock().unwrap().push("check page");
                return output(false, "HTTP/2.0 502 Bad Gateway\r\n\r\n".into());
            }
            if arguments.iter().any(|argument| argument == "graphql") {
                let asks = |operation: &str| {
                    arguments
                        .iter()
                        .any(|argument| argument.starts_with(&format!("query=query {operation}(")))
                };
                let compares = asks("CagentsAuthoredSummaries");
                let lists_moved = asks("CagentsAuthoredChecks");
                self.calls.lock().unwrap().push(if compares {
                    "comparison"
                } else if lists_moved {
                    "checks"
                } else {
                    "listing"
                });
                if compares && let Some((printed, said)) = *self.comparison_fails.lock().unwrap() {
                    let mut failed = output(false, printed.into())?;
                    failed.stderr = said.into();
                    return Ok(failed);
                }
                if self.listing_fails.load(Ordering::SeqCst) {
                    *self.listing_failed_at.lock().unwrap() = Some(Instant::now());
                    return output(false, "HTTP/2.0 502 Bad Gateway\r\n\r\n".into()).map(
                        |mut failed: ProcessOutput| {
                            failed.stderr = b"\ngh: HTTP 502 for gho_secret\nmore".to_vec();
                            failed
                        },
                    );
                }
                if let Some(reset) = *self.graphql_exhausted_until.lock().unwrap() {
                    return output(
                        false,
                        format!(
                            "HTTP/2.0 200 OK\r\nX-RateLimit-Remaining: 0\r\nX-RateLimit-Resource: graphql\r\nX-RateLimit-Reset: {reset}\r\n\r\n{{\"errors\":[{{\"type\":\"RATE_LIMITED\",\"message\":\"API rate limit exceeded\"}}]}}"
                        ),
                    );
                }
                if !self.lagging.load(Ordering::SeqCst) {
                    *self.listed.lock().unwrap() = self.updated.lock().unwrap().clone();
                }
                let checks = if self.pending.load(Ordering::SeqCst) {
                    "IN_PROGRESS"
                } else {
                    "COMPLETED"
                };
                let listed = self.listed.lock().unwrap().clone();
                let mut open =
                    serde_json::to_value(pull_request(1, "feature", "a", "OPEN", &listed)).unwrap();
                open["mergeable"] = (*self.mergeable.lock().unwrap()).into();
                let mut contexts = serde_json::json!({"nodes": [
                    {"__typename": "CheckRun", "name": "ci", "status": checks, "conclusion": "SUCCESS"}
                ]});
                let cancel = self.cancel_after_listing.load(Ordering::SeqCst);
                let page_fails = self.check_page_fails.load(Ordering::SeqCst);
                if cancel || page_fails {
                    contexts["totalCount"] = 101.into();
                    contexts["pageInfo"] =
                        serde_json::json!({"hasNextPage": true, "endCursor": "remaining-checks"});
                }
                if cancel {
                    cancellation.cancel();
                }
                let mut rollup = serde_json::json!({"contexts": contexts});
                if page_fails {
                    rollup["state"] = "PENDING".into();
                }
                if compares {
                    let state = if checks == "COMPLETED" {
                        "SUCCESS"
                    } else {
                        checks
                    };
                    let counts = serde_json::json!([
                        {"state": state, "count": 1}, {"state": "FAILURE", "count": 0},
                    ]);
                    rollup["contexts"] = serde_json::json!({
                        "totalCount": rollup["contexts"].get("totalCount").cloned().unwrap_or(1.into()),
                        "checkRunCountsByState": counts,
                        "statusContextCountsByState": [],
                    });
                }
                open["commits"] = serde_json::json!({"nodes": [
                    {"commit": {"statusCheckRollup": rollup}}
                ]});
                if lists_moved {
                    let body = serde_json::json!({"data": {"repository": {"p0": open}}});
                    return output(true, format!("HTTP/2.0 200 OK\r\n\r\n{body}"));
                }
                let body = serde_json::json!({"data": {
                    "viewer": {"login": "me"},
                    "open": {"nodes": [open], "pageInfo": {"hasNextPage": false, "endCursor": null}},
                    "all": {"nodes": []},
                }});
                return output(true, format!("HTTP/2.0 200 OK\r\n\r\n{body}"));
            }
            self.calls.lock().unwrap().push("probe");
            assert!(
                arguments
                    .last()
                    .is_some_and(|path| path.starts_with("repos/me/repo/issues?creator=me&"))
            );
            if let Some(status) = *self.probe_fails.lock().unwrap() {
                return output(false, format!("HTTP/2.0 {status}\r\n\r\n{{}}"));
            }
            let etag = self.etag.lock().unwrap().clone();
            if arguments.contains(&format!("If-None-Match: {etag}")) {
                return output(false, "HTTP/2.0 304 Not Modified\r\n\r\n".into());
            }
            let newest = serde_json::json!([{
                "number": 1,
                "updated_at": *self.updated.lock().unwrap(),
                "pull_request": {"url": "https://api.github.com/repos/me/repo/pulls/1"},
            }]);
            output(
                true,
                // GitHub's clock, just after the second change.
                format!(
                    "HTTP/2.0 200 OK\r\nDate: Fri, 02 Jan 2026 00:00:30 GMT\r\nEtag: {etag}\r\n\r\n{newest}"
                ),
            )
        }
    }

    #[test]
    fn cancelled_listing_is_discarded() {
        let forge = Forge::new();
        forge
            .cancel_after_listing
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let gh = GitHubService::new("gh", forge.clone());
        let cancellation = CancellationToken::new();
        let result = read_listing(&gh, &key("me"), Probe::Unknown, None, &cancellation);
        assert!(cancellation.is_cancelled());
        assert_eq!(forge.take(), ["listing"]);
        assert!(result.is_err());
    }

    #[test]
    fn a_failed_check_page_does_not_keep_an_unchanged_listing_on_the_fast_cadence() {
        crate::github::polling::with_scope("forge-check-page-failure", || {
            use std::sync::atomic::Ordering;
            let forge = Forge::new();
            forge.check_page_fails.store(true, Ordering::SeqCst);
            let gh = GitHubService::new("gh", forge.clone());
            let repository = key("me");
            let cancellation = CancellationToken::new();
            let mut memory = Memory::default();
            let key = ListingKey {
                repository: repository.clone(),
                credential: crate::github_status::credential_fingerprint().unwrap(),
            };
            let mut poll = |age, freshness| {
                memory.listings.listing_mut(&key, |listing| {
                    listing.at -= age;
                    listing.probed_at = None;
                });
                let (pull_requests, _, _) =
                    listing(&gh, &repository, &mut memory, freshness, &cancellation).unwrap();
                assert_eq!(
                    pull_requests[0].status_check_state,
                    Some(RemoteValue("PENDING".into())),
                    "GitHub still reports its aggregate verdict",
                );
                assert!(pull_requests[0].has_unlisted_checks());
                forge.take()
            };

            assert_eq!(
                poll(Duration::ZERO, Freshness::Watched),
                ["listing", "check page"]
            );
            assert_eq!(poll(Duration::ZERO, Freshness::Watched), ["probe"]);
            assert_eq!(poll(Duration::ZERO, Freshness::Watched), ["probe"]);
            assert_eq!(
                poll(RELIST_WATCHED, Freshness::Watched),
                ["probe", "comparison", "checks", "check page"],
                "a list that lacks checks can't be compared",
            );
            assert_eq!(
                poll(Duration::ZERO, Freshness::Fresh),
                ["probe", "listing", "check page"],
            );
            forge.pending.store(true, Ordering::SeqCst);
            assert_eq!(
                poll(Duration::ZERO, Freshness::Fresh),
                ["probe", "listing", "check page"],
            );
            assert_eq!(
                poll(Duration::ZERO, Freshness::Watched),
                ["probe", "comparison", "checks", "check page"],
                "a check seen running still calls for a fast refresh",
            );
        });
    }

    /// GitHub works out whether a pull request merges cleanly only once asked,
    /// again after its base moves, and the probe doesn't see the answer.
    #[test]
    fn a_merge_github_is_working_out_is_asked_about_again_a_few_times() {
        let forge = Forge::new();
        let gh = GitHubService::new("gh", forge.clone());
        let repository = key("me");
        let cancellation = CancellationToken::new();
        let mut memory = Memory::default();
        let mut poll = |freshness| {
            let key = ListingKey {
                repository: repository.clone(),
                credential: crate::github_status::credential_fingerprint().unwrap(),
            };
            memory.listings.listing_mut(&key, |listing| {
                listing.probed_at = Some(Instant::now().checked_sub(PROBE_FOR).unwrap());
            });
            let (pull_requests, ..) =
                listing(&gh, &repository, &mut memory, freshness, &cancellation).unwrap();
            (forge.take(), pull_requests[0].merges_cleanly())
        };
        let says = |mergeable| *forge.mergeable.lock().unwrap() = mergeable;

        says("UNKNOWN");
        assert_eq!(poll(Freshness::Watched), (vec!["listing"], None));
        says("CONFLICTING");
        assert_eq!(
            poll(Freshness::Watched),
            (vec!["probe", "comparison"], Some(false))
        );
        assert_eq!(poll(Freshness::Watched), (vec!["probe"], Some(false)));

        // Until GitHub knows better its last answer stands, and one that never
        // comes is not waited for every poll.
        says("UNKNOWN");
        assert_eq!(
            poll(Freshness::Fresh),
            (vec!["probe", "listing"], Some(false))
        );
        for _ in 0..MERGES_SETTLE_IN {
            assert_eq!(
                poll(Freshness::Watched),
                (vec!["probe", "comparison"], Some(false))
            );
        }
        assert_eq!(poll(Freshness::Watched), (vec!["probe"], Some(false)));
    }

    #[test]
    fn a_merge_github_never_settles_ends_no_other_s_wait() {
        let read = |of: &[(u64, &str, &str)], previous: Option<&Listing>| {
            let pull_requests = of
                .iter()
                .map(|&(number, oid, mergeable)| {
                    let mut listed = pull_request(number, "feature", oid, "OPEN", FIRST);
                    listed.mergeable = Some(RemoteValue(mergeable.into()));
                    listed
                })
                .collect::<Vec<_>>();
            let mut listing = Listing {
                at: Instant::now(),
                read_at: FIRST.parse().unwrap(),
                checks_listed_at: Some(Instant::now()),
                compare_failed_at: None,
                unsettled_merges: unsettled_merges(&pull_requests),
                pull_requests,
                failed_check_pages: HashSet::new(),
                viewer: "me".into(),
                probed_at: Some(Instant::now()),
                failed: None,
                probe: Probe::Unknown,
            };
            if let Some(previous) = previous {
                listing.follow(previous);
            }
            listing
        };
        let stuck = [(1, "a", "UNKNOWN"), (2, "a", "MERGEABLE")];
        let mut listing = read(&stuck, None);
        for _ in 0..MERGES_SETTLE_IN {
            assert!(listing.merges_settling());
            listing = read(&stuck, Some(&listing));
        }
        assert!(!listing.merges_settling());

        // The base moved, and GitHub works the other out again.
        let both = [(1, "a", "UNKNOWN"), (2, "a", "UNKNOWN")];
        for _ in 0..MERGES_SETTLE_IN {
            listing = read(&both, Some(&listing));
            assert!(listing.merges_settling());
        }
        listing = read(&both, Some(&listing));
        assert!(!listing.merges_settling());

        // So it does for commits just pushed.
        let pushed = [(1, "b", "UNKNOWN"), (2, "a", "UNKNOWN")];
        assert!(read(&pushed, Some(&listing)).merges_settling());
    }

    #[test]
    fn dirty_merge_state_is_not_clobbered_by_stale_mergeable_and_survives_unknown() {
        let with_state = |mergeable: Option<&str>, merge_state: Option<&str>| {
            let mut pr = pull_request(7, "feature", "a", "OPEN", FIRST);
            pr.mergeable = mergeable.map(|state| RemoteValue(state.into()));
            pr.merge_state_status = merge_state.map(|state| RemoteValue(state.into()));
            pr
        };

        // A fresh (UNKNOWN, DIRTY) answer is already settled as conflicting and
        // must not be overwritten by a previously held MERGEABLE answer.
        let previously_clean = with_state(Some("MERGEABLE"), Some("CLEAN"));
        let mut newly_dirty = with_state(Some("UNKNOWN"), Some("DIRTY"));
        assert!(!merge_unsettled(&newly_dirty));
        keep_merge(&mut newly_dirty, &previously_clean);
        assert_eq!(newly_dirty.merges_cleanly(), Some(false));

        // Conversely, a held (UNKNOWN, DIRTY) conflict is preserved when a
        // subsequent poll returns an unsettled mergeability on the same commit,
        // without clobbering the newer merge_state_status.
        for next_merge_state in [None, Some("UNKNOWN"), Some("CLEAN")] {
            let mut unsettled = with_state(Some("UNKNOWN"), next_merge_state);
            assert!(merge_unsettled(&unsettled));
            keep_merge(&mut unsettled, &newly_dirty);
            assert_eq!(unsettled.merges_cleanly(), Some(false));
            assert_eq!(
                unsettled.merge_state_status.as_ref().map(|s| s.0.as_str()),
                next_merge_state
            );
        }
    }

    #[test]
    fn an_unchanged_listing_costs_a_free_probe_until_its_checks_or_age_say_otherwise() {
        use std::sync::atomic::Ordering;
        let forge = Forge::new();
        let gh = GitHubService::new("gh", forge.clone());
        let repository = key("me");
        let cancellation = CancellationToken::new();
        let mut memory = Memory::default();
        let mut poll = |freshness| {
            let key = ListingKey {
                repository: repository.clone(),
                credential: crate::github_status::credential_fingerprint().unwrap(),
            };
            memory.listings.listing_mut(&key, |listing| {
                listing.probed_at = Some(Instant::now().checked_sub(PROBE_FOR).unwrap());
            });
            listing(&gh, &repository, &mut memory, freshness, &cancellation).unwrap();
            forge.take()
        };

        // The first probe's validator is for the listing already read.
        assert_eq!(poll(Freshness::Watched), ["listing"]);
        assert_eq!(poll(Freshness::Watched), ["probe"]);
        // Unchanged: the probe's 304 costs no rate limit and no listing.
        assert_eq!(poll(Freshness::Watched), ["probe"]);
        assert_eq!(poll(Freshness::Unwatched), ["probe"]);
        // A refresh reads the listing whatever the probe says.
        assert_eq!(poll(Freshness::Fresh), ["probe", "listing"]);
        // A change GitHub dates.
        forge.change(SECOND, "W/\"2\"");
        assert_eq!(poll(Freshness::Watched), ["probe", "comparison", "checks"]);
        assert_eq!(poll(Freshness::Watched), ["probe"]);

        // Search not yet showing the change is read until it does.
        forge.lagging.store(true, Ordering::SeqCst);
        forge.change(THIRD, "W/\"3\"");
        assert_eq!(poll(Freshness::Watched), ["probe", "comparison"]);
        assert_eq!(poll(Freshness::Watched), ["probe", "comparison"]);
        forge.lagging.store(false, Ordering::SeqCst);
        assert_eq!(poll(Freshness::Watched), ["probe", "comparison", "checks"]);
        assert_eq!(poll(Freshness::Watched), ["probe"]);

        // Pending checks change without the probe noticing.
        forge.pending.store(true, Ordering::SeqCst);
        assert_eq!(poll(Freshness::Fresh), ["probe", "listing"]);
        assert_eq!(poll(Freshness::Watched), ["probe", "comparison"]);
        forge.pending.store(false, Ordering::SeqCst);
        assert_eq!(poll(Freshness::Watched), ["probe", "comparison", "checks"]);
        assert_eq!(poll(Freshness::Watched), ["probe"]);

        // An old listing is read again: soon while watched, rarely unwatched.
        let age = |memory: &mut Memory, by: Duration| {
            let key = ListingKey {
                repository: repository.clone(),
                credential: crate::github_status::credential_fingerprint().unwrap(),
            };
            memory.listings.listing_mut(&key, |listing| {
                listing.at = Instant::now().checked_sub(by).unwrap();
                listing.probed_at = Some(Instant::now().checked_sub(PROBE_FOR).unwrap());
            });
        };
        let poll = |memory: &mut Memory, freshness| {
            let key = ListingKey {
                repository: repository.clone(),
                credential: crate::github_status::credential_fingerprint().unwrap(),
            };
            memory.listings.listing_mut(&key, |listing| {
                listing.probed_at = Some(Instant::now().checked_sub(PROBE_FOR).unwrap());
            });
            let read = listing(&gh, &repository, memory, freshness, &cancellation);
            (read.is_ok(), forge.take())
        };
        age(&mut memory, RELIST_WATCHED);
        assert_eq!(
            poll(&mut memory, Freshness::Unwatched),
            (true, vec!["probe"])
        );
        age(&mut memory, RELIST_WATCHED);
        assert_eq!(
            poll(&mut memory, Freshness::Watched),
            (true, vec!["probe", "comparison"])
        );
        age(&mut memory, RELIST_UNWATCHED);
        assert_eq!(
            poll(&mut memory, Freshness::Unwatched),
            (true, vec!["probe", "listing"])
        );

        // A failed listing keeps the last one and its validator.
        forge.listing_fails.store(true, Ordering::SeqCst);
        assert_eq!(
            poll(&mut memory, Freshness::Fresh),
            (false, vec!["probe", "listing"])
        );
        forge.listing_fails.store(false, Ordering::SeqCst);
        assert_eq!(poll(&mut memory, Freshness::Watched), (true, vec!["probe"]));

        // A probe that fails in passing keeps its validator for the next.
        *forge.probe_fails.lock().unwrap() = Some("502 Bad Gateway");
        assert_eq!(
            poll(&mut memory, Freshness::Watched),
            (true, vec!["probe", "comparison"])
        );
        *forge.probe_fails.lock().unwrap() = None;
        assert_eq!(poll(&mut memory, Freshness::Watched), (true, vec!["probe"]));

        // Out of REST quota, the board is listed over GraphQL every poll and
        // keeps its validator for when the quota resets.
        crate::github::polling::with_scope("forge-probe-out-of-quota", || {
            *forge.probe_fails.lock().unwrap() = Some(
                "403 Forbidden\r\nX-Ratelimit-Remaining: 0\r\nX-Ratelimit-Resource: core\r\nX-Ratelimit-Reset: 4102444800",
            );
            assert_eq!(
                poll(&mut memory, Freshness::Watched),
                (true, vec!["probe", "comparison"])
            );
            assert_eq!(
                poll(&mut memory, Freshness::Watched),
                (true, vec!["comparison"])
            );
        });
        assert!(matches!(
            memory.listings.get(&ListingKey {
                repository: repository.clone(),
                credential: crate::github_status::credential_fingerprint().unwrap(),
            }),
            Some(CachedListing::Ready(listing)) if matches!(listing.probe, Probe::Validator(_))
        ));
        *forge.probe_fails.lock().unwrap() = None;
        assert_eq!(poll(&mut memory, Freshness::Watched), (true, vec!["probe"]));

        // A repository GitHub refuses to probe is read every poll, and
        // asked again only after a while, even when that read failed. What
        // GitHub fails to compare is listed at once, and for a while.
        *forge.probe_fails.lock().unwrap() = Some("410 Gone");
        forge.listing_fails.store(true, Ordering::SeqCst);
        assert_eq!(
            poll(&mut memory, Freshness::Watched),
            (false, vec!["probe", "comparison", "listing"])
        );
        forge.listing_fails.store(false, Ordering::SeqCst);
        assert_eq!(
            poll(&mut memory, Freshness::Watched),
            (true, vec!["listing"])
        );
    }

    /// A gate that waits for a person keeps a pull request's checks pending
    /// for as long as it is open.
    #[test]
    fn checks_that_never_finish_are_compared_until_a_full_listing_is_due() {
        use std::sync::atomic::Ordering;
        let forge = Forge::new();
        forge.pending.store(true, Ordering::SeqCst);
        let gh = GitHubService::new("gh", forge.clone());
        let repository = key("me");
        let cancellation = CancellationToken::new();
        let key = ListingKey {
            repository: repository.clone(),
            credential: crate::github_status::credential_fingerprint().unwrap(),
        };
        let mut memory = Memory::default();
        let mut poll = |age: &dyn Fn(&mut Listing)| {
            memory.listings.listing_mut(&key, |listing| {
                listing.probed_at = None;
                age(listing);
            });
            let (pull_requests, ..) = listing(
                &gh,
                &repository,
                &mut memory,
                Freshness::Watched,
                &cancellation,
            )
            .unwrap();
            assert!(pull_requests[0].checks_settling(true));
            forge.take()
        };
        assert_eq!(poll(&|_| ()), ["listing"]);
        for _ in 0..3 {
            assert_eq!(poll(&|_| ()), ["probe", "comparison"]);
        }
        let long_ago = |by| Instant::now().checked_sub(by).unwrap();
        assert_eq!(
            poll(&|listing| listing.checks_listed_at = Some(long_ago(RELIST_CHECKS))),
            ["probe", "listing"]
        );
        assert_eq!(poll(&|_| ()), ["probe", "comparison"]);
        // Too much may have happened since to tell by counting.
        assert_eq!(
            poll(&|listing| listing.at = long_ago(COMPARE_WITHIN)),
            ["probe", "listing"]
        );
        // One restored from an earlier daemon doesn't say when it was listed.
        assert_eq!(
            poll(&|listing| listing.checks_listed_at = None),
            ["probe", "listing"]
        );
    }

    #[test]
    fn a_comparison_github_fails_to_answer_is_a_listing_at_once() {
        use std::sync::atomic::Ordering;
        // What the poll that failed to compare did, and the next one.
        let polls = |fails| {
            let forge = Forge::new();
            forge.pending.store(true, Ordering::SeqCst);
            let gh = GitHubService::new("gh", forge.clone());
            let repository = key("me");
            let cache_key = ListingKey {
                repository: repository.clone(),
                credential: crate::github_status::credential_fingerprint().unwrap(),
            };
            let mut memory = Memory::default();
            let mut poll = || {
                memory
                    .listings
                    .listing_mut(&cache_key, |listing| listing.probed_at = None);
                let read = listing(
                    &gh,
                    &repository,
                    &mut memory,
                    Freshness::Watched,
                    &CancellationToken::new(),
                );
                (read.is_ok(), forge.take())
            };
            assert_eq!(poll(), (true, vec!["listing"]));
            *forge.comparison_fails.lock().unwrap() = Some(fails);
            let failed = poll();
            *forge.comparison_fails.lock().unwrap() = None;
            [failed, poll()]
        };
        for fails in [
            ("HTTP/2.0 504 Gateway Timeout\r\n\r\n", "gh: HTTP 504"),
            (
                "HTTP/2.0 200 OK\r\n\r\n{}",
                "gh: Something went wrong while executing your query.",
            ),
            (
                "HTTP/2.0 200 OK\r\n\r\n{\"data\":{\"open\":null},\"errors\":[{\"message\":\"Resource limits for this query exceeded.\"}]}",
                "gh: Resource limits for this query exceeded.",
            ),
        ] {
            assert_eq!(
                polls(fails),
                [
                    (true, vec!["probe", "comparison", "listing"]),
                    (true, vec!["probe", "listing"]),
                ],
                "{fails:?}"
            );
        }
        // Listing everything would fare no better, now or later.
        assert_eq!(
            polls(("", "error connecting to api.github.com")),
            [
                (false, vec!["probe", "comparison"]),
                (true, vec!["probe", "comparison"]),
            ]
        );
    }

    #[test]
    fn a_listing_with_nothing_open_waits_for_a_change_github_dates() {
        let read = |state: &str| Listing {
            at: Instant::now(),
            read_at: FIRST.parse().unwrap(),
            checks_listed_at: Some(Instant::now()),
            compare_failed_at: None,
            pull_requests: vec![pull_request(1, "a", "a", state, FIRST)],
            failed_check_pages: HashSet::new(),
            unsettled_merges: BTreeMap::new(),
            viewer: "me".into(),
            probed_at: Some(Instant::now()),
            failed: None,
            probe: Probe::Unknown,
        };
        assert_eq!(
            read("OPEN").relist_after(Freshness::Watched),
            RELIST_WATCHED
        );
        for state in ["MERGED", "CLOSED"] {
            assert_eq!(
                read(state).relist_after(Freshness::Watched),
                RELIST_UNWATCHED
            );
        }
    }

    #[test]
    fn a_listing_survives_only_while_a_project_uses_its_repository_and_credential() {
        let forge = Forge::new();
        let gh = GitHubService::new("gh", forge.clone());
        let repository = key("me");
        let cancellation = CancellationToken::new();
        let listings = Listings::default();
        let mut closing = Memory::with_listings(listings.clone());
        let mut remaining = Memory::with_listings(listings.clone());
        for project in [&mut closing, &mut remaining] {
            project.remember_repository(repository.clone(), Vec::new());
            listing(&gh, &repository, project, Freshness::Watched, &cancellation).unwrap();
        }
        assert_eq!(forge.take(), ["listing"]);
        let listing_key = remaining.listing.as_ref().unwrap().key.clone();

        drop(closing);
        assert!(listings.get(&listing_key).is_some());

        // Moving the open project to a new remote releases its old key.
        let new_remote = key("org");
        remaining.remember_repository(new_remote, Vec::new());
        assert!(listings.entries().is_empty());

        // Returning to the original remote reads a fresh listing.
        remaining.remember_repository(repository.clone(), Vec::new());
        listing(
            &gh,
            &repository,
            &mut remaining,
            Freshness::Watched,
            &cancellation,
        )
        .unwrap();
        assert_eq!(forge.take(), ["listing"]);
        assert_eq!(listings.entries().len(), 1);

        drop(remaining);
        assert!(listings.entries().is_empty());
    }

    #[test]
    fn projects_with_the_same_remote_share_a_failed_initial_listing() {
        use std::sync::atomic::Ordering;

        let forge = Forge::new();
        let gh = GitHubService::new("gh", forge.clone());
        let repository = key("me");
        let cancellation = CancellationToken::new();
        let poll = |memory: &mut Memory, freshness| {
            listing(&gh, &repository, memory, freshness, &cancellation)
        };
        // Separate project caches used to repeat the failed request.
        forge.listing_fails.store(true, Ordering::SeqCst);
        for mut project in [Memory::default(), Memory::default()] {
            assert!(poll(&mut project, Freshness::Watched).is_err());
        }
        assert_eq!(forge.take(), ["listing", "listing"]);

        let listings = Listings::default();
        let mut first = Memory::with_listings(listings.clone());
        let mut second = Memory::with_listings(listings.clone());

        let error = poll(&mut first, Freshness::Watched).unwrap_err();
        // What gh said, which an exit status alone would hide.
        assert_eq!(error.message, "gh: HTTP 502 for [redacted]");
        assert_eq!(poll(&mut second, Freshness::Watched).unwrap_err(), error);
        assert_eq!(forge.take(), ["listing"]);

        // An explicit refresh can ask again immediately.
        assert_eq!(poll(&mut second, Freshness::Fresh).unwrap_err(), error);
        assert_eq!(forge.take(), ["listing"]);

        // Scheduled polls retry at the cadence or sooner if quota resets.
        let key = ListingKey {
            repository: repository.clone(),
            credential: crate::github_status::credential_fingerprint().unwrap(),
        };
        forge.listing_fails.store(false, Ordering::SeqCst);
        for (at, retry_at) in [
            (Instant::now().checked_sub(PROBE_FOR).unwrap(), None),
            (Instant::now(), Some(crate::github::polling::now())),
        ] {
            listings.put(
                &key,
                CachedListing::InitialFailure {
                    at,
                    error: Failure {
                        retry_at,
                        ..error.clone()
                    },
                },
            );
            assert_eq!(poll(&mut first, Freshness::Watched).unwrap().0.len(), 1);
            assert_eq!(poll(&mut second, Freshness::Watched).unwrap().0.len(), 1);
            assert_eq!(forge.take(), ["listing"]);
        }
    }

    #[test]
    fn projects_with_the_same_remote_share_a_listing_and_probe() {
        let forge = Forge::new();
        let gh = GitHubService::new("gh", forge.clone());
        let repository = key("me");
        let cancellation = CancellationToken::new();
        let poll = |memory: &mut Memory| {
            listing(&gh, &repository, memory, Freshness::Watched, &cancellation)
        };
        let cache_key = ListingKey {
            repository: repository.clone(),
            credential: crate::github_status::credential_fingerprint().unwrap(),
        };
        let due = |listings: &Listings| {
            listings.listing_mut(&cache_key, |listing| {
                listing.probed_at = Some(Instant::now().checked_sub(PROBE_FOR).unwrap());
            });
        };

        // With separate caches, each project lists and probes independently.
        let mut separate = [Memory::default(), Memory::default()];
        for project in &mut separate {
            poll(project).unwrap();
        }
        assert_eq!(forge.take(), ["listing", "listing"]);
        for _ in 0..2 {
            for project in &mut separate {
                due(&project.listings);
                poll(project).unwrap();
            }
        }
        assert_eq!(forge.take(), ["probe", "probe", "probe", "probe"]);

        let listings = Listings::default();
        let mut first = Memory::with_listings(listings.clone());
        let mut second = Memory::with_listings(listings.clone());
        poll(&mut first).unwrap();
        let shared = poll(&mut second).unwrap();
        assert_eq!(forge.take(), ["listing"]);
        assert_eq!(shared.0.len(), 1);
        assert_eq!(shared.0[0].number, 1);
        assert_eq!(shared, poll(&mut first).unwrap());
        assert!(shared.1.is_some());

        for _ in 0..2 {
            due(&listings);
            poll(&mut second).unwrap();
            poll(&mut first).unwrap();
        }
        assert_eq!(forge.take(), ["probe", "probe"]);

        // Both projects report the same failed revalidation.
        forge.change(SECOND, "W/\"2\"");
        forge
            .listing_fails
            .store(true, std::sync::atomic::Ordering::SeqCst);
        due(&listings);
        assert!(poll(&mut first).is_err());
        assert_eq!(forge.take(), ["probe", "comparison", "listing"]);
        let failed_at = forge.listing_failed_at.lock().unwrap().unwrap();
        let Some(CachedListing::Ready(cached)) = listings.get(&cache_key) else {
            panic!("the failure should retain the previous listing");
        };
        assert!(cached.probed_at.is_some_and(|at| at >= failed_at));
        assert!(poll(&mut second).is_err());
        assert!(forge.take().is_empty());
    }

    /// A spent GraphQL quota tells every project on the account when it
    /// resets: the one whose listing GitHub refused, one sharing that
    /// listing, and one asking later, which the shared budget answers
    /// without asking GitHub.
    #[test]
    fn a_spent_quota_tells_every_project_when_it_resets() {
        crate::github::polling::with_scope("forge-graphql-spent", || {
            let forge = Forge::new();
            let gh = GitHubService::new("gh", forge.clone());
            let repository = key("me");
            let cancellation = CancellationToken::new();
            let listings = Listings::default();
            let mut first = Memory::with_listings(listings.clone());
            let mut second = Memory::with_listings(listings.clone());
            let poll = |memory: &mut Memory| {
                listing(&gh, &repository, memory, Freshness::Watched, &cancellation)
            };
            // Its checks are still running, so each poll reads it again.
            forge
                .pending
                .store(true, std::sync::atomic::Ordering::SeqCst);
            poll(&mut first).unwrap();
            assert_eq!(forge.take(), ["listing"]);

            let reset = crate::github::polling::now() + 1800;
            *forge.graphql_exhausted_until.lock().unwrap() = Some(reset);
            let cache_key = ListingKey {
                repository: repository.clone(),
                credential: crate::github_status::credential_fingerprint().unwrap(),
            };
            let due = || {
                listings.listing_mut(&cache_key, |listing| {
                    listing.probed_at = Some(Instant::now().checked_sub(PROBE_FOR).unwrap());
                })
            };
            due();
            let refused = poll(&mut first).unwrap_err();
            assert_eq!(forge.take(), ["probe", "comparison"]);
            assert_eq!(refused.retry_at, Some(reset));
            assert_eq!(
                poll(&mut second).unwrap_err(),
                refused,
                "the project sharing it is told the same"
            );
            assert!(forge.take().is_empty());

            due();
            let later = poll(&mut second).unwrap_err();
            assert_eq!(later.retry_at, Some(reset));
            assert_eq!(forge.take(), ["probe"], "the free probe, not the listing");
        });
    }

    /// The searches of a renamed repository's old name find nothing here, but
    /// the listing says what it is called now, so it is resolved again.
    #[test]
    fn a_repository_renamed_since_it_was_resolved_is_resolved_again() {
        struct Renamed(Arc<Forge>);
        impl ProcessExecutor for Renamed {
            fn execute(
                &self,
                command: &CommandSpec,
                cancellation: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                let asks = |of: &str| {
                    command
                        .arguments
                        .iter()
                        .any(|argument| argument.to_string_lossy().contains(of))
                };
                let (call, stdout) = if asks("repo:before-rename/repo ") {
                    let empty =
                        serde_json::json!({"nodes": [], "pageInfo": {"hasNextPage": false}});
                    let body = serde_json::json!({"data": {
                        "viewer": {"login": "me"},
                        "repository": {"nameWithOwner": "me/repo"},
                        "open": empty, "all": empty,
                    }});
                    ("old listing", body.to_string())
                } else if command.arguments.iter().any(|argument| argument == "view") {
                    let body = r#"{"nameWithOwner":"me/repo","url":"https://github.com/me/repo"}"#;
                    ("resolve", body.to_owned())
                } else {
                    return self.0.execute(command, cancellation);
                };
                self.0.calls.lock().unwrap().push(call);
                Ok(ProcessOutput {
                    success: true,
                    exit_code: Some(0),
                    signal: None,
                    stdout: stdout.into_bytes(),
                    stderr: vec![],
                })
            }
        }
        let forge = Forge::new();
        let gh = GitHubService::new("gh", Arc::new(Renamed(forge.clone())));
        let remotes = [RemoteRecord {
            name: "origin".into(),
            fetch_url: Some("https://github.com/before-rename/repo.git".into()),
            push_url: None,
            gh_resolved: None,
        }];
        let mut memory = Memory::default();
        memory.remember_repository(key("before-rename"), remotes.to_vec());
        let mut poll = || {
            let (repository, (pull_requests, ..)) = current_listing(
                &gh,
                std::path::Path::new("/before-rename/checkout"),
                &remotes,
                &mut memory,
                Freshness::Watched,
                &CancellationToken::new(),
            )
            .unwrap();
            assert_eq!(repository, key("me"));
            assert_eq!(pull_requests.len(), 1);
            forge.take()
        };
        assert_eq!(poll(), ["old listing", "resolve", "listing"]);
        assert!(!poll().contains(&"resolve"), "its new name is kept");
    }

    #[test]
    fn a_changed_remote_resolves_the_repository_again() {
        let remote = |url: &str, resolved: Option<&str>| RemoteRecord {
            name: "origin".into(),
            fetch_url: Some(url.into()),
            push_url: None,
            gh_resolved: resolved.map(str::to_owned),
        };
        let before = vec![remote("git@github.com:me/repo.git", None)];
        let mut memory = Memory::default();
        memory.remember_repository(key("me"), before.clone());
        memory.others.insert(
            "feature".into(),
            (
                Instant::now(),
                "a".repeat(40),
                Some((
                    pull_request(1, "feature", "a", "OPEN", "2026-10-01T00:00:00Z"),
                    None,
                )),
            ),
        );
        assert_eq!(memory.repository_for(&before), Some(&key("me")));
        // A new origin, or a new `gh repo set-default`, is another answer.
        assert_eq!(
            memory.repository_for(&[remote("git@github.com:org/repo.git", None)]),
            None
        );
        assert_eq!(
            memory.repository_for(&[remote("git@github.com:me/repo.git", Some("base"))]),
            None
        );
        // The same repository keeps its branch lookups; another forgets them.
        memory.remember_repository(key("me"), before.clone());
        assert_eq!(memory.others.len(), 1);
        let after = vec![remote("git@github.com:org/repo.git", None)];
        memory.remember_repository(key("org"), after.clone());
        assert!(memory.others.is_empty());
        assert_eq!(memory.repository_for(&after), Some(&key("org")));
        assert_eq!(memory.repository_for(&before), None);
    }

    #[test]
    fn a_listing_is_one_accounts_and_one_repositorys() {
        let forge = Forge::new();
        let gh = GitHubService::new("gh", forge.clone());
        let cancellation = CancellationToken::new();
        let mut memory = Memory::default();
        listing(
            &gh,
            &key("me"),
            &mut memory,
            Freshness::Watched,
            &cancellation,
        )
        .unwrap();
        let cache_key = ListingKey {
            repository: key("me"),
            credential: crate::github_status::credential_fingerprint().unwrap(),
        };
        let cached = memory.listings.get(&cache_key).unwrap();
        let other_account = Listings::default();
        let other_key = ListingKey {
            credential: "another account".into(),
            ..cache_key
        };
        let _other_project = other_account.lease(other_key.clone());
        other_account.put(&other_key, cached);
        let mut memory = Memory::with_listings(other_account);
        listing(
            &gh,
            &key("me"),
            &mut memory,
            Freshness::Watched,
            &cancellation,
        )
        .unwrap();
        assert_eq!(forge.take(), ["listing", "listing"]);
    }

    #[test]
    fn a_listing_reflects_the_changes_search_has_had_time_to_show() {
        let listing = |listed: &[(u64, &str)], read_at: &str| Listing {
            at: Instant::now(),
            read_at: read_at.parse().unwrap(),
            checks_listed_at: Some(Instant::now()),
            compare_failed_at: None,
            pull_requests: listed
                .iter()
                .map(|&(number, updated)| pull_request(number, "a", "a", "OPEN", updated))
                .collect(),
            failed_check_pages: HashSet::new(),
            unsettled_merges: BTreeMap::new(),
            viewer: "me".into(),
            probed_at: Some(Instant::now()),
            failed: None,
            probe: Probe::Unknown,
        };
        let ahead = |body: serde_json::Value, seconds: i64| {
            Recent::of(
                body.to_string().as_bytes(),
                jiff::SignedDuration::from_secs(seconds),
            )
            .unwrap()
        };
        let recent = |body: serde_json::Value| ahead(body, 0);
        let pull = |number: u64, updated: &str| serde_json::json!({"number": number, "updated_at": updated, "pull_request": {}});
        let issue = |updated: &str| serde_json::json!({"number": 99, "updated_at": updated});
        let late = "2026-01-02T00:00:30Z";
        let soon = "2026-01-02T00:01:00Z";

        // A change made just before the read, listed as it is now or not.
        let changed = recent(serde_json::json!([pull(1, SECOND)]));
        assert!(listing(&[(1, SECOND)], late).reflects(&changed));
        assert!(!listing(&[(1, FIRST)], late).reflects(&changed));
        assert!(!listing(&[], late).reflects(&changed));
        // Search has had time to show one long before, however it dates it.
        assert!(listing(&[(1, FIRST)], THIRD).reflects(&changed));
        // A change after the read isn't in it.
        assert!(!listing(&[(1, FIRST)], FIRST).reflects(&changed));
        // GitHub's clock, not this one, says how long search has had.
        assert!(listing(&[], late).reflects(&ahead(serde_json::json!([pull(1, SECOND)]), 60)));
        assert!(
            !listing(&[], THIRD)
                .reflects(&ahead(serde_json::json!([pull(1, SECOND)]), -24 * 60 * 60))
        );
        // An older new pull request search hadn't returned yet, though it
        // returned a newer one.
        let both = recent(serde_json::json!([pull(2, late), pull(1, SECOND)]));
        assert!(!listing(&[(2, late)], soon).reflects(&both));
        assert!(listing(&[(2, late), (1, SECOND)], soon).reflects(&both));
        // One search has had a while to return and never did isn't waited for.
        assert!(listing(&[(2, late)], THIRD).reflects(&both));
        // Issues aren't listed.
        let issues = recent(serde_json::json!([issue(late), pull(1, SECOND)]));
        assert!(listing(&[(1, SECOND)], soon).reflects(&issues));
        // A whole answer of recent changes may hide more beyond it.
        let busy = recent(serde_json::Value::Array(
            (0..PROBE_PAGE).map(|_| issue(THIRD)).collect(),
        ));
        assert!(!listing(&[], THIRD).reflects(&busy));
        // One whose oldest change search has had time for shows the rest.
        let mut rows = (1..PROBE_PAGE).map(|_| issue(THIRD)).collect::<Vec<_>>();
        rows.push(issue(FIRST));
        let ending_settled = recent(serde_json::Value::Array(rows));
        assert!(listing(&[], "2026-01-03T00:01:00Z").reflects(&ending_settled));
        assert!(!listing(&[(1, SECOND)], THIRD).reflects(&recent(serde_json::json!([]))));
        assert!(listing(&[], THIRD).reflects(&recent(serde_json::json!([]))));
        assert_eq!(
            Recent::of(b"{\"message\":\"no\"}", jiff::SignedDuration::ZERO),
            None
        );
    }

    #[test]
    fn polling_backs_off_and_quickens_while_watched() {
        assert_eq!(interval(true, 0), Duration::from_secs(30));
        assert_eq!(interval(true, 1), Duration::from_secs(60));
        assert_eq!(
            interval(true, 40),
            Duration::from_secs(2 * 60),
            "a watched outage is retried within minutes"
        );
        assert_eq!(interval(false, 0), Duration::from_secs(10 * 60));
        assert_eq!(
            interval(false, 40),
            Duration::from_secs(30 * 60),
            "unwatched outages cap at thirty minutes"
        );
    }

    #[test]
    fn persisted_snapshot_validator_revalidates_via_conditional_probe_after_restart() {
        let forge = Forge::new();
        let gh = GitHubService::new("gh", forge.clone());
        let repository = key("me");
        let cancellation = CancellationToken::new();
        let mut first_run = Memory::default();
        let cache_key = ListingKey {
            repository: repository.clone(),
            credential: crate::github_status::credential_fingerprint().unwrap(),
        };

        // First poll fetches GraphQL listing; second poll captures the REST ETag.
        let (prs_initial, read_initial, validator_initial) = listing(
            &gh,
            &repository,
            &mut first_run,
            Freshness::Watched,
            &cancellation,
        )
        .unwrap();
        assert_eq!(forge.take(), ["listing"]);
        assert_eq!(
            validator_initial,
            Some(ListingValidator {
                viewer: "me".into(),
                etag: None,
            })
        );
        first_run.listings.listing_mut(&cache_key, |entry| {
            entry.probed_at = None;
        });
        let (prs_probed, read_probed, validator_probed) = listing(
            &gh,
            &repository,
            &mut first_run,
            Freshness::Watched,
            &cancellation,
        )
        .unwrap();
        assert_eq!(forge.take(), ["probe"]);
        assert_eq!(
            validator_probed,
            Some(ListingValidator {
                viewer: "me".into(),
                etag: Some("W/\"1\"".into()),
            })
        );

        let before_etag = Snapshot {
            repository: repository.clone(),
            remotes: vec![repository.clone()],
            pull_requests: prs_initial,
            others: BTreeMap::new(),
            read: read_initial,
            others_read: BTreeMap::new(),
            validator: validator_initial.map(Box::new),
        };
        let persisted = Snapshot {
            repository: repository.clone(),
            remotes: vec![repository.clone()],
            pull_requests: prs_probed,
            others: BTreeMap::new(),
            read: read_probed,
            others_read: BTreeMap::new(),
            validator: validator_probed.clone().map(Box::new),
        };
        assert!(
            before_etag.same_content(&persisted),
            "learning an ETag does not alter board-visible snapshot content"
        );
        assert_ne!(
            before_etag, persisted,
            "learning an ETag marks the persisted snapshot dirty so SQLite saves it"
        );

        // Simulate daemon restart: deserialize from JSON into a brand new Listings cache.
        let json = serde_json::to_string(&persisted).unwrap();
        let restored: Snapshot = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.validator.as_deref(), validator_probed.as_ref());

        let mut after_restart = Memory::default();
        after_restart.seed_from_snapshot(&restored);
        let (revalidated_prs, _, revalidated_validator) = listing(
            &gh,
            &repository,
            &mut after_restart,
            Freshness::Watched,
            &cancellation,
        )
        .unwrap();
        assert_eq!(
            forge.take(),
            ["probe"],
            "restarted daemon revalidates with a free 304 probe and zero GraphQL calls"
        );
        assert_eq!(revalidated_prs.len(), 1);
        assert_eq!(revalidated_validator, validator_probed);

        // A snapshot read under a different GitHub account must not seed the new account.
        let mut wrong_account = restored.clone();
        wrong_account.read = Some(Read::new(
            "other-account-credential",
            read_probed.unwrap().at_unix_ms,
        ));
        let mut switched_memory = Memory::default();
        switched_memory.seed_from_snapshot(&wrong_account);
        listing(
            &gh,
            &repository,
            &mut switched_memory,
            Freshness::Watched,
            &cancellation,
        )
        .unwrap();
        assert_eq!(forge.take(), ["listing"]);

        // A snapshot older than RELIST_UNWATCHED must not seed.
        let mut stale = restored.clone();
        stale.read = Some(Read::new(
            &cache_key.credential,
            read_probed
                .unwrap()
                .at_unix_ms
                .saturating_sub(u64::try_from(RELIST_UNWATCHED.as_millis()).unwrap() + 1_000),
        ));
        let mut stale_memory = Memory::default();
        stale_memory.seed_from_snapshot(&stale);
        listing(
            &gh,
            &repository,
            &mut stale_memory,
            Freshness::Unwatched,
            &cancellation,
        )
        .unwrap();
        assert_eq!(forge.take(), ["listing"]);

        // Legacy snapshots written by older daemons (no `validator` key) deserialize cleanly.
        let mut legacy_value = serde_json::to_value(&restored).unwrap();
        legacy_value.as_object_mut().unwrap().remove("validator");
        let legacy: Snapshot = serde_json::from_value(legacy_value).unwrap();
        assert_eq!(legacy.validator, None);
    }

    #[test]
    fn a_new_summary_keeps_the_list_held_until_it_is_read_again() {
        let check = |context: &str, state: &str| serde_json::json!({"__typename": "StatusContext", "context": context, "state": state});
        let with = |checks: Vec<serde_json::Value>, head: &str| {
            let mut open = pull_request(7, "feature", head, "OPEN", "2026-10-03T00:00:00Z");
            open.status_check_rollup =
                Some(serde_json::from_value(serde_json::Value::Array(checks)).unwrap());
            open
        };
        let mut held = with(vec![check("a", "SUCCESS"), check("b", "FAILURE")], "a");
        held.status_check_state = Some(RemoteValue("FAILURE".into()));
        held.summary = Some("What it does.".into());
        for (state, head, listed) in [
            ("FAILURE", "a", 2),
            // It now comes to something else, or is another commit's.
            ("SUCCESS", "a", 1),
            ("FAILURE", "b", 1),
        ] {
            let mut found = with(vec![check("All checks", state)], head);
            keep_details(&mut found, &held);
            assert_eq!(found.check_summaries().len(), listed);
            assert_eq!(found.summary, held.summary);
            assert!(lacks_checks(&found), "it is still to be read again");
        }
        // The failure is among those not listed, so the summary says it.
        let mut partial = with(vec![check("a", "SUCCESS")], "a");
        partial.status_check_state = held.status_check_state.clone();
        partial.status_check_count = Some(2);
        let mut found = with(vec![check("All checks", "FAILURE")], "a");
        keep_details(&mut found, &partial);
        assert_eq!(found.check_summaries()[0].state.0, "FAILURE");
    }

    #[test]
    fn a_held_list_that_passes_never_stands_for_anything_else() {
        let with = |context: &str, state: &str| {
            let mut open = pull_request(7, "feature", "a", "OPEN", "2026-10-03T00:00:00Z");
            open.status_check_rollup = Some(
                serde_json::from_value(serde_json::json!([
                    {"__typename": "StatusContext", "context": context, "state": state},
                ]))
                .unwrap(),
            );
            open
        };
        // GitHub said the same of the held list, also where its one check
        // passed.
        for (verdict, state, kept) in [
            ("FAILURE", "SUCCESS", false),
            ("FAILURE", "FAILURE", true),
            ("FAILURE", "CANCELLED", true),
            ("PENDING", "SUCCESS", false),
            ("PENDING", "PENDING", true),
            ("EXPECTED", "SUCCESS", false),
        ] {
            let mut held = with("ci", state);
            held.status_check_state = Some(RemoteValue(verdict.into()));
            let mut found = with("All checks", verdict);
            keep_details(&mut found, &held);
            assert_eq!(
                found.status_check_rollup == held.status_check_rollup,
                kept,
                "{state} under {verdict}"
            );
            assert_ne!(
                found.check_outcome(),
                Some(crate::work::CheckOutcome::Passing)
            );
        }
    }

    #[test]
    fn a_shared_answer_that_names_its_checks_is_not_read_again() {
        let mut open = pull_request(7, "feature", "a", "OPEN", "2026-10-03T00:00:00Z");
        assert!(lacks_checks(&open));
        // Listed, there are none.
        open.status_check_rollup = Some(Vec::new());
        assert!(!lacks_checks(&open));
        let merged = pull_request(8, "done", "b", "MERGED", "2026-10-03T00:00:00Z");
        assert!(!lacks_checks(&merged));
    }
}
