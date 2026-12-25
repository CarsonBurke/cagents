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

/// A pull request's identity and what a row shows of it.
pub(super) const ROW_FIELDS: &str = "id number title state isDraft headRefName headRefOid baseRefName baseRefOid author{login} createdAt updatedAt mergedAt closedAt url reviewDecision mergeable additions deletions changedFiles headRepository{name owner{login}} baseRepository{isFork defaultBranchRef{name}}";
/// Its aggregate check state, through the head branch, an object rather than
/// a connection, so it costs nothing; a pull request whose branch is gone or
/// has moved on shows its checks as unknown.
pub(super) const HEAD_CHECKS: &str = "headRef{target{...on Commit{oid statusCheckRollup{state}}}}";

/// How many pull requests one branch's lookup reads. A branch with this many
/// or more, such as a fork's `main`, can't be resolved safely.
const BRANCH_CANDIDATES: usize = 100;

/// A checked-out branch, from the repository its upstream names, at its
/// local head commit, or one named without a commit, whose `head_oid` is
/// empty.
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
    /// repository; for a branch without a commit, the open one first.
    Found(Box<PullRequest>),
    /// None that is safely this checkout's: none at all, several at its
    /// commit, or too many to tell apart.
    Missing,
    /// GitHub didn't answer; ask again later.
    Unanswered,
}

/// How long shared cross-process branch-head resolutions remain fresh.
/// Merged PRs at an exact head commit stay valid for a day; open PRs and
/// missing lookups refresh every 5 minutes. A commit moves `head_oid`, which
/// misses the cache, but pushing it doesn't, nor does a change on GitHub: a
/// caller that knows of either says when it was, to
/// [`GitHubService::resolve_changed_branch_heads`].
const SHARED_BRANCH_HEAD_OPEN_TTL_SECS: u64 = 5 * 60;
const SHARED_BRANCH_HEAD_CLOSED_TTL_SECS: u64 = 6 * 60 * 60;
const SHARED_BRANCH_HEAD_MERGED_TTL_SECS: u64 = 24 * 60 * 60;

fn branch_head_ttl_secs(answer: &BranchPullRequest) -> Option<u64> {
    match answer {
        BranchPullRequest::Found(pr) => Some(pull_request_ttl_secs(pr)),
        BranchPullRequest::Missing => Some(SHARED_BRANCH_HEAD_OPEN_TTL_SECS),
        BranchPullRequest::Unanswered => None,
    }
}

fn pull_request_ttl_secs(pr: &PullRequest) -> u64 {
    match pr.work_state() {
        crate::work::PullRequestState::Merged => SHARED_BRANCH_HEAD_MERGED_TTL_SECS,
        crate::work::PullRequestState::Closed => SHARED_BRANCH_HEAD_CLOSED_TTL_SECS,
        crate::work::PullRequestState::Open => SHARED_BRANCH_HEAD_OPEN_TTL_SECS,
    }
}

