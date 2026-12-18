//! The pull request of each checked-out branch that a listing didn't show,
//! asked of GitHub for many branches in one request.
//!
//! GitHub prices a GraphQL query by the connections it pages through, not
//! by the rows they return: each branch here is one `pullRequests` connection
//! of scalar fields, so a batch of them costs one point, where `gh pr list
//! --head` costs three for a single branch, for the labels and checks it
//! lists.
use super::*;

/// Branches asked about per request: fifty connections, which GitHub prices
/// at one point.
pub const BRANCH_HEAD_BATCH: usize = 50;

/// A pull request's identity and what a row shows of it. The aggregate check
/// state comes through the head branch, an object rather than a connection,
/// so it costs nothing; a pull request whose branch is gone or has moved on
/// shows its checks as unknown.
pub(super) const BRANCH_HEAD_FIELDS: &str = "id number title state isDraft headRefName headRefOid baseRefName baseRefOid author{login} updatedAt mergedAt closedAt url reviewDecision mergeable additions deletions changedFiles headRepository{name owner{login}} headRef{target{...on Commit{oid statusCheckRollup{state}}}}";

/// How many pull requests one branch's lookup reads. A branch with this many
/// or more, such as a fork's `main`, can't be resolved safely.
const BRANCH_CANDIDATES: usize = 100;

/// A checked-out branch, from the repository its upstream names, at its
/// local head commit.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BranchHead {
    pub head_repository: GitHubRepoKey,
    pub branch: String,
    pub head_oid: String,
}

/// What GitHub said of one checked-out branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BranchPullRequest {
    /// The pull request at its commit, else the only one from its source
    /// repository.
    Found(Box<PullRequest>),
    /// None that is safely this checkout's: none at all, several at its
    /// commit, or too many to tell apart.
    Missing,
    /// GitHub didn't answer; ask again later.
    Unanswered,
}

/// How long shared cross-process branch-head resolutions remain fresh.
/// Merged PRs at an exact head commit stay valid for a day; open PRs and
/// missing lookups refresh every 5 minutes (and any local push moves
/// `head_oid`, immediately missing the cache).
const SHARED_BRANCH_HEAD_OPEN_TTL_SECS: u64 = 5 * 60;
const SHARED_BRANCH_HEAD_CLOSED_TTL_SECS: u64 = 6 * 60 * 60;
const SHARED_BRANCH_HEAD_MERGED_TTL_SECS: u64 = 24 * 60 * 60;

fn branch_head_ttl_secs(answer: &BranchPullRequest) -> Option<u64> {
    match answer {
        BranchPullRequest::Found(pr) => Some(match pr.work_state() {
            crate::work::PullRequestState::Merged => SHARED_BRANCH_HEAD_MERGED_TTL_SECS,
            crate::work::PullRequestState::Closed => SHARED_BRANCH_HEAD_CLOSED_TTL_SECS,
            crate::work::PullRequestState::Open => SHARED_BRANCH_HEAD_OPEN_TTL_SECS,
        }),
        BranchPullRequest::Missing => Some(SHARED_BRANCH_HEAD_OPEN_TTL_SECS),
        BranchPullRequest::Unanswered => None,
    }
}

