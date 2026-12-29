use super::*;
use crate::github::{ReviewDiffSide, ReviewEvent, ReviewThreadSubject};
use std::sync::Mutex;

/// The host the recorded checkout's remote is on, its own so no other
/// test's GitHub cooldown reaches it.
const HOST: &str = "review-operation-test.invalid";

/// Records every command the services build. The checkout's remotes read as
/// one `origin`, on [`HOST`] unless `remote` says otherwise; gh answers what
/// `gh` gives an answer for, and anything else fails as cancelled, which
/// leaves no GitHub backoff to stop the next command being built.
#[derive(Default)]
struct Recorder {
    commands: Mutex<Vec<CommandSpec>>,
    remote: Option<&'static str>,
    ssh_host: Option<&'static str>,
    ssh_fetch_host: Option<&'static str>,
    gh: Option<fn(&[String]) -> Option<String>>,
}

impl Recorder {
    fn commands(&self) -> Vec<CommandSpec> {
        std::mem::take(&mut self.commands.lock().unwrap())
    }
}

fn succeeded(stdout: String) -> ProcessOutput {
    ProcessOutput {
        exit_code: Some(0),
        signal: None,
        success: true,
        stdout: stdout.into_bytes(),
        stderr: Vec::new(),
    }
}

impl ProcessExecutor for Recorder {
    fn execute(
        &self,
        spec: &CommandSpec,
        _: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        self.commands.lock().unwrap().push(spec.clone());
        if spec
            .arguments
            .iter()
            .any(|argument| argument == "--get-regexp")
        {
            let url = self.remote.map_or_else(
                || format!("https://{HOST}/octo-org/demo.git"),
                str::to_owned,
            );
            return Ok(succeeded(format!("remote.origin.url\n{url}\0")));
        }
        if spec.program == Path::new("ssh")
            && let Some(host) = self.ssh_host
        {
            let args = arguments(spec);
            let host = if args == ["-G", "--", "github-work"] {
                host
            } else {
                assert_eq!(args, ["-G", "-l", "git", "--", "github-work"]);
                self.ssh_fetch_host.unwrap_or(host)
            };
            return Ok(succeeded(format!("hostname {host}\n")));
        }
        if spec.program == Path::new("gh")
            && let Some(answer) = self.gh.and_then(|gh| gh(&arguments(spec)))
        {
            return Ok(succeeded(answer));
        }
        Err(crate::process::process_failure(
            spec,
            ProcessFailureKind::Cancelled,
            "recorded",
            false,
        ))
    }
}

fn repository() -> GitHubRepoKey {
    GitHubRepoKey::new(HOST, None, "octo-org", "demo").unwrap()
}

fn key(number: u64) -> PullRequestKey {
    PullRequestKey {
        repository: repository(),
        number,
    }
}

/// A picture as a window sends it, which may be one no address names.
fn picture(commit: &str, path: &str) -> CommittedPicture {
    serde_json::from_value(serde_json::json!({ "commit": commit, "path": path })).unwrap()
}

fn oid(seed: char) -> Oid {
    Oid::parse(seed.to_string().repeat(40)).unwrap()
}

fn fetch_range(remote: &str, number: u64) -> PullRequestFetch {
    PullRequestFetch {
        remote: remote.into(),
        number,
        base_branch: ValidatedBranchName::parse("main").unwrap(),
        base: Some(oid('b')),
        head: oid('a'),
    }
}

fn arguments(spec: &CommandSpec) -> Vec<String> {
    spec.arguments
        .iter()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect()
}

/// Answers `operation` in a checkout at `/srv/demo` with recorded services.
fn answer(operation: ReviewOperation) -> (Result<ReviewAnswer, ReviewFailure>, Vec<CommandSpec>) {
    answer_with(Recorder::default(), "/srv/demo", operation)
}

/// Answers `operation` in the checkout at `worktree` with `recorder`.
fn answer_with(
    recorder: Recorder,
    worktree: &str,
    operation: ReviewOperation,
) -> (Result<ReviewAnswer, ReviewFailure>, Vec<CommandSpec>) {
    let recorder = Arc::new(recorder);
    let git = RepositoryService::new("git", recorder.clone());
    let result = operation.answer(&git, Path::new(worktree), &CancellationToken::new());
    (result, recorder.commands())
}

/// A value from the window, hostile as it may be: it reaches gh only as
/// the value of one GraphQL variable, never as an argument of its own.
const HOSTILE: &str = "--hostname=evil.example -c core.pager=sh";

