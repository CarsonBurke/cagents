//! The newest a window has seen of each pull request, whichever reader saw it.
//!
//! A window polls the pull requests of its projects, and its daemon reads the
//! Work board's and each inspected conversation's on schedules of its own. One
//! reader can be behind, or failing, while another has read a pull request
//! since. Every surface therefore shows whether a pull request is open, its
//! head and its title as last read by any of them, so no two disagree, and no
//! reader asks GitHub for anything more.
//!
//! The newest read is the one GitHub dates latest (`updatedAt`), so one that
//! arrives late never hides a newer one. A read stands in only for others made
//! with the same credentials, of the same pull request at the same host.
//!
//! Checks and reviews are read in different detail by each reader, and checks
//! move without `updatedAt`, so each surface keeps the ones it read for as
//! long as they are of the head and of the open or finished pull request it
//! shows. So it does with the lines a pull request changes and whether it
//! still merges.

use crate::{
    github_identity::PullRequestKey,
    pull_request_signals::PullRequestKeyOrd,
    sidebar::{CheckStatus, SidebarPullRequest},
    ui_controls::WorktreePullRequestState,
    work::{
        Board, ConversationPullRequest, ConversationPullRequests, Item, PullRequest,
        PullRequestState, Read,
    },
};
use std::{collections::HashMap, sync::Arc};

/// The review requests a repository's watcher last read for the active viewer.
#[derive(Debug, Clone, Default)]
pub struct ReviewRequestsSnapshot {
    pub viewer: Option<crate::github::review_requests::Viewer>,
    pub requested: std::collections::BTreeMap<u64, crate::github::review_requests::scan::Requested>,
    pub error: Option<String>,
    /// When GitHub last confirmed this repository's review requests (Unix ms).
    pub confirmed_at_unix_ms: Option<u64>,
}

/// One pull-request browser result and the successful request that supplied it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedPullRequest {
    pull_request: Arc<crate::github::PullRequest>,
    /// When the browser itself read this row (vouches for its checks).
    read_at: u64,
    /// Whose credentials read it, when known.
    reader: Option<u64>,
    /// Latest credential-scoped confirmation of its lifecycle state.
    confirmed_at: u64,
    updated_at: Option<jiff::Timestamp>,
}

impl ListedPullRequest {
    pub fn from_arc(
        pull_request: Arc<crate::github::PullRequest>,
        read_at: u64,
        reader: Option<u64>,
    ) -> Self {
        Self {
            updated_at: pull_request.updated_at.parse().ok(),
            pull_request,
            read_at,
            reader,
            confirmed_at: read_at,
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn new(
        pull_request: crate::github::PullRequest,
        read_at: u64,
        reader: Option<u64>,
    ) -> Self {
        Self::from_arc(Arc::new(pull_request), read_at, reader)
    }

    pub fn evidence_order(&self) -> (Option<jiff::Timestamp>, u64) {
        (self.updated_at, self.read_at)
    }

    pub fn pull_request(&self) -> &crate::github::PullRequest {
        &self.pull_request
    }

    pub fn pull_request_arc(&self) -> &Arc<crate::github::PullRequest> {
        &self.pull_request
    }

    pub fn reader(&self) -> Option<u64> {
        self.reader
    }

    pub fn confirmed_at(&self) -> u64 {
        self.confirmed_at
    }

    pub fn updated_at(&self) -> Option<jiff::Timestamp> {
        self.updated_at
    }

    pub fn read_at(&self) -> u64 {
        self.read_at
    }

    /// When its checks were read, which can be before the listing was.
    pub fn checks_read_at(&self) -> u64 {
        self.pull_request
            .checks_read_at
            .map_or(self.read_at, |at| at.min(self.read_at))
    }

    pub fn extend_confirmed_at(&mut self, confirmed_at: u64) -> bool {
        if confirmed_at <= self.confirmed_at {
            return false;
        }
        self.confirmed_at = confirmed_at;
        true
    }

    #[allow(clippy::too_many_arguments)]
    pub fn apply_observation(
        &mut self,
        title: &str,
        state: PullRequestState,
        draft: bool,
        head_oid: &str,
        updated_at: &str,
        parsed_updated: Option<jiff::Timestamp>,
        keep_checks: bool,
        confirmed_at: u64,
    ) {
        let pr = Arc::make_mut(&mut self.pull_request);
        let same_phase = (pr.state.0 == "OPEN") == matches!(state, PullRequestState::Open);
        pr.title = title.to_owned();
        pr.state = crate::github::RemoteValue(match state {
            PullRequestState::Open => "OPEN".to_owned(),
            PullRequestState::Closed => "CLOSED".to_owned(),
            PullRequestState::Merged => "MERGED".to_owned(),
        });
        pr.is_draft = draft;
        pr.head_ref_oid = head_oid.to_owned();
        pr.updated_at = updated_at.to_owned();
        if !keep_checks {
            pr.status_check_rollup = None;
            pr.mergeable = None;
            pr.merge_state_status = None;
        }
        if !same_phase {
            pr.review_decision = None;
        }
        self.updated_at = parsed_updated;
        self.confirmed_at = confirmed_at;
    }

    pub fn lapses_at(&self, now: u64) -> Option<u64> {
        let state = WorktreePullRequestState::from_github(&self.pull_request)?;
        let state_until = state.holds_until(Some(self.confirmed_at));
        let open = matches!(
            state,
            WorktreePullRequestState::Open | WorktreePullRequestState::Draft
        );
        let has_conflicts = self.pull_request.merges_cleanly() == Some(false)
            || self
                .pull_request
                .merge_state_status
                .as_ref()
                .is_some_and(|status| status.0 == "DIRTY");
        let evidence_until = (open && (self.pull_request.work_review().is_some() || has_conflicts))
            .then(|| state.holds_until(Some(self.read_at)));
        let checks_until = (open && CheckStatus::of(&self.pull_request) != CheckStatus::Unknown)
            .then(|| state.holds_until(Some(self.checks_read_at())));
        [Some(state_until), evidence_until, checks_until]
            .into_iter()
            .flatten()
            .filter(|&at| at > now && at != u64::MAX)
            .min()
    }
}

/// Pull requests kept; beyond these the longest unread go first.
const KEPT: usize = 4096;

#[derive(Debug, Clone, Default)]
pub struct Observations(HashMap<(u64, PullRequestKeyOrd), Arc<Seen>>);

#[derive(Debug, Clone, PartialEq)]
struct Seen {
    updated: Option<jiff::Timestamp>,
    read: Read,
    newest: Lifecycle,
}

impl Seen {
    /// This read for a row last read at `own`, which keeps its own checks.
    fn confirming(&self, own: Read) -> Read {
        Read {
            checks_at_unix_ms: own.checks_at_unix_ms,
            ..self.read
        }
    }
}

/// What every surface shows alike of a pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Lifecycle {
    title: String,
    state: PullRequestState,
    draft: bool,
    head_oid: String,
    updated_at: String,
}

impl Lifecycle {
    fn of(row: &PullRequest) -> Self {
        Self {
            title: row.title.clone(),
            state: row.state,
            draft: row.draft,
            head_oid: row.head_oid.clone(),
            updated_at: row.updated_at.clone(),
        }
    }