/// Cross-populates the shared cross-process `branch-heads.json` disk cache from
/// pull requests discovered by other listings (`authored_pull_requests`,
/// `sidebar_listing`, `view_numbered`) so `cagentsd`, `cagents-ui`, `ceditor`,
/// and `cagents-cli` reuse each other's GitHub reads without extra `gh` calls.
///
/// Entries are ordered richest-first: when the same PR number appears more than
/// once (e.g. both `open` and `all` in `authored_pull_requests`), the first
/// copy is kept. When two *distinct* PR numbers share the exact same
/// `(head_repository, branch, head_oid)`, that key is treated as ambiguous and
/// skipped so [`GitHubService::resolve_branch_heads`] resolves it directly, as
/// it does a merged one read without the repository it merged into.
///
/// `asked_at` is when they were asked for, in Unix seconds.
pub(super) fn record_discovered_pull_requests<'a>(
    repository: &GitHubRepoKey,
    pull_requests: impl IntoIterator<Item = &'a PullRequest>,
    asked_at: u64,
    cancellation: &CancellationToken,
) {
    if cancellation.is_cancelled() {
        return;
    }
    let Some(root) = polling::shared_root() else {
        return;
    };
    let Ok(credential) = crate::github_status::credential_fingerprint() else {
        return;
    };
    let mut by_key: HashMap<String, Option<&'a PullRequest>> = HashMap::new();
    for pr in pull_requests {
        if pr.head_ref_name.is_empty() || pr.head_ref_oid.is_empty() {
            continue;
        }
        let Some(head_repo) = pr.head_repository_key() else {
            continue;
        };
        let key = repo_cache::branch_head_fingerprint(
            &credential,
            repository,
            &head_repo,
            &pr.head_ref_name,
            &pr.head_ref_oid,
        );
        match by_key.get_mut(&key) {
            None => {
                by_key.insert(key, Some(pr));
            }
            Some(Some(existing)) if existing.number == pr.number => {
                // Same PR seen again (e.g. sparse `all` after rich `open`): keep first.
            }
            Some(slot) => {
                // Distinct PR numbers at the exact same head commit: ambiguous, skip.
                *slot = None;
            }
        }
    }
    let updates: Vec<(String, repo_cache::CachedBranchHead)> = by_key
        .into_iter()
        .filter_map(|(key, pr)| {
            let pr = pr.filter(|pr| pr.state.0 != "MERGED" || pr.base_repository.is_some())?;
            let ttl = pull_request_ttl_secs(pr);
            Some((
                key,
                repo_cache::CachedBranchHead {
                    recorded_at: asked_at,
                    expires_at: asked_at.saturating_add(ttl),
                    pull_request: Some(pr.clone()),
                },
            ))
        })
        .collect();
    if !updates.is_empty() {
        let _ = repo_cache::record_branch_heads(&root, updates, polling::now());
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
        self.read_branch_heads(repository, heads, None, cancellation)
            .0
    }

    /// As [`Self::resolve_branch_heads`], for branches last known to have
    /// changed when `changed` says, in Unix seconds and in their order. An
    /// answer shared from before that is asked for again, unless it is a
    /// merged one, which stays its commit's. Each answer comes with when it
    /// was asked for, in Unix seconds, if it was a shared one.
    pub fn resolve_changed_branch_heads(
        &self,
        repository: &GitHubRepoKey,
        heads: &[BranchHead],
        changed: &[Option<u64>],
        cancellation: &CancellationToken,
    ) -> Vec<(BranchPullRequest, Option<u64>)> {
        self.ask_branch_heads(repository, heads, changed, false, None, cancellation)
            .0
    }

    /// As [`Self::resolve_branch_heads`], for someone who asks again. Of the
    /// answers other processes left, only a merge at the very commit still
    /// stands, which nothing undoes. Each answer comes with when it was asked
    /// for, as in [`Self::resolve_changed_branch_heads`].
    pub fn refresh_branch_heads(
        &self,
        repository: &GitHubRepoKey,
        heads: &[BranchHead],
        cancellation: &CancellationToken,
    ) -> Vec<(BranchPullRequest, Option<u64>)> {
        self.ask_branch_heads(repository, heads, &[], true, None, cancellation)
            .0
    }

    /// As [`Self::resolve_branch_heads`], with each request allowed
    /// `timeout`, and the failure that left the rest unasked.
    pub fn read_branch_heads(
        &self,
        repository: &GitHubRepoKey,
        heads: &[BranchHead],
        timeout: Option<Duration>,
        cancellation: &CancellationToken,
    ) -> (Vec<BranchPullRequest>, Option<GitHubError>) {
        let (answers, failure) =
            self.ask_branch_heads(repository, heads, &[], false, timeout, cancellation);
        (
            answers.into_iter().map(|(answer, _)| answer).collect(),
            failure,
        )
    }

    /// Answers with when each shared one was asked for. One is taken only if
    /// it [`still_holds`] after what is known to have `changed`, or for a
    /// `refresh`.
    fn ask_branch_heads(
        &self,
        repository: &GitHubRepoKey,
        heads: &[BranchHead],
        changed: &[Option<u64>],
        refresh: bool,
        timeout: Option<Duration>,
        cancellation: &CancellationToken,
    ) -> (Vec<(BranchPullRequest, Option<u64>)>, Option<GitHubError>) {
        if heads.is_empty() {
            return (Vec::new(), None);
        }
        // A branch named without a commit can come to head another pull
        // request at any time, which no shared answer would show.
        let shareable = heads.iter().all(|head| !head.head_oid.is_empty());
        let shared_ctx = (shareable && !cancellation.is_cancelled())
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
        let mut answers: Vec<Option<(BranchPullRequest, Option<u64>)>> =
            match (&shared_ctx, &disk_keys) {
                (Some((root, _)), Some(keys)) => {
                    repo_cache::lookup_branch_heads(root, keys, now_unix)
                        .into_iter()
                        .zip(heads)
                        .enumerate()
                        .map(|(index, (hit, head))| {
                            let changed = changed.get(index).copied().flatten();
                            let cached =
                                hit.filter(|cached| still_holds(cached, head, changed, refresh))?;
                            let answer = match cached.pull_request {
                                Some(pr) => BranchPullRequest::Found(Box::new(pr)),
                                None => BranchPullRequest::Missing,
                            };
                            Some((answer, Some(cached.recorded_at)))
                        })
                        .collect()
                }
                _ => vec![None; heads.len()],
            };
        let miss_indices: Vec<usize> = answers
            .iter()
            .enumerate()
            .filter_map(|(index, answer)| answer.is_none().then_some(index))
            .collect();
        let mut updates = Vec::new();
        let mut failure = None;
        for chunk in miss_indices.chunks(BRANCH_HEAD_BATCH) {
            if cancellation.is_cancelled() {
                break;
            }
            let batch_heads: Vec<BranchHead> =
                chunk.iter().map(|&index| heads[index].clone()).collect();
            // Before asking: a change made meanwhile may not be in the answer.
            let recorded_at = polling::now();
            let batch_answers =
                match self.branch_head_batch(repository, &batch_heads, timeout, cancellation) {
                    Ok(batch) => batch,
                    Err(error) => {
                        failure = Some(error);
                        break;
                    }
                };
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
                answers[index] = Some((answer, None));
            }
        }
        if let Some((root, _)) = shared_ctx
            && !updates.is_empty()
        {
            let discovered_prs: Vec<&PullRequest> = updates
                .iter()
                .filter_map(|(_, entry)| entry.pull_request.as_ref())
                .collect();
            if !discovered_prs.is_empty() {
                super::numbered::record_discovered_pull_requests(
                    repository,
                    discovered_prs,
                    now_unix,
                    cancellation,
                );
            }
            let _ = repo_cache::record_branch_heads(&root, updates, polling::now());
        }
        let answers = answers
            .into_iter()
            .map(|answer| answer.unwrap_or((BranchPullRequest::Unanswered, None)))
            .collect();
        (answers, failure)
    }

    fn branch_head_batch(
        &self,
        repository: &GitHubRepoKey,
        heads: &[BranchHead],
        timeout: Option<Duration>,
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
        // A repository GitHub can't resolve leaves its branches unanswered
        // without saying that GitHub can't be reached.
        let data = self.graphql_allowing_not_found(
            repository,
            &query,
            variables,
            cancellation,
            GraphQlRead {
                repository_may_be_missing: true,
                timeout,
            },
        )?;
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

/// Whether a shared answer for `head` still holds after a change at `changed`,
/// or for a `refresh`. A merge does after any change, and for a refresh when
/// it is of the very commit. Both times are in whole seconds, so an answer
/// asked for in the same second as the change may not.
fn still_holds(
    cached: &repo_cache::CachedBranchHead,
    head: &BranchHead,
    changed: Option<u64>,
    refresh: bool,
) -> bool {
    let merged = cached
        .pull_request
        .as_ref()
        .filter(|found| found.work_state() == crate::work::PullRequestState::Merged);
    if refresh {
        merged.is_some_and(|found| found.head_ref_oid == head.head_oid)
    } else {
        merged.is_some() || changed.is_none_or(|changed| cached.recorded_at > changed)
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
            " b{index}:pullRequests(headRefName:$b{index},first:{BRANCH_CANDIDATES},orderBy:{{field:UPDATED_AT,direction:DESC}}){{nodes{{{ROW_FIELDS} {HEAD_CHECKS}}}}}"
        ));
    }
    format!(
        "query CagentsBranchPullRequests($owner:String!,$name:String!{parameters}){{rateLimit{{cost}} repository(owner:$owner,name:$name){{{connections}}}}}"
    )
}