impl<E: ProcessExecutor> GitHubService<E> {
    /// Resolves each attached checkout's pull request, in the order given,
    /// with one request per [`BRANCH_HEAD_BATCH`] uncached branches. Fresh
    /// cross-process answers from `repo_cache` (`cagentsd` or another window)
    /// are served without spawning `gh`. Once a request fails, such as for a
    /// spent quota, the rest go unasked.
    pub fn resolve_branch_heads(
        &self,
        repository: &GitHubRepoKey,
        heads: &[BranchHead],
        cancellation: &CancellationToken,
    ) -> Vec<BranchPullRequest> {
        if heads.is_empty() {
            return Vec::new();
        }
        let shared_ctx = (!cancellation.is_cancelled())
            .then(|| {
                Some((
                    polling::shared_root()?,
                    crate::github_status::credential_fingerprint().ok()?,
                ))
            })
            .flatten();
        let disk_keys = shared_ctx.as_ref().map(|(_, credential)| {
            heads
                .iter()
                .map(|head| {
                    repo_cache::branch_head_fingerprint(
                        credential,
                        repository,
                        &head.head_repository,
                        &head.branch,
                        &head.head_oid,
                    )
                })
                .collect::<Vec<_>>()
        });
        let now_unix = polling::now();
        let mut answers: Vec<Option<BranchPullRequest>> = match (&shared_ctx, &disk_keys) {
            (Some((root, _)), Some(keys)) => repo_cache::lookup_branch_heads(root, keys, now_unix)
                .into_iter()
                .map(|hit| {
                    hit.map(|cached| match cached.pull_request {
                        Some(pr) => BranchPullRequest::Found(Box::new(pr)),
                        None => BranchPullRequest::Missing,
                    })
                })
                .collect(),
            _ => vec![None; heads.len()],
        };
        let miss_indices: Vec<usize> = answers
            .iter()
            .enumerate()
            .filter_map(|(index, answer)| answer.is_none().then_some(index))
            .collect();
        let mut updates = Vec::new();
        let mut failed = false;
        for chunk in miss_indices.chunks(BRANCH_HEAD_BATCH) {
            failed = failed || cancellation.is_cancelled();
            let batch_heads: Vec<BranchHead> =
                chunk.iter().map(|&index| heads[index].clone()).collect();
            let batch_answers = match (!failed)
                .then(|| self.branch_head_batch(repository, &batch_heads, cancellation))
                .and_then(Result::ok)
            {
                Some(batch) => batch,
                None => {
                    failed = true;
                    vec![BranchPullRequest::Unanswered; chunk.len()]
                }
            };
            let recorded_at = polling::now();
            for (&index, answer) in chunk.iter().zip(batch_answers) {
                if let (Some(keys), Some(ttl)) = (&disk_keys, branch_head_ttl_secs(&answer)) {
                    let pull_request = match &answer {
                        BranchPullRequest::Found(pr) => Some((**pr).clone()),
                        BranchPullRequest::Missing => None,
                        BranchPullRequest::Unanswered => unreachable!(),
                    };
                    updates.push((
                        keys[index].clone(),
                        repo_cache::CachedBranchHead {
                            recorded_at,
                            expires_at: recorded_at.saturating_add(ttl),
                            pull_request,
                        },
                    ));
                }
                answers[index] = Some(answer);
            }
        }
        if let Some((root, _)) = shared_ctx
            && !updates.is_empty()
        {
            let _ = repo_cache::record_branch_heads(&root, updates, polling::now());
        }
        answers
            .into_iter()
            .map(|answer| answer.unwrap_or(BranchPullRequest::Unanswered))
            .collect()
    }

    fn branch_head_batch(
        &self,
        repository: &GitHubRepoKey,
        heads: &[BranchHead],
        cancellation: &CancellationToken,
    ) -> Result<Vec<BranchPullRequest>, GitHubError> {
        let query = branch_heads_query(heads.len());
        let names = (0..heads.len())
            .map(|index| format!("b{index}"))
            .collect::<Vec<_>>();
        let mut variables = vec![
            ("owner", repository.owner.as_str().into()),
            ("name", repository.name.as_str().into()),
        ];
        variables.extend(
            names
                .iter()
                .zip(heads)
                .map(|(name, head)| (name.as_str(), head.branch.as_str().into())),
        );
        let data = self.graphql(repository, &query, variables, cancellation)?;
        Ok(heads
            .iter()
            .zip(&names)
            .map(|(head, name)| {
                let Some(nodes) = data
                    .pointer(&format!("/repository/{name}/nodes"))
                    .and_then(serde_json::Value::as_array)
                else {
                    return BranchPullRequest::Unanswered;
                };
                match nodes
                    .iter()
                    .cloned()
                    .map(|node| decode_branch_pull_request(node, repository))
                    .collect::<Result<Vec<_>, _>>()
                {
                    Ok(candidates) => select_branch_head(candidates, head),
                    Err(_) => BranchPullRequest::Unanswered,
                }
            })
            .collect())
    }
}