    fn of_listed(found: &crate::github::PullRequest) -> Self {
        Self {
            title: found.title.clone(),
            state: found.work_state(),
            draft: found.is_draft,
            head_oid: found.head_ref_oid.clone(),
            updated_at: found.updated_at.clone(),
        }
    }

    fn open(&self) -> bool {
        self.state == PullRequestState::Open
    }
}

impl Observations {
    /// Takes the pull requests a window read, as each was read. Reports, as
    /// every taker does, whether any pull request now shows otherwise.
    pub fn take_listed<'a>(
        &mut self,
        read: impl IntoIterator<Item = (&'a crate::github::PullRequest, Option<Read>)>,
    ) -> bool {
        read.into_iter().fold(false, |changed, (found, read)| {
            self.take(read, found.url.as_str(), &found.updated_at, || {
                Lifecycle::of_listed(found)
            }) | changed
        })
    }

    pub fn take_board(&mut self, board: &Board) -> bool {
        let rows = board
            .items
            .iter()
            .filter_map(|item| item.pull_request.as_ref());
        rows.fold(false, |changed, row| self.take_row(row) | changed)
    }

    pub fn take_conversation(&mut self, list: &ConversationPullRequests) -> bool {
        let rows = list
            .pull_requests
            .iter()
            .filter_map(|row| row.pull_request.as_ref());
        rows.fold(false, |changed, row| self.take_row(row) | changed)
    }

    fn take_row(&mut self, row: &PullRequest) -> bool {
        self.take(row.read, &row.url, &row.updated_at, || Lifecycle::of(row))
    }

    fn take(
        &mut self,
        read: Option<Read>,
        url: &str,
        updated_at: &str,
        newest: impl FnOnce() -> Lifecycle,
    ) -> bool {
        let (Some(read), Some(key)) = (read, key(url)) else {
            return false;
        };
        let key = (read.reader, key);
        let updated = updated_at.parse().ok();
        let before = self.0.get(&key);
        if before.is_some_and(|known| {
            (known.updated, known.read.at_unix_ms) >= (updated, read.at_unix_ms)
        }) {
            return false;
        }
        let newest = newest();
        self.0.insert(
            key,
            Arc::new(Seen {
                updated,
                read,
                newest,
            }),
        );
        self.prune();
        true
    }

