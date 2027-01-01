//! Both shells consume the same per-viewer discovery and history authority.
pub mod monitor;
use super::*;
use crate::github::review_requests::scan::History;

pub use crate::pull_request_observations::ReviewRequestsSnapshot as Snapshot;

pub(super) struct State {
    snapshot: Option<Arc<Snapshot>>,
    /// Whether anything looks for this pane's review requests. Nothing does
    /// for a repository the window doesn't watch, such as a device window's
    /// project, so there is then nothing to wait for.
    tracked: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            snapshot: None,
            tracked: true,
        }
    }
}

impl State {
    pub fn reset(&mut self) {
        self.snapshot = None;
    }
    pub fn requested(
        &self,
    ) -> &std::collections::BTreeMap<u64, crate::github::review_requests::scan::Requested> {
        static EMPTY: std::sync::LazyLock<
            std::collections::BTreeMap<u64, crate::github::review_requests::scan::Requested>,
        > = std::sync::LazyLock::new(Default::default);
        self.snapshot
            .as_ref()
            .map_or(&EMPTY, |snapshot| &snapshot.requested)
    }
    /// What to say of them over a list of `filter`. That they are being looked
    /// for matters only to a list of them, which is short until they are found.
    pub fn status(&self, filter: BrowserFilter) -> Option<&str> {
        let checking = (self.tracked
            && matches!(
                filter,
                BrowserFilter::NeedsReview | BrowserFilter::ReRequested
            ))
        .then_some("Checking review requests…");
        self.snapshot.as_ref().map_or(checking, |snapshot| {
            snapshot
                .error
                .as_deref()
                .or(checking.filter(|_| snapshot.viewer.is_none()))
        })
    }
    pub fn label(&self, number: u64) -> Option<&'static str> {
        self.requested().get(&number).map(|request| {
            if request.history == History::ReRequested {
                "Review re-requested"
            } else {
                "Needs your review"
            }
        })
    }
    pub fn confirmed_at_unix_ms(&self) -> Option<u64> {
        self.snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.confirmed_at_unix_ms)
    }
    pub fn holds(&self, now: u64) -> Holds {
        Holds::at(now, self.confirmed_at_unix_ms())
    }
    pub fn is_confirmed(&self, now: u64) -> bool {
        self.holds(now).shows(WorktreePullRequestState::Open)
    }
    pub fn lapses_at(&self, now: u64) -> Option<u64> {
        if self.requested().is_empty() {
            return None;
        }
        let until = WorktreePullRequestState::Open.holds_until(self.confirmed_at_unix_ms());
        (until > now && until != u64::MAX).then_some(until)
    }
}

impl super::State {
    /// Whether the window looks for review requests in this pane's
    /// repository; without that, the pane doesn't say it is checking.
    pub fn set_review_requests_tracked(&mut self, tracked: bool) {
        self.requests.tracked = tracked;
    }

    pub fn review_request_repository(&self) -> Option<&GitHubRepoKey> {
        self.source.as_ref().map(|source| &source.repository)
    }

    /// Shows the monitor's snapshot for this pane's repository. A pane whose
    /// source just changed has none until the next pass installs it, so this
    /// runs on every pass, and it replaces nothing that is already current.
    pub fn sync_review_requests<'a>(
        &mut self,
        snapshots: impl IntoIterator<Item = (&'a GitHubRepoKey, &'a Arc<Snapshot>)>,
    ) {
        let snapshot = self.source.as_ref().and_then(|source| {
            snapshots.into_iter().find_map(|(key, snapshot)| {
                key.same_repository(&source.repository).then_some(snapshot)
            })
        });
        let current = match (&self.requests.snapshot, snapshot) {
            (Some(shown), Some(snapshot)) => Arc::ptr_eq(shown, snapshot),
            (shown, snapshot) => shown.is_none() && snapshot.is_none(),
        };
        if !current {
            self.requests.snapshot = snapshot.cloned();
        }
    }
}
