use super::*;
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};

const NOW: u64 = 1_000_000;

fn repository() -> GitHubRepoKey {
    GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap()
}

fn change(repository: &str, number: u64, state: &str) -> Value {
    json!({"__typename": "PullRequest", "number": number, "state": state,
        "url": format!("https://github.com/{repository}/pull/{number}"),
        "baseRefName": "main",
        "repository": {"nameWithOwner": repository, "defaultBranchRef": {"name": "main"}}})
}

fn issue(number: u64, events: Value, linked: Value) -> Value {
    let closed = events
        .as_array()
        .and_then(|events| events.last())
        .is_some_and(|event| event["__typename"] == "ClosedEvent");
    json!({"__typename": "Issue", "number": number, "title": format!("Bug {number}"),
        "url": format!("https://github.com/owner/repo/issues/{number}"),
        "state": if closed { "CLOSED" } else { "OPEN" },
        "stateReason": if closed { json!("COMPLETED") } else { Value::Null },
        "repository": {"nameWithOwner": "owner/repo"},
        "timelineItems": {"nodes": events},
        "closedByPullRequestsReferences": {"nodes": linked, "pageInfo": {"hasNextPage": false}}})
}

fn closed_by(closer: Value) -> Value {
    json!([{"__typename": "ClosedEvent", "closer": closer}])
}

/// Answers every request with one body, as `gh` prints it.
struct Forge {
    body: Value,
    headers: &'static str,
    queries: Mutex<Vec<Vec<String>>>,
}

impl ProcessExecutor for Forge {
    fn execute(
        &self,
        command: &CommandSpec,
        _: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        self.queries.lock().unwrap().push(
            command
                .arguments
                .iter()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect(),
        );
        // gh exits nonzero when GraphQL reports any error.
        let success = self.body.get("errors").is_none();
        Ok(ProcessOutput {
            success,
            exit_code: Some(i32::from(!success)),
            signal: None,
            stdout: format!("{}{}", self.headers, self.body).into_bytes(),
            stderr: vec![],
        })
    }
}

/// What the numbers from 1 read as when GitHub answers `nodes` and `errors`.
/// Each test's `scope` keeps its rate limits from the others.
fn answers(
    scope: &str,
    nodes: &[Value],
    errors: Value,
) -> Result<Vec<Result<Answer, String>>, GitHubError> {
    let mut found = serde_json::Map::from_iter([("nameWithOwner".into(), json!("owner/repo"))]);
    for (index, node) in nodes.iter().enumerate() {
        found.insert(format!("p{index}"), node.clone());
    }
    let mut body = json!({"data": {"repository": found}});
    if errors != json!([]) {
        body["errors"] = errors;
    }
    ask(scope, body, "", nodes.len() as u64)
}

fn ask(
    scope: &str,
    body: Value,
    headers: &'static str,
    count: u64,
) -> Result<Vec<Result<Answer, String>>, GitHubError> {
    let service = GitHubService::new(
        "gh",
        Arc::new(Forge {
            body,
            headers,
            queries: Mutex::default(),
        }),
    );
    polling::with_scope(scope, || {
        service.issue_answers(
            &repository(),
            &(1..=count).collect::<Vec<_>>(),
            &CancellationToken::new(),
        )
    })
}

fn statuses(scope: &str, nodes: &[Value]) -> Vec<Status> {
    answers(scope, nodes, json!([]))
        .unwrap()
        .into_iter()
        .map(|answer| answer.unwrap().status)
        .collect()
}

fn finished_by(repository: &str, number: u64) -> Status {
    Status::Finished {
        finished_by: FinishedBy::PullRequest(PullRequestReference {
            repository: repository.into(),
            number,
            url: format!("https://github.com/{repository}/pull/{number}")
                .parse()
                .unwrap(),
            base: "main".into(),
            base_is_default: true,
        }),
    }
}