    fn prune(&mut self) {
        if self.0.len() <= KEPT {
            return;
        }
        let mut reads = self
            .0
            .values()
            .map(|seen| seen.read.at_unix_ms)
            .collect::<Vec<_>>();
        reads.sort_unstable();
        let oldest = reads[KEPT / 4];
        self.0.retain(|_, seen| seen.read.at_unix_ms > oldest);
    }

    fn seen(&self, reader: u64, url: &str) -> Option<&Seen> {
        if self.0.is_empty() {
            return None;
        }
        self.0.get(&(reader, key(url)?)).map(Arc::as_ref)
    }

    /// Whether any reader last saw the pull request merged, which it stays.
    pub fn has_merged(&self, pull_request: &PullRequestKey) -> bool {
        let pull_request = PullRequestKeyOrd::from(pull_request);
        self.0.iter().any(|((_, key), seen)| {
            seen.newest.state == PullRequestState::Merged && *key == pull_request
        })
    }

    /// Whether the pull request was merged or closed when it was last seen.
    pub fn has_finished(&self, pull_request: &PullRequestKey) -> bool {
        let pull_request = PullRequestKeyOrd::from(pull_request);
        (self.0.iter())
            .filter(|((_, key), _)| *key == pull_request)
            .max_by_key(|(_, seen)| (seen.updated, seen.read.at_unix_ms))
            .is_some_and(|(_, seen)| seen.newest.state != PullRequestState::Open)
    }

    /// When GitHub last confirmed the pull request at `url` under the same
    /// credentials as `read`: the later of `read` itself and the newest
    /// observation under `read.reader`.
    pub fn confirmed_at(&self, read: Option<Read>, url: &str) -> Option<u64> {
        let read = read?;
        Some(self.seen(read.reader, url).map_or(read.at_unix_ms, |seen| {
            read.at_unix_ms.max(seen.read.at_unix_ms)
        }))
    }

    /// `row` as the newest read of its pull request has it, when that is
    /// otherwise.
    fn pull_request(&self, row: &PullRequest) -> Option<PullRequest> {
        let seen = self.seen(row.read?.reader, &row.url)?;
        let newest = &seen.newest;
        let own = Lifecycle::of(row);
        if own == *newest {
            return None;
        }
        let same_head = own.head_oid == newest.head_oid;
        let same_phase = own.open() == newest.open();
        let newest = newest.clone();
        Some(PullRequest {
            title: newest.title,
            state: newest.state,
            draft: newest.draft,
            head_oid: newest.head_oid,
            updated_at: newest.updated_at,
            contains_local_head: row.contains_local_head && same_head,
            checks: row.checks.filter(|_| same_head && same_phase),
            review: row.review.filter(|_| same_phase),
            read: Some(seen.confirming(row.read?)),
            size: row.size.filter(|_| same_head),
            mergeable: row.mergeable.filter(|_| same_head && same_phase),
            ..row.clone()
        })
    }

