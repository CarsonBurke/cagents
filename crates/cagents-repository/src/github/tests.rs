use super::*;
use std::{ffi::OsStr, sync::Mutex, thread};

fn wait_for_permit_waiters(pool: &CheckPermits, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while pool.lock().waiters.len() != count {
        assert!(Instant::now() < deadline, "permit waiter did not register");
        thread::yield_now();
    }
}

#[test]
fn successful_last_budget_response_is_read_then_future_calls_pause_until_reset() {
    let host = "headers-budget-test.invalid";
    let reset = polling::now() + 120;
    let output = format!(
        "HTTP/2.0 200 OK\r\nX-RateLimit-Remaining: 0\r\nX-RateLimit-Reset: {reset}\r\n\r\n{{\"data\":{{\"ok\":true}}}}"
    );
    let executor = Arc::new(FakeExecutor::with_outputs(vec![success(output.as_bytes())]));
    let service = GitHubService::new("gh", executor.clone());
    let repository = GitHubRepoKey::new(host, None, "o", "r").unwrap();
    assert_eq!(
        service
            .graphql(
                &repository,
                "query{viewer{login}}",
                vec![],
                &CancellationToken::new()
            )
            .unwrap()["ok"],
        true
    );
    assert_eq!(polling::rate_limit(host).unwrap().retry_at, reset);
    assert!(matches!(
        service.graphql(
            &repository,
            "query{viewer{login}}",
            vec![],
            &CancellationToken::new()
        ),
        Err(GitHubError::RateLimited { .. })
    ));
    assert_eq!(
        executor.commands.lock().unwrap().len(),
        1,
        "a paused read never launches gh"
    );
    let availability = GitHubAvailability::from_error(GitHubError::RateLimited {
        limit: polling::RateLimit::secondary(reset),
    });
    assert!(availability.guidance().contains("Retrying at"));
    assert!(!availability.guidance().contains("Could not connect"));
}

#[test]
fn an_answer_with_a_number_not_found_still_says_what_quota_is_left() {
    let repository = GitHubRepoKey::new("not-found-quota.invalid", None, "o", "r").unwrap();
    let output = format!(
        "HTTP/2.0 200 OK\r\nX-RateLimit-Limit: 5000\r\nX-RateLimit-Remaining: 900\r\nX-RateLimit-Reset: {}\r\n\r\n{}",
        polling::now() + 120,
        serde_json::json!({
            "data": {"repository": {"p0": null}},
            "errors": [{"type": "NOT_FOUND", "path": ["repository", "p0"], "message": "No."}],
        })
    );
    let mut answer = success(output.as_bytes()).unwrap();
    answer.success = false;
    answer.exit_code = Some(1);
    let service = GitHubService::new("gh", Arc::new(FakeExecutor::with_outputs(vec![Ok(answer)])));
    assert!(!polling::runs_low(&repository.authority()));
    let (answers, failure) = service.view_numbered(
        &repository,
        &[7],
        Duration::from_secs(9),
        &CancellationToken::new(),
    );
    assert!(failure.is_none(), "{failure:?}");
    assert_eq!(answers, [Numbered::Missing]);
    assert!(polling::runs_low(&repository.authority()));
}

#[test]
fn review_discovery_and_auth_pause_before_launching_gh_on_a_limited_remote() {
    let host = "review-discovery-pause.invalid";
    let repository = GitHubRepoKey::new(host, None, "o", "r").unwrap();
    let remotes = [remote("origin", &format!("https://{host}/o/r"))];
    let executor = Arc::new(FakeExecutor::default());
    let service = GitHubService::new("gh", executor.clone());
    let cancellation = CancellationToken::new();
    polling::failed(
        host,
        &GitHubError::RateLimited {
            limit: polling::RateLimit::secondary(polling::now() + 120),
        },
    );
    assert!(matches!(
        service.has_associated_remote(Path::new("/association"), &remotes, &cancellation),
        Err(GitHubError::RateLimited { .. })
    ));
    assert!(matches!(
        service.resolve_repository(Path::new("/repo"), &remotes, &cancellation),
        Err(GitHubError::RateLimited { .. })
    ));
    assert!(matches!(
        service.auth_status(&repository, &cancellation),
        Err(GitHubError::RateLimited { .. })
    ));
    assert!(executor.commands.lock().unwrap().is_empty());
}

#[test]
fn review_discovery_failure_shares_its_reset_with_the_next_project_read() {
    let host = "review-discovery-observed-limit.invalid";
    let remotes = [remote("origin", &format!("https://{host}/o/r"))];
    let executor = Arc::new(FakeExecutor::with_outputs(vec![Ok(ProcessOutput {
        exit_code: Some(1),
        signal: None,
        success: false,
        stdout: Vec::new(),
        stderr: b"secondary rate limit\nRetry-After: 120".to_vec(),
    })]));
    let service = GitHubService::new("gh", executor.clone());
    let cancellation = CancellationToken::new();
    assert!(matches!(
        service.resolve_repository(Path::new("/repo"), &remotes, &cancellation),
        Err(GitHubError::Process(_))
    ));
    assert!(polling::rate_limit(host).is_some());
    assert!(matches!(
        service.resolve_repository(Path::new("/repo"), &remotes, &cancellation),
        Err(GitHubError::RateLimited { .. })
    ));
    assert_eq!(executor.commands.lock().unwrap().len(), 1);
}

#[test]
fn cancelled_github_command_never_reaches_executor() {
    let fake = Arc::new(FakeExecutor::default());
    let service = GitHubService::new("custom-gh", fake.clone());
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let failure = service
        .execute(&CommandSpec::new("custom-gh"), &cancellation)
        .unwrap_err();
    assert_eq!(failure.kind, ProcessFailureKind::Cancelled);
    assert_eq!(failure.program, PathBuf::from("custom-gh"));
    assert!(!failure.started);
    assert!(fake.commands.lock().unwrap().is_empty());
    let pool = CheckPermits::new(1);
    assert!(pool.acquire(&cancellation).is_none());
    assert_eq!(pool.lock().available, 1);
    assert!(pool.lock().waiters.is_empty());
}

#[test]
fn github_permit_cancellation_wakes_without_releasing_capacity() {
    let pool = Arc::new(CheckPermits::new(1));
    let active = CancellationToken::new();
    let held = pool.acquire(&active).unwrap();
    let cancellation = CancellationToken::new();
    let (finished_tx, finished_rx) = mpsc::channel();
    let worker = {
        let pool = pool.clone();
        let cancellation = cancellation.clone();
        thread::spawn(move || {
            finished_tx
                .send(pool.acquire(&cancellation).is_none())
                .unwrap();
        })
    };
    wait_for_permit_waiters(&pool, 1);
    cancellation.cancel();
    let cancelled = finished_rx.recv_timeout(Duration::from_secs(2));
    // Release even if the assertion fails, so a regression cannot strand the worker.
    drop(held);
    worker.join().unwrap();
    assert!(cancelled.unwrap());
    assert_eq!(pool.lock().available, 1);
    assert!(pool.lock().waiters.is_empty());
}