/// Each operation runs the services' own commands: Git with `-C` the
/// checkout and the subcommand the service chose, gh only against the
/// checkout's own GitHub host, the window's values carried as values.
#[test]
fn each_operation_runs_the_services_own_commands() {
    let thread = AddReviewThreadRequest {
        review_id: "PRR_1".into(),
        path: "src/lib.rs".into(),
        subject: ReviewThreadSubject::Lines {
            line: 3,
            side: ReviewDiffSide::Right,
            start_line: None,
            start_side: None,
        },
        body: HOSTILE.into(),
    };
    let operations = [
        ReviewOperation::Remotes,
        ReviewOperation::FetchRange(fetch_range("origin", 7)),
        ReviewOperation::RangeEntries {
            old: oid('a'),
            new: oid('b'),
        },
        ReviewOperation::PruneRefs { retain: vec![7] },
        ReviewOperation::Context(key(7)),
        ReviewOperation::Refresh(key(7)),
        ReviewOperation::FilePage {
            key: key(7),
            cursor: Some(HOSTILE.into()),
        },
        ReviewOperation::Conversation(key(7)),
        ReviewOperation::Activity(key(7)),
        ReviewOperation::FailedLog {
            repository: repository(),
            job: 7,
        },
        ReviewOperation::RerunFailedJobs {
            repository: repository(),
            run: 7,
        },
        ReviewOperation::PullRequest(key(7)),
        ReviewOperation::SearchPullRequests {
            repository: repository(),
            query: HOSTILE.into(),
            cursor: None,
        },
        ReviewOperation::StartReview {
            repository: repository(),
            pull_request_id: "PR_1".into(),
            commit_oid: oid('a').to_string(),
        },
        ReviewOperation::AddThread {
            repository: repository(),
            request: thread.clone(),
        },
        ReviewOperation::UpdateComment {
            repository: repository(),
            comment_id: "C_1".into(),
            body: HOSTILE.into(),
        },
        ReviewOperation::AddComment {
            repository: repository(),
            pull_request_id: "PR_1".into(),
            body: HOSTILE.into(),
        },
        ReviewOperation::Submit {
            repository: repository(),
            request: SubmitReviewRequest {
                pull_request_id: "PR_1".into(),
                commit_oid: oid('a').to_string(),
                review_id: Some("PRR_1".into()),
                event: ReviewEvent::Comment,
                body: HOSTILE.into(),
            },
        },
        ReviewOperation::ResolveThread {
            repository: repository(),
            thread_id: "T_1".into(),
            resolved: true,
        },
        ReviewOperation::SetFilesViewed {
            repository: repository(),
            pull_request_id: "PR_1".into(),
            paths: vec!["src/lib.rs".into(), "-rf".into()],
            viewed: true,
        },
        ReviewOperation::SetFileViewed {
            repository: repository(),
            pull_request_id: "PR_1".into(),
            path: "-rf".into(),
            viewed: false,
        },
        ReviewOperation::ListPullRequests(ListPullRequestsRequest {
            repository: repository(),
            state: crate::github::PullRequestStateFilter::Open,
            limit: crate::github::SIDEBAR_PULL_REQUEST_LIMIT,
        }),
        ReviewOperation::Files(key(7)),
        ReviewOperation::MergeBase {
            key: key(7),
            base: oid('a').to_string(),
            head: oid('b').to_string(),
        },
        ReviewOperation::AddSingleThread {
            key: key(7),
            commit: oid('a').to_string(),
            request: thread.clone(),
        },
        ReviewOperation::Reply {
            repository: repository(),
            request: ReplyToThreadRequest {
                thread_id: "T_1".into(),
                review_id: None,
                body: HOSTILE.into(),
            },
        },
        ReviewOperation::DeleteComment {
            repository: repository(),
            comment_id: "C_1".into(),
        },
        ReviewOperation::Discard {
            repository: repository(),
            review_id: "PRR_1".into(),
        },
        ReviewOperation::PullRequestPage {
            repository: repository(),
            cursor: Some(HOSTILE.into()),
        },
        ReviewOperation::ReviewRequestPage {
            repository: repository(),
            cursor: Some(HOSTILE.into()),
        },
        ReviewOperation::ReviewRequestHistoryPage {
            key: key(7),
            before: Some(HOSTILE.into()),
        },
        ReviewOperation::Picture(picture(&"a".repeat(40), "shots/--output=a.png")),
        ReviewOperation::IssuePage {
            repository: repository(),
            open: true,
            search: HOSTILE.into(),
            cursor: Some(HOSTILE.into()),
        },
        ReviewOperation::Issue(key(9)),
        ReviewOperation::SetIssueState {
            repository: repository(),
            issue_id: "I_9".into(),
            state: crate::work::IssueState::NotPlanned,
        },
    ];
    for operation in operations {
        let github = operation.repository().is_some();
        let (_, commands) = answer(operation.clone());
        assert!(!commands.is_empty(), "{operation:?} ran nothing");
        let mut ran_gh = false;
        for command in &commands {
            let arguments = arguments(command);
            match command.program.to_str() {
                Some("git") => {
                    let directory = arguments.iter().position(|argument| argument == "-C");
                    assert_eq!(
                        directory.map(|index| arguments[index + 1].as_str()),
                        Some("/srv/demo"),
                        "{operation:?}: {arguments:?}"
                    );
                }
                Some("gh") => {
                    ran_gh = true;
                    assert!(
                        matches!(arguments[0].as_str(), "api" | "pr"),
                        "{arguments:?}"
                    );
                    let host = arguments
                        .iter()
                        .position(|argument| argument == "--hostname")
                        .map(|index| arguments[index + 1].as_str());
                    let selector = arguments
                        .iter()
                        .position(|argument| argument == "-R")
                        .map(|index| arguments[index + 1].as_str());
                    assert!(
                        host == Some(HOST)
                            || selector == Some(format!("{HOST}/octo-org/demo").as_str()),
                        "{operation:?}: {arguments:?}"
                    );
                }
                program => panic!("{operation:?} ran {program:?}"),
            }
            // The window's values are values: none is an argument of its own.
            for argument in &arguments {
                assert!(
                    argument != HOSTILE
                        && argument != "-rf"
                        && !argument.starts_with("--hostname="),
                    "{operation:?}: {arguments:?}"
                );
            }
        }
        assert_eq!(ran_gh, github, "{operation:?}: {commands:?}");
    }
}