    /// `board` with each card's pull request as last read by anyone.
    pub fn show_board(&self, board: &Arc<Board>, now_unix_ms: u64) -> Arc<Board> {
        let newer = board
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                let row = item.pull_request.as_ref()?;
                Some((index, self.pull_request(row)?))
            })
            .collect::<Vec<_>>();
        let mut board = board.clone();
        if newer.is_empty() {
            return board;
        }
        let shown = Arc::make_mut(&mut board);
        for (index, pull_request) in newer {
            let item = &mut shown.items[index];
            // A head read since the scan was not compared with the card's
            // commit.
            if item
                .pull_request
                .as_ref()
                .is_some_and(|scanned| scanned.head_oid != pull_request.head_oid)
            {
                item.head_comparison = item
                    .head_comparison
                    .map(|_| crate::work::HeadComparison::default());
            }
            item.pull_request = Some(PullRequest {
                // With no branch here, a merge leaves nothing behind.
                contains_local_head: pull_request.contains_local_head || item.head.is_none(),
                ..pull_request
            });
            place(item, now_unix_ms, shown.stale_after_days);
        }
        board
    }

    /// `list` with each pull request as last read by anyone.
    pub fn show_conversation(
        &self,
        list: &Arc<ConversationPullRequests>,
    ) -> Arc<ConversationPullRequests> {
        let newer = list
            .pull_requests
            .iter()
            .enumerate()
            .filter_map(|(index, row)| Some((index, self.conversation_row(row)?)))
            .collect::<Vec<_>>();
        let mut list = list.clone();
        if !newer.is_empty() {
            let shown = Arc::make_mut(&mut list);
            for (index, row) in newer {
                shown.pull_requests[index] = row;
            }
        }
        list
    }

    fn conversation_row(&self, row: &ConversationPullRequest) -> Option<ConversationPullRequest> {
        let own = row.pull_request.as_ref()?;
        let own_evidence_at = row
            .observed_at_unix_ms
            .or_else(|| own.read.map(|read| read.at_unix_ms));
        let carries_evidence = |checks: &[crate::work::Check], pr: &PullRequest| {
            !checks.is_empty()
                || pr.checks.is_some_and(|summary| summary.outcome().is_some())
                || pr.review.is_some()
        };
        if let Some(shown) = self.pull_request(own) {
            let checks = if shown.checks == own.checks {
                row.checks.clone()
            } else {
                Vec::new()
            };
            // The row says how old its checks and review are while it has any.
            let observed_at_unix_ms = if !carries_evidence(&checks, &shown) {
                own_evidence_at.max(shown.read.map(|read| read.at_unix_ms))
            } else {
                own_evidence_at
            };
            return Some(ConversationPullRequest {
                observed_at_unix_ms,
                // Its lines and changed-file count are those of the head they were counted on.
                diff: row.diff.filter(|_| shown.head_oid == own.head_oid),
                changed_files: row.changed_files.filter(|_| shown.head_oid == own.head_oid),
                checks,
                pull_request: Some(shown),
                ..row.clone()
            });
        }
        // A newer read confirming an unchanged lifecycle still extends the
        // hold on the pull request's state while pinning `observed_at_unix_ms`
        // to the original evidence time for any checks or review on this row.
        let seen = self.seen(own.read?.reader, &own.url)?;
        let own_at = own.read.map_or(0, |read| read.at_unix_ms);
        if seen.read.at_unix_ms <= own_at {
            return None;
        }
        let observed_at_unix_ms = if !carries_evidence(&row.checks, own) {
            own_evidence_at.max(Some(seen.read.at_unix_ms))
        } else {
            own_evidence_at
        };
        let mut shown = own.clone();
        shown.read = Some(seen.confirming(own.read?));
        Some(ConversationPullRequest {
            observed_at_unix_ms,
            pull_request: Some(shown),
            ..row.clone()
        })
    }

    /// Updates a row to the newest read of its pull request, and reports
    /// whether that changed it.
    pub(crate) fn show_sidebar(&self, row: &mut SidebarPullRequest) -> bool {
        let Some(seen) = row
            .reader
            .and_then(|reader| self.seen(reader, row.url.as_str()))
        else {
            return false;
        };
        // Never overwrite a newer read or GitHub lifecycle with an older
        // observation (matching `Observations::take` ordering, including
        // same-second `updated_at` ties).
        let row_updated = row
            .updated_at_unix_ms
            .and_then(|ms| i64::try_from(ms).ok())
            .and_then(|ms| jiff::Timestamp::from_millisecond(ms).ok());
        let row_read = row.confirmed_at.max(row.read_at).unwrap_or(0);
        if (row_updated, row_read) > (seen.updated, seen.read.at_unix_ms) {
            return false;
        }
        let newest = &seen.newest;
        let confirmed_at = row.confirmed_at.max(Some(seen.read.at_unix_ms));
        let same_head = row.head_oid.as_ref() == Some(&newest.head_oid);
        let own_open = matches!(
            row.state,
            Some(WorktreePullRequestState::Open | WorktreePullRequestState::Draft)
        );
        let checks = if same_head && own_open == newest.open() {
            row.checks
        } else {
            CheckStatus::Unknown
        };
        let state = Some(match newest.state {
            PullRequestState::Open if newest.draft => WorktreePullRequestState::Draft,
            PullRequestState::Open => WorktreePullRequestState::Open,
            PullRequestState::Closed => WorktreePullRequestState::Closed,
            PullRequestState::Merged => WorktreePullRequestState::Merged,
        });
        if same_head
            && (row.checks, row.state, row.draft) == (checks, state, newest.draft)
            && row.title == newest.title
            && row.confirmed_at == confirmed_at
        {
            return false;
        }
        let state_changed = row.state != state;
        (row.checks, row.state, row.draft) = (checks, state, newest.draft);
        row.title.clone_from(&newest.title);
        row.head_oid = Some(newest.head_oid.clone());
        row.confirmed_at = confirmed_at;
        if state_changed {
            row.refresh_lapsed_text();
        }
        true
    }

    /// Updates a PR browser row to the newest credential-scoped read of its
    /// pull request, extending its lifecycle confirmation while leaving its
    /// checks tied to the browser's own read time.
    pub fn show_browser(&self, row: &mut ListedPullRequest) -> bool {
        let Some(seen) = row
            .reader()
            .and_then(|reader| self.seen(reader, row.pull_request().url.as_str()))
        else {
            return false;
        };
        if (row.updated_at(), row.read_at()) > (seen.updated, seen.read.at_unix_ms) {
            return false;
        }
        let newest = &seen.newest;
        let confirmed_at = row.confirmed_at().max(seen.read.at_unix_ms);
        let own = Lifecycle::of_listed(row.pull_request());
        if own == *newest {
            return row.extend_confirmed_at(confirmed_at);
        }
        let same_head = own.head_oid == newest.head_oid;
        let same_phase = own.open() == newest.open();
        row.apply_observation(
            &newest.title,
            newest.state,
            newest.draft,
            &newest.head_oid,
            &newest.updated_at,
            seen.updated,
            same_head && same_phase,
            confirmed_at,
        );
        true
    }

    /// Updates an open review target's lifecycle metadata (`title`, `state`,
    /// `is_draft`, `updated_at`) to the newest credential-scoped read of its
    /// pull request, while keeping `head_ref_oid` tied to the diff the review
    /// actually holds. Reports whether anything changed.
    pub fn show_target(
        &self,
        pull_request: &mut Arc<crate::github::PullRequest>,
        reader: Option<u64>,
        read_at: u64,
    ) -> bool {
        let Some(seen) = reader.and_then(|reader| self.seen(reader, pull_request.url.as_str()))
        else {
            return false;
        };
        let target_updated: Option<jiff::Timestamp> = pull_request.updated_at.parse().ok();
        if (target_updated, read_at) > (seen.updated, seen.read.at_unix_ms) {
            return false;
        }
        let newest = &seen.newest;
        // A merged pull request stays merged; never let a stale same-second
        // pre-merge observation revert it.
        if pull_request.state.0 == "MERGED" && newest.state != PullRequestState::Merged {
            return false;
        }
        let state = match newest.state {
            PullRequestState::Open => "OPEN",
            PullRequestState::Closed => "CLOSED",
            PullRequestState::Merged => "MERGED",
        };
        if pull_request.title == newest.title
            && pull_request.state.0 == state
            && pull_request.is_draft == newest.draft
            && pull_request.updated_at == newest.updated_at
        {
            return false;
        }
        let pr = Arc::make_mut(pull_request);
        pr.title.clone_from(&newest.title);
        pr.state = crate::github::RemoteValue(state.to_owned());
        pr.is_draft = newest.draft;
        pr.updated_at.clone_from(&newest.updated_at);
        true
    }
}