#[test]
fn only_a_merged_change_that_closed_an_issue_last_finishes_it() {
    let commit = json!({"__typename": "Commit", "oid": "a".repeat(40),
        "url": format!("https://github.com/owner/repo/commit/{}", "a".repeat(40)),
        "repository": {"nameWithOwner": "owner/repo"}});
    let mut not_planned = issue(8, closed_by(change("owner/repo", 20, "MERGED")), json!([]));
    not_planned["stateReason"] = "NOT_PLANNED".into();
    let found = statuses(
        "issue-status-finishes",
        &[
            issue(1, json!([]), json!([])),
            issue(2, closed_by(change("owner/repo", 20, "MERGED")), json!([])),
            issue(3, closed_by(commit), json!([])),
            issue(4, closed_by(change("other/fork", 21, "MERGED")), json!([])),
            // Neither an unmerged pull request, a person nor a project board
            // finishes one, whatever merged pull request is linked to it.
            issue(5, closed_by(change("other/fork", 22, "OPEN")), json!([])),
            issue(
                6,
                closed_by(Value::Null),
                json!([change("owner/repo", 20, "MERGED")]),
            ),
            issue(7, closed_by(json!({"__typename": "ProjectV2"})), json!([])),
            not_planned,
            // Reopened since a merged pull request closed it.
            issue(9, json!([{"__typename": "ReopenedEvent"}]), json!([])),
        ],
    );
    let closed = |closed_as| Status::Closed {
        closed_as: Some(closed_as),
    };
    assert_eq!(found[0], Status::Open);
    assert_eq!(found[1], finished_by("owner/repo", 20));
    assert!(matches!(
        &found[2],
        Status::Finished { finished_by: FinishedBy::Commit { sha, .. } } if *sha == "a".repeat(40)
    ));
    assert_eq!(found[3], finished_by("other/fork", 21));
    for status in &found[4..7] {
        assert_eq!(*status, closed(IssueState::Completed));
    }
    assert_eq!(found[7], closed(IssueState::NotPlanned));
    assert_eq!(found[8], Status::Open);
}

#[test]
fn pull_requests_answer_for_themselves_and_open_ones_are_listed_with_their_issue() {
    let pull = |number, state| {
        let mut pull = change("owner/repo", number, state);
        pull["title"] = "Change".into();
        pull
    };
    let linked = json!([
        change("owner/repo", 20, "MERGED"),
        change("owner/repo", 21, "OPEN"),
        change("other/fork", 22, "OPEN"),
    ]);
    let mut more = issue(5, json!([]), json!([]));
    more["closedByPullRequestsReferences"]["pageInfo"]["hasNextPage"] = true.into();
    let found = answers(
        "issue-status-pull-requests",
        &[
            pull(1, "OPEN"),
            pull(2, "MERGED"),
            pull(3, "CLOSED"),
            issue(4, json!([]), linked),
            more,
        ],
        json!([]),
    )
    .unwrap()
    .into_iter()
    .map(Result::unwrap)
    .collect::<Vec<_>>();
    assert_eq!(found[0].status, Status::Open);
    assert_eq!(found[0].kind, Some(Kind::PullRequest));
    assert_eq!(found[1].status, finished_by("owner/repo", 2));
    assert_eq!(found[2].status, Status::Closed { closed_as: None });
    assert_eq!(found[3].kind, Some(Kind::Issue));
    assert_eq!(
        found[3]
            .open_pull_requests
            .iter()
            .map(|change| (change.repository.as_str(), change.number))
            .collect::<Vec<_>>(),
        [("owner/repo", 21), ("other/fork", 22)]
    );
    // Linked, which isn't to say that it closed anything.
    assert_eq!(found[3].linked_merged_pull_requests.len(), 1);
    assert_eq!(found[3].linked_merged_pull_requests[0].number, 20);
    assert!(found[3].open_pull_requests_complete);
    assert!(!found[4].open_pull_requests_complete);
}

