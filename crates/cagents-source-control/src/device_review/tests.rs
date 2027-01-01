use super::*;
use cagents::process::ProcessFailureKind;

fn device(transport: Transport) -> DeviceReview {
    DeviceReview::with_transport("/srv/demo".into(), Some("studio".into()), transport)
}

fn key() -> PullRequestKey {
    PullRequestKey::new(
        GitHubRepoKey::new("github.com", None, "octo-org", "demo").unwrap(),
        7,
    )
    .unwrap()
}

/// A device too old to answer a review says to update it, as a request
/// that never ran, and a lost answer is not mistaken for one.
#[test]
fn an_older_device_says_to_update_it_to_review() {
    let older = device(Arc::new(|_, _| {
        Err(format!(
            "{}: unknown variant `Review`",
            super::super::UNREADABLE_REQUEST
        ))
    }));
    let cancellation = CancellationToken::new();
    let update = "studio has an older cagents. Update studio to review pull requests here.";
    let Err(GitHubError::Process(failure)) = older.review_context(&key(), &cancellation) else {
        panic!("an older device's answer is a refusal");
    };
    assert_eq!(failure.kind, ProcessFailureKind::Refused);
    assert!(!failure.started);
    assert_eq!(failure.to_string(), update);
    let git = older
        .remotes(Path::new("/srv/demo"), &cancellation)
        .unwrap_err();
    assert_eq!(git.to_string(), update);

    let lost = device(Arc::new(|_, _| Err("The device stopped answering".into())));
    assert!(matches!(
        lost.review_context(&key(), &cancellation),
        Err(GitHubError::Inspection(_))
    ));
    let viewed = lost.set_files_viewed(
        &key().repository,
        "PR_1",
        &["a.rs".into(), "b.rs".into()],
        true,
        &cancellation,
    );
    assert_eq!(viewed.len(), 2);
    assert!(
        viewed
            .iter()
            .all(|(_, outcome)| matches!(outcome, Err(GitHubError::Inspection(_)))),
        "a lost change may have been made"
    );
}

/// The base a review names is a field older versions don't know. A device
/// without it answers with the base branch's tip, which is the comparison
/// asked for only until the branch moves on; a window without it sends what it
/// always has.
#[test]
fn a_device_or_window_older_than_a_reviews_recorded_base_still_reviews() {
    let oid = |seed: &str| Oid::parse(seed.repeat(40)).unwrap();
    let fetch = PullRequestFetch {
        remote: "origin".into(),
        number: 7,
        base_branch: cagents::repository::ValidatedBranchName::parse("main").unwrap(),
        base: Some(oid("b")),
        head: oid("a"),
    };
    let answering = |tip: Oid| {
        device(Arc::new(move |request, _| {
            let RepositoryRequest::Review {
                operation: ReviewOperation::FetchRange(fetch),
                ..
            } = request
            else {
                panic!("{request:?}");
            };
            let (head_mirror, base_mirror) =
                cagents::repository::pull_request_refs(fetch.number).unwrap();
            Ok(RepositoryReply::Review(Ok(ReviewAnswer::Range(
                PullRequestRange {
                    number: fetch.number,
                    base_branch: fetch.base_branch,
                    head_mirror,
                    base_mirror,
                    head: fetch.head,
                    base_tip: tip.clone(),
                    merge_base: tip.clone(),
                },
            ))))
        }))
    };
    let range = |tip: Oid| {
        answering(tip).fetch_pull_request_range(
            Path::new("/srv/demo"),
            &fetch,
            &CancellationToken::new(),
        )
    };
    assert_eq!(range(oid("b")).unwrap().base_tip, oid("b"));
    assert_eq!(
        range(oid("c")).unwrap_err().to_string(),
        "studio has an older cagents. Update studio to review pull requests here."
    );

    let older = format!(
        r#"{{"FetchRange":{{"remote":"origin","number":7,"base_branch":"main","head":"{}"}}}}"#,
        oid("a")
    );
    let ReviewOperation::FetchRange(read) = serde_json::from_str(&older).unwrap() else {
        panic!("an older window's fetch is read");
    };
    assert_eq!(
        read,
        PullRequestFetch {
            base: None,
            ..fetch
        }
    );
    assert_eq!(
        serde_json::to_string(&ReviewOperation::FetchRange(read)).unwrap(),
        older
    );
}

