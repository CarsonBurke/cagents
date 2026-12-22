//! Pull requests as the Work board, a conversation's list and a window show
//! them, whoever read them.

use super::PullRequest;
use crate::work::{
    self, Check, CheckState, Checks, DiffStat, PullRequestState, Read, Review, Size,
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
        // Only the open listing reads rollups; elsewhere checks are unknown,
        // not absent.
        let checks = self.status_check_rollup.as_ref().map(|_| {
            let mut checks = Checks::default();
            for check in self.check_summaries() {
                match check.work_state() {
                    Some(CheckState::Passed) => checks.passed += 1,
                    Some(CheckState::Failed) => checks.failed += 1,
                    Some(CheckState::Pending) => checks.pending += 1,
                    Some(CheckState::Cancelled) => checks.cancelled += 1,
                    Some(CheckState::Skipped) => checks.skipped += 1,
                    None => {}
                }
            }
            // Checks GitHub did not list still count toward its verdict: one
            // beyond them that fails or runs is at least one more of those.
            // GitHub's FAILURE also covers a cancelled or timed-out check, which
            // a full listing would count as cancelled; past the listed checks
            // there is no telling, so it counts as the failure GitHub reports.
            let unlisted = self.has_unlisted_checks();
            match self
                .status_check_state
                .as_ref()
                .map(|state| state.0.as_str())
            {
                Some("FAILURE" | "ERROR") if unlisted && checks.failed == 0 => checks.failed = 1,
                Some("PENDING" | "EXPECTED") if unlisted && checks.pending == 0 => {
                    checks.pending = 1
                }
                _ => {}
            }
            checks
        });
        let review = self.work_review();
        work::PullRequest {
            number: self.number,
            title: self.title.clone(),
            url: self.url.to_string(),
            state: self.work_state(),
            draft: self.is_draft,
            head_oid: self.head_ref_oid.clone(),
            contains_local_head,
            checks,
            review,
            updated_at: self.updated_at.clone(),
            read: None,
            size: self.work_size(),
            created_at: self.created_at.clone(),
            mergeable: self.merges_cleanly(),
        }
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
        match self.mergeable.as_ref()?.0.as_str() {
            "MERGEABLE" => Some(true),
            "CONFLICTING" => Some(false),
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
            .filter_map(|check| {
                let state = check.work_state()?;
                Some(Check {
                    name: check.name,
                    workflow: check.workflow,
                    state,
                    url: check.link.to_string(),
                })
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