/// One aliased `pullRequests` connection per branch, each named by a
/// variable so a branch name never becomes query text.
fn branch_heads_query(branches: usize) -> String {
    let mut parameters = String::new();
    let mut connections = String::new();
    for index in 0..branches {
        parameters.push_str(&format!(",$b{index}:String!"));
        connections.push_str(&format!(
            " b{index}:pullRequests(headRefName:$b{index},first:{BRANCH_CANDIDATES},orderBy:{{field:UPDATED_AT,direction:DESC}}){{nodes{{{BRANCH_HEAD_FIELDS}}}}}"
        ));
    }
    format!(
        "query CagentsBranchPullRequests($owner:String!,$name:String!{parameters}){{rateLimit{{cost}} repository(owner:$owner,name:$name){{{connections}}}}}"
    )
}

/// A row read with [`BRANCH_HEAD_FIELDS`], with its head branch's check
/// state only while that branch still points at the pull request's head.
pub(super) fn decode_branch_pull_request(
    mut node: serde_json::Value,
    repository: &GitHubRepoKey,
) -> Result<PullRequest, GitHubError> {
    let head_ref = node
        .as_object_mut()
        .and_then(|node| node.remove("headRef"))
        .unwrap_or_default();
    if let Some(rollup) = head_ref.pointer("/target/statusCheckRollup")
        && head_ref.pointer("/target/oid") == node.get("headRefOid")
    {
        // The browser row's shape, so both decode to the same check summary.
        node["commits"] = serde_json::json!({"nodes": [{"commit": {"statusCheckRollup": rollup}}]});
    }
    decode_browser_pull_request(node, repository)
}