#[test]
fn hanging_up_a_read_is_cancellation_and_leaves_the_device_ready() {
    let host = "device-cancel-read.invalid";
    let key = PullRequestKey::new(GitHubRepoKey::new(host, None, "o", "r").unwrap(), 7).unwrap();
    let cancel = CancellationToken::new();
    let caller = cancel.clone();
    let review = device(Arc::new(move |_, token| {
        caller.cancel();
        assert!(token.unwrap().is_cancelled());
        Err("connection closed".into())
    }));
    let Err(GitHubError::Process(failure)) = review.pull_request(&key, &cancel) else {
        panic!("expected a cancelled read");
    };
    assert_eq!(failure.kind, ProcessFailureKind::Cancelled);
    assert!(review.polling_ready(host, false));
}

/// Issues, activity and logs are reads as well, so a pane that no longer
/// wants one doesn't hold the device's connection until it answers.
#[test]
fn issue_and_check_reads_can_be_hung_up() {
    let host = "device-cancel-issues.invalid";
    let key = PullRequestKey::new(GitHubRepoKey::new(host, None, "o", "r").unwrap(), 7).unwrap();
    let repository = &key.repository;
    type Read<'a> = &'a dyn Fn(&DeviceReview, &CancellationToken) -> Option<GitHubError>;
    let reads: [(&str, Read); 4] = [
        ("activity", &|review, cancel| {
            review.activity(&key, cancel).err()
        }),
        ("failed log", &|review, cancel| {
            review.failed_log(repository, 11, cancel).err()
        }),
        ("issues", &|review, cancel| {
            review.issue_page(repository, true, "", None, cancel).err()
        }),
        ("issue", &|review, cancel| {
            review.issue(repository, 7, cancel).err()
        }),
    ];
    for (name, read) in reads {
        let cancel = CancellationToken::new();
        let caller = cancel.clone();
        let review = device(Arc::new(move |_, token| {
            caller.cancel();
            assert!(token.is_some_and(CancellationToken::is_cancelled));
            Err("connection closed".into())
        }));
        let Some(GitHubError::Process(failure)) = read(&review, &cancel) else {
            panic!("expected the {name} read to be cancelled");
        };
        assert_eq!(failure.kind, ProcessFailureKind::Cancelled, "{name}");
        assert!(review.polling_ready(host, false), "{name}");
    }
}

#[test]
fn a_review_diff_uses_the_same_cancellation_as_the_review() {
    use cagents::repository::{DiffBasis, RepoPath};

    let cancel = CancellationToken::new();
    let caller = cancel.clone();
    let review = device(Arc::new(move |request, token| {
        assert!(matches!(request, RepositoryRequest::Diff(_)));
        caller.cancel();
        assert!(token.unwrap().is_cancelled());
        Err("connection closed".into())
    }));
    let request = DiffRequest {
        worktree: "/srv/demo".into(),
        basis: DiffBasis::IndexToWorktree,
        path: RepoPath::parse("a.rs").unwrap(),
        old_path: None,
    };
    let Err(RepositoryError::Process(failure)) = review.diff(&request, &cancel) else {
        panic!("expected a cancelled comparison");
    };
    assert_eq!(failure.kind, ProcessFailureKind::Cancelled);
}

#[test]
fn a_viewed_change_only_honors_cancellation_before_it_is_sent() {
    let repository = key().repository;
    let cancel = CancellationToken::new();
    let caller = cancel.clone();
    let review = device(Arc::new(move |_, token| {
        assert!(!caller.is_cancelled());
        caller.cancel();
        assert!(token.is_none());
        Ok(RepositoryReply::Review(Ok(ReviewAnswer::Done(
            ReviewMutationOutcome::Applied(()),
        ))))
    }));
    assert!(matches!(
        review.set_file_viewed(&repository, "PR_1", "a.rs", true, &cancel),
        Ok(ReviewMutationOutcome::Applied(()))
    ));
    let Err(GitHubError::Process(failure)) =
        review.set_file_viewed(&repository, "PR_1", "b.rs", true, &cancel)
    else {
        panic!("the next change was cancelled before sending");
    };
    assert_eq!(failure.kind, ProcessFailureKind::Cancelled);
    assert!(!failure.started);
}

