//! Pull requests asked about by number, many in one request.
//!
//! A conversation names pull requests by number far more often than any
//! listing shows them. `gh pr view` reads one at a time, with its checks'
//! connection, at several points and a process each. Here each number is an
//! aliased `pullRequest(number:)` object of scalar fields, which GitHub
//! prices by the connections a query pages through, so a batch costs one
//! point and one process.
use super::branch_heads::{BRANCH_HEAD_FIELDS, decode_branch_pull_request};
use super::*;

/// Pull requests asked about per request, as many as a branch batch.
pub const PULL_REQUEST_NUMBER_BATCH: usize = super::BRANCH_HEAD_BATCH;

/// What GitHub said of one pull request number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NumberedPullRequest {
    Found(Box<PullRequest>),
    /// GitHub answered that the number names no pull request it shows: an
    /// issue, or nothing at all.
    Missing,
    /// Too large for GraphQL's 32-bit `Int` to ask about, so it names no
    /// pull request; GitHub wasn't asked.
    Unaskable,
    /// GitHub didn't answer; ask again later.
    Unanswered,
}

impl<E: ProcessExecutor> GitHubService<E> {
    /// Reads each of `repository`'s pull requests `numbers`, in the order
    /// given, with one request per [`PULL_REQUEST_NUMBER_BATCH`] numbers,
    /// each allowed `timeout`. A number GraphQL can't ask about, past its
    /// 32-bit `Int`, names no pull request and asks nothing. Once a request
    /// fails, such as for a spent quota, or the read is cancelled, the rest
    /// go unasked; the error is the failure.
    pub fn view_pull_requests(
        &self,
        repository: &GitHubRepoKey,
        numbers: &[u64],
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> (Vec<NumberedPullRequest>, Option<GitHubError>) {
        let mut answers = numbers
            .iter()
            .map(|&number| {
                if askable(number) {
                    NumberedPullRequest::Unanswered
                } else {
                    NumberedPullRequest::Unaskable
                }
            })
            .collect::<Vec<_>>();
        let asked = (0..numbers.len())
            .filter(|&index| askable(numbers[index]))
            .collect::<Vec<_>>();
        let mut failure = None;
        for batch in asked.chunks(PULL_REQUEST_NUMBER_BATCH) {
            if cancellation.is_cancelled() {
                break;
            }
            let batch_numbers = batch
                .iter()
                .map(|&index| numbers[index])
                .collect::<Vec<_>>();
            match self.numbered_batch(repository, &batch_numbers, timeout, cancellation) {
                Ok(found) => {
                    for (&index, answer) in batch.iter().zip(found) {
                        answers[index] = answer;
                    }
                }
                Err(error) => {
                    failure = Some(error);
                    break;
                }
            }
        }
        (answers, failure)
    }

    fn numbered_batch(
        &self,
        repository: &GitHubRepoKey,
        numbers: &[u64],
        timeout: Duration,
        cancellation: &CancellationToken,
    ) -> Result<Vec<NumberedPullRequest>, GitHubError> {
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
        // A number that is an issue, or nothing, is a `NOT_FOUND` error at
        // its alias and `null` in the data, not a failed batch. So is a
        // repository that doesn't exist or isn't visible, as an agent's
        // placeholder `owner/repo#5` names: every number in it names none.
        let data = self.graphql_allowing_not_found(
            repository,
            &numbered_query(numbers.len()),
            variables,
            cancellation,
            GraphQlRead {
                repository_may_be_missing: true,
                timeout: Some(timeout),
            },
        )?;
        let Some(found) = data.get("repository").filter(|found| !found.is_null()) else {
            return Ok(numbers
                .iter()
                .map(|_| NumberedPullRequest::Missing)
                .collect());
        };
        Ok(names
            .iter()
            .zip(numbers)
            .map(|(name, &number)| match found.get(name) {
                Some(serde_json::Value::Null) => NumberedPullRequest::Missing,
                Some(node) => match decode_branch_pull_request(node.clone(), repository) {
                    Ok(found) if found.number == number => {
                        NumberedPullRequest::Found(Box::new(found))
                    }
                    _ => NumberedPullRequest::Unanswered,
                },
                None => NumberedPullRequest::Unanswered,
            })
            .collect())
    }
}

/// Whether GraphQL can ask about pull request `number`: its `Int` is 32 bits.
fn askable(number: u64) -> bool {
    number > 0 && number <= i32::MAX as u64
}

/// One aliased `pullRequest` object per number, each named by a variable.
fn numbered_query(numbers: usize) -> String {
    let mut parameters = String::new();
    let mut objects = String::new();
    for index in 0..numbers {
        parameters.push_str(&format!(",$p{index}:Int!"));
        objects.push_str(&format!(
            " p{index}:pullRequest(number:$p{index}){{{BRANCH_HEAD_FIELDS}}}"
        ));
    }
    format!(
        "query CagentsPullRequestsByNumber($owner:String!,$name:String!{parameters}){{rateLimit{{cost}} repository(owner:$owner,name:$name){{{objects}}}}}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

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
                        "message": format!("Could not resolve to a PullRequest with the number of {number}."),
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
            "number": number, "title": format!("Change {number}"), "state": state,
            "isDraft": false, "headRefName": format!("topic-{number}"), "headRefOid": "a",
            "baseRefName": "main", "updatedAt": "2026-01-01T00:00:00Z",
            "url": format!("https://github.com/owner/repo/pull/{number}"),
            "headRepository": {"name": "repo", "owner": {"login": "owner"}},
            "headRef": {"target": {"oid": "a", "statusCheckRollup": {"state": "SUCCESS"}}},
        })
    }

    fn number(answer: &NumberedPullRequest) -> Option<u64> {
        match answer {
            NumberedPullRequest::Found(pr) => Some(pr.number),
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
            service.view_pull_requests(&repository(), &numbers, TIMEOUT, &CancellationToken::new());
        assert!(failure.is_none());
        assert_eq!(
            answers.iter().map(number).collect::<Vec<_>>(),
            numbers.iter().copied().map(Some).collect::<Vec<_>>()
        );
        let queries = forge.queries.lock().unwrap();
        // Before, each number was its own `gh pr view` with its checks.
        assert_eq!(queries.len(), 3);
        for query in queries.iter() {
            assert!(query.starts_with("query CagentsPullRequestsByNumber("));
            // A connection would be priced per row; numbers travel only as
            // variables.
            for nested in ["labels", "commits", "contexts", "(first:"] {
                assert!(!query.contains(nested), "{nested} in {query}");
            }
        }
        assert_eq!(queries[2].matches(":pullRequest(").count(), 20);
    }

    #[test]
    fn an_issue_number_is_missing_without_failing_its_batch() {
        let forge = forge(
            vec![pull_request(1, "OPEN"), pull_request(3, "CLOSED")],
            false,
        );
        let service = GitHubService::new("gh", forge);
        let (answers, failure) = service.view_pull_requests(
            &repository(),
            &[1, 2, 3],
            TIMEOUT,
            &CancellationToken::new(),
        );
        assert!(failure.is_none(), "{failure:?}");
        assert_eq!(
            answers[0..1].iter().map(number).collect::<Vec<_>>(),
            [Some(1)]
        );
        assert_eq!(answers[1], NumberedPullRequest::Missing);
        let NumberedPullRequest::Found(closed) = &answers[2] else {
            panic!("{:?}", answers[2]);
        };
        assert_eq!(closed.state.0, "CLOSED");
        assert!(!closed.check_summaries().is_empty());
    }

    #[test]
    fn a_failed_batch_leaves_the_rest_unasked() {
        let forge = forge(vec![], true);
        let service = GitHubService::new("gh", forge.clone());
        let numbers = (1..=120).collect::<Vec<_>>();
        let (answers, failure) =
            service.view_pull_requests(&repository(), &numbers, TIMEOUT, &CancellationToken::new());
        assert!(failure.is_some());
        assert_eq!(answers.len(), 120);
        assert!(
            answers
                .iter()
                .all(|answer| *answer == NumberedPullRequest::Unanswered)
        );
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
            service.view_pull_requests(&repository(), &[5, 6], TIMEOUT, &CancellationToken::new());
        assert!(failure.is_none(), "{failure:?}");
        assert_eq!(
            answers,
            [NumberedPullRequest::Missing, NumberedPullRequest::Missing]
        );
        assert_eq!(forge.queries.lock().unwrap().len(), 1);
    }

    /// GraphQL's `Int` is 32 bits: a larger number would fail its whole
    /// batch, every time it is asked again.
    #[test]
    fn a_number_graphql_cannot_carry_is_left_unasked() {
        let forge = forge(vec![pull_request(7, "OPEN")], false);
        let service = GitHubService::new("gh", forge.clone());
        let too_large = i32::MAX as u64 + 1;
        let (answers, failure) = service.view_pull_requests(
            &repository(),
            &[too_large, 7, u64::MAX],
            TIMEOUT,
            &CancellationToken::new(),
        );
        assert!(failure.is_none(), "{failure:?}");
        assert_eq!(answers[0], NumberedPullRequest::Unaskable);
        assert_eq!(number(&answers[1]), Some(7));
        assert_eq!(answers[2], NumberedPullRequest::Unaskable);
        let queries = forge.queries.lock().unwrap();
        assert_eq!(queries.len(), 1);
        assert_eq!(queries[0].matches(":pullRequest(").count(), 1);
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
            service.view_pull_requests(&repository(), &numbers, TIMEOUT, &CancellationToken::new());
        assert!(failure.is_some());
        assert!(answers[..50].iter().all(|answer| number(answer).is_some()));
        assert!(
            answers[50..]
                .iter()
                .all(|answer| *answer == NumberedPullRequest::Unanswered)
        );
    }
}