/// Exact commits win; a unique pull request from the proven source
/// repository also matches after the local tip has moved.
fn select_branch_head(candidates: Vec<PullRequest>, head: &BranchHead) -> BranchPullRequest {
    if candidates.len() >= BRANCH_CANDIDATES {
        return BranchPullRequest::Missing;
    }
    let mut matching = candidates
        .into_iter()
        .filter(|pr| pr.head_ref_name == head.branch && pr.belongs_to_head(&head.head_repository))
        .collect::<Vec<_>>();
    let mut exact = matching
        .iter()
        .enumerate()
        .filter(|(_, pr)| pr.head_ref_oid == head.head_oid)
        .map(|(index, _)| index);
    match (exact.next(), exact.next()) {
        (Some(_), Some(_)) => BranchPullRequest::Missing,
        (Some(index), None) => BranchPullRequest::Found(Box::new(matching.swap_remove(index))),
        (None, _) if matching.len() == 1 => BranchPullRequest::Found(Box::new(matching.remove(0))),
        (None, _) => BranchPullRequest::Missing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers each batch from `pull_requests`, by branch, counting requests.
    struct Forge {
        pull_requests: Vec<serde_json::Value>,
        queries: Mutex<Vec<String>>,
        fail: bool,
    }

    impl Forge {
        fn new(pull_requests: Vec<serde_json::Value>) -> Arc<Self> {
            Arc::new(Self {
                pull_requests,
                queries: Mutex::default(),
                fail: false,
            })
        }
    }

    impl ProcessExecutor for Forge {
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
            let query = arguments
                .iter()
                .find_map(|argument| argument.strip_prefix("query="))
                .unwrap()
                .to_owned();
            self.queries.lock().unwrap().push(query);
            if self.fail {
                return Ok(ProcessOutput {
                    success: false,
                    exit_code: Some(1),
                    signal: None,
                    stdout: vec![],
                    stderr: b"HTTP 502".to_vec(),
                });
            }
            let mut repository = serde_json::Map::new();
            for argument in &arguments {
                let Some((name, branch)) = argument.split_once('=') else {
                    continue;
                };
                if !name.starts_with('b') || name[1..].parse::<usize>().is_err() {
                    continue;
                }
                let nodes = self
                    .pull_requests
                    .iter()
                    .filter(|pr| pr["headRefName"] == branch)
                    .cloned()
                    .collect::<Vec<_>>();
                repository.insert(name.into(), serde_json::json!({ "nodes": nodes }));
            }
            Ok(ProcessOutput {
                success: true,
                exit_code: Some(0),
                signal: None,
                stdout: serde_json::json!({"data": {"repository": repository}})
                    .to_string()
                    .into_bytes(),
                stderr: vec![],
            })
        }
    }

    fn repository() -> GitHubRepoKey {
        GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap()
    }

    fn pull_request(number: u64, branch: &str, head: &str, state: &str) -> serde_json::Value {
        serde_json::json!({
            "number": number, "title": format!("Change {number}"), "state": state,
            "isDraft": false, "headRefName": branch, "headRefOid": head,
            "baseRefName": "main", "updatedAt": "2026-01-01T00:00:00Z",
            "url": format!("https://github.com/owner/repo/pull/{number}"),
            "headRepository": {"name": "repo", "owner": {"login": "owner"}},
            "headRef": {"target": {"oid": head, "statusCheckRollup": {"state": "FAILURE"}}},
        })
    }

    fn head(branch: &str, oid: &str) -> BranchHead {
        BranchHead {
            head_repository: repository(),
            branch: branch.into(),
            head_oid: oid.into(),
        }
    }

    fn number(answer: &BranchPullRequest) -> Option<u64> {
        match answer {
            BranchPullRequest::Found(pr) => Some(pr.number),
            _ => None,
        }
    }

    #[test]
    fn many_branches_cost_one_request_per_batch_of_fifty() {
        let pull_requests = (0..120)
            .map(|index| pull_request(index + 1, &format!("branch-{index}"), "a", "MERGED"))
            .collect();
        let forge = Forge::new(pull_requests);
        let service = GitHubService::new("gh", forge.clone());
        let heads = (0..120)
            .map(|index| head(&format!("branch-{index}"), "a"))
            .collect::<Vec<_>>();
        let answers =
            service.resolve_branch_heads(&repository(), &heads, &CancellationToken::new());
        assert_eq!(
            answers.iter().map(number).collect::<Vec<_>>(),
            (1..=120).map(Some).collect::<Vec<_>>()
        );
        let queries = forge.queries.lock().unwrap();
        // Before, each branch was its own `gh pr list --head` of three points.
        assert_eq!(queries.len(), 3);
        for query in queries.iter() {
            assert!(query.starts_with("query CagentsBranchPullRequests("));
            // A nested connection would multiply the cost by the rows above
            // it, and branch names travel only as variables.
            for nested in ["labels", "commits", "contexts", "branch-"] {
                assert!(!query.contains(nested), "{nested} in {query}");
            }
        }
        assert_eq!(queries[2].matches(":pullRequests(").count(), 20);
    }

    #[test]
    fn each_branch_keeps_the_single_lookups_rules() {
        let fork = serde_json::json!({
            "number": 3, "title": "Fork", "state": "OPEN", "isDraft": false,
            "headRefName": "shared", "headRefOid": "f", "baseRefName": "main",
            "updatedAt": "2026-01-01T00:00:00Z",
            "url": "https://github.com/owner/repo/pull/3",
            "headRepository": {"name": "fork", "owner": {"login": "someone"}},
        });
        let mut moved = pull_request(5, "moved", "old", "OPEN");
        moved["headRef"]["target"]["oid"] = "newer".into();
        let forge = Forge::new(vec![
            pull_request(1, "reused", "new", "OPEN"),
            pull_request(2, "reused", "old", "MERGED"),
            fork,
            pull_request(4, "twice", "x", "CLOSED"),
            pull_request(6, "twice", "x", "MERGED"),
            moved,
        ]);
        let service = GitHubService::new("gh", forge);
        let answers = service.resolve_branch_heads(
            &repository(),
            &[
                // An older merged pull request on a reused branch, by commit.
                head("reused", "old"),
                // Two candidates and neither at the local commit.
                head("reused", "local"),
                // Only a fork's pull request has this branch name.
                head("shared", "f"),
                // Two pull requests at the same commit are ambiguous.
                head("twice", "x"),
                // A unique pull request after the local tip moved on.
                head("moved", "local"),
                head("none", "a"),
            ],
            &CancellationToken::new(),
        );
        assert_eq!(
            answers.iter().map(number).collect::<Vec<_>>(),
            [Some(2), None, None, None, Some(5), None]
        );
        assert!(
            answers
                .iter()
                .all(|answer| *answer != BranchPullRequest::Unanswered)
        );
        let BranchPullRequest::Found(merged) = &answers[0] else {
            unreachable!()
        };
        assert_eq!(merged.state.0, "MERGED");
        assert!(!merged.check_summaries().is_empty());
        // The branch has moved past the pull request's head: its checks are
        // another commit's.
        let BranchPullRequest::Found(moved) = &answers[4] else {
            unreachable!()
        };
        assert!(moved.status_check_rollup.is_none());
    }

    #[test]
    fn a_failed_batch_leaves_the_rest_unasked() {
        let forge = Arc::new(Forge {
            pull_requests: vec![],
            queries: Mutex::default(),
            fail: true,
        });
        let service = GitHubService::new("gh", forge.clone());
        let heads = (0..120)
            .map(|index| head(&format!("branch-{index}"), "a"))
            .collect::<Vec<_>>();
        let answers =
            service.resolve_branch_heads(&repository(), &heads, &CancellationToken::new());
        assert_eq!(answers.len(), 120);
        assert!(
            answers
                .iter()
                .all(|answer| *answer == BranchPullRequest::Unanswered)
        );
        assert_eq!(forge.queries.lock().unwrap().len(), 1);
    }

    #[test]
    fn shared_branch_head_cache_serves_hits_and_batches_only_misses() {
        struct Restore(Option<PathBuf>);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = polling::set_test_shared_root(self.0.take());
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let _guard = Restore(polling::set_test_shared_root(Some(
            dir.path().join("gh-shared"),
        )));

        let forge = Forge::new(vec![
            pull_request(11, "cached-a", "sha-a", "MERGED"),
            pull_request(12, "fresh-b", "sha-b", "OPEN"),
        ]);
        let service = GitHubService::new("gh", forge.clone());

        // First process resolves cached-a and missing-c (1 GraphQL call).
        let first = service.resolve_branch_heads(
            &repository(),
            &[head("cached-a", "sha-a"), head("missing-c", "sha-c")],
            &CancellationToken::new(),
        );
        assert_eq!(
            first.iter().map(number).collect::<Vec<_>>(),
            [Some(11), None]
        );
        assert_eq!(forge.queries.lock().unwrap().len(), 1);

        // Second call for the same branches hits the shared disk cache with 0 gh calls.
        let second = service.resolve_branch_heads(
            &repository(),
            &[head("cached-a", "sha-a"), head("missing-c", "sha-c")],
            &CancellationToken::new(),
        );
        assert_eq!(
            second.iter().map(number).collect::<Vec<_>>(),
            [Some(11), None]
        );
        assert_eq!(forge.queries.lock().unwrap().len(), 1);

        // A mixed batch queries GitHub ONLY for the uncached branch (`fresh-b`).
        let third = service.resolve_branch_heads(
            &repository(),
            &[
                head("cached-a", "sha-a"),
                head("fresh-b", "sha-b"),
                head("missing-c", "sha-c"),
            ],
            &CancellationToken::new(),
        );
        assert_eq!(
            third.iter().map(number).collect::<Vec<_>>(),
            [Some(11), Some(12), None]
        );
        let queries = forge.queries.lock().unwrap();
        assert_eq!(queries.len(), 2);
        // Only the single uncached branch (`fresh-b`) should be queried ($b0, no $b1).
        assert!(queries[1].contains("$b0:String!"), "query: {}", queries[1]);
        assert!(!queries[1].contains("$b1:String!"), "query: {}", queries[1]);
    }
}