/// A change whose answer was lost may have reached GitHub, so it is
/// reported as unknown, which the pane reconciles before anything is sent
/// again; one an older device refused never ran.
#[test]
fn a_lost_answer_to_a_change_is_not_reported_as_unmade() {
    let lost = device(Arc::new(|_, cancel| {
        assert!(cancel.is_none(), "a sent change keeps its connection");
        Err("The device stopped answering".into())
    }));
    let older = device(Arc::new(|_, _| {
        Err(format!(
            "{}: unknown variant `Review`",
            super::super::UNREADABLE_REQUEST
        ))
    }));
    let cancellation = CancellationToken::new();
    let repository = key().repository;
    let submit = SubmitReviewRequest {
        pull_request_id: "PR_1".into(),
        commit_oid: "a".repeat(40),
        review_id: None,
        event: cagents::github::ReviewEvent::Comment,
        body: "Looks good".into(),
    };
    let reply = ReplyToThreadRequest {
        thread_id: "PRRT_1".into(),
        review_id: None,
        body: "Done".into(),
    };
    let thread = AddReviewThreadRequest {
        review_id: "PRR_1".into(),
        path: "src/lib.rs".into(),
        subject: cagents::github::ReviewThreadSubject::Lines {
            line: 3,
            side: cagents::github::ReviewDiffSide::Right,
            start_line: None,
            start_side: None,
        },
        body: "Why?".into(),
    };
    let changes = |review: &DeviceReview| -> Vec<Result<ReviewMutationOutcome<()>, GitHubError>> {
        vec![
            review
                .add_review_thread(&repository, &thread, &cancellation)
                .map(|outcome| outcome.map(drop)),
            review.add_single_review_thread(&key(), &"a".repeat(40), &thread, &cancellation),
            review
                .start_review(&repository, "PR_1", &"a".repeat(40), &cancellation)
                .map(|outcome| outcome.map(drop)),
            review
                .submit_review(&repository, &submit, &cancellation)
                .map(|outcome| outcome.map(drop)),
            review
                .reply_to_thread(&repository, &reply, &cancellation)
                .map(|outcome| outcome.map(drop)),
            review
                .update_comment(&repository, "PRRC_1", "Edited", &cancellation)
                .map(|outcome| outcome.map(drop)),
            review.add_comment(&repository, "PR_1", "A comment", &cancellation),
            review.delete_comment(&repository, "PRRC_1", &cancellation),
            review.discard_review(&repository, "PRR_1", &cancellation),
            review.set_thread_resolved(&repository, "PRRT_1", true, &cancellation),
            review.rerun_failed_jobs(&repository, 11, &cancellation),
            review.set_issue_state(
                &repository,
                "I_1",
                cagents::work::IssueState::Completed,
                &cancellation,
            ),
        ]
    };
    let checkout_missing = device(Arc::new(|_, _| {
        Ok(RepositoryReply::Review(Err(ReviewFailure::Refused(
            "The device checkout could not be found".into(),
        ))))
    }));
    for outcome in changes(&checkout_missing) {
        let Err(GitHubError::Process(failure)) = outcome else {
            panic!("the checkout rejection never sent the change: {outcome:?}");
        };
        assert_eq!(failure.kind, ProcessFailureKind::Refused);
        assert!(!failure.started);
        assert_eq!(
            failure.to_string(),
            "The device checkout could not be found"
        );
    }
    for outcome in changes(&lost) {
        let Ok(ReviewMutationOutcome::OutcomeUnknown { failure }) = outcome else {
            panic!("a lost change may have been made: {outcome:?}");
        };
        assert!(failure.started);
        assert_eq!(failure.to_string(), "studio: The device stopped answering");
    }
    for outcome in changes(&older) {
        let Err(GitHubError::Process(failure)) = outcome else {
            panic!("an older device never ran the change: {outcome:?}");
        };
        assert_eq!(failure.kind, ProcessFailureKind::Refused);
    }
}