/// A value no review sends, or a repository the checkout doesn't name, is
/// refused before anything runs.
#[test]
fn values_a_review_never_sends_are_refused() {
    let mut elsewhere = repository();
    elsewhere.host = "evil.example".into();
    let mut fork = repository();
    fork.owner = "someone-else".into();
    let viewed = |path: &str| ReviewOperation::SetFileViewed {
        repository: repository(),
        pull_request_id: "PR_1".into(),
        path: path.into(),
        viewed: true,
    };
    let fetch =
        |remote: &str, number: u64| ReviewOperation::FetchRange(fetch_range(remote, number));
    let unchecked = [
        ReviewOperation::Context(key(0)),
        ReviewOperation::MergeBase {
            key: key(7),
            base: "HEAD".into(),
            head: oid('b').to_string(),
        },
        ReviewOperation::StartReview {
            repository: repository(),
            pull_request_id: "PR 1; deleteRepository".into(),
            commit_oid: oid('a').to_string(),
        },
        ReviewOperation::StartReview {
            repository: repository(),
            pull_request_id: "PR_1".into(),
            commit_oid: "abc".into(),
        },
        ReviewOperation::DeleteComment {
            repository: repository(),
            comment_id: "--paginate".to_owned() + &" ".repeat(3),
        },
        viewed("../../etc/passwd"),
        viewed("/etc/passwd"),
        viewed("src/../../outside"),
        viewed(""),
        ReviewOperation::FilePage {
            key: key(7),
            cursor: Some("next\n--hostname".into()),
        },
        fetch("--upload-pack=touch /tmp/owned", 7),
        fetch("../other", 7),
        fetch("ext::sh -c id", 7),
        fetch("/srv/other", 7),
        fetch("origin", 0),
        ReviewOperation::Context(PullRequestKey {
            repository: GitHubRepoKey {
                owner: "..".into(),
                ..repository()
            },
            number: 7,
        }),
    ];
    let commit = "a".repeat(40);
    let commit = commit.as_str();
    let pictures = [
        ("HEAD", "a.png"),
        ("--batch-all-objects", "a.png"),
        (&commit[..12], "a.png"),
        (commit, "../a.png"),
        (commit, "/etc/a.png"),
        (commit, "shots/../../a.png"),
        (commit, "a.png\0"),
        (commit, ".env"),
        (commit, ""),
    ]
    .map(|(commit, path)| ReviewOperation::Picture(picture(commit, path)));
    for operation in unchecked.into_iter().chain(pictures) {
        let (result, commands) = answer(operation.clone());
        assert!(
            matches!(&result, Err(ReviewFailure::Refused(_))),
            "{operation:?}: {result:?}"
        );
        assert!(commands.is_empty(), "{operation:?} ran {commands:?}");
    }
    // Another repository is refused once the checkout's remotes are read.
    for repository in [elsewhere, fork] {
        let operation = ReviewOperation::Context(PullRequestKey {
            repository,
            number: 7,
        });
        let (result, commands) = answer(operation.clone());
        let Err(ReviewFailure::Refused(message)) = &result else {
            panic!("{operation:?}: {result:?}");
        };
        assert!(message.contains("none of the remotes of"), "{message}");
        // Only gh's own reading of the checkout may run, for a remote that
        // names the repository on another host, as an ssh alias does.
        assert!(
            commands
                .iter()
                .all(|command| command.program == Path::new("git")
                    || arguments(command)[..2] == ["repo", "view"]),
            "{commands:?}"
        );
    }
    // A bare name Git would take as a path inside the checkout is refused
    // unless the checkout configures that remote.
    let (result, commands) = answer(fetch("upstream", 7));
    assert!(
        matches!(&result, Err(ReviewFailure::Refused(message)) if message.contains("isn't one of the checkout's remotes")),
        "{result:?}"
    );
    assert!(
        commands.iter().all(|command| arguments(command)
            .iter()
            .all(|argument| argument != "fetch")),
        "{commands:?}"
    );
    // A list longer than the application asks for, or a batch larger than one, is refused.
    for operation in [
        ReviewOperation::ListPullRequests(ListPullRequestsRequest {
            repository: repository(),
            state: crate::github::PullRequestStateFilter::Open,
            limit: crate::github::SIDEBAR_PULL_REQUEST_LIMIT + 1,
        }),
        ReviewOperation::SetFilesViewed {
            repository: repository(),
            pull_request_id: "PR_1".into(),
            paths: (0..=crate::github::VIEWED_BATCH_SIZE)
                .map(|index| format!("src/{index}.rs"))
                .collect(),
            viewed: true,
        },
    ] {
        let (result, commands) = answer(operation.clone());
        assert!(
            matches!(&result, Err(ReviewFailure::Refused(_))),
            "{operation:?}: {result:?}"
        );
        assert!(commands.is_empty(), "{operation:?} ran {commands:?}");
    }
}