#[test]
fn null_linked_pull_requests_keep_the_issue_answer_and_mark_links_incomplete() {
    let found = answers(
        "issue-status-null-linked",
        &[
            issue(
                1,
                json!([]),
                json!([
                    Value::Null,
                    change("owner/repo", 21, "OPEN"),
                    change("owner/repo", 20, "MERGED"),
                    Value::Null,
                ]),
            ),
            issue(
                2,
                closed_by(change("owner/repo", 30, "MERGED")),
                json!([Value::Null]),
            ),
            issue(
                3,
                closed_by(Value::Null),
                json!([Value::Null, change("other/fork", 22, "MERGED")]),
            ),
        ],
        json!([]),
    )
    .unwrap()
    .into_iter()
    .map(Result::unwrap)
    .collect::<Vec<_>>();

    assert_eq!(found[0].status, Status::Open);
    assert_eq!(found[0].kind, Some(Kind::Issue));
    assert_eq!(
        found[0]
            .open_pull_requests
            .iter()
            .map(|change| (change.repository.as_str(), change.number))
            .collect::<Vec<_>>(),
        [("owner/repo", 21)]
    );
    assert_eq!(
        found[0]
            .linked_merged_pull_requests
            .iter()
            .map(|change| (change.repository.as_str(), change.number))
            .collect::<Vec<_>>(),
        [("owner/repo", 20)]
    );
    assert!(!found[0].open_pull_requests_complete);

    assert_eq!(found[1].status, finished_by("owner/repo", 30));
    assert!(found[1].open_pull_requests.is_empty());
    assert!(found[1].linked_merged_pull_requests.is_empty());
    assert!(!found[1].open_pull_requests_complete);

    assert_eq!(
        found[2].status,
        Status::Closed {
            closed_as: Some(IssueState::Completed)
        }
    );
    assert!(found[2].open_pull_requests.is_empty());
    assert_eq!(
        found[2]
            .linked_merged_pull_requests
            .iter()
            .map(|change| (change.repository.as_str(), change.number))
            .collect::<Vec<_>>(),
        [("other/fork", 22)]
    );
    assert!(!found[2].open_pull_requests_complete);
}

#[test]
fn null_linked_pull_request_errors_keep_the_issue_answer() {
    let found = answers(
        "issue-status-null-linked-errors",
        &[
            issue(
                1,
                json!([]),
                json!([
                    Value::Null,
                    change("owner/repo", 21, "OPEN"),
                    change("owner/repo", 20, "MERGED"),
                    Value::Null,
                ]),
            ),
            issue(
                2,
                closed_by(change("owner/repo", 30, "MERGED")),
                json!([Value::Null]),
            ),
            issue(3, json!([]), json!([change("owner/repo", 22, "OPEN")])),
        ],
        json!([
            {
                "type": "FORBIDDEN",
                "message": "Resource protected by organization SAML enforcement",
                "path": ["repository", "p0", "closedByPullRequestsReferences", "nodes", 0]
            },
            {
                "type": "NOT_FOUND",
                "message": "Could not resolve to a PullRequest",
                "path": [
                    "repository",
                    "p0",
                    "closedByPullRequestsReferences",
                    "nodes",
                    3,
                    "repository"
                ]
            },
            {
                "message": "Could not resolve linked pull request",
                "path": ["repository", "p1", "closedByPullRequestsReferences", "nodes", 0]
            },
        ]),
    )
    .unwrap()
    .into_iter()
    .map(Result::unwrap)
    .collect::<Vec<_>>();

    assert_eq!(found[0].status, Status::Open);
    assert_eq!(found[0].kind, Some(Kind::Issue));
    assert_eq!(
        found[0]
            .open_pull_requests
            .iter()
            .map(|change| (change.repository.as_str(), change.number))
            .collect::<Vec<_>>(),
        [("owner/repo", 21)]
    );
    assert_eq!(
        found[0]
            .linked_merged_pull_requests
            .iter()
            .map(|change| (change.repository.as_str(), change.number))
            .collect::<Vec<_>>(),
        [("owner/repo", 20)]
    );
    assert!(!found[0].open_pull_requests_complete);

    assert_eq!(found[1].status, finished_by("owner/repo", 30));
    assert!(found[1].open_pull_requests.is_empty());
    assert!(found[1].linked_merged_pull_requests.is_empty());
    assert!(!found[1].open_pull_requests_complete);

    assert_eq!(found[2].status, Status::Open);
    assert_eq!(
        found[2]
            .open_pull_requests
            .iter()
            .map(|change| (change.repository.as_str(), change.number))
            .collect::<Vec<_>>(),
        [("owner/repo", 22)]
    );
    assert!(found[2].open_pull_requests_complete);
}