#[test]
fn the_window_asks_the_device_to_match_ssh_aliases() {
    let device = device(Arc::new(|request, _| {
        let RepositoryRequest::Review {
            worktree,
            operation,
        } = request
        else {
            panic!("{request:?}");
        };
        assert_eq!(worktree, Path::new("/srv/demo"));
        let answer = match operation {
            ReviewOperation::Remotes => ReviewAnswer::Remotes(vec![RemoteRecord {
                name: "upstream".into(),
                fetch_url: Some("git@github-work:octo-org/demo.git".into()),
                push_url: None,
                gh_resolved: None,
            }]),
            ReviewOperation::MatchRemote(repository) => {
                assert_eq!(repository, key().repository);
                ReviewAnswer::MatchedRemote(Some("upstream".into()))
            }
            operation => panic!("{operation:?}"),
        };
        Ok(RepositoryReply::Review(Ok(answer)))
    }));
    assert_eq!(
        device
            .matching_remote(
                Path::new("/srv/demo"),
                &key().repository,
                &CancellationToken::new()
            )
            .unwrap(),
        Some("upstream".into())
    );
}

/// The window's review reaches the daemon's answer as text both ways, and
/// gets back what the service there returned, or why it refused.
#[test]
fn a_device_review_is_answered_by_the_devices_services() {
    let directory = tempfile::tempdir().unwrap();
    let checkout = std::fs::canonicalize(directory.path()).unwrap();
    for arguments in [
        &["init", "-q", "--template="][..],
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/octo-org/demo.git",
        ],
    ] {
        assert!(
            std::process::Command::new("git")
                .current_dir(&checkout)
                .args(arguments)
                .status()
                .unwrap()
                .success()
        );
    }
    let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
    let transport: Transport = {
        let sent = sent.clone();
        Arc::new(move |request: RepositoryRequest, _| {
            let text = serde_json::to_string(&request).unwrap();
            sent.lock().unwrap().push(text.clone());
            let reply = super::super::run(
                serde_json::from_str(&text).unwrap(),
                &RepositoryService::system("git"),
                None,
                &CancellationToken::new(),
            )
            .map_err(|error| error.to_string())?;
            Ok(serde_json::from_str(&serde_json::to_string(&reply).unwrap()).unwrap())
        })
    };
    let review = DeviceReview::with_transport(checkout.clone(), None, transport);
    let cancellation = CancellationToken::new();
    let remotes = review.remotes(&checkout, &cancellation).unwrap();
    assert_eq!(remotes[0].name, "origin");
    // A path no forge reports is refused there, as a change never made.
    let outcome =
        review.set_file_viewed(&key().repository, "PR_1", "../outside", true, &cancellation);
    let Err(GitHubError::Process(failure)) = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(failure.kind, ProcessFailureKind::Refused);
    assert!(
        failure.message.contains("refused this request"),
        "{failure}"
    );
    // What crossed was typed values, not a command line.
    let sent = sent.lock().unwrap();
    assert!(
        sent.iter().all(|text| text.starts_with(r#"{"Review":"#)),
        "{sent:?}"
    );
    assert!(
        sent.iter()
            .all(|text| !text.contains("\"git\"") && !text.contains("\"gh\""))
    );
}

/// A picture a description shows comes from the device's repository, exactly
/// as it was committed. One the device doesn't have, one too large to send and
/// a device too old to be asked each leave it out.
#[test]
fn a_descriptions_picture_is_read_from_the_devices_repository() {
    let directory = tempfile::tempdir().unwrap();
    let checkout = std::fs::canonicalize(directory.path()).unwrap();
    let git = |arguments: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(&checkout)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.test"])
            .args(["-c", "commit.gpgsign=false"])
            .args(arguments)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .unwrap();
        assert!(output.status.success(), "{arguments:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let shown = [0, 255, b'"', b'\n'];
    git(&["init", "-q", "--template="]);
    std::fs::write(checkout.join("a.png"), shown).unwrap();
    std::fs::write(
        checkout.join("large.png"),
        vec![0_u8; cagents::repository::editor_file::FILE_PART_BYTES + 1],
    )
    .unwrap();
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "pictures"]);
    let commit = git(&["rev-parse", "HEAD"]);
    std::fs::write(checkout.join("a.png"), b"edited since").unwrap();

    let named = |path: &str| {
        cagents::chat_pictures::committed(&format!(
            "https://github.com/octo-org/demo/blob/{commit}/{path}?raw=true"
        ))
        .unwrap()
    };
    let review = DeviceReview::with_transport(
        checkout,
        None,
        Arc::new(|request, _| {
            let text = serde_json::to_string(&request).unwrap();
            let reply = super::super::run(
                serde_json::from_str(&text).unwrap(),
                &RepositoryService::system("git"),
                None,
                &CancellationToken::new(),
            )
            .map_err(|error| error.to_string())?;
            Ok(serde_json::from_str(&serde_json::to_string(&reply).unwrap()).unwrap())
        }),
    );
    assert_eq!(review.picture(&named("a.png")), Ok(shown.to_vec()));
    assert_eq!(review.picture(&named("b.png")), Err(Unread::Absent));
    assert_eq!(review.picture(&named("large.png")), Err(Unread::TooLarge));

    let older = device(Arc::new(|_, _| {
        Err(format!(
            "{}: unknown variant `Picture`",
            super::super::UNREADABLE_REQUEST
        ))
    }));
    assert_eq!(older.picture(&named("a.png")), Err(Unread::Absent));
}