/// A read that pages follows GitHub's cursor with the same command against
/// the same repository, the cursor carried as a value; a batch too large
/// for an argument goes to gh's standard input, not its arguments.
#[test]
fn follow_up_commands_stay_on_the_checkouts_repository() {
    fn pages(arguments: &[String]) -> Option<String> {
        let query = arguments
            .iter()
            .find(|argument| argument.starts_with("query="))?;
        if !query.contains("files(first:100") {
            return None;
        }
        let next = !arguments
            .iter()
            .any(|argument| argument.starts_with("cursor="));
        Some(
            serde_json::json!({"data": {"repository": {"pullRequest": {"files": {
                "nodes": [{
                    "path": if next { "a.rs" } else { "b.rs" },
                    "additions": 1,
                    "deletions": 0,
                    "changeType": "MODIFIED",
                    "viewerViewedState": "UNVIEWED",
                }],
                "pageInfo": {"hasNextPage": next, "endCursor": HOSTILE},
            }}}}})
            .to_string(),
        )
    }
    let recorder = Recorder {
        gh: Some(pages),
        ..Recorder::default()
    };
    let (result, commands) = answer_with(recorder, "/srv/demo", ReviewOperation::Files(key(7)));
    let Ok(ReviewAnswer::Files(files)) = result else {
        panic!("{result:?}");
    };
    assert_eq!(files.files.len(), 2);
    let reads: Vec<_> = commands
        .iter()
        .filter(|command| command.program == Path::new("gh"))
        .map(arguments)
        .collect();
    assert_eq!(reads.len(), 2, "{reads:?}");
    for read in &reads {
        let host = read.iter().position(|argument| argument == "--hostname");
        assert_eq!(host.map(|index| read[index + 1].as_str()), Some(HOST));
        assert!(read.iter().all(|argument| argument != HOSTILE), "{read:?}");
    }
    assert!(reads[1].contains(&format!("cursor={HOSTILE}")), "{reads:?}");

    let deep = format!("{}file.rs", "directory/".repeat(150));
    let (_, commands) = answer(ReviewOperation::SetFilesViewed {
        repository: repository(),
        pull_request_id: "PR_1".into(),
        paths: (0..crate::github::VIEWED_BATCH_SIZE)
            .map(|index| format!("{deep}{index}"))
            .collect(),
        viewed: true,
    });
    let batch = commands
        .iter()
        .find(|command| command.program == Path::new("gh"))
        .expect("the batch is sent");
    let batch_arguments = arguments(batch);
    assert!(batch_arguments.ends_with(&["--input".into(), "-".into()]));
    assert!(
        batch_arguments
            .iter()
            .all(|argument| !argument.contains(&deep))
    );
    assert!(String::from_utf8_lossy(batch.stdin.as_deref().unwrap_or_default()).contains(&deep));
}