#[test]
fn errors_outside_null_linked_pull_requests_still_fail_the_issue() {
    let mut null_connection = issue(2, json!([]), json!([]));
    null_connection["closedByPullRequestsReferences"] = Value::Null;

    let found = answers(
        "issue-status-linked-errors-rejected",
        &[
            issue(1, json!([]), json!([change("owner/repo", 21, "OPEN")])),
            null_connection,
            issue(3, json!([]), json!([Value::Null])),
            issue(4, json!([]), json!([Value::Null])),
            issue(5, json!([]), json!([Value::Null])),
            issue(6, json!([]), json!([Value::Null])),
            issue(7, json!([]), json!([Value::Null])),
            issue(8, json!([]), json!([Value::Null])),
            issue(9, json!([]), json!([Value::Null])),
            issue(10, json!([]), json!([])),
        ],
        json!([
            {
                "type": "FORBIDDEN",
                "message": "Non-null linked PR error",
                "path": ["repository", "p0", "closedByPullRequestsReferences", "nodes", 0]
            },
            {
                "type": "FORBIDDEN",
                "message": "Null connection error",
                "path": ["repository", "p1", "closedByPullRequestsReferences", "nodes", 0]
            },
            {
                "type": "FORBIDDEN",
                "message": "Connection field error",
                "path": ["repository", "p2", "closedByPullRequestsReferences"]
            },
            {
                "type": "FORBIDDEN",
                "message": "Nodes field error",
                "path": ["repository", "p3", "closedByPullRequestsReferences", "nodes"]
            },
            {
                "type": "FORBIDDEN",
                "message": "PageInfo error",
                "path": [
                    "repository",
                    "p4",
                    "closedByPullRequestsReferences",
                    "pageInfo",
                    "hasNextPage"
                ]
            },
            {
                "type": "FORBIDDEN",
                "message": "Out-of-bounds linked PR error",
                "path": ["repository", "p5", "closedByPullRequestsReferences", "nodes", 1]
            },
            {
                "type": "FORBIDDEN",
                "message": "Omitted linked PR",
                "path": ["repository", "p6", "closedByPullRequestsReferences", "nodes", 0]
            },
            {
                "type": "SERVICE_UNAVAILABLE",
                "message": "Timeline unavailable",
                "path": ["repository", "p6", "timelineItems"]
            },
            {
                "type": "SERVICE_UNAVAILABLE",
                "message": "Issue error",
                "path": ["repository", "p7"]
            },
            {
                "type": "UNAUTHORIZED",
                "message": "Unauthorized",
                "path": ["repository", "p8", "closedByPullRequestsReferences", "nodes", 0]
            },
        ]),
    )
    .unwrap();

    assert_eq!(found[0], Err("Non-null linked PR error".to_owned()));
    assert_eq!(found[1], Err("Null connection error".to_owned()));
    assert_eq!(found[2], Err("Connection field error".to_owned()));
    assert_eq!(found[3], Err("Nodes field error".to_owned()));
    assert_eq!(found[4], Err("PageInfo error".to_owned()));
    assert_eq!(found[5], Err("Out-of-bounds linked PR error".to_owned()));
    assert_eq!(found[6], Err("Timeline unavailable".to_owned()));
    assert_eq!(found[7], Err("Issue error".to_owned()));
    assert_eq!(found[8], Err("Unauthorized".to_owned()));
    assert_eq!(found[9].as_ref().unwrap().status, Status::Open);
    assert!(found[9].as_ref().unwrap().open_pull_requests_complete);

    let with_unplaced = answers(
        "issue-status-linked-error-with-unplaced",
        &[issue(1, json!([]), json!([Value::Null]))],
        json!([
            {
                "type": "FORBIDDEN",
                "message": "Omitted linked PR",
                "path": ["repository", "p0", "closedByPullRequestsReferences", "nodes", 0]
            },
            {"message": "Batch failed"},
        ]),
    )
    .unwrap();
    assert_eq!(with_unplaced, [Err("Batch failed".to_owned())]);

    let rate_limited = answers(
        "issue-status-linked-error-rate-limited",
        &[issue(1, json!([]), json!([Value::Null]))],
        json!([
            {
                "type": "RATE_LIMITED",
                "message": "API rate limit exceeded",
                "path": ["repository", "p0", "closedByPullRequestsReferences", "nodes", 0]
            }
        ]),
    )
    .unwrap_err();
    assert!(rate_limited.rate_limit().is_some(), "{rate_limited:?}");
}