fn place(item: &mut Item, now_unix_ms: u64, stale_after_days: u16) {
    let pin = item.pinned.then_some(item.column);
    crate::work::place(item, pin, now_unix_ms, stale_after_days);
}

fn key(url: &str) -> Option<PullRequestKeyOrd> {
    PullRequestKey::from_url(url).ok().map(|key| (&key).into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::work::{Check, CheckState, Checks, Review};

    const URL: &str = "https://github.com/acme/widgets/pull/20";

    fn row(url: &str, state: PullRequestState, updated: u32, at: u64) -> PullRequest {
        PullRequest {
            number: 20,
            title: "Retry".into(),
            url: url.into(),
            state,
            draft: false,
            head_oid: "a1".into(),
            contains_local_head: false,
            checks: None,
            review: None,
            updated_at: format!("2026-12-01T00:00:{updated:02}Z"),
            read: Some(Read::new("me", at)),
            size: None,
            created_at: None,
            mergeable: None,
        }
    }

    fn conversation_row(pull_request: PullRequest, checks: Vec<Check>) -> ConversationPullRequest {
        ConversationPullRequest {
            repository: PullRequestKey::from_url(&pull_request.url)
                .unwrap()
                .repository,
            number: 20,
            relation: crate::work::Relation::Created,
            by_subagent: false,
            current_branch: false,
            observed_at_unix_ms: pull_request.read.map(|read| read.at_unix_ms),
            pull_request: Some(pull_request),
            diff: Some(crate::work::DiffStat {
                additions: 3,
                deletions: 1,
            }),
            checks,
            changed_files: Some(4),
        }
    }

    fn shown(seen: &Observations, row: &PullRequest) -> PullRequest {
        seen.pull_request(row).unwrap_or_else(|| row.clone())
    }

    /// The newest read says, whoever made it.
    #[test]
    fn a_pull_request_that_was_opened_again_is_not_finished() {
        let mut seen = Observations::default();
        let key = PullRequestKey::from_url(URL).unwrap();
        for (state, reader, updated, finished) in [
            (PullRequestState::Closed, "me", 5, true),
            (PullRequestState::Open, "them", 6, false),
            (PullRequestState::Merged, "me", 7, true),
        ] {
            let read = Some(Read::new(reader, 1));
            seen.take_row(&PullRequest {
                read,
                ..row(URL, state, updated, 1)
            });
            assert_eq!(seen.has_finished(&key), finished, "{updated}");
        }
    }

    #[test]
    fn a_read_stands_in_only_for_the_same_pull_request_at_the_same_host() {
        let mut seen = Observations::default();
        seen.take_row(&row(URL, PullRequestState::Merged, 5, 5));
        for (url, state) in [
            (
                "https://github.com/ACME/Widgets/pull/20",
                PullRequestState::Merged,
            ),
            (
                "https://github.example/acme/widgets/pull/20",
                PullRequestState::Open,
            ),
            (
                "https://github.com:8443/acme/widgets/pull/20",
                PullRequestState::Open,
            ),
            (
                "https://github.com/acme/gadgets/pull/20",
                PullRequestState::Open,
            ),
            (
                "https://github.com/acme/widgets/pull/21",
                PullRequestState::Open,
            ),
        ] {
            let open = row(url, PullRequestState::Open, 1, 1);
            assert_eq!(shown(&seen, &open).state, state, "{url}");
        }
    }

    #[test]
    fn each_surface_keeps_its_own_checks_while_they_still_apply() {
        let detail = [Check {
            name: "build".into(),
            workflow: "ci".into(),
            state: CheckState::Pending,
            url: String::new(),
        }];
        let own = PullRequest {
            checks: Some(Checks {
                pending: 1,
                ..Default::default()
            }),
            review: Some(Review::Approved),
            size: Some(crate::work::Size {
                additions: 3,
                deletions: 1,
                files: 4,
            }),
            mergeable: Some(true),
            ..row(URL, PullRequestState::Open, 1, 1)
        };
        let listed = conversation_row(own.clone(), detail.to_vec());
        let sidebar = || {
            let mut row = SidebarPullRequest::new(
                crate::model::ProjectId::new(),
                20,
                "Retry".into(),
                URL.parse().unwrap(),
                "retry".into(),
                None,
                false,
                CheckStatus::Pending,
            )
            .read_by(own.read);
            row.state = Some(WorktreePullRequestState::Open);
            row.head_oid = Some("a1".into());
            row
        };
        let retitled = PullRequest {
            title: "Retry twice".into(),
            ..row(URL, PullRequestState::Open, 2, 2)
        };
        let pushed = PullRequest {
            head_oid: "b2".into(),
            ..retitled.clone()
        };
        let merged = row(URL, PullRequestState::Merged, 2, 2);
        for (newest, checks, review, lines) in [
            // Nothing of it moved but its title.
            (&retitled, true, true, true),
            (&pushed, false, true, false),
            // No check is left running on a finished one.
            (&merged, false, false, true),
        ] {
            let mut seen = Observations::default();
            assert!(seen.take_row(newest));
            let board = shown(&seen, &own);
            assert_eq!(board.checks, own.checks.filter(|_| checks));
            assert_eq!(board.read.unwrap().checks_at_unix_ms, 1);
            assert_eq!(board.review, own.review.filter(|_| review));
            assert_eq!(board.size, own.size.filter(|_| lines));
            assert_eq!(board.mergeable, own.mergeable.filter(|_| checks));
            let inspector = seen.conversation_row(&listed).unwrap();
            assert_eq!(
                inspector.checks.as_slice(),
                if checks { &detail[..] } else { &[] }
            );
            assert_eq!(inspector.diff.is_some(), lines);
            assert_eq!(inspector.changed_files.is_some(), lines);
            let dated = if checks || review { 1 } else { 2 };
            assert_eq!(inspector.observed_at_unix_ms, Some(dated));
            assert_eq!(inspector.pull_request.unwrap(), board);
            let mut project = sidebar();
            assert!(seen.show_sidebar(&mut project));
            assert_eq!(project.title, newest.title);
            assert_eq!(project.checks == CheckStatus::Pending, checks);
            assert!(!seen.show_sidebar(&mut project));
        }
        // Checks move without `updatedAt`: another's later read of the same
        // update extends the lifecycle hold across surfaces while leaving each
        // surface's own checks and review evidence at their original read time.
        let mut seen = Observations::default();
        assert!(seen.take_row(&own));
        let later = PullRequest {
            checks: None,
            review: None,
            read: Some(Read::new("me", 2)),
            ..own.clone()
        };
        assert!(seen.take_row(&later));
        assert!(seen.pull_request(&own).is_none());
        assert_eq!(seen.confirmed_at(own.read, &own.url), Some(2));
        let extended_conversation = seen.conversation_row(&listed).unwrap();
        assert_eq!(
            extended_conversation
                .pull_request
                .as_ref()
                .and_then(|pr| pr.read),
            Some(Read {
                checks_at_unix_ms: 1,
                ..Read::new("me", 2)
            })
        );
        assert_eq!(extended_conversation.observed_at_unix_ms, Some(1));
        assert_eq!(extended_conversation.checks, detail);
        let mut extended_sidebar = sidebar();
        assert!(seen.show_sidebar(&mut extended_sidebar));
        assert_eq!(extended_sidebar.confirmed_at, Some(2));
        assert_eq!(extended_sidebar.read_at, Some(1));
        assert_eq!(extended_sidebar.checks, CheckStatus::Pending);
        assert!(!seen.show_sidebar(&mut extended_sidebar));
        // A different credential's later read does not extend the hold.
        let other = PullRequest {
            read: Some(Read::new("other", 3)),
            ..own.clone()
        };
        assert!(seen.take_row(&other));
        assert_eq!(seen.confirmed_at(own.read, &own.url), Some(2));
    }

    #[test]
    fn an_older_read_changes_nothing() {
        let mut seen = Observations::default();
        assert!(seen.take_row(&row(URL, PullRequestState::Open, 7, 7)));
        // Asked for later, but of an older state, as a lagging search is.
        assert!(!seen.take_row(&row(URL, PullRequestState::Closed, 5, 9)));
        let own = row(URL, PullRequestState::Closed, 5, 9);
        assert_eq!(shown(&seen, &own).state, PullRequestState::Open);
    }

    #[test]
    fn a_board_read_again_to_the_same_effect_is_left_as_it_is() {
        let mut seen = Observations::default();
        let own = row(URL, PullRequestState::Open, 1, 1);
        seen.take_row(&row(URL, PullRequestState::Open, 1, 2));
        let board = Arc::new(Board {
            generated_at_unix_ms: 1,
            stale_after_days: 7,
            projects: Vec::new(),
            items: vec![Item {
                project: "/w".into(),
                project_name: "w".into(),
                key: crate::work::ItemKey::Branch("retry".into()),
                branch: Some("retry".into()),
                worktree: None,
                head: None,
                comparison: None,
                dirty: None,
                pull_request: Some(own),
                linear: None,
                sessions: Vec::new(),
                last_activity: None,
                error: None,
                column: crate::work::Column::InReview,
                derived: crate::work::Column::InReview,
                pinned: false,
                head_comparison: None,
                subject: None,
                summary: None,
                size: None,
            }],
            linear_unavailable: None,
        });
        assert!(Arc::ptr_eq(&seen.show_board(&board, 1), &board));
        // A merge of a branch with nothing here leaves nothing to land, and
        // a pin stands.
        seen.take_row(&row(URL, PullRequestState::Merged, 5, 5));
        let mut pinned = board.clone();
        let item = &mut Arc::make_mut(&mut pinned).items[0];
        (item.pinned, item.column) = (true, crate::work::Column::InProgress);
        let landed = &seen.show_board(&board, 1).items[0];
        assert_eq!(landed.column, crate::work::Column::Landed);
        let kept = &seen.show_board(&pinned, 1).items[0];
        assert_eq!(kept.column, crate::work::Column::InProgress);
        assert_eq!(kept.derived, crate::work::Column::Landed);
    }

    #[test]
    fn a_head_read_since_the_board_s_scan_is_not_compared_with_its_card() {
        let compared = Some(crate::work::HeadComparison {
            unpushed: Some(true),
            unpulled: Some(false),
        });
        let card = |head_comparison| {
            Arc::new(Board {
                generated_at_unix_ms: 1,
                stale_after_days: 7,
                projects: Vec::new(),
                items: vec![Item {
                    project: "/w".into(),
                    project_name: "w".into(),
                    key: crate::work::ItemKey::Branch("retry".into()),
                    branch: Some("retry".into()),
                    worktree: None,
                    head: None,
                    comparison: None,
                    dirty: None,
                    pull_request: Some(row(URL, PullRequestState::Open, 1, 1)),
                    linear: None,
                    sessions: Vec::new(),
                    last_activity: None,
                    error: None,
                    column: crate::work::Column::InReview,
                    derived: crate::work::Column::InReview,
                    pinned: false,
                    head_comparison,
                    subject: None,
                    summary: None,
                    size: None,
                }],
                linear_unavailable: None,
            })
        };
        let mut seen = Observations::default();
        // Read again at the same head: the comparison stands.
        seen.take_row(&PullRequest {
            title: "Retry, renamed".into(),
            ..row(URL, PullRequestState::Open, 2, 2)
        });
        let shown = seen.show_board(&card(compared), 1);
        assert_eq!(shown.items[0].head_comparison, compared);
        // Its author pushed again: neither side is known until the scan.
        seen.take_row(&PullRequest {
            head_oid: "b2".into(),
            ..row(URL, PullRequestState::Open, 3, 3)
        });
        let shown = seen.show_board(&card(compared), 1);
        assert_eq!(
            shown.items[0].head_comparison,
            Some(crate::work::HeadComparison::default())
        );
        // A card without one is left without.
        let shown = seen.show_board(&card(None), 1);
        assert_eq!(shown.items[0].head_comparison, None);
    }

    #[test]
    fn the_longest_unread_are_let_go() {
        let mut seen = Observations::default();
        let count = KEPT as u64 + 1;
        for number in 1..=count {
            let url = format!("https://github.com/acme/widgets/pull/{number}");
            seen.take_row(&row(&url, PullRequestState::Open, 1, number));
        }
        assert!(seen.0.len() <= KEPT);
        let newest = format!("https://github.com/acme/widgets/pull/{count}");
        let reader = Read::new("me", 0).reader;
        assert!(seen.seen(reader, &newest).is_some());
        assert!(
            seen.seen(reader, "https://github.com/acme/widgets/pull/1")
                .is_none()
        );
    }

    #[test]
    fn conversation_row_preserves_newer_sync_time_and_summary_check_evidence_time() {
        let mut seen = Observations::default();
        // Another surface confirmed the PR at T2 = 2_000.
        seen.take_row(&row(URL, PullRequestState::Open, 1, 2_000));

        // Bug 1a: a daemon 304 Not Modified sync observed the PR at T3 = 3_000
        // while its underlying listing read was T1 = 1_000. Updating from T2
        // must not downgrade observed_at_unix_ms from T3 to T2.
        let mut synced_row =
            conversation_row(row(URL, PullRequestState::Open, 1, 1_000), Vec::new());
        synced_row.observed_at_unix_ms = Some(3_000);
        let shown = seen.conversation_row(&synced_row).unwrap();
        assert_eq!(shown.observed_at_unix_ms, Some(3_000));
        assert_eq!(
            shown
                .pull_request
                .as_ref()
                .and_then(|pr| pr.read)
                .map(|r| r.at_unix_ms),
            Some(2_000)
        );

        // Bug 1b: a row with empty detailed `row.checks` but non-empty summary
        // `pull_request.checks` keeps its original evidence time (1_000) so
        // expired summary counts are not extended by a lifecycle-only read at T2.
        let mut with_summary = row(URL, PullRequestState::Open, 1, 1_000);
        with_summary.checks = Some(Checks {
            passed: 2,
            ..Default::default()
        });
        let compacted = conversation_row(with_summary, Vec::new());
        let shown = seen.conversation_row(&compacted).unwrap();
        assert_eq!(shown.observed_at_unix_ms, Some(1_000));
        assert_eq!(
            shown
                .pull_request
                .as_ref()
                .and_then(|pr| pr.read)
                .map(|r| r.at_unix_ms),
            Some(2_000)
        );
    }

    #[test]
    fn show_browser_and_sidebar_do_not_overwrite_newer_same_second_reads() {
        let mut seen = Observations::default();
        // Earlier read at updated_at = 2026-12-01T00:00:01Z, read_at = 1_000ms (Open, head "a1").
        seen.take_row(&row(URL, PullRequestState::Open, 1, 1_000));
        let reader = Read::new("me", 0).reader;

        // Newer browser read in the same updated_at second (read_at = 2_000ms)
        // with head "b2" and statusCheckRollup must not be overwritten by the
        // older observation (which would clear its status_check_rollup).
        let newer_pr: crate::github::PullRequest = serde_json::from_value(serde_json::json!({
            "number": 20,
            "title": "Retry",
            "url": URL,
            "state": "OPEN",
            "isDraft": false,
            "headRefName": "retry",
            "headRefOid": "b2",
            "baseRefName": "main",
            "updatedAt": "2026-12-01T00:00:01Z",
            "statusCheckRollup": [{"__typename": "CheckRun", "name": "ci", "status": "COMPLETED", "conclusion": "SUCCESS"}]
        }))
        .unwrap();
        let mut listed = ListedPullRequest::new(newer_pr, 2_000, Some(reader));
        assert!(!seen.show_browser(&mut listed));
        assert_eq!(listed.pull_request().head_ref_oid, "b2");
        assert!(listed.pull_request().status_check_rollup.is_some());

        // Same for a newer sidebar read in the same updated_at second.
        let mut sidebar = SidebarPullRequest::new(
            crate::model::ProjectId::new(),
            20,
            "Retry".into(),
            URL.parse().unwrap(),
            "retry".into(),
            None,
            false,
            CheckStatus::Passing,
        )
        .read_by(Some(Read::new("me", 2_000)));
        sidebar.state = Some(WorktreePullRequestState::Open);
        sidebar.head_oid = Some("b2".into());
        sidebar.updated_at_unix_ms = Some(
            "2026-12-01T00:00:01Z"
                .parse::<jiff::Timestamp>()
                .unwrap()
                .as_millisecond() as u64,
        );
        assert!(!seen.show_sidebar(&mut sidebar));
        assert_eq!(sidebar.head_oid.as_deref(), Some("b2"));
        assert_eq!(sidebar.checks, CheckStatus::Passing);
    }
}