/// A checkout whose remote reaches GitHub through an ssh host alias names
/// its alias, not GitHub's host, so gh's own reading of the checkout, as the
/// project's key was read, decides whether it is the repository asked about.
#[test]
fn a_remote_through_an_ssh_alias_names_its_repository() {
    fn resolve(arguments: &[String]) -> Option<String> {
        (arguments[..2] == ["repo", "view"]).then(|| {
            format!(r#"{{"nameWithOwner":"octo-org/demo","url":"https://{HOST}/octo-org/demo"}}"#)
        })
    }
    let aliased = || Recorder {
        remote: Some("git@github-work:octo-org/demo.git"),
        ssh_host: Some(HOST),
        gh: Some(resolve),
        ..Recorder::default()
    };
    let worktree = "/srv/aliased";
    let (result, commands) = answer_with(
        aliased(),
        worktree,
        ReviewOperation::MatchRemote(repository()),
    );
    assert_eq!(
        result,
        Ok(ReviewAnswer::MatchedRemote(Some("origin".into())))
    );
    let views = |commands: &[CommandSpec]| {
        commands
            .iter()
            .filter(|command| arguments(command).starts_with(&["repo".into(), "view".into()]))
            .count()
    };
    assert_eq!(views(&commands), 1, "{commands:?}");
    // gh's answer is kept for the checkout's remotes.
    let (_, commands) = answer_with(aliased(), worktree, ReviewOperation::Context(key(7)));
    assert_eq!(views(&commands), 0, "{commands:?}");
    // The fetch's explicit user can select a different host even when
    // gh's host-only resolution still points at this repository.
    let (result, commands) = answer_with(
        Recorder {
            ssh_fetch_host: Some("changed.example"),
            ..aliased()
        },
        worktree,
        ReviewOperation::MatchRemote(repository()),
    );
    assert_eq!(result, Ok(ReviewAnswer::MatchedRemote(None)));
    assert_eq!(views(&commands), 0, "{commands:?}");
    let (result, commands) = answer_with(
        Recorder {
            ssh_host: Some("changed.example"),
            ..aliased()
        },
        worktree,
        ReviewOperation::MatchRemote(repository()),
    );
    assert_eq!(result, Ok(ReviewAnswer::MatchedRemote(None)));
    assert_eq!(views(&commands), 1, "{commands:?}");
    // It names this repository only, not another on the same host.
    let mut fork = repository();
    fork.owner = "someone-else".into();
    let (result, _) = answer_with(
        aliased(),
        worktree,
        ReviewOperation::Context(PullRequestKey {
            repository: fork,
            number: 7,
        }),
    );
    assert!(
        matches!(result, Err(ReviewFailure::Refused(_))),
        "{result:?}"
    );
}

#[test]
fn repository_resolution_failure_refuses_a_change_before_it_runs() {
    let recorder = Recorder {
        remote: Some("git@github-work:octo-org/demo.git"),
        ssh_host: Some(HOST),
        ..Recorder::default()
    };
    let (result, commands) = answer_with(
        recorder,
        "/srv/alias-resolution-failed",
        ReviewOperation::DeleteComment {
            repository: repository(),
            comment_id: "PRRC_1".into(),
        },
    );
    assert_eq!(result, Err(ReviewFailure::Refused("gh: recorded".into())));
    let forge: Vec<_> = commands
        .iter()
        .filter(|command| command.program == Path::new("gh"))
        .collect();
    assert_eq!(forge.len(), 1);
    assert!(arguments(forge[0]).starts_with(&["repo".into(), "view".into()]));
}

/// Only the review's typed requests cross to a device: a command line
/// can't be sent at all.
#[test]
fn a_device_is_never_sent_a_command_line() {
    let generic = r#"{"Command":{"worktree":"/srv/demo","command":{"program":"Git","arguments":["status"]}}}"#;
    let error = serde_json::from_str::<RepositoryRequest>(generic).unwrap_err();
    assert!(error.to_string().contains("unknown variant"), "{error}");
}

/// A request and its answer read back as they were sent, failures keeping
/// what the review tells apart.
#[test]
fn a_review_reads_back_as_it_was_sent() {
    let request = RepositoryRequest::Review {
        worktree: "/srv/demo".into(),
        operation: ReviewOperation::SetFilesViewed {
            repository: repository(),
            pull_request_id: "PR_1".into(),
            paths: vec!["a.rs".into()],
            viewed: true,
        },
    };
    let wire: RepositoryRequest =
        serde_json::from_str(&serde_json::to_string(&request).unwrap()).unwrap();
    assert_eq!(wire, request);
    assert!(!request.mutates());
    assert!(
        RepositoryRequest::Review {
            worktree: "/srv/demo".into(),
            operation: ReviewOperation::PruneRefs { retain: vec![] },
        }
        .mutates()
    );

    let comment = PullRequestComment {
        id: Some("C_1".into()),
        author: None,
        body: "Looks good".into(),
        created_at: "2026-01-01T00:00:00Z".into(),
        url: url::Url::parse("https://github.com/octo-org/demo/pull/7#c1").unwrap(),
        viewer_did_author: true,
        viewer_can_update: true,
        viewer_can_delete: false,
        comment_state: None,
    };
    for reply in [
        RepositoryReply::Review(Ok(ReviewAnswer::Conversation(PullRequestConversation {
            threads_truncated: false,
            threads: vec![PullRequestReviewThread {
                id: "T_1".into(),
                path: "a.rs".into(),
                line: Some(3),
                start_line: None,
                side: ReviewDiffSide::Left,
                start_side: None,
                outdated: false,
                resolved: false,
                collapsed: false,
                viewer_can_resolve: true,
                viewer_can_unresolve: false,
                comments: vec![comment.clone()],
                truncated: false,
            }],
            comments: vec![comment],
            reviews: Vec::new(),
            truncated: false,
            viewer: Some("octocat".into()),
        }))),
        RepositoryReply::Review(Ok(ReviewAnswer::Viewed(vec![
            ("a.rs".into(), Ok(ReviewMutationOutcome::Applied(()))),
            ("b.rs".into(), Err(ReviewFailure::Failed("lost".into()))),
        ]))),
        RepositoryReply::Review(Err(ReviewFailure::HeadMoved {
            expected: oid('a'),
            actual: oid('b'),
        })),
    ] {
        let wire: RepositoryReply =
            serde_json::from_str(&serde_json::to_string(&reply).unwrap()).unwrap();
        assert_eq!(wire, reply);
    }
}

/// A device with an older version doesn't say as whom it read a discussion.
#[test]
fn a_discussion_of_an_older_device_is_read() {
    let mut answer = serde_json::to_value(ReviewAnswer::Conversation(
        PullRequestConversation::default(),
    ))
    .unwrap();
    let conversation = answer["Conversation"].as_object_mut().unwrap();
    assert!(conversation.remove("viewer").is_some());
    assert_eq!(
        serde_json::from_value::<ReviewAnswer>(answer).unwrap(),
        ReviewAnswer::Conversation(PullRequestConversation::default())
    );
}

/// A failure reaches the review as the local service's would: a refusal as
/// a process that never ran, in its own words; a moved head as one.
#[test]
fn a_failure_reads_as_the_service_would_have_failed() {
    let refused = ReviewFailure::Refused("studio has an older cagents.".into());
    let GitHubError::Process(failure) = refused.clone().into_github() else {
        panic!("a refusal is a process that never ran");
    };
    assert_eq!(failure.kind, ProcessFailureKind::Refused);
    assert!(!failure.started);
    assert_eq!(failure.to_string(), "studio has an older cagents.");
    assert_eq!(
        refused.into_repository().to_string(),
        "studio has an older cagents."
    );
    assert!(matches!(
        ReviewFailure::HeadMoved {
            expected: oid('a'),
            actual: oid('b'),
        }
        .into_repository(),
        RepositoryError::PullRequestHeadMoved { .. }
    ));
    assert!(matches!(
        ReviewFailure::from(GitHubError::Inspection("lost".into())).into_github(),
        GitHubError::Inspection(_)
    ));
}
