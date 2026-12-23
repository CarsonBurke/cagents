use super::*;
use serde_json::json;

const HEAD: &str = "4505df5630b8da70ceb3767bfa5e7f79fc2de489";

/// GitHub while it works out whether #7 can be merged: what it says at each
/// read, and the last of it after that. It lets the person merge regardless.
struct Settling {
    says: Mutex<Vec<(&'static str, Option<&'static str>)>>,
    reads: Mutex<usize>,
    merges: Mutex<usize>,
}

impl ProcessExecutor for Settling {
    fn execute(
        &self,
        command: &CommandSpec,
        _: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        let is_merge = command
            .arguments
            .iter()
            .any(|argument| argument.to_string_lossy().starts_with("query=mutation"));
        let body = if is_merge {
            *self.merges.lock().unwrap() += 1;
            json!({"data": {"mergePullRequest": {"pullRequest": {"id": "PR_7", "state": "MERGED"}}}})
        } else {
            *self.reads.lock().unwrap() += 1;
            let mut says = self.says.lock().unwrap();
            let (status, review) = if says.len() > 1 {
                says.remove(0)
            } else {
                says[0]
            };
            let none = json!({"nodes": [], "pageInfo": {"hasNextPage": false, "endCursor": null}});
            json!({"data": {"viewer": {"login": "me"}, "repository": {
                "viewerPermission": "ADMIN", "viewerDefaultMergeMethod": "SQUASH",
                "pullRequest": {
                    "id": "PR_7", "number": 7, "title": "Fix it", "state": "OPEN",
                    "headRefName": "fix", "headRefOid": HEAD,
                    "baseRefName": "main", "baseRefOid": "b".repeat(40),
                    "updatedAt": "2026-01-01T00:00:00Z",
                    "url": "https://settling.invalid/o/r/pull/7",
                    "viewerDidAuthor": true, "reviewDecision": review,
                    "mergeStateStatus": status, "commits": {"nodes": []},
                    "reviews": none, "files": none,
                },
            }}})
        };
        Ok(ProcessOutput {
            success: true,
            exit_code: Some(0),
            signal: None,
            stdout: body.to_string().into_bytes(),
            stderr: Vec::new(),
        })
    }
}

/// What came of merging it, and how often it was read and merged.
fn merge(says: &[(&'static str, Option<&'static str>)]) -> (DecisionOutcome, usize, usize) {
    let github = Arc::new(Settling {
        says: Mutex::new(says.to_vec()),
        reads: Mutex::default(),
        merges: Mutex::default(),
    });
    let repository = GitHubRepoKey::new("settling.invalid", None, "o", "r").unwrap();
    let outcome = merge_once_settled(
        &GitHubService::new("gh", Arc::clone(&github)),
        &PullRequestKey::new(repository, 7).unwrap(),
        HEAD,
        "main",
        &[Duration::ZERO; 3],
        &CancellationToken::new(),
    );
    let (reads, merges) = (
        *github.reads.lock().unwrap(),
        *github.merges.lock().unwrap(),
    );
    (outcome, reads, merges)
}

/// GitHub would let an administrator merge it without the review its rules
/// ask for, so nothing is sent before it has said that it is ready.
#[test]
fn only_what_github_said_is_ready_is_merged() {
    let refused = |reason: &str| DecisionOutcome::Refused(reason.into());
    assert_eq!(merge(&[("CLEAN", None)]), (DecisionOutcome::Done, 1, 1));
    assert_eq!(
        merge(&[("UNKNOWN", None), ("UNKNOWN", None), ("CLEAN", None)]),
        (DecisionOutcome::Done, 3, 1)
    );
    let review = Some("REVIEW_REQUIRED");
    assert_eq!(
        merge(&[("UNKNOWN", review), ("BLOCKED", review)]),
        (refused("it needs an approving review"), 2, 0)
    );
    assert_eq!(
        merge(&[("UNKNOWN", None)]),
        (
            refused("GitHub is still working out whether it can be"),
            4,
            0
        )
    );
}