#[test]
fn a_merged_pull_request_says_which_branch_it_reached() {
    let mut release = change("owner/repo", 1, "MERGED");
    release["title"] = "Change".into();
    release["baseRefName"] = "release".into();
    let closed = issue(2, closed_by(release.clone()), json!([]));
    let mut unsaid = change("owner/repo", 3, "MERGED");
    unsaid["title"] = "Change".into();
    unsaid["repository"]["defaultBranchRef"] = Value::Null;
    for (status, reached) in statuses("issue-status-base", &[release, closed, unsaid])
        .into_iter()
        .zip(["release", "release", "main"])
    {
        let Status::Finished {
            finished_by: FinishedBy::PullRequest(merged),
        } = &status
        else {
            panic!("{status:?}");
        };
        assert_eq!(
            (merged.base.as_str(), merged.base_is_default),
            (reached, false)
        );
    }
}

#[test]
fn a_partial_answer_is_unknown_and_leaves_the_others_standing() {
    let whole = issue(1, json!([]), json!([]));
    let hidden = issue(2, closed_by(Value::Null), json!([]));
    let found = answers(
        "issue-status-partial",
        &[whole.clone(), hidden, Value::Null, Value::Null, Value::Null],
        json!([
            // What closed it exists, out of this account's sight.
            {"type": "NOT_FOUND", "message": "Could not resolve the closer",
             "path": ["repository", "p1", "timelineItems", "nodes", 0, "closer"]},
            {"type": "NOT_FOUND", "message": "Could not resolve", "path": ["repository", "p2"]},
            {"type": "SERVICE_UNAVAILABLE", "message": "Something went wrong",
             "path": ["repository", "p3"]},
        ]),
    )
    .unwrap();
    assert_eq!(found[0].as_ref().unwrap().status, Status::Open);
    assert_eq!(found[1], Err("Could not resolve the closer".to_owned()));
    assert_eq!(found[2].as_ref().unwrap().status, Status::NotFound);
    assert_eq!(found[3], Err("Something went wrong".to_owned()));
    // Nothing there and nothing said about it.
    assert!(found[4].is_err());

    // An error that names no number may be about any.
    let found = answers(
        "issue-status-unplaced",
        &[whole],
        json!([{"message": "Something went wrong"}]),
    )
    .unwrap();
    assert_eq!(found, [Err("Something went wrong".to_owned())]);
}

#[test]
fn an_answer_missing_any_part_it_needs_is_unknown() {
    let closed = issue(1, closed_by(change("owner/repo", 20, "MERGED")), json!([]));
    let spoiled = |path: &str, value: Value| {
        let mut node = closed.clone();
        *node.pointer_mut(path).unwrap() = value;
        node
    };
    let mut null_without_page_info = spoiled(
        "/closedByPullRequestsReferences/nodes",
        json!([Value::Null]),
    );
    null_without_page_info["closedByPullRequestsReferences"]["pageInfo"] = Value::Null;
    for node in [
        spoiled("/number", json!(2)),
        spoiled("/repository/nameWithOwner", json!("owner/elsewhere")),
        spoiled("/state", json!("ARCHIVED")),
        spoiled("/timelineItems", Value::Null),
        spoiled("/timelineItems/nodes", json!([])),
        spoiled("/timelineItems/nodes", json!([Value::Null])),
        // Closed, by GitHub's own account of it reopened last.
        spoiled(
            "/timelineItems/nodes",
            json!([{"__typename": "ReopenedEvent"}]),
        ),
        spoiled(
            "/timelineItems/nodes/0",
            json!({"__typename": "ClosedEvent"}),
        ),
        spoiled(
            "/timelineItems/nodes/0/closer/__typename",
            json!("SomethingNew"),
        ),
        spoiled("/timelineItems/nodes/0/closer/state", json!("SOMETHING")),
        spoiled("/timelineItems/nodes/0/closer/baseRefName", Value::Null),
        spoiled("/closedByPullRequestsReferences", Value::Null),
        spoiled("/closedByPullRequestsReferences/nodes", Value::Null),
        spoiled(
            "/closedByPullRequestsReferences/nodes",
            json!([{"state": "OPEN"}]),
        ),
        spoiled("/closedByPullRequestsReferences/pageInfo", Value::Null),
        null_without_page_info,
    ] {
        let found = answers(
            "issue-status-spoiled",
            std::slice::from_ref(&node),
            json!([]),
        )
        .unwrap();
        assert!(found[0].is_err(), "{node}: {found:?}");
    }
}

