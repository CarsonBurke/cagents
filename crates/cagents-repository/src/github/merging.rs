//! Merging a pull request: whether GitHub says it is ready, and the merge
//! itself, at the commit it was judged by.

use super::*;

/// How a merge lands a pull request's commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeMethod {
    Merge,
    Squash,
    Rebase,
}

impl MergeMethod {
    fn from_github(value: &str) -> Option<Self> {
        match value {
            "MERGE" => Some(Self::Merge),
            "SQUASH" => Some(Self::Squash),
            "REBASE" => Some(Self::Rebase),
            _ => None,
        }
    }

    fn to_github(self) -> &'static str {
        match self {
            Self::Merge => "MERGE",
            Self::Squash => "SQUASH",
            Self::Rebase => "REBASE",
        }
    }
}

/// Where a pull request stands with its repository's rules, as GitHub sums it
/// up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeStatus {
    Ready,
    /// The rules allow it, but not every check has passed.
    ChecksUnmet,
    /// The repository's rules hold it back.
    Blocked,
    /// Its branch has to be brought up to date first.
    Behind,
    Conflicts,
    Draft,
    /// GitHub is still working it out, or said something this doesn't know.
    Unknown,
}

/// What the checks on a pull request's last commit amount to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChecksOutcome {
    Passed,
    Running,
    Failed,
}

/// Whether GitHub says a pull request can be merged by the signed-in account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mergeability {
    pub status: MergeStatus,
    /// `None` when its last commit has no checks.
    pub checks: Option<ChecksOutcome>,
    /// The way GitHub offers this account first, which the repository allows.
    pub method: MergeMethod,
    pub permitted: bool,
}

impl Mergeability {
    /// Reads it from a query's `repository`, with its `viewerPermission` and
    /// `viewerDefaultMergeMethod`, and its `pullRequest`'s `mergeStateStatus`
    /// and last commit's `statusCheckRollup`. `None` when the answer lacks it.
    pub(super) fn read(repository: &serde_json::Value) -> Option<Self> {
        let text = |pointer: &str| {
            repository
                .pointer(pointer)
                .and_then(serde_json::Value::as_str)
        };
        Some(Self {
            status: match text("/pullRequest/mergeStateStatus")? {
                "CLEAN" | "HAS_HOOKS" => MergeStatus::Ready,
                "UNSTABLE" => MergeStatus::ChecksUnmet,
                "BLOCKED" => MergeStatus::Blocked,
                "BEHIND" => MergeStatus::Behind,
                "DIRTY" => MergeStatus::Conflicts,
                "DRAFT" => MergeStatus::Draft,
                _ => MergeStatus::Unknown,
            },
            checks: text("/pullRequest/commits/nodes/0/commit/statusCheckRollup/state").map(
                |state| match state {
                    "SUCCESS" => ChecksOutcome::Passed,
                    "FAILURE" | "ERROR" => ChecksOutcome::Failed,
                    _ => ChecksOutcome::Running,
                },
            ),
            method: MergeMethod::from_github(text("/viewerDefaultMergeMethod")?)?,
            permitted: matches!(text("/viewerPermission")?, "WRITE" | "MAINTAIN" | "ADMIN"),
        })
    }
}

impl<E: ProcessExecutor> GitHubService<E> {
    /// Merges a pull request as long as its branch is still at `head`, once
    /// and never later: GitHub refuses it while it isn't ready.
    pub(super) fn merge_at(
        &self,
        repository: &GitHubRepoKey,
        pull_request_id: &str,
        head: &str,
        method: MergeMethod,
        cancellation: &CancellationToken,
    ) -> Result<ReviewMutationOutcome<()>, GitHubError> {
        validate_node_id("pull_request_id", pull_request_id)?;
        validate_review_oid(head)?;
        let outcome = self.mutate(
            repository,
            "mutation($pullRequest:ID!,$head:GitObjectID!,$method:PullRequestMergeMethod!){mergePullRequest(input:{pullRequestId:$pullRequest,expectedHeadOid:$head,mergeMethod:$method}){pullRequest{id state}}}",
            vec![
                ("pullRequest", pull_request_id.into()),
                ("head", head.into()),
                ("method", method.to_github().into()),
            ],
            "/mergePullRequest/pullRequest",
            cancellation,
        )?;
        Ok(outcome.map(drop))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn answer(status: &str, checks: Option<&str>, permission: &str) -> serde_json::Value {
        json!({
            "viewerPermission": permission,
            "viewerDefaultMergeMethod": "SQUASH",
            "pullRequest": {
                "mergeStateStatus": status,
                "commits": {"nodes": [{"commit": {
                    "statusCheckRollup": checks.map(|state| json!({"state": state})),
                }}]},
            },
        })
    }

    #[test]
    fn only_what_github_calls_mergeable_is_ready() {
        for (status, expected) in [
            ("CLEAN", MergeStatus::Ready),
            ("HAS_HOOKS", MergeStatus::Ready),
            ("UNSTABLE", MergeStatus::ChecksUnmet),
            ("BLOCKED", MergeStatus::Blocked),
            ("BEHIND", MergeStatus::Behind),
            ("DIRTY", MergeStatus::Conflicts),
            ("DRAFT", MergeStatus::Draft),
            ("UNKNOWN", MergeStatus::Unknown),
            ("SOMETHING_NEW", MergeStatus::Unknown),
        ] {
            let read = Mergeability::read(&answer(status, None, "WRITE")).unwrap();
            assert_eq!(read.status, expected, "{status}");
            assert_eq!((read.checks, read.method), (None, MergeMethod::Squash));
        }
    }

    #[test]
    fn checks_and_permission_are_read_with_it() {
        for (state, expected) in [
            ("SUCCESS", ChecksOutcome::Passed),
            ("FAILURE", ChecksOutcome::Failed),
            ("ERROR", ChecksOutcome::Failed),
            ("PENDING", ChecksOutcome::Running),
            ("EXPECTED", ChecksOutcome::Running),
        ] {
            let read = Mergeability::read(&answer("CLEAN", Some(state), "ADMIN")).unwrap();
            assert_eq!(read.checks, Some(expected), "{state}");
        }
        for (permission, permitted) in [
            ("ADMIN", true),
            ("MAINTAIN", true),
            ("WRITE", true),
            ("TRIAGE", false),
            ("READ", false),
        ] {
            let read = Mergeability::read(&answer("CLEAN", None, permission)).unwrap();
            assert_eq!(read.permitted, permitted, "{permission}");
        }
        assert_eq!(Mergeability::read(&json!({"pullRequest": {}})), None);
    }
}
