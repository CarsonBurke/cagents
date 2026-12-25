//! Issues and pull requests asked about by number, many in one request.
//!
//! A conversation names pull requests and issues by number far more often
//! than any listing shows them, and GitHub numbers both together, so `#N`
//! may be either. `gh pr view` reads one pull request at a time, at several
//! points and a process each. Here each number is an aliased
//! `issueOrPullRequest(number:)` object. GitHub prices a query by the
//! connections it pages through, so a batch costs one point and one process
//! whichever each number turns out to be, also when it lists the checks of
//! each pull request, one connection apiece.
use super::branch_heads::{HEAD_CHECKS, ROW_FIELDS, decode_branch_pull_request};
use super::*;
use std::collections::HashSet;

/// Numbers asked about per request, as many as a branch batch.
pub const PULL_REQUEST_NUMBER_BATCH: usize = super::BRANCH_HEAD_BATCH;
/// Numbers asked about per request that lists checks, which GitHub computes
/// per pull request and takes far longer over.
pub const PULL_REQUEST_CHECKS_BATCH: usize = 10;

/// What an issue's reference shows: no connection, so it adds no cost.
const ISSUE_FIELDS: &str = "number title state stateReason url updatedAt author{login}";

/// What GitHub said of one number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Numbered {
    PullRequest(Box<PullRequest>),
    Issue(Box<Issue>),
    /// GitHub answered that the number names nothing it shows.
    Missing,
    /// Too large for GraphQL's 32-bit `Int` to ask about, so it names
    /// nothing; GitHub wasn't asked.
    Unaskable,
    /// GitHub didn't answer; ask again later.
    Unanswered,
}

const SHARED_NUMBERED_OPEN_TTL_SECS: u64 = 60;
const SHARED_NUMBERED_SETTLED_TTL_SECS: u64 = 300;
const SHARED_NUMBERED_MISSING_TTL_SECS: u64 = 60;

/// An issue, as a reference to it shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub state: crate::work::IssueState,
    pub author: Option<String>,
    pub updated_at: String,
}

impl Issue {
    fn decode(node: &serde_json::Value) -> Option<Self> {
        let text = |field: &str| node.get(field)?.as_str().map(str::to_owned);
        Some(Self {
            number: node.get("number")?.as_u64()?,
            title: text("title")?,
            url: text("url")?,
            state: crate::work::IssueState::of_github(
                node.get("state")?.as_str()?,
                node.get("stateReason").and_then(serde_json::Value::as_str),
            )?,
            author: node
                .pointer("/author/login")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned),
            updated_at: text("updatedAt").unwrap_or_default(),
        })
    }
}

fn pull_request_ttl_secs(pr: &PullRequest) -> u64 {
    match pr.work_state() {
        crate::work::PullRequestState::Merged | crate::work::PullRequestState::Closed => {
            SHARED_NUMBERED_SETTLED_TTL_SECS
        }
        crate::work::PullRequestState::Open => SHARED_NUMBERED_OPEN_TTL_SECS,
    }
}

fn issue_ttl_secs(issue: &Issue) -> u64 {
    match issue.state {
        crate::work::IssueState::Open => SHARED_NUMBERED_OPEN_TTL_SECS,
        crate::work::IssueState::Completed
        | crate::work::IssueState::NotPlanned
        | crate::work::IssueState::Duplicate => SHARED_NUMBERED_SETTLED_TTL_SECS,
    }
}

/// Cross-populates the shared cross-process `numbered-items.json` cache from
/// pull requests discovered by other listings (`authored_pull_requests`,
/// `sidebar_listing`, `resolve_branch_heads`) so any process resolving `#N`
/// hits the disk cache without an extra `gh` query.
///
/// Entries are ordered richest-first: repeated sightings of the same PR number
/// keep the first copy. `asked_at` is when they were asked for, in Unix
/// seconds.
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
    let mut seen = HashSet::new();
    let mut updates = Vec::new();
    for pr in pull_requests {
        if !askable(pr.number) || !seen.insert(pr.number) {
            continue;
        }
        let key = repo_cache::numbered_fingerprint(&credential, repository, pr.number);
        let ttl = pull_request_ttl_secs(pr);
        updates.push((
            key,
            repo_cache::CachedNumbered {
                recorded_at: asked_at,
                expires_at: asked_at.saturating_add(ttl),
                value: repo_cache::CachedNumberedValue::PullRequest(Box::new(pr.clone())),
                missed: None,
            },
        ));
    }
    if !updates.is_empty() {
        let _ = repo_cache::record_numbered_batch(&root, updates, polling::now());
    }
}