#[test]
fn cancelled_notified_github_waiter_passes_available_capacity() {
    let pool = CheckPermits::new(1);
    let (first_tx, first_rx) = mpsc::sync_channel(1);
    let (second_tx, second_rx) = mpsc::sync_channel(1);
    let first = PermitWaiter {
        pool: &pool,
        sender: Arc::new(first_tx),
    };
    let second = PermitWaiter {
        pool: &pool,
        sender: Arc::new(second_tx),
    };
    {
        let mut state = pool.lock();
        state
            .waiters
            .extend([first.sender.clone(), second.sender.clone()]);
        state.wake_next();
        // Repeated releases/notifications never block behind a full signal.
        state.wake_next();
    }
    first_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert!(matches!(
        second_rx.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
    // This is the cancellation/unwind deregistration path after selection.
    drop(first);
    second_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(pool.lock().available, 1);
    drop(second);
    assert!(pool.lock().waiters.is_empty());
    // Disconnected registration cannot absorb a capacity notification.
    let (dead_tx, dead_rx) = mpsc::sync_channel(1);
    drop(dead_rx);
    let mut state = pool.lock();
    state.waiters.push_back(Arc::new(dead_tx));
    state.wake_next();
    assert!(state.waiters.is_empty());
}

#[test]
fn github_permits_preserve_concurrency_bound_and_release_after_unwind() {
    let pool = Arc::new(CheckPermits::new(2));
    let active = CancellationToken::new();
    let first = pool.acquire(&active).unwrap();
    let second = pool.acquire(&active).unwrap();
    let (acquired_tx, acquired_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let worker = {
        let pool = pool.clone();
        thread::spawn(move || {
            let _permit = pool.acquire(&CancellationToken::new()).unwrap();
            acquired_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        })
    };
    wait_for_permit_waiters(&pool, 1);
    assert!(matches!(
        acquired_rx.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
    assert_eq!(pool.lock().available, 0);
    drop(first);
    acquired_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(pool.lock().available, 0);
    drop(second);
    assert_eq!(pool.lock().available, 1);
    release_tx.send(()).unwrap();
    worker.join().unwrap();
    assert_eq!(pool.lock().available, 2);
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _permit = pool.acquire(&active).unwrap();
        panic!("injected holder unwind");
    }));
    assert_eq!(pool.lock().available, 2);
    assert!(pool.lock().waiters.is_empty());
}

#[derive(Default)]
struct FakeExecutor {
    commands: Mutex<Vec<CommandSpec>>,
    outputs: Mutex<Vec<Result<ProcessOutput, ProcessFailure>>>,
}

impl FakeExecutor {
    fn with_outputs(outputs: Vec<Result<ProcessOutput, ProcessFailure>>) -> Self {
        Self {
            commands: Mutex::new(Vec::new()),
            outputs: Mutex::new(outputs.into_iter().rev().collect()),
        }
    }
}

fn remote(name: &str, fetch_url: &str) -> crate::git::RemoteRecord {
    crate::git::RemoteRecord {
        name: name.into(),
        fetch_url: Some(fetch_url.into()),
        push_url: None,
        gh_resolved: None,
    }
}

#[test]
fn discovery_rate_limits_are_published_only_for_an_unambiguous_authority() {
    for association in [false, true] {
        for mixed in [false, true] {
            let host = format!("discovery-{association}-{mixed}.invalid");
            let first = GitHubRepoKey::new(&host, Some(8443), "o", "r").unwrap();
            let second = GitHubRepoKey::new(&host, Some(9443), "o", "r").unwrap();
            let remotes = [
                remote("origin", &format!("https://{}:{}/o/r", host, 8443)),
                remote(
                    "upstream",
                    &format!("https://{}:{}/o/r", host, if mixed { 9443 } else { 8443 }),
                ),
            ];
            let executor = Arc::new(FakeExecutor::with_outputs(vec![Ok(ProcessOutput {
                success: false,
                exit_code: Some(1),
                signal: None,
                stdout: vec![],
                stderr: b"secondary rate limit\nRetry-After: 120".to_vec(),
            })]));
            let service = GitHubService::new("gh", executor.clone());
            polling::with_scope("discovery-account", || {
                if association {
                    assert!(
                        service
                            .has_associated_remote(
                                Path::new("/association"),
                                &remotes,
                                &CancellationToken::new()
                            )
                            .is_err()
                    );
                } else {
                    assert!(
                        service
                            .resolve_repository(
                                Path::new("/fixture/repo"),
                                &remotes,
                                &CancellationToken::new()
                            )
                            .is_err()
                    );
                }
                assert_eq!(polling::rate_limit(&first.authority()).is_some(), !mixed);
                assert!(polling::rate_limit(&second.authority()).is_none());
            });
            assert_eq!(executor.commands.lock().unwrap().len(), 1);
            if association && !mixed {
                assert!(
                    executor.commands.lock().unwrap()[0]
                        .arguments
                        .iter()
                        .any(|arg| arg == first.authority().as_str())
                );
            }
        }
    }
}

#[test]
fn discovery_can_select_an_unlimited_port_when_another_candidate_is_paused() {
    let host = "discovery-mixed-admission.invalid";
    let first = GitHubRepoKey::new(host, Some(8443), "o", "r").unwrap();
    let second = GitHubRepoKey::new(host, Some(9443), "o", "r").unwrap();
    let remotes = [
        remote("origin", &format!("https://{host}:8443/o/r")),
        remote("upstream", &format!("https://{host}:9443/o/r")),
    ];
    let body = format!(r#"{{"nameWithOwner":"o/r","url":"https://{host}:9443/o/r"}}"#);
    let executor = Arc::new(FakeExecutor::with_outputs(vec![success(body.as_bytes())]));
    let service = GitHubService::new("gh", executor.clone());
    polling::with_scope("mixed-admission-account", || {
        polling::failed(
            &first.authority(),
            &GitHubError::RateLimited {
                limit: polling::RateLimit::secondary(polling::now() + 120),
            },
        );
        let selected = service
            .resolve_repository(
                Path::new("/fixture/repo"),
                &remotes,
                &CancellationToken::new(),
            )
            .unwrap();
        assert_eq!(selected, second);
        assert!(polling::rate_limit(&first.authority()).is_some());
        assert!(polling::rate_limit(&second.authority()).is_none());
    });
    assert_eq!(executor.commands.lock().unwrap().len(), 1);
}

#[test]
fn remote_for_repository_prefers_origin_among_matching_remotes() {
    let key = GitHubRepoKey::new("github.com", None, "Acme", "Widgets").unwrap();
    let remotes = [
        remote("upstream", "git@github.com:ACME/widgets.git"),
        remote("fork", "https://github.com/someone/widgets.git"),
        remote("origin", "https://github.com/acme/WIDGETS"),
    ];
    assert_eq!(
        remote_for_repository(&remotes, &key).as_deref(),
        Some("origin")
    );
    assert_eq!(
        remote_for_repository(&remotes[..2], &key).as_deref(),
        Some("upstream"),
        "without origin the first matching remote is used",
    );
    assert_eq!(
        remote_for_repository(&remotes[1..2], &key),
        None,
        "a remote of another repository never matches",
    );
    assert_eq!(
        remote_for_repository(
            &[crate::git::RemoteRecord {
                name: "origin".into(),
                fetch_url: None,
                push_url: None,
                gh_resolved: None,
            }],
            &key,
        ),
        None,
        "a remote without a fetch URL cannot be fetched from",
    );
}

#[test]
fn remote_for_repository_keeps_host_port_and_repository_boundaries() {
    let key = GitHubRepoKey::new("github.example", Some(8443), "Acme", "Widgets").unwrap();
    for url in [
        "https://other.example:8443/acme/widgets.git",
        "https://github.example/acme/widgets.git",
        "https://github.example:9443/acme/widgets.git",
        "https://github.example:8443/another/widgets.git",
        "https://github.example:8443/acme/another.git",
    ] {
        assert_eq!(
            remote_for_repository(&[remote("origin", url)], &key),
            None,
            "{url} must not match {key:?}",
        );
    }
    assert_eq!(
        remote_for_repository(
            &[remote(
                "origin",
                "ssh://git@github.example:8443/acme/widgets.git"
            )],
            &key,
        )
        .as_deref(),
        Some("origin"),
    );
}

impl ProcessExecutor for FakeExecutor {
    fn execute(
        &self,
        command: &CommandSpec,
        _cancellation: &CancellationToken,
    ) -> Result<ProcessOutput, ProcessFailure> {
        self.commands.lock().unwrap().push(command.clone());
        self.outputs.lock().unwrap().pop().unwrap()
    }
}

fn success(stdout: &[u8]) -> Result<ProcessOutput, ProcessFailure> {
    Ok(ProcessOutput {
        exit_code: Some(0),
        signal: None,
        success: true,
        stdout: stdout.into(),
        stderr: Vec::new(),
    })
}

fn repository() -> GitHubRepoKey {
    GitHubRepoKey::new("github.com", None, "owner", "repo").unwrap()
}

#[test]
fn remote_association_requires_public_github_or_a_known_enterprise_host() {
    let remote = |url: &str| crate::git::RemoteRecord {
        name: "origin".into(),
        fetch_url: Some(url.into()),
        push_url: None,
        gh_resolved: None,
    };
    let service = GitHubService::new("gh", Arc::new(FakeExecutor::default()));
    assert!(
        service
            .has_associated_remote(
                Path::new("/association"),
                &[remote("git@github.com:owner/repo.git")],
                &CancellationToken::new()
            )
            .unwrap()
    );
    assert!(
        !service
            .has_associated_remote(
                Path::new("/association"),
                &[remote("/local/repository")],
                &CancellationToken::new()
            )
            .unwrap()
    );
    let service = GitHubService::new(
        "gh",
        Arc::new(FakeExecutor::with_outputs(vec![
            success(br#"{"hosts":{}}"#),
            success(b"hostname enterprise.example\n"),
            success(br#"{"hosts":{"enterprise.example":[]}}"#),
        ])),
    );
    assert!(
        !service
            .has_associated_remote(
                Path::new("/association"),
                &[remote("https://git.example.com/owner/repo")],
                &CancellationToken::new()
            )
            .unwrap()
    );
    assert!(
        service
            .has_associated_remote(
                Path::new("/association"),
                &[remote("ssh://git@enterprise.example/owner/repo.git")],
                &CancellationToken::new()
            )
            .unwrap()
    );
    // Another forge's own host is ruled out without gh, which may be missing.
    let fake = Arc::new(FakeExecutor::default());
    let service = GitHubService::new("gh", fake.clone());
    for url in [
        "https://gitlab.com/owner/repo",
        "git@bitbucket.org:owner/repo.git",
        "https://codeberg.org/owner/repo.git",
    ] {
        assert!(
            !service
                .has_associated_remote(
                    Path::new("/association"),
                    &[remote(url)],
                    &CancellationToken::new()
                )
                .unwrap(),
            "{url}"
        );
    }
    assert!(fake.commands.lock().unwrap().is_empty());
}

/// A repository GitHub answered for has a GitHub remote, whatever it said.
#[test]
fn an_answer_about_another_repository_is_a_failed_read() {
    let error = GitHubError::InvalidResponse {
        source: Box::new(
            GitHubValidationError::InvalidPullRequestUrl(
                "https://github.com/new/repo/pull/7".into(),
            )
            .into(),
        ),
        process: success(b"{}").unwrap(),
    };
    assert!(error.answers_another_repository());
    assert!(matches!(
        GitHubAvailability::from_error(error),
        GitHubAvailability::Failed { .. }
    ));
    assert!(!GitHubError::Inspection("offline".into()).answers_another_repository());
}

/// An SSH address says how Git gets to the host, not which host it is.
#[test]
fn a_remote_through_an_ssh_alias_or_port_is_of_the_host_it_reaches() {
    let checkout = Path::new("/association/ssh");
    let cancellation = CancellationToken::new();
    let associated = |url: &str, outputs| {
        let fake = Arc::new(FakeExecutor::with_outputs(outputs));
        let service = GitHubService::new("gh", fake.clone());
        let found = service
            .has_associated_remote(checkout, &[remote("origin", url)], &cancellation)
            .unwrap();
        assert!(fake.outputs.lock().unwrap().is_empty(), "{url}");
        found
    };
    assert!(associated(
        "git@github-work:owner/repo.git",
        vec![success(b"user git\nhostname github.com\n")]
    ));
    assert!(associated(
        "ssh://git@ssh.github.com:443/owner/repo.git",
        vec![success(b"hostname ssh.github.com\n")]
    ));
    assert!(associated(
        "ssh://git@ssh-port.example:2222/owner/repo.git",
        vec![
            success(b"hostname ssh-port.example\n"),
            success(br#"{"hosts":{"ssh-port.example":[]}}"#),
        ]
    ));
    assert!(!associated(
        "git@elsewhere:owner/repo.git",
        vec![
            success(b"hostname git.example.com\n"),
            success(br#"{"hosts":{}}"#),
        ]
    ));

    let service = GitHubService::new("gh", Arc::new(FakeExecutor::default()));
    // Answered from what was read above.
    assert_eq!(
        service.remote_repository(checkout, "git@github-work:owner/repo.git", &cancellation),
        Some(repository())
    );
    // A port in a web address is part of which host it is.
    assert_eq!(
        service
            .remote_repository(checkout, "https://ssh-port.example:8443/o/r", &cancellation)
            .and_then(|key| key.port),
        Some(8443)
    );
}

#[test]
fn a_failed_read_blames_the_connection_or_access_only_when_it_is_that() {
    for (detail, connection, access) in [
        ("gh: error connecting to api.github.com", true, false),
        (
            "gh: GraphQL: Could not resolve to a Repository with the name 'o/r'. (repository)",
            false,
            true,
        ),
        ("gh: Bad credentials (HTTP 401)", false, true),
        (
            "gh: Resource not accessible by integration (HTTP 403)",
            false,
            true,
        ),
        ("gh: Not Found (HTTP 404)", false, true),
        (
            "gh: Resource protected by organization SAML enforcement.",
            false,
            true,
        ),
        (
            "gh: Your token has not been granted the required scopes to execute this query.",
            false,
            true,
        ),
        (
            "gh: GraphQL: Could not resolve to a PullRequest with the number of 7.",
            false,
            false,
        ),
        ("gh: HTTP 502: 502 Bad Gateway", false, false),
        ("gh: process timed out after 30s", false, false),
        ("read: connection reset by peer", false, false),
        ("the connection to the device was lost", false, false),
    ] {
        let failed = GitHubAvailability::Failed {
            detail: detail.into(),
        };
        let guidance = failed.guidance();
        assert!(guidance.contains(detail), "{guidance}");
        for said in [failed.label(), &guidance] {
            assert_eq!(said.contains("Check your connection"), connection, "{said}");
            assert_eq!(said.contains("gh auth status"), access, "{said}");
            assert_eq!(
                said.contains("cagents will try again"),
                !connection && !access,
                "{said}"
            );
        }
    }
}

#[test]
fn only_what_the_person_can_change_or_wait_out_is_a_refusal() {
    for availability in [
        GitHubAvailability::MissingCli,
        GitHubAvailability::UnsupportedCli,
        GitHubAvailability::Unauthenticated,
        GitHubAvailability::DeviceDisconnected {
            detail: "connection reset".into(),
        },
        GitHubAvailability::Failed {
            detail: "offline".into(),
        },
    ] {
        assert_eq!(availability.refusal(), Some(availability.label()));
    }
    for availability in [
        GitHubAvailability::NotAssociated,
        GitHubAvailability::Loading { confirmed: None },
        GitHubAvailability::Ready {
            repository_key: repository(),
            pull_requests: Vec::new(),
            read: None,
        },
    ] {
        assert_eq!(availability.refusal(), None);
    }
}

#[test]
fn auth_parser_uses_active_state_without_exposing_token_source() {
    let output = br#"{"hosts":{"github.com":[{"state":"success","active":true,"host":"github.com","login":"octo","tokenSource":"secret/path","scopes":"repo","gitProtocol":"https"}]}}"#;
    let status = parse_auth_status(output, "github.com").unwrap();
    assert_eq!(status.login.as_deref(), Some("octo"));
    assert_eq!(status.state, GhAuthState::Authenticated);
    assert_eq!(status.scopes.as_deref(), Some("repo"));
}

/// gh exits 0 and says "error" whether GitHub rejected the token or returned
/// a server error or couldn't be reached; only a rejected token signs the
/// person out.
#[test]
fn a_sign_in_that_could_not_be_checked_is_not_signed_out() {
    let read = |state: &str, error: &str| {
        let output = serde_json::json!({"hosts": {"github.com": [{
            "state": state,
            "error": error,
            "active": true,
            "host": "github.com",
            "login": "octo",
        }]}});
        parse_auth_status(output.to_string().as_bytes(), "github.com")
    };
    for (said, error) in [
        (
            "error",
            "Get \"https://api.github.com/\": proxyconnect tcp: dial tcp 127.0.0.1:9: connect: connection refused",
        ),
        (
            "timeout",
            "Get \"https://api.github.com/\": context deadline exceeded (Client.Timeout exceeded while awaiting headers)",
        ),
    ] {
        let unread = GitHubAvailability::from_error(read(said, error).unwrap_err());
        assert!(unread.is_out_of_reach(), "{unread:?}");
    }
    let gateway = "HTTP 502: Bad Gateway (https://api.github.com/)";
    assert_eq!(
        read("error", gateway).unwrap().state,
        GhAuthState::Unchecked(gateway.into())
    );
    for error in ["HTTP 401: Bad credentials (https://api.github.com/)", ""] {
        assert_eq!(read("error", error).unwrap().state, GhAuthState::Invalid);
    }
}

#[test]
fn an_account_gh_could_not_check_offline_is_not_signed_out() {
    let read = |account: &str| {
        let output = format!(
            r#"{{"hosts":{{"github.com":[{{"active":true,"host":"github.com","login":"octo",{account}}}]}}}}"#
        );
        parse_auth_status(output.as_bytes(), "github.com")
    };
    for account in [
        r#""state":"error","error":"Get \"https://api.github.com/\": dial tcp 192.0.2.1:443: connect: network is unreachable""#,
        r#""state":"timeout""#,
    ] {
        let unread = GitHubAvailability::from_error(read(account).unwrap_err());
        assert!(unread.is_out_of_reach(), "{unread:?}");
    }
    let refused =
        read(r#""state":"error","error":"HTTP 401: Bad credentials (https://api.github.com/)""#);
    assert_eq!(refused.unwrap().state, GhAuthState::Invalid);
}
fn unsupported_auth_json() -> Result<ProcessOutput, ProcessFailure> {
    let mut output = failed(1, b"")?;
    output.stderr = b"unknown flag: --json\n\nUsage: gh auth status [flags]\n".to_vec();
    Ok(output)
}

#[test]
fn auth_status_reports_unsupported_json_without_authorizing_a_repository() {
    let fake = Arc::new(FakeExecutor::with_outputs(vec![unsupported_auth_json()]));
    let service = GitHubService::new("gh", fake.clone());
    let error = service
        .auth_status(&repository(), &CancellationToken::new())
        .unwrap_err();
    assert!(
        matches!(&error, GitHubError::UnsupportedAuthStatus { failure }
        if failure.exit_code == Some(1) && failure.stderr.starts_with(b"unknown flag: --json"))
    );
    let availability = GitHubAvailability::from_error(error);
    assert_eq!(availability, GitHubAvailability::UnsupportedCli);
    assert!(availability.repository_key().is_none());
    assert!(availability.guidance().contains("too old for cagents"));
    assert!(!availability.guidance().contains("connection"));
    assert_eq!(fake.commands.lock().unwrap().len(), 1);
}

#[test]
fn enterprise_remote_probe_reports_unsupported_auth_json() {
    let service = GitHubService::new(
        "gh",
        Arc::new(FakeExecutor::with_outputs(vec![unsupported_auth_json()])),
    );
    let error = service
        .has_associated_remote(
            Path::new("/association"),
            &[remote("origin", "https://enterprise.example/owner/repo")],
            &CancellationToken::new(),
        )
        .unwrap_err();
    assert!(matches!(error, GitHubError::UnsupportedAuthStatus { .. }));
}

#[test]
fn auth_json_capability_diagnosis_preserves_other_failures_and_valid_json() {
    for (code, stderr, expected_authentication) in [
        (4, "Sign in with gh auth login", true),
        (1, "error connecting to api.github.com", false),
        (1, "The API returned unknown flag: --json", false),
    ] {
        let mut output = failed(code, b"").unwrap();
        output.stderr = stderr.as_bytes().to_vec();
        let service =
            GitHubService::new("gh", Arc::new(FakeExecutor::with_outputs(vec![Ok(output)])));
        let error = service
            .auth_status(&repository(), &CancellationToken::new())
            .unwrap_err();
        assert_eq!(
            matches!(error, GitHubError::AuthenticationRequired { .. }),
            expected_authentication,
        );
        assert!(!matches!(error, GitHubError::UnsupportedAuthStatus { .. }));
    }
    // Invalid accounts can still provide configured enterprise hosts.
    let service = GitHubService::new(
        "gh",
        Arc::new(FakeExecutor::with_outputs(vec![failed(
            1,
            br#"{"hosts":{"enterprise.example":[]}}"#,
        )])),
    );
    assert!(
        service
            .has_associated_remote(
                Path::new("/association"),
                &[remote("origin", "https://enterprise.example/owner/repo")],
                &CancellationToken::new(),
            )
            .unwrap()
    );
}

#[test]
fn a_failure_to_connect_is_told_from_what_github_answered() {
    for reason in [
        "error connecting to api.github.com",
        "Post \"https://api.github.com/graphql\": dial tcp 192.0.2.1:443: connect: network is unreachable",
        "Get \"https://api.github.com/repos/owner/repo\": net/http: TLS handshake timeout",
        "fatal: unable to access 'https://github.com/owner/repo/': Could not resolve host: github.com",
        "fatal: unable to access 'https://github.com/owner/repo/': Failed to connect to github.com port 443 after 21 ms: Couldn't connect to server",
    ] {
        assert!(is_connection_failure(reason), "{reason}");
    }
    for reason in [
        "gh: Could not resolve to a Repository with the name 'owner/repo'. (HTTP 404)",
        "GitHub authentication is required for github.com",
        "gh: Bad credentials (HTTP 401)",
    ] {
        assert!(!is_connection_failure(reason), "{reason}");
    }
}

#[test]
fn device_disconnected_availability_reports_connection_loss_without_string_matching() {
    for detail in [
        "I/O error while transferring IPC frame: Connection reset by peer (os error 104)",
        "completely reworded daemon transport error",
    ] {
        let availability = GitHubAvailability::DeviceDisconnected {
            detail: detail.into(),
        };
        assert!(availability.is_out_of_reach(), "{detail}");
        assert!(!availability.refresh_succeeded(), "{detail}");
        assert_eq!(availability.refusal(), Some(availability.label()));
        let label = availability.label();
        let guidance = availability.guidance();
        for text in [label, guidance.as_str()] {
            assert!(!text.contains("gh auth status"), "{detail} -> {text}");
            assert!(!text.contains("IPC frame"), "{detail} -> {text}");
            assert!(text.contains("Check your connection"), "{detail} -> {text}");
        }
    }

    // Prose that happens to mention daemon/device phrasing does not trigger
    // `is_connection_failure`; only `gh`/`git` network errors do.
    for (reason, expected_guidance) in [
        (
            "lost the connection to upstream",
            "GitHub couldn't be read:",
        ),
        (
            "I/O error while transferring IPC frame: Connection reset by peer",
            "GitHub couldn't be read:",
        ),
        ("gh: Bad credentials (HTTP 401)", "gh auth status"),
    ] {
        assert!(!is_connection_failure(reason), "{reason}");
        let availability = GitHubAvailability::Failed {
            detail: reason.into(),
        };
        assert!(!availability.is_out_of_reach(), "{reason}");
        let guidance = availability.guidance();
        assert!(
            guidance.contains(expected_guidance),
            "{reason} -> {guidance}"
        );
        assert!(
            !guidance.contains("Check your connection"),
            "{reason} -> {guidance}"
        );
    }

    let gh_network = "gh: dial tcp 192.0.2.1:443: connect: connection refused";
    assert!(is_connection_failure(gh_network));
    let network_guidance = GitHubAvailability::Failed {
        detail: gh_network.into(),
    }
    .guidance();
    assert!(
        network_guidance.contains("connection refused"),
        "{network_guidance}"
    );
    assert!(
        !network_guidance.contains("gh auth status"),
        "{network_guidance}"
    );
}

#[test]
fn list_parser_accepts_unknown_remote_enum_values() {
    let output = br#"[{"number":7,"title":"Title","state":"FUTURE_STATE","isDraft":false,"headRefName":"feature","headRefOid":"abc","headRepository":{"name":"repo"},"headRepositoryOwner":{"login":"owner"},"baseRefName":"main","author":null,"updatedAt":"2026-01-01T00:00:00Z","url":"https://github.com/owner/repo/pull/7","mergeable":"FUTURE","mergeStateStatus":null,"reviewDecision":null,"labels":[]}]"#;
    let pull_requests = parse_pull_request_list(output, &repository()).unwrap();
    assert_eq!(pull_requests[0].state.0, "FUTURE_STATE");
    assert_eq!(pull_requests[0].mergeable.as_ref().unwrap().0, "FUTURE");
}

#[test]
fn review_request_reads_preserve_current_authority_and_page_history_without_review_heuristics() {
    let executor = Arc::new(FakeExecutor::with_outputs(vec![
        success(br#"{"data":{"viewer":{"id":"USER_1","login":"reader"},"repository":{"pullRequests":{"nodes":[{"number":7,"title":"Review","url":"https://github.com/owner/repo/pull/7","isDraft":true,"author":{"login":"writer"},"viewerLatestReviewRequest":{"id":"REQ_2","asCodeOwner":true,"requestedReviewer":{"__typename":"EnterpriseTeam","id":"TEAM_1"}}}],"pageInfo":{"hasNextPage":true,"endCursor":"next"}}}}}"#),
        success(br#"{"data":{"viewer":{"id":"USER_1","login":"reader"},"repository":{"pullRequest":{"viewerLatestReviewRequest":{"id":"REQ_2","asCodeOwner":true,"requestedReviewer":{"__typename":"EnterpriseTeam","id":"TEAM_1"}},"timelineItems":{"nodes":[{"id":"EVENT_2","createdAt":"2026-09-26T00:00:00Z","requestedReviewer":{"__typename":"EnterpriseTeam","id":"TEAM_1"}}],"pageInfo":{"hasPreviousPage":true,"startCursor":"older"}}}}}}"#),
    ]));
    let service = GitHubService::new("gh", executor.clone());
    let page = service
        .review_request_page(&repository(), None, &CancellationToken::new())
        .unwrap();
    assert_eq!(page.next_cursor.as_deref(), Some("next"));
    assert!(page.entries[0].is_draft);
    assert_eq!(
        page.entries[0]
            .author
            .as_ref()
            .map(|author| author.login.as_str()),
        Some("writer")
    );
    let current = page.entries[0]
        .viewer_latest_review_request
        .as_ref()
        .unwrap();
    assert_eq!(current.id, "REQ_2");
    assert_eq!(
        current.requested_reviewer.as_ref().unwrap().kind,
        "EnterpriseTeam"
    );
    let history = service
        .review_request_history_page(
            &PullRequestKey::new(repository(), 7).unwrap(),
            Some("current-cursor"),
            &CancellationToken::new(),
        )
        .unwrap();
    assert_eq!(history.current.as_ref(), Some(current));
    assert_eq!(history.previous_cursor.as_deref(), Some("older"));
    let commands = executor.commands.lock().unwrap();
    assert!(
        commands[0]
            .arguments
            .iter()
            .any(|arg| arg.to_string_lossy().contains("isDraft author{login}"))
    );
    let args = commands[1]
        .arguments
        .iter()
        .map(|arg| arg.to_string_lossy())
        .collect::<Vec<_>>();
    assert!(args.windows(2).any(|args| args == ["-F", "number=7"]));
    assert!(
        args.iter()
            .any(|arg| arg.as_ref() == "before=current-cursor")
    );
    assert!(
        args.iter()
            .any(|arg| arg.contains("REVIEW_REQUESTED_EVENT"))
    );
    assert!(!args.iter().any(|arg| arg.contains("viewerLatestReview{")));
}

/// GitHub keeps a cancelled run's checks beside those of the run that
/// replaced it, which are what the commit comes to.
#[test]
fn a_cancelled_check_counts_until_a_later_run_replaces_it() {
    let read = |checks: &[(&str, &str, &str, &str)]| {
        let rollup: Vec<_> = checks
            .iter()
            .map(|(workflow, name, state, started)| {
                let queued = *state == "QUEUED";
                serde_json::json!({
                    "__typename": "CheckRun", "name": name,
                    "status": if queued { "QUEUED" } else { "COMPLETED" },
                    "conclusion": if queued { "" } else { state },
                    "detailsUrl": "https://github.com/check",
                    "startedAt": (!started.is_empty()).then_some(started),
                    "workflowName": workflow,
                })
            })
            .collect();
        let output = serde_json::json!([{
            "number": 7, "title": "Title", "state": "OPEN", "headRefName": "feature",
            "baseRefName": "main", "updatedAt": "now",
            "url": "https://github.com/owner/repo/pull/7", "statusCheckRollup": rollup,
        }]);
        let listed: Vec<PullRequest> = serde_json::from_value(output).unwrap();
        let summaries = listed[0].check_summaries();
        // What a board counts is those same checks.
        assert_eq!(
            listed[0].check_states(),
            summaries
                .iter()
                .map(PullRequestCheck::work_state)
                .collect::<Vec<_>>()
        );
        summaries
            .into_iter()
            .map(|check| check.state.0)
            .collect::<Vec<_>>()
    };
    let (early, late) = ("2026-12-01T10:00:00Z", "2026-12-01T10:05:00Z");
    let cancelled = ("CI", "test", "CANCELLED", early);
    let uncancelled = [
        "SUCCESS", "FAILURE", "SKIPPED", "QUEUED", "NEUTRAL", "LATER",
    ];
    assert_eq!(
        read(&uncancelled.map(|state| ("CI", "test", state, early))),
        uncancelled
    );
    assert_eq!(
        read(&[cancelled, ("CI", "test", "SUCCESS", late)]),
        ["SUCCESS"]
    );
    assert_eq!(
        read(&[("CI", "test", "FAILURE", late), cancelled]),
        ["FAILURE"]
    );
    // The run that replaces it has no start until GitHub finds it a runner.
    assert_eq!(read(&[cancelled, ("CI", "test", "QUEUED", "")]), ["QUEUED"]);
    for kept in [
        ("CI", "lint", "SUCCESS", late),
        ("Release", "test", "SUCCESS", late),
        ("CI", "test", "CANCELLED", late),
        ("CI", "test", "SKIPPED", late),
    ] {
        assert_eq!(read(&[cancelled, kept]), ["CANCELLED", kept.2]);
    }
    // A run cancelled after the one that passed is the last word.
    assert_eq!(
        read(&[
            ("CI", "test", "SUCCESS", early),
            ("CI", "test", "CANCELLED", late)
        ]),
        ["SUCCESS", "CANCELLED"]
    );
    // Their links number the runs, whatever their times say: one cancelled
    // while queued may have the later start, and an older run can outlast it.
    let run = |id: &str, state: &str, event: &str, started: &str| {
        let running = state.is_empty();
        serde_json::from_value::<PullRequestCheckRollup>(serde_json::json!({
            "__typename": "CheckRun", "name": "test",
            "status": if running { "IN_PROGRESS" } else { "COMPLETED" },
            "conclusion": state, "startedAt": started,
            "completedAt": (!running).then_some("2026-12-01T10:09:00Z"),
            "detailsUrl": format!("https://github.com/actions/runs/{id}"),
            "workflowName": "CI", "event": event,
        }))
        .unwrap()
    };
    let mut listed = fixture_pull_request(7);
    for (other, left) in [
        (run("actions/runs/10/job/4", "SUCCESS", "push", early), 1),
        (run("actions/runs/9/job/6", "SUCCESS", "push", early), 1),
        (run("actions/runs/8/job/3", "SUCCESS", "push", late), 2),
        (run("actions/runs/8/job/3", "", "push", late), 2),
        (
            run("actions/runs/10/job/6", "SUCCESS", "pull_request", late),
            2,
        ),
        // Without both numbers they go by when they started.
        (run("elsewhere", "SUCCESS", "push", late), 1),
        (run("elsewhere", "SUCCESS", "push", early), 2),
    ] {
        let cancelled = run(
            "actions/runs/9/job/5",
            "CANCELLED",
            "push",
            "2026-12-01T10:02:00Z",
        );
        listed.status_check_rollup = Some(vec![cancelled, other.clone()]);
        assert_eq!(listed.check_summaries().len(), left, "{other:?}");
    }
    // One that failed counts, whatever ran after it.
    assert_eq!(
        read(&[
            ("CI", "test", "FAILURE", early),
            ("CI", "test", "SUCCESS", late)
        ]),
        ["FAILURE", "SUCCESS"]
    );
}

/// Two workflow files can give their workflows, and the checks in them, the
/// same names.
#[test]
fn workflows_that_share_a_name_are_told_apart_by_their_numbers() {
    let run = |workflow: Option<u64>, state: &str, minute: u8| {
        let mut run = serde_json::json!({
            "__typename": "CheckRun", "name": "test", "status": "COMPLETED",
            "conclusion": state, "startedAt": format!("2026-12-01T10:{minute:02}:00Z"),
            "workflowName": "CI", "event": "push",
        });
        if let Some(workflow) = workflow {
            run["workflowId"] = workflow.into();
        }
        serde_json::from_value::<PullRequestCheckRollup>(run).unwrap()
    };
    let listed = |checks: Vec<PullRequestCheckRollup>| {
        let mut listed = fixture_pull_request(7);
        listed.status_check_rollup = Some(checks);
        // As a window keeps it and another reads it.
        serde_json::from_slice::<PullRequest>(&serde_json::to_vec(&listed).unwrap())
            .unwrap()
            .check_summaries()
    };
    let states = |checks: Vec<PullRequestCheck>| {
        checks
            .into_iter()
            .map(|check| check.state.0)
            .collect::<Vec<_>>()
    };
    let cancelled = run(Some(7), "CANCELLED", 1);
    assert_eq!(
        states(listed(vec![cancelled.clone(), run(Some(8), "SUCCESS", 5)])),
        ["CANCELLED", "SUCCESS"]
    );
    assert_eq!(
        states(listed(vec![cancelled, run(Some(7), "SUCCESS", 5)])),
        ["SUCCESS"]
    );
    // One saved by an earlier version, or listed by gh, has no number.
    assert_eq!(
        states(listed(vec![
            run(None, "CANCELLED", 1),
            run(None, "SUCCESS", 5)
        ])),
        ["SUCCESS"]
    );

    // Nor does a pass in one hide a failure in the other.
    let newest = |checks| {
        states(PullRequestCheck::newest_runs(listed(checks), |check| {
            check.started_at.clone()
        }))
    };
    assert_eq!(
        newest(vec![run(Some(7), "FAILURE", 1), run(Some(8), "SUCCESS", 5)]),
        ["FAILURE", "SUCCESS"]
    );
    assert_eq!(
        newest(vec![run(Some(7), "FAILURE", 1), run(Some(7), "SUCCESS", 5)]),
        ["SUCCESS"]
    );
}

#[test]
fn rollup_preserves_running_completed_failures_and_legacy_statuses() {
    let output = br#"[{"number":7,"title":"Title","state":"OPEN","headRefName":"feature","baseRefName":"main","updatedAt":"now","url":"https://github.com/owner/repo/pull/7","statusCheckRollup":[
            {"__typename":"CheckRun","name":"running","status":"IN_PROGRESS","conclusion":"SUCCESS","detailsUrl":""},
            {"__typename":"CheckRun","name":"failed","status":"COMPLETED","conclusion":"FAILURE","detailsUrl":null},
            {"__typename":"StatusContext","context":"legacy","state":"SUCCESS","targetUrl":"https://ci.example/check/1"}
        ]}]"#;
    let prs = parse_pull_request_list(output, &repository()).unwrap();
    let checks = prs[0].check_summaries();
    assert_eq!(
        checks
            .iter()
            .map(|check| (check.name.as_str(), check.bucket.0.as_str()))
            .collect::<Vec<_>>(),
        vec![
            ("running", "pending"),
            ("failed", "fail"),
            ("legacy", "pass")
        ]
    );
    assert_eq!(checks[0].link, prs[0].url);
    assert_eq!(checks[2].link.as_str(), "https://ci.example/check/1");
}

#[test]
fn parsers_reject_truncated_json_and_wrong_repository_urls() {
    assert!(parse_pull_request_list(b"[{", &repository()).is_err());
    let wrong = br#"[{"number":7,"title":"Title","state":"OPEN","headRefName":"feature","baseRefName":"main","updatedAt":"now","url":"https://github.com/other/repo/pull/7"}]"#;
    assert!(parse_pull_request_list(wrong, &repository()).is_err());
}

#[test]
fn create_command_uses_stdin_and_distinct_arguments() {
    let service = GitHubService::new("/usr/bin/gh", Arc::new(FakeExecutor::default()));
    let request = CreatePullRequestRequest {
        repository: repository(),
        base: "main".into(),
        head: "feature; echo pwned".into(),
        title: "Title $(touch /tmp/nope)".into(),
        body: "Body with 'quotes' and newlines\n".into(),
        draft: true,
        labels: vec!["priority 1".into()],
        reviewers: vec!["octocat".into()],
        unanswered: None,
    };
    let command = service.create_command(&request).unwrap();
    assert_eq!(command.program, PathBuf::from("/usr/bin/gh"));
    assert_eq!(command.stdin.as_deref(), Some(request.body.as_bytes()));
    assert!(
        command
            .arguments
            .contains(&OsString::from("feature; echo pwned"))
    );
    assert!(
        !command
            .arguments
            .iter()
            .any(|argument| argument == OsStr::new("sh"))
    );
    assert_eq!(
        command.environment.get(OsStr::new("GH_PROMPT_DISABLED")),
        Some(&OsString::from("1"))
    );
}

#[test]
fn rejects_credentials_queries_and_untrusted_pr_urls() {
    let service = GitHubService::new("gh", Arc::new(FakeExecutor::default()));
    let command = service.auth_status_command(&repository());
    assert!(
        !command
            .arguments
            .iter()
            .any(|argument| argument == OsStr::new("--show-token"))
    );
    for value in [
        "http://github.com/owner/repo/pull/1",
        "https://user@github.com/owner/repo/pull/1",
        "https://github.com/other/repo/pull/1",
        "https://github.com/owner/repo/pull/0",
        "https://github.com/owner/repo/pull/1?x=1",
    ] {
        let url = Url::parse(value).unwrap();
        assert!(pull_request_number(&url, &repository()).is_err(), "{value}");
    }
}

#[test]
fn create_normalizes_the_returned_url_with_pr_view_json() {
    let created = b"https://github.com/owner/repo/pull/7\n";
    let detail = br#"{"number":7,"title":"Title","body":"Body","state":"OPEN","isDraft":false,"headRefName":"feature","headRefOid":"abc","headRepository":{"name":"repo"},"headRepositoryOwner":{"login":"owner"},"baseRefName":"main","author":null,"createdAt":"now","updatedAt":"now","url":"https://github.com/owner/repo/pull/7","labels":[]}"#;
    let fake = Arc::new(FakeExecutor::with_outputs(vec![
        success(created),
        success(detail),
    ]));
    let service = GitHubService::new("gh", fake.clone());
    let request = CreatePullRequestRequest {
        repository: repository(),
        base: "main".into(),
        head: "feature".into(),
        title: "Title".into(),
        body: "Body".into(),
        draft: false,
        labels: Vec::new(),
        reviewers: Vec::new(),
        unanswered: None,
    };
    let outcome = service.create(&request, &CancellationToken::new()).unwrap();
    assert!(matches!(
        outcome,
        PullRequestCreationOutcome::Created { ref pull_request, .. } if pull_request.is_some()
    ));
    let commands = fake.commands.lock().unwrap();
    assert_eq!(commands.len(), 2);
    assert_eq!(commands[1].arguments[0], OsString::from("pr"));
    assert_eq!(commands[1].arguments[1], OsString::from("view"));
    assert!(commands[1].arguments.contains(&OsString::from("--json")));
}

#[test]
fn create_reads_the_pull_request_that_is_open_already() {
    let detail = br#"{"number":7,"title":"Title","body":"Body","state":"OPEN","isDraft":false,"headRefName":"feature","headRefOid":"abc","headRepository":{"name":"repo"},"headRepositoryOwner":{"login":"owner"},"baseRefName":"main","author":null,"createdAt":"now","updatedAt":"now","url":"https://github.com/owner/repo/pull/7","labels":[]}"#;
    let request = CreatePullRequestRequest {
        repository: repository(),
        base: "main".into(),
        head: "feature".into(),
        title: "Title".into(),
        body: "Body".into(),
        draft: false,
        labels: Vec::new(),
        reviewers: Vec::new(),
        unanswered: None,
    };
    for (address, read) in [
        ("https://github.com/owner/repo/pull/7", true),
        // Another repository's is not one to ask about here.
        ("https://github.com/other/repo/pull/7", false),
    ] {
        let refused = Ok(ProcessOutput {
            exit_code: Some(1),
            signal: None,
            success: false,
            stdout: Vec::new(),
            stderr: format!(
                "a pull request for branch \"feature\" into branch \"main\" already exists:\n{address}\n"
            )
            .into_bytes(),
        });
        let fake = Arc::new(FakeExecutor::with_outputs(vec![refused, success(detail)]));
        let service = GitHubService::new("gh", fake.clone());
        let outcome = service.create(&request, &CancellationToken::new()).unwrap();
        let PullRequestCreationOutcome::NotCreated { existing, .. } = &outcome else {
            panic!("{outcome:?}");
        };
        assert_eq!(existing.as_ref().map(|it| it.number), read.then_some(7));
        assert_eq!(fake.commands.lock().unwrap().len(), 1 + usize::from(read));

        // A device's answer carries it, and an older one's lacks it.
        let mut sent = serde_json::to_value(&outcome).unwrap();
        let received: PullRequestCreationOutcome = serde_json::from_value(sent.clone()).unwrap();
        assert_eq!(received, outcome);
        sent.as_object_mut().unwrap().remove("existing");
        let older: PullRequestCreationOutcome = serde_json::from_value(sent).unwrap();
        assert!(matches!(
            older,
            PullRequestCreationOutcome::NotCreated { existing: None, .. }
        ));
    }
}

#[test]
fn started_cancellation_is_an_unknown_create_outcome() {
    let failure = ProcessFailure {
        kind: ProcessFailureKind::Cancelled,
        program: "gh".into(),
        exit_code: None,
        signal: None,
        stdout: Vec::new(),
        stderr: b"cancelled".into(),
        message: "cancelled".into(),
        started: true,
    };
    let fake = Arc::new(FakeExecutor::with_outputs(vec![
        Err(failure.clone()),
        Err(failure.clone()),
        Err(failure.clone()),
    ]));
    let service = GitHubService::new("gh", fake);
    let request = CreatePullRequestRequest {
        repository: repository(),
        base: "main".into(),
        head: "feature".into(),
        title: "Title".into(),
        body: String::new(),
        draft: false,
        labels: Vec::new(),
        reviewers: Vec::new(),
        unanswered: None,
    };
    assert_eq!(
        service.create(&request, &CancellationToken::new()).unwrap(),
        PullRequestCreationOutcome::OutcomeUnknown { failure }
    );
}

#[test]
fn nonzero_create_after_launch_is_conservatively_unknown() {
    let output = Ok(ProcessOutput {
        exit_code: Some(1),
        signal: None,
        success: false,
        stdout: Vec::new(),
        stderr: b"connection closed after request".into(),
    });
    let unread = || Err(started_failure(ProcessFailureKind::Cancelled, true));
    let fake = Arc::new(FakeExecutor::with_outputs(vec![output, unread(), unread()]));
    let service = GitHubService::new("gh", fake);
    let request = CreatePullRequestRequest {
        repository: repository(),
        base: "main".into(),
        head: "feature".into(),
        title: "Title".into(),
        body: String::new(),
        draft: false,
        labels: Vec::new(),
        reviewers: Vec::new(),
        unanswered: None,
    };
    assert!(matches!(
        service.create(&request, &CancellationToken::new()).unwrap(),
        PullRequestCreationOutcome::OutcomeUnknown { .. }
    ));
}

/// What gh wrote decides whether a failed creation made nothing. Anything it
/// doesn't settle stays unknown, so nobody is invited to create a second one.
#[test]
fn a_refused_creation_is_told_from_an_unknown_one() {
    let request = CreatePullRequestRequest {
        repository: repository(),
        base: "main".into(),
        head: "feature".into(),
        title: "Title".into(),
        body: String::new(),
        draft: false,
        labels: Vec::new(),
        reviewers: Vec::new(),
        unanswered: None,
    };
    let open = "https://github.com/owner/repo/pull/7";
    for (stderr, refusal) in [
        (
            "a pull request for branch \"sk-upload-retries-2024\" into branch \"main\" already exists:\nhttps://github.com/owner/sk-upload-retries-2024/pull/7\n",
            Some(CreationRefusal::AlreadyOpen {
                url: Some(
                    Url::parse("https://github.com/owner/sk-upload-retries-2024/pull/7").unwrap(),
                ),
            }),
        ),
        (
            "a pull request for branch \"feature\" into branch \"main\" already exists:\nhttps://github.com/owner/repo/pull/7\n",
            Some(CreationRefusal::AlreadyOpen {
                url: Some(Url::parse(open).unwrap()),
            }),
        ),
        (
            "pull request create failed: GraphQL: A pull request already exists for owner:feature. (createPullRequest)\n",
            Some(CreationRefusal::AlreadyOpen { url: None }),
        ),
        (
            "pull request create failed: GraphQL: Head sha can't be blank, Base sha can't be blank, No commits between main and feature, Head ref must be a branch (createPullRequest)\n",
            Some(CreationRefusal::HeadMissing),
        ),
        (
            "pull request create failed: GraphQL: Head sha can't be blank, No commits between main and feature (createPullRequest)\n",
            Some(CreationRefusal::HeadMissing),
        ),
        (
            "pull request create failed: GraphQL: Head sha can't be blank, Base sha can't be blank, No commits between main and feature, Base ref must be a branch (createPullRequest)\n",
            Some(CreationRefusal::BaseMissing),
        ),
        (
            "pull request create failed: GraphQL: No commits between main and feature (createPullRequest)\n",
            Some(CreationRefusal::NothingToMerge),
        ),
        (
            "pull request create failed: GraphQL: Resource not accessible by personal access token (createPullRequest)\n",
            Some(CreationRefusal::NotAllowed),
        ),
        (
            "pull request create failed: GraphQL: octo does not have the correct permissions to execute `CreatePullRequest` (createPullRequest)\n",
            Some(CreationRefusal::NotAllowed),
        ),
        // The mutation ran, so there is a pull request.
        (
            "pull request create failed: GraphQL: Resource not accessible by integration (createPullRequest.pullRequest)\n",
            None,
        ),
        (
            "pull request create failed: GraphQL: Resource not accessible by integration (createPullRequest), Resource not accessible by integration (createPullRequest.pullRequest.id)\n",
            None,
        ),
        // It isn't said to be the mutation that was refused.
        (
            "pull request create failed: GraphQL: Resource not accessible by integration (repository.id)\n",
            None,
        ),
        (
            "pull request create failed: GraphQL: Something went wrong while executing your query.\n",
            None,
        ),
        (
            "pull request create failed: HTTP 502: Bad Gateway (https://api.github.com/graphql)\n",
            None,
        ),
        (
            "pull request update failed: GraphQL: Resource not accessible by integration (requestReviews)\n",
            None,
        ),
    ] {
        let refused = Ok(ProcessOutput {
            exit_code: Some(1),
            signal: None,
            success: false,
            stdout: Vec::new(),
            stderr: stderr.into(),
        });
        // GitHub can't be read for what is there, which changes nothing.
        let unread = || Err(started_failure(ProcessFailureKind::Cancelled, true));
        let fake = Arc::new(FakeExecutor::with_outputs(vec![
            refused,
            unread(),
            unread(),
        ]));
        let service = GitHubService::new("gh", fake);
        let outcome = service.create(&request, &CancellationToken::new()).unwrap();
        // A window on another computer reads the same in what it is sent.
        let sent = outcome.clone().without_credentials();
        for outcome in [outcome, sent] {
            match (&outcome, &refusal) {
                (
                    PullRequestCreationOutcome::NotCreated {
                        failure,
                        existing: None,
                    },
                    Some(_),
                )
                | (PullRequestCreationOutcome::OutcomeUnknown { failure }, None) => {
                    assert_eq!(CreationRefusal::of(failure), refusal, "{stderr}");
                }
                _ => panic!("{stderr}: {outcome:?}"),
            }
        }
    }
    // gh stopped part way proves nothing, whatever it had written.
    let mut stopped = started_failure(ProcessFailureKind::Cancelled, true);
    stopped.stderr = b"pull request create failed: No commits between main and feature".to_vec();
    assert_eq!(CreationRefusal::of(&stopped), None);
}

#[test]
fn a_remotes_address_is_sent_without_what_signs_in_there() {
    for (configured, sent) in [
        (
            "https://user:made-up@github.com/acme/shop.git",
            "https://github.com/acme/shop.git",
        ),
        (
            "https://made-up@github.com/acme/shop",
            "https://github.com/acme/shop",
        ),
        (
            "HTTPS://user:made@up@git.example.invalid:8443/a/b@2/c?d#e",
            "HTTPS://git.example.invalid:8443/a/b@2/c?d#e",
        ),
        // Unescaped, it ends the host early.
        (
            "https://user:made/up@example.invalid/a.git",
            "https://example.invalid/a.git",
        ),
        (
            "https:///user:made-up@example.invalid/a.git",
            "https:///example.invalid/a.git",
        ),
        (
            "helper::https://user:made-up@example.invalid/a.git",
            "helper::https://example.invalid/a.git",
        ),
        (
            "ssh://git:made-up@github.com/acme/shop.git",
            "ssh://git@github.com/acme/shop.git",
        ),
    ] {
        assert_eq!(address_without_credentials(configured.into()), sent);
        assert_eq!(
            remote_repository_key(configured),
            remote_repository_key(sent)
        );
        assert_eq!(shown_address(configured), shown_address(sent));
    }
    for ordinary in [
        "https://github.com/acme/shop.git",
        "https://example.invalid/a@2/b.git",
        "git@github.com:acme/shop.git",
        "github-work:acme/shop.git",
        "ssh://git@github.com/acme/shop.git",
        "ssh://git@[::1]:2222/acme/shop.git",
        "git+ssh://me@example.invalid/a.git",
        "git://example.invalid/a.git",
        "work:acme/shop",
        "work://acme/shop",
        "/srv/git/me@shop:1.git",
        "../me@shop.git",
        "file:///srv/git/me@shop.git",
        "origin",
        "me@work",
    ] {
        assert_eq!(address_without_credentials(ordinary.into()), ordinary);
    }
}

#[test]
fn a_sent_remote_through_an_ssh_alias_is_still_looked_into() {
    let sent = [remote(
        "origin",
        "ssh://git:made-up@github-work/owner/repo.git",
    )]
    .map(crate::git::RemoteRecord::without_credentials);
    let (_, url) = review_aliases(&sent, &repository()).next().unwrap();
    assert_eq!(
        (url.username(), url.host_str()),
        ("git", Some("github-work"))
    );
}

/// Only the address of a pull request's own page is kept whole.
#[test]
fn a_refused_creation_is_sent_with_the_open_pull_request_it_names() {
    let sent = |address: &str| {
        let mut failure = started_failure(ProcessFailureKind::Exit, true);
        failure.stderr = format!(
            "from https://user:made-up@example.invalid/a.git\n\
             a pull request for branch \"feature\" into branch \"main\" already exists:\n{address}\n"
        )
        .into_bytes();
        let outcome = PullRequestCreationOutcome::NotCreated {
            failure,
            existing: None,
        };
        let PullRequestCreationOutcome::NotCreated {
            failure,
            existing: None,
        } = outcome.without_credentials()
        else {
            panic!("expected the same outcome");
        };
        let said = String::from_utf8(failure.stderr.clone()).unwrap();
        let mut lines = said.lines();
        assert_eq!(
            lines.next(),
            Some("from https://[redacted]@example.invalid/a.git")
        );
        let address = lines.last().unwrap().to_owned();
        assert_eq!(
            CreationRefusal::of(&failure),
            Some(CreationRefusal::AlreadyOpen {
                url: Url::parse(&address).ok()
            })
        );
        address
    };
    let named = "https://github.com/owner/sk-upload-retries-2024/pull/7";
    assert_eq!(sent(named), named);
    let enterprise = "https://git.example.invalid:8443/owner/sk-upload-retries-2024/pull/7";
    assert_eq!(sent(enterprise), enterprise);
    // An address nothing in is hidden stays as it was printed.
    let plain = "https://github.com/owner/repo/pull/7/";
    assert_eq!(sent(plain), plain);
    // What the address passes over on its way isn't part of the page's.
    for roundabout in [
        "https://github.com/sk-made-up-key-2024/../owner/repo/pull/7",
        "https://github.com/owner/repo/sk-made-up-key-2024/%2e%2e/pull/7",
    ] {
        assert_eq!(sent(roundabout), "https://github.com/owner/repo/pull/7");
    }
    // Names GitHub gives nothing aren't written out.
    let odd = sent("https://github.com/owner/sk-made-up-key-2024%20more/pull/7");
    assert!(!odd.contains("made-up"), "{odd}");
    assert_eq!(
        sent("https://user:made-up@github.com/owner/repo/pull/7"),
        "https://[redacted]@github.com/owner/repo/pull/7"
    );
}

#[test]
fn graphql_partial_errors_and_broken_pagination_do_not_look_complete() {
    assert!(
        parse_graphql(br#"{"data":{"repository":null},"errors":[{"message":"Forbidden"}]}"#)
            .is_err()
    );
    assert!(parse_graphql(br#"{"data":null}"#).is_err());
    let info = PageInfo {
        has_next_page: true,
        end_cursor: None,
    };
    assert!(next_cursor(&info, None).is_err());
    let info = PageInfo {
        has_next_page: true,
        end_cursor: Some("same".into()),
    };
    assert!(next_cursor(&info, Some("same")).is_err());
}

#[test]
fn conversation_reads_a_threads_further_replies() {
    let fake = Arc::new(FakeExecutor::with_outputs(vec![
        success(br#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"nodes":[{"id":"thread","path":"src/lib.rs","line":null,"originalLine":12,"isOutdated":true,"isResolved":false,"comments":{"nodes":[{"author":null,"body":"Root","createdAt":"now","url":"https://github.com/owner/repo/pull/7#discussion_r1"}],"pageInfo":{"hasNextPage":true,"endCursor":"reply-cursor"}}}],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}}}"#),
        success(br#"{"data":{"node":{"comments":{"nodes":[{"author":{"login":"reviewer"},"body":"Reply","createdAt":"now","url":"https://github.com/owner/repo/pull/7#discussion_r2"}],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}}"#),
    ]));
    let service = GitHubService::new("gh", fake);
    let conversation = service
        .conversation(
            &PullRequestKey::new(repository(), 7).unwrap(),
            &CancellationToken::new(),
        )
        .unwrap();
    assert_eq!(conversation.threads[0].line, Some(12));
    assert!(conversation.threads[0].outdated);
    assert_eq!(conversation.threads[0].comments[1].body, "Reply");
    assert!(!conversation.truncated);
    assert!(!conversation.threads[0].truncated);
}

/// What is read as two accounts is neither's discussion.
#[test]
fn a_conversation_says_whose_it_is() {
    let read = |viewers: [Option<&str>; 3]| {
        let pages = viewers
            .into_iter()
            .enumerate()
            .map(|(page, viewer)| {
                let mut page = serde_json::json!({"data":{"repository":{"pullRequest":{
                    "reviewThreads":{"nodes":[],"pageInfo":{
                        "hasNextPage":page < 2,"endCursor":page.to_string()
                    }}
                }}}});
                if let Some(viewer) = viewer {
                    page["data"]["viewer"] = serde_json::json!({ "login": viewer });
                }
                success(page.to_string().as_bytes())
            })
            .collect();
        let fake = Arc::new(FakeExecutor::with_outputs(pages));
        let read = GitHubService::new("gh", fake.clone())
            .conversation(&pull_request_key(), &CancellationToken::new());
        for command in fake.commands.lock().unwrap().iter() {
            let asked = argument_strings(command);
            assert!(asked.iter().any(|it| it.contains("viewer{login}")));
        }
        read
    };
    assert_eq!(read([Some("me"); 3]).unwrap().viewer.as_deref(), Some("me"));
    assert_eq!(read([None; 3]).unwrap().viewer, None);
    let error = read([Some("me"), Some("me"), Some("other")]).unwrap_err();
    assert!(error.to_string().contains("account changed"), "{error}");
}

fn pull_request_key() -> PullRequestKey {
    PullRequestKey::new(repository(), 7).unwrap()
}

fn argument_strings(command: &CommandSpec) -> Vec<String> {
    command
        .arguments
        .iter()
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect()
}

fn started_failure(kind: ProcessFailureKind, started: bool) -> ProcessFailure {
    ProcessFailure {
        kind,
        program: "gh".into(),
        exit_code: None,
        signal: None,
        stdout: Vec::new(),
        stderr: b"boom".into(),
        message: "boom".into(),
        started,
    }
}

fn failed(exit_code: i32, stdout: &[u8]) -> Result<ProcessOutput, ProcessFailure> {
    Ok(ProcessOutput {
        exit_code: Some(exit_code),
        signal: None,
        success: false,
        stdout: stdout.into(),
        stderr: Vec::new(),
    })
}

const THREAD_JSON: &str = r#"{"id":"PRRT_1","path":"src/lib.rs","line":12,"originalLine":12,"startLine":10,"originalStartLine":10,"diffSide":"RIGHT","startDiffSide":"RIGHT","isOutdated":false,"isResolved":false,"isCollapsed":false,"viewerCanResolve":true,"viewerCanUnresolve":false,"comments":{"nodes":[{"id":"PRRC_1","author":{"login":"me"},"body":"Draft","createdAt":"now","url":"https://github.com/owner/repo/pull/7#discussion_r1","viewerDidAuthor":true,"viewerCanUpdate":true,"viewerCanDelete":true,"commentState":"PENDING"}],"pageInfo":{"hasNextPage":false,"endCursor":null}}}"#;

/// A pending comment can be in any thread, so all of a long discussion's are
/// read, and nothing else is asked for.
#[test]
fn conversation_reads_every_page_of_review_threads_up_to_its_cap() {
    let read = |pages: usize| {
        let answers = (1..=pages)
            .map(|page| {
                let thread = THREAD_JSON.replace("PRRT_1", &format!("PRRT_{page}"));
                success(
                    format!(
                        r#"{{"data":{{"repository":{{"pullRequest":{{"reviewThreads":{{"nodes":[{thread}],"pageInfo":{{"hasNextPage":{},"endCursor":"after-{page}"}}}}}}}}}}}}"#,
                        page < pages
                    )
                    .as_bytes(),
                )
            })
            .collect();
        let fake = Arc::new(FakeExecutor::with_outputs(answers));
        let conversation = GitHubService::new("gh", fake.clone())
            .conversation(&pull_request_key(), &CancellationToken::new())
            .unwrap();
        for command in fake.commands.lock().unwrap().iter() {
            assert!(
                argument_strings(command)
                    .iter()
                    .any(|argument| argument.contains("reviewThreads(first:50"))
            );
        }
        let asked = fake.commands.lock().unwrap().len();
        (conversation, asked)
    };
    let (ordinary, asked) = read(1);
    assert_eq!((ordinary.threads.len(), asked), (1, 1));
    let (long, asked) = read(6);
    assert_eq!(asked, 6);
    assert_eq!(long.threads.last().unwrap().id, "PRRT_6");
    assert!(!long.threads_truncated);
    let (longest, asked) = read(REVIEW_THREAD_PAGES + 1);
    assert_eq!(asked, REVIEW_THREAD_PAGES);
    assert!(longest.threads_truncated && longest.truncated);
}

#[test]
fn browser_reads_one_cursor_page_and_checks_repository_identity() {
    let page = serde_json::json!({"data":{"repository":{"pullRequests":{
        "nodes":[{"number":7,"title":"Review","state":"OPEN","headRefName":"feature","baseRefName":"main","updatedAt":"now","url":"https://github.com/owner/repo/pull/7","commits":{"nodes":[{"commit":{"statusCheckRollup":{"state":"FAILURE"}}}]}}],
        "pageInfo":{"hasNextPage":true,"endCursor":"next"}
    }}}});
    // The failing row's checks are asked for next, and its page shown without
    // them when that fails.
    let fake = Arc::new(FakeExecutor::with_outputs(vec![
        success(page.to_string().as_bytes()),
        Err(started_failure(ProcessFailureKind::Cancelled, true)),
    ]));
    let service = GitHubService::new("gh", fake.clone());
    let result = service
        .pull_request_page(&repository(), Some("prior"), &CancellationToken::new())
        .unwrap();
    assert_eq!(result.next_cursor.as_deref(), Some("next"));
    assert_eq!(
        result.pull_requests[0].check_summaries()[0].bucket.0,
        "fail"
    );
    let commands = fake.commands.lock().unwrap();
    assert_eq!(commands.len(), 2);
    assert!(argument_strings(&commands[0]).contains(&"cursor=prior".to_owned()));
    drop(commands);

    for (url, cursor) in [
        ("https://github.com/other/repo/pull/7", "next"),
        ("https://github.com/owner/repo/pull/7", "prior"),
    ] {
        let mut page = page.clone();
        page["data"]["repository"]["pullRequests"]["nodes"][0]["url"] = url.into();
        page["data"]["repository"]["pullRequests"]["pageInfo"]["endCursor"] = cursor.into();
        let fake = Arc::new(FakeExecutor::with_outputs(vec![success(
            page.to_string().as_bytes(),
        )]));
        assert!(
            GitHubService::new("gh", fake)
                .pull_request_page(&repository(), Some("prior"), &CancellationToken::new())
                .is_err()
        );
    }
}

#[test]
fn graphql_sends_integers_typed_and_never_interpolates_the_number() {
    let fake = Arc::new(FakeExecutor::with_outputs(vec![
        success(br#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"nodes":[],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}}}"#),
    ]));
    let service = GitHubService::new("gh", fake.clone());
    service
        .conversation(&pull_request_key(), &CancellationToken::new())
        .unwrap();
    let commands = fake.commands.lock().unwrap();
    for command in commands.iter() {
        let arguments = argument_strings(command);
        let query = arguments
            .iter()
            .find_map(|argument| argument.strip_prefix("query="))
            .expect("query argument");
        assert!(query.contains("$number:Int!"), "{query}");
        assert!(!query.contains("number:7"), "{query}");
        let position = arguments
            .iter()
            .position(|argument| argument == "number=7")
            .expect("number variable");
        assert_eq!(arguments[position - 1], "-F");
        let owner = arguments
            .iter()
            .position(|argument| argument == "owner=owner")
            .expect("owner variable");
        assert_eq!(arguments[owner - 1], "-f");
    }
}

#[test]
fn review_context_adopts_only_the_viewers_pending_review() {
    let fake = Arc::new(FakeExecutor::with_outputs(vec![
        success(br#"{"data":{"viewer":{"login":"me"},"repository":{"pullRequest":{"id":"PR_1","headRefOid":"abc","baseRefOid":"def","viewerDidAuthor":false,"reviews":{"nodes":[{"id":"PRR_other","author":{"login":"someone"},"comments":{"totalCount":9}},{"id":"PRR_mine","author":{"login":"me"},"comments":{"totalCount":2}}],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}}}"#),
        success(br#"{"data":{"viewer":{"login":"me"},"repository":{"pullRequest":{"id":"PR_1","headRefOid":"abc","baseRefOid":"def","viewerDidAuthor":true,"reviews":{"nodes":[],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}}}"#),
    ]));
    let service = GitHubService::new("gh", fake);
    let context = service
        .review_context(&pull_request_key(), &CancellationToken::new())
        .unwrap();
    assert_eq!(context.pull_request_id, "PR_1");
    assert_eq!(context.head_oid, "abc");
    assert_eq!(context.base_oid, "def");
    assert_eq!(
        context.pending,
        Some(PendingReview {
            id: "PRR_mine".into(),
            comment_count: 2,
            commit_oid: None,
        })
    );
    let context = service
        .review_context(&pull_request_key(), &CancellationToken::new())
        .unwrap();
    assert!(context.viewer_is_author);
    assert_eq!(context.pending, None);
}

#[test]
fn a_file_page_returns_its_authority_without_fetching_the_next_page() {
    let fake = Arc::new(FakeExecutor::with_outputs(vec![success(br#"{"data":{"viewer":{"login":"me"},"repository":{"pullRequest":{"id":"PR_1","headRefOid":"head","baseRefOid":"base","files":{"nodes":[{"path":"a.rs","viewerViewedState":"VIEWED"}],"pageInfo":{"hasNextPage":true,"endCursor":"next"}}}}}}"#)]));
    let service = GitHubService::new("gh", fake.clone());
    let page = service
        .pull_request_file_page(
            &pull_request_key(),
            Some("previous"),
            &CancellationToken::new(),
        )
        .unwrap();
    assert_eq!(page.viewer, "me");
    assert_eq!(page.head_oid, "head");
    assert_eq!(page.base_oid, "base");
    assert_eq!(page.next_cursor.as_deref(), Some("next"));
    let commands = fake.commands.lock().unwrap();
    assert_eq!(commands.len(), 1);
    assert!(argument_strings(&commands[0]).contains(&"cursor=previous".to_owned()));
}

#[test]
fn files_paginate_and_keep_the_forges_viewed_states() {
    let fake = Arc::new(FakeExecutor::with_outputs(vec![
        success(br#"{"data":{"repository":{"pullRequest":{"files":{"nodes":[{"path":"a.rs","additions":1,"deletions":2,"changeType":"MODIFIED","viewerViewedState":"VIEWED"}],"pageInfo":{"hasNextPage":true,"endCursor":"c1"}}}}}}"#),
        success(br#"{"data":{"repository":{"pullRequest":{"files":{"nodes":[{"path":"b.rs","additions":3,"deletions":0,"changeType":"ADDED","viewerViewedState":"DISMISSED"},{"path":"c.rs","viewerViewedState":"SOMETHING_NEW"}],"pageInfo":{"hasNextPage":false,"endCursor":null}}}}}}"#),
    ]));
    let service = GitHubService::new("gh", fake.clone());
    let files = service
        .pull_request_files(&pull_request_key(), &CancellationToken::new())
        .unwrap();
    assert!(!files.truncated);
    assert_eq!(files.files.len(), 3);
    assert_eq!(files.files[0].viewer_viewed_state, FileViewedState::Viewed);
    assert!(files.files[0].viewer_viewed_state.is_viewed());
    assert_eq!(
        files.files[1].viewer_viewed_state,
        FileViewedState::Dismissed
    );
    assert_eq!(files.files[2].viewer_viewed_state, FileViewedState::Unknown);
    assert_eq!(files.files[1].additions, 3);
    let commands = fake.commands.lock().unwrap();
    assert!(
        !argument_strings(&commands[0])
            .iter()
            .any(|a| a.starts_with("cursor="))
    );
    assert!(argument_strings(&commands[1]).contains(&"cursor=c1".to_owned()));
}

#[test]
fn a_review_thread_carries_its_range_and_pending_state() {
    let fake = Arc::new(FakeExecutor::with_outputs(vec![success(
        format!(r#"{{"data":{{"addPullRequestReviewThread":{{"thread":{THREAD_JSON}}}}}}}"#)
            .as_bytes(),
    )]));
    let service = GitHubService::new("gh", fake.clone());
    let request = line_thread(12, Some(10), None);
    let outcome = service
        .add_review_thread(&repository(), &request, &CancellationToken::new())
        .unwrap();
    let ReviewMutationOutcome::Applied(thread) = outcome else {
        panic!("expected an applied thread");
    };
    assert_eq!(thread.id, "PRRT_1");
    assert_eq!(thread.start_line, Some(10));
    assert_eq!(thread.line, Some(12));
    assert_eq!(thread.side, ReviewDiffSide::Right);
    assert!(thread.viewer_can_resolve);
    assert!(thread.comments[0].is_pending());
    assert!(thread.comments[0].viewer_did_author);
    let arguments = argument_strings(&fake.commands.lock().unwrap()[0]);
    let line = arguments.iter().position(|a| a == "line=12").unwrap();
    assert_eq!(arguments[line - 1], "-F");
    assert!(arguments.contains(&"startLine=10".to_owned()));
    assert!(arguments.contains(&"startSide=RIGHT".to_owned()));
    assert!(arguments.contains(&"side=RIGHT".to_owned()));

    let single = line_thread(12, None, None);
    let fake = Arc::new(FakeExecutor::with_outputs(vec![success(
        format!(r#"{{"data":{{"addPullRequestReviewThread":{{"thread":{THREAD_JSON}}}}}}}"#)
            .as_bytes(),
    )]));
    let service = GitHubService::new("gh", fake.clone());
    service
        .add_review_thread(&repository(), &single, &CancellationToken::new())
        .unwrap();
    let arguments = argument_strings(&fake.commands.lock().unwrap()[0]);
    assert!(!arguments.iter().any(|a| a.starts_with("startLine=")));
    assert!(!arguments.iter().any(|a| a.starts_with("startSide=")));
}

fn line_thread(
    line: u64,
    start_line: Option<u64>,
    start_side: Option<ReviewDiffSide>,
) -> AddReviewThreadRequest {
    AddReviewThreadRequest {
        review_id: "PRR_1".into(),
        path: "src/lib.rs".into(),
        subject: ReviewThreadSubject::Lines {
            line,
            side: ReviewDiffSide::Right,
            start_line,
            start_side,
        },
        body: "Draft".into(),
    }
}

#[test]
fn a_file_thread_names_the_file_subject_and_sends_no_line() {
    let fake = Arc::new(FakeExecutor::with_outputs(vec![success(
        format!(r#"{{"data":{{"addPullRequestReviewThread":{{"thread":{THREAD_JSON}}}}}}}"#)
            .as_bytes(),
    )]));
    let service = GitHubService::new("gh", fake.clone());
    let request = AddReviewThreadRequest {
        subject: ReviewThreadSubject::File,
        ..line_thread(12, None, None)
    };
    service
        .add_review_thread(&repository(), &request, &CancellationToken::new())
        .unwrap();
    let arguments = argument_strings(&fake.commands.lock().unwrap()[0]);
    let query = arguments
        .iter()
        .find_map(|argument| argument.strip_prefix("query="))
        .unwrap();
    assert!(query.contains("subjectType:FILE"));
    assert!(!query.contains("$line"));
    assert!(arguments.contains(&"path=src/lib.rs".to_owned()));
    assert!(
        !arguments
            .iter()
            .any(|a| a.starts_with("line=") || a.starts_with("side="))
    );
}

#[test]
fn review_requests_refuse_inputs_the_forge_would_misread() {
    let service = GitHubService::new("gh", Arc::new(FakeExecutor::default()));
    let valid = line_thread(12, None, None);
    let refused = |request: AddReviewThreadRequest| {
        assert!(
            service
                .add_review_thread(&repository(), &request, &CancellationToken::new())
                .is_err()
        );
    };
    refused(line_thread(0, None, None));
    refused(line_thread(12, Some(13), None));
    refused(line_thread(12, Some(13), Some(ReviewDiffSide::Right)));
    refused(line_thread(12, Some(0), Some(ReviewDiffSide::Left)));
    // A one-line range is legal: the selection was one line.
    assert!(line_thread(12, Some(12), None).validate().is_ok());
    // A cross-side range can have a larger old line number than its new line.
    assert!(
        line_thread(10, Some(20), Some(ReviewDiffSide::Left))
            .validate()
            .is_ok()
    );
    refused(line_thread(12, None, Some(ReviewDiffSide::Left)));
    refused(AddReviewThreadRequest {
        subject: ReviewThreadSubject::File,
        path: "../secret".into(),
        ..valid.clone()
    });
    refused(AddReviewThreadRequest {
        path: "../secret".into(),
        ..valid.clone()
    });
    refused(AddReviewThreadRequest {
        path: "/abs".into(),
        ..valid.clone()
    });
    refused(AddReviewThreadRequest {
        body: "   ".into(),
        ..valid.clone()
    });
    refused(AddReviewThreadRequest {
        review_id: "not a node id".into(),
        ..valid.clone()
    });
    assert!(
        service
            .set_file_viewed(
                &repository(),
                "PR_1",
                "a/../b",
                true,
                &CancellationToken::new()
            )
            .is_err()
    );
    assert!(
        service
            .update_comment(&repository(), "PRRC_1", "", &CancellationToken::new())
            .is_err()
    );
    // Nothing reached gh.
    assert!(service.executor.commands.lock().unwrap().is_empty());
}

#[test]
fn a_mutation_is_classified_by_what_the_forge_proved() {
    let repository = repository();
    let outcomes = |output: Result<ProcessOutput, ProcessFailure>| {
        let service = GitHubService::new("gh", Arc::new(FakeExecutor::with_outputs(vec![output])));
        service.set_file_viewed(
            &repository,
            "PR_1",
            "src/lib.rs",
            true,
            &CancellationToken::new(),
        )
    };
    assert!(matches!(
        outcomes(Err(started_failure(ProcessFailureKind::Spawn, false))),
        Ok(ReviewMutationOutcome::NotApplied { .. })
    ));
    assert!(matches!(
        outcomes(Err(started_failure(ProcessFailureKind::Cancelled, true))),
        Ok(ReviewMutationOutcome::OutcomeUnknown { .. })
    ));
    assert!(matches!(
        outcomes(success(
            br#"{"data":{"markFileAsViewed":{"clientMutationId":null}}}"#
        )),
        Ok(ReviewMutationOutcome::Applied(()))
    ));
    // Errors beside a payload are field errors on an applied mutation.
    assert!(matches!(
        outcomes(failed(
            1,
            br#"{"data":{"markFileAsViewed":{"clientMutationId":null}},"errors":[{"message":"partial"}]}"#
        )),
        Ok(ReviewMutationOutcome::Applied(()))
    ));
    // A typed refusal is raised before the write, so it proves non-application.
    match outcomes(failed(
        1,
        br#"{"data":{"markFileAsViewed":null},"errors":[{"type":"NOT_FOUND","message":"Could not resolve to a node"}]}"#,
    )) {
        Ok(ReviewMutationOutcome::NotApplied { failure }) => {
            assert!(failure.message.contains("Could not resolve"), "{failure}");
        }
        other => panic!("unexpected {other:?}"),
    }
    // So does a response that never reached execution: no `data` at all.
    assert!(matches!(
        outcomes(failed(
            1,
            br#"{"errors":[{"message":"Variable $path of type String! was provided invalid value"}]}"#
        )),
        Ok(ReviewMutationOutcome::NotApplied { .. })
    ));
    // An untyped error beside a null payload is how a timeout or internal
    // failure reports, and those can land after the write.
    match outcomes(failed(
        1,
        br#"{"data":{"markFileAsViewed":null},"errors":[{"message":"Something went wrong while executing your query."}]}"#,
    )) {
        Ok(ReviewMutationOutcome::OutcomeUnknown { failure }) => {
            assert!(failure.message.contains("did not confirm"), "{failure}");
        }
        other => panic!("unexpected {other:?}"),
    }
    // One typed refusal beside an untyped error does not prove anything.
    assert!(matches!(
        outcomes(failed(
            1,
            br#"{"data":{"markFileAsViewed":null},"errors":[{"type":"NOT_FOUND","message":"a"},{"message":"b"}]}"#
        )),
        Ok(ReviewMutationOutcome::OutcomeUnknown { .. })
    ));
    assert!(matches!(
        outcomes(failed(1, b"error connecting to api.github.com\n")),
        Ok(ReviewMutationOutcome::OutcomeUnknown { .. })
    ));
    assert!(matches!(
        outcomes(success(b"{}")),
        Ok(ReviewMutationOutcome::OutcomeUnknown { .. })
    ));
    assert!(matches!(
        outcomes(failed(4, b"")),
        Err(GitHubError::AuthenticationRequired { .. })
    ));
}

/// GitHub answers a 4xx before it runs a mutation, so nothing was written. Any
/// other status without a payload proves nothing, rate limit or not.
#[test]
fn a_mutation_answered_with_a_4xx_was_not_applied() {
    // Hosts of their own, so a limit here pauses no other test's.
    let send = |host: &str, output: Result<ProcessOutput, ProcessFailure>| {
        GitHubService::new("gh", Arc::new(FakeExecutor::with_outputs(vec![output])))
            .set_file_viewed(
                &GitHubRepoKey::new(host, None, "owner", "repo").unwrap(),
                "PR_1",
                "src/lib.rs",
                true,
                &CancellationToken::new(),
            )
    };
    assert!(matches!(
        send(
            "mutation-secondary-limit.invalid",
            failed(
                1,
                b"HTTP/2.0 403 Forbidden\r\n\r\n{\"message\":\"You have exceeded a secondary rate limit.\"}"
            )
        ),
        Err(GitHubError::RateLimited { .. })
    ));
    match send(
        "mutation-forbidden.invalid",
        failed(
            1,
            b"HTTP/2.0 403 Forbidden\r\n\r\n{\"message\":\"Resource not accessible\"}",
        ),
    ) {
        Ok(ReviewMutationOutcome::NotApplied { failure }) => {
            assert!(failure.message.contains("Resource not accessible"));
        }
        other => panic!("unexpected {other:?}"),
    }
    for (host, output) in [
        (
            "mutation-bad-gateway.invalid",
            failed(1, b"HTTP/2.0 502 Bad Gateway\r\nRetry-After: 60\r\n\r\n{}"),
        ),
        (
            "mutation-timed-out.invalid",
            failed(1, b"HTTP/2.0 408 Request Timeout\r\n\r\n{}"),
        ),
        (
            "mutation-last-of-budget.invalid",
            success(b"HTTP/2.0 200 OK\r\nX-RateLimit-Remaining: 0\r\n\r\n{}"),
        ),
    ] {
        assert!(matches!(
            send(host, output),
            Ok(ReviewMutationOutcome::OutcomeUnknown { .. })
        ));
    }
}

#[test]
fn an_applied_payload_this_build_cannot_read_is_unknown_not_refused() {
    let fake = Arc::new(FakeExecutor::with_outputs(vec![success(
        br#"{"data":{"addPullRequestReview":{"pullRequestReview":{"id":42}}}}"#,
    )]));
    let service = GitHubService::new("gh", fake);
    let outcome = service
        .start_review(
            &repository(),
            "PR_1",
            &"a".repeat(40),
            &CancellationToken::new(),
        )
        .unwrap();
    match outcome {
        ReviewMutationOutcome::OutcomeUnknown { failure } => {
            assert!(failure.started);
            assert!(failure.message.contains("unreadable"), "{failure}");
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn submitting_picks_the_mutation_the_pending_state_needs() {
    let review_payload = br#"{"data":{"submitPullRequestReview":{"pullRequestReview":{"id":"PRR_1","state":"APPROVED","url":"https://github.com/owner/repo/pull/7#pullrequestreview-1"}}}}"#;
    let fresh_payload = br#"{"data":{"addPullRequestReview":{"pullRequestReview":{"id":"PRR_2","state":"COMMENTED","url":"https://github.com/owner/repo/pull/7#pullrequestreview-2"}}}}"#;
    let fake = Arc::new(FakeExecutor::with_outputs(vec![
        success(review_payload),
        success(fresh_payload),
    ]));
    let service = GitHubService::new("gh", fake.clone());
    let submitted = service
        .submit_review(
            &repository(),
            &SubmitReviewRequest {
                pull_request_id: "PR_1".into(),
                commit_oid: "a".repeat(40),
                review_id: Some("PRR_1".into()),
                event: ReviewEvent::Approve,
                body: "LGTM".into(),
            },
            &CancellationToken::new(),
        )
        .unwrap();
    let ReviewMutationOutcome::Applied(review) = submitted else {
        panic!("expected an applied review");
    };
    assert_eq!(review.state.0, "APPROVED");
    let commented = service
        .submit_review(
            &repository(),
            &SubmitReviewRequest {
                pull_request_id: "PR_1".into(),
                commit_oid: "a".repeat(40),
                review_id: None,
                event: ReviewEvent::Comment,
                body: "  ".into(),
            },
            &CancellationToken::new(),
        )
        .unwrap();
    assert!(matches!(commented, ReviewMutationOutcome::Applied(_)));
    let commands = fake.commands.lock().unwrap();
    let first = argument_strings(&commands[0]);
    assert!(first.iter().any(|a| a.contains("submitPullRequestReview")));
    assert!(first.contains(&"event=APPROVE".to_owned()));
    assert!(first.contains(&"body=LGTM".to_owned()));
    assert!(first.contains(&"review=PRR_1".to_owned()));
    let second = argument_strings(&commands[1]);
    assert!(second.iter().any(|a| a.contains("addPullRequestReview(")));
    assert!(second.contains(&"pullRequest=PR_1".to_owned()));
    assert!(second.contains(&format!("commit={}", "a".repeat(40))));
    assert!(
        second
            .iter()
            .any(|argument| argument.contains("commitOID:$commit"))
    );
    assert!(!second.iter().any(|a| a.starts_with("body=")));
}

#[test]
fn a_comment_is_posted_on_the_pull_request_itself() {
    let fake = Arc::new(FakeExecutor::with_outputs(vec![success(
        br#"{"data":{"addComment":{"clientMutationId":null}}}"#,
    )]));
    let service = GitHubService::new("gh", fake.clone());
    let token = CancellationToken::new();
    assert!(
        service
            .add_comment(&repository(), "PR_1", " \n", &token)
            .is_err(),
        "a blank one is never sent"
    );
    assert!(matches!(
        service.add_comment(&repository(), "PR_1", "@file reads well", &token),
        Ok(ReviewMutationOutcome::Applied(()))
    ));
    let commands = fake.commands.lock().unwrap();
    assert_eq!(commands.len(), 1);
    let arguments = argument_strings(&commands[0]);
    assert!(arguments.iter().any(|a| a.contains("addComment(input:{")));
    assert!(arguments.contains(&"pull=PR_1".to_owned()));
    let body = arguments.iter().position(|a| a == "body=@file reads well");
    assert_eq!(
        arguments[body.unwrap() - 1],
        "-f",
        "gh reads no file for it"
    );
}

#[test]
fn viewed_and_resolved_toggles_name_the_matching_mutation() {
    let fake = Arc::new(FakeExecutor::with_outputs(vec![
        success(br#"{"data":{"markFileAsViewed":{"clientMutationId":null}}}"#),
        success(br#"{"data":{"unmarkFileAsViewed":{"clientMutationId":null}}}"#),
        success(
            br#"{"data":{"resolveReviewThread":{"thread":{"id":"PRRT_1","isResolved":true}}}}"#,
        ),
        success(
            br#"{"data":{"unresolveReviewThread":{"thread":{"id":"PRRT_1","isResolved":false}}}}"#,
        ),
    ]));
    let service = GitHubService::new("gh", fake.clone());
    let token = CancellationToken::new();
    for viewed in [true, false] {
        assert!(matches!(
            service
                .set_file_viewed(&repository(), "PR_1", "src/lib.rs", viewed, &token)
                .unwrap(),
            ReviewMutationOutcome::Applied(())
        ));
    }
    for resolved in [true, false] {
        assert!(matches!(
            service
                .set_thread_resolved(&repository(), "PRRT_1", resolved, &token)
                .unwrap(),
            ReviewMutationOutcome::Applied(())
        ));
    }
    let commands = fake.commands.lock().unwrap();
    let mutation = |index: usize| {
        argument_strings(&commands[index])
            .into_iter()
            .find(|a| a.starts_with("query="))
            .unwrap()
    };
    assert!(mutation(0).contains("markFileAsViewed"));
    assert!(mutation(1).contains("unmarkFileAsViewed"));
    assert!(mutation(2).contains("resolveReviewThread"));
    assert!(mutation(3).contains("unresolveReviewThread"));
    assert!(argument_strings(&commands[0]).contains(&"path=src/lib.rs".to_owned()));
}

#[test]
fn a_checkout_says_whether_the_pull_requests_branch_still_exists() {
    for (head_ref, deleted) in [("null", true), (r#"{"name":"feature"}"#, false)] {
        let response = format!(
            r#"{{"data":{{"repository":{{"viewerPermission":"WRITE","pullRequest":{{"headRefName":"feature","headRefOid":"{}","maintainerCanModify":false,"headRef":{head_ref},"headRepository":{{"name":"repo","url":"https://github.com/owner/repo","sshUrl":"git@github.com:owner/repo.git","viewerPermission":"WRITE","owner":{{"login":"owner"}}}}}}}}}}}}"#,
            "a".repeat(40)
        );
        let executor = Arc::new(FakeExecutor::with_outputs(vec![success(
            response.as_bytes(),
        )]));
        let head = GitHubService::new("gh", executor.clone())
            .checkout_head(
                &PullRequestKey::new(repository(), 7).unwrap(),
                &CancellationToken::new(),
            )
            .unwrap();
        assert_eq!(head.branch_deleted, deleted);
        assert_eq!(head.branch, "feature");
        assert!(
            executor.commands.lock().unwrap()[0]
                .arguments
                .iter()
                .any(|argument| argument.to_string_lossy().contains("headRef{name}"))
        );
    }
}

#[test]
fn an_ssh_alias_is_another_host_with_the_same_repository() {
    let key = GitHubRepoKey::new("github.com", None, "o", "r").unwrap();
    for (address, alias) in [
        ("git@work:O/r.git", true),
        ("ssh://git@ssh.github.com:443/o/r", true),
        ("git@github.com:o/r.git", false),
        ("git@work:me/r.git", false),
        ("git@gitlab.com:o/r.git", false),
        ("https://mirror.example/o/r", false),
        ("/srv/o/r", false),
    ] {
        assert_eq!(is_ssh_alias(address, &key), alias, "{address}");
    }
}

#[test]
fn only_a_query_github_failed_to_answer_is_unanswered() {
    let failed = |kind, stdout: &str, stderr: &str| {
        GitHubError::Process(ProcessFailure {
            kind,
            program: "gh".into(),
            exit_code: Some(1),
            signal: None,
            stdout: stdout.into(),
            stderr: stderr.into(),
            message: "gh failed".into(),
            started: true,
        })
    };
    let exit = |stdout, stderr| failed(ProcessFailureKind::Exit, stdout, stderr);
    let gave_up = "Something went wrong while executing your query.";
    let partial = r#"{"data":{"viewer":{"login":"me"},"open":null},"errors":[{"type":"RESOURCE_LIMITS_EXCEEDED","message":"Resource limits for this query exceeded."}]}"#;
    for (error, unanswered) in [
        (failed(ProcessFailureKind::TimedOut, "", ""), true),
        (exit("HTTP/2.0 502 Bad Gateway\r\n\r\n", ""), true),
        (exit("HTTP/2.0 200 OK\r\n\r\n{}", gave_up), true),
        (
            exit(
                &format!("HTTP/2.0 200 OK\r\nX-RateLimit-Remaining: 4000\r\n\r\n{partial}"),
                "gh: Resource limits for this query exceeded.\n",
            ),
            true,
        ),
        (parse_graphql(partial.as_bytes()).unwrap_err(), true),
        (
            GitHubError::Inspection(format!("GitHub GraphQL error: {gave_up}")),
            true,
        ),
        (exit("", "error connecting to api.github.com"), false),
        (exit("HTTP/2.0 401 Unauthorized\r\n\r\n", ""), false),
        // It says when to ask again, so it is a refusal.
        (
            exit(
                "HTTP/2.0 503 Service Unavailable\r\nRetry-After: 60\r\n\r\n",
                "",
            ),
            false,
        ),
        (GitHubError::Renamed("me/renamed".into()), false),
    ] {
        assert_eq!(error.is_unanswered(), unanswered, "{error:?}");
    }
}