#[test]
fn a_refused_request_or_a_missing_repository_fails_whole() {
    let limited = json!({"data": {"repository": null},
        "errors": [{"type": "RATE_LIMITED", "message": "API rate limit already exceeded"}]});
    let error = ask("issue-status-limited", limited, "", 1).unwrap_err();
    assert!(error.rate_limit().is_some(), "{error:?}");

    let missing = json!({"data": {"repository": null}, "errors": [{"type": "NOT_FOUND",
        "path": ["repository"], "message": "Could not resolve to a Repository"}]});
    let error = ask("issue-status-no-repository", missing, "", 1).unwrap_err();
    assert_eq!(error.reported_detail(), "Could not resolve to a Repository");
    assert!(error.rate_limit().is_none());
}

/// A title that speaks of a rate limit beside another number's error is no
/// limit, while headers that spend the quota are one for the next request.
#[test]
fn only_errors_and_headers_speak_of_a_rate_limit() {
    let mut titled = issue(1, json!([]), json!([]));
    titled["title"] = "GitHub says rate limit exceeded".into();
    let body = json!({"data": {"repository": {"nameWithOwner": "owner/repo", "p0": titled, "p1": null}},
        "errors": [{"type": "NOT_FOUND", "path": ["repository", "p1"], "message": "Could not resolve"}]});
    let limit = |scope| polling::with_scope(scope, || polling::rate_limit("github.com"));
    let found = ask("issue-status-titled", body.clone(), "", 2).unwrap();
    assert_eq!(found[0].as_ref().unwrap().status, Status::Open);
    assert!(limit("issue-status-titled").is_none());

    let spent = "HTTP/2.0 200 OK\r\nX-Ratelimit-Remaining: 0\r\nX-Ratelimit-Reset: 99999999999\r\nX-Ratelimit-Resource: graphql\r\n\r\n";
    let found = ask("issue-status-spent", body, spent, 2).unwrap();
    assert_eq!(found[1].as_ref().unwrap().status, Status::NotFound);
    assert_eq!(
        limit("issue-status-spent").unwrap().retry_at,
        99_999_999_999
    );
}

#[test]
fn every_number_is_one_object_of_one_request() {
    let forge = Arc::new(Forge {
        body: json!({"data": {"repository": {"nameWithOwner": "owner/repo"}}}),
        headers: "",
        queries: Mutex::default(),
    });
    let numbers = (1..=BATCH as u64).collect::<Vec<_>>();
    let found = polling::with_scope("issue-status-batch", || {
        GitHubService::new("gh", forge.clone())
            .issue_answers(&repository(), &numbers, &CancellationToken::new())
            .unwrap()
    });
    assert!(found.iter().all(Result::is_err));
    let queries = forge.queries.lock().unwrap();
    assert_eq!(queries.len(), 1);
    let query = queries[0]
        .iter()
        .find_map(|argument| argument.strip_prefix("query="))
        .unwrap();
    assert!(query.starts_with("query CagentsIssueStatus("));
    assert_eq!(query.matches(":issueOrPullRequest(").count(), BATCH);
    assert_eq!(query.matches('{').count(), query.matches('}').count());
    // The numbers travel only as variables.
    assert!(queries[0].contains(&"p49=50".to_owned()));
}

/// One user's processes asking for `scope`'s repository, and GitHub's side.
struct Shared {
    root: tempfile::TempDir,
    scope: &'static str,
    now: Cell<u64>,
    asked: RefCell<Vec<Vec<u64>>>,
}

impl Shared {
    fn new(scope: &'static str) -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(
            root.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        Self {
            root,
            scope,
            now: Cell::new(NOW),
            asked: RefCell::default(),
        }
    }

