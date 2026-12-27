//! Pull requests as the Work board, a conversation's list and a window show
//! them, whoever read them.

use super::PullRequest;
use crate::work::{
    self, Check, CheckOutcome, CheckState, Checks, DiffStat, PullRequestState, Read, Review, Size,
};

/// A read of GitHub under way.
pub struct Reading {
    credential: Option<String>,
    pub at_unix_ms: u64,
}

impl Reading {
    pub fn start() -> Self {
        Self {
            credential: crate::github_status::credential_fingerprint().ok(),
            at_unix_ms: super::sidebar::unix_ms(),
        }
    }

    /// What it was, unless the account changed meanwhile.
    pub fn finish(&self) -> Option<Read> {
        let credential = self.credential.as_deref()?;
        (crate::github_status::credential_fingerprint().ok()? == credential)
            .then(|| Read::new(credential, self.at_unix_ms))
    }
}

impl PullRequest {
    pub fn work_state(&self) -> PullRequestState {
        match self.state.0.as_str() {
            "OPEN" => PullRequestState::Open,
            "MERGED" => PullRequestState::Merged,
            _ => PullRequestState::Closed,
        }
    }

    /// What the board and lists show of it. Not yet dated by a read.
    pub fn to_work(&self, contains_local_head: bool) -> work::PullRequest {
        let review = self.work_review();
        work::PullRequest {
            number: self.number,
            title: self.title.clone(),
            url: self.url.to_string(),
            state: self.work_state(),
            draft: self.is_draft,
            head_oid: self.head_ref_oid.clone(),
            contains_local_head,
            checks: self.check_counts(),
            review,
            updated_at: self.updated_at.clone(),
            read: None,
            size: self.work_size(),
            created_at: self.created_at.clone(),
            mergeable: self.merges_cleanly(),
        }
    }

    /// How many of the checks listed for it are in each state.
    fn listed_counts(&self) -> Checks {
        let mut checks = Checks::default();
        for state in self.check_states() {
            *match state.unwrap_or(UNKNOWN_CHECK) {
                CheckState::Passed => &mut checks.passed,
                CheckState::Failed => &mut checks.failed,
                CheckState::Pending => &mut checks.pending,
                CheckState::Cancelled => &mut checks.cancelled,
                CheckState::Skipped => &mut checks.skipped,
            } += 1;
        }
        checks
    }

    /// GitHub's verdict over all its checks, where a listing asked.
    fn check_verdict(&self) -> Option<&str> {
        self.status_check_state
            .as_ref()
            .map(|state| state.0.as_str())
    }

    /// Whether a later run replaced one of the checks listed for it.
    pub fn lists_replaced_checks(&self) -> bool {
        self.check_summaries().len() < self.status_check_rollup.as_ref().map_or(0, Vec::len)
    }

    /// Whether the checks listed for it show why GitHub's verdict isn't that
    /// they passed. Without a verdict there is nothing to show.
    pub fn lists_its_verdict(&self) -> bool {
        self.verdict_shows_in(&self.listed_counts())
    }

    /// As [`Self::lists_its_verdict`], of the checks `listed` for it.
    fn verdict_shows_in(&self, listed: &Checks) -> bool {
        match self.check_verdict() {
            Some("FAILURE" | "ERROR") => listed.failed > 0 || listed.cancelled > 0,
            Some("PENDING" | "EXPECTED") => listed.failed > 0 || listed.pending > 0,
            _ => true,
        }
    }

    /// How many of its checks are in each state. `None` where a listing read
    /// no rollup: its checks are unknown, not absent.
    fn check_counts(&self) -> Option<Checks> {
        self.status_check_rollup.as_ref()?;
        let mut checks = self.listed_counts();
        // Checks GitHub did not list still count toward its verdict: one
        // beyond them that fails or runs is at least one more of those.
        // GitHub's FAILURE also covers a cancelled or timed-out check, which
        // a full listing would count as cancelled; past the listed checks
        // there is no telling, so it counts as the failure GitHub reports.
        // Unless GitHub says they all passed, they have yet to.
        let unlisted = self.has_unlisted_checks();
        match self.check_verdict() {
            Some("SUCCESS") => {}
            Some("FAILURE" | "ERROR") if unlisted => checks.failed = checks.failed.max(1),
            _ if unlisted => checks.pending = checks.pending.max(1),
            _ if self.verdict_shows_in(&checks) => {}
            // GitHub's FAILURE stays over a replaced check, and hides whether
            // a required one has yet to report.
            Some("FAILURE") if self.lists_replaced_checks() => {
                let merge_state = self.merge_state_status.as_ref();
                if !required_checks_reported(merge_state.map(|state| state.0.as_str())) {
                    checks.pending = checks.pending.max(1);
                }
            }
            Some("FAILURE" | "ERROR") => checks.failed = 1,
            // A required check that never reported isn't listed or counted.
            _ => checks.pending = 1,
        }
        Some(checks)
    }

