use super::*;
use crate::github::{ReviewDiffSide, ReviewEvent, ReviewThreadSubject};
use std::sync::Mutex;

/// The host the recorded checkout's remote is on, its own so no other
/// test's GitHub cooldown reaches it.
const HOST: &str = "review-operation-test.invalid";

/// Records every command the services build. The checkout's remotes read as
/// one `origin` on [`HOST`]; anything else fails as cancelled, which leaves
/// no GitHub backoff to stop the next command being built.
#[derive(Default)]
struct Recorder(Mutex<Vec<CommandSpec>>);

impl Recorder {
    fn commands(&self) -> Vec<CommandSpec> {
        std::mem::take(&mut self.0.lock().unwrap())
    }
}

impl ProcessExecutor for Recorder {
    fn execute(
        &self,
        spec: &CommandSpec,
        _: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        self.0.lock().unwrap().push(spec.clone());
        if spec
            .arguments
            .iter()
            .any(|argument| argument == "--get-regexp")
        {
            return Ok(ProcessOutput {
                exit_code: Some(0),
                signal: None,
                success: true,
                stdout: format!("remote.origin.url\nhttps://{HOST}/octo-org/demo.git\0")
                    .into_bytes(),
                stderr: Vec::new(),
            });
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

fn oid(seed: char) -> Oid {
    Oid::parse(seed.to_string().repeat(40)).unwrap()
}

fn arguments(spec: &CommandSpec) -> Vec<String> {
    spec.arguments
        .iter()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect()
}

/// Answers `operation` in a checkout at `/srv/demo` with recorded services.
fn answer(operation: ReviewOperation) -> (Result<ReviewAnswer, ReviewFailure>, Vec<CommandSpec>) {
    let recorder = Arc::new(Recorder::default());
    let git = RepositoryService::new("git", recorder.clone());
    let result = operation.answer(&git, Path::new("/srv/demo"), &CancellationToken::new());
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
        ReviewOperation::FetchRange {
            remote: "origin".into(),
            number: 7,
            base_branch: ValidatedBranchName::parse("main").unwrap(),
            head: oid('a'),
        },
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
            request: thread,
        },
        ReviewOperation::UpdateComment {
            repository: repository(),
            comment_id: "C_1".into(),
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
    let fetch = |remote: &str, number: u64| ReviewOperation::FetchRange {
        remote: remote.into(),
        number,
        base_branch: ValidatedBranchName::parse("main").unwrap(),
        head: oid('a'),
    };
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
    for operation in unchecked {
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
        assert!(message.contains("no remote of"), "{message}");
        assert!(
            commands
                .iter()
                .all(|command| command.program == Path::new("git")),
            "{commands:?}"
        );
    }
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