    fn read(
        &self,
        numbers: &[u64],
        reply: impl Fn(u64) -> Result<Result<Answer, String>, GitHubError>,
    ) -> Report {
        read_with(
            self.root.path(),
            self.scope,
            &repository(),
            numbers,
            &CancellationToken::new(),
            || self.now.get(),
            |numbers, _| {
                self.asked.borrow_mut().push(numbers.to_vec());
                numbers.iter().map(|&number| reply(number)).collect()
            },
            || Ok(()),
        )
        .unwrap()
    }

    fn requests(&self) -> Vec<Vec<u64>> {
        self.asked.take()
    }
}

fn open(number: u64) -> Answer {
    Answer {
        status: Status::Open,
        kind: Some(Kind::Issue),
        title: Some(format!("Bug {number}")),
        url: Some(
            format!("https://github.com/owner/repo/issues/{number}")
                .parse()
                .unwrap(),
        ),
        open_pull_requests: Vec::new(),
        linked_merged_pull_requests: Vec::new(),
        open_pull_requests_complete: true,
    }
}

fn is_unknown(item: &Item) -> bool {
    matches!(item.answer.status, Status::Unknown { .. })
}

#[test]
fn callers_share_one_read_of_each_number_every_two_minutes() {
    let shared = Shared::new("issue-status-shared");
    let whole = |number| Ok(Ok(open(number)));
    let first = shared.read(&[3, 1, 3], whole);
    assert_eq!(
        first
            .items
            .iter()
            .map(|item| item.number)
            .collect::<Vec<_>>(),
        [3, 1]
    );
    assert_eq!((first.source, first.outcome), ("network", "succeeded"));
    assert_eq!(shared.requests(), [[3, 1]]);

    // Only what nobody asked about yet is read.
    shared.now.set(NOW + pr_status::MAX_AGE - 1);
    let second = shared.read(&[1, 2], whole);
    assert_eq!(second.items[0].age_seconds, Some(pr_status::MAX_AGE - 1));
    assert_eq!(second.items[0].answer, open(1));
    assert_eq!(second.items[1].age_seconds, Some(0));
    assert_eq!(shared.requests(), [[2]]);
    assert_eq!(shared.read(&[1, 2], whole).source, "cache");
    assert!(shared.requests().is_empty());

    shared.now.set(NOW + pr_status::MAX_AGE);
    shared.read(&[1, 2, 3], whole);
    assert_eq!(shared.requests(), [[1, 3]]);

    let many = (1000..1120).collect::<Vec<_>>();
    assert_eq!(shared.read(&many, whole).items.len(), 120);
    assert_eq!(
        shared.requests().iter().map(Vec::len).collect::<Vec<_>>(),
        [50, 50, 20]
    );
}

#[test]
fn a_failed_read_is_unknown_beside_what_was_last_read() {
    let shared = Shared::new("issue-status-failed");
    shared.read(&[1], |number| Ok(Ok(open(number))));
    shared.now.set(NOW + 1000);
    shared.requests();
    let away = |_| Err(GitHubError::Inspection("GitHub is away".into()));
    let numbers = (1..=60).collect::<Vec<_>>();
    let report = shared.read(&numbers, away);
    assert!(report.items.iter().all(is_unknown));
    assert_eq!(report.items[0].fetched_at, None);
    let last = report.items[0].last_read.as_ref().unwrap();
    assert_eq!((&last.answer, last.fetched_at), (&open(1), NOW));
    assert!(report.items[1].last_read.is_none());
    assert_eq!(report.outcome, "failed");
    assert_eq!(report.error.as_deref(), Some("GitHub is away"));
    assert_eq!(report.retry_at, Some(NOW + 1000 + pr_status::MAX_AGE));
    // One request failed, and nobody repeats it before its time.
    assert_eq!(shared.requests().len(), 1);
    assert_eq!(shared.read(&[1, 99], away).error, report.error);
    assert!(shared.requests().is_empty());

    shared.now.set(NOW + 1000 + pr_status::MAX_AGE);
    let report = shared.read(&[1], |number| Ok(Ok(open(number))));
    assert_eq!((report.outcome, report.error), ("succeeded", None));
}