/// A rate limit the device's gh meets pauses that device's reviews in this
/// window until its reset, without asking the device again, and never this
/// computer's gh or another device's, which may use other accounts.
#[test]
fn a_devices_rate_limit_pauses_only_that_device() {
    let host = "device-rate-limit-test.invalid";
    let key = PullRequestKey::new(GitHubRepoKey::new(host, None, "o", "r").unwrap(), 7).unwrap();
    let reset = polling::now() + 600;
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let limited = DeviceReview::with_transport(
        "/srv/demo".into(),
        Some("rate-limited-studio".into()),
        Arc::new({
            let asked = asked.clone();
            move |_, _| {
                asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(RepositoryReply::Review(Err(ReviewFailure::RateLimited(
                    RateLimit::primary("graphql", reset),
                ))))
            }
        }),
    );
    let other = DeviceReview::with_transport(
        "/srv/demo".into(),
        Some("other-studio".into()),
        Arc::new(|_, _| unreachable!()),
    );
    let cancellation = CancellationToken::new();
    assert!(limited.polling_ready(host, false));

    let Err(GitHubError::RateLimited { limit }) = limited.review_context(&key, &cancellation)
    else {
        panic!("the device's refusal reaches the pane as a rate limit");
    };
    assert_eq!(limit.retry_at, reset);
    assert!(!limited.polling_ready(host, false));
    assert!(!limited.polling_ready(host, true), "Try again waits too");
    assert_eq!(
        limited.polling_rate_limit(host).map(|limit| limit.retry_at),
        Some(reset)
    );

    // Until the reset, the window answers for the device.
    assert!(matches!(
        limited.pull_request_page(&key.repository, None, &cancellation),
        Err(GitHubError::RateLimited { .. })
    ));
    assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 1);

    // This computer's gh and another device keep their own budgets.
    assert!(polling::ready(host, false));
    assert!(polling::rate_limit(host).is_none());
    assert!(other.polling_ready(host, false));
    assert!(other.polling_rate_limit(host).is_none());
}