    /// What its checks come to together, or `None` when they are unknown or
    /// it has none.
    pub fn check_outcome(&self) -> Option<CheckOutcome> {
        self.check_counts()?.outcome()
    }

    /// What its reviewers decided, when GitHub says.
    pub fn work_review(&self) -> Option<Review> {
        self.review_decision
            .as_ref()
            .and_then(|decision| match decision.0.as_str() {
                "APPROVED" => Some(Review::Approved),
                "CHANGES_REQUESTED" => Some(Review::ChangesRequested),
                "REVIEW_REQUIRED" => Some(Review::Required),
                _ => None,
            })
    }

    /// Whether it merges into its base without conflicts: `None` while
    /// GitHub is still working that out, or where a listing did not ask.
    pub fn merges_cleanly(&self) -> Option<bool> {
        match self.mergeable.as_ref().map(|state| state.0.as_str()) {
            Some("MERGEABLE") => Some(true),
            Some("CONFLICTING") => Some(false),
            _ if self
                .merge_state_status
                .as_ref()
                .is_some_and(|state| state.0 == "DIRTY") =>
            {
                Some(false)
            }
            _ => None,
        }
    }

    /// The lines and files it changes, when they were read.
    fn work_size(&self) -> Option<Size> {
        Some(Size {
            additions: self.additions?,
            deletions: self.deletions?,
            files: self.changed_files?,
        })
    }

    /// The lines it adds and removes, when they were read.
    pub fn work_diff(&self) -> Option<DiffStat> {
        self.additions
            .zip(self.deletions)
            .map(|(additions, deletions)| DiffStat {
                additions,
                deletions,
            })
    }

    /// Its head's checks, failing first.
    pub fn work_checks(&self) -> Vec<Check> {
        let mut checks = self
            .check_summaries()
            .into_iter()
            .map(|check| Check {
                state: check.work_state().unwrap_or(UNKNOWN_CHECK),
                name: check.name,
                workflow: check.workflow,
                url: check.link.to_string(),
            })
            .collect::<Vec<_>>();
        checks.sort_by(|a, b| {
            a.state
                .cmp(&b.state)
                .then_with(|| a.workflow.cmp(&b.workflow))
                .then_with(|| a.name.cmp(&b.name))
        });
        checks
    }
}

/// What a check counts as that GitHub gives a state this doesn't know: it has
/// not passed as far as anyone here can tell, so it is still to.
const UNKNOWN_CHECK: CheckState = CheckState::Pending;