/// A row read with [`ROW_FIELDS`] and [`HEAD_CHECKS`], with its head
/// branch's check state only while that branch still points at the pull request's head.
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
    // Nothing local says which pull request a branch named without a commit
    // means, so an earlier one its name was used for gives way to an open one.
    if head.head_oid.is_empty() && matching.iter().any(|pr| pr.state.0 == "OPEN") {
        matching.retain(|pr| pr.state.0 == "OPEN");
    }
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
            assert!(query.contains("baseRepository{isFork defaultBranchRef{name}}"));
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

    /// A chat names a branch without saying at which commit.
    #[test]
    fn a_branch_named_without_a_commit_is_its_only_open_pull_requests() {
        let forge = Forge::new(vec![
            pull_request(1, "reused", "new", "OPEN"),
            pull_request(2, "reused", "old", "MERGED"),
            pull_request(3, "done", "a", "MERGED"),
            pull_request(4, "twice", "a", "OPEN"),
            pull_request(5, "twice", "b", "OPEN"),
            pull_request(6, "retired", "a", "CLOSED"),
            pull_request(7, "retired", "b", "MERGED"),
        ]);
        let service = GitHubService::new("gh", forge);
        let (answers, failure) = service.read_branch_heads(
            &repository(),
            &["reused", "done", "twice", "retired"].map(|branch| head(branch, "")),
            Some(Duration::from_secs(9)),
            &CancellationToken::new(),
        );
        assert!(failure.is_none());
        assert_eq!(
            answers.iter().map(number).collect::<Vec<_>>(),
            [Some(1), Some(3), None, None]
        );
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
        let (answers, failure) =
            service.read_branch_heads(&repository(), &heads, None, &CancellationToken::new());
        assert!(failure.is_some());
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
        let queries = forge.queries.lock().unwrap().clone();
        assert_eq!(queries.len(), 2);
        // Only the single uncached branch (`fresh-b`) should be queried ($b0, no $b1).
        assert!(queries[1].contains("$b0:String!"), "query: {}", queries[1]);
        assert!(!queries[1].contains("$b1:String!"), "query: {}", queries[1]);

        // Named without a commit, the branch may head another pull request by
        // now, so GitHub is asked each time.
        for asked in 3..5 {
            let answers = service.resolve_branch_heads(
                &repository(),
                &[head("cached-a", "")],
                &CancellationToken::new(),
            );
            assert_eq!(number(&answers[0]), Some(11));
            assert_eq!(forge.queries.lock().unwrap().len(), asked);
        }
    }

    /// A change GitHub's listing shows isn't in an answer shared from before
    /// it, and one shared since says when it was asked for.
    #[test]
    fn a_shared_answer_from_before_a_change_is_asked_for_again() {
        struct Restore(Option<PathBuf>);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = polling::set_test_shared_root(self.0.take());
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("gh-shared");
        let _guard = Restore(polling::set_test_shared_root(Some(root.clone())));

        let credential = crate::github_status::credential_fingerprint().unwrap();
        let asked_at = polling::now() - 200;
        let shared = [
            ("open", Some("OPEN")),
            ("merged", Some("MERGED")),
            ("missing", None),
        ]
        .map(|(branch, state)| {
            (
                repo_cache::branch_head_fingerprint(
                    &credential,
                    &repository(),
                    &repository(),
                    branch,
                    "local",
                ),
                repo_cache::CachedBranchHead {
                    recorded_at: asked_at,
                    expires_at: asked_at + 300,
                    pull_request: state.map(|state| {
                        decode_branch_pull_request(
                            pull_request(1, branch, "pushed", state),
                            &repository(),
                        )
                        .unwrap()
                    }),
                },
            )
        });
        repo_cache::record_branch_heads(&root, shared.into(), asked_at).unwrap();
        let forge = Forge::new(vec![
            pull_request(2, "open", "pushed", "OPEN"),
            pull_request(3, "missing", "pushed", "OPEN"),
        ]);
        let service = GitHubService::new("gh", forge.clone());
        let heads = ["open", "merged", "missing"].map(|branch| head(branch, "local"));
        let resolve = |changed: Option<u64>| {
            service
                .resolve_changed_branch_heads(
                    &repository(),
                    &heads,
                    &[changed; 3],
                    &CancellationToken::new(),
                )
                .iter()
                .map(|(answer, shared)| (number(answer), *shared))
                .collect::<Vec<_>>()
        };

        let shared = Some(asked_at);
        let before = [(Some(1), shared), (Some(1), shared), (None, shared)];
        assert_eq!(resolve(None), before);
        assert_eq!(resolve(Some(asked_at - 1)), before);
        assert!(forge.queries.lock().unwrap().is_empty());
        // The merged one stays its commit's.
        assert_eq!(
            resolve(Some(asked_at)),
            [(Some(2), None), (Some(1), shared), (Some(3), None)]
        );
        assert_eq!(forge.queries.lock().unwrap().len(), 1);
        // What GitHub said since is shared in its turn.
        let again = resolve(Some(asked_at));
        assert_eq!(
            again.iter().map(|(number, _)| *number).collect::<Vec<_>>(),
            [Some(2), Some(1), Some(3)]
        );
        assert!(again.iter().all(|(_, shared)| shared.is_some()));
        assert_eq!(forge.queries.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_refresh_takes_only_what_merged_from_the_shared_cache() {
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

        let heads = [
            head("merged-here", "a"),
            head("merged-since", "b"),
            head("opened-since", "c"),
            // Its earlier pull request merged at another commit.
            head("moved-on", "local"),
        ];
        let ask = |refresh: bool, pull_requests| {
            let forge = Forge::new(pull_requests);
            let service = GitHubService::new("gh", forge.clone());
            let cancellation = CancellationToken::new();
            let answers = if refresh {
                let (answers, shared): (Vec<_>, Vec<_>) = service
                    .refresh_branch_heads(&repository(), &heads, &cancellation)
                    .into_iter()
                    .unzip();
                // The merge keeps the age of the read that found it.
                assert_eq!(
                    shared.iter().map(Option::is_some).collect::<Vec<_>>(),
                    [true, false, false, false]
                );
                answers
            } else {
                service.resolve_branch_heads(&repository(), &heads, &cancellation)
            };
            let states = answers
                .iter()
                .map(|answer| match answer {
                    BranchPullRequest::Found(pr) => Some((pr.number, pr.state.0.clone())),
                    _ => None,
                })
                .collect::<Vec<_>>();
            let queries = forge.queries.lock().unwrap().clone();
            (states, queries)
        };
        let is = |number: u64, state: &str| Some((number, state.to_owned()));
        let before = vec![
            pull_request(1, "merged-here", "a", "MERGED"),
            pull_request(2, "merged-since", "b", "OPEN"),
            pull_request(4, "moved-on", "old", "MERGED"),
        ];
        let known = vec![is(1, "MERGED"), is(2, "OPEN"), None, is(4, "MERGED")];
        assert_eq!(ask(false, before).0, known);

        let since = || {
            vec![
                pull_request(2, "merged-since", "b", "MERGED"),
                pull_request(3, "opened-since", "c", "OPEN"),
                pull_request(4, "moved-on", "old", "MERGED"),
                pull_request(5, "moved-on", "local", "OPEN"),
            ]
        };
        assert_eq!(ask(false, since()), (known, vec![]));
        let (states, queries) = ask(true, since());
        assert_eq!(
            states,
            [
                is(1, "MERGED"),
                is(2, "MERGED"),
                is(3, "OPEN"),
                is(5, "OPEN")
            ]
        );
        assert_eq!(queries.len(), 1);
        assert_eq!(queries[0].matches(":pullRequests(").count(), 3);
    }

    #[test]
    fn discovered_pull_requests_warm_shared_branch_head_cache_and_skip_ambiguous_heads() {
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

        let repo = repository();
        let open_pr = |number, branch, sha, state| {
            decode_branch_pull_request(pull_request(number, branch, sha, state), &repo).unwrap()
        };
        let open_rich = PullRequest {
            review_decision: Some(RemoteValue("APPROVED".into())),
            ..open_pr(21, "feat-a", "sha-a", "OPEN")
        };
        // Same PR number from a sparser listing must not overwrite the richer open copy.
        let open_sparse = open_pr(21, "feat-a", "sha-a", "OPEN");
        // Two distinct PR numbers sharing the exact same (head_repo, branch, head_oid)
        // must be treated as ambiguous and not cached.
        let ambig_one_val = pull_request(31, "shared-head", "sha-dup", "OPEN");
        let ambig_two_val = pull_request(32, "shared-head", "sha-dup", "CLOSED");
        let ambig_one = decode_branch_pull_request(ambig_one_val.clone(), &repo).unwrap();
        let ambig_two = decode_branch_pull_request(ambig_two_val.clone(), &repo).unwrap();
        let merged = PullRequest {
            base_repository: Some(crate::github::GitHubBaseRepository {
                is_fork: false,
                default_branch_ref: None,
            }),
            ..open_pr(41, "done-b", "sha-b", "MERGED")
        };
        // Whoever looks this one up may need to know where it merged.
        let unplaced = open_pr(42, "done-c", "sha-c", "MERGED");

        record_discovered_pull_requests(
            &repo,
            [
                &open_rich,
                &open_sparse,
                &ambig_one,
                &ambig_two,
                &merged,
                &unplaced,
            ],
            polling::now() - 60,
            &CancellationToken::new(),
        );

        let forge = Forge::new(vec![ambig_one_val, ambig_two_val]);
        let service = GitHubService::new("gh", forge.clone());
        let resolved = service.resolve_branch_heads(
            &repo,
            &[head("feat-a", "sha-a"), head("done-b", "sha-b")],
            &CancellationToken::new(),
        );
        // Both unambiguous PRs are served from the shared disk cache with 0 gh calls,
        // preserving the richer open copy's review_decision.
        assert_eq!(forge.queries.lock().unwrap().len(), 0);
        match &resolved[0] {
            BranchPullRequest::Found(pr) => {
                assert_eq!(pr.number, 21);
                assert_eq!(
                    pr.review_decision.as_ref().map(|v| v.0.as_str()),
                    Some("APPROVED")
                );
            }
            other => panic!("expected cached Found(#21), got {other:?}"),
        }
        assert_eq!(number(&resolved[1]), Some(41));

        // A shared answer is as old as the listing's request.
        let (dated, _) = service.branch_heads(
            &repo,
            &[head("feat-a", "sha-a")],
            &[],
            None,
            &CancellationToken::new(),
        );
        assert!(dated[0].1.unwrap() <= polling::now() - 60);

        // The ambiguous head was not cached, so resolve_branch_heads queries GitHub for it.
        let ambig = service.resolve_branch_heads(
            &repo,
            &[head("shared-head", "sha-dup")],
            &CancellationToken::new(),
        );
        assert_eq!(forge.queries.lock().unwrap().len(), 1);
        assert_eq!(ambig, vec![BranchPullRequest::Missing]);
        service.resolve_branch_heads(&repo, &[head("done-c", "sha-c")], &CancellationToken::new());
        assert_eq!(forge.queries.lock().unwrap().len(), 2);
    }
}