#[test]
fn a_devices_graphql_limit_leaves_rest_and_git_available() {
    let host = "device-resource-limit-test.invalid";
    let key = PullRequestKey::new(GitHubRepoKey::new(host, None, "o", "r").unwrap(), 7).unwrap();
    let reset = polling::now() + 600;
    let merge_base = "a".repeat(40);
    let device = DeviceReview::with_transport(
        "/srv/demo".into(),
        Some("resource-limited-studio".into()),
        Arc::new({
            let merge_base = merge_base.clone();
            move |request, _| {
                let RepositoryRequest::Review { operation, .. } = request else {
                    panic!("expected a review request");
                };
                let answer = match operation {
                    ReviewOperation::Context(_) => Err(ReviewFailure::RateLimited(
                        RateLimit::primary("graphql", reset),
                    )),
                    ReviewOperation::MergeBase { .. } => {
                        Ok(ReviewAnswer::MergeBase(merge_base.clone()))
                    }
                    ReviewOperation::AddSingleThread { .. } => {
                        Ok(ReviewAnswer::Done(ReviewMutationOutcome::Applied(())))
                    }
                    ReviewOperation::MatchRemote(_) => {
                        Ok(ReviewAnswer::MatchedRemote(Some("origin".into())))
                    }
                    _ => panic!("unexpected review operation {operation:?}"),
                };
                Ok(RepositoryReply::Review(answer))
            }
        }),
    );
    let cancellation = CancellationToken::new();
    assert!(matches!(
        device.review_context(&key, &cancellation),
        Err(GitHubError::RateLimited { .. })
    ));
    assert_eq!(
        device
            .review_merge_base(&key, &"b".repeat(40), &"c".repeat(40), &cancellation)
            .unwrap(),
        merge_base
    );
    assert!(matches!(
        device.add_single_review_thread(
            &key,
            &"c".repeat(40),
            &AddReviewThreadRequest {
                review_id: "pending".into(),
                path: "example.rs".into(),
                subject: cagents::github::ReviewThreadSubject::File,
                body: "Please clarify this behavior.".into(),
            },
            &cancellation,
        ),
        Ok(ReviewMutationOutcome::Applied(()))
    ));
    assert!(matches!(
        device.ask(
            Path::new("/srv/demo"),
            ReviewOperation::MatchRemote(key.repository),
            &cancellation
        ).unwrap(),
        ReviewAnswer::MatchedRemote(Some(remote)) if remote == "origin"
    ));
    assert!(!device.polling_ready(host, false));
}

#[test]
fn a_typed_rate_limit_in_a_batch_pauses_the_device() {
    let host = "device-change-rate-limit-test.invalid";
    let repository = GitHubRepoKey::new(host, None, "o", "r").unwrap();
    let reset = polling::now() + 600;
    let device = DeviceReview::with_transport(
        "/srv/demo".into(),
        Some("change-limited-studio".into()),
        Arc::new(move |_, cancel| {
            assert!(cancel.is_none(), "a sent batch keeps its connection");
            Ok(RepositoryReply::Review(Ok(ReviewAnswer::Viewed(vec![(
                "example.rs".into(),
                Err(ReviewFailure::RateLimited(RateLimit::primary(
                    "graphql", reset,
                ))),
            )]))))
        }),
    );
    let outcomes = device.set_files_viewed(
        &repository,
        "PR_1",
        &["example.rs".into()],
        true,
        &CancellationToken::new(),
    );
    assert!(matches!(
        outcomes[0].1,
        Err(GitHubError::RateLimited { .. })
    ));
    assert!(!device.polling_ready(host, false));
    assert!(polling::ready(host, false));
}