/// Whether GitHub's merge state rules out a required check that has yet to
/// report. Only a pull request that can merge does: `BLOCKED` can be for that
/// or a review, and the others don't say.
pub(crate) fn required_checks_reported(merge_state: Option<&str>) -> bool {
    matches!(merge_state, Some("CLEAN" | "HAS_HOOKS" | "UNSTABLE"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::{RemoteValue, fixture_pull_request};

    fn listing(states: &[&str]) -> PullRequest {
        let mut pull_request = fixture_pull_request(7);
        pull_request.status_check_rollup = Some(
            serde_json::from_value(
                states
                    .iter()
                    .map(|state| {
                        serde_json::json!({
                            "__typename": "StatusContext", "context": state, "state": state,
                        })
                    })
                    .collect(),
            )
            .unwrap(),
        );
        pull_request
    }

    #[test]
    fn an_unrecognised_check_never_reads_as_passing() {
        for states in [&["SUCCESS", "NEW_STATE"][..], &["NEW_STATE"]] {
            let pull_request = listing(states);
            assert_eq!(pull_request.check_outcome(), Some(CheckOutcome::Pending));
            // It is named among the checks as it is counted.
            let checks = pull_request.work_checks();
            assert_eq!(checks.len(), states.len());
            assert_eq!(
                (checks[0].name.as_str(), checks[0].state),
                ("NEW_STATE", CheckState::Pending)
            );
        }
        assert_eq!(
            listing(&["FAILURE", "NEW_STATE"]).check_outcome(),
            Some(CheckOutcome::Failing)
        );
        // None is not one that has yet to pass.
        assert_eq!(listing(&[]).check_outcome(), None);
        assert_eq!(fixture_pull_request(7).check_outcome(), None);
    }

    #[test]
    fn unlisted_checks_never_read_as_passing_unless_github_says_so() {
        let mut pull_request = listing(&["SUCCESS"]);
        pull_request.status_check_count = Some(2);
        for (state, outcome) in [
            (None, CheckOutcome::Pending),
            (Some("NEW_STATE"), CheckOutcome::Pending),
            (Some("PENDING"), CheckOutcome::Pending),
            (Some("FAILURE"), CheckOutcome::Failing),
            (Some("SUCCESS"), CheckOutcome::Passing),
        ] {
            pull_request.status_check_state = state.map(|state| RemoteValue(state.into()));
            assert_eq!(pull_request.check_outcome(), Some(outcome), "{state:?}");
        }
        // Listed, they all speak for themselves.
        pull_request.status_check_count = Some(1);
        pull_request.status_check_state = None;
        assert_eq!(pull_request.check_outcome(), Some(CheckOutcome::Passing));
    }

    #[test]
    fn a_verdict_the_listed_checks_dont_show_still_counts() {
        for (states, verdict, outcome) in [
            // A required check never reported.
            (&["SUCCESS"][..], "EXPECTED", CheckOutcome::Pending),
            (&["SUCCESS"], "PENDING", CheckOutcome::Pending),
            (&[], "EXPECTED", CheckOutcome::Pending),
            (&["FAILURE"], "PENDING", CheckOutcome::Failing),
            (&["SUCCESS"], "SUCCESS", CheckOutcome::Passing),
            (&["SUCCESS"], "FAILURE", CheckOutcome::Failing),
            (&["SUCCESS", "PENDING"], "FAILURE", CheckOutcome::Failing),
            // The board keeps a cancelled check apart from a failure.
            (
                &["SUCCESS", "CANCELLED"],
                "FAILURE",
                CheckOutcome::Cancelled,
            ),
        ] {
            let mut pull_request = listing(states);
            pull_request.status_check_count = Some(states.len() as u64);
            pull_request.status_check_state = Some(RemoteValue(verdict.into()));
            assert_eq!(
                pull_request.check_outcome(),
                Some(outcome),
                "{verdict} over {states:?}"
            );
        }
        // One already running is the one GitHub means.
        let mut running = listing(&["PENDING"]);
        running.status_check_state = Some(RemoteValue("PENDING".into()));
        assert_eq!(running.check_counts().map(|checks| checks.pending), Some(1));
    }

    #[test]
    fn a_replaced_check_reads_as_passing_only_when_no_required_one_can_be_missing() {
        let run = |conclusion: &str, minute: u8| {
            let at = format!("2026-12-01T10:{minute:02}:00Z");
            serde_json::json!({
                "__typename": "CheckRun", "name": "test", "status": "COMPLETED",
                "conclusion": conclusion, "startedAt": at, "completedAt": at,
                "workflowName": "CI", "event": "push",
            })
        };
        let mut pull_request = listing(&[]);
        pull_request.status_check_rollup = Some(
            serde_json::from_value(serde_json::json!([run("CANCELLED", 1), run("SUCCESS", 5)]))
                .unwrap(),
        );
        pull_request.status_check_state = Some(RemoteValue("FAILURE".into()));
        for (merge_state, outcome) in [
            (Some("UNSTABLE"), CheckOutcome::Passing),
            (Some("CLEAN"), CheckOutcome::Passing),
            (Some("BLOCKED"), CheckOutcome::Pending),
            (Some("UNKNOWN"), CheckOutcome::Pending),
            (None, CheckOutcome::Pending),
        ] {
            pull_request.merge_state_status = merge_state.map(|state| RemoteValue(state.into()));
            assert_eq!(
                pull_request.check_outcome(),
                Some(outcome),
                "{merge_state:?}"
            );
        }
    }

    #[test]
    fn merges_cleanly_reads_conflicting_and_dirty_merge_states() {
        for (mergeable, merge_state, expected) in [
            (Some("MERGEABLE"), None, Some(true)),
            (Some("CONFLICTING"), None, Some(false)),
            (Some("UNKNOWN"), Some("DIRTY"), Some(false)),
            (None, Some("DIRTY"), Some(false)),
            (Some("UNKNOWN"), Some("CLEAN"), None),
            (None, Some("BLOCKED"), None),
            (None, None, None),
        ] {
            let mut pull_request = fixture_pull_request(7);
            pull_request.mergeable = mergeable.map(|state| RemoteValue(state.into()));
            pull_request.merge_state_status = merge_state.map(|state| RemoteValue(state.into()));
            assert_eq!(
                pull_request.merges_cleanly(),
                expected,
                "mergeable={mergeable:?}, merge_state={merge_state:?}"
            );
        }
    }
}