impl<E: ProcessExecutor> GitHubService<E> {
    /// Reads what each of `repository`'s `numbers` is, an issue or a pull
    /// request, in the order given, with one request per [`PULL_REQUEST_NUMBER_BATCH`] uncached
    /// numbers, each allowed `timeout`. Fresh cross-process answers from
    /// `repo_cache` (`cagentsd`, another window, or `ceditor`) are served
    /// without spawning `gh`. A number GraphQL can't ask about, past its
    /// 32-bit `Int`, names nothing and asks nothing. Once a request fails,
    /// such as for a spent quota, or the read is cancelled, the rest go
    /// unasked; the error is the failure.
    pub fn view_numbered(
        &self,
        repository: &GitHubRepoKey,
        numbers: &[u64],
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> (Vec<Numbered>, Option<GitHubError>) {
        self.read_numbered(repository, numbers, false, timeout, cancellation)
    }

    /// As [`Self::view_numbered`], with every check of each pull request, what
    /// its description opens with and one request per
    /// [`PULL_REQUEST_CHECKS_BATCH`] numbers. It always asks GitHub: a shared
    /// answer may be from a read that listed no checks.
    pub fn view_numbered_with_checks(
        &self,
        repository: &GitHubRepoKey,
        numbers: &[u64],
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> (Vec<Numbered>, Option<GitHubError>) {
        self.read_numbered(repository, numbers, true, timeout, cancellation)
    }

    fn read_numbered(
        &self,
        repository: &GitHubRepoKey,
        numbers: &[u64],
        checks: bool,
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> (Vec<Numbered>, Option<GitHubError>) {
        let mut answers = numbers
            .iter()
            .map(|&number| {
                if askable(number) {
                    Numbered::Unanswered
                } else {
                    Numbered::Unaskable
                }
            })
            .collect::<Vec<_>>();
        let askable_indices = (0..numbers.len())
            .filter(|&index| askable(numbers[index]))
            .collect::<Vec<_>>();
        let shared_ctx = (!cancellation.is_cancelled() && !askable_indices.is_empty())
            .then(|| {
                Some((
                    polling::shared_root()?,
                    crate::github_status::credential_fingerprint().ok()?,
                ))
            })
            .flatten();
        let disk_keys = shared_ctx
            .as_ref()
            .filter(|_| !checks)
            .map(|(_, credential)| {
                askable_indices
                    .iter()
                    .map(|&index| {
                        repo_cache::numbered_fingerprint(credential, repository, numbers[index])
                    })
                    .collect::<Vec<_>>()
            });
        let mut asked = Vec::with_capacity(askable_indices.len());
        if let (Some((root, _)), Some(keys)) = (&shared_ctx, &disk_keys) {
            let cached = repo_cache::lookup_numbered_batch(root, keys, polling::now());
            for (&index, hit) in askable_indices.iter().zip(cached) {
                match hit {
                    Some(entry) => {
                        answers[index] = match entry.value {
                            repo_cache::CachedNumberedValue::PullRequest(pr) => {
                                Numbered::PullRequest(pr)
                            }
                            repo_cache::CachedNumberedValue::Issue(issue) => Numbered::Issue(issue),
                            repo_cache::CachedNumberedValue::Missing => Numbered::Missing,
                        };
                    }
                    None => asked.push(index),
                }
            }
        } else {
            asked.extend(askable_indices.iter().copied());
        }
        let started_at = polling::now();
        let mut failure = None;
        let mut updates = Vec::new();
        let mut discovered_prs = Vec::new();
        let batch = if checks {
            PULL_REQUEST_CHECKS_BATCH
        } else {
            PULL_REQUEST_NUMBER_BATCH
        };
        for batch in asked.chunks(batch) {
            if cancellation.is_cancelled() {
                break;
            }
            let batch_numbers = batch
                .iter()
                .map(|&index| numbers[index])
                .collect::<Vec<_>>();
            // Before asking: a change made meanwhile may not be in the answer.
            let recorded_at = polling::now();
            match self.numbered_batch(repository, &batch_numbers, checks, timeout, cancellation) {
                Ok(found) => {
                    for (&index, answer) in batch.iter().zip(found) {
                        if let Some((_, credential)) = &shared_ctx {
                            let cached_entry = match &answer {
                                Numbered::PullRequest(pr) => Some((
                                    repo_cache::CachedNumberedValue::PullRequest(pr.clone()),
                                    pull_request_ttl_secs(pr),
                                )),
                                Numbered::Issue(issue) => Some((
                                    repo_cache::CachedNumberedValue::Issue(issue.clone()),
                                    issue_ttl_secs(issue),
                                )),
                                Numbered::Missing => Some((
                                    repo_cache::CachedNumberedValue::Missing,
                                    SHARED_NUMBERED_MISSING_TTL_SECS,
                                )),
                                Numbered::Unaskable | Numbered::Unanswered => None,
                            };
                            if let Some((value, ttl)) = cached_entry {
                                updates.push((
                                    repo_cache::numbered_fingerprint(
                                        credential,
                                        repository,
                                        numbers[index],
                                    ),
                                    repo_cache::CachedNumbered {
                                        recorded_at,
                                        expires_at: recorded_at.saturating_add(ttl),
                                        value,
                                        missed: None,
                                    },
                                ));
                            }
                        }
                        if let Numbered::PullRequest(pr) = &answer {
                            discovered_prs.push(pr.as_ref().clone());
                        }
                        answers[index] = answer;
                    }
                }
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
        }
        if let Some((root, _)) = shared_ctx
            && !updates.is_empty()
        {
            let _ = repo_cache::record_numbered_batch(&root, updates, polling::now());
        }
        if !discovered_prs.is_empty() {
            super::branch_heads::record_discovered_pull_requests(
                repository,
                discovered_prs.iter(),
                started_at,
                cancellation,
            );
        }
        (answers, failure)
    }

    fn numbered_batch(
        &self,
        repository: &GitHubRepoKey,
        numbers: &[u64],
        checks: bool,
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> Result<Vec<Numbered>, GitHubError> {
        let deadline = Instant::now() + timeout;
        let names = (0..numbers.len())
            .map(|index| format!("p{index}"))
            .collect::<Vec<_>>();
        let mut variables = vec![
            ("owner", repository.owner.as_str().into()),
            ("name", repository.name.as_str().into()),
        ];
        for (name, &number) in names.iter().zip(numbers) {
            // Every number asked is askable, so within an `i64`.
            variables.push((name.as_str(), GraphQlValue::Int(number as i64)));
        }
        // A number that names nothing is a `NOT_FOUND` error at its alias
        // and `null` in the data, not a failed batch. So is a
        // repository that doesn't exist or isn't visible, as an agent's
        // placeholder `owner/repo#5` names: every number in it names none.
        let mut data = self.graphql_allowing_not_found(
            repository,
            &numbered_query(numbers.len(), checks),
            variables,
            cancellation,
            GraphQlRead {
                repository_may_be_missing: true,
                timeout: Some(timeout),
            },
        )?;
        let Some(found) = data.get_mut("repository").filter(|found| !found.is_null()) else {
            return Ok(numbers.iter().map(|_| Numbered::Missing).collect());
        };
        // GitHub also answers under a renamed repository's old name, with
        // addresses under its new one.
        let current = found
            .get("nameWithOwner")
            .and_then(serde_json::Value::as_str)
            .and_then(|name| name.split_once('/'))
            .and_then(|(owner, name)| {
                GitHubRepoKey::new(repository.host.as_str(), repository.port, owner, name).ok()
            })
            .unwrap_or_else(|| repository.clone());
        Ok(names
            .iter()
            .zip(numbers)
            .map(|(name, &number)| {
                match found.get_mut(name).map(serde_json::Value::take) {
                    Some(serde_json::Value::Null) => Numbered::Missing,
                    Some(mut node) => {
                        // Checks past the first page that can't be read still
                        // count toward the rollup's own state.
                        if checks
                            && let Err(error) =
                                self.read_more_checks(
                                    repository,
                                    &mut node,
                                    Some(deadline),
                                    cancellation,
                                )
                        {
                            tracing::debug!(target: "cagents::github::numbered", %error, number, "further checks could not be read");
                        }
                        decode_numbered(node, &current, number, checks)
                    }
                    None => Numbered::Unanswered,
                }
            })
            .collect())
    }
}

/// One alias's answer, which must be of the number asked.
fn decode_numbered(
    mut node: serde_json::Value,
    repository: &GitHubRepoKey,
    number: u64,
    checks: bool,
) -> Numbered {
    match node.get("__typename").and_then(serde_json::Value::as_str) {
        Some("PullRequest") => {
            let found = if checks {
                super::authored::list_checks(&mut node);
                decode_browser_pull_request(node, repository)
            } else {
                decode_branch_pull_request(node, repository)
            };
            match found {
                Ok(mut found) if found.number == number => {
                    found.summarize();
                    Numbered::PullRequest(Box::new(found))
                }
                _ => Numbered::Unanswered,
            }
        }
        // An issue is no pull request, whatever else it says; one whose
        // state this can't read is left unlabelled rather than asked again.
        Some("Issue") => Issue::decode(&node)
            .filter(|found| found.number == number)
            .map_or(Numbered::Missing, |found| Numbered::Issue(Box::new(found))),
        _ => Numbered::Unanswered,
    }
}

/// Whether GraphQL can ask about `number`: its `Int` is 32 bits.
pub(super) fn askable(number: u64) -> bool {
    number > 0 && number <= i32::MAX as u64
}

/// One aliased `issueOrPullRequest` object per number, each named by a
/// variable, with each pull request's checks or only what they come to.
fn numbered_query(numbers: usize, checks: bool) -> String {
    let checks = if checks {
        super::authored::REVIEW
    } else {
        HEAD_CHECKS
    };
    let mut parameters = String::new();
    let mut objects = String::new();
    for index in 0..numbers {
        parameters.push_str(&format!(",$p{index}:Int!"));
        objects.push_str(&format!(
            " p{index}:issueOrPullRequest(number:$p{index}){{__typename ...on PullRequest{{{ROW_FIELDS} {checks}}} ...on Issue{{{ISSUE_FIELDS}}}}}"
        ));
    }
    format!(
        "query CagentsNumbered($owner:String!,$name:String!{parameters}){{rateLimit{{cost}} repository(owner:$owner,name:$name){{nameWithOwner{objects}}}}}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::work::IssueState;

    const TIMEOUT: Duration = Duration::from_secs(9);

    /// Answers each batch from `pull_requests`, by number, counting requests.
    struct Forge {
        pull_requests: Vec<serde_json::Value>,
        queries: Mutex<Vec<String>>,
        fail: bool,
        /// GitHub can't resolve the repository, as for a placeholder.
        no_repository: bool,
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
            assert_eq!(command.timeout, Some(TIMEOUT));
            if self.no_repository {
                return Ok(ProcessOutput {
                    success: false,
                    exit_code: Some(1),
                    signal: None,
                    stdout: serde_json::json!({
                        "data": {"repository": null},
                        "errors": [{
                            "type": "NOT_FOUND", "path": ["repository"],
                            "message": "Could not resolve to a Repository with the name 'owner/repo'.",
                        }],
                    })
                    .to_string()
                    .into_bytes(),
                    stderr: b"gh: Could not resolve to a Repository with the name 'owner/repo'."
                        .to_vec(),
                });
            }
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
            let mut errors = Vec::new();
            for argument in &arguments {
                let Some((name, number)) = argument.split_once('=') else {
                    continue;
                };
                if !name.starts_with('p') || name[1..].parse::<usize>().is_err() {
                    continue;
                }
                let found = self
                    .pull_requests
                    .iter()
                    .find(|pr| pr["number"].as_u64() == number.parse().ok())
                    .cloned();
                if found.is_none() {
                    errors.push(serde_json::json!({
                        "type": "NOT_FOUND", "path": ["repository", name],
                        "message": format!("Could not resolve to an issue or pull request with the number of {number}."),
                    }));
                }
                repository.insert(name.into(), found.unwrap_or_default());
            }
            let failed = !errors.is_empty();
            let mut body = serde_json::json!({"data": {"repository": repository}});
            if failed {
                body["errors"] = errors.into();
            }
            Ok(ProcessOutput {
                // gh exits nonzero when GraphQL reports any error.
                success: !failed,
                exit_code: Some(i32::from(failed)),
                signal: None,
                stdout: body.to_string().into_bytes(),
                stderr: vec![],
            })
        }
    }

    fn forge(pull_requests: Vec<serde_json::Value>, fail: bool) -> Arc<Forge> {
        Arc::new(Forge {
            pull_requests,
            queries: Mutex::default(),
            fail,
            no_repository: false,
        })
    }

    fn repository() -> GitHubRepoKey {
        GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap()
    }

    fn pull_request(number: u64, state: &str) -> serde_json::Value {
        serde_json::json!({
            "__typename": "PullRequest",
            "number": number, "title": format!("Change {number}"), "state": state,
            "isDraft": false, "headRefName": format!("topic-{number}"), "headRefOid": "a",
            "baseRefName": "main", "updatedAt": "2026-01-01T00:00:00Z",
            "url": format!("https://github.com/owner/repo/pull/{number}"),
            "headRepository": {"name": "repo", "owner": {"login": "owner"}},
            "headRef": {"target": {"oid": "a", "statusCheckRollup": {"state": "SUCCESS"}}},
        })
    }

    fn issue(number: u64, state: &str, reason: Option<&str>) -> serde_json::Value {
        serde_json::json!({
            "__typename": "Issue",
            "number": number, "title": format!("Bug {number}"), "state": state,
            "stateReason": reason, "updatedAt": "2026-01-02T00:00:00Z",
            "url": format!("https://github.com/owner/repo/issues/{number}"),
            "author": {"login": "reporter"},
        })
    }

    fn number(answer: &Numbered) -> Option<u64> {
        match answer {
            Numbered::PullRequest(pr) => Some(pr.number),
            _ => None,
        }
    }

    #[test]
    fn many_numbers_cost_one_request_per_batch_of_fifty() {
        let forge = forge(
            (1..=120)
                .map(|number| pull_request(number, "MERGED"))
                .collect(),
            false,
        );
        let service = GitHubService::new("gh", forge.clone());
        let numbers = (1..=120).collect::<Vec<_>>();
        let (answers, failure) =
            service.view_numbered(&repository(), &numbers, TIMEOUT, &CancellationToken::new());
        assert!(failure.is_none());
        assert_eq!(
            answers.iter().map(number).collect::<Vec<_>>(),
            numbers.iter().copied().map(Some).collect::<Vec<_>>()
        );
        let queries = forge.queries.lock().unwrap();
        // Before, each number was its own `gh pr view` with its checks.
        assert_eq!(queries.len(), 3);
        for query in queries.iter() {
            assert!(query.starts_with("query CagentsNumbered("));
            // A connection would be priced per row; numbers travel only as
            // variables.
            for nested in ["labels", "commits", "contexts", "(first:"] {
                assert!(!query.contains(nested), "{nested} in {query}");
            }
        }
        assert_eq!(queries[2].matches(":issueOrPullRequest(").count(), 20);
    }

    /// A link written before a repository was renamed still names its pull
    /// request, whose address GitHub gives under the new name.
    #[test]
    fn a_number_under_a_renamed_repositorys_old_name_is_read() {
        struct Renamed;
        impl ProcessExecutor for Renamed {
            fn execute(
                &self,
                _: &CommandSpec,
                _: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                let at = |number, repository: &str| {
                    let mut pull = pull_request(number, "OPEN");
                    pull["url"] = format!("https://github.com/{repository}/pull/{number}").into();
                    pull
                };
                let body = serde_json::json!({"data": {"repository": {
                    "nameWithOwner": "new-owner/new-repo",
                    "p0": at(1, "new-owner/new-repo"),
                    "p1": at(2, "someone/else"),
                }}});
                Ok(ProcessOutput {
                    success: true,
                    exit_code: Some(0),
                    signal: None,
                    stdout: body.to_string().into_bytes(),
                    stderr: vec![],
                })
            }
        }
        let service = GitHubService::new("gh", Arc::new(Renamed));
        for checks in [false, true] {
            let (answers, failure) = service.read_numbered(
                &repository(),
                &[1, 2],
                checks,
                TIMEOUT,
                &CancellationToken::new(),
            );
            assert!(failure.is_none(), "{failure:?}");
            assert_eq!(number(&answers[0]), Some(1), "{:?}", answers[0]);
            // Another repository's answer is still no answer.
            assert_eq!(answers[1], Numbered::Unanswered);
        }
    }

    #[test]
    fn a_batch_that_lists_checks_lists_every_check_of_ten_pull_requests() {
        let mut pulls = (1..=11)
            .map(|number| {
                let mut pull = pull_request(number, "OPEN");
                pull.as_object_mut().unwrap().remove("headRef");
                pull["body"] = "What it does. The rest of it.".into();
                pull["createdAt"] = "2025-12-31T00:00:00Z".into();
                pull["commits"] = serde_json::json!({"nodes": [{"commit": {"statusCheckRollup": {
                    "state": "FAILURE",
                    "contexts": {"totalCount": 2, "pageInfo": {"hasNextPage": false}, "nodes": [
                        {"__typename": "CheckRun", "name": "lint", "status": "COMPLETED",
                         "conclusion": "FAILURE",
                         "checkSuite": {"workflowRun": {"workflow": {"name": "CI"}}}},
                        {"__typename": "StatusContext", "context": "deploy", "state": "SUCCESS"},
                    ]},
                }}}]});
                pull
            })
            .collect::<Vec<_>>();
        pulls.push(issue(12, "OPEN", None));
        let forge = forge(pulls, false);
        let service = GitHubService::new("gh", forge.clone());
        let numbers = (1..=12).collect::<Vec<_>>();
        let (answers, failure) = service.view_numbered_with_checks(
            &repository(),
            &numbers,
            TIMEOUT,
            &CancellationToken::new(),
        );
        assert!(failure.is_none(), "{failure:?}");
        for answer in &answers[..11] {
            let Numbered::PullRequest(found) = answer else {
                panic!("{answer:?}");
            };
            let checks = found.check_summaries();
            assert_eq!(checks.len(), 2, "{checks:?}");
            assert_eq!(checks[0].state.0, "FAILURE");
            // Answers are held and shared, so of a description only what a
            // card says of it.
            assert_eq!(
                found.summary.as_deref(),
                Some("What it does. The rest of it.")
            );
            assert_eq!(found.body, None);
            assert_eq!(found.created_at.as_deref(), Some("2025-12-31T00:00:00Z"));
        }
        assert!(matches!(&answers[11], Numbered::Issue(issue) if issue.number == 12));
        // Before, each was its own `gh pr view`.
        assert_eq!(forge.queries.lock().unwrap().len(), 2);
    }

    /// A long check list is read in further requests, which share the first
    /// one's time rather than each taking its own.
    #[test]
    fn further_checks_are_read_within_the_batchs_time() {
        struct Slow(Mutex<Vec<Option<Duration>>>);
        impl ProcessExecutor for Slow {
            fn execute(
                &self,
                command: &CommandSpec,
                _: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                let mut asked = self.0.lock().unwrap();
                asked.push(command.timeout);
                let checks = serde_json::json!({
                    "state": "SUCCESS",
                    "contexts": {
                        "totalCount": 300,
                        "pageInfo": {"hasNextPage": true, "endCursor": "next"},
                        "nodes": [{"__typename": "CheckRun", "name": format!("job {}", asked.len()),
                                   "status": "COMPLETED", "conclusion": "SUCCESS"}],
                    },
                });
                let data = if asked.len() == 1 {
                    let mut pull = pull_request(1, "OPEN");
                    pull["commits"] = serde_json::json!({"nodes": [
                        {"commit": {"statusCheckRollup": checks}}]});
                    serde_json::json!({"repository": {"p0": pull}})
                } else {
                    // Its answer takes all the time there was.
                    std::thread::sleep(Duration::from_millis(60));
                    serde_json::json!({"repository": {"pullRequest": {"commits": {"nodes": [
                        {"commit": {"oid": "a", "statusCheckRollup": checks}}]}}}})
                };
                Ok(ProcessOutput {
                    success: true,
                    exit_code: Some(0),
                    signal: None,
                    stdout: serde_json::json!({ "data": data }).to_string().into_bytes(),
                    stderr: vec![],
                })
            }
        }
        let slow = Arc::new(Slow(Mutex::default()));
        let service = GitHubService::new("gh", slow.clone());
        let timeout = Duration::from_millis(50);
        let (answers, failure) = service.view_numbered_with_checks(
            &repository(),
            &[1],
            timeout,
            &CancellationToken::new(),
        );
        assert!(failure.is_none(), "{failure:?}");
        let Numbered::PullRequest(found) = &answers[0] else {
            panic!("{answers:?}");
        };
        let asked = slow.0.lock().unwrap();
        // At most one further page, in what was left; none once it was gone.
        assert!(asked.len() <= 2, "{asked:?}");
        assert!(asked[1..].iter().all(|left| left.unwrap() < timeout));
        assert_eq!(found.status_check_count, Some(300));
        assert_eq!(found.check_summaries().len(), asked.len());
    }

    #[test]
    fn issues_are_read_beside_pull_requests_and_a_missing_number_fails_nothing() {
        let forge = forge(
            vec![
                pull_request(1, "OPEN"),
                issue(2, "OPEN", None),
                pull_request(3, "CLOSED"),
                issue(5, "CLOSED", Some("COMPLETED")),
                issue(6, "CLOSED", Some("NOT_PLANNED")),
                issue(7, "CLOSED", Some("DUPLICATE")),
                issue(8, "CLOSED", None),
                issue(9, "ARCHIVED", None),
            ],
            false,
        );
        let service = GitHubService::new("gh", forge.clone());
        let (answers, failure) = service.view_numbered(
            &repository(),
            &[1, 2, 3, 4, 5, 6, 7, 8, 9],
            TIMEOUT,
            &CancellationToken::new(),
        );
        assert!(failure.is_none(), "{failure:?}");
        assert_eq!(number(&answers[0]), Some(1));
        let Numbered::Issue(opened) = &answers[1] else {
            panic!("{:?}", answers[1]);
        };
        assert_eq!(
            (
                opened.number,
                opened.title.as_str(),
                opened.url.as_str(),
                opened.state,
                opened.author.as_deref(),
            ),
            (
                2,
                "Bug 2",
                "https://github.com/owner/repo/issues/2",
                IssueState::Open,
                Some("reporter"),
            )
        );
        let Numbered::PullRequest(closed) = &answers[2] else {
            panic!("{:?}", answers[2]);
        };
        assert_eq!(closed.state.0, "CLOSED");
        assert!(!closed.check_summaries().is_empty());
        assert_eq!(answers[3], Numbered::Missing);
        // An issue in a state this can't read is no pull request, and is not
        // asked again sooner than one.
        assert_eq!(answers[8], Numbered::Missing);
        let states = answers[4..8]
            .iter()
            .map(|answer| match answer {
                Numbered::Issue(issue) => issue.state,
                other => panic!("{other:?}"),
            })
            .collect::<Vec<_>>();
        // Closed without a reason reads as GitHub shows it: completed.
        assert_eq!(
            states,
            [
                IssueState::Completed,
                IssueState::NotPlanned,
                IssueState::Duplicate,
                IssueState::Completed,
            ]
        );
        // Both kinds in one request, at one point.
        assert_eq!(forge.queries.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_failed_batch_leaves_the_rest_unasked() {
        let forge = forge(vec![], true);
        let service = GitHubService::new("gh", forge.clone());
        let numbers = (1..=120).collect::<Vec<_>>();
        let (answers, failure) =
            service.view_numbered(&repository(), &numbers, TIMEOUT, &CancellationToken::new());
        assert!(failure.is_some());
        assert_eq!(answers.len(), 120);
        assert!(answers.iter().all(|answer| *answer == Numbered::Unanswered));
        assert_eq!(forge.queries.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_repository_github_cannot_resolve_names_no_pull_requests() {
        let forge = Arc::new(Forge {
            pull_requests: vec![],
            queries: Mutex::default(),
            fail: false,
            no_repository: true,
        });
        let service = GitHubService::new("gh", forge.clone());
        let (answers, failure) =
            service.view_numbered(&repository(), &[5, 6], TIMEOUT, &CancellationToken::new());
        assert!(failure.is_none(), "{failure:?}");
        assert_eq!(answers, [Numbered::Missing, Numbered::Missing]);
        assert_eq!(forge.queries.lock().unwrap().len(), 1);
    }

    /// GraphQL's `Int` is 32 bits: a larger number would fail its whole
    /// batch, every time it is asked again.
    #[test]
    fn a_number_graphql_cannot_carry_is_left_unasked() {
        let forge = forge(vec![pull_request(7, "OPEN")], false);
        let service = GitHubService::new("gh", forge.clone());
        let too_large = i32::MAX as u64 + 1;
        let (answers, failure) = service.view_numbered(
            &repository(),
            &[too_large, 7, u64::MAX],
            TIMEOUT,
            &CancellationToken::new(),
        );
        assert!(failure.is_none(), "{failure:?}");
        assert_eq!(answers[0], Numbered::Unaskable);
        assert_eq!(number(&answers[1]), Some(7));
        assert_eq!(answers[2], Numbered::Unaskable);
        let queries = forge.queries.lock().unwrap();
        assert_eq!(queries.len(), 1);
        assert_eq!(queries[0].matches(":issueOrPullRequest(").count(), 1);
    }

    #[test]
    fn a_failure_after_answered_batches_keeps_their_answers() {
        struct Flaky(Arc<Forge>, Mutex<usize>);
        impl ProcessExecutor for Flaky {
            fn execute(
                &self,
                command: &CommandSpec,
                cancellation: &CancellationToken,
            ) -> Result<ProcessOutput, ProcessFailure> {
                let mut calls = self.1.lock().unwrap();
                *calls += 1;
                if *calls == 2 {
                    return Ok(ProcessOutput {
                        success: false,
                        exit_code: Some(1),
                        signal: None,
                        stdout: vec![],
                        stderr: b"HTTP 502".to_vec(),
                    });
                }
                self.0.execute(command, cancellation)
            }
        }
        let pulls = (1..=120)
            .map(|number| pull_request(number, "MERGED"))
            .collect();
        let service = GitHubService::new("gh", Arc::new(Flaky(forge(pulls, false), Mutex::new(0))));
        let numbers = (1..=120).collect::<Vec<_>>();
        let (answers, failure) =
            service.view_numbered(&repository(), &numbers, TIMEOUT, &CancellationToken::new());
        assert!(failure.is_some());
        assert!(answers[..50].iter().all(|answer| number(answer).is_some()));
        assert!(
            answers[50..]
                .iter()
                .all(|answer| *answer == Numbered::Unanswered)
        );
    }

    #[test]
    fn view_numbered_shares_cross_process_disk_cache_and_warms_from_discoveries() {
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
        let forge_a = forge(
            vec![pull_request(11, "OPEN"), issue(12, "OPEN", None)],
            false,
        );
        let service_a = GitHubService::new("gh", forge_a.clone());
        let (first, failure) =
            service_a.view_numbered(&repo, &[11, 12, 13], TIMEOUT, &CancellationToken::new());
        assert!(failure.is_none(), "{failure:?}");
        assert_eq!(number(&first[0]), Some(11));
        assert!(matches!(
            &first[1],
            Numbered::Issue(issue) if issue.number == 12 && issue.state == IssueState::Open
        ));
        assert_eq!(first[2], Numbered::Missing);
        assert_eq!(forge_a.queries.lock().unwrap().len(), 1);

        // Cross-populate #14 from another listing (e.g. authored_pull_requests or sidebar_listing).
        let discovered =
            super::decode_branch_pull_request(pull_request(14, "MERGED"), &repo).unwrap();
        record_discovered_pull_requests(
            &repo,
            [&discovered],
            polling::now(),
            &CancellationToken::new(),
        );

        // A second process asking for #11, #12, #13, #14 (all cached) plus #15 (miss)
        // must query GitHub ONLY for #15 ($p0, no $p1).
        let forge_b = forge(vec![pull_request(15, "OPEN")], false);
        let service_b = GitHubService::new("gh", forge_b.clone());
        let (second, failure) = service_b.view_numbered(
            &repo,
            &[11, 12, 13, 14, 15],
            TIMEOUT,
            &CancellationToken::new(),
        );
        assert!(failure.is_none(), "{failure:?}");
        assert_eq!(number(&second[0]), Some(11));
        assert!(matches!(
            &second[1],
            Numbered::Issue(issue) if issue.number == 12 && issue.state == IssueState::Open
        ));
        assert_eq!(second[2], Numbered::Missing);
        assert_eq!(number(&second[3]), Some(14));
        assert_eq!(number(&second[4]), Some(15));
        let queries = forge_b.queries.lock().unwrap();
        assert_eq!(queries.len(), 1);
        assert_eq!(queries[0].matches(":issueOrPullRequest(").count(), 1);
    }
}