#[test]
fn a_transient_device_failure_backs_off_in_its_own_scope_and_recovers_on_success() {
    let host = "device-transient-backoff-test.invalid";
    let key = PullRequestKey::new(GitHubRepoKey::new(host, None, "o", "r").unwrap(), 9).unwrap();
    let mode = Arc::new(std::sync::atomic::AtomicU8::new(0));
    let failing = DeviceReview::with_transport(
        "/srv/demo".into(),
        Some("backoff-studio".into()),
        Arc::new({
            let mode = Arc::clone(&mode);
            move |_, _| match mode.load(std::sync::atomic::Ordering::SeqCst) {
                // 0: transient transport loss
                0 => Err("ssh connection dropped".into()),
                // 1: cancelled process (must not trigger backoff)
                1 => Ok(RepositoryReply::Review(Err(ReviewFailure::Process(
                    cagents::process::process_failure(
                        &cagents::process::CommandSpec::new("gh"),
                        ProcessFailureKind::Cancelled,
                        "cancelled",
                        false,
                    ),
                )))),
                // 2: refusal (must not trigger backoff)
                2 => Ok(RepositoryReply::Review(Err(ReviewFailure::Refused(
                    "bad cursor".into(),
                )))),
                // 3: non-cancelled process failure (triggers backoff)
                3 => Ok(RepositoryReply::Review(Err(ReviewFailure::Process(
                    cagents::process::process_failure(
                        &cagents::process::CommandSpec::new("gh"),
                        ProcessFailureKind::Io,
                        "tls handshake failed",
                        true,
                    ),
                )))),
                // 4: Viewed batch with a transient item failure (triggers backoff, does not call succeeded)
                4 => Ok(RepositoryReply::Review(Ok(ReviewAnswer::Viewed(vec![(
                    "a.rs".into(),
                    Err(ReviewFailure::Failed("connection reset".into())),
                )])))),
                // 5: success (clears transient backoff)
                _ => Ok(RepositoryReply::Review(Ok(ReviewAnswer::PullRequestPage(
                    PullRequestPage {
                        pull_requests: Vec::new(),
                        next_cursor: None,
                    },
                )))),
            }
        }),
    );
    let other = DeviceReview::with_transport(
        "/srv/demo".into(),
        Some("other-backoff-studio".into()),
        Arc::new(|_, _| unreachable!()),
    );
    let cancellation = CancellationToken::new();

    // Cancelled and refused failures do not trigger host backoff.
    mode.store(1, std::sync::atomic::Ordering::SeqCst);
    assert!(
        failing
            .pull_request_page(&key.repository, None, &cancellation)
            .is_err()
    );
    assert!(failing.polling_ready(host, false));

    mode.store(2, std::sync::atomic::Ordering::SeqCst);
    assert!(
        failing
            .pull_request_page(&key.repository, None, &cancellation)
            .is_err()
    );
    assert!(failing.polling_ready(host, false));

    // A transient transport failure backs off automatic polls only in this
    // device's scope while keeping manual Try again and other scopes ready.
    mode.store(0, std::sync::atomic::Ordering::SeqCst);
    assert!(
        failing
            .pull_request_page(&key.repository, None, &cancellation)
            .is_err()
    );
    assert!(!failing.polling_ready(host, false));
    assert!(
        failing.polling_ready(host, true),
        "manual Try again stays allowed"
    );
    assert!(failing.polling_rate_limit(host).is_none());
    assert!(polling::ready(host, false));
    assert!(other.polling_ready(host, false));

    // A subsequent successful read clears transient backoff.
    mode.store(5, std::sync::atomic::Ordering::SeqCst);
    assert!(
        failing
            .pull_request_page(&key.repository, None, &cancellation)
            .is_ok()
    );
    assert!(failing.polling_ready(host, false));

    // Non-cancelled Process failure also triggers scoped backoff.
    mode.store(3, std::sync::atomic::Ordering::SeqCst);
    assert!(
        failing
            .pull_request_page(&key.repository, None, &cancellation)
            .is_err()
    );
    assert!(!failing.polling_ready(host, false));
    assert!(polling::ready(host, false));

    // Clear with success, then verify a Viewed batch containing a transient
    // failure triggers backoff rather than calling succeeded().
    mode.store(5, std::sync::atomic::Ordering::SeqCst);
    assert!(
        failing
            .pull_request_page(&key.repository, None, &cancellation)
            .is_ok()
    );
    assert!(failing.polling_ready(host, false));

    mode.store(4, std::sync::atomic::Ordering::SeqCst);
    let outcomes = failing.set_files_viewed(
        &key.repository,
        "PR_1",
        &["a.rs".into()],
        true,
        &cancellation,
    );
    assert!(outcomes[0].1.is_err());
    assert!(
        !failing.polling_ready(host, false),
        "transient failure inside Viewed batch must back off, not clear backoff"
    );
    assert!(polling::ready(host, false));
}