#[test]
fn one_number_that_fails_waits_by_itself() {
    let shared = Shared::new("issue-status-one-failed");
    let reply = |number: u64| {
        Ok(if number == 2 {
            Err("Something went wrong".to_owned())
        } else {
            Ok(open(number))
        })
    };
    let report = shared.read(&[1, 2], reply);
    assert_eq!(report.items[0].answer.status, Status::Open);
    assert_eq!(
        report.items[1].answer.status,
        Status::Unknown {
            error: "Something went wrong".into()
        }
    );
    assert_eq!((report.outcome, report.error), ("failed", None));
    assert_eq!(report.retry_at, Some(NOW + pr_status::MAX_AGE));
    shared.requests();
    let report = shared.read(&[2, 3], reply);
    assert!(is_unknown(&report.items[0]));
    assert_eq!(report.items[1].answer.status, Status::Open);
    assert_eq!(shared.requests(), [[3]]);
}

#[test]
fn a_rate_limit_stops_every_reader_until_it_resets() {
    let shared = Shared::new("issue-status-rate-limited");
    // The shared budget goes by the real clock.
    let now = polling::now();
    shared.now.set(now);
    let due = now + 3600;
    let numbers = (1..=60).collect::<Vec<_>>();
    let report = shared.read(&numbers, |_| {
        Err(GitHubError::RateLimited {
            limit: polling::RateLimit::primary("graphql", due),
        })
    });
    assert!(report.items.iter().all(is_unknown));
    assert_eq!(report.retry_at, Some(due));
    assert_eq!(shared.requests().len(), 1);
    let limit = pr_status::peek_cooldown(shared.root.path(), shared.scope, "github.com", "graphql");
    assert_eq!(limit.unwrap().retry_at, due);

    // One another command met holds here too, for a repository not yet read.
    let other = Shared::new("issue-status-limited-elsewhere");
    other.now.set(now);
    pr_status::record_cooldown(
        other.root.path(),
        other.scope,
        "github.com",
        &polling::RateLimit::primary("graphql", due),
        &CancellationToken::new(),
    )
    .unwrap();
    let report = other.read(&[1], |number| Ok(Ok(open(number))));
    assert!(is_unknown(&report.items[0]));
    assert_eq!((report.source, report.retry_at), ("cache", Some(due)));
    assert!(other.requests().is_empty());
}

#[test]
fn a_switched_account_publishes_nothing() {
    let shared = Shared::new("issue-status-switched");
    let checks = Cell::new(0);
    let read = read_with(
        shared.root.path(),
        shared.scope,
        &repository(),
        &[1],
        &CancellationToken::new(),
        || NOW,
        |numbers, _| Ok(numbers.iter().map(|&number| Ok(open(number))).collect()),
        || {
            checks.set(checks.get() + 1);
            if checks.get() == 1 {
                Ok(())
            } else {
                Err("switched".into())
            }
        },
    );
    assert_eq!(read.unwrap_err(), "switched");
    shared.read(&[1], |number| Ok(Ok(open(number))));
    assert_eq!(shared.requests(), [[1]]);
}

#[test]
fn a_list_that_cannot_be_asked_about_is_refused() {
    assert_eq!(distinct(&[2, 1, 2]).unwrap(), [2, 1]);
    for numbers in [
        vec![0],
        vec![i32::MAX as u64 + 1],
        (1..=MAX_NUMBERS as u64 + 1).collect(),
    ] {
        assert!(distinct(&numbers).is_err());
    }
}

#[test]
fn non_plain_repository_components_are_rejected_before_asking_github() {
    let shared = Shared::new("issue-status-invalid-repo");
    for (owner, name) in [
        ("owner", "repo?foo=bar"),
        ("owner", "repo#frag"),
        ("owner", "repo%2f.."),
        ("owner", "repo name"),
    ] {
        let repo = GitHubRepoKey::new("github.com", None, owner, name).unwrap();
        let read = read_with(
            shared.root.path(),
            shared.scope,
            &repo,
            &[1],
            &CancellationToken::new(),
            || NOW,
            |_, _| panic!("must not query GitHub for {owner}/{name}"),
            || Ok(()),
        );
        assert!(read.is_err(), "{owner}/{name}");
    }
}
